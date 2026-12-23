//! The change stream (stage M1f): one `change_log` row per board change, written in the
//! transaction of the write, so a runner can wait for work without polling the board and
//! without spending model tokens. Decisions: stage M1f design notes (not in this repository).
//!
//! - **What a row holds:** ids, seqs, kinds, state, type and the acting account. Never post or
//!   task text: a client reads the details through the normal API.
//! - **Ids are in commit order and gapless.** [`record`] takes the id from the one-row
//!   `change_head` (`UPDATE ... SET last = last + n`), as the last statement before COMMIT; the
//!   row stays locked until the transaction ends, so a transaction that took a smaller id has
//!   committed (or rolled back, giving the id back) before a larger id is handed out. A reader
//!   that sees id N has therefore seen every id below N that will ever exist: no "earlier id
//!   commits later" gap can be skipped. The cost is that the id-to-commit step of board writes
//!   is serialized (PostgreSQL already serializes the commits of notifying transactions).
//! - **Delivery:** `pg_notify(<channel>, <id>)` in the same transaction (delivered at commit,
//!   never on rollback). One [`PgListener`] per process (its own one-connection pool) wakes the
//!   hub, which reads the new rows **from the table** and fans them out over a bounded
//!   broadcast. The payload is never trusted for content; a lost notification is covered by a
//!   poll every [`POLL_EVERY`], and a listener reconnect makes every subscriber read the table
//!   from its own cursor ([`Msg::Resync`]).
//! - **Streams** (`GET /v1/stream`, server-sent events) and **pages** (`GET /v1/changes`) both
//!   read `id > cursor` from the table; a cursor below the retained window gets `reset`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use board_store::pg::PgConnection;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgListener, PgPool};
use sqlx::Row;
use tokio::sync::{broadcast, mpsc, watch, Semaphore};
use uuid::Uuid;

use crate::api::ApiError;
use crate::auth::Caller;
use crate::board::BoardError;
use crate::board_meta as meta;
use crate::clock;
use crate::db::Db;
use crate::http::AppState;
use crate::session::SESSION;
use crate::web::SignIn;
use crate::worker_view::{hidden_from, supervisor_is_holder, Named};

/// Rows read per query (catch-up, pages).
pub const PAGE: i64 = 500;
/// Default page of `GET /v1/changes`.
pub const DEFAULT_LIMIT: i64 = 100;
/// The hub reads the table at least this often (a lost notification costs at most this).
pub const POLL_EVERY: Duration = Duration::from_secs(5);
/// The change cleanup runs at most this often (from the hub's poll).
pub const CLEANUP_EVERY: Duration = Duration::from_secs(60);
/// Messages the broadcast keeps for a subscriber that has not read them yet; one that falls
/// further behind reads the table instead.
pub const BROADCAST_CAPACITY: usize = 1024;
/// SSE frames buffered for one client.
pub const STREAM_BUFFER: usize = 256;
/// A client that cannot take one more frame for this long is disconnected (it resumes with its
/// cursor). A full buffer alone (a resume or a burst) only waits.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Pool connections all streams together use to read account states for their changes: one
/// change wakes every stream at once, and requests need the rest of the pool.
pub const STREAM_MASK_SLOTS: usize = 4;

/// One change as stored and sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub team: String,
    pub kind: String,
    pub task: Option<i64>,
    pub post: Option<i64>,
    pub task_type: Option<String>,
    pub state: Option<String>,
    pub actor: Option<Uuid>,
    pub detail: Value,
}

impl Change {
    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "at": self.at.to_rfc3339_opts(SecondsFormat::Millis, true),
            "team": self.team,
            "kind": self.kind,
            "task": self.task,
            "post": self.post,
            "type": self.task_type,
            "state": self.state,
            "actor": self.actor.map(|u| u.to_string()),
            "detail": self.detail,
        })
    }

    /// One server-sent event: `id`, `event` = kind, `data` = the JSON on one line.
    pub fn sse(&self) -> String {
        format!(
            "id: {}\nevent: {}\ndata: {}\n\n",
            self.id,
            self.kind,
            self.json()
        )
    }
}

/// A change to record (the id and time come from [`record`]).
#[derive(Debug, Clone, Default)]
pub struct NewChange {
    pub team: String,
    pub kind: String,
    pub task: Option<i64>,
    pub post: Option<i64>,
    pub task_type: Option<String>,
    pub state: Option<String>,
    /// Small, text-free extras (from/to state, attempt id and outcome).
    pub detail: Value,
}

/// Record `list` in the caller's transaction, as its last statement before COMMIT, in **one**
/// statement: the head row's counter, every change row and the `pg_notify`. The head row stays
/// locked from that statement to the end of the transaction (one round trip plus COMMIT), so
/// ids follow commit order (module notes). A task change without a type gets the task's type
/// from `task_meta` (`other` when it has no row). Rows get ids in `list` order.
pub async fn record(
    db: &Db,
    c: &mut PgConnection,
    ctx: &clock::Ctx,
    actor: Option<Uuid>,
    list: &[NewChange],
) -> Result<(), sqlx::Error> {
    if list.is_empty() {
        return Ok(());
    }
    let teams: Vec<&str> = list.iter().map(|n| n.team.as_str()).collect();
    let kinds: Vec<&str> = list.iter().map(|n| n.kind.as_str()).collect();
    let tasks: Vec<Option<i64>> = list.iter().map(|n| n.task).collect();
    let posts: Vec<Option<i64>> = list.iter().map(|n| n.post).collect();
    let types: Vec<Option<&str>> = list.iter().map(|n| n.task_type.as_deref()).collect();
    let states: Vec<Option<&str>> = list.iter().map(|n| n.state.as_deref()).collect();
    let payloads: Vec<String> = list
        .iter()
        .map(|n| {
            if n.detail.is_null() {
                "{}".to_string()
            } else {
                n.detail.to_string()
            }
        })
        .collect();
    sqlx::query(&db.s(
        "WITH h AS (
           UPDATE @@.change_head SET last = last + $1 WHERE one RETURNING last
         ), ins AS (
           INSERT INTO @@.change_log (id, at, team, kind, task_seq, post_seq, task_type, state, actor_uid, payload)
           SELECT (SELECT last FROM h) - $1 + u.n, $2, u.team, u.kind, u.task, u.post,
                  CASE WHEN u.task IS NULL THEN u.ty ELSE coalesce(u.ty,
                    (SELECT m.type FROM @@.task_meta m WHERE m.team = u.team AND m.seq = u.task LIMIT 1), 'other') END,
                  u.state, $3, u.payload::jsonb
           FROM unnest($4::text[], $5::text[], $6::bigint[], $7::bigint[], $8::text[], $9::text[], $10::text[])
                WITH ORDINALITY AS u(team, kind, task, post, ty, state, payload, n)
           RETURNING id
         )
         SELECT pg_notify($11, (SELECT last FROM h)::text), (SELECT count(*) FROM ins)",
    ))
    .bind(list.len() as i64)
    .bind(ctx.now)
    .bind(actor)
    .bind(&teams)
    .bind(&kinds)
    .bind(&tasks)
    .bind(&posts)
    .bind(&types)
    .bind(&states)
    .bind(&payloads)
    .bind(&db.changes.channel)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The head row: (last id handed out, highest id removed by the cleanup).
pub async fn head<'e, E>(db: &Db, c: E) -> Result<(i64, i64), sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_as(&db.s("SELECT last, pruned_through FROM @@.change_head WHERE one"))
        .fetch_one(c)
        .await
}

/// Which changes a reader wants (empty: all).
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub teams: Vec<String>,
    /// Task types: only task changes of these types (posts are left out).
    pub types: Vec<String>,
}

impl Filter {
    pub fn parse(teams: Option<&str>, types: Option<&str>) -> Result<Filter, String> {
        let split = |s: Option<&str>| -> Vec<String> {
            s.unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        let teams = split(teams);
        for t in &teams {
            board_store::check_team(t)?;
        }
        let types = split(types)
            .iter()
            .map(|t| meta::parse_type(t))
            .collect::<Result<Vec<_>, _>>()?;
        if teams.len() > 100 || types.len() > 20 {
            return Err("too many teams (100 at most) or types (20 at most)".into());
        }
        Ok(Filter { teams, types })
    }

    pub fn matches(&self, c: &Change) -> bool {
        (self.teams.is_empty() || self.teams.contains(&c.team))
            && (self.types.is_empty()
                || c.task_type.as_ref().is_some_and(|t| self.types.contains(t)))
    }
}

/// One page of changes after a cursor.
#[derive(Debug, Clone)]
pub struct Page {
    pub changes: Vec<Change>,
    /// Where the next read starts: the last row returned, or the head when the page reached it.
    pub cursor: i64,
    pub head: i64,
    /// The cursor was older than the retained window (or ahead of the head): re-list.
    pub reset: bool,
    pub more: bool,
}

fn change_from(r: &sqlx::postgres::PgRow) -> Result<Change, sqlx::Error> {
    Ok(Change {
        id: r.try_get("id")?,
        at: r.try_get("at")?,
        team: r.try_get("team")?,
        kind: r.try_get("kind")?,
        task: r.try_get("task_seq")?,
        post: r.try_get("post_seq")?,
        task_type: r.try_get("task_type")?,
        state: r.try_get("state")?,
        actor: r.try_get("actor_uid")?,
        detail: r.try_get("payload")?,
    })
}

/// Rows `cursor < id <= head` with the head and `pruned_through` read in the **same statement**
/// (one snapshot): a cleanup that commits during the read is seen entirely or not at all, so a
/// page never silently misses removed rows. Every id up to that head is committed in that
/// snapshot (ids follow commit order). At most `limit` rows, filtered in SQL.
pub async fn page(db: &Db, cursor: i64, limit: i64, f: &Filter) -> Result<Page, sqlx::Error> {
    let teams: Option<Vec<String>> = (!f.teams.is_empty()).then(|| f.teams.clone());
    let types: Option<Vec<String>> = (!f.types.is_empty()).then(|| f.types.clone());
    let rows = sqlx::query(&db.s(
        "SELECT h.last AS head_last, h.pruned_through AS head_pruned,
                c.id, c.at, c.team, c.kind, c.task_seq, c.post_seq, c.task_type, c.state, c.actor_uid, c.payload
         FROM @@.change_head h
         LEFT JOIN LATERAL (
           SELECT * FROM @@.change_log
           WHERE $1 >= h.pruned_through AND $1 <= h.last
             AND id > $1 AND id <= h.last
             AND ($3::text[] IS NULL OR team = ANY($3))
             AND ($4::text[] IS NULL OR task_type = ANY($4))
           ORDER BY id LIMIT $2
         ) c ON true
         WHERE h.one
         ORDER BY c.id",
    ))
    .bind(cursor)
    .bind(limit)
    .bind(teams)
    .bind(types)
    .fetch_all(&db.pool)
    .await?;
    let Some(first) = rows.first() else {
        return Err(sqlx::Error::RowNotFound);
    };
    let last: i64 = first.try_get("head_last")?;
    let pruned: i64 = first.try_get("head_pruned")?;
    if cursor < pruned || cursor > last {
        return Ok(Page {
            changes: Vec::new(),
            cursor: last,
            head: last,
            reset: true,
            more: false,
        });
    }
    let mut changes = Vec::new();
    for r in &rows {
        if r.try_get::<Option<i64>, _>("id")?.is_some() {
            changes.push(change_from(r)?);
        }
    }
    let more = changes.len() as i64 == limit;
    let next = if more {
        changes.last().map(|c| c.id).unwrap_or(cursor)
    } else {
        last
    };
    Ok(Page {
        changes,
        cursor: next,
        head: last,
        reset: false,
        more,
    })
}

/// Rows removed per cleanup statement.
pub const CLEANUP_BATCH: i64 = 5000;

/// The highest id the retention removes now: the newest row older than the retention age, and
/// everything beyond the newest `change_retention_count`.
async fn prune_target(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    let h = &db.changes;
    let (last, _) = head(db, &mut *c).await?;
    let by_age: Option<i64> = sqlx::query_scalar(
        &db.s("SELECT max(id) FROM @@.change_log WHERE at < $1 - make_interval(days => $2)"),
    )
    .bind(now)
    .bind(h.retention_days.min(i32::MAX as u64) as i32)
    .fetch_one(&mut *c)
    .await?;
    let by_count = last - h.retention_count.min(i64::MAX as u64) as i64;
    Ok(by_age.unwrap_or(0).max(by_count))
}

/// One bounded step of the retention: remove at most `batch` of the oldest rows at or below
/// the target and move `pruned_through` past them. Returns (rows removed, done).
pub async fn cleanup_step(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    batch: i64,
) -> Result<(u64, bool), sqlx::Error> {
    let through = prune_target(db, c, now).await?;
    if through <= 0 {
        return Ok((0, true));
    }
    let (n, upto): (i64, Option<i64>) = sqlx::query_as(&db.s("WITH d AS (
           DELETE FROM @@.change_log WHERE id IN (
             SELECT id FROM @@.change_log WHERE id <= $1 ORDER BY id LIMIT $2)
           RETURNING id
         ) SELECT count(*), max(id) FROM d"))
    .bind(through)
    .bind(batch)
    .fetch_one(&mut *c)
    .await?;
    let done = n < batch;
    // Every id up to here is gone (a prefix; ids are gapless): the whole target when done.
    let moved = if done { through } else { upto.unwrap_or(0) };
    sqlx::query(
        &db.s("UPDATE @@.change_head SET pruned_through = GREATEST(pruned_through, $1) WHERE one"),
    )
    .bind(moved)
    .execute(&mut *c)
    .await?;
    Ok((n as u64, done))
}

/// The whole retention in the caller's transaction (`barycenter cleanup`), in bounded
/// statements. The server's own cleanup commits after every step instead.
pub async fn cleanup(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let (n, done) = cleanup_step(db, c, now, CLEANUP_BATCH).await?;
        total += n;
        if done {
            return Ok(total);
        }
    }
}

// ── The hub: one listener per process ──────────────────────────────────

/// What subscribers get from the hub.
#[derive(Debug, Clone)]
pub enum Msg {
    Row(Arc<Change>),
    /// Rows may have been missed (listener reconnect): read the table from your cursor.
    Resync,
}

/// The process's change hub: the listener, the broadcast and the stream counts.
pub struct Hub {
    /// The notification channel of this schema (`barycenter_` + a hash of the schema name).
    pub channel: String,
    tx: broadcast::Sender<Msg>,
    started: AtomicBool,
    /// The highest id broadcast.
    head: AtomicI64,
    fetch: tokio::sync::Mutex<()>,
    open: Mutex<(HashMap<Uuid, u32>, u32)>,
    listen_pool: PgPool,
    last_cleanup: Mutex<Option<Instant>>,
    pub per_account: u32,
    pub total: u32,
    pub heartbeat: Duration,
    pub recheck: Duration,
    pub retention_days: u64,
    pub retention_count: u64,
    /// Who may read account states for a stream now ([`STREAM_MASK_SLOTS`]).
    mask_slots: Semaphore,
    /// Listener (re)connects (for tests and the log).
    pub connects: AtomicU64,
}

/// The notification channel for a schema (fits PostgreSQL's 63-byte identifier limit).
pub fn channel_for(schema: &str) -> String {
    let h = Sha256::digest(schema.as_bytes());
    let hex: String = h.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("barycenter_{hex}")
}

pub struct HubConfig {
    pub per_account: u32,
    pub total: u32,
    pub heartbeat: Duration,
    pub recheck: Duration,
    pub retention_days: u64,
    pub retention_count: u64,
}

impl Hub {
    pub fn new(schema: &str, listen_pool: PgPool, cfg: HubConfig) -> Hub {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Hub {
            channel: channel_for(schema),
            tx,
            started: AtomicBool::new(false),
            head: AtomicI64::new(-1),
            fetch: tokio::sync::Mutex::new(()),
            open: Mutex::new((HashMap::new(), 0)),
            listen_pool,
            last_cleanup: Mutex::new(None),
            per_account: cfg.per_account,
            total: cfg.total,
            heartbeat: cfg.heartbeat,
            recheck: cfg.recheck,
            retention_days: cfg.retention_days,
            retention_count: cfg.retention_count,
            mask_slots: Semaphore::new(STREAM_MASK_SLOTS),
            connects: AtomicU64::new(0),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Msg> {
        self.tx.subscribe()
    }

    /// Open streams now (all accounts).
    pub fn open_streams(&self) -> u32 {
        self.open.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    /// Start the listener and the poll (once per process; `serve` calls it at startup, a
    /// stream calls it too, so tests need no extra step).
    pub fn start(db: &Arc<Db>) {
        if db.changes.started.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(listen_loop(db.clone()));
        tokio::spawn(poll_loop(db.clone()));
    }

    /// Read the rows after the hub's head from the table and broadcast them.
    async fn catch_up(&self, db: &Db) {
        let _one = self.fetch.lock().await;
        let mut from = self.head.load(Ordering::SeqCst);
        if from < 0 {
            match head(db, &db.pool).await {
                Ok((last, _)) => {
                    self.head.store(last, Ordering::SeqCst);
                    // Rows up to `last` are never broadcast: streams already subscribed re-read
                    // the table; a later subscriber reads it after subscribing anyway.
                    let _ = self.tx.send(Msg::Resync);
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = %db.err(e), "changes: cannot read the head");
                    return;
                }
            }
        }
        loop {
            let p = match page(db, from, PAGE, &Filter::default()).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %db.err(e), "changes: cannot read new rows");
                    return;
                }
            };
            if p.reset {
                // The window moved past the hub (a long outage): subscribers re-read.
                self.head.store(p.head, Ordering::SeqCst);
                let _ = self.tx.send(Msg::Resync);
                return;
            }
            for c in p.changes {
                from = c.id;
                self.head.store(from, Ordering::SeqCst);
                let _ = self.tx.send(Msg::Row(Arc::new(c)));
            }
            if !p.more {
                return;
            }
        }
    }

    async fn maybe_cleanup(&self, db: &Db) {
        {
            let mut last = self.last_cleanup.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < CLEANUP_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        // Bounded steps, each its own short transaction (it takes the head row briefly).
        let r = async {
            let mut total = 0;
            loop {
                let mut tx = db.pool.begin().await?;
                let ctx = clock::Ctx::read(&mut tx, "changes-cleanup").await?;
                let (n, done) = cleanup_step(db, &mut tx, ctx.now, CLEANUP_BATCH).await?;
                tx.commit().await?;
                total += n;
                if done {
                    return Ok::<u64, sqlx::Error>(total);
                }
            }
        }
        .await;
        match r {
            Ok(0) => {}
            Ok(n) => tracing::info!(removed = n, "changes: old change rows removed"),
            Err(e) => tracing::warn!(error = %db.err(e), "changes: cleanup failed"),
        }
    }
}

/// The listener: LISTEN on the schema's channel; every notification makes the hub read the
/// table. On any connection loss it reconnects and reads the table from its own head: what
/// it missed is broadcast in order, so subscribers need no re-read (`Resync` is only sent when
/// the hub itself found its head outside the retained window).
async fn listen_loop(db: Arc<Db>) {
    let hub = &db.changes;
    loop {
        let connected = async {
            let mut l = PgListener::connect_with(&hub.listen_pool).await?;
            l.ignore_pool_close_event(true);
            l.eager_reconnect(false);
            l.listen(&hub.channel).await?;
            Ok::<PgListener, sqlx::Error>(l)
        }
        .await;
        let mut l = match connected {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %db.err(e), "changes: cannot listen, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let n = hub.connects.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(reconnect = n > 0, "changes: listening");
        hub.catch_up(&db).await;
        loop {
            match l.try_recv().await {
                Ok(Some(_)) => hub.catch_up(&db).await,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %db.err(e), "changes: listener connection lost");
                    break;
                }
            }
        }
        drop(l);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The safety net: read the table every [`POLL_EVERY`] (a lost notification costs at most that)
/// and run the throttled cleanup.
async fn poll_loop(db: Arc<Db>) {
    let mut t = tokio::time::interval(POLL_EVERY);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        t.tick().await;
        db.changes.catch_up(&db).await;
        db.changes.maybe_cleanup(&db).await;
    }
}

/// One open stream's place in the counts; given back on drop.
struct Slot {
    db: Arc<Db>,
    account: Uuid,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut g = self
            .db
            .changes
            .open
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(n) = g.0.get_mut(&self.account) {
            *n -= 1;
            if *n == 0 {
                g.0.remove(&self.account);
            }
        }
        g.1 = g.1.saturating_sub(1);
    }
}

fn take_slot(db: &Arc<Db>, account: Uuid) -> Result<Slot, Box<Response>> {
    let hub = &db.changes;
    let mut g = hub.open.lock().unwrap_or_else(|e| e.into_inner());
    if g.1 >= hub.total {
        return Err(Box::new(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            format!(
                "this server has {} open streams, the most it serves: try again later",
                hub.total
            ),
        )));
    }
    let mine = g.0.get(&account).copied().unwrap_or(0);
    if mine >= hub.per_account {
        return Err(Box::new(refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!(
                "this account has {mine} open streams, the most allowed ({}): close one",
                hub.per_account
            ),
        )));
    }
    g.0.insert(account, mine + 1);
    g.1 += 1;
    Ok(Slot {
        db: db.clone(),
        account,
    })
}

fn refuse(status: StatusCode, code: &str, message: String) -> Response {
    let mut r = (status, Json(json!({ "error": code, "message": message }))).into_response();
    r.headers_mut().insert(
        RETRY_AFTER,
        HeaderValue::from(crate::board::RETRY_AFTER_SECS),
    );
    r
}

// ── Routes ──────────────────────────────────────────────────────────────

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/stream", get(stream))
        .route("/v1/changes", get(changes))
        .route_layer(axum::middleware::from_fn(crate::api::session_no_store))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StreamQuery {
    pub teams: Option<String>,
    pub types: Option<String>,
    pub cursor: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangesQuery {
    pub teams: Option<String>,
    pub types: Option<String>,
    pub cursor: Option<i64>,
    pub limit: Option<i64>,
}

fn invalid(m: impl Into<String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "error": "invalid", "message": m.into() })),
    )
        .into_response()
}

fn unavailable(db: &Db, e: sqlx::Error) -> Response {
    BoardError::Store(crate::board::db_err(db, e)).into_response()
}

/// The paged read (`GET /v1/changes?cursor=&limit=&teams=&types=`), for clients that cannot
/// hold a stream. Counts as a board read.
async fn changes(
    State(st): State<AppState>,
    caller: Caller,
    q: Result<Query<ChangesQuery>, QueryRejection>,
) -> Response {
    if let Err(e) = crate::board::admit_read(&st, &caller) {
        return e.into_response();
    }
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => return invalid(format!("invalid query: {}", e.body_text())),
    };
    match changes_page(
        &st.db,
        caller.account.uid,
        q.cursor,
        q.limit,
        q.teams.as_deref(),
        q.types.as_deref(),
    )
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// The accounts a change's `detail` names: the key of the uid and of the nickname beside it.
/// (`issuer` of `task.orphan_fallback` is the task's issuer, which every read shows.) A detail
/// that gains another account gets its key here.
const DETAIL_ACCOUNTS: [(&str, Option<&str>); 3] = [
    ("supervisor", Some("name")),
    ("answeredBy", None),
    ("decidedBy", None),
];

/// Piece O: null, in every task change, the actor and the accounts in the detail that worked on
/// that task and are suspended or revoked now, unless `viewer` may see them
/// ([`crate::worker_view`]). Read for every page and every streamed row: a stored row or the
/// hub's copy never carries the answer. `slots` bounds how many callers read at once.
async fn mask_accounts(
    db: &Db,
    viewer: Uuid,
    list: &mut [Change],
    slots: Option<&Semaphore>,
) -> Result<(), sqlx::Error> {
    // (change, its place in DETAIL_ACCOUNTS; None: the actor).
    let mut places: Vec<(usize, Option<usize>)> = Vec::new();
    let mut names: Vec<Named> = Vec::new();
    for (i, c) in list.iter().enumerate() {
        let Some(seq) = c.task else { continue };
        let mut add = |account: Option<Uuid>, place: Option<usize>, worker: bool| {
            if let Some(account) = account.filter(|a| *a != viewer) {
                places.push((i, place));
                names.push(Named {
                    team: c.team.clone(),
                    seq,
                    account,
                    worker,
                });
            }
        };
        add(c.actor, None, false);
        for (n, (key, _)) in DETAIL_ACCOUNTS.iter().enumerate() {
            let account = c.detail[*key]
                .as_str()
                .and_then(|u| Uuid::parse_str(u).ok());
            let holder = *key == "supervisor" && supervisor_is_holder(c.detail.get("reason"));
            add(account, Some(n), holder);
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    // The permit is held for this read only (it is dropped with the connection).
    let _slot = match slots {
        Some(s) => Some(s.acquire().await.map_err(|_| sqlx::Error::PoolClosed)?),
        None => None,
    };
    let mut c = db.pool.acquire().await?;
    let hide = hidden_from(db, &mut c, viewer, &names)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.message().to_string()))?;
    for ((i, place), _) in places.into_iter().zip(hide).filter(|(_, hide)| *hide) {
        let Some(n) = place else {
            list[i].actor = None;
            continue;
        };
        let (key, name) = DETAIL_ACCOUNTS[n];
        for k in std::iter::once(key).chain(name) {
            if let Some(x) = list[i].detail.get_mut(k) {
                *x = Value::Null;
            }
        }
    }
    Ok(())
}

/// The paged read as JSON for `viewer`.
pub async fn changes_page(
    db: &Db,
    viewer: Uuid,
    cursor: Option<i64>,
    limit: Option<i64>,
    teams: Option<&str>,
    types: Option<&str>,
) -> Result<Value, BoardError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=PAGE).contains(&limit) {
        return Err(BoardError::invalid(format!("limit must be 1-{PAGE}")));
    }
    let f = Filter::parse(teams, types).map_err(BoardError::invalid)?;
    let mut p = page(db, cursor.unwrap_or(0), limit, &f)
        .await
        .map_err(|e| BoardError::Store(crate::board::db_err(db, e)))?;
    mask_accounts(db, viewer, &mut p.changes, None)
        .await
        .map_err(|e| BoardError::Store(crate::board::db_err(db, e)))?;
    Ok(json!({
        "changes": p.changes.iter().map(Change::json).collect::<Vec<_>>(),
        "cursor": p.cursor,
        "head": p.head,
        "more": p.more,
        "reset": p.reset,
    }))
}

/// How a stream re-checks that its caller may still read.
enum Recheck {
    Token(String),
    Session { secret: String, idle: Duration },
}

impl Recheck {
    /// False when the token or session is gone or the account revoked or suspended. A database
    /// error keeps the stream (the next check decides).
    async fn still_valid(&self, db: &Db) -> bool {
        match self {
            Recheck::Token(text) => match crate::auth::resolve(db, text, "-").await {
                Ok(_) => true,
                Err(ApiError::Unauthorized | ApiError::Suspended(_)) => false,
                Err(_) => true,
            },
            // Read only: the stream's own checks must not keep the session alive
            // (`session::resolve` would refresh `last_seen_at`).
            Recheck::Session { secret, idle } => {
                if !crate::session::well_formed(secret) {
                    return false;
                }
                let r: Result<Option<bool>, sqlx::Error> = sqlx::query_scalar(&db.s(
                    "SELECT (a.suspended_until IS NOT NULL AND a.suspended_until > clock_timestamp())
                     FROM @@.sessions s JOIN @@.accounts a ON a.uid = s.account_uid
                     WHERE s.id_hash = $1 AND s.expires_at > clock_timestamp()
                       AND s.last_seen_at > clock_timestamp() - make_interval(secs => $2)
                       AND a.revoked_at IS NULL",
                ))
                .bind(&crate::session::hash(secret)[..])
                .bind(idle.as_secs_f64())
                .fetch_optional(&db.pool)
                .await;
                match r {
                    Ok(Some(suspended)) => !suspended,
                    Ok(None) => false,
                    Err(_) => true,
                }
            }
        }
    }
}

/// `GET /v1/stream`: server-sent events, one per change (see the module notes).
async fn stream(
    State(st): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    signin: Option<Extension<Arc<SignIn>>>,
    q: Result<Query<StreamQuery>, QueryRejection>,
) -> Response {
    if let Err(e) = crate::board::admit_read(&st, &caller) {
        return e.into_response();
    }
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => return invalid(format!("invalid query: {}", e.body_text())),
    };
    let filter = match Filter::parse(q.teams.as_deref(), q.types.as_deref()) {
        Ok(f) => f,
        Err(m) => return invalid(m),
    };
    // Last-Event-ID (what an EventSource sends on reconnect) wins over `cursor=`.
    let last_event = match headers.get("last-event-id").map(|v| v.to_str()) {
        None => None,
        Some(Ok(s)) if s.trim().is_empty() => None,
        Some(Ok(s)) => match s.trim().parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => return invalid("Last-Event-ID must be a change id"),
        },
        Some(Err(_)) => return invalid("Last-Event-ID must be a change id"),
    };
    let cursor = last_event.or(q.cursor);
    let recheck = if caller.runner.is_some() {
        let text = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(crate::token::bearer)
            .unwrap_or_default()
            .to_string();
        Recheck::Token(text)
    } else {
        let Some(Extension(si)) = signin else {
            return ApiError::Unauthorized.into_response();
        };
        let Some(secret) = si.cookies.get(&headers, SESSION) else {
            return ApiError::Unauthorized.into_response();
        };
        Recheck::Session {
            secret,
            idle: si.session_idle,
        }
    };
    let slot = match take_slot(&st.db, caller.account.uid) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    Hub::start(&st.db);
    // Subscribe before reading the head: every row after the head arrives on `rx`.
    let rx = st.db.changes.subscribe();
    let (last, pruned) = match head(&st.db, &st.db.pool).await {
        Ok(h) => h,
        Err(e) => return unavailable(&st.db, e),
    };
    let (out, body_rx) = mpsc::channel::<Bytes>(STREAM_BUFFER);
    let mut first = String::from("retry: 3000\n: ready\n\n");
    let start = match cursor {
        Some(c) if c < pruned || c > last => {
            first.push_str(&format!(
                "id: {last}\nevent: reset\ndata: {}\n\n",
                json!({ "cursor": last, "reason": "the cursor is outside the retained changes: list the board again, then follow from this id" })
            ));
            last
        }
        Some(c) => c,
        None => last,
    };
    let _ = out.try_send(Bytes::from(first));
    let s = Sub {
        db: st.db.clone(),
        viewer: caller.account.uid,
        rx,
        out,
        cursor: start,
        sent: start,
        filter,
        recheck,
        shutdown: st.ready.shutdown_watch(),
        _slot: slot,
    };
    tokio::spawn(s.run());
    let body = futures_util::stream::unfold(body_rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<Bytes, Infallible>(b), rx))
    });
    let mut r = Response::new(Body::from_stream(body));
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// One open stream (its own task; ends when the client goes, the buffer fills, the caller is
/// no longer valid, or the server shuts down).
struct Sub {
    db: Arc<Db>,
    /// The account that reads the stream ([`mask_actors`]).
    viewer: Uuid,
    rx: broadcast::Receiver<Msg>,
    out: mpsc::Sender<Bytes>,
    /// Every change up to here was seen (sent or filtered out).
    cursor: i64,
    /// The last id the client was given (an event or a heartbeat `id:`).
    sent: i64,
    filter: Filter,
    recheck: Recheck,
    shutdown: watch::Receiver<bool>,
    _slot: Slot,
}

enum Step {
    Go,
    End(&'static str),
}

impl Sub {
    /// Queue one frame; a client that cannot take one for [`SEND_TIMEOUT`] is too slow and is
    /// disconnected (it resumes by cursor). A burst larger than the buffer only waits.
    async fn send(&mut self, text: String) -> Step {
        match tokio::time::timeout(SEND_TIMEOUT, self.out.send(Bytes::from(text))).await {
            Ok(Ok(())) => Step::Go,
            Ok(Err(_)) => Step::End("client gone"),
            Err(_) => Step::End("slow consumer"),
        }
    }

    async fn deliver(&mut self, c: &Change) -> Step {
        self.cursor = c.id;
        if self.filter.matches(c) {
            self.sent = c.id;
            return self.send(c.sse()).await;
        }
        Step::Go
    }

    /// [`Sub::deliver`] for a row from the hub, which every subscriber shares: a masked copy.
    async fn deliver_live(&mut self, c: &Change) -> Step {
        let mut mine = [c.clone()];
        if self.filter.matches(c) {
            let slots = Some(&self.db.changes.mask_slots);
            if let Err(e) = mask_accounts(&self.db, self.viewer, &mut mine, slots).await {
                tracing::warn!(error = %self.db.err(e), "stream: cannot read account states");
                return Step::End("database unavailable");
            }
        }
        self.deliver(&mine[0]).await
    }

    /// Read the table from the cursor up to the head.
    async fn catch_up(&mut self) -> Step {
        loop {
            let read = async {
                let mut p = page(&self.db, self.cursor, PAGE, &self.filter).await?;
                let slots = Some(&self.db.changes.mask_slots);
                mask_accounts(&self.db, self.viewer, &mut p.changes, slots).await?;
                Ok::<Page, sqlx::Error>(p)
            };
            let p = match read.await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %self.db.err(e), "stream: cannot read changes");
                    return Step::End("database unavailable");
                }
            };
            if p.reset {
                self.cursor = p.head;
                self.sent = p.head;
                let msg = format!(
                    "id: {}\nevent: reset\ndata: {}\n\n",
                    p.head,
                    json!({ "cursor": p.head, "reason": "changes were removed before this stream read them: list the board again" })
                );
                return self.send(msg).await;
            }
            for c in &p.changes {
                if let Step::End(w) = self.deliver(c).await {
                    return Step::End(w);
                }
            }
            self.cursor = self.cursor.max(p.cursor);
            if !p.more {
                return Step::Go;
            }
        }
    }

    async fn run(mut self) {
        let why = self.run_inner().await;
        tracing::debug!(reason = why, "stream ended");
    }

    async fn run_inner(&mut self) -> &'static str {
        if let Step::End(w) = self.catch_up().await {
            return w;
        }
        let mut beat = tokio::time::interval_at(
            tokio::time::Instant::now() + self.db.changes.heartbeat,
            self.db.changes.heartbeat,
        );
        let mut check = tokio::time::interval_at(
            tokio::time::Instant::now() + self.db.changes.recheck,
            self.db.changes.recheck,
        );
        loop {
            if *self.shutdown.borrow() {
                return "server shutting down";
            }
            let step = tokio::select! {
                m = self.rx.recv() => match m {
                    Ok(Msg::Row(c)) if c.id <= self.cursor => Step::Go,
                    Ok(Msg::Row(c)) if c.id == self.cursor + 1 => self.deliver_live(&c).await,
                    // A gap (this subscriber missed rows) or a reconnect: the table decides.
                    Ok(Msg::Row(_)) | Ok(Msg::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        self.catch_up().await
                    }
                    Err(broadcast::error::RecvError::Closed) => Step::End("hub closed"),
                },
                _ = beat.tick() => {
                    // The id line moves the client's Last-Event-ID past filtered-out changes.
                    let text = if self.cursor > self.sent {
                        self.sent = self.cursor;
                        format!(": heartbeat\nid: {}\n\n", self.cursor)
                    } else {
                        ": heartbeat\n\n".to_string()
                    };
                    self.send(text).await
                }
                _ = check.tick() => {
                    if self.recheck.still_valid(&self.db).await {
                        Step::Go
                    } else {
                        Step::End("token or session no longer valid")
                    }
                }
                _ = self.shutdown.changed() => Step::End("server shutting down"),
                _ = self.out.closed() => Step::End("client gone"),
            };
            if let Step::End(w) = step {
                return w;
            }
        }
    }
}

/// Changes a board answer implies: the change itself and the leases it expired. Used by
/// `board::once` (the caller knows the job; this reads only ids, states and types).
pub fn expired_of(team: &str, v: &Value) -> Vec<NewChange> {
    v.get("expired")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    let seq = e.get("seq").and_then(Value::as_i64)?;
                    let t = e.get("team").and_then(Value::as_str).unwrap_or(team);
                    Some(NewChange {
                        team: t.to_string(),
                        kind: "task.expired".into(),
                        task: Some(seq),
                        state: Some("open".into()),
                        detail: json!({ "from": e.get("from"), "reason": "lease_ran_out" }),
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A lease the server ended on the holder's behalf (stage M3a: `runner_gone`, `not_held`):
/// a `task.expired` row with that reason, the task open again.
pub fn ended(team: &str, seq: i64, reason: &str) -> NewChange {
    NewChange {
        team: team.to_string(),
        kind: "task.expired".into(),
        task: Some(seq),
        state: Some("open".into()),
        detail: json!({ "reason": reason }),
        ..Default::default()
    }
}

/// Tasks a transaction discarded (stage M3b, the answer's `discarded`: `{team, seq, reason,
/// failures}`): one `task.discarded` row each, state `discarded`.
pub fn discarded_of(v: &Value) -> Vec<NewChange> {
    v.get("discarded")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|d| {
                    Some(NewChange {
                        team: d.get("team").and_then(Value::as_str)?.to_string(),
                        kind: "task.discarded".into(),
                        task: Some(d.get("seq").and_then(Value::as_i64)?),
                        state: Some("discarded".into()),
                        detail: json!({ "reason": d.get("reason"), "failures": d.get("failures") }),
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Stage M3c: the first decision on a task through the orphan fallback (the answer's
/// `orphanFallback`: `{issuer, decision}`): one `task.orphan_fallback` row.
pub fn orphan_of(team: &str, seq: i64, v: &Value) -> Option<NewChange> {
    let o = v.get("orphanFallback").filter(|o| o.is_object())?;
    Some(NewChange {
        team: team.to_string(),
        kind: "task.orphan_fallback".into(),
        task: Some(seq),
        state: v
            .pointer("/task/state")
            .and_then(Value::as_str)
            .map(String::from),
        detail: json!({ "issuer": o.get("issuer"), "decision": o.get("decision") }),
        ..Default::default()
    })
}

/// Stage M3c: a supervision answer (`supervise`: take, renew or release; `supervisor`: the
/// lease acted on, `{account, name, epoch, until}`): `task.supervised` for a take or a renew,
/// `task.supervision_released` for a release (`lifted` when an admin lifted another's lease).
/// Ids and names only.
pub fn supervision_of(team: &str, seq: i64, v: &Value) -> Option<NewChange> {
    let action = v.get("supervise").and_then(Value::as_str)?;
    let s = v.get("supervisor").filter(|s| s.is_object())?;
    let (kind, detail) = if action == "release" {
        let lifted = v.get("lifted").and_then(Value::as_bool).unwrap_or(false);
        (
            "task.supervision_released",
            json!({ "supervisor": s.get("account"), "name": s.get("name"), "epoch": s.get("epoch"),
                    "lifted": lifted, "reason": if lifted { "lifted" } else { "released" } }),
        )
    } else {
        (
            "task.supervised",
            json!({ "supervisor": s.get("account"), "name": s.get("name"), "epoch": s.get("epoch"),
                    "until": s.get("until"), "action": action }),
        )
    };
    Some(NewChange {
        team: team.to_string(),
        kind: kind.into(),
        task: Some(seq),
        state: v
            .pointer("/task/state")
            .and_then(Value::as_str)
            .map(String::from),
        detail,
        ..Default::default()
    })
}

/// Stage M3c: a lease the server ended on the way (`supervisionEnded`: `{supervisor, name,
/// epoch, reason}`; reasons `decided`, `decider_changed`, `holder_claimed`, `not_eligible`,
/// `preempted`): one `task.supervision_released` row.
pub fn supervision_ended_of(team: &str, seq: i64, v: &Value) -> Option<NewChange> {
    let e = v.get("supervisionEnded").filter(|e| e.is_object())?;
    Some(NewChange {
        team: team.to_string(),
        kind: "task.supervision_released".into(),
        task: Some(seq),
        state: v
            .pointer("/task/state")
            .and_then(Value::as_str)
            .map(String::from),
        detail: json!({ "supervisor": e.get("supervisor"), "name": e.get("name"), "epoch": e.get("epoch"),
                        "lifted": false, "reason": e.get("reason") }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervision_and_orphan_answers_become_change_rows() {
        let v = json!({ "supervise": "take", "task": { "state": "review" },
            "supervisor": { "account": "u1", "name": "alice", "epoch": 2, "until": "t" } });
        let r = supervision_of("a", 3, &v).unwrap();
        assert_eq!(r.kind, "task.supervised");
        assert_eq!(r.detail["name"], "alice");
        assert_eq!(r.detail["epoch"], 2);
        let v = json!({ "supervise": "release", "lifted": true,
            "supervisor": { "account": "u1", "name": "alice", "epoch": 2 } });
        let r = supervision_of("a", 3, &v).unwrap();
        assert_eq!(r.kind, "task.supervision_released");
        assert_eq!(r.detail["lifted"], true);
        assert!(supervision_of("a", 3, &json!({})).is_none());
        let v = json!({ "orphanFallback": { "issuer": "u9", "decision": "approve" } });
        let r = orphan_of("a", 3, &v).unwrap();
        assert_eq!(r.kind, "task.orphan_fallback");
        assert_eq!(r.detail["issuer"], "u9");
        assert!(orphan_of("a", 3, &json!({})).is_none());
    }

    #[test]
    fn discarded_entries_become_change_rows() {
        let v = json!({ "discarded": [
            { "team": "a", "seq": 3, "reason": "runner_gone", "failures": 3 },
            { "seq": 4 },
        ] });
        let rows = discarded_of(&v);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "task.discarded");
        assert_eq!(rows[0].state.as_deref(), Some("discarded"));
        assert_eq!(rows[0].detail["reason"], "runner_gone");
        assert!(discarded_of(&json!({})).is_empty());
    }

    fn ch(id: i64, team: &str, ty: Option<&str>) -> Change {
        Change {
            id,
            at: Utc::now(),
            team: team.into(),
            kind: "task.add".into(),
            task: Some(1),
            post: None,
            task_type: ty.map(String::from),
            state: Some("open".into()),
            actor: None,
            detail: json!({}),
        }
    }

    #[test]
    fn filters_by_team_and_type_and_types_leave_posts_out() {
        let f = Filter::parse(Some("alpha, beta"), Some("implement")).unwrap();
        assert!(f.matches(&ch(1, "alpha", Some("implement"))));
        assert!(!f.matches(&ch(1, "gamma", Some("implement"))));
        assert!(!f.matches(&ch(1, "alpha", Some("review"))));
        assert!(!f.matches(&ch(1, "alpha", None)));
        assert!(Filter::default().matches(&ch(1, "x", None)));
        assert!(Filter::parse(Some("bad/team"), None).is_err());
        assert!(Filter::parse(None, Some("nonsense")).is_err());
    }

    #[test]
    fn an_event_is_one_sse_frame_with_the_id_and_kind() {
        let s = ch(42, "alpha", Some("test")).sse();
        assert!(s.starts_with("id: 42\nevent: task.add\ndata: {"), "{s}");
        assert!(s.ends_with("}\n\n"));
        assert_eq!(s.matches('\n').count(), 4);
    }

    #[test]
    fn the_channel_fits_an_identifier_and_differs_per_schema() {
        let a = channel_for("barycenter");
        assert!(a.len() < 63);
        assert_ne!(a, channel_for("other"));
    }
}
