//! Device login for the `cosmea` CLI (stage M1c part 3): the OAuth 2.0 Device Authorization
//! Grant (RFC 8628) between a computer without a browser session and a person signed in on the
//! web pages.
//!
//! 1. The CLI calls `POST /auth/device/code` (`runner_name`, `client_name`, `client_version`; no
//!    credentials) and gets a `device_code` (256 random bits; only its SHA-256 is stored), a
//!    `user_code` (8 characters from [`USER_CODE_ALPHABET`], shown `XXXX-XXXX`, also stored
//!    hashed, unique), the verification URI, `expires_in` (600 s) and `interval` (5 s).
//! 2. The person opens `/auth/device` (sign-in required), types the code, sees what asks
//!    (computer name, program, time, address) and presses Approve or Deny (CSRF-protected
//!    POSTs). Opening `verification_uri_complete` only fills the code in; nothing is approved
//!    without the button. The decision is a conditional `UPDATE … WHERE state = 'pending'`, so
//!    two decisions at once leave exactly one outcome.
//! 3. The CLI polls `POST /auth/device/token` (`device_code`). Answers in RFC 8628 form:
//!    `authorization_pending`, `slow_down` (polled sooner than `interval` after the last poll;
//!    the interval grows by 5 s), `access_denied`, `expired_token`, `invalid_grant` (unknown or
//!    already used), or the token. The poll locks the request row (`FOR UPDATE`) before it reads
//!    the state, creates the runner for the approving account (name made unique; subject to the
//!    runner cap), and deletes the row in the same transaction: a second poll, even one racing
//!    the first, finds no row and gets `invalid_grant`, so exactly one token is ever issued.
//!    The approving account is checked again at that moment: suspended or revoked means
//!    `access_denied`.
//!
//! Wrong user codes are counted per account (10 per 10 minutes) and per client address (30 per
//! 10 minutes) in `device_attempts`, and audited. Codes are not tied to attempts (a wrong code
//! names no request), so the limit is on the people and addresses typing them. Live requests
//! are capped (`max_device_requests`). Expired rows go with the throttled sign-in cleanup.
//!
//! Lock order: device request row, then the account (`FOR NO KEY UPDATE`, as runner creation
//! takes it), then runners and tokens. A decision locks only the request row.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{FromRequestParts, RawQuery, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, PRAGMA, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::accounts::{self, account_cols, account_from, Account, Actor, Runner};
use crate::clock::Ctx;
use crate::db::Db;
use crate::http::AppState;
use crate::ratelimit::{bucket_key, PeerAddr};
use crate::session;
use crate::strings as s;
use crate::token::NewToken;
use crate::ui::{self, esc, message, redirect};
use crate::web::{
    begin, client_key, csrf_checked, current, form_map, query_map, request_id_of, unavailable,
    SignIn,
};

/// A device request may be approved and collected within this.
pub const DEVICE_TTL: Duration = Duration::from_secs(600);
/// The polling interval the CLI is told at first.
pub const INTERVAL_SECS: i32 = 5;
/// How much `slow_down` adds to the interval.
pub const SLOW_DOWN_STEP_SECS: i32 = 5;
/// The interval never grows beyond this.
pub const MAX_INTERVAL_SECS: i32 = 60;
/// No vowels (no words), no 0/O/1/I (no look-alikes); 28 symbols, so 8 of them carry about
/// 38 bits.
pub const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ23456789";
pub const USER_CODE_LEN: usize = 8;
/// Wrong codes are counted over this window.
pub const ATTEMPT_WINDOW: Duration = Duration::from_secs(600);
pub const MAX_WRONG_PER_ACCOUNT: i64 = 10;
pub const MAX_WRONG_PER_ADDRESS: i64 = 30;
/// Polls per minute one client address may make (a CLI polls 12 a minute at 5 s).
pub const POLL_RATE_PER_MINUTE: u32 = 120;
pub const CLIENT_NAME_MAX: usize = 64;
pub const CLIENT_VERSION_MAX: usize = 32;
/// RFC 8628 section 3.4.
pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

// ── Codes ────────────────────────────────────────────────────────────

/// A fresh user code (8 symbols, no dash), uniform over the alphabet.
pub fn new_user_code() -> Result<String, String> {
    let n = USER_CODE_ALPHABET.len();
    // Rejection sampling: bytes at or above the largest multiple of n are dropped.
    let limit = 256 - (256 % n);
    let mut out = String::with_capacity(USER_CODE_LEN);
    let mut buf = [0u8; 32];
    while out.len() < USER_CODE_LEN {
        getrandom::fill(&mut buf)
            .map_err(|e| format!("the operating system's random source failed: {e}"))?;
        for b in buf {
            if (b as usize) < limit && out.len() < USER_CODE_LEN {
                out.push(USER_CODE_ALPHABET[b as usize % n] as char);
            }
        }
    }
    Ok(out)
}

/// `BCDFGHJK` → `BCDF-GHJK`.
pub fn format_user_code(norm: &str) -> String {
    if norm.len() == USER_CODE_LEN {
        format!("{}-{}", &norm[..4], &norm[4..])
    } else {
        norm.to_string()
    }
}

/// What a person typed, as the 8 symbols the code is stored by: case-insensitive, dashes and
/// spaces ignored. `None` when it cannot be a code (no lookup is made then).
pub fn normalize_user_code(input: &str) -> Option<String> {
    if input.len() > 32 {
        return None;
    }
    let c: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (c.len() == USER_CODE_LEN && c.bytes().all(|b| USER_CODE_ALPHABET.contains(&b))).then_some(c)
}

fn user_code_hash(norm: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"cosmea-user-code\0");
    h.update(norm.as_bytes());
    h.finalize().into()
}

/// The address text shown on the approval page and used for the attempt limit: an IPv4
/// address as it is, an IPv6 address as its /64 (as the rate limit counts it).
pub fn address_text(ip: Option<IpAddr>) -> String {
    match ip.map(bucket_key) {
        Some(IpAddr::V4(v4)) => v4.to_string(),
        Some(IpAddr::V6(v6)) => format!("{v6}/64"),
        None => s::UNKNOWN_ADDRESS.to_string(),
    }
}

fn check_text(v: &str, max: usize, what: &str) -> accounts::Result<()> {
    if v.is_empty()
        || v.chars().count() > max
        || !v.chars().all(|c| c.is_ascii_graphic() || c == ' ')
    {
        return Err(accounts::Error::Invalid(format!(
            "{what} has 1 to {max} printable ASCII characters"
        )));
    }
    Ok(())
}

// ── Database ─────────────────────────────────────────────────────────

/// What the CLI asked for.
pub struct NewRequest<'a> {
    pub runner_name: &'a str,
    pub client_name: &'a str,
    pub client_version: &'a str,
    /// [`address_text`] of the requester.
    pub requester: &'a str,
}

/// A request just made. Holds the device code: no `Debug`.
pub struct Created {
    pub uid: Uuid,
    pub device_code: String,
    /// Formatted `XXXX-XXXX`.
    pub user_code: String,
    pub expires_in: u64,
    pub interval: i32,
}

/// A stored request as the approval page shows it (no hashes).
#[derive(Debug, Clone)]
pub struct Pending {
    pub uid: Uuid,
    pub runner_name: String,
    pub client_name: String,
    pub client_version: String,
    pub requester: String,
    pub state: String,
    pub account_uid: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

const PENDING_COLS: &str = "uid, runner_name, client_name, client_version, requester, state, account_uid, created_at, expires_at";

fn pending_from(r: &sqlx::postgres::PgRow) -> Result<Pending, sqlx::Error> {
    Ok(Pending {
        uid: r.try_get("uid")?,
        runner_name: r.try_get("runner_name")?,
        client_name: r.try_get("client_name")?,
        client_version: r.try_get("client_version")?,
        requester: r.try_get("requester")?,
        state: r.try_get("state")?,
        account_uid: r.try_get("account_uid")?,
        created_at: r.try_get("created_at")?,
        expires_at: r.try_get("expires_at")?,
    })
}

/// Why no request was made (503).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    /// `max_device_requests` are waiting on the server.
    Server,
    /// `max_device_requests_per_address` are waiting from this requester address.
    Address,
}

/// A new device request, or why not ([`Busy`]). The per-address count runs under an advisory
/// lock on the address, so requests from one address at once cannot pass it together; the
/// server-wide cap is a soft one (a few over under a burst do no harm).
/// Writes `device.request` (no codes in the detail).
pub async fn create(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    max_live: u32,
    max_per_address: u32,
    req: &NewRequest<'_>,
) -> accounts::Result<Result<Created, Busy>> {
    accounts::check_runner_name(req.runner_name).map_err(accounts::Error::Invalid)?;
    check_text(req.client_name, CLIENT_NAME_MAX, "client_name")?;
    check_text(req.client_version, CLIENT_VERSION_MAX, "client_version")?;
    let live: i64 =
        sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.device_requests WHERE expires_at > $1"))
            .bind(ctx.now)
            .fetch_one(&mut *c)
            .await?;
    if live >= i64::from(max_live) {
        return Ok(Err(Busy::Server));
    }
    let requester: String = req.requester.chars().take(64).collect();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("barycenter-device:{}:{requester}", db.schema))
        .execute(&mut *c)
        .await?;
    let from_here: i64 = sqlx::query_scalar(
        &db.s("SELECT count(*) FROM @@.device_requests WHERE requester = $1 AND expires_at > $2"),
    )
    .bind(&requester)
    .bind(ctx.now)
    .fetch_one(&mut *c)
    .await?;
    if from_here >= i64::from(max_per_address) {
        return Ok(Err(Busy::Address));
    }
    let device_code = session::new_secret().map_err(accounts::Error::Internal)?;
    for _ in 0..5 {
        let user = new_user_code().map_err(accounts::Error::Internal)?;
        let uh = user_code_hash(&user);
        // An expired request may still hold this code until cleanup: it no longer counts.
        sqlx::query(
            &db.s("DELETE FROM @@.device_requests WHERE user_code_hash = $1 AND expires_at <= $2"),
        )
        .bind(&uh[..])
        .bind(ctx.now)
        .execute(&mut *c)
        .await?;
        let uid: Option<Uuid> = sqlx::query_scalar(&db.s(
            "INSERT INTO @@.device_requests (device_code_hash, user_code_hash, uid, runner_name, client_name, client_version, requester, interval_secs, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9 + make_interval(secs => $10))
             ON CONFLICT DO NOTHING RETURNING uid",
        ))
        .bind(&session::hash(&device_code)[..])
        .bind(&uh[..])
        .bind(Uuid::now_v7())
        .bind(req.runner_name)
        .bind(req.client_name)
        .bind(req.client_version)
        .bind(&requester)
        .bind(INTERVAL_SECS)
        .bind(ctx.now)
        .bind(DEVICE_TTL.as_secs_f64())
        .fetch_optional(&mut *c)
        .await?;
        if let Some(uid) = uid {
            accounts::audit(
                db,
                c,
                ctx,
                Actor::default(),
                "device.request",
                &format!("device:{uid}"),
                json!({ "runner_name": req.runner_name, "client_name": req.client_name, "client_version": req.client_version, "requester": requester }),
            )
            .await?;
            return Ok(Ok(Created {
                uid,
                device_code,
                user_code: format_user_code(&user),
                expires_in: DEVICE_TTL.as_secs(),
                interval: INTERVAL_SECS,
            }));
        }
    }
    Err(accounts::Error::Internal(
        "could not find a free user code in 5 tries".into(),
    ))
}

/// The live (not expired) request with this user code (normalised), in any state.
pub async fn find(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    norm: &str,
) -> Result<Option<Pending>, sqlx::Error> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT {PENDING_COLS} FROM @@.device_requests WHERE user_code_hash = $1 AND expires_at > $2"
    )))
    .bind(&user_code_hash(norm)[..])
    .bind(now)
    .fetch_optional(&mut *c)
    .await?;
    row.as_ref().map(pending_from).transpose()
}

/// Wrong codes in the window: (by this account, from this address).
pub async fn wrong_counts(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    account: Uuid,
    address: &str,
) -> Result<(i64, i64), sqlx::Error> {
    let row = sqlx::query(&db.s(
        "SELECT (SELECT count(*) FROM @@.device_attempts WHERE account_uid = $1 AND at > $3 - make_interval(secs => $4)) AS by_account,
                (SELECT count(*) FROM @@.device_attempts WHERE address = $2 AND at > $3 - make_interval(secs => $4)) AS by_address",
    ))
    .bind(account)
    .bind(address)
    .bind(now)
    .bind(ATTEMPT_WINDOW.as_secs_f64())
    .fetch_one(&mut *c)
    .await?;
    Ok((row.try_get("by_account")?, row.try_get("by_address")?))
}

pub fn too_many(counts: (i64, i64)) -> bool {
    counts.0 >= MAX_WRONG_PER_ACCOUNT || counts.1 >= MAX_WRONG_PER_ADDRESS
}

/// Count a wrong code and audit it (`device.code_wrong`; neither the code nor the address in
/// the detail).
pub async fn record_wrong(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    account: Uuid,
    address: &str,
) -> accounts::Result<()> {
    sqlx::query(
        &db.s("INSERT INTO @@.device_attempts (at, account_uid, address) VALUES ($1, $2, $3)"),
    )
    .bind(ctx.now)
    .bind(account)
    .bind(address.chars().take(64).collect::<String>())
    .execute(&mut *c)
    .await?;
    accounts::audit(
        db,
        c,
        ctx,
        Actor {
            account: Some(account),
            runner: None,
        },
        "device.code_wrong",
        &format!("account:{account}"),
        json!({}),
    )
    .await
}

/// What a decision on the approval page came to.
#[derive(Debug)]
pub enum Decided {
    Approved(Pending),
    Denied(Pending),
    /// Someone (perhaps this person, in another tab) decided first: `approved` or `denied`.
    AlreadyDecided(String),
    NotFound,
    /// The deciding account is suspended or revoked (approval only).
    AccountInactive,
    /// The account has `max_runners_per_account` live runners already (approval only).
    RunnerCap(u32),
    /// A Deny past the wrong-code limit: done if the code named a waiting request; the page
    /// does not say which (the handler only).
    DeniedQuietly,
}

/// Approve or deny the live pending request with this user code (normalised) as `account`.
/// One conditional UPDATE: of two decisions at once exactly one takes effect.
/// Writes `device.approve` or `device.deny`.
pub async fn decide(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    account: Uuid,
    norm: &str,
    approve: bool,
) -> accounts::Result<Decided> {
    let Some(p) = find(db, c, ctx.now, norm).await? else {
        return Ok(Decided::NotFound);
    };
    if p.state != "pending" {
        return Ok(Decided::AlreadyDecided(p.state));
    }
    if approve {
        // Read without a lock (the poll takes the request row, then the account); the poll
        // checks both again when it issues the token.
        let row = sqlx::query(&db.s(
            "SELECT (a.revoked_at IS NOT NULL OR (a.suspended_until IS NOT NULL AND a.suspended_until > $2)) AS inactive,
                    (SELECT count(*) FROM @@.runners r WHERE r.account_uid = a.uid AND r.revoked_at IS NULL) AS live
             FROM @@.accounts a WHERE a.uid = $1",
        ))
        .bind(account)
        .bind(ctx.now)
        .fetch_optional(&mut *c)
        .await?;
        let Some(row) = row else {
            return Ok(Decided::AccountInactive);
        };
        if row.try_get::<bool, _>("inactive")? {
            return Ok(Decided::AccountInactive);
        }
        if row.try_get::<i64, _>("live")? >= i64::from(db.max_runners_per_account) {
            return Ok(Decided::RunnerCap(db.max_runners_per_account));
        }
    }
    let state = if approve { "approved" } else { "denied" };
    let updated: Option<Uuid> = sqlx::query_scalar(&db.s(
        "UPDATE @@.device_requests SET state = $3, account_uid = $2, decided_at = $4
         WHERE user_code_hash = $1 AND state = 'pending' AND expires_at > $4 RETURNING uid",
    ))
    .bind(&user_code_hash(norm)[..])
    .bind(account)
    .bind(state)
    .bind(ctx.now)
    .fetch_optional(&mut *c)
    .await?;
    if updated.is_none() {
        // Decided (or expired) by someone else between the read and the update.
        return Ok(match find(db, c, ctx.now, norm).await? {
            Some(q) if q.state != "pending" => Decided::AlreadyDecided(q.state),
            _ => Decided::NotFound,
        });
    }
    accounts::audit(
        db,
        c,
        ctx,
        Actor {
            account: Some(account),
            runner: None,
        },
        if approve {
            "device.approve"
        } else {
            "device.deny"
        },
        &format!("device:{}", p.uid),
        json!({ "runner_name": p.runner_name, "client_name": p.client_name, "client_version": p.client_version, "requester": p.requester }),
    )
    .await?;
    let mut p = p;
    p.state = state.into();
    p.account_uid = Some(account);
    Ok(if approve {
        Decided::Approved(p)
    } else {
        Decided::Denied(p)
    })
}

/// The answer to one poll.
#[allow(clippy::large_enum_variant)] // one per request; Issued is the common end
pub enum Poll {
    Pending,
    /// Polled too soon: the new interval in seconds.
    SlowDown(i32),
    Denied,
    Expired,
    /// No such request (never made, or already collected).
    Unknown,
    /// Approved, but no token can be issued (account inactive, runner cap): `access_denied`
    /// with this description.
    Refused(String),
    Issued {
        account: Account,
        runner: Runner,
        token: NewToken,
    },
}

impl std::fmt::Debug for Poll {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Poll::Pending => f.write_str("Pending"),
            Poll::SlowDown(i) => write!(f, "SlowDown({i})"),
            Poll::Denied => f.write_str("Denied"),
            Poll::Expired => f.write_str("Expired"),
            Poll::Unknown => f.write_str("Unknown"),
            Poll::Refused(m) => write!(f, "Refused({m:?})"),
            Poll::Issued { runner, token, .. } => {
                write!(f, "Issued({}, {token:?})", runner.name)
            }
        }
    }
}

/// `base`, or `base-2`, `base-3`, … (cut to fit 64 characters): the first name none of the
/// account's live runners has (compared case-insensitively, as the unique index does).
async fn free_runner_name(
    db: &Db,
    c: &mut PgConnection,
    account: Uuid,
    base: &str,
) -> accounts::Result<String> {
    let taken: Vec<String> = sqlx::query_scalar(
        &db.s("SELECT lower(name) FROM @@.runners WHERE account_uid = $1 AND revoked_at IS NULL"),
    )
    .bind(account)
    .fetch_all(&mut *c)
    .await?;
    if !taken.contains(&base.to_lowercase()) {
        return Ok(base.to_string());
    }
    for n in 2..1000 {
        let suffix = format!("-{n}");
        let keep = 64 - suffix.len();
        let cut: String = base.chars().take(keep).collect();
        let name = format!("{cut}{suffix}");
        if !taken.contains(&name.to_lowercase()) {
            return Ok(name);
        }
    }
    Err(accounts::Error::Internal("no free runner name".into()))
}

async fn delete_request(db: &Db, c: &mut PgConnection, hash: &[u8; 32]) -> Result<(), sqlx::Error> {
    sqlx::query(&db.s("DELETE FROM @@.device_requests WHERE device_code_hash = $1"))
        .bind(&hash[..])
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// One poll with `device_code` (the CLI's secret). The caller commits on `c` afterwards (every
/// outcome but `Unknown` changes the row). See the module notes for the single-use guard.
pub async fn poll(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    device_code: &str,
) -> accounts::Result<Poll> {
    if !session::well_formed(device_code) {
        return Ok(Poll::Unknown);
    }
    let hash = session::hash(device_code);
    // The guard: this row lock makes polls of one request run one after the other, and the
    // row is deleted before the lock is released when a token is issued.
    let row = sqlx::query(&db.s(
        "SELECT uid, state, account_uid, runner_name, client_name, client_version, requester, interval_secs, last_poll_at, expires_at
         FROM @@.device_requests WHERE device_code_hash = $1 FOR UPDATE",
    ))
    .bind(&hash[..])
    .fetch_optional(&mut *c)
    .await?;
    let Some(row) = row else {
        return Ok(Poll::Unknown);
    };
    let uid: Uuid = row.try_get("uid")?;
    let state: String = row.try_get("state")?;
    let interval: i32 = row.try_get("interval_secs")?;
    let last: Option<DateTime<Utc>> = row.try_get("last_poll_at")?;
    let expires: DateTime<Utc> = row.try_get("expires_at")?;
    if expires <= ctx.now {
        delete_request(db, c, &hash).await?;
        return Ok(Poll::Expired);
    }
    if let Some(last) = last {
        if ctx.now - last < chrono::Duration::seconds(i64::from(interval)) {
            let next = (interval + SLOW_DOWN_STEP_SECS).min(MAX_INTERVAL_SECS);
            sqlx::query(&db.s(
                "UPDATE @@.device_requests SET interval_secs = $2, last_poll_at = $3 WHERE device_code_hash = $1",
            ))
            .bind(&hash[..])
            .bind(next)
            .bind(ctx.now)
            .execute(&mut *c)
            .await?;
            return Ok(Poll::SlowDown(next));
        }
    }
    sqlx::query(
        &db.s("UPDATE @@.device_requests SET last_poll_at = $2 WHERE device_code_hash = $1"),
    )
    .bind(&hash[..])
    .bind(ctx.now)
    .execute(&mut *c)
    .await?;
    match state.as_str() {
        "pending" => return Ok(Poll::Pending),
        "denied" => {
            delete_request(db, c, &hash).await?;
            return Ok(Poll::Denied);
        }
        _ => {}
    }
    let account_uid: Uuid = row
        .try_get::<Option<Uuid>, _>("account_uid")?
        .ok_or_else(|| accounts::Error::Internal("approved request without account".into()))?;
    let runner_name: String = row.try_get("runner_name")?;
    let client_name: String = row.try_get("client_name")?;
    let client_version: String = row.try_get("client_version")?;
    let requester: String = row.try_get("requester")?;
    // The account as it is now (locked as runner creation locks it).
    let arow = sqlx::query(&db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.uid = $1 FOR NO KEY UPDATE",
        account_cols("a")
    )))
    .bind(account_uid)
    .fetch_one(&mut *c)
    .await?;
    let account = account_from(&arow)?;
    let actor = Actor {
        account: Some(account_uid),
        runner: None,
    };
    let refuse = |reason: &'static str| json!({ "reason": reason, "runner_name": runner_name, "client_name": client_name });
    if account.revoked_at.is_some() || account.suspended_until.is_some_and(|u| u > ctx.now) {
        delete_request(db, c, &hash).await?;
        accounts::audit(
            db,
            c,
            ctx,
            actor,
            "device.refuse",
            &format!("device:{uid}"),
            refuse("account suspended or revoked"),
        )
        .await?;
        return Ok(Poll::Refused(s::DEV_ACCOUNT_INACTIVE.into()));
    }
    let name = free_runner_name(db, c, account_uid, &runner_name).await?;
    let (runner, token) = match accounts::create_runner(db, c, ctx, actor, account_uid, &name).await
    {
        Ok(x) => x,
        // The runner cap (checked before any write, so the transaction is still usable).
        Err(accounts::Error::Conflict(m)) => {
            delete_request(db, c, &hash).await?;
            accounts::audit(
                db,
                c,
                ctx,
                actor,
                "device.refuse",
                &format!("device:{uid}"),
                refuse("runner cap"),
            )
            .await?;
            return Ok(Poll::Refused(m));
        }
        Err(e) => return Err(e),
    };
    delete_request(db, c, &hash).await?;
    accounts::audit(
        db,
        c,
        ctx,
        actor,
        "device.token",
        &format!("device:{uid}"),
        json!({
            "runner": runner.uid.to_string(),
            "runner_name": runner.name,
            "token_prefix": token.prefix(),
            "client_name": client_name,
            "client_version": client_version,
            "requester": requester,
        }),
    )
    .await?;
    Ok(Poll::Issued {
        account,
        runner,
        token,
    })
}

/// Remove expired requests and attempts older than the window (as of `now`).
pub async fn cleanup(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<(u64, u64), sqlx::Error> {
    let r = sqlx::query(&db.s("DELETE FROM @@.device_requests WHERE expires_at <= $1"))
        .bind(now)
        .execute(&mut *c)
        .await?
        .rows_affected();
    let a = sqlx::query(
        &db.s("DELETE FROM @@.device_attempts WHERE at <= $1 - make_interval(secs => $2)"),
    )
    .bind(now)
    .bind(ATTEMPT_WINDOW.as_secs_f64())
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok((r, a))
}

// ── JSON endpoints (the CLI) ─────────────────────────────────────────

pub fn api_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/device/code", post(code_endpoint))
        .route_layer(from_fn(limit_code))
        .merge(
            Router::new()
                .route("/auth/device/token", post(token_endpoint))
                .route_layer(from_fn(limit_poll)),
        )
}

/// The TCP peer (absent in in-process tests).
pub struct Peer(pub Option<PeerAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Peer(parts.extensions.get::<PeerAddr>().copied()))
    }
}

/// An OAuth error body (RFC 6749 section 5.2), never cached.
fn oauth(status: StatusCode, error: &str, description: Option<&str>, extra: Value) -> Response {
    let mut body = json!({ "error": error });
    if let Some(d) = description {
        body["error_description"] = json!(d);
    }
    if let (Some(b), Value::Object(m)) = (body.as_object_mut(), extra) {
        b.extend(m);
    }
    no_store((status, Json(body)).into_response())
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut()
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    r
}

async fn limited(
    lim: &crate::ratelimit::Limiter,
    si: &SignIn,
    req: Request,
    next: Next,
) -> Response {
    let key = client_key(si, req.extensions().get::<PeerAddr>(), req.headers());
    match lim.take(key) {
        Ok(()) => next.run(req).await,
        Err(wait) => {
            let mut r = oauth(
                StatusCode::TOO_MANY_REQUESTS,
                "slow_down",
                Some("too many requests from this address"),
                json!({}),
            );
            r.headers_mut().insert(RETRY_AFTER, HeaderValue::from(wait));
            r
        }
    }
}

async fn limit_code(Extension(si): Extension<Arc<SignIn>>, req: Request, next: Next) -> Response {
    limited(&si.limiter, &si, req, next).await
}

async fn limit_poll(Extension(si): Extension<Arc<SignIn>>, req: Request, next: Next) -> Response {
    limited(&si.poll_limiter, &si, req, next).await
}

/// The request's fields: a JSON object of strings, or a form (RFC 8628 uses forms).
fn fields(headers: &HeaderMap, body: &Bytes) -> Result<HashMap<String, String>, String> {
    let json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.trim_start().starts_with("application/json"));
    if !json {
        return Ok(form_map(body));
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| {
        format!(
            "the body is not JSON (line {}, column {})",
            e.line(),
            e.column()
        )
    })?;
    let Value::Object(m) = v else {
        return Err("the body must be a JSON object".into());
    };
    let mut out = HashMap::new();
    for (k, v) in m {
        match v {
            Value::String(s) => {
                out.insert(k, s);
            }
            Value::Null => {}
            _ => return Err(format!("{k} must be a string")),
        }
    }
    Ok(out)
}

fn internal(st: &AppState, e: accounts::Error) -> Response {
    match e {
        accounts::Error::Db(e) => {
            tracing::warn!(error = %st.db.err(e), "device login: database error");
            oauth(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                Some("the server's database is not available"),
                json!({}),
            )
        }
        accounts::Error::Invalid(m) => oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            Some(&m),
            json!({}),
        ),
        other => {
            tracing::error!(error = ?other, "device login: internal error");
            oauth(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                None,
                json!({}),
            )
        }
    }
}

async fn code_endpoint(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let f = match fields(&headers, &body) {
        Ok(f) => f,
        Err(m) => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                Some(&m),
                json!({}),
            )
        }
    };
    let get = |k: &str| f.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let (runner_name, client_name, client_version) = (
        get("runner_name"),
        get("client_name"),
        get("client_version"),
    );
    let requester = address_text(client_key(&si, peer.as_ref(), &headers));
    let rid = request_id_of(&headers);
    let made = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        si.maybe_cleanup(&st.db, &mut tx, &ctx).await?;
        let out = create(
            &st.db,
            &mut tx,
            &ctx,
            si.max_device_requests,
            si.max_device_requests_per_address,
            &NewRequest {
                runner_name: &runner_name,
                client_name: &client_name,
                client_version: &client_version,
                requester: &requester,
            },
        )
        .await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(out)
    };
    match made.await {
        Ok(Ok(c)) => {
            let uri = si.public.join("/auth/device");
            no_store(
                Json(json!({
                    "device_code": c.device_code,
                    "user_code": c.user_code,
                    "verification_uri": uri,
                    "verification_uri_complete": format!("{uri}?code={}", c.user_code),
                    "expires_in": c.expires_in,
                    "interval": c.interval,
                }))
                .into_response(),
            )
        }
        Ok(Err(Busy::Address)) => oauth(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            Some("too many device logins are waiting from your address; finish or let them expire (10 minutes)"),
            json!({}),
        ),
        Ok(Err(Busy::Server)) => {
            tracing::warn!(
                max = si.max_device_requests,
                "device login: too many requests waiting"
            );
            oauth(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                Some(
                    "too many device logins are waiting on this server; try again in a few minutes",
                ),
                json!({}),
            )
        }
        Err(e) => internal(&st, e),
    }
}

async fn token_endpoint(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let f = match fields(&headers, &body) {
        Ok(f) => f,
        Err(m) => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                Some(&m),
                json!({}),
            )
        }
    };
    // RFC 8628 section 3.4: required.
    match f.get("grant_type").map(String::as_str) {
        Some(GRANT_TYPE) => {}
        Some(_) => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                None,
                json!({}),
            )
        }
        None => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                Some("grant_type is missing"),
                json!({}),
            )
        }
    }
    let Some(code) = f.get("device_code").map(|c| c.trim().to_string()) else {
        return oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            Some("device_code is missing"),
            json!({}),
        );
    };
    let rid = request_id_of(&headers);
    let polled = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        let out = poll(&st.db, &mut tx, &ctx, &code).await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(out)
    };
    let bad = |e: &str, d: Option<&str>, extra: Value| oauth(StatusCode::BAD_REQUEST, e, d, extra);
    match polled.await {
        Ok(Poll::Pending) => bad("authorization_pending", None, json!({})),
        Ok(Poll::SlowDown(i)) => bad("slow_down", None, json!({ "interval": i })),
        Ok(Poll::Denied) => bad("access_denied", None, json!({})),
        Ok(Poll::Expired) => bad("expired_token", None, json!({})),
        Ok(Poll::Unknown) => bad(
            "invalid_grant",
            Some("unknown or already used device_code"),
            json!({}),
        ),
        Ok(Poll::Refused(m)) => bad("access_denied", Some(&m), json!({})),
        Ok(Poll::Issued {
            account,
            runner,
            token,
        }) => no_store(
            Json(json!({
                "access_token": token.expose(),
                "token_type": "Bearer",
                "token_prefix": token.prefix(),
                "runner": { "uid": runner.uid.to_string(), "name": runner.name },
                "account": { "uid": account.uid.to_string(), "nickname": account.nickname },
            }))
            .into_response(),
        ),
        Err(e) => internal(&st, e),
    }
}

// ── Pages (the person approving) ─────────────────────────────────────

pub fn page_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/device", get(device_form).post(device_lookup))
        .route("/auth/device/decision", post(device_decision))
        .route("/auth/device/done", get(device_done))
}

fn code_form(csrf: &str, value: &str, note: Option<&str>) -> String {
    let note = note
        .map(|n| format!("<p class=\"error\">{}</p>\n", esc(n)))
        .unwrap_or_default();
    format!(
        "<p>{}</p>\n{note}<form method=\"post\" action=\"/auth/device\" class=\"stack\">\n{}\n<label>{} <input type=\"text\" class=\"code\" name=\"code\" value=\"{}\" required maxlength=\"16\" autocomplete=\"off\" autocapitalize=\"characters\" spellcheck=\"false\"></label>\n<button type=\"submit\">{}</button>\n</form>",
        esc(s::DEV_INTRO),
        ui::csrf_field(csrf),
        esc(s::DEV_CODE_LABEL),
        esc(value),
        esc(s::DEV_CONTINUE)
    )
}

async fn device_form(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let q = query_map(q);
    // Only a well-formed code is carried along (and only ever filled in, never approved).
    let code = q
        .get("code")
        .and_then(|c| normalize_user_code(c))
        .map(|c| format_user_code(&c));
    let here = match &code {
        Some(c) => format!("/auth/device?code={c}"),
        None => "/auth/device".to_string(),
    };
    let (secret, live) = match current(&st, &si, &headers).await {
        Ok(Some(c)) => c,
        Ok(None) => return redirect(&format!("/?return_to={}", ui::url_encode(&here)), vec![]),
        Err(e) => return unavailable(&st, e),
    };
    let csrf = session::csrf_for(&secret);
    let nav = crate::pages::nav(&csrf, &live, "/auth/device");
    ui::layout(
        StatusCode::OK,
        s::T_DEVICE,
        Some(&nav),
        &code_form(&csrf, code.as_deref().unwrap_or(""), None),
    )
}

#[allow(clippy::result_large_err)] // the Err is the page to answer with
/// A signed-in, CSRF-checked, not suspended form POST: (session secret, live session, form).
async fn posted(
    st: &AppState,
    si: &SignIn,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(String, session::Live, HashMap<String, String>), Response> {
    let form = form_map(body);
    let (secret, live) = match current(st, si, headers).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(message(
                StatusCode::UNAUTHORIZED,
                s::T_NOT_SIGNED_IN,
                s::MSG_SIGN_IN_FIRST,
            ))
        }
        Err(e) => return Err(unavailable(st, e)),
    };
    if !csrf_checked(si, headers, &form, &secret) {
        return Err(message(StatusCode::FORBIDDEN, s::T_DEVICE, s::MSG_CSRF));
    }
    if live.suspended {
        return Err(message(
            StatusCode::FORBIDDEN,
            s::T_NOT_ALLOWED,
            s::DEV_ACCOUNT_INACTIVE,
        ));
    }
    Ok((secret, live, form))
}

fn page_db_error(st: &AppState, e: accounts::Error) -> Response {
    crate::web::accounts_error(st, e)
}

async fn device_lookup(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (secret, live, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let csrf = session::csrf_for(&secret);
    let nav = crate::pages::nav(&csrf, &live, "/auth/device");
    let typed = form.get("code").map(|c| c.trim()).unwrap_or("");
    let typed_short: String = typed.chars().take(16).collect();
    let address = address_text(client_key(&si, peer.as_ref(), &headers));
    let rid = request_id_of(&headers);
    let account = live.account.uid;
    let looked = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        if too_many(wrong_counts(&st.db, &mut tx, ctx.now, account, &address).await?) {
            return Ok(Err(StatusCode::TOO_MANY_REQUESTS));
        }
        let Some(norm) = normalize_user_code(typed) else {
            return Ok(Err(StatusCode::BAD_REQUEST));
        };
        match find(&st.db, &mut tx, ctx.now, &norm).await? {
            None => {
                record_wrong(&st.db, &mut tx, &ctx, account, &address).await?;
                tx.commit().await?;
                Ok(Err(StatusCode::NOT_FOUND))
            }
            Some(p) => Ok(Ok((norm, p))),
        }
    };
    let found: accounts::Result<Result<(String, Pending), StatusCode>> = looked.await;
    let layout = |status, body: String| ui::layout(status, s::T_DEVICE, Some(&nav), &body);
    match found {
        Err(e) => page_db_error(&st, e),
        Ok(Err(StatusCode::TOO_MANY_REQUESTS)) => layout(
            StatusCode::TOO_MANY_REQUESTS,
            format!("<p class=\"error\">{}</p>", esc(s::DEV_TOO_MANY)),
        ),
        Ok(Err(StatusCode::BAD_REQUEST)) => layout(
            StatusCode::BAD_REQUEST,
            code_form(&csrf, &typed_short, Some(s::DEV_BAD_FORMAT)),
        ),
        Ok(Err(_)) => layout(
            StatusCode::BAD_REQUEST,
            code_form(&csrf, &typed_short, Some(s::DEV_UNKNOWN)),
        ),
        Ok(Ok((_, p))) if p.state == "approved" => layout(
            StatusCode::CONFLICT,
            format!("<p>{}</p>", esc(s::DEV_ALREADY_APPROVED)),
        ),
        Ok(Ok((_, p))) if p.state == "denied" => layout(
            StatusCode::CONFLICT,
            format!("<p>{}</p>", esc(s::DEV_ALREADY_DENIED)),
        ),
        Ok(Ok((norm, p))) => ui::layout(
            StatusCode::OK,
            s::T_DEVICE_CONFIRM,
            Some(&nav),
            &confirm_body(&csrf, &norm, &p, &live.account.nickname, &address),
        ),
    }
}

/// The approval page: what asks, the warning, Approve and Deny (two POST forms).
/// `approver` is the address of the browser looking at it ([`address_text`]); when it differs
/// from the requester's, the page says so prominently.
pub fn confirm_body(csrf: &str, norm: &str, p: &Pending, nickname: &str, approver: &str) -> String {
    let code = format_user_code(norm);
    let form = |decision: &str, label: &str, class: &str| {
        format!(
            "<form method=\"post\" action=\"/auth/device/decision\">{}<input type=\"hidden\" name=\"code\" value=\"{}\"><input type=\"hidden\" name=\"decision\" value=\"{decision}\"><button type=\"submit\"{class}>{}</button></form>",
            ui::csrf_field(csrf),
            esc(&code),
            esc(label)
        )
    };
    let differs = if approver != p.requester {
        format!(
            "<p class=\"error\"><strong>{}</strong></p>\n",
            esc(s::DEV_OTHER_ADDRESS)
        )
    } else {
        String::new()
    };
    format!(
        "<div class=\"warn\"><p><strong>{}</strong></p><p>{}</p></div>\n{differs}<section class=\"card\"><dl class=\"facts\">\n<dt>{}</dt><dd><strong>{}</strong></dd>\n<dt>{}</dt><dd>{} {}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n</dl></section>\n<div class=\"buttons\">{}{}</div>",
        esc(s::DEV_WARN),
        esc(s::DEV_WARN_MORE),
        esc(s::DEV_COMPUTER),
        esc(&p.runner_name),
        esc(s::DEV_CLIENT),
        esc(&p.client_name),
        esc(&p.client_version),
        esc(s::DEV_REQUESTED),
        ui::time(&p.created_at),
        esc(s::DEV_EXPIRES),
        ui::time(&p.expires_at),
        esc(s::DEV_FROM),
        esc(&p.requester),
        esc(s::DEV_YOUR_ADDRESS),
        esc(approver),
        esc(s::DEV_AS),
        esc(nickname),
        form("approve", s::DEV_APPROVE, ""),
        form("deny", s::DEV_DENY, " class=\"plain\""),
    )
}

async fn device_decision(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (secret, live, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let csrf = session::csrf_for(&secret);
    let nav = crate::pages::nav(&csrf, &live, "/auth/device");
    let approve = match form.get("decision").map(String::as_str) {
        Some("approve") => true,
        Some("deny") => false,
        _ => {
            return message(
                StatusCode::BAD_REQUEST,
                s::T_NOT_ACCEPTED,
                s::DEV_BAD_FORMAT,
            )
        }
    };
    let Some(norm) = form.get("code").and_then(|c| normalize_user_code(c)) else {
        return message(
            StatusCode::BAD_REQUEST,
            s::T_NOT_ACCEPTED,
            s::DEV_BAD_FORMAT,
        );
    };
    let address = address_text(client_key(&si, peer.as_ref(), &headers));
    let rid = request_id_of(&headers);
    let account = live.account.uid;
    let decided = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        // Deny is always possible, even past the wrong-code limit (someone may be trying to get
        // this person to approve). Past the limit the answer does not say whether the code
        // named anything, so Deny cannot be used to test codes.
        let limited = too_many(wrong_counts(&st.db, &mut tx, ctx.now, account, &address).await?);
        if limited && approve {
            return Ok(None);
        }
        if limited {
            decide(&st.db, &mut tx, &ctx, account, &norm, false).await?;
            tx.commit().await?;
            return Ok(Some(Decided::DeniedQuietly));
        }
        let d = decide(&st.db, &mut tx, &ctx, account, &norm, approve).await?;
        if matches!(d, Decided::NotFound) {
            // A decision for a code that names nothing counts like a wrong code typed.
            record_wrong(&st.db, &mut tx, &ctx, account, &address).await?;
        }
        tx.commit().await?;
        Ok::<_, accounts::Error>(Some(d))
    };
    let msg = |status, text: &str| {
        ui::layout(
            status,
            s::T_DEVICE,
            Some(&nav),
            &format!("<p class=\"error\">{}</p>", esc(text)),
        )
    };
    match decided.await {
        Err(e) => page_db_error(&st, e),
        Ok(None) => msg(StatusCode::TOO_MANY_REQUESTS, s::DEV_TOO_MANY),
        Ok(Some(Decided::Approved(_))) => redirect("/auth/device/done?r=approved", vec![]),
        Ok(Some(Decided::Denied(_))) => redirect("/auth/device/done?r=denied", vec![]),
        Ok(Some(Decided::DeniedQuietly)) => redirect("/auth/device/done?r=denied-if-any", vec![]),
        Ok(Some(Decided::AlreadyDecided(st))) => msg(
            StatusCode::CONFLICT,
            if st == "approved" {
                s::DEV_ALREADY_APPROVED
            } else {
                s::DEV_ALREADY_DENIED
            },
        ),
        Ok(Some(Decided::NotFound)) => msg(StatusCode::NOT_FOUND, s::DEV_UNKNOWN),
        Ok(Some(Decided::AccountInactive)) => msg(StatusCode::FORBIDDEN, s::DEV_ACCOUNT_INACTIVE),
        Ok(Some(Decided::RunnerCap(max))) => msg(StatusCode::CONFLICT, &s::dev_runner_cap(max)),
    }
}

/// After a decision (POST-redirect-GET, so a reload repeats nothing).
async fn device_done(RawQuery(q): RawQuery) -> Response {
    let q = query_map(q);
    match q.get("r").map(String::as_str) {
        Some("approved") => message(StatusCode::OK, s::T_DEVICE_DONE, s::DEV_APPROVED),
        Some("denied") => message(StatusCode::OK, s::T_DEVICE_DONE, s::DEV_DENIED),
        Some("denied-if-any") => message(StatusCode::OK, s::T_DEVICE_DONE, s::DEV_DENIED_IF_ANY),
        _ => redirect("/auth/device", vec![]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_codes_use_the_unambiguous_alphabet_and_read_back_loosely() {
        for c in USER_CODE_ALPHABET {
            assert!(!b"AEIOU01".contains(c), "{}", *c as char);
        }
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let c = new_user_code().unwrap();
            assert_eq!(c.len(), USER_CODE_LEN);
            assert!(c.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)), "{c}");
            seen.insert(c.clone());
            let shown = format_user_code(&c);
            assert_eq!(shown.len(), 9);
            assert_eq!(&shown[4..5], "-");
            assert_eq!(normalize_user_code(&shown).as_deref(), Some(c.as_str()));
            assert_eq!(
                normalize_user_code(&shown.to_lowercase()).as_deref(),
                Some(c.as_str())
            );
            assert_eq!(normalize_user_code(&c).as_deref(), Some(c.as_str()));
        }
        assert!(seen.len() > 190, "codes repeat: {}", seen.len());
        for bad in [
            "",
            "BCDF-GHJ",
            "BCDF-GHJKL",
            "BCDF-GHJ0",
            "ABCD-EFGH",
            "BCDF_GHJK",
        ] {
            assert_eq!(normalize_user_code(bad), None, "{bad}");
        }
        assert_eq!(
            normalize_user_code(" bcdf - ghjk ").as_deref(),
            Some("BCDFGHJK")
        );
        assert_ne!(user_code_hash("BCDFGHJK"), user_code_hash("BCDFGHJL"));
    }

    #[test]
    fn addresses_are_shown_per_v4_address_or_v6_64() {
        assert_eq!(
            address_text(Some("198.51.100.7".parse().unwrap())),
            "198.51.100.7"
        );
        assert_eq!(
            address_text(Some("2001:db8:1:2::9".parse().unwrap())),
            "2001:db8:1:2::/64"
        );
        assert_eq!(address_text(None), "unknown");
    }

    #[test]
    fn client_texts_are_short_printable_ascii() {
        assert!(check_text("cosmea", 64, "x").is_ok());
        assert!(check_text("", 64, "x").is_err());
        assert!(check_text("a\nb", 64, "x").is_err());
        assert!(check_text(&"a".repeat(65), 64, "x").is_err());
        assert!(check_text("é", 64, "x").is_err());
    }

    #[test]
    fn the_confirmation_page_escapes_what_the_computer_sent() {
        let p = Pending {
            uid: Uuid::now_v7(),
            runner_name: "box".into(),
            client_name: "<script>x</script>".into(),
            client_version: "1\"2".into(),
            requester: "198.51.100.7".into(),
            state: "pending".into(),
            account_uid: None,
            created_at: DateTime::from_timestamp_micros(1_763_800_000_000_000).unwrap(),
            expires_at: DateTime::from_timestamp_micros(1_763_800_600_000_000).unwrap(),
        };
        let html = confirm_body("csrf", "BCDFGHJK", &p, "<b>me</b>", "203.0.113.9");
        assert!(html.contains("different address"), "{html}");
        assert!(!confirm_body("csrf", "BCDFGHJK", &p, "me", "198.51.100.7")
            .contains("different address"));
        assert!(
            !html.contains("<script>") && !html.contains("<b>me"),
            "{html}"
        );
        assert!(html.contains("&lt;script&gt;") && html.contains("1&quot;2"));
        assert!(html.contains("Only approve if you started this login yourself."));
        assert!(html.contains("value=\"BCDF-GHJK\""));
        assert_eq!(html.matches("action=\"/auth/device/decision\"").count(), 2);
    }
}
