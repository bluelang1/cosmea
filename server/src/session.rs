//! Browser sessions (stage M1c part 2): a random 256-bit id in a cookie, only its SHA-256 in
//! the `sessions` table, an idle and an absolute end measured by the database clock.
//!
//! - Cookies: `HttpOnly`, `SameSite=Lax`, `Path=/`; with an https `public_url` also `Secure`
//!   and the `__Host-` name prefix (no `Domain`, so no subdomain can set or read them).
//! - CSRF: a state-changing request authenticated by the session cookie must carry the
//!   session's CSRF token (`X-CSRF-Token` header or a `csrf` form field) **and** pass the
//!   origin check ([`same_origin`]). The token is SHA-256 of a fixed label and the session id,
//!   so it is bound to the session and cannot be computed without the HttpOnly cookie.
//!   Requests with `Authorization: Bearer` are not cookie-authenticated and are unaffected.
//! - A session's account must not be revoked (revocation also deletes its sessions);
//!   suspended accounts keep their session but the API refuses them as it refuses tokens.

use std::time::Duration;

use axum::http::header::{COOKIE, ORIGIN, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};

use crate::accounts::{account_cols, account_from, Account};
use crate::clock::Ctx;
use crate::db::Db;
use crate::token::{base32_text, ct_eq, random_text};

/// Random bytes in a session id, sign-in `state`, sign-up cookie and nonce.
pub const SECRET_BYTES: usize = 32;
/// Their base32 length.
pub const SECRET_LEN: usize = (SECRET_BYTES * 8).div_ceil(5);
/// `last_seen_at` is written at most this often per session.
pub const TOUCH_EVERY_SECS: i64 = 60;
/// Header carrying the CSRF token on API calls.
pub const CSRF_HEADER: &str = "x-csrf-token";
/// Longest user agent summary kept.
pub const UA_MAX: usize = 120;

pub const SESSION: &str = "session";
pub const LOGIN: &str = "login";
pub const SIGNUP: &str = "signup";

/// A fresh secret (session id, state, nonce, PKCE verifier).
pub fn new_secret() -> Result<String, String> {
    random_text(SECRET_BYTES)
}

/// Whether a cookie or parameter value looks like one of our secrets (checked before any
/// database lookup).
pub fn well_formed(v: &str) -> bool {
    v.len() == SECRET_LEN
        && v.bytes()
            .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(&c))
}

pub fn hash(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// Cookie names and flags for one server.
#[derive(Debug, Clone, Copy)]
pub struct Cookies {
    pub secure: bool,
}

impl Cookies {
    /// `__Host-cosmea_<base>` over https, `cosmea_<base>` on a plain-http loopback server.
    pub fn name(&self, base: &str) -> String {
        if self.secure {
            format!("__Host-cosmea_{base}")
        } else {
            format!("cosmea_{base}")
        }
    }

    pub fn set(&self, base: &str, value: &str, max_age: Duration) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}={value}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{secure}",
            self.name(base),
            max_age.as_secs()
        ))
        .expect("cookie text is ASCII")
    }

    pub fn clear(&self, base: &str) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{secure}",
            self.name(base)
        ))
        .expect("cookie text is ASCII")
    }

    /// The value of cookie `base`, when present and well formed.
    pub fn get(&self, headers: &HeaderMap, base: &str) -> Option<String> {
        let name = self.name(base);
        headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| well_formed(v))
    }
}

/// The CSRF token of a session (or of a pending sign-up): SHA-256 of a label and the secret.
pub fn csrf_for(secret: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"cosmea-csrf\0");
    h.update(secret.as_bytes());
    base32_text(&h.finalize())
}

pub fn csrf_ok(secret: &str, presented: Option<&str>) -> bool {
    presented.is_some_and(|p| ct_eq(csrf_for(secret).as_bytes(), p.trim().as_bytes()))
}

/// The browser says the request comes from this server's own pages: `Origin` (when sent)
/// equals the public origin, and `Sec-Fetch-Site` (when sent) is `same-origin`. `Origin: null`
/// passes only with `Sec-Fetch-Site: same-origin`. A request with neither header is refused
/// (every current browser sends `Origin` on a POST).
pub fn same_origin(headers: &HeaderMap, origin: &str) -> bool {
    let site = headers.get("sec-fetch-site").map(|v| v.as_bytes());
    if site.is_some_and(|s| s != b"same-origin") {
        return false;
    }
    match headers.get(ORIGIN).map(|o| o.as_bytes()) {
        // Browsers send `Origin: null` for some same-origin form posts (privacy settings, a
        // no-referrer policy); only fetch metadata can vouch for those.
        Some(b"null") => site == Some(b"same-origin".as_slice()),
        Some(o) => o == origin.as_bytes(),
        None => site.is_some(),
    }
}

/// `return_to` reduced to a path on this server: it must start with one `/` followed by
/// something other than `/` or `\` and hold only printable ASCII without `\`; anything else
/// (absolute URLs, `//host`, `/\host`, control characters) becomes `/`.
pub fn safe_return_to(raw: Option<&str>) -> String {
    let Some(r) = raw else { return "/".into() };
    let ok = r.len() <= 512
        && r.starts_with('/')
        && !r.starts_with("//")
        && r.bytes().all(|b| (0x21..0x7f).contains(&b) && b != b'\\');
    if ok {
        r.to_string()
    } else {
        "/".into()
    }
}

/// A short, printable summary of the browser's User-Agent (for the session list later).
pub fn ua_summary(headers: &HeaderMap) -> String {
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(UA_MAX)
        .collect()
}

/// A new session for `account`; returns its id (the cookie value).
pub async fn create(
    db: &Db,
    c: &mut PgConnection,
    ctx: &Ctx,
    account: &Account,
    absolute: Duration,
    user_agent: &str,
) -> Result<String, crate::accounts::Error> {
    let id = new_secret().map_err(crate::accounts::Error::Internal)?;
    sqlx::query(&db.s(
        "INSERT INTO @@.sessions (id_hash, account_uid, created_at, last_seen_at, expires_at, user_agent)
         VALUES ($1, $2, $3, $3, $3 + make_interval(secs => $4), $5)",
    ))
    .bind(&hash(&id)[..])
    .bind(account.uid)
    .bind(ctx.now)
    .bind(absolute.as_secs_f64())
    .bind(user_agent)
    .execute(&mut *c)
    .await?;
    Ok(id)
}

/// Remove expired sessions, sign-ins and sign-ups (as of `now`); returns how many of each.
pub async fn cleanup(
    db: &Db,
    c: &mut PgConnection,
    now: DateTime<Utc>,
    idle: Duration,
) -> Result<(u64, u64, u64), sqlx::Error> {
    let s = sqlx::query(&db.s(
        "DELETE FROM @@.sessions WHERE expires_at <= $1 OR last_seen_at <= $1 - make_interval(secs => $2)",
    ))
    .bind(now)
    .bind(idle.as_secs_f64())
    .execute(&mut *c)
    .await?
    .rows_affected();
    let l = sqlx::query(&db.s("DELETE FROM @@.pending_logins WHERE expires_at <= $1"))
        .bind(now)
        .execute(&mut *c)
        .await?
        .rows_affected();
    let u = sqlx::query(&db.s("DELETE FROM @@.pending_signups WHERE expires_at <= $1"))
        .bind(now)
        .execute(&mut *c)
        .await?
        .rows_affected();
    Ok((s, l, u))
}

/// A live session: its account and whether that account is suspended now.
#[derive(Debug, Clone)]
pub struct Live {
    pub account: Account,
    pub suspended: bool,
}

/// The live session with id `secret` (not expired, not idle too long, account not revoked),
/// by the database clock. `last_seen_at` is refreshed at most once a minute.
pub async fn resolve(db: &Db, secret: &str, idle: Duration) -> Result<Option<Live>, sqlx::Error> {
    if !well_formed(secret) {
        return Ok(None);
    }
    let row = sqlx::query(&db.s(&format!(
        "WITH n AS (SELECT clock_timestamp() AS now)
         SELECT (s.last_seen_at <= n.now - make_interval(secs => $3)) AS stale,
                (a.suspended_until IS NOT NULL AND a.suspended_until > n.now) AS suspended,
                {}
         FROM n, @@.sessions s JOIN @@.accounts a ON a.uid = s.account_uid
         WHERE s.id_hash = $1
           AND s.expires_at > n.now
           AND s.last_seen_at > n.now - make_interval(secs => $2)
           AND a.revoked_at IS NULL",
        account_cols("a")
    )))
    .bind(&hash(secret)[..])
    .bind(idle.as_secs_f64())
    .bind(TOUCH_EVERY_SECS as f64)
    .fetch_optional(&db.pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let stale: bool = row.try_get("stale")?;
    let live = Live {
        account: account_from(&row)?,
        suspended: row.try_get("suspended")?,
    };
    if stale {
        let r = sqlx::query(&db.s(
            "UPDATE @@.sessions SET last_seen_at = clock_timestamp()
             WHERE id_hash = $1 AND last_seen_at <= clock_timestamp() - make_interval(secs => $2)",
        ))
        .bind(&hash(secret)[..])
        .bind(TOUCH_EVERY_SECS as f64)
        .execute(&db.pool)
        .await;
        if let Err(e) = r {
            tracing::warn!(error = %db.err(e), "cannot record session use");
        }
    }
    Ok(Some(live))
}

/// End a session (sign-out). Returns whether one was deleted.
pub async fn delete(db: &Db, secret: &str) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query(&db.s("DELETE FROM @@.sessions WHERE id_hash = $1"))
            .bind(&hash(secret)[..])
            .execute(&db.pool)
            .await?
            .rows_affected()
            == 1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn https_cookies_are_host_prefixed_secure_httponly_and_lax() {
        let c = Cookies { secure: true };
        let v = c.set(SESSION, "abc", Duration::from_secs(60));
        let v = v.to_str().unwrap();
        assert!(
            v.starts_with("__Host-cosmea_session=abc; Path=/; Max-Age=60"),
            "{v}"
        );
        for flag in ["HttpOnly", "SameSite=Lax", "Secure"] {
            assert!(v.contains(flag), "{v}");
        }
        assert!(!v.contains("Domain"), "{v}");
        let plain = Cookies { secure: false }.set(SESSION, "abc", Duration::from_secs(60));
        let plain = plain.to_str().unwrap();
        assert!(plain.starts_with("cosmea_session=abc;"), "{plain}");
        assert!(
            !plain.contains("Secure") && plain.contains("HttpOnly"),
            "{plain}"
        );
        assert!(c.clear(SESSION).to_str().unwrap().contains("Max-Age=0"));
    }

    #[test]
    fn cookies_are_read_by_exact_name_and_must_be_well_formed() {
        let c = Cookies { secure: true };
        let good = new_secret().unwrap();
        let h = headers(&[(
            "cookie",
            &format!("x=1; cosmea_session=nope; __Host-cosmea_session={good}"),
        )]);
        assert_eq!(c.get(&h, SESSION).as_deref(), Some(good.as_str()));
        let h = headers(&[("cookie", "__Host-cosmea_session=short")]);
        assert_eq!(c.get(&h, SESSION), None);
        let plain = Cookies { secure: false };
        let h = headers(&[("cookie", &format!("cosmea_session={good}"))]);
        assert_eq!(plain.get(&h, SESSION).as_deref(), Some(good.as_str()));
    }

    #[test]
    fn return_to_is_a_path_on_this_server_or_slash() {
        for (raw, want) in [
            (Some("/v1/me"), "/v1/me"),
            (Some("/a?b=c"), "/a?b=c"),
            (None, "/"),
            (Some("//evil.example"), "/"),
            (Some("https://evil.example"), "/"),
            (Some("/\\evil.example"), "/"),
            (Some("/ok\\evil"), "/"),
            (Some("evil.example"), "/"),
            (Some("/a b"), "/"),
            (Some("/a\nb"), "/"),
            (Some(""), "/"),
        ] {
            assert_eq!(safe_return_to(raw), want, "{raw:?}");
        }
        assert_eq!(safe_return_to(Some(&format!("/{}", "a".repeat(600)))), "/");
    }

    #[test]
    fn the_origin_check_needs_this_origin_or_same_origin_fetch_metadata() {
        let o = "https://board.example.com";
        assert!(same_origin(&headers(&[("origin", o)]), o));
        assert!(same_origin(
            &headers(&[("origin", o), ("sec-fetch-site", "same-origin")]),
            o
        ));
        assert!(same_origin(
            &headers(&[("sec-fetch-site", "same-origin")]),
            o
        ));
        assert!(!same_origin(
            &headers(&[("origin", "https://evil.example")]),
            o
        ));
        assert!(!same_origin(
            &headers(&[("origin", o), ("sec-fetch-site", "cross-site")]),
            o
        ));
        assert!(!same_origin(
            &headers(&[("sec-fetch-site", "same-site")]),
            o
        ));
        assert!(!same_origin(&headers(&[("origin", "null")]), o));
        // What a browser sends for a same-origin form under some referrer policies.
        assert!(same_origin(
            &headers(&[("origin", "null"), ("sec-fetch-site", "same-origin")]),
            o
        ));
        assert!(!same_origin(
            &headers(&[("origin", "null"), ("sec-fetch-site", "cross-site")]),
            o
        ));
        assert!(!same_origin(&headers(&[]), o));
    }

    #[test]
    fn csrf_tokens_belong_to_their_secret() {
        let a = new_secret().unwrap();
        let b = new_secret().unwrap();
        assert!(csrf_ok(&a, Some(&csrf_for(&a))));
        assert!(!csrf_ok(&a, Some(&csrf_for(&b))));
        assert!(!csrf_ok(&a, None));
        assert!(!csrf_ok(&a, Some("")));
        assert_ne!(csrf_for(&a), a);
    }

    #[test]
    fn user_agents_are_summarised() {
        let h = headers(&[("user-agent", &"Mozilla/5.0 x".repeat(20))]);
        assert_eq!(ua_summary(&h).len(), UA_MAX);
        assert_eq!(ua_summary(&headers(&[])), "");
    }
}
