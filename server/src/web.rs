//! Browser sign-in (stage M1c part 2): `/auth/*` and the sign-in page at `/`. Pages use the
//! layout in [`crate::ui`] (everything escaped, a strict Content-Security-Policy with no script
//! at all, `nosniff`, `Referrer-Policy: same-origin`, `no-store`, `frame-ancestors 'none'`);
//! their text lives in [`crate::strings`]. The account pages are in [`crate::pages`], device
//! login in [`crate::device`] (stage M1c part 3).
//!
//! Flow: `/auth/{provider}/start` stores a pending login (hash of `state`, PKCE verifier,
//! nonce for OpenID Connect, a same-origin `return_to`) for 10 minutes, puts `state` in a
//! short-lived cookie and sends the browser to the provider. `/auth/{provider}/callback`
//! requires the cookie and the query's `state` to be equal (constant time), deletes the
//! pending login (single use: deleted before anything else happens), exchanges the code with
//! the verifier and then, in one transaction, applies the membership rule and the account
//! linking rules (notes-m1c.md, part 2). A new person picks a nickname at `/auth/signup`.
//!
//! All of it is rate limited per client address ([`crate::ratelimit`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::DateTime;
use ipnet::IpNet;
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};

use crate::accounts::{self, Account, Actor};
use crate::api::account_json;
use crate::clock::Ctx;
use crate::config::{Config, PublicUrl, Trust};
use crate::http::AppState;
use crate::membership::{admits, Rule};
use crate::outbound::Http;
use crate::providers::{self, Failure, Identity, Provider};
use crate::ratelimit::{client_ip, Limiter, PeerAddr};
use crate::session::{self, Cookies, LOGIN, SESSION, SIGNUP};
use crate::strings::*;
pub use crate::ui::{esc, message, page, redirect, secure_headers, with_cookies, CSP};

/// A started sign-in may be finished within this.
pub const LOGIN_TTL: Duration = Duration::from_secs(600);
/// A verified identity may pick its nickname within this.
pub const SIGNUP_TTL: Duration = Duration::from_secs(900);

/// Everything sign-in needs, shared by its routes (an `Extension` on the router).
pub struct SignIn {
    pub public: PublicUrl,
    pub cookies: Cookies,
    pub providers: Vec<Provider>,
    pub http: Http,
    pub membership: Rule,
    pub session_idle: Duration,
    pub session_absolute: Duration,
    pub limiter: Limiter,
    pub trusted_proxies: Vec<IpNet>,
    /// Most live pending logins (all clients); `/start` answers 503 above it.
    pub max_pending_logins: u32,
    /// Device login polling (`/auth/device/token`), per client address.
    pub poll_limiter: Limiter,
    /// Pages for signed-in browsers, per session (SHA-256 of its id).
    pub session_limiter: Limiter<[u8; 32]>,
    /// Most device logins waiting from one requester address.
    pub max_device_requests_per_address: u32,
    /// Most device logins waiting at once (all clients); `/auth/device/code` answers 503 above.
    pub max_device_requests: u32,
    /// When expired rows were last removed by this process (at most once a minute).
    last_cleanup: std::sync::Mutex<Option<Instant>>,
}

/// Expired sign-in rows are removed at most this often per process.
pub const CLEANUP_EVERY: Duration = Duration::from_secs(60);

impl SignIn {
    /// None when no `public_url` is set (then no sign-in and no browser sessions).
    pub fn from_config(cfg: &Config) -> Result<Option<Arc<SignIn>>, String> {
        let Some(public) = cfg.public_url.clone() else {
            return Ok(None);
        };
        // Once, before any ID token is checked: a clash surfaces here, at start-up.
        if !crate::jwt_ring::install() {
            return Err(
                "cannot set up ID token checks: another JWT crypto provider is installed".into(),
            );
        }
        Ok(Some(Arc::new(SignIn {
            cookies: Cookies {
                secure: public.https,
            },
            public,
            providers: providers::from_config(cfg),
            http: Http::new()?,
            membership: cfg.membership.clone(),
            session_idle: cfg.session_idle,
            session_absolute: cfg.session_absolute,
            limiter: Limiter::new(cfg.auth_rate_per_minute),
            trusted_proxies: cfg.trusted_proxies.clone(),
            max_pending_logins: cfg.max_pending_logins,
            poll_limiter: Limiter::new(crate::device::POLL_RATE_PER_MINUTE),
            session_limiter: Limiter::keyed(cfg.session_rate_per_minute),
            max_device_requests_per_address: cfg.max_device_requests_per_address,
            max_device_requests: cfg.max_device_requests,
            last_cleanup: std::sync::Mutex::new(None),
        })))
    }

    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id() == id)
    }

    /// Remove expired sessions, sign-ins and sign-ups on `c`, unless this process did so less
    /// than [`CLEANUP_EVERY`] ago (so busy sign-in traffic does not scan the tables each time).
    pub async fn maybe_cleanup(
        &self,
        db: &crate::db::Db,
        c: &mut sqlx::PgConnection,
        ctx: &Ctx,
    ) -> Result<(), sqlx::Error> {
        {
            let mut last = self.last_cleanup.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < CLEANUP_EVERY) {
                return Ok(());
            }
            *last = Some(Instant::now());
        }
        session::cleanup(db, c, ctx.now, self.session_idle).await?;
        crate::device::cleanup(db, c, ctx.now).await?;
        Ok(())
    }

    pub fn redirect_uri(&self, id: &str) -> String {
        self.public.join(&format!("/auth/{id}/callback"))
    }
}

/// The sign-in and page routes; `st` is for the rate limit's session lookup.
pub fn routes(st: AppState) -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .route("/auth/providers", get(list_providers))
        .route("/auth/session", get(session_info))
        .route("/auth/{provider}/start", get(start))
        .route("/auth/{provider}/callback", get(callback))
        .route("/auth/signup", get(signup_form).post(signup_submit))
        .route("/auth/logout", post(logout))
        .merge(crate::pages::routes())
        .merge(crate::device::page_routes())
        .route_layer(axum::middleware::from_fn_with_state(st, rate_limit))
        // JSON endpoints for the CLI, with their own limits (see `device`).
        .merge(crate::device::api_routes())
        // The stylesheet is not rate limited (every page loads it; it is cached).
        .route(crate::ui::css_path(), get(crate::ui::css))
}

/// The address a request is counted under (`trusted_proxies` decide about `X-Forwarded-For`).
pub fn client_key(
    si: &SignIn,
    req_peer: Option<&PeerAddr>,
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    client_ip(req_peer.map(|p| p.0.ip()), headers, &si.trusted_proxies)
}

/// Requests from a browser with a valid session are counted per session
/// (`session_rate_per_minute`), so people behind one address (an office, a VPN) do not share
/// a bucket; everything else (signed out, sign-in itself, a stale or forged cookie) per client
/// address (`auth_rate_per_minute`).
async fn rate_limit(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    req: Request,
    next: Next,
) -> Response {
    let session = match si.cookies.get(req.headers(), SESSION) {
        Some(secret) => match session::resolve(&st.db, &secret, si.session_idle).await {
            Ok(Some(_)) => Some(session::hash(&secret)),
            _ => None,
        },
        None => None,
    };
    let taken = match session {
        Some(h) => si.session_limiter.take_key(h),
        None => si.limiter.take(client_key(
            &si,
            req.extensions().get::<PeerAddr>(),
            req.headers(),
        )),
    };
    match taken {
        Ok(()) => next.run(req).await,
        Err(wait) => {
            let mut r = message(StatusCode::TOO_MANY_REQUESTS, T_SLOW_DOWN, MSG_SLOW_DOWN);
            r.headers_mut().insert(RETRY_AFTER, HeaderValue::from(wait));
            r
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────

pub(crate) fn query_map(q: Option<String>) -> HashMap<String, String> {
    url::form_urlencoded::parse(q.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

pub(crate) fn form_map(body: &Bytes) -> HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

pub(crate) fn unavailable(st: &AppState, e: sqlx::Error) -> Response {
    tracing::warn!(error = %st.db.err(e), "sign-in: database error");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        T_UNAVAILABLE,
        MSG_UNAVAILABLE,
    )
}

pub(crate) fn accounts_error(st: &AppState, e: accounts::Error) -> Response {
    match e {
        accounts::Error::Db(e) => unavailable(st, e),
        accounts::Error::Invalid(m) => message(StatusCode::BAD_REQUEST, T_NOT_ACCEPTED, &m),
        accounts::Error::Conflict(m) => message(StatusCode::CONFLICT, T_NOT_POSSIBLE, &m),
        accounts::Error::NotFound(w) => message(
            StatusCode::NOT_FOUND,
            T_NOT_FOUND,
            &format!("{w} not found"),
        ),
        accounts::Error::Forbidden(w) => message(StatusCode::FORBIDDEN, T_NOT_ALLOWED, w),
        accounts::Error::Internal(m) => {
            tracing::error!(error = %m, "internal error");
            message(StatusCode::INTERNAL_SERVER_ERROR, T_ERROR, MSG_INTERNAL)
        }
    }
}

pub(crate) async fn begin(
    st: &AppState,
    rid: &str,
) -> Result<(Transaction<'static, Postgres>, Ctx), sqlx::Error> {
    let mut tx = st.db.pool.begin().await?;
    let ctx = Ctx::read(&mut tx, rid.to_string()).await?;
    Ok((tx, ctx))
}

/// The signed-in browser's live session (`None`: not signed in).
pub(crate) async fn current(
    st: &AppState,
    si: &SignIn,
    headers: &HeaderMap,
) -> Result<Option<(String, session::Live)>, sqlx::Error> {
    let Some(secret) = si.cookies.get(headers, SESSION) else {
        return Ok(None);
    };
    Ok(session::resolve(&st.db, &secret, si.session_idle)
        .await?
        .map(|l| (secret, l)))
}

// ── Pages and small endpoints ────────────────────────────────────────

/// Signed out: the sign-in page (provider links carry a same-origin `return_to`). Signed in:
/// to `return_to` when one is given, else to `/account`.
async fn home(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let q = query_map(q);
    let return_to = session::safe_return_to(q.get("return_to").map(String::as_str));
    let cur = match current(&st, &si, &headers).await {
        Ok(c) => c,
        Err(e) => return unavailable(&st, e),
    };
    if cur.is_some() {
        let to = if return_to == "/" {
            "/account"
        } else {
            return_to.as_str()
        };
        return redirect(to, vec![]);
    }
    let suffix = if return_to == "/" {
        String::new()
    } else {
        format!("?return_to={}", crate::ui::url_encode(&return_to))
    };
    let mut body = format!("<p>{}</p>\n<ul class=\"providers\">\n", esc(HOME_INTRO));
    for p in &si.providers {
        body.push_str(&format!(
            "<li><a href=\"/auth/{}/start{}\">{}</a></li>\n",
            esc(&crate::ui::url_encode(p.id())),
            esc(&suffix),
            esc(&sign_in_with(p.display_name()))
        ));
    }
    if si.providers.is_empty() {
        body.push_str(&format!("<li>{}</li>\n", esc(HOME_NO_PROVIDER)));
    }
    body.push_str("</ul>");
    page(StatusCode::OK, T_SIGN_IN, &body)
}

async fn list_providers(Extension(si): Extension<Arc<SignIn>>) -> Json<Value> {
    let list: Vec<Value> = si
        .providers
        .iter()
        .map(|p| {
            json!({
                "id": p.id(),
                "displayName": p.display_name(),
                "start": format!("/auth/{}/start", p.id()),
            })
        })
        .collect();
    Json(json!({ "providers": list }))
}

/// Whether this browser is signed in, as JSON, with the CSRF token for API calls.
async fn session_info(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
) -> Response {
    let body = match current(&st, &si, &headers).await {
        Ok(Some((secret, live))) => json!({
            "signedIn": true,
            "account": account_json(&live.account, true),
            "suspended": live.suspended,
            "csrfToken": session::csrf_for(&secret),
        }),
        Ok(None) => json!({ "signedIn": false }),
        Err(e) => {
            tracing::warn!(error = %st.db.err(e), "sign-in: database error");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "database unavailable" })),
            )
                .into_response();
        }
    };
    let mut r = Json(body).into_response();
    secure_headers(r.headers_mut());
    r
}

// ── Start and callback ───────────────────────────────────────────────

async fn start(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(p) = si.provider(&id) else {
        return message(StatusCode::NOT_FOUND, T_NOT_FOUND, MSG_NO_PROVIDER);
    };
    let q = query_map(q);
    let return_to = session::safe_return_to(q.get("return_to").map(String::as_str));
    let secrets = (|| -> Result<_, String> {
        Ok((
            session::new_secret()?,
            session::new_secret()?,
            session::new_secret()?,
        ))
    })();
    let Ok((state, verifier, nonce)) = secrets else {
        tracing::error!("sign-in: the random source failed");
        return message(StatusCode::INTERNAL_SERVER_ERROR, T_ERROR, MSG_UPSTREAM);
    };
    let nonce = p.is_oidc().then_some(nonce);
    let url = match p
        .authorize_url(
            &si.http,
            &si.redirect_uri(p.id()),
            &state,
            &verifier,
            nonce.as_deref(),
        )
        .await
    {
        Ok(u) => u,
        Err(f) => {
            log_failure(p.id(), &f);
            return message(StatusCode::BAD_GATEWAY, T_SIGN_IN_FAILED, MSG_UPSTREAM);
        }
    };
    let rid = request_id_of(&headers);
    let stored = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        si.maybe_cleanup(&st.db, &mut tx, &ctx).await?;
        // A global cap on sign-ins in progress, so a flood of /start cannot fill the table.
        let live: i64 = sqlx::query_scalar(
            &st.db
                .s("SELECT count(*) FROM @@.pending_logins WHERE expires_at > $1"),
        )
        .bind(ctx.now)
        .fetch_one(&mut *tx)
        .await?;
        if live >= i64::from(si.max_pending_logins) {
            return Ok(false);
        }
        sqlx::query(&st.db.s(
            "INSERT INTO @@.pending_logins (state_hash, provider, pkce_verifier, nonce, return_to, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6 + make_interval(secs => $7))",
        ))
        .bind(&session::hash(&state)[..])
        .bind(p.id())
        .bind(&verifier)
        .bind(&nonce)
        .bind(&return_to)
        .bind(ctx.now)
        .bind(LOGIN_TTL.as_secs_f64())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(true)
    };
    match stored.await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                max = si.max_pending_logins,
                "sign-in: too many sign-ins in progress"
            );
            return message(StatusCode::SERVICE_UNAVAILABLE, T_BUSY, MSG_BUSY);
        }
        Err(e) => return unavailable(&st, e),
    }
    redirect(url.as_str(), vec![si.cookies.set(LOGIN, &state, LOGIN_TTL)])
}

pub(crate) fn request_id_of(headers: &HeaderMap) -> String {
    headers
        .get(crate::http::REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string()
}

fn log_failure(provider: &str, f: &Failure) {
    match f {
        Failure::Upstream(m) => {
            tracing::warn!(provider, reason = %m, "sign-in: provider call failed")
        }
        Failure::Rejected(m) | Failure::Unverified(m) => {
            tracing::info!(provider, reason = %m, "sign-in: provider answer refused")
        }
    }
}

struct Pending {
    verifier: String,
    nonce: Option<String>,
    return_to: String,
}

/// What the callback ends in.
enum Outcome {
    SignedIn { session: String },
    Signup { secret: String },
    Refused(StatusCode, &'static str),
}

async fn callback(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let clear_login = si.cookies.clear(LOGIN);
    let Some(p) = si.provider(&id) else {
        return message(StatusCode::NOT_FOUND, T_NOT_FOUND, MSG_NO_PROVIDER);
    };
    let q = query_map(q);
    let refused = |status, msg| {
        with_cookies(
            message(status, T_SIGN_IN_FAILED, msg),
            vec![si.cookies.clear(LOGIN)],
        )
    };
    let (Some(state), Some(cookie)) = (q.get("state"), si.cookies.get(&headers, LOGIN)) else {
        return refused(StatusCode::BAD_REQUEST, MSG_STATE);
    };
    if !crate::token::ct_eq(state.as_bytes(), cookie.as_bytes()) {
        return refused(StatusCode::BAD_REQUEST, MSG_STATE);
    }
    let rid = request_id_of(&headers);
    let started = Instant::now();
    // Single use: the pending login is deleted (and committed) before anything else.
    let taken = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        let row = sqlx::query(&st.db.s(
            "DELETE FROM @@.pending_logins WHERE state_hash = $1 AND provider = $2
             RETURNING pkce_verifier, nonce, return_to, (expires_at > $3) AS live",
        ))
        .bind(&session::hash(&cookie)[..])
        .bind(p.id())
        .bind(ctx.now)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let pending = match row {
            Some(r) if r.try_get::<bool, _>("live")? => Some(Pending {
                verifier: r.try_get("pkce_verifier")?,
                nonce: r.try_get("nonce")?,
                return_to: r.try_get("return_to")?,
            }),
            _ => None,
        };
        Ok::<_, sqlx::Error>((pending, ctx.now))
    };
    let (pending, now) = match taken.await {
        Ok(t) => t,
        Err(e) => return with_cookies(unavailable(&st, e), vec![clear_login]),
    };
    let Some(pending) = pending else {
        return refused(StatusCode::BAD_REQUEST, MSG_STATE);
    };
    if let Some(err) = q.get("error") {
        let code: String = err
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        tracing::info!(provider = p.id(), error = %code, "sign-in: the provider returned an error");
        return refused(StatusCode::BAD_REQUEST, MSG_PROVIDER_CANCELLED);
    }
    // RFC 9207: when the provider names itself, it must be the expected issuer.
    if let (Provider::Oidc(o), Some(iss)) = (p, q.get("iss")) {
        if *iss != o.cfg.issuer {
            tracing::info!(provider = p.id(), "sign-in: callback from another issuer");
            return refused(StatusCode::BAD_REQUEST, MSG_REJECTED);
        }
    }
    let Some(code) = q.get("code").filter(|c| !c.is_empty() && c.len() <= 2048) else {
        return refused(StatusCode::BAD_REQUEST, MSG_STATE);
    };
    let now = now + chrono::Duration::from_std(started.elapsed()).unwrap_or_default();
    let ident = match p
        .identify(
            &si.http,
            code,
            &si.redirect_uri(p.id()),
            &pending.verifier,
            pending.nonce.as_deref(),
            now,
        )
        .await
    {
        Ok(i) => i,
        Err(f) => {
            log_failure(p.id(), &f);
            let (status, msg) = match f {
                Failure::Upstream(_) => (StatusCode::BAD_GATEWAY, MSG_UPSTREAM),
                Failure::Rejected(_) => (StatusCode::FORBIDDEN, MSG_REJECTED),
                Failure::Unverified(_) => (StatusCode::FORBIDDEN, MSG_UNVERIFIED),
            };
            return refused(status, msg);
        }
    };
    let ua = session::ua_summary(&headers);
    let outcome = finish(&st, &si, &rid, &ident, p.trust(), &pending.return_to, &ua).await;
    if matches!(outcome, Ok(Outcome::SignedIn { .. })) {
        end_previous_session(&st, &si, &headers).await;
    }
    match outcome {
        Ok(Outcome::SignedIn { session }) => redirect(
            &pending.return_to,
            vec![
                clear_login,
                si.cookies.set(SESSION, &session, si.session_absolute),
            ],
        ),
        Ok(Outcome::Signup { secret }) => redirect(
            "/auth/signup",
            vec![clear_login, si.cookies.set(SIGNUP, &secret, SIGNUP_TTL)],
        ),
        Ok(Outcome::Refused(status, msg)) => refused(status, msg),
        Err(e) => with_cookies(accounts_error(&st, e), vec![clear_login]),
    }
}

/// A browser that signs in again gets a new session id; the one it had (if any) ends now
/// instead of idling out. A failure only leaves that row to expire.
async fn end_previous_session(st: &AppState, si: &SignIn, headers: &HeaderMap) {
    if let Some(old) = si.cookies.get(headers, SESSION) {
        if let Err(e) = session::delete(&st.db, &old).await {
            tracing::warn!(error = %st.db.err(e), "cannot end the previous session");
        }
    }
}

/// The domains of `emails`, for refusal audit rows (never whole addresses).
fn domains(emails: &[String]) -> Vec<String> {
    emails
        .iter()
        .filter_map(|e| e.rsplit_once('@').map(|(_, d)| d.to_string()))
        .collect()
}

async fn refuse(
    st: &AppState,
    tx: &mut Transaction<'static, Postgres>,
    ctx: &Ctx,
    target: String,
    detail: Value,
) -> accounts::Result<()> {
    accounts::audit(
        &st.db,
        tx,
        ctx,
        Actor::default(),
        "signin.refuse",
        &target,
        detail,
    )
    .await
}

/// After the provider vouched for `ident`: membership, account lookup and linking, session or
/// pending sign-up, all in one transaction (refusals commit their audit row).
///
/// `trust` (the provider's `trust_email_for`) applies only to `ident.primary`: automatic
/// linking of a `local-cli` account and promotion through `admin_emails` need both.
#[allow(clippy::too_many_arguments)]
async fn finish(
    st: &AppState,
    si: &SignIn,
    rid: &str,
    ident: &Identity,
    trust: Trust,
    return_to: &str,
    ua: &str,
) -> accounts::Result<Outcome> {
    let db = &st.db;
    let (mut tx, ctx) = begin(st, rid).await?;
    let provider = ident.provider.as_str();
    // The provider's primary address when admitted, else the first admitted verified one.
    let Some(email) = ident
        .emails
        .iter()
        .find(|e| admits(e, &si.membership))
        .cloned()
    else {
        let detail = json!({ "provider": provider, "reason": "not admitted", "domains": domains(&ident.emails) });
        let target = format!("provider:{provider}");
        return refused_with(
            st,
            tx,
            &ctx,
            target,
            detail,
            StatusCode::FORBIDDEN,
            MSG_NOT_ADMITTED,
        )
        .await;
    };
    let trusted = |e: &str| ident.primary.as_deref() == Some(e);
    let account = match accounts::lock_by_subject(db, &mut tx, provider, &ident.subject).await? {
        // Same provider id and subject, but vouched for by another provider instance: not
        // this person's account.
        Some((a, issuer)) if issuer.as_deref() != Some(ident.issuer.as_str()) => {
            let detail = json!({ "provider": provider, "reason": "issuer changed" });
            let target = format!("account:{}", a.uid);
            return refused_with(
                st,
                tx,
                &ctx,
                target,
                detail,
                StatusCode::CONFLICT,
                MSG_ISSUER,
            )
            .await;
        }
        Some((a, _)) if a.revoked_at.is_some() => {
            let detail = json!({ "provider": provider, "reason": "revoked" });
            let target = format!("account:{}", a.uid);
            return refused_with(
                st,
                tx,
                &ctx,
                target,
                detail,
                StatusCode::FORBIDDEN,
                MSG_REVOKED,
            )
            .await;
        }
        Some((mut a, _)) => {
            let actor = Actor {
                account: Some(a.uid),
                runner: None,
            };
            if accounts::change_email(db, &mut tx, &ctx, actor, &a, &email).await? {
                a.email = email.clone();
            } else if a.email != email && !admits(&a.email, &si.membership) {
                // The new address is held by another account and the stored one is no
                // longer admitted: the stored one cannot carry this sign-in. Stage M4j
                // (S-W2, review fix): nor does it stay verified for the same-company rule.
                accounts::set_email_verified(db, &mut tx, a.uid, false).await?;
                let detail = json!({ "provider": provider, "reason": "not admitted" });
                let target = format!("account:{}", a.uid);
                return refused_with(
                    st,
                    tx,
                    &ctx,
                    target,
                    detail,
                    StatusCode::FORBIDDEN,
                    MSG_NOT_ADMITTED,
                )
                .await;
            }
            a
        }
        None => match accounts::lock_by_email(db, &mut tx, &email).await? {
            Some(b) if b.revoked_at.is_some() => {
                let detail = json!({ "provider": provider, "reason": "revoked" });
                let target = format!("account:{}", b.uid);
                return refused_with(
                    st,
                    tx,
                    &ctx,
                    target,
                    detail,
                    StatusCode::FORBIDDEN,
                    MSG_REVOKED,
                )
                .await;
            }
            Some(b)
                if b.provider == accounts::PROVIDER_LOCAL_CLI && trust.link && trusted(&email) =>
            {
                let actor = Actor {
                    account: Some(b.uid),
                    runner: None,
                };
                accounts::link(
                    db,
                    &mut tx,
                    &ctx,
                    actor,
                    b.uid,
                    provider,
                    &ident.issuer,
                    &ident.subject,
                )
                .await?
            }
            Some(b) => {
                let reason = if b.provider == accounts::PROVIDER_LOCAL_CLI {
                    "email of a local-cli account; provider not trusted to link"
                } else {
                    "email used by another sign-in"
                };
                let detail =
                    json!({ "provider": provider, "reason": reason, "other_provider": b.provider });
                let target = format!("account:{}", b.uid);
                return refused_with(
                    st,
                    tx,
                    &ctx,
                    target,
                    detail,
                    StatusCode::CONFLICT,
                    MSG_OTHER_SIGNIN,
                )
                .await;
            }
            None => {
                let secret = session::new_secret().map_err(accounts::Error::Internal)?;
                sqlx::query(&db.s(
                    "INSERT INTO @@.pending_signups (id_hash, provider, provider_subject, provider_issuer, email_trusted, email, suggested_nickname, return_to, created_at, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9 + make_interval(secs => $10))",
                ))
                .bind(&session::hash(&secret)[..])
                .bind(provider)
                .bind(&ident.subject)
                .bind(&ident.issuer)
                .bind(trusted(&email))
                .bind(&email)
                .bind(&ident.suggested_nickname)
                .bind(return_to)
                .bind(ctx.now)
                .bind(SIGNUP_TTL.as_secs_f64())
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(Outcome::Signup { secret });
            }
        },
    };
    // Stage M4j (S-W2): the stored email counts for the same-company rule only while the
    // provider reports it verified (every address in `ident.emails` is verified) and the
    // operator trusts this provider's emails (`trust_email_for`, any value; review fix).
    let verified = (trust.link || trust.admin) && ident.emails.contains(&account.email);
    accounts::set_email_verified(db, &mut tx, account.uid, verified).await?;
    let admin_ok = trust.admin && trusted(&account.email);
    let session = signed_in(st, si, &mut tx, &ctx, account, provider, admin_ok, ua).await?;
    tx.commit().await?;
    Ok(Outcome::SignedIn { session })
}

/// Write the refusal's audit row, commit, and answer `status` / `msg`.
#[allow(clippy::too_many_arguments)]
async fn refused_with(
    st: &AppState,
    mut tx: Transaction<'static, Postgres>,
    ctx: &Ctx,
    target: String,
    detail: Value,
    status: StatusCode,
    msg: &'static str,
) -> accounts::Result<Outcome> {
    refuse(st, &mut tx, ctx, target, detail).await?;
    tx.commit().await?;
    Ok(Outcome::Refused(status, msg))
}

/// The common end of a sign-in: promotion through `admin_emails` (only when the provider is
/// trusted for it with this address, `admin_ok`), the audit row, a session.
#[allow(clippy::too_many_arguments)]
async fn signed_in(
    st: &AppState,
    si: &SignIn,
    tx: &mut Transaction<'static, Postgres>,
    ctx: &Ctx,
    mut account: Account,
    provider: &str,
    admin_ok: bool,
    ua: &str,
) -> accounts::Result<String> {
    let actor = Actor {
        account: Some(account.uid),
        runner: None,
    };
    // Promote only; never demote automatically (notes-m1c.md).
    if admin_ok && !account.is_admin() && si.membership.is_admin(&account.email) {
        account = accounts::promote(&st.db, tx, ctx, actor, account.uid).await?;
    }
    accounts::audit(
        &st.db,
        tx,
        ctx,
        actor,
        "account.signin",
        &format!("account:{}", account.uid),
        json!({ "provider": provider }),
    )
    .await?;
    si.maybe_cleanup(&st.db, tx, ctx).await?;
    session::create(&st.db, tx, ctx, &account, si.session_absolute, ua).await
}

// ── Sign-up ──────────────────────────────────────────────────────────

struct Signup {
    provider: String,
    subject: String,
    issuer: String,
    email_trusted: bool,
    email: String,
    suggested: Option<String>,
    return_to: String,
}

async fn load_signup(
    db: &crate::db::Db,
    c: &mut sqlx::PgConnection,
    secret: &str,
    now: DateTime<chrono::Utc>,
    lock: bool,
) -> Result<Option<Signup>, sqlx::Error> {
    let row = sqlx::query(&db.s(&format!(
        "SELECT provider, provider_subject, provider_issuer, email_trusted, email, suggested_nickname, return_to FROM @@.pending_signups
         WHERE id_hash = $1 AND expires_at > $2{}",
        if lock { " FOR UPDATE" } else { "" }
    )))
    .bind(&session::hash(secret)[..])
    .bind(now)
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| {
        Ok(Signup {
            provider: r.try_get("provider")?,
            subject: r.try_get("provider_subject")?,
            issuer: r.try_get("provider_issuer")?,
            email_trusted: r.try_get("email_trusted")?,
            email: r.try_get("email")?,
            suggested: r.try_get("suggested_nickname")?,
            return_to: r.try_get("return_to")?,
        })
    })
    .transpose()
}

fn signup_page(
    status: StatusCode,
    secret: &str,
    s: &Signup,
    nickname: &str,
    note: &str,
) -> Response {
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("<p class=\"error\">{}</p>\n", esc(note))
    };
    page(
        status,
        T_CHOOSE_NICKNAME,
        &format!(
            "<p>{}</p>\n{note}<form method=\"post\" action=\"/auth/signup\" class=\"stack\">\n<label>{} <input type=\"text\" name=\"nickname\" value=\"{}\" required minlength=\"2\" maxlength=\"32\" pattern=\"[A-Za-z0-9_-]+\" autocomplete=\"username\"></label>\n{}\n<button type=\"submit\">{}</button>\n</form>",
            esc(&signup_intro(&s.provider, &s.email)),
            esc(SIGNUP_NICKNAME),
            esc(nickname),
            crate::ui::csrf_field(&session::csrf_for(secret)),
            esc(SIGNUP_SUBMIT)
        ),
    )
}

async fn signup_form(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
) -> Response {
    let Some(secret) = si.cookies.get(&headers, SIGNUP) else {
        return message(StatusCode::BAD_REQUEST, T_SIGN_UP, MSG_NO_SIGNUP);
    };
    let found = async {
        let mut c = st.db.pool.acquire().await?;
        let now = crate::clock::db_now(&mut c).await?;
        load_signup(&st.db, &mut c, &secret, now, false).await
    };
    match found.await {
        Ok(Some(s)) => {
            let nick = s.suggested.clone().unwrap_or_default();
            signup_page(StatusCode::OK, &secret, &s, &nick, "")
        }
        Ok(None) => message(StatusCode::BAD_REQUEST, T_SIGN_UP, MSG_NO_SIGNUP),
        Err(e) => unavailable(&st, e),
    }
}

async fn signup_submit(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !session::same_origin(&headers, &si.public.origin) {
        return message(StatusCode::FORBIDDEN, T_SIGN_UP, MSG_CSRF);
    }
    let Some(secret) = si.cookies.get(&headers, SIGNUP) else {
        return message(StatusCode::BAD_REQUEST, T_SIGN_UP, MSG_NO_SIGNUP);
    };
    let form = form_map(&body);
    if !session::csrf_ok(&secret, form.get("csrf").map(String::as_str)) {
        return message(StatusCode::FORBIDDEN, T_SIGN_UP, MSG_CSRF);
    }
    let nickname = form
        .get("nickname")
        .map(|n| n.trim().to_string())
        .unwrap_or_default();
    let rid = request_id_of(&headers);
    let (mut tx, ctx) = match begin(&st, &rid).await {
        Ok(t) => t,
        Err(e) => return unavailable(&st, e),
    };
    let s = match load_signup(&st.db, &mut tx, &secret, ctx.now, true).await {
        Ok(Some(s)) => s,
        Ok(None) => return message(StatusCode::BAD_REQUEST, T_SIGN_UP, MSG_NO_SIGNUP),
        Err(e) => return unavailable(&st, e),
    };
    // The rule may have changed since the callback.
    if !admits(&s.email, &si.membership) {
        let _ = sqlx::query(&st.db.s("DELETE FROM @@.pending_signups WHERE id_hash = $1"))
            .bind(&session::hash(&secret)[..])
            .execute(&mut *tx)
            .await;
        let _ = tx.commit().await;
        return with_cookies(
            message(StatusCode::FORBIDDEN, T_SIGN_UP, MSG_NOT_ADMITTED),
            vec![si.cookies.clear(SIGNUP)],
        );
    }
    if let Err(m) = accounts::check_nickname(&nickname) {
        return signup_page(StatusCode::BAD_REQUEST, &secret, &s, &nickname, &m);
    }
    // `admin_emails` counts only when the provider is trusted for it with this address.
    let trust = si
        .provider(&s.provider)
        .map(|p| p.trust())
        .unwrap_or_default();
    let admin_ok = trust.admin && s.email_trusted;
    let created = accounts::create_account(
        &st.db,
        &mut tx,
        &ctx,
        Actor::default(),
        &s.email,
        &nickname,
        &s.provider,
        &s.subject,
        admin_ok && si.membership.is_admin(&s.email),
    )
    .await;
    let account = match created {
        Ok(a) => a,
        Err(accounts::Error::Conflict(m)) if m.contains("nickname") => {
            drop(tx);
            return signup_page(
                StatusCode::CONFLICT,
                &secret,
                &s,
                &nickname,
                MSG_TAKEN_NICKNAME,
            );
        }
        Err(accounts::Error::Invalid(m)) => {
            drop(tx);
            return signup_page(StatusCode::BAD_REQUEST, &secret, &s, &nickname, &m);
        }
        Err(e) => return accounts_error(&st, e),
    };
    let done = async {
        accounts::set_provider_issuer(&st.db, &mut tx, account.uid, &s.issuer).await?;
        // Stage M4j (S-W2): a sign-up's address is one the provider reported verified; it
        // counts only when the operator trusts this provider's emails (review fix).
        accounts::set_email_verified(&st.db, &mut tx, account.uid, trust.link || trust.admin)
            .await?;
        sqlx::query(&st.db.s("DELETE FROM @@.pending_signups WHERE id_hash = $1"))
            .bind(&session::hash(&secret)[..])
            .execute(&mut *tx)
            .await?;
        let ua = session::ua_summary(&headers);
        let id = signed_in(&st, &si, &mut tx, &ctx, account, &s.provider, admin_ok, &ua).await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(id)
    };
    let done = done.await;
    if done.is_ok() {
        end_previous_session(&st, &si, &headers).await;
    }
    match done {
        Ok(id) => redirect(
            &s.return_to,
            vec![
                si.cookies.clear(SIGNUP),
                si.cookies.set(SESSION, &id, si.session_absolute),
            ],
        ),
        Err(e) => accounts_error(&st, e),
    }
}

// ── Signed-in forms ──────────────────────────────────────────────────

/// A form POST from a signed-in page: origin check and the session's CSRF token (form field
/// `csrf` or the `X-CSRF-Token` header).
pub(crate) fn csrf_checked(
    si: &SignIn,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
    secret: &str,
) -> bool {
    let presented = form.get("csrf").map(String::as_str).or_else(|| {
        headers
            .get(session::CSRF_HEADER)
            .and_then(|v| v.to_str().ok())
    });
    session::same_origin(headers, &si.public.origin) && session::csrf_ok(secret, presented)
}

async fn logout(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(secret) = si.cookies.get(&headers, SESSION) else {
        return redirect("/", vec![si.cookies.clear(SESSION)]);
    };
    if !csrf_checked(&si, &headers, &form_map(&body), &secret) {
        return message(StatusCode::FORBIDDEN, T_SIGN_OUT, MSG_CSRF);
    }
    if let Err(e) = session::delete(&st.db, &secret).await {
        return unavailable(&st, e);
    }
    redirect("/", vec![si.cookies.clear(SESSION)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_carry_the_security_headers() {
        let r = page(StatusCode::OK, "T<>", "<p>x</p>");
        let h = r.headers();
        assert_eq!(h["content-security-policy"], CSP);
        assert!(CSP.contains("frame-ancestors 'none'") && !CSP.contains("script-src"));
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["referrer-policy"], "same-origin");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["content-type"], "text/html; charset=utf-8");
    }
}
