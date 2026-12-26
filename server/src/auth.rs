//! Who is calling: `Authorization: Bearer <token>` resolved to its runner and account in one
//! query against the database clock ([`Principal`]), or, for the `/v1` routes, a browser
//! session cookie ([`Caller`]). Nothing the client sends besides the token or the session
//! cookie decides the actor.
//!
//! A request with an `Authorization` header is always a token request (a session cookie
//! beside it is ignored), so bearer clients are unaffected by sessions and CSRF. A
//! cookie-authenticated request that changes state (anything but GET / HEAD / OPTIONS) needs
//! the session's CSRF token in `X-CSRF-Token` and must pass the origin check
//! (`session::same_origin`), else 403 `{"error":"csrf check failed"}`.
//!
//! - 401 with one fixed body when the header is missing or malformed, or the token is unknown,
//!   revoked or expired, or its runner or account is revoked: the caller is not told which.
//! - 403 "account suspended" (with `suspendedUntil`) while `suspended_until` is in the future.
//! - 403 `person_required` when browser sign-in is configured and a runner's token (directly
//!   or through MCP) calls a route kept for a person: adding a runner, rotating or revoking a
//!   runner other than its own, and every admin route ([`Caller::require_person`]). Without
//!   sign-in no session can exist and the token keeps those routes.
//! - `last_used_at` (token) and `last_seen_at` (runner, account) are written at most once a
//!   minute per token ([`TOUCH_EVERY_SECS`]), not on every request.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::Method;
use sqlx::Row;
use uuid::Uuid;

use crate::accounts::{
    account_cols, account_from, runner_cols, runner_from, Account, Actor, Runner,
};
use crate::api::ApiError;
use crate::db::Db;
use crate::http::{AppState, REQUEST_ID};
use crate::session::{self, SESSION};
use crate::token;
use crate::web::SignIn;

/// The least time between two writes of `last_used_at` for one token.
pub const TOUCH_EVERY_SECS: i64 = 60;

/// A caller already resolved by the MCP endpoint, carried on its internal requests.
#[derive(Debug, Clone)]
pub struct Resolved(pub Principal);

/// The authenticated caller of one request.
#[derive(Debug, Clone)]
pub struct Principal {
    pub account: Account,
    pub runner: Runner,
    pub token_uid: Uuid,
    pub token_prefix: String,
    /// The server's request id (for the audit log).
    pub request_id: String,
}

impl Principal {
    pub fn actor(&self) -> Actor {
        Actor {
            account: Some(self.account.uid),
            runner: Some(self.runner.uid),
        }
    }

    /// 403 unless the account is an admin.
    pub fn require_admin(&self) -> Result<(), ApiError> {
        if self.account.is_admin() {
            Ok(())
        } else {
            Err(ApiError::Forbidden("admin only"))
        }
    }
}

/// Resolve a token's text (already taken from the header). See the module notes.
pub async fn resolve(db: &Db, text: &str, request_id: &str) -> Result<Principal, ApiError> {
    if !token::well_formed(text) {
        return Err(ApiError::Unauthorized);
    }
    let hash = token::hash(text);
    let row = sqlx::query(&db.s(&format!(
        "WITH n AS (SELECT clock_timestamp() AS now)
         SELECT t.uid AS t_uid, t.prefix AS t_prefix,
                (t.last_used_at IS NULL OR t.last_used_at <= n.now - make_interval(secs => $2)) AS t_stale,
                (a.suspended_until IS NOT NULL AND a.suspended_until > n.now) AS a_suspended,
                {}, {}
         FROM n, @@.access_tokens t
         JOIN @@.runners r ON r.uid = t.runner_uid
         JOIN @@.accounts a ON a.uid = r.account_uid
         WHERE t.token_hash = $1
           AND t.revoked_at IS NULL
           AND (t.expires_at IS NULL OR t.expires_at > n.now)
           AND r.revoked_at IS NULL
           AND a.revoked_at IS NULL",
        runner_cols("r"),
        account_cols("a")
    )))
    .bind(&hash[..])
    .bind(TOUCH_EVERY_SECS as f64)
    .fetch_optional(&db.pool)
    .await
    .map_err(|e| ApiError::from_db(db, e))?
    .ok_or(ApiError::Unauthorized)?;
    let get = || -> Result<(Principal, bool, bool), sqlx::Error> {
        Ok((
            Principal {
                account: account_from(&row)?,
                runner: runner_from(&row)?,
                token_uid: row.try_get("t_uid")?,
                token_prefix: row.try_get("t_prefix")?,
                request_id: request_id.to_string(),
            },
            row.try_get("t_stale")?,
            row.try_get("a_suspended")?,
        ))
    };
    let (p, stale, suspended) = get().map_err(|e| ApiError::from_db(db, e))?;
    if stale {
        touch(db, p.token_uid).await;
    }
    if suspended {
        if let Some(until) = p.account.suspended_until {
            return Err(ApiError::Suspended(until));
        }
    }
    Ok(p)
}

/// Write `last_used_at` / `last_seen_at`. The same "older than a minute" guard sits in the
/// statement, so requests that raced past the check above still write once. A failure is
/// logged and does not fail the request.
///
/// The token, runner and account rows are locked in one `SELECT … FOR NO KEY UPDATE SKIP
/// LOCKED`, which never waits: when a rotation, revocation or admin change holds any of them,
/// this write is skipped (the next request a minute on retries), so it cannot deadlock with
/// them or delay them.
async fn touch(db: &Db, token_uid: Uuid) {
    let r = sqlx::query(&db.s(
        "WITH l AS (
           SELECT t.uid AS t_uid, r.uid AS r_uid, a.uid AS a_uid
           FROM @@.access_tokens t
           JOIN @@.runners r ON r.uid = t.runner_uid
           JOIN @@.accounts a ON a.uid = r.account_uid
           WHERE t.uid = $1
             AND (t.last_used_at IS NULL OR t.last_used_at <= clock_timestamp() - make_interval(secs => $2))
           FOR NO KEY UPDATE OF t, r, a SKIP LOCKED
         ), t AS (
           UPDATE @@.access_tokens SET last_used_at = clock_timestamp() WHERE uid IN (SELECT t_uid FROM l)
         ), r AS (
           UPDATE @@.runners SET last_seen_at = clock_timestamp() WHERE uid IN (SELECT r_uid FROM l)
         )
         UPDATE @@.accounts SET last_seen_at = clock_timestamp() WHERE uid IN (SELECT a_uid FROM l)",
    ))
    .bind(token_uid)
    .bind(TOUCH_EVERY_SECS as f64)
    .execute(&db.pool)
    .await;
    if let Err(e) = r {
        tracing::warn!(error = %db.err(e), "cannot record token use");
    }
}

/// The server's request id from the request (set by the request-id layer).
pub fn request_id(parts: &Parts) -> String {
    parts
        .headers
        .get(REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string()
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        // Set only by the MCP endpoint on its internal requests (a client cannot set an
        // extension): the token it already resolved for this POST.
        if let Some(Resolved(p)) = parts.extensions.get::<Resolved>() {
            return Ok(p.clone());
        }
        let text = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(token::bearer)
            .ok_or(ApiError::Unauthorized)?
            .to_string();
        resolve(&st.db, &text, &request_id(parts)).await
    }
}

/// The caller of a `/v1` route: a runner's token, or a person's browser session (then there
/// is no runner and no token).
#[derive(Debug, Clone)]
pub struct Caller {
    pub account: Account,
    pub runner: Option<Runner>,
    pub token_prefix: Option<String>,
    pub request_id: String,
    /// The request came through the MCP endpoint (a lead agent's tool call), not straight
    /// from a runner or a script (stage M3c: what counts as lead activity).
    pub via_mcp: bool,
    /// Browser sign-in is configured (`SignIn` on the router), so a person's session can
    /// exist: the routes kept for a person refuse a token ([`Caller::require_person`]).
    pub sessions_possible: bool,
}

/// Whether a route kept for a person refuses a caller: a runner's `token` while a person's
/// session can exist, and a token on any tool call. A tool call is never a person, and the
/// router it runs on carries no sign-in, so `sessions_possible` alone would let one through
/// if a route kept for a person were ever added there.
fn needs_person(token: bool, sessions_possible: bool, via_mcp: bool) -> bool {
    token && (sessions_possible || via_mcp)
}

/// The refusal of a token on an admin route.
pub const ADMIN_NEEDS_PERSON: &str = "admin actions are taken only by a person signed in on the web (/admin/accounts), never through a runner's token";

impl Caller {
    pub fn actor(&self) -> Actor {
        Actor {
            account: Some(self.account.uid),
            runner: self.runner.as_ref().map(|r| r.uid),
        }
    }

    /// 403 unless the account is an admin, then 403 `person_required` for a token while
    /// sessions can exist.
    pub fn require_admin(&self) -> Result<(), ApiError> {
        if self.account.is_admin() {
            self.require_person(ADMIN_NEEDS_PERSON)
        } else {
            Err(ApiError::Forbidden("admin only"))
        }
    }

    /// 403 `person_required` (message `what`) for a runner's token while a person's session
    /// can exist, and for every tool call ([`needs_person`]). Without sign-in a token used
    /// directly is the account's only credential and passes.
    pub fn require_person(&self, what: &'static str) -> Result<(), ApiError> {
        if needs_person(self.runner.is_some(), self.sessions_possible, self.via_mcp) {
            Err(ApiError::PersonRequired(what))
        } else {
            Ok(())
        }
    }

    /// [`Caller::require_person`], except that a runner's token may act on its own runner.
    /// Decided from the token alone, before any lookup: a refusal says nothing about `uid`.
    pub fn require_person_or_runner(&self, uid: Uuid, what: &'static str) -> Result<(), ApiError> {
        if self.runner_uid() == Some(uid) {
            Ok(())
        } else {
            self.require_person(what)
        }
    }

    pub fn runner_uid(&self) -> Option<Uuid> {
        self.runner.as_ref().map(|r| r.uid)
    }
}

impl From<Principal> for Caller {
    fn from(p: Principal) -> Caller {
        Caller {
            account: p.account,
            runner: Some(p.runner),
            token_prefix: Some(p.token_prefix),
            request_id: p.request_id,
            via_mcp: false,
            sessions_possible: false,
        }
    }
}

fn changes_state(m: &Method) -> bool {
    !matches!(*m, Method::GET | Method::HEAD | Method::OPTIONS)
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        // Sessions exist only when sign-in is configured (`SignIn` on the router).
        let signin = parts.extensions.get::<Arc<SignIn>>().cloned();
        if parts.headers.contains_key(AUTHORIZATION) {
            let via_mcp = parts.extensions.get::<Resolved>().is_some();
            let sessions_possible = signin.is_some();
            return Principal::from_request_parts(parts, st)
                .await
                .map(|p| Caller {
                    via_mcp,
                    sessions_possible,
                    ..Caller::from(p)
                });
        }
        let Some(si) = signin else {
            return Err(ApiError::Unauthorized);
        };
        let Some(secret) = si.cookies.get(&parts.headers, SESSION) else {
            return Err(ApiError::Unauthorized);
        };
        if changes_state(&parts.method) {
            let presented = parts
                .headers
                .get(session::CSRF_HEADER)
                .and_then(|v| v.to_str().ok());
            if !session::same_origin(&parts.headers, &si.public.origin)
                || !session::csrf_ok(&secret, presented)
            {
                return Err(ApiError::Forbidden("csrf check failed"));
            }
        }
        let live = session::resolve(&st.db, &secret, si.session_idle)
            .await
            .map_err(|e| ApiError::from_db(&st.db, e))?
            .ok_or(ApiError::Unauthorized)?;
        if live.suspended {
            if let Some(until) = live.account.suspended_until {
                return Err(ApiError::Suspended(until));
            }
        }
        Ok(Caller {
            account: live.account,
            runner: None,
            token_prefix: None,
            request_id: request_id(parts),
            via_mcp: false,
            sessions_possible: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::needs_person;

    #[test]
    fn a_route_kept_for_a_person_refuses_a_token_when_sessions_exist_and_on_every_tool_call() {
        // (token, sessions possible, through MCP)
        assert!(needs_person(true, true, false));
        assert!(needs_person(true, true, true));
        // A tool call is never a person, even on a router that carries no sign-in.
        assert!(needs_person(true, false, true));
        // Without sign-in a token used directly is the account's only credential.
        assert!(!needs_person(true, false, false));
        // A session is a person.
        assert!(!needs_person(false, true, false));
    }
}
