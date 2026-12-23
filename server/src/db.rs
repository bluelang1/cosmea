//! The database handle: Barycenter's one pool (sized by the config) for its tables and the
//! board tables on the same schema. The board store runs on that pool's connections
//! (`board_store::pg::PgOps`, inside Barycenter's request transactions); it has no pool of
//! its own here.
//!
//! Two kinds of session: `serve` sessions carry the configured `statement_timeout`; `migrate`
//! sessions have no statement timeout (DDL on a large table may take long) but a `lock_timeout`,
//! so a second `migrate` waiting for the first gives up with a clear message instead of hanging.

use std::time::Duration;

use board_store::config::quote_ident;
use board_store::pg::PgOps;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use crate::changes::{Hub, HubConfig};
use crate::config::{Config, DatabaseUrl};
use crate::ratelimit::Limiter;

/// Shown in `pg_stat_activity`, so an operator can tell Barycenter's connections apart.
pub const APPLICATION_NAME: &str = "barycenter";
const MIGRATE_APPLICATION_NAME: &str = "barycenter-migrate";
/// The change listener's connection (`changes.rs`).
pub const LISTEN_APPLICATION_NAME: &str = "barycenter-listen";

/// What the connections are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Serve,
    Migrate,
}

pub struct Db {
    pub pool: PgPool,
    /// The board operations, run on a connection of `pool` (see `board.rs`).
    pub board: PgOps,
    /// The board API's per-token / per-session request bucket (`board_rate_per_minute`).
    pub board_limiter: Limiter<(u8, u128)>,
    /// Board writes per account over all its runners and sessions
    /// (`board_account_writes_per_minute`).
    pub board_account_limiter: Limiter<u128>,
    /// Stage M3e: the largest answer body an `Idempotency-Key` keeps (bytes); a larger answer
    /// is not kept and a retry runs again.
    pub idempotency_answer_max: usize,
    /// Presence reports per runner (`runners::PRESENCE_PER_MINUTE`, `PRESENCE_BURST`).
    pub presence_limiter: Limiter<u128>,
    /// `max_teams_created_per_account` (0: nobody creates teams).
    pub max_teams_created_per_account: u32,
    /// `min_client_version` (stage M5b, `http::with_middleware`).
    pub min_client_version: Option<crate::client_version::ClientVersion>,
    /// `sweep_every_secs`, `rescue_after_secs` (`sweeper.rs`).
    pub sweep_every: Duration,
    pub rescue_after: Duration,
    /// `supervise_lease_secs`, `orphan_after_secs` (stage M3c, `supervision.rs`).
    pub supervise_lease: Duration,
    pub supervise_hold_max: Duration,
    pub orphan_after: Duration,
    /// `foreign_hold_max_secs` (stage M4a, `sweeper.rs`).
    pub foreign_hold_max: Duration,
    /// `foreign_hold_cooldown_secs` (stage M4a review fix, `board_meta::pick`, `claim_gate`).
    pub foreign_hold_cooldown: Duration,
    /// Stage M4b: the operator's price table and an issuer account's default daily limits
    /// (`budget.rs`; None: no limit).
    pub prices: crate::budget::Prices,
    pub issuer_daily_max_tokens: Option<i64>,
    pub issuer_daily_max_cost_micros: Option<i64>,
    pub foreign_attempt_ledger_max_tokens: i64,
    /// Stage M4e: gravity score settings (`gravity.rs`).
    pub gravity: crate::gravity::GravityConfig,
    /// Stage M4f: the automatic pause (`blocks.rs`).
    pub pause: crate::blocks::PauseConfig,
    /// Stage M4f: the score-based priority rules and their score cache (`blocks.rs`).
    pub priority: crate::blocks::PriorityConfig,
    /// Stage M4j (S-W2): the same-company rule with the operator's public mail domains.
    pub company: crate::company::CompanyRule,
    pub standings: crate::blocks::Standings,
    /// Stage M4g: the score pages' computed scores, shared for a short while (single-flight).
    pub scores_cache: crate::dashboard::ScoresCache,
    /// Step S-R1: the check round trip (`[checks]`, `checks.rs`).
    pub checks: crate::checks::ChecksConfig,
    /// Stage M4c: the artifact store (`[artifacts]`); None: off.
    pub artifacts: Option<crate::artifacts::Store>,
    /// The sweeper's loop runs once per process.
    pub sweeper_started: std::sync::atomic::AtomicBool,
    pub schema: String,
    /// `"schema".`
    prefix: String,
    url: DatabaseUrl,
    pub connect_timeout: Duration,
    pub mode: Mode,
    /// `lock_timeout` of migrate sessions (for the error message).
    pub lock_timeout: Duration,
    /// Most live runners an account may have (`max_runners_per_account`).
    pub max_runners_per_account: u32,
    /// The change stream's hub (listener, broadcast, stream counts; `changes.rs`).
    pub changes: Hub,
    /// The routes MCP tools reach (`mcp.rs`), built on first use.
    pub mcp_router: std::sync::OnceLock<axum::Router>,
}

/// Session settings for `mode`. Serve: `statement_timeout`, `lock_timeout`,
/// `idle_in_transaction_session_timeout`. Migrate: no statement timeout,
/// `lock_timeout` (it also bounds the wait for the migration's advisory lock).
fn session_options(
    opts: &PgConnectOptions,
    app: &str,
    mode: Mode,
    cfg: &Config,
) -> PgConnectOptions {
    let ms = |d: Duration| d.as_millis().to_string();
    let settings: Vec<(&str, String)> = match mode {
        // A serve session also bounds lock waits and idle transactions, so one stuck
        // transaction (holding the change counter, say) cannot stall every writer.
        Mode::Serve => vec![
            ("statement_timeout", ms(cfg.statement_timeout)),
            (
                "lock_timeout",
                ms(Duration::from_secs(cfg.lock_timeout_secs)),
            ),
            (
                "idle_in_transaction_session_timeout",
                ms(Duration::from_secs(cfg.idle_in_transaction_timeout_secs)),
            ),
        ],
        Mode::Migrate => vec![("lock_timeout", ms(cfg.migrate_lock_timeout))],
    };
    opts.clone().application_name(app).options(
        settings
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect::<Vec<_>>(),
    )
}

impl Db {
    /// Builds the pools without connecting (the first query connects), so `serve` starts and
    /// answers `/health` while the database is still coming up.
    pub fn connect_lazy(cfg: &Config, mode: Mode) -> Db {
        let base = cfg.database_url.options();
        let (app, max) = match mode {
            Mode::Serve => (APPLICATION_NAME, cfg.pool_max),
            Mode::Migrate => (MIGRATE_APPLICATION_NAME, 2),
        };
        let pool = PgPoolOptions::new()
            .max_connections(max)
            .min_connections(if mode == Mode::Serve { cfg.pool_min } else { 0 })
            .acquire_timeout(cfg.connect_timeout)
            .idle_timeout(Some(cfg.idle_timeout))
            .max_lifetime(Some(cfg.max_lifetime))
            .connect_lazy_with(session_options(base, app, mode, cfg));
        // The schema name was checked by the config (the same rule the store applies).
        let board = PgOps::new(&cfg.schema)
            .expect("schema name checked by the config")
            .with_secrets(cfg.database_url.secrets());
        // The change listener's own connection (one, held open), so LISTEN never takes a
        // request connection from `pool`.
        let listen_pool = PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(cfg.connect_timeout)
            .connect_lazy_with(session_options(base, LISTEN_APPLICATION_NAME, mode, cfg));
        let changes = Hub::new(
            &cfg.schema,
            listen_pool,
            HubConfig {
                per_account: cfg.stream_max_per_account,
                total: cfg.stream_max_total,
                heartbeat: Duration::from_secs(cfg.stream_heartbeat_secs),
                recheck: Duration::from_secs(cfg.stream_recheck_secs),
                retention_days: cfg.change_retention_days,
                retention_count: cfg.change_retention_count,
            },
        );
        Db {
            mcp_router: std::sync::OnceLock::new(),
            changes,
            pool,
            board,
            board_limiter: Limiter::keyed_burst(cfg.board_rate_per_minute, cfg.board_rate_burst),
            board_account_limiter: Limiter::keyed(cfg.board_account_writes_per_minute),
            idempotency_answer_max: crate::idempotency::ANSWER_MAX_BYTES,
            presence_limiter: Limiter::keyed_burst(
                crate::runners::PRESENCE_PER_MINUTE,
                crate::runners::PRESENCE_BURST,
            ),
            max_teams_created_per_account: cfg.max_teams_created_per_account,
            min_client_version: cfg.min_client_version,
            sweep_every: Duration::from_secs(cfg.sweep_every_secs),
            rescue_after: Duration::from_secs(cfg.rescue_after_secs),
            supervise_lease: Duration::from_secs(cfg.supervise_lease_secs),
            supervise_hold_max: Duration::from_secs(cfg.supervise_hold_max_secs),
            orphan_after: Duration::from_secs(cfg.orphan_after_secs),
            foreign_hold_max: Duration::from_secs(cfg.foreign_hold_max_secs),
            foreign_hold_cooldown: Duration::from_secs(cfg.foreign_hold_cooldown_secs),
            prices: cfg.prices.clone(),
            issuer_daily_max_tokens: cfg.issuer_daily_max_tokens,
            issuer_daily_max_cost_micros: cfg.issuer_daily_max_cost_micros,
            foreign_attempt_ledger_max_tokens: cfg.foreign_attempt_ledger_max_tokens,
            artifacts: cfg.artifacts.clone().map(crate::artifacts::Store::new),
            checks: cfg.checks.clone(),
            gravity: cfg.gravity.clone(),
            pause: cfg.pause.clone(),
            priority: cfg.priority.clone(),
            company: crate::company::CompanyRule::new(cfg.public_mail_domains.clone()),
            standings: crate::blocks::Standings::default(),
            scores_cache: crate::dashboard::ScoresCache::default(),
            sweeper_started: std::sync::atomic::AtomicBool::new(false),
            prefix: format!("{}.", quote_ident(&cfg.schema)),
            schema: cfg.schema.clone(),
            url: cfg.database_url.clone(),
            connect_timeout: cfg.connect_timeout,
            mode,
            lock_timeout: cfg.migrate_lock_timeout,
            max_runners_per_account: cfg.max_runners_per_account,
        }
    }

    /// SQL text with every `@@.` replaced by the quoted schema (the store's convention).
    pub fn s(&self, sql: &str) -> String {
        sql.replace("@@.", &self.prefix)
    }

    /// A database error for logs and the operator: connection details and secrets removed.
    /// Never send it to an HTTP client (it can still name tables); clients get a fixed reason.
    pub fn err(&self, e: sqlx::Error) -> String {
        if matches!(e, sqlx::Error::PoolTimedOut) {
            return format!(
                "cannot reach the PostgreSQL server ({}) within {} s",
                self.url.label(),
                self.connect_timeout.as_secs()
            );
        }
        if let sqlx::Error::Database(d) = &e {
            // 55P03 lock_not_available: lock_timeout fired.
            if self.mode == Mode::Migrate && d.code().as_deref() == Some("55P03") {
                return format!(
                    "another migrate is running on schema {} (waited {} s for its lock; migrate_lock_timeout_secs)",
                    self.schema,
                    self.lock_timeout.as_secs()
                );
            }
        }
        self.url.redact(&e.to_string())
    }

    /// A store error (already redacted by the store) scrubbed once more with our secrets.
    pub fn redact(&self, msg: &str) -> String {
        self.url.redact(msg)
    }

    pub fn label(&self) -> String {
        self.url.label()
    }
}
