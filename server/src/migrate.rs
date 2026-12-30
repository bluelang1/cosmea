//! Barycenter's schema: the board store's tables (the store's migration steps, schema version
//! 4, millisecond times) plus Barycenter's tables beside them (this file, `timestamptz`).
//! Migration is explicit (`barycenter migrate`); `serve` never creates or changes anything.
//!
//! `apply` runs both parts in **one transaction** under the store's migration lock: the store's
//! part through `board_store::pg::migrate_on` on Barycenter's own connection (never
//! `CREATE SCHEMA`, so a role that owns only its schema can migrate; Barycenter creates the
//! schema itself when it is missing), then Barycenter's steps, then one commit. The plan shows
//! the store's steps from `board_store::pg::steps_in_schema`, the same SQL `migrate_on` runs.

use sqlx::{Connection, PgConnection};

use crate::clock::DB_NOW;
use crate::db::Db;

/// The version of Barycenter's own tables this binary knows.
pub const SCHEMA_VERSION: i64 = 27;
/// The board tables' version this binary needs (the imported store's).
pub const BOARD_SCHEMA_VERSION: i64 = board_store::pg::SCHEMA_VERSION;
/// PostgreSQL 14 or newer (`server_version_num`).
pub const MIN_SERVER_VERSION_NUM: i32 = 140_000;

/// The store's migration lock key (`PgStore::migrate` takes the same one), so a store
/// migration and a Barycenter migration of one schema never run at once.
fn lock_key(schema: &str) -> String {
    format!("bbarit-board:{schema}")
}

/// What the store's migration creates besides `board_meta` (the store's `OWNED_TABLES` and
/// `OWNED_SEQUENCES`); a schema holding any of them without `board_meta` is someone else's.
fn board_relations() -> Vec<String> {
    board_store::pg::OWNED_TABLES
        .iter()
        .chain(board_store::pg::OWNED_SEQUENCES.iter())
        .filter(|n| **n != "board_meta")
        .map(|n| n.to_string())
        .collect()
}

/// A store error from reading or migrating the board tables: the database itself
/// (unavailable, busy, internal) or what was found there (refused).
fn store_fail(db: &Db, e: board_store::StoreError) -> Fail {
    match e {
        board_store::StoreError::Unavailable(m)
        | board_store::StoreError::Busy(m)
        | board_store::StoreError::Internal(m) => Fail::Db(db.redact(&m)),
        other => Fail::Refused(db.redact(other.message())),
    }
}

/// One step of Barycenter's own migrations, as `--plan` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub version: i64,
    pub description: &'static str,
    pub sql: Vec<String>,
}

/// Version 1. No `IF NOT EXISTS`: a table of the same name that Barycenter did not create is
/// refused before this runs, and the whole migration is one transaction.
fn v1(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 1,
        description: "Barycenter metadata and migration ledger (timestamptz, database clock)",
        sql: vec![
            format!(
                "CREATE TABLE {q}.barycenter_migrations (
  version BIGINT PRIMARY KEY,
  description TEXT NOT NULL,
  applied_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  applied_by_version TEXT NOT NULL
)"
            ),
            format!(
                "CREATE TABLE {q}.barycenter_meta (
  singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
  schema_version BIGINT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  updated_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  server_uid UUID NOT NULL DEFAULT gen_random_uuid(),
  created_by_version TEXT NOT NULL
)"
            ),
        ],
    }
}

/// Version 2: accounts, runners, access tokens and the audit log.
///
/// - `accounts.nickname` is unique case-insensitively (an index on `lower(nickname)`); the
///   CHECK repeats the rule `accounts::check_nickname` applies in Rust.
/// - `accounts.email` is stored lower-cased (CHECK) and unique.
/// - A runner's name is unique among the account's live runners (a revoked runner frees it).
/// - `access_tokens` keeps only the SHA-256 of a token (`token_hash`) and its non-secret
///   `prefix`; at most one live token per runner (partial unique index), so a rotation that
///   raced another can never leave two.
/// - `audit_log.detail` never holds token text or other people's emails (see `accounts`).
fn v2(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 2,
        description: "Accounts, runners, access tokens (hashed) and the audit log",
        sql: vec![
            format!(
                "CREATE TABLE {q}.accounts (
  uid UUID PRIMARY KEY,
  nickname TEXT NOT NULL CHECK (nickname ~ '^[A-Za-z0-9_-]{{2,32}}$'),
  email TEXT NOT NULL UNIQUE CHECK (email = lower(email) AND email LIKE '_%@_%'),
  provider TEXT NOT NULL CHECK (provider <> ''),
  provider_subject TEXT NOT NULL CHECK (provider_subject <> ''),
  role TEXT NOT NULL DEFAULT 'member' CHECK (role IN ('member', 'admin')),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  last_seen_at TIMESTAMPTZ,
  suspended_until TIMESTAMPTZ,
  revoked_at TIMESTAMPTZ,
  UNIQUE (provider, provider_subject)
)"
            ),
            format!("CREATE UNIQUE INDEX accounts_nickname_lower ON {q}.accounts (lower(nickname))"),
            format!(
                "CREATE TABLE {q}.runners (
  uid UUID PRIMARY KEY,
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  name TEXT NOT NULL CHECK (name ~ '^[A-Za-z0-9._-]{{1,64}}$'),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  last_seen_at TIMESTAMPTZ,
  revoked_at TIMESTAMPTZ
)"
            ),
            format!("CREATE INDEX runners_account ON {q}.runners (account_uid)"),
            format!(
                "CREATE UNIQUE INDEX runners_live_name ON {q}.runners (account_uid, lower(name)) WHERE revoked_at IS NULL"
            ),
            format!(
                "CREATE TABLE {q}.access_tokens (
  uid UUID PRIMARY KEY,
  runner_uid UUID NOT NULL REFERENCES {q}.runners (uid),
  token_hash BYTEA NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
  prefix TEXT NOT NULL UNIQUE CHECK (prefix ~ '^[a-z2-7]{{8}}$'),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  last_used_at TIMESTAMPTZ,
  expires_at TIMESTAMPTZ,
  revoked_at TIMESTAMPTZ
)"
            ),
            format!("CREATE INDEX access_tokens_runner ON {q}.access_tokens (runner_uid)"),
            format!(
                "CREATE UNIQUE INDEX access_tokens_one_live ON {q}.access_tokens (runner_uid) WHERE revoked_at IS NULL"
            ),
            format!(
                "CREATE TABLE {q}.audit_log (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  actor_account_uid UUID REFERENCES {q}.accounts (uid),
  actor_runner_uid UUID REFERENCES {q}.runners (uid),
  request_id TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT NOT NULL,
  detail JSONB NOT NULL DEFAULT '{{}}'::jsonb
)"
            ),
            format!("CREATE INDEX audit_log_at ON {q}.audit_log (at)"),
        ],
    }
}

/// Version 3: browser sign-in.
///
/// - `sessions`: a browser session keeps only the SHA-256 of its cookie value (`id_hash`);
///   `expires_at` is the absolute end, the idle end is `last_seen_at` plus the configured idle
///   time (so a changed setting applies to open sessions too).
/// - `pending_logins`: one row per started sign-in, keyed by the SHA-256 of its `state`,
///   deleted when the provider sends the browser back (single use) or when expired.
/// - `pending_signups`: a verified identity without an account, waiting for its nickname,
///   keyed by the SHA-256 of a cookie value; `email_trusted` says whether the provider is
///   trusted for `admin_emails` with this address (see `config::Trust`).
/// - `accounts.provider_issuer`: the provider instance behind `provider_subject`.
///
/// Expired rows are deleted opportunistically (at sign-in) and by `barycenter cleanup`.
fn v3(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 3,
        description: "Browser sessions, pending sign-ins and sign-ups",
        sql: vec![
            format!(
                "CREATE TABLE {q}.sessions (
  id_hash BYTEA PRIMARY KEY CHECK (octet_length(id_hash) = 32),
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  last_seen_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  expires_at TIMESTAMPTZ NOT NULL,
  user_agent TEXT NOT NULL DEFAULT '' CHECK (length(user_agent) <= 200)
)"
            ),
            format!("CREATE INDEX sessions_account ON {q}.sessions (account_uid)"),
            format!("CREATE INDEX sessions_expires ON {q}.sessions (expires_at)"),
            format!("CREATE INDEX sessions_last_seen ON {q}.sessions (last_seen_at)"),
            format!(
                "CREATE TABLE {q}.pending_logins (
  state_hash BYTEA PRIMARY KEY CHECK (octet_length(state_hash) = 32),
  provider TEXT NOT NULL CHECK (provider <> ''),
  pkce_verifier TEXT NOT NULL CHECK (length(pkce_verifier) BETWEEN 43 AND 128),
  nonce TEXT,
  return_to TEXT NOT NULL CHECK (return_to LIKE '/%' AND length(return_to) <= 512),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  expires_at TIMESTAMPTZ NOT NULL
)"
            ),
            format!("CREATE INDEX pending_logins_expires ON {q}.pending_logins (expires_at)"),
            format!(
                "CREATE TABLE {q}.pending_signups (
  id_hash BYTEA PRIMARY KEY CHECK (octet_length(id_hash) = 32),
  provider TEXT NOT NULL CHECK (provider <> ''),
  provider_subject TEXT NOT NULL CHECK (provider_subject <> ''),
  email TEXT NOT NULL CHECK (email = lower(email) AND email LIKE '_%@_%'),
  provider_issuer TEXT NOT NULL CHECK (provider_issuer <> ''),
  email_trusted BOOLEAN NOT NULL DEFAULT FALSE,
  suggested_nickname TEXT,
  return_to TEXT NOT NULL CHECK (return_to LIKE '/%' AND length(return_to) <= 512),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  expires_at TIMESTAMPTZ NOT NULL
)"
            ),
            format!("CREATE INDEX pending_signups_expires ON {q}.pending_signups (expires_at)"),
            // Which provider instance vouched for an account's subject (GitHub: its API origin;
            // OpenID Connect: the issuer). NULL for `local-cli` accounts. A provider id whose
            // issuer changed does not match the old accounts' subjects.
            format!(
                "ALTER TABLE {q}.accounts ADD COLUMN provider_issuer TEXT CHECK (provider_issuer <> '')"
            ),
        ],
    }
}

/// Version 4: device login (RFC 8628) for the `cosmea` CLI.
///
/// - `device_requests`: one row per `POST /auth/device/code`, keyed by the SHA-256 of the
///   device code (256 random bits, held only by the CLI); the user code is stored as a hash
///   too (unique, so one typed code names one request). `state` goes pending → approved or
///   denied once (a conditional UPDATE); the row is deleted when the CLI collects the outcome
///   (single use) or when it expires. `uid` names the request in the audit log.
/// - `device_attempts`: wrong user codes typed by signed-in people, per account and per client
///   address, for the attempt limit (only the window is kept; older rows are cleaned up).
fn v4(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 4,
        description: "Device login requests and wrong-code attempts",
        sql: vec![
            format!(
                "CREATE TABLE {q}.device_requests (
  device_code_hash BYTEA PRIMARY KEY CHECK (octet_length(device_code_hash) = 32),
  user_code_hash BYTEA NOT NULL UNIQUE CHECK (octet_length(user_code_hash) = 32),
  uid UUID NOT NULL UNIQUE,
  runner_name TEXT NOT NULL CHECK (runner_name ~ '^[A-Za-z0-9._-]{{1,64}}$'),
  client_name TEXT NOT NULL CHECK (length(client_name) BETWEEN 1 AND 64),
  client_version TEXT NOT NULL CHECK (length(client_version) BETWEEN 1 AND 32),
  requester TEXT NOT NULL DEFAULT '' CHECK (length(requester) <= 64),
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'approved', 'denied')),
  account_uid UUID REFERENCES {q}.accounts (uid),
  decided_at TIMESTAMPTZ,
  interval_secs INTEGER NOT NULL CHECK (interval_secs BETWEEN 1 AND 600),
  last_poll_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  expires_at TIMESTAMPTZ NOT NULL,
  CHECK ((state = 'pending') = (account_uid IS NULL AND decided_at IS NULL))
)"
            ),
            format!("CREATE INDEX device_requests_expires ON {q}.device_requests (expires_at)"),
            format!(
                "CREATE INDEX device_requests_requester ON {q}.device_requests (requester, expires_at)"
            ),
            // The account page reads the latest suspension's reason by target and action.
            format!("CREATE INDEX audit_log_target ON {q}.audit_log (target, action, id)"),
            format!(
                "CREATE TABLE {q}.device_attempts (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW},
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  address TEXT NOT NULL CHECK (length(address) <= 64)
)"
            ),
            format!(
                "CREATE INDEX device_attempts_account ON {q}.device_attempts (account_uid, at)"
            ),
            format!("CREATE INDEX device_attempts_address ON {q}.device_attempts (address, at)"),
        ],
    }
}

/// Version 5: who created which board team, for the per-account team quota
/// (`max_teams_created_per_account`). `team_uid` is the store's `teams.uid` (no foreign key:
/// the board tables are the store's); one row per team, written in the transaction of the
/// write that created the team.
fn v5(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 5,
        description: "Board team creators (per-account team quota)",
        sql: vec![
            format!(
                "CREATE TABLE {q}.board_team_creators (
  team_uid TEXT PRIMARY KEY,
  team TEXT NOT NULL,
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  created_at TIMESTAMPTZ NOT NULL DEFAULT {DB_NOW}
)"
            ),
            format!(
                "CREATE INDEX board_team_creators_account ON {q}.board_team_creators (account_uid)"
            ),
        ],
    }
}

/// Version 6: what Barycenter keeps beside the store's tasks and posts, keyed by
/// the store's ids (no foreign key into the store's tables), written in the transaction of the
/// board write: task type and decider with the lifecycle times (`task_meta`), one row per try
/// (`task_attempts`), the gravity ledger (`gravity_events`, append-only) and who wrote a post
/// (`post_meta`). Every time is `timestamptz` from the database clock.
fn v6(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 6,
        description: "Task type, decider, attempts, lifecycle times, gravity ledger, post origin",
        sql: vec![
            format!(
                "CREATE TABLE {q}.task_meta (
  task_uid TEXT PRIMARY KEY CHECK (length(task_uid) BETWEEN 1 AND 64),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  type TEXT NOT NULL DEFAULT 'other' CHECK (type IN ('requirements','research','design','implement','test','review','question','approval','ops','other')),
  decider TEXT NOT NULL DEFAULT 'issuer' CHECK (decider IN ('issuer','any_lead') OR decider ~ '^lead:[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$'),
  issuer_account_uid UUID REFERENCES {q}.accounts (uid),
  issuer_runner_uid UUID,
  written_by TEXT NOT NULL CHECK (written_by IN ('agent','person','unknown')),
  legacy BOOLEAN NOT NULL DEFAULT false,
  created_at TIMESTAMPTZ NOT NULL,
  lease_epoch BIGINT NOT NULL CHECK (lease_epoch >= 0),
  first_claimed_at TIMESTAMPTZ,
  started_at TIMESTAMPTZ,
  last_checkpoint_at TIMESTAMPTZ,
  submitted_at TIMESTAMPTZ,
  approved_at TIMESTAMPTZ,
  rejected_at TIMESTAMPTZ,
  cancelled_at TIMESTAMPTZ,
  failed_at TIMESTAMPTZ,
  finalized_at TIMESTAMPTZ,
  first_finalized_at TIMESTAMPTZ,
  reopen_count INTEGER NOT NULL DEFAULT 0 CHECK (reopen_count >= 0)
)"
            ),
            format!("CREATE INDEX task_meta_team_seq ON {q}.task_meta (team, seq)"),
            format!(
                "CREATE TABLE {q}.task_attempts (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task_uid TEXT NOT NULL REFERENCES {q}.task_meta (task_uid),
  n INTEGER NOT NULL CHECK (n >= 1),
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  runner_uid UUID,
  worker_name TEXT CHECK (length(worker_name) <= 128),
  product TEXT CHECK (length(product) <= 64),
  model TEXT CHECK (length(model) <= 128),
  lease_epoch BIGINT NOT NULL CHECK (lease_epoch >= 1),
  task_type TEXT NOT NULL,
  claimed_at TIMESTAMPTZ NOT NULL,
  started_at TIMESTAMPTZ,
  last_heartbeat_at TIMESTAMPTZ,
  last_checkpoint_at TIMESTAMPTZ,
  ended_at TIMESTAMPTZ,
  outcome TEXT CHECK (outcome IN ('done','submitted','failed','released','expired','cancelled','rejected')),
  error TEXT CHECK (length(error) <= 2000),
  tokens_input BIGINT NOT NULL CHECK (tokens_input >= 0),
  tokens_output BIGINT NOT NULL CHECK (tokens_output >= 0),
  tokens_cache_read BIGINT NOT NULL CHECK (tokens_cache_read >= 0),
  tokens_cache_write BIGINT NOT NULL CHECK (tokens_cache_write >= 0),
  cost_usd_estimate DOUBLE PRECISION CHECK (cost_usd_estimate >= 0),
  usage_source TEXT CHECK (usage_source IN ('cli_json','transcript','otel','unknown')),
  result_remote TEXT CHECK (length(result_remote) <= 512),
  result_branch TEXT CHECK (length(result_branch) <= 255),
  result_commit TEXT CHECK (length(result_commit) <= 128),
  CHECK ((outcome IS NULL) = (ended_at IS NULL)),
  UNIQUE (task_uid, n),
  UNIQUE (task_uid, lease_epoch)
)"
            ),
            format!(
                "CREATE UNIQUE INDEX task_attempts_one_open ON {q}.task_attempts (task_uid) WHERE ended_at IS NULL"
            ),
            format!("CREATE INDEX task_attempts_account ON {q}.task_attempts (account_uid)"),
            format!(
                "CREATE TABLE {q}.gravity_events (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  at TIMESTAMPTZ NOT NULL,
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  kind TEXT NOT NULL CHECK (kind IN ('work_approved','work_rejected','attempt_failed','lease_expired','task_cancelled','task_reopened','review_done')),
  points DOUBLE PRECISION,
  points_basis TEXT,
  team TEXT NOT NULL,
  task_uid TEXT NOT NULL,
  task_seq BIGINT NOT NULL,
  task_type TEXT NOT NULL,
  attempt_id BIGINT REFERENCES {q}.task_attempts (id),
  actor_account_uid UUID REFERENCES {q}.accounts (uid),
  detail JSONB NOT NULL DEFAULT '{{}}'::jsonb
)"
            ),
            format!(
                "CREATE INDEX gravity_events_account ON {q}.gravity_events (account_uid, id DESC)"
            ),
            format!(
                "CREATE FUNCTION {q}.gravity_events_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'gravity_events is append-only';
END
$$"
            ),
            format!(
                "CREATE TRIGGER gravity_events_append_only BEFORE UPDATE OR DELETE ON {q}.gravity_events
  FOR EACH ROW EXECUTE FUNCTION {q}.gravity_events_append_only()"
            ),
            format!(
                "CREATE TRIGGER gravity_events_no_truncate BEFORE TRUNCATE ON {q}.gravity_events
  FOR EACH STATEMENT EXECUTE FUNCTION {q}.gravity_events_append_only()"
            ),
            format!(
                "CREATE TABLE {q}.post_meta (
  post_uid TEXT PRIMARY KEY CHECK (length(post_uid) BETWEEN 1 AND 64),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  runner_uid UUID,
  written_by TEXT NOT NULL CHECK (written_by IN ('agent','person')),
  created_at TIMESTAMPTZ NOT NULL
)"
            ),
        ],
    }
}

/// Version 7: the change stream. `change_log` has one row per board change
/// (ids, seqs, kinds, state, type, the acting account: never post or task text), written in
/// the transaction of the board write. `change_head` is one row: `last` hands out the ids
/// (gapless, in commit order: the row stays locked from the id to the commit) and
/// `pruned_through` is the highest id the retention cleanup removed (a cursor below it gets
/// `reset`).
fn v7(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 7,
        description: "Change stream (change_log, change_head)",
        sql: vec![
            format!(
                "CREATE TABLE {q}.change_head (
  one BOOLEAN PRIMARY KEY DEFAULT true CHECK (one),
  last BIGINT NOT NULL CHECK (last >= 0),
  pruned_through BIGINT NOT NULL CHECK (pruned_through >= 0)
)"
            ),
            format!("INSERT INTO {q}.change_head (one, last, pruned_through) VALUES (true, 0, 0)"),
            format!(
                "CREATE TABLE {q}.change_log (
  id BIGINT PRIMARY KEY CHECK (id > 0),
  at TIMESTAMPTZ NOT NULL,
  team TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind ~ '^[a-z_.]{{1,40}}$'),
  task_seq BIGINT,
  post_seq BIGINT,
  task_type TEXT,
  state TEXT,
  actor_uid UUID,
  payload JSONB NOT NULL DEFAULT '{{}}'::jsonb CHECK (octet_length(payload::text) <= 2048)
)"
            ),
            format!("CREATE INDEX change_log_at ON {q}.change_log (at)"),
        ],
    }
}

/// Version 8: runner presence and what a task needs from a runner.
///
/// - `runner_presence`: one row per runner that reported itself (`PUT /v1/runner/presence`),
///   a side table of `runners` rather than columns on it: a heartbeat every 30 s per runner
///   then updates a small row of its own and never the row that token rotation, revocation
///   and the account pages lock and read. `last_seen_at` is the database clock of the latest
///   report; `serves_changed_at` moves only when products, types or repositories change.
///   `limited_until` maps a product to the time (database clock) its usage limit ends.
/// - `task_meta.product` / `task_meta.repository`: optional; what product the task wants and
///   which repository it works in (a name or remote URL, never a credential). NULL: any
///   product / no repository named.
fn v8(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 8,
        description: "Runner presence; product and repository on task meta",
        sql: vec![
            format!(
                "CREATE TABLE {q}.runner_presence (
  runner_uid UUID PRIMARY KEY REFERENCES {q}.runners (uid),
  products TEXT[] NOT NULL CHECK (cardinality(products) <= 8),
  types TEXT[] NOT NULL CHECK (cardinality(types) <= 10),
  repositories TEXT[] NOT NULL CHECK (cardinality(repositories) <= 64),
  pool_min INTEGER NOT NULL CHECK (pool_min BETWEEN 0 AND 64),
  pool_max INTEGER NOT NULL CHECK (pool_max BETWEEN 0 AND 64),
  workers_idle INTEGER NOT NULL CHECK (workers_idle BETWEEN 0 AND 1024),
  workers_busy INTEGER NOT NULL CHECK (workers_busy BETWEEN 0 AND 1024),
  memory_total BIGINT CHECK (memory_total >= 0),
  memory_free BIGINT CHECK (memory_free >= 0),
  limited_until JSONB NOT NULL DEFAULT '{{}}'::jsonb CHECK (jsonb_typeof(limited_until) = 'object' AND octet_length(limited_until::text) <= 2048),
  client_version TEXT NOT NULL CHECK (length(client_version) BETWEEN 1 AND 32),
  first_seen_at TIMESTAMPTZ NOT NULL,
  last_seen_at TIMESTAMPTZ NOT NULL,
  serves_changed_at TIMESTAMPTZ NOT NULL,
  CHECK (pool_min <= pool_max)
)"
            ),
            format!("CREATE INDEX runner_presence_seen ON {q}.runner_presence (last_seen_at)"),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN product TEXT CHECK (product ~ '^[a-z0-9][a-z0-9_-]{{0,31}}$')"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN repository TEXT CHECK (length(repository) BETWEEN 1 AND 512)"
            ),
        ],
    }
}

/// Version 9: the automatic permission decisions of an attempt, written by the
/// runner holding its lease (`POST …/attempt` with `permissions`, fenced by the lease epoch
/// like every attempt report). A bounded JSON object on the attempt rather than a table: the
/// record is read only with its attempt, is bounded per attempt (at most 100 refusals kept,
/// allowed calls counted), and needs no index of its own. Shape:
/// `{"refused": [{"tool", "rule", "at", "summary", "recordedAt"}], "refusedTotal", "allowed"}`.
fn v9(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 9,
        description: "Automatic permission decisions on attempts",
        sql: vec![format!(
            "ALTER TABLE {q}.task_attempts ADD COLUMN permissions JSONB NOT NULL DEFAULT '{{}}'::jsonb CHECK (jsonb_typeof(permissions) = 'object' AND octet_length(permissions::text) <= 65536)"
        )],
    }
}

/// Version 10: why an attempt ended when the server or the runner ended it
/// (`end_reason`, a short code; the closed set is `board_meta::END_REASONS`, checked in code,
/// the column only checks the code's shape), and the index the sweeper reads open attempts by
/// heartbeat with.
fn v10(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 10,
        description: "Attempt end reasons; open attempts by heartbeat for the sweeper",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN end_reason TEXT CHECK (end_reason ~ '^[a-z][a-z0-9_]{{0,39}}$')"
            ),
            format!(
                "CREATE INDEX task_attempts_open_heartbeat ON {q}.task_attempts (last_heartbeat_at) WHERE ended_at IS NULL"
            ),
        ],
    }
}

/// Version 11: failed attempts counted per task since the last reset
/// (`failures_since_reset`), and the `discarded` mark set when that count reaches the store's
/// `max_attempts` (`discarded_at`, `discard_reason`: the end reason of the failure that reached
/// it, a short code). The store's own state is never changed: views show `discarded`.
fn v11(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 11,
        description: "Failed attempts per task and the discarded mark",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN failures_since_reset INTEGER NOT NULL DEFAULT 0 CHECK (failures_since_reset >= 0)"
            ),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN discarded_at TIMESTAMPTZ"),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN discard_reason TEXT CHECK (discard_reason ~ '^[a-z][a-z0-9_]{{0,39}}$')"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_discarded_has_reason CHECK ((discarded_at IS NULL) = (discard_reason IS NULL))"
            ),
        ],
    }
}

/// Version 12: the supervision lease of a task (`supervisor_uid`, the account that
/// holds it, until `supervisor_lease_until`; `supervisor_epoch` goes up on every take), when a
/// review was last taken (`review_claimed_at`), when an issuer-decided task was first decided
/// by another lead because its issuer was silent (`orphan_fallback_at`), and the account's last
/// lead activity (`accounts.last_lead_activity_at`: board writes and decisions only, never
/// lease ticks, presence reports, streams or reads). Existing accounts start at the upgrade
/// time, so no task falls back right after the upgrade.
fn v12(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 12,
        description: "Supervision leases, the orphan fallback and lead activity",
        sql: vec![
            format!("ALTER TABLE {q}.task_meta ADD COLUMN supervisor_uid UUID"),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN supervisor_lease_until TIMESTAMPTZ"),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN supervisor_epoch BIGINT DEFAULT 0 NOT NULL CHECK (supervisor_epoch >= 0)"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_supervisor_has_lease CHECK ((supervisor_uid IS NULL) = (supervisor_lease_until IS NULL))"
            ),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN supervisor_taken_at TIMESTAMPTZ"),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN supervisor_by_fallback BOOLEAN DEFAULT false NOT NULL"
            ),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN review_claimed_at TIMESTAMPTZ"),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN orphan_fallback_at TIMESTAMPTZ"),
            format!("ALTER TABLE {q}.accounts ADD COLUMN last_lead_activity_at TIMESTAMPTZ"),
            format!("UPDATE {q}.accounts SET last_lead_activity_at = clock_timestamp()"),
        ],
    }
}

/// Version 13: a worker's questions about its task and their answers
/// (`task_questions`: one row per question, linked to the store's `question` post and, once
/// answered, its `decision` post; at most one open question per task), and the
/// question times on the task (`task_meta.question_asked_at`, `question_answered_at`: the last
/// question asked and answered).
fn v13(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 13,
        description: "Questions about a task and their answers",
        sql: vec![
            format!(
                "CREATE TABLE {q}.task_questions (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task_uid TEXT NOT NULL REFERENCES {q}.task_meta (task_uid),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  attempt_id BIGINT NOT NULL REFERENCES {q}.task_attempts (id),
  lease_epoch BIGINT NOT NULL CHECK (lease_epoch >= 1),
  question_post_uid TEXT NOT NULL CHECK (length(question_post_uid) BETWEEN 1 AND 64),
  question_post_seq BIGINT NOT NULL,
  asked_by_account UUID NOT NULL REFERENCES {q}.accounts (uid),
  asked_by_runner UUID NOT NULL,
  asked_at TIMESTAMPTZ NOT NULL,
  timeout_at TIMESTAMPTZ NOT NULL CHECK (timeout_at > asked_at),
  state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open','answered','expired','withdrawn')),
  answer_post_uid TEXT CHECK (length(answer_post_uid) BETWEEN 1 AND 64),
  answer_post_seq BIGINT,
  answered_by_account UUID REFERENCES {q}.accounts (uid),
  answered_by_kind TEXT CHECK (answered_by_kind IN ('person','agent')),
  answered_at TIMESTAMPTZ,
  closed_at TIMESTAMPTZ,
  close_reason TEXT CHECK (close_reason ~ '^[a-z][a-z0-9_]{{0,39}}$'),
  CHECK ((state = 'answered') = (answered_at IS NOT NULL)),
  CHECK ((answered_at IS NULL) = (answer_post_uid IS NULL)
     AND (answered_at IS NULL) = (answer_post_seq IS NULL)
     AND (answered_at IS NULL) = (answered_by_account IS NULL)
     AND (answered_at IS NULL) = (answered_by_kind IS NULL)),
  CHECK ((state IN ('expired','withdrawn')) = (closed_at IS NOT NULL)),
  CHECK ((closed_at IS NULL) = (close_reason IS NULL))
)"
            ),
            format!(
                "CREATE UNIQUE INDEX task_questions_one_open ON {q}.task_questions (task_uid) WHERE state = 'open'"
            ),
            format!(
                "CREATE INDEX task_questions_open_timeout ON {q}.task_questions (timeout_at) WHERE state = 'open'"
            ),
            format!("CREATE INDEX task_questions_task ON {q}.task_questions (task_uid, id)"),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN question_asked_at TIMESTAMPTZ"),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN question_answered_at TIMESTAMPTZ"),
        ],
    }
}

/// Version 14: the task's workspace kind (`workspace`: `local`, `git` or `none`;
/// NULL is today's `local`) and the ref its work starts from (`base_ref`), the task's own budget
/// (`budget_max_tokens`, `budget_max_cost_micros`: integers, the cost in micro-dollars, never a
/// float), when the workspace, repository or base ref last changed (`workspace_changed_at`: a
/// checkpoint without a remote from before it is no longer shown), where an attempt's last checkpoint was pushed (`checkpoint_remote`,
/// `checkpoint_branch`, `checkpoint_commit`, and `checkpoint_at`, when it was reported), and
/// the runner's measured usage of the attempt (`usage_detail`, a bounded object like v9's
/// `permissions`). The ref name and remote rules are checked in code (`board_meta`); the
/// columns check the kind, lengths, `agent/` and the commit's shape.
fn v14(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 14,
        description: "Workspace kind, base ref and budget on tasks; checkpoint location and usage detail on attempts",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN workspace TEXT CHECK (workspace IN ('local','git','none'))"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN base_ref TEXT CHECK (length(base_ref) BETWEEN 1 AND 200)"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN budget_max_tokens BIGINT CHECK (budget_max_tokens BETWEEN 1 AND 1000000000000)"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN budget_max_cost_micros BIGINT CHECK (budget_max_cost_micros BETWEEN 1 AND 1000000000000)"
            ),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN workspace_changed_at TIMESTAMPTZ"),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_workspace_fields CHECK (
  (workspace IS DISTINCT FROM 'git' OR repository IS NOT NULL)
  AND (workspace IS DISTINCT FROM 'none' OR (repository IS NULL AND base_ref IS NULL)))"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN checkpoint_remote TEXT CHECK (length(checkpoint_remote) BETWEEN 1 AND 512)"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN checkpoint_branch TEXT CHECK (checkpoint_branch LIKE 'agent/_%' AND length(checkpoint_branch) <= 200)"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN checkpoint_commit TEXT CHECK (checkpoint_commit ~ '^([0-9a-f]{{40}}|[0-9a-f]{{64}})$')"
            ),
            format!("ALTER TABLE {q}.task_attempts ADD COLUMN checkpoint_at TIMESTAMPTZ"),
            format!(
                "ALTER TABLE {q}.task_attempts ADD CONSTRAINT task_attempts_checkpoint_parts CHECK (
  (checkpoint_commit IS NULL) = (checkpoint_branch IS NULL)
  AND (checkpoint_commit IS NULL) = (checkpoint_at IS NULL)
  AND (checkpoint_commit IS NOT NULL OR checkpoint_remote IS NULL))"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN usage_detail JSONB NOT NULL DEFAULT '{{}}'::jsonb CHECK (jsonb_typeof(usage_detail) = 'object' AND octet_length(usage_detail::text) <= 16384)"
            ),
        ],
    }
}

/// Version 15: the answers kept for `Idempotency-Key` (`idempotency_keys`: per
/// account and key, the request's SHA-256 fingerprint, the answer's status (2xx or a 4xx
/// refusal, never 5xx or 429) and its exact body bytes, capped at 64 KiB, and when it was
/// kept; rows older than 24 h are removed by `barycenter cleanup` and the sweeper). No foreign
/// key to `accounts`: the row only answers its own account and expires in a day.
fn v15(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 15,
        description: "Answers kept for Idempotency-Key on board writes",
        sql: vec![
            format!(
                "CREATE TABLE {q}.idempotency_keys (
  account_uid UUID NOT NULL,
  key TEXT NOT NULL CHECK (key ~ '^[!-~]{{1,128}}$'),
  fingerprint BYTEA NOT NULL CHECK (octet_length(fingerprint) = 32),
  status SMALLINT NOT NULL CHECK (status BETWEEN 200 AND 299 OR (status BETWEEN 400 AND 499 AND status <> 429)),
  response BYTEA NOT NULL CHECK (octet_length(response) <= 65536),
  created_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (account_uid, key)
)"
            ),
            format!("CREATE INDEX idempotency_keys_created ON {q}.idempotency_keys (created_at)"),
        ],
    }
}

/// Version 16: a worker's requests for one action its permission profile refused
/// (`approval_requests`: the task, the attempt and lease epoch it was asked in, the runner and
/// account that asked, the tool and the profile rule that refused it, the risk class the
/// server computed from the rule, the runner's normalised action as a bounded summary and its
/// SHA-256, the state, when it was asked and when it expires, who decided it and whether a
/// person or an agent, and a bounded reason). At most one open request per task.
fn v16(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 16,
        description: "Approval requests with risk classes",
        sql: vec![
            format!(
                "CREATE TABLE {q}.approval_requests (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task_uid TEXT NOT NULL REFERENCES {q}.task_meta (task_uid),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  attempt_id BIGINT NOT NULL REFERENCES {q}.task_attempts (id),
  lease_epoch BIGINT NOT NULL CHECK (lease_epoch >= 1),
  runner_uid UUID NOT NULL,
  account_uid UUID NOT NULL REFERENCES {q}.accounts (uid),
  tool TEXT NOT NULL CHECK (tool ~ '^[A-Za-z]{{1,32}}$'),
  rule TEXT NOT NULL CHECK (rule ~ '^[a-z]+[.][a-z_]{{1,40}}$'),
  risk TEXT NOT NULL CHECK (risk IN ('low','high')),
  action_summary TEXT NOT NULL CHECK (octet_length(action_summary) BETWEEN 1 AND 320),
  action_hash TEXT NOT NULL CHECK (action_hash ~ '^[0-9a-f]{{64}}$'),
  state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open','approved','denied','expired','withdrawn')),
  requested_at TIMESTAMPTZ NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL CHECK (expires_at > requested_at),
  decided_by_account UUID REFERENCES {q}.accounts (uid),
  decided_by_kind TEXT CHECK (decided_by_kind IN ('person','agent')),
  decided_at TIMESTAMPTZ,
  reason TEXT CHECK (char_length(reason) BETWEEN 1 AND 500),
  closed_at TIMESTAMPTZ,
  close_reason TEXT CHECK (close_reason ~ '^[a-z][a-z0-9_]{{0,39}}$'),
  CHECK ((state IN ('approved','denied')) = (decided_at IS NOT NULL)),
  CHECK ((decided_at IS NULL) = (decided_by_account IS NULL)
     AND (decided_at IS NULL) = (decided_by_kind IS NULL)),
  CHECK (decided_at IS NOT NULL OR reason IS NULL),
  CHECK ((state IN ('expired','withdrawn')) = (closed_at IS NOT NULL)),
  CHECK ((closed_at IS NULL) = (close_reason IS NULL))
)"
            ),
            format!(
                "CREATE UNIQUE INDEX approval_requests_one_open ON {q}.approval_requests (task_uid) WHERE state = 'open'"
            ),
            format!(
                "CREATE INDEX approval_requests_open_expiry ON {q}.approval_requests (expires_at) WHERE state = 'open'"
            ),
            format!("CREATE INDEX approval_requests_task ON {q}.approval_requests (task_uid, id)"),
            format!("CREATE INDEX approval_requests_attempt ON {q}.approval_requests (attempt_id)"),
        ],
    }
}

/// Version 17: trust scope and capability class, enforced by the server.
/// `task_meta.scope` (`own`: only runners of the issuer's account; `any`: any member's runner
/// that accepts it) and `task_meta.capability` (`read`, `code`, `secrets`); existing tasks get
/// `own` / `code`, the safe defaults. `runner_presence.accepts_scope` (`own`, `any`),
/// `accepts_classes` (the classes the runner takes for other accounts: `read`, `code`; never
/// `secrets`) and `isolation` (`none`, `container`); existing runners get own-only / none.
/// `task_attempts.is_foreign` (the attempt's account is not the task's issuer account; shown
/// as `foreign`; `foreign` itself is an SQL keyword), false for every existing attempt. Two
/// partial indexes: open attempts per runner (the pool cap) and open foreign attempts by claim
/// time (the hold limit).
fn v17(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 17,
        description: "Trust scope, capability class, runner accepts and isolation, foreign attempts",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN scope TEXT NOT NULL DEFAULT 'own' CHECK (scope IN ('own','any'))"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN capability TEXT NOT NULL DEFAULT 'code' CHECK (capability IN ('read','code','secrets'))"
            ),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN accepts_scope TEXT NOT NULL DEFAULT 'own' CHECK (accepts_scope IN ('own','any'))"
            ),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN accepts_classes TEXT[] NOT NULL DEFAULT '{{}}' CHECK (accepts_classes <@ ARRAY['read','code']::text[])"
            ),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN isolation TEXT NOT NULL DEFAULT 'none' CHECK (isolation IN ('none','container'))"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN is_foreign BOOLEAN NOT NULL DEFAULT false"
            ),
            // Attempts made before v17 by another account than the task's issuer account (the
            // meta row's issuer, which `ensure_meta` set from the store's creator for older
            // tasks) are foreign too: the hold limit then applies to the open ones, counted from
            // their own `claimed_at`. A task with no issuer account has no foreign attempts.
            format!(
                "UPDATE {q}.task_attempts x SET is_foreign = true FROM {q}.task_meta m
  WHERE m.task_uid = x.task_uid AND m.issuer_account_uid IS NOT NULL
    AND m.issuer_account_uid <> x.account_uid"
            ),
            format!(
                "CREATE INDEX task_attempts_open_runner ON {q}.task_attempts (runner_uid) WHERE ended_at IS NULL"
            ),
            format!(
                "CREATE INDEX task_attempts_open_foreign ON {q}.task_attempts (claimed_at) WHERE ended_at IS NULL AND is_foreign"
            ),
        ],
    }
}

/// Version 18: budgets and prices on the server.
/// `task_attempts.cost_server_micros` (the server's own cost of the reported tokens at the
/// operator's prices; NULL: unknown), `ledger_tokens` / `ledger_cost_micros` (what the attempt
/// has already added to the daily ledger; existing attempts start with their current tokens and
/// a NULL cost baseline, so a report after the upgrade adds only what is new),
/// `usage_daily` (tokens and
/// server cost per issuer account and per runner's foreign work, by UTC day),
/// `account_budgets` (an admin's per-account daily limits), `failure_counts` (counted failures
/// per account and per runner), `runner_presence.foreign_daily_max_*` (a runner's declared cap
/// for other accounts' work). Every default is "no limit".
fn v18(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 18,
        description: "Server prices, daily usage ledger, daily limits, failure counts per member",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN cost_server_micros BIGINT CHECK (cost_server_micros >= 0)"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN ledger_tokens BIGINT DEFAULT 0 NOT NULL CHECK (ledger_tokens >= 0)"
            ),
            format!(
                "UPDATE {q}.task_attempts SET ledger_tokens = tokens_input + tokens_output + tokens_cache_read + tokens_cache_write"
            ),
            // NULL for existing attempts: their baseline cost is priced at the first report.
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN ledger_cost_micros BIGINT CHECK (ledger_cost_micros >= 0)"
            ),
            format!("ALTER TABLE {q}.task_attempts ALTER COLUMN ledger_cost_micros SET DEFAULT 0"),
            // What the attempt added to its issuer's row (a foreign attempt's share is capped).
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN issuer_ledger_tokens BIGINT DEFAULT 0 NOT NULL CHECK (issuer_ledger_tokens >= 0)"
            ),
            format!(
                "UPDATE {q}.task_attempts SET issuer_ledger_tokens = ledger_tokens"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN issuer_ledger_cost_micros BIGINT CHECK (issuer_ledger_cost_micros >= 0)"
            ),
            format!("ALTER TABLE {q}.task_attempts ALTER COLUMN issuer_ledger_cost_micros SET DEFAULT 0"),
            format!(
                "CREATE TABLE {q}.usage_daily (
  kind TEXT NOT NULL CHECK (kind IN ('issuer','runner')),
  subject UUID NOT NULL,
  day DATE NOT NULL,
  tokens BIGINT DEFAULT 0 NOT NULL CHECK (tokens >= 0),
  cost_micros BIGINT DEFAULT 0 NOT NULL CHECK (cost_micros >= 0),
  PRIMARY KEY (kind, subject, day)
)"
            ),
            format!(
                "CREATE TABLE {q}.account_budgets (
  account_uid UUID PRIMARY KEY REFERENCES {q}.accounts (uid),
  daily_max_tokens BIGINT CHECK (daily_max_tokens >= 1),
  daily_max_cost_micros BIGINT CHECK (daily_max_cost_micros >= 1),
  set_at TIMESTAMPTZ NOT NULL,
  set_by UUID NOT NULL
)"
            ),
            format!(
                "CREATE TABLE {q}.failure_counts (
  kind TEXT NOT NULL CHECK (kind IN ('account','runner')),
  subject UUID NOT NULL,
  counted BIGINT DEFAULT 0 NOT NULL CHECK (counted >= 0),
  foreign_counted BIGINT DEFAULT 0 NOT NULL CHECK (foreign_counted >= 0),
  PRIMARY KEY (kind, subject)
)"
            ),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN foreign_daily_max_tokens BIGINT CHECK (foreign_daily_max_tokens >= 1)"
            ),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN foreign_daily_max_cost_micros BIGINT CHECK (foreign_daily_max_cost_micros >= 1)"
            ),
        ],
    }
}

/// Version 19: the artifact store. `artifacts` (one row per stored file: the task,
/// the kind `base`/`checkpoint`/`result`, the attempt and lease epoch of a checkpoint or result,
/// the SHA-256 and size, the uploading runner and account, `writing` → `stored` → `deleting`;
/// at most one stored base per task and one stored result per attempt),
/// `artifact_uploads_daily` (bytes and uploads per runner per UTC day), and `bundle` among the
/// workspace kinds of `task_meta`. Files live in the configured folder, named by the row's id.
fn v19(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 19,
        description: "Artifact store (bundle workspace): artifacts, daily upload counts",
        sql: vec![
            format!(
                "CREATE TABLE {q}.artifacts (
  id UUID PRIMARY KEY,
  task_uid TEXT NOT NULL CHECK (length(task_uid) BETWEEN 1 AND 64),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('base','checkpoint','result')),
  attempt_id BIGINT,
  lease_epoch BIGINT,
  sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{{64}}$'),
  size BIGINT NOT NULL CHECK (size >= 0),
  uploader_runner_uid UUID NOT NULL,
  uploader_account_uid UUID NOT NULL,
  created_at TIMESTAMPTZ NOT NULL,
  stored_at TIMESTAMPTZ,
  missing_since TIMESTAMPTZ,
  state TEXT NOT NULL CHECK (state IN ('writing','stored','deleting')),
  CHECK ((kind = 'base') = (attempt_id IS NULL)),
  CHECK ((kind = 'base') = (lease_epoch IS NULL))
)"
            ),
            format!("CREATE INDEX artifacts_task ON {q}.artifacts (task_uid, kind)"),
            format!("CREATE INDEX artifacts_attempt ON {q}.artifacts (attempt_id) WHERE attempt_id IS NOT NULL"),
            format!(
                "CREATE UNIQUE INDEX artifacts_one_base ON {q}.artifacts (task_uid) WHERE kind = 'base' AND state = 'stored'"
            ),
            format!(
                "CREATE UNIQUE INDEX artifacts_one_result ON {q}.artifacts (attempt_id) WHERE kind = 'result' AND state = 'stored'"
            ),
            format!(
                "CREATE TABLE {q}.artifact_uploads_daily (
  runner_uid UUID NOT NULL,
  day DATE NOT NULL,
  bytes BIGINT DEFAULT 0 NOT NULL CHECK (bytes >= 0),
  uploads INTEGER DEFAULT 0 NOT NULL CHECK (uploads >= 0),
  PRIMARY KEY (runner_uid, day)
)"
            ),
            format!("ALTER TABLE {q}.task_meta DROP CONSTRAINT task_meta_workspace_check"),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_workspace_check CHECK (workspace IN ('local','git','none','bundle'))"
            ),
        ],
    }
}

/// Gravity scores. `gravity_events` gets two kinds (`attempt_released`: a release
/// that counted a failure; `task_discarded`: the failure that discarded a task), the facts the
/// scores need written with each event (`runner_uid`, `product`, `model`, `is_foreign` of the
/// attempt; `first_submission` of an approval or rejection; NULL on older rows, which are read
/// through their attempt), and an index on `at` for the bounded read. The append-only triggers
/// stay.
fn v20(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 20,
        description: "Gravity scores: event kinds, attempt facts on events, index on time",
        sql: vec![
            format!("ALTER TABLE {q}.gravity_events DROP CONSTRAINT gravity_events_kind_check"),
            format!(
                "ALTER TABLE {q}.gravity_events ADD CONSTRAINT gravity_events_kind_check CHECK (kind IN ('work_approved','work_rejected','attempt_failed','lease_expired','task_cancelled','task_reopened','review_done','attempt_released','task_discarded'))"
            ),
            format!(
                "ALTER TABLE {q}.gravity_events ADD COLUMN runner_uid UUID, ADD COLUMN product TEXT CHECK (length(product) <= 64),
  ADD COLUMN model TEXT CHECK (length(model) <= 128), ADD COLUMN is_foreign BOOLEAN, ADD COLUMN first_submission BOOLEAN"
            ),
            format!("CREATE INDEX gravity_events_at ON {q}.gravity_events (at)"),
        ],
    }
}

/// Personal block lists, automatic pause, priority. `account_blocks` (one row per
/// account, blocked account and direction: `issuer` "my tasks never go to their runners",
/// `executor` "my runners never take their tasks"; never oneself), the pause state on
/// `failure_counts` (`foreign_streak`: consecutive counted failures or hold-limit ends of
/// foreign attempts; `paused_until`, `paused_at`, `pause_reason`), and `task_meta.min_gravity_micros`
/// (the issuer's lowest account score for another account's runner).
fn v21(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 21,
        description: "Block lists, automatic pause state, task min_gravity",
        sql: vec![
            format!(
                "CREATE TABLE {q}.account_blocks (
  account_uid UUID NOT NULL,
  blocked_uid UUID NOT NULL,
  direction TEXT NOT NULL CHECK (direction IN ('issuer','executor')),
  created_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (account_uid, blocked_uid, direction),
  CHECK (account_uid <> blocked_uid)
)"
            ),
            format!("CREATE INDEX account_blocks_blocked ON {q}.account_blocks (blocked_uid, account_uid)"),
            format!(
                "ALTER TABLE {q}.failure_counts ADD COLUMN foreign_streak INTEGER DEFAULT 0 NOT NULL CHECK (foreign_streak >= 0),
  ADD COLUMN paused_until TIMESTAMPTZ, ADD COLUMN paused_at TIMESTAMPTZ,
  ADD COLUMN pause_reason TEXT CHECK (pause_reason ~ '^[a-z][a-z0-9_]{{0,39}}$')"
            ),
            format!("ALTER TABLE {q}.task_meta ADD COLUMN min_gravity_micros BIGINT"),
        ],
    }
}

/// Write-only acceptance of other accounts' `code` tasks.
/// `runner_presence.accepts_write_only` (the runner's presence `accepts.writeOnly`; existing
/// runners get false) and `task_attempts.write_only` (the attempt was granted through
/// write-only mode, set at claim; existing attempts get false).
fn v22(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 22,
        description: "Write-only acceptance: runner accepts write-only, attempt write-only mark",
        sql: vec![
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN accepts_write_only BOOLEAN DEFAULT false NOT NULL"
            ),
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN write_only BOOLEAN DEFAULT false NOT NULL"
            ),
        ],
    }
}

/// The same-company mark. `accounts.email_verified` (the stored email was
/// reported verified by the account's provider at its latest sign-in; existing accounts get
/// false until they sign in again, and the operator's CLI never sets it),
/// `runner_presence.accepts_company_only` (presence `accepts.companyOnly`; existing runners get
/// false) and `runner_presence.plan_kind` (presence `planKind`, informational; NULL when not
/// reported).
fn v23(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 23,
        description: "Same company: verified email mark, runner accepts company only, plan kind",
        sql: vec![
            format!("ALTER TABLE {q}.accounts ADD COLUMN email_verified BOOLEAN DEFAULT false NOT NULL"),
            format!(
                "ALTER TABLE {q}.runner_presence ADD COLUMN accepts_company_only BOOLEAN DEFAULT false NOT NULL,
  ADD COLUMN plan_kind TEXT CHECK (plan_kind IN ('api_key','cloud','company','consumer'))"
            ),
        ],
    }
}

/// The check round trip. `task_checks`: one row per check an executor's
/// attempt asks the issuer's side to run on one of its stored checkpoints, with its state,
/// who claimed it, and the outcome (exit code, capped output, duration). One open check per
/// attempt (unique partial index). `check_gates`: one row per issuer account, updated by every
/// check request before it counts, so the caps hold under any isolation level.
fn v24(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 24,
        description: "Check round trip: task_checks",
        sql: vec![
            format!(
                "CREATE TABLE {q}.task_checks (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task_uid TEXT NOT NULL REFERENCES {q}.task_meta (task_uid),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  attempt_id BIGINT NOT NULL REFERENCES {q}.task_attempts (id),
  lease_epoch BIGINT NOT NULL CHECK (lease_epoch >= 1),
  checkpoint_id UUID NOT NULL,
  issuer_uid UUID NOT NULL,
  requested_by_account UUID NOT NULL,
  requested_by_runner UUID NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('requested','running','passed','failed','error','refused','expired','closed')),
  requested_at TIMESTAMPTZ NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL,
  claimed_by_account UUID,
  claimed_by_runner UUID,
  claimed_at TIMESTAMPTZ,
  finished_at TIMESTAMPTZ,
  exit_code INTEGER,
  output TEXT CHECK (char_length(output) <= 16000),
  truncated BOOLEAN DEFAULT false NOT NULL,
  duration_ms BIGINT CHECK (duration_ms >= 0),
  close_reason TEXT CHECK (close_reason ~ '^[a-z][a-z0-9_]{{0,39}}$'),
  CHECK ((state = 'requested') = (claimed_at IS NULL) OR state IN ('expired','closed'))
)"
            ),
            format!(
                "CREATE UNIQUE INDEX task_checks_one_open ON {q}.task_checks (attempt_id) WHERE state IN ('requested','running')"
            ),
            format!("CREATE INDEX task_checks_task ON {q}.task_checks (task_uid, id)"),
            format!(
                "CREATE INDEX task_checks_issuer_open ON {q}.task_checks (issuer_uid) WHERE state IN ('requested','running')"
            ),
            format!(
                "CREATE INDEX task_checks_pair ON {q}.task_checks (issuer_uid, requested_by_account, requested_at)"
            ),
            format!(
                "CREATE TABLE {q}.check_gates (
  issuer_uid UUID PRIMARY KEY,
  requests BIGINT DEFAULT 0 NOT NULL CHECK (requests >= 0),
  last_request_at TIMESTAMPTZ
)"
            ),
        ],
    }
}

/// A neutral no-changes ending and the landing record.
/// `task_attempts.no_changes` (another account's bundle attempt ended "nothing needed
/// changing"; existing attempts get false).
fn v25(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 25,
        description: "No-changes ending and the landing record",
        sql: vec![
            format!(
                "ALTER TABLE {q}.task_attempts ADD COLUMN no_changes BOOLEAN DEFAULT false NOT NULL"
            ),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN allowed_paths TEXT[] DEFAULT '{{}}' NOT NULL
  CHECK (cardinality(allowed_paths) <= 64)"
            ),
            format!(
                "CREATE TABLE {q}.task_landings (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task_uid TEXT NOT NULL REFERENCES {q}.task_meta (task_uid),
  team TEXT NOT NULL,
  seq BIGINT NOT NULL,
  attempt_id BIGINT NOT NULL REFERENCES {q}.task_attempts (id),
  result_id UUID NOT NULL UNIQUE,
  sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{{64}}$'),
  issuer_uid UUID NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('held','confirmed','landed','refused')),
  reason TEXT CHECK (char_length(reason) <= 500),
  marks JSONB DEFAULT '[]'::jsonb NOT NULL,
  outside_allowed JSONB DEFAULT '[]'::jsonb NOT NULL,
  verdict TEXT CHECK (verdict IN ('pass','doubt','fail')),
  findings JSONB DEFAULT '[]'::jsonb NOT NULL,
  checks_state TEXT,
  check_id BIGINT,
  branch TEXT,
  commit_sha TEXT,
  posted_by_account UUID NOT NULL,
  posted_by_runner UUID NOT NULL,
  created_at TIMESTAMPTZ NOT NULL,
  updated_at TIMESTAMPTZ NOT NULL,
  landed_at TIMESTAMPTZ,
  decided_by_account UUID,
  decided_at TIMESTAMPTZ,
  revision BIGINT DEFAULT 1 NOT NULL CHECK (revision >= 1),
  was_held BOOLEAN DEFAULT false NOT NULL,
  superseded BOOLEAN DEFAULT false NOT NULL
)"
            ),
            format!("CREATE INDEX task_landings_task ON {q}.task_landings (task_uid, id)"),
        ],
    }
}

/// The issuer's own usage, apart. `usage_daily` gets the kind `issuer_own`: what the issuer
/// account's own runners reported on its tasks, written beside the `issuer` row (which keeps
/// every attempt's usage, own and foreign). Existing rows are kept as they are.
fn v26(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 26,
        description: "Daily ledger: the issuer's own usage apart",
        sql: vec![
            format!("ALTER TABLE {q}.usage_daily DROP CONSTRAINT usage_daily_kind_check"),
            format!(
                "ALTER TABLE {q}.usage_daily ADD CONSTRAINT usage_daily_kind_check CHECK (kind IN ('issuer','issuer_own','runner'))"
            ),
        ],
    }
}

/// Version 27: the `fork` workspace (fetched from the task's repository, pushed to an address of
/// the runner's own settings): `fork` among the workspace kinds, with a repository as `git`
/// has; the task's repository when a checkpoint was reported (`checkpoint_repository`: a fork's
/// checkpoint names another remote, so this says which repository it was made from; existing
/// attempts get none); and the remote of the task's result (`result_remote`).
fn v27(db_schema: &str) -> Step {
    let q = board_store::config::quote_ident(db_schema);
    Step {
        version: 27,
        description: "Fork workspace: the kind, a checkpoint's repository, a result's remote",
        sql: vec![
            format!("ALTER TABLE {q}.task_meta DROP CONSTRAINT task_meta_workspace_check"),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_workspace_check CHECK (workspace IN ('local','git','none','bundle','fork'))"
            ),
            format!("ALTER TABLE {q}.task_meta DROP CONSTRAINT task_meta_workspace_fields"),
            format!(
                "ALTER TABLE {q}.task_meta ADD CONSTRAINT task_meta_workspace_fields CHECK (
  (workspace IS DISTINCT FROM 'git' OR repository IS NOT NULL)
  AND (workspace IS DISTINCT FROM 'fork' OR repository IS NOT NULL)
  AND (workspace IS DISTINCT FROM 'none' OR (repository IS NULL AND base_ref IS NULL)))"
            ),
            format!("ALTER TABLE {q}.task_attempts ADD COLUMN checkpoint_repository TEXT"),
            format!(
                "ALTER TABLE {q}.task_meta ADD COLUMN result_remote TEXT CHECK (length(result_remote) BETWEEN 1 AND 512)"
            ),
        ],
    }
}

/// Every step this binary knows, in order.
pub fn all_steps(db_schema: &str) -> Vec<Step> {
    vec![
        v1(db_schema),
        v2(db_schema),
        v3(db_schema),
        v4(db_schema),
        v5(db_schema),
        v6(db_schema),
        v7(db_schema),
        v8(db_schema),
        v9(db_schema),
        v10(db_schema),
        v11(db_schema),
        v12(db_schema),
        v13(db_schema),
        v14(db_schema),
        v15(db_schema),
        v16(db_schema),
        v17(db_schema),
        v18(db_schema),
        v19(db_schema),
        v20(db_schema),
        v21(db_schema),
        v22(db_schema),
        v23(db_schema),
        v24(db_schema),
        v25(db_schema),
        v26(db_schema),
        v27(db_schema),
    ]
}

pub fn newer_message(stored: i64, code: i64) -> String {
    format!(
        "the database schema is at Barycenter schema version {stored}, newer than this binary knows ({code}): run a newer barycenter"
    )
}

/// The steps from `stored` (None: no Barycenter tables yet) up to [`SCHEMA_VERSION`]; refused
/// when the database is newer than this binary.
pub fn steps_from(stored: Option<i64>, db_schema: &str) -> Result<Vec<Step>, String> {
    steps_between(stored, SCHEMA_VERSION, db_schema)
}

/// The steps from `stored` up to `target` (tests use a lower target to build an old database).
pub fn steps_between(
    stored: Option<i64>,
    target: i64,
    db_schema: &str,
) -> Result<Vec<Step>, String> {
    let from = stored.unwrap_or(0);
    if from > SCHEMA_VERSION {
        return Err(newer_message(from, SCHEMA_VERSION));
    }
    Ok(all_steps(db_schema)
        .into_iter()
        .filter(|s| s.version > from && s.version <= target)
        .collect())
}

/// `server_version_num` → refused below PostgreSQL 14.
pub fn server_version_check(num: i32) -> Result<(), String> {
    if num >= MIN_SERVER_VERSION_NUM {
        return Ok(());
    }
    Err(format!(
        "PostgreSQL 14 or newer is required; this database server runs {}.{}",
        num / 10_000,
        num % 10_000
    ))
}

/// Why reading the database state failed: the database itself (unreachable, query error) or
/// what was found there (refused).
enum Fail {
    Db(String),
    Refused(String),
}

impl Fail {
    fn message(self) -> String {
        match self {
            Fail::Db(m) | Fail::Refused(m) => m,
        }
    }
}

async fn server_version_num(db: &Db, c: &mut PgConnection) -> Result<i32, Fail> {
    sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut *c)
        .await
        .map_err(|e| Fail::Db(db.err(e)))
}

async fn relation_exists(db: &Db, c: &mut PgConnection, name: &str) -> Result<bool, Fail> {
    let reg: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(db.s(&format!("@@.{name}")))
        .fetch_one(&mut *c)
        .await
        .map_err(|e| Fail::Db(db.err(e)))?;
    Ok(reg.is_some())
}

async fn schema_exists(db: &Db, c: &mut PgConnection) -> Result<bool, Fail> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(&db.schema)
        .fetch_one(&mut *c)
        .await
        .map_err(|e| Fail::Db(db.err(e)))
}

/// `board_meta.schema_version` (None: no board tables), read by the store
/// (`schema_version_on`); a schema with board table names but no `board_meta` is refused, as
/// the store refuses it.
async fn board_version(db: &Db, c: &mut PgConnection) -> Result<Option<i64>, Fail> {
    let v = board_store::pg::schema_version_on(c, &db.schema)
        .await
        .map_err(|e| store_fail(db, e))?;
    if v.is_none() {
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND c.relname = ANY($2) ORDER BY 1",
        )
        .bind(&db.schema)
        .bind(board_relations())
        .fetch_all(&mut *c)
        .await
        .map_err(|e| Fail::Db(db.err(e)))?;
        if !found.is_empty() {
            return Err(Fail::Refused(board_store::pg::foreign_message(
                &db.schema, &found,
            )));
        }
    }
    Ok(v)
}

/// Teams homed on another computer than this server ([`crate::board::BOARD_HOST`]): a board
/// schema that a desktop app also writes (or a copy of one). Barycenter serves only its own
/// teams, so such a schema is refused by `migrate` and by the full readiness check.
pub fn foreign_home_message(schema: &str, teams: &[String]) -> String {
    format!(
        "schema {schema} holds board teams homed on another computer ({}): this schema must belong to the server only; move those teams out or use another schema",
        teams.join(", ")
    )
}

async fn foreign_home_teams(db: &Db, c: &mut PgConnection) -> Result<Vec<String>, Fail> {
    sqlx::query_scalar(&db.s(
        "SELECT DISTINCT team FROM @@.teams WHERE home_host IS DISTINCT FROM $1 ORDER BY team LIMIT 5",
    ))
    .bind(crate::board::BOARD_HOST)
    .fetch_all(&mut *c)
    .await
    .map_err(|e| Fail::Db(db.err(e)))
}

/// `barycenter_meta.schema_version` (None: no Barycenter tables). Refused: a meta table
/// without its row, or a `barycenter_migrations` table without `barycenter_meta`.
async fn own_version(db: &Db, c: &mut PgConnection) -> Result<Option<i64>, Fail> {
    if relation_exists(db, c, "barycenter_meta").await? {
        let v: Option<i64> = sqlx::query_scalar(
            &db.s("SELECT schema_version FROM @@.barycenter_meta WHERE singleton"),
        )
        .fetch_optional(&mut *c)
        .await
        .map_err(|e| Fail::Db(db.err(e)))?;
        return match v {
            Some(v) => Ok(Some(v)),
            None => Err(Fail::Refused(format!(
                "schema {} has a barycenter_meta table without its row: it was not set up by `barycenter migrate`, or it was damaged; restore it from a backup or use an empty schema",
                db.schema
            ))),
        };
    }
    if relation_exists(db, c, "barycenter_migrations").await? {
        return Err(Fail::Refused(format!(
            "schema {} already contains a table barycenter_migrations that barycenter did not create (there is no barycenter_meta): choose an empty schema",
            db.schema
        )));
    }
    Ok(None)
}

/// What `migrate` will do (or did).
#[derive(Debug)]
pub struct Plan {
    pub schema: String,
    pub schema_exists: bool,
    /// Board tables: stored version (None: none yet) and the store's steps to run.
    pub board_from: Option<i64>,
    pub board_steps: Vec<board_store::pg::Step>,
    /// Barycenter's tables.
    pub from: Option<i64>,
    pub steps: Vec<Step>,
    /// The version Barycenter's tables are at after the steps ([`SCHEMA_VERSION`] except in tests).
    pub target: i64,
}

impl Plan {
    pub fn up_to_date(&self) -> bool {
        self.steps.is_empty() && self.board_steps.is_empty()
    }

    /// The plan as text: every SQL statement that will run, in order.
    pub fn render(&self) -> String {
        let ver = |v: Option<i64>| v.map(|v| v.to_string()).unwrap_or_else(|| "none".into());
        let mut out = format!(
            "schema \"{}\" ({})\n\n",
            self.schema,
            if self.schema_exists {
                "exists"
            } else {
                "will be created"
            }
        );
        out.push_str(&format!(
            "Board tables (board-store): version {} -> {BOARD_SCHEMA_VERSION}\n",
            ver(self.board_from)
        ));
        if self.board_steps.is_empty() {
            out.push_str("  up to date\n");
        }
        if !self.schema_exists {
            out.push_str(&format!(
                "\nCREATE SCHEMA IF NOT EXISTS {};\n",
                board_store::config::quote_ident(&self.schema)
            ));
        }
        for step in &self.board_steps {
            out.push_str(&format!(
                "\n-- board step {}: {}\n",
                step.version, step.description
            ));
            for sql in &step.sql {
                out.push_str(sql);
                out.push_str(";\n");
            }
        }
        if !self.board_steps.is_empty() {
            out.push_str(&format!(
                "-- then: board_meta schema_version = {BOARD_SCHEMA_VERSION} (and server_uid, created_at, created_by_app_version when missing)\n"
            ));
        }
        out.push_str(&format!(
            "\nBarycenter tables: version {} -> {}\n",
            ver(self.from),
            self.target
        ));
        if self.steps.is_empty() {
            out.push_str("  up to date\n");
        }
        for step in &self.steps {
            out.push_str(&format!(
                "\n-- barycenter step {}: {}\n",
                step.version, step.description
            ));
            for sql in &step.sql {
                out.push_str(sql);
                out.push_str(";\n");
            }
            out.push_str(&format!(
                "-- then: record step {} in barycenter_migrations; barycenter_meta schema_version = {}\n",
                step.version, self.target
            ));
        }
        if !self.up_to_date() {
            out.push_str(
                "\nAll of it runs in one transaction under the schema's migration lock.\n",
            );
        }
        out
    }
}

/// Read the state and work out the plan (on `c`, inside or outside a transaction).
async fn make_plan(db: &Db, c: &mut PgConnection, target: i64) -> Result<Plan, Fail> {
    server_version_check(server_version_num(db, c).await?).map_err(Fail::Refused)?;
    let exists = schema_exists(db, c).await?;
    let (board_from, from) = if exists {
        (board_version(db, c).await?, own_version(db, c).await?)
    } else {
        (None, None)
    };
    if board_from.is_some() {
        let foreign = foreign_home_teams(db, c).await?;
        if !foreign.is_empty() {
            return Err(Fail::Refused(foreign_home_message(&db.schema, &foreign)));
        }
    }
    let board_steps =
        board_store::pg::steps_in_schema(&db.schema, board_from).map_err(|e| store_fail(db, e))?;
    let steps = steps_between(from, target, &db.schema).map_err(Fail::Refused)?;
    Ok(Plan {
        schema: db.schema.clone(),
        schema_exists: exists,
        board_from,
        board_steps,
        from,
        steps,
        target: target.max(from.unwrap_or(0)),
    })
}

/// Plan without changing anything. Refused when the server is older than PostgreSQL 14, when
/// either part of the schema is newer than this binary, or when the schema holds tables that
/// neither the board nor Barycenter created.
pub async fn plan(db: &Db) -> Result<Plan, String> {
    plan_to(db, SCHEMA_VERSION).await
}

async fn plan_to(db: &Db, target: i64) -> Result<Plan, String> {
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    make_plan(db, &mut c, target).await.map_err(Fail::message)
}

/// Apply the plan in one transaction under the migration lock (bounded by the session's
/// `lock_timeout`); the state is read again under the lock, so a second `migrate` that waited
/// finds nothing left to do.
pub async fn apply(db: &Db) -> Result<Plan, String> {
    apply_to(db, SCHEMA_VERSION).await
}

/// [`apply`] up to Barycenter schema version `target` only. For tests that need a database as
/// an older binary left it (to check the upgrade path); `migrate` always uses [`apply`]. A
/// target beyond [`SCHEMA_VERSION`] is refused.
#[doc(hidden)]
pub async fn apply_to(db: &Db, target: i64) -> Result<Plan, String> {
    if !(1..=SCHEMA_VERSION).contains(&target) {
        return Err(format!(
            "target schema version {target} is not between 1 and {SCHEMA_VERSION}"
        ));
    }
    let planned = plan_to(db, target).await?;
    if planned.up_to_date() {
        return Ok(planned);
    }
    let mut c = db.pool.acquire().await.map_err(|e| db.err(e))?;
    let mut tx = c.begin().await.map_err(|e| db.err(e))?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(lock_key(&db.schema))
        .execute(&mut *tx)
        .await
        .map_err(|e| db.err(e))?;
    let plan = make_plan(db, &mut tx, target)
        .await
        .map_err(Fail::message)?;
    let version = env!("CARGO_PKG_VERSION");
    if !plan.schema_exists {
        // `migrate_on` never creates the schema; only a role with CREATE on the database
        // gets here (an existing schema skips this, so a schema owner needs no more).
        sqlx::query(&format!(
            "CREATE SCHEMA IF NOT EXISTS {}",
            board_store::config::quote_ident(&db.schema)
        ))
        .execute(&mut *tx)
        .await
        .map_err(|e| db.err(e))?;
    }
    if !plan.board_steps.is_empty() {
        // The store's steps and its board_meta rows, in this transaction.
        board_store::pg::migrate_on(&mut tx, &db.schema, &format!("barycenter {version}"))
            .await
            .map_err(|e| store_fail(db, e).message())?;
    }
    for step in &plan.steps {
        for sql in &step.sql {
            sqlx::query(sql)
                .execute(&mut *tx)
                .await
                .map_err(|e| db.err(e))?;
        }
        sqlx::query(&db.s(
            "INSERT INTO @@.barycenter_migrations (version, description, applied_by_version) VALUES ($1, $2, $3)",
        ))
        .bind(step.version)
        .bind(step.description)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map_err(|e| db.err(e))?;
    }
    if !plan.steps.is_empty() {
        sqlx::query(&db.s(&format!(
            "INSERT INTO @@.barycenter_meta (singleton, schema_version, created_by_version) VALUES (TRUE, $1, $2)
             ON CONFLICT (singleton) DO UPDATE SET schema_version = excluded.schema_version, updated_at = {DB_NOW}"
        )))
        .bind(plan.target)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map_err(|e| db.err(e))?;
    }
    tx.commit().await.map_err(|e| db.err(e))?;
    Ok(plan)
}

/// Client-safe reasons for `/ready` (no SQL, no connection details; details go to the log).
pub const UNREACHABLE: &str = "database unreachable";
pub const UNUSABLE: &str = "database schema not usable: see the server log";
pub const FOREIGN_TEAMS: &str =
    "database holds board teams homed on another computer: see the server log";
pub const TOO_OLD: &str = "database server too old: PostgreSQL 14 or newer is required";

/// The result of a full check of the database against this binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Ready,
    /// Not usable now; `reason` is safe to show a client.
    NotReady {
        reason: String,
    },
    /// Migrated by a newer Barycenter: this binary must not run against it.
    Newer(String),
}

/// Full check: server version, Barycenter's schema version and the board tables' version.
pub async fn check(db: &Db) -> Check {
    let not_ready = |reason: &str| Check::NotReady {
        reason: reason.to_string(),
    };
    let from_fail = |f: Fail, what: &str| match f {
        Fail::Db(m) => {
            tracing::warn!(error = %m, "readiness: cannot read the {what}");
            not_ready(UNREACHABLE)
        }
        Fail::Refused(m) => {
            tracing::warn!(error = %m, "readiness: the {what} is not usable");
            not_ready(UNUSABLE)
        }
    };
    let mut c = match db.pool.acquire().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %db.err(e), "readiness: cannot connect");
            return not_ready(UNREACHABLE);
        }
    };
    match server_version_num(db, &mut c).await {
        Ok(num) => {
            if let Err(m) = server_version_check(num) {
                tracing::warn!(error = %m, "readiness: database server too old");
                return not_ready(TOO_OLD);
            }
        }
        Err(f) => return from_fail(f, "server version"),
    }
    let ours = match own_version(db, &mut c).await {
        Ok(v) => v,
        Err(f) => return from_fail(f, "Barycenter schema version"),
    };
    if let Some(v) = ours.filter(|v| *v > SCHEMA_VERSION) {
        return Check::Newer(newer_message(v, SCHEMA_VERSION));
    }
    let board = match board_version(db, &mut c).await {
        Ok(v) => v,
        Err(f) => return from_fail(f, "board schema version"),
    };
    if board.is_some() {
        match foreign_home_teams(db, &mut c).await {
            Ok(t) if t.is_empty() => {}
            Ok(t) => {
                tracing::warn!(error = %foreign_home_message(&db.schema, &t), "readiness: the board tables are not usable");
                return not_ready(FOREIGN_TEAMS);
            }
            Err(f) => return from_fail(f, "board teams"),
        }
    }
    if let Some(v) = board.filter(|v| *v > BOARD_SCHEMA_VERSION) {
        return Check::Newer(format!(
            "the board tables are at version {v}, newer than this binary knows ({BOARD_SCHEMA_VERSION}): run a newer barycenter"
        ));
    }
    match version_reason("database schema", ours, SCHEMA_VERSION)
        .and_then(|_| version_reason("board tables", board, BOARD_SCHEMA_VERSION))
    {
        Ok(()) => Check::Ready,
        Err(reason) => Check::NotReady { reason },
    }
}

/// The cheap check once the schema was verified: one `SELECT 1`.
pub async fn ping(db: &Db) -> Result<(), String> {
    sqlx::query("SELECT 1")
        .execute(&db.pool)
        .await
        .map(|_| ())
        .map_err(|e| {
            tracing::warn!(error = %db.err(e), "readiness: SELECT 1 failed");
            UNREACHABLE.to_string()
        })
}

/// The client-safe reason a stored version does not match the one this binary needs.
pub fn version_reason(what: &str, stored: Option<i64>, code: i64) -> Result<(), String> {
    match stored {
        Some(v) if v == code => Ok(()),
        None => Err(format!("{what} not set up: run `barycenter migrate`")),
        Some(v) if v > code => Err(format!(
            "{what} version {v} is newer than this binary knows ({code}): update barycenter"
        )),
        Some(v) => Err(format!(
            "{what} version {v} is older than this binary needs ({code}): run `barycenter migrate`"
        )),
    }
}

/// Run when `serve` starts. A database migrated by a newer binary is refused outright (an old
/// binary must not write to it). Unreachable, too old or not yet migrated only warns (`/ready`
/// reports it). `Ok(true)`: the schema was verified, `/ready` only pings from now on.
pub async fn startup_check(db: &Db) -> Result<bool, String> {
    match check(db).await {
        Check::Ready => Ok(true),
        Check::Newer(m) => Err(m),
        Check::NotReady { reason } => {
            tracing::warn!(%reason, "not ready; /ready reports 503 until this is fixed");
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_schema_gets_every_step_and_a_current_one_none() {
        assert_eq!(
            steps_from(None, "barycenter").unwrap().len(),
            all_steps("barycenter").len()
        );
        assert!(steps_from(Some(SCHEMA_VERSION), "barycenter")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let e = steps_from(Some(SCHEMA_VERSION + 1), "barycenter").unwrap_err();
        assert!(
            e.contains("newer") && e.contains("run a newer barycenter"),
            "{e}"
        );
    }

    #[test]
    fn version_7_adds_the_change_log_and_its_one_row_counter() {
        let v7 = all_steps("team_one")[6].clone();
        assert_eq!(v7.version, 7);
        let sql = v7.sql.join("\n");
        assert!(sql.contains("CREATE TABLE \"team_one\".change_head ("));
        assert!(sql.contains("one BOOLEAN PRIMARY KEY DEFAULT true CHECK (one)"));
        assert!(sql.contains(
            "INSERT INTO \"team_one\".change_head (one, last, pruned_through) VALUES (true, 0, 0)"
        ));
        assert!(sql.contains("CREATE TABLE \"team_one\".change_log ("));
        assert!(sql.contains("id BIGINT PRIMARY KEY CHECK (id > 0)"));
        assert!(sql.contains("at TIMESTAMPTZ NOT NULL"));
        assert!(sql.contains("CHECK (kind ~ '^[a-z_.]{1,40}$')"));
        assert!(sql.contains("CHECK (octet_length(payload::text) <= 2048)"));
        assert!(sql.contains("CREATE INDEX change_log_at"));
        // No text column for post or task content.
        for col in ["title", "body", "text", "summary"] {
            assert!(!sql.contains(&format!("  {col} ")), "{col}");
        }
    }

    #[test]
    fn own_tables_use_timestamptz_from_the_database_clock_and_no_if_not_exists() {
        let sql = all_steps("team_one")
            .into_iter()
            .flat_map(|s| s.sql)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sql.contains("CREATE TABLE \"team_one\".barycenter_meta ("));
        assert!(sql.contains("TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()"));
        assert!(!sql.contains("IF NOT EXISTS"));
        assert!(!sql.contains("BIGINT NOT NULL DEFAULT"));
        assert!(!sql.contains("CREATE SCHEMA"));
    }

    #[test]
    fn version_2_adds_the_account_tables_after_version_1() {
        let steps = all_steps("team_one");
        assert_eq!(
            steps.iter().map(|s| s.version).collect::<Vec<_>>(),
            vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
                24, 25, 26, 27
            ]
        );
        assert_eq!(steps_from(Some(1), "team_one").unwrap().len(), 26);
        assert_eq!(steps_between(Some(1), 2, "team_one").unwrap().len(), 1);
        assert_eq!(steps_between(None, 1, "team_one").unwrap().len(), 1);
        let v2 = steps[1].sql.join("\n");
        for table in ["accounts", "runners", "access_tokens", "audit_log"] {
            assert!(
                v2.contains(&format!("CREATE TABLE \"team_one\".{table} (")),
                "{table}"
            );
        }
        // Only the hash is stored; one live token per runner.
        assert!(v2.contains("token_hash BYTEA NOT NULL UNIQUE"));
        assert!(!v2.contains("token TEXT"));
        assert!(v2.contains("ON \"team_one\".access_tokens (runner_uid) WHERE revoked_at IS NULL"));
        // The nickname rule in the database matches the one in Rust.
        assert!(v2.contains("nickname ~ '^[A-Za-z0-9_-]{2,32}$'"));
    }

    #[test]
    fn version_3_adds_the_sign_in_tables_with_hashes_only() {
        let v3 = all_steps("team_one")[2].sql.join("\n");
        for table in ["sessions", "pending_logins", "pending_signups"] {
            assert!(
                v3.contains(&format!("CREATE TABLE \"team_one\".{table} (")),
                "{table}"
            );
        }
        assert!(v3.contains("id_hash BYTEA PRIMARY KEY CHECK (octet_length(id_hash) = 32)"));
        assert!(v3.contains("state_hash BYTEA PRIMARY KEY"));
        assert!(!v3.contains("session_id TEXT") && !v3.contains("state TEXT"));
    }

    #[test]
    fn version_4_adds_device_login_with_hashes_only() {
        let v4 = all_steps("team_one")[3].sql.join("\n");
        for table in ["device_requests", "device_attempts"] {
            assert!(
                v4.contains(&format!("CREATE TABLE \"team_one\".{table} (")),
                "{table}"
            );
        }
        assert!(v4.contains("device_code_hash BYTEA PRIMARY KEY"));
        assert!(v4.contains("user_code_hash BYTEA NOT NULL UNIQUE"));
        assert!(!v4.contains("device_code TEXT") && !v4.contains("user_code TEXT"));
        // The runner name rule is the same as for runners (v2).
        assert!(v4.contains("runner_name ~ '^[A-Za-z0-9._-]{1,64}$'"));
        // Earlier steps are unchanged by this one.
        assert_eq!(all_steps("team_one")[2].version, 3);
    }

    #[test]
    fn version_6_adds_the_m1e_tables_and_leaves_earlier_steps_alone() {
        let steps = all_steps("team_one");
        assert_eq!(steps[4].version, 5);
        let v6 = steps[5].sql.join("\n");
        for table in ["task_meta", "task_attempts", "gravity_events", "post_meta"] {
            assert!(
                v6.contains(&format!("CREATE TABLE \"team_one\".{table} (")),
                "{table}"
            );
        }
        // One open attempt per task; gravity events cannot be changed or removed.
        assert!(v6.contains("(task_uid) WHERE ended_at IS NULL"));
        assert!(v6.contains("BEFORE UPDATE OR DELETE ON \"team_one\".gravity_events"));
        assert!(v6.contains("first_claimed_at TIMESTAMPTZ"));
        assert!(!v6.contains("_at BIGINT"));
    }

    #[test]
    fn version_8_adds_runner_presence_beside_runners_and_task_product_repository() {
        let steps = all_steps("team_one");
        assert_eq!(steps[6].version, 7);
        let v8 = steps[7].sql.join("\n");
        assert_eq!(steps[7].version, 8);
        assert!(v8.contains("CREATE TABLE \"team_one\".runner_presence ("));
        assert!(v8.contains("runner_uid UUID PRIMARY KEY REFERENCES \"team_one\".runners (uid)"));
        assert!(v8.contains("last_seen_at TIMESTAMPTZ NOT NULL"));
        assert!(v8.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN product TEXT"));
        assert!(v8.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN repository TEXT"));
        // No token material and no workers table yet.
        assert!(!v8.contains("token"));
        assert!(!v8.contains(".workers ("));
    }

    #[test]
    fn version_9_adds_a_bounded_permission_record_on_attempts() {
        let steps = all_steps("team_one");
        assert_eq!(steps[8].version, 9);
        let v9 = steps[8].sql.join("\n");
        assert!(v9.contains("ALTER TABLE \"team_one\".task_attempts ADD COLUMN permissions JSONB NOT NULL DEFAULT '{}'::jsonb"));
        assert!(v9.contains("octet_length(permissions::text) <= 65536"));
        assert!(!v9.contains("CREATE TABLE"));
    }

    #[test]
    fn version_10_adds_end_reasons_and_the_sweepers_index() {
        let steps = all_steps("team_one");
        assert_eq!(steps[9].version, 10);
        let v10 = steps[9].sql.join("\n");
        assert!(v10.contains("ALTER TABLE \"team_one\".task_attempts ADD COLUMN end_reason TEXT"));
        assert!(v10.contains("end_reason ~ '^[a-z][a-z0-9_]{0,39}$'"));
        assert!(v10.contains(
            "CREATE INDEX task_attempts_open_heartbeat ON \"team_one\".task_attempts (last_heartbeat_at) WHERE ended_at IS NULL"
        ));
        assert!(!v10.contains("CREATE TABLE"));
    }

    #[test]
    fn version_11_counts_failures_and_marks_discarded_tasks() {
        let steps = all_steps("team_one");
        assert_eq!(steps[10].version, 11);
        let v11 = steps[10].sql.join("\n");
        assert!(v11.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN failures_since_reset INTEGER NOT NULL DEFAULT 0"));
        assert!(v11.contains("ADD COLUMN discarded_at TIMESTAMPTZ"));
        assert!(v11.contains("discard_reason ~ '^[a-z][a-z0-9_]{0,39}$'"));
        assert!(v11.contains("(discarded_at IS NULL) = (discard_reason IS NULL)"));
        assert!(!v11.contains("CREATE TABLE"));
        assert!(!v11.contains(".tasks "));
    }

    #[test]
    fn version_12_adds_supervision_and_lead_activity() {
        let steps = all_steps("team_one");
        assert_eq!(steps[11].version, 12);
        let v12 = steps[11].sql.join("\n");
        assert!(v12.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN supervisor_uid UUID"));
        assert!(v12.contains("ADD COLUMN supervisor_lease_until TIMESTAMPTZ"));
        assert!(v12
            .contains("supervisor_epoch BIGINT DEFAULT 0 NOT NULL CHECK (supervisor_epoch >= 0)"));
        assert!(v12.contains("(supervisor_uid IS NULL) = (supervisor_lease_until IS NULL)"));
        assert!(v12.contains("ADD COLUMN review_claimed_at TIMESTAMPTZ"));
        assert!(v12.contains("ADD COLUMN supervisor_taken_at TIMESTAMPTZ"));
        assert!(v12.contains("supervisor_by_fallback BOOLEAN DEFAULT false NOT NULL"));
        assert!(v12.contains("ADD COLUMN orphan_fallback_at TIMESTAMPTZ"));
        assert!(v12.contains(
            "ALTER TABLE \"team_one\".accounts ADD COLUMN last_lead_activity_at TIMESTAMPTZ"
        ));
        assert!(v12.contains("SET last_lead_activity_at = clock_timestamp()"));
        assert!(!v12.contains("CREATE TABLE"));
        assert!(!v12.contains(".tasks "));
    }

    #[test]
    fn version_14_adds_workspace_budget_and_checkpoint_columns_only() {
        let steps = all_steps("team_one");
        assert_eq!(steps.len() as i64, SCHEMA_VERSION);
        let v14 = steps[13].sql.join("\n");
        assert_eq!(steps[13].version, 14);
        assert!(v14.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN workspace TEXT CHECK (workspace IN ('local','git','none'))"));
        assert!(v14.contains("ADD COLUMN base_ref TEXT"));
        assert!(v14.contains("ADD COLUMN budget_max_tokens BIGINT"));
        assert!(v14.contains("ADD COLUMN budget_max_cost_micros BIGINT"));
        assert!(!v14.contains("DOUBLE") && !v14.contains("REAL") && !v14.contains("FLOAT"));
        assert!(v14
            .contains("ALTER TABLE \"team_one\".task_attempts ADD COLUMN checkpoint_remote TEXT"));
        assert!(v14.contains("checkpoint_branch LIKE 'agent/_%'"));
        assert!(v14.contains("'^([0-9a-f]{40}|[0-9a-f]{64})$'"));
        assert!(v14.contains("ADD COLUMN usage_detail JSONB NOT NULL DEFAULT '{}'::jsonb"));
        assert!(!v14.contains("CREATE TABLE"));
        assert!(!v14.contains(".tasks "));
    }

    #[test]
    fn version_15_adds_only_the_idempotency_keys_table() {
        let steps = all_steps("team_one");
        assert_eq!(steps.len() as i64, SCHEMA_VERSION);
        assert_eq!(steps[14].version, 15);
        let v15 = steps[14].sql.join("\n");
        assert!(v15.contains("CREATE TABLE \"team_one\".idempotency_keys ("));
        assert!(v15.contains("PRIMARY KEY (account_uid, key)"));
        assert!(v15.contains("key ~ '^[!-~]{1,128}$'"));
        assert!(v15.contains("octet_length(fingerprint) = 32"));
        assert!(v15.contains("octet_length(response) <= 65536"));
        assert!(v15.contains(
            "CREATE INDEX idempotency_keys_created ON \"team_one\".idempotency_keys (created_at)"
        ));
        assert!(!v15.contains("ALTER TABLE"));
        assert!(!v15.contains(".tasks "));
    }

    #[test]
    fn version_17_adds_scope_capability_accepts_and_foreign_with_safe_defaults() {
        let steps = all_steps("team_one");
        assert_eq!(steps[16].version, 17);
        let v17 = steps[16].sql.join("\n");
        assert!(v17.contains("scope TEXT NOT NULL DEFAULT 'own' CHECK (scope IN ('own','any'))"));
        assert!(v17.contains("capability TEXT NOT NULL DEFAULT 'code'"));
        assert!(v17.contains("accepts_scope TEXT NOT NULL DEFAULT 'own'"));
        assert!(v17.contains("accepts_classes <@ ARRAY['read','code']::text[]"));
        assert!(v17.contains("isolation TEXT NOT NULL DEFAULT 'none'"));
        assert!(v17.contains("is_foreign BOOLEAN NOT NULL DEFAULT false"));
        assert!(!v17.contains("CREATE TABLE"));
    }

    #[test]
    fn version_18_adds_prices_ledger_limits_and_failure_counts_with_no_limit_by_default() {
        let steps = all_steps("team_one");
        assert_eq!(steps[17].version, 18);
        let v18 = steps[17].sql.join("\n");
        assert!(v18.contains("cost_server_micros BIGINT CHECK (cost_server_micros >= 0)"));
        assert!(v18.contains("CREATE TABLE \"team_one\".usage_daily ("));
        assert!(v18.contains("PRIMARY KEY (kind, subject, day)"));
        assert!(v18.contains("CREATE TABLE \"team_one\".account_budgets ("));
        assert!(v18.contains("CREATE TABLE \"team_one\".failure_counts ("));
        // Limits are nullable (no limit) everywhere; no float column.
        assert!(v18.contains("foreign_daily_max_tokens BIGINT CHECK"));
        assert!(!v18.contains("max_tokens BIGINT NOT NULL"));
        assert!(!v18.contains("DOUBLE") && !v18.contains("REAL") && !v18.contains("NUMERIC"));
        // Existing attempts start the ledger at their current tokens.
        assert!(v18.contains("SET ledger_tokens = tokens_input + tokens_output"));
    }

    #[test]
    fn version_19_adds_the_artifact_store_and_the_bundle_workspace() {
        let steps = all_steps("team_one");
        assert_eq!(steps[18].version, 19);
        let v19 = steps[18].sql.join("\n");
        assert!(v19.contains("CREATE TABLE \"team_one\".artifacts ("));
        assert!(v19.contains("kind IN ('base','checkpoint','result')"));
        assert!(v19.contains("sha256 ~ '^[0-9a-f]{64}$'"));
        assert!(v19.contains("WHERE kind = 'base' AND state = 'stored'"));
        assert!(v19.contains("CREATE TABLE \"team_one\".artifact_uploads_daily ("));
        assert!(v19.contains("workspace IN ('local','git','none','bundle')"));
        // No file path is ever stored: files are named by the row's id.
        assert!(!v19.contains("path"));
    }

    #[test]
    fn version_16_adds_only_the_approval_requests_table() {
        let steps = all_steps("team_one");
        assert_eq!(steps.len() as i64, SCHEMA_VERSION);
        assert_eq!(steps[15].version, 16);
        let v16 = steps[15].sql.join("\n");
        assert!(v16.contains("CREATE TABLE \"team_one\".approval_requests ("));
        assert!(v16.contains("risk TEXT NOT NULL CHECK (risk IN ('low','high'))"));
        assert!(v16.contains("octet_length(action_summary) BETWEEN 1 AND 320"));
        assert!(v16.contains("action_hash ~ '^[0-9a-f]{64}$'"));
        assert!(v16.contains("state IN ('open','approved','denied','expired','withdrawn')"));
        assert!(v16.contains("decided_by_kind IN ('person','agent')"));
        assert!(v16.contains("char_length(reason) BETWEEN 1 AND 500"));
        assert!(v16.contains(
            "CREATE UNIQUE INDEX approval_requests_one_open ON \"team_one\".approval_requests (task_uid) WHERE state = 'open'"
        ));
        assert!(!v16.contains("ALTER TABLE"));
        assert!(!v16.contains(".tasks "));
    }

    #[test]
    fn version_24_adds_only_the_task_checks_table() {
        let steps = all_steps("team_one");
        assert_eq!(steps[23].version, 24);
        let v24 = steps[23].sql.join("\n");
        assert!(v24.contains("CREATE TABLE \"team_one\".task_checks ("));
        assert!(v24.contains(
            "state IN ('requested','running','passed','failed','error','refused','expired','closed')"
        ));
        assert!(v24.contains("char_length(output) <= 16000"));
        assert!(v24.contains(
            "CREATE UNIQUE INDEX task_checks_one_open ON \"team_one\".task_checks (attempt_id) WHERE state IN ('requested','running')"
        ));
        assert!(v24.contains("CREATE TABLE \"team_one\".check_gates ("));
        assert!(!v24.contains("ALTER TABLE"));
    }

    #[test]
    fn version_25_adds_the_no_changes_mark_and_the_landing_record() {
        let steps = all_steps("team_one");
        assert_eq!(steps[24].version, 25);
        let v25 = steps[24].sql.join("\n");
        assert!(v25.contains(
            "ALTER TABLE \"team_one\".task_attempts ADD COLUMN no_changes BOOLEAN DEFAULT false NOT NULL"
        ));
        assert!(v25.contains("CHECK (cardinality(allowed_paths) <= 64)"));
        assert!(v25.contains("CREATE TABLE \"team_one\".task_landings ("));
        assert!(v25.contains("state IN ('held','confirmed','landed','refused')"));
        assert!(v25.contains("result_id UUID NOT NULL UNIQUE"));
    }

    #[test]
    fn version_26_only_widens_the_ledger_kinds() {
        let steps = all_steps("team_one");
        assert_eq!(steps[25].version, 26);
        let v26 = steps[25].sql.join("\n");
        assert!(v26.contains(
            "ALTER TABLE \"team_one\".usage_daily DROP CONSTRAINT usage_daily_kind_check"
        ));
        assert!(v26.contains("CHECK (kind IN ('issuer','issuer_own','runner'))"));
        assert!(!v26.contains("CREATE TABLE"));
        assert!(!v26.contains("UPDATE"));
    }

    #[test]
    fn version_27_adds_the_fork_workspace_and_two_columns() {
        let steps = all_steps("team_one");
        assert_eq!(steps[26].version, 27);
        let v27 = steps[26].sql.join("\n");
        assert!(v27.contains("workspace IN ('local','git','none','bundle','fork')"));
        assert!(v27.contains("(workspace IS DISTINCT FROM 'fork' OR repository IS NOT NULL)"));
        assert!(v27.contains("(workspace IS DISTINCT FROM 'git' OR repository IS NOT NULL)"));
        assert!(v27.contains(
            "ALTER TABLE \"team_one\".task_attempts ADD COLUMN checkpoint_repository TEXT"
        ));
        assert!(v27.contains("ALTER TABLE \"team_one\".task_meta ADD COLUMN result_remote TEXT"));
        // The store's own tables are not touched, and no row is rewritten.
        assert!(!v27.contains(".tasks "));
        assert!(!v27.contains("CREATE TABLE") && !v27.contains("UPDATE"));
    }

    #[test]
    fn postgresql_14_is_the_minimum() {
        assert!(server_version_check(140_000).is_ok());
        assert!(server_version_check(160_004).is_ok());
        let e = server_version_check(130_012).unwrap_err();
        assert_eq!(
            e,
            "PostgreSQL 14 or newer is required; this database server runs 13.12"
        );
    }

    #[test]
    fn reasons_are_plain_and_say_what_to_do() {
        assert!(version_reason("database schema", Some(1), 1).is_ok());
        assert!(version_reason("database schema", None, 1)
            .unwrap_err()
            .contains("barycenter migrate"));
        assert!(version_reason("database schema", Some(2), 1)
            .unwrap_err()
            .contains("update barycenter"));
        assert!(version_reason("board tables", Some(3), 4)
            .unwrap_err()
            .contains("older"));
    }
}
