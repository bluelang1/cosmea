//! The versioned JSON API (`/v1`): the caller's account and runners, and admin actions on
//! accounts. Every route needs a token or a browser session ([`Caller`]; a session has no
//! runner, and its state changes need the CSRF token); every state change runs in one
//! transaction that first reads the database clock and ends with its audit row.
//!
//! When browser sign-in is configured, adding a runner, rotating or revoking a runner other
//! than the caller's own, and every admin route are kept for a person's session: a token gets
//! 403 `person_required` before anything is read or written. Without sign-in the token is the
//! account's only credential and keeps them.
//!
//! Times are RFC 3339 with six fractional digits in UTC; field names are camelCase as in
//! `/version`. A response that carries a new token is sent with `Cache-Control: no-store`.

use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::accounts::{self, Account, Runner, TokenInfo};
use crate::auth::Caller;
use crate::clock::{rfc3339_us, Ctx};
use crate::db::Db;
use crate::http::AppState;
use crate::token::NewToken;

/// Admin account list: default and largest page.
pub const PAGE_DEFAULT: i64 = 50;
pub const PAGE_MAX: i64 = 200;
/// Longest suspension reason.
pub const REASON_MAX: usize = 500;
/// The refusal of a token that tries to add a runner while sign-in is configured.
const NEW_RUNNER_NEEDS_PERSON: &str = "a runner's token cannot add a computer: run `cosmea login` on the new computer, or add it on the account page in a browser (/account/computers)";
/// The refusal of a token that tries to rotate or revoke a runner other than its own.
const OTHER_RUNNER_NEEDS_PERSON: &str = "a runner's token manages only its own runner: manage the account's other computers on the account page in a browser (/account/computers)";

/// An API failure. The bodies never carry SQL, connection details or which part of a token
/// check failed.
#[derive(Debug)]
pub enum ApiError {
    Unauthorized,
    Suspended(OffsetDateTime),
    Forbidden(&'static str),
    /// A runner's token on a route kept for a person's browser session: 403
    /// `{"error":"person_required","message":…}`, as the board answers it.
    PersonRequired(&'static str),
    NotFound(&'static str),
    Invalid(String),
    Conflict(String),
    Unavailable,
    Internal,
}

impl ApiError {
    /// A database error: logged (redacted), answered with a fixed body.
    pub fn from_db(db: &Db, e: sqlx::Error) -> ApiError {
        let unavailable = matches!(
            e,
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed
        );
        tracing::warn!(error = %db.err(e), "database error");
        if unavailable {
            ApiError::Unavailable
        } else {
            ApiError::Internal
        }
    }

    pub fn from_accounts(db: &Db, e: accounts::Error) -> ApiError {
        match e {
            accounts::Error::Invalid(m) => ApiError::Invalid(m),
            accounts::Error::NotFound(w) => ApiError::NotFound(w),
            accounts::Error::Conflict(m) => ApiError::Conflict(m),
            accounts::Error::Forbidden(why) => ApiError::Forbidden(why),
            accounts::Error::Internal(m) => {
                tracing::error!(error = %m, "internal error");
                ApiError::Internal
            }
            accounts::Error::Db(e) => ApiError::from_db(db, e),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            ApiError::Unauthorized => {
                let mut r = (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "unauthorized" })),
                )
                    .into_response();
                r.headers_mut()
                    .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                return r;
            }
            ApiError::Suspended(until) => (
                StatusCode::FORBIDDEN,
                json!({ "error": "account suspended", "suspendedUntil": rfc3339_us(&until) }),
            ),
            ApiError::Forbidden(why) => (StatusCode::FORBIDDEN, json!({ "error": why })),
            ApiError::PersonRequired(m) => (
                StatusCode::FORBIDDEN,
                json!({ "error": "person_required", "message": m }),
            ),
            ApiError::NotFound(what) => (
                StatusCode::NOT_FOUND,
                json!({ "error": format!("{what} not found") }),
            ),
            ApiError::Invalid(m) => (StatusCode::BAD_REQUEST, json!({ "error": m })),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, json!({ "error": m })),
            ApiError::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "database unavailable" }),
            ),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal error" }),
            ),
        };
        (status, Json(body)).into_response()
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/me", get(me))
        .route("/v1/me/runners", get(my_runners).post(create_runner))
        .route("/v1/me/runners/{uid}/token", post(rotate_token))
        .route("/v1/me/runners/{uid}", delete(revoke_runner))
        .route("/v1/admin/accounts", get(admin_accounts))
        .route("/v1/admin/accounts/{uid}/suspend", post(admin_suspend))
        .route("/v1/admin/accounts/{uid}/lift", post(admin_lift))
        .route("/v1/admin/accounts/{uid}/revoke", post(admin_revoke))
        .route("/v1/admin/accounts/{uid}/budget", post(admin_budget))
        .route_layer(axum::middleware::from_fn(session_no_store))
}

/// Answers to cookie-authenticated callers (no `Authorization`) are personal: never stored by
/// a browser or a shared cache. Bearer answers keep their headers as before.
pub(crate) async fn session_no_store(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let by_cookie = !req.headers().contains_key(AUTHORIZATION)
        && req.headers().contains_key(axum::http::header::COOKIE);
    let mut r = next.run(req).await;
    if by_cookie {
        r.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    r
}

fn opt_time(t: &Option<OffsetDateTime>) -> Value {
    t.as_ref()
        .map(|t| Value::String(rfc3339_us(t)))
        .unwrap_or(Value::Null)
}

/// An account as the API shows it; the email only to the account itself.
pub fn account_json(a: &Account, own: bool) -> Value {
    let mut v = json!({
        "uid": a.uid.to_string(),
        "nickname": a.nickname,
        "role": a.role,
        "provider": a.provider,
        "createdAt": rfc3339_us(&a.created_at),
        "lastSeenAt": opt_time(&a.last_seen_at),
        "suspendedUntil": opt_time(&a.suspended_until),
        "revokedAt": opt_time(&a.revoked_at),
    });
    if own {
        v["email"] = Value::String(a.email.clone());
    }
    v
}

fn token_json(t: &TokenInfo) -> Value {
    json!({
        "prefix": t.prefix,
        "createdAt": rfc3339_us(&t.created_at),
        "lastUsedAt": opt_time(&t.last_used_at),
        "expiresAt": opt_time(&t.expires_at),
        "revokedAt": opt_time(&t.revoked_at),
        "revoked": t.revoked_at.is_some(),
    })
}

fn runner_json(r: &Runner, token: Option<&TokenInfo>, current: Option<Uuid>) -> Value {
    json!({
        "uid": r.uid.to_string(),
        "name": r.name,
        "createdAt": rfc3339_us(&r.created_at),
        "lastSeenAt": opt_time(&r.last_seen_at),
        "revokedAt": opt_time(&r.revoked_at),
        "revoked": r.revoked_at.is_some(),
        "current": Some(r.uid) == current,
        "token": token.map(token_json),
    })
}

/// A response that hands over a new token: sent once, never cached.
fn with_token(
    status: StatusCode,
    runner: &Runner,
    token: &NewToken,
    current: Option<Uuid>,
) -> Response {
    let body = json!({
        "runner": runner_json(runner, None, current),
        "token": token.expose(),
        "tokenPrefix": token.prefix(),
    });
    let mut r = (status, Json(body)).into_response();
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Begin the request's transaction and read the database clock as its first statement.
async fn begin(
    st: &AppState,
    p: &Caller,
) -> Result<(Transaction<'static, Postgres>, Ctx), ApiError> {
    let mut tx = st
        .db
        .pool
        .begin()
        .await
        .map_err(|e| ApiError::from_db(&st.db, e))?;
    let ctx = Ctx::read(&mut tx, p.request_id.clone())
        .await
        .map_err(|e| ApiError::from_db(&st.db, e))?;
    Ok((tx, ctx))
}

async fn commit(st: &AppState, tx: Transaction<'static, Postgres>) -> Result<(), ApiError> {
    tx.commit().await.map_err(|e| ApiError::from_db(&st.db, e))
}

fn parse_uid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::Invalid("not a uid".into()))
}

fn body<T>(r: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    r.map(|Json(v)| v)
        .map_err(|e| ApiError::Invalid(format!("invalid request body: {}", e.body_text())))
}

/// An optional JSON body `{"reason": "…"}` (empty body: no reason).
fn optional_reason(raw: &Bytes) -> Result<Option<String>, ApiError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReasonBody {
        reason: Option<String>,
    }
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let b: ReasonBody = serde_json::from_slice(raw)
        .map_err(|e| ApiError::Invalid(format!("invalid request body: {e}")))?;
    b.reason.map(|r| check_reason(&r)).transpose()
}

fn check_reason(r: &str) -> Result<String, ApiError> {
    let r = r.trim();
    if r.is_empty() || r.chars().count() > REASON_MAX {
        return Err(ApiError::Invalid(format!(
            "a reason has 1 to {REASON_MAX} characters"
        )));
    }
    Ok(r.to_string())
}

/// `runner` is null for a browser session.
pub(crate) async fn me(p: Caller) -> Json<Value> {
    let runner = match &p.runner {
        Some(r) => json!({
            "uid": r.uid.to_string(),
            "name": r.name,
            "createdAt": rfc3339_us(&r.created_at),
            "lastSeenAt": opt_time(&r.last_seen_at),
            "tokenPrefix": p.token_prefix,
        }),
        None => Value::Null,
    };
    Json(json!({
        "account": account_json(&p.account, true),
        "runner": runner,
    }))
}

async fn my_runners(State(st): State<AppState>, p: Caller) -> Result<Json<Value>, ApiError> {
    let mut c = st
        .db
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from_db(&st.db, e))?;
    let list = accounts::list_runners(&st.db, &mut c, p.account.uid)
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    let runners: Vec<Value> = list
        .iter()
        .map(|(r, t)| runner_json(r, t.as_ref(), p.runner_uid()))
        .collect();
    Ok(Json(json!({ "runners": runners })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewRunner {
    name: String,
}

async fn create_runner(
    State(st): State<AppState>,
    p: Caller,
    req: Result<Json<NewRunner>, JsonRejection>,
) -> Result<Response, ApiError> {
    p.require_person(NEW_RUNNER_NEEDS_PERSON)?;
    let req = body(req)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let (runner, token) = accounts::create_runner(
        &st.db,
        &mut tx,
        &ctx,
        p.actor(),
        p.account.uid,
        req.name.trim(),
    )
    .await
    .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(with_token(
        StatusCode::CREATED,
        &runner,
        &token,
        p.runner_uid(),
    ))
}

async fn rotate_token(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
) -> Result<Response, ApiError> {
    let uid = parse_uid(&uid)?;
    p.require_person_or_runner(uid, OTHER_RUNNER_NEEDS_PERSON)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let (runner, token) =
        accounts::rotate_token(&st.db, &mut tx, &ctx, p.actor(), p.account.uid, uid)
            .await
            .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(with_token(StatusCode::OK, &runner, &token, p.runner_uid()))
}

async fn revoke_runner(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let uid = parse_uid(&uid)?;
    p.require_person_or_runner(uid, OTHER_RUNNER_NEEDS_PERSON)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let runner = accounts::revoke_runner(&st.db, &mut tx, &ctx, p.actor(), p.account.uid, uid)
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(Json(
        json!({ "runner": runner_json(&runner, None, p.runner_uid()) }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    limit: Option<i64>,
    after: Option<String>,
}

async fn admin_accounts(
    State(st): State<AppState>,
    p: Caller,
    q: Result<Query<Page>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    p.require_admin()?;
    let Query(page) =
        q.map_err(|e| ApiError::Invalid(format!("invalid query: {}", e.body_text())))?;
    let limit = page.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return Err(ApiError::Invalid(format!(
            "limit is between 1 and {PAGE_MAX}"
        )));
    }
    let after = page.after.as_deref().map(parse_uid).transpose()?;
    let mut c = st
        .db
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from_db(&st.db, e))?;
    let mut list = accounts::list_accounts(&st.db, &mut c, after, limit + 1)
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    let more = list.len() as i64 > limit;
    list.truncate(limit as usize);
    let next = if more {
        list.last().map(|(a, _)| json!(a.uid.to_string()))
    } else {
        None
    };
    let mut accounts: Vec<Value> = Vec::with_capacity(list.len());
    for (a, live) in &list {
        let mut v = account_json(a, a.uid == p.account.uid);
        v["liveRunners"] = json!(live);
        // Stage M4b: the account's daily limits as an issuer, what its tasks used today (UTC,
        // server cost), and its counted failures (read-only).
        v["dailyBudget"] = budget_json(&st.db, &mut c, a.uid).await?;
        accounts.push(v);
    }
    Ok(Json(json!({ "accounts": accounts, "next": next })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suspend {
    until: String,
    reason: String,
}

async fn admin_suspend(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
    req: Result<Json<Suspend>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    p.require_admin()?;
    let uid = parse_uid(&uid)?;
    let req = body(req)?;
    let until = crate::clock::parse_rfc3339(req.until.trim())
        .ok_or_else(|| ApiError::Invalid("`until` is an RFC 3339 time".into()))?;
    let reason = check_reason(&req.reason)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let a = accounts::suspend(&st.db, &mut tx, &ctx, p.actor(), uid, until, &reason)
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(Json(
        json!({ "account": account_json(&a, a.uid == p.account.uid) }),
    ))
}

async fn admin_lift(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    p.require_admin()?;
    let uid = parse_uid(&uid)?;
    let reason = optional_reason(&raw)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let a = accounts::lift(&st.db, &mut tx, &ctx, p.actor(), uid, reason.as_deref())
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(Json(
        json!({ "account": account_json(&a, a.uid == p.account.uid) }),
    ))
}

/// Stage M4b: `{limits: {maxTokens, maxCostUsd, override}, today: {tokens, costUsd}, failures:
/// {counted, foreign}}` of one account (an admin's view).
async fn budget_json(db: &Db, c: &mut sqlx::PgConnection, uid: Uuid) -> Result<Value, ApiError> {
    let store = |e: board_store::StoreError| {
        tracing::warn!(error = %e.message(), "budget read");
        ApiError::Internal
    };
    let o: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(&db.s(
        "SELECT daily_max_tokens, daily_max_cost_micros FROM @@.account_budgets WHERE account_uid = $1",
    ))
    .bind(uid)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| ApiError::from_db(db, e))?;
    let (t, m) = o.unwrap_or((db.issuer_daily_max_tokens, db.issuer_daily_max_cost_micros));
    Ok(json!({
        "limits": {
            "maxTokens": t,
            "maxCostUsd": m.map(crate::budget::micros_to_usd),
            "override": o.is_some(),
        },
        "today": crate::budget::today(db, c, "issuer", uid).await.map_err(store)?,
        // What the account's own runners reported: the sum its own claims are checked against.
        "todayOwn": crate::budget::today(db, c, "issuer_own", uid).await.map_err(store)?,
        "failures": crate::budget::failures(db, c, "account", uid).await.map_err(store)?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BudgetBody {
    #[serde(default)]
    daily_max_tokens: Option<i64>,
    #[serde(default)]
    daily_max_cost_usd: Option<f64>,
    /// Drop the override: the server's defaults apply again.
    #[serde(default)]
    use_default: bool,
}

/// Stage M4b: an admin sets one account's daily limits as an issuer (`dailyMaxTokens`,
/// `dailyMaxCostUsd`; absent or null: no limit of that kind), replacing the server's defaults
/// for it, or drops the override (`{"useDefault": true}`). Audited as `account.budget`.
async fn admin_budget(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
    req: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    p.require_admin()?;
    let uid = parse_uid(&uid)?;
    let raw = body(req)?;
    // Review fix: an empty body is refused (it would silently remove both limits); a limit
    // field (null included: no limit of that kind) or `useDefault: true` is required.
    let names_a_limit = raw
        .as_object()
        .is_some_and(|o| o.contains_key("dailyMaxTokens") || o.contains_key("dailyMaxCostUsd"));
    let req: BudgetBody = serde_json::from_value(raw)
        .map_err(|e| ApiError::Invalid(format!("invalid request body: {e}")))?;
    if !names_a_limit && !req.use_default {
        return Err(ApiError::Invalid(
            "send dailyMaxTokens and/or dailyMaxCostUsd (null: no limit), or useDefault: true"
                .into(),
        ));
    }
    let tokens = req.daily_max_tokens;
    if tokens.is_some_and(|t| !(1..=crate::budget::MAX_DAILY_TOKENS).contains(&t)) {
        return Err(ApiError::Invalid(format!(
            "dailyMaxTokens is 1-{}",
            crate::budget::MAX_DAILY_TOKENS
        )));
    }
    let cost = req
        .daily_max_cost_usd
        .map(|usd| crate::budget::usd_to_micros("dailyMaxCostUsd", usd))
        .transpose()
        .map_err(ApiError::Invalid)?;
    if cost == Some(0) {
        return Err(ApiError::Invalid(
            "dailyMaxCostUsd must be more than 0".into(),
        ));
    }
    if req.use_default && (tokens.is_some() || cost.is_some()) {
        return Err(ApiError::Invalid(
            "useDefault goes alone: it drops the account's limits".into(),
        ));
    }
    let (mut tx, ctx) = begin(&st, &p).await?;
    let db = &st.db;
    // Locked like an admin's suspend; a revoked account is refused as suspend refuses it
    // (409 "the account is revoked").
    let revoked: Option<bool> = sqlx::query_scalar(
        &db.s("SELECT revoked_at IS NOT NULL FROM @@.accounts WHERE uid = $1 FOR UPDATE"),
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ApiError::from_db(db, e))?;
    match revoked {
        None => return Err(ApiError::NotFound("account")),
        Some(true) => return Err(ApiError::Conflict("the account is revoked".into())),
        Some(false) => {}
    }
    let drop_sql = db.s("DELETE FROM @@.account_budgets WHERE account_uid = $1");
    let set_sql = db.s(
            "INSERT INTO @@.account_budgets (account_uid, daily_max_tokens, daily_max_cost_micros, set_at, set_by)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (account_uid) DO UPDATE SET daily_max_tokens = excluded.daily_max_tokens,
               daily_max_cost_micros = excluded.daily_max_cost_micros, set_at = excluded.set_at,
               set_by = excluded.set_by",
    );
    let q = if req.use_default {
        sqlx::query(&drop_sql).bind(uid)
    } else {
        sqlx::query(&set_sql)
            .bind(uid)
            .bind(tokens)
            .bind(cost)
            .bind(ctx.now)
            .bind(p.account.uid)
    };
    q.execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from_db(db, e))?;
    accounts::audit(
        db,
        &mut tx,
        &ctx,
        p.actor(),
        "account.budget",
        &format!("account:{uid}"),
        json!({
            "useDefault": req.use_default,
            "dailyMaxTokens": tokens,
            "dailyMaxCostUsd": cost.map(crate::budget::micros_to_usd),
        }),
    )
    .await
    .map_err(|e| ApiError::from_accounts(db, e))?;
    let v = budget_json(db, &mut tx, uid).await?;
    commit(&st, tx).await?;
    Ok(Json(
        json!({ "account": uid.to_string(), "dailyBudget": v }),
    ))
}

async fn admin_revoke(
    State(st): State<AppState>,
    p: Caller,
    Path(uid): Path<String>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    p.require_admin()?;
    let uid = parse_uid(&uid)?;
    let reason = optional_reason(&raw)?;
    let (mut tx, ctx) = begin(&st, &p).await?;
    let a = accounts::revoke_account(&st.db, &mut tx, &ctx, p.actor(), uid, reason.as_deref())
        .await
        .map_err(|e| ApiError::from_accounts(&st.db, e))?;
    commit(&st, tx).await?;
    Ok(Json(
        json!({ "account": account_json(&a, a.uid == p.account.uid) }),
    ))
}
