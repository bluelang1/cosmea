//! The artifact store (stage M4c): opaque files a `bundle` task's runners exchange through
//! the server, so a runner of another account never holds a credential for the issuer's
//! repository (the M4 plan §4 option D, design notes not in this repository). The server
//! never runs git and never looks
//! inside a file: it stores bytes under ids it made, with their SHA-256 and size, and decides
//! who may write and read them. Decisions and the access matrix: stage M4c design notes
//! (not in this repository).
//!
//! - **Kinds.** `base` (the issuer's runner exports it; one per task, a new one replaces the
//!   old), `checkpoint` (the current attempt's runner; the newest
//!   `max_checkpoints_per_attempt` per attempt are kept) and `result` (the current attempt's
//!   runner; one per attempt, a new one replaces the old).
//! - **Folder backend.** A file is named only by its server-made id (32 hex digits) under two
//!   fan-out folders (`ab/cd/abcd…`), never by anything a client sent. It is written to
//!   `<id>.part` in the same folder, fsynced, renamed, and the folder fsynced. Folders are
//!   0700 and files 0600. No symbolic link inside `dir` is ever followed: every folder and
//!   file is checked with `symlink_metadata` before use, and the cleanup walk never enters a
//!   link. The seam for another backend (S3, not built) is the [`folder`] module: write a new
//!   object from a stream, open one for reading, remove one, list ids.
//! - **Upload in two short transactions around the stream.** The first checks rights, limits
//!   and the declared size and SHA-256, charges the runner's daily budget and inserts the row
//!   as `writing`; the body is then streamed to disk (never held in memory) and refused as
//!   soon as it passes the declared size; the second transaction checks the rights again
//!   (fencing), stores the row and marks what it replaces `deleting`. A refused or failed
//!   upload leaves no file and no row behind.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use board_store::pg::PgConnection;
use board_store::StoreError;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Connection, Row};
use uuid::Uuid;

use crate::accounts;
use crate::auth::Caller;
use crate::board::{self, db_err, BoardError, Who, BOARD_HOST};
use crate::board_meta::{self as meta, Target, Writer};
use crate::changes::{self, NewChange};
use crate::clock::Ctx;
use crate::db::Db;
use crate::http::AppState;

/// The artifact kinds (also the upload path's last segment).
pub const KINDS: [&str; 3] = ["base", "checkpoint", "result"];
/// The upload's expected SHA-256 (64 lower-case hex digits); also sent with every download.
pub const SHA_HEADER: &str = "x-artifact-sha256";
/// The upload's expected length in bytes (a `Content-Length`, when sent, must agree).
pub const SIZE_HEADER: &str = "x-artifact-size";
/// Bytes read from a file per download chunk.
const CHUNK: usize = 64 * 1024;
/// A file in `dir` without a row is removed by the cleanup only when older than this (an
/// upload's row is inserted before its file is written, so this is only a safety margin).
pub const ORPHAN_GRACE: Duration = Duration::from_secs(3600);
/// Most rows one cleanup run removes.
pub const CLEANUP_BATCH: i64 = 500;
/// The file that marks an initialised store; without it in `dir` the store is unavailable.
pub const MARKER: &str = ".cosmea-artifact-store";
/// Days of `artifact_uploads_daily` rows kept.
pub const DAILY_KEEP_DAYS: i32 = 7;

/// Make the store in `dir` (stage M4c review): only with `init_if_empty`, only when `dir` is
/// absent or an empty folder; then the folder (0700) and the marker are made. An initialised
/// store (marker present) is left as it is. Called by `serve` at startup only; requests and
/// the cleanup never create `dir` (an unmounted volume must not be filled on the wrong disk).
pub fn init(cfg: &ArtifactsConfig) -> Result<&'static str, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = &cfg.dir;
    if folder::ready_sync(dir) {
        return Ok("ready");
    }
    let empty = match std::fs::read_dir(dir) {
        Ok(mut rd) => rd.next().is_none(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("[artifacts] dir {}: {e}", dir.display())),
    };
    if !empty {
        return Err(format!(
            "[artifacts] dir {} is not empty and has no {MARKER}: the artifact store stays unavailable (is the volume mounted?)",
            dir.display()
        ));
    }
    if !cfg.init_if_empty {
        return Err(format!(
            "[artifacts] dir {} is not an initialised artifact store: set init_if_empty = true for the first start",
            dir.display()
        ));
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("[artifacts] dir {}: {e}", dir.display()))?;
    let marker = dir.join(MARKER);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("[artifacts] {}: {e}", marker.display()))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok("initialised")
}

/// `[artifacts]` as loaded (`config.rs`).
#[derive(Debug, Clone)]
pub struct ArtifactsConfig {
    /// The folder (absolute); created 0700 on first use.
    pub dir: PathBuf,
    /// Largest artifact (bytes).
    pub max_bytes: u64,
    /// Most bytes stored for one task, all kinds and attempts together (uploads in progress
    /// count).
    pub max_total_bytes: u64,
    /// Days an artifact is kept after its task reached a final state (done, failed,
    /// cancelled).
    pub keep_days: u64,
    /// Checkpoints kept per attempt (a new one past this replaces the oldest).
    pub max_checkpoints_per_attempt: u32,
    /// Bytes one runner may upload per UTC day (refused uploads count).
    pub runner_daily_bytes: u64,
    /// Uploads one runner may start per UTC day.
    pub runner_daily_uploads: u32,
    /// Request timeout of the artifact routes (the board's `request_timeout_secs` is short).
    pub request_timeout: Duration,
    /// Least time between two cleanup runs of the sweeper.
    pub cleanup_every: Duration,
    /// Most bytes stored (and being uploaded) by one uploading account, over all tasks.
    pub account_max_bytes: u64,
    /// An upload body (or a download's reader) idle this long between two chunks is cut.
    pub idle_timeout: Duration,
    /// [`init`] may make the store in an absent or empty `dir` (never otherwise).
    pub init_if_empty: bool,
}

pub mod defaults {
    pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
    pub const MAX_BYTES_MAX: u64 = 16 * 1024 * 1024 * 1024;
    pub const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
    pub const KEEP_DAYS: u64 = 14;
    pub const MAX_CHECKPOINTS_PER_ATTEMPT: u32 = 10;
    pub const RUNNER_DAILY_BYTES: u64 = 8 * 1024 * 1024 * 1024;
    pub const RUNNER_DAILY_UPLOADS: u32 = 200;
    pub const REQUEST_TIMEOUT_SECS: u64 = 1800;
    pub const CLEANUP_EVERY_SECS: u64 = 3600;
    pub const ACCOUNT_MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;
    pub const IDLE_TIMEOUT_SECS: u64 = 60;
    /// Uploads one runner may have in progress at once.
    pub const UPLOADS_PER_RUNNER: i64 = 2;
}

/// The store as the server holds it (`Db::artifacts`).
#[derive(Debug)]
pub struct Store {
    pub cfg: ArtifactsConfig,
    last_cleanup: Mutex<Option<Instant>>,
}

impl Store {
    pub fn new(cfg: ArtifactsConfig) -> Store {
        Store {
            cfg,
            last_cleanup: Mutex::new(None),
        }
    }
}

// ── Errors ───────────────────────────────────────────────────────────────

/// A refusal of an artifact route: a board error (rate limit, not found, lease lost, …) or one
/// of this module's own codes.
#[derive(Debug)]
pub enum Fail {
    Board(BoardError),
    Art(StatusCode, &'static str, String),
}

impl From<BoardError> for Fail {
    fn from(e: BoardError) -> Fail {
        Fail::Board(e)
    }
}

impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Fail {
        Fail::Board(BoardError::Store(e))
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        match self {
            Fail::Board(e) => e.into_response(),
            Fail::Art(s, code, message) => {
                // A 500's detail (paths, OS errors) goes to the log only.
                let message = if s == StatusCode::INTERNAL_SERVER_ERROR {
                    tracing::error!(code, message, "artifacts");
                    "the artifact store failed: see the server log".to_string()
                } else {
                    if s.is_server_error() {
                        tracing::error!(code, message, "artifacts");
                    }
                    message
                };
                (s, Json(json!({ "error": code, "message": message }))).into_response()
            }
        }
    }
}

fn art(s: StatusCode, code: &'static str, m: impl Into<String>) -> Fail {
    Fail::Art(s, code, m.into())
}

fn off() -> Fail {
    art(
        StatusCode::NOT_FOUND,
        "artifacts_off",
        "this server has no artifact store ([artifacts] dir is not set)",
    )
}

fn forbidden(m: impl Into<String>) -> Fail {
    Fail::Board(BoardError::forbidden(m))
}

fn io_fail(what: &str, e: std::io::Error) -> Fail {
    art(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        format!("artifact store: {what}: {e}"),
    )
}

fn unavailable() -> Fail {
    art(
        StatusCode::SERVICE_UNAVAILABLE,
        "artifacts_unavailable",
        "the artifact store's folder is not available on the server (not mounted or not initialised): ask the operator",
    )
}

fn dbf(db: &Db, e: sqlx::Error) -> Fail {
    Fail::from(db_err(db, e))
}

// ── Routes ───────────────────────────────────────────────────────────────

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/teams/{team}/tasks/{seq}/artifacts", get(list))
        .route(
            "/v1/teams/{team}/tasks/{seq}/artifacts/{name}",
            get(download).post(upload),
        )
        .route_layer(axum::middleware::from_fn(crate::api::session_no_store))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EpochQuery {
    lease_epoch: Option<i64>,
}

fn parse_seq(raw: &str) -> Result<i64, Fail> {
    raw.trim_start_matches('#')
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Fail::from(BoardError::invalid(format!("not a task number: {raw}"))))
}

fn parse_query(q: Result<Query<EpochQuery>, QueryRejection>) -> Result<EpochQuery, Fail> {
    q.map(|Query(q)| q)
        .map_err(|e| Fail::from(BoardError::invalid(format!("bad query: {}", e.body_text()))))
}

/// An artifact id as the client sends it: exactly 32 lower-case hex digits or a hyphenated
/// UUID; anything else (`..`, slashes, encoded separators) is not an id.
fn parse_id(raw: &str) -> Option<Uuid> {
    let ok_chars = raw
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if !ok_chars || !(raw.len() == 32 || raw.len() == 36) {
        return None;
    }
    Uuid::parse_str(raw).ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One transaction with the database clock read first.
async fn begin<'c>(
    db: &Db,
    c: &'c mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    request_id: &str,
) -> Result<(sqlx::Transaction<'c, sqlx::Postgres>, Ctx), Fail> {
    let mut tx = c.begin().await.map_err(|e| dbf(db, e))?;
    let ctx = Ctx::read(&mut tx, request_id.to_string())
        .await
        .map_err(|e| dbf(db, e))?;
    Ok((tx, ctx))
}

/// The task as the artifact rules need it.
struct Task {
    t: Target,
    team: String,
    workspace: Option<String>,
}

impl Task {
    fn finished(&self) -> bool {
        matches!(self.t.state.as_str(), "done" | "failed" | "cancelled")
    }

    fn issuer_is(&self, account: Uuid) -> bool {
        self.t.issuer == Some(account)
    }

    fn label(&self) -> String {
        format!("task:{}#{}", self.team, self.t.seq)
    }
}

async fn load_task(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    team: &str,
    seq: i64,
    lock: bool,
) -> Result<Task, Fail> {
    let team_uid: Option<String> = sqlx::query_scalar(
        &db.s("SELECT uid FROM @@.teams WHERE team = $1 AND home_host = $2 AND deleted_at IS NULL"),
    )
    .bind(team)
    .bind(BOARD_HOST)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    let missing = || {
        Fail::from(StoreError::NotFound(format!(
            "no task #{seq} in team {team}"
        )))
    };
    let team_uid = team_uid.ok_or_else(missing)?;
    let t = meta::load_target(db, c, &team_uid, seq, ctx.now)
        .await?
        .ok_or_else(missing)?;
    let lock_sql = if lock { " FOR UPDATE" } else { "" };
    let workspace: Option<Option<String>> = sqlx::query_scalar(&db.s(&format!(
        "SELECT workspace FROM @@.task_meta WHERE task_uid = $1{lock_sql}"
    )))
    .bind(&t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    Ok(Task {
        t,
        team: team.to_string(),
        workspace: workspace.flatten(),
    })
}

fn need_bundle(task: &Task) -> Result<(), Fail> {
    if task.workspace.as_deref() == Some("bundle") {
        return Ok(());
    }
    Err(art(
        StatusCode::UNPROCESSABLE_ENTITY,
        "not_bundle",
        format!(
            "#{}: artifacts go with a bundle workspace only (this task's is {})",
            task.t.seq,
            task.workspace.as_deref().unwrap_or("local")
        ),
    ))
}

fn runner_of(who: &Who, what: &str) -> Result<Uuid, Fail> {
    who.runner.ok_or_else(|| {
        forbidden(format!(
            "{what} needs a computer token: a browser session cannot do it"
        ))
    })
}

/// The open attempt of another account than the issuer's, if any (its account).
async fn foreign_holder(db: &Db, c: &mut PgConnection, task: &Task) -> Result<bool, Fail> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        &db.s("SELECT account_uid FROM @@.task_attempts WHERE task_uid = $1 AND ended_at IS NULL"),
    )
    .bind(&task.t.uid)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    Ok(accounts.iter().any(|a| !task.issuer_is(*a)))
}

/// What an upload is for, once its rights were checked.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Base,
    Checkpoint { attempt: i64, epoch: i64 },
    Result { attempt: i64, epoch: i64 },
}

impl Slot {
    fn kind(&self) -> &'static str {
        match self {
            Slot::Base => "base",
            Slot::Checkpoint { .. } => "checkpoint",
            Slot::Result { .. } => "result",
        }
    }

    fn attempt(&self) -> Option<i64> {
        match self {
            Slot::Base => None,
            Slot::Checkpoint { attempt, .. } | Slot::Result { attempt, .. } => Some(*attempt),
        }
    }

    fn epoch(&self) -> Option<i64> {
        match self {
            Slot::Base => None,
            Slot::Checkpoint { epoch, .. } | Slot::Result { epoch, .. } => Some(*epoch),
        }
    }
}

/// The upload rights (checked before the stream and again before the row is stored):
/// - `base`: a runner of the task's issuer account, while the task is not finished and no
///   attempt of another account is open on it (the executor's code never changes under it).
/// - `checkpoint` / `result`: the runner of the task's current open attempt, fenced by
///   `leaseEpoch` (the same check as every worker write, `board_meta::check_epoch`).
async fn upload_slot(
    db: &Db,
    c: &mut PgConnection,
    task: &Task,
    who: &Who,
    runner: Uuid,
    kind: &str,
    epoch: Option<i64>,
) -> Result<Slot, Fail> {
    need_bundle(task)?;
    let n = task.t.seq;
    match kind {
        "base" => {
            if epoch.is_some() {
                return Err(Fail::from(BoardError::invalid(
                    "leaseEpoch goes with checkpoint and result uploads; a base belongs to the task",
                )));
            }
            if !task.issuer_is(who.account) {
                return Err(forbidden(format!(
                    "#{n}: only a runner of the task's issuer account uploads its base"
                )));
            }
            if task.finished() {
                return Err(art(
                    StatusCode::CONFLICT,
                    "task_finished",
                    format!("#{n} is {}: its base cannot change", task.t.state),
                ));
            }
            if foreign_holder(db, c, task).await? {
                return Err(art(
                    StatusCode::CONFLICT,
                    "task_held",
                    format!("#{n} is being worked on by another account: its base cannot change until that attempt ends"),
                ));
            }
            Ok(Slot::Base)
        }
        "checkpoint" | "result" => {
            let w = Writer {
                account: who.account,
                runner: Some(runner),
            };
            let attempt = meta::check_epoch(db, c, &task.t, epoch, w)
                .await?
                .ok_or_else(|| {
                    Fail::from(StoreError::LeaseLost(format!(
                        "#{n}: no open attempt holds this task"
                    )))
                })?;
            let epoch = epoch.unwrap_or_default();
            Ok(if kind == "result" {
                Slot::Result { attempt, epoch }
            } else {
                Slot::Checkpoint { attempt, epoch }
            })
        }
        _ => Err(art(
            StatusCode::NOT_FOUND,
            "not_found",
            "unknown artifact kind (base, checkpoint, result)",
        )),
    }
}

/// The stored rows a new artifact in `slot` replaces when it is stored: the base, the
/// attempt's result, or the attempt's oldest checkpoints past the limit.
async fn replaced(
    db: &Db,
    c: &mut PgConnection,
    task_uid: &str,
    slot: Slot,
    keep_checkpoints: u32,
) -> Result<Vec<(Uuid, i64)>, Fail> {
    let rows: Vec<(Uuid, i64)> = match slot {
        Slot::Base => sqlx::query_as(&db.s(
            "SELECT id, size FROM @@.artifacts WHERE task_uid = $1 AND kind = 'base' AND state = 'stored'",
        ))
        .bind(task_uid)
        .fetch_all(&mut *c)
        .await,
        Slot::Result { attempt, .. } => sqlx::query_as(&db.s(
            "SELECT id, size FROM @@.artifacts WHERE attempt_id = $1 AND kind = 'result' AND state = 'stored'",
        ))
        .bind(attempt)
        .fetch_all(&mut *c)
        .await,
        Slot::Checkpoint { attempt, .. } => sqlx::query_as(&db.s(
            "SELECT id, size FROM @@.artifacts a WHERE attempt_id = $1 AND kind = 'checkpoint' AND state = 'stored'
               AND NOT EXISTS (SELECT 1 FROM @@.task_checks k WHERE k.checkpoint_id = a.id
                                 AND k.state IN ('requested','running'))
             ORDER BY created_at DESC, id DESC OFFSET $2",
        ))
        .bind(attempt)
        .bind(i64::from(keep_checkpoints) - 1)
        .fetch_all(&mut *c)
        .await,
    }
    .map_err(|e| dbf(db, e))?;
    Ok(rows)
}

fn header_str<'h>(h: &'h HeaderMap, name: &str) -> Option<&'h str> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
}

/// The declared SHA-256 and size of an upload.
fn declared(h: &HeaderMap) -> Result<(String, u64), Fail> {
    let bad = |m: String| art(StatusCode::BAD_REQUEST, "invalid_upload", m);
    let sha = header_str(h, SHA_HEADER).ok_or_else(|| {
        bad(format!(
            "{SHA_HEADER} (the SHA-256, 64 lower-case hex digits) is required"
        ))
    })?;
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad(format!(
            "{SHA_HEADER} must be 64 lower-case hex digits"
        )));
    }
    let size = header_str(h, SIZE_HEADER)
        .ok_or_else(|| bad(format!("{SIZE_HEADER} (the length in bytes) is required")))?
        .parse::<u64>()
        .map_err(|_| bad(format!("{SIZE_HEADER} must be a whole number of bytes")))?;
    if let Some(cl) = header_str(h, header::CONTENT_LENGTH.as_str()) {
        if cl.parse::<u64>().ok() != Some(size) {
            return Err(bad(format!("Content-Length and {SIZE_HEADER} disagree")));
        }
    }
    Ok((sha.to_string(), size))
}

// ── Upload ───────────────────────────────────────────────────────────────

/// What the first transaction of an upload decided.
enum Prepared {
    /// The same content is already stored in this slot: nothing to read or write.
    Same(Value),
    /// A new row (`writing`) to stream into.
    New { id: Uuid, slot: Slot },
}

async fn upload(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, kind)): Path<(String, String, String)>,
    q: Result<Query<EpochQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Fail> {
    let store = st.db.artifacts.as_ref().ok_or_else(off)?;
    let who = board::admit_write_plain(&st, &caller)?;
    if headers.contains_key(crate::idempotency::HEADER) {
        return Err(Fail::from(BoardError::InvalidIdempotencyKey(
            "artifact uploads take no Idempotency-Key: send the same upload again (the same content in the same place is answered without storing it twice)".into(),
        )));
    }
    let seq = parse_seq(&seq)?;
    if !KINDS.contains(&kind.as_str()) {
        return Err(art(
            StatusCode::NOT_FOUND,
            "not_found",
            "unknown artifact kind (base, checkpoint, result)",
        ));
    }
    let q = parse_query(q)?;
    let runner = runner_of(&who, "an artifact upload")?;
    let (sha, size) = declared(&headers)?;
    if size > store.cfg.max_bytes {
        return Err(art(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            format!("an artifact holds at most {} bytes", store.cfg.max_bytes),
        ));
    }
    if !folder::ready(&store.cfg.dir).await {
        return Err(unavailable());
    }
    let db = &st.db;
    let rid = caller.request_id.clone();
    let prepared = prepare(
        db,
        store,
        &who,
        runner,
        &team,
        seq,
        &kind,
        q.lease_epoch,
        &sha,
        size,
        &rid,
    )
    .await?;
    let (id, slot) = match prepared {
        Prepared::Same(v) => return Ok((StatusCode::OK, Json(v)).into_response()),
        Prepared::New { id, slot } => (id, slot),
    };
    // From here the row and the partial file go on any way out: an error (below) or the
    // handler being dropped (client gone, request timeout: the guard).
    let mut guard = Guard {
        db: Some(st.db.clone()),
        id,
    };
    let idle = store.cfg.idle_timeout;
    if let Err(e) = folder::write_new(&store.cfg.dir, id, body, size, &sha, idle).await {
        guard.db = None;
        forget(db, store, id).await;
        return Err(e);
    }
    match finish(db, store, &who, &team, seq, id, slot, &rid).await {
        Ok((v, gone)) => {
            guard.db = None;
            for old in gone {
                remove_one(db, store, old).await;
            }
            Ok((StatusCode::CREATED, Json(v)).into_response())
        }
        Err(e) => {
            guard.db = None;
            forget(db, store, id).await;
            Err(e)
        }
    }
}

/// Removes an upload's `writing` row and partial file when its handler is dropped before it
/// finished (the client went away, the request timed out).
struct Guard {
    db: Option<std::sync::Arc<Db>>,
    id: Uuid,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(db) = self.db.take() else { return };
        let id = self.id;
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                if let Some(store) = db.artifacts.as_ref() {
                    forget(&db, store, id).await;
                }
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare(
    db: &Db,
    store: &Store,
    who: &Who,
    runner: Uuid,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    sha: &str,
    size: u64,
    rid: &str,
) -> Result<Prepared, Fail> {
    let mut conn = db.pool.acquire().await.map_err(|e| dbf(db, e))?;
    let (mut tx, ctx) = begin(db, &mut conn, rid).await?;
    let c: &mut PgConnection = &mut tx;
    let task = load_task(db, c, &ctx, team, seq, true).await?;
    let slot = upload_slot(db, c, &task, who, runner, kind, epoch).await?;
    let size_i = size as i64;
    // The same content in the same place: answered from the row, nothing stored twice.
    let same: Option<Uuid> = sqlx::query_scalar(&db.s(
        "SELECT id FROM @@.artifacts WHERE task_uid = $1 AND kind = $2 AND attempt_id IS NOT DISTINCT FROM $3
           AND sha256 = $4 AND size = $5 AND state = 'stored' LIMIT 1",
    ))
    .bind(&task.t.uid)
    .bind(slot.kind())
    .bind(slot.attempt())
    .bind(sha)
    .bind(size_i)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    if let Some(id) = same {
        let v = describe(db, c, id).await?;
        tx.commit().await.map_err(|e| dbf(db, e))?;
        return Ok(Prepared::Same(json!({ "artifact": v, "stored": false })));
    }
    // The task's total: stored and in-progress rows, less what this one replaces.
    let total: i64 = sqlx::query_scalar(&db.s(
        "SELECT coalesce(sum(size), 0)::bigint FROM @@.artifacts WHERE task_uid = $1 AND state IN ('writing','stored')",
    ))
    .bind(&task.t.uid)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    let freed: i64 = replaced(
        db,
        c,
        &task.t.uid,
        slot,
        store.cfg.max_checkpoints_per_attempt,
    )
    .await?
    .iter()
    .map(|(_, s)| *s)
    .sum();
    if (total - freed).max(0) as u64 + size > store.cfg.max_total_bytes {
        return Err(art(
            StatusCode::PAYLOAD_TOO_LARGE,
            "task_quota",
            format!(
                "#{seq}: its artifacts would pass {} bytes (max_total_bytes)",
                store.cfg.max_total_bytes
            ),
        ));
    }
    // At most UPLOADS_PER_RUNNER uploads of one runner at once (rows still `writing` within
    // the request timeout); the lock makes two starts of one runner take turns.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("artifact-upload:{}:{runner}", db.schema))
        .execute(&mut *c)
        .await
        .map_err(|e| dbf(db, e))?;
    let running: i64 = sqlx::query_scalar(&db.s(
        "SELECT count(*) FROM @@.artifacts WHERE uploader_runner_uid = $1 AND state = 'writing'
           AND created_at > $2 - make_interval(secs => $3)",
    ))
    .bind(runner)
    .bind(ctx.now)
    .bind(store.cfg.request_timeout.as_secs_f64())
    .fetch_one(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    if running >= defaults::UPLOADS_PER_RUNNER {
        return Err(art(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_uploads",
            format!(
                "this computer already has {running} artifact uploads in progress: wait for one to end"
            ),
        ));
    }
    // The uploading account's stored bytes over all tasks.
    let mine: i64 = sqlx::query_scalar(
        &db.s("SELECT coalesce(sum(size), 0)::bigint FROM @@.artifacts
         WHERE uploader_account_uid = $1 AND state IN ('writing','stored')"),
    )
    .bind(who.account)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    if mine.max(0) as u64 + size > store.cfg.account_max_bytes {
        return Err(art(
            StatusCode::PAYLOAD_TOO_LARGE,
            "account_quota",
            format!(
                "your account's artifacts would pass {} bytes (account_max_bytes)",
                store.cfg.account_max_bytes
            ),
        ));
    }
    // The runner's daily budget (charged now: a refused or broken upload still counts).
    let (bytes, uploads): (i64, i32) = sqlx::query_as(&db.s(
        "INSERT INTO @@.artifact_uploads_daily (runner_uid, day, bytes, uploads)
         VALUES ($1, ($2 AT TIME ZONE 'UTC')::date, $3, 1)
         ON CONFLICT (runner_uid, day) DO UPDATE
           SET bytes = @@.artifact_uploads_daily.bytes + EXCLUDED.bytes,
               uploads = @@.artifact_uploads_daily.uploads + 1
         RETURNING bytes, uploads",
    ))
    .bind(runner)
    .bind(ctx.now)
    .bind(size_i)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    if bytes as u64 > store.cfg.runner_daily_bytes
        || uploads as u64 > u64::from(store.cfg.runner_daily_uploads)
    {
        return Err(art(
            StatusCode::TOO_MANY_REQUESTS,
            "upload_budget",
            format!(
                "this computer's artifact uploads for today are used up ({} bytes or {} uploads per UTC day)",
                store.cfg.runner_daily_bytes, store.cfg.runner_daily_uploads
            ),
        ));
    }
    let id = Uuid::new_v4();
    sqlx::query(&db.s(
        "INSERT INTO @@.artifacts (id, task_uid, team, seq, kind, attempt_id, lease_epoch, sha256, size,
           uploader_runner_uid, uploader_account_uid, created_at, state)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'writing')",
    ))
    .bind(id)
    .bind(&task.t.uid)
    .bind(team)
    .bind(seq)
    .bind(slot.kind())
    .bind(slot.attempt())
    .bind(slot.epoch())
    .bind(sha)
    .bind(size_i)
    .bind(runner)
    .bind(who.account)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    tx.commit().await.map_err(|e| dbf(db, e))?;
    Ok(Prepared::New { id, slot })
}

/// The second transaction: rights again (the attempt may have ended while the body
/// streamed), then the row is stored and what it replaces marked `deleting`.
#[allow(clippy::too_many_arguments)]
async fn finish(
    db: &Db,
    store: &Store,
    who: &Who,
    team: &str,
    seq: i64,
    id: Uuid,
    slot: Slot,
    rid: &str,
) -> Result<(Value, Vec<Uuid>), Fail> {
    let mut conn = db.pool.acquire().await.map_err(|e| dbf(db, e))?;
    let (mut tx, ctx) = begin(db, &mut conn, rid).await?;
    let c: &mut PgConnection = &mut tx;
    // FOR UPDATE on the task's meta row: two uploads of one task finish one after the other.
    let task = load_task(db, c, &ctx, team, seq, true).await?;
    let runner = who.runner.unwrap_or_default();
    let again = upload_slot(db, c, &task, who, runner, slot.kind(), slot.epoch()).await?;
    if again.attempt() != slot.attempt() {
        return Err(Fail::from(StoreError::LeaseLost(format!(
            "#{seq}: the attempt changed while the upload streamed"
        ))));
    }
    let gone: Vec<Uuid> = replaced(
        db,
        c,
        &task.t.uid,
        slot,
        store.cfg.max_checkpoints_per_attempt,
    )
    .await?
    .into_iter()
    .map(|(id, _)| id)
    .collect();
    sqlx::query(&db.s("UPDATE @@.artifacts SET state = 'deleting' WHERE id = ANY($1)"))
        .bind(&gone)
        .execute(&mut *c)
        .await
        .map_err(|e| dbf(db, e))?;
    let stored = sqlx::query(&db.s(
        "UPDATE @@.artifacts SET state = 'stored', stored_at = $2 WHERE id = $1 AND state = 'writing'",
    ))
    .bind(id)
    .bind(ctx.now)
    .execute(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    if stored.rows_affected() != 1 {
        return Err(art(
            StatusCode::CONFLICT,
            "upload_abandoned",
            "the upload took too long and was cleaned up: send it again",
        ));
    }
    let v = describe(db, c, id).await?;
    accounts::audit(
        db,
        c,
        &ctx,
        accounts::Actor {
            account: Some(who.account),
            runner: who.runner,
        },
        "artifact.store",
        &task.label(),
        json!({ "artifact": id.simple().to_string(), "kind": slot.kind(), "attemptId": slot.attempt(),
                "size": v["size"], "sha256": v["sha256"],
                "replaced": gone.iter().map(|g| g.simple().to_string()).collect::<Vec<_>>() }),
    )
    .await
    .map_err(|e| art(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("{e:?}")))?;
    changes::record(
        db,
        c,
        &ctx,
        Some(who.account),
        &[NewChange {
            team: team.to_string(),
            kind: "artifact.stored".into(),
            task: Some(seq),
            post: None,
            task_type: None,
            state: None,
            detail: json!({ "artifact": id.simple().to_string(), "kind": slot.kind(), "attemptId": slot.attempt() }),
        }],
    )
    .await
    .map_err(|e| dbf(db, e))?;
    tx.commit().await.map_err(|e| dbf(db, e))?;
    Ok((json!({ "artifact": v, "stored": true }), gone))
}

/// The answer for one row (metadata only, never content).
async fn describe(db: &Db, c: &mut PgConnection, id: Uuid) -> Result<Value, Fail> {
    let r = sqlx::query(&db.s(&format!("{LIST_SQL} WHERE a.id = $1")))
        .bind(id)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| dbf(db, e))?;
    row_json(&r).map_err(|e| dbf(db, e))
}

const LIST_SQL: &str =
    "SELECT a.id, a.kind, a.attempt_id, a.lease_epoch, a.sha256, a.size, a.created_at,
   a.stored_at, a.uploader_account_uid, ac.nickname, a.uploader_runner_uid
 FROM @@.artifacts a LEFT JOIN @@.accounts ac ON ac.uid = a.uploader_account_uid";

fn row_json(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let id: Uuid = r.try_get(0)?;
    let created: DateTime<Utc> = r.try_get(6)?;
    let stored: Option<DateTime<Utc>> = r.try_get(7)?;
    Ok(json!({
        "id": id.simple().to_string(),
        "kind": r.try_get::<String, _>(1)?,
        "attemptId": r.try_get::<Option<i64>, _>(2)?,
        "leaseEpoch": r.try_get::<Option<i64>, _>(3)?,
        "sha256": r.try_get::<String, _>(4)?,
        "size": r.try_get::<i64, _>(5)?,
        "createdAt": crate::clock::rfc3339_auto(&created),
        "storedAt": stored.map(|s| crate::clock::rfc3339_auto(&s)),
        "uploader": {
            "account": r.try_get::<Uuid, _>(8)?.to_string(),
            "nickname": r.try_get::<Option<String>, _>(9)?,
            "runner": r.try_get::<Uuid, _>(10)?.to_string(),
        },
    }))
}

/// A failed upload: its partial or finished file and its row go (best effort; the cleanup
/// takes what is left).
async fn forget(db: &Db, store: &Store, id: Uuid) {
    // The row first, and the file only when this removed a `writing` row: when the second
    // transaction did commit (its reply lost), the row is `stored` and its file stays.
    let r: Result<Option<Uuid>, _> = sqlx::query_scalar(
        &db.s("DELETE FROM @@.artifacts WHERE id = $1 AND state = 'writing' RETURNING id"),
    )
    .bind(id)
    .fetch_optional(&db.pool)
    .await;
    match r {
        Ok(Some(_)) => {
            folder::remove(&store.cfg.dir, id).await;
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(artifact = %id, error = %e, "artifacts: a failed upload's row stays for the cleanup");
        }
    }
}

/// A replaced or expired artifact (`deleting`): its file first, then its row.
async fn remove_one(db: &Db, store: &Store, id: Uuid) -> bool {
    if !folder::remove(&store.cfg.dir, id).await {
        return false;
    }
    sqlx::query(&db.s("DELETE FROM @@.artifacts WHERE id = $1 AND state = 'deleting'"))
        .bind(id)
        .execute(&db.pool)
        .await
        .map(|r| r.rows_affected() == 1)
        .unwrap_or(false)
}

// ── Read ─────────────────────────────────────────────────────────────────

/// Metadata of a task's stored artifacts: every member who can read the task (every member
/// in this stage) sees ids, kinds, sizes, SHA-256 and times, never contents.
async fn list(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq)): Path<(String, String)>,
) -> Result<Json<Value>, Fail> {
    st.db.artifacts.as_ref().ok_or_else(off)?;
    board::admit_read(&st, &caller)?;
    let seq = parse_seq(&seq)?;
    let db = &st.db;
    let mut conn = db.pool.acquire().await.map_err(|e| dbf(db, e))?;
    let (mut tx, ctx) = begin(db, &mut conn, &caller.request_id).await?;
    let c: &mut PgConnection = &mut tx;
    let task = load_task(db, c, &ctx, &team, seq, false).await?;
    let rows = sqlx::query(&db.s(&format!(
        "{LIST_SQL} WHERE a.task_uid = $1 AND a.state = 'stored' ORDER BY a.created_at, a.id"
    )))
    .bind(&task.t.uid)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    let list = rows
        .iter()
        .map(row_json)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| dbf(db, e))?;
    let mut v = json!({
        "team": team,
        "task": seq,
        "workspace": task.workspace.as_deref().unwrap_or("local"),
        "artifacts": list,
    });
    // Piece O: the uploader of a checkpoint or result is the task's worker.
    crate::worker_view::mask(db, c, caller.account.uid, &mut v).await?;
    tx.commit().await.map_err(|e| dbf(db, e))?;
    Ok(Json(v))
}

/// The read rights of one artifact:
/// - a runner of the task's issuer account: every kind;
/// - `base` and `checkpoint`: the runner of the task's current open attempt, fenced by
///   `leaseEpoch` (lost with the attempt: release, hold limit, lease ran out);
/// - `result`: also the task's named decider (the issuer, or `lead:<account>`; not "any
///   lead"), with a runner or a browser session.
async fn may_read(
    db: &Db,
    c: &mut PgConnection,
    task: &Task,
    who: &Who,
    kind: &str,
    epoch: Option<i64>,
) -> Result<(), Fail> {
    let n = task.t.seq;
    if who.runner.is_some() && task.issuer_is(who.account) {
        return Ok(());
    }
    if kind == "result" && task.t.decider_account() == Some(who.account) {
        return Ok(());
    }
    if kind == "result" {
        return Err(forbidden(format!(
            "#{n}: a result is read by the issuer's runners and the task's decider only"
        )));
    }
    let Some(runner) = who.runner else {
        return Err(forbidden(format!(
            "#{n}: a {kind} is read only by the runner working on the task or the issuer's runners"
        )));
    };
    if epoch.is_none() {
        return Err(forbidden(format!(
            "#{n}: a {kind} is read only by the runner working on the task (send its leaseEpoch) or the issuer's runners"
        )));
    }
    let w = Writer {
        account: who.account,
        runner: Some(runner),
    };
    match meta::check_epoch(db, c, &task.t, epoch, w).await? {
        Some(_) => Ok(()),
        None => Err(Fail::from(StoreError::LeaseLost(format!(
            "#{n}: no open attempt holds this task"
        )))),
    }
}

async fn download(
    State(st): State<AppState>,
    caller: Caller,
    Path((team, seq, name)): Path<(String, String, String)>,
    q: Result<Query<EpochQuery>, QueryRejection>,
) -> Result<Response, Fail> {
    let store = st.db.artifacts.as_ref().ok_or_else(off)?;
    let who = board::admit_read(&st, &caller)?;
    let seq = parse_seq(&seq)?;
    let q = parse_query(q)?;
    let not_found = || art(StatusCode::NOT_FOUND, "not_found", "no such artifact");
    let id = parse_id(&name).ok_or_else(not_found)?;
    let db = &st.db;
    let mut conn = db.pool.acquire().await.map_err(|e| dbf(db, e))?;
    let (mut tx, ctx) = begin(db, &mut conn, &caller.request_id).await?;
    let c: &mut PgConnection = &mut tx;
    let task = load_task(db, c, &ctx, &team, seq, false).await?;
    // The row must belong to the task in the path (no reading another task's artifact
    // through a task one may read).
    let row: Option<(String, String, i64)> = sqlx::query_as(&db.s(
        "SELECT kind, sha256, size FROM @@.artifacts WHERE id = $1 AND task_uid = $2 AND state = 'stored'",
    ))
    .bind(id)
    .bind(&task.t.uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| dbf(db, e))?;
    let (kind, sha, size) = row.ok_or_else(not_found)?;
    need_bundle(&task)?;
    may_read(db, c, &task, &who, &kind, q.lease_epoch).await?;
    if !folder::ready(&store.cfg.dir).await {
        return Err(unavailable());
    }
    let file = folder::open(&store.cfg.dir, id).await?;
    accounts::audit(
        db,
        c,
        &ctx,
        accounts::Actor {
            account: Some(who.account),
            runner: who.runner,
        },
        "artifact.read",
        &task.label(),
        json!({ "artifact": id.simple().to_string(), "kind": kind }),
    )
    .await
    .map_err(|e| {
        art(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("{e:?}"),
        )
    })?;
    tx.commit().await.map_err(|e| dbf(db, e))?;
    // A reader that takes no chunk for `idle_timeout` is cut: the file is read by a task
    // that hands chunks over one at a time and gives up when a hand-over waits that long (the
    // body then ends short of its Content-Length and the connection is closed).
    let idle = store.cfg.idle_timeout;
    let (tx_chunks, rx_chunks) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut f = file;
        loop {
            let mut buf = vec![0u8; CHUNK];
            let item = match f.read(&mut buf).await {
                Ok(0) => return,
                Ok(n) => {
                    buf.truncate(n);
                    Ok(Bytes::from(buf))
                }
                Err(e) => Err(e),
            };
            let last = item.is_err();
            if tx_chunks.send_timeout(item, idle).await.is_err() || last {
                return;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx_chunks, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut res = Body::from_stream(stream).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"{}-{}.bundle\"",
            kind,
            id.simple()
        ))
        .expect("ascii"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size as u64));
    h.insert(SHA_HEADER, HeaderValue::from_str(&sha).expect("hex"));
    Ok(res)
}

// ── Task creation ────────────────────────────────────────────────────────

/// Whether `workspace = bundle` may be used: only with the artifact store on.
pub fn bundle_allowed(db: &Db, workspace: Option<&str>) -> Result<(), String> {
    if workspace == Some("bundle") && db.artifacts.is_none() {
        return Err("workspace bundle needs the server's artifact store, and this server has none ([artifacts] dir is not set)".into());
    }
    Ok(())
}

// ── Retention and reconciliation ─────────────────────────────────────────

/// What one cleanup did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cleanup {
    /// This process held the cleanup lock.
    pub ran: bool,
    /// Rows (and their files) removed: past `keep_days`, replaced, abandoned uploads, tasks
    /// that are gone.
    pub removed: usize,
    /// Files in `dir` with no row, removed.
    pub orphan_files: usize,
    /// Stored rows whose file was missing, removed.
    pub missing_files: usize,
    /// Entries in `dir` left alone: symbolic links and names the server never makes.
    pub skipped: usize,
    /// Stored rows whose file was found missing for the first time (marked, kept).
    pub marked_missing: usize,
    /// Stored rows whose file could not be checked (an error other than "not found"): kept.
    pub unchecked: usize,
    /// The folder or its marker was missing: nothing was done.
    pub unavailable: bool,
    /// Step S-R1: check outputs cleared (finished tasks past `keep_days`, tasks that are gone).
    pub check_outputs_cleared: u64,
    /// Step S-R1: clearing check outputs failed this run (logged; the rest of the cleanup ran).
    pub check_outputs_failed: bool,
}

/// The sweeper's hook: one cleanup when `cleanup_every` has passed since the last one.
pub async fn cleanup_if_due(db: &Db) -> Option<Result<Cleanup, String>> {
    let store = db.artifacts.as_ref()?;
    {
        let mut last = store.last_cleanup.lock().ok()?;
        if last.is_some_and(|t| t.elapsed() < store.cfg.cleanup_every) {
            return None;
        }
        *last = Some(Instant::now());
    }
    Some(cleanup(db).await)
}

/// One cleanup under its own advisory lock (one replica at a time): rows past retention,
/// `deleting` rows, abandoned uploads, then files without rows and rows without files.
pub async fn cleanup(db: &Db) -> Result<Cleanup, String> {
    let Some(store) = db.artifacts.as_ref() else {
        return Ok(Cleanup::default());
    };
    // An unmounted or uninitialised folder: nothing is removed (rows and files alike).
    if !folder::ready(&store.cfg.dir).await {
        tracing::error!(dir = %store.cfg.dir.display(), "artifacts: the store's folder or its marker is missing; the cleanup does nothing until it is back");
        return Ok(Cleanup {
            unavailable: true,
            ..Default::default()
        });
    }
    let key = format!("barycenter-artifacts:{}", db.schema);
    let Some(lock) = crate::sweeper::SweepLock::take_key(db, key).await? else {
        return Ok(Cleanup::default());
    };
    let out = cleanup_locked(db, store).await;
    lock.release().await;
    out
}

async fn cleanup_locked(db: &Db, store: &Store) -> Result<Cleanup, String> {
    let mut out = Cleanup {
        ran: true,
        ..Default::default()
    };
    let abandon_after = (store.cfg.request_timeout * 2).as_secs_f64();
    // Mark: finished tasks past retention, deleted tasks, abandoned uploads.
    let ids: Vec<Uuid> = sqlx::query_scalar(&db.s(
        "WITH due AS (
           SELECT a.id FROM @@.artifacts a
             LEFT JOIN @@.task_meta m ON m.task_uid = a.task_uid
             LEFT JOIN @@.tasks t ON t.id = a.task_uid
           WHERE a.state = 'deleting'
              OR (a.state = 'stored' AND m.finalized_at IS NOT NULL
                  AND t.state IN ('done','failed','cancelled')
                  AND m.finalized_at < clock_timestamp() - make_interval(days => $1))
              OR (a.state IN ('stored','writing') AND (t.id IS NULL OR t.deleted_at IS NOT NULL))
              OR (a.state = 'writing' AND a.created_at < clock_timestamp() - make_interval(secs => $2))
           ORDER BY a.created_at LIMIT $3)
         UPDATE @@.artifacts a SET state = 'deleting' FROM due WHERE a.id = due.id RETURNING a.id",
    ))
    .bind(store.cfg.keep_days as i32)
    .bind(abandon_after)
    .bind(CLEANUP_BATCH)
    .fetch_all(&db.pool)
    .await
    .map_err(|e| db.err(e))?;
    if ids.len() as i64 >= CLEANUP_BATCH {
        tracing::warn!(
            "artifacts: cleanup cap reached for expired rows; the rest wait for the next run"
        );
    }
    for id in ids {
        if remove_one(db, store, id).await {
            out.removed += 1;
        }
    }
    // Rows whose file is missing (a stored row only; uploads in progress have no file yet).
    // Two phases: a row found missing is marked; it is removed only when it is still missing
    // at a run at least `cleanup_every` later. Only "not found" counts as missing; any other
    // error (permissions, too many open files, I/O) leaves the row alone.
    let stored: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(&db.s(
        "SELECT id, missing_since FROM @@.artifacts WHERE state = 'stored' ORDER BY created_at",
    ))
    .fetch_all(&db.pool)
    .await
    .map_err(|e| db.err(e))?;
    let mut deleted_rows = 0i64;
    for (id, since) in stored {
        match folder::presence(&store.cfg.dir, id).await {
            folder::Presence::Present => {
                if since.is_some() {
                    sqlx::query(
                        &db.s("UPDATE @@.artifacts SET missing_since = NULL WHERE id = $1"),
                    )
                    .bind(id)
                    .execute(&db.pool)
                    .await
                    .map_err(|e| db.err(e))?;
                }
            }
            folder::Presence::Unknown => out.unchecked += 1,
            folder::Presence::Missing if since.is_none() => {
                tracing::warn!(artifact = %id, "artifacts: a stored artifact's file is missing; marked, removed at a later run if still missing");
                sqlx::query(&db.s(
                    "UPDATE @@.artifacts SET missing_since = clock_timestamp() WHERE id = $1 AND state = 'stored'",
                ))
                .bind(id)
                .execute(&db.pool)
                .await
                .map_err(|e| db.err(e))?;
                out.marked_missing += 1;
            }
            folder::Presence::Missing => {
                if deleted_rows >= CLEANUP_BATCH {
                    tracing::warn!("artifacts: cleanup cap reached for rows without a file; the rest wait for the next run");
                    break;
                }
                let r = sqlx::query(
                    &db.s("DELETE FROM @@.artifacts WHERE id = $1 AND state = 'stored'
                       AND missing_since < clock_timestamp() - make_interval(secs => $2)"),
                )
                .bind(id)
                .bind(store.cfg.cleanup_every.as_secs_f64())
                .execute(&db.pool)
                .await
                .map_err(|e| db.err(e))?;
                if r.rows_affected() > 0 {
                    tracing::warn!(artifact = %id, "artifacts: a stored artifact's file stayed missing; its row is removed");
                }
                deleted_rows += r.rows_affected() as i64;
                out.missing_files += r.rows_affected() as usize;
            }
        }
    }
    // Files without rows (older than ORPHAN_GRACE), at most CLEANUP_BATCH per run.
    let (found, skipped) = folder::walk(&store.cfg.dir).await;
    out.skipped = skipped;
    for (id, path, age) in found {
        if out.orphan_files as i64 >= CLEANUP_BATCH {
            tracing::warn!("artifacts: cleanup cap reached for files without a row; the rest wait for the next run");
            break;
        }
        let known: bool =
            sqlx::query_scalar(&db.s("SELECT EXISTS (SELECT 1 FROM @@.artifacts WHERE id = $1)"))
                .bind(id)
                .fetch_one(&db.pool)
                .await
                .map_err(|e| db.err(e))?;
        if !known && age >= ORPHAN_GRACE && tokio::fs::remove_file(&path).await.is_ok() {
            out.orphan_files += 1;
        }
    }
    // Old daily upload counts.
    sqlx::query(&db.s(
        "DELETE FROM @@.artifact_uploads_daily WHERE day < (clock_timestamp() AT TIME ZONE 'UTC')::date - $1",
    ))
    .bind(DAILY_KEEP_DAYS)
    .execute(&db.pool)
    .await
    .map_err(|e| db.err(e))?;
    // Step S-R1: check outputs follow the artifacts' retention (rows stay, the text goes). Last,
    // and never fatal: a failure here must not stop artifact retention (logged; the next run
    // tries again).
    match crate::checks::clear_old_output(db, store.cfg.keep_days).await {
        Ok(n) => out.check_outputs_cleared = n,
        Err(e) => {
            out.check_outputs_failed = true;
            tracing::warn!(error = %e, "artifacts: clearing old check outputs failed");
        }
    }
    Ok(out)
}

// ── The folder backend ───────────────────────────────────────────────────

/// Every file operation of the store. Another backend (S3-compatible, not built in M4c)
/// would provide the same five: write a new object from a stream with its size and hash
/// checked, open one, remove one, tell whether one exists, list ids.
pub mod folder {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncWriteExt;

    /// `dir/ab/cd` for an id `abcd…` (its simple hex form).
    pub fn folder_of(root: &FsPath, id: Uuid) -> PathBuf {
        let h = id.simple().to_string();
        root.join(&h[0..2]).join(&h[2..4])
    }

    pub fn path_of(root: &FsPath, id: Uuid) -> PathBuf {
        folder_of(root, id).join(id.simple().to_string())
    }

    fn part_of(root: &FsPath, id: Uuid) -> PathBuf {
        folder_of(root, id).join(format!("{}.part", id.simple()))
    }

    /// A real folder (not a link): Ok(true); missing: Ok(false); anything else: Err.
    async fn real_dir(p: &FsPath) -> Result<bool, Fail> {
        match tokio::fs::symlink_metadata(p).await {
            Ok(m) if m.file_type().is_dir() => Ok(true),
            Ok(_) => Err(art(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                format!("artifact store: {} is not a plain folder", p.display()),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_fail("folder", e)),
        }
    }

    /// True when this call made the folder.
    async fn make_dir(p: &FsPath) -> Result<bool, Fail> {
        if real_dir(p).await? {
            return Ok(false);
        }
        let mut b = tokio::fs::DirBuilder::new();
        b.mode(0o700);
        match b.create(p).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                real_dir(p).await.map(|_| false)
            }
            Err(e) => Err(io_fail("make folder", e)),
        }
    }

    /// The root is a folder holding the marker (`init` made it). Never creates anything.
    pub async fn ready(root: &FsPath) -> bool {
        let dir = matches!(tokio::fs::metadata(root).await, Ok(m) if m.is_dir());
        dir && matches!(tokio::fs::symlink_metadata(root.join(MARKER)).await, Ok(m) if m.file_type().is_file())
    }

    /// [`ready`] without the runtime (startup).
    pub fn ready_sync(root: &FsPath) -> bool {
        matches!(std::fs::metadata(root), Ok(m) if m.is_dir())
            && matches!(std::fs::symlink_metadata(root.join(MARKER)), Ok(m) if m.file_type().is_file())
    }

    async fn sync_dir(p: &FsPath) {
        if let Ok(d) = tokio::fs::File::open(p).await {
            let _ = d.sync_all().await;
        }
    }

    /// The id's two fan-out folders under an initialised root (never the root itself), each
    /// checked to be a plain folder; a new folder's parent is fsynced.
    async fn prepare(root: &FsPath, id: Uuid) -> Result<PathBuf, Fail> {
        if !ready(root).await {
            return Err(unavailable());
        }
        let h = id.simple().to_string();
        let one = root.join(&h[0..2]);
        if make_dir(&one).await? {
            sync_dir(root).await;
        }
        let two = one.join(&h[2..4]);
        if make_dir(&two).await? {
            sync_dir(&one).await;
        }
        Ok(two)
    }

    /// Stream `body` into a new file for `id`: refused as soon as it passes `size` bytes
    /// (the rest is never read), when it ends short, or when its SHA-256 is not `sha`. On
    /// any refusal no file is left.
    pub async fn write_new(
        root: &FsPath,
        id: Uuid,
        mut body: Body,
        size: u64,
        sha: &str,
        idle: Duration,
    ) -> Result<(), Fail> {
        let folder = prepare(root, id).await?;
        let part = part_of(root, id);
        let r = async {
            let mut opts = tokio::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut f = opts.open(&part).await.map_err(|e| io_fail("create", e))?;
            let mut h = Sha256::new();
            let mut n: u64 = 0;
            loop {
                let Ok(next) = tokio::time::timeout(idle, body.frame()).await else {
                    return Err(art(
                        StatusCode::REQUEST_TIMEOUT,
                        "upload_stalled",
                        format!("no data for {} s: the upload was cut", idle.as_secs()),
                    ));
                };
                let Some(frame) = next else { break };
                let frame = frame.map_err(|e| {
                    art(
                        StatusCode::BAD_REQUEST,
                        "body_error",
                        format!("the upload's body broke off: {e}"),
                    )
                })?;
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                n += data.len() as u64;
                if n > size {
                    return Err(art(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "size_mismatch",
                        format!("the body is longer than the declared {size} bytes"),
                    ));
                }
                h.update(&data);
                f.write_all(&data).await.map_err(|e| io_fail("write", e))?;
            }
            if n != size {
                return Err(art(
                    StatusCode::BAD_REQUEST,
                    "size_mismatch",
                    format!("the body ended after {n} of the declared {size} bytes"),
                ));
            }
            if hex(&h.finalize()) != sha {
                return Err(art(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "sha256_mismatch",
                    "the body's SHA-256 is not the declared one",
                ));
            }
            f.sync_all().await.map_err(|e| io_fail("sync", e))?;
            drop(f);
            tokio::fs::rename(&part, path_of(root, id))
                .await
                .map_err(|e| io_fail("rename", e))?;
            sync_dir(&folder).await;
            Ok(())
        }
        .await;
        if r.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        r
    }

    /// The stored file of `id`, opened for reading; refused when any part of its path is a
    /// symbolic link or not what the store makes.
    pub async fn open(root: &FsPath, id: Uuid) -> Result<tokio::fs::File, Fail> {
        let gone = || {
            art(
                StatusCode::GONE,
                "artifact_missing",
                "the artifact's file is missing on the server",
            )
        };
        let h = id.simple().to_string();
        let one = root.join(&h[0..2]);
        let two = one.join(&h[2..4]);
        for d in [&one, &two] {
            match tokio::fs::symlink_metadata(d).await {
                Ok(m) if m.file_type().is_dir() => {}
                _ => return Err(gone()),
            }
        }
        let p = two.join(&h);
        match tokio::fs::symlink_metadata(&p).await {
            Ok(m) if m.file_type().is_file() => {}
            _ => return Err(gone()),
        }
        tokio::fs::File::open(&p).await.map_err(|_| gone())
    }

    /// What the cleanup knows about a stored file.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Presence {
        Present,
        /// "Not found", or something the store never makes in its place (a link, a folder).
        Missing,
        /// Any other error: not decided this run.
        Unknown,
    }

    /// Whether `id`'s stored file is there (a plain file in plain folders), without opening it.
    pub async fn presence(root: &FsPath, id: Uuid) -> Presence {
        let h = id.simple().to_string();
        let one = root.join(&h[0..2]);
        let two = one.join(&h[2..4]);
        for (p, want_dir) in [(&one, true), (&two, true), (&two.join(&h), false)] {
            match tokio::fs::symlink_metadata(p).await {
                Ok(m) if want_dir && m.file_type().is_dir() => {}
                Ok(m) if !want_dir && m.file_type().is_file() => {}
                Ok(_) => return Presence::Missing,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Presence::Missing,
                Err(_) => return Presence::Unknown,
            }
        }
        Presence::Present
    }

    /// Remove `id`'s file and partial file (a link in their place is removed as a link,
    /// never followed). True when nothing of it is left.
    pub async fn remove(root: &FsPath, id: Uuid) -> bool {
        let mut ok = true;
        for p in [path_of(root, id), part_of(root, id)] {
            if let Err(e) = tokio::fs::remove_file(&p).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(path = %p.display(), error = %e, "artifacts: cannot remove a file");
                    ok = false;
                }
            }
        }
        ok
    }

    /// The store's files under `root` (id, path, age), and how many entries were left alone:
    /// symbolic links (never entered or followed) and names the store never makes. Only the
    /// two fan-out levels are looked at.
    pub async fn walk(root: &FsPath) -> (Vec<(Uuid, PathBuf, Duration)>, usize) {
        let mut found = Vec::new();
        let mut skipped = 0;
        let fan = |s: &str| {
            s.len() == 2
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let Ok(mut l1) = tokio::fs::read_dir(root).await else {
            return (found, 0);
        };
        while let Ok(Some(e1)) = l1.next_entry().await {
            let n1 = e1.file_name().to_string_lossy().to_string();
            let is_dir = e1.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir || !fan(&n1) {
                skipped += 1;
                continue;
            }
            let Ok(mut l2) = tokio::fs::read_dir(e1.path()).await else {
                continue;
            };
            while let Ok(Some(e2)) = l2.next_entry().await {
                let n2 = e2.file_name().to_string_lossy().to_string();
                let is_dir = e2.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
                if !is_dir || !fan(&n2) {
                    skipped += 1;
                    continue;
                }
                let Ok(mut l3) = tokio::fs::read_dir(e2.path()).await else {
                    continue;
                };
                while let Ok(Some(e3)) = l3.next_entry().await {
                    let name = e3.file_name().to_string_lossy().to_string();
                    let stem = name.strip_suffix(".part").unwrap_or(&name);
                    let is_file = e3.file_type().await.map(|t| t.is_file()).unwrap_or(false);
                    let id = (stem.len() == 32)
                        .then(|| parse_id(stem))
                        .flatten()
                        .filter(|id| {
                            let h = id.simple().to_string();
                            h == stem && h[0..2] == n1 && h[2..4] == n2
                        });
                    match (is_file, id) {
                        (true, Some(id)) => {
                            let age = e3
                                .metadata()
                                .await
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.elapsed().ok())
                                .unwrap_or_default();
                            found.push((id, e3.path(), age));
                        }
                        _ => skipped += 1,
                    }
                }
            }
        }
        (found, skipped)
    }

    /// The permission bits of a path (tests).
    pub async fn mode_of(p: &FsPath) -> Option<u32> {
        tokio::fs::symlink_metadata(p)
            .await
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }
}
