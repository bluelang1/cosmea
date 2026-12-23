//! Configuration: environment variables over an optional TOML file (`BARYCENTER_CONFIG`) over
//! defaults. The database URL is a secret: it is kept in [`DatabaseUrl`], whose `Debug` and
//! `Display` never show it, and every error built from it goes through [`DatabaseUrl::redact`].

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;
use sqlx::postgres::{PgConnectOptions, PgSslMode};

use crate::client_version::ClientVersion;
use crate::membership::{mask_email, normalize_domain, normalize_email, Rule};

/// The environment variable naming the optional TOML file.
pub const CONFIG_ENV: &str = "BARYCENTER_CONFIG";

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
pub const DEFAULT_SCHEMA: &str = "barycenter";

/// One setting: its TOML key and its environment variable.
struct Key {
    file: &'static str,
    env: &'static str,
}

const LISTEN: Key = Key {
    file: "listen",
    env: "BARYCENTER_LISTEN",
};
const DATABASE_URL: Key = Key {
    file: "database_url",
    env: "BARYCENTER_DATABASE_URL",
};
const SCHEMA: Key = Key {
    file: "schema",
    env: "BARYCENTER_SCHEMA",
};
const POOL_MAX: Key = Key {
    file: "pool_max",
    env: "BARYCENTER_POOL_MAX",
};
const POOL_MIN: Key = Key {
    file: "pool_min",
    env: "BARYCENTER_POOL_MIN",
};
const CONNECT_TIMEOUT: Key = Key {
    file: "connect_timeout_secs",
    env: "BARYCENTER_CONNECT_TIMEOUT_SECS",
};
const STATEMENT_TIMEOUT: Key = Key {
    file: "statement_timeout_secs",
    env: "BARYCENTER_STATEMENT_TIMEOUT_SECS",
};
const IDLE_TIMEOUT: Key = Key {
    file: "idle_timeout_secs",
    env: "BARYCENTER_IDLE_TIMEOUT_SECS",
};
const MAX_LIFETIME: Key = Key {
    file: "max_lifetime_secs",
    env: "BARYCENTER_MAX_LIFETIME_SECS",
};
const REQUEST_TIMEOUT: Key = Key {
    file: "request_timeout_secs",
    env: "BARYCENTER_REQUEST_TIMEOUT_SECS",
};
const BODY_LIMIT: Key = Key {
    file: "body_limit_bytes",
    env: "BARYCENTER_BODY_LIMIT_BYTES",
};
const MIN_CLIENT_VERSION: Key = Key {
    file: "min_client_version",
    env: "BARYCENTER_MIN_CLIENT_VERSION",
};
const SHUTDOWN_GRACE: Key = Key {
    file: "shutdown_grace_secs",
    env: "BARYCENTER_SHUTDOWN_GRACE_SECS",
};
const LOG: Key = Key {
    file: "log",
    env: "BARYCENTER_LOG",
};
const HEADER_READ_TIMEOUT: Key = Key {
    file: "header_read_timeout_secs",
    env: "BARYCENTER_HEADER_READ_TIMEOUT_SECS",
};
const MAX_CONNECTIONS: Key = Key {
    file: "max_connections",
    env: "BARYCENTER_MAX_CONNECTIONS",
};
const MIGRATE_LOCK_TIMEOUT: Key = Key {
    file: "migrate_lock_timeout_secs",
    env: "BARYCENTER_MIGRATE_LOCK_TIMEOUT_SECS",
};
const LOG_FORMAT: Key = Key {
    file: "log_format",
    env: "BARYCENTER_LOG_FORMAT",
};
const MAX_RUNNERS_PER_ACCOUNT: Key = Key {
    file: "max_runners_per_account",
    env: "BARYCENTER_MAX_RUNNERS_PER_ACCOUNT",
};
const ADMIN_EMAILS: Key = Key {
    file: "admin_emails",
    env: "BARYCENTER_ADMIN_EMAILS",
};
const ALLOWED_EMAIL_DOMAINS: Key = Key {
    file: "allowed_email_domains",
    env: "BARYCENTER_ALLOWED_EMAIL_DOMAINS",
};
const INVITED_EMAILS: Key = Key {
    file: "invited_emails",
    env: "BARYCENTER_INVITED_EMAILS",
};
const PUBLIC_URL: Key = Key {
    file: "public_url",
    env: "BARYCENTER_PUBLIC_URL",
};
const SESSION_IDLE: Key = Key {
    file: "session_idle_secs",
    env: "BARYCENTER_SESSION_IDLE_SECS",
};
const SESSION_ABSOLUTE: Key = Key {
    file: "session_absolute_secs",
    env: "BARYCENTER_SESSION_ABSOLUTE_SECS",
};
const TRUSTED_PROXIES: Key = Key {
    file: "trusted_proxies",
    env: "BARYCENTER_TRUSTED_PROXIES",
};
const MAX_PENDING_LOGINS: Key = Key {
    file: "max_pending_logins",
    env: "BARYCENTER_MAX_PENDING_LOGINS",
};
const MAX_DEVICE_REQUESTS: Key = Key {
    file: "max_device_requests",
    env: "BARYCENTER_MAX_DEVICE_REQUESTS",
};
const MAX_DEVICE_PER_ADDRESS: Key = Key {
    file: "max_device_requests_per_address",
    env: "BARYCENTER_MAX_DEVICE_REQUESTS_PER_ADDRESS",
};
const SESSION_RATE: Key = Key {
    file: "session_rate_per_minute",
    env: "BARYCENTER_SESSION_RATE_PER_MINUTE",
};
const AUTH_RATE: Key = Key {
    file: "auth_rate_per_minute",
    env: "BARYCENTER_AUTH_RATE_PER_MINUTE",
};
const BOARD_RATE: Key = Key {
    file: "board_rate_per_minute",
    env: "BARYCENTER_BOARD_RATE_PER_MINUTE",
};
const BOARD_ACCOUNT_WRITES: Key = Key {
    file: "board_account_writes_per_minute",
    env: "BARYCENTER_BOARD_ACCOUNT_WRITES_PER_MINUTE",
};
const MAX_TEAMS_CREATED: Key = Key {
    file: "max_teams_created_per_account",
    env: "BARYCENTER_MAX_TEAMS_CREATED_PER_ACCOUNT",
};
const STREAM_PER_ACCOUNT: Key = Key {
    file: "stream_max_per_account",
    env: "BARYCENTER_STREAM_MAX_PER_ACCOUNT",
};
const STREAM_TOTAL: Key = Key {
    file: "stream_max_total",
    env: "BARYCENTER_STREAM_MAX_TOTAL",
};
const STREAM_HEARTBEAT: Key = Key {
    file: "stream_heartbeat_secs",
    env: "BARYCENTER_STREAM_HEARTBEAT_SECS",
};
const STREAM_RECHECK: Key = Key {
    file: "stream_recheck_secs",
    env: "BARYCENTER_STREAM_RECHECK_SECS",
};
const SWEEP_EVERY: Key = Key {
    file: "sweep_every_secs",
    env: "BARYCENTER_SWEEP_EVERY_SECS",
};
const RESCUE_AFTER: Key = Key {
    file: "rescue_after_secs",
    env: "BARYCENTER_RESCUE_AFTER_SECS",
};
const SUPERVISE_LEASE: Key = Key {
    file: "supervise_lease_secs",
    env: "BARYCENTER_SUPERVISE_LEASE_SECS",
};
const SUPERVISE_HOLD_MAX: Key = Key {
    file: "supervise_hold_max_secs",
    env: "BARYCENTER_SUPERVISE_HOLD_MAX_SECS",
};
const FOREIGN_HOLD_MAX: Key = Key {
    file: "foreign_hold_max_secs",
    env: "BARYCENTER_FOREIGN_HOLD_MAX_SECS",
};
const FOREIGN_HOLD_COOLDOWN: Key = Key {
    file: "foreign_hold_cooldown_secs",
    env: "BARYCENTER_FOREIGN_HOLD_COOLDOWN_SECS",
};
const ORPHAN_AFTER: Key = Key {
    file: "orphan_after_secs",
    env: "BARYCENTER_ORPHAN_AFTER_SECS",
};
const CHANGE_RETENTION_DAYS: Key = Key {
    file: "change_retention_days",
    env: "BARYCENTER_CHANGE_RETENTION_DAYS",
};
const CHANGE_RETENTION_COUNT: Key = Key {
    file: "change_retention_count",
    env: "BARYCENTER_CHANGE_RETENTION_COUNT",
};
const LOCK_TIMEOUT: Key = Key {
    file: "lock_timeout_secs",
    env: "BARYCENTER_LOCK_TIMEOUT_SECS",
};
const IDLE_IN_TX_TIMEOUT: Key = Key {
    file: "idle_in_transaction_timeout_secs",
    env: "BARYCENTER_IDLE_IN_TRANSACTION_TIMEOUT_SECS",
};
const ISSUER_DAILY_MAX_TOKENS: Key = Key {
    file: "issuer_daily_max_tokens",
    env: "BARYCENTER_ISSUER_DAILY_MAX_TOKENS",
};
const ISSUER_DAILY_MAX_COST_USD: Key = Key {
    file: "issuer_daily_max_cost_usd",
    env: "BARYCENTER_ISSUER_DAILY_MAX_COST_USD",
};
const FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS: Key = Key {
    file: "foreign_attempt_ledger_max_tokens",
    env: "BARYCENTER_FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS",
};
const BOARD_BURST: Key = Key {
    file: "board_rate_burst",
    env: "BARYCENTER_BOARD_RATE_BURST",
};
/// `[github]` in the file; the environment can set (or override) the client id and secret.
const GITHUB_CLIENT_ID: &str = "BARYCENTER_GITHUB_CLIENT_ID";
const GITHUB_CLIENT_SECRET: &str = "BARYCENTER_GITHUB_CLIENT_SECRET";

/// GitHub's endpoints (overridable for GitHub Enterprise Server and for tests).
pub const GITHUB_AUTHORIZE_URL: &str = "https://github.com/login/oauth/authorize";
pub const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
pub const GITHUB_API_URL: &str = "https://api.github.com";
/// The provider id of GitHub sign-in (an OpenID Connect provider cannot use it).
pub const GITHUB_ID: &str = "github";

/// The TOML file: every key optional, unknown keys refused (a typo must not be ignored).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: Option<String>,
    database_url: Option<String>,
    schema: Option<String>,
    pool_max: Option<u32>,
    pool_min: Option<u32>,
    connect_timeout_secs: Option<u64>,
    statement_timeout_secs: Option<u64>,
    idle_timeout_secs: Option<u64>,
    max_lifetime_secs: Option<u64>,
    request_timeout_secs: Option<u64>,
    body_limit_bytes: Option<usize>,
    min_client_version: Option<String>,
    shutdown_grace_secs: Option<u64>,
    log: Option<String>,
    log_format: Option<String>,
    header_read_timeout_secs: Option<u64>,
    max_connections: Option<usize>,
    migrate_lock_timeout_secs: Option<u64>,
    max_runners_per_account: Option<u32>,
    admin_emails: Option<Vec<String>>,
    allowed_email_domains: Option<Vec<String>>,
    invited_emails: Option<Vec<String>>,
    public_url: Option<String>,
    session_idle_secs: Option<u64>,
    session_absolute_secs: Option<u64>,
    trusted_proxies: Option<Vec<String>>,
    auth_rate_per_minute: Option<u32>,
    board_rate_per_minute: Option<u32>,
    board_rate_burst: Option<u32>,
    board_account_writes_per_minute: Option<u32>,
    max_teams_created_per_account: Option<u32>,
    lock_timeout_secs: Option<u64>,
    idle_in_transaction_timeout_secs: Option<u64>,
    stream_max_per_account: Option<u32>,
    stream_max_total: Option<u32>,
    stream_heartbeat_secs: Option<u64>,
    stream_recheck_secs: Option<u64>,
    sweep_every_secs: Option<u64>,
    rescue_after_secs: Option<u64>,
    supervise_lease_secs: Option<u64>,
    supervise_hold_max_secs: Option<u64>,
    orphan_after_secs: Option<u64>,
    foreign_hold_max_secs: Option<u64>,
    foreign_hold_cooldown_secs: Option<u64>,
    issuer_daily_max_tokens: Option<i64>,
    issuer_daily_max_cost_usd: Option<f64>,
    foreign_attempt_ledger_max_tokens: Option<i64>,
    prices_as_of: Option<String>,
    prices: Option<std::collections::BTreeMap<String, PriceFile>>,
    change_retention_days: Option<u64>,
    change_retention_count: Option<u64>,
    max_pending_logins: Option<u32>,
    max_device_requests: Option<u32>,
    max_device_requests_per_address: Option<u32>,
    session_rate_per_minute: Option<u32>,
    github: Option<GithubFile>,
    oidc: Option<Vec<OidcFile>>,
    artifacts: Option<ArtifactsFile>,
    gravity: Option<GravityFile>,
    pause: Option<PauseFile>,
    priority: Option<PriorityFile>,
    accounts: Option<AccountsFile>,
    checks: Option<ChecksFile>,
}

/// `[checks]` (step S-R1): how long a check waits, and the open checks one issuer account may have.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChecksFile {
    check_wait_secs: Option<u64>,
    run_secs: Option<u64>,
    issuer_open_max: Option<u32>,
    pair_open_max: Option<u32>,
    pair_daily_max: Option<u32>,
}

/// `[accounts]` (stage M4j S-W2): `public_mail_domains`, mail domains added to the built-in
/// list of [`crate::company::PUBLIC_MAIL_DOMAINS`] (never replacing it).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountsFile {
    public_mail_domains: Option<Vec<String>>,
}

/// `[pause]` (stage M4f): the automatic pause of foreign claiming.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseFile {
    failures: Option<u32>,
    pause_secs: Option<u64>,
}

/// `[priority]` (stage M4f): the score-based rules (off unless `enabled = true`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityFile {
    enabled: Option<bool>,
    window_secs: Option<u64>,
    window_min_points: Option<i64>,
    probation_max_tokens: Option<i64>,
    cache_secs: Option<u64>,
}

/// `[gravity]` (stage M4e): score weights, decay, the pair window, probation and listing.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GravityFile {
    approve_points: Option<i64>,
    reject_points: Option<i64>,
    failure_points: Option<i64>,
    expired_points: Option<i64>,
    discard_points: Option<i64>,
    half_life_days: Option<i64>,
    pair_window_days: Option<i64>,
    probation_tasks: Option<u32>,
    min_events: Option<u32>,
    horizon_days: Option<i64>,
    max_events: Option<i64>,
}

/// `[artifacts]` (stage M4c): the artifact store's folder and limits. Without `dir` the feature
/// is off.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactsFile {
    dir: Option<String>,
    max_bytes: Option<u64>,
    max_total_bytes: Option<u64>,
    keep_days: Option<u64>,
    max_checkpoints_per_attempt: Option<u32>,
    runner_daily_bytes: Option<u64>,
    runner_daily_uploads: Option<u32>,
    request_timeout_secs: Option<u64>,
    cleanup_every_secs: Option<u64>,
    account_max_bytes: Option<u64>,
    idle_timeout_secs: Option<u64>,
    init_if_empty: Option<bool>,
}

/// `[prices."<model>"]` (stage M4b): dollars per million tokens of each kind, all four required.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriceFile {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

/// `[github]`: every key optional here; the client id and secret may come from the environment.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GithubFile {
    client_id: Option<String>,
    client_secret: Option<String>,
    authorize_url: Option<String>,
    token_url: Option<String>,
    api_url: Option<String>,
    trust_email_for: Option<Vec<String>>,
}

/// One `[[oidc]]` provider. The secret may come from `BARYCENTER_OIDC_<ID>_CLIENT_SECRET`
/// instead (the id upper-cased, `-` as `_`), so the file need not hold it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OidcFile {
    id: String,
    display_name: Option<String>,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    hd: Option<String>,
    trust_email_for: Option<Vec<String>>,
}

/// Where a setting's value came from (shown by `barycenter config check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Default,
    File,
    Env,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Default => "default",
            Source::File => "file",
            Source::Env => "env",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

/// A PostgreSQL URL. Never printed: `Debug` / `Display` show `user@host:port/database`.
#[derive(Clone)]
pub struct DatabaseUrl {
    url: String,
    opts: PgConnectOptions,
    password: Option<String>,
}

impl DatabaseUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let url = raw.trim().to_string();
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("postgres://") || lower.starts_with("postgresql://")) {
            return Err("the database URL must start with postgres:// or postgresql://".into());
        }
        let password = board_store::config::url_password(&url);
        let mut secrets = vec![url.as_str()];
        if let Some(p) = password.as_deref() {
            secrets.push(p);
        }
        let opts = PgConnectOptions::from_str(&url).map_err(|e| {
            format!(
                "the database URL is not a valid PostgreSQL URL: {}",
                board_store::config::redact(&e.to_string(), &secrets)
            )
        })?;
        Ok(DatabaseUrl {
            url,
            opts,
            password,
        })
    }

    /// Connection options (may hold the password; never print them).
    pub fn options(&self) -> &PgConnectOptions {
        &self.opts
    }

    /// `user@host:port/database`: safe to log.
    pub fn label(&self) -> String {
        format!(
            "{}@{}:{}/{}",
            self.opts.get_username(),
            self.opts.get_host(),
            self.opts.get_port(),
            self.opts.get_database().unwrap_or(self.opts.get_username())
        )
    }

    /// A warning to log at startup when the database is on another computer and the
    /// connection does not verify the server's certificate and name (`sslmode=verify-full`).
    pub fn tls_warning(&self) -> Option<String> {
        tls_warning(&self.host(), self.opts.get_ssl_mode())
    }

    pub fn host(&self) -> String {
        self.opts.get_host().to_string()
    }

    /// Every text that must never appear in a log or an error.
    pub fn secrets(&self) -> Vec<String> {
        let mut s = vec![self.url.clone()];
        s.extend(self.password.clone());
        s
    }

    /// `msg` with the URL, the password and any `user:password@` / `password=` removed.
    pub fn redact(&self, msg: &str) -> String {
        let secrets = self.secrets();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        board_store::config::redact(msg, &refs)
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DatabaseUrl({})", self.label())
    }
}

impl fmt::Display for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pw = if self.password.is_some() {
            " (password redacted)"
        } else {
            ""
        };
        write!(f, "{}{pw}", self.label())
    }
}

/// A secret from the configuration (an OAuth client secret). `Debug` and `Display` never show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }

    /// The text, for the one place it is sent (the provider's token endpoint).
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(set, redacted)")
    }
}

/// The server's external base URL (`public_url`): an origin only, https unless the host is
/// loopback. Redirect URIs, cookie names and the Origin check come from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    /// `https://board.example.com` (scheme, host, port when not the default; no slash).
    pub origin: String,
    pub https: bool,
}

impl PublicUrl {
    pub fn parse(raw: &str) -> Result<PublicUrl, String> {
        let u = url::Url::parse(raw.trim()).map_err(|e| format!("not a URL: {e}"))?;
        let https = match u.scheme() {
            "https" => true,
            "http" => false,
            other => return Err(format!("the scheme must be https, not {other}")),
        };
        let host = u.host_str().unwrap_or("");
        if !https && !is_loopback_host(host) {
            return Err(format!(
                "must be https unless the host is this computer (127.0.0.1, ::1, localhost); got http://{host}"
            ));
        }
        if !u.username().is_empty() || u.password().is_some() {
            return Err("must not hold a user name or password".into());
        }
        if u.path() != "/" || u.query().is_some() || u.fragment().is_some() {
            return Err(
                "must be an origin only, like https://board.example.com (no path, query or fragment)"
                    .into(),
            );
        }
        Ok(PublicUrl {
            origin: u.origin().ascii_serialization(),
            https,
        })
    }

    /// `{origin}{path}`; `path` starts with `/`.
    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

/// `localhost`, `127.0.0.0/8` and `::1` (also in brackets).
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A provider endpoint: https, or http to a loopback host (tests, a local identity provider).
pub fn check_provider_url(raw: &str, what: &str) -> Result<url::Url, String> {
    let u = url::Url::parse(raw.trim()).map_err(|e| format!("{what}: not a URL: {e}"))?;
    let host = u.host_str().unwrap_or("").to_string();
    match u.scheme() {
        "https" => {}
        "http" if is_loopback_host(&host) => {}
        _ => {
            return Err(format!(
                "{what} must be an https URL (http only to this computer), not {}://{host}",
                u.scheme()
            ))
        }
    }
    if host.is_empty() || !u.username().is_empty() || u.password().is_some() {
        return Err(format!("{what}: needs a host and no user name or password"));
    }
    if u.fragment().is_some() {
        return Err(format!("{what}: must not have a fragment"));
    }
    Ok(u)
}

/// What a provider's verified email is trusted for besides admission (`trust_email_for`,
/// default nothing). `link`: a `local-cli` account with that email is linked to the sign-in
/// automatically. `admin`: an address in `admin_emails` makes the account admin. Without it the
/// operator does both (`barycenter account link`, `barycenter account set-role`). For GitHub
/// only the primary verified address counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Trust {
    pub link: bool,
    pub admin: bool,
}

fn parse_trust(items: Option<&Vec<String>>, what: &str) -> Result<Trust, String> {
    let mut t = Trust::default();
    for i in items.into_iter().flatten() {
        match i.trim() {
            "link" => t.link = true,
            "admin" => t.admin = true,
            other => {
                return Err(format!(
                    "{what} trust_email_for: {other:?} is not one of \"link\", \"admin\""
                ))
            }
        }
    }
    Ok(t)
}

/// GitHub sign-in (`[github]`).
#[derive(Debug, Clone)]
pub struct GithubConfig {
    pub client_id: String,
    pub client_secret: Secret,
    pub authorize_url: url::Url,
    pub token_url: url::Url,
    /// The REST API base (`/user`, `/user/emails` are appended).
    pub api_url: url::Url,
    pub trust: Trust,
}

impl GithubConfig {
    /// The provider instance (stored as `accounts.provider_issuer`): the API's origin.
    pub fn issuer(&self) -> String {
        self.api_url.origin().ascii_serialization()
    }
}

/// One OpenID Connect provider (`[[oidc]]`).
#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// Lower-case letters, digits and `-`; stored as the accounts' `provider`; in the
    /// redirect URI `/auth/{id}/callback`.
    pub id: String,
    pub display_name: String,
    /// Exactly as the provider's discovery document states it (no trailing slash added).
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret,
    /// Google Workspace: only ID tokens whose `hd` claim equals this are accepted (also sent
    /// as the `hd` hint).
    pub hd: Option<String>,
    pub trust: Trust,
}

/// The effective settings. `Debug` is safe to print (the URL redacts itself).
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub database_url: DatabaseUrl,
    pub schema: String,
    pub pool_max: u32,
    pub pool_min: u32,
    pub connect_timeout: Duration,
    pub statement_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_lifetime: Duration,
    pub request_timeout: Duration,
    pub body_limit: usize,
    /// Stage M5b: `cosmea` clients below this version are refused (None: nobody is).
    pub min_client_version: Option<ClientVersion>,
    pub shutdown_grace: Duration,
    pub log: String,
    pub log_format: LogFormat,
    /// Longest a connection may take to send a request's headers, and (hyper starts the same
    /// timer while a kept-alive connection waits for its next request) the idle cap.
    pub header_read_timeout: Duration,
    /// Most client connections served at once; further ones wait in the listen backlog.
    pub max_connections: usize,
    /// `migrate` only: longest wait for a lock (another migrate) before giving up.
    pub migrate_lock_timeout: Duration,
    /// Most live runners (computers with a token) one account may have.
    pub max_runners_per_account: u32,
    /// Who may become a member and who is an admin (`admin_emails`, `allowed_email_domains`,
    /// `invited_emails`). Admins come from here, not from "the first account".
    pub membership: Rule,
    /// The server's external base URL; required when a sign-in provider is configured.
    pub public_url: Option<PublicUrl>,
    /// A browser session ends after this long without a request …
    pub session_idle: Duration,
    /// … and this long after sign-in, whatever happens.
    pub session_absolute: Duration,
    /// Peers whose `X-Forwarded-For` is believed (reverse proxies); empty: never.
    pub trusted_proxies: Vec<ipnet::IpNet>,
    /// Requests per minute one client address may make to `/auth/*` (token bucket).
    pub auth_rate_per_minute: u32,
    /// Board API (`/v1/teams/...`) requests per minute per token (runner) or per signed-in
    /// account, refilled continuously; separate from the sign-in limiter.
    pub board_rate_per_minute: u32,
    /// The board bucket's size (requests allowed at once after a quiet spell).
    pub board_rate_burst: u32,
    /// Board writes per minute per account, over all its runners and sessions together.
    pub board_account_writes_per_minute: u32,
    /// Most teams one account may create (first write to an unknown team name).
    pub max_teams_created_per_account: u32,
    /// `lock_timeout` of `serve` sessions: a statement waiting this long for a lock fails (503 busy) instead of queueing.
    pub lock_timeout_secs: u64,
    /// `idle_in_transaction_session_timeout` of `serve` sessions: a transaction left idle this long is ended by PostgreSQL (its locks, such as the change counter's, are released).
    pub idle_in_transaction_timeout_secs: u64,
    /// Most open change streams (`/v1/stream`) per account; more get 429.
    pub stream_max_per_account: u32,
    /// Most open change streams on this server; more get 503.
    pub stream_max_total: u32,
    /// Seconds between heartbeat comments on an open stream.
    pub stream_heartbeat_secs: u64,
    /// Seconds between checks that a stream's token or session is still valid (revoked, suspended: the stream ends).
    pub stream_recheck_secs: u64,
    /// Seconds between sweeps (expire leases that ran out, rescue dead runners' attempts).
    pub sweep_every_secs: u64,
    /// An open attempt whose heartbeat and whose runner's signs of life are all older than
    /// this is ended (`runner_gone`) and its task released by the sweeper. Loading refuses
    /// less than [`defaults::RESCUE_AFTER_MIN_SECS`]; only code (tests) can set less here.
    pub rescue_after_secs: u64,
    /// Length of a supervision lease (stage M3c): a take or a renew holds the task's review for
    /// this long (60-86400).
    pub supervise_lease_secs: u64,
    /// Longest one account holds a task's supervision from its take, renewals included
    /// (stage M3c; default 4 × `supervise_lease_secs`); afterwards it cannot renew, and cannot
    /// take the same task again for one lease length while others may.
    pub supervise_hold_max_secs: u64,
    /// A task decided by its issuer falls back to any lead once the issuer has shown no lead
    /// activity for this long (stage M3c). Loading refuses less than
    /// [`defaults::ORPHAN_AFTER_MIN_SECS`]; only code (tests) can set less here.
    pub orphan_after_secs: u64,
    /// Longest another account's runner holds one attempt of a task, from its claim (stage
    /// M4a); the sweeper then ends it as `hold_limit`. Loading accepts
    /// [`defaults::FOREIGN_HOLD_MAX_MIN_SECS`] and more; only code (tests) can set less here.
    pub foreign_hold_max_secs: u64,
    /// After the hold limit ended an account's attempt on a task, that account's runners may
    /// not take the task again for this long (stage M4a review fix; the issuer's own runners
    /// are never affected). 0-2592000.
    pub foreign_hold_cooldown_secs: u64,
    /// Stage M4b: an issuer account's daily token limit across all its tasks (UTC day; None: no
    /// limit). An admin's per-account override replaces it.
    pub issuer_daily_max_tokens: Option<i64>,
    /// Stage M4b: the same for the server-computed cost, in micro-dollars (None: no limit).
    pub issuer_daily_max_cost_micros: Option<i64>,
    /// Stage M4b: the most one foreign attempt on a task without a token budget adds to the
    /// issuer's daily ledger (a foreign runner's over-report must not use up the issuer's
    /// day). 1 or more; default 2,000,000.
    pub foreign_attempt_ledger_max_tokens: i64,
    /// Stage M4b: the operator's dated price table (file only; empty by default).
    pub prices: crate::budget::Prices,
    /// Days a change row is kept.
    pub change_retention_days: u64,
    /// Most change rows kept (older ones are removed by the cleanup).
    pub change_retention_count: u64,
    /// Most sign-ins started and not finished at once (all clients); more get 503.
    pub max_pending_logins: u32,
    /// Most device logins (`cosmea login`) waiting for approval at once (all clients); more
    /// get 503.
    pub max_device_requests: u32,
    /// … and from one requester address (an IPv6 /64).
    pub max_device_requests_per_address: u32,
    /// Requests per minute one signed-in browser session may make to the pages (counted per
    /// session, not per address).
    pub session_rate_per_minute: u32,
    pub github: Option<GithubConfig>,
    pub oidc: Vec<OidcConfig>,
    /// Stage M4c: the artifact store (`[artifacts]`); None: off (no `dir`).
    pub artifacts: Option<crate::artifacts::ArtifactsConfig>,
    /// Stage M4e: gravity score settings (`[gravity]`; defaults without it).
    pub gravity: crate::gravity::GravityConfig,
    /// Stage M4f: the automatic pause (`[pause]`; defaults without it).
    pub pause: crate::blocks::PauseConfig,
    /// Stage M4f: the score-based priority rules (`[priority]`; off without it).
    pub priority: crate::blocks::PriorityConfig,
    /// Step S-R1: the check round trip (`[checks]`; defaults without it).
    pub checks: crate::checks::ChecksConfig,
    /// Stage M4j (S-W2): the operator's additions to the public mail domains
    /// (`[accounts] public_mail_domains`; normalised, sorted, unique).
    pub public_mail_domains: Vec<String>,
    /// Where each setting came from, by TOML key.
    pub sources: Vec<(&'static str, Source)>,
    /// The TOML file that was read, if any.
    pub file: Option<String>,
}

/// Defaults sized for a server (the desktop store uses 5 connections and 5 s statements).
pub mod defaults {
    pub const POOL_MAX: u32 = 16;
    pub const POOL_MIN: u32 = 0;
    pub const CONNECT_TIMEOUT_SECS: u64 = 5;
    pub const STATEMENT_TIMEOUT_SECS: u64 = 15;
    pub const IDLE_TIMEOUT_SECS: u64 = 600;
    pub const MAX_LIFETIME_SECS: u64 = 1800;
    pub const REQUEST_TIMEOUT_SECS: u64 = 30;
    pub const BODY_LIMIT_BYTES: usize = 1024 * 1024;
    pub const SHUTDOWN_GRACE_SECS: u64 = 30;
    pub const HEADER_READ_TIMEOUT_SECS: u64 = 10;
    pub const MAX_CONNECTIONS: usize = 1024;
    pub const MAX_RUNNERS_PER_ACCOUNT: u32 = 20;
    pub const MIGRATE_LOCK_TIMEOUT_SECS: u64 = 60;
    pub const LOG: &str = "info";
    pub const SESSION_IDLE_SECS: u64 = 12 * 3600;
    pub const SESSION_ABSOLUTE_SECS: u64 = 7 * 24 * 3600;
    pub const AUTH_RATE_PER_MINUTE: u32 = 30;
    /// Board API requests per token or signed-in account.
    pub const BOARD_RATE_PER_MINUTE: u32 = 600;
    pub const BOARD_RATE_BURST: u32 = 120;
    pub const BOARD_ACCOUNT_WRITES_PER_MINUTE: u32 = 1200;
    pub const MAX_TEAMS_CREATED_PER_ACCOUNT: u32 = 50;
    pub const LOCK_TIMEOUT_SECS: u64 = 10;
    pub const IDLE_IN_TRANSACTION_TIMEOUT_SECS: u64 = 30;
    pub const STREAM_MAX_PER_ACCOUNT: u32 = 10;
    /// Each open stream holds one of `max_connections` (at most half of them may be streams).
    pub const STREAM_MAX_TOTAL: u32 = 400;
    pub const STREAM_HEARTBEAT_SECS: u64 = 20;
    pub const STREAM_RECHECK_SECS: u64 = 60;
    pub const SWEEP_EVERY_SECS: u64 = 10;
    pub const RESCUE_AFTER_SECS: u64 = 90;
    /// The least `rescue_after_secs` the configuration accepts (tests set the field directly).
    pub const RESCUE_AFTER_MIN_SECS: u64 = 60;
    pub const SUPERVISE_LEASE_SECS: u64 = 600;
    pub const ORPHAN_AFTER_SECS: u64 = 24 * 3600;
    /// The least `orphan_after_secs` the configuration accepts (tests set the field directly).
    pub const ORPHAN_AFTER_MIN_SECS: u64 = 3600;
    pub const ORPHAN_AFTER_MAX_SECS: u64 = 30 * 24 * 3600;
    /// Stage M4a: 2 h (the design's `maxLifetime`).
    pub const FOREIGN_HOLD_MAX_SECS: u64 = 2 * 3600;
    /// The least `foreign_hold_max_secs` the configuration accepts (tests set the field
    /// directly).
    pub const FOREIGN_HOLD_MAX_MIN_SECS: u64 = 300;
    pub const FOREIGN_HOLD_MAX_MAX_SECS: u64 = 7 * 24 * 3600;
    pub const FOREIGN_HOLD_COOLDOWN_SECS: u64 = 24 * 3600;
    /// Stage M4b: what one foreign attempt adds to the issuer's daily ledger at most (tokens),
    /// on a task without a token budget.
    pub const FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS: i64 = 2_000_000;
    pub const FOREIGN_HOLD_COOLDOWN_MAX_SECS: u64 = 30 * 24 * 3600;
    pub const CHANGE_RETENTION_DAYS: u64 = 7;
    pub const CHANGE_RETENTION_COUNT: u64 = 1_000_000;
    pub const MAX_PENDING_LOGINS: u32 = 10_000;
    pub const MAX_DEVICE_REQUESTS: u32 = 10_000;
    pub const MAX_DEVICE_REQUESTS_PER_ADDRESS: u32 = 10;
    pub const SESSION_RATE_PER_MINUTE: u32 = 300;
}

struct Resolver<'a> {
    env: &'a HashMap<String, String>,
    sources: Vec<(&'static str, Source)>,
}

impl Resolver<'_> {
    fn env(&self, key: &Key) -> Option<String> {
        self.env
            .get(key.env)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    /// Environment over file over default; `parse` turns the text into the value.
    fn get<T: Clone>(
        &mut self,
        key: &Key,
        file: Option<T>,
        default: Option<T>,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        let (value, source) = if let Some(raw) = self.env(key) {
            (
                Some(parse(&raw).map_err(|e| format!("{}: {e}", key.env))?),
                Source::Env,
            )
        } else if let Some(v) = file {
            (Some(v), Source::File)
        } else {
            (default, Source::Default)
        };
        if value.is_some() {
            self.sources.push((key.file, source));
        }
        Ok(value)
    }
}

fn parse_num<T: FromStr>(raw: &str) -> Result<T, String> {
    raw.parse::<T>()
        .map_err(|_| format!("not a whole number: {raw}"))
}

impl Config {
    /// Build the settings from the environment and the text of the TOML file (if any).
    /// Pure: no I/O, so it is unit-tested with made-up inputs.
    pub fn from_sources(
        env: &HashMap<String, String>,
        file_text: Option<&str>,
        file_name: Option<&str>,
    ) -> Result<Config, String> {
        let file = parse_file(file_text, file_name)?;
        let mut r = Resolver {
            env,
            sources: Vec::new(),
        };

        let listen = r
            .get(
                &LISTEN,
                file_parsed(&file.listen, parse_listen, LISTEN.file)?,
                Some(parse_listen(DEFAULT_LISTEN)?),
                parse_listen,
            )?
            .expect("default");
        let database_url = r
            .get(
                &DATABASE_URL,
                file.database_url
                    .as_deref()
                    .map(DatabaseUrl::parse)
                    .transpose()?,
                None,
                DatabaseUrl::parse,
            )?
            .ok_or_else(|| {
                format!(
                    "the database URL is required: set {} or `database_url` in the config file",
                    DATABASE_URL.env
                )
            })?;
        let schema = r
            .get(
                &SCHEMA,
                file.schema.clone(),
                Some(DEFAULT_SCHEMA.to_string()),
                |s| Ok(s.to_string()),
            )?
            .expect("default");
        board_store::config::check_schema_name(&schema)?;
        let pool_max = r
            .get(
                &POOL_MAX,
                file.pool_max,
                Some(defaults::POOL_MAX),
                parse_num,
            )?
            .expect("default");
        let pool_min = r
            .get(
                &POOL_MIN,
                file.pool_min,
                Some(defaults::POOL_MIN),
                parse_num,
            )?
            .expect("default");
        if pool_max == 0 {
            return Err("pool_max must be at least 1".into());
        }
        if pool_min > pool_max {
            return Err(format!(
                "pool_min ({pool_min}) is larger than pool_max ({pool_max})"
            ));
        }
        let mut secs = |key: &Key, file: Option<u64>, default: u64| -> Result<Duration, String> {
            let v = r
                .get(key, file, Some(default), parse_num)?
                .expect("default");
            if v == 0 {
                return Err(format!("{} must be at least 1 second", key.file));
            }
            Ok(Duration::from_secs(v))
        };
        let connect_timeout = secs(
            &CONNECT_TIMEOUT,
            file.connect_timeout_secs,
            defaults::CONNECT_TIMEOUT_SECS,
        )?;
        let statement_timeout = secs(
            &STATEMENT_TIMEOUT,
            file.statement_timeout_secs,
            defaults::STATEMENT_TIMEOUT_SECS,
        )?;
        let idle_timeout = secs(
            &IDLE_TIMEOUT,
            file.idle_timeout_secs,
            defaults::IDLE_TIMEOUT_SECS,
        )?;
        let max_lifetime = secs(
            &MAX_LIFETIME,
            file.max_lifetime_secs,
            defaults::MAX_LIFETIME_SECS,
        )?;
        let request_timeout = secs(
            &REQUEST_TIMEOUT,
            file.request_timeout_secs,
            defaults::REQUEST_TIMEOUT_SECS,
        )?;
        let shutdown_grace = secs(
            &SHUTDOWN_GRACE,
            file.shutdown_grace_secs,
            defaults::SHUTDOWN_GRACE_SECS,
        )?;
        let header_read_timeout = secs(
            &HEADER_READ_TIMEOUT,
            file.header_read_timeout_secs,
            defaults::HEADER_READ_TIMEOUT_SECS,
        )?;
        let migrate_lock_timeout = secs(
            &MIGRATE_LOCK_TIMEOUT,
            file.migrate_lock_timeout_secs,
            defaults::MIGRATE_LOCK_TIMEOUT_SECS,
        )?;
        let max_connections = r
            .get(
                &MAX_CONNECTIONS,
                file.max_connections,
                Some(defaults::MAX_CONNECTIONS),
                parse_num,
            )?
            .expect("default");
        if max_connections == 0 {
            return Err("max_connections must be at least 1".into());
        }
        let body_limit = r
            .get(
                &BODY_LIMIT,
                file.body_limit_bytes,
                Some(defaults::BODY_LIMIT_BYTES),
                parse_num,
            )?
            .expect("default");
        if body_limit == 0 {
            return Err("body_limit_bytes must be at least 1".into());
        }
        let min_client_version = r.get(
            &MIN_CLIENT_VERSION,
            file_parsed(
                &file.min_client_version,
                ClientVersion::from_str,
                MIN_CLIENT_VERSION.file,
            )?,
            None,
            ClientVersion::from_str,
        )?;
        let log = r
            .get(
                &LOG,
                file.log.clone(),
                Some(defaults::LOG.to_string()),
                |s| Ok(s.to_string()),
            )?
            .expect("default");
        let log_format = r
            .get(
                &LOG_FORMAT,
                file_parsed(&file.log_format, parse_log_format, LOG_FORMAT.file)?,
                Some(LogFormat::Text),
                parse_log_format,
            )?
            .expect("default");

        let max_runners_per_account = r
            .get(
                &MAX_RUNNERS_PER_ACCOUNT,
                file.max_runners_per_account,
                Some(defaults::MAX_RUNNERS_PER_ACCOUNT),
                parse_num,
            )?
            .expect("default");
        if max_runners_per_account == 0 {
            return Err("max_runners_per_account must be at least 1".into());
        }
        let mut list = |key: &Key,
                        file: &Option<Vec<String>>,
                        norm: fn(&str) -> Result<String, String>|
         -> Result<Vec<String>, String> {
            let from_file = file
                .as_ref()
                .map(|items| {
                    normalize_list(items.iter().map(String::as_str), norm)
                        .map_err(|e| format!("config file `{}`: {e}", key.file))
                })
                .transpose()?;
            Ok(r.get(key, from_file, Some(Vec::new()), |raw| {
                normalize_list(raw.split(','), norm)
            })?
            .expect("default"))
        };
        let membership = Rule {
            admin_emails: list(&ADMIN_EMAILS, &file.admin_emails, normalize_email)?,
            allowed_email_domains: list(
                &ALLOWED_EMAIL_DOMAINS,
                &file.allowed_email_domains,
                normalize_domain,
            )?,
            invited_emails: list(&INVITED_EMAILS, &file.invited_emails, normalize_email)?,
        };

        let public_url = r.get(
            &PUBLIC_URL,
            file_parsed(&file.public_url, PublicUrl::parse, PUBLIC_URL.file)?,
            None,
            PublicUrl::parse,
        )?;
        let mut secs = |key: &Key, file: Option<u64>, default: u64| -> Result<Duration, String> {
            let v = r
                .get(key, file, Some(default), parse_num)?
                .expect("default");
            if v == 0 {
                return Err(format!("{} must be at least 1 second", key.file));
            }
            Ok(Duration::from_secs(v))
        };
        let session_idle = secs(
            &SESSION_IDLE,
            file.session_idle_secs,
            defaults::SESSION_IDLE_SECS,
        )?;
        let session_absolute = secs(
            &SESSION_ABSOLUTE,
            file.session_absolute_secs,
            defaults::SESSION_ABSOLUTE_SECS,
        )?;
        if session_idle > session_absolute {
            return Err(format!(
                "session_idle_secs ({}) is longer than session_absolute_secs ({})",
                session_idle.as_secs(),
                session_absolute.as_secs()
            ));
        }
        let auth_rate_per_minute = r
            .get(
                &AUTH_RATE,
                file.auth_rate_per_minute,
                Some(defaults::AUTH_RATE_PER_MINUTE),
                parse_num,
            )?
            .expect("default");
        if auth_rate_per_minute == 0 {
            return Err("auth_rate_per_minute must be at least 1".into());
        }
        let board_rate_per_minute = r
            .get(
                &BOARD_RATE,
                file.board_rate_per_minute,
                Some(defaults::BOARD_RATE_PER_MINUTE),
                parse_num,
            )?
            .expect("default");
        if board_rate_per_minute == 0 {
            return Err("board_rate_per_minute must be at least 1".into());
        }
        let board_rate_burst = r
            .get(
                &BOARD_BURST,
                file.board_rate_burst,
                Some(defaults::BOARD_RATE_BURST),
                parse_num,
            )?
            .expect("default");
        if board_rate_burst == 0 {
            return Err("board_rate_burst must be at least 1".into());
        }
        let board_account_writes_per_minute = r
            .get(
                &BOARD_ACCOUNT_WRITES,
                file.board_account_writes_per_minute,
                Some(defaults::BOARD_ACCOUNT_WRITES_PER_MINUTE),
                parse_num,
            )?
            .expect("default");
        if board_account_writes_per_minute == 0 {
            return Err("board_account_writes_per_minute must be at least 1".into());
        }
        let max_teams_created_per_account = r
            .get(
                &MAX_TEAMS_CREATED,
                file.max_teams_created_per_account,
                Some(defaults::MAX_TEAMS_CREATED_PER_ACCOUNT),
                parse_num,
            )?
            .expect("default");
        let stream_max_per_account = r
            .get(
                &STREAM_PER_ACCOUNT,
                file.stream_max_per_account,
                Some(defaults::STREAM_MAX_PER_ACCOUNT),
                parse_num,
            )?
            .expect("default");
        if stream_max_per_account == 0 {
            return Err("stream_max_per_account must be at least 1".into());
        }
        // Unset: 400, or half of max_connections when that is smaller. Set: refused above half.
        let stream_max_total = r
            .get(&STREAM_TOTAL, file.stream_max_total, None, parse_num)?
            .unwrap_or_else(|| defaults::STREAM_MAX_TOTAL.min((max_connections / 2).max(1) as u32));
        if stream_max_total == 0 {
            return Err("stream_max_total must be at least 1".into());
        }
        let stream_heartbeat_secs = r
            .get(
                &STREAM_HEARTBEAT,
                file.stream_heartbeat_secs,
                Some(defaults::STREAM_HEARTBEAT_SECS),
                parse_num,
            )?
            .expect("default");
        if stream_heartbeat_secs == 0 {
            return Err("stream_heartbeat_secs must be at least 1".into());
        }
        let stream_recheck_secs = r
            .get(
                &STREAM_RECHECK,
                file.stream_recheck_secs,
                Some(defaults::STREAM_RECHECK_SECS),
                parse_num,
            )?
            .expect("default");
        if stream_recheck_secs == 0 {
            return Err("stream_recheck_secs must be at least 1".into());
        }
        let sweep_every_secs = r
            .get(
                &SWEEP_EVERY,
                file.sweep_every_secs,
                Some(defaults::SWEEP_EVERY_SECS),
                parse_num,
            )?
            .expect("default");
        if !(1..=3600).contains(&sweep_every_secs) {
            return Err("sweep_every_secs must be 1-3600".into());
        }
        let rescue_after_secs = r
            .get(
                &RESCUE_AFTER,
                file.rescue_after_secs,
                Some(defaults::RESCUE_AFTER_SECS),
                parse_num,
            )?
            .expect("default");
        // Below a minute the sweeper would take live runners for gone: a runner reports
        // presence every 30 s or so and its token's last use is written once a minute.
        if !(defaults::RESCUE_AFTER_MIN_SECS..=86_400).contains(&rescue_after_secs) {
            return Err(format!(
                "rescue_after_secs must be {}-86400",
                defaults::RESCUE_AFTER_MIN_SECS
            ));
        }
        let supervise_lease_secs = r
            .get(
                &SUPERVISE_LEASE,
                file.supervise_lease_secs,
                Some(defaults::SUPERVISE_LEASE_SECS),
                parse_num,
            )?
            .expect("default");
        if !(60..=86_400).contains(&supervise_lease_secs) {
            return Err("supervise_lease_secs must be 60-86400".into());
        }
        let supervise_hold_max_secs = r
            .get(
                &SUPERVISE_HOLD_MAX,
                file.supervise_hold_max_secs,
                Some(4 * supervise_lease_secs),
                parse_num,
            )?
            .expect("default");
        if !(supervise_lease_secs..=7 * 86_400).contains(&supervise_hold_max_secs) {
            return Err(
                "supervise_hold_max_secs must be at least supervise_lease_secs and at most 604800"
                    .into(),
            );
        }
        let orphan_after_secs = r
            .get(
                &ORPHAN_AFTER,
                file.orphan_after_secs,
                Some(defaults::ORPHAN_AFTER_SECS),
                parse_num,
            )?
            .expect("default");
        // Below an hour a lead that is only away from its desk would lose its tasks' decisions.
        if !(defaults::ORPHAN_AFTER_MIN_SECS..=defaults::ORPHAN_AFTER_MAX_SECS)
            .contains(&orphan_after_secs)
        {
            return Err(format!(
                "orphan_after_secs must be {}-{}",
                defaults::ORPHAN_AFTER_MIN_SECS,
                defaults::ORPHAN_AFTER_MAX_SECS
            ));
        }
        let foreign_hold_max_secs = r
            .get(
                &FOREIGN_HOLD_MAX,
                file.foreign_hold_max_secs,
                Some(defaults::FOREIGN_HOLD_MAX_SECS),
                parse_num,
            )?
            .expect("default");
        if !(defaults::FOREIGN_HOLD_MAX_MIN_SECS..=defaults::FOREIGN_HOLD_MAX_MAX_SECS)
            .contains(&foreign_hold_max_secs)
        {
            return Err(format!(
                "foreign_hold_max_secs must be {}-{}",
                defaults::FOREIGN_HOLD_MAX_MIN_SECS,
                defaults::FOREIGN_HOLD_MAX_MAX_SECS
            ));
        }
        let foreign_hold_cooldown_secs = r
            .get(
                &FOREIGN_HOLD_COOLDOWN,
                file.foreign_hold_cooldown_secs,
                Some(defaults::FOREIGN_HOLD_COOLDOWN_SECS),
                parse_num,
            )?
            .expect("default");
        if foreign_hold_cooldown_secs > defaults::FOREIGN_HOLD_COOLDOWN_MAX_SECS {
            return Err(format!(
                "foreign_hold_cooldown_secs must be 0-{}",
                defaults::FOREIGN_HOLD_COOLDOWN_MAX_SECS
            ));
        }
        let issuer_daily_max_tokens = r.get(
            &ISSUER_DAILY_MAX_TOKENS,
            file.issuer_daily_max_tokens,
            None,
            parse_num,
        )?;
        if issuer_daily_max_tokens
            .is_some_and(|t| !(1..=crate::budget::MAX_DAILY_TOKENS).contains(&t))
        {
            return Err(format!(
                "issuer_daily_max_tokens must be 1-{}",
                crate::budget::MAX_DAILY_TOKENS
            ));
        }
        let issuer_daily_max_cost_micros = r
            .get(
                &ISSUER_DAILY_MAX_COST_USD,
                file.issuer_daily_max_cost_usd,
                None,
                |raw| {
                    raw.parse::<f64>()
                        .map_err(|_| format!("not a number: {raw}"))
                },
            )?
            .map(|usd| crate::budget::usd_to_micros("issuer_daily_max_cost_usd", usd))
            .transpose()?;
        if issuer_daily_max_cost_micros == Some(0) {
            return Err("issuer_daily_max_cost_usd must be more than 0".into());
        }
        let foreign_attempt_ledger_max_tokens = r
            .get(
                &FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS,
                file.foreign_attempt_ledger_max_tokens,
                Some(defaults::FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS),
                parse_num,
            )?
            .expect("default");
        if !(1..=crate::budget::MAX_DAILY_TOKENS).contains(&foreign_attempt_ledger_max_tokens) {
            return Err(format!(
                "foreign_attempt_ledger_max_tokens must be 1-{}",
                crate::budget::MAX_DAILY_TOKENS
            ));
        }
        let prices = price_table(file.prices_as_of.as_deref(), file.prices.as_ref())?;
        let change_retention_days = r
            .get(
                &CHANGE_RETENTION_DAYS,
                file.change_retention_days,
                Some(defaults::CHANGE_RETENTION_DAYS),
                parse_num,
            )?
            .expect("default");
        if change_retention_days == 0 {
            return Err("change_retention_days must be at least 1".into());
        }
        let change_retention_count = r
            .get(
                &CHANGE_RETENTION_COUNT,
                file.change_retention_count,
                Some(defaults::CHANGE_RETENTION_COUNT),
                parse_num,
            )?
            .expect("default");
        if change_retention_count == 0 {
            return Err("change_retention_count must be at least 1".into());
        }
        let lock_timeout_secs = r
            .get(
                &LOCK_TIMEOUT,
                file.lock_timeout_secs,
                Some(defaults::LOCK_TIMEOUT_SECS),
                parse_num,
            )?
            .expect("default");
        if lock_timeout_secs == 0 {
            return Err("lock_timeout_secs must be at least 1".into());
        }
        // Stage M3e: a lock wait must end as `lock_timeout` (busy, or `in_progress` for an
        // Idempotency-Key) before the statement timeout ends it as an internal error.
        if Duration::from_secs(lock_timeout_secs) >= statement_timeout {
            return Err(format!(
                "lock_timeout_secs ({lock_timeout_secs}) must be below statement_timeout_secs ({})",
                statement_timeout.as_secs()
            ));
        }
        let idle_in_transaction_timeout_secs = r
            .get(
                &IDLE_IN_TX_TIMEOUT,
                file.idle_in_transaction_timeout_secs,
                Some(defaults::IDLE_IN_TRANSACTION_TIMEOUT_SECS),
                parse_num,
            )?
            .expect("default");
        if idle_in_transaction_timeout_secs == 0 {
            return Err("idle_in_transaction_timeout_secs must be at least 1".into());
        }
        if stream_max_total as usize > max_connections / 2 {
            return Err(format!(
                "stream_max_total ({stream_max_total}) must be at most half of max_connections ({max_connections}): every open stream holds a connection"
            ));
        }
        for (name, v) in [
            ("stream_heartbeat_secs", stream_heartbeat_secs),
            ("stream_recheck_secs", stream_recheck_secs),
        ] {
            if v > 60 {
                return Err(format!("{name} must be at most 60"));
            }
        }
        let max_pending_logins = r
            .get(
                &MAX_PENDING_LOGINS,
                file.max_pending_logins,
                Some(defaults::MAX_PENDING_LOGINS),
                parse_num,
            )?
            .expect("default");
        if max_pending_logins == 0 {
            return Err("max_pending_logins must be at least 1".into());
        }
        let max_device_requests = r
            .get(
                &MAX_DEVICE_REQUESTS,
                file.max_device_requests,
                Some(defaults::MAX_DEVICE_REQUESTS),
                parse_num,
            )?
            .expect("default");
        if max_device_requests == 0 {
            return Err("max_device_requests must be at least 1".into());
        }
        let max_device_requests_per_address = r
            .get(
                &MAX_DEVICE_PER_ADDRESS,
                file.max_device_requests_per_address,
                Some(defaults::MAX_DEVICE_REQUESTS_PER_ADDRESS),
                parse_num,
            )?
            .expect("default");
        if max_device_requests_per_address == 0 {
            return Err("max_device_requests_per_address must be at least 1".into());
        }
        let session_rate_per_minute = r
            .get(
                &SESSION_RATE,
                file.session_rate_per_minute,
                Some(defaults::SESSION_RATE_PER_MINUTE),
                parse_num,
            )?
            .expect("default");
        if session_rate_per_minute == 0 {
            return Err("session_rate_per_minute must be at least 1".into());
        }
        let proxies_file = file
            .trusted_proxies
            .as_ref()
            .map(|items| {
                parse_proxies(items.iter().map(String::as_str))
                    .map_err(|e| format!("config file `{}`: {e}", TRUSTED_PROXIES.file))
            })
            .transpose()?;
        let trusted_proxies = r
            .get(&TRUSTED_PROXIES, proxies_file, Some(Vec::new()), |raw| {
                parse_proxies(raw.split(','))
            })?
            .expect("default");

        let github = github_config(env, file.github.as_ref())?;
        if github.is_some() {
            let src = if env_value(env, GITHUB_CLIENT_ID).is_some() {
                Source::Env
            } else {
                Source::File
            };
            r.sources.push(("github", src));
        }
        let oidc = oidc_config(env, file.oidc.as_deref().unwrap_or(&[]))?;
        let artifacts = artifacts_config(file.artifacts.as_ref())?;
        if artifacts.is_some() {
            r.sources.push(("artifacts", Source::File));
        }
        let gravity = gravity_config(file.gravity.as_ref())?;
        if file.gravity.is_some() {
            r.sources.push(("gravity", Source::File));
        }
        let pause = pause_config(file.pause.as_ref())?;
        if file.pause.is_some() {
            r.sources.push(("pause", Source::File));
        }
        let priority = priority_config(file.priority.as_ref())?;
        if file.priority.is_some() {
            r.sources.push(("priority", Source::File));
        }
        let checks = checks_config(file.checks.as_ref())?;
        if file.checks.is_some() {
            r.sources.push(("checks", Source::File));
        }
        let public_mail_domains = public_mail_domains(file.accounts.as_ref())?;
        if file.accounts.is_some() {
            r.sources.push(("accounts", Source::File));
        }
        if (github.is_some() || !oidc.is_empty()) && public_url.is_none() {
            return Err(format!(
                "a sign-in provider is configured, so the server's external URL is required: set {} or `public_url` (like https://board.example.com)",
                PUBLIC_URL.env
            ));
        }

        Ok(Config {
            listen,
            database_url,
            schema,
            pool_max,
            pool_min,
            connect_timeout,
            statement_timeout,
            idle_timeout,
            max_lifetime,
            request_timeout,
            body_limit,
            min_client_version,
            shutdown_grace,
            header_read_timeout,
            max_connections,
            migrate_lock_timeout,
            log,
            log_format,
            max_runners_per_account,
            membership,
            public_url,
            session_idle,
            session_absolute,
            trusted_proxies,
            auth_rate_per_minute,
            board_rate_per_minute,
            board_rate_burst,
            board_account_writes_per_minute,
            max_teams_created_per_account,
            lock_timeout_secs,
            idle_in_transaction_timeout_secs,
            stream_max_per_account,
            stream_max_total,
            stream_heartbeat_secs,
            stream_recheck_secs,
            sweep_every_secs,
            rescue_after_secs,
            supervise_lease_secs,
            supervise_hold_max_secs,
            orphan_after_secs,
            foreign_hold_max_secs,
            foreign_hold_cooldown_secs,
            issuer_daily_max_tokens,
            issuer_daily_max_cost_micros,
            foreign_attempt_ledger_max_tokens,
            prices,
            change_retention_days,
            change_retention_count,
            max_pending_logins,
            max_device_requests,
            max_device_requests_per_address,
            session_rate_per_minute,
            github,
            oidc,
            artifacts,
            gravity,
            pause,
            priority,
            checks,
            public_mail_domains,
            sources: r.sources,
            file: file_name.map(str::to_string),
        })
    }

    /// Read `BARYCENTER_CONFIG` (if set) and the process environment.
    pub async fn load() -> Result<Config, String> {
        let (env, text, file_name) = read_sources().await?;
        Config::from_sources(&env, text.as_deref(), file_name.as_deref())
    }

    /// Only the listen address (environment over file over default), for `health-check`,
    /// which must work without the database URL.
    pub fn listen_from_sources(
        env: &HashMap<String, String>,
        file_text: Option<&str>,
        file_name: Option<&str>,
    ) -> Result<SocketAddr, String> {
        let file = parse_file(file_text, file_name)?;
        let mut r = Resolver {
            env,
            sources: Vec::new(),
        };
        Ok(r.get(
            &LISTEN,
            file_parsed(&file.listen, parse_listen, LISTEN.file)?,
            Some(parse_listen(DEFAULT_LISTEN)?),
            parse_listen,
        )?
        .expect("default"))
    }

    pub async fn load_listen() -> Result<SocketAddr, String> {
        let (env, text, file_name) = read_sources().await?;
        Config::listen_from_sources(&env, text.as_deref(), file_name.as_deref())
    }

    pub fn source(&self, file_key: &str) -> Source {
        self.sources
            .iter()
            .find(|(k, _)| *k == file_key)
            .map(|(_, s)| *s)
            .unwrap_or(Source::Default)
    }

    /// Stage M4b: a cost limit is set while the price table is empty, so every cost is unknown
    /// and the limit can never be reached (logged at startup).
    pub fn price_warning(&self) -> Option<String> {
        (self.issuer_daily_max_cost_micros.is_some() && self.prices.models.is_empty()).then(|| {
            "issuer_daily_max_cost_usd is set but the price table is empty: every cost is unknown, so the cost limit is never reached (set [prices] or a token limit)".to_string()
        })
    }

    /// The effective settings as `barycenter config check` prints them (secrets redacted).
    pub fn describe(&self) -> String {
        let fmt_log = match self.log_format {
            LogFormat::Text => "text",
            LogFormat::Json => "json",
        };
        let rows: Vec<(&str, &str, String)> = vec![
            (LISTEN.file, LISTEN.env, self.listen.to_string()),
            (
                DATABASE_URL.file,
                DATABASE_URL.env,
                self.database_url.to_string(),
            ),
            (SCHEMA.file, SCHEMA.env, self.schema.clone()),
            (POOL_MAX.file, POOL_MAX.env, self.pool_max.to_string()),
            (POOL_MIN.file, POOL_MIN.env, self.pool_min.to_string()),
            (
                CONNECT_TIMEOUT.file,
                CONNECT_TIMEOUT.env,
                self.connect_timeout.as_secs().to_string(),
            ),
            (
                STATEMENT_TIMEOUT.file,
                STATEMENT_TIMEOUT.env,
                self.statement_timeout.as_secs().to_string(),
            ),
            (
                IDLE_TIMEOUT.file,
                IDLE_TIMEOUT.env,
                self.idle_timeout.as_secs().to_string(),
            ),
            (
                MAX_LIFETIME.file,
                MAX_LIFETIME.env,
                self.max_lifetime.as_secs().to_string(),
            ),
            (
                REQUEST_TIMEOUT.file,
                REQUEST_TIMEOUT.env,
                self.request_timeout.as_secs().to_string(),
            ),
            (BODY_LIMIT.file, BODY_LIMIT.env, self.body_limit.to_string()),
            (
                MIN_CLIENT_VERSION.file,
                MIN_CLIENT_VERSION.env,
                self.min_client_version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "(none)".into()),
            ),
            (
                SHUTDOWN_GRACE.file,
                SHUTDOWN_GRACE.env,
                self.shutdown_grace.as_secs().to_string(),
            ),
            (
                HEADER_READ_TIMEOUT.file,
                HEADER_READ_TIMEOUT.env,
                self.header_read_timeout.as_secs().to_string(),
            ),
            (
                MAX_CONNECTIONS.file,
                MAX_CONNECTIONS.env,
                self.max_connections.to_string(),
            ),
            (
                MIGRATE_LOCK_TIMEOUT.file,
                MIGRATE_LOCK_TIMEOUT.env,
                self.migrate_lock_timeout.as_secs().to_string(),
            ),
            (LOG.file, LOG.env, self.log.clone()),
            (LOG_FORMAT.file, LOG_FORMAT.env, fmt_log.to_string()),
            (
                MAX_RUNNERS_PER_ACCOUNT.file,
                MAX_RUNNERS_PER_ACCOUNT.env,
                self.max_runners_per_account.to_string(),
            ),
            (
                ADMIN_EMAILS.file,
                ADMIN_EMAILS.env,
                show_list(self.membership.admin_emails.iter().map(|e| mask_email(e))),
            ),
            (
                ALLOWED_EMAIL_DOMAINS.file,
                ALLOWED_EMAIL_DOMAINS.env,
                show_list(self.membership.allowed_email_domains.iter().cloned()),
            ),
            (
                INVITED_EMAILS.file,
                INVITED_EMAILS.env,
                show_list(self.membership.invited_emails.iter().map(|e| mask_email(e))),
            ),
            (
                PUBLIC_URL.file,
                PUBLIC_URL.env,
                self.public_url
                    .as_ref()
                    .map(|u| u.origin.clone())
                    .unwrap_or_else(|| "(none)".into()),
            ),
            (
                SESSION_IDLE.file,
                SESSION_IDLE.env,
                self.session_idle.as_secs().to_string(),
            ),
            (
                SESSION_ABSOLUTE.file,
                SESSION_ABSOLUTE.env,
                self.session_absolute.as_secs().to_string(),
            ),
            (
                TRUSTED_PROXIES.file,
                TRUSTED_PROXIES.env,
                show_list(self.trusted_proxies.iter().map(|n| n.to_string())),
            ),
            (
                AUTH_RATE.file,
                AUTH_RATE.env,
                self.auth_rate_per_minute.to_string(),
            ),
            (
                BOARD_RATE.file,
                BOARD_RATE.env,
                self.board_rate_per_minute.to_string(),
            ),
            (
                BOARD_BURST.file,
                BOARD_BURST.env,
                self.board_rate_burst.to_string(),
            ),
            (
                BOARD_ACCOUNT_WRITES.file,
                BOARD_ACCOUNT_WRITES.env,
                self.board_account_writes_per_minute.to_string(),
            ),
            (
                MAX_TEAMS_CREATED.file,
                MAX_TEAMS_CREATED.env,
                self.max_teams_created_per_account.to_string(),
            ),
            (
                LOCK_TIMEOUT.file,
                LOCK_TIMEOUT.env,
                self.lock_timeout_secs.to_string(),
            ),
            (
                IDLE_IN_TX_TIMEOUT.file,
                IDLE_IN_TX_TIMEOUT.env,
                self.idle_in_transaction_timeout_secs.to_string(),
            ),
            (
                STREAM_PER_ACCOUNT.file,
                STREAM_PER_ACCOUNT.env,
                self.stream_max_per_account.to_string(),
            ),
            (
                STREAM_TOTAL.file,
                STREAM_TOTAL.env,
                self.stream_max_total.to_string(),
            ),
            (
                STREAM_HEARTBEAT.file,
                STREAM_HEARTBEAT.env,
                self.stream_heartbeat_secs.to_string(),
            ),
            (
                STREAM_RECHECK.file,
                STREAM_RECHECK.env,
                self.stream_recheck_secs.to_string(),
            ),
            (
                SWEEP_EVERY.file,
                SWEEP_EVERY.env,
                self.sweep_every_secs.to_string(),
            ),
            (
                RESCUE_AFTER.file,
                RESCUE_AFTER.env,
                self.rescue_after_secs.to_string(),
            ),
            (
                SUPERVISE_LEASE.file,
                SUPERVISE_LEASE.env,
                self.supervise_lease_secs.to_string(),
            ),
            (
                SUPERVISE_HOLD_MAX.file,
                SUPERVISE_HOLD_MAX.env,
                self.supervise_hold_max_secs.to_string(),
            ),
            (
                ORPHAN_AFTER.file,
                ORPHAN_AFTER.env,
                self.orphan_after_secs.to_string(),
            ),
            (
                FOREIGN_HOLD_MAX.file,
                FOREIGN_HOLD_MAX.env,
                self.foreign_hold_max_secs.to_string(),
            ),
            (
                FOREIGN_HOLD_COOLDOWN.file,
                FOREIGN_HOLD_COOLDOWN.env,
                self.foreign_hold_cooldown_secs.to_string(),
            ),
            (
                ISSUER_DAILY_MAX_TOKENS.file,
                ISSUER_DAILY_MAX_TOKENS.env,
                self.issuer_daily_max_tokens
                    .map_or("none".into(), |t| t.to_string()),
            ),
            (
                ISSUER_DAILY_MAX_COST_USD.file,
                ISSUER_DAILY_MAX_COST_USD.env,
                self.issuer_daily_max_cost_micros
                    .map_or("none".into(), |m| {
                        crate::budget::micros_to_usd(m).to_string()
                    }),
            ),
            (
                FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS.file,
                FOREIGN_ATTEMPT_LEDGER_MAX_TOKENS.env,
                self.foreign_attempt_ledger_max_tokens.to_string(),
            ),
            (
                "prices",
                "(file only)",
                format!(
                    "{} models, as of {}",
                    self.prices.models.len(),
                    self.prices
                        .as_of
                        .map_or("none recorded".into(), |d| d.to_string())
                ),
            ),
            (
                CHANGE_RETENTION_DAYS.file,
                CHANGE_RETENTION_DAYS.env,
                self.change_retention_days.to_string(),
            ),
            (
                CHANGE_RETENTION_COUNT.file,
                CHANGE_RETENTION_COUNT.env,
                self.change_retention_count.to_string(),
            ),
            (
                MAX_PENDING_LOGINS.file,
                MAX_PENDING_LOGINS.env,
                self.max_pending_logins.to_string(),
            ),
            (
                MAX_DEVICE_REQUESTS.file,
                MAX_DEVICE_REQUESTS.env,
                self.max_device_requests.to_string(),
            ),
            (
                MAX_DEVICE_PER_ADDRESS.file,
                MAX_DEVICE_PER_ADDRESS.env,
                self.max_device_requests_per_address.to_string(),
            ),
            (
                SESSION_RATE.file,
                SESSION_RATE.env,
                self.session_rate_per_minute.to_string(),
            ),
        ];
        let mut out = format!(
            "config file: {}\n",
            self.file
                .as_deref()
                .unwrap_or("(none; set BARYCENTER_CONFIG to use one)")
        );
        for (key, env, value) in rows {
            out.push_str(&format!(
                "{key:<24} = {value:<44} [{}; {env}]\n",
                self.source(key)
            ));
        }
        let g = &self.gravity;
        out.push_str(&format!(
            "gravity: approve_points {}, reject_points {}, failure_points {}, expired_points {}, discard_points {}, half_life_days {}, pair_window_days {}, probation_tasks {}, min_events {}, horizon_days {}, max_events {}\n",
            g.approve_points, g.reject_points, g.failure_points, g.expired_points, g.discard_points,
            g.half_life_days, g.pair_window_days, g.probation_tasks, g.min_events, g.horizon_days, g.max_events
        ));
        out.push_str(&format!(
            "pause: failures {}, pause_secs {}\n",
            self.pause.failures, self.pause.pause_secs
        ));
        out.push_str(&format!(
            "accounts: public_mail_domains {} built in + {} added\n",
            crate::company::PUBLIC_MAIL_DOMAINS.len(),
            self.public_mail_domains.len()
        ));
        out.push_str(&format!(
            "checks: check_wait_secs {}, run_secs {}, issuer_open_max {}, pair_open_max {}, pair_daily_max {}\n",
            self.checks.wait.as_secs(),
            self.checks.run.as_secs(),
            self.checks.issuer_open_max,
            self.checks.pair_open_max,
            self.checks.pair_daily_max
        ));
        let p = &self.priority;
        out.push_str(&format!(
            "priority: enabled {}, window_secs {}, window_min_points {}, probation_max_tokens {}, cache_secs {}\n",
            p.enabled, p.window_secs, p.window_min_points, p.probation_max_tokens, p.cache_secs
        ));
        match &self.artifacts {
            Some(a) => out.push_str(&format!(
                "artifacts: dir {}, max_bytes {}, max_total_bytes {}, keep_days {}, max_checkpoints_per_attempt {}, runner_daily_bytes {}, runner_daily_uploads {}, request_timeout_secs {}, cleanup_every_secs {}, account_max_bytes {}, idle_timeout_secs {}, init_if_empty {}\n",
                a.dir.display(), a.max_bytes, a.max_total_bytes, a.keep_days, a.max_checkpoints_per_attempt,
                a.runner_daily_bytes, a.runner_daily_uploads, a.request_timeout.as_secs(), a.cleanup_every.as_secs(),
                a.account_max_bytes, a.idle_timeout.as_secs(), a.init_if_empty
            )),
            None => out.push_str("artifacts: off (no [artifacts] dir; workspace bundle is refused)\n"),
        }
        match &self.github {
            Some(g) => out.push_str(&format!(
                "sign-in github: client_id {}, client_secret {}, authorize {}, token {}, api {}, trust_email_for {}\n",
                g.client_id, g.client_secret, g.authorize_url, g.token_url, g.api_url, show_trust(g.trust)
            )),
            None => out.push_str("sign-in github: off (no [github] client id and secret)\n"),
        }
        for o in &self.oidc {
            out.push_str(&format!(
                "sign-in oidc {} ({}): issuer {}, client_id {}, client_secret {}, trust_email_for {}{}\n",
                o.id,
                o.display_name,
                o.issuer,
                o.client_id,
                o.client_secret,
                show_trust(o.trust),
                o.hd.as_deref()
                    .map(|d| format!(", hd {d}"))
                    .unwrap_or_default()
            ));
        }
        if let Some(u) = &self.public_url {
            if self.github.is_some() || !self.oidc.is_empty() {
                out.push_str(&format!(
                    "redirect URIs to register: {}\n",
                    self.redirect_uris(u).join(", ")
                ));
            }
        }
        if self.membership.admin_emails.is_empty() {
            out.push_str("note: admin_emails is empty, so no account becomes admin; `barycenter account create` makes members only\n");
        }
        if self.membership.admits_nobody() {
            out.push_str("note: the membership rule admits nobody (no allowed_email_domains, invited_emails or admin_emails); sign-in will refuse everyone\n");
        }
        out
    }
}

impl Config {
    /// `{public_url}/auth/{id}/callback` for every configured provider.
    pub fn redirect_uris(&self, u: &PublicUrl) -> Vec<String> {
        self.github
            .iter()
            .map(|_| GITHUB_ID.to_string())
            .chain(self.oidc.iter().map(|o| o.id.clone()))
            .map(|id| u.join(&format!("/auth/{id}/callback")))
            .collect()
    }
}

/// Lower-case letters, digits and `-`, 1-32, starting with a letter; not `local-cli`.
pub fn check_provider_id(id: &str) -> Result<(), String> {
    let ok = (1..=32).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        return Err(format!(
            "provider id {id:?}: 1-32 lower-case letters, digits and -, starting with a letter"
        ));
    }
    if id == crate::accounts::PROVIDER_LOCAL_CLI {
        return Err(format!("provider id {id} is reserved"));
    }
    Ok(())
}

fn env_value(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// GitHub is on when a client id and a secret are set (file or environment).
fn github_config(
    env: &HashMap<String, String>,
    file: Option<&GithubFile>,
) -> Result<Option<GithubConfig>, String> {
    let empty = GithubFile::default();
    let f = file.unwrap_or(&empty);
    let id = env_value(env, GITHUB_CLIENT_ID).or_else(|| f.client_id.clone());
    let secret = env_value(env, GITHUB_CLIENT_SECRET).or_else(|| f.client_secret.clone());
    let (id, secret) = match (id, secret) {
        (None, None) => {
            if f.authorize_url.is_some() || f.token_url.is_some() || f.api_url.is_some() {
                return Err("[github] has endpoint URLs but no client_id and client_secret".into());
            }
            return Ok(None);
        }
        (Some(i), Some(s)) if !i.trim().is_empty() && !s.trim().is_empty() => {
            (i.trim().to_string(), s.trim().to_string())
        }
        _ => {
            return Err(format!(
                "GitHub sign-in needs both a client id and a client secret ([github] client_id / client_secret, or {GITHUB_CLIENT_ID} / {GITHUB_CLIENT_SECRET})"
            ))
        }
    };
    let url = |v: &Option<String>, default: &str, key: &str| {
        check_provider_url(v.as_deref().unwrap_or(default), &format!("[github] {key}"))
    };
    Ok(Some(GithubConfig {
        client_id: id,
        client_secret: Secret(secret),
        authorize_url: url(&f.authorize_url, GITHUB_AUTHORIZE_URL, "authorize_url")?,
        token_url: url(&f.token_url, GITHUB_TOKEN_URL, "token_url")?,
        api_url: url(&f.api_url, GITHUB_API_URL, "api_url")?,
        trust: parse_trust(f.trust_email_for.as_ref(), "[github]")?,
    }))
}

/// A GitHub subject is the numeric user id (never the login, which can be renamed and reused).
pub fn check_github_subject(subject: &str) -> Result<(), String> {
    if subject.is_empty() || subject.len() > 20 || !subject.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "a GitHub subject is the numeric user id (https://api.github.com/users/<login> → id), not {subject:?}"
        ));
    }
    Ok(())
}

/// `BARYCENTER_OIDC_<ID>_CLIENT_SECRET` for provider `id`.
pub fn oidc_secret_env(id: &str) -> String {
    format!(
        "BARYCENTER_OIDC_{}_CLIENT_SECRET",
        id.to_ascii_uppercase().replace('-', "_")
    )
}

fn oidc_config(
    env: &HashMap<String, String>,
    file: &[OidcFile],
) -> Result<Vec<OidcConfig>, String> {
    let mut out: Vec<OidcConfig> = Vec::new();
    for f in file {
        let id = f.id.trim().to_string();
        check_provider_id(&id).map_err(|e| format!("[[oidc]] {e}"))?;
        if id == GITHUB_ID {
            return Err("[[oidc]] provider id github is reserved for [github]".into());
        }
        if out.iter().any(|o| o.id == id) {
            return Err(format!("[[oidc]] provider id {id} appears twice"));
        }
        let what = format!("[[oidc]] {id}");
        let issuer = f.issuer.trim().to_string();
        check_provider_url(&issuer, &format!("{what} issuer"))?;
        if issuer.contains('?') {
            return Err(format!("{what} issuer must not have a query"));
        }
        let client_id = f.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err(format!("{what} needs a client_id"));
        }
        let secret = env_value(env, &oidc_secret_env(&id))
            .or_else(|| f.client_secret.as_ref().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "{what} needs a client secret: client_secret in the file or {}",
                    oidc_secret_env(&id)
                )
            })?;
        let hd =
            f.hd.as_deref()
                .map(normalize_domain)
                .transpose()
                .map_err(|e| format!("{what} hd: {e}"))?;
        let display_name = f
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        if display_name.chars().count() > 64 || display_name.chars().any(char::is_control) {
            return Err(format!("{what} display_name: at most 64 characters"));
        }
        out.push(OidcConfig {
            id,
            display_name,
            issuer,
            client_id,
            client_secret: Secret(secret),
            hd,
            trust: parse_trust(f.trust_email_for.as_ref(), &what)?,
        });
    }
    Ok(out)
}

/// Addresses (`192.0.2.10`) and CIDR blocks (`10.0.0.0/8`, `fd00::/8`).
fn parse_proxies<'a>(items: impl Iterator<Item = &'a str>) -> Result<Vec<ipnet::IpNet>, String> {
    let mut out = Vec::new();
    for item in items.map(str::trim).filter(|s| !s.is_empty()) {
        let net = if item.contains('/') {
            item.parse::<ipnet::IpNet>()
                .map_err(|_| format!("not an address or CIDR block: {item}"))?
        } else {
            ipnet::IpNet::from(
                item.parse::<std::net::IpAddr>()
                    .map_err(|_| format!("not an address or CIDR block: {item}"))?,
            )
        };
        if !out.contains(&net) {
            out.push(net);
        }
    }
    Ok(out)
}

type Sources = (HashMap<String, String>, Option<String>, Option<String>);

/// The `BARYCENTER_*` environment and the text of the file `BARYCENTER_CONFIG` names.
async fn read_sources() -> Result<Sources, String> {
    let env: HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| k.starts_with("BARYCENTER_"))
        .collect();
    let file_name = env
        .get(CONFIG_ENV)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let text = match &file_name {
        Some(path) => Some(
            tokio::fs::read_to_string(path)
                .await
                .map_err(|e| format!("cannot read config file {path}: {e}"))?,
        ),
        None => None,
    };
    Ok((env, text, file_name))
}

/// Stage M4b: the `[prices]` table and its `prices_as_of` date (required with any price).
fn price_table(
    as_of: Option<&str>,
    table: Option<&std::collections::BTreeMap<String, PriceFile>>,
) -> Result<crate::budget::Prices, String> {
    use crate::budget::{usd_to_micros, Price, Prices};
    let as_of = as_of
        .map(|d| {
            chrono::NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d")
                .map_err(|_| format!("prices_as_of must be a date YYYY-MM-DD: {d}"))
        })
        .transpose()?;
    let mut out = Prices {
        as_of,
        models: Default::default(),
    };
    let Some(table) = table.filter(|t| !t.is_empty()) else {
        return Ok(out);
    };
    if out.as_of.is_none() {
        return Err("prices need prices_as_of (the date the prices were read, YYYY-MM-DD)".into());
    }
    if table.len() > 256 {
        return Err("prices: at most 256 models".into());
    }
    for (model, p) in table {
        let ok = (1..=128).contains(&model.len())
            && model.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'[' | b']')
            });
        if !ok {
            return Err(format!(
                "prices: model name {:?} must be 1-128 of A-Z a-z 0-9 . _ - : / @ [ ]",
                model.chars().take(40).collect::<String>()
            ));
        }
        let f = |k: &str, v: f64| usd_to_micros(&format!("prices.{model}.{k}"), v);
        out.models.insert(
            model.clone(),
            Price {
                input: f("input", p.input)?,
                output: f("output", p.output)?,
                cache_read: f("cache_read", p.cache_read)?,
                cache_write: f("cache_write", p.cache_write)?,
            },
        );
    }
    Ok(out)
}

fn parse_file(file_text: Option<&str>, file_name: Option<&str>) -> Result<FileConfig, String> {
    match file_text {
        Some(text) => toml::from_str(text).map_err(|e| {
            // A TOML error quotes the offending line, which may be the database URL.
            let msg = e.message().to_string();
            let line = e
                .span()
                .map(|s| text[..s.start.min(text.len())].lines().count().max(1))
                .map(|l| format!(" (line {l})"))
                .unwrap_or_default();
            format!(
                "config file {}: {}{line}",
                file_name.unwrap_or("?"),
                board_store::config::redact(&msg, &[])
            )
        }),
        None => Ok(FileConfig::default()),
    }
}

fn file_parsed<T>(
    v: &Option<String>,
    parse: impl Fn(&str) -> Result<T, String>,
    key: &str,
) -> Result<Option<T>, String> {
    v.as_deref()
        .map(|s| parse(s).map_err(|e| format!("config file `{key}`: {e}")))
        .transpose()
}

/// See [`DatabaseUrl::tls_warning`]. Loopback hosts and Unix sockets never leave the computer.
pub fn tls_warning(host: &str, mode: PgSslMode) -> Option<String> {
    if board_store::config::is_loopback(host) || matches!(mode, PgSslMode::VerifyFull) {
        return None;
    }
    let name = match mode {
        PgSslMode::Disable => "disable",
        PgSslMode::Allow => "allow",
        PgSslMode::Prefer => "prefer (the default)",
        PgSslMode::Require => "require",
        PgSslMode::VerifyCa => "verify-ca",
        PgSslMode::VerifyFull => "verify-full",
    };
    Some(format!(
        "the database host {host} is not on this computer and sslmode is {name}: add sslmode=verify-full to the database URL so the server's certificate and name are checked"
    ))
}

/// Each item normalised by `norm`; empty items dropped, duplicates removed (order kept).
fn normalize_list<'a>(
    items: impl Iterator<Item = &'a str>,
    norm: fn(&str) -> Result<String, String>,
) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for item in items.map(str::trim).filter(|s| !s.is_empty()) {
        let v = norm(item)?;
        if !out.contains(&v) {
            out.push(v);
        }
    }
    Ok(out)
}

fn show_trust(t: Trust) -> String {
    match (t.link, t.admin) {
        (false, false) => "(none)".into(),
        (true, false) => "link".into(),
        (false, true) => "admin".into(),
        (true, true) => "link, admin".into(),
    }
}

fn show_list(items: impl Iterator<Item = String>) -> String {
    let v: Vec<String> = items.collect();
    if v.is_empty() {
        "(none)".into()
    } else {
        v.join(", ")
    }
}

fn parse_listen(raw: &str) -> Result<SocketAddr, String> {
    raw.parse::<SocketAddr>()
        .map_err(|_| format!("not an address with a port (like 127.0.0.1:8787): {raw}"))
}

fn parse_log_format(raw: &str) -> Result<LogFormat, String> {
    match raw.to_ascii_lowercase().as_str() {
        "text" => Ok(LogFormat::Text),
        "json" => Ok(LogFormat::Json),
        _ => Err(format!("log format must be text or json, not {raw}")),
    }
}

/// `[gravity]` (stage M4e): every key optional; each one in its range.
fn gravity_config(f: Option<&GravityFile>) -> Result<crate::gravity::GravityConfig, String> {
    use crate::gravity::defaults as d;
    let empty = GravityFile::default();
    let f = f.unwrap_or(&empty);
    let range = |key: &str, v: i64, lo: i64, hi: i64| {
        if (lo..=hi).contains(&v) {
            Ok(v)
        } else {
            Err(format!("[gravity] {key} must be {lo}-{hi}"))
        }
    };
    let points =
        |key: &str, v: Option<i64>, default: i64| range(key, v.unwrap_or(default), 0, 1000);
    let half_life_days = range(
        "half_life_days",
        f.half_life_days.unwrap_or(d::HALF_LIFE_DAYS),
        1,
        3650,
    )?;
    Ok(crate::gravity::GravityConfig {
        approve_points: points("approve_points", f.approve_points, d::APPROVE_POINTS)?,
        reject_points: points("reject_points", f.reject_points, d::REJECT_POINTS)?,
        failure_points: points("failure_points", f.failure_points, d::FAILURE_POINTS)?,
        expired_points: points("expired_points", f.expired_points, d::EXPIRED_POINTS)?,
        discard_points: points("discard_points", f.discard_points, d::DISCARD_POINTS)?,
        half_life_days,
        pair_window_days: range(
            "pair_window_days",
            f.pair_window_days.unwrap_or(d::PAIR_WINDOW_DAYS),
            0,
            3650,
        )?,
        probation_tasks: range(
            "probation_tasks",
            i64::from(f.probation_tasks.unwrap_or(d::PROBATION_TASKS)),
            0,
            1000,
        )? as u32,
        min_events: range(
            "min_events",
            i64::from(f.min_events.unwrap_or(d::MIN_EVENTS)),
            0,
            100_000,
        )? as u32,
        horizon_days: range(
            "horizon_days",
            f.horizon_days.unwrap_or(d::HORIZON_DAYS),
            1,
            36_500,
        )?,
        max_events: range(
            "max_events",
            f.max_events.unwrap_or(d::MAX_EVENTS),
            100,
            1_000_000,
        )?,
    })
}

/// Most domains `[accounts] public_mail_domains` may add.
pub const PUBLIC_MAIL_DOMAINS_MAX: usize = 1000;

/// `[accounts] public_mail_domains` (stage M4j S-W2): each one a plain mail domain
/// ([`crate::membership::normalize_domain`]: lower case, ASCII, `xn--` for international ones).
fn public_mail_domains(f: Option<&AccountsFile>) -> Result<Vec<String>, String> {
    let list = f.and_then(|f| f.public_mail_domains.as_ref());
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    if list.len() > PUBLIC_MAIL_DOMAINS_MAX {
        return Err(format!(
            "[accounts] public_mail_domains: at most {PUBLIC_MAIL_DOMAINS_MAX}"
        ));
    }
    let mut out = list
        .iter()
        .map(|d| {
            crate::membership::normalize_domain(d)
                .map_err(|e| format!("[accounts] public_mail_domains: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    out.sort();
    out.dedup();
    Ok(out)
}

/// `[pause]` (stage M4f): every key optional; each one in its range.
fn pause_config(f: Option<&PauseFile>) -> Result<crate::blocks::PauseConfig, String> {
    use crate::blocks::pause_defaults as d;
    let failures = f.and_then(|f| f.failures).unwrap_or(d::FAILURES);
    if failures > 100 {
        return Err("[pause] failures must be 0-100 (0: no automatic pause)".into());
    }
    let pause_secs = f.and_then(|f| f.pause_secs).unwrap_or(d::PAUSE_SECS);
    if !(60..=2_592_000).contains(&pause_secs) {
        return Err("[pause] pause_secs must be 60-2592000".into());
    }
    Ok(crate::blocks::PauseConfig {
        failures,
        pause_secs,
    })
}

/// `[checks]` (step S-R1): every key optional; each one in its range.
fn checks_config(f: Option<&ChecksFile>) -> Result<crate::checks::ChecksConfig, String> {
    use crate::checks::defaults as d;
    let empty = ChecksFile::default();
    let f = f.unwrap_or(&empty);
    let wait = f.check_wait_secs.unwrap_or(d::CHECK_WAIT_SECS);
    if !(60..=86_400).contains(&wait) {
        return Err("[checks] check_wait_secs must be 60-86400".into());
    }
    let run = f.run_secs.unwrap_or(d::RUN_SECS);
    if !(60..=86_400).contains(&run) {
        return Err("[checks] run_secs must be 60-86400".into());
    }
    let issuer_open_max = f.issuer_open_max.unwrap_or(d::ISSUER_OPEN_MAX);
    if !(1..=10_000).contains(&issuer_open_max) {
        return Err("[checks] issuer_open_max must be 1-10000".into());
    }
    let pair_open_max = f.pair_open_max.unwrap_or(d::PAIR_OPEN_MAX);
    if !(1..=10_000).contains(&pair_open_max) {
        return Err("[checks] pair_open_max must be 1-10000".into());
    }
    let pair_daily_max = f.pair_daily_max.unwrap_or(d::PAIR_DAILY_MAX);
    if !(1..=1_000_000).contains(&pair_daily_max) {
        return Err("[checks] pair_daily_max must be 1-1000000".into());
    }
    Ok(crate::checks::ChecksConfig {
        wait: std::time::Duration::from_secs(wait),
        run: std::time::Duration::from_secs(run),
        issuer_open_max,
        pair_open_max,
        pair_daily_max,
    })
}

/// `[priority]` (stage M4f): every key optional; each one in its range; off by default.
fn priority_config(f: Option<&PriorityFile>) -> Result<crate::blocks::PriorityConfig, String> {
    use crate::blocks::priority_defaults as d;
    let empty = PriorityFile::default();
    let f = f.unwrap_or(&empty);
    let window_secs = f.window_secs.unwrap_or(d::WINDOW_SECS);
    if window_secs > 300 {
        return Err("[priority] window_secs must be 0-300".into());
    }
    let window_min_points = f.window_min_points.unwrap_or(d::WINDOW_MIN_POINTS);
    if !(-1_000_000..=1_000_000).contains(&window_min_points) {
        return Err("[priority] window_min_points must be -1000000-1000000".into());
    }
    let probation_max_tokens = f.probation_max_tokens.unwrap_or(d::PROBATION_MAX_TOKENS);
    if !(1..=1_000_000_000).contains(&probation_max_tokens) {
        return Err("[priority] probation_max_tokens must be 1-1000000000".into());
    }
    let cache_secs = f.cache_secs.unwrap_or(d::CACHE_SECS);
    if !(1..=3600).contains(&cache_secs) {
        return Err("[priority] cache_secs must be 1-3600".into());
    }
    Ok(crate::blocks::PriorityConfig {
        enabled: f.enabled.unwrap_or(false),
        window_secs,
        window_min_points,
        probation_max_tokens,
        cache_secs,
    })
}

/// `[artifacts]` (stage M4c): None without `dir`; every other key needs `dir`.
fn artifacts_config(
    f: Option<&ArtifactsFile>,
) -> Result<Option<crate::artifacts::ArtifactsConfig>, String> {
    use crate::artifacts::defaults as d;
    let Some(f) = f else { return Ok(None) };
    let Some(dir) = f.dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) else {
        let any = f.max_bytes.is_some()
            || f.max_total_bytes.is_some()
            || f.keep_days.is_some()
            || f.max_checkpoints_per_attempt.is_some()
            || f.runner_daily_bytes.is_some()
            || f.runner_daily_uploads.is_some()
            || f.request_timeout_secs.is_some()
            || f.cleanup_every_secs.is_some()
            || f.account_max_bytes.is_some()
            || f.idle_timeout_secs.is_some()
            || f.init_if_empty.is_some();
        return if any {
            Err("[artifacts] has limits but no dir: set dir (an absolute folder) to turn the artifact store on".into())
        } else {
            Ok(None)
        };
    };
    let dir = std::path::PathBuf::from(dir);
    // Not `/` (the cleanup walks the folder; the store must own it).
    if !dir.is_absolute()
        || dir.parent().is_none()
        || dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "[artifacts] dir must be an absolute path without `..`: {}",
            dir.display()
        ));
    }
    let range = |key: &str, v: u64, lo: u64, hi: u64| {
        if (lo..=hi).contains(&v) {
            Ok(v)
        } else {
            Err(format!("[artifacts] {key} must be {lo}-{hi}"))
        }
    };
    let max_bytes = range(
        "max_bytes",
        f.max_bytes.unwrap_or(d::MAX_BYTES),
        1,
        d::MAX_BYTES_MAX,
    )?;
    let max_total_bytes = range(
        "max_total_bytes",
        f.max_total_bytes
            .unwrap_or(d::MAX_TOTAL_BYTES.max(max_bytes)),
        max_bytes,
        u64::MAX / 4,
    )
    .map_err(|_| "[artifacts] max_total_bytes must be at least max_bytes".to_string())?;
    let keep_days = range("keep_days", f.keep_days.unwrap_or(d::KEEP_DAYS), 0, 3650)?;
    let max_checkpoints_per_attempt = range(
        "max_checkpoints_per_attempt",
        f.max_checkpoints_per_attempt
            .map(u64::from)
            .unwrap_or(d::MAX_CHECKPOINTS_PER_ATTEMPT.into()),
        1,
        1000,
    )? as u32;
    let runner_daily_bytes = range(
        "runner_daily_bytes",
        f.runner_daily_bytes
            .unwrap_or(d::RUNNER_DAILY_BYTES.max(max_bytes)),
        max_bytes,
        u64::MAX / 4,
    )
    .map_err(|_| "[artifacts] runner_daily_bytes must be at least max_bytes".to_string())?;
    let runner_daily_uploads = range(
        "runner_daily_uploads",
        f.runner_daily_uploads
            .map(u64::from)
            .unwrap_or(d::RUNNER_DAILY_UPLOADS.into()),
        1,
        1_000_000,
    )? as u32;
    let request_timeout_secs = range(
        "request_timeout_secs",
        f.request_timeout_secs.unwrap_or(d::REQUEST_TIMEOUT_SECS),
        10,
        24 * 3600,
    )?;
    let cleanup_every_secs = range(
        "cleanup_every_secs",
        f.cleanup_every_secs.unwrap_or(d::CLEANUP_EVERY_SECS),
        60,
        7 * 24 * 3600,
    )?;
    let account_max_bytes = range(
        "account_max_bytes",
        f.account_max_bytes
            .unwrap_or(d::ACCOUNT_MAX_BYTES.max(max_total_bytes)),
        max_bytes,
        u64::MAX / 4,
    )
    .map_err(|_| "[artifacts] account_max_bytes must be at least max_bytes".to_string())?;
    let idle_timeout_secs = range(
        "idle_timeout_secs",
        f.idle_timeout_secs.unwrap_or(d::IDLE_TIMEOUT_SECS),
        5,
        3600,
    )?;
    Ok(Some(crate::artifacts::ArtifactsConfig {
        dir,
        max_bytes,
        max_total_bytes,
        keep_days,
        max_checkpoints_per_attempt,
        runner_daily_bytes,
        runner_daily_uploads,
        request_timeout: Duration::from_secs(request_timeout_secs),
        cleanup_every: Duration::from_secs(cleanup_every_secs),
        account_max_bytes,
        idle_timeout: Duration::from_secs(idle_timeout_secs),
        init_if_empty: f.init_if_empty.unwrap_or(false),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "postgres://barycenter:change-me-please@db.example:5432/boardroom";

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn public_mail_domains_are_added_normalised_and_checked() {
        let e = env(&[("BARYCENTER_DATABASE_URL", URL)]);
        let c = Config::from_sources(&e, None, None).unwrap();
        assert!(c.public_mail_domains.is_empty());
        let c = Config::from_sources(
            &e,
            Some("[accounts]\npublic_mail_domains = [\"Mail.Example.NET\", \"mail.example.net.\", \"free.example.org\"]\n"),
            Some("t.toml"),
        )
        .unwrap();
        assert_eq!(
            c.public_mail_domains,
            vec![
                "free.example.org".to_string(),
                "mail.example.net".to_string()
            ]
        );
        assert!(c.describe().contains("+ 2 added"), "{}", c.describe());
        for bad in [
            "[accounts]\npublic_mail_domains = [\"localhost\"]\n",
            "[accounts]\npublic_mail_domains = [\"ex\u{e4}mple.com\"]\n",
            "[accounts]\nother = 1\n",
        ] {
            assert!(
                Config::from_sources(&e, Some(bad), Some("t.toml")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn pause_and_priority_settings_have_defaults_and_ranges() {
        let e = env(&[("BARYCENTER_DATABASE_URL", URL)]);
        let c = Config::from_sources(&e, None, None).unwrap();
        assert_eq!((c.pause.failures, c.pause.pause_secs), (3, 21_600));
        assert!(!c.priority.enabled, "score-based rules are off by default");
        let c = Config::from_sources(
            &e,
            Some("[pause]\nfailures = 0\n[priority]\nenabled = true\nwindow_secs = 2\n"),
            Some("t.toml"),
        )
        .unwrap();
        assert_eq!(c.pause.failures, 0);
        assert!(c.priority.enabled);
        assert_eq!(c.priority.window_secs, 2);
        assert!(c.describe().contains("priority: enabled true"));
        for bad in [
            "[pause]\nfailures = 101\n",
            "[pause]\npause_secs = 1\n",
            "[priority]\nwindow_secs = 301\n",
            "[priority]\nprobation_max_tokens = 0\n",
            "[priority]\ncache_secs = 0\n",
            "[priority]\nshare = 15\n",
        ] {
            assert!(
                Config::from_sources(&e, Some(bad), Some("t.toml")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn check_settings_have_defaults_and_ranges() {
        let e = env(&[("BARYCENTER_DATABASE_URL", URL)]);
        let c = Config::from_sources(&e, None, None).unwrap();
        assert_eq!(c.checks.wait.as_secs(), 1800);
        assert_eq!(c.checks.issuer_open_max, 50);
        assert_eq!(c.checks.run.as_secs(), 1800);
        assert_eq!((c.checks.pair_open_max, c.checks.pair_daily_max), (5, 100));
        let c = Config::from_sources(
            &e,
            Some("[checks]\ncheck_wait_secs = 60\nissuer_open_max = 2\nrun_secs = 120\npair_open_max = 1\npair_daily_max = 3\n"),
            Some("t.toml"),
        )
        .unwrap();
        assert_eq!((c.checks.wait.as_secs(), c.checks.issuer_open_max), (60, 2));
        assert!(c.describe().contains(
            "checks: check_wait_secs 60, run_secs 120, issuer_open_max 2, pair_open_max 1, pair_daily_max 3"
        ));
        for bad in [
            "[checks]\nrun_secs = 59\n",
            "[checks]\npair_open_max = 0\n",
            "[checks]\npair_daily_max = 0\n",
            "[checks]\ncheck_wait_secs = 59\n",
            "[checks]\ncheck_wait_secs = 86401\n",
            "[checks]\nissuer_open_max = 0\n",
            "[checks]\nper_attempt = 3\n",
        ] {
            assert!(
                Config::from_sources(&e, Some(bad), Some("t.toml")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn gravity_settings_have_defaults_and_ranges() {
        let e = env(&[("BARYCENTER_DATABASE_URL", URL)]);
        let c = Config::from_sources(&e, None, None).unwrap();
        assert_eq!(c.gravity, crate::gravity::GravityConfig::default());
        assert_eq!(c.gravity.half_life_days, 90);
        assert_eq!(c.gravity.probation_tasks, 5);
        assert_eq!(c.gravity.min_events, 10);
        let c = Config::from_sources(
            &e,
            Some("[gravity]\nhalf_life_days = 30\npair_window_days = 7\nmin_events = 3\n"),
            Some("t.toml"),
        )
        .unwrap();
        assert_eq!(
            (
                c.gravity.half_life_days,
                c.gravity.pair_window_days,
                c.gravity.min_events
            ),
            (30, 7, 3)
        );
        assert!(c.describe().contains("gravity: approve_points 10"));
        for (bad, msg) in [
            (
                "half_life_days = 0",
                "[gravity] half_life_days must be 1-3650",
            ),
            (
                "approve_points = -1",
                "[gravity] approve_points must be 0-1000",
            ),
            ("max_events = 5", "[gravity] max_events must be 100-1000000"),
        ] {
            let err =
                Config::from_sources(&e, Some(&format!("[gravity]\n{bad}\n")), Some("t.toml"))
                    .unwrap_err();
            assert!(err.contains(msg), "{bad}: {err}");
        }
        assert!(Config::from_sources(&e, Some("[gravity]\nweight = 1\n"), Some("t.toml")).is_err());
    }

    #[test]
    fn stream_limits_are_checked_against_the_connection_cap() {
        let c =
            Config::from_sources(&env(&[("BARYCENTER_DATABASE_URL", URL)]), None, None).unwrap();
        assert_eq!(c.stream_max_total, 400);
        let few = env(&[
            ("BARYCENTER_DATABASE_URL", URL),
            ("BARYCENTER_MAX_CONNECTIONS", "100"),
        ]);
        assert_eq!(
            Config::from_sources(&few, None, None)
                .unwrap()
                .stream_max_total,
            50
        );
        assert!(c.stream_max_total as usize <= c.max_connections / 2);
        for (k, v, ok) in [
            ("BARYCENTER_STREAM_MAX_TOTAL", "512", true),
            ("BARYCENTER_STREAM_MAX_TOTAL", "513", false),
            ("BARYCENTER_STREAM_HEARTBEAT_SECS", "60", true),
            ("BARYCENTER_STREAM_HEARTBEAT_SECS", "61", false),
            ("BARYCENTER_STREAM_RECHECK_SECS", "61", false),
            ("BARYCENTER_LOCK_TIMEOUT_SECS", "0", false),
            ("BARYCENTER_SWEEP_EVERY_SECS", "0", false),
            ("BARYCENTER_SWEEP_EVERY_SECS", "3600", true),
            ("BARYCENTER_RESCUE_AFTER_SECS", "0", false),
            ("BARYCENTER_RESCUE_AFTER_SECS", "59", false),
            ("BARYCENTER_RESCUE_AFTER_SECS", "60", true),
            ("BARYCENTER_RESCUE_AFTER_SECS", "90", true),
            ("BARYCENTER_RESCUE_AFTER_SECS", "86400", true),
            ("BARYCENTER_RESCUE_AFTER_SECS", "86401", false),
            ("BARYCENTER_SUPERVISE_LEASE_SECS", "59", false),
            ("BARYCENTER_SUPERVISE_LEASE_SECS", "60", true),
            ("BARYCENTER_SUPERVISE_LEASE_SECS", "86400", true),
            ("BARYCENTER_SUPERVISE_LEASE_SECS", "86401", false),
            ("BARYCENTER_SUPERVISE_HOLD_MAX_SECS", "599", false),
            ("BARYCENTER_SUPERVISE_HOLD_MAX_SECS", "600", true),
            ("BARYCENTER_SUPERVISE_HOLD_MAX_SECS", "604801", false),
            ("BARYCENTER_ORPHAN_AFTER_SECS", "60", false),
            ("BARYCENTER_ORPHAN_AFTER_SECS", "3599", false),
            ("BARYCENTER_ORPHAN_AFTER_SECS", "3600", true),
            ("BARYCENTER_ORPHAN_AFTER_SECS", "2592000", true),
            ("BARYCENTER_ORPHAN_AFTER_SECS", "2592001", false),
        ] {
            let r = Config::from_sources(
                &env(&[("BARYCENTER_DATABASE_URL", URL), (k, v)]),
                None,
                None,
            );
            assert_eq!(r.is_ok(), ok, "{k}={v}: {r:?}");
        }
        let small = env(&[
            ("BARYCENTER_DATABASE_URL", URL),
            ("BARYCENTER_MAX_CONNECTIONS", "100"),
            ("BARYCENTER_STREAM_MAX_TOTAL", "51"),
        ]);
        let e = Config::from_sources(&small, None, None).unwrap_err();
        assert!(e.contains("stream_max_total"), "{e}");
    }

    #[test]
    fn defaults_apply_when_only_the_url_is_set() {
        let c =
            Config::from_sources(&env(&[("BARYCENTER_DATABASE_URL", URL)]), None, None).unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:8787");
        assert_eq!(c.schema, "barycenter");
        assert_eq!(c.pool_max, defaults::POOL_MAX);
        assert_eq!(
            c.statement_timeout,
            Duration::from_secs(defaults::STATEMENT_TIMEOUT_SECS)
        );
        assert_eq!(c.log_format, LogFormat::Text);
        assert_eq!(c.source("database_url"), Source::Env);
        assert_eq!(c.source("listen"), Source::Default);
        assert_eq!(c.max_device_requests, 10_000);
        assert_eq!(c.max_device_requests_per_address, 10);
        assert_eq!(c.session_rate_per_minute, 300);
        assert_eq!(c.supervise_lease_secs, 600);
        assert_eq!(c.supervise_hold_max_secs, 2400);
        assert_eq!(c.orphan_after_secs, 86_400);
    }

    #[test]
    fn the_device_login_cap_can_be_set_and_is_at_least_one() {
        let c = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_MAX_DEVICE_REQUESTS", "7"),
            ]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(c.max_device_requests, 7);
        assert!(c.describe().contains("max_device_requests"));
        let e = Config::from_sources(
            &env(&[("BARYCENTER_DATABASE_URL", URL)]),
            Some("max_device_requests = 0\n"),
            Some("t.toml"),
        )
        .unwrap_err();
        assert!(e.contains("max_device_requests"), "{e}");
    }

    #[test]
    fn connection_limits_have_server_defaults_and_can_be_set() {
        let c =
            Config::from_sources(&env(&[("BARYCENTER_DATABASE_URL", URL)]), None, None).unwrap();
        assert_eq!(c.header_read_timeout, Duration::from_secs(10));
        assert_eq!(c.max_connections, 1024);
        assert_eq!(c.max_runners_per_account, 20);
        assert_eq!(c.migrate_lock_timeout, Duration::from_secs(60));
        let file = format!("database_url = \"{URL}\"\nmax_connections = 8\nheader_read_timeout_secs = 3\nmigrate_lock_timeout_secs = 5\n");
        let c = Config::from_sources(&env(&[]), Some(&file), Some("b.toml")).unwrap();
        assert_eq!(c.max_connections, 8);
        assert_eq!(c.header_read_timeout, Duration::from_secs(3));
        assert_eq!(c.migrate_lock_timeout, Duration::from_secs(5));
        let e = Config::from_sources(
            &env(&[("BARYCENTER_MAX_CONNECTIONS", "0")]),
            Some(&file),
            Some("b.toml"),
        )
        .unwrap_err();
        assert!(e.contains("max_connections"), "{e}");
    }

    #[test]
    fn health_check_reads_listen_from_the_file_without_a_database_url() {
        let file = "listen = \"0.0.0.0:9100\"\n";
        let a = Config::listen_from_sources(&env(&[]), Some(file), Some("b.toml")).unwrap();
        assert_eq!(a.to_string(), "0.0.0.0:9100");
        let a = Config::listen_from_sources(
            &env(&[("BARYCENTER_LISTEN", "127.0.0.1:9200")]),
            Some(file),
            Some("b.toml"),
        )
        .unwrap();
        assert_eq!(a.to_string(), "127.0.0.1:9200");
        let a = Config::listen_from_sources(&env(&[]), None, None).unwrap();
        assert_eq!(a.to_string(), DEFAULT_LISTEN);
    }

    #[test]
    fn a_remote_database_without_verify_full_gets_a_warning() {
        let remote = |q: &str| {
            DatabaseUrl::parse(&format!("postgres://u:change-me@db.example:5432/x{q}")).unwrap()
        };
        assert!(remote("").tls_warning().unwrap().contains("prefer"));
        assert!(remote("?sslmode=require")
            .tls_warning()
            .unwrap()
            .contains("require"));
        assert!(remote("?sslmode=verify-ca").tls_warning().is_some());
        assert!(remote("?sslmode=verify-full").tls_warning().is_none());
        for local in [
            "postgres://u:change-me@127.0.0.1/x",
            "postgres://u:change-me@localhost/x?sslmode=disable",
        ] {
            assert!(
                DatabaseUrl::parse(local).unwrap().tls_warning().is_none(),
                "{local}"
            );
        }
        assert!(!remote("").tls_warning().unwrap().contains("change-me"));
    }

    #[test]
    fn the_database_url_is_required() {
        let e = Config::from_sources(&env(&[]), None, None).unwrap_err();
        assert!(e.contains("BARYCENTER_DATABASE_URL"), "{e}");
    }

    #[test]
    fn environment_wins_over_the_file_and_the_file_over_defaults() {
        let file = format!("listen = \"0.0.0.0:9000\"\nschema = \"from_file\"\npool_max = 40\ndatabase_url = \"{URL}\"\nlog_format = \"json\"\n");
        let c = Config::from_sources(
            &env(&[("BARYCENTER_SCHEMA", "from_env")]),
            Some(&file),
            Some("b.toml"),
        )
        .unwrap();
        assert_eq!(c.schema, "from_env");
        assert_eq!(c.source("schema"), Source::Env);
        assert_eq!(c.listen.to_string(), "0.0.0.0:9000");
        assert_eq!(c.source("listen"), Source::File);
        assert_eq!(c.pool_max, 40);
        assert_eq!(c.log_format, LogFormat::Json);
        assert_eq!(c.source("request_timeout_secs"), Source::Default);
    }

    #[test]
    fn bad_values_are_refused_with_the_setting_named() {
        let base = [("BARYCENTER_DATABASE_URL", URL)];
        let cases: &[(&str, &str, &str)] = &[
            ("BARYCENTER_LISTEN", "localhost", "BARYCENTER_LISTEN"),
            ("BARYCENTER_POOL_MAX", "many", "BARYCENTER_POOL_MAX"),
            ("BARYCENTER_POOL_MAX", "0", "pool_max"),
            ("BARYCENTER_POOL_MIN", "99", "pool_min"),
            ("BARYCENTER_SCHEMA", "Bad-Name", "invalid schema name"),
            (
                "BARYCENTER_REQUEST_TIMEOUT_SECS",
                "0",
                "request_timeout_secs",
            ),
            ("BARYCENTER_LOG_FORMAT", "yaml", "text or json"),
        ];
        for (k, v, want) in cases {
            let mut e = env(&base);
            e.insert(k.to_string(), v.to_string());
            let err = Config::from_sources(&e, None, None).unwrap_err();
            assert!(err.contains(want), "{k}={v}: {err}");
        }
        let err =
            Config::from_sources(&env(&base), Some("pool_maxx = 3\n"), Some("b.toml")).unwrap_err();
        assert!(err.contains("b.toml") && err.contains("pool_maxx"), "{err}");
    }

    #[test]
    fn the_url_never_shows_in_debug_display_or_check_output() {
        let c =
            Config::from_sources(&env(&[("BARYCENTER_DATABASE_URL", URL)]), None, None).unwrap();
        for text in [
            format!("{c:?}"),
            c.describe(),
            c.database_url.to_string(),
            format!("{:?}", c.database_url),
        ] {
            assert!(!text.contains("change-me-please"), "{text}");
            assert!(!text.contains(URL), "{text}");
        }
        assert!(c
            .describe()
            .contains("barycenter@db.example:5432/boardroom (password redacted)"));
    }

    #[test]
    fn errors_about_the_url_never_quote_its_password() {
        let e = DatabaseUrl::parse("mysql://someone:change-me-please@db/x").unwrap_err();
        assert!(!e.contains("change-me-please"), "{e}");
        let e =
            DatabaseUrl::parse("postgres://someone:change-me-please@db:notaport/x").unwrap_err();
        assert!(!e.contains("change-me-please"), "{e}");
        let file = "database_url = \"postgres://someone:change-me-please@db/x\"\nbogus = 1\n";
        let e = Config::from_sources(&env(&[]), Some(file), Some("b.toml")).unwrap_err();
        assert!(!e.contains("change-me-please"), "{e}");
    }

    #[test]
    fn membership_lists_come_from_the_environment_or_the_file() {
        let c = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                (
                    "BARYCENTER_ADMIN_EMAILS",
                    " Boss@Example.com, ,other-admin@example.org,boss@example.com",
                ),
                (
                    "BARYCENTER_ALLOWED_EMAIL_DOMAINS",
                    "Example.com,@dev.example.com",
                ),
            ]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            c.membership.admin_emails,
            vec!["boss@example.com", "other-admin@example.org"]
        );
        assert_eq!(
            c.membership.allowed_email_domains,
            vec!["example.com", "dev.example.com"]
        );
        assert!(c.membership.invited_emails.is_empty());
        assert_eq!(c.source("admin_emails"), Source::Env);
        assert_eq!(c.source("invited_emails"), Source::Default);

        let file = format!(
            "database_url = \"{URL}\"\nadmin_emails = [\"boss@example.com\"]\ninvited_emails = [\"Guest@Example.org\"]\nallowed_email_domains = []\n"
        );
        let c = Config::from_sources(&env(&[]), Some(&file), Some("b.toml")).unwrap();
        assert_eq!(c.membership.admin_emails, vec!["boss@example.com"]);
        assert_eq!(c.membership.invited_emails, vec!["guest@example.org"]);
        assert_eq!(c.source("invited_emails"), Source::File);
        assert!(c.membership.is_admin("BOSS@example.com"));
        // A trailing dot on an address's domain is dropped, as on a listed domain.
        let c = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_ADMIN_EMAILS", "Boss@Example.com."),
                ("BARYCENTER_MAX_RUNNERS_PER_ACCOUNT", "3"),
            ]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(c.membership.admin_emails, vec!["boss@example.com"]);
        assert_eq!(c.max_runners_per_account, 3);
        let e = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_ADMIN_EMAILS", "\u{212A}elly@example.com"),
            ]),
            None,
            None,
        )
        .unwrap_err();
        assert!(
            e.contains("BARYCENTER_ADMIN_EMAILS") && e.contains("only ASCII"),
            "{e}"
        );
        let e = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_MAX_RUNNERS_PER_ACCOUNT", "0"),
            ]),
            None,
            None,
        )
        .unwrap_err();
        assert!(e.contains("max_runners_per_account"), "{e}");
    }

    #[test]
    fn bad_membership_entries_are_refused_with_the_setting_named() {
        let e = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_ADMIN_EMAILS", "not-an-address"),
            ]),
            None,
            None,
        )
        .unwrap_err();
        assert!(e.contains("BARYCENTER_ADMIN_EMAILS"), "{e}");
        let file = format!(
            "database_url = \"{URL}\"\nallowed_email_domains = [\"someone@example.com\"]\n"
        );
        let e = Config::from_sources(&env(&[]), Some(&file), Some("b.toml")).unwrap_err();
        assert!(e.contains("allowed_email_domains"), "{e}");
        let file = format!("database_url = \"{URL}\"\ninvited_emails = \"someone@example.com\"\n");
        let e = Config::from_sources(&env(&[]), Some(&file), Some("b.toml")).unwrap_err();
        assert!(e.contains("b.toml"), "{e}");
    }

    #[test]
    fn config_check_masks_emails_and_says_when_nobody_is_admitted() {
        let c =
            Config::from_sources(&env(&[("BARYCENTER_DATABASE_URL", URL)]), None, None).unwrap();
        let text = c.describe();
        assert!(text.contains("admits nobody"), "{text}");
        assert!(text.contains("admin_emails is empty"), "{text}");
        let c = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_ADMIN_EMAILS", "someone@example.com"),
                ("BARYCENTER_INVITED_EMAILS", "guest@example.org"),
                ("BARYCENTER_ALLOWED_EMAIL_DOMAINS", "example.com"),
            ]),
            None,
            None,
        )
        .unwrap();
        let text = c.describe();
        assert!(!text.contains("someone@example.com"), "{text}");
        assert!(!text.contains("guest@example.org"), "{text}");
        assert!(text.contains("s***@example.com"), "{text}");
        assert!(text.contains("g***@example.org"), "{text}");
        assert!(text.contains("example.com"), "{text}");
        assert!(!text.contains("admits nobody"), "{text}");
    }

    #[test]
    fn github_subjects_are_numeric_ids() {
        assert!(check_github_subject("583231").is_ok());
        for bad in ["", "octocat", "12a", "-1", &"9".repeat(21)] {
            assert!(check_github_subject(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn trust_email_for_is_a_subset_of_link_and_admin() {
        assert_eq!(parse_trust(None, "x").unwrap(), Trust::default());
        let t = parse_trust(Some(&vec!["admin".into(), "link".into()]), "x").unwrap();
        assert!(t.link && t.admin);
        let e = parse_trust(Some(&vec!["everything".into()]), "[github]").unwrap_err();
        assert!(e.contains("[github] trust_email_for"), "{e}");
    }

    #[test]
    fn sign_in_settings_are_parsed_and_checked() {
        let file = format!(
            r#"database_url = "{URL}"
public_url = "https://Board.Example.com/"
session_idle_secs = 600
trusted_proxies = ["10.0.0.0/8", "192.0.2.1"]
[github]
client_id = "gh-client"
client_secret = "not-real-not-real"
[[oidc]]
id = "corp"
display_name = "Corp"
issuer = "https://idp.example.com"
client_id = "corp-client"
hd = "Example.com"
"#
        );
        let c = Config::from_sources(
            &env(&[("BARYCENTER_OIDC_CORP_CLIENT_SECRET", "from-env-not-real")]),
            Some(&file),
            Some("b.toml"),
        )
        .unwrap();
        let u = c.public_url.as_ref().unwrap();
        assert_eq!(u.origin, "https://board.example.com");
        assert!(u.https);
        assert_eq!(c.session_idle, Duration::from_secs(600));
        assert_eq!(
            c.session_absolute,
            Duration::from_secs(defaults::SESSION_ABSOLUTE_SECS)
        );
        assert_eq!(c.trusted_proxies.len(), 2);
        let g = c.github.as_ref().unwrap();
        assert_eq!(g.token_url.as_str(), GITHUB_TOKEN_URL);
        assert_eq!(c.oidc[0].client_secret.expose(), "from-env-not-real");
        assert_eq!(c.oidc[0].hd.as_deref(), Some("example.com"));
        assert_eq!(
            c.redirect_uris(u),
            vec![
                "https://board.example.com/auth/github/callback",
                "https://board.example.com/auth/corp/callback"
            ]
        );
        // Secrets never show.
        for text in [format!("{c:?}"), c.describe()] {
            assert!(!text.contains("not-real-not-real"), "{text}");
            assert!(!text.contains("from-env-not-real"), "{text}");
        }
        assert!(c.describe().contains("redirect URIs to register"));
    }

    #[test]
    fn bad_sign_in_settings_are_refused_with_the_setting_named() {
        let base = format!("database_url = \"{URL}\"\n");
        let gh = "[github]\nclient_id = \"x\"\nclient_secret = \"not-real\"\n";
        let cases: Vec<(String, &str)> = vec![
            (format!("{base}{gh}"), "public_url"),
            (format!("{base}public_url = \"http://board.example.com\"\n"), "must be https"),
            (format!("{base}public_url = \"https://board.example.com/app\"\n"), "origin only"),
            (format!("{base}public_url = \"https://u:p@board.example.com\"\n"), "user name"),
            (
                format!("{base}public_url = \"https://b.example.com\"\n[github]\nclient_id = \"x\"\n"),
                "client secret",
            ),
            (
                format!("{base}public_url = \"https://b.example.com\"\n{gh}token_url = \"http://github.example.com/t\"\n"),
                "token_url",
            ),
            (
                format!("{base}public_url = \"https://b.example.com\"\n[[oidc]]\nid = \"github\"\nissuer = \"https://i.example.com\"\nclient_id = \"c\"\nclient_secret = \"not-real\"\n"),
                "reserved",
            ),
            (
                format!("{base}public_url = \"https://b.example.com\"\n[[oidc]]\nid = \"Bad Id\"\nissuer = \"https://i.example.com\"\nclient_id = \"c\"\nclient_secret = \"not-real\"\n"),
                "provider id",
            ),
            (
                format!("{base}public_url = \"https://b.example.com\"\n[[oidc]]\nid = \"corp\"\nissuer = \"https://i.example.com\"\nclient_id = \"c\"\n"),
                "BARYCENTER_OIDC_CORP_CLIENT_SECRET",
            ),
            (
                format!("{base}public_url = \"https://b.example.com\"\n[[oidc]]\nid = \"corp\"\nissuer = \"http://i.example.com\"\nclient_id = \"c\"\nclient_secret = \"not-real\"\n"),
                "issuer",
            ),
            (format!("{base}session_idle_secs = 900000\n"), "session_idle_secs"),
            (format!("{base}trusted_proxies = [\"proxy.example\"]\n"), "trusted_proxies"),
            (format!("{base}auth_rate_per_minute = 0\n"), "auth_rate_per_minute"),
            (format!("{base}lock_timeout_secs = 15\n"), "must be below statement_timeout_secs (15)"),
            (
                format!("{base}statement_timeout_secs = 5\nlock_timeout_secs = 9\n"),
                "lock_timeout_secs (9) must be below",
            ),
        ];
        for (file, want) in cases {
            let e = Config::from_sources(&env(&[]), Some(&file), Some("b.toml")).unwrap_err();
            assert!(e.contains(want), "{file}\n=> {e}");
            assert!(!e.contains("not-real"), "{e}");
        }
        // http is fine for a loopback public URL (local testing).
        let ok = format!("{base}public_url = \"http://127.0.0.1:8787\"\n");
        let c = Config::from_sources(&env(&[]), Some(&ok), Some("b.toml")).unwrap();
        assert!(!c.public_url.unwrap().https);
        // The environment can switch GitHub on.
        let c = Config::from_sources(
            &env(&[
                ("BARYCENTER_DATABASE_URL", URL),
                ("BARYCENTER_PUBLIC_URL", "https://b.example.com"),
                ("BARYCENTER_GITHUB_CLIENT_ID", "gh"),
                ("BARYCENTER_GITHUB_CLIENT_SECRET", "not-real"),
            ]),
            None,
            None,
        )
        .unwrap();
        assert!(c.github.is_some());
        assert_eq!(c.source("github"), Source::Env);
    }

    #[test]
    fn redact_scrubs_the_url_and_password_from_any_message() {
        let u = DatabaseUrl::parse(URL).unwrap();
        let msg = format!("error connecting to {URL}: password change-me-please rejected");
        let r = u.redact(&msg);
        assert!(!r.contains("change-me-please") && !r.contains(URL), "{r}");
    }
}
