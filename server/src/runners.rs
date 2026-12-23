//! Runner presence (stage M2a): `PUT /v1/runner/presence` (a runner says what it serves and how
//! its pool stands) and `GET /v1/runners` (every signed-in member sees the runners).
//! Decisions: stage M2a design notes (not in this repository).
//!
//! - Only a runner token reports, and only for its own runner (the path names no runner). A
//!   browser session gets 403.
//! - The body is checked like the rest of the API: unknown fields refused, bounded lists and
//!   strings, product names by [`meta::check_product`], task types by the board's list,
//!   repositories by [`meta::check_repository`] (board text rules, no credentials).
//! - Rate limited per runner by its own bucket ([`PRESENCE_PER_MINUTE`], [`PRESENCE_BURST`]),
//!   separate from the board bucket, so heartbeats never eat a runner's board requests.
//! - One transaction: the database clock, the old row (locked), the upsert, and an audit row
//!   `runner.presence` **only** when what the runner serves (products, types, repositories)
//!   changed or the runner reported for the first time. Heartbeats write no audit row.
//! - Stage M4a: `accepts` (`{scope: own|any, classes: [read|code]}`) and `isolation`
//!   (`none|container`) say whether the runner takes other accounts' tasks; a client that
//!   sends neither is own-only with no isolation. `secrets` is never accepted (422). A change
//!   of either writes the `runner.presence` audit row too. Stage M4j (S-W1): `accepts.writeOnly`
//!   (needs `classes` with `code`) lets another account's `bundle` `code` task go to a runner
//!   without a container; a change of it writes the audit row too. The server enforces them at every
//!   claim (`board_meta::foreign_refusal`), and caps the runner's open attempts at `poolMax`.
//! - `online` is computed when read: the latest report is younger than
//!   [`PRESENCE_STALE_SECS`] by the database clock. Nothing about tokens is read or shown.

use axum::body::Bytes;
use axum::extract::State;
use axum::routing::{get, put};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::accounts;
use crate::auth::Caller;
use crate::board::{admit_read, db_err, BoardError};
use crate::board_meta as meta;
use crate::clock::{rfc3339_us, Ctx};
use crate::http::AppState;

/// A runner whose latest report is older than this (database clock) is shown offline. Three
/// times the client's default report interval (30 s), so one lost report does not flip it.
pub const PRESENCE_STALE_SECS: i64 = 90;
/// Presence reports per minute per runner, refilled continuously …
pub const PRESENCE_PER_MINUTE: u32 = 20;
/// … and at most this many at once.
pub const PRESENCE_BURST: u32 = 6;
/// Most products, task types, repositories and usage limits in one report.
pub const MAX_PRODUCTS: usize = 8;
pub const MAX_TYPES: usize = 10;
pub const MAX_REPOSITORIES: usize = 64;
/// Pool sizes and worker counts.
pub const POOL_MAX: i32 = 64;
pub const WORKERS_MAX: i32 = 1024;
/// Memory numbers in bytes (1 PiB).
pub const MEMORY_MAX: i64 = 1 << 50;
/// Longest usage limit a runner may report (7 days).
pub const LIMIT_MAX_SECS: i64 = 7 * 24 * 3600;
/// Most runners `GET /v1/runners` lists.
pub const LIST_MAX: i64 = 500;

pub fn routes() -> axum::Router<AppState> {
    Router::new()
        .route("/v1/runner/presence", put(put_presence))
        .route("/v1/runners", get(list_runners))
        .route_layer(axum::middleware::from_fn(crate::api::session_no_store))
}

/// A usage limit the runner's product reported: the product is not offered for `forSecs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limited {
    pub product: String,
    pub for_secs: i64,
}

/// Stage M4a: whose tasks the runner accepts besides its own account's.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Accepts {
    /// `own` (the default: only its own account's tasks) or `any`.
    #[serde(default)]
    pub scope: Option<String>,
    /// The capability classes it takes for other accounts (`read`, `code`; never `secrets`).
    #[serde(default)]
    pub classes: Vec<String>,
    /// Stage M4b: the most tokens a day (UTC) this runner gives other accounts' tasks
    /// (absent: no limit declared). Its own account's work is never limited by it.
    #[serde(default)]
    pub daily_max_tokens: Option<i64>,
    /// Stage M4b: the same for the server-computed cost, in dollars.
    #[serde(default)]
    pub daily_max_cost_usd: Option<f64>,
    /// Stage M4j (S-W1): the runner takes other accounts' `code` tasks in write-only mode
    /// (a `bundle` workspace, a closed tool list, the result returned as an artifact) without
    /// a container. Needs `classes` to contain `code`.
    #[serde(default)]
    pub write_only: bool,
    /// Stage M4j (S-W2): the runner takes other accounts' tasks only from issuers of its own
    /// company (the server decides who that is, `company.rs`). Needs `scope` `any`.
    #[serde(default)]
    pub company_only: bool,
}

/// Stage M4j (S-W2): the sign-in kind a runner reports for its product (informational: shown
/// in `GET /v1/runners`, never trusted for any decision).
pub const PLAN_KINDS: [&str; 4] = ["api_key", "cloud", "company", "consumer"];

/// The body of `PUT /v1/runner/presence`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PresenceBody {
    pub products: Vec<String>,
    pub types: Vec<String>,
    #[serde(default)]
    pub repositories: Vec<String>,
    pub pool_min: i32,
    pub pool_max: i32,
    #[serde(default)]
    pub workers_idle: i32,
    #[serde(default)]
    pub workers_busy: i32,
    pub memory_total: Option<i64>,
    pub memory_free: Option<i64>,
    #[serde(default)]
    pub limited: Vec<Limited>,
    pub client_version: String,
    /// Stage M4a: absent from older clients (own-only).
    #[serde(default)]
    pub accepts: Option<Accepts>,
    /// Stage M4a: `none` (default) or `container`.
    #[serde(default)]
    pub isolation: Option<String>,
    /// Stage M4j (S-W2): one of [`PLAN_KINDS`]; absent from older clients.
    #[serde(default)]
    pub plan_kind: Option<String>,
}

/// A checked report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    pub products: Vec<String>,
    pub types: Vec<String>,
    pub repositories: Vec<String>,
    pub pool_min: i32,
    pub pool_max: i32,
    pub workers_idle: i32,
    pub workers_busy: i32,
    pub memory_total: Option<i64>,
    pub memory_free: Option<i64>,
    pub limited: Vec<(String, i64)>,
    pub client_version: String,
    /// Stage M4a: `own` or `any`.
    pub accepts_scope: String,
    /// Stage M4a: sorted, unique, a subset of [`meta::FOREIGN_CLASSES`].
    pub accepts_classes: Vec<String>,
    /// Stage M4a: `none` or `container`.
    pub isolation: String,
    /// Stage M4j (S-W1): `accepts.writeOnly` (false when absent).
    pub accepts_write_only: bool,
    /// Stage M4j (S-W2): `accepts.companyOnly` (false when absent).
    pub accepts_company_only: bool,
    /// Stage M4j (S-W2): `planKind` (None when absent).
    pub plan_kind: Option<String>,
    /// Stage M4b: the declared daily cap for other accounts' work (None: none declared).
    pub foreign_daily_max_tokens: Option<i64>,
    pub foreign_daily_max_cost_micros: Option<i64>,
}

fn bad(m: impl Into<String>) -> String {
    m.into()
}

/// Sorted, without duplicates.
fn unique(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v.dedup();
    v
}

impl PresenceBody {
    /// The checks of the module notes; the message names the field.
    pub fn check(self) -> Result<Presence, String> {
        if self.products.len() > MAX_PRODUCTS {
            return Err(bad(format!("products: at most {MAX_PRODUCTS}")));
        }
        let products = unique(
            self.products
                .iter()
                .map(|p| meta::check_product(p).map_err(|e| format!("products: {e}")))
                .collect::<Result<_, _>>()?,
        );
        if self.types.len() > MAX_TYPES {
            return Err(bad(format!("types: at most {MAX_TYPES}")));
        }
        let types = unique(
            self.types
                .iter()
                .map(|t| meta::parse_type(t).map_err(|e| format!("types: {e}")))
                .collect::<Result<_, _>>()?,
        );
        if self.repositories.len() > MAX_REPOSITORIES {
            return Err(bad(format!("repositories: at most {MAX_REPOSITORIES}")));
        }
        let repositories = unique(
            self.repositories
                .iter()
                .map(|r| meta::check_repository("repositories", r))
                .collect::<Result<_, _>>()?,
        );
        for (f, v, max) in [
            ("poolMin", self.pool_min, POOL_MAX),
            ("poolMax", self.pool_max, POOL_MAX),
            ("workersIdle", self.workers_idle, WORKERS_MAX),
            ("workersBusy", self.workers_busy, WORKERS_MAX),
        ] {
            if !(0..=max).contains(&v) {
                return Err(format!("{f}: 0 to {max}"));
            }
        }
        if self.pool_min > self.pool_max {
            return Err(bad("poolMin is larger than poolMax"));
        }
        for (f, v) in [
            ("memoryTotal", self.memory_total),
            ("memoryFree", self.memory_free),
        ] {
            if v.is_some_and(|v| !(0..=MEMORY_MAX).contains(&v)) {
                return Err(format!("{f}: 0 to {MEMORY_MAX} bytes"));
            }
        }
        if let (Some(t), Some(f)) = (self.memory_total, self.memory_free) {
            if f > t {
                return Err(bad("memoryFree is larger than memoryTotal"));
            }
        }
        if self.limited.len() > MAX_PRODUCTS {
            return Err(bad(format!("limited: at most {MAX_PRODUCTS}")));
        }
        let mut limited: Vec<(String, i64)> = Vec::new();
        for l in &self.limited {
            let p = meta::check_product(&l.product).map_err(|e| format!("limited: {e}"))?;
            if !(1..=LIMIT_MAX_SECS).contains(&l.for_secs) {
                return Err(format!("limited.forSecs: 1 to {LIMIT_MAX_SECS}"));
            }
            if limited.iter().any(|(q, _)| *q == p) {
                return Err(format!("limited: {p} twice"));
            }
            limited.push((p, l.for_secs));
        }
        limited.sort();
        let v = self.client_version.trim();
        if v.is_empty()
            || v.len() > 32
            || !v
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_'))
        {
            return Err(bad(
                "clientVersion: 1-32 of letters, digits, '.', '+', '-' and '_'",
            ));
        }
        let accepts = self.accepts.unwrap_or_default();
        let accepts_scope = match accepts.scope.as_deref().map(str::trim) {
            None | Some("own") => "own".to_string(),
            Some("any") => "any".to_string(),
            Some(s) if s.starts_with("group:") => {
                return Err(bad(
                    "accepts.scope group:<name> is not available yet (groups come in a later stage): use own or any",
                ))
            }
            Some(_) => return Err(bad("accepts.scope: own or any")),
        };
        if accepts.classes.len() > meta::CAPABILITIES.len() {
            return Err(bad("accepts.classes: at most 3"));
        }
        let mut accepts_classes = Vec::new();
        for c in &accepts.classes {
            let c = c.trim();
            if c == "secrets" {
                return Err(bad(
                    "accepts.classes: secrets is never accepted for another account's tasks",
                ));
            }
            if !meta::FOREIGN_CLASSES.contains(&c) {
                return Err(format!(
                    "accepts.classes: {} ({})",
                    c.chars().take(20).collect::<String>().escape_debug(),
                    meta::FOREIGN_CLASSES.join("|")
                ));
            }
            accepts_classes.push(c.to_string());
        }
        let accepts_classes = unique(accepts_classes);
        if accepts.write_only && !accepts_classes.iter().any(|c| c == "code") {
            return Err(bad(
                "accepts.writeOnly needs accepts.classes to contain code (write-only mode is for other accounts' code tasks)",
            ));
        }
        if accepts.company_only && accepts_scope != "any" {
            return Err(bad(
                "accepts.companyOnly needs accepts.scope any (it narrows which other accounts' tasks the runner takes)",
            ));
        }
        let plan_kind = match self.plan_kind.as_deref().map(str::trim) {
            None => None,
            Some(k) if PLAN_KINDS.contains(&k) => Some(k.to_string()),
            Some(_) => return Err(format!("planKind: {}", PLAN_KINDS.join("|"))),
        };
        let isolation = match self.isolation.as_deref().map(str::trim) {
            None => "none".to_string(),
            Some(i) if meta::ISOLATIONS.contains(&i) => i.to_string(),
            Some(_) => return Err(bad("isolation: none or container")),
        };
        let foreign_daily_max_tokens = accepts.daily_max_tokens;
        if foreign_daily_max_tokens
            .is_some_and(|t| !(1..=crate::budget::MAX_DAILY_TOKENS).contains(&t))
        {
            return Err(format!(
                "accepts.dailyMaxTokens: 1 to {}",
                crate::budget::MAX_DAILY_TOKENS
            ));
        }
        let foreign_daily_max_cost_micros = accepts
            .daily_max_cost_usd
            .map(|usd| crate::budget::usd_to_micros("accepts.dailyMaxCostUsd", usd))
            .transpose()?;
        if foreign_daily_max_cost_micros == Some(0) {
            return Err(bad("accepts.dailyMaxCostUsd must be more than 0"));
        }
        Ok(Presence {
            products,
            types,
            repositories,
            pool_min: self.pool_min,
            pool_max: self.pool_max,
            workers_idle: self.workers_idle,
            workers_busy: self.workers_busy,
            memory_total: self.memory_total,
            memory_free: self.memory_free,
            limited,
            client_version: v.to_string(),
            accepts_scope,
            accepts_classes,
            isolation,
            accepts_write_only: accepts.write_only,
            accepts_company_only: accepts.company_only,
            plan_kind,
            foreign_daily_max_tokens,
            foreign_daily_max_cost_micros,
        })
    }
}

fn parse_presence(raw: &Bytes) -> Result<Presence, BoardError> {
    let body: PresenceBody = serde_json::from_slice(raw)
        .map_err(|e| BoardError::invalid(format!("invalid request body: {e}")))?;
    body.check().map_err(BoardError::invalid)
}

/// `{product: until}` for the limits that have not ended at `now`.
fn limited_json(now: DateTime<Utc>, limited: &[(String, i64)]) -> Value {
    let m: Map<String, Value> = limited
        .iter()
        .map(|(p, secs)| {
            (
                p.clone(),
                json!(rfc3339_us(&(now + ChronoDuration::seconds(*secs)))),
            )
        })
        .collect();
    Value::Object(m)
}

async fn put_presence(
    State(st): State<AppState>,
    caller: Caller,
    raw: Bytes,
) -> Result<Json<Value>, BoardError> {
    let Some(runner) = caller.runner.clone() else {
        return Err(BoardError::Store(board_store::StoreError::Forbidden(
            "presence needs a computer token: a browser session is not a runner".into(),
        )));
    };
    st.db
        .presence_limiter
        .take_key(runner.uid.as_u128())
        .map_err(BoardError::PresenceRateLimited)?;
    let p = parse_presence(&raw)?;
    let db = &st.db;
    let mut tx = db
        .pool
        .begin()
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))?;
    let ctx = Ctx::read(&mut tx, caller.request_id.clone())
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))?;
    type Serves = (
        Vec<String>,
        Vec<String>,
        Vec<String>,
        String,
        Vec<String>,
        String,
        bool,
        bool,
        Option<String>,
    );
    let old: Option<Serves> = sqlx::query_as(&db.s(
        "SELECT products, types, repositories, accepts_scope, accepts_classes, isolation, accepts_write_only,
           accepts_company_only, plan_kind
         FROM @@.runner_presence WHERE runner_uid = $1 FOR UPDATE",
    ))
    .bind(runner.uid)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    let serves = (
        p.products.clone(),
        p.types.clone(),
        p.repositories.clone(),
        p.accepts_scope.clone(),
        p.accepts_classes.clone(),
        p.isolation.clone(),
        p.accepts_write_only,
        p.accepts_company_only,
        p.plan_kind.clone(),
    );
    let changed = old.as_ref() != Some(&serves);
    let limited = limited_json(ctx.now, &p.limited);
    sqlx::query(&db.s(
        "INSERT INTO @@.runner_presence (runner_uid, products, types, repositories, pool_min, pool_max,
           workers_idle, workers_busy, memory_total, memory_free, limited_until, client_version,
           first_seen_at, last_seen_at, serves_changed_at, accepts_scope, accepts_classes, isolation,
           foreign_daily_max_tokens, foreign_daily_max_cost_micros, accepts_write_only,
           accepts_company_only, plan_kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13, $13, $15, $16, $17, $18, $19, $20, $21, $22)
         ON CONFLICT (runner_uid) DO UPDATE SET products = excluded.products, types = excluded.types,
           repositories = excluded.repositories, pool_min = excluded.pool_min, pool_max = excluded.pool_max,
           workers_idle = excluded.workers_idle, workers_busy = excluded.workers_busy,
           memory_total = excluded.memory_total, memory_free = excluded.memory_free,
           limited_until = excluded.limited_until, client_version = excluded.client_version,
           last_seen_at = excluded.last_seen_at, accepts_scope = excluded.accepts_scope,
           accepts_classes = excluded.accepts_classes, isolation = excluded.isolation,
           foreign_daily_max_tokens = excluded.foreign_daily_max_tokens,
           foreign_daily_max_cost_micros = excluded.foreign_daily_max_cost_micros,
           accepts_write_only = excluded.accepts_write_only,
           accepts_company_only = excluded.accepts_company_only, plan_kind = excluded.plan_kind,
           serves_changed_at = CASE WHEN $14 THEN excluded.last_seen_at ELSE @@.runner_presence.serves_changed_at END",
    ))
    .bind(runner.uid)
    .bind(&p.products)
    .bind(&p.types)
    .bind(&p.repositories)
    .bind(p.pool_min)
    .bind(p.pool_max)
    .bind(p.workers_idle)
    .bind(p.workers_busy)
    .bind(p.memory_total)
    .bind(p.memory_free)
    .bind(&limited)
    .bind(&p.client_version)
    .bind(ctx.now)
    .bind(changed)
    .bind(&p.accepts_scope)
    .bind(&p.accepts_classes)
    .bind(&p.isolation)
    .bind(p.foreign_daily_max_tokens)
    .bind(p.foreign_daily_max_cost_micros)
    .bind(p.accepts_write_only)
    .bind(p.accepts_company_only)
    .bind(&p.plan_kind)
    .execute(&mut *tx)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    if changed {
        accounts::audit(
            db,
            &mut tx,
            &ctx,
            caller.actor(),
            "runner.presence",
            &format!("runner:{}", runner.uid),
            json!({
                "first": old.is_none(),
                "products": p.products,
                "types": p.types,
                "repositories": p.repositories.len(),
                "accepts": { "scope": p.accepts_scope, "classes": p.accepts_classes, "writeOnly": p.accepts_write_only, "companyOnly": p.accepts_company_only },
                "planKind": p.plan_kind,
                "isolation": p.isolation,
            }),
        )
        .await
        .map_err(|e| match e {
            accounts::Error::Db(e) => BoardError::Store(db_err(db, e)),
            other => BoardError::Store(board_store::StoreError::Internal(format!(
                "audit: {other:?}"
            ))),
        })?;
    }
    tx.commit()
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))?;
    Ok(Json(json!({
        "runner": runner.uid.to_string(),
        "lastSeenAt": rfc3339_us(&ctx.now),
        "servesChanged": changed,
        "staleAfterSecs": PRESENCE_STALE_SECS,
    })))
}

async fn list_runners(
    State(st): State<AppState>,
    caller: Caller,
) -> Result<Json<Value>, BoardError> {
    admit_read(&st, &caller)?;
    let db = &st.db;
    let mut c = db
        .pool
        .acquire()
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))?;
    let ctx = Ctx::read(&mut c, caller.request_id.clone())
        .await
        .map_err(|e| BoardError::Store(db_err(db, e)))?;
    // Piece O: the runners of a suspended (or revoked) account are listed only to that account
    // and to an active admin, by the score pages' own condition, in the list's statement.
    let admin = crate::worker_view::is_active_admin(db, &mut c, caller.account.uid).await?;
    let rows = sqlx::query(&db.s(&format!(
        "SELECT r.uid, r.name, a.uid AS owner_uid, a.nickname, p.products, p.types, p.repositories,
           p.pool_min, p.pool_max, p.workers_idle, p.workers_busy, p.memory_total, p.memory_free,
           p.limited_until, p.client_version, p.last_seen_at,
           p.accepts_scope, p.accepts_classes, p.isolation, p.accepts_write_only,
           p.accepts_company_only, p.plan_kind,
           coalesce(f.counted, 0) AS failures, coalesce(f.foreign_counted, 0) AS foreign_failures,
           p.last_seen_at > $1 - make_interval(secs => $2) AS online
         FROM @@.runner_presence p
         JOIN @@.runners r ON r.uid = p.runner_uid
         JOIN @@.accounts a ON a.uid = r.account_uid
         LEFT JOIN @@.failure_counts f ON f.kind = 'runner' AND f.subject = r.uid
         WHERE r.revoked_at IS NULL AND a.revoked_at IS NULL
           AND ($4 OR a.uid = $5 OR NOT {})
         ORDER BY online DESC, p.last_seen_at DESC, r.uid
         LIMIT $3",
        crate::dashboard::hidden_account_sql("a")
    )))
    .bind(ctx.now)
    .bind(PRESENCE_STALE_SECS as f64)
    .bind(LIST_MAX)
    .bind(admin)
    .bind(caller.account.uid)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let f = || -> Result<Value, sqlx::Error> {
            let limited: Value = r.try_get("limited_until")?;
            // Only limits that have not ended yet (the database clock of this read).
            let limited: Map<String, Value> = limited
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter(|(_, until)| {
                            until
                                .as_str()
                                .and_then(|u| DateTime::parse_from_rfc3339(u).ok())
                                .is_some_and(|u| u.with_timezone(&Utc) > ctx.now)
                        })
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let seen: DateTime<Utc> = r.try_get("last_seen_at")?;
            Ok(json!({
                "uid": r.try_get::<Uuid, _>("uid")?.to_string(),
                "name": r.try_get::<String, _>("name")?,
                "owner": {
                    "uid": r.try_get::<Uuid, _>("owner_uid")?.to_string(),
                    "nickname": r.try_get::<String, _>("nickname")?,
                },
                "serves": {
                    "products": r.try_get::<Vec<String>, _>("products")?,
                    "types": r.try_get::<Vec<String>, _>("types")?,
                    "repositories": r.try_get::<Vec<String>, _>("repositories")?,
                },
                "pool": {
                    "min": r.try_get::<i32, _>("pool_min")?,
                    "max": r.try_get::<i32, _>("pool_max")?,
                    "idle": r.try_get::<i32, _>("workers_idle")?,
                    "busy": r.try_get::<i32, _>("workers_busy")?,
                },
                "memory": {
                    "total": r.try_get::<Option<i64>, _>("memory_total")?,
                    "free": r.try_get::<Option<i64>, _>("memory_free")?,
                },
                "limitedUntil": limited,
                "clientVersion": r.try_get::<String, _>("client_version")?,
                "accepts": {
                    "scope": r.try_get::<String, _>("accepts_scope")?,
                    "classes": r.try_get::<Vec<String>, _>("accepts_classes")?,
                    "writeOnly": r.try_get::<bool, _>("accepts_write_only")?,
                    "companyOnly": r.try_get::<bool, _>("accepts_company_only")?,
                },
                // Stage M4j (S-W2): the runner's own word, informational only.
                "planKind": r.try_get::<Option<String>, _>("plan_kind")?,
                // Stage M4b: its counted failures (read-only; `foreign`: on other accounts'
                // tasks).
                "failures": {
                    "counted": r.try_get::<i64, _>("failures")?,
                    "foreign": r.try_get::<i64, _>("foreign_failures")?,
                },
                "isolation": r.try_get::<String, _>("isolation")?,
                "lastSeenAt": rfc3339_us(&seen),
                "online": r.try_get::<bool, _>("online")?,
            }))
        };
        out.push(f().map_err(|e| BoardError::Store(db_err(db, e)))?);
    }
    Ok(Json(json!({
        "runners": out,
        "now": rfc3339_us(&ctx.now),
        "staleAfterSecs": PRESENCE_STALE_SECS,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body() -> PresenceBody {
        serde_json::from_value(json!({
            "products": ["claude"],
            "types": ["implement", "test"],
            "repositories": ["https://git.example.com/org/repo.git"],
            "poolMin": 0, "poolMax": 2,
            "clientVersion": "0.1.0",
        }))
        .unwrap()
    }

    #[test]
    fn percent_encoded_credentials_are_refused_and_a_multibyte_escape_does_not_panic() {
        let mut b = body();
        b.repositories = vec!["https://u%3Apw@git.example.com/r".into()];
        assert!(b.check().unwrap_err().contains("repositories"));
        let mut b = body();
        b.repositories = vec!["repo%a\u{e9}".into()];
        assert!(b.check().is_ok());
    }

    #[test]
    fn company_only_needs_scope_any_and_plan_kind_is_one_of_four() {
        let with = |v: Value| -> Result<Presence, String> {
            let mut b = json!({
                "products": ["claude"], "types": [], "poolMin": 0, "poolMax": 2, "clientVersion": "0.1.0",
            });
            for (k, x) in v.as_object().unwrap() {
                b[k] = x.clone();
            }
            serde_json::from_value::<PresenceBody>(b)
                .map_err(|e| e.to_string())?
                .check()
        };
        // An old client: neither field, nothing changes.
        let p = with(json!({})).unwrap();
        assert!(!p.accepts_company_only);
        assert_eq!(p.plan_kind, None);
        let p = with(json!({ "accepts": { "scope": "any", "classes": ["read"], "companyOnly": true }, "planKind": "consumer" }))
            .unwrap();
        assert!(p.accepts_company_only);
        assert_eq!(p.plan_kind.as_deref(), Some("consumer"));
        for k in PLAN_KINDS {
            assert_eq!(
                with(json!({ "planKind": k })).unwrap().plan_kind.as_deref(),
                Some(k)
            );
        }
        for bad in ["team", "API_KEY", "", "enterprise"] {
            let e = with(json!({ "planKind": bad })).unwrap_err();
            assert!(e.contains("planKind"), "{bad}: {e}");
        }
        for accepts in [
            json!({ "companyOnly": true }),
            json!({ "scope": "own", "classes": ["read"], "companyOnly": true }),
        ] {
            let e = with(json!({ "accepts": accepts })).unwrap_err();
            assert!(e.contains("accepts.companyOnly"), "{e}");
        }
        // Unknown names stay refused.
        assert!(with(json!({ "accepts": { "sameCompany": true } })).is_err());
        assert!(with(json!({ "plan": "consumer" })).is_err());
    }

    #[test]
    fn an_old_report_is_own_only_and_secrets_is_never_accepted() {
        let p = body().check().unwrap();
        assert_eq!(
            (p.accepts_scope.as_str(), p.isolation.as_str()),
            ("own", "none")
        );
        assert!(p.accepts_classes.is_empty());
        let with = |v: Value| -> PresenceBody {
            let mut b = serde_json::to_value(json!({
                "products": ["claude"], "types": [], "poolMin": 0, "poolMax": 2, "clientVersion": "0.1.0",
            }))
            .unwrap();
            for (k, x) in v.as_object().unwrap() {
                b[k] = x.clone();
            }
            serde_json::from_value(b).unwrap()
        };
        let p = with(json!({ "accepts": { "scope": "any", "classes": ["code", "read", "read"] }, "isolation": "container" }))
            .check()
            .unwrap();
        assert_eq!(p.accepts_scope, "any");
        assert_eq!(p.accepts_classes, vec!["code", "read"]);
        assert_eq!(p.isolation, "container");
        assert!(!p.accepts_write_only);
        // Stage M4j: write-only needs the code class.
        let p =
            with(json!({ "accepts": { "scope": "any", "classes": ["code"], "writeOnly": true } }))
                .check()
                .unwrap();
        assert!(p.accepts_write_only);
        assert_eq!(p.isolation, "none");
        for (v, field) in [
            (
                json!({ "accepts": { "scope": "any", "classes": ["read"], "writeOnly": true } }),
                "accepts.writeOnly",
            ),
            (
                json!({ "accepts": { "scope": "any", "writeOnly": true } }),
                "accepts.writeOnly",
            ),
            (
                json!({ "accepts": { "scope": "any", "classes": ["secrets"] } }),
                "secrets",
            ),
            (json!({ "accepts": { "scope": "group:core" } }), "group:"),
            (json!({ "accepts": { "scope": "all" } }), "accepts.scope"),
            (
                json!({ "accepts": { "classes": ["write"] } }),
                "accepts.classes",
            ),
            (json!({ "isolation": "vm" }), "isolation"),
        ] {
            let e = with(v).check().unwrap_err();
            assert!(e.contains(field), "{field}: {e}");
        }
        assert!(serde_json::from_value::<PresenceBody>(json!({
            "products": [], "types": [], "poolMin": 0, "poolMax": 1, "clientVersion": "1",
            "accepts": { "scope": "any", "extra": 1 },
        }))
        .is_err());
    }

    #[test]
    fn a_plain_report_passes_and_lists_are_sorted_and_unique() {
        let mut b = body();
        b.types = vec!["test".into(), "implement".into(), "test".into()];
        let p = b.check().unwrap();
        assert_eq!(p.types, vec!["implement", "test"]);
        assert_eq!(p.products, vec!["claude"]);
    }

    #[test]
    fn bad_reports_are_refused_with_the_field_named() {
        type Change = Box<dyn Fn(&mut PresenceBody)>;
        let cases: Vec<(Change, &str)> = vec![
            (
                Box::new(|b| b.products = vec!["Claude Code".into()]),
                "products",
            ),
            (Box::new(|b| b.products = vec!["x".into(); 9]), "products"),
            (Box::new(|b| b.types = vec!["dance".into()]), "types"),
            (
                Box::new(|b| b.repositories = vec!["https://u:pw@git.example.com/r".into()]),
                "repositories",
            ),
            (
                Box::new(|b| b.repositories = vec!["a b".into()]),
                "repositories",
            ),
            (
                Box::new(|b| b.repositories = vec!["a\u{202e}b".into()]),
                "repositories",
            ),
            (
                Box::new(|b| b.repositories = vec!["r".repeat(513)]),
                "repositories",
            ),
            (Box::new(|b| b.pool_max = 65), "poolMax"),
            (Box::new(|b| b.pool_min = 3), "poolMin"),
            (Box::new(|b| b.workers_busy = -1), "workersBusy"),
            (
                Box::new(|b| {
                    b.memory_total = Some(1);
                    b.memory_free = Some(2)
                }),
                "memoryFree",
            ),
            (
                Box::new(|b| b.client_version = "1.0 beta".into()),
                "clientVersion",
            ),
            (
                Box::new(|b| {
                    b.limited = vec![Limited {
                        product: "claude".into(),
                        for_secs: 0,
                    }]
                }),
                "forSecs",
            ),
        ];
        for (change, field) in cases {
            let mut b = body();
            change(&mut b);
            let e = b.check().unwrap_err();
            assert!(e.contains(field), "{field}: {e}");
        }
    }
}
