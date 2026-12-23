//! Stage M3d: a worker's questions about its task and their answers, inside the request's one
//! transaction (`board::once`), and the sweeper's timeout. Rules: stage M3d design notes
//! (not in this repository).
//!
//! - **Ask** (`POST /v1/teams/{team}/tasks/{seq}/questions`, a runner with `leaseEpoch`): a
//!   fenced worker write (M3a's `check_epoch`). One store `question` post, one
//!   `task_questions` row, and the task is blocked through the store's own `block` (the lease
//!   is kept: the tick renews blocked tasks). At most one open question per task.
//! - **Answer** (`…/questions/{id}/answer`): the decider rule of [`meta::judge_answer`] and the
//!   supervision gate of M3c (only the holder while a lease is live). One store `decision`
//!   post; the row is answered. The task stays blocked: the runner unblocks (fenced) once it
//!   has delivered the answer.
//! - **Withdraw** (`…/questions/{id}/withdraw`): the asking runner, fenced; the task is
//!   unblocked through the store.
//! - **Closing**: an open question whose attempt ended, or whose task is no longer blocked, is
//!   closed as `withdrawn` by [`close_stale`] at the end of every board transaction (and the
//!   sweeper's), so every way an attempt ends closes its question in the same transaction.
//! - **Timeout**: the sweeper expires an open question past `timeout_at` and releases the task
//!   as its holder with end reason `question_timed_out` (never a failure), and posts a note
//!   naming the question.
//!
//! Lock order as everywhere: team row, task row, attempt row, meta row, question row, account.

use board_store::model::MAX_REASON_CHARS;
use board_store::pg::PgConnection;
use board_store::{Actor, PostInput, StoreError, TaskOpInput};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::board::{self, db_err, Audit, BoardError, Who, BOARD_HOST};
use crate::board_meta::{self as meta, Held, TaskExt};
use crate::changes::{self, NewChange};
use crate::clock;
use crate::db::Db;
use crate::supervision::{locked_target, shown};

/// A question nobody answers is closed after this long (seconds; plan §7 question 7).
pub const DEFAULT_TIMEOUT_SECS: i64 = 3600;
/// The shortest and longest `timeoutSecs` an ask may set.
pub const MIN_TIMEOUT_SECS: i64 = 60;
pub const MAX_TIMEOUT_SECS: i64 = 86_400;
/// Open questions the sweeper reads per page, and most pages per sweep.
pub const EXPIRE_BATCH: i64 = 200;
pub const EXPIRE_PAGES: usize = 10;
/// Most questions one attempt may ask (withdrawn ones included).
pub const MAX_PER_ATTEMPT: i64 = 5;
/// Key under which a job hands questions it closed on the way to `board::once` (for the
/// change rows; removed before the answer is sent).
pub(crate) const CLOSED_KEY: &str = "__closedQuestions";
/// `GET /v1/questions?waiting=me`: default and largest page.
pub const WAITING_PAGE: i64 = 50;
pub const WAITING_PAGE_MAX: i64 = 200;
/// Open questions looked at per waiting page (the rest are for the next page).
const WAITING_SCAN: i64 = 500;

type R<T> = Result<T, BoardError>;

fn conflict(m: String) -> BoardError {
    BoardError::Store(StoreError::Conflict(m))
}

fn not_found(m: String) -> BoardError {
    BoardError::Store(StoreError::NotFound(m))
}

fn dberr(db: &Db) -> impl Fn(sqlx::Error) -> BoardError + '_ {
    move |e| BoardError::Store(db_err(db, e))
}

/// Check an ask's `timeoutSecs` (None: the default).
pub fn timeout_secs(raw: Option<i64>) -> Result<i64, String> {
    match raw {
        None => Ok(DEFAULT_TIMEOUT_SECS),
        Some(s) if (MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&s) => Ok(s),
        Some(s) => Err(format!(
            "timeoutSecs {s} is out of range ({MIN_TIMEOUT_SECS}-{MAX_TIMEOUT_SECS})"
        )),
    }
}

// ── Views ────────────────────────────────────────────────────────────────

const VIEW_SQL: &str =
    "SELECT q.id, q.team, q.seq, q.state, q.lease_epoch, q.asked_at, q.timeout_at,
   q.answered_at, q.answered_by_kind, q.closed_at, q.close_reason,
   q.asked_by_account, aa.nickname, q.asked_by_runner, rr.name,
   q.answered_by_account, ba.nickname,
   q.question_post_uid, q.question_post_seq, qp.text, qp.author_id, qp.author_name,
   q.answer_post_uid, q.answer_post_seq, ap.text, ap.author_id, ap.author_name, q.attempt_id
 FROM @@.task_questions q
 JOIN @@.accounts aa ON aa.uid = q.asked_by_account
 LEFT JOIN @@.runners rr ON rr.uid = q.asked_by_runner
 LEFT JOIN @@.accounts ba ON ba.uid = q.answered_by_account
 LEFT JOIN @@.posts qp ON qp.id = q.question_post_uid
 LEFT JOIN @@.posts ap ON ap.id = q.answer_post_uid";

fn ts(v: Option<DateTime<Utc>>) -> Value {
    json!(v.map(|t| clock::rfc3339_us(&t)))
}

fn post_of(
    kind: &str,
    uid: Option<String>,
    seq: Option<i64>,
    text: Option<String>,
    author: (Option<String>, Option<String>),
) -> Value {
    match uid {
        Some(id) => json!({
            "id": id, "seq": seq, "kind": kind, "text": text,
            "author": { "id": author.0, "name": author.1 },
        }),
        None => Value::Null,
    }
}

/// Questions as every answer shows them: ids, states, times, nicknames (never an email), and
/// the question and answer posts (decorated with their origin, as post lists are).
async fn views(db: &Db, c: &mut PgConnection, filter: &str, bind: QBind<'_>) -> R<Vec<Value>> {
    let sql = db.s(&format!("{VIEW_SQL} {filter}"));
    let q = sqlx::query(&sql);
    let q = match bind {
        QBind::Ids(ids) => q.bind(ids.to_vec()),
        QBind::Task(uid) => q.bind(uid.to_string()),
    };
    let rows = q.fetch_all(&mut *c).await.map_err(dberr(db))?;
    let mut out = Vec::new();
    let mut posts = Vec::new();
    for r in &rows {
        let f = || -> Result<Value, sqlx::Error> {
            let answered_by: Option<Uuid> = r.try_get(15)?;
            let runner: Option<Uuid> = r.try_get(13)?;
            Ok(json!({
                "id": r.try_get::<i64, _>(0)?,
                "team": r.try_get::<String, _>(1)?,
                "task": r.try_get::<i64, _>(2)?,
                "state": r.try_get::<String, _>(3)?,
                "leaseEpoch": r.try_get::<i64, _>(4)?,
                "attempt": r.try_get::<i64, _>(27)?,
                "askedAt": ts(r.try_get(5)?),
                "timeoutAt": ts(r.try_get(6)?),
                "answeredAt": ts(r.try_get(7)?),
                "closedAt": ts(r.try_get(9)?),
                "closeReason": r.try_get::<Option<String>, _>(10)?,
                "askedBy": {
                    "account": r.try_get::<Uuid, _>(11)?.to_string(),
                    "name": r.try_get::<String, _>(12)?,
                    "runner": runner.map(|u| u.to_string()),
                    "runnerName": r.try_get::<Option<String>, _>(14)?,
                },
                "answeredBy": match answered_by {
                    Some(u) => json!({
                        "account": u.to_string(),
                        "name": r.try_get::<Option<String>, _>(16)?,
                        "kind": r.try_get::<Option<String>, _>(8)?,
                    }),
                    None => Value::Null,
                },
                "question": post_of("question", r.try_get(17)?, r.try_get(18)?, r.try_get(19)?,
                    (r.try_get(20)?, r.try_get(21)?)),
                "answer": post_of("decision", r.try_get(22)?, r.try_get(23)?, r.try_get(24)?,
                    (r.try_get(25)?, r.try_get(26)?)),
            }))
        };
        out.push(f().map_err(dberr(db))?);
    }
    // The posts get their origin (author, computer, written by) as post lists do; MCP puts
    // each in its own envelope from it.
    for q in &mut out {
        for k in ["question", "answer"] {
            posts.push(q[k].take());
        }
    }
    let mut wrapped = json!({ "posts": posts });
    meta::decorate_posts(db, c, &mut wrapped).await?;
    let mut it = wrapped["posts"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default()
        .into_iter();
    for q in &mut out {
        for k in ["question", "answer"] {
            q[k] = it.next().unwrap_or(Value::Null);
        }
    }
    Ok(out)
}

enum QBind<'a> {
    Ids(&'a [i64]),
    Task(&'a str),
}

async fn view(db: &Db, c: &mut PgConnection, id: i64) -> R<Value> {
    let mut v = views(db, c, "WHERE q.id = ANY($1)", QBind::Ids(&[id])).await?;
    v.pop()
        .ok_or_else(|| not_found(format!("no question {id}")))
}

// ── Ask ──────────────────────────────────────────────────────────────────

/// `POST …/questions` (module notes). The answer: `action: "question"`, `question` (the
/// view), `task`, `from`, `to`, `expired`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    epoch: Option<i64>,
    text: &str,
    timeout: i64,
) -> R<(Value, Option<Audit>)> {
    let ops = &db.board;
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    // Fenced first: a stale or foreign worker learns nothing more about the task.
    let Some(attempt) = meta::check_epoch(db, c, &t, epoch, who.writer()).await? else {
        return Err(conflict(format!(
            "#{n} was claimed before attempts were recorded: it cannot take questions"
        )));
    };
    // A question left open by an attempt that ended (a read or a tick ended it; the sweeper
    // has not closed it yet) closes now, under this team's lock.
    let closed = close_stale(db, c, ctx.now, Some(team)).await?;
    let used: i64 =
        sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.task_questions WHERE attempt_id = $1"))
            .bind(attempt)
            .fetch_one(&mut *c)
            .await
            .map_err(dberr(db))?;
    if used >= MAX_PER_ATTEMPT {
        return Err(conflict(format!(
            "#{n}: this attempt has asked {used} questions, the most one attempt may ask ({MAX_PER_ATTEMPT})"
        )));
    }
    let open: Option<i64> = sqlx::query_scalar(
        &db.s("SELECT id FROM @@.task_questions WHERE task_uid = $1 AND state = 'open' FOR UPDATE"),
    )
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    if let Some(q) = open {
        return Err(conflict(format!(
            "#{n} already has an open question ({q}): wait for its answer or withdraw it"
        )));
    }
    if t.state != "claimed" {
        return Err(conflict(format!(
            "#{n} is {}: a question can be asked only while the task is claimed",
            t.state
        )));
    }
    let input = PostInput {
        team_name: None,
        author_id: who.actor.id.clone(),
        author_name: who.actor.name.clone(),
        author_cli: None,
        kind: "question".into(),
        text: text.to_string(),
        task: Some(n),
        root: false,
    };
    let post = board_store::atomically!(&mut *c, |c| ops.post(c, team, &input, sctx)).await?;
    meta::record_post(db, c, ctx, who.writer(), team, &post).await?;
    let post_uid = post.get("id").and_then(Value::as_str).unwrap_or("");
    let post_seq = post.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let runner = who.runner.unwrap_or_default();
    let id: i64 = sqlx::query_scalar(&db.s(
        "INSERT INTO @@.task_questions (task_uid, team, seq, attempt_id, lease_epoch, question_post_uid,
           question_post_seq, asked_by_account, asked_by_runner, asked_at, timeout_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10 + make_interval(secs => $11)) RETURNING id",
    ))
    .bind(&t.uid)
    .bind(team)
    .bind(n)
    .bind(attempt)
    .bind(t.lease_epoch)
    .bind(post_uid)
    .bind(post_seq)
    .bind(who.account)
    .bind(runner)
    .bind(ctx.now)
    .bind(timeout as f64)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    // Block through the store's own operation, fenced again by the same check (the lease is
    // kept: a blocked task is renewed by the tick like a claimed one).
    let op = TaskOpInput {
        op: "block".into(),
        task: Some(n),
        reason: Some(format!(
            "waiting for an answer to question {id} (post #{post_seq})"
        )),
        ..Default::default()
    };
    let ext = TaskExt {
        lease_epoch: epoch,
        ..Default::default()
    };
    let (v, _) = board::task_write(db, c, ctx, sctx, who, team, &op, &ext).await?;
    sqlx::query(&db.s("UPDATE @@.task_meta SET question_asked_at = $2 WHERE task_uid = $1"))
        .bind(&t.uid)
        .bind(ctx.now)
        .execute(&mut *c)
        .await
        .map_err(dberr(db))?;
    let mut out = json!({
        "action": "question", "from": v.get("from"), "to": v.get("to"),
        "question": view(db, c, id).await?, "expired": v.get("expired").cloned().unwrap_or(json!([])),
    });
    out[CLOSED_KEY] = json!(closed);
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    let audit = Audit {
        action: "board.task.question.ask".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "question": id, "post": post_seq,
                        "leaseEpoch": t.lease_epoch, "attempt": attempt, "timeoutSecs": timeout }),
    };
    Ok((out, Some(audit)))
}

// ── Answer ───────────────────────────────────────────────────────────────

/// The question row of a task, locked.
async fn locked_question(
    db: &Db,
    c: &mut PgConnection,
    t: &meta::Target,
    id: i64,
) -> R<(String, i64, i64)> {
    let row: Option<(String, i64, i64)> = sqlx::query_as(&db.s(
        "SELECT state, attempt_id, question_post_seq FROM @@.task_questions WHERE id = $1 AND task_uid = $2 FOR UPDATE",
    ))
    .bind(id)
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    row.ok_or_else(|| not_found(format!("#{}: no question {id}", t.seq)))
}

fn not_open(n: i64, id: i64, state: &str) -> BoardError {
    conflict(format!("#{n}: question {id} is {state}, not open"))
}

/// `POST …/questions/{id}/answer` (module notes). The answer: `action: "answer"`, `question`
/// (the view), `task`; `supervisionEnded` / `orphanFallback` when the answer ended a lease or
/// was made through the orphan fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn answer(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
    text: &str,
    epoch: Option<i64>,
) -> R<(Value, Option<Audit>)> {
    let ops = &db.board;
    let (team_uid, mut t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let me = who.account;
    // A lease that ran out but was not expired yet is expired first (as M3b's claims do), so
    // an answer never lands on an attempt nobody runs any more.
    let mut expired = Vec::new();
    let mut discarded = Vec::new();
    if matches!(t.state.as_str(), "claimed" | "blocked")
        && t.lease_until.is_some_and(|u| u < sctx.now)
    {
        board::expire_first(db, c, ctx, sctx, team, &mut expired, &mut discarded).await?;
        if let Some(again) = meta::load_target(db, c, &team_uid, n, ctx.now).await? {
            t = again;
        }
    }
    let closed = close_stale(db, c, ctx.now, Some(team)).await?;
    // The right first (a refusal writes nothing), then the supervision gate (M3c): a void
    // lease binds nobody; a live one excludes everybody but its holder (the decider by right
    // pre-empts one taken through the orphan fallback).
    let granted = meta::judge_answer(&t, me, who.lead_channel)?;
    let mut lease_ended = None;
    if meta::holder_ineligible(&t) {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "not_eligible").await?;
        t.supervisor = None;
    }
    let preempted = meta::supervision_gate(&t, me, epoch, "answer")?.is_some();
    let (state, _, qpost) = locked_question(db, c, &t, id).await?;
    if closed
        .iter()
        .any(|q| q.get("question").and_then(Value::as_i64) == Some(id))
    {
        // Its attempt ended in this request: keep the expiry and the closing, refuse.
        let mut out = json!({ "expired": expired });
        meta::note_discarded(&mut out, discarded);
        out[CLOSED_KEY] = json!(closed);
        out[board::CONFLICT_AFTER_COMMIT] = json!(format!(
            "#{n}: question {id} was closed: its attempt ended (the worker's lease ran out), nobody would receive the answer"
        ));
        return Ok((out, None));
    }
    if state != "open" {
        return Err(not_open(n, id, &state));
    }
    let asked_by: Option<Uuid> =
        sqlx::query_scalar(&db.s("SELECT asked_by_runner FROM @@.task_questions WHERE id = $1"))
            .bind(id)
            .fetch_optional(&mut *c)
            .await
            .map_err(dberr(db))?;
    if who.runner.is_some() && who.runner == asked_by {
        return Err(BoardError::forbidden(format!(
            "#{n}: the runner that asked question {id} cannot answer it"
        )));
    }
    if preempted {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "preempted").await?;
    }
    let input = PostInput {
        team_name: None,
        author_id: who.actor.id.clone(),
        author_name: who.actor.name.clone(),
        author_cli: None,
        kind: "decision".into(),
        text: text.to_string(),
        task: Some(n),
        root: false,
    };
    let post = board_store::atomically!(&mut *c, |c| ops.post(c, team, &input, sctx)).await?;
    meta::record_post(db, c, ctx, who.writer(), team, &post).await?;
    let post_uid = post.get("id").and_then(Value::as_str).unwrap_or("");
    let post_seq = post.get("seq").and_then(Value::as_i64).unwrap_or(0);
    // A person answers from a browser session; a token (a runner or a lead agent, MCP
    // included) is an agent.
    let kind = if who.runner.is_none() {
        "person"
    } else {
        "agent"
    };
    sqlx::query(&db.s(
        "UPDATE @@.task_questions SET state = 'answered', answer_post_uid = $2, answer_post_seq = $3,
           answered_by_account = $4, answered_by_kind = $5, answered_at = $6
         WHERE id = $1",
    ))
    .bind(id)
    .bind(post_uid)
    .bind(post_seq)
    .bind(me)
    .bind(kind)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    sqlx::query(&db.s("UPDATE @@.task_meta SET question_answered_at = $2 WHERE task_uid = $1"))
        .bind(&t.uid)
        .bind(ctx.now)
        .execute(&mut *c)
        .await
        .map_err(dberr(db))?;
    let mut out = json!({ "action": "answer", "question": view(db, c, id).await? });
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    if let Some(e) = task.get("expired").and_then(Value::as_array) {
        expired.extend(e.iter().cloned());
    }
    out["expired"] = json!(expired);
    meta::note_discarded(&mut out, discarded);
    out[CLOSED_KEY] = json!(closed);
    meta::note_lease_ended(&mut out, lease_ended);
    let mut detail = json!({ "team": team, "task": n, "question": id, "questionPost": qpost,
                             "post": post_seq, "kind": kind });
    if preempted {
        detail["supervisionPreempted"] = json!(true);
    }
    if granted.orphan {
        board::note_orphan(db, c, ctx, &t, "answer", &mut out).await?;
        detail["deciderFallback"] = json!("issuer_silent");
    }
    let audit = Audit {
        action: "board.task.question.answer".into(),
        target: format!("task:{team}#{n}"),
        detail,
    };
    Ok((out, Some(audit)))
}

// ── Withdraw ─────────────────────────────────────────────────────────────

/// `POST …/questions/{id}/withdraw` (`leaseEpoch`): the asking runner gives its open question
/// up; the task is unblocked through the store. The answer: `action: "withdraw"`, `question`,
/// `task`, `from`, `to`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn withdraw(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
    epoch: Option<i64>,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let attempt = meta::check_epoch(db, c, &t, epoch, who.writer()).await?;
    let (state, asked_in, _) = locked_question(db, c, &t, id).await?;
    if state != "open" {
        return Err(not_open(n, id, &state));
    }
    if attempt != Some(asked_in) {
        return Err(BoardError::Store(StoreError::LeaseLost(format!(
            "#{n}: question {id} was asked in another attempt"
        ))));
    }
    sqlx::query(&db.s(
        "UPDATE @@.task_questions SET state = 'withdrawn', closed_at = $2, close_reason = 'withdrawn' WHERE id = $1",
    ))
    .bind(id)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let mut out = json!({ "action": "withdraw", "from": t.state, "to": t.state });
    if t.state == "blocked" {
        let op = TaskOpInput {
            op: "unblock".into(),
            task: Some(n),
            reason: Some(format!("question {id} withdrawn")),
            ..Default::default()
        };
        let ext = TaskExt {
            lease_epoch: epoch,
            ..Default::default()
        };
        let (v, _) = board::task_write(db, c, ctx, sctx, who, team, &op, &ext).await?;
        out["to"] = v.get("to").cloned().unwrap_or(Value::Null);
    }
    out["question"] = view(db, c, id).await?;
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    let audit = Audit {
        action: "board.task.question.withdraw".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "question": id }),
    };
    Ok((out, Some(audit)))
}

// ── Reads ────────────────────────────────────────────────────────────────

/// `GET …/questions`: every question of a task, oldest first.
pub(crate) async fn of_task(db: &Db, c: &mut PgConnection, team: &str, seq: i64) -> R<Value> {
    let Some(uid) = meta::task_uid(db, c, team, seq).await? else {
        return Err(not_found(format!("no task #{seq} in team {team}")));
    };
    let list = views(
        db,
        c,
        "WHERE q.task_uid = $1 ORDER BY q.id",
        QBind::Task(&uid),
    )
    .await?;
    Ok(json!({ "team": team, "task": seq, "questions": list }))
}

/// `GET /v1/questions?waiting=me`: open questions the caller may answer now (the answer rule
/// and the supervision gate, as an answer would check them), every team homed here, oldest
/// first, after `after` (a question id). `next` is the cursor of the following page (null:
/// none).
pub(crate) async fn waiting(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    who: &Who,
    after: i64,
    limit: i64,
) -> R<Value> {
    let account = who.account;
    let rows: Vec<(i64, String, i64, Uuid)> = sqlx::query_as(&db.s(
        "SELECT q.id, t.team_uid, q.seq, q.asked_by_runner FROM @@.task_questions q
           JOIN @@.tasks t ON t.id = q.task_uid
           JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE q.state = 'open' AND q.id > $1 AND tm.home_host = $2 AND t.deleted_at IS NULL
         ORDER BY q.id LIMIT $3",
    ))
    .bind(after)
    .bind(BOARD_HOST)
    .bind(WAITING_SCAN)
    .fetch_all(&mut *c)
    .await
    .map_err(dberr(db))?;
    let scanned_all = (rows.len() as i64) < WAITING_SCAN;
    let mut ids = Vec::new();
    let mut last = after;
    for (id, team_uid, seq, asked_by) in &rows {
        if ids.len() as i64 >= limit {
            break;
        }
        last = *id;
        let Some(mut t) = meta::load_target(db, c, team_uid, *seq, now).await? else {
            continue;
        };
        if who.runner == Some(*asked_by)
            || meta::judge_answer(&t, account, who.lead_channel).is_err()
        {
            continue;
        }
        if meta::holder_ineligible(&t) {
            t.supervisor = None;
        }
        if meta::supervision_gate(&t, account, None, "answer").is_err() {
            continue;
        }
        ids.push(*id);
    }
    let more = !scanned_all || rows.last().is_some_and(|r| r.0 != last);
    let list = if ids.is_empty() {
        Vec::new()
    } else {
        views(
            db,
            c,
            "WHERE q.id = ANY($1) ORDER BY q.id",
            QBind::Ids(&ids),
        )
        .await?
    };
    Ok(json!({ "questions": list, "next": if more { json!(last) } else { Value::Null } }))
}

// ── Closing ──────────────────────────────────────────────────────────────

/// Close, as `withdrawn`, every open question (of `team`, or of every team) whose attempt has
/// ended (`attempt_ended`: released, expired, rescued, force-released, submitted, done,
/// failed) or whose task is no longer blocked (`unblocked`). Called at the end of every board
/// transaction and of the sweeper's, so an attempt never ends with its question left open.
/// Returns `{team, seq, question, reason}` for the `question.withdrawn` change rows.
pub(crate) async fn close_stale(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    team: Option<&str>,
) -> Result<Vec<Value>, StoreError> {
    let rows: Vec<(i64, String, i64, String)> = sqlx::query_as(&db.s(
        "UPDATE @@.task_questions q SET state = 'withdrawn', closed_at = $1, close_reason = s.why
         FROM (SELECT q2.id, CASE WHEN t.deleted_at IS NOT NULL THEN 'task_deleted' WHEN a.ended_at IS NOT NULL THEN 'attempt_ended' ELSE 'unblocked' END AS why
               FROM @@.task_questions q2
                 JOIN @@.task_attempts a ON a.id = q2.attempt_id
                 JOIN @@.tasks t ON t.id = q2.task_uid
               WHERE q2.state = 'open' AND ($2::text IS NULL OR q2.team = $2)
                 AND (a.ended_at IS NOT NULL OR t.state <> 'blocked' OR t.deleted_at IS NOT NULL)
               ORDER BY q2.id FOR UPDATE OF q2) s
         WHERE q.id = s.id
         RETURNING q.id, q.team, q.seq, q.close_reason",
    ))
    .bind(now)
    .bind(team)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(rows
        .into_iter()
        .map(|(id, team, seq, why)| json!({ "team": team, "seq": seq, "question": id, "reason": why }))
        .collect())
}

/// Change rows of questions closed on the way (ids only).
pub fn closed_changes(list: &[Value], kind: &str) -> Vec<NewChange> {
    list.iter()
        .filter_map(|q| {
            Some(NewChange {
                team: q.get("team").and_then(Value::as_str)?.to_string(),
                kind: kind.into(),
                task: q.get("seq").and_then(Value::as_i64),
                detail: json!({ "question": q.get("question"), "reason": q.get("reason") }),
                ..Default::default()
            })
        })
        .collect()
}

// ── Timeout (the sweeper) ────────────────────────────────────────────────

/// Open questions past their timeout: (id, team, seq).
pub(crate) async fn timed_out(db: &Db, after: i64) -> Result<Vec<(i64, String, i64)>, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    sqlx::query_as(&db.s("SELECT id, team, seq FROM @@.task_questions
         WHERE state = 'open' AND timeout_at < clock_timestamp() AND id > $2 ORDER BY id LIMIT $1"))
    .bind(EXPIRE_BATCH)
    .bind(after)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db.err(e))
}

/// Expire one question in its own transaction: mark it `expired`, release the task as its
/// holder (`question_timed_out`, never a failure), post a note naming the question. Rechecked
/// under the team and task locks. True when the question expired.
pub(crate) async fn expire_one(db: &Db, id: i64, team: &str, seq: i64) -> R<bool> {
    let ops = &db.board;
    let mut tx = db.pool.begin().await.map_err(dberr(db))?;
    let ctx = clock::Ctx::read(&mut tx, "sweeper")
        .await
        .map_err(dberr(db))?;
    let sctx = ctx.store_ctx(Some(BOARD_HOST.to_string()), "barycenter-sweeper");
    let c: &mut PgConnection = &mut tx;
    let target = match meta::lock_team(db, c, team).await? {
        Some(team_uid) => meta::load_target(db, c, &team_uid, seq, ctx.now).await?,
        None => None,
    };
    let Some(t) = target else {
        // The task (or its team) is gone: the question can never be answered; close it so it
        // does not come back every sweep.
        let gone: Option<i64> = sqlx::query_scalar(&db.s(
            "UPDATE @@.task_questions SET state = 'expired', closed_at = $2, close_reason = 'task_gone'
             WHERE id = $1 AND state = 'open' RETURNING id",
        ))
        .bind(id)
        .bind(ctx.now)
        .fetch_optional(&mut *c)
        .await
        .map_err(dberr(db))?;
        if gone.is_some() {
            let list = closed_changes(
                &[json!({ "team": team, "seq": seq, "question": id, "reason": "task_gone" })],
                "question.expired",
            );
            changes::record(db, c, &ctx, None, &list)
                .await
                .map_err(dberr(db))?;
        }
        tx.commit().await.map_err(dberr(db))?;
        return Ok(gone.is_some());
    };
    sqlx::query(&db.s("SELECT 1 FROM @@.tasks WHERE id = $1 FOR UPDATE"))
        .bind(&t.uid)
        .execute(&mut *c)
        .await
        .map_err(dberr(db))?;
    // (attempt, epoch, question post seq, minutes it waited)
    let row: Option<(i64, i64, i64, f64)> = sqlx::query_as(&db.s(
        "SELECT attempt_id, lease_epoch, question_post_seq, extract(epoch FROM timeout_at - asked_at)::float8 / 60
         FROM @@.task_questions WHERE id = $1 AND task_uid = $2 AND state = 'open' AND timeout_at < $3 FOR UPDATE",
    ))
    .bind(id)
    .bind(&t.uid)
    .bind(ctx.now)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let Some((attempt, epoch, qpost, minutes)) = row else {
        return Ok(false);
    };
    sqlx::query(&db.s(
        "UPDATE @@.task_questions SET state = 'expired', closed_at = $2, close_reason = 'timed_out' WHERE id = $1",
    ))
    .bind(id)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let holder: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(&db.s(
        "SELECT x.runner_uid, x.account_uid, a.nickname, r.name FROM @@.task_attempts x
           JOIN @@.accounts a ON a.uid = x.account_uid JOIN @@.runners r ON r.uid = x.runner_uid
         WHERE x.id = $1 AND x.ended_at IS NULL AND x.lease_epoch = $2",
    ))
    .bind(attempt)
    .bind(epoch)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let wait = format!("{} min", minutes.round() as i64);
    let mut list = Vec::new();
    let mut released = false;
    let mut discarded = Vec::new();
    if let Some((runner, account, nick, rname)) = holder {
        let actor = Actor {
            id: account.to_string(),
            name: Some(nick),
            cli: None,
            host: Some(rname),
            root: false,
            human: false,
        };
        let h = Held {
            task_uid: t.uid.clone(),
            team: team.to_string(),
            seq,
            epoch,
            attempt,
        };
        let note: String = format!(
            "question_timed_out: question {id} (post #{qpost}) had no answer within {wait}"
        )
        .chars()
        .take(MAX_REASON_CHARS)
        .collect();
        let out = board::release_as_holder(
            db,
            c,
            &ctx,
            &h,
            &actor,
            &runner.to_string(),
            "question_timed_out",
            &note,
        )
        .await?;
        list.extend(changes::expired_of(
            team,
            &json!({ "expired": out.expired }),
        ));
        discarded = out.discarded;
        released = out.released;
    }
    // The thread says what happened, naming the question (written by the server).
    let text = if released {
        format!("Question {id} (post #{qpost}) had no answer within {wait}: #{seq} was released and is open again.")
    } else {
        format!("Question {id} (post #{qpost}) had no answer within {wait}.")
    };
    let input = PostInput {
        team_name: None,
        author_id: "barycenter".into(),
        author_name: Some("Barycenter".into()),
        author_cli: None,
        kind: "note".into(),
        text,
        task: Some(seq),
        root: false,
    };
    let post = board_store::atomically!(&mut *c, |c| ops.post(c, team, &input, &sctx)).await?;
    let note_seq = post.get("seq").and_then(Value::as_i64);
    list.push(NewChange {
        team: team.to_string(),
        kind: "question.expired".into(),
        task: Some(seq),
        detail: json!({ "question": id, "post": qpost, "released": released, "note": note_seq }),
        ..Default::default()
    });
    if released {
        list.push(changes::ended(team, seq, "question_timed_out"));
    }
    list.push(NewChange {
        team: team.to_string(),
        kind: "post".into(),
        post: note_seq,
        task: Some(seq),
        ..Default::default()
    });
    let closed = close_stale(db, c, ctx.now, Some(team)).await?;
    list.extend(closed_changes(&closed, "question.withdrawn"));
    let closed = crate::approvals::close_stale(db, c, ctx.now, Some(team)).await?;
    list.extend(crate::approvals::closed_changes(
        &closed,
        "approval.withdrawn",
    ));
    list.extend(changes::discarded_of(&json!({ "discarded": discarded })));
    crate::accounts::audit(
        db,
        c,
        &ctx,
        crate::accounts::Actor::default(),
        "board.task.question.expire",
        &format!("task:{team}#{seq}"),
        json!({ "team": team, "task": seq, "question": id, "attempt": attempt,
                "leaseEpoch": epoch, "released": released, "reason": "question_timed_out" }),
    )
    .await
    .map_err(|e| match e {
        crate::accounts::Error::Db(e) => db_err(db, e),
        other => StoreError::Internal(format!("audit: {other:?}")),
    })?;
    changes::record(db, c, &ctx, None, &list)
        .await
        .map_err(dberr(db))?;
    tx.commit().await.map_err(dberr(db))?;
    Ok(true)
}

/// The sweeper's server-wide closing pass (stage M3d): open questions whose attempt ended, or
/// whose task is no longer blocked or is gone, wherever a read or a lease tick left them (they
/// never close questions). The change rows carry no actor.
/// Locks in the usual order (as `approvals::close_all`): the teams with something to close are
/// read without locks, then each team is closed in its own transaction under its team lock
/// (team row, then the question rows), like every other write.
pub(crate) async fn close_all(db: &Db) -> R<usize> {
    let teams: Vec<String> =
        sqlx::query_scalar(&db.s("SELECT DISTINCT q.team FROM @@.task_questions q
           JOIN @@.task_attempts a ON a.id = q.attempt_id
           JOIN @@.tasks t ON t.id = q.task_uid
         WHERE q.state = 'open'
           AND (a.ended_at IS NOT NULL OR t.state <> 'blocked' OR t.deleted_at IS NOT NULL)
         ORDER BY q.team LIMIT 200"))
        .fetch_all(&db.pool)
        .await
        .map_err(dberr(db))?;
    let mut n = 0;
    for team in teams {
        let mut tx = db.pool.begin().await.map_err(dberr(db))?;
        let ctx = clock::Ctx::read(&mut tx, "sweeper")
            .await
            .map_err(dberr(db))?;
        meta::lock_team(db, &mut tx, &team).await?;
        let closed = close_stale(db, &mut tx, ctx.now, Some(&team)).await?;
        if !closed.is_empty() {
            let list = closed_changes(&closed, "question.withdrawn");
            changes::record(db, &mut tx, &ctx, None, &list)
                .await
                .map_err(dberr(db))?;
        }
        tx.commit().await.map_err(dberr(db))?;
        n += closed.len();
    }
    Ok(n)
}
