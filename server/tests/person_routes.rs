//! With browser sign-in configured, a runner's token cannot mint or manage other credentials or
//! act as an admin: adding a runner, rotating or revoking a runner other than its own, and
//! every `/v1/admin` route (reads included) are kept for a person's session; a token gets 403
//! `person_required` and nothing is written. A token still rotates and revokes its own runner
//! (`cosmea logout`). The behaviour without sign-in is pinned in `tests/accounts.rs`.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::http::StatusCode;
use serde_json::{json, Value};
use support::*;
use uuid::Uuid;

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {tok}"))]
}

/// What the account pages' scripts send: the session cookie, its CSRF token, this origin.
fn person(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

/// Rows a refused call must not add: runners, live tokens and audit records.
async fn written(t: &T) -> (i64, i64, i64) {
    (
        count(&t.db, "SELECT count(*) FROM @@.runners").await,
        count(&t.db, "SELECT count(*) FROM @@.access_tokens").await,
        count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
    )
}

fn refused(r: &Res) -> String {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let v = r.json();
    assert_eq!(v["error"], "person_required", "{}", r.body);
    v["message"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_token_cannot_add_a_runner_and_nothing_is_written() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let a = account(&t.db, "adder", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    let before = written(&t).await;
    let body = Some(json!({ "name": "spare" }).to_string());
    let r = send(&t.app, "POST", "/v1/me/runners", &bearer(&tok), body).await;
    let m = refused(&r);
    assert!(
        m.contains("cosmea login") && m.contains("/account/computers"),
        "{m}"
    );
    assert_eq!(written(&t).await, before);
    // The same refusal comes before the body is read.
    let r = send(&t.app, "POST", "/v1/me/runners", &bearer(&tok), None).await;
    refused(&r);
    // Listing stays open to the token.
    let r = send(&t.app, "GET", "/v1/me/runners", &bearer(&tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn a_token_rotates_and_revokes_its_own_runner() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let a = account(&t.db, "self", false).await;
    let (own, tok) = runner(&t.db, &a, "laptop").await;
    let path = format!("/v1/me/runners/{own}/token");
    let r = send(&t.app, "POST", &path, &bearer(&tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fresh = r.json()["token"].as_str().unwrap().to_string();
    let r = send(&t.app, "GET", "/v1/me", &bearer(&tok), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let path = format!("/v1/me/runners/{own}");
    let r = send(&t.app, "DELETE", &path, &bearer(&fresh), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = send(&t.app, "GET", "/v1/me", &bearer(&fresh), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_is_refused_on_another_runner_and_learns_nothing_of_its_id() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let a = account(&t.db, "owner", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    let (sibling, sibling_tok) = runner(&t.db, &a, "desk").await;
    let b = account(&t.db, "stranger", false).await;
    let (foreign, _) = runner(&t.db, &b, "theirs").await;
    let before = written(&t).await;
    let mut answers: Vec<(String, u16, Value)> = Vec::new();
    for uid in [sibling, foreign, Uuid::now_v7()] {
        for (method, path) in [
            ("POST", format!("/v1/me/runners/{uid}/token")),
            ("DELETE", format!("/v1/me/runners/{uid}")),
        ] {
            let r = send(&t.app, method, &path, &bearer(&tok), None).await;
            let m = refused(&r);
            assert!(m.contains("/account/computers"), "{m}");
            answers.push((method.to_string(), r.status.as_u16(), r.json()));
        }
    }
    // A sibling, another account's runner and an unknown id get the same answer.
    for (method, status, body) in &answers {
        let first = answers.iter().find(|(m, _, _)| m == method).unwrap();
        assert_eq!((status, body), (&first.1, &first.2), "{method}");
    }
    assert_eq!(written(&t).await, before);
    let r = send(&t.app, "GET", "/v1/me", &bearer(&sibling_tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn a_session_adds_rotates_and_revokes_runners() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let a = account(&t.db, "browser", false).await;
    let (other, other_tok) = runner(&t.db, &a, "laptop").await;
    let cookie = session(&t.db, &a, "person-routes").await;
    let h = person(&cookie);
    let body = Some(json!({ "name": "spare" }).to_string());
    let r = send(&t.app, "POST", "/v1/me/runners", &h, body).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let path = format!("/v1/me/runners/{other}/token");
    let r = send(&t.app, "POST", &path, &h, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = send(&t.app, "GET", "/v1/me", &bearer(&other_tok), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let path = format!("/v1/me/runners/{other}");
    let r = send(&t.app, "DELETE", &path, &h, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let actions: Vec<String> = audit(&t.db).await.into_iter().map(|(a, _)| a).collect();
    for want in ["runner.create", "token.rotate", "runner.revoke"] {
        assert!(actions.iter().any(|a| a == want), "{want}: {actions:?}");
    }
}

/// Every admin route, reads included, with a body each accepts.
fn admin_routes(target: Uuid) -> Vec<(&'static str, String, Option<String>)> {
    vec![
        ("GET", "/v1/admin/accounts".to_string(), None),
        (
            "POST",
            format!("/v1/admin/accounts/{target}/suspend"),
            Some(json!({ "until": "2999-01-01T00:00:00Z", "reason": "test" }).to_string()),
        ),
        ("POST", format!("/v1/admin/accounts/{target}/lift"), None),
        (
            "POST",
            format!("/v1/admin/accounts/{target}/budget"),
            Some(json!({ "dailyMaxTokens": 5000 }).to_string()),
        ),
        ("POST", format!("/v1/admin/accounts/{target}/revoke"), None),
    ]
}

#[tokio::test]
async fn an_admins_token_is_refused_on_every_admin_route() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let admin = account(&t.db, "root", true).await;
    let (_, tok) = runner(&t.db, &admin, "ops").await;
    let member = account(&t.db, "member", false).await;
    let before = written(&t).await;
    for (method, path, body) in admin_routes(member.uid) {
        let mut h = bearer(&tok);
        h.push(("content-type", "application/json".into()));
        let r = send(&t.app, method, &path, &h, body).await;
        let m = refused(&r);
        assert!(m.contains("/admin/accounts"), "{method} {path}: {m}");
    }
    assert_eq!(written(&t).await, before);
    let untouched = count(
        &t.db,
        "SELECT count(*) FROM @@.accounts WHERE suspended_until IS NULL AND revoked_at IS NULL",
    )
    .await;
    assert_eq!(untouched, 2);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.account_budgets").await,
        0
    );
}

#[tokio::test]
async fn an_admins_session_is_accepted_and_a_members_session_is_admin_only() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_person", "").await;
    let admin = account(&t.db, "root", true).await;
    let member = account(&t.db, "member", false).await;
    let other = account(&t.db, "other", false).await;
    let member_cookie = session(&t.db, &member, "person-routes").await;
    let before = written(&t).await;
    for (method, path, body) in admin_routes(other.uid) {
        let r = send(&t.app, method, &path, &person(&member_cookie), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(r.json()["error"], "admin only", "{method} {path}");
    }
    assert_eq!(written(&t).await, before);
    let admin_cookie = session(&t.db, &admin, "person-routes").await;
    for (method, path, body) in admin_routes(other.uid) {
        let r = send(&t.app, method, &path, &person(&admin_cookie), body).await;
        assert_eq!(r.status, StatusCode::OK, "{method} {path}: {}", r.body);
    }
    let actions: Vec<String> = audit(&t.db).await.into_iter().map(|(a, _)| a).collect();
    for want in [
        "account.suspend",
        "account.lift",
        "account.budget",
        "account.revoke",
    ] {
        assert!(actions.iter().any(|a| a == want), "{want}: {actions:?}");
    }
}
