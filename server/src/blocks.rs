//! Stage M4f: personal block lists (both directions), the automatic pause of foreign claiming,
//! and the score-based priority rules (`min_gravity`, probation, the priority window).
//!
//! Every rule here applies to **foreign matching only**: a runner taking a task whose issuer
//! account is not its own account. A task with no issuer account is foreign to nobody and is
//! untouched, and an account's own tasks on its own runners are never refused by these rules.
//! Decisions: stage M4f design notes (not in this repository).
//!
//! - **Blocks** (`account_blocks`, schema v21): account A blocks account B as `issuer` ("my
//!   tasks never go to B's runners") or as `executor` ("my runners never take B's tasks"). A
//!   claim by a runner of account E on a task issued by account I is refused when I blocked E
//!   as issuer or E blocked I as executor ([`BLOCKED_SQL`]). Each account lists and changes only
//!   its own rows; nobody can read who blocked them.
//! - **Pause**: see [`PauseConfig`] and [`note_foreign_end`].
//! - **Priority**: see [`PriorityConfig`] and [`Standings`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::routing::{delete, get};
use axum::{Json, Router};
use board_store::pg::PgConnection;
use board_store::StoreError;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::Caller;
use crate::board::{admit_read, admit_write_plain, db_err, BoardError};
use crate::clock::{self, rfc3339_us};
use crate::db::Db;
use crate::http::AppState;

/// The two directions of a block.
pub const DIRECTIONS: [&str; 2] = ["issuer", "executor"];

/// Most blocks one account may hold (both directions counted).
pub const MAX_BLOCKS: i64 = 1000;

/// The condition, on an issuer account expression `{issuer}` and a claiming account
/// expression `{account}`, that the pair is blocked in either direction.
pub fn blocked_sql(issuer: &str, account: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM @@.account_blocks b
           WHERE (b.account_uid = {issuer} AND b.blocked_uid = {account} AND b.direction = 'issuer')
              OR (b.account_uid = {account} AND b.blocked_uid = {issuer} AND b.direction = 'executor'))"
    )
}

/// Whether a claim by `account`'s runner on a task issued by `issuer` is blocked (either
/// direction). The same condition as [`blocked_sql`].
/// Which side's block stops a claim by `account`'s runner on a task issued by `issuer`:
/// `Some(Executor)` when the claimer's own account blocked the issuer (it may know that),
/// `Some(Issuer)` when only the issuer blocked the claimer (the claimer must not learn it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockSide {
    Executor,
    Issuer,
}

pub async fn block_side(
    db: &Db,
    c: &mut PgConnection,
    issuer: Uuid,
    account: Uuid,
) -> Result<Option<BlockSide>, StoreError> {
    let (executor, by_issuer): (bool, bool) = sqlx::query_as(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.account_blocks WHERE account_uid = $2 AND blocked_uid = $1 AND direction = 'executor'),
                EXISTS (SELECT 1 FROM @@.account_blocks WHERE account_uid = $1 AND blocked_uid = $2 AND direction = 'issuer')",
    ))
    .bind(issuer)
    .bind(account)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    Ok(if executor {
        Some(BlockSide::Executor)
    } else if by_issuer {
        Some(BlockSide::Issuer)
    } else {
        None
    })
}

/// The refusal a claimer gets when only the issuer's block stops it: the ordinary
/// `not_in_scope` answer (403, the same body shape and the generic reason that
/// [`crate::board_meta::foreign_refusal`] callers use), so it never learns who blocked it.
pub fn not_offered(seq: i64) -> String {
    format!("#{seq} is another account's task: {NOT_OFFERED}")
}

/// The generic `not_in_scope` reason (also the reason text of an issuer-side block).
pub const NOT_OFFERED: &str = "this runner may not run it";

pub async fn blocked(
    db: &Db,
    c: &mut PgConnection,
    issuer: Uuid,
    account: Uuid,
) -> Result<bool, StoreError> {
    sqlx::query_scalar(&db.s(&format!("SELECT {}", blocked_sql("$1", "$2"))))
        .bind(issuer)
        .bind(account)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| db_err(db, e))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/me/blocks", get(list_blocks).post(add_block))
        .route("/v1/me/blocks/{account}", delete(remove_block))
        .route("/v1/me/pauses", get(my_pauses))
        .route_layer(axum::middleware::from_fn(crate::api::session_no_store))
}

/// `POST /v1/me/blocks` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlockBody {
    /// The account blocked (its uid).
    pub account: String,
    /// `issuer`, `executor` or `both` (the default).
    pub direction: Option<String>,
}

/// `DELETE /v1/me/blocks/{account}` query.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionQuery {
    pub direction: Option<String>,
}

fn directions(raw: Option<&str>) -> Result<Vec<&'static str>, BoardError> {
    match raw.map(str::trim).unwrap_or("both") {
        "both" => Ok(DIRECTIONS.to_vec()),
        "issuer" => Ok(vec!["issuer"]),
        "executor" => Ok(vec!["executor"]),
        other => Err(BoardError::invalid(format!(
            "invalid direction: {other} (issuer: your tasks never go to their runners; executor: your runners never take their tasks; both)"
        ))),
    }
}

fn parse_account(raw: &str) -> Result<Uuid, BoardError> {
    Uuid::parse_str(raw.trim())
        .map_err(|_| BoardError::invalid(format!("not an account uid: {}", raw.trim())))
}

/// The caller's own blocks (never who blocked the caller).
async fn own_blocks(db: &Db, c: &mut PgConnection, account: Uuid) -> Result<Value, StoreError> {
    let rows = sqlx::query(
        &db.s("SELECT b.blocked_uid, a.nickname, b.direction, b.created_at
         FROM @@.account_blocks b LEFT JOIN @@.accounts a ON a.uid = b.blocked_uid
         WHERE b.account_uid = $1 ORDER BY b.created_at, b.blocked_uid, b.direction"),
    )
    .bind(account)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let f = || -> Result<Value, sqlx::Error> {
            Ok(json!({
                "account": {
                    "uid": r.try_get::<Uuid, _>(0)?.to_string(),
                    "nickname": r.try_get::<Option<String>, _>(1)?,
                },
                "direction": r.try_get::<String, _>(2)?,
                "createdAt": rfc3339_us(&r.try_get::<OffsetDateTime, _>(3)?),
            }))
        };
        out.push(f().map_err(|e| db_err(db, e))?);
    }
    Ok(json!({ "blocks": out }))
}

async fn begin(
    db: &Db,
    request_id: &str,
) -> Result<(sqlx::Transaction<'static, sqlx::Postgres>, clock::Ctx), BoardError> {
    let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
    let ctx = clock::Ctx::read(&mut tx, request_id)
        .await
        .map_err(|e| db_err(db, e))?;
    Ok((tx, ctx))
}

async fn audit(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    who: &crate::board::Who,
    action: &str,
    detail: Value,
) -> Result<(), BoardError> {
    crate::accounts::audit(
        db,
        c,
        ctx,
        crate::accounts::Actor {
            account: Some(who.account),
            runner: who.runner,
        },
        action,
        &format!("account:{}", who.account),
        detail,
    )
    .await
    .map_err(|e| match e {
        crate::accounts::Error::Db(e) => BoardError::Store(db_err(db, e)),
        other => BoardError::Store(StoreError::Internal(format!("audit: {other:?}"))),
    })
}

/// `GET /v1/me/blocks`: the caller's account's blocks.
async fn list_blocks(
    State(st): State<AppState>,
    caller: Caller,
) -> Result<Json<Value>, BoardError> {
    let who = admit_read(&st, &caller)?;
    let db = &st.db;
    let (mut tx, _) = begin(db, &caller.request_id).await?;
    let v = own_blocks(db, &mut tx, who.account).await?;
    tx.rollback().await.map_err(|e| db_err(db, e))?;
    Ok(Json(v))
}

/// `POST /v1/me/blocks`: block an account (both directions unless one is named). Blocking
/// oneself is 422; an unknown account 404. Adding a block that exists changes nothing.
async fn add_block(
    State(st): State<AppState>,
    caller: Caller,
    req: Result<Json<BlockBody>, JsonRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit_write_plain(&st, &caller)?;
    let Json(req) =
        req.map_err(|e| BoardError::invalid(format!("invalid request body: {}", e.body_text())))?;
    let blocked = parse_account(&req.account)?;
    let dirs = directions(req.direction.as_deref())?;
    if blocked == who.account {
        return Err(BoardError::invalid("an account cannot block itself"));
    }
    let db = &st.db;
    let (mut tx, ctx) = begin(db, &caller.request_id).await?;
    let known: bool =
        sqlx::query_scalar(&db.s("SELECT EXISTS (SELECT 1 FROM @@.accounts WHERE uid = $1)"))
            .bind(blocked)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| db_err(db, e))?;
    if !known {
        return Err(BoardError::Store(StoreError::NotFound(format!(
            "no account {blocked} on this server"
        ))));
    }
    let held: i64 =
        sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.account_blocks WHERE account_uid = $1"))
            .bind(who.account)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| db_err(db, e))?;
    if held + dirs.len() as i64 > MAX_BLOCKS {
        return Err(BoardError::invalid(format!(
            "an account holds at most {MAX_BLOCKS} blocks"
        )));
    }
    for d in &dirs {
        sqlx::query(&db.s(
            "INSERT INTO @@.account_blocks (account_uid, blocked_uid, direction, created_at)
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
        ))
        .bind(who.account)
        .bind(blocked)
        .bind(d)
        .bind(ctx.now)
        .execute(&mut *tx)
        .await
        .map_err(|e| db_err(db, e))?;
    }
    audit(
        db,
        &mut tx,
        &ctx,
        &who,
        "account.block",
        json!({ "blocked": blocked.to_string(), "directions": dirs }),
    )
    .await?;
    let v = own_blocks(db, &mut tx, who.account).await?;
    tx.commit().await.map_err(|e| db_err(db, e))?;
    Ok(Json(v))
}

/// `DELETE /v1/me/blocks/{account}?direction=`: lift the caller's block (both directions
/// unless one is named). Lifting a block that does not exist changes nothing.
async fn remove_block(
    State(st): State<AppState>,
    caller: Caller,
    Path(account): Path<String>,
    q: Result<Query<DirectionQuery>, QueryRejection>,
) -> Result<Json<Value>, BoardError> {
    let who = admit_write_plain(&st, &caller)?;
    let Query(q) =
        q.map_err(|e| BoardError::invalid(format!("invalid query: {}", e.body_text())))?;
    let blocked = parse_account(&account)?;
    let dirs = directions(q.direction.as_deref())?;
    let db = &st.db;
    let (mut tx, ctx) = begin(db, &caller.request_id).await?;
    let gone = sqlx::query(&db.s(
        "DELETE FROM @@.account_blocks WHERE account_uid = $1 AND blocked_uid = $2 AND direction = ANY($3)",
    ))
    .bind(who.account)
    .bind(blocked)
    .bind(&dirs)
    .execute(&mut *tx)
    .await
    .map_err(|e| db_err(db, e))?
    .rows_affected();
    if gone > 0 {
        audit(
            db,
            &mut tx,
            &ctx,
            &who,
            "account.unblock",
            json!({ "blocked": blocked.to_string(), "directions": dirs }),
        )
        .await?;
    }
    let v = own_blocks(db, &mut tx, who.account).await?;
    tx.commit().await.map_err(|e| db_err(db, e))?;
    Ok(Json(v))
}

// ── Automatic pause of foreign claiming ──────────────────────────────────

pub mod pause_defaults {
    /// Consecutive bad ends of foreign attempts before a pause.
    pub const FAILURES: u32 = 3;
    /// How long a pause lasts (6 h).
    pub const PAUSE_SECS: u64 = 6 * 3600;
}

/// `[pause]`: after `failures` consecutive bad ends of **foreign** attempts (a counted failure,
/// which includes the server's `lease_ran_out` / `runner_gone` / `not_held`, or a `hold_limit`
/// end; never an issuer-caused end such as the task's own `budget_exceeded`, see
/// [`STREAK_REASONS`]), the runner (and, counted over all its runners, the account) may not
/// claim other accounts' tasks for `pause_secs`. A submitted or finished
/// foreign attempt resets the streak. `failures = 0` turns the pause off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseConfig {
    pub failures: u32,
    pub pause_secs: u64,
}

impl Default for PauseConfig {
    fn default() -> Self {
        PauseConfig {
            failures: pause_defaults::FAILURES,
            pause_secs: pause_defaults::PAUSE_SECS,
        }
    }
}

/// End reasons that raise the pause streak of a foreign attempt's runner and account: the
/// executor's own doing. Every counted failure of [`crate::board_meta::FAILURE_REASONS`] except
/// the issuer-caused ones ([`crate::gravity::ISSUER_REASONS`]: the task's own budget, a missing
/// or refused base), plus `failed` (the worker said so) and `hold_limit` (an abandoned lease).
/// A unit test keeps this list in step with both.
pub const STREAK_REASONS: [&str; 13] = [
    "failed",
    "hold_limit",
    "lease_ran_out",
    "runner_gone",
    "not_held",
    "worker_crashed",
    "worker_timed_out",
    "turn_failed",
    "worker_output_unreadable",
    "commit_failed",
    "workspace_tampered",
    "commit_timed_out",
    "work_too_large",
];

/// Whether an end with `reason` raises the pause streak ([`STREAK_REASONS`]; never an
/// issuer-caused reason).
pub fn feeds_streak(reason: &str) -> bool {
    STREAK_REASONS.contains(&reason) && !crate::gravity::ISSUER_REASONS.contains(&reason)
}

/// A foreign attempt ended badly (`reason`: a counted failure code, `failed`, or `hold_limit`):
/// raise the streak of its runner and account, and pause each one whose streak reached the
/// threshold (the streak starts again from 0 then). Own attempts are never counted here. The
/// pause is audited (`runner.paused` / `account.paused`).
pub async fn note_foreign_end(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    attempt: i64,
    reason: &str,
) -> Result<(), StoreError> {
    // Review fix: only the executor's own doing feeds the streak (an issuer could otherwise
    // pause whole accounts with trap tasks: a tiny budget, a missing base ref).
    if !feeds_streak(reason) {
        return Ok(());
    }
    let who: Option<(Uuid, Option<Uuid>, bool)> = sqlx::query_as(
        &db.s("SELECT account_uid, runner_uid, is_foreign FROM @@.task_attempts WHERE id = $1"),
    )
    .bind(attempt)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some((account, runner, true)) = who else {
        return Ok(());
    };
    let cfg = &db.pause;
    for (kind, subject) in [("runner", runner), ("account", Some(account))] {
        let Some(subject) = subject else { continue };
        // The row exists for a counted failure already; a hold limit may be the first.
        let paused: Option<bool> = sqlx::query_scalar(&db.s(
            "INSERT INTO @@.failure_counts AS f (kind, subject, foreign_streak) VALUES ($1, $2, 1)
             ON CONFLICT (kind, subject) DO UPDATE SET foreign_streak = f.foreign_streak + 1
             RETURNING $3::int > 0 AND foreign_streak >= $3::int",
        ))
        .bind(kind)
        .bind(subject)
        .bind(cfg.failures as i32)
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        if paused != Some(true) {
            continue;
        }
        let until = now + time::Duration::seconds(cfg.pause_secs as i64);
        sqlx::query(&db.s(
            "UPDATE @@.failure_counts SET foreign_streak = 0, paused_at = $3, paused_until = $4,
               pause_reason = $5 WHERE kind = $1 AND subject = $2",
        ))
        .bind(kind)
        .bind(subject)
        .bind(now)
        .bind(until)
        .bind(reason)
        .execute(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
        let ctx = clock::Ctx {
            now,
            request_id: "barycenter-pause".into(),
        };
        crate::accounts::audit(
            db,
            c,
            &ctx,
            crate::accounts::Actor::default(),
            &format!("{kind}.paused"),
            &format!("{kind}:{subject}"),
            json!({
                "until": rfc3339_us(&until), "reason": reason, "failures": cfg.failures,
                "account": account.to_string(), "runner": runner.map(|r| r.to_string()),
            }),
        )
        .await
        .map_err(|e| match e {
            crate::accounts::Error::Db(e) => db_err(db, e),
            other => StoreError::Internal(format!("audit: {other:?}")),
        })?;
    }
    Ok(())
}

/// A foreign attempt was submitted or finished: its runner's and account's streaks start again.
pub async fn note_foreign_success(
    db: &Db,
    c: &mut PgConnection,
    attempt: i64,
) -> Result<(), StoreError> {
    let who: Option<(Uuid, Option<Uuid>, bool)> = sqlx::query_as(
        &db.s("SELECT account_uid, runner_uid, is_foreign FROM @@.task_attempts WHERE id = $1"),
    )
    .bind(attempt)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some((account, runner, true)) = who else {
        return Ok(());
    };
    // Lock order of every `failure_counts` writer: the runner's row, then the account's.
    for (kind, subject) in [("runner", runner), ("account", Some(account))] {
        let Some(subject) = subject else { continue };
        sqlx::query(&db.s("UPDATE @@.failure_counts SET foreign_streak = 0
             WHERE kind = $1 AND subject = $2 AND foreign_streak > 0"))
        .bind(kind)
        .bind(subject)
        .execute(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    }
    Ok(())
}

/// The latest pause end of this runner or its account, when it is still in the future.
pub async fn paused_until(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
    runner: Option<Uuid>,
) -> Result<Option<OffsetDateTime>, StoreError> {
    sqlx::query_scalar(&db.s("SELECT max(paused_until) FROM @@.failure_counts
         WHERE ((kind = 'account' AND subject = $1) OR (kind = 'runner' AND subject = $2))
           AND paused_until > clock_timestamp()"))
    .bind(account)
    .bind(runner)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))
}

/// streak, paused at, paused until, reason, active now.
type PauseRow = (
    i32,
    Option<OffsetDateTime>,
    Option<OffsetDateTime>,
    Option<String>,
    bool,
);

/// min_gravity, token budget, claimable since, now.
type PriorityRow = (Option<i64>, Option<i64>, OffsetDateTime, OffsetDateTime);

/// The pause state of one subject as shown to its owner and the operator.
pub async fn pause_json(
    db: &Db,
    c: &mut PgConnection,
    kind: &str,
    subject: Uuid,
) -> Result<Value, StoreError> {
    let row: Option<PauseRow> = sqlx::query_as(&db.s(
        "SELECT foreign_streak, paused_at, paused_until, pause_reason,
               coalesce(paused_until > clock_timestamp(), false)
             FROM @@.failure_counts WHERE kind = $1 AND subject = $2",
    ))
    .bind(kind)
    .bind(subject)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let (streak, at, until, reason, active) = row.unwrap_or((0, None, None, None, false));
    Ok(json!({
        "paused": active,
        "until": until.filter(|_| active).map(|u| rfc3339_us(&u)),
        "since": at.filter(|_| active).map(|u| rfc3339_us(&u)),
        "reason": reason.filter(|_| active),
        "foreignStreak": streak,
        "threshold": db.pause.failures,
    }))
}

/// `GET /v1/me/pauses`: the caller's account's pause and each of its runners' (never another
/// account's).
async fn my_pauses(State(st): State<AppState>, caller: Caller) -> Result<Json<Value>, BoardError> {
    let who = admit_read(&st, &caller)?;
    let db = &st.db;
    let (mut tx, _) = begin(db, &caller.request_id).await?;
    let account = pause_json(db, &mut tx, "account", who.account).await?;
    let runners: Vec<(Uuid, String)> = sqlx::query_as(&db.s(
        "SELECT uid, name FROM @@.runners WHERE account_uid = $1 AND revoked_at IS NULL ORDER BY name, uid",
    ))
    .bind(who.account)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| db_err(db, e))?;
    let mut list = Vec::with_capacity(runners.len());
    for (uid, name) in runners {
        let mut p = pause_json(db, &mut tx, "runner", uid).await?;
        p["uid"] = json!(uid.to_string());
        p["name"] = json!(name);
        list.push(p);
    }
    tx.rollback().await.map_err(|e| db_err(db, e))?;
    Ok(Json(json!({ "account": account, "runners": list })))
}

// ── Priority: min_gravity, probation, the priority window ────────────────

pub mod priority_defaults {
    /// Seconds after a task becomes claimable during which only high-score runners may take it.
    pub const WINDOW_SECS: u64 = 5;
    /// The lowest account score (points) that may claim inside the window.
    pub const WINDOW_MIN_POINTS: i64 = 10;
    /// The largest token budget a probation account may claim as foreign work.
    pub const PROBATION_MAX_TOKENS: i64 = 50_000;
    /// Scores are recomputed at most this often per process.
    pub const CACHE_SECS: u64 = 60;
}

/// `[priority]`: the score-based rules, applied to foreign claims only and **off unless
/// `enabled = true`** (the scores can still be farmed: stage M4e design notes, not in this
/// repository, "Before scores are shown publicly or steer anything").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityConfig {
    pub enabled: bool,
    pub window_secs: u64,
    pub window_min_points: i64,
    pub probation_max_tokens: i64,
    pub cache_secs: u64,
}

impl Default for PriorityConfig {
    fn default() -> Self {
        use priority_defaults as d;
        PriorityConfig {
            enabled: false,
            window_secs: d::WINDOW_SECS,
            window_min_points: d::WINDOW_MIN_POINTS,
            probation_max_tokens: d::PROBATION_MAX_TOKENS,
            cache_secs: d::CACHE_SECS,
        }
    }
}

/// One account's standing: its score (micro-points) and whether it is on probation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub micros: i64,
    pub probation: bool,
}

type Table = Arc<HashMap<Uuid, Standing>>;

/// Account standings, computed from the ledger (`gravity::load` + `gravity::score`) at most
/// once per `cache_secs` per process and shared by every claim meanwhile. A claim never
/// computes the window itself unless the table is older than that; the computation is bounded
/// by `[gravity] max_events` and runs on a blocking thread. Concurrent claims that find a stale
/// table wait for one computation (the mutex), not one each.
#[derive(Default)]
pub struct Standings {
    table: tokio::sync::Mutex<Option<(Instant, Table)>>,
}

impl std::fmt::Debug for Standings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Standings")
    }
}

impl Standings {
    /// The standing of `account` (an account with no scored events: 0 points, on probation).
    pub async fn of(
        &self,
        db: &Db,
        c: &mut PgConnection,
        account: Uuid,
    ) -> Result<Standing, StoreError> {
        let mut g = self.table.lock().await;
        let fresh = g
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(db.priority.cache_secs));
        if !fresh {
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *c)
                .await
                .map_err(|e| db_err(db, e))?;
            let cfg = db.gravity.clone();
            let (events, _) = crate::gravity::load(db, c, now, &cfg).await?;
            let scores =
                crate::gravity::score_off_thread(events, cfg.clone(), crate::clock::epoch_us(&now))
                    .await?;
            let mut t = HashMap::new();
            for (s, sc) in &scores {
                if let crate::gravity::Subject::Account(a) = s {
                    t.insert(
                        *a,
                        Standing {
                            micros: sc.micros,
                            probation: crate::gravity::on_probation(&scores, *a, &cfg),
                        },
                    );
                }
            }
            *g = Some((Instant::now(), Arc::new(t)));
        }
        let t = &g.as_ref().expect("filled above").1;
        Ok(t.get(&account).copied().unwrap_or(Standing {
            micros: 0,
            probation: db.gravity.probation_tasks > 0,
        }))
    }

    /// Forget the table (tests; the next claim recomputes).
    pub async fn clear(&self) {
        *self.table.lock().await = None;
    }
}

/// What the priority rules know about one claiming account, for `pick`'s query and the direct
/// claim's check. `enabled == false`: nothing score-based applies.
#[derive(Debug, Clone, Copy)]
pub struct Gate {
    pub enabled: bool,
    pub micros: i64,
    pub probation: bool,
    pub probation_max_tokens: i64,
    /// The account may claim inside the priority window.
    pub in_window: bool,
    pub window_secs: f64,
}

impl Gate {
    pub fn off() -> Gate {
        Gate {
            enabled: false,
            micros: 0,
            probation: false,
            probation_max_tokens: 0,
            in_window: true,
            window_secs: 0.0,
        }
    }

    pub async fn load(db: &Db, c: &mut PgConnection, account: Uuid) -> Result<Gate, StoreError> {
        let p = &db.priority;
        if !p.enabled {
            return Ok(Gate::off());
        }
        let s = db.standings.of(db, c, account).await?;
        Ok(Gate {
            enabled: true,
            micros: s.micros,
            probation: s.probation,
            probation_max_tokens: p.probation_max_tokens,
            in_window: s.micros >= p.window_min_points.saturating_mul(1_000_000),
            window_secs: p.window_secs as f64,
        })
    }
}

/// When the task `t` (store row) last became claimable: the later of its creation and the end
/// of its latest attempt (a release, expiry or rejection puts it back).
pub const CLAIMABLE_AT_SQL: &str = "greatest(to_timestamp(t.created_at / 1000.0),
  (SELECT max(z.ended_at) FROM @@.task_attempts z WHERE z.task_uid = t.id))";

/// The condition on a foreign task (`t` tasks, `m` task_meta) that the priority rules let the
/// account described by the bound parameters through: `{on}` enabled, `{micros}` its score,
/// `{probation}`, `{cap}` the probation token cap, `{in_window}`, `{window}` the window's
/// seconds.
pub fn priority_sql(
    on: &str,
    micros: &str,
    probation: &str,
    cap: &str,
    in_window: &str,
    window: &str,
) -> String {
    format!(
        "(NOT {on} OR ((m.min_gravity_micros IS NULL OR m.min_gravity_micros <= {micros})
           AND (NOT {probation} OR (m.budget_max_tokens IS NOT NULL AND m.budget_max_tokens <= {cap}))
           AND ({in_window} OR {CLAIMABLE_AT_SQL} + make_interval(secs => {window}) <= clock_timestamp())))"
    )
}

/// The direct claim's check of the same rules: None (allowed) or `(code, why)`.
pub async fn priority_refusal(
    db: &Db,
    c: &mut PgConnection,
    gate: &Gate,
    task_uid: &str,
    seq: i64,
) -> Result<Option<(&'static str, String)>, StoreError> {
    if !gate.enabled {
        return Ok(None);
    }
    let row: Option<PriorityRow> = sqlx::query_as(&db.s(&format!(
        "SELECT m.min_gravity_micros, m.budget_max_tokens, {CLAIMABLE_AT_SQL}, clock_timestamp()
             FROM @@.tasks t LEFT JOIN @@.task_meta m ON m.task_uid = t.id WHERE t.id = $1"
    )))
    .bind(task_uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    let Some((min, budget, since, now)) = row else {
        return Ok(None);
    };
    if let Some(min) = min.filter(|m| gate.micros < *m) {
        return Ok(Some((
            "below_min_gravity",
            format!(
                "#{seq} asks for a gravity score of at least {} points; this runner's account has {}",
                crate::gravity::points_text(min),
                crate::gravity::points_text(gate.micros)
            ),
        )));
    }
    if gate.probation && budget.is_none_or(|b| b > gate.probation_max_tokens) {
        return Ok(Some((
            "probation",
            format!(
                "#{seq}: this runner's account is on probation and may take other accounts' tasks only with a token budget of at most {}",
                gate.probation_max_tokens
            ),
        )));
    }
    let opens = since + time::Duration::milliseconds((gate.window_secs * 1000.0) as i64);
    if !gate.in_window && opens > now {
        return Ok(Some((
            "priority_window",
            format!(
                "#{seq} is offered to higher-scoring runners first; it opens to this runner at {}",
                rfc3339_us(&opens)
            ),
        )));
    }
    Ok(None)
}

/// Stage M4f (review fix): lowering or clearing a task's `minGravity` widens who may run it,
/// like scope and capability ([`crate::board_meta::trust_edit_gate`]): only the issuer account
/// does it; anyone else allowed to edit may only raise or keep it (403 otherwise).
pub async fn min_gravity_edit_gate(
    db: &Db,
    c: &mut PgConnection,
    t: &crate::board_meta::Target,
    new: Option<i64>,
    account: Uuid,
) -> Result<(), StoreError> {
    if t.issuer == Some(account) {
        return Ok(());
    }
    let old: Option<i64> = sqlx::query_scalar(
        &db.s("SELECT min_gravity_micros FROM @@.task_meta WHERE task_uid = $1"),
    )
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?
    .flatten();
    let lowers = match (old, new) {
        (Some(_), None) => true,
        (Some(o), Some(n)) => n < o,
        (None, _) => false,
    };
    if lowers {
        return Err(StoreError::Forbidden(format!(
            "#{}: only its issuer can lower or clear minGravity; others may only raise it",
            t.seq
        )));
    }
    Ok(())
}

/// `minGravity` of a task body: a number of points (-1000000 to 1000000, at most six decimal
/// places are kept) sets it; `"none"` clears it.
pub fn parse_min_gravity(v: &Value) -> Result<Option<i64>, String> {
    if v.as_str() == Some("none") {
        return Ok(None);
    }
    let p = v
        .as_f64()
        .ok_or("minGravity is a number of points, or \"none\"")?;
    if !(-1_000_000.0..=1_000_000.0).contains(&p) {
        return Err("minGravity must be -1000000 to 1000000 points".into());
    }
    Ok(Some((p * 1_000_000.0).round() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_streak_takes_exactly_the_executors_counted_ends() {
        use crate::board_meta::{FAILED, FAILURE_REASONS};
        use crate::gravity::ISSUER_REASONS;
        let mut want: Vec<&str> = FAILURE_REASONS
            .iter()
            .copied()
            .filter(|r| !ISSUER_REASONS.contains(r))
            .chain([FAILED, "hold_limit"])
            .collect();
        let mut have = STREAK_REASONS.to_vec();
        want.sort();
        have.sort();
        assert_eq!(have, want);
        for r in ISSUER_REASONS {
            assert!(!feeds_streak(r), "{r}");
        }
        for r in ["account_suspended", "runner_budget_exceeded", "released"] {
            assert!(!feeds_streak(r), "{r}");
        }
    }
}
