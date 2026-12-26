//! Step S-R1 (M4l): the check round trip, inside the request's one transaction
//! (`board::once`), and the sweeper's expiry and closing. Rules: step S-R1 design notes (not in
//! this repository).
//!
//! - **Request** (`POST /v1/teams/{team}/tasks/{seq}/checks`, a runner with `leaseEpoch`): a
//!   fenced worker write (M3a's `check_epoch`) on a `bundle` task, naming a stored checkpoint
//!   artifact of this very attempt. One open check per attempt, at most [`MAX_PER_ATTEMPT`]
//!   per attempt, at most `[checks] issuer_open_max` open over all tasks of one issuer.
//! - **Claim** (`…/checks/{id}/claim`): a runner of the task's issuer account, once.
//! - **Result** (`…/checks/{id}/result`): only the runner that claimed it, while `running`.
//! - **Reads**: every member sees states and times; the output only the issuer's account and
//!   the runner that requested the check while its attempt is open ([`output_shown`]).
//! - **Closing**: open checks whose attempt ended close as `closed` at the end of every board
//!   write that may end an attempt and in the sweeper's pass; open checks past `expires_at`
//!   become `expired` (sweeper). A check never changes the task or counts as a failure.
//!
//! Lock order as everywhere: team row, task row, attempt and meta rows, check rows, then the
//! issuer's advisory lock.

use std::time::Duration;

use board_store::pg::PgConnection;
use board_store::StoreError;
use serde_json::{json, Value};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::board::{db_err, Audit, BoardError, Who};
use crate::board_meta as meta;
use crate::changes::{self, NewChange};
use crate::clock;
use crate::db::Db;
use crate::supervision::locked_target;

/// Most checks one attempt may request (every state counts).
pub const MAX_PER_ATTEMPT: i64 = 20;
/// Longest output a result may carry (characters; the client truncates and says so).
pub const MAX_OUTPUT_CHARS: usize = 16_000;
/// The states a result may set.
pub const RESULT_STATES: [&str; 4] = ["passed", "failed", "error", "refused"];
/// Key under which a job hands checks it closed or expired on the way to `board::once` (for
/// the change rows; removed before the answer is sent).
pub(crate) const CLOSED_KEY: &str = "__closedChecks";
/// Key of an internal answer that is committed (the check closed) and then answered as 409
/// `checkpoint_gone`. Never sent to a client.
pub(crate) const GONE_AFTER_COMMIT: &str = "__checkpointGoneAfterCommit";
/// Teams the sweeper looks at per pass.
const SWEEP_TEAMS: i64 = 200;

pub mod defaults {
    pub const CHECK_WAIT_SECS: u64 = 1800;
    pub const RUN_SECS: u64 = 1800;
    pub const ISSUER_OPEN_MAX: u32 = 50;
    pub const PAIR_OPEN_MAX: u32 = 5;
    pub const PAIR_DAILY_MAX: u32 = 100;
}

/// `[checks]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecksConfig {
    /// `check_wait_secs`: a requested check expires this long after its request.
    pub wait: Duration,
    /// `run_secs`: a claimed check expires this long after its claim.
    pub run: Duration,
    /// `issuer_open_max`: open checks over all tasks of one issuer account.
    pub issuer_open_max: u32,
    /// `pair_open_max`: open checks one executor account has with one issuer account.
    pub pair_open_max: u32,
    /// `pair_daily_max`: checks one executor account requested from one issuer account in the
    /// last 24 hours, whatever became of them.
    pub pair_daily_max: u32,
}

impl Default for ChecksConfig {
    fn default() -> Self {
        ChecksConfig {
            wait: Duration::from_secs(defaults::CHECK_WAIT_SECS),
            run: Duration::from_secs(defaults::RUN_SECS),
            issuer_open_max: defaults::ISSUER_OPEN_MAX,
            pair_open_max: defaults::PAIR_OPEN_MAX,
            pair_daily_max: defaults::PAIR_DAILY_MAX,
        }
    }
}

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

/// A result body, checked by the handler before the transaction.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub state: String,
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
    pub duration_ms: i64,
}

/// Check a result body: a result state, output within [`MAX_OUTPUT_CHARS`] and the board text
/// rules (the output is text from code the issuer did not write), a duration not below 0.
pub fn check_outcome(o: &Outcome) -> Result<(), String> {
    if !RESULT_STATES.contains(&o.state.as_str()) {
        return Err(format!(
            "state must be one of {} (got {:?})",
            RESULT_STATES.join(", "),
            o.state
        ));
    }
    let n = o.output.chars().count();
    if n > MAX_OUTPUT_CHARS {
        return Err(format!(
            "output is {n} characters, more than {MAX_OUTPUT_CHARS}: truncate it and set truncated"
        ));
    }
    crate::board_text::check("output", &o.output)?;
    if o.duration_ms < 0 {
        return Err("durationMs must be 0 or more".into());
    }
    Ok(())
}

/// Whether `who` may read a check's output: any runner or session of the issuer's account
/// (the output came from its computer), and the runner that requested it while its lease is
/// still valid (`lease_valid`: the fencing test of `check_epoch` plus a lease that has not run
/// out). Nobody else (other members, a later attempt's runner, a non-issuer decider).
pub fn output_shown(
    who_account: Uuid,
    who_runner: Option<Uuid>,
    issuer: Uuid,
    requested_by: Uuid,
    lease_valid: bool,
) -> bool {
    who_account == issuer || (lease_valid && who_runner == Some(requested_by))
}

// ── Views ────────────────────────────────────────────────────────────────

const VIEW_SQL: &str = "SELECT k.id, k.team, k.seq, k.attempt_id, k.lease_epoch, k.checkpoint_id, k.state,
   k.requested_at, k.expires_at, k.requested_by_account, ra.nickname, k.requested_by_runner, rr.name,
   k.claimed_at, k.claimed_by_account, ca.nickname, k.claimed_by_runner, cr.name,
   k.finished_at, k.exit_code, k.duration_ms, k.truncated, k.output, k.close_reason, k.issuer_uid,
   (x.ended_at IS NULL AND m.lease_epoch = k.lease_epoch AND t.deleted_at IS NULL
    AND t.state IN ('claimed','blocked') AND t.owner_id = k.requested_by_account::text
    AND x.runner_uid = k.requested_by_runner AND t.lease_until IS NOT NULL AND t.lease_until > $3)
    AS lease_valid
 FROM @@.task_checks k
 JOIN @@.task_attempts x ON x.id = k.attempt_id
 JOIN @@.task_meta m ON m.task_uid = k.task_uid
 JOIN @@.tasks t ON t.id = k.task_uid
 JOIN @@.accounts ra ON ra.uid = k.requested_by_account
 LEFT JOIN @@.runners rr ON rr.uid = k.requested_by_runner
 LEFT JOIN @@.accounts ca ON ca.uid = k.claimed_by_account
 LEFT JOIN @@.runners cr ON cr.uid = k.claimed_by_runner";

fn ts(v: Option<OffsetDateTime>) -> Value {
    json!(v.map(|t| clock::rfc3339_us(&t)))
}

fn view_of(r: &sqlx::postgres::PgRow, who: &Who) -> Result<Value, sqlx::Error> {
    let issuer: Uuid = r.try_get(24)?;
    let requested_by: Uuid = r.try_get(11)?;
    let shown = output_shown(
        who.account,
        who.runner,
        issuer,
        requested_by,
        r.try_get::<bool, _>(25)?,
    );
    let claimed: Option<Uuid> = r.try_get(14)?;
    let claimed_runner: Option<Uuid> = r.try_get(16)?;
    Ok(json!({
        "id": r.try_get::<i64, _>(0)?,
        "team": r.try_get::<String, _>(1)?,
        "task": r.try_get::<i64, _>(2)?,
        "attempt": r.try_get::<i64, _>(3)?,
        "leaseEpoch": r.try_get::<i64, _>(4)?,
        "checkpoint": r.try_get::<Uuid, _>(5)?.simple().to_string(),
        "state": r.try_get::<String, _>(6)?,
        "requestedAt": ts(r.try_get(7)?),
        "expiresAt": ts(r.try_get(8)?),
        "requestedBy": {
            "account": r.try_get::<Uuid, _>(9)?.to_string(),
            "name": r.try_get::<String, _>(10)?,
            "runner": requested_by.to_string(),
            "runnerName": r.try_get::<Option<String>, _>(12)?,
        },
        "claimedAt": ts(r.try_get(13)?),
        "claimedBy": match claimed {
            Some(a) => json!({
                "account": a.to_string(),
                "name": r.try_get::<Option<String>, _>(15)?,
                "runner": claimed_runner.map(|u| u.to_string()),
                "runnerName": r.try_get::<Option<String>, _>(17)?,
            }),
            None => Value::Null,
        },
        "finishedAt": ts(r.try_get(18)?),
        "exitCode": r.try_get::<Option<i32>, _>(19)?,
        "durationMs": r.try_get::<Option<i64>, _>(20)?,
        "truncated": r.try_get::<bool, _>(21)?,
        "outputShown": shown,
        "output": if shown { json!(r.try_get::<Option<String>, _>(22)?) } else { Value::Null },
        "closeReason": r.try_get::<Option<String>, _>(23)?,
    }))
}

async fn views(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    now: OffsetDateTime,
    task_uid: &str,
    id: Option<i64>,
) -> R<Vec<Value>> {
    let sql = db.s(&format!(
        "{VIEW_SQL} WHERE k.task_uid = $1 AND ($2::bigint IS NULL OR k.id = $2) ORDER BY k.id"
    ));
    let rows = sqlx::query(&sql)
        .bind(task_uid)
        .bind(id)
        .bind(clock::us_to_ms(clock::epoch_us(&now)))
        .fetch_all(&mut *c)
        .await
        .map_err(dberr(db))?;
    rows.iter()
        .map(|r| view_of(r, who).map_err(dberr(db)))
        .collect()
}

async fn view(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    now: OffsetDateTime,
    task_uid: &str,
    id: i64,
) -> R<Value> {
    let mut v = views(db, c, who, now, task_uid, Some(id)).await?;
    v.pop().ok_or_else(|| not_found(format!("no check {id}")))
}

// ── Request ──────────────────────────────────────────────────────────────

/// `POST …/checks` (module notes). The answer: `action: "check"`, `check` (the view).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    epoch: Option<i64>,
    checkpoint: &str,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    // Fenced first: a stale or foreign worker learns nothing more about the task.
    let Some(attempt) = meta::check_epoch(db, c, &t, epoch, who.writer()).await? else {
        return Err(conflict(format!(
            "#{n} was claimed before attempts were recorded: it cannot take checks"
        )));
    };
    if t.workspace.as_deref() != Some("bundle") {
        return Err(BoardError::Check(
            "not_bundle",
            format!("#{n} is not a bundle task: checks run only on bundle checkpoints"),
        ));
    }
    let Some(issuer) = t.issuer else {
        // Only a task with neither a meta row nor a known creator (none since stage M1e).
        return Err(conflict(format!("#{n} has no issuer account")));
    };
    if issuer == who.account {
        return Err(BoardError::Check(
            "own_attempt",
            format!("#{n} is your own account's task: run its checks yourself"),
        ));
    }
    let art = Uuid::parse_str(checkpoint.trim()).ok();
    let ok: bool = match art {
        Some(id) => sqlx::query_scalar(&db.s(
            "SELECT EXISTS (SELECT 1 FROM @@.artifacts WHERE id = $1 AND task_uid = $2 AND kind = 'checkpoint'
               AND attempt_id = $3 AND state = 'stored')",
        ))
        .bind(id)
        .bind(&t.uid)
        .bind(attempt)
        .fetch_one(&mut *c)
        .await
        .map_err(dberr(db))?,
        None => false,
    };
    let Some(art) = art.filter(|_| ok) else {
        return Err(BoardError::Check(
            "not_checkpoint",
            format!("#{n}: checkpoint must name a stored checkpoint artifact of this attempt"),
        ));
    };
    // This attempt's check whose time ran out (the sweeper has not reached it) expires now.
    let expired = expire(db, c, ctx.now, team, Some(attempt)).await?;
    let open: Option<i64> = sqlx::query_scalar(&db.s(
        "SELECT id FROM @@.task_checks WHERE attempt_id = $1 AND state IN ('requested','running') FOR UPDATE",
    ))
    .bind(attempt)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    if let Some(k) = open {
        return Err(BoardError::Check(
            "check_open",
            format!("#{n} already has an open check ({k}): wait for its result"),
        ));
    }
    let used: i64 =
        sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.task_checks WHERE attempt_id = $1"))
            .bind(attempt)
            .fetch_one(&mut *c)
            .await
            .map_err(dberr(db))?;
    if used >= MAX_PER_ATTEMPT {
        return Err(BoardError::Check(
            "check_limit",
            format!("#{n}: this attempt has requested {used} checks, the most one attempt may ({MAX_PER_ATTEMPT})"),
        ));
    }
    // The issuer's gate row, written before anything is counted: two requests for one issuer
    // take turns on it. Under READ COMMITTED the counts below are new statements, so they see
    // what the other request committed; under REPEATABLE READ or SERIALIZABLE the update of a
    // row another transaction changed since this one's snapshot fails with a serialization
    // error (40001), which the board retries as `busy` with a fresh snapshot. Every request
    // writes the row, so no committed request is ever missed. Closings never write it: a
    // stale snapshot can only count a check that just closed, never miss a new one.
    sqlx::query(&db.s(
        "INSERT INTO @@.check_gates (issuer_uid, requests, last_request_at) VALUES ($1, 1, $2)
         ON CONFLICT (issuer_uid) DO UPDATE SET requests = @@.check_gates.requests + 1, last_request_at = $2",
    ))
    .bind(issuer)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    // Open checks count until they are marked expired or closed (their container may still run).
    let (queued, pair_open, pair_day): (i64, i64, i64) = sqlx::query_as(&db.s(
        "SELECT count(*) FILTER (WHERE state IN ('requested','running')),
                count(*) FILTER (WHERE state IN ('requested','running') AND requested_by_account = $2),
                count(*) FILTER (WHERE requested_by_account = $2 AND requested_at > $3 - interval '24 hours')
         FROM @@.task_checks
         WHERE issuer_uid = $1
           AND (state IN ('requested','running') OR requested_at > $3 - interval '24 hours')",
    ))
    .bind(issuer)
    .bind(who.account)
    .bind(ctx.now)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    let cfg = &db.checks;
    let max = i64::from(cfg.pair_open_max);
    if pair_open >= max {
        return Err(BoardError::Check(
            "check_pair_open",
            format!("#{n}: your account already has {pair_open} open checks with this task's issuer, the most ({max}): wait for one to finish"),
        ));
    }
    let max = i64::from(cfg.pair_daily_max);
    if pair_day >= max {
        return Err(BoardError::Check(
            "check_pair_daily",
            format!("#{n}: your account requested {pair_day} checks from this task's issuer in the last 24 hours, the most ({max}): try again later"),
        ));
    }
    let max = i64::from(cfg.issuer_open_max);
    if queued >= max {
        return Err(BoardError::Check(
            "check_queue_full",
            format!("#{n}: the task's issuer already has {queued} open checks, the most ({max}): try again later"),
        ));
    }
    let runner = who.runner.unwrap_or_default();
    let id: i64 = sqlx::query_scalar(&db.s(
        "INSERT INTO @@.task_checks (task_uid, team, seq, attempt_id, lease_epoch, checkpoint_id, issuer_uid,
           requested_by_account, requested_by_runner, state, requested_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'requested', $10, $10 + make_interval(secs => $11))
         RETURNING id",
    ))
    .bind(&t.uid)
    .bind(team)
    .bind(n)
    .bind(attempt)
    .bind(t.lease_epoch)
    .bind(art)
    .bind(issuer)
    .bind(who.account)
    .bind(runner)
    .bind(ctx.now)
    .bind(db.checks.wait.as_secs_f64())
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    let mut out =
        json!({ "action": "check", "check": view(db, c, who, ctx.now, &t.uid, id).await? });
    out[CLOSED_KEY] = json!(expired);
    let audit = Audit {
        action: "board.task.check.request".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "check": id, "attempt": attempt,
                        "leaseEpoch": t.lease_epoch, "checkpoint": art.simple().to_string() }),
    };
    Ok((out, Some(audit)))
}

// ── Claim and result ─────────────────────────────────────────────────────

/// The check row of a task, locked: (state, attempt ended, past its time, claiming runner).
async fn locked_check(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    t: &meta::Target,
    id: i64,
) -> R<(String, bool, bool, Option<Uuid>, bool)> {
    let row: Option<(String, bool, bool, Option<Uuid>, bool)> = sqlx::query_as(&db.s(
        "SELECT k.state, x.ended_at IS NOT NULL, k.expires_at <= $3, k.claimed_by_runner,
           EXISTS (SELECT 1 FROM @@.artifacts a WHERE a.id = k.checkpoint_id AND a.state = 'stored')
         FROM @@.task_checks k JOIN @@.task_attempts x ON x.id = k.attempt_id
         WHERE k.id = $1 AND k.task_uid = $2 FOR UPDATE OF k",
    ))
    .bind(id)
    .bind(&t.uid)
    .bind(now)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    row.ok_or_else(|| not_found(format!("#{}: no check {id}", t.seq)))
}

/// Refuse a check that is not in `want`, or whose time ran out or whose attempt ended (the
/// sweeper has not marked it yet).
fn still(n: i64, id: i64, state: &str, ended: bool, late: bool, want: &str) -> R<()> {
    if state != want {
        return Err(conflict(format!("#{n}: check {id} is {state}, not {want}")));
    }
    if ended {
        return Err(conflict(format!(
            "#{n}: check {id} is closed: the attempt that requested it has ended"
        )));
    }
    if late {
        return Err(conflict(format!(
            "#{n}: check {id} has expired: nobody ran it within its time"
        )));
    }
    Ok(())
}

/// `POST …/checks/{id}/claim`: a runner of the task's issuer account takes a requested check.
pub(crate) async fn claim(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let Some(runner) = who.runner else {
        return Err(BoardError::forbidden(
            "claiming a check needs a computer token of the task's issuer account",
        ));
    };
    if t.issuer != Some(who.account) {
        return Err(BoardError::forbidden(format!(
            "#{n}: only a runner of the task's issuer account claims its checks"
        )));
    }
    let (state, ended, late, _, stored) = locked_check(db, c, ctx.now, &t, id).await?;
    still(n, id, &state, ended, late, "requested")?;
    if !stored {
        // The checkpoint is no longer stored (removed behind the store's back, or its task's
        // retention ran): nobody can ever run this check. It closes now, and the claim is
        // refused after the commit with its own code.
        sqlx::query(&db.s(
            "UPDATE @@.task_checks SET state = 'closed', finished_at = $2, close_reason = 'checkpoint_gone'
             WHERE id = $1",
        ))
        .bind(id)
        .bind(ctx.now)
        .execute(&mut *c)
        .await
        .map_err(dberr(db))?;
        let mut out = json!({});
        out[CLOSED_KEY] = json!([{ "team": team, "seq": n, "check": id, "state": "closed",
                                   "reason": "checkpoint_gone" }]);
        out[GONE_AFTER_COMMIT] = json!(format!(
            "#{n}: check {id} is closed: its checkpoint is no longer stored"
        ));
        return Ok((out, None));
    }
    // A claimed check gets its own time to run, from the claim.
    sqlx::query(&db.s(
        "UPDATE @@.task_checks SET state = 'running', claimed_by_account = $2, claimed_by_runner = $3,
           claimed_at = $4, expires_at = $4 + make_interval(secs => $5) WHERE id = $1",
    ))
    .bind(id)
    .bind(who.account)
    .bind(runner)
    .bind(ctx.now)
    .bind(db.checks.run.as_secs_f64())
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let out = json!({ "action": "claim", "check": view(db, c, who, ctx.now, &t.uid, id).await? });
    let audit = Audit {
        action: "board.task.check.claim".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "check": id }),
    };
    Ok((out, Some(audit)))
}

/// `POST …/checks/{id}/result`: the runner that claimed a running check posts its outcome.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn result(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
    o: &Outcome,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let (state, ended, late, claimer, _) = locked_check(db, c, ctx.now, &t, id).await?;
    if who.runner.is_none() || claimer != who.runner || t.issuer != Some(who.account) {
        return Err(BoardError::forbidden(format!(
            "#{n}: only the runner that claimed check {id} posts its result"
        )));
    }
    still(n, id, &state, ended, late, "running")?;
    sqlx::query(&db.s(
        "UPDATE @@.task_checks SET state = $2, exit_code = $3, output = $4, truncated = $5,
           duration_ms = $6, finished_at = $7 WHERE id = $1",
    ))
    .bind(id)
    .bind(&o.state)
    .bind(o.exit_code)
    .bind(&o.output)
    .bind(o.truncated)
    .bind(o.duration_ms)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let out = json!({ "action": "result", "check": view(db, c, who, ctx.now, &t.uid, id).await? });
    // The audit row keeps the outcome's numbers, never the output.
    let audit = Audit {
        action: "board.task.check.result".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "check": id, "state": o.state,
                        "exitCode": o.exit_code, "durationMs": o.duration_ms,
                        "truncated": o.truncated }),
    };
    Ok((out, Some(audit)))
}

// ── Reads ────────────────────────────────────────────────────────────────

/// `GET …/checks` (`id` None) and `GET …/checks/{id}`.
pub(crate) async fn of_task(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    team: &str,
    seq: i64,
    id: Option<i64>,
    now: OffsetDateTime,
) -> R<Value> {
    let Some(uid) = meta::task_uid(db, c, team, seq).await? else {
        return Err(not_found(format!("no task #{seq} in team {team}")));
    };
    let mut list = views(db, c, who, now, &uid, id).await?;
    Ok(match id {
        None => json!({ "team": team, "task": seq, "checks": list }),
        Some(k) => {
            let check = list
                .pop()
                .ok_or_else(|| not_found(format!("#{seq}: no check {k}")))?;
            json!({ "team": team, "task": seq, "check": check })
        }
    })
}

// ── Closing and expiry ───────────────────────────────────────────────────

/// Close, as `closed`, every open check (of `team`, or of every team) whose attempt has ended
/// or whose task is gone. Called at the end of every board write that may end an attempt and
/// in the sweeper's pass. Returns `{team, seq, check, state, reason}` for the change rows.
pub(crate) async fn close_stale(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    team: Option<&str>,
) -> Result<Vec<Value>, StoreError> {
    let rows: Vec<(i64, String, i64, String)> = sqlx::query_as(&db.s(
        "UPDATE @@.task_checks k SET state = 'closed', finished_at = $1, close_reason = s.why
         FROM (SELECT k2.id, CASE WHEN t.deleted_at IS NOT NULL THEN 'task_deleted' ELSE 'attempt_ended' END AS why
               FROM @@.task_checks k2
                 JOIN @@.task_attempts a ON a.id = k2.attempt_id
                 JOIN @@.tasks t ON t.id = k2.task_uid
               WHERE k2.state IN ('requested','running') AND ($2::text IS NULL OR k2.team = $2)
                 AND (a.ended_at IS NOT NULL OR t.deleted_at IS NOT NULL)
               ORDER BY k2.id FOR UPDATE OF k2) s
         WHERE k.id = s.id
         RETURNING k.id, k.team, k.seq, k.close_reason",
    ))
    .bind(now)
    .bind(team)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(rows
        .into_iter()
        .map(|(id, team, seq, why)| json!({ "team": team, "seq": seq, "check": id, "state": "closed", "reason": why }))
        .collect())
}

/// Mark open checks of `team` (only `attempt`'s, when given) past their time `expired`.
async fn expire(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    team: &str,
    attempt: Option<i64>,
) -> Result<Vec<Value>, StoreError> {
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(&db.s(
        "UPDATE @@.task_checks SET state = 'expired', finished_at = $1, close_reason = 'timed_out'
         WHERE id IN (SELECT id FROM @@.task_checks WHERE team = $2 AND state IN ('requested','running')
                        AND expires_at <= $1 AND ($3::bigint IS NULL OR attempt_id = $3)
                      ORDER BY id FOR UPDATE)
         RETURNING id, team, seq",
    ))
    .bind(now)
    .bind(team)
    .bind(attempt)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(rows
        .into_iter()
        .map(|(id, team, seq)| json!({ "team": team, "seq": seq, "check": id, "state": "expired", "reason": "timed_out" }))
        .collect())
}

/// `check.done` change rows of checks closed or expired on the way (ids and states only).
pub fn closed_changes(list: &[Value]) -> Vec<NewChange> {
    list.iter()
        .filter_map(|k| {
            Some(NewChange {
                team: k.get("team").and_then(Value::as_str)?.to_string(),
                kind: "check.done".into(),
                task: k.get("seq").and_then(Value::as_i64),
                state: k.get("state").and_then(Value::as_str).map(String::from),
                detail: json!({ "check": k.get("check"), "state": k.get("state"),
                                "reason": k.get("reason") }),
                ..Default::default()
            })
        })
        .collect()
}

/// Output retention (run by the artifact cleanup): the output of checks whose task became done,
/// failed or cancelled more than `keep_days` ago, or whose task is gone, is cleared (state,
/// exit code and timings stay). Returns how many outputs were cleared (one bounded batch).
pub(crate) async fn clear_old_output(db: &Db, keep_days: u64) -> Result<u64, String> {
    let done = sqlx::query(&db.s("UPDATE @@.task_checks SET output = NULL
         WHERE id IN (
           SELECT k.id FROM @@.task_checks k
             LEFT JOIN @@.task_meta m ON m.task_uid = k.task_uid
             LEFT JOIN @@.tasks t ON t.id = k.task_uid
           WHERE k.output IS NOT NULL
             AND ((m.finalized_at IS NOT NULL AND t.state IN ('done','failed','cancelled')
                   AND m.finalized_at < clock_timestamp() - make_interval(days => $1))
                  OR t.id IS NULL OR t.deleted_at IS NOT NULL)
           ORDER BY k.id LIMIT $2)"))
    .bind(i32::try_from(keep_days).unwrap_or(i32::MAX))
    .bind(crate::artifacts::CLEANUP_BATCH)
    .execute(&db.pool)
    .await
    .map_err(|e| db.err(e))?;
    Ok(done.rows_affected())
}

/// What the sweeper's check pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub closed: usize,
    pub expired: usize,
}

/// The sweeper's pass: per team with something to do (read without locks), one transaction
/// under the team lock that closes the checks of ended attempts, then expires those past
/// their time. The change rows carry no actor.
pub(crate) async fn sweep(db: &Db) -> R<Swept> {
    let teams: Vec<String> = sqlx::query_scalar(&db.s(
        "SELECT DISTINCT k.team FROM @@.task_checks k
           JOIN @@.task_attempts a ON a.id = k.attempt_id
           JOIN @@.tasks t ON t.id = k.task_uid
         WHERE k.state IN ('requested','running')
           AND (a.ended_at IS NOT NULL OR t.deleted_at IS NOT NULL OR k.expires_at <= clock_timestamp())
         ORDER BY k.team LIMIT $1",
    ))
    .bind(SWEEP_TEAMS)
    .fetch_all(&db.pool)
    .await
    .map_err(dberr(db))?;
    let mut s = Swept::default();
    for team in teams {
        let one =
            crate::board::retry_busy(crate::board::MAX_ATTEMPTS, |_| sweep_team(db, &team)).await;
        match one {
            Ok((closed, expired)) => {
                s.closed += closed;
                s.expired += expired;
            }
            Err(e) => tracing::warn!(team, error = ?e, "sweeper: check pass failed"),
        }
    }
    Ok(s)
}

async fn sweep_team(db: &Db, team: &str) -> R<(usize, usize)> {
    let mut tx = db.pool.begin().await.map_err(dberr(db))?;
    let ctx = clock::Ctx::read(&mut tx, "sweeper")
        .await
        .map_err(dberr(db))?;
    if meta::lock_team(db, &mut tx, team).await?.is_none() {
        return Ok((0, 0));
    }
    let closed = close_stale(db, &mut tx, ctx.now, Some(team)).await?;
    let expired = expire(db, &mut tx, ctx.now, team, None).await?;
    let mut list = closed_changes(&closed);
    list.extend(closed_changes(&expired));
    if !list.is_empty() {
        changes::record(db, &mut tx, &ctx, None, &list)
            .await
            .map_err(dberr(db))?;
    }
    tx.commit().await.map_err(dberr(db))?;
    Ok((closed.len(), expired.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(state: &str, output: &str) -> Outcome {
        Outcome {
            state: state.into(),
            exit_code: Some(0),
            output: output.into(),
            truncated: false,
            duration_ms: 5,
        }
    }

    #[test]
    fn a_result_takes_only_result_states_and_board_text_within_the_cap() {
        for s in RESULT_STATES {
            assert!(check_outcome(&outcome(s, "ok\n\tdone")).is_ok(), "{s}");
        }
        for s in ["requested", "running", "expired", "closed", "PASSED", ""] {
            assert!(check_outcome(&outcome(s, "")).is_err(), "{s}");
        }
        let full = "é".repeat(MAX_OUTPUT_CHARS);
        assert!(check_outcome(&outcome("passed", &full)).is_ok());
        let over = format!("{full}x");
        assert!(check_outcome(&outcome("passed", &over))
            .unwrap_err()
            .contains("truncate"));
        for bad in [
            "\u{1b}[31mred",
            "a\rb",
            "\u{202e}gnp.exe",
            "tag\u{e0041}",
            "\u{85}",
        ] {
            let e = check_outcome(&outcome("failed", bad)).unwrap_err();
            assert!(e.starts_with("output contains"), "{bad:?}: {e}");
        }
        let mut o = outcome("error", "");
        o.duration_ms = -1;
        assert!(check_outcome(&o).is_err());
    }

    #[test]
    fn output_goes_to_the_issuer_and_the_requesting_runner_of_an_open_attempt_only() {
        let (issuer, executor, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (rx, ry) = (Uuid::new_v4(), Uuid::new_v4());
        // The issuer's account: any runner, or a session, attempt open or not.
        assert!(output_shown(issuer, None, issuer, rx, false));
        assert!(output_shown(issuer, Some(ry), issuer, rx, true));
        // The requesting runner while its attempt is open, not after.
        assert!(output_shown(executor, Some(rx), issuer, rx, true));
        assert!(!output_shown(executor, Some(rx), issuer, rx, false));
        // The executor's other runner or session, and any other member: never.
        assert!(!output_shown(executor, Some(ry), issuer, rx, true));
        assert!(!output_shown(executor, None, issuer, rx, true));
        assert!(!output_shown(other, Some(ry), issuer, rx, true));
    }
}
