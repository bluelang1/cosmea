//! The account pages (stage M1c part 3), server-rendered HTML that works without JavaScript:
//!
//! - `/account`: who you are (nickname, own email, role, state with the suspension reason when
//!   one was given, sign-in provider, member since), a placeholder for gravity, sign-out.
//! - `/account/computers`: your runners; add one (its token is shown once, on the result page),
//!   replace a token and remove a computer, each through a confirmation page.
//! - `/account/sessions`: your browser sessions; sign out the others.
//! - `/approvals` (stage M3g): the approval requests the signed-in person may decide, each with
//!   its exact action in a `<pre>` block (escaped: it is untrusted text from a worker's runner)
//!   and Approve / Deny buttons (a form POST with the CSRF token, through the API's own job).
//! - `/admin/accounts`: admins only; suspend, lift and revoke through confirmation pages, using
//!   the same account functions as the API (admins' lock, last-admin guard, caller re-check).
//!
//! Every state-changing POST needs the session's CSRF token and the origin check. Actions that
//! show no secret answer with a redirect (POST-redirect-GET), so a reload repeats nothing.
//! A page that shows a token is never cached, and replacing a token is guarded by the prefix the
//! confirmation page saw, so sending that form twice does not replace the token twice.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use chrono::Duration;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

use crate::accounts::{self, account_cols, account_from, Account, Actor};
use crate::http::AppState;
use crate::membership::mask_email;
use crate::session::{self, Live};
use crate::strings as s;
use crate::ui::{self, esc, layout, message, redirect, Nav};
use crate::web::{
    accounts_error, begin, csrf_checked, current, form_map, query_map, request_id_of, unavailable,
    SignIn,
};

/// Accounts per admin page.
pub const ADMIN_PAGE: i64 = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/account", get(account))
        .route("/account/computers", get(computers).post(computer_create))
        .route(
            "/account/computers/{uid}/rotate",
            get(rotate_confirm).post(rotate),
        )
        .route(
            "/account/computers/{uid}/revoke",
            get(revoke_confirm).post(revoke),
        )
        .route("/account/sessions", get(sessions))
        .route("/account/sessions/others", post(end_others))
        .route("/approvals", get(approvals))
        .route("/approvals/{id}/decide", post(approval_decide))
        .route("/admin/accounts", get(admin_list))
        .route(
            "/admin/accounts/{uid}/{action}",
            get(admin_confirm).post(admin_act),
        )
        // Step M4l: the task page with its returned work, and confirm / reject.
        .merge(crate::landing_page::routes())
        // Stage M4g: the read-only score dashboard and profiles.
        .merge(crate::dashboard::routes())
}

/// The navigation for a signed-in page. Admin links only for an active admin.
pub fn nav<'a>(csrf: &'a str, live: &Live, current: &'a str) -> Nav<'a> {
    Nav {
        csrf,
        admin: live.account.is_admin() && !live.suspended,
        current,
    }
}

/// A signed-in browser.
pub(crate) struct Signed {
    pub(crate) live: Live,
    pub(crate) csrf: String,
    /// SHA-256 of the session id (to mark "this browser").
    id_hash: [u8; 32],
}

impl Signed {
    pub(crate) fn nav<'a>(&'a self, current: &'a str) -> Nav<'a> {
        nav(&self.csrf, &self.live, current)
    }

    fn actor(&self) -> Actor {
        Actor {
            account: Some(self.live.account.uid),
            runner: None,
        }
    }

    pub(crate) fn page(
        &self,
        status: StatusCode,
        title: &str,
        current: &str,
        body: &str,
    ) -> Response {
        layout(status, title, Some(&self.nav(current)), body)
    }

    pub(crate) fn error(
        &self,
        status: StatusCode,
        title: &str,
        current: &str,
        msg: &str,
    ) -> Response {
        self.page(
            status,
            title,
            current,
            &format!("<p class=\"error\">{}</p>", esc(msg)),
        )
    }

    #[allow(clippy::result_large_err)] // the Err is the page to answer with
    /// The board's pages (approvals, a task's page) and their forms are refused to a suspended
    /// account (403), as the JSON API refuses every session request of a suspended account. The
    /// account pages stay open to it on purpose: its own state, removing computers, ending
    /// sessions.
    pub(crate) fn active(&self, title: &str, current: &str) -> Result<(), Response> {
        if self.live.suspended {
            return Err(self.error(StatusCode::FORBIDDEN, title, current, s::ACC_SUSPENDED_NOTE));
        }
        Ok(())
    }
}

#[allow(clippy::result_large_err)] // the Err is the page to answer with
/// The browser's session, or a redirect to the sign-in page that comes back to `here`.
pub(crate) async fn signed_in(
    st: &AppState,
    si: &SignIn,
    headers: &HeaderMap,
    here: &str,
) -> Result<Signed, Response> {
    match current(st, si, headers).await {
        Ok(Some((secret, live))) => Ok(Signed {
            csrf: session::csrf_for(&secret),
            id_hash: session::hash(&secret),
            live,
        }),
        Ok(None) => Err(redirect(
            &format!("/?return_to={}", ui::url_encode(here)),
            vec![],
        )),
        Err(e) => Err(unavailable(st, e)),
    }
}

#[allow(clippy::result_large_err)] // the Err is the page to answer with
/// A form POST from a signed-in page: session (401 page otherwise) and CSRF (403).
pub(crate) async fn posted(
    st: &AppState,
    si: &SignIn,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(Signed, HashMap<String, String>), Response> {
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
        return Err(message(
            StatusCode::FORBIDDEN,
            s::T_NOT_ALLOWED,
            s::MSG_CSRF,
        ));
    }
    Ok((
        Signed {
            csrf: session::csrf_for(&secret),
            id_hash: session::hash(&secret),
            live,
        },
        form,
    ))
}

pub(crate) fn notice(text: Option<&str>) -> String {
    text.map(|t| format!("<p class=\"notice\" role=\"status\">{}</p>\n", esc(t)))
        .unwrap_or_default()
}

pub(crate) fn tag(text: &str, bad: bool) -> String {
    format!(
        "<span class=\"tag{}\">{}</span>",
        if bad { " bad" } else { "" },
        esc(text)
    )
}

/// The account's state as text: active, suspended until …, revoked.
fn state_text(a: &Account, suspended: bool) -> (String, bool) {
    if let Some(t) = a.revoked_at {
        return (format!("{} {}", esc(s::REVOKED), ui::time(&t)), true);
    }
    match a.suspended_until {
        Some(t) if suspended => (
            format!("{} {}", esc(s::SUSPENDED_UNTIL), ui::time(&t)),
            true,
        ),
        _ => (esc(s::ACTIVE), false),
    }
}

// ── /account ─────────────────────────────────────────────────────────

async fn account(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, "/account").await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let a = &me.live.account;
    let mut reason = None;
    if me.live.suspended {
        // The reason is kept in the audit row of the latest suspension.
        let r: Result<Option<Option<String>>, sqlx::Error> = sqlx::query_scalar(&st.db.s(
            "SELECT detail->>'reason' FROM @@.audit_log WHERE action = 'account.suspend' AND target = $1 ORDER BY id DESC LIMIT 1",
        ))
        .bind(format!("account:{}", a.uid))
        .fetch_optional(&st.db.pool)
        .await;
        match r {
            Ok(v) => reason = v.flatten(),
            Err(e) => return unavailable(&st, e),
        }
    }
    let (state, bad) = state_text(a, me.live.suspended);
    let mut state_html = if bad {
        format!("<span class=\"tag bad\">{state}</span>")
    } else {
        state
    };
    if let Some(r) = &reason {
        state_html.push_str(&format!("<br>{}", esc(&s::suspension_reason(r))));
    }
    if me.live.suspended {
        state_html.push_str(&format!(
            "<br><span class=\"muted\">{}</span>",
            esc(s::ACC_SUSPENDED_NOTE)
        ));
    }
    let body = format!(
        "<section class=\"card\"><dl class=\"facts\">\n<dt>{}</dt><dd><strong>{}</strong></dd>\n<dt>{}</dt><dd>{} <span class=\"muted\">({})</span></dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n<dt>{}</dt><dd>{}</dd>\n</dl></section>\n<section class=\"card\"><h2>{}</h2><p class=\"muted\">{}</p></section>\n<form method=\"post\" action=\"/auth/logout\">{}<button type=\"submit\" class=\"plain\">{}</button></form>",
        esc(s::ACC_NICKNAME),
        esc(&a.nickname),
        esc(s::ACC_EMAIL),
        esc(&a.email),
        esc(s::ACC_EMAIL_NOTE),
        esc(s::ACC_ROLE),
        esc(&a.role),
        esc(s::ACC_STATE),
        state_html,
        esc(s::ACC_PROVIDER),
        esc(&a.provider),
        esc(s::ACC_SINCE),
        ui::time(&a.created_at),
        esc(s::GRAVITY_TITLE),
        esc(s::GRAVITY_TEXT),
        ui::csrf_field(&me.csrf),
        esc(s::BTN_SIGN_OUT),
    );
    me.page(StatusCode::OK, s::T_ACCOUNT, "/account", &body)
}

// ── /account/computers ───────────────────────────────────────────────

async fn computers(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, "/account/computers").await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let q = query_map(q);
    let done = match q.get("done").map(String::as_str) {
        Some("revoked") => Some(s::DONE_COMPUTER_REVOKED),
        _ => None,
    };
    let list = async {
        let mut c = st.db.pool.acquire().await?;
        accounts::list_runners(&st.db, &mut c, me.live.account.uid).await
    };
    let list = match list.await {
        Ok(l) => l,
        Err(e) => return accounts_error(&st, e),
    };
    let mut body = notice(done);
    body.push_str(&format!("<p>{}</p>\n", esc(s::COMP_INTRO)));
    if list.is_empty() {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::COMP_NONE)));
    } else {
        body.push_str("<ul class=\"items\">\n");
        // Live computers first, then removed ones.
        let mut sorted: Vec<_> = list.iter().collect();
        sorted.sort_by_key(|(r, _)| r.revoked_at.is_some());
        for (r, t) in sorted {
            let live_token = t.as_ref().filter(|t| t.revoked_at.is_none());
            let token = match live_token {
                Some(t) => format!("<code>cosmea_{}_…</code>", esc(&t.prefix)),
                None => format!("<span class=\"muted\">{}</span>", esc(s::COMP_NO_TOKEN)),
            };
            let state = match r.revoked_at {
                Some(at) => format!("{} {}", tag(s::REVOKED, true), ui::time(&at)),
                None => tag(s::ACTIVE, false),
            };
            // A suspended account may remove computers, not add or re-key them.
            let actions = if r.revoked_at.is_none() {
                let rotate = if me.live.suspended {
                    String::new()
                } else {
                    format!(
                        "<a href=\"/account/computers/{}/rotate\">{}</a>",
                        r.uid,
                        esc(s::COMP_ROTATE)
                    )
                };
                format!(
                    "<div class=\"actions\">{rotate}<a href=\"/account/computers/{}/revoke\">{}</a></div>",
                    r.uid,
                    esc(s::COMP_REVOKE),
                )
            } else {
                String::new()
            };
            body.push_str(&format!(
                "<li><div class=\"item-head\"><strong>{}</strong>{state}</div><dl class=\"facts\"><dt>{}</dt><dd>{token}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>{actions}</li>\n",
                esc(&r.name),
                esc(s::COMP_TOKEN),
                esc(s::COMP_CREATED),
                ui::time(&r.created_at),
                esc(s::COMP_LAST_USED),
                ui::opt_time(&t.as_ref().and_then(|t| t.last_used_at)),
            ));
        }
        body.push_str("</ul>\n");
    }
    if !me.live.suspended {
        body.push_str(&format!(
            "<section class=\"card\"><h2>{}</h2><form method=\"post\" action=\"/account/computers\" class=\"stack\">{}<label>{} <input type=\"text\" name=\"name\" required maxlength=\"64\" pattern=\"[A-Za-z0-9._-]+\" autocomplete=\"off\"></label><p class=\"muted\">{}</p><button type=\"submit\">{}</button></form></section>",
            esc(s::COMP_ADD_TITLE),
            ui::csrf_field(&me.csrf),
            esc(s::COMP_ADD_LABEL),
            esc(s::COMP_ADD_HINT),
            esc(s::COMP_ADD_SUBMIT),
        ));
    }
    me.page(StatusCode::OK, s::T_COMPUTERS, "/account/computers", &body)
}

/// The page that shows a token once (never cached: every page is `no-store`).
fn token_page(me: &Signed, status: StatusCode, title: &str, intro: &str, token: &str) -> Response {
    me.page(
        status,
        title,
        "/account/computers",
        &format!(
            "<p>{}</p>\n<p><code class=\"secret\">{}</code></p>\n<p class=\"warn\">{}</p>\n<p class=\"muted\">{}</p>\n<p><a href=\"/account/computers\">{}</a></p>",
            esc(intro),
            esc(token),
            esc(s::TOKEN_ONCE),
            esc(s::TOKEN_STORE_HINT),
            esc(s::BACK_TO_COMPUTERS)
        ),
    )
}

async fn computer_create(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if me.live.suspended {
        return me.error(
            StatusCode::FORBIDDEN,
            s::T_NEW_COMPUTER,
            "/account/computers",
            s::MSG_SUSPENDED,
        );
    }
    let name = form
        .get("name")
        .map(|n| n.trim().to_string())
        .unwrap_or_default();
    let rid = request_id_of(&headers);
    let made = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        let out = accounts::create_runner(
            &st.db,
            &mut tx,
            &ctx,
            me.actor(),
            me.live.account.uid,
            &name,
        )
        .await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(out)
    };
    match made.await {
        Ok((runner, token)) => token_page(
            &me,
            StatusCode::CREATED,
            s::T_NEW_COMPUTER,
            &s::comp_created(&runner.name),
            token.expose(),
        ),
        Err(e) => accounts_error(&st, e),
    }
}

/// One of the signed-in account's live runners with its live token's prefix.
async fn own_live_runner(
    st: &AppState,
    account: Uuid,
    raw_uid: &str,
) -> Result<Option<(accounts::Runner, Option<String>)>, accounts::Error> {
    let Ok(uid) = Uuid::parse_str(raw_uid) else {
        return Ok(None);
    };
    let mut c = st.db.pool.acquire().await?;
    let list = accounts::list_runners(&st.db, &mut c, account).await?;
    Ok(list
        .into_iter()
        .find(|(r, _)| r.uid == uid && r.revoked_at.is_none())
        .map(|(r, t)| {
            let prefix = t.filter(|t| t.revoked_at.is_none()).map(|t| t.prefix);
            (r, prefix)
        }))
}

fn confirm_form(
    action: &str,
    csrf: &str,
    hidden: &str,
    inner: &str,
    submit: &str,
    danger: bool,
    back: &str,
) -> String {
    format!(
        "<form method=\"post\" action=\"{}\" class=\"stack\">{}{hidden}{inner}<div class=\"buttons\"><button type=\"submit\"{}>{}</button><a href=\"{}\">{}</a></div></form>",
        esc(action),
        ui::csrf_field(csrf),
        if danger { " class=\"danger\"" } else { "" },
        esc(submit),
        esc(back),
        esc(s::BTN_CANCEL)
    )
}

async fn rotate_confirm(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(uid): Path<String>,
    headers: HeaderMap,
) -> Response {
    let here = format!("/account/computers/{}/rotate", ui::url_encode(&uid));
    let me = match signed_in(&st, &si, &headers, &here).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if me.live.suspended {
        return me.error(
            StatusCode::FORBIDDEN,
            s::T_ROTATE,
            "/account/computers",
            s::MSG_SUSPENDED,
        );
    }
    let found = match own_live_runner(&st, me.live.account.uid, &uid).await {
        Ok(f) => f,
        Err(e) => return accounts_error(&st, e),
    };
    let Some((r, prefix)) = found else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_ROTATE,
            "/account/computers",
            s::COMPUTER_NOT_FOUND,
        );
    };
    let hidden = format!(
        "<input type=\"hidden\" name=\"prefix\" value=\"{}\">",
        esc(prefix.as_deref().unwrap_or(""))
    );
    let body = format!(
        "<p>{}</p>\n{}",
        esc(&s::rotate_question(&r.name)),
        confirm_form(
            &here,
            &me.csrf,
            &hidden,
            "",
            s::ROTATE_SUBMIT,
            false,
            "/account/computers"
        )
    );
    me.page(StatusCode::OK, s::T_ROTATE, "/account/computers", &body)
}

async fn rotate(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(uid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let here = "/account/computers";
    if me.live.suspended {
        return me.error(StatusCode::FORBIDDEN, s::T_ROTATE, here, s::MSG_SUSPENDED);
    }
    let Ok(uid) = Uuid::parse_str(&uid) else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_ROTATE,
            here,
            s::COMPUTER_NOT_FOUND,
        );
    };
    let seen = form
        .get("prefix")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let account = me.live.account.uid;
    let rid = request_id_of(&headers);
    let done = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        // The runner first (the lock order of rotation), then the token the page saw.
        let found: Option<Uuid> = sqlx::query_scalar(&st.db.s(
            "SELECT uid FROM @@.runners WHERE uid = $1 AND account_uid = $2 AND revoked_at IS NULL FOR UPDATE",
        ))
        .bind(uid)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if found.is_none() {
            return Ok(Err(StatusCode::NOT_FOUND));
        }
        let live: Option<String> =
            sqlx::query_scalar(&st.db.s(
                "SELECT prefix FROM @@.access_tokens WHERE runner_uid = $1 AND revoked_at IS NULL",
            ))
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
        if live != seen {
            return Ok(Err(StatusCode::CONFLICT));
        }
        let out = accounts::rotate_token(&st.db, &mut tx, &ctx, me.actor(), account, uid).await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(Ok(out))
    };
    match done.await {
        Ok(Ok((runner, token))) => token_page(
            &me,
            StatusCode::OK,
            s::T_NEW_TOKEN,
            &s::comp_rotated(&runner.name),
            token.expose(),
        ),
        Ok(Err(StatusCode::CONFLICT)) => {
            me.error(StatusCode::CONFLICT, s::T_ROTATE, here, s::ROTATE_STALE)
        }
        Ok(Err(_)) => me.error(
            StatusCode::NOT_FOUND,
            s::T_ROTATE,
            here,
            s::COMPUTER_NOT_FOUND,
        ),
        Err(e) => accounts_error(&st, e),
    }
}

async fn revoke_confirm(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(uid): Path<String>,
    headers: HeaderMap,
) -> Response {
    let here = format!("/account/computers/{}/revoke", ui::url_encode(&uid));
    let me = match signed_in(&st, &si, &headers, &here).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let found = match own_live_runner(&st, me.live.account.uid, &uid).await {
        Ok(f) => f,
        Err(e) => return accounts_error(&st, e),
    };
    let Some((r, _)) = found else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_REVOKE_COMPUTER,
            "/account/computers",
            s::COMPUTER_NOT_FOUND,
        );
    };
    let body = format!(
        "<p>{}</p>\n{}",
        esc(&s::revoke_question(&r.name)),
        confirm_form(
            &here,
            &me.csrf,
            "",
            "",
            s::REVOKE_SUBMIT,
            true,
            "/account/computers"
        )
    );
    me.page(
        StatusCode::OK,
        s::T_REVOKE_COMPUTER,
        "/account/computers",
        &body,
    )
}

async fn revoke(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(uid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, _) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let here = "/account/computers";
    let Ok(uid) = Uuid::parse_str(&uid) else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_REVOKE_COMPUTER,
            here,
            s::COMPUTER_NOT_FOUND,
        );
    };
    let rid = request_id_of(&headers);
    let done = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        accounts::revoke_runner(&st.db, &mut tx, &ctx, me.actor(), me.live.account.uid, uid)
            .await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(())
    };
    match done.await {
        Ok(()) => redirect("/account/computers?done=revoked", vec![]),
        Err(accounts::Error::NotFound(_)) => me.error(
            StatusCode::NOT_FOUND,
            s::T_REVOKE_COMPUTER,
            here,
            s::COMPUTER_NOT_FOUND,
        ),
        Err(e) => accounts_error(&st, e),
    }
}

// ── /account/sessions ────────────────────────────────────────────────

async fn sessions(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, "/account/sessions").await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let q = query_map(q);
    let ended = match q.get("done").map(String::as_str) {
        Some("others") => Some(s::SESS_ENDED.to_string()),
        _ => None,
    };
    let rows = sqlx::query(&st.db.s(
        "SELECT created_at, last_seen_at, user_agent, (id_hash = $2) AS this
         FROM @@.sessions
         WHERE account_uid = $1 AND expires_at > clock_timestamp()
           AND last_seen_at > clock_timestamp() - make_interval(secs => $3)
         ORDER BY (id_hash = $2) DESC, last_seen_at DESC",
    ))
    .bind(me.live.account.uid)
    .bind(&me.id_hash[..])
    .bind(si.session_idle.as_secs_f64())
    .fetch_all(&st.db.pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return unavailable(&st, e),
    };
    let mut body = notice(ended.as_deref());
    body.push_str(&format!(
        "<p>{}</p>\n<ul class=\"items\">\n",
        esc(s::SESS_INTRO)
    ));
    let mut others = 0;
    for row in &rows {
        let get = || -> Result<_, sqlx::Error> {
            Ok((
                row.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")?,
                row.try_get::<chrono::DateTime<chrono::Utc>, _>("last_seen_at")?,
                row.try_get::<String, _>("user_agent")?,
                row.try_get::<bool, _>("this")?,
            ))
        };
        let (created, seen, ua, this) = match get() {
            Ok(v) => v,
            Err(e) => return unavailable(&st, e),
        };
        if !this {
            others += 1;
        }
        let ua = if ua.trim().is_empty() {
            s::SESS_UNKNOWN_UA.to_string()
        } else {
            ua
        };
        body.push_str(&format!(
            "<li><div class=\"item-head\"><strong>{}</strong>{}</div><dl class=\"facts\"><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl></li>\n",
            esc(&ua),
            if this { tag(s::SESS_THIS, false) } else { String::new() },
            esc(s::SESS_STARTED),
            ui::time(&created),
            esc(s::SESS_LAST_SEEN),
            ui::time(&seen),
        ));
    }
    body.push_str("</ul>\n");
    if others > 0 {
        body.push_str(&format!(
            "<form method=\"post\" action=\"/account/sessions/others\">{}<button type=\"submit\">{}</button></form>",
            ui::csrf_field(&me.csrf),
            esc(s::SESS_END_OTHERS)
        ));
    }
    me.page(StatusCode::OK, s::T_SESSIONS, "/account/sessions", &body)
}

async fn end_others(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, _) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let rid = request_id_of(&headers);
    let done = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        // Every other session row goes; only the live ones count as signed out.
        let n: i64 = sqlx::query_scalar(&st.db.s("WITH d AS (
               DELETE FROM @@.sessions WHERE account_uid = $1 AND id_hash <> $2
               RETURNING expires_at, last_seen_at
             )
             SELECT count(*) FROM d
             WHERE expires_at > $3 AND last_seen_at > $3 - make_interval(secs => $4)"))
        .bind(me.live.account.uid)
        .bind(&me.id_hash[..])
        .bind(ctx.now)
        .bind(si.session_idle.as_secs_f64())
        .fetch_one(&mut *tx)
        .await?;
        accounts::audit(
            &st.db,
            &mut tx,
            &ctx,
            me.actor(),
            "session.end_others",
            &format!("account:{}", me.live.account.uid),
            json!({ "sessions_ended": n }),
        )
        .await?;
        tx.commit().await?;
        Ok::<_, accounts::Error>(n)
    };
    match done.await {
        Ok(_) => redirect("/account/sessions?done=others", vec![]),
        Err(e) => accounts_error(&st, e),
    }
}

// ── /admin/accounts ──────────────────────────────────────────────────

const ADMIN_HERE: &str = "/admin/accounts";

#[allow(clippy::result_large_err)] // the Err is the page to answer with
/// An active admin (not suspended), else the 403 page.
fn require_admin(me: &Signed) -> Result<(), Response> {
    if me.live.account.is_admin() && !me.live.suspended {
        Ok(())
    } else {
        Err(me.error(
            StatusCode::FORBIDDEN,
            s::T_NOT_ALLOWED,
            ADMIN_HERE,
            s::ADMIN_ONLY,
        ))
    }
}

async fn admin_list(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, ADMIN_HERE).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(&me) {
        return r;
    }
    let q = query_map(q);
    let after = q.get("after").and_then(|a| Uuid::parse_str(a).ok());
    let done = match q.get("done").map(String::as_str) {
        Some("suspended") => Some(s::DONE_SUSPENDED),
        Some("lifted") => Some(s::DONE_LIFTED),
        Some("revoked") => Some(s::DONE_ACC_REVOKED),
        _ => None,
    };
    let list = async {
        let mut c = st.db.pool.acquire().await?;
        let now = crate::clock::db_now(&mut c).await?;
        let l = accounts::list_accounts(&st.db, &mut c, after, ADMIN_PAGE + 1).await?;
        Ok::<_, accounts::Error>((now, l))
    };
    let (now, mut list) = match list.await {
        Ok(l) => l,
        Err(e) => return accounts_error(&st, e),
    };
    let more = list.len() as i64 > ADMIN_PAGE;
    list.truncate(ADMIN_PAGE as usize);
    let mut body = notice(done);
    if list.is_empty() {
        body.push_str(&format!("<p class=\"muted\">{}</p>\n", esc(s::ADM_NONE)));
    }
    body.push_str("<ul class=\"items\">\n");
    for (a, live) in &list {
        let suspended = a.suspended_until.is_some_and(|u| u > now);
        let (state, bad) = state_text(a, suspended);
        let state = if bad {
            format!("<span class=\"tag bad\">{state}</span>")
        } else {
            tag(s::ACTIVE, false)
        };
        let mut actions = String::new();
        if a.revoked_at.is_none() {
            actions.push_str("<div class=\"actions\">");
            actions.push_str(&format!(
                "<a href=\"/admin/accounts/{}/suspend\">{}</a>",
                a.uid,
                esc(s::ADM_SUSPEND)
            ));
            if suspended {
                actions.push_str(&format!(
                    "<a href=\"/admin/accounts/{}/lift\">{}</a>",
                    a.uid,
                    esc(s::ADM_LIFT)
                ));
            }
            actions.push_str(&format!(
                "<a href=\"/admin/accounts/{}/revoke\">{}</a></div>",
                a.uid,
                esc(s::ADM_REVOKE)
            ));
        }
        body.push_str(&format!(
            "<li><div class=\"item-head\"><strong>{}</strong>{}{state}</div><dl class=\"facts\"><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>{actions}</li>\n",
            esc(&a.nickname),
            tag(&a.role, false),
            esc(s::ADM_EMAIL),
            esc(&mask_email(&a.email)),
            esc(s::ADM_RUNNERS),
            live,
            esc(s::ACC_SINCE),
            ui::time(&a.created_at),
        ));
    }
    body.push_str("</ul>\n<p class=\"actions\">");
    if after.is_some() {
        body.push_str(&format!(
            "<a href=\"/admin/accounts\">{}</a>",
            esc(s::ADM_FIRST)
        ));
    }
    if more {
        if let Some((last, _)) = list.last() {
            body.push_str(&format!(
                "<a href=\"/admin/accounts?after={}\">{}</a>",
                last.uid,
                esc(s::ADM_NEXT)
            ));
        }
    }
    body.push_str("</p>");
    me.page(StatusCode::OK, s::T_ADMIN, ADMIN_HERE, &body)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdminAction {
    Suspend,
    Lift,
    Revoke,
}

impl AdminAction {
    fn parse(s: &str) -> Option<AdminAction> {
        match s {
            "suspend" => Some(AdminAction::Suspend),
            "lift" => Some(AdminAction::Lift),
            "revoke" => Some(AdminAction::Revoke),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
            AdminAction::Suspend => s::T_SUSPEND,
            AdminAction::Lift => s::T_LIFT,
            AdminAction::Revoke => s::T_REVOKE_ACCOUNT,
        }
    }
}

async fn load_account(st: &AppState, uid: Uuid) -> Result<Option<Account>, sqlx::Error> {
    let row = sqlx::query(&st.db.s(&format!(
        "SELECT {} FROM @@.accounts a WHERE a.uid = $1",
        account_cols("a")
    )))
    .bind(uid)
    .fetch_optional(&st.db.pool)
    .await?;
    row.as_ref().map(account_from).transpose()
}

async fn admin_confirm(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path((uid, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let here = format!(
        "/admin/accounts/{}/{}",
        ui::url_encode(&uid),
        ui::url_encode(&action)
    );
    let me = match signed_in(&st, &si, &headers, &here).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(&me) {
        return r;
    }
    let (Some(act), Ok(uid)) = (AdminAction::parse(&action), Uuid::parse_str(&uid)) else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_NOT_FOUND,
            ADMIN_HERE,
            s::ACCOUNT_NOT_FOUND,
        );
    };
    let a = match load_account(&st, uid).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            return me.error(
                StatusCode::NOT_FOUND,
                act.title(),
                ADMIN_HERE,
                s::ACCOUNT_NOT_FOUND,
            )
        }
        Err(e) => return unavailable(&st, e),
    };
    if a.revoked_at.is_some() {
        return me.error(
            StatusCode::CONFLICT,
            act.title(),
            ADMIN_HERE,
            s::ALREADY_REVOKED,
        );
    }
    let reason_field = |label: &str, required: bool| {
        format!(
            "<label>{} <textarea name=\"reason\" rows=\"3\" maxlength=\"500\"{}></textarea></label>",
            esc(label),
            if required { " required" } else { "" }
        )
    };
    let (question, inner, submit, danger) = match act {
        AdminAction::Suspend => {
            let mut opts = String::new();
            for (h, label) in s::SUSPEND_HOURS {
                opts.push_str(&format!(
                    "<option value=\"{h}\"{}>{}</option>",
                    if h == 24 { " selected" } else { "" },
                    esc(label)
                ));
            }
            (
                s::suspend_question(&a.nickname),
                format!(
                    "<label>{} <select name=\"hours\">{opts}</select></label>{}",
                    esc(s::SUSPEND_FOR),
                    reason_field(s::SUSPEND_REASON, true)
                ),
                s::SUSPEND_SUBMIT,
                true,
            )
        }
        AdminAction::Lift => (
            s::lift_question(&a.nickname),
            reason_field(s::REASON_OPTIONAL, false),
            s::LIFT_SUBMIT,
            false,
        ),
        AdminAction::Revoke => (
            s::revoke_account_question(&a.nickname),
            reason_field(s::REASON_OPTIONAL, false),
            s::REVOKE_ACCOUNT_SUBMIT,
            true,
        ),
    };
    let body = format!(
        "<p>{}</p>\n{}",
        esc(&question),
        confirm_form(&here, &me.csrf, "", &inner, submit, danger, ADMIN_HERE)
    );
    me.page(StatusCode::OK, act.title(), ADMIN_HERE, &body)
}

async fn admin_act(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path((uid, action)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(&me) {
        return r;
    }
    let (Some(act), Ok(uid)) = (AdminAction::parse(&action), Uuid::parse_str(&uid)) else {
        return me.error(
            StatusCode::NOT_FOUND,
            s::T_NOT_FOUND,
            ADMIN_HERE,
            s::ACCOUNT_NOT_FOUND,
        );
    };
    let reason = form
        .get("reason")
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());
    if reason
        .as_ref()
        .is_some_and(|r| r.chars().count() > crate::api::REASON_MAX)
        || (act == AdminAction::Suspend && reason.is_none())
    {
        return me.error(
            StatusCode::BAD_REQUEST,
            act.title(),
            ADMIN_HERE,
            s::REASON_REQUIRED,
        );
    }
    let hours = form.get("hours").and_then(|h| h.parse::<u32>().ok());
    if act == AdminAction::Suspend
        && !hours.is_some_and(|h| s::SUSPEND_HOURS.iter().any(|(x, _)| *x == h))
    {
        return me.error(
            StatusCode::BAD_REQUEST,
            act.title(),
            ADMIN_HERE,
            s::SUSPEND_BAD_LENGTH,
        );
    }
    let rid = request_id_of(&headers);
    let actor = me.actor();
    let done = async {
        let (mut tx, ctx) = begin(&st, &rid).await?;
        match act {
            AdminAction::Suspend => {
                let until = ctx.now + Duration::hours(i64::from(hours.unwrap_or(24)));
                accounts::suspend(
                    &st.db,
                    &mut tx,
                    &ctx,
                    actor,
                    uid,
                    until,
                    reason.as_deref().unwrap_or(""),
                )
                .await?;
            }
            AdminAction::Lift => {
                accounts::lift(&st.db, &mut tx, &ctx, actor, uid, reason.as_deref()).await?;
            }
            AdminAction::Revoke => {
                accounts::revoke_account(&st.db, &mut tx, &ctx, actor, uid, reason.as_deref())
                    .await?;
            }
        }
        tx.commit().await?;
        Ok::<_, accounts::Error>(())
    };
    match done.await {
        Ok(()) => redirect(
            match act {
                AdminAction::Suspend => "/admin/accounts?done=suspended",
                AdminAction::Lift => "/admin/accounts?done=lifted",
                AdminAction::Revoke => "/admin/accounts?done=revoked",
            },
            vec![],
        ),
        Err(accounts::Error::Conflict(m)) => {
            me.error(StatusCode::CONFLICT, act.title(), ADMIN_HERE, &m)
        }
        Err(accounts::Error::Forbidden(_)) => me.error(
            StatusCode::FORBIDDEN,
            s::T_NOT_ALLOWED,
            ADMIN_HERE,
            s::ADMIN_ONLY,
        ),
        Err(accounts::Error::NotFound(_)) => me.error(
            StatusCode::NOT_FOUND,
            act.title(),
            ADMIN_HERE,
            s::ACCOUNT_NOT_FOUND,
        ),
        Err(e) => accounts_error(&st, e),
    }
}

// ── /approvals (stage M3g) ───────────────────────────────────────────

/// The board caller of a signed-in browser (a person: no runner).
pub(crate) fn person(me: &Signed, headers: &HeaderMap) -> crate::auth::Caller {
    crate::auth::Caller {
        account: me.live.account.clone(),
        runner: None,
        token_prefix: None,
        request_id: request_id_of(headers),
        via_mcp: false,
        sessions_possible: true,
    }
}

/// A board refusal as a page (its status and message, escaped).
fn board_refusal(me: &Signed, e: crate::board::BoardError) -> Response {
    let (status, body) = e.answer();
    let msg = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
        .unwrap_or_default();
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    me.error(status, s::T_APPROVALS, "/approvals", &msg)
}

/// An RFC 3339 time from a view as the page shows times.
pub(crate) fn view_time(v: &serde_json::Value) -> String {
    v.as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| ui::time(&t.with_timezone(&chrono::Utc)))
        .unwrap_or_default()
}

/// One request as a card: every field escaped; the action in a `<pre>` block, never a link.
fn approval_card(a: &serde_json::Value, csrf: &str) -> String {
    let txt = |k: &str| a.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let id = a.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
    let seq = a.get("task").and_then(|x| x.as_i64()).unwrap_or(0);
    let risk = txt("risk");
    let by = a.get("requestedBy").cloned().unwrap_or_default();
    let who = format!(
        "{} ({})",
        by.get("name").and_then(|x| x.as_str()).unwrap_or(""),
        by.get("runnerName").and_then(|x| x.as_str()).unwrap_or("")
    );
    format!(
        "<section class=\"card\" id=\"approval-{id}\"><h2>#{seq} {title}</h2>\n<dl class=\"facts\">\n<dt>{l_team}</dt><dd>{team}</dd>\n<dt>{l_runner}</dt><dd>{who}</dd>\n<dt>{l_tool}</dt><dd><code>{tool}</code></dd>\n<dt>{l_rule}</dt><dd><code>{rule}</code></dd>\n<dt>{l_risk}</dt><dd>{risk}</dd>\n<dt>{l_req}</dt><dd>{req}</dd>\n<dt>{l_exp}</dt><dd>{exp}</dd>\n</dl>\n<p class=\"muted\">{l_action}. {data}</p>\n<pre class=\"action\">{summary}</pre>\n<form method=\"post\" action=\"/approvals/{id}/decide\">{csrf}<label>{l_reason} <input type=\"text\" name=\"reason\" maxlength=\"500\"></label> <button type=\"submit\" name=\"decision\" value=\"approve\">{approve}</button> <button type=\"submit\" name=\"decision\" value=\"deny\" class=\"plain\">{deny}</button></form></section>\n",
        title = esc(&txt("taskTitle")),
        l_team = esc(s::AP_TEAM),
        team = esc(&txt("team")),
        l_runner = esc(s::AP_RUNNER),
        who = esc(&who),
        l_tool = esc(s::AP_TOOL),
        tool = esc(&txt("tool")),
        l_rule = esc(s::AP_RULE),
        rule = esc(&txt("rule")),
        l_risk = esc(s::AP_RISK),
        risk = tag(&risk, risk == "high"),
        l_req = esc(s::AP_REQUESTED),
        req = view_time(&a["requestedAt"]),
        l_exp = esc(s::AP_EXPIRES),
        exp = view_time(&a["expiresAt"]),
        l_action = esc(s::AP_ACTION),
        data = esc(s::APPROVALS_DATA),
        summary = esc(&txt("summary")),
        csrf = ui::csrf_field(csrf),
        l_reason = esc(s::AP_REASON),
        approve = esc(s::BTN_APPROVE),
        deny = esc(s::BTN_DENY),
    )
}

async fn approvals(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    RawQuery(q): RawQuery,
    headers: HeaderMap,
) -> Response {
    let me = match signed_in(&st, &si, &headers, "/approvals").await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = me.active(s::T_APPROVALS, "/approvals") {
        return r;
    }
    let q = query_map(q);
    let after = q
        .get("after")
        .and_then(|a| a.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let v = match crate::board::waiting_for_person(&st, &person(&me, &headers), after).await {
        Ok(v) => v,
        Err(e) => return board_refusal(&me, e),
    };
    let done = match q.get("done").map(String::as_str) {
        Some("approved") => Some(s::APPROVALS_APPROVED),
        Some("denied") => Some(s::APPROVALS_DENIED),
        _ => None,
    };
    let mut body = notice(done);
    body.push_str(&format!("<p>{}</p>\n", esc(s::APPROVALS_INTRO)));
    let list = v
        .get("approvals")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        body.push_str(&format!(
            "<p class=\"muted\">{}</p>\n",
            esc(s::APPROVALS_NONE)
        ));
    }
    for a in &list {
        body.push_str(&approval_card(a, &me.csrf));
    }
    if let Some(next) = v.get("next").and_then(|n| n.as_i64()) {
        body.push_str(&format!(
            "<p><a href=\"/approvals?after={next}\">{}</a></p>\n",
            esc(s::APPROVALS_MORE)
        ));
    }
    me.page(StatusCode::OK, s::T_APPROVALS, "/approvals", &body)
}

async fn approval_decide(
    State(st): State<AppState>,
    Extension(si): Extension<Arc<SignIn>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (me, form) = match posted(&st, &si, &headers, &body).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Err(r) = me.active(s::T_APPROVALS, "/approvals") {
        return r;
    }
    let decided = async {
        let id = id.parse::<i64>().ok().filter(|n| *n >= 1).ok_or_else(|| {
            crate::board::BoardError::invalid("approval id must be a positive integer")
        })?;
        let approve =
            crate::board::parse_decision(form.get("decision").map(String::as_str).unwrap_or(""))?;
        let reason = crate::approvals::check_reason(form.get("reason").map(String::as_str))
            .map_err(crate::board::BoardError::invalid)?;
        crate::board::decide_as_person(&st, &person(&me, &headers), id, approve, reason).await?;
        Ok::<_, crate::board::BoardError>(approve)
    };
    match decided.await {
        Ok(true) => redirect("/approvals?done=approved", vec![]),
        Ok(false) => redirect("/approvals?done=denied", vec![]),
        Err(e) => board_refusal(&me, e),
    }
}
