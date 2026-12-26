//! Accounts, runners and access tokens in Barycenter's own tables (migration v2), and the
//! audit log. Every function runs on a caller's connection, normally the request's
//! transaction after [`Ctx::read`], and every state change writes its `audit_log` row on the
//! same connection, so the change and its record commit together.
//!
//! Audit `detail` never holds a token's text (only its non-secret prefix) or anybody's email.

use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::clock::Ctx;
use crate::db::Db;
use crate::membership::normalize_email;
use crate::token::NewToken;

/// The provider of accounts made by `barycenter account create`.
pub const PROVIDER_LOCAL_CLI: &str = "local-cli";
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_MEMBER: &str = "member";
/// The runner `account create` makes when no `--runner` is given.
pub const DEFAULT_RUNNER: &str = "default";

/// 2-32 characters: ASCII letters, digits, `-`, `_` (the same rule as the CHECK in migration
/// v2). ASCII only, so two nicknames cannot look alike through letters of other scripts.
pub fn check_nickname(n: &str) -> std::result::Result<(), String> {
    let len = n.chars().count();
    if !(2..=32).contains(&len) {
        return Err("a nickname has 2 to 32 characters".into());
    }
    if !n
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("a nickname has only letters a-z, A-Z, digits, - and _".into());
    }
    Ok(())
}

/// 1-64 characters: ASCII letters, digits, `.`, `-`, `_`.
pub fn check_runner_name(n: &str) -> std::result::Result<(), String> {
    let len = n.chars().count();
    if !(1..=64).contains(&len) {
        return Err("a runner name has 1 to 64 characters".into());
    }
    if !n
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err("a runner name has only letters a-z, A-Z, digits, ., - and _".into());
    }
    Ok(())
}

#[derive(Debug)]
pub enum Error {
    /// Bad input; the text is safe to show the caller.
    Invalid(String),
    /// What was not found (or is not the caller's).
    NotFound(&'static str),
    /// The request conflicts with the current state; the text is safe to show the caller.
    Conflict(String),
    /// The caller may not do this (any more); the text is safe to show the caller.
    Forbidden(&'static str),
    /// Anything else (logged, never shown to an HTTP client).
    Internal(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        // Unique and check violations become messages a caller can act on.
        if let sqlx::Error::Database(d) = &e {
            let constraint = d.constraint().unwrap_or("");
            match d.code().as_deref() {
                Some("23505") => {
                    let msg = match constraint {
                        "accounts_nickname_lower" => Some("this nickname is taken"),
                        "accounts_email_key" => Some("an account with this email exists"),
                        "accounts_provider_provider_subject_key" => {
                            Some("an account for this sign-in exists")
                        }
                        "runners_live_name" => Some("you already have a runner with this name"),
                        _ => None,
                    };
                    if let Some(m) = msg {
                        return Error::Conflict(m.into());
                    }
                }
                Some("23514") => {
                    // The constraint's name stays in the log: it names tables and columns.
                    tracing::info!(constraint, "a CHECK constraint refused a value");
                    return Error::Invalid("a value was refused: check its format".into());
                }
                _ => {}
            }
        }
        Error::Db(e)
    }
}

impl Error {
    /// The message for an operator (CLI): database errors are redacted.
    pub fn operator_message(self, db: &Db) -> String {
        match self {
            Error::Invalid(m) | Error::Conflict(m) | Error::Internal(m) => m,
            Error::NotFound(what) => format!("{what} not found"),
            Error::Forbidden(why) => why.to_string(),
            Error::Db(e) => db.err(e),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub uid: Uuid,
    pub nickname: String,
    /// Shown only to the account itself (and to the operator's CLI, masked).
    pub email: String,
    pub provider: String,
    pub role: String,
    pub created_at: OffsetDateTime,
    pub last_seen_at: Option<OffsetDateTime>,
    pub suspended_until: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
}

impl Account {
    pub fn is_admin(&self) -> bool {
        self.role == ROLE_ADMIN
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    pub uid: Uuid,
    pub account_uid: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
    pub last_seen_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
}

/// A stored token without its hash (the hash never leaves the database layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenInfo {
    pub uid: Uuid,
    pub prefix: String,
    pub created_at: OffsetDateTime,
    pub last_used_at: Option<OffsetDateTime>,
    pub expires_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
}

/// Who made a change, for the audit log. Both empty for the operator's CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct Actor {
    pub account: Option<Uuid>,
    pub runner: Option<Uuid>,
}

/// `alias.uid AS a_uid, …` for [`account_from`].
pub fn account_cols(alias: &str) -> String {
    [
        "uid",
        "nickname",
        "email",
        "provider",
        "role",
        "created_at",
        "last_seen_at",
        "suspended_until",
        "revoked_at",
    ]
    .iter()
    .map(|c| format!("{alias}.{c} AS a_{c}"))
    .collect::<Vec<_>>()
    .join(", ")
}

pub fn account_from(row: &PgRow) -> std::result::Result<Account, sqlx::Error> {
    Ok(Account {
        uid: row.try_get("a_uid")?,
        nickname: row.try_get("a_nickname")?,
        email: row.try_get("a_email")?,
        provider: row.try_get("a_provider")?,
        role: row.try_get("a_role")?,
        created_at: row.try_get("a_created_at")?,
        last_seen_at: row.try_get("a_last_seen_at")?,
        suspended_until: row.try_get("a_suspended_until")?,
        revoked_at: row.try_get("a_revoked_at")?,
    })
}

/// `alias.uid AS r_uid, …` for [`runner_from`].
pub fn runner_cols(alias: &str) -> String {
    [
        "uid",
        "account_uid",
        "name",
        "created_at",
        "last_seen_at",
        "revoked_at",
    ]
    .iter()
    .map(|c| format!("{alias}.{c} AS r_{c}"))
    .collect::<Vec<_>>()
    .join(", ")
}

pub fn runner_from(row: &PgRow) -> std::result::Result<Runner, sqlx::Error> {
    Ok(Runner {
        uid: row.try_get("r_uid")?,
        account_uid: row.try_get("r_account_uid")?,
        name: row.try_get("r_name")?,
        created_at: row.try_get("r_created_at")?,
        last_seen_at: row.try_get("r_last_seen_at")?,
        revoked_at: row.try_get("r_revoked_at")?,
    })
}

/// `alias.uid AS t_uid, …` for [`token_from`] (never the hash).
pub fn token_cols(alias: &str) -> String {
    [
        "uid",
        "prefix",
        "created_at",
        "last_used_at",
        "expires_at",
        "revoked_at",
    ]
    .iter()
    .map(|c| format!("{alias}.{c} AS t_{c}"))
    .collect::<Vec<_>>()
    .join(", ")
}

pub fn token_from(row: &PgRow) -> std::result::Result<Option<TokenInfo>, sqlx::Error> {
    let uid: Option<Uuid> = row.try_get("t_uid")?;
    let Some(uid) = uid else { return Ok(None) };
    Ok(Some(TokenInfo {
        uid,
        prefix: row.try_get("t_prefix")?,
        created_at: row.try_get("t_created_at")?,
        last_used_at: row.try_get("t_last_used_at")?,
        expires_at: row.try_get("t_expires_at")?,
        revoked_at: row.try_get("t_revoked_at")?,
    }))
}

/// One `audit_log` row on `c` (the change's own transaction).
pub async fn audit(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    action: &str,
    target: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query(&db.s(
        "INSERT INTO @@.audit_log (at, actor_account_uid, actor_runner_uid, request_id, action, target, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    ))
    .bind(ctx.now)
    .bind(actor.account)
    .bind(actor.runner)
    .bind(&ctx.request_id)
    .bind(action)
    .bind(target)
    .bind(detail)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// A new account. `email` is normalised (lower case); the role is decided by the caller from
/// the configuration (`admin_emails`). Writes `account.create`.
#[allow(clippy::too_many_arguments)]
pub async fn create_account(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    email: &str,
    nickname: &str,
    provider: &str,
    provider_subject: &str,
    admin: bool,
) -> Result<Account> {
    check_nickname(nickname).map_err(Error::Invalid)?;
    let email = normalize_email(email).map_err(Error::Invalid)?;
    let role = if admin { ROLE_ADMIN } else { ROLE_MEMBER };
    let row = sqlx::query(&db.s(&format!(
        "INSERT INTO @@.accounts AS a (uid, nickname, email, provider, provider_subject, role, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {}",
        account_cols("a")
    )))
    .bind(Uuid::now_v7())
    .bind(nickname)
    .bind(&email)
    .bind(provider)
    .bind(provider_subject)
    .bind(role)
    .bind(ctx.now)
    .fetch_one(&mut *c)
    .await?;
    let account = account_from(&row)?;
    audit(
        db,
        c,
        ctx,
        actor,
        "account.create",
        &format!("account:{}", account.uid),
        json!({ "nickname": account.nickname, "role": account.role, "provider": provider }),
    )
    .await?;
    Ok(account)
}

/// Insert a token for `runner`; a prefix that is already taken (40 random bits, so almost
/// never) is drawn again.
async fn issue_token(db: &Db, c: &mut PgConnection, ctx: &Ctx, runner: Uuid) -> Result<NewToken> {
    for _ in 0..5 {
        let token = NewToken::generate().map_err(Error::Internal)?;
        let inserted: Option<Uuid> = sqlx::query_scalar(&db.s(
            "INSERT INTO @@.access_tokens (uid, runner_uid, token_hash, prefix, created_at)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (prefix) DO NOTHING RETURNING uid",
        ))
        .bind(Uuid::now_v7())
        .bind(runner)
        .bind(&token.hash()[..])
        .bind(token.prefix())
        .bind(ctx.now)
        .fetch_optional(&mut *c)
        .await?;
        if inserted.is_some() {
            return Ok(token);
        }
    }
    Err(Error::Internal(
        "could not find a free token prefix in 5 tries".into(),
    ))
}

/// A new runner of `account` with its first token. At most `db.max_runners_per_account` live
/// runners per account: the account row is locked first, so two creations at once cannot both
/// pass the count. Writes `runner.create`.
pub async fn create_runner(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    account: Uuid,
    name: &str,
) -> Result<(Runner, NewToken)> {
    check_runner_name(name).map_err(Error::Invalid)?;
    let live: Option<i64> = sqlx::query_scalar(&db.s(
        "SELECT (SELECT count(*) FROM @@.runners r WHERE r.account_uid = a.uid AND r.revoked_at IS NULL)
         FROM @@.accounts a WHERE a.uid = $1 FOR NO KEY UPDATE",
    ))
    .bind(account)
    .fetch_optional(&mut *c)
    .await?;
    let live = live.ok_or(Error::NotFound("account"))?;
    let max = i64::from(db.max_runners_per_account);
    if live >= max {
        return Err(Error::Conflict(format!(
            "an account has at most {max} live runners: revoke one before adding another"
        )));
    }
    let row = sqlx::query(&db.s(&format!(
        "INSERT INTO @@.runners AS r (uid, account_uid, name, created_at) VALUES ($1, $2, $3, $4) RETURNING {}",
        runner_cols("r")
    )))
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(name)
    .bind(ctx.now)
    .fetch_one(&mut *c)
    .await?;
    let runner = runner_from(&row)?;
    let token = issue_token(db, c, ctx, runner.uid).await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "runner.create",
        &format!("runner:{}", runner.uid),
        json!({ "name": runner.name, "account": account.to_string(), "token_prefix": token.prefix() }),
    )
    .await?;
    Ok((runner, token))
}

/// `account`'s runner, locked for the rest of the transaction (None: no such runner of
/// this account).
async fn lock_runner(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
    runner: Uuid,
) -> Result<Option<Runner>> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.runners r WHERE r.uid = $1 AND r.account_uid = $2 FOR UPDATE",
        runner_cols("r")
    )))
    .bind(runner)
    .bind(account)
    .fetch_optional(&mut *c)
    .await?;
    Ok(row.as_ref().map(runner_from).transpose()?)
}

/// Revoke the runner's live token (if any) and issue a new one. The runner row is locked
/// first, so concurrent rotations run one after the other and exactly one token stays live.
/// Writes `token.rotate`.
pub async fn rotate_token(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    account: Uuid,
    runner: Uuid,
) -> Result<(Runner, NewToken)> {
    let r = lock_runner(db, c, account, runner)
        .await?
        .filter(|r| r.revoked_at.is_none())
        .ok_or(Error::NotFound("runner"))?;
    let old: Vec<String> = sqlx::query_scalar(&db.s(
        "UPDATE @@.access_tokens SET revoked_at = $2 WHERE runner_uid = $1 AND revoked_at IS NULL RETURNING prefix",
    ))
    .bind(r.uid)
    .bind(ctx.now)
    .fetch_all(&mut *c)
    .await?;
    let token = issue_token(db, c, ctx, r.uid).await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "token.rotate",
        &format!("runner:{}", r.uid),
        json!({ "revoked_prefixes": old, "token_prefix": token.prefix() }),
    )
    .await?;
    Ok((r, token))
}

/// Revoke a runner of `account` and its live token. An already revoked runner is returned
/// as it is (nothing changes, nothing is written). Writes `runner.revoke`.
pub async fn revoke_runner(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    account: Uuid,
    runner: Uuid,
) -> Result<Runner> {
    let r = lock_runner(db, c, account, runner)
        .await?
        .ok_or(Error::NotFound("runner"))?;
    if r.revoked_at.is_some() {
        return Ok(r);
    }
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.runners r SET revoked_at = $2 WHERE r.uid = $1 RETURNING {}",
        runner_cols("r")
    )))
    .bind(r.uid)
    .bind(ctx.now)
    .fetch_one(&mut *c)
    .await?;
    let revoked: Vec<String> = sqlx::query_scalar(&db.s(
        "UPDATE @@.access_tokens SET revoked_at = $2 WHERE runner_uid = $1 AND revoked_at IS NULL RETURNING prefix",
    ))
    .bind(r.uid)
    .bind(ctx.now)
    .fetch_all(&mut *c)
    .await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "runner.revoke",
        &format!("runner:{}", r.uid),
        json!({ "name": r.name, "revoked_prefixes": revoked }),
    )
    .await?;
    Ok(runner_from(&row)?)
}

/// `account`'s runners (oldest first), each with its newest token.
pub async fn list_runners(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
) -> Result<Vec<(Runner, Option<TokenInfo>)>> {
    let rows = sqlx::query(&db.s(&format!(
        "SELECT {}, {} FROM @@.runners r
         LEFT JOIN LATERAL (
           SELECT * FROM @@.access_tokens x WHERE x.runner_uid = r.uid
           ORDER BY (x.revoked_at IS NULL) DESC, x.created_at DESC, x.uid DESC LIMIT 1
         ) t ON TRUE
         WHERE r.account_uid = $1 ORDER BY r.created_at, r.uid",
        runner_cols("r"),
        token_cols("t")
    )))
    .bind(account)
    .fetch_all(&mut *c)
    .await?;
    rows.iter()
        .map(|row| Ok((runner_from(row)?, token_from(row)?)))
        .collect()
}

/// Accounts ordered by uid (UUIDv7, so by creation), `limit` after `after`, each with the
/// number of its live runners.
pub async fn list_accounts(
    db: &Db,
    c: &mut PgConnection,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<(Account, i64)>> {
    let rows = sqlx::query(&db.s(&format!(
        "SELECT {}, (SELECT count(*) FROM @@.runners r WHERE r.account_uid = a.uid AND r.revoked_at IS NULL) AS live_runners
         FROM @@.accounts a WHERE ($1::uuid IS NULL OR a.uid > $1) ORDER BY a.uid LIMIT $2",
        account_cols("a")
    )))
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *c)
    .await?;
    rows.iter()
        .map(|row| Ok((account_from(row)?, row.try_get::<i64, _>("live_runners")?)))
        .collect()
}

/// Admin changes take this lock first, so two admins acting at once cannot both pass the
/// "not the last admin" check.
///
/// This relies on READ COMMITTED (PostgreSQL's default, and what Barycenter's transactions
/// use): every statement after the lock sees what the previous holder committed. Under
/// REPEATABLE READ or SERIALIZABLE the snapshot is taken at the transaction's first statement
/// (the clock read, before the lock), so the counts below could be stale.
///
/// Lock order of admin changes: this lock, then the caller's account (FOR SHARE), then the
/// target account (FOR UPDATE), then its runners, then their tokens. Rotation and runner
/// revocation lock a runner before its tokens; the last-used write never waits (SKIP LOCKED).
async fn lock_admins(db: &Db, c: &mut PgConnection) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("barycenter-admins:{}", db.schema))
        .execute(&mut *c)
        .await?;
    Ok(())
}

async fn lock_account(db: &Db, c: &mut PgConnection, uid: Uuid) -> Result<Account> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.uid = $1 FOR UPDATE",
        account_cols("a")
    )))
    .bind(uid)
    .fetch_optional(&mut *c)
    .await?
    .ok_or(Error::NotFound("account"))?;
    Ok(account_from(&row)?)
}

/// Admins other than `uid` that are active at `now` (not revoked, not suspended).
async fn other_active_admins(
    db: &Db,
    c: &mut PgConnection,
    uid: Uuid,
    now: OffsetDateTime,
) -> Result<i64> {
    Ok(sqlx::query_scalar(&db.s(
        "SELECT count(*) FROM @@.accounts WHERE role = 'admin' AND revoked_at IS NULL AND uid <> $1
           AND (suspended_until IS NULL OR suspended_until <= $2)",
    ))
    .bind(uid)
    .bind(now)
    .fetch_one(&mut *c)
    .await?)
}

/// Whether `a` may act as an admin at `now`: role admin, not revoked, not suspended.
pub fn check_active_admin(a: &Account, now: OffsetDateTime) -> Result<()> {
    if a.revoked_at.is_some() || a.suspended_until.is_some_and(|u| u > now) || !a.is_admin() {
        return Err(Error::Forbidden("admin only"));
    }
    Ok(())
}

/// Re-read the calling admin's account inside the change's transaction (after
/// [`lock_admins`], FOR SHARE so it cannot change until commit) and refuse when it is no longer
/// an active admin: the token check ran before the transaction, and another admin may have
/// suspended or revoked the caller since. The operator's CLI (no actor account) is not checked.
async fn recheck_caller(db: &Db, c: &mut PgConnection, ctx: &Ctx, actor: Actor) -> Result<()> {
    let Some(uid) = actor.account else {
        return Ok(());
    };
    let row = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.uid = $1 FOR SHARE",
        account_cols("a")
    )))
    .bind(uid)
    .fetch_optional(&mut *c)
    .await?
    .ok_or(Error::Forbidden("admin only"))?;
    check_active_admin(&account_from(&row)?, ctx.now)
}

async fn update_account(
    db: &Db,
    c: &mut PgConnection,
    set: &str,
    uid: Uuid,
    at: Option<OffsetDateTime>,
) -> Result<Account> {
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.accounts a SET {set} WHERE a.uid = $1 RETURNING {}",
        account_cols("a")
    )))
    .bind(uid)
    .bind(at)
    .fetch_one(&mut *c)
    .await?;
    Ok(account_from(&row)?)
}

/// Suspend an account until `until` (in the future). The last admin that is not suspended
/// cannot be suspended (nobody could lift it through the API). Writes `account.suspend`.
pub async fn suspend(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
    until: OffsetDateTime,
    reason: &str,
) -> Result<Account> {
    if until <= ctx.now {
        return Err(Error::Invalid("`until` must be in the future".into()));
    }
    lock_admins(db, c).await?;
    recheck_caller(db, c, ctx, actor).await?;
    let a = lock_account(db, c, uid).await?;
    if a.revoked_at.is_some() {
        return Err(Error::Conflict("the account is revoked".into()));
    }
    if a.is_admin() && other_active_admins(db, c, uid, ctx.now).await? == 0 {
        return Err(Error::Conflict(
            "cannot suspend the last admin that is not suspended".into(),
        ));
    }
    let a = update_account(db, c, "suspended_until = $2", uid, Some(until)).await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "account.suspend",
        &format!("account:{uid}"),
        json!({ "until": crate::clock::rfc3339_us(&until), "reason": reason }),
    )
    .await?;
    Ok(a)
}

/// Lift a suspension. Nothing changes (and nothing is written) when there is none.
/// Writes `account.lift`.
pub async fn lift(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
    reason: Option<&str>,
) -> Result<Account> {
    lock_admins(db, c).await?;
    recheck_caller(db, c, ctx, actor).await?;
    let a = lock_account(db, c, uid).await?;
    if a.revoked_at.is_some() {
        return Err(Error::Conflict("the account is revoked".into()));
    }
    let Some(was) = a.suspended_until else {
        return Ok(a);
    };
    let a = update_account(db, c, "suspended_until = $2", uid, None).await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "account.lift",
        &format!("account:{uid}"),
        json!({ "was_until": crate::clock::rfc3339_us(&was), "reason": reason }),
    )
    .await?;
    Ok(a)
}

/// Revoke an account for good, with all its runners and tokens. Refused when it would leave
/// no active admin (one that is neither revoked nor suspended). Writes `account.revoke`.
pub async fn revoke_account(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
    reason: Option<&str>,
) -> Result<Account> {
    lock_admins(db, c).await?;
    recheck_caller(db, c, ctx, actor).await?;
    let a = lock_account(db, c, uid).await?;
    if a.revoked_at.is_some() {
        return Err(Error::Conflict("the account is already revoked".into()));
    }
    if a.is_admin() && other_active_admins(db, c, uid, ctx.now).await? == 0 {
        return Err(Error::Conflict(
            "cannot revoke the last active admin".into(),
        ));
    }
    let a = update_account(db, c, "revoked_at = $2", uid, Some(ctx.now)).await?;
    // Runners before their tokens: the same order as rotation and runner revocation.
    let runners =
        sqlx::query(&db.s(
            "UPDATE @@.runners SET revoked_at = $2 WHERE account_uid = $1 AND revoked_at IS NULL",
        ))
        .bind(uid)
        .bind(ctx.now)
        .execute(&mut *c)
        .await?
        .rows_affected();
    let tokens: Vec<String> = sqlx::query_scalar(&db.s(
        "UPDATE @@.access_tokens SET revoked_at = $2
         WHERE revoked_at IS NULL AND runner_uid IN (SELECT uid FROM @@.runners WHERE account_uid = $1)
         RETURNING prefix",
    ))
    .bind(uid)
    .bind(ctx.now)
    .fetch_all(&mut *c)
    .await?;
    // Browser sessions end with the account (the session check also refuses revoked accounts).
    let sessions = sqlx::query(&db.s("DELETE FROM @@.sessions WHERE account_uid = $1"))
        .bind(uid)
        .execute(&mut *c)
        .await?
        .rows_affected();
    audit(
        db,
        c,
        ctx,
        actor,
        "account.revoke",
        &format!("account:{uid}"),
        json!({ "reason": reason, "runners_revoked": runners, "revoked_prefixes": tokens, "sessions_ended": sessions }),
    )
    .await?;
    Ok(a)
}

/// The account signed in through `provider` as `subject`, locked for the rest of the
/// transaction, with the provider instance (`provider_issuer`) it was linked under. The caller
/// compares that with the provider's current issuer: a subject from another instance under
/// the same provider id is not this account's.
pub async fn lock_by_subject(
    db: &Db,
    c: &mut PgConnection,
    provider: &str,
    subject: &str,
) -> Result<Option<(Account, Option<String>)>> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {}, a.provider_issuer FROM @@.accounts a WHERE a.provider = $1 AND a.provider_subject = $2 FOR UPDATE",
        account_cols("a")
    )))
    .bind(provider)
    .bind(subject)
    .fetch_optional(&mut *c)
    .await?;
    row.as_ref()
        .map(|r| Ok((account_from(r)?, r.try_get("provider_issuer")?)))
        .transpose()
}

/// Record which provider instance vouches for an account's subject (right after creating
/// it at sign-up; [`link`] sets it itself).
pub async fn set_provider_issuer(
    db: &Db,
    c: &mut PgConnection,
    uid: Uuid,
    issuer: &str,
) -> Result<()> {
    sqlx::query(&db.s("UPDATE @@.accounts SET provider_issuer = $2 WHERE uid = $1"))
        .bind(uid)
        .bind(issuer)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Stage M4j (S-W2): record whether the account's stored email is verified
/// (`accounts.email_verified`, read by the same-company rule, `company.rs`). Called only at a
/// provider sign-in, with whether the provider reported the stored address as verified in it;
/// the operator's CLI (`account create`, `account link`) never sets it.
pub async fn set_email_verified(
    db: &Db,
    c: &mut PgConnection,
    uid: Uuid,
    verified: bool,
) -> Result<()> {
    sqlx::query(&db.s(
        "UPDATE @@.accounts SET email_verified = $2 WHERE uid = $1 AND email_verified IS DISTINCT FROM $2",
    ))
    .bind(uid)
    .bind(verified)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The account with this (normalised) email, locked for the rest of the transaction.
pub async fn lock_by_email(db: &Db, c: &mut PgConnection, email: &str) -> Result<Option<Account>> {
    let email = normalize_email(email).map_err(Error::Invalid)?;
    let row = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.email = $1 FOR UPDATE",
        account_cols("a")
    )))
    .bind(&email)
    .fetch_optional(&mut *c)
    .await?;
    Ok(row.as_ref().map(account_from).transpose()?)
}

/// Give `uid` another sign-in (provider, its issuer and subject), for good, and end the
/// account's browser sessions (they were made through the old sign-in). Writes `account.link`
/// with the old and new provider names and the sessions ended (never an email).
/// `(provider, subject)` already used by another account is a conflict. Stage M4j (S-W2,
/// review fix): the email is no longer counted as verified until the new sign-in reports it
/// (a sign-in through the web sets it right after linking).
#[allow(clippy::too_many_arguments)]
pub async fn link(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
    provider: &str,
    issuer: &str,
    subject: &str,
) -> Result<Account> {
    if provider.is_empty() || subject.is_empty() || subject.len() > 255 {
        return Err(Error::Invalid(
            "a provider and a subject (at most 255 characters) are needed".into(),
        ));
    }
    let a = lock_account(db, c, uid).await?;
    if a.revoked_at.is_some() {
        return Err(Error::Conflict("the account is revoked".into()));
    }
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.accounts a SET provider = $2, provider_subject = $3, provider_issuer = $4, email_verified = false WHERE a.uid = $1 RETURNING {}",
        account_cols("a")
    )))
    .bind(uid)
    .bind(provider)
    .bind(subject)
    .bind(issuer)
    .fetch_one(&mut *c)
    .await?;
    let sessions = sqlx::query(&db.s("DELETE FROM @@.sessions WHERE account_uid = $1"))
        .bind(uid)
        .execute(&mut *c)
        .await?
        .rows_affected();
    audit(
        db,
        c,
        ctx,
        actor,
        "account.link",
        &format!("account:{uid}"),
        json!({ "from": a.provider, "to": provider, "sessions_ended": sessions }),
    )
    .await?;
    Ok(account_from(&row)?)
}

/// Replace a signed-in account's email by a new verified one from its provider. Nothing
/// changes (Ok(false)) when another account holds the new email. Writes `account.email_change`
/// (provider only: no addresses in the audit log).
pub async fn change_email(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    a: &Account,
    new_email: &str,
) -> Result<bool> {
    let email = normalize_email(new_email).map_err(Error::Invalid)?;
    if email == a.email {
        return Ok(false);
    }
    // A savepoint: an account created at the same moment with this email makes the UPDATE
    // fail with a unique violation, which must not abort the sign-in's transaction.
    let mut sp = sqlx::Connection::begin(&mut *c).await?;
    let updated = sqlx::query(&db.s("UPDATE @@.accounts SET email = $2 WHERE uid = $1
           AND NOT EXISTS (SELECT 1 FROM @@.accounts o WHERE o.email = $2 AND o.uid <> $1)"))
    .bind(a.uid)
    .bind(&email)
    .execute(&mut *sp)
    .await;
    let changed = match updated {
        Ok(r) => {
            sp.commit().await?;
            r.rows_affected() == 1
        }
        Err(sqlx::Error::Database(d)) if d.code().as_deref() == Some("23505") => {
            sp.rollback().await?;
            false
        }
        Err(e) => return Err(e.into()),
    };
    if changed {
        audit(
            db,
            c,
            ctx,
            actor,
            "account.email_change",
            &format!("account:{}", a.uid),
            json!({ "provider": a.provider }),
        )
        .await?;
    }
    Ok(changed)
}

/// Make a member an admin because its email is in `admin_emails` (at sign-in). Writes
/// `account.promote`. Demotion is never automatic (see notes-m1c.md).
pub async fn promote(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
) -> Result<Account> {
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.accounts a SET role = 'admin' WHERE a.uid = $1 RETURNING {}",
        account_cols("a")
    )))
    .bind(uid)
    .fetch_one(&mut *c)
    .await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "account.promote",
        &format!("account:{uid}"),
        json!({ "reason": "admin_emails" }),
    )
    .await?;
    Ok(account_from(&row)?)
}

/// Set an account's role (the operator's `barycenter account set-role`). Takes the admins'
/// lock first; demoting the last active admin is refused. Unchanged role: nothing written.
/// Writes `account.role` `{from, to}`.
pub async fn set_role(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    uid: Uuid,
    role: &str,
) -> Result<Account> {
    if role != ROLE_ADMIN && role != ROLE_MEMBER {
        return Err(Error::Invalid("a role is admin or member".into()));
    }
    lock_admins(db, c).await?;
    recheck_caller(db, c, ctx, actor).await?;
    let a = lock_account(db, c, uid).await?;
    if a.role == role {
        return Ok(a);
    }
    if a.revoked_at.is_some() {
        return Err(Error::Conflict("the account is revoked".into()));
    }
    if a.is_admin() && other_active_admins(db, c, uid, ctx.now).await? == 0 {
        return Err(Error::Conflict(
            "cannot demote the last active admin".into(),
        ));
    }
    let row = sqlx::query(&db.s(&format!(
        "UPDATE @@.accounts a SET role = $2 WHERE a.uid = $1 RETURNING {}",
        account_cols("a")
    )))
    .bind(uid)
    .bind(role)
    .fetch_one(&mut *c)
    .await?;
    audit(
        db,
        c,
        ctx,
        actor,
        "account.role",
        &format!("account:{uid}"),
        json!({ "from": a.role, "to": role }),
    )
    .await?;
    Ok(account_from(&row)?)
}

/// Revoke the live token with `prefix` (the operator's `barycenter token revoke`). Returns
/// the token, its runner and the runner's account. Writes `token.revoke`.
pub async fn revoke_token_by_prefix(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    actor: Actor,
    prefix: &str,
) -> Result<(TokenInfo, Runner, Account)> {
    let row = sqlx::query(&db.s(&format!(
        "WITH t AS (
           UPDATE @@.access_tokens SET revoked_at = $2 WHERE prefix = $1 AND revoked_at IS NULL RETURNING *
         )
         SELECT {}, {}, {} FROM t JOIN @@.runners r ON r.uid = t.runner_uid JOIN @@.accounts a ON a.uid = r.account_uid",
        token_cols("t"),
        runner_cols("r"),
        account_cols("a")
    )))
    .bind(prefix)
    .bind(ctx.now)
    .fetch_optional(&mut *c)
    .await?
    .ok_or(Error::NotFound("live token with this prefix"))?;
    let token = token_from(&row)?.ok_or(Error::NotFound("live token with this prefix"))?;
    let runner = runner_from(&row)?;
    let account = account_from(&row)?;
    audit(
        db,
        c,
        ctx,
        actor,
        "token.revoke",
        &format!("token:{prefix}"),
        json!({ "runner": runner.uid.to_string(), "account": account.uid.to_string() }),
    )
    .await?;
    Ok((token, runner, account))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nicknames_follow_the_rule() {
        for ok in ["ab", "Someone", "some-one_2", &"x".repeat(32)] {
            assert!(check_nickname(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "a",
            &"x".repeat(33),
            "some one",
            "some.one",
            "someone@example",
            "sómeone",
            "ѕomeone", // Cyrillic s
            "some/one",
        ] {
            assert!(check_nickname(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn runner_names_follow_the_rule() {
        for ok in ["a", "laptop", "build-box.2", &"x".repeat(64)] {
            assert!(check_runner_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "my laptop", "a/b", "ü"] {
            assert!(check_runner_name(bad).is_err(), "{bad}");
        }
    }

    fn account(role: &str) -> Account {
        let t = crate::clock::from_epoch_us(1_763_800_000_000_000).unwrap();
        Account {
            uid: Uuid::now_v7(),
            nickname: "someone".into(),
            email: "someone@example.com".into(),
            provider: PROVIDER_LOCAL_CLI.into(),
            role: role.into(),
            created_at: t,
            last_seen_at: None,
            suspended_until: None,
            revoked_at: None,
        }
    }

    #[test]
    fn only_an_active_admin_passes_the_recheck() {
        let now = crate::clock::from_epoch_us(1_763_900_000_000_000).unwrap();
        let hour = time::Duration::hours(1);
        assert!(check_active_admin(&account(ROLE_ADMIN), now).is_ok());
        assert!(check_active_admin(&account(ROLE_MEMBER), now).is_err());
        let mut suspended = account(ROLE_ADMIN);
        suspended.suspended_until = Some(now + hour);
        assert!(matches!(
            check_active_admin(&suspended, now),
            Err(Error::Forbidden("admin only"))
        ));
        // A suspension that has ended does not count.
        suspended.suspended_until = Some(now - hour);
        assert!(check_active_admin(&suspended, now).is_ok());
        let mut revoked = account(ROLE_ADMIN);
        revoked.revoked_at = Some(now - hour);
        assert!(check_active_admin(&revoked, now).is_err());
    }

    #[test]
    fn column_lists_never_select_the_token_hash() {
        assert!(!token_cols("t").contains("hash"));
        assert!(account_cols("a").starts_with("a.uid AS a_uid"));
    }
}
