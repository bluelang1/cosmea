//! The board API (`/v1/teams/...`, `/v1/leases/tick`): the imported store's operations behind
//! a token or a browser session. Decisions and the actor mapping: stage M1d design notes
//! (not in this repository).
//!
//! - **One transaction per request** on Barycenter's pool: read the database clock once
//!   (`clock::Ctx::read`, the first statement), build the store's `Ctx` from it, run the store
//!   operation through `board_store::atomically!` (a savepoint: on any error nothing of it
//!   remains), write the audit row (writes only), commit once. A deadlock or serialization
//!   failure (`StoreError::Busy`) runs the whole transaction again, at most [`MAX_ATTEMPTS`]
//!   times, then answers 503 with `Retry-After`.
//! - **The server decides who acts** ([`Who`]): the account's uid is the actor id, its
//!   nickname the name, the runner's name the actor's host and the runner's uid the instance
//!   (leases). `root` and `human` are false for everyone; a browser session cannot run the
//!   worker operations (claim, submit, …: it holds no lease).
//!   Request bodies have no actor fields: an unknown field (`root`, `human`, `authorId`, …)
//!   is refused with 422 before anything runs.
//! - **Errors** carry `{"error": <code>, "message": <text>}` with the code from
//!   `StoreError::kind()`; busy, unavailable and internal errors are logged and answered with
//!   a fixed message.
//! - **Teams are shared by every account:** the store's `Ctx.host` (which the store uses as a
//!   team's home computer) is always [`BOARD_HOST`], so `alpha` names one team for everybody.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use board_store::model::LeaseItem;
use board_store::pg::PgConnection;
use board_store::{
    Actor, EventsQuery, PostInput, ReadQuery, ResultInput, StoreError, TaskListQuery, TaskOpInput,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::accounts;
use crate::auth::Caller;
use crate::board_meta::{self as meta, AttemptBody, Decider, TaskExt};
use crate::board_text;
use crate::changes::{self, NewChange};
use crate::clock;
use crate::db::Db;
use crate::http::AppState;
use crate::idempotency;

/// The store's `Ctx.host` for every request: the "computer" every team is homed on. One value
/// for all callers, so a team name means the same team to every account.
pub const BOARD_HOST: &str = "barycenter";
/// Most runs of one request's transaction when the database reports a deadlock or a
/// serialization failure.
pub const MAX_ATTEMPTS: u32 = 3;
/// `Retry-After` (seconds) on 503.
pub const RETRY_AFTER_SECS: u64 = 1;

/// The task operations a remote caller can run on `/v1/teams/{team}/tasks/{seq}/{op}`: the
/// path name and the store's name. `add` and `claim --next` have their own routes.
pub const TASK_OPS: [(&str, &str); 15] = [
    ("claim", "claim"),
    ("block", "block"),
    ("unblock", "unblock"),
    ("release", "release"),
    ("done", "done"),
    ("submit", "submit"),
    ("approve", "approve"),
    ("reject", "reject"),
    ("fail", "fail"),
    ("retry", "retry"),
    ("reopen", "reopen"),
    ("cancel", "cancel"),
    ("edit", "edit"),
    ("dep-add", "dep_add"),
    ("dep-remove", "dep_remove"),
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/teams", get(list_teams))
        .route("/v1/teams/{team}/clear", post(clear_team))
        .route("/v1/teams/{team}/posts", get(read_posts).post(add_post))
        .route("/v1/teams/{team}/tasks", get(list_tasks).post(add_task))
        .route("/v1/teams/{team}/tasks/claim-next", post(claim_next))
        .route("/v1/teams/{team}/tasks/{seq}", get(show_task))
        .route("/v1/teams/{team}/tasks/{seq}/attempt", post(report_attempt))
        .route("/v1/teams/{team}/tasks/{seq}/attempts", get(list_attempts))
        .route(
            "/v1/teams/{team}/tasks/{seq}/supervise",
            post(supervise_task),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/force-release",
            post(force_release_task),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/questions",
            get(list_questions).post(ask_question),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/questions/{question}/answer",
            post(answer_question),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/questions/{question}/withdraw",
            post(withdraw_question),
        )
        .route("/v1/questions", get(waiting_questions))
        .route(
            "/v1/teams/{team}/tasks/{seq}/checks",
            get(list_checks).post(request_check),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/checks/{check}",
            get(show_check),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/checks/{check}/claim",
            post(claim_check),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/landing",
            get(list_landings).post(post_landing),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/landing/{landing}/confirm",
            post(confirm_landing),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/landing/{landing}/reject",
            post(reject_landing),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/checks/{check}/result",
            post(check_result),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/approvals",
            get(list_approvals).post(request_approval),
        )
        .route(
            "/v1/teams/{team}/tasks/{seq}/approvals/{approval}/withdraw",
            post(withdraw_approval),
        )
        .route("/v1/approvals", get(waiting_approvals))
        .route("/v1/approvals/{approval}/decide", post(decide_approval))
        .route("/v1/teams/{team}/tasks/{seq}/{op}", post(task_op))
        .route("/v1/teams/{team}/events", get(team_events))
        .route("/v1/leases/tick", post(lease_tick))
        .route("/v1/gravity/events", get(gravity_events))
        .route("/v1/me/gravity/events", get(my_gravity_events))
        .route("/v1/gravity/scores", get(gravity_scores))
        .route("/v1/gravity/scores/{subject}", get(gravity_score))
        .route_layer(axum::middleware::from_fn(crate::api::session_no_store))
}

// ── Errors ───────────────────────────────────────────────────────────────

/// A board API failure: a store error (by kind) or the caller's request bucket being empty.
#[derive(Debug)]
pub enum BoardError {
    Store(StoreError),
    RateLimited(u64),
    /// The runner's presence bucket is empty (same code, its own message).
    PresenceRateLimited(u64),
    /// COMMIT failed for a reason other than a serialization failure: the write may have been
    /// saved. 500 `outcome_unknown`, no `Retry-After` (read the board before trying again).
    OutcomeUnknown,
    /// Stage M3b: a claim of a discarded task. 409 `discarded` (the store has no such state,
    /// so this is Barycenter's own code).
    Discarded(String),
    /// Stage M3c: another account holds the task's supervision lease. 409
    /// `supervised_by_other` (the message names the holder's nickname).
    SupervisedByOther(String),
    /// Stage M3c: the `supervisorEpoch` sent is not a lease the caller holds now. 409
    /// `supervision_lost`.
    SupervisionLost(String),
    /// Stage M3e: a bad `Idempotency-Key` header. 400 `invalid_idempotency_key`.
    InvalidIdempotencyKey(String),
    /// Stage M3e: the key answered another request (method, path, caller or body differ).
    /// 422 `idempotency_key_reused`.
    IdempotencyKeyReused,
    /// Stage M3e: a request with the same key is still running past `lock_timeout`. 409
    /// `in_progress` with `Retry-After`.
    InProgress,
    /// Stage M3g: a high-risk approval decided through a token (a runner, a lead agent or
    /// MCP): only a person's browser session may. 403 `person_required`.
    PersonRequired(String),
    /// Stage M3g: an approval request under a rule that can never be approved (`never.*` and
    /// the other rules the risk table marks so). 422 `not_requestable`.
    NotRequestable(String),
    /// Stage M4a: a claim of another account's task this runner may not run (the task's scope
    /// or capability class, or what the runner's presence accepts). 403 `not_in_scope`.
    NotInScope(String),
    /// Stage M4a: the runner already holds as many open attempts as its declared `poolMax`.
    /// 409 `pool_full`.
    PoolFull(String),
    /// Stage M4a (review fix): the hold limit ended this account's attempt on the task within
    /// `foreign_hold_cooldown`. 409 `hold_cooldown`.
    HoldCooldown(String),
    /// Stage M4d: an approval request from a foreign attempt (the runner's account is not the
    /// task's issuer): its action would run on one account's computer and be decided by
    /// another. 422 `foreign_attempt`.
    ForeignAttempt(String),
    /// Stage M4d: approving a request whose attempt is foreign (a row from before M4d, or one
    /// v17 marked foreign): nobody approves it; it can only be denied or expire. 403
    /// `foreign_attempt`.
    ForeignApproval(String),
    /// Stage M4b: the task's issuer account has used up its daily limit, or (another account's
    /// task) this runner has used up its declared daily cap for other accounts' work. 409
    /// `budget_exhausted`; temporary (never kept for an `Idempotency-Key` replay).
    BudgetExhausted(String),
    /// Stage M4c: `workspace bundle` on a server without an artifact store. 422
    /// `artifacts_off`.
    ArtifactsOff(String),
    /// Stage M4f: the task's issuer account and the runner's account are blocked from each
    /// other (either one's personal block list). 403 `blocked`.
    Blocked(String),
    /// Stage M4f: the runner (or its account) is paused from claiming other accounts' tasks
    /// after consecutive failures. 409 `paused`; temporary.
    Paused(String),
    /// Stage M4f: a score-based rule refused the claim (`below_min_gravity`, `probation`:
    /// 403; `priority_window`: 409, temporary). Only while `[priority] enabled`.
    Priority(&'static str, String),
    /// Stage M4j (S-W1): another account's runner claims a `bundle` task whose base artifact is
    /// not stored yet. 409 `base_missing`; temporary (the issuer's runner uploads the base).
    BaseMissing(String),
    /// Stage M4j (S-W1): a submit on another account's `bundle` attempt that does not name the
    /// stored result artifact of that attempt (or names a branch or commit). 422
    /// `result_artifact`.
    ResultArtifact(String),
    /// Step S-R1: a check request or claim refused for a reason of its own (the code):
    /// 422 `not_bundle`, `own_attempt`, `not_checkpoint`; 409 `check_open`, `check_limit`,
    /// `check_pair_open`, `check_pair_daily`, `check_queue_full` (temporary, as is
    /// `check_open`), `checkpoint_gone`.
    Check(&'static str, String),
    /// Step S-R2: a landing post or decision refused for a reason of its own (the code):
    /// 422 `landing_artifact`, `landing_rule`; 409 `landing_final`, and `not_landed` (an
    /// approve before the result is landed).
    Landing(&'static str, String),
}

impl From<meta::SupervisionRefusal> for BoardError {
    fn from(r: meta::SupervisionRefusal) -> BoardError {
        match r {
            meta::SupervisionRefusal::Other(m) => BoardError::SupervisedByOther(m),
            meta::SupervisionRefusal::Lost(m) => BoardError::SupervisionLost(m),
        }
    }
}

impl From<StoreError> for BoardError {
    fn from(e: StoreError) -> BoardError {
        BoardError::Store(e)
    }
}

impl BoardError {
    pub(crate) fn invalid(m: impl Into<String>) -> BoardError {
        BoardError::Store(StoreError::Invalid(m.into()))
    }

    pub(crate) fn forbidden(m: impl Into<String>) -> BoardError {
        BoardError::Store(StoreError::Forbidden(m.into()))
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, BoardError::Store(e) if e.is_retryable())
    }

    /// The server refused the request for what it asked (rights, state, fencing, input), not
    /// because of its own trouble (busy, unavailable, internal, unknown outcome, rate limit).
    pub fn is_refusal(&self) -> bool {
        match self {
            BoardError::Store(e) => matches!(
                e,
                StoreError::NotFound(_)
                    | StoreError::Conflict(_)
                    | StoreError::LeaseLost(_)
                    | StoreError::Forbidden(_)
                    | StoreError::Invalid(_)
            ),
            BoardError::Discarded(_)
            | BoardError::SupervisedByOther(_)
            | BoardError::SupervisionLost(_)
            | BoardError::PersonRequired(_)
            | BoardError::NotRequestable(_)
            | BoardError::NotInScope(_)
            | BoardError::PoolFull(_)
            | BoardError::HoldCooldown(_)
            | BoardError::ForeignAttempt(_)
            | BoardError::ForeignApproval(_)
            | BoardError::BudgetExhausted(_)
            | BoardError::ArtifactsOff(_)
            | BoardError::Blocked(_)
            | BoardError::Paused(_)
            | BoardError::Priority(_, _)
            | BoardError::BaseMissing(_)
            | BoardError::ResultArtifact(_)
            | BoardError::Check(_, _)
            | BoardError::Landing(_, _) => true,
            BoardError::RateLimited(_)
            | BoardError::PresenceRateLimited(_)
            | BoardError::OutcomeUnknown
            | BoardError::InvalidIdempotencyKey(_)
            | BoardError::IdempotencyKeyReused
            | BoardError::InProgress => false,
        }
    }

    /// Status, code, message and `Retry-After` of the answer (nothing logged here).
    fn parts(&self) -> (StatusCode, &'static str, String, Option<u64>) {
        match self {
            BoardError::Discarded(m) => (StatusCode::CONFLICT, "discarded", m.clone(), None),
            BoardError::NotInScope(m) => (StatusCode::FORBIDDEN, "not_in_scope", m.clone(), None),
            BoardError::PoolFull(m) => (StatusCode::CONFLICT, "pool_full", m.clone(), None),
            BoardError::BaseMissing(m) => (StatusCode::CONFLICT, "base_missing", m.clone(), None),
            BoardError::ResultArtifact(m) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "result_artifact",
                m.clone(),
                None,
            ),
            BoardError::Blocked(m) => (StatusCode::FORBIDDEN, "blocked", m.clone(), None),
            BoardError::Check(code, m) => {
                let status = if matches!(*code, "not_bundle" | "own_attempt" | "not_checkpoint") {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    StatusCode::CONFLICT
                };
                (status, *code, m.clone(), None)
            }
            BoardError::Landing(code, m) => {
                let status = if matches!(*code, "landing_artifact" | "landing_rule") {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    StatusCode::CONFLICT
                };
                (status, *code, m.clone(), None)
            }
            BoardError::Paused(m) => (StatusCode::CONFLICT, "paused", m.clone(), None),
            BoardError::Priority(code, m) => {
                let status = if *code == "priority_window" {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::FORBIDDEN
                };
                (status, *code, m.clone(), None)
            }
            BoardError::ArtifactsOff(m) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "artifacts_off",
                m.clone(),
                None,
            ),
            BoardError::BudgetExhausted(m) => {
                (StatusCode::CONFLICT, "budget_exhausted", m.clone(), None)
            }
            BoardError::HoldCooldown(m) => {
                (StatusCode::CONFLICT, "hold_cooldown", m.clone(), None)
            }
            BoardError::PersonRequired(m) => {
                (StatusCode::FORBIDDEN, "person_required", m.clone(), None)
            }
            BoardError::ForeignAttempt(m) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "foreign_attempt",
                m.clone(),
                None,
            ),
            BoardError::ForeignApproval(m) => {
                (StatusCode::FORBIDDEN, "foreign_attempt", m.clone(), None)
            }
            BoardError::NotRequestable(m) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "not_requestable",
                m.clone(),
                None,
            ),
            BoardError::SupervisedByOther(m) => {
                (StatusCode::CONFLICT, "supervised_by_other", m.clone(), None)
            }
            BoardError::SupervisionLost(m) => {
                (StatusCode::CONFLICT, "supervision_lost", m.clone(), None)
            }
            BoardError::InvalidIdempotencyKey(m) => {
                (StatusCode::BAD_REQUEST, "invalid_idempotency_key", m.clone(), None)
            }
            BoardError::IdempotencyKeyReused => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_key_reused",
                "this Idempotency-Key was used for another request: use a new key for a new request"
                    .to_string(),
                None,
            ),
            BoardError::InProgress => (
                StatusCode::CONFLICT,
                "in_progress",
                "a request with this Idempotency-Key is still running: try again".to_string(),
                Some(RETRY_AFTER_SECS),
            ),
            BoardError::OutcomeUnknown => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "outcome_unknown",
                "the change may or may not have been saved: read the board before trying again"
                    .to_string(),
                None,
            ),
            BoardError::RateLimited(secs) => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                format!("too many board requests: wait {secs} s"),
                Some(*secs),
            ),
            BoardError::PresenceRateLimited(secs) => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                format!("too many presence reports from this computer: wait {secs} s"),
                Some(*secs),
            ),
            BoardError::Store(e) => {
                let (message, retry) = match e {
                    StoreError::Busy(_) => (
                        "the board is busy: try again".to_string(),
                        Some(RETRY_AFTER_SECS),
                    ),
                    StoreError::Unavailable(_) => (
                        "the board database is unavailable".to_string(),
                        Some(RETRY_AFTER_SECS),
                    ),
                    StoreError::Internal(_) => ("internal error".to_string(), None),
                    other => (other.message().to_string(), None),
                };
                (status_of(e), e.kind(), message, retry)
            }
        }
    }

    /// The answer's status and exact body bytes (stage M3e: what a key keeps).
    pub(crate) fn answer(&self) -> (u16, Vec<u8>) {
        let (status, code, message, _) = self.parts();
        let body =
            serde_json::to_vec(&json!({ "error": code, "message": message })).unwrap_or_default();
        (status.as_u16(), body)
    }
}

/// A database error from Barycenter's own statements (begin, clock, audit, commit) as a store
/// error kind: deadlock / serialization failure → busy; no connection → unavailable; anything
/// else → internal. The text is redacted and only ever logged.
pub(crate) fn db_err(db: &Db, e: sqlx::Error) -> StoreError {
    let code = match &e {
        sqlx::Error::Database(d) => d.code().map(|c| c.to_string()),
        _ => None,
    };
    let unavailable = matches!(
        e,
        sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed
    );
    let msg = db.err(e);
    match code.as_deref() {
        // 55P03: lock_timeout fired (another transaction held the lock too long).
        Some("40001") | Some("40P01") | Some("55P03") => StoreError::Busy(msg),
        _ if unavailable => StoreError::Unavailable(msg),
        _ => StoreError::Internal(msg),
    }
}

/// HTTP status of a store error kind.
pub fn status_of(e: &StoreError) -> StatusCode {
    match e {
        StoreError::NotFound(_) => StatusCode::NOT_FOUND,
        StoreError::Conflict(_) | StoreError::LeaseLost(_) => StatusCode::CONFLICT,
        StoreError::Forbidden(_) => StatusCode::FORBIDDEN,
        StoreError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
        StoreError::Busy(_) | StoreError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        StoreError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl IntoResponse for BoardError {
    fn into_response(self) -> Response {
        if let BoardError::Store(e) = &self {
            match e {
                StoreError::Busy(m) => {
                    tracing::warn!(error = %m, "board: still busy after {MAX_ATTEMPTS} attempts")
                }
                StoreError::Unavailable(m) => {
                    tracing::warn!(error = %m, "board: database unavailable")
                }
                StoreError::Internal(m) => tracing::error!(error = %m, "board: internal error"),
                _ => {}
            }
        }
        let (status, code, message, retry) = self.parts();
        let mut r = (status, Json(json!({ "error": code, "message": message }))).into_response();
        if let Some(secs) = retry {
            r.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
        }
        r
    }
}

// ── Who acts ─────────────────────────────────────────────────────────────

/// The caller as the store sees it, decided by the server from the token or session only.
#[derive(Debug, Clone)]
pub struct Who {
    pub account: Uuid,
    pub runner: Option<Uuid>,
    /// The store's actor: id = account uid, name = nickname, host = runner name; `root` and
    /// `human` false for everyone (a browser session is not the store's "person").
    pub actor: Actor,
    /// The store's `Ctx.instance`: the runner's uid (leases are held through it), or
    /// `session:<account uid>` for a browser session (which can never hold a lease).
    pub instance: String,
    /// The account is an admin (stage M3c: admins may lift a supervision lease).
    pub admin: bool,
    /// The caller is a person's browser session or a lead agent's MCP call (stage M3c: their
    /// posts count as lead activity; a runner's direct posts are its worker's notes).
    pub lead_channel: bool,
}

impl Who {
    pub fn of(c: &Caller) -> Who {
        Who {
            account: c.account.uid,
            runner: c.runner.as_ref().map(|r| r.uid),
            actor: Actor {
                id: c.account.uid.to_string(),
                name: Some(c.account.nickname.clone()),
                cli: None,
                host: c.runner.as_ref().map(|r| r.name.clone()),
                // Nobody is a team's root tab or the store's privileged "person" in this
                // stage, admins and browser sessions included (notes-m1d.md).
                root: false,
                human: false,
            },
            instance: match &c.runner {
                Some(r) => r.uid.to_string(),
                None => format!("session:{}", c.account.uid),
            },
            admin: c.account.is_admin(),
            lead_channel: c.runner.is_none() || c.via_mcp,
        }
    }

    pub(crate) fn writer(&self) -> meta::Writer {
        meta::Writer {
            account: self.account,
            runner: self.runner,
        }
    }

    fn audit_actor(&self) -> accounts::Actor {
        accounts::Actor {
            account: Some(self.account),
            runner: self.runner,
        }
    }

    /// The request bucket: per runner (one live token each) or per signed-in account.
    fn bucket(&self) -> (u8, u128) {
        match self.runner {
            Some(r) => (1, r.as_u128()),
            None => (2, self.account.as_u128()),
        }
    }
}

/// Who calls, after the board request bucket (per runner or session) allowed one more
/// request and, for a write, the account's write bucket (all its runners and sessions
/// together) one more write.
fn admit(st: &AppState, caller: &Caller, write: bool) -> Result<Who, BoardError> {
    let who = Who::of(caller);
    st.db
        .board_limiter
        .take_key(who.bucket())
        .map_err(BoardError::RateLimited)?;
    if write {
        st.db
            .board_account_limiter
            .take_key(who.account.as_u128())
            .map_err(BoardError::RateLimited)?;
    }
    Ok(who)
}

/// Stage M4c: [`admit`] for a write without an `Idempotency-Key` (artifact uploads).
pub(crate) fn admit_write_plain(st: &AppState, caller: &Caller) -> Result<Who, BoardError> {
    admit(st, caller, true)
}

/// [`admit`] for a read (the change stream and page).
pub(crate) fn admit_read(st: &AppState, caller: &Caller) -> Result<Who, BoardError> {
    admit(st, caller, false)
}

/// Stage M3e: [`admit`] for a covered write, with its `Idempotency-Key` (None without the
/// header; 400 for a bad one). A keyed write takes only the request bucket here: its write
/// bucket is charged when it really runs ([`run_keyed`]), so a replay costs one cheap request.
fn admit_write(
    st: &AppState,
    caller: &Caller,
    headers: &HeaderMap,
    uri: &Uri,
    raw: &[u8],
    ok: StatusCode,
) -> Result<(Who, Option<idempotency::Keyed>), BoardError> {
    let key = idempotency::key_of(headers).map_err(BoardError::InvalidIdempotencyKey)?;
    let who = admit(st, caller, key.is_none())?;
    let keyed = idempotency::Keyed::of(key, "POST", uri.path(), &who.instance, raw, ok);
    Ok((who, keyed))
}

/// The operations that work on a task as its worker: they need a lease, which only a runner
/// (a computer's token) holds and renews.
pub const WORKER_OPS: [&str; 9] = [
    "claim",
    "block",
    "unblock",
    "release",
    "done",
    "submit",
    "fail",
    "claim-next",
    "attempt",
];

fn refuse_session_worker(who: &Who, op: &str) -> Result<(), BoardError> {
    if who.runner.is_none() && WORKER_OPS.contains(&op) {
        return Err(BoardError::forbidden(format!(
            "{op} needs a computer token: a browser session cannot work on tasks (it holds no lease)"
        )));
    }
    Ok(())
}

// ── One transaction ──────────────────────────────────────────────────────

/// What one request does in its transaction.
#[derive(Debug, Clone)]
pub enum Job {
    Teams,
    Post {
        team: String,
        input: PostInput,
    },
    Read {
        team: String,
        q: ReadQuery,
    },
    TaskWrite {
        team: String,
        op: Box<TaskOpInput>,
        ext: TaskExt,
    },
    TaskList {
        team: String,
        q: TaskListQuery,
        /// Only tasks of this type (applied to the store's first 500 matches).
        kind: Option<String>,
    },
    /// The runner's report on its attempt (usage, names, started, checkpoint, result).
    AttemptReport {
        team: String,
        seq: i64,
        body: Box<AttemptBody>,
    },
    Attempts {
        team: String,
        seq: i64,
    },
    Gravity {
        account: Uuid,
        before: Option<i64>,
        limit: i64,
    },
    TaskShow {
        team: String,
        seq: i64,
        history: bool,
        stale: Option<i64>,
    },
    Events {
        team: String,
        q: EventsQuery,
    },
    LeaseTick {
        alive: Vec<String>,
        lease: i64,
        /// Tasks whose epoch the tick checks (team, seq, leaseEpoch); their attempts get a
        /// heartbeat.
        tasks: Vec<(String, i64, i64)>,
        /// Stage M3a: `tasks` is everything this runner still works on; whatever else it
        /// holds is released (`not_held`).
        complete: bool,
    },
    /// Stage M3c: take, renew or release a task's supervision lease.
    Supervise {
        team: String,
        seq: i64,
        action: crate::supervision::Action,
        epoch: Option<i64>,
    },
    /// Stage M3c: the decider (or the supervision holder) ends the open attempt
    /// (`force_released`) and opens the task.
    ForceRelease {
        team: String,
        seq: i64,
        reason: Option<String>,
        epoch: Option<i64>,
    },
    /// Stage M3d: the task's worker asks a question (fenced; blocks the task).
    Ask {
        team: String,
        seq: i64,
        epoch: Option<i64>,
        text: String,
        timeout: i64,
    },
    /// Stage M3d: a decider (or the supervision holder) answers a question.
    Answer {
        team: String,
        seq: i64,
        question: i64,
        text: String,
        epoch: Option<i64>,
    },
    /// Stage M3d: the asking runner withdraws its open question (fenced; unblocks the task).
    Withdraw {
        team: String,
        seq: i64,
        question: i64,
        epoch: Option<i64>,
    },
    /// Stage M3d: a task's questions.
    Questions {
        team: String,
        seq: i64,
    },
    /// Stage M3d: open questions the caller may answer, every team.
    Waiting {
        after: i64,
        limit: i64,
    },
    /// Stage M3g: the task's worker asks to run one refused action (fenced; blocks the task).
    ApprovalRequest {
        team: String,
        seq: i64,
        ask: Box<crate::approvals::Ask>,
    },
    /// Stage M3g: an eligible decider (high risk: a person) approves or denies a request.
    Decide {
        team: String,
        seq: i64,
        approval: i64,
        approve: bool,
        reason: Option<String>,
        epoch: Option<i64>,
    },
    /// Stage M3g: the asking runner withdraws its open request (fenced; unblocks the task).
    ApprovalWithdraw {
        team: String,
        seq: i64,
        approval: i64,
        epoch: Option<i64>,
    },
    /// Stage M3g: a task's approval requests.
    Approvals {
        team: String,
        seq: i64,
    },
    /// Stage M3g: open requests the caller may decide, every team.
    ApprovalsWaiting {
        after: i64,
        limit: i64,
    },
    /// Step S-R1: the task's worker asks the issuer's side to run the checks on a stored
    /// checkpoint of its attempt (fenced).
    CheckRequest {
        team: String,
        seq: i64,
        epoch: Option<i64>,
        checkpoint: String,
    },
    /// Step S-R1: a runner of the issuer's account takes a requested check.
    CheckClaim {
        team: String,
        seq: i64,
        check: i64,
    },
    /// Step S-R1: the runner that claimed a check posts its outcome.
    CheckResult {
        team: String,
        seq: i64,
        check: i64,
        outcome: Box<crate::checks::Outcome>,
    },
    /// Step S-R1: a task's checks (all, or one).
    Checks {
        team: String,
        seq: i64,
        check: Option<i64>,
    },
    /// Step S-R2: a runner of the issuer's account posts the landing record of a result.
    LandingPost {
        team: String,
        seq: i64,
        body: Box<crate::landing::LandingPost>,
    },
    /// Step S-R2: a person of the issuer's account confirms or rejects a held landing.
    LandingDecide {
        team: String,
        seq: i64,
        landing: i64,
        confirm: bool,
        person: bool,
        revision: Option<i64>,
    },
    /// Step S-R2: a task's landing records.
    Landings {
        team: String,
        seq: i64,
    },
}

/// The task operations that are a lead's acts (stage M3c: they move the account's
/// `last_lead_activity_at`). The worker operations (claim, block, unblock, release, done,
/// submit, fail) never do: they are a runner working, not a lead leading.
pub const LEAD_OPS: [&str; 9] = [
    "add",
    "edit",
    "approve",
    "reject",
    "cancel",
    "retry",
    "reopen",
    "dep_add",
    "dep_remove",
];

/// The audit row of a write (never post or task text).
pub(crate) struct Audit {
    pub action: String,
    pub target: String,
    pub detail: Value,
}

impl Job {
    /// The team a job reads or writes (None: the team list, a lease tick).
    fn team(&self) -> Option<&str> {
        match self {
            Job::Teams
            | Job::LeaseTick { .. }
            | Job::Gravity { .. }
            | Job::Waiting { .. }
            | Job::ApprovalsWaiting { .. } => None,
            Job::Post { team, .. }
            | Job::Read { team, .. }
            | Job::TaskWrite { team, .. }
            | Job::TaskList { team, .. }
            | Job::TaskShow { team, .. }
            | Job::AttemptReport { team, .. }
            | Job::Attempts { team, .. }
            | Job::Supervise { team, .. }
            | Job::ForceRelease { team, .. }
            | Job::Ask { team, .. }
            | Job::Answer { team, .. }
            | Job::Withdraw { team, .. }
            | Job::Questions { team, .. }
            | Job::ApprovalRequest { team, .. }
            | Job::Decide { team, .. }
            | Job::ApprovalWithdraw { team, .. }
            | Job::Approvals { team, .. }
            | Job::CheckRequest { team, .. }
            | Job::CheckClaim { team, .. }
            | Job::CheckResult { team, .. }
            | Job::Checks { team, .. }
            | Job::LandingPost { team, .. }
            | Job::LandingDecide { team, .. }
            | Job::Landings { team, .. }
            | Job::Events { team, .. } => Some(team),
        }
    }

    /// The task a job is about, when it is about one (piece O: whose holder a refusal may name).
    fn task(&self) -> Option<(&str, i64)> {
        match self {
            Job::TaskWrite { team, op, .. } => Some((team, op.task?)),
            Job::TaskShow { team, seq, .. }
            | Job::AttemptReport { team, seq, .. }
            | Job::Attempts { team, seq }
            | Job::Supervise { team, seq, .. }
            | Job::ForceRelease { team, seq, .. }
            | Job::Ask { team, seq, .. }
            | Job::Answer { team, seq, .. }
            | Job::Withdraw { team, seq, .. }
            | Job::Questions { team, seq }
            | Job::ApprovalRequest { team, seq, .. }
            | Job::Decide { team, seq, .. }
            | Job::ApprovalWithdraw { team, seq, .. }
            | Job::Approvals { team, seq }
            | Job::CheckRequest { team, seq, .. }
            | Job::CheckClaim { team, seq, .. }
            | Job::CheckResult { team, seq, .. }
            | Job::Checks { team, seq, .. }
            | Job::LandingPost { team, seq, .. }
            | Job::LandingDecide { team, seq, .. }
            | Job::Landings { team, seq } => Some((team, *seq)),
            Job::Teams
            | Job::Post { .. }
            | Job::Read { .. }
            | Job::TaskList { .. }
            | Job::Gravity { .. }
            | Job::Events { .. }
            | Job::LeaseTick { .. }
            | Job::Waiting { .. }
            | Job::ApprovalsWaiting { .. } => None,
        }
    }

    /// Whether this job, done by `who`, is lead activity (stage M3c; see the stage M3c design
    /// notes, not in this repository): a lead's task write ([`LEAD_OPS`]), supervision and
    /// force-release from any caller; a post only from a browser session or through the MCP
    /// endpoint. Never a worker operation, an attempt report, a lease tick or a read.
    fn lead_act(&self, who: &Who) -> bool {
        if who.account.is_nil() {
            return false;
        }
        match self {
            Job::TaskWrite { op, .. } => LEAD_OPS.contains(&op.op.trim()),
            Job::Supervise { .. }
            | Job::ForceRelease { .. }
            | Job::Answer { .. }
            | Job::Decide { .. } => true,
            Job::Post { .. } => who.lead_channel,
            _ => false,
        }
    }

    /// Stage M3d: writes under a team lock that may end an attempt or unblock a task close
    /// that team's stale questions in their own transaction.
    fn closes_questions(&self) -> bool {
        matches!(
            self,
            Job::TaskWrite { .. }
                | Job::Supervise { .. }
                | Job::ForceRelease { .. }
                | Job::Ask { .. }
                | Job::Answer { .. }
                | Job::Withdraw { .. }
                | Job::ApprovalRequest { .. }
                | Job::Decide { .. }
                | Job::ApprovalWithdraw { .. }
                | Job::CheckRequest { .. }
                | Job::CheckClaim { .. }
                | Job::CheckResult { .. }
        )
    }

    /// The team a job creates when it does not exist yet (posts and task adds).
    fn creating_team(&self) -> Option<&str> {
        match self {
            Job::Post { team, .. } => Some(team),
            Job::TaskWrite { team, op, .. } if op.op == "add" => Some(team),
            _ => None,
        }
    }
}

/// Refuse a team name that a team homed on another computer also uses: the store's lookup
/// would fall back to that team when this server has none of the name. `migrate` and
/// `/ready` refuse such a schema; this guards rows written behind the server's back.
async fn refuse_foreign_home(db: &Db, c: &mut PgConnection, team: &str) -> Result<(), BoardError> {
    let foreign: bool = sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.teams WHERE team = $1 AND home_host IS DISTINCT FROM $2)",
    ))
    .bind(team)
    .bind(BOARD_HOST)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    if foreign {
        tracing::warn!(
            team,
            "board: a team of this name is homed on another computer"
        );
        return Err(BoardError::Store(StoreError::Conflict(format!(
            "team {team} belongs to another computer, not to this server"
        ))));
    }
    Ok(())
}

/// A team row of this name homed on this server (a removed one counts: a write revives it).
async fn team_exists(db: &Db, c: &mut PgConnection, team: &str) -> Result<bool, BoardError> {
    sqlx::query_scalar(
        &db.s("SELECT EXISTS (SELECT 1 FROM @@.teams WHERE team = $1 AND home_host = $2)"),
    )
    .bind(team)
    .bind(BOARD_HOST)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))
}

async fn check_team_quota(db: &Db, c: &mut PgConnection, account: Uuid) -> Result<(), BoardError> {
    let err = |e| BoardError::Store(db_err(db, e));
    sqlx::query(&db.s("SELECT 1 FROM @@.accounts WHERE uid = $1 FOR NO KEY UPDATE"))
        .bind(account)
        .execute(&mut *c)
        .await
        .map_err(err)?;
    let made: i64 = sqlx::query_scalar(
        &db.s("SELECT count(*) FROM @@.board_team_creators WHERE account_uid = $1"),
    )
    .bind(account)
    .fetch_one(&mut *c)
    .await
    .map_err(err)?;
    let max = i64::from(db.max_teams_created_per_account);
    if made >= max {
        return Err(BoardError::Store(StoreError::Conflict(format!(
            "this account has created {made} teams, the most allowed ({max}): write to an existing team"
        ))));
    }
    Ok(())
}

async fn record_creator(
    db: &Db,
    c: &mut PgConnection,
    team: &str,
    account: Uuid,
) -> Result<(), BoardError> {
    sqlx::query(&db.s(
        "INSERT INTO @@.board_team_creators (team_uid, team, account_uid)
         SELECT uid, team, $3 FROM @@.teams WHERE team = $1 AND home_host = $2
         ON CONFLICT (team_uid) DO NOTHING",
    ))
    .bind(team)
    .bind(BOARD_HOST)
    .bind(account)
    .execute(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    Ok(())
}

fn seq_of(v: &Value) -> Value {
    v.pointer("/task/seq")
        .or_else(|| v.get("seq"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Run `run` again while it fails with a retryable error (deadlock, serialization failure),
/// at most `max` runs in all, with a short pause between them.
pub async fn retry_busy<T, F, Fut>(max: u32, mut run: F) -> Result<T, BoardError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, BoardError>>,
{
    let mut attempt = 1;
    loop {
        match run(attempt).await {
            Err(e) if e.is_busy() && attempt < max => {
                tracing::debug!(attempt, "board: busy, running the transaction again");
                tokio::time::sleep(Duration::from_millis(10 * u64::from(attempt))).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// The request's transaction, run again on `Busy` (see the module notes).
pub async fn run(db: &Db, who: &Who, request_id: &str, job: &Job) -> Result<Value, BoardError> {
    match run_keyed(db, who, request_id, job, None).await? {
        Done::Fresh(v) => Ok(v),
        Done::Replay(_) => Err(BoardError::Store(StoreError::Internal(
            "a replay without an Idempotency-Key".into(),
        ))),
    }
}

/// What a request's transaction did (stage M3e).
#[derive(Debug)]
pub enum Done {
    /// It ran (and, with a key, kept its answer).
    Fresh(Value),
    /// The key answered this request before: its kept answer, nothing ran.
    Replay(idempotency::Stored),
}

/// [`run`] with an optional `Idempotency-Key` (stage M3e). A keyed request's write bucket is
/// charged here, once, only when it really runs (a replay is not a second write).
pub async fn run_keyed(
    db: &Db,
    who: &Who,
    request_id: &str,
    job: &Job,
    keyed: Option<&idempotency::Keyed>,
) -> Result<Done, BoardError> {
    let charged = AtomicBool::new(false);
    let r = retry_busy(MAX_ATTEMPTS, |_| {
        once(db, who, request_id, job, keyed, &charged)
    })
    .await;
    if let Err(e) = &r {
        // Stage M3c: a lead's request that was refused still shows the lead is there (an
        // issuer coming back to a task another lead took through the orphan fallback must
        // not stay "silent" because its first requests are refused). Its transaction rolled
        // back, so the activity is written in one of its own.
        if e.is_refusal() && job.lead_act(who) {
            record_lead_activity(db, who.account, request_id).await;
        }
    }
    r
}

/// A write handler's answer: `ok` with the job's JSON, or a key's kept answer with
/// `Idempotency-Replayed: true`.
async fn respond(
    db: &Db,
    who: &Who,
    request_id: &str,
    job: &Job,
    ok: StatusCode,
    keyed: Option<idempotency::Keyed>,
) -> Result<Response, BoardError> {
    Ok(
        match run_keyed(db, who, request_id, job, keyed.as_ref()).await? {
            Done::Fresh(v) => (ok, Json(v)).into_response(),
            Done::Replay(s) => s.into_response(),
        },
    )
}

/// [`meta::lead_activity`] in its own transaction (after a refused request); a failure is
/// logged and changes nothing else.
async fn record_lead_activity(db: &Db, account: Uuid, request_id: &str) {
    let r: Result<(), StoreError> = async {
        let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
        let ctx = clock::Ctx::read(&mut tx, request_id)
            .await
            .map_err(|e| db_err(db, e))?;
        meta::lead_activity(db, &mut tx, account, ctx.now).await?;
        tx.commit().await.map_err(|e| db_err(db, e))?;
        Ok(())
    }
    .await;
    if let Err(e) = r {
        tracing::warn!(error = %e.message(), "board: cannot record lead activity of a refused request");
    }
}

async fn once(
    db: &Db,
    who: &Who,
    request_id: &str,
    job: &Job,
    keyed: Option<&idempotency::Keyed>,
    charged: &AtomicBool,
) -> Result<Done, BoardError> {
    let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
    // The database clock, read once as the first statement; every time in this request is it.
    let ctx = clock::Ctx::read(&mut tx, request_id)
        .await
        .map_err(|e| db_err(db, e))?;
    if let Some(k) = keyed {
        // Stage M3e: the key's advisory lock is this transaction's first lock (before the
        // team lock and every row lock), so it cannot take part in a lock cycle: a request
        // waiting for it holds nothing yet.
        match idempotency::lock_and_find(db, &mut tx, ctx.now, who.account, k).await? {
            idempotency::Found::Replay(s) => return Ok(Done::Replay(s)),
            idempotency::Found::Reused => return Err(BoardError::IdempotencyKeyReused),
            idempotency::Found::New => {}
        }
        if !charged.load(Ordering::SeqCst) {
            db.board_account_limiter
                .take_key(who.account.as_u128())
                .map_err(BoardError::RateLimited)?;
            charged.store(true, Ordering::SeqCst);
        }
        idempotency::savepoint(db, &mut tx).await?;
    }
    let value = match apply(db, &mut tx, &ctx, who, job).await {
        Ok(v) => v,
        Err(e) => {
            // Before the text is kept with the key or sent.
            let e = without_hidden_names(db, &mut tx, who, job, e).await?;
            // A refusal from the board logic is kept with the key: its work is undone (as
            // without a key) and its answer saved under the same lock, in one commit.
            if let Some(k) = keyed.filter(|_| idempotency::keeps(&e)) {
                idempotency::rollback_to_savepoint(db, &mut tx).await?;
                let (status, body) = e.answer();
                idempotency::save(db, &mut tx, ctx.now, who.account, k, status, &body).await?;
                commit(db, tx).await?;
            }
            return Err(e);
        }
    };
    if let Some(k) = keyed {
        let (status, body) = answer_of(k.ok, &value);
        idempotency::save(db, &mut tx, ctx.now, who.account, k, status, &body).await?;
    }
    commit(db, tx).await?;
    // A refusal whose transaction still had something to keep (see task_write).
    if let Some(msg) = value.get(REFUSED_AFTER_COMMIT).and_then(Value::as_str) {
        return Err(BoardError::Discarded(msg.to_string()));
    }
    if let Some(msg) = value
        .get(crate::checks::GONE_AFTER_COMMIT)
        .and_then(Value::as_str)
    {
        return Err(BoardError::Check("checkpoint_gone", msg.to_string()));
    }
    if let Some(msg) = value.get(CONFLICT_AFTER_COMMIT).and_then(Value::as_str) {
        return Err(BoardError::Store(StoreError::Conflict(msg.to_string())));
    }
    Ok(Done::Fresh(value))
}

/// Piece O: a refusal that names the task's holder (the store's texts) or its supervisor, with
/// a suspended or revoked account not named to another member. The kind of the refusal, so its
/// status and code, stays. A failed read answers its own error, never the text.
async fn without_hidden_names(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    job: &Job,
    e: BoardError,
) -> Result<BoardError, BoardError> {
    let Some((team, seq)) = job.task().filter(|_| !who.account.is_nil()) else {
        return Ok(e);
    };
    use crate::worker_view::{refusal, supervised_refusal};
    Ok(match e {
        BoardError::Store(StoreError::Conflict(m)) => {
            let new = refusal(db, c, who.account, team, seq, &m).await?;
            BoardError::Store(StoreError::Conflict(new.unwrap_or(m)))
        }
        BoardError::Store(StoreError::Forbidden(m)) => {
            let new = refusal(db, c, who.account, team, seq, &m).await?;
            BoardError::Store(StoreError::Forbidden(new.unwrap_or(m)))
        }
        BoardError::SupervisedByOther(m) => {
            let new = supervised_refusal(db, c, who.account, team, seq).await?;
            BoardError::SupervisedByOther(new.unwrap_or(m))
        }
        e => e,
    })
}

/// The answer a request's value will be sent as (stage M3e: what its key keeps): `ok` with the
/// JSON bytes `Json` sends, or the refusal a committed value carries.
fn answer_of(ok: StatusCode, value: &Value) -> (u16, Vec<u8>) {
    if let Some(msg) = value.get(REFUSED_AFTER_COMMIT).and_then(Value::as_str) {
        return BoardError::Discarded(msg.to_string()).answer();
    }
    if let Some(msg) = value
        .get(crate::checks::GONE_AFTER_COMMIT)
        .and_then(Value::as_str)
    {
        return BoardError::Check("checkpoint_gone", msg.to_string()).answer();
    }
    if let Some(msg) = value.get(CONFLICT_AFTER_COMMIT).and_then(Value::as_str) {
        return BoardError::Store(StoreError::Conflict(msg.to_string())).answer();
    }
    (ok.as_u16(), serde_json::to_vec(value).unwrap_or_default())
}

/// COMMIT: a serialization failure rolled back (retryable); any other failure leaves the
/// outcome unknown (the change may or may not be saved).
async fn commit(db: &Db, tx: sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), BoardError> {
    tx.commit().await.map_err(|e| match db_err(db, e) {
        busy @ StoreError::Busy(_) => BoardError::Store(busy),
        other => {
            tracing::error!(error = %other.message(), "board: commit failed, outcome unknown");
            BoardError::OutcomeUnknown
        }
    })
}

/// The request's work in its transaction (everything but BEGIN, the clock and COMMIT).
async fn apply(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &Who,
    job: &Job,
) -> Result<Value, BoardError> {
    let sctx = ctx.store_ctx(Some(BOARD_HOST.to_string()), who.instance.clone());
    let ops = &db.board;
    let host = Some(BOARD_HOST);
    if let Some(team) = job.team() {
        // The store's own team-id rule, before Barycenter's first query with the name (a NUL
        // byte would otherwise fail in PostgreSQL as an internal error).
        board_store::check_team(team).map_err(StoreError::Invalid)?;
        refuse_foreign_home(db, c, team).await?;
    }
    // A write that may create its team: the quota is checked first (under the account's row
    // lock, so one account's concurrent first writes cannot overshoot it).
    let creating = match job.creating_team() {
        Some(team) => !team_exists(db, c, team).await?,
        None => false,
    };
    if creating {
        check_team_quota(db, c, who.account).await?;
    }
    let (value, audit) = match job {
        Job::Teams => {
            let mut teams = board_store::atomically!(&mut *c, |c| ops.teams(c)).await?;
            // Only this server's teams (see refuse_foreign_home).
            teams.retain(|t| t.get("homeHost").and_then(Value::as_str) == Some(BOARD_HOST));
            (json!({ "teams": teams }), None)
        }
        Job::Post { team, input } => {
            let mut v =
                board_store::atomically!(&mut *c, |c| ops.post(c, team, input, &sctx)).await?;
            meta::record_post(db, c, ctx, who.writer(), team, &v).await?;
            meta::decorate_posts(db, c, &mut v).await?;
            let a = Audit {
                action: "board.post".into(),
                target: format!("team:{team}"),
                detail: json!({ "team": team, "post": seq_of(&v), "task": input.task }),
            };
            (v, Some(a))
        }
        Job::Read { team, q } => {
            // Piece O: the filters may not tell which masked posts are whose.
            let q = &crate::worker_view::author_filter(db, c, who.account, team, q).await?;
            let mut v = board_store::atomically!(&mut *c, |c| ops.read(c, team, q, host)).await?;
            meta::decorate_posts(db, c, &mut v).await?;
            (v, None)
        }
        Job::TaskWrite { team, op, ext } => {
            task_write(db, c, ctx, &sctx, who, team, op, ext).await?
        }
        Job::TaskList { team, q, kind } => {
            let mut q = q.clone();
            let want = q
                .limit
                .unwrap_or(board_store::DEFAULT_LIST_LIMIT)
                .clamp(1, board_store::MAX_LIST_LIMIT);
            // Stage M3b: `discarded` is not a store state; the filter is applied to what the
            // store returns for open and failed (see StateFilter).
            let states = StateFilter::of(&mut q);
            let filtering = kind.is_some() || states.filters(db, c, team).await?;
            if filtering {
                q.limit = Some(board_store::MAX_LIST_LIMIT);
            }
            let mut v =
                board_store::atomically!(&mut *c, |c| ops.task_list(c, team, &q, &sctx)).await?;
            meta::after_read(db, c, ctx, &mut v).await?;
            meta::decorate_tasks(db, c, &mut v, ctx.now).await?;
            meta::decorate_for_caller(db, c, &mut v, who.account, who.runner.is_some()).await?;
            count_discarded(db, c, team, &mut v).await?;
            // This read's own expiry may have discarded a task the store just listed as open:
            // filter then too (the store's page was not widened for it; `matched` and `more`
            // are recounted from the page, `incomplete` when the store had more).
            let discarded_now = v
                .get("discarded")
                .and_then(Value::as_array)
                .is_some_and(|d| !d.is_empty());
            let filtering = filtering || (states.explicit && discarded_now);
            if filtering {
                filter_tasks(&mut v, want, |t| {
                    kind.as_deref()
                        .is_none_or(|k| t.get("type").and_then(Value::as_str) == Some(k))
                        && states.keeps(t)
                });
                if let Some(kind) = kind {
                    v["type"] = json!(kind);
                }
            }
            (v, None)
        }
        Job::TaskShow {
            team,
            seq,
            history,
            stale,
        } => {
            let mut v = board_store::atomically!(&mut *c, |c| ops
                .task_show(c, team, *seq, *history, *stale, &sctx))
            .await?;
            meta::after_read(db, c, ctx, &mut v).await?;
            meta::decorate_tasks(db, c, &mut v, ctx.now).await?;
            meta::decorate_for_caller(db, c, &mut v, who.account, who.runner.is_some()).await?;
            meta::decorate_permissions(db, c, &mut v).await?;
            (v, None)
        }
        Job::AttemptReport { team, seq, body } => {
            let target = match meta::lock_team(db, c, team).await? {
                Some(uid) => meta::load_target(db, c, &uid, *seq, ctx.now).await?,
                None => None,
            };
            let Some(t) = target else {
                return Err(BoardError::Store(StoreError::NotFound(format!(
                    "no task #{seq} in team {team}"
                ))));
            };
            let (mut v, check) = meta::report(db, c, ctx, &t, who.writer(), body).await?;
            let mut answer = json!({ "team": team, "task": seq });
            let mut detail = json!({ "team": team, "task": seq, "attempt": v.get("id") });
            // Stage M4b: the report crossed the task's own budget (tokens, or the server's
            // cost): the server ends the lease as its holder, as the sweeper's hold limit does
            // (a failure counted against maxAttempts, as a runner's `budget_exceeded`).
            let mut ended = false;
            if check == Some("budget_exceeded") {
                let id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
                let h = meta::Held {
                    task_uid: t.uid.clone(),
                    team: team.clone(),
                    seq: *seq,
                    epoch: t.lease_epoch,
                    attempt: id,
                };
                let out = release_as_holder(
                    db,
                    c,
                    ctx,
                    &h,
                    &who.actor,
                    &who.instance,
                    "budget_exceeded",
                    "the task's budget was used up (the server ended the lease)",
                )
                .await?;
                ended = out.released;
                answer["expired"] = json!(out.expired);
                meta::note_discarded(&mut answer, out.discarded);
                if let Some(a) = meta::attempts(db, c, &t.uid, Some(id)).await?.pop() {
                    v = a;
                }
                detail["budgetExceeded"] = json!(ended);
            }
            answer["budgetCheck"] = match check {
                Some("budget_exceeded") => {
                    json!({ "code": "budget_exceeded", "leaseEnded": ended })
                }
                Some(code) => json!({ "code": code }),
                None => Value::Null,
            };
            answer["attempt"] = v;
            let a = (!body.heartbeat_only() || ended).then(|| Audit {
                action: "board.task.attempt".into(),
                target: format!("task:{team}#{seq}"),
                detail,
            });
            (answer, a)
        }
        Job::Attempts { team, seq } => {
            let Some(uid) = meta::task_uid(db, c, team, *seq).await? else {
                return Err(BoardError::Store(StoreError::NotFound(format!(
                    "no task #{seq} in team {team}"
                ))));
            };
            let list = meta::attempts(db, c, &uid, None).await?;
            (json!({ "team": team, "task": seq, "attempts": list }), None)
        }
        Job::Gravity {
            account,
            before,
            limit,
        } => {
            let nick: Option<String> =
                sqlx::query_scalar(&db.s("SELECT nickname FROM @@.accounts WHERE uid = $1"))
                    .bind(account)
                    .fetch_optional(&mut *c)
                    .await
                    .map_err(|e| db_err(db, e))?;
            let unknown =
                || BoardError::Store(StoreError::NotFound(format!("no account {account}")));
            let Some(nick) = nick else {
                return Err(unknown());
            };
            // Stage M4g: another account's events only when the score pages show it to this
            // caller (listed, neither suspended nor revoked); otherwise the same answer as an
            // unknown account. The account itself always gets its own.
            let own = *account == who.account;
            if !own && !crate::dashboard::account_visible(db, c, who.account, *account).await? {
                return Err(unknown());
            }
            let mut events = meta::gravity_events(db, c, *account, *before, *limit).await?;
            if !own {
                // No task or attempt identifiers about another account (`detail` carries the
                // attempt's facts too), and no suspended or revoked actor named.
                let actors: Vec<Uuid> = events
                    .iter()
                    .filter_map(|e| e["actor"]["uid"].as_str())
                    .filter_map(|u| Uuid::parse_str(u).ok())
                    .collect();
                let hidden = crate::dashboard::hidden_accounts(db, c, &actors).await?;
                for e in events.iter_mut().filter_map(Value::as_object_mut) {
                    for k in GRAVITY_EVENT_TASK_KEYS {
                        e.remove(*k);
                    }
                    let gone = e
                        .get("actor")
                        .and_then(|a| a["uid"].as_str())
                        .and_then(|u| Uuid::parse_str(u).ok())
                        .is_some_and(|u| hidden.contains(&u));
                    if gone {
                        e.insert("actor".into(), Value::Null);
                    }
                }
            }
            let next = if events.len() as i64 == *limit {
                events.last().and_then(|e| e.get("id")).cloned()
            } else {
                None
            };
            (
                json!({ "account": { "uid": account.to_string(), "nickname": nick }, "events": events, "next": next }),
                None,
            )
        }
        Job::Events { team, q } => (
            board_store::atomically!(&mut *c, |c| ops.team_events(c, team, q, host)).await?,
            None,
        ),
        Job::LeaseTick {
            alive,
            lease,
            tasks,
            complete,
        } => {
            let runner = who.runner.unwrap_or_default();
            let (held, mut lost) = meta::tick_check(db, c, runner, who.account, tasks).await?;
            // Lock order everywhere: team row, then task row, then attempt row. Releases (which
            // take team locks) come first; renewals take task rows, then attempt rows.
            let mut released = Vec::new();
            let mut expired = Vec::new();
            let mut discarded = Vec::new();
            if *complete {
                let keep: Vec<&str> = held.iter().map(|h| h.task_uid.as_str()).collect();
                for h in meta::held_through(db, c, runner, who.account).await? {
                    if keep.contains(&h.task_uid.as_str()) {
                        continue;
                    }
                    let out = release_as_holder(
                        db,
                        c,
                        ctx,
                        &h,
                        &who.actor,
                        &who.instance,
                        "not_held",
                        "not_held: the runner's complete lease tick did not list it",
                    )
                    .await?;
                    expired.extend(out.expired);
                    discarded.extend(out.discarded);
                    if out.released {
                        released.push(json!({ "team": h.team, "seq": h.seq, "leaseEpoch": h.epoch, "reason": "not_held" }));
                    }
                }
            }
            let mut v = if tasks.is_empty() && !*complete {
                // An alive-only tick (the M1 meaning, what MCP lead agents send): every lease
                // held through this runner, and their attempts get a heartbeat too (else the
                // sweeper would take a working lead, which reports no presence, for gone).
                let mut ids: Vec<i64> = Vec::new();
                if alive.contains(&who.actor.id) {
                    ids = meta::held_through(db, c, runner, who.account)
                        .await?
                        .iter()
                        .map(|h| h.attempt)
                        .collect();
                }
                let v = board_store::atomically!(&mut *c, |c| ops.lease_tick(
                    c,
                    &who.instance,
                    alive,
                    sctx.now,
                    *lease
                ))
                .await?;
                meta::tick_heartbeat(db, c, ctx, &ids).await?;
                v
            } else {
                // Only the listed tasks whose epoch checked out, one guarded renewal each
                // (the store's adopt onto the same instance; its lease_tick would renew every
                // task held through the runner, listed or not). The check above ran without
                // the team lock: an entry the store no longer holds through this runner (a
                // rescue or release committed meanwhile) is not renewed and goes to `lost`.
                let mut renewed = 0u64;
                for h in &held {
                    let item = [LeaseItem {
                        id: h.task_uid.clone(),
                        instance: who.instance.clone(),
                    }];
                    let r = board_store::atomically!(&mut *c, |c| ops.lease_apply(
                        c,
                        &who.instance,
                        &item,
                        &[],
                        sctx.now,
                        *lease,
                        host
                    ))
                    .await?;
                    if r.get("adopted").and_then(Value::as_u64) == Some(1) {
                        renewed += 1;
                        meta::tick_heartbeat(db, c, ctx, &[h.attempt]).await?;
                    } else {
                        lost.push(json!({ "team": h.team, "seq": h.seq, "leaseEpoch": h.epoch }));
                    }
                }
                let holders = board_store::atomically!(&mut *c, |c| ops
                    .lease_holders(c, &who.instance))
                .await?;
                json!({ "renewed": renewed, "holders": holders })
            };
            v["lost"] = json!(lost);
            if *complete {
                v["released"] = json!(released);
            }
            if !expired.is_empty() {
                v["expired"] = json!(expired);
            }
            meta::note_discarded(&mut v, discarded);
            let renewed = v.get("renewed").and_then(Value::as_i64).unwrap_or(0);
            // A tick that renewed and released nothing wrote nothing: no audit row.
            let a = (renewed > 0 || !released.is_empty()).then(|| Audit {
                action: "board.lease.tick".into(),
                target: format!("runner:{}", who.instance),
                detail: json!({ "renewed": renewed, "released": released.len() }),
            });
            (v, a)
        }
        Job::Supervise {
            team,
            seq,
            action,
            epoch,
        } => {
            crate::supervision::supervise(db, c, ctx, &sctx, who, team, *seq, *action, *epoch)
                .await?
        }
        Job::ForceRelease {
            team,
            seq,
            reason,
            epoch,
        } => {
            crate::supervision::force_release(
                db,
                c,
                ctx,
                &sctx,
                who,
                team,
                *seq,
                reason.as_deref(),
                *epoch,
            )
            .await?
        }
        Job::Ask {
            team,
            seq,
            epoch,
            text,
            timeout,
        } => {
            crate::questions::ask(db, c, ctx, &sctx, who, team, *seq, *epoch, text, *timeout)
                .await?
        }
        Job::Answer {
            team,
            seq,
            question,
            text,
            epoch,
        } => {
            crate::questions::answer(db, c, ctx, &sctx, who, team, *seq, *question, text, *epoch)
                .await?
        }
        Job::Withdraw {
            team,
            seq,
            question,
            epoch,
        } => {
            crate::questions::withdraw(db, c, ctx, &sctx, who, team, *seq, *question, *epoch)
                .await?
        }
        Job::Questions { team, seq } => (crate::questions::of_task(db, c, team, *seq).await?, None),
        Job::Waiting { after, limit } => (
            crate::questions::waiting(db, c, ctx.now, who, *after, *limit).await?,
            None,
        ),
        Job::ApprovalRequest { team, seq, ask } => {
            crate::approvals::request(db, c, ctx, &sctx, who, team, *seq, ask).await?
        }
        Job::Decide {
            team,
            seq,
            approval,
            approve,
            reason,
            epoch,
        } => {
            crate::approvals::decide(
                db,
                c,
                ctx,
                &sctx,
                who,
                team,
                *seq,
                *approval,
                *approve,
                reason.as_deref(),
                *epoch,
            )
            .await?
        }
        Job::ApprovalWithdraw {
            team,
            seq,
            approval,
            epoch,
        } => {
            crate::approvals::withdraw(db, c, ctx, &sctx, who, team, *seq, *approval, *epoch)
                .await?
        }
        Job::Approvals { team, seq } => (
            crate::approvals::of_task(db, c, who, team, *seq).await?,
            None,
        ),
        Job::ApprovalsWaiting { after, limit } => (
            crate::approvals::waiting(db, c, ctx.now, who, *after, *limit).await?,
            None,
        ),
        Job::CheckRequest {
            team,
            seq,
            epoch,
            checkpoint,
        } => crate::checks::request(db, c, ctx, who, team, *seq, *epoch, checkpoint).await?,
        Job::CheckClaim { team, seq, check } => {
            crate::checks::claim(db, c, ctx, who, team, *seq, *check).await?
        }
        Job::CheckResult {
            team,
            seq,
            check,
            outcome,
        } => crate::checks::result(db, c, ctx, who, team, *seq, *check, outcome).await?,
        Job::Checks { team, seq, check } => (
            crate::checks::of_task(db, c, who, team, *seq, *check, ctx.now).await?,
            None,
        ),
        Job::LandingPost { team, seq, body } => {
            crate::landing::post(db, c, ctx, who, team, *seq, body).await?
        }
        Job::LandingDecide {
            team,
            seq,
            landing,
            confirm,
            person,
            revision,
        } => {
            crate::landing::decide(
                db, c, ctx, who, team, *seq, *landing, *confirm, *person, *revision,
            )
            .await?
        }
        Job::Landings { team, seq } => (
            crate::landing::of_task(db, c, ctx, who, team, *seq).await?,
            None,
        ),
    };
    // Stage M3d: a question whose attempt ended or whose task is no longer blocked closes in
    // the write that ended it, scoped to the team this request locked (reads and team-less
    // jobs never write here: the sweeper's own pass closes what they leave).
    let mut value = value;
    let mut closed: Vec<Value> = match value
        .as_object_mut()
        .and_then(|o| o.remove(crate::questions::CLOSED_KEY))
    {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    // Stage M3g: approval requests close the same way, in the same writes.
    let mut closed_approvals: Vec<Value> = match value
        .as_object_mut()
        .and_then(|o| o.remove(crate::approvals::CLOSED_KEY))
    {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    // Step S-R1: open checks of ended attempts close the same way (and checks a request
    // expired on its way).
    let mut closed_checks: Vec<Value> = match value
        .as_object_mut()
        .and_then(|o| o.remove(crate::checks::CLOSED_KEY))
    {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    if job.closes_questions() {
        closed.extend(crate::questions::close_stale(db, c, ctx.now, job.team()).await?);
        closed_approvals.extend(crate::approvals::close_stale(db, c, ctx.now, job.team()).await?);
        closed_checks.extend(crate::checks::close_stale(db, c, ctx.now, job.team()).await?);
    }
    // Stage M3c: a lead act moves the account's last lead activity (in this transaction: a
    // refused write moves nothing).
    if job.lead_act(who)
        && value.get(REFUSED_AFTER_COMMIT).is_none()
        && value.get(CONFLICT_AFTER_COMMIT).is_none()
    {
        meta::lead_activity(db, c, who.account, ctx.now).await?;
    }
    if creating {
        if let Some(team) = job.creating_team() {
            record_creator(db, c, team, who.account).await?;
        }
    }
    if let Some(a) = audit {
        accounts::audit(
            db,
            c,
            ctx,
            who.audit_actor(),
            &a.action,
            &a.target,
            a.detail,
        )
        .await
        .map_err(|e| match e {
            accounts::Error::Db(e) => db_err(db, e),
            other => StoreError::Internal(format!("audit: {other:?}")),
        })?;
    }
    // The change rows, as the last statement before COMMIT (changes.rs: ids in commit order).
    let mut list = changes_of(job, &value);
    list.extend(crate::questions::closed_changes(
        &closed,
        "question.withdrawn",
    ));
    list.extend(crate::approvals::closed_changes(
        &closed_approvals,
        "approval.withdrawn",
    ));
    list.extend(crate::checks::closed_changes(&closed_checks));
    // The sweeper reads as the server itself (nil account): its rows carry no actor.
    let actor = (!who.account.is_nil()).then_some(who.account);
    // Piece O: a suspended or revoked worker is not named to another member. After everything
    // above that reads the answer, and before the change rows (their head row stays locked
    // until COMMIT). The gravity events have their own rule (above), and the sweeper sends
    // its answers to nobody.
    if actor.is_some() && !matches!(job, Job::Gravity { .. }) {
        crate::worker_view::mask(db, c, who.account, &mut value).await?;
    }
    changes::record(db, c, ctx, actor, &list)
        .await
        .map_err(|e| db_err(db, e))?;
    Ok(value)
}

/// Key of an internal answer that is committed and then answered as 409 `discarded` (never
/// sent to a client).
const REFUSED_AFTER_COMMIT: &str = "__refusedAfterCommit";

/// Key of an internal answer that is committed and then answered as 409 `conflict` (stage
/// M3d: an answer to a question whose attempt this request found ended; the expiry and the
/// closing are kept). Never sent to a client.
pub(crate) const CONFLICT_AFTER_COMMIT: &str = "__conflictAfterCommit";

/// What [`release_as_holder`] did.
pub(crate) struct Released {
    /// The store released the task (it was still held through that runner).
    pub released: bool,
    /// Leases the store expired on the way (its `expired`; their attempts are ended).
    pub expired: Vec<Value>,
    /// Tasks this discarded (stage M3b): `{team, seq, reason, failures}` for the change rows.
    pub discarded: Vec<Value>,
}

/// Release a task through the store's own `release`, as its holder (the account's actor on
/// the runner's instance), on the server's initiative (stage M3a: a complete tick's
/// `not_held`, the sweeper's `runner_gone`). The open attempt ends as `expired` with
/// `reason`; `note` is the store event's text. Nothing happens unless the store still has the
/// task held by that owner through that runner (the caller holds no lock; the store's write
/// locks team row then task). The caller records the change rows.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn release_as_holder(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    h: &meta::Held,
    actor: &Actor,
    instance: &str,
    reason: &str,
    note: &str,
) -> Result<Released, BoardError> {
    let ops = &db.board;
    let sctx = ctx.store_ctx(Some(BOARD_HOST.to_string()), instance);
    let op = TaskOpInput {
        op: "release".into(),
        task: Some(h.seq),
        reason: Some(note.into()),
        ..Default::default()
    };
    let team = h.team.as_str();
    let nothing = || Released {
        released: false,
        expired: Vec::new(),
        discarded: Vec::new(),
    };
    let Some(team_uid) = meta::lock_team(db, c, team).await? else {
        return Ok(nothing());
    };
    // Still held by that owner through that runner, at that epoch (under the team lock).
    if !meta::still_held(db, c, &team_uid, h, instance).await? {
        return Ok(nothing());
    }
    let mut v =
        board_store::atomically!(&mut *c, |c| ops.task_write(c, team, &op, actor, &sctx)).await?;
    meta::after_read(db, c, ctx, &mut v).await?;
    let list = |k: &str| {
        v.get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let expired = list("expired");
    let mut discarded = list("discarded");
    let released = v.get("to").and_then(Value::as_str) == Some("open");
    if released {
        // The failure is counted in this same transaction (stage M3b); a force-release
        // (stage M3c) never counts.
        let count = meta::counts_as_failure(reason);
        discarded
            .extend(meta::end_attempt(db, c, ctx.now, team, &h.task_uid, reason, count).await?);
    }
    Ok(Released {
        released,
        expired,
        discarded,
    })
}

/// The change rows a job's answer implies (ids, seqs, states, types; never text).
fn changes_of(job: &Job, v: &Value) -> Vec<NewChange> {
    let mut out = changes_of_job(job, v);
    // Stage M3b: tasks this transaction discarded, after the rows of what discarded them.
    out.extend(changes::discarded_of(v));
    out
}

/// The fields an edit changes, by their request names (stage M3f: on the `task.edit` row).
fn edited_fields(op: &TaskOpInput, ext: &TaskExt) -> Vec<&'static str> {
    [
        ("title", op.title.is_some()),
        ("body", op.body.is_some()),
        ("priority", op.priority.is_some()),
        ("labels", op.labels.is_some()),
        ("review", op.review.is_some()),
        ("maxAttempts", op.max_attempts.is_some()),
        ("type", ext.kind.is_some()),
        ("decider", ext.decider.is_some()),
        ("product", ext.product.is_some()),
        ("repository", ext.repository.is_some()),
        ("workspace", ext.workspace.is_some()),
        ("baseRef", ext.base_ref.is_some()),
        ("budget", ext.budget.is_some()),
        ("scope", ext.scope.is_some()),
        ("capability", ext.capability.is_some()),
        ("minGravity", ext.min_gravity.is_some()),
        ("allowedPaths", ext.allowed_paths.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect()
}

fn changes_of_job(job: &Job, v: &Value) -> Vec<NewChange> {
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).map(String::from);
    // Step S-R1: a check's rows carry ids and states, never the output.
    let check_row = |team: &str, seq: i64, kind: &str| NewChange {
        team: team.to_string(),
        kind: kind.into(),
        task: Some(seq),
        state: s("/check/state"),
        detail: json!({
            "check": v.pointer("/check/id"),
            "attempt": v.pointer("/check/attempt"),
            "leaseEpoch": v.pointer("/check/leaseEpoch"),
            "state": v.pointer("/check/state"),
        }),
        ..Default::default()
    };
    match job {
        Job::CheckRequest { team, seq, .. } => vec![check_row(team, *seq, "check.requested")],
        // A claim refused after commit (its checkpoint is gone) has only its closing row.
        Job::CheckClaim { team, seq, .. } if v.pointer("/check/id").is_some() => {
            vec![check_row(team, *seq, "check.running")]
        }
        Job::CheckResult { team, seq, .. } => vec![check_row(team, *seq, "check.done")],
        // Step S-R2: ids and states only, never paths, findings or reasons.
        Job::LandingPost { team, seq, .. } | Job::LandingDecide { team, seq, .. } => {
            let state = v
                .pointer("/landing/state")
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![NewChange {
                team: team.clone(),
                kind: format!("landing.{state}"),
                task: Some(*seq),
                state: Some(state.to_string()),
                detail: json!({
                    "landing": v.pointer("/landing/id"),
                    "resultArtifact": v.pointer("/landing/resultArtifact"),
                    "attempt": v.pointer("/landing/attempt"),
                    "state": state,
                }),
                ..Default::default()
            }]
        }
        Job::Post { team, input } => vec![NewChange {
            team: team.clone(),
            kind: "post".into(),
            post: seq_of(v).as_i64(),
            task: input.task,
            ..Default::default()
        }],
        Job::TaskWrite { team, op, ext } => {
            let mut out = changes::expired_of(team, v);
            if let Some(seq) = v.pointer("/task/seq").and_then(Value::as_i64) {
                let mut detail = json!({ "from": v.get("from"), "to": v.get("to") });
                // Stage M3f: an edit names the fields it changed (names only, never values).
                if op.op.trim() == "edit" {
                    detail["fields"] = json!(edited_fields(op, ext));
                }
                out.push(NewChange {
                    team: team.clone(),
                    kind: format!("task.{}", op.op.trim().replace('-', "_")),
                    task: Some(seq),
                    task_type: s("/task/type"),
                    state: s("/task/state"),
                    detail,
                    ..Default::default()
                });
                out.extend(changes::supervision_ended_of(team, seq, v));
                out.extend(changes::orphan_of(team, seq, v));
            }
            out
        }
        Job::Supervise { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            out.extend(changes::supervision_ended_of(team, *seq, v));
            out.extend(changes::supervision_of(team, *seq, v));
            out.extend(changes::orphan_of(team, *seq, v));
            out
        }
        Job::ForceRelease { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            out.extend(changes::supervision_ended_of(team, *seq, v));
            if v.get("released").and_then(Value::as_bool) == Some(true) {
                out.push(changes::ended(team, *seq, "force_released"));
            }
            out.extend(changes::orphan_of(team, *seq, v));
            out
        }
        Job::Ask { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            out.push(NewChange {
                team: team.clone(),
                kind: "post".into(),
                post: v.pointer("/question/question/seq").and_then(Value::as_i64),
                task: Some(*seq),
                ..Default::default()
            });
            out.push(NewChange {
                team: team.clone(),
                kind: "task.block".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({ "from": v.get("from"), "to": v.get("to") }),
                ..Default::default()
            });
            out.push(NewChange {
                team: team.clone(),
                kind: "question.asked".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({
                    "question": v.pointer("/question/id"),
                    "post": v.pointer("/question/question/seq"),
                    "leaseEpoch": v.pointer("/question/leaseEpoch"),
                    "timeoutAt": v.pointer("/question/timeoutAt"),
                }),
                ..Default::default()
            });
            out
        }
        Job::Answer { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            if v.pointer("/question/id").is_none() {
                // Refused after commit (its attempt ended here): only the expiry's rows.
                return out;
            }
            out.extend(changes::supervision_ended_of(team, *seq, v));
            out.push(NewChange {
                team: team.clone(),
                kind: "post".into(),
                post: v.pointer("/question/answer/seq").and_then(Value::as_i64),
                task: Some(*seq),
                ..Default::default()
            });
            out.push(NewChange {
                team: team.clone(),
                kind: "question.answered".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({
                    "question": v.pointer("/question/id"),
                    "post": v.pointer("/question/answer/seq"),
                    "answeredBy": v.pointer("/question/answeredBy/account"),
                    "kind": v.pointer("/question/answeredBy/kind"),
                }),
                ..Default::default()
            });
            out.extend(changes::orphan_of(team, *seq, v));
            out
        }
        Job::Withdraw { team, seq, .. } => {
            let mut out = vec![NewChange {
                team: team.clone(),
                kind: "question.withdrawn".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({ "question": v.pointer("/question/id"), "reason": "withdrawn" }),
                ..Default::default()
            }];
            if v.get("from") != v.get("to") {
                out.push(NewChange {
                    team: team.clone(),
                    kind: "task.unblock".into(),
                    task: Some(*seq),
                    state: s("/task/state"),
                    detail: json!({ "from": v.get("from"), "to": v.get("to") }),
                    ..Default::default()
                });
            }
            out
        }
        Job::ApprovalRequest { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            out.push(NewChange {
                team: team.clone(),
                kind: "task.block".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({ "from": v.get("from"), "to": v.get("to") }),
                ..Default::default()
            });
            out.push(NewChange {
                team: team.clone(),
                kind: "approval.requested".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({
                    "approval": v.pointer("/approval/id"),
                    "risk": v.pointer("/approval/risk"),
                    "leaseEpoch": v.pointer("/approval/leaseEpoch"),
                    "expiresAt": v.pointer("/approval/expiresAt"),
                }),
                ..Default::default()
            });
            out
        }
        Job::Decide { team, seq, .. } => {
            let mut out = changes::expired_of(team, v);
            if v.pointer("/approval/id").is_none() {
                // Refused after commit (its attempt ended here): only the expiry's rows.
                return out;
            }
            out.extend(changes::supervision_ended_of(team, *seq, v));
            out.push(NewChange {
                team: team.clone(),
                kind: "approval.decided".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({
                    "approval": v.pointer("/approval/id"),
                    "risk": v.pointer("/approval/risk"),
                    "decision": v.pointer("/approval/state"),
                    "decidedBy": v.pointer("/approval/decidedBy/account"),
                    "kind": v.pointer("/approval/decidedBy/kind"),
                }),
                ..Default::default()
            });
            out.extend(changes::orphan_of(team, *seq, v));
            out
        }
        Job::ApprovalWithdraw { team, seq, .. } => {
            let mut out = vec![NewChange {
                team: team.clone(),
                kind: "approval.withdrawn".into(),
                task: Some(*seq),
                state: s("/task/state"),
                detail: json!({ "approval": v.pointer("/approval/id"),
                                "risk": v.pointer("/approval/risk"), "reason": "withdrawn" }),
                ..Default::default()
            }];
            if v.get("from") != v.get("to") {
                out.push(NewChange {
                    team: team.clone(),
                    kind: "task.unblock".into(),
                    task: Some(*seq),
                    state: s("/task/state"),
                    detail: json!({ "from": v.get("from"), "to": v.get("to") }),
                    ..Default::default()
                });
            }
            out
        }
        Job::TaskList { team, .. } | Job::TaskShow { team, .. } => changes::expired_of(team, v),
        Job::LeaseTick { .. } => {
            let mut out = changes::expired_of("", v);
            for r in v
                .get("released")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(team), Some(seq)) = (
                    r.get("team").and_then(Value::as_str),
                    r.get("seq").and_then(Value::as_i64),
                ) {
                    out.push(changes::ended(team, seq, "not_held"));
                }
            }
            out
        }
        Job::AttemptReport { team, seq, body } => {
            let mut out = Vec::new();
            if !body.heartbeat_only() {
                out.push(NewChange {
                    team: team.clone(),
                    kind: "attempt".into(),
                    task: Some(*seq),
                    detail: json!({
                        "attempt": v.pointer("/attempt/id"),
                        "outcome": v.pointer("/attempt/outcome"),
                        "leaseEpoch": v.pointer("/attempt/leaseEpoch"),
                    }),
                    ..Default::default()
                });
            }
            // Stage M4b: the server ended the lease (the task's budget): the same
            // `task.expired` row as the sweeper's ends, with the leases expired on the way.
            if v.pointer("/budgetCheck/leaseEnded") == Some(&json!(true)) {
                out.extend(changes::expired_of(team, v));
                out.push(changes::ended(team, *seq, "budget_exceeded"));
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Expire the team's ran-out leases through the store's own list (limit 1: the store expires
/// every ran-out lease of the team, the caller's own included); their attempts end and their
/// failures are counted in this transaction. The expired and discarded entries are collected
/// for the answer.
pub(crate) async fn expire_first(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    team: &str,
    expired: &mut Vec<Value>,
    discarded: &mut Vec<Value>,
) -> Result<(), BoardError> {
    let ops = &db.board;
    let q = TaskListQuery {
        limit: Some(1),
        ..Default::default()
    };
    let mut listed =
        board_store::atomically!(&mut *c, |c| ops.task_list(c, team, &q, sctx)).await?;
    meta::after_read(db, c, ctx, &mut listed).await?;
    if let Some(e) = listed.get("expired").and_then(Value::as_array) {
        expired.extend(e.iter().cloned());
    }
    if let Some(d) = listed.get("discarded").and_then(Value::as_array) {
        discarded.extend(d.iter().cloned());
    }
    Ok(())
}

/// The `warning` of an added task whose workspace is `local` (or unset) and that names no
/// repository: the board takes it, but a runner works on a `local` task only in a repository
/// its own settings list, and another account's runner never takes a `local` task.
pub const LOCAL_WITHOUT_REPOSITORY: &str = "no runner takes this task: its workspace is local (the default) but it names no repository; edit it to name a repository a runner lists under [[repositories]] in its settings, or set workspace none if it needs no files";

/// Whether an add leaves the task `local` without a repository (see [`LOCAL_WITHOUT_REPOSITORY`]).
fn local_without_repository(ext: &TaskExt) -> bool {
    matches!(ext.workspace.as_deref(), None | Some("local")) && ext.repository.is_none()
}

/// One task write: the decision check and the epoch check (under the team row lock, before
/// the store call), the store call with only what the check granted, then Barycenter's rows
/// (meta, attempts, times, gravity) and the audit row, all in the request's transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn task_write(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    sctx: &board_store::Ctx,
    who: &Who,
    team: &str,
    op: &TaskOpInput,
    ext: &TaskExt,
) -> Result<(Value, Option<Audit>), BoardError> {
    let ops = &db.board;
    let mut op = op.clone();
    let name = op.op.trim().to_string();
    let claim_next = op.next;
    let mut actor = who.actor.clone();
    let mut target: Option<meta::Target> = None;
    let mut granted = meta::Granted::default();
    let mut write_only = false;
    if let Some(Decider::Lead(u)) = &ext.decider {
        // The named lead must be an account that can decide now: not revoked, not suspended.
        let state: Option<(bool, bool)> = sqlx::query_as(&db.s(
            "SELECT revoked_at IS NOT NULL, suspended_until IS NOT NULL AND suspended_until > $2
             FROM @@.accounts WHERE uid = $1",
        ))
        .bind(u)
        .bind(ctx.now)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        match state {
            None => {
                return Err(BoardError::invalid(format!(
                    "decider lead:{u} is not an account on this server"
                )))
            }
            Some((true, _)) => {
                return Err(BoardError::invalid(format!(
                    "decider lead:{u} is a revoked account: it cannot decide"
                )))
            }
            Some((_, true)) => {
                return Err(BoardError::invalid(format!(
                    "decider lead:{u} is suspended: it cannot decide now"
                )))
            }
            Some(_) => {}
        }
    }
    let mut pre_expired: Vec<Value> = Vec::new();
    let mut pre_discarded: Vec<Value> = Vec::new();
    let mut lease_ended: Option<Value> = None;
    let mut preempted = false;
    if name != "add" {
        if let Some(team_uid) = meta::lock_team(db, c, team).await? {
            if op.task.is_none() && claim_next {
                // Every claim-next, typed or not, is Barycenter's pick (stage M3b: the store's
                // own pick would take a discarded task, which the store sees as open).
                let labels = board_store::clean_labels(op.labels.as_deref().unwrap_or(&[]))
                    .map_err(StoreError::Invalid)?;
                // Expire the team's ran-out leases first, as the store's claim-next does (the
                // caller's own included).
                expire_first(db, c, ctx, sctx, team, &mut pre_expired, &mut pre_discarded).await?;
                // Stage M4a: what this runner declared, and its open attempts against its
                // poolMax (a full runner gets nothing, like a board with nothing ready).
                let trust = meta::RunnerTrust::load(db, c, who.runner).await?;
                if let Some(full) = pool_full(db, c, who.runner, &trust, None).await? {
                    let mut none = json!({
                        "action": "claim", "task": Value::Null, "expired": pre_expired,
                        "none": full,
                    });
                    meta::note_discarded(&mut none, pre_discarded);
                    return Ok((none, None));
                }
                // Stage M4b: a runner past its declared daily cap for other accounts' work
                // takes only its own account's tasks (the issuer's daily limit is in the query).
                let foreign_spent = match who.runner {
                    Some(r) => crate::budget::runner_foreign_exhausted(db, c, r)
                        .await?
                        .is_some(),
                    None => false,
                };
                // Stage M4f: a paused runner (or account) takes only its own account's tasks.
                let foreign_spent = foreign_spent
                    || crate::blocks::paused_until(db, c, who.account, who.runner)
                        .await?
                        .is_some();
                let prio = crate::blocks::Gate::load(db, c, who.account).await?;
                match meta::pick(
                    db,
                    c,
                    &team_uid,
                    ext.kind.as_deref(),
                    &labels,
                    who.account,
                    &trust,
                    foreign_spent,
                    &prio,
                )
                .await?
                {
                    Some(seq) => {
                        op.task = Some(seq);
                        op.next = false;
                        op.labels = None;
                    }
                    None => {
                        let mut none = match &ext.kind {
                            Some(kind) => json!({
                                "action": "claim", "task": Value::Null, "expired": pre_expired,
                                "none": format!("no open task of type {kind} is ready"),
                            }),
                            None => {
                                meta::none_ready(db, c, &team_uid, &labels, pre_expired).await?
                            }
                        };
                        meta::note_discarded(&mut none, pre_discarded);
                        return Ok((none, None));
                    }
                }
            }
            if let Some(seq) = op.task {
                target = meta::load_target(db, c, &team_uid, seq, ctx.now).await?;
                // Stage M3b: a direct claim of a task whose lease ran out would have the store
                // expire that lease and hand the task over in one write, so a last allowed
                // failure would never mark it. Expire first (the caller's own lease
                // included, as claim-next does), then look at the task again.
                let ran_out = target.as_ref().is_some_and(|t| {
                    matches!(t.state.as_str(), "claimed" | "blocked")
                        && t.lease_until.is_some_and(|u| u < sctx.now)
                });
                if name == "claim" && ran_out {
                    expire_first(db, c, ctx, sctx, team, &mut pre_expired, &mut pre_discarded)
                        .await?;
                    target = meta::load_target(db, c, &team_uid, seq, ctx.now).await?;
                }
            }
        }
        // Stage M3c: a live supervision lease whose holder can no longer decide is void; a
        // decision ends it instead of being blocked by it.
        if matches!(name.as_str(), "approve" | "reject") {
            if let Some(t) = target.as_mut().filter(|t| meta::holder_ineligible(t)) {
                lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "not_eligible").await?;
                t.supervisor = None;
            }
        }
        // Stage M4a (review fix): a claim with no task the rules could check (no such team or
        // task homed here) never reaches the store unchecked: a direct claim is the store's own
        // 404 text, a claim-next in a team not homed here claims nothing (the store's shape).
        if name == "claim" && target.is_none() {
            if let Some(n) = op.task {
                return Err(BoardError::Store(StoreError::NotFound(format!(
                    "no task #{n} in team {team}"
                ))));
            }
            let none = json!({
                "action": "claim", "task": Value::Null, "open": 0, "waiting": 0,
                "expired": [], "none": "no open task to claim",
            });
            return Ok((none, None));
        }
        if let Some(t) = &target {
            // Stage M3b: a discarded task is never claimed (its store state is open).
            if name == "claim" && t.discarded() {
                let msg = format!(
                    "#{} is discarded: its attempts are used up; its decider can retry it",
                    t.seq
                );
                if pre_expired.is_empty() && pre_discarded.is_empty() {
                    return Err(BoardError::Discarded(msg));
                }
                // The expiry above wrote (and may have discarded this very task): it is kept,
                // with its change rows, and the claim is refused after the commit.
                let mut v =
                    json!({ "action": "claim", "task": Value::Null, "expired": pre_expired });
                meta::note_discarded(&mut v, pre_discarded);
                v[REFUSED_AFTER_COMMIT] = json!(msg);
                return Ok((v, None));
            }
            // Stage M4a: every claim (direct, or the task claim-next picked) passes the trust
            // rule and the runner's pool cap, under the team row lock, before the store call.
            if name == "claim" {
                write_only = claim_gate(db, c, who, t).await?;
            }
            granted = meta::rights(&name, &op, ext, t, who.account, who.lead_channel)?;
            granted.write_only = write_only;
            if name == "edit" {
                // Stage M4a (review fix): only the issuer widens who may run the task.
                meta::trust_edit_gate(t, ext, who.account, who.runner.is_none())?;
                // Base fields: only the issuer's account repoints where the base comes from.
                meta::base_fields_gate(t, ext, who.account)?;
                // Stage M4f (review fix): lowering or clearing `minGravity` widens who may run
                // it: only the issuer does that.
                if let Some(new) = ext.min_gravity {
                    crate::blocks::min_gravity_edit_gate(db, c, t, new, who.account).await?;
                }
            }
            actor.root = granted.root;
            // The issuer deciding on its own account's work (checked above): the store refuses
            // an owner's approve or reject unless the actor is its "person" (`root` does not
            // pass it), and that flag is only read by the store's checks, never stored. Set
            // for this one call, for approve and reject only.
            if granted.self_decided && matches!(name.as_str(), "approve" | "reject") {
                actor.human = true;
            }
            // Stage M3c: while a supervision lease is held, only its holder decides.
            // The decider by right pre-empts a lease taken through the orphan fallback.
            if matches!(name.as_str(), "approve" | "reject")
                && meta::supervision_gate(t, who.account, ext.supervisor_epoch, &name)?.is_some()
            {
                lease_ended = meta::end_lease(db, c, &t.uid, ctx.now, "preempted").await?;
                preempted = true;
            }
            // Stage M3c: a decision through the orphan fallback says why in the task's history
            // (the store's event note).
            if granted.orphan {
                op.reason = Some(meta::orphan_note(op.reason.as_deref(), db.orphan_after));
            }
            if meta::needs_epoch(&name) {
                meta::check_epoch(db, c, t, ext.lease_epoch, who.writer()).await?;
            }
            // Step S-R2: another account's bundle result is approved only once it is landed.
            if name == "approve" {
                crate::landing::approve_gate(db, c, t).await?;
            }
            // Review fix: a rejected or cancelled result's landing is not the accepted result.
            if matches!(name.as_str(), "reject" | "cancel") {
                crate::landing::supersede(db, c, &t.uid).await?;
            }
            // Stage M4j (S-W1): the result of another account's bundle attempt is tied to the
            // attempt: it names that attempt's stored result artifact, and no branch or commit.
            let foreign_bundle =
                t.foreign_to(who.account) && t.workspace.as_deref() == Some("bundle");
            if ext.no_changes {
                // Part A of S-R2: only another account's bundle attempt ends "no changes", with
                // a summary and nothing to land.
                if !foreign_bundle {
                    return Err(BoardError::invalid(format!(
                        "#{}: result.noChanges is only for another account's bundle task (submit your own work as before)",
                        t.seq
                    )));
                }
                if let Some(why) = meta::no_changes_refusal(t, op.result.as_ref()) {
                    return Err(BoardError::ResultArtifact(why));
                }
                // Review fix: nothing to land also means no result uploaded for this attempt
                // (under the lock an upload's finish takes).
                if let Some(why) = meta::no_changes_uploaded(db, c, t).await? {
                    return Err(BoardError::ResultArtifact(why));
                }
            } else if name == "done" && foreign_bundle {
                // Review fix (S-R2): another account's bundle work always passes review, so its
                // result is landed before it is accepted; `done` would skip the landing.
                return Err(BoardError::Landing(
                    "review_required",
                    format!(
                        "#{}: another account's bundle work is finished with submit (it goes through review and landing), not done",
                        t.seq
                    ),
                ));
            } else if name == "submit" && foreign_bundle {
                if let Some(why) =
                    meta::result_artifact_refusal(db, c, t, op.result.as_ref()).await?
                {
                    return Err(BoardError::ResultArtifact(why));
                }
            }
        }
    }
    let mut v = match &target {
        Some(t) if name == "edit" && meta::meta_only_edit(&op, ext) => {
            meta::edit_meta_only(db, c, t, &actor, &op, ext).await?;
            let seq = t.seq;
            let show = board_store::atomically!(&mut *c, |c| ops
                .task_show(c, team, seq, false, None, sctx))
            .await?;
            json!({ "action": "edit", "from": t.state, "to": t.state, "task": show["task"], "expired": show["expired"] })
        }
        Some(t) if name == "retry" && t.discarded() && t.state == "open" => {
            // Stage M3b: the decider's retry (checked above) of a discarded task the store
            // still has open: nothing changes in the store; after_write clears the mark.
            let seq = t.seq;
            let show = board_store::atomically!(&mut *c, |c| ops
                .task_show(c, team, seq, false, None, sctx))
            .await?;
            json!({ "action": "retry", "from": "discarded", "to": "open", "task": show["task"], "expired": show["expired"] })
        }
        _ => {
            let mut v = board_store::atomically!(&mut *c, |c| ops
                .task_write(c, team, &op, &actor, sctx))
            .await?;
            if target.as_ref().is_some_and(meta::Target::discarded) {
                v["from"] = json!("discarded");
            }
            v
        }
    };
    meta::after_write(
        db,
        c,
        ctx,
        who.writer(),
        team,
        &name,
        &op,
        ext,
        target.as_ref(),
        granted,
        &mut v,
    )
    .await?;
    if !pre_expired.is_empty() {
        if let Some(e) = v.get_mut("expired").and_then(Value::as_array_mut) {
            e.extend(pre_expired);
        }
    }
    meta::note_discarded(&mut v, pre_discarded);
    meta::note_lease_ended(&mut v, lease_ended);
    if name == "add" && local_without_repository(ext) {
        v["warning"] = json!(LOCAL_WITHOUT_REPOSITORY);
    }
    if let Some(t) = target.as_ref().filter(|_| granted.orphan) {
        note_orphan(db, c, ctx, t, &name, &mut v).await?;
    }
    meta::decorate_tasks(db, c, &mut v, ctx.now).await?;
    let seq = op.task.map(Value::from).unwrap_or_else(|| seq_of(&v));
    let mut detail = json!({ "team": team, "task": seq });
    if let (Some(t), Some(d)) = (&target, &ext.decider) {
        detail["deciderFrom"] = json!(t.decider_text());
        detail["deciderTo"] = json!(d.as_db());
    }
    if granted.fallback {
        detail["deciderFallback"] = json!("decider_is_worker");
    }
    if granted.orphan {
        detail["deciderFallback"] = json!("issuer_silent");
    }
    if granted.self_decided {
        detail["selfDecided"] = json!(true);
        v["selfDecided"] = json!(true);
    }
    if preempted {
        detail["supervisionPreempted"] = json!(true);
    }
    let audit_name = if claim_next {
        "claim-next"
    } else {
        name.as_str()
    };
    let a = Audit {
        action: format!("board.task.{audit_name}"),
        target: match &seq {
            Value::Number(n) => format!("task:{team}#{n}"),
            _ => format!("team:{team}"),
        },
        detail,
    };
    // claim-next that found nothing ready claimed nothing: no audit row.
    let claimed_nothing = claim_next && !v.get("task").is_some_and(Value::is_object);
    Ok((v, (!claimed_nothing).then_some(a)))
}

/// Stage M4a: the runner's open attempts have reached its declared `poolMax` (Some: why). A
/// runner that never reported presence has no declared pool and is not capped here (it can
/// claim only its own account's tasks: see [`meta::RunnerTrust`]).
async fn pool_full(
    db: &Db,
    c: &mut PgConnection,
    runner: Option<Uuid>,
    trust: &meta::RunnerTrust,
    except: Option<&str>,
) -> Result<Option<String>, BoardError> {
    let (Some(runner), Some(max)) = (runner, trust.pool_max) else {
        return Ok(None);
    };
    let open = meta::open_attempts_of(db, c, runner, except).await?;
    Ok((open >= i64::from(max)).then(|| {
        format!("this runner already holds {open} open attempts, its declared poolMax is {max}: finish or release one first")
    }))
}

/// Stage M4a: may this caller's runner take a lease on `t` now? Another account's task only by
/// the trust rule ([`meta::foreign_refusal`]): 403 `not_in_scope`. Any task only below the
/// runner's declared `poolMax`: 409 `pool_full`. Stage M4j (S-W1): another account's `bundle`
/// task only once its base artifact is stored: 409 `base_missing`. Answers whether the claim
/// is granted through write-only mode ([`meta::granted_write_only`]).
async fn claim_gate(
    db: &Db,
    c: &mut PgConnection,
    who: &Who,
    t: &meta::Target,
) -> Result<bool, BoardError> {
    let trust = meta::RunnerTrust::load(db, c, who.runner).await?;
    let mut write_only = false;
    // Stage M4j (S-W2, review fix): a task with no issuer account (legacy) is in no company, so
    // a `companyOnly` runner never takes it. Every other runner claims it as before.
    if trust.company_only && t.issuer.is_none() {
        return Err(BoardError::NotInScope(format!(
            "#{} has no issuer account: {}",
            t.seq,
            meta::NOT_SAME_COMPANY
        )));
    }
    if t.foreign_to(who.account) {
        // Stage M4j (S-W2): the company is looked up only for a `companyOnly` runner.
        let same_company = match (trust.company_only, t.issuer) {
            (false, _) => true,
            (true, Some(issuer)) => {
                crate::company::same_company(db, c, who.account, issuer).await?
            }
            (true, None) => false,
        };
        if let Some(why) = meta::foreign_refusal(
            &t.scope,
            &t.capability,
            t.workspace.as_deref(),
            &trust,
            same_company,
        ) {
            return Err(BoardError::NotInScope(format!(
                "#{} is another account's task: {why}",
                t.seq
            )));
        }
        write_only = meta::granted_write_only(&t.capability, &trust);
        // Stage M4f: a paused runner (or account) takes no other account's task until then.
        if let Some(until) = crate::blocks::paused_until(db, c, who.account, who.runner).await? {
            return Err(BoardError::Paused(format!(
                "#{} is another account's task, and this runner is paused from other accounts' tasks after consecutive failures until {}",
                t.seq,
                crate::clock::rfc3339_us(&until)
            )));
        }
        // Stage M4f: a blocked pair never matches (either account's block list). Review fix:
        // the claimer learns of a block only when it is its own (executor side); an issuer's
        // block answers as an ordinary out-of-scope refusal.
        if let Some(issuer) = t.issuer {
            match crate::blocks::block_side(db, c, issuer, who.account).await? {
                Some(crate::blocks::BlockSide::Executor) => {
                    return Err(BoardError::Blocked(format!(
                        "#{} is another account's task, and this runner's account blocked its issuer (your executor block)",
                        t.seq
                    )))
                }
                Some(crate::blocks::BlockSide::Issuer) => {
                    return Err(BoardError::NotInScope(crate::blocks::not_offered(t.seq)))
                }
                None => {}
            }
        }
        // Stage M4f: the score-based rules (only with `[priority] enabled`).
        let gate = crate::blocks::Gate::load(db, c, who.account).await?;
        if let Some((code, why)) =
            crate::blocks::priority_refusal(db, c, &gate, &t.uid, t.seq).await?
        {
            return Err(BoardError::Priority(code, why));
        }
        let cooldown = db.foreign_hold_cooldown;
        if let Some(until) = meta::hold_cooldown_until(db, c, &t.uid, who.account, cooldown).await?
        {
            return Err(BoardError::HoldCooldown(format!(
                "#{}: the hold limit ended this account's last attempt on it; its runners may claim it again after {}",
                t.seq,
                crate::clock::rfc3339_us(&until)
            )));
        }
        // Stage M4j (S-W1): another account's runner never takes a bundle task it cannot start.
        if t.workspace.as_deref() == Some("bundle") && !meta::base_stored(db, c, &t.uid).await? {
            return Err(BoardError::BaseMissing(format!(
                "#{} is another account's bundle task, and its base is not stored yet: the issuer's runner uploads it first",
                t.seq
            )));
        }
        // Review fix (S-R2): another account's bundle work goes through review (and landing);
        // a bundle task without review is not offered to other accounts.
        if t.workspace.as_deref() == Some("bundle") && !t.needs_review {
            return Err(BoardError::Landing(
                "review_required",
                format!(
                    "#{} is a bundle task without review: another account's runner can take it only once its issuer sets review",
                    t.seq
                ),
            ));
        }
    }
    if let Some(full) = pool_full(db, c, who.runner, &trust, Some(&t.uid)).await? {
        return Err(BoardError::PoolFull(full));
    }
    // Daily limits (temporary refusals). The issuer's limit applies to every runner: its own
    // runners against their own usage only, other accounts' runners against the issuer's total.
    // A runner's cap for other accounts' work applies only to foreign claims.
    if let Some(issuer) = t.issuer {
        let own = !t.foreign_to(who.account);
        if let Some(why) = crate::budget::issuer_exhausted(db, c, issuer, own).await? {
            return Err(BoardError::BudgetExhausted(format!("#{}: {why}", t.seq)));
        }
    }
    if let (true, Some(runner)) = (t.foreign_to(who.account), who.runner) {
        if let Some(why) = crate::budget::runner_foreign_exhausted(db, c, runner).await? {
            return Err(BoardError::BudgetExhausted(format!(
                "#{} is another account's task: {why}",
                t.seq
            )));
        }
    }
    Ok(write_only)
}

/// Stage M3c: a decision made through the orphan fallback. The first one on the task sets
/// `orphan_fallback_at` and puts `orphanFallback` (`{issuer, decision}`, ids only) in the
/// answer, from which the `task.orphan_fallback` change row is made.
pub(crate) async fn note_orphan(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    t: &meta::Target,
    decision: &str,
    v: &mut Value,
) -> Result<(), BoardError> {
    if meta::note_orphan(db, c, &t.uid, ctx.now).await? {
        v["orphanFallback"] = json!({
            "issuer": t.issuer.map(|u| u.to_string()),
            "decision": decision,
        });
    }
    Ok(())
}

/// The list's state filter as Barycenter applies it (stage M3b). `discarded` is not a store
/// state: the store is asked for open and failed tasks instead, and only those shown as
/// `discarded` are kept from them; a task shown as `discarded` is kept only when `discarded`
/// was asked for (or no state was asked for at all). `open`, `failed`, `ready` and `waiting`
/// therefore never list a discarded task.
#[derive(Debug, Default)]
struct StateFilter {
    /// Some state (or `ready`) was asked for.
    explicit: bool,
    discarded: bool,
    /// `open` / `failed` were added for `discarded` only.
    added_open: bool,
    added_failed: bool,
    ready: bool,
    waiting: bool,
}

impl StateFilter {
    fn of(q: &mut TaskListQuery) -> StateFilter {
        let asked: Vec<String> = q
            .states
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let has = |s: &str| asked.iter().any(|a| a == s);
        let mut f = StateFilter {
            explicit: !asked.is_empty() || q.ready,
            discarded: has("discarded"),
            ready: q.ready || has("ready"),
            waiting: has("waiting"),
            ..Default::default()
        };
        if f.discarded {
            let mut states: Vec<String> = asked
                .iter()
                .filter(|s| *s != "discarded")
                .cloned()
                .collect();
            for (state, added) in [("open", &mut f.added_open), ("failed", &mut f.added_failed)] {
                if !has(state) {
                    states.push(state.into());
                    *added = true;
                }
            }
            q.states = states;
        }
        f
    }

    /// Whether the store's list needs Barycenter's filter: `discarded` was asked for, or a
    /// state was and the team has a discarded task (otherwise the store's answer is exact).
    async fn filters(&self, db: &Db, c: &mut PgConnection, team: &str) -> Result<bool, BoardError> {
        if self.discarded {
            return Ok(true);
        }
        if !self.explicit {
            return Ok(false);
        }
        sqlx::query_scalar(&db.s(
            "SELECT EXISTS (SELECT 1 FROM @@.task_meta m JOIN @@.tasks t ON t.id = m.task_uid
               JOIN @@.teams tm ON tm.uid = t.team_uid
             WHERE tm.team = $1 AND tm.home_host = $2 AND t.deleted_at IS NULL
               AND m.discarded_at IS NOT NULL AND t.state IN ('open','failed'))",
        ))
        .bind(team)
        .bind(BOARD_HOST)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))
    }

    fn keeps(&self, t: &Value) -> bool {
        let state = t.get("state").and_then(Value::as_str).unwrap_or("");
        match state {
            "discarded" => self.discarded || !self.explicit,
            "open" if self.added_open => {
                let waiting = t.get("waiting").and_then(Value::as_bool).unwrap_or(false);
                (self.ready && !waiting) || (self.waiting && waiting)
            }
            "failed" => !self.added_failed,
            _ => true,
        }
    }
}

/// The list's `counts` by shown state (stage M3b): `discarded` counts the team's discarded
/// tasks, which `open` and `failed` (the store's states for them) no longer count, nor
/// `waiting` (the store's count of open tasks with an unmet dependency).
async fn count_discarded(
    db: &Db,
    c: &mut PgConnection,
    team: &str,
    v: &mut Value,
) -> Result<(), BoardError> {
    if !v.get("counts").is_some_and(Value::is_object) {
        return Ok(());
    }
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(&db.s(&format!(
        "SELECT t.state, count(*), count(*) FILTER (WHERE t.state = 'open' AND {})
         FROM @@.task_meta m JOIN @@.tasks t ON t.id = m.task_uid
           JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND tm.home_host = $2 AND t.deleted_at IS NULL
           AND m.discarded_at IS NOT NULL AND t.state IN ('open','failed')
         GROUP BY t.state",
        meta::UNMET_DEPS
    )))
    .bind(team)
    .bind(BOARD_HOST)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    let counts = &mut v["counts"];
    let lower = |counts: &mut Value, key: &str, n: i64| {
        let before = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
        counts[key] = json!((before - n).max(0));
    };
    let (mut all, mut waiting) = (0, 0);
    for (state, n, w) in rows {
        lower(counts, &state, n);
        all += n;
        waiting += w;
    }
    if counts.get("waiting").is_some() {
        lower(counts, "waiting", waiting);
    }
    counts["discarded"] = json!(all);
    Ok(())
}

/// Filters Barycenter applies to the store's list (`type=`, and stage M3b's `discarded`):
/// keep the tasks `keep` accepts, at most `want` of them. The store returns at most 500
/// tasks; when it had more (`more > 0`), matching tasks may be missing: the answer says
/// `incomplete: true`, `more: null`, and `matched` counts only what was seen.
fn filter_tasks(v: &mut Value, want: i64, keep: impl Fn(&Value) -> bool) {
    let store_more = v.get("more").and_then(Value::as_i64).unwrap_or(0);
    let Some(tasks) = v.get_mut("tasks").and_then(Value::as_array_mut) else {
        return;
    };
    tasks.retain(|t| keep(t));
    let matched = tasks.len() as i64;
    tasks.truncate(want.max(0) as usize);
    v["matched"] = json!(matched);
    if store_more > 0 {
        v["incomplete"] = json!(true);
        v["more"] = Value::Null;
    } else {
        v["incomplete"] = json!(false);
        v["more"] = json!((matched - want).max(0));
    }
}

// ── Requests ─────────────────────────────────────────────────────────────

/// A JSON body (empty: all defaults). Unknown fields are refused, so a client cannot slip in
/// actor fields.
fn parse_body<T: DeserializeOwned + Default>(raw: &Bytes) -> Result<T, BoardError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(raw)
        .map_err(|e| BoardError::invalid(format!("invalid request body: {e}")))
}

fn parse_query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, BoardError> {
    q.map(|Query(v)| v)
        .map_err(|e| BoardError::invalid(format!("invalid query: {}", e.body_text())))
}

fn parse_seq(raw: &str) -> Result<i64, BoardError> {
    raw.trim_start_matches('#')
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| BoardError::invalid(format!("not a task number: {raw}")))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PostBody {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    pub task: Option<i64>,
    pub team_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskBody {
    /// add / edit: the task's type; claim-next: only tasks of this type.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// add / edit: who decides (issuer, any_lead, lead:<account uid>).
    pub decider: Option<String>,
    /// add / edit: the product the task wants (`claude`, …); edit with "" clears it.
    pub product: Option<String>,
    /// add / edit: the repository the task works in (a name or a remote URL, never a
    /// credential); edit with "" clears it.
    pub repository: Option<String>,
    /// Worker operations: the epoch the claim returned (fencing).
    pub lease_epoch: Option<i64>,
    pub team_name: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub parent: Option<i64>,
    #[serde(default)]
    pub after: Vec<i64>,
    pub priority: Option<i64>,
    pub review: Option<bool>,
    pub labels: Option<Vec<String>>,
    pub max_attempts: Option<i64>,
    pub reason: Option<String>,
    pub error: Option<String>,
    pub result: Option<ResultBody>,
    pub on: Option<i64>,
    pub lease_ms: Option<i64>,
    /// `edit` only: refuse with 409 when the task's version is no longer this one.
    pub expected_version: Option<i64>,
    /// approve / reject (stage M3c): the supervision epoch the caller holds.
    pub supervisor_epoch: Option<i64>,
    /// add / edit (stage M3f): `local`, `git` or `none`; edit with "" clears it (`local`).
    pub workspace: Option<String>,
    /// add / edit (stage M3f): the ref the work starts from; edit with "" clears it.
    pub base_ref: Option<String>,
    /// add / edit (stage M3f): the task's own budget `{maxTokens, maxCostUsd}`; edit replaces
    /// it (`{}` clears it).
    pub budget: Option<Value>,
    /// add / edit (stage M4a): who may run the task, `own` (default) or `any`.
    pub scope: Option<String>,
    /// add / edit (stage M4a): `read`, `code` (default) or `secrets`.
    pub capability: Option<String>,
    /// add / edit (stage M4f): the lowest gravity score (points) another account's runner
    /// needs to claim it (only with `[priority] enabled`); `"none"` on edit clears it.
    pub min_gravity: Option<Value>,
    /// add / edit (S-R2): where another account's work may write (simple globs, at most 64);
    /// edit with `[]` clears it (no restriction). Only the issuer widens it.
    pub allowed_paths: Option<Vec<String>>,
}

impl TaskBody {
    /// The board text rules on every text field (422 before the store runs).
    fn check_text(&self) -> Result<(), BoardError> {
        let t = |f: &str, v: Option<&str>| board_text::check_opt(f, v).map_err(BoardError::invalid);
        t("teamName", self.team_name.as_deref())?;
        t("title", self.title.as_deref())?;
        t("body", self.body.as_deref())?;
        t("reason", self.reason.as_deref())?;
        t("error", self.error.as_deref())?;
        for l in self.labels.iter().flatten() {
            t("labels", Some(l))?;
        }
        if let Some(r) = &self.result {
            t("result.summary", r.summary.as_deref())?;
            t("result.body", r.body.as_deref())?;
            t("result.branch", r.branch.as_deref())?;
            t("result.commit", r.commit.as_deref())?;
            t("result.worktree", r.worktree.as_deref())?;
            t("result.checks", r.checks.as_deref())?;
            for (k, v) in &r.artifacts {
                t("result.artifacts", Some(k))?;
                t("result.artifacts", Some(v))?;
            }
        }
        Ok(())
    }

    fn into_op(
        self,
        op: &str,
        task: Option<i64>,
        next: bool,
    ) -> Result<(TaskOpInput, TaskExt), BoardError> {
        if self.expected_version.is_some() && op != "edit" {
            return Err(BoardError::invalid(
                "expectedVersion goes with edit only (the other operations check the task's state)",
            ));
        }
        self.check_text()?;
        let kind = match &self.kind {
            Some(_) if !(op == "add" || op == "edit" || next) => {
                return Err(BoardError::invalid(
                    "type goes with add, edit and claim-next only",
                ))
            }
            Some(k) => Some(meta::parse_type(k).map_err(BoardError::invalid)?),
            None => None,
        };
        let decider = match &self.decider {
            Some(_) if !(op == "add" || op == "edit") => {
                return Err(BoardError::invalid("decider goes with add and edit only"))
            }
            Some(d) => Some(Decider::parse(d).map_err(BoardError::invalid)?),
            None => None,
        };
        if self.supervisor_epoch.is_some() && !matches!(op, "approve" | "reject") {
            return Err(BoardError::invalid(
                "supervisorEpoch goes with approve, reject, supervise and force-release only",
            ));
        }
        if self.lease_epoch.is_some() && !meta::needs_epoch(op) {
            return Err(BoardError::invalid(format!(
                "leaseEpoch goes with the worker operations only ({})",
                meta::EPOCH_OPS.join(", ")
            )));
        }
        let routing = |f: &str| {
            if !(op == "add" || op == "edit") {
                return Err(BoardError::invalid(format!(
                    "{f} goes with add and edit only"
                )));
            }
            Ok(())
        };
        let product = match &self.product {
            Some(p) => {
                routing("product")?;
                if p.trim().is_empty() && op == "edit" {
                    Some(String::new())
                } else {
                    Some(meta::check_product(p).map_err(BoardError::invalid)?)
                }
            }
            None => None,
        };
        let repository = match &self.repository {
            Some(r) => {
                routing("repository")?;
                if r.trim().is_empty() && op == "edit" {
                    Some(String::new())
                } else {
                    Some(meta::check_repository("repository", r).map_err(BoardError::invalid)?)
                }
            }
            None => None,
        };
        let workspace = match &self.workspace {
            Some(w) => {
                routing("workspace")?;
                if w.trim().is_empty() && op == "edit" {
                    Some(String::new())
                } else {
                    Some(meta::parse_workspace(w).map_err(BoardError::invalid)?)
                }
            }
            None => None,
        };
        let base_ref = match &self.base_ref {
            Some(r) => {
                routing("baseRef")?;
                if r.is_empty() && op == "edit" {
                    Some(String::new())
                } else {
                    Some(meta::check_ref_name("baseRef", r).map_err(BoardError::invalid)?)
                }
            }
            None => None,
        };
        let budget = match &self.budget {
            Some(b) => {
                routing("budget")?;
                Some(meta::TaskBudget::parse(b).map_err(BoardError::invalid)?)
            }
            None => None,
        };
        let scope = match &self.scope {
            Some(v) => {
                routing("scope")?;
                Some(meta::parse_scope(v).map_err(BoardError::invalid)?)
            }
            None => None,
        };
        let capability = match &self.capability {
            Some(v) => {
                routing("capability")?;
                Some(meta::parse_capability(v).map_err(BoardError::invalid)?)
            }
            None => None,
        };
        let min_gravity = match &self.min_gravity {
            Some(v) => {
                routing("minGravity")?;
                Some(crate::blocks::parse_min_gravity(v).map_err(BoardError::invalid)?)
            }
            None => None,
        };
        // Stage M3f: on add the workspace fields are all here; an edit is checked against the
        // stored ones (board_meta::update_meta_fields).
        if op == "add" {
            meta::check_workspace(
                workspace.as_deref(),
                repository.as_deref(),
                base_ref.as_deref(),
            )
            .map_err(BoardError::invalid)?;
        }
        // Part A of S-R2: `result.noChanges` goes with submit only; `false` is the same as
        // leaving it out.
        let no_changes = self
            .result
            .as_ref()
            .and_then(|r| r.no_changes)
            .unwrap_or(false);
        if no_changes && op != "submit" {
            return Err(BoardError::invalid(
                "result.noChanges goes with submit only",
            ));
        }
        let allowed_paths = match &self.allowed_paths {
            Some(list) => {
                routing("allowedPaths")?;
                Some(crate::landing::parse_allowed(list).map_err(BoardError::invalid)?)
            }
            None => None,
        };
        let ext = TaskExt {
            no_changes,
            allowed_paths,
            kind,
            decider,
            lease_epoch: self.lease_epoch,
            product,
            repository,
            supervisor_epoch: self.supervisor_epoch,
            workspace,
            base_ref,
            budget,
            scope,
            capability,
            min_gravity,
        };
        let input = TaskOpInput {
            op: op.to_string(),
            team_name: self.team_name,
            task,
            next,
            title: self.title,
            body: self.body,
            parent: self.parent,
            after: self.after,
            priority: self.priority,
            review: self.review,
            labels: self.labels,
            max_attempts: self.max_attempts,
            reason: self.reason,
            error: self.error,
            result: self.result.map(ResultBody::into_input),
            on: self.on,
            lease_ms: self.lease_ms,
            expected_version: self.expected_version,
        };
        Ok((input, ext))
    }
}

/// `result` of done/submit: the store's fields, unknown keys refused (422).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResultBody {
    pub summary: Option<String>,
    pub body: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub worktree: Option<String>,
    pub checks: Option<String>,
    #[serde(default)]
    pub artifacts: std::collections::BTreeMap<String, String>,
    /// `submit` of another account's bundle attempt only (write-only plan, part A of S-R2):
    /// "nothing needed changing". The result then carries the summary and no artifact; the
    /// attempt is marked `no_changes`. Never reaches the store.
    pub no_changes: Option<bool>,
}

impl ResultBody {
    fn into_input(self) -> ResultInput {
        ResultInput {
            summary: self.summary,
            body: self.body,
            branch: self.branch,
            commit: self.commit,
            worktree: self.worktree,
            checks: self.checks,
            artifacts: self.artifacts,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PostsQuery {
    pub since: Option<i64>,
    pub limit: Option<i64>,
    pub kind: Option<String>,
    pub author: Option<String>,
    pub search: Option<String>,
    pub exclude_author: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TasksQuery {
    /// Comma-separated states (stored ones and `waiting`, `ready`, `stale`).
    pub state: Option<String>,
    pub all: Option<bool>,
    /// Only tasks the caller's account owns.
    pub mine: Option<bool>,
    pub ready: Option<bool>,
    pub search: Option<String>,
    pub limit: Option<i64>,
    pub stale_ms: Option<i64>,
    /// Only tasks of this type.
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShowQuery {
    pub history: Option<bool>,
    pub stale_ms: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventsQ {
    pub limit: Option<i64>,
    pub since: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TickBody {
    /// The owners this runner still runs; each must be the caller's own actor id.
    #[serde(default)]
    pub alive: Vec<String>,
    pub lease_ms: Option<i64>,
    /// Optional: tasks whose lease epoch this tick checks (409 `lease_lost` when one is stale,
    /// nothing renewed); their attempts get a heartbeat.
    #[serde(default)]
    pub tasks: Vec<TickTask>,
    /// Stage M3a: `tasks` lists everything this runner still works on; every other task held
    /// through it is released (`not_held`) and named in the answer's `released`.
    #[serde(default)]
    pub complete: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TickTask {
    pub team: String,
    pub seq: i64,
    pub lease_epoch: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GravityQuery {
    pub account: Option<String>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

/// Default and largest page of gravity events.
pub const GRAVITY_PAGE: i64 = 50;
pub const GRAVITY_PAGE_MAX: i64 = 200;

/// The keys of a gravity event that name a task or an attempt, left out of another account's
/// events (stage M4g).
const GRAVITY_EVENT_TASK_KEYS: &[&str] = &["team", "taskUid", "task", "attemptId", "detail"];

// ── Handlers ─────────────────────────────────────────────────────────────

async fn list_teams(State(st): State<AppState>, caller: Caller) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    Ok(Json(
        run(&st.db, &who, &caller.request_id, &Job::Teams).await?,
    ))
}

/// Clearing a team tombstones every post of it. The store does not check who asks: the app
/// leaves it to the team's root tab or a person at that computer. No remote caller is a root
/// in this stage and a team is shared by every account, so nobody may clear one (403).
async fn clear_team(
    State(st): State<AppState>,
    caller: Caller,
    Path(_team): Path<String>,
) -> Result<Json<Value>, BoardError> {
    admit(&st, &caller, true)?;
    Err(BoardError::forbidden(
        "clearing a team is not available on the server: it is for the team's root tab, and no remote caller is one yet",
    ))
}

async fn add_post(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::CREATED)?;
    let b: PostBody = parse_body(&raw)?;
    for (f, v) in [
        ("kind", Some(b.kind.as_str())),
        ("text", Some(b.text.as_str())),
        ("teamName", b.team_name.as_deref()),
    ] {
        board_text::check_opt(f, v).map_err(BoardError::invalid)?;
    }
    let input = PostInput {
        team_name: b.team_name,
        author_id: who.actor.id.clone(),
        author_name: who.actor.name.clone(),
        author_cli: None,
        kind: b.kind,
        text: b.text,
        task: b.task,
        root: false,
    };
    let job = Job::Post { team, input };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::CREATED,
        keyed,
    )
    .await
}

async fn read_posts(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    q: Result<Query<PostsQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    let q = ReadQuery {
        since: q.since,
        limit: q.limit,
        kind: q.kind,
        author: q.author,
        search: q.search,
        exclude_author: q.exclude_author,
        cursor_tab: None,
    };
    Ok(Json(
        run(&st.db, &who, &caller.request_id, &Job::Read { team, q }).await?,
    ))
}

async fn add_task(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::CREATED)?;
    let (op, ext) = parse_body::<TaskBody>(&raw)?.into_op("add", None, false)?;
    crate::artifacts::bundle_allowed(&st.db, ext.workspace.as_deref())
        .map_err(BoardError::ArtifactsOff)?;
    let job = Job::TaskWrite {
        team,
        op: Box::new(op),
        ext,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::CREATED,
        keyed,
    )
    .await
}

async fn claim_next(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    refuse_session_worker(&who, "claim-next")?;
    let (op, ext) = parse_body::<TaskBody>(&raw)?.into_op("claim", None, true)?;
    let job = Job::TaskWrite {
        team,
        op: Box::new(op),
        ext,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

async fn task_op(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, op)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let Some((_, store_op)) = TASK_OPS.iter().find(|(path, _)| *path == op) else {
        return Err(BoardError::Store(StoreError::NotFound(format!(
            "no task operation {op}"
        ))));
    };
    refuse_session_worker(&who, &op)?;
    let seq = parse_seq(&seq)?;
    let (op, ext) = parse_body::<TaskBody>(&raw)?.into_op(store_op, Some(seq), false)?;
    crate::artifacts::bundle_allowed(&st.db, ext.workspace.as_deref())
        .map_err(BoardError::ArtifactsOff)?;
    let job = Job::TaskWrite {
        team,
        op: Box::new(op),
        ext,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

async fn list_tasks(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    q: Result<Query<TasksQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    let kind = match &q.kind {
        Some(k) => Some(meta::parse_type(k).map_err(BoardError::invalid)?),
        None => None,
    };
    let q = TaskListQuery {
        states: q
            .state
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        all: q.all.unwrap_or(false),
        mine: q.mine.unwrap_or(false).then(|| who.actor.id.clone()),
        ready: q.ready.unwrap_or(false),
        search: q.search,
        limit: q.limit,
        stale_ms: q.stale_ms,
    };
    Ok(Json(
        run(
            &st.db,
            &who,
            &caller.request_id,
            &Job::TaskList { team, q, kind },
        )
        .await?,
    ))
}

async fn show_task(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    q: Result<Query<ShowQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    let q = parse_query(q)?;
    let job = Job::TaskShow {
        team,
        seq,
        history: q.history.unwrap_or(false),
        stale: q.stale_ms,
    };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

async fn team_events(
    State(st): State<AppState>,
    caller: Caller,
    Path(team): Path<String>,
    q: Result<Query<EventsQ>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    let q = EventsQuery {
        limit: q.limit,
        since: q.since,
    };
    Ok(Json(
        run(&st.db, &who, &caller.request_id, &Job::Events { team, q }).await?,
    ))
}

/// Renew the leases this runner holds. The instance is the runner of the token; every `alive`
/// owner must be the caller's own actor id (a runner only ever holds tasks for its account),
/// so a runner can neither renew nor see another runner's leases.
async fn lease_tick(
    State(st): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    if who.runner.is_none() {
        return Err(BoardError::forbidden(
            "a browser session holds no leases: lease ticks come from a runner's token",
        ));
    }
    let b: TickBody = parse_body(&raw)?;
    for t in &b.tasks {
        board_store::check_team(&t.team).map_err(BoardError::invalid)?;
    }
    if let Some(other) = b.alive.iter().find(|o| **o != who.actor.id) {
        return Err(BoardError::invalid(format!(
            "alive owner {other} is not this runner's: a runner renews only its own account's tasks"
        )));
    }
    let job = Job::LeaseTick {
        complete: b.complete,
        alive: b.alive,
        lease: b.lease_ms.unwrap_or(board_store::DEFAULT_LEASE_MS),
        tasks: b
            .tasks
            .into_iter()
            .map(|t| (t.team, t.seq, t.lease_epoch))
            .collect(),
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// The runner's report on its attempt (one route, not fields on the worker operations: a
/// report can come at any time, also after the result was submitted). Needs a computer token.
async fn report_attempt(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    refuse_session_worker(&who, "attempt")?;
    let seq = parse_seq(&seq)?;
    let body: AttemptBody = parse_body(&raw)?;
    body.check().map_err(BoardError::invalid)?;
    let job = Job::AttemptReport {
        team,
        seq,
        body: Box::new(body),
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// `POST …/supervise` (stage M3c).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SuperviseBody {
    #[serde(default)]
    pub action: String,
    pub supervisor_epoch: Option<i64>,
}

/// `POST …/force-release` (stage M3c).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForceReleaseBody {
    pub reason: Option<String>,
    pub supervisor_epoch: Option<i64>,
}

/// Take, renew or release a task's supervision lease (a person's session or any token).
async fn supervise_task(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let seq = parse_seq(&seq)?;
    let b: SuperviseBody = parse_body(&raw)?;
    let action = crate::supervision::Action::parse(&b.action).map_err(BoardError::invalid)?;
    let job = Job::Supervise {
        team,
        seq,
        action,
        epoch: b.supervisor_epoch,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// The decider (or the supervision holder) ends a task's open attempt and opens the task.
async fn force_release_task(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let seq = parse_seq(&seq)?;
    let b: ForceReleaseBody = parse_body(&raw)?;
    board_text::check_opt("reason", b.reason.as_deref()).map_err(BoardError::invalid)?;
    let job = Job::ForceRelease {
        team,
        seq,
        reason: b.reason,
        epoch: b.supervisor_epoch,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// Every attempt of a task, token numbers included (any member may read them).
async fn list_attempts(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    let job = Job::Attempts { team, seq };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

fn gravity_job(account: Uuid, q: GravityQuery) -> Result<Job, BoardError> {
    let limit = q.limit.unwrap_or(GRAVITY_PAGE);
    if !(1..=GRAVITY_PAGE_MAX).contains(&limit) {
        return Err(BoardError::invalid(format!(
            "limit must be 1-{GRAVITY_PAGE_MAX}"
        )));
    }
    Ok(Job::Gravity {
        account,
        before: q.before,
        limit,
    })
}

/// Gravity events about one account, newest first. Another account's only when the score pages
/// show it to the caller, and without task or attempt identifiers (stage M4g); hidden: the same
/// 404 as an unknown account.
async fn gravity_events(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<GravityQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let mut q = parse_query(q)?;
    let account = q
        .account
        .take()
        .ok_or_else(|| BoardError::invalid("account=<account uid> is required"))?;
    let account = Uuid::parse_str(account.trim())
        .map_err(|_| BoardError::invalid(format!("not an account uid: {account}")))?;
    let job = gravity_job(account, q)?;
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

async fn my_gravity_events(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<GravityQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    if q.account.is_some() {
        return Err(BoardError::invalid(
            "account goes with /v1/gravity/events; this route is the caller's own",
        ));
    }
    let job = gravity_job(who.account, q)?;
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

/// `GET /v1/gravity/scores` (stage M4e) query.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoresQuery {
    pub kind: Option<String>,
    #[serde(rename = "type")]
    pub task_type: Option<String>,
    pub product: Option<String>,
    pub model: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Default and largest page of gravity scores.
pub const SCORES_PAGE: i64 = 50;
pub const SCORES_PAGE_MAX: i64 = 200;

/// A read in its own transaction, at the database clock (stage M4e: scores are computed on read).
async fn gravity_read<F>(db: &Db, request_id: &str, f: F) -> Result<Value, BoardError>
where
    F: for<'c> FnOnce(
        &'c mut PgConnection,
        time::OffsetDateTime,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<Value, BoardError>> + Send + 'c>,
    >,
{
    let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
    let ctx = clock::Ctx::read(&mut tx, request_id)
        .await
        .map_err(|e| db_err(db, e))?;
    let v = f(&mut tx, ctx.now).await?;
    tx.rollback().await.map_err(|e| db_err(db, e))?;
    Ok(v)
}

/// Gravity scores (stage M4e): members only, nicknames only, never emails. Only the subjects
/// the score pages list (stage M4g): at least `min_events` scored events, account neither
/// suspended nor revoked, runner not revoked.
async fn gravity_scores(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<ScoresQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    let limit = q.limit.unwrap_or(SCORES_PAGE);
    if !(1..=SCORES_PAGE_MAX).contains(&limit) {
        return Err(BoardError::invalid(format!(
            "limit must be 1-{SCORES_PAGE_MAX}"
        )));
    }
    let offset = q.offset.unwrap_or(0);
    if !(0..=1_000_000).contains(&offset) {
        return Err(BoardError::invalid("offset must be 0-1000000"));
    }
    if let Some(k) = &q.kind {
        if !["account", "runner", "profile"].contains(&k.as_str()) {
            return Err(BoardError::invalid(
                "kind must be account, runner or profile",
            ));
        }
    }
    let clean = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let f = crate::gravity::Filter {
        kind: q.kind,
        task_type: clean(q.task_type),
        product: clean(q.product),
        model: clean(q.model),
        limit,
        offset,
    };
    let db = st.db.clone();
    let v = gravity_read(&st.db, &caller.request_id, |c, now| {
        Box::pin(async move { Ok(crate::dashboard::scores_json(&db, c, now, &f).await?) })
    })
    .await?;
    Ok(Json(v))
}

/// One subject's gravity score with every event behind it and its weight (stage M4e). Below
/// the minimum, a suspended or revoked account or a revoked runner: the same 404 as an unknown
/// subject, except to the subject's own account (stage M4g, as the profile page).
async fn gravity_score(
    State(st): State<AppState>,
    caller: Caller,
    Path(subject): Path<String>,
) -> Result<Json<Value>, BoardError> {
    let viewer = admit(&st, &caller, false)?.account;
    let s = crate::gravity::Subject::parse(subject.trim()).ok_or_else(|| {
        BoardError::invalid(
            "subject must be account:<uid>, runner:<uid> or profile:<uid>:<product>:<type>:<model>",
        )
    })?;
    let db = st.db.clone();
    let v = gravity_read(&st.db, &caller.request_id, |c, now| {
        Box::pin(async move {
            crate::dashboard::subject_json(&db, c, now, viewer, &s)
                .await?
                .ok_or_else(|| {
                    BoardError::Store(StoreError::NotFound(format!(
                        "no scored gravity events for {}",
                        s.id()
                    )))
                })
        })
    })
    .await?;
    Ok(Json(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn busy_runs_the_transaction_again_but_only_a_bounded_number_of_times() {
        let runs = AtomicU32::new(0);
        let r: Result<(), BoardError> = retry_busy(MAX_ATTEMPTS, |_| async {
            runs.fetch_add(1, Ordering::SeqCst);
            Err(BoardError::Store(StoreError::Busy("deadlock".into())))
        })
        .await;
        assert!(r.unwrap_err().is_busy());
        assert_eq!(runs.load(Ordering::SeqCst), MAX_ATTEMPTS);

        // Busy twice, then it goes through.
        let runs = AtomicU32::new(0);
        let r = retry_busy(MAX_ATTEMPTS, |attempt| {
            runs.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 3 {
                    Err(BoardError::Store(StoreError::Busy("serialization".into())))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;
        assert_eq!(r.unwrap(), 3);

        // Anything else is never retried.
        let runs = AtomicU32::new(0);
        let r: Result<(), BoardError> = retry_busy(MAX_ATTEMPTS, |_| async {
            runs.fetch_add(1, Ordering::SeqCst);
            Err(BoardError::Store(StoreError::Conflict("taken".into())))
        })
        .await;
        assert!(r.is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn every_store_error_kind_has_its_status_and_code() {
        let cases = [
            (StoreError::NotFound("n".into()), 404, "not_found"),
            (StoreError::Conflict("c".into()), 409, "conflict"),
            (StoreError::LeaseLost("l".into()), 409, "lease_lost"),
            (StoreError::Forbidden("f".into()), 403, "forbidden"),
            (StoreError::Invalid("i".into()), 422, "invalid"),
            (StoreError::Busy("b".into()), 503, "busy"),
            (StoreError::Unavailable("u".into()), 503, "unavailable"),
            (StoreError::Internal("x".into()), 500, "internal"),
        ];
        for (e, status, code) in cases {
            assert_eq!(status_of(&e).as_u16(), status, "{code}");
            assert_eq!(e.kind(), code);
            let r = BoardError::Store(e).into_response();
            assert_eq!(r.status().as_u16(), status);
            assert_eq!(
                r.headers().contains_key(RETRY_AFTER),
                status == 503,
                "{code}"
            );
        }
    }

    #[test]
    fn only_listed_operations_are_routed_and_add_is_not_one_of_them() {
        assert!(TASK_OPS
            .iter()
            .all(|(_, s)| board_store::Action::parse(s).is_some()));
        assert!(!TASK_OPS.iter().any(|(p, _)| *p == "add"));
    }
}

// ── Questions (stage M3d) ────────────────────────────────────────────────

/// `POST …/questions`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AskBody {
    pub lease_epoch: Option<i64>,
    #[serde(default)]
    pub text: String,
    pub timeout_secs: Option<i64>,
}

/// `POST …/questions/{id}/answer`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerBody {
    #[serde(default)]
    pub text: String,
    pub supervisor_epoch: Option<i64>,
}

/// `POST …/questions/{id}/withdraw`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WithdrawBody {
    pub lease_epoch: Option<i64>,
}

/// `GET /v1/questions`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitingQuery {
    pub waiting: Option<String>,
    pub after: Option<i64>,
    pub limit: Option<i64>,
}

fn parse_question(raw: &str) -> Result<i64, BoardError> {
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or_else(|| BoardError::invalid("question id must be a positive integer"))
}

/// The text of a question or an answer: the post rules (the store checks length and lines).
fn question_text(text: &str) -> Result<(), BoardError> {
    board_text::check_opt("text", Some(text)).map_err(BoardError::invalid)?;
    if text.trim().is_empty() {
        return Err(BoardError::invalid("text is required"));
    }
    Ok(())
}

/// A runner's worker asks (fenced; a browser session holds no lease).
async fn ask_question(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::CREATED)?;
    if who.runner.is_none() {
        return Err(BoardError::forbidden(
            "asking a question needs a computer token: only the task's worker asks (it holds the lease)",
        ));
    }
    let seq = parse_seq(&seq)?;
    let b: AskBody = parse_body(&raw)?;
    question_text(&b.text)?;
    let timeout = crate::questions::timeout_secs(b.timeout_secs).map_err(BoardError::invalid)?;
    let job = Job::Ask {
        team,
        seq,
        epoch: b.lease_epoch,
        text: b.text,
        timeout,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::CREATED,
        keyed,
    )
    .await
}

/// A decider (or the supervision holder) answers (sessions and tokens).
async fn answer_question(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, question)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let seq = parse_seq(&seq)?;
    let question = parse_question(&question)?;
    let b: AnswerBody = parse_body(&raw)?;
    question_text(&b.text)?;
    let job = Job::Answer {
        team,
        seq,
        question,
        text: b.text,
        epoch: b.supervisor_epoch,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// The asking runner withdraws its open question (fenced).
async fn withdraw_question(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, question)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    if who.runner.is_none() {
        return Err(BoardError::forbidden(
            "withdrawing a question needs a computer token: only the runner that asked it withdraws it",
        ));
    }
    let seq = parse_seq(&seq)?;
    let question = parse_question(&question)?;
    let b: WithdrawBody = parse_body(&raw)?;
    let job = Job::Withdraw {
        team,
        seq,
        question,
        epoch: b.lease_epoch,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// A task's questions.
async fn list_questions(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    Ok(Json(
        run(
            &st.db,
            &who,
            &caller.request_id,
            &Job::Questions { team, seq },
        )
        .await?,
    ))
}

/// `POST …/checks` (step S-R1).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckRequestBody {
    pub lease_epoch: Option<i64>,
    #[serde(default)]
    pub checkpoint: String,
}

/// `POST …/checks/{id}/claim` (step S-R1): nothing to send.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckClaimBody {}

/// `POST …/checks/{id}/result` (step S-R1).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckResultBody {
    #[serde(default)]
    pub state: String,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub truncated: bool,
    pub duration_ms: Option<i64>,
}

fn parse_check(raw: &str) -> Result<i64, BoardError> {
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or_else(|| BoardError::invalid("check id must be a positive integer"))
}

fn need_runner(who: &Who, what: &str) -> Result<(), BoardError> {
    if who.runner.is_none() {
        return Err(BoardError::forbidden(format!(
            "{what} needs a computer token: a browser session cannot"
        )));
    }
    Ok(())
}

/// The task's worker requests a check on a stored checkpoint (fenced).
async fn request_check(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::CREATED)?;
    need_runner(&who, "requesting a check")?;
    let seq = parse_seq(&seq)?;
    let b: CheckRequestBody = parse_body(&raw)?;
    let job = Job::CheckRequest {
        team,
        seq,
        epoch: b.lease_epoch,
        checkpoint: b.checkpoint,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::CREATED,
        keyed,
    )
    .await
}

/// A runner of the task's issuer account claims a requested check.
async fn claim_check(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, check)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    need_runner(&who, "claiming a check")?;
    let seq = parse_seq(&seq)?;
    let check = parse_check(&check)?;
    let _: CheckClaimBody = parse_body(&raw)?;
    let job = Job::CheckClaim { team, seq, check };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// The runner that claimed a check posts its outcome.
async fn check_result(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, check)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    need_runner(&who, "posting a check result")?;
    let seq = parse_seq(&seq)?;
    let check = parse_check(&check)?;
    let b: CheckResultBody = parse_body(&raw)?;
    let Some(duration_ms) = b.duration_ms else {
        return Err(BoardError::invalid("durationMs is required"));
    };
    let outcome = crate::checks::Outcome {
        state: b.state,
        exit_code: b.exit_code,
        output: b.output,
        truncated: b.truncated,
        duration_ms,
    };
    crate::checks::check_outcome(&outcome).map_err(BoardError::invalid)?;
    let job = Job::CheckResult {
        team,
        seq,
        check,
        outcome: Box::new(outcome),
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// Step S-R2: a runner of the issuer's account posts the landing record of a result.
async fn post_landing(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    need_runner(&who, "posting a landing record")?;
    let seq = parse_seq(&seq)?;
    let b: crate::landing::LandingPost = parse_body(&raw)?;
    crate::landing::check_post(&b).map_err(BoardError::invalid)?;
    let job = Job::LandingPost {
        team,
        seq,
        body: Box::new(b),
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// Step S-R2: a person's browser session of the issuer's account confirms or rejects a held
/// landing. The body is `{}`; a token (runner or not) is refused in the job.
#[allow(clippy::too_many_arguments)]
async fn decide_landing(
    st: AppState,
    caller: Caller,
    team: String,
    seq: String,
    landing: String,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
    confirm: bool,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let seq = parse_seq(&seq)?;
    let landing = parse_check(&landing)
        .map_err(|_| BoardError::invalid("landing id must be a positive integer"))?;
    let b: crate::landing::DecideBody = parse_body(&raw)?;
    let job = Job::LandingDecide {
        team,
        seq,
        landing,
        confirm,
        person: caller.token_prefix.is_none() && caller.runner.is_none(),
        revision: b.revision,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

async fn confirm_landing(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, landing)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    decide_landing(st, caller, team, seq, landing, headers, uri, raw, true).await
}

async fn reject_landing(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, landing)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    decide_landing(st, caller, team, seq, landing, headers, uri, raw, false).await
}

/// Step S-R2: a task's landing records (paths and findings only for those who may read the
/// result).
async fn list_landings(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    let job = Job::Landings { team, seq };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

/// A task's checks (the output only for those who may read it).
async fn list_checks(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    let job = Job::Checks {
        team,
        seq,
        check: None,
    };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

/// One check of a task.
async fn show_check(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, check)): Path<(String, String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    let check = Some(parse_check(&check)?);
    let job = Job::Checks { team, seq, check };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

/// `GET /v1/questions?waiting=me`: open questions the caller may answer.
async fn waiting_questions(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<WaitingQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    if q.waiting.as_deref() != Some("me") {
        return Err(BoardError::invalid(
            "waiting=me is required (the questions you may answer)",
        ));
    }
    let limit = q
        .limit
        .unwrap_or(crate::questions::WAITING_PAGE)
        .clamp(1, crate::questions::WAITING_PAGE_MAX);
    let job = Job::Waiting {
        after: q.after.unwrap_or(0).max(0),
        limit,
    };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}

// ── Approval requests (stage M3g) ────────────────────────────────────────

/// `POST …/approvals`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalBody {
    pub lease_epoch: Option<i64>,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub action_hash: String,
    pub timeout_secs: Option<i64>,
}

/// `POST /v1/approvals/{id}/decide`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecideBody {
    #[serde(default)]
    pub decision: String,
    pub reason: Option<String>,
    pub supervisor_epoch: Option<i64>,
}

fn parse_approval(raw: &str) -> Result<i64, BoardError> {
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or_else(|| BoardError::invalid("approval id must be a positive integer"))
}

/// `approve` or `deny`.
pub(crate) fn parse_decision(raw: &str) -> Result<bool, BoardError> {
    match raw {
        "approve" => Ok(true),
        "deny" => Ok(false),
        _ => Err(BoardError::invalid("decision must be approve or deny")),
    }
}

/// A runner's worker asks to run one refused action (fenced; a browser session holds no lease).
async fn request_approval(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::CREATED)?;
    if who.runner.is_none() {
        return Err(BoardError::forbidden(
            "requesting an approval needs a computer token: only the task's runner asks (it holds the lease)",
        ));
    }
    let seq = parse_seq(&seq)?;
    let b: ApprovalBody = parse_body(&raw)?;
    crate::approvals::check_tool(&b.tool).map_err(BoardError::invalid)?;
    // The class comes from the rule, never from the caller.
    let risk = crate::approvals::risk_of(&b.rule)?;
    crate::approvals::check_tool_for(&b.rule, &b.tool).map_err(BoardError::invalid)?;
    crate::approvals::check_summary(&b.summary).map_err(BoardError::invalid)?;
    crate::approvals::check_hash(&b.action_hash).map_err(BoardError::invalid)?;
    let timeout = crate::approvals::timeout_secs(b.timeout_secs).map_err(BoardError::invalid)?;
    let job = Job::ApprovalRequest {
        team,
        seq,
        ask: Box::new(crate::approvals::Ask {
            epoch: b.lease_epoch,
            tool: b.tool,
            rule: b.rule,
            risk,
            summary: b.summary,
            hash: b.action_hash,
            timeout,
        }),
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::CREATED,
        keyed,
    )
    .await
}

/// The decide job of a request (its team and task looked up first; checked again under the
/// locks).
pub(crate) async fn decide_job(
    db: &Db,
    approval: i64,
    approve: bool,
    reason: Option<String>,
    epoch: Option<i64>,
) -> Result<Job, BoardError> {
    let (team, seq) = crate::approvals::locate(db, approval).await?;
    Ok(Job::Decide {
        team,
        seq,
        approval,
        approve,
        reason,
        epoch,
    })
}

/// An eligible decider decides (sessions and tokens; high risk: sessions only).
async fn decide_approval(
    State(st): State<AppState>,
    caller: Caller,
    Path(approval): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    let approval = parse_approval(&approval)?;
    let b: DecideBody = parse_body(&raw)?;
    let approve = parse_decision(&b.decision)?;
    let reason =
        crate::approvals::check_reason(b.reason.as_deref()).map_err(BoardError::invalid)?;
    let job = decide_job(&st.db, approval, approve, reason, b.supervisor_epoch).await?;
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// Stage M3g: the `/approvals` page decides as the signed-in person (its CSRF and origin were
/// checked by the page). The same job, rate limits and transaction as the API.
pub(crate) async fn decide_as_person(
    st: &AppState,
    caller: &Caller,
    approval: i64,
    approve: bool,
    reason: Option<String>,
) -> Result<Value, BoardError> {
    let who = admit(st, caller, true)?;
    let job = decide_job(&st.db, approval, approve, reason, None).await?;
    run(&st.db, &who, &caller.request_id, &job).await
}

/// Step M4l landing page: a read as the signed-in person (the same job, rights and rate limit
/// as the API's GET).
pub(crate) async fn read_as_person(
    st: &AppState,
    caller: &Caller,
    job: &Job,
) -> Result<Value, BoardError> {
    let who = admit(st, caller, false)?;
    run(&st.db, &who, &caller.request_id, job).await
}

/// Step M4l landing page: confirm or reject a landing as the signed-in person (its CSRF and
/// origin were checked by the page). The job of `POST …/landing/{id}/confirm|reject`, with the
/// same `person` test, rate limits and transaction.
pub(crate) async fn decide_landing_as_person(
    st: &AppState,
    caller: &Caller,
    team: String,
    seq: i64,
    landing: i64,
    confirm: bool,
    revision: Option<i64>,
) -> Result<Value, BoardError> {
    let who = admit(st, caller, true)?;
    let job = Job::LandingDecide {
        team,
        seq,
        landing,
        confirm,
        person: caller.token_prefix.is_none() && caller.runner.is_none(),
        revision,
    };
    run(&st.db, &who, &caller.request_id, &job).await
}

/// Stage M3g: what waits for the signed-in person on the `/approvals` page.
pub(crate) async fn waiting_for_person(
    st: &AppState,
    caller: &Caller,
    after: i64,
) -> Result<Value, BoardError> {
    let who = admit(st, caller, false)?;
    let job = Job::ApprovalsWaiting {
        after,
        limit: crate::approvals::WAITING_PAGE,
    };
    run(&st.db, &who, &caller.request_id, &job).await
}

/// The asking runner withdraws its open request (fenced).
async fn withdraw_approval(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, approval)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
    raw: Bytes,
) -> Result<Response, BoardError> {
    let (who, keyed) = admit_write(&st, &caller, &headers, &uri, &raw, StatusCode::OK)?;
    if who.runner.is_none() {
        return Err(BoardError::forbidden(
            "withdrawing an approval request needs a computer token: only the runner that asked withdraws it",
        ));
    }
    let seq = parse_seq(&seq)?;
    let approval = parse_approval(&approval)?;
    let b: WithdrawBody = parse_body(&raw)?;
    let job = Job::ApprovalWithdraw {
        team,
        seq,
        approval,
        epoch: b.lease_epoch,
    };
    respond(
        &st.db,
        &who,
        &caller.request_id,
        &job,
        StatusCode::OK,
        keyed,
    )
    .await
}

/// A task's approval requests.
async fn list_approvals(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let seq = parse_seq(&seq)?;
    Ok(Json(
        run(
            &st.db,
            &who,
            &caller.request_id,
            &Job::Approvals { team, seq },
        )
        .await?,
    ))
}

/// `GET /v1/approvals?waiting=me`: open requests the caller may decide.
async fn waiting_approvals(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<WaitingQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit(&st, &caller, false)?;
    let q = parse_query(q)?;
    if q.waiting.as_deref() != Some("me") {
        return Err(BoardError::invalid(
            "waiting=me is required (the approval requests you may decide)",
        ));
    }
    let limit = q
        .limit
        .unwrap_or(crate::approvals::WAITING_PAGE)
        .clamp(1, crate::approvals::WAITING_PAGE_MAX);
    let job = Job::ApprovalsWaiting {
        after: q.after.unwrap_or(0).max(0),
        limit,
    };
    Ok(Json(run(&st.db, &who, &caller.request_id, &job).await?))
}
