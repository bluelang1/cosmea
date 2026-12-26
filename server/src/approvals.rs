//! Stage M3g: a worker's requests for one action its permission profile refused, and their
//! decisions, inside the request's one transaction (`board::once`), and the sweeper's expiry.
//! Rules: stage M3g design notes (not in this repository). The sibling of `questions.rs` (stage
//! M3d): same fencing, same blocking, same closing when the attempt ends, same "waiting for me".
//!
//! - **Request** (`POST /v1/teams/{team}/tasks/{seq}/approvals`, a runner with `leaseEpoch`):
//!   a fenced worker write. **The server computes the risk class from the rule id** with the
//!   closed table [`RISK_TABLE`]; an unknown rule is 422 `invalid`, a never-approvable one 422
//!   `not_requestable`. The summary is the runner's normalised, masked action: stored as data,
//!   one line, no control or bidirectional characters, no credential, at most 320 bytes. One
//!   open request per task, at most 5 per attempt. The task is blocked through the store's
//!   `block` (the lease is kept, as for a question).
//! - **Decide** (`POST /v1/approvals/{id}/decide`): low risk, an account that may answer the
//!   task's questions (M3d's rule and M3c's supervision gate; never the runner that asked, nor
//!   the issuer working its own task when that task names another lead as its decider);
//!   high risk, only a person's browser session (CSRF checked by the session extractor): any
//!   token is 403 `person_required`. Deciding does not unblock or run anything: the runner
//!   reads the decision and acts.
//! - **Foreign attempts** (stage M4d notes, not in this repository): a request from an attempt
//!   whose runner's account is not the task's issuer (`task_attempts.is_foreign`) is refused
//!   at creation (422 `foreign_attempt`): the action would run on the runner's computer while
//!   the task's decider sits on the issuer's side. A foreign request that exists anyway (made
//!   before M4d) is never approved by anybody (403 `foreign_attempt`); it may be denied by
//!   today's rights or by the asking account itself (never its asking runner), and it expires.
//!   `waiting=me` (and so the `/approvals` page and MCP `approval_list`) never lists it.
//! - **Withdraw**: the asking runner, fenced; the task is unblocked through the store.
//! - **Closing**: an open request whose attempt ended, or whose task is no longer blocked or is
//!   gone, is closed as `withdrawn` by [`close_stale`] wherever questions are closed.
//! - **Expiry**: the sweeper marks an open request past `expires_at` as `expired` and nothing
//!   else: the task is not released (the runner treats it as "denied by timeout" and carries on;
//!   a dead runner's task is rescued by M3a's sweeper like any blocked task).
//!
//! Lock order as everywhere: team row, task row, attempt row, meta row, request row, account.

use board_store::pg::PgConnection;
use board_store::{StoreError, TaskOpInput};
use serde_json::{json, Value};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::board::{self, db_err, Audit, BoardError, Who, BOARD_HOST};
use crate::board_meta::{self as meta, TaskExt};
use crate::board_text;
use crate::changes::{self, NewChange};
use crate::clock;
use crate::db::Db;
use crate::supervision::{locked_target, shown};

/// A request nobody decides expires after this long (seconds; the runner's `answer_wait`).
pub const DEFAULT_TIMEOUT_SECS: i64 = 1800;
/// The shortest and longest `timeoutSecs` a request may set (as questions).
pub const MIN_TIMEOUT_SECS: i64 = 60;
pub const MAX_TIMEOUT_SECS: i64 = 86_400;
/// Most requests one attempt may make (withdrawn ones included; as questions).
pub const MAX_PER_ATTEMPT: i64 = 5;
/// The action summary's longest form (the client's `MAX_SUMMARY_BYTES`).
pub const MAX_SUMMARY_BYTES: usize = 320;
/// A decision's reason.
pub const MAX_REASON_CHARS: usize = 500;
/// Open requests the sweeper reads per page, and most pages per sweep.
pub const EXPIRE_BATCH: i64 = 200;
pub const EXPIRE_PAGES: usize = 10;
/// `GET /v1/approvals?waiting=me`: default and largest page.
pub const WAITING_PAGE: i64 = 50;
pub const WAITING_PAGE_MAX: i64 = 200;
const WAITING_SCAN: i64 = 500;
/// Key under which a job hands requests it closed on the way to `board::once`.
pub(crate) const CLOSED_KEY: &str = "__closedApprovals";

/// The tools whose calls the runner's hook judges by path or command (client
/// `runner/profile.rs`, `decide`): the only ones a request may name.
pub const TOOLS: [&str; 10] = [
    "Bash",
    "Read",
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "NotebookRead",
    "LS",
    "Glob",
    "Grep",
];

/// What a rule's refusal may become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Any eligible decider (a lead agent or a person).
    Low,
    /// A person in the browser only.
    High,
    /// Never: refused before it is posted (422 `not_requestable`).
    Never,
}

/// The closed risk table, by rule id: every rule of the client's `profile::RULES`, classified
/// explicitly (a unit test pins it against the client's list). An id not here is refused.
pub const RISK_TABLE: [(&str, Class); 19] = [
    // The never-approvable list.
    ("never.push", Class::Never),
    ("never.delete_outside", Class::Never),
    ("never.credentials", Class::Never),
    ("never.outside_service", Class::Never),
    ("never.sudo", Class::Never),
    ("never.payment", Class::Never),
    ("never.production", Class::Never),
    // A command inside the worktree that the repository's list does not name.
    ("profile.command_not_allowed", Class::Low),
    // Files outside the worktree, the worktree's .git, git itself, interpreters, the
    // environment, shell syntax that can reach any of them, a shell where none is configured.
    ("profile.outside_worktree", Class::High),
    ("profile.git_dir", Class::High),
    ("profile.git", Class::High),
    ("profile.interpreter", Class::High),
    ("profile.env_assignment", Class::High),
    ("profile.shell_syntax", Class::High),
    ("profile.no_shell", Class::High),
    // Not a single action an allow-once entry can name, or not the hook's refusal at all.
    ("profile.tool_not_allowed", Class::Never),
    ("profile.sandbox_off", Class::Never),
    ("product.rule", Class::Never),
    ("runner.workspace_tampered", Class::Never),
];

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

// ── Checks without the database ──────────────────────────────────────────

/// The risk class of a rule id (`low` / `high`), or the refusal.
pub fn risk_of(rule: &str) -> Result<&'static str, BoardError> {
    match RISK_TABLE.iter().find(|(id, _)| *id == rule).map(|r| r.1) {
        Some(Class::Low) => Ok("low"),
        Some(Class::High) => Ok("high"),
        Some(Class::Never) => Err(BoardError::NotRequestable(format!(
            "rule {rule} can never be approved: the worker must do without this action"
        ))),
        None => Err(BoardError::invalid(
            "rule is not a known permission rule id",
        )),
    }
}

/// Characters refused in a summary, a reason and a tool beyond the board's own rules (review
/// of M3g): every Unicode format character (category Cf: zero-width spaces and joiners, the
/// BOM, the soft hyphen, invisible operators, …), the line and paragraph separators, the
/// Hangul fillers, and whitespace other than ASCII (no-break and wide spaces). They hide text
/// from the person reading it (or a token prefix from the credential check). Look-alike
/// letters from other scripts cannot be refused here.
pub fn invisible(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
            | 0x3164
            | 0x115F
            | 0x1160
            | 0xFFA0
    ) || (c.is_whitespace() && !c.is_ascii())
}

fn check_visible(field: &str, text: &str) -> Result<(), String> {
    match text.chars().find(|c| invisible(*c)) {
        Some(c) => Err(format!(
            "{field} contains an invisible or separator character (U+{:04X}): send plain visible text",
            c as u32
        )),
        None => Ok(()),
    }
}

/// `tool`: one of [`TOOLS`].
pub fn check_tool(tool: &str) -> Result<(), String> {
    check_visible("tool", tool)?;
    if TOOLS.contains(&tool) {
        Ok(())
    } else {
        Err(format!("tool must be one of {}", TOOLS.join(", ")))
    }
}

/// The rules only a shell command can break (the client's `decide_shell`): their requests
/// must name `Bash`. The path rules (`profile.outside_worktree`, `profile.git_dir`) come from
/// file tools and from a shell command's path arguments alike.
pub const SHELL_RULES: [&str; 6] = [
    "profile.command_not_allowed",
    "profile.interpreter",
    "profile.env_assignment",
    "profile.shell_syntax",
    "profile.no_shell",
    "profile.git",
];

/// The tool fits the rule (review of M3g): a shell rule needs `Bash`.
pub fn check_tool_for(rule: &str, tool: &str) -> Result<(), String> {
    if SHELL_RULES.contains(&rule) && tool != "Bash" {
        return Err(format!(
            "rule {rule} refuses shell commands only: tool must be Bash"
        ));
    }
    Ok(())
}

/// The summary: the runner's normalised, masked action, kept as data. One line of printable
/// text (no control, bidirectional or tag characters, no line break or tab), non-empty, at
/// most [`MAX_SUMMARY_BYTES`] bytes, no credential.
pub fn check_summary(summary: &str) -> Result<(), String> {
    board_text::check("summary", summary)?;
    check_visible("summary", summary)?;
    if summary.trim().is_empty() {
        return Err("summary is required".into());
    }
    if summary.contains('\n') || summary.contains('\t') {
        return Err("summary is one line (no line breaks or tabs)".into());
    }
    if summary.len() > MAX_SUMMARY_BYTES {
        return Err(format!(
            "summary is too long (max {MAX_SUMMARY_BYTES} bytes)"
        ));
    }
    meta::check_secret_text("summary", summary)
}

/// `actionHash`: 64 lowercase hex digits (SHA-256 of the runner's normalised action).
pub fn check_hash(h: &str) -> Result<(), String> {
    if h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err("actionHash must be 64 lowercase hex digits (SHA-256)".into())
    }
}

/// A decision's optional reason: board text, at most [`MAX_REASON_CHARS`].
pub fn check_reason(r: Option<&str>) -> Result<Option<String>, String> {
    let Some(r) = r else { return Ok(None) };
    board_text::check("reason", r)?;
    check_visible("reason", r)?;
    if r.chars().count() > MAX_REASON_CHARS {
        return Err(format!(
            "reason is too long (max {MAX_REASON_CHARS} characters)"
        ));
    }
    Ok((!r.trim().is_empty()).then(|| r.to_string()))
}

/// Check a request's `timeoutSecs` (None: the default).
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
    "SELECT a.id, a.team, a.seq, a.state, a.risk, a.tool, a.rule, a.action_summary,
   a.action_hash, a.lease_epoch, a.attempt_id, a.requested_at, a.expires_at, a.decided_at,
   a.decided_by_kind, a.reason, a.closed_at, a.close_reason,
   a.account_uid, ra.nickname, a.runner_uid, rr.name, a.decided_by_account, da.nickname, t.title
 FROM @@.approval_requests a
 JOIN @@.accounts ra ON ra.uid = a.account_uid
 LEFT JOIN @@.runners rr ON rr.uid = a.runner_uid
 LEFT JOIN @@.accounts da ON da.uid = a.decided_by_account
 LEFT JOIN @@.tasks t ON t.id = a.task_uid";

fn ts(v: Option<OffsetDateTime>) -> Value {
    json!(v.map(|t| clock::rfc3339_us(&t)))
}

/// Requests as every answer shows them: ids, states, the rule and risk, the exact summary
/// (data written by the runner), times, nicknames (never an email).
/// The runner that may see a request's `actionHash`: the caller's runner when it calls
/// straight (not through MCP). Everybody else gets views without it (review of M3g).
pub(crate) fn hash_viewer(who: &Who) -> Option<Uuid> {
    who.runner.filter(|_| !who.lead_channel)
}

async fn views(
    db: &Db,
    c: &mut PgConnection,
    filter: &str,
    ids: &[i64],
    task: &str,
    viewer: Option<Uuid>,
) -> R<Vec<Value>> {
    let sql = db.s(&format!("{VIEW_SQL} {filter}"));
    let q = sqlx::query(&sql);
    let q = if task.is_empty() {
        q.bind(ids.to_vec())
    } else {
        q.bind(task.to_string())
    };
    let rows = q.fetch_all(&mut *c).await.map_err(dberr(db))?;
    let mut out = Vec::new();
    for r in &rows {
        let f = || -> Result<Value, sqlx::Error> {
            let decided_by: Option<Uuid> = r.try_get(22)?;
            let asker: Uuid = r.try_get(20)?;
            let mut v = json!({
                "id": r.try_get::<i64, _>(0)?,
                "team": r.try_get::<String, _>(1)?,
                "task": r.try_get::<i64, _>(2)?,
                "taskTitle": r.try_get::<Option<String>, _>(24)?,
                "state": r.try_get::<String, _>(3)?,
                "risk": r.try_get::<String, _>(4)?,
                "tool": r.try_get::<String, _>(5)?,
                "rule": r.try_get::<String, _>(6)?,
                "summary": r.try_get::<String, _>(7)?,
                "actionHash": r.try_get::<String, _>(8)?,
                "leaseEpoch": r.try_get::<i64, _>(9)?,
                "attempt": r.try_get::<i64, _>(10)?,
                "requestedAt": ts(r.try_get(11)?),
                "expiresAt": ts(r.try_get(12)?),
                "decidedAt": ts(r.try_get(13)?),
                "reason": r.try_get::<Option<String>, _>(15)?,
                "closedAt": ts(r.try_get(16)?),
                "closeReason": r.try_get::<Option<String>, _>(17)?,
                "requestedBy": {
                    "account": r.try_get::<Uuid, _>(18)?.to_string(),
                    "name": r.try_get::<String, _>(19)?,
                    "runner": r.try_get::<Uuid, _>(20)?.to_string(),
                    "runnerName": r.try_get::<Option<String>, _>(21)?,
                },
                "decidedBy": match decided_by {
                    Some(u) => json!({
                        "account": u.to_string(),
                        "name": r.try_get::<Option<String>, _>(23)?,
                        "kind": r.try_get::<Option<String>, _>(14)?,
                    }),
                    None => Value::Null,
                },
            });
            if viewer != Some(asker) {
                if let Some(o) = v.as_object_mut() {
                    o.remove("actionHash");
                }
            }
            Ok(v)
        };
        out.push(f().map_err(dberr(db))?);
    }
    Ok(out)
}

async fn view(db: &Db, c: &mut PgConnection, id: i64, viewer: Option<Uuid>) -> R<Value> {
    let mut v = views(db, c, "WHERE a.id = ANY($1)", &[id], "", viewer).await?;
    v.pop()
        .ok_or_else(|| not_found(format!("no approval request {id}")))
}

/// The team and task number of a request homed on this server (no lock: the decide route
/// learns which team to lock; the job checks again under the locks).
pub(crate) async fn locate(db: &Db, id: i64) -> R<(String, i64)> {
    let row: Option<(String, i64)> =
        sqlx::query_as(&db.s("SELECT a.team, a.seq FROM @@.approval_requests a
           JOIN @@.tasks t ON t.id = a.task_uid JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE a.id = $1 AND tm.home_host = $2"))
        .bind(id)
        .bind(BOARD_HOST)
        .fetch_optional(&db.pool)
        .await
        .map_err(dberr(db))?;
    row.ok_or_else(|| not_found(format!("no approval request {id}")))
}

// ── Request ──────────────────────────────────────────────────────────────

/// What a runner asks for.
#[derive(Debug, Clone)]
pub struct Ask {
    pub epoch: Option<i64>,
    pub tool: String,
    pub rule: String,
    pub risk: &'static str,
    pub summary: String,
    pub hash: String,
    pub timeout: i64,
}

/// `POST …/approvals` (module notes). The answer: `action: "approval"`, `approval` (the view),
/// `task`, `from`, `to`, `expired`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    a: &Ask,
) -> R<(Value, Option<Audit>)> {
    let (_, t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    // Fenced first: a stale or foreign worker learns nothing more about the task.
    let Some(attempt) = meta::check_epoch(db, c, &t, a.epoch, who.writer()).await? else {
        return Err(conflict(format!(
            "#{n} was claimed before attempts were recorded: it cannot take approval requests"
        )));
    };
    // Stage M4d: never for another account's task. The decider is on the issuer's side, the
    // action would run on this runner's computer.
    if attempt_is_foreign(db, c, attempt).await? {
        return Err(BoardError::ForeignAttempt(format!(
            "#{n} is another account's task: its worker cannot ask for approvals (the action would run on this computer and be decided by the task's issuer); do without the action"
        )));
    }
    let closed = close_stale(db, c, ctx.now, Some(team)).await?;
    let used: i64 = sqlx::query_scalar(
        &db.s("SELECT count(*) FROM @@.approval_requests WHERE attempt_id = $1"),
    )
    .bind(attempt)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    if used >= MAX_PER_ATTEMPT {
        return Err(conflict(format!(
            "#{n}: this attempt has made {used} approval requests, the most one attempt may make ({MAX_PER_ATTEMPT})"
        )));
    }
    let open: Option<i64> = sqlx::query_scalar(&db.s(
        "SELECT id FROM @@.approval_requests WHERE task_uid = $1 AND state = 'open' FOR UPDATE",
    ))
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    if let Some(o) = open {
        return Err(conflict(format!(
            "#{n} already has an open approval request ({o}): wait for its decision or withdraw it"
        )));
    }
    if t.state != "claimed" {
        return Err(conflict(format!(
            "#{n} is {}: an approval can be requested only while the task is claimed",
            t.state
        )));
    }
    let runner = who.runner.unwrap_or_default();
    let id: i64 = sqlx::query_scalar(&db.s(
        "INSERT INTO @@.approval_requests (task_uid, team, seq, attempt_id, lease_epoch, runner_uid,
           account_uid, tool, rule, risk, action_summary, action_hash, requested_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13 + make_interval(secs => $14))
         RETURNING id",
    ))
    .bind(&t.uid)
    .bind(team)
    .bind(n)
    .bind(attempt)
    .bind(t.lease_epoch)
    .bind(runner)
    .bind(who.account)
    .bind(&a.tool)
    .bind(&a.rule)
    .bind(a.risk)
    .bind(&a.summary)
    .bind(&a.hash)
    .bind(ctx.now)
    .bind(a.timeout as f64)
    .fetch_one(&mut *c)
    .await
    .map_err(dberr(db))?;
    // Block through the store's own operation, fenced again (the lease is kept: the tick
    // renews blocked tasks). The reason names the request, never its summary.
    let op = TaskOpInput {
        op: "block".into(),
        task: Some(n),
        reason: Some(format!(
            "waiting for a decision on approval request {id} ({} risk)",
            a.risk
        )),
        ..Default::default()
    };
    let ext = TaskExt {
        lease_epoch: a.epoch,
        ..Default::default()
    };
    let (v, _) = board::task_write(db, c, ctx, sctx, who, team, &op, &ext).await?;
    let mut out = json!({
        "action": "approval", "from": v.get("from"), "to": v.get("to"),
        "approval": view(db, c, id, hash_viewer(who)).await?, "expired": v.get("expired").cloned().unwrap_or(json!([])),
    });
    out[CLOSED_KEY] = json!(closed);
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    let audit = Audit {
        action: "board.task.approval.request".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "approval": id, "risk": a.risk, "rule": a.rule,
                        "tool": a.tool, "leaseEpoch": t.lease_epoch, "attempt": attempt,
                        "timeoutSecs": a.timeout }),
    };
    Ok((out, Some(audit)))
}

/// Stage M4d: the attempt's `is_foreign` (set at claim, or by v17 for older attempts).
async fn attempt_is_foreign(db: &Db, c: &mut PgConnection, attempt: i64) -> R<bool> {
    let f: Option<bool> =
        sqlx::query_scalar(&db.s("SELECT is_foreign FROM @@.task_attempts WHERE id = $1"))
            .bind(attempt)
            .fetch_optional(&mut *c)
            .await
            .map_err(dberr(db))?;
    Ok(f.unwrap_or(false))
}

// ── Decide ───────────────────────────────────────────────────────────────

/// A request row, locked.
struct Locked {
    state: String,
    risk: String,
    attempt: i64,
    runner: Uuid,
    /// The account that asked (the runner's account).
    account: Uuid,
    out_of_time: bool,
    /// Stage M4d: its attempt is foreign.
    foreign: bool,
}

/// The request row of a task, locked (the attempt row is only read: its flag never changes).
async fn locked_request(
    db: &Db,
    c: &mut PgConnection,
    t: &meta::Target,
    id: i64,
    now: OffsetDateTime,
) -> R<Locked> {
    type Row = (String, String, i64, Uuid, Uuid, bool, bool);
    let row: Option<Row> = sqlx::query_as(&db.s(
        "SELECT q.state, q.risk, q.attempt_id, q.runner_uid, q.account_uid, q.expires_at <= $3,
           coalesce((SELECT a.is_foreign FROM @@.task_attempts a WHERE a.id = q.attempt_id), false)
         FROM @@.approval_requests q
         WHERE q.id = $1 AND q.task_uid = $2 FOR UPDATE OF q",
    ))
    .bind(id)
    .bind(&t.uid)
    .bind(now)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let (state, risk, attempt, runner, account, out_of_time, foreign) =
        row.ok_or_else(|| not_found(format!("#{}: no approval request {id}", t.seq)))?;
    Ok(Locked {
        state,
        risk,
        attempt,
        runner,
        account,
        out_of_time,
        foreign,
    })
}

/// Who may decide a request of risk `risk` on task `t` (module notes). The decider; the account
/// doing the work only when it is the issuer, still decides the task and calls through a session
/// or MCP ([`meta::Target::issuer_decides_own`]: unlike an answer, a decision is the named
/// lead's when the task names one); and for `high` a person's browser session only.
pub fn judge(t: &meta::Target, who: &Who, risk: &str) -> R<meta::Granted> {
    if risk == "high" && who.runner.is_some() {
        return Err(BoardError::PersonRequired(format!(
            "#{}: a high-risk approval is decided only by a person signed in on the web (/approvals), never through a token",
            t.seq
        )));
    }
    if t.owner_is(who.account) && !t.issuer_decides_own(who.account, who.lead_channel) {
        return Err(BoardError::forbidden(format!(
            "#{}: your account is doing this work: it cannot approve its own worker's request",
            t.seq
        )));
    }
    let granted = meta::judge_answer(t, who.account, who.lead_channel).map_err(|e| match e {
        StoreError::Forbidden(_) => BoardError::forbidden(format!(
            "#{}: only its decider ({}) can decide its approval requests",
            t.seq,
            t.describe_decider()
        )),
        other => BoardError::Store(other),
    })?;
    // Decided (review of M3g): the orphan fallback never applies to approvals, for any risk
    // and either decision. A request expires in 30 minutes; only the decider (or the issuer
    // exception) decides it.
    if granted.orphan {
        return Err(BoardError::forbidden(format!(
            "#{}: only its decider ({}) can decide its approval requests, even while the issuer is silent",
            t.seq,
            t.describe_decider()
        )));
    }
    Ok(granted)
}

/// Stage M4d: who may decide a request whose attempt is foreign. Approve: nobody (403
/// `foreign_attempt`). Deny: today's rights ([`judge`]), or the account that asked (its
/// action would have run on its own computer): a person's session, or for a low-risk request
/// also one of its tokens (never the asking runner, checked by the caller). True when the
/// caller decides as that account (it does not pass the issuer side's supervision gate).
pub fn judge_foreign(
    t: &meta::Target,
    who: &Who,
    risk: &str,
    asker: Uuid,
    approve: bool,
    id: i64,
) -> R<(meta::Granted, bool)> {
    if approve {
        return Err(BoardError::ForeignApproval(format!(
            "#{}: approval request {id} came from another account's computer working this task: nobody approves it (its action would run on that computer); it can only be denied, or it expires",
            t.seq
        )));
    }
    if who.account != asker {
        return judge(t, who, risk).map(|g| (g, false));
    }
    if risk == "high" && who.runner.is_some() {
        return Err(BoardError::PersonRequired(format!(
            "#{}: a high-risk approval is decided only by a person signed in on the web, never through a token",
            t.seq
        )));
    }
    Ok((meta::Granted::default(), true))
}

/// `POST /v1/approvals/{id}/decide` (module notes). The answer: `action: "decide"`,
/// `approval` (the view), `task`; `supervisionEnded` / `orphanFallback` as answers have them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn decide(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    seq: i64,
    id: i64,
    approve: bool,
    reason: Option<&str>,
    epoch: Option<i64>,
) -> R<(Value, Option<Audit>)> {
    let (team_uid, mut t) = locked_target(db, c, ctx, team, seq).await?;
    let n = t.seq;
    let me = who.account;
    // A lease that ran out but was not expired yet is expired first, so a decision never lands
    // on an attempt nobody runs any more (as answers).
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
    let Locked {
        state,
        risk,
        runner: asked_by,
        account: asker,
        out_of_time,
        foreign,
        ..
    } = locked_request(db, c, &t, id, ctx.now).await?;
    // The right first (a refusal writes nothing), then the supervision gate (M3c).
    let (granted, as_asker) = if foreign {
        judge_foreign(&t, who, &risk, asker, approve, id)?
    } else {
        (judge(&t, who, &risk)?, false)
    };
    if who.runner == Some(asked_by) {
        return Err(BoardError::forbidden(format!(
            "#{n}: the runner that asked for approval request {id} cannot decide it"
        )));
    }
    let mut lease_ended = None;
    if meta::holder_ineligible(&t) {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "not_eligible").await?;
        t.supervisor = None;
    }
    // The account that asked denying its own computer's action is not the issuer side's
    // decision: the supervision lease does not bind it (stage M4d).
    let preempted = !as_asker && meta::supervision_gate(&t, me, epoch, "decide")?.is_some();
    if closed
        .iter()
        .any(|q| q.get("approval").and_then(Value::as_i64) == Some(id))
    {
        // Its attempt ended in this request: keep the expiry and the closing, refuse.
        let mut out = json!({ "expired": expired });
        meta::note_discarded(&mut out, discarded);
        out[CLOSED_KEY] = json!(closed);
        out[board::CONFLICT_AFTER_COMMIT] = json!(format!(
            "#{n}: approval request {id} was closed: its attempt ended (the worker's lease ran out)"
        ));
        return Ok((out, None));
    }
    if state != "open" {
        return Err(conflict(format!(
            "#{n}: approval request {id} is {state}, not open"
        )));
    }
    if out_of_time {
        return Err(conflict(format!(
            "#{n}: approval request {id} has expired (the worker was told it is denied)"
        )));
    }
    if preempted {
        lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "preempted").await?;
    }
    // A person decides from a browser session; a token (a lead agent, MCP included) is an agent.
    let kind = if who.runner.is_none() {
        "person"
    } else {
        "agent"
    };
    let decision = if approve { "approved" } else { "denied" };
    sqlx::query(&db.s(
        "UPDATE @@.approval_requests SET state = $2, decided_by_account = $3, decided_by_kind = $4,
           decided_at = $5, reason = $6
         WHERE id = $1",
    ))
    .bind(id)
    .bind(decision)
    .bind(me)
    .bind(kind)
    .bind(ctx.now)
    .bind(reason)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let mut out =
        json!({ "action": "decide", "approval": view(db, c, id, hash_viewer(who)).await? });
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    if let Some(e) = task.get("expired").and_then(Value::as_array) {
        expired.extend(e.iter().cloned());
    }
    out["expired"] = json!(expired);
    meta::note_discarded(&mut out, discarded);
    out[CLOSED_KEY] = json!(closed);
    meta::note_lease_ended(&mut out, lease_ended);
    let mut detail = json!({ "team": team, "task": n, "approval": id, "risk": risk,
                             "decision": decision, "kind": kind });
    if preempted {
        detail["supervisionPreempted"] = json!(true);
    }
    if granted.orphan {
        board::note_orphan(db, c, ctx, &t, "decide", &mut out).await?;
        detail["deciderFallback"] = json!("issuer_silent");
    }
    if foreign {
        detail["foreignAttempt"] = json!(true);
        if as_asker {
            detail["byAskingAccount"] = json!(true);
        }
    }
    let audit = Audit {
        action: "board.task.approval.decide".into(),
        target: format!("task:{team}#{n}"),
        detail,
    };
    Ok((out, Some(audit)))
}

// ── Withdraw ─────────────────────────────────────────────────────────────

/// `POST …/approvals/{id}/withdraw` (`leaseEpoch`): the asking runner gives its open request
/// up; the task is unblocked through the store.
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
    let Locked {
        state,
        risk,
        attempt: asked_in,
        ..
    } = locked_request(db, c, &t, id, ctx.now).await?;
    if state != "open" {
        return Err(conflict(format!(
            "#{n}: approval request {id} is {state}, not open"
        )));
    }
    if attempt != Some(asked_in) {
        return Err(BoardError::Store(StoreError::LeaseLost(format!(
            "#{n}: approval request {id} was made in another attempt"
        ))));
    }
    sqlx::query(&db.s(
        "UPDATE @@.approval_requests SET state = 'withdrawn', closed_at = $2, close_reason = 'withdrawn' WHERE id = $1",
    ))
    .bind(id)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(dberr(db))?;
    let mut out = json!({ "action": "withdraw", "from": t.state, "to": t.state, "risk": risk });
    if t.state == "blocked" {
        let op = TaskOpInput {
            op: "unblock".into(),
            task: Some(n),
            reason: Some(format!("approval request {id} withdrawn")),
            ..Default::default()
        };
        let ext = TaskExt {
            lease_epoch: epoch,
            ..Default::default()
        };
        let (v, _) = board::task_write(db, c, ctx, sctx, who, team, &op, &ext).await?;
        out["to"] = v.get("to").cloned().unwrap_or(Value::Null);
    }
    out["approval"] = view(db, c, id, hash_viewer(who)).await?;
    let mut task = shown(db, c, ctx, sctx, team, n).await?;
    out["task"] = task["task"].take();
    let audit = Audit {
        action: "board.task.approval.withdraw".into(),
        target: format!("task:{team}#{n}"),
        detail: json!({ "team": team, "task": n, "approval": id }),
    };
    Ok((out, Some(audit)))
}

// ── Reads ────────────────────────────────────────────────────────────────

/// `GET …/approvals`: every request of a task, oldest first.
pub(crate) async fn of_task(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    team: &str,
    seq: i64,
) -> R<Value> {
    let Some(uid) = meta::task_uid(db, c, team, seq).await? else {
        return Err(not_found(format!("no task #{seq} in team {team}")));
    };
    let list = views(
        db,
        c,
        "WHERE a.task_uid = $1 ORDER BY a.id",
        &[],
        &uid,
        hash_viewer(who),
    )
    .await?;
    Ok(json!({ "team": team, "task": seq, "approvals": list }))
}

/// `GET /v1/approvals?waiting=me`: open requests the caller may decide now, or (a token
/// caller) could decide but for their risk: those come with `decidable: false`. Every team
/// homed here, oldest first, after `after`; `next` is the following page's cursor.
pub(crate) async fn waiting(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    who: &Who,
    after: i64,
    limit: i64,
) -> R<Value> {
    let account = who.account;
    // Stage M4d: a request from a foreign attempt is never listed (nobody may approve it).
    let rows: Vec<(i64, String, i64, Uuid, String, bool)> = sqlx::query_as(&db.s(
        "SELECT a.id, t.team_uid, a.seq, a.runner_uid, a.risk, coalesce(ta.is_foreign, false)
         FROM @@.approval_requests a
           JOIN @@.tasks t ON t.id = a.task_uid
           JOIN @@.teams tm ON tm.uid = t.team_uid
           LEFT JOIN @@.task_attempts ta ON ta.id = a.attempt_id
         WHERE a.state = 'open' AND a.expires_at > $4 AND a.id > $1 AND tm.home_host = $2
           AND t.deleted_at IS NULL
         ORDER BY a.id LIMIT $3",
    ))
    .bind(after)
    .bind(BOARD_HOST)
    .bind(WAITING_SCAN)
    .bind(now)
    .fetch_all(&mut *c)
    .await
    .map_err(dberr(db))?;
    let scanned_all = (rows.len() as i64) < WAITING_SCAN;
    let mut ids = Vec::new();
    let mut last = after;
    for (id, team_uid, seq, asked_by, risk, foreign) in &rows {
        if ids.len() as i64 >= limit {
            break;
        }
        last = *id;
        if *foreign {
            continue;
        }
        let Some(mut t) = meta::load_target(db, c, team_uid, *seq, now).await? else {
            continue;
        };
        // Judged as low risk: a high one is listed for a token too, with `decidable: false`.
        if who.runner == Some(*asked_by) || judge(&t, who, "low").is_err() {
            continue;
        }
        if meta::holder_ineligible(&t) {
            t.supervisor = None;
        }
        if meta::supervision_gate(&t, account, None, "decide").is_err() {
            continue;
        }
        ids.push((*id, !(risk == "high" && who.runner.is_some())));
    }
    let more = !scanned_all || rows.last().is_some_and(|r| r.0 != last);
    let mut list = if ids.is_empty() {
        Vec::new()
    } else {
        let only: Vec<i64> = ids.iter().map(|x| x.0).collect();
        views(
            db,
            c,
            "WHERE a.id = ANY($1) ORDER BY a.id",
            &only,
            "",
            hash_viewer(who),
        )
        .await?
    };
    for v in &mut list {
        let id = v.get("id").and_then(Value::as_i64);
        let ok = ids.iter().any(|x| Some(x.0) == id && x.1);
        v["decidable"] = json!(ok);
    }
    Ok(json!({ "approvals": list, "next": if more { json!(last) } else { Value::Null } }))
}

// ── Closing ──────────────────────────────────────────────────────────────

/// Close, as `withdrawn`, every open request (of `team`, or of every team) whose attempt has
/// ended (`attempt_ended`), whose task is no longer blocked (`unblocked`) or is deleted
/// (`task_deleted`). Called wherever questions are closed (M3d's `close_stale`). Returns
/// `{team, seq, approval, risk, reason}` for the `approval.withdrawn` change rows.
pub(crate) async fn close_stale(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    team: Option<&str>,
) -> Result<Vec<Value>, StoreError> {
    let rows: Vec<(i64, String, i64, String, String)> = sqlx::query_as(&db.s(
        "UPDATE @@.approval_requests q SET state = 'withdrawn', closed_at = $1, close_reason = s.why
         FROM (SELECT q2.id, CASE WHEN t.deleted_at IS NOT NULL THEN 'task_deleted' WHEN a.ended_at IS NOT NULL THEN 'attempt_ended' ELSE 'unblocked' END AS why
               FROM @@.approval_requests q2
                 JOIN @@.task_attempts a ON a.id = q2.attempt_id
                 JOIN @@.tasks t ON t.id = q2.task_uid
               WHERE q2.state = 'open' AND ($2::text IS NULL OR q2.team = $2)
                 AND (a.ended_at IS NOT NULL OR t.state <> 'blocked' OR t.deleted_at IS NOT NULL)
               ORDER BY q2.id FOR UPDATE OF q2) s
         WHERE q.id = s.id
         RETURNING q.id, q.team, q.seq, q.risk, q.close_reason",
    ))
    .bind(now)
    .bind(team)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(rows
        .into_iter()
        .map(|(id, team, seq, risk, why)| {
            json!({ "team": team, "seq": seq, "approval": id, "risk": risk, "reason": why })
        })
        .collect())
}

/// Change rows of requests closed on the way (ids and risk only).
pub fn closed_changes(list: &[Value], kind: &str) -> Vec<NewChange> {
    list.iter()
        .filter_map(|q| {
            Some(NewChange {
                team: q.get("team").and_then(Value::as_str)?.to_string(),
                kind: kind.into(),
                task: q.get("seq").and_then(Value::as_i64),
                detail: json!({ "approval": q.get("approval"), "risk": q.get("risk"),
                                "reason": q.get("reason") }),
                ..Default::default()
            })
        })
        .collect()
}

// ── Expiry (the sweeper) ─────────────────────────────────────────────────

/// Open requests past their expiry: ids after `after`, oldest first.
pub(crate) async fn timed_out(db: &Db, after: i64) -> Result<Vec<i64>, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    sqlx::query_scalar(&db.s(
        "SELECT id FROM @@.approval_requests
         WHERE state = 'open' AND expires_at <= clock_timestamp() AND id > $2 ORDER BY id LIMIT $1",
    ))
    .bind(EXPIRE_BATCH)
    .bind(after)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db.err(e))
}

/// Expire one request in its own transaction: mark it `expired` (`timed_out`) and record
/// `approval.expired`. Nothing else: the task is not released or unblocked (decided: the
/// runner treats the expiry as "denied by timeout" and carries on without the action; if the
/// runner is gone, M3a's rescue opens the task like any blocked one). Rechecked under the team
/// and task locks. True when the request expired.
pub(crate) async fn expire_one(db: &Db, id: i64) -> R<bool> {
    let mut tx = db.pool.begin().await.map_err(dberr(db))?;
    let ctx = clock::Ctx::read(&mut tx, "sweeper")
        .await
        .map_err(dberr(db))?;
    let c: &mut PgConnection = &mut tx;
    let at: Option<(String, i64, String)> = sqlx::query_as(&db.s(
        "SELECT team, seq, task_uid FROM @@.approval_requests WHERE id = $1 AND state = 'open'",
    ))
    .bind(id)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let Some((team, seq, task_uid)) = at else {
        return Ok(false);
    };
    // Team, then task, then the request (a team that is gone leaves only the request to lock).
    let team_here = meta::lock_team(db, c, &team).await?.is_some();
    sqlx::query(&db.s("SELECT 1 FROM @@.tasks WHERE id = $1 FOR UPDATE"))
        .bind(&task_uid)
        .execute(&mut *c)
        .await
        .map_err(dberr(db))?;
    let row: Option<(String, i64, String, String, f64)> = sqlx::query_as(&db.s(
        "UPDATE @@.approval_requests SET state = 'expired', closed_at = $2, close_reason = 'timed_out'
         WHERE id = $1 AND state = 'open' AND expires_at <= $2
         RETURNING risk, attempt_id, tool, rule, extract(epoch FROM expires_at - requested_at)::float8 / 60",
    ))
    .bind(id)
    .bind(ctx.now)
    .fetch_optional(&mut *c)
    .await
    .map_err(dberr(db))?;
    let Some((risk, attempt, tool, rule, minutes)) = row else {
        return Ok(false);
    };
    // The thread says what happened (written by the server; the tool and rule only, never the
    // summary).
    let mut note = None;
    if team_here {
        let sctx = ctx.store_ctx(Some(BOARD_HOST.to_string()), "barycenter-sweeper");
        let input = board_store::PostInput {
            team_name: None,
            author_id: "barycenter".into(),
            author_name: Some("Barycenter".into()),
            author_cli: None,
            kind: "note".into(),
            text: format!(
                "Approval request {id} ({tool}, {rule}) had no decision within {} min: the worker was told it is denied and carries on without that action.",
                minutes.round() as i64
            ),
            task: Some(seq),
            root: false,
        };
        let ops = &db.board;
        let post = board_store::atomically!(&mut *c, |c| ops.post(c, &team, &input, &sctx)).await?;
        note = post.get("seq").and_then(Value::as_i64);
    }
    let mut list = vec![NewChange {
        team: team.clone(),
        kind: "approval.expired".into(),
        task: Some(seq),
        detail: json!({ "approval": id, "risk": risk, "reason": "timed_out", "note": note }),
        ..Default::default()
    }];
    if note.is_some() {
        list.push(NewChange {
            team: team.clone(),
            kind: "post".into(),
            post: note,
            task: Some(seq),
            ..Default::default()
        });
    }
    crate::accounts::audit(
        db,
        c,
        &ctx,
        crate::accounts::Actor::default(),
        "board.task.approval.expire",
        &format!("task:{team}#{seq}"),
        json!({ "team": team, "task": seq, "approval": id, "attempt": attempt, "risk": risk }),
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

/// The sweeper's server-wide closing pass for requests (as M3d's for questions).
/// Locks in the usual order (review of M3g): the teams with something to close are read
/// without locks, then each team is closed in its own transaction under its team lock (team
/// row, then the request rows), like every other write.
pub(crate) async fn close_all(db: &Db) -> R<usize> {
    let teams: Vec<String> =
        sqlx::query_scalar(&db.s("SELECT DISTINCT q.team FROM @@.approval_requests q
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
            let list = closed_changes(&closed, "approval.withdrawn");
            changes::record(db, &mut tx, &ctx, None, &list)
                .await
                .map_err(dberr(db))?;
        }
        tx.commit().await.map_err(dberr(db))?;
        n += closed.len();
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of the client's rule ids (`client/src/runner/profile.rs`, `Rule::id` over
    /// `RULES`), in its order. The test below also reads the client's source, so a rule added
    /// there without a class here fails.
    const CLIENT_RULES: [&str; 19] = [
        "never.push",
        "never.delete_outside",
        "never.credentials",
        "never.outside_service",
        "never.sudo",
        "never.payment",
        "never.production",
        "profile.git",
        "profile.interpreter",
        "profile.shell_syntax",
        "profile.env_assignment",
        "profile.outside_worktree",
        "profile.git_dir",
        "profile.command_not_allowed",
        "profile.no_shell",
        "profile.tool_not_allowed",
        "product.rule",
        "runner.workspace_tampered",
        "profile.sandbox_off",
    ];

    fn class(rule: &str) -> &'static str {
        match risk_of(rule) {
            Ok(r) => r,
            Err(BoardError::NotRequestable(_)) => "never",
            Err(_) => "unknown",
        }
    }

    #[test]
    fn the_risk_table_classifies_every_client_rule_explicitly() {
        // Same set, no duplicates.
        let mut table: Vec<&str> = RISK_TABLE.iter().map(|r| r.0).collect();
        let mut client = CLIENT_RULES.to_vec();
        table.sort();
        client.sort();
        assert_eq!(table, client);
        table.dedup();
        assert_eq!(table.len(), RISK_TABLE.len());
        // The client's source names exactly these ids in `Rule::id`.
        let src = include_str!("../../client/src/runner/profile.rs");
        let body = &src[src.find("pub fn id(self)").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let mut ids: Vec<&str> = body
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|s| s.contains('.'))
            .collect();
        ids.sort();
        assert_eq!(ids, client);
        // The pinned classes.
        let pinned = [
            ("profile.command_not_allowed", "low"),
            ("profile.outside_worktree", "high"),
            ("profile.git_dir", "high"),
            ("profile.git", "high"),
            ("profile.interpreter", "high"),
            ("profile.env_assignment", "high"),
            ("profile.shell_syntax", "high"),
            ("profile.no_shell", "high"),
            ("profile.tool_not_allowed", "never"),
            ("profile.sandbox_off", "never"),
            ("product.rule", "never"),
            ("runner.workspace_tampered", "never"),
        ];
        for (rule, want) in pinned {
            assert_eq!(class(rule), want, "{rule}");
        }
        for rule in CLIENT_RULES.iter().filter(|r| r.starts_with("never.")) {
            assert_eq!(class(rule), "never", "{rule}");
        }
        assert_eq!(class("profile.something_new"), "unknown");
        assert_eq!(class(""), "unknown");
        assert_eq!(class("never.push "), "unknown");
    }

    #[test]
    fn summaries_are_one_bounded_line_without_credentials() {
        assert!(check_summary("Bash: npm install left-pad").is_ok());
        assert!(check_summary("Bash: curl -H *** https://x.test/api?token=*** ").is_ok());
        assert!(check_summary("Read: ~/notes/key.txt").is_ok());
        assert!(check_summary("Bash: <script>alert(1)</script> & echo").is_ok());
        assert!(check_summary(&"é".repeat(160)).is_ok());
        assert!(check_summary(&"é".repeat(161)).is_err());
        assert!(check_summary(&"a".repeat(321)).is_err());
        assert!(check_summary(&"a".repeat(320)).is_ok());
        for bad in [
            "",
            "  ",
            "Bash: ls\nrm",
            "Bash: ls\tx",
            "Bash: ls \u{202E}txt.exe",
            "Bash: ls \u{1B}[2J",
            "Bash: ls \u{E0041}",
        ] {
            assert!(check_summary(bad).is_err(), "{bad:?}");
        }
        let tok = concat!("gh", "p_", "abcdefghijklmnop");
        for bad in [
            format!("Bash: git clone https://{tok}@github.com/x/y"),
            format!("Bash: curl https://x.test/?{}=abc123", concat!("to", "ken")),
            format!("Bash: tool --{}=hunter2", concat!("pass", "word")),
            format!("Bash: tool {}: hunter2", concat!("pass", "word")),
            format!("Bash: curl -H {} abc123", concat!("Bear", "er")),
            format!("Bash: curl https://me:{}@x.test/", concat!("hun", "ter2")),
        ] {
            assert!(check_summary(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tools_hashes_reasons_and_timeouts_are_checked() {
        assert!(check_tool("Bash").is_ok());
        assert!(check_tool("WebFetch").is_err());
        assert!(check_tool("bash").is_err());
        assert!(check_hash(&"a".repeat(64)).is_ok());
        assert!(check_hash(&"A".repeat(64)).is_err());
        assert!(check_hash(&"a".repeat(63)).is_err());
        assert_eq!(check_reason(None), Ok(None));
        assert_eq!(check_reason(Some(" ")), Ok(None));
        assert!(check_reason(Some(&"x".repeat(500))).is_ok());
        assert!(check_reason(Some(&"x".repeat(501))).is_err());
        assert!(check_reason(Some("a\u{202E}b")).is_err());
        assert_eq!(timeout_secs(None), Ok(1800));
        assert!(timeout_secs(Some(59)).is_err());
        assert!(timeout_secs(Some(86_401)).is_err());
        assert_eq!(timeout_secs(Some(60)), Ok(60));
    }

    #[test]
    fn invisible_and_separator_characters_are_refused() {
        for c in [
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{2060}',
            '\u{FEFF}',
            '\u{00AD}',
            '\u{00A0}',
            '\u{2028}',
            '\u{2029}',
            '\u{3164}',
            '\u{115F}',
            '\u{1160}',
            '\u{FFA0}',
            '\u{2003}',
            '\u{3000}',
            '\u{180E}',
            '\u{0600}',
            '\u{FFF9}',
            '\u{1D173}',
            '\u{E0001}',
        ] {
            let s = format!("Bash: npm i left{c}-pad");
            assert!(check_summary(&s).is_err(), "{:04X}", c as u32);
            assert!(check_reason(Some(&s)).is_err(), "{:04X}", c as u32);
        }
        // A zero-width character inside a token prefix cannot hide it.
        let hidden = format!(
            "Bash: curl https://{}\u{200B}{}@x.test",
            "gh",
            concat!("p_", "abcdefghij")
        );
        assert!(check_summary(&hidden).is_err());
        // Plain non-ASCII text and a reason's line breaks still pass.
        assert!(check_summary("Read: ./docs/café.md").is_ok());
        assert!(check_reason(Some("ok\nonce")).is_ok());
    }

    #[test]
    fn each_rule_names_the_tools_it_can_come_from() {
        for (rule, class) in RISK_TABLE {
            if class == Class::Never {
                continue;
            }
            let shell_only = matches!(
                rule,
                "profile.command_not_allowed"
                    | "profile.interpreter"
                    | "profile.env_assignment"
                    | "profile.shell_syntax"
                    | "profile.no_shell"
                    | "profile.git"
            );
            assert!(check_tool_for(rule, "Bash").is_ok(), "{rule}");
            for t in TOOLS.iter().filter(|t| **t != "Bash") {
                assert_eq!(check_tool_for(rule, t).is_ok(), !shell_only, "{rule} {t}");
            }
        }
    }
}
