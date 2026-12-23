//! The sweeper (stage M3a): a background loop, every `sweep_every_secs`, that makes leases end
//! without anybody reading the board.
//!
//! - **Expiry.** The store expires a lease that ran out only inside a read or write of that
//!   team. The sweeper finds the teams with such leases and reads each one through the same
//!   path a list uses (`board::run` with a task list), so the attempts end (`lease_ran_out`),
//!   the gravity events and the `task.expired` change rows are written exactly as for a
//!   reader.
//! - **Rescue.** An open attempt whose heartbeat (the lease tick) **and** whose runner's
//!   signs of life (its presence report, and its token's last use `runners.last_seen_at`,
//!   which `auth.rs` writes at most once a minute) are all older than `rescue_after_secs`
//!   belongs to a runner that is gone. The
//!   sweeper releases its task through the store's own `release`, as the holder (the
//!   attempt's account on the runner's instance), ends the attempt as `expired` with
//!   `runner_gone`, and writes a `task.expired` change row with that reason. A runner with a
//!   late tick but fresh presence is left alone (only the lease's own expiry ends it).
//! - **Hold limit (stage M4a).** An open attempt whose account is not the task's issuer
//!   account (`is_foreign`) and that was claimed more than `foreign_hold_max_secs` ago is
//!   ended the same way as a rescue, with `hold_limit` (never a failure of the task), whether
//!   or not its runner still ticks. Own attempts are never ended by it.
//! - **Suspension (stage M4f).** Every open attempt whose account is suspended is released the
//!   same way, with `account_suspended` (voluntary: never a failure of the task, not a pause
//!   streak), within one sweep of the suspension.
//!
//! **One replica sweeps at a time**: a sweep runs only while it holds a PostgreSQL session
//! advisory lock keyed by the schema (`pg_try_advisory_lock`); a replica that cannot take it
//! skips this round. Every release still re-checks under the team row lock, so two sweepers
//! (or a sweeper and a runner) never release one attempt twice. Each item is its own
//! transaction. Decisions: stage M3a design notes (not in this repository).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use board_store::pg::PgConnection;
use board_store::{Actor, StoreError, TaskListQuery};
use serde_json::Value;
use uuid::Uuid;

use crate::board::{self, db_err, BoardError, Job, Who, BOARD_HOST};
use crate::board_meta::{self as meta, Held};
use crate::changes;
use crate::clock;
use crate::db::Db;

/// Most rescue candidates looked at per sweep (the rest wait for the next one).
pub const RESCUE_BATCH: i64 = 200;
/// Most teams expired per sweep.
pub const EXPIRE_BATCH: i64 = 200;

/// What one sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sweep {
    /// This process held the sweep lock (false: another replica is sweeping).
    pub ran: bool,
    /// Leases the store expired (all teams read).
    pub expired: usize,
    /// Attempts ended as `runner_gone`.
    pub rescued: usize,
    /// Other accounts' attempts ended as `hold_limit` (stage M4a).
    pub hold_limited: usize,
    /// Attempts of suspended accounts released as `account_suspended` (stage M4f).
    pub suspended_released: usize,
    /// Questions expired past their timeout (stage M3d; their tasks released as
    /// `question_timed_out`).
    pub questions_expired: usize,
    /// Questions closed by the sweeper's own closing pass (stage M3d).
    pub questions_closed: usize,
    /// `Idempotency-Key` answers older than 24 h removed (stage M3e; one bounded batch).
    pub idempotency_removed: u64,
    /// Approval requests expired past their time (stage M3g; their tasks are not released).
    pub approvals_expired: usize,
    /// Approval requests closed by the sweeper's own closing pass (stage M3g).
    pub approvals_closed: usize,
    /// Step S-R1: open checks closed because their attempt ended, and checks expired past
    /// `[checks] check_wait_secs`.
    pub checks_closed: usize,
    pub checks_expired: usize,
    /// Stage M4c: artifacts removed by the cleanup (it runs at most once per
    /// `[artifacts] cleanup_every_secs`, under its own lock, after the sweep).
    pub artifacts_removed: usize,
}

fn lock_key(schema: &str) -> String {
    format!("barycenter-sweep:{schema}")
}

/// Start the loop (once per process; `serve` calls it).
pub fn start(db: &Arc<Db>) {
    if db.sweeper_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(db.sweep_every);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            t.tick().await;
            // Each sweep in its own task: a panic in one ends that sweep, not the loop (the
            // lock guard drops the connection that held the sweep lock).
            let one = tokio::spawn({
                let db = db.clone();
                async move { sweep_once(&db).await }
            });
            let done = match one.await {
                Ok(r) => r,
                Err(e) => Err(format!("the sweep panicked or was cancelled: {e}")),
            };
            match done {
                Ok(s)
                    if s.expired > 0
                        || s.rescued > 0
                        || s.hold_limited > 0
                        || s.suspended_released > 0 =>
                {
                    tracing::info!(
                        expired = s.expired,
                        rescued = s.rescued,
                        hold_limited = s.hold_limited,
                        suspended_released = s.suspended_released,
                        "sweeper: leases ended"
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "sweeper: sweep failed"),
            }
        }
    });
}

/// One sweep: expiry, then rescue. Skipped (`ran: false`) while another replica holds the lock.
pub async fn sweep_once(db: &Db) -> Result<Sweep, String> {
    let Some(lock) = SweepLock::take(db).await? else {
        return Ok(Sweep::default());
    };
    let mut out = sweep_locked(db).await;
    lock.release().await;
    // Stage M4c: the artifact cleanup, when due (its own lock: it walks the folder).
    if let (Ok(s), Some(r)) = (&mut out, crate::artifacts::cleanup_if_due(db).await) {
        match r {
            Ok(c) => s.artifacts_removed = c.removed + c.orphan_files + c.missing_files,
            Err(e) => tracing::warn!(error = %e, "sweeper: artifact cleanup failed"),
        }
    }
    out
}

/// The sweep lock: a session advisory lock held by one pooled connection. Released with
/// [`SweepLock::release`]; on any other way out (an error before it, a panic, a cancelled
/// task) the drop detaches the connection from the pool and closes it, which ends the session
/// and so the lock: a connection holding it never goes back to the pool.
pub struct SweepLock {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    key: String,
}

impl SweepLock {
    /// Take the lock without waiting (None: another replica holds it).
    pub async fn take(db: &Db) -> Result<Option<SweepLock>, String> {
        SweepLock::take_key(db, lock_key(&db.schema)).await
    }

    /// [`SweepLock::take`] of another key (stage M4c: the artifact cleanup's own lock).
    pub async fn take_key(db: &Db, key: String) -> Result<Option<SweepLock>, String> {
        let conn = db.pool.acquire().await.map_err(|e| db.err(e))?;
        let mut lock = SweepLock {
            conn: Some(conn),
            key,
        };
        let c = lock.conn.as_mut().expect("just set");
        // If this statement fails, the drop closes the connection (it may hold the lock).
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
            .bind(&lock.key)
            .fetch_one(&mut **c)
            .await
            .map_err(|e| db.err(e))?;
        if !got {
            // Not held: the connection goes back to the pool.
            lock.conn = None;
            return Ok(None);
        }
        Ok(Some(lock))
    }

    /// Unlock and give the connection back; when the unlock fails it is closed instead.
    pub async fn release(mut self) {
        let Some(mut c) = self.conn.take() else {
            return;
        };
        let unlocked: Result<bool, _> =
            sqlx::query_scalar("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
                .bind(&self.key)
                .fetch_one(&mut *c)
                .await;
        if unlocked.is_err() {
            let _ = c.close().await;
        }
    }
}

impl Drop for SweepLock {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            // Out of the pool and closed (dropping the connection closes its socket; the
            // server ends the session and its advisory lock).
            drop(c.detach());
        }
    }
}

async fn sweep_locked(db: &Db) -> Result<Sweep, String> {
    let mut s = Sweep {
        ran: true,
        ..Default::default()
    };
    // Stage M4f: suspended accounts' open attempts are released first (never counted; the
    // expiry and rescue below would end them as counted failures otherwise; `end_attempt`
    // also ends any it reaches as `account_suspended`).
    for cand in candidates(db, Why::Suspended).await? {
        match board::retry_busy(board::MAX_ATTEMPTS, |_| {
            rescue_one(db, &cand, Why::Suspended)
        })
        .await
        {
            Ok(true) => s.suspended_released += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(team = cand.held.team, seq = cand.held.seq, error = ?e, "sweeper: suspended release failed")
            }
        }
    }
    for team in ran_out_teams(db).await? {
        match expire_team(db, &team).await {
            Ok(n) => s.expired += n,
            Err(e) => tracing::warn!(team, error = ?e, "sweeper: expiry failed"),
        }
    }
    for cand in candidates(db, Why::RunnerGone).await? {
        match board::retry_busy(board::MAX_ATTEMPTS, |_| {
            rescue_one(db, &cand, Why::RunnerGone)
        })
        .await
        {
            Ok(true) => s.rescued += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(team = cand.held.team, seq = cand.held.seq, error = ?e, "sweeper: rescue failed")
            }
        }
    }
    // Stage M4a: other accounts' attempts held past the hold limit.
    for cand in candidates(db, Why::HoldLimit).await? {
        match board::retry_busy(board::MAX_ATTEMPTS, |_| {
            rescue_one(db, &cand, Why::HoldLimit)
        })
        .await
        {
            Ok(true) => s.hold_limited += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(team = cand.held.team, seq = cand.held.seq, error = ?e, "sweeper: hold limit failed")
            }
        }
    }
    // Stage M3d: questions left open by reads and lease ticks (which never close them).
    match board::retry_busy(board::MAX_ATTEMPTS, |_| crate::questions::close_all(db)).await {
        Ok(n) => s.questions_closed = n,
        Err(e) => tracing::warn!(error = ?e, "sweeper: closing questions failed"),
    }
    // Timeouts, paged by id: a question that cannot be expired now does not hold back others.
    let mut after = 0;
    for _ in 0..crate::questions::EXPIRE_PAGES {
        let page = crate::questions::timed_out(db, after).await?;
        let Some(last) = page.last().map(|p| p.0) else {
            break;
        };
        for (id, team, seq) in page {
            match board::retry_busy(board::MAX_ATTEMPTS, |_| {
                crate::questions::expire_one(db, id, &team, seq)
            })
            .await
            {
                Ok(true) => s.questions_expired += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(team, seq, question = id, error = ?e, "sweeper: question expiry failed")
                }
            }
        }
        after = last;
    }
    // Stage M3g: approval requests left open by reads and ticks, then those past their time
    // (expired only: the runner carries on as denied; a dead runner's task is rescued above).
    match board::retry_busy(board::MAX_ATTEMPTS, |_| crate::approvals::close_all(db)).await {
        Ok(n) => s.approvals_closed = n,
        Err(e) => tracing::warn!(error = ?e, "sweeper: closing approval requests failed"),
    }
    let mut after = 0;
    for _ in 0..crate::approvals::EXPIRE_PAGES {
        let page = crate::approvals::timed_out(db, after).await?;
        let Some(last) = page.last().copied() else {
            break;
        };
        for id in page {
            match board::retry_busy(board::MAX_ATTEMPTS, |_| {
                crate::approvals::expire_one(db, id)
            })
            .await
            {
                Ok(true) => s.approvals_expired += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(approval = id, error = ?e, "sweeper: approval expiry failed")
                }
            }
        }
        after = last;
    }
    // Step S-R1: checks of ended attempts close, checks past their time expire (after every
    // release above, so an attempt this sweep ended closes its check in the same sweep).
    match crate::checks::sweep(db).await {
        Ok(k) => {
            s.checks_closed = k.closed;
            s.checks_expired = k.expired;
        }
        Err(e) => tracing::warn!(error = ?e, "sweeper: check pass failed"),
    }
    // Stage M3e: expired Idempotency-Key answers, one bounded batch per pass.
    match crate::idempotency::sweep(db).await {
        Ok(n) => s.idempotency_removed = n,
        Err(e) => tracing::warn!(error = %e, "sweeper: removing old idempotency keys failed"),
    }
    Ok(s)
}

/// Teams homed here with a held task whose store lease ran out.
async fn ran_out_teams(db: &Db) -> Result<Vec<String>, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    let now = clock::db_now(&mut c).await.map_err(|e| db.err(e))?;
    let now_ms = clock::us_to_ms(clock::epoch_us(&now));
    sqlx::query_scalar(&db.s(
        "SELECT DISTINCT tm.team FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.home_host = $1 AND t.deleted_at IS NULL AND t.state IN ('claimed','blocked')
           AND t.lease_until IS NOT NULL AND t.lease_until < $2
         ORDER BY tm.team LIMIT $3",
    ))
    .bind(BOARD_HOST)
    .bind(now_ms)
    .bind(EXPIRE_BATCH)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db.err(e))
}

/// The server's own reader: no account, no runner (change rows carry no actor).
fn sweeper_who() -> Who {
    Who {
        account: Uuid::nil(),
        runner: None,
        actor: Actor {
            id: "barycenter-sweeper".into(),
            name: None,
            cli: None,
            host: None,
            root: false,
            human: false,
        },
        instance: "barycenter-sweeper".into(),
        admin: false,
        lead_channel: false,
    }
}

/// Read the team as a list does (limit 1): the store expires its ran-out leases, and the
/// list's path ends their attempts and writes the change rows. Returns how many expired.
async fn expire_team(db: &Db, team: &str) -> Result<usize, BoardError> {
    let job = Job::TaskList {
        team: team.to_string(),
        q: TaskListQuery {
            limit: Some(1),
            ..Default::default()
        },
        kind: None,
    };
    let v = board::run(db, &sweeper_who(), "sweeper", &job).await?;
    Ok(v.get("expired")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0))
}

/// An open attempt whose runner looks gone, with what releasing it as the holder needs.
#[derive(Debug, Clone)]
struct Candidate {
    held: Held,
    runner: Uuid,
    account: Uuid,
    nickname: String,
    runner_name: String,
}

/// task uid, team, seq, epoch, attempt id, runner, account, nickname, runner name.
type CandidateRow = (String, String, i64, i64, i64, Uuid, Uuid, String, String);

/// Why the sweeper ends an open attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Neither its lease tick nor its runner's signs of life came within `rescue_after`.
    RunnerGone,
    /// Stage M4a: another account's attempt claimed longer than `foreign_hold_max` ago.
    HoldLimit,
    /// Stage M4f: the attempt's account is suspended (its runners can no longer tick or
    /// release, so the lease would otherwise run out and count as a failure).
    Suspended,
}

impl Why {
    fn reason(self) -> &'static str {
        match self {
            Why::RunnerGone => "runner_gone",
            Why::HoldLimit => "hold_limit",
            Why::Suspended => "account_suspended",
        }
    }

    /// The condition on the attempt `x` (joined with its runner `r` and presence `p`) at the
    /// time `{now}`, with `$secs` the bound parameter's place.
    fn condition(self, now: &str, secs: &str) -> String {
        match self {
            Why::RunnerGone => format!(
                "x.last_heartbeat_at < {now} - make_interval(secs => {secs})
               AND (p.last_seen_at IS NULL OR p.last_seen_at < {now} - make_interval(secs => {secs}))
               AND (r.last_seen_at IS NULL OR r.last_seen_at < {now} - make_interval(secs => {secs}))"
            ),
            Why::HoldLimit => {
                format!("x.is_foreign AND x.claimed_at < {now} - make_interval(secs => {secs})")
            }
            // `{secs}` is bound (0) only so every condition takes the same parameters.
            Why::Suspended => format!(
                "{secs}::float8 >= 0 AND EXISTS (SELECT 1 FROM @@.accounts s
                   WHERE s.uid = x.account_uid AND s.suspended_until > {now})"
            ),
        }
    }

    fn after(self, db: &Db) -> f64 {
        match self {
            Why::RunnerGone => db.rescue_after.as_secs_f64(),
            Why::HoldLimit => db.foreign_hold_max.as_secs_f64(),
            Why::Suspended => 0.0,
        }
    }

    fn note(self) -> &'static str {
        match self {
            Why::RunnerGone => {
                "runner_gone: neither the lease tick nor the runner's presence came in time"
            }
            Why::HoldLimit => {
                "hold_limit: another account's runner held the task past the hold limit for other accounts' tasks"
            }
            Why::Suspended => "account_suspended: the account holding the task was suspended",
        }
    }
}

async fn candidates(db: &Db, why: Why) -> Result<Vec<Candidate>, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    let order = match why {
        Why::RunnerGone => "x.last_heartbeat_at",
        Why::HoldLimit | Why::Suspended => "x.claimed_at",
    };
    let rows: Vec<CandidateRow> = sqlx::query_as(&db.s(&format!(
        "SELECT x.task_uid, m.team, m.seq, x.lease_epoch, x.id, x.runner_uid, x.account_uid, a.nickname, r.name
             FROM @@.task_attempts x
               JOIN @@.task_meta m ON m.task_uid = x.task_uid AND m.lease_epoch = x.lease_epoch
               JOIN @@.accounts a ON a.uid = x.account_uid
               JOIN @@.runners r ON r.uid = x.runner_uid
               LEFT JOIN @@.runner_presence p ON p.runner_uid = x.runner_uid
             WHERE x.ended_at IS NULL AND {}
             ORDER BY {order} LIMIT $2",
        why.condition("clock_timestamp()", "$1")
    )))
    .bind(why.after(db))
    .bind(RESCUE_BATCH)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| db.err(e))?;
    Ok(rows
        .into_iter()
        .map(|r| Candidate {
            held: Held {
                task_uid: r.0,
                team: r.1,
                seq: r.2,
                epoch: r.3,
                attempt: r.4,
            },
            runner: r.5,
            account: r.6,
            nickname: r.7,
            runner_name: r.8,
        })
        .collect())
}

/// Rescue one candidate in its own transaction. The staleness is checked again under the
/// team row lock (a tick or a presence report may have come since the candidate was read).
async fn rescue_one(db: &Db, cand: &Candidate, why: Why) -> Result<bool, BoardError> {
    let mut tx = db.pool.begin().await.map_err(|e| db_err(db, e))?;
    let ctx = clock::Ctx::read(&mut tx, "sweeper")
        .await
        .map_err(|e| db_err(db, e))?;
    let c: &mut PgConnection = &mut tx;
    let h = &cand.held;
    if meta::lock_team(db, c, &h.team).await?.is_none() {
        return Ok(false);
    }
    // Lock order as every writer: team row (above), task row, then attempt row (a lease
    // tick takes task then attempt), so a rescue and a tick of one task cannot deadlock.
    sqlx::query(&db.s("SELECT 1 FROM @@.tasks WHERE id = $1 FOR UPDATE"))
        .bind(&h.task_uid)
        .execute(&mut *c)
        .await
        .map_err(|e| db_err(db, e))?;
    let stale: bool = sqlx::query_scalar(&db.s(&format!(
        "SELECT EXISTS (SELECT 1 FROM @@.task_attempts x
           JOIN @@.runners r ON r.uid = x.runner_uid
           LEFT JOIN @@.runner_presence p ON p.runner_uid = x.runner_uid
         WHERE x.id = $1 AND x.ended_at IS NULL AND x.runner_uid = $3
           AND {}
         FOR UPDATE OF x)",
        why.condition("$2", "$4")
    )))
    .bind(h.attempt)
    .bind(ctx.now)
    .bind(cand.runner)
    .bind(why.after(db))
    .fetch_one(&mut *c)
    .await
    .map_err(|e| db_err(db, e))?;
    if !stale {
        return Ok(false);
    }
    let actor = Actor {
        id: cand.account.to_string(),
        name: Some(cand.nickname.clone()),
        cli: None,
        host: Some(cand.runner_name.clone()),
        root: false,
        human: false,
    };
    let out = board::release_as_holder(
        db,
        c,
        &ctx,
        h,
        &actor,
        &cand.runner.to_string(),
        why.reason(),
        why.note(),
    )
    .await?;
    let mut list = changes::expired_of(&h.team, &serde_json::json!({ "expired": out.expired }));
    // Stage M3b: the failure is counted in this transaction; a task it discards gets its
    // `task.discarded` row after the rows of what discarded it.
    let discarded = out.discarded;
    if out.released {
        list.push(changes::ended(&h.team, h.seq, why.reason()));
        crate::accounts::audit(
            db,
            c,
            &ctx,
            crate::accounts::Actor::default(),
            match why {
                Why::RunnerGone => "board.task.rescue",
                Why::HoldLimit => "board.task.hold_limit",
                Why::Suspended => "board.task.suspended_release",
            },
            &format!("task:{}#{}", h.team, h.seq),
            serde_json::json!({
                "team": h.team, "task": h.seq, "leaseEpoch": h.epoch, "attempt": h.attempt,
                "runner": cand.runner.to_string(), "account": cand.account.to_string(),
                "reason": why.reason(),
            }),
        )
        .await
        .map_err(|e| match e {
            crate::accounts::Error::Db(e) => db_err(db, e),
            other => StoreError::Internal(format!("audit: {other:?}")),
        })?;
    } else if !still_held_by_store(db, c, h).await? {
        // The store no longer holds the task through that runner (finished, released or
        // expired without its attempt being told): the attempt alone ends. Not counted as a
        // failure (stage M3b): the store may have finished the task already (done, review).
        meta::end_attempt(db, c, ctx.now, &h.team, &h.task_uid, why.reason(), false).await?;
    }
    list.extend(changes::discarded_of(
        &serde_json::json!({ "discarded": discarded }),
    ));
    // Stage M3d: the rescued attempt's open question closes with it.
    let closed = crate::questions::close_stale(db, c, ctx.now, Some(&h.team)).await?;
    list.extend(crate::questions::closed_changes(
        &closed,
        "question.withdrawn",
    ));
    // Stage M3g: and its open approval request.
    let closed = crate::approvals::close_stale(db, c, ctx.now, Some(&h.team)).await?;
    list.extend(crate::approvals::closed_changes(
        &closed,
        "approval.withdrawn",
    ));
    // Step S-R1: and its open check.
    let closed = crate::checks::close_stale(db, c, ctx.now, Some(&h.team)).await?;
    list.extend(crate::checks::closed_changes(&closed));
    changes::record(db, c, &ctx, None, &list)
        .await
        .map_err(|e| db_err(db, e))?;
    tx.commit().await.map_err(|e| db_err(db, e))?;
    Ok(out.released)
}

/// Whether the store still has the task claimed or blocked (a lease that ran out is left to
/// the expiry).
async fn still_held_by_store(db: &Db, c: &mut PgConnection, h: &Held) -> Result<bool, BoardError> {
    sqlx::query_scalar(&db.s(
        "SELECT EXISTS (SELECT 1 FROM @@.tasks WHERE id = $1 AND deleted_at IS NULL AND state IN ('claimed','blocked'))",
    ))
    .bind(&h.task_uid)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))
}
