//! Accounts, runners and tokens against a real PostgreSQL (stage M1c part 1). Gated like
//! `pg.rs`: they run only when `BBARIT_TEST_PG_URL` points at a throwaway server, and
//! `BBARIT_TEST_PG_REQUIRED=1` turns a missing URL into a failure. Every test migrates a fresh
//! schema of its own and leaves it in the throwaway server.

mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{router, AppState, Limits, Readiness};
use barycenter::migrate;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::Connection;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;

fn pg_url() -> Option<String> {
    let url = std::env::var("BBARIT_TEST_PG_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if url.is_none() {
        let required = std::env::var("BBARIT_TEST_PG_REQUIRED").is_ok_and(|v| v.trim() == "1");
        assert!(
            !required,
            "BBARIT_TEST_PG_REQUIRED=1 but BBARIT_TEST_PG_URL is not set"
        );
        eprintln!("skipped: set BBARIT_TEST_PG_URL to run the Barycenter PostgreSQL tests");
    }
    url
}

fn db_on(url: &str, schema: &str, mode: Mode) -> Db {
    db_with(url, schema, mode, &[])
}

fn db_with(url: &str, schema: &str, mode: Mode, extra: &[(&str, &str)]) -> Db {
    let mut env: HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL", url.to_string()),
        ("BARYCENTER_SCHEMA", schema.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    for (k, v) in extra {
        env.insert(k.to_string(), v.to_string());
    }
    Db::connect_lazy(&Config::from_sources(&env, None, None).unwrap(), mode)
}

/// A migrated fresh schema and the app serving it.
struct Server {
    db: Arc<Db>,
    app: Router,
    /// Removes the test's schema when the test ends.
    _schema: support::SchemaGuard,
}

async fn server(url: &str) -> Server {
    server_with(url, &[]).await
}

async fn server_with(url: &str, extra: &[(&str, &str)]) -> Server {
    let schema_guard = support::fresh_schema(url, "bc_acct");
    let schema = schema_guard.name.clone();
    let mdb = db_on(url, &schema, Mode::Migrate);
    migrate::apply(&mdb).await.unwrap();
    mdb.pool.close().await;
    let db = Arc::new(db_with(url, &schema, Mode::Serve, extra));
    let app = router(
        AppState {
            db: db.clone(),
            ready: Arc::new(Readiness::new(true)),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 64 * 1024,
        },
    );
    Server {
        db,
        app,
        _schema: schema_guard,
    }
}

/// What `barycenter account create` does: an account and one runner; returns the token text.
async fn make_account(db: &Db, nickname: &str, admin: bool) -> (Uuid, Uuid, String) {
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, format!("cli-{}", Uuid::new_v4()))
        .await
        .unwrap();
    let email = format!("{}@example.com", nickname.to_lowercase());
    let a = accounts::create_account(
        db,
        &mut tx,
        &ctx,
        Actor::default(),
        &email,
        nickname,
        accounts::PROVIDER_LOCAL_CLI,
        &email,
        admin,
    )
    .await
    .unwrap();
    let (r, t) = accounts::create_runner(db, &mut tx, &ctx, Actor::default(), a.uid, "laptop")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (a.uid, r.uid, t.expose().to_string())
}

struct Reply {
    status: StatusCode,
    request_id: String,
    no_store: bool,
    body: Value,
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let request_id = res
        .headers()
        .get("x-request-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let no_store = res
        .headers()
        .get("cache-control")
        .is_some_and(|v| v == "no-store");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        request_id,
        no_store,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn get(app: &Router, path: &str, token: &str) -> Reply {
    send(app, "GET", path, Some(token), None).await
}

async fn live_tokens(db: &Db, runner: Uuid) -> i64 {
    sqlx::query_scalar(
        &db.s("SELECT count(*) FROM @@.access_tokens WHERE runner_uid = $1 AND revoked_at IS NULL"),
    )
    .bind(runner)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// action, target, actor account, actor runner, request id, detail, at.
type AuditRow = (
    String,
    String,
    Option<Uuid>,
    Option<Uuid>,
    String,
    Value,
    OffsetDateTime,
);

const UNAUTHORIZED: fn() -> Value = || json!({ "error": "unauthorized" });

#[tokio::test]
async fn a_new_account_token_works_on_me() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (account, runner, token) = make_account(&s.db, "Someone", false).await;
    let r = get(&s.app, "/v1/me", &token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["account"]["uid"], account.to_string());
    assert_eq!(r.body["account"]["nickname"], "Someone");
    assert_eq!(r.body["account"]["role"], "member");
    assert_eq!(r.body["account"]["email"], "someone@example.com");
    assert_eq!(r.body["account"]["suspendedUntil"], Value::Null);
    assert_eq!(r.body["runner"]["uid"], runner.to_string());
    assert_eq!(r.body["runner"]["name"], "laptop");
    assert_eq!(r.body["runner"]["tokenPrefix"], &token[7..15]);
    // Only the hash is stored: the token text is nowhere in the table.
    let stored: Vec<(Vec<u8>, String)> =
        sqlx::query_as(&s.db.s("SELECT token_hash, prefix FROM @@.access_tokens"))
            .fetch_all(&s.db.pool)
            .await
            .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].0, barycenter::token::hash(&token).to_vec());
    assert_eq!(stored[0].1, &token[7..15]);
    // A token one character off is refused with the same body as no token at all.
    let mut other = token.clone();
    other.pop();
    other.push(if token.ends_with('a') { 'b' } else { 'a' });
    let r = get(&s.app, "/v1/me", &other).await;
    assert_eq!(
        (r.status, r.body),
        (StatusCode::UNAUTHORIZED, UNAUTHORIZED())
    );
    let r = send(&s.app, "GET", "/v1/me", None, None).await;
    assert_eq!(
        (r.status, r.body),
        (StatusCode::UNAUTHORIZED, UNAUTHORIZED())
    );
}

#[tokio::test]
async fn a_revoked_runner_token_is_refused_at_the_next_request() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, runner, token) = make_account(&s.db, "someone", false).await;
    // A second runner to revoke the first from.
    let r = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&token),
        Some(json!({ "name": "desk" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert!(r.no_store);
    let desk = r.body["token"].as_str().unwrap().to_string();
    assert_eq!(get(&s.app, "/v1/me", &desk).await.status, StatusCode::OK);
    let r = send(
        &s.app,
        "DELETE",
        &format!("/v1/me/runners/{runner}"),
        Some(&desk),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["runner"]["revoked"], true);
    let r = get(&s.app, "/v1/me", &token).await;
    assert_eq!(
        (r.status, r.body),
        (StatusCode::UNAUTHORIZED, UNAUTHORIZED())
    );
    assert_eq!(live_tokens(&s.db, runner).await, 0);
    // Revoking it again changes nothing; rotating a revoked runner is not possible.
    let r = send(
        &s.app,
        "DELETE",
        &format!("/v1/me/runners/{runner}"),
        Some(&desk),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/me/runners/{runner}/token"),
        Some(&desk),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // The list shows both runners with prefixes and states, never a hash or a token.
    let r = get(&s.app, "/v1/me/runners", &desk).await;
    assert_eq!(r.status, StatusCode::OK);
    let list = r.body["runners"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["name"], "laptop");
    assert_eq!(list[0]["revoked"], true);
    assert_eq!(list[0]["token"]["revoked"], true);
    assert_eq!(list[0]["token"]["prefix"], &token[7..15]);
    assert_eq!(list[1]["current"], true);
    let text = r.body.to_string();
    assert!(!text.contains("hash") && !text.contains(&desk) && !text.contains(&token));
    // Runner names are unique per account among live runners only.
    let r = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&desk),
        Some(json!({ "name": "DESK" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    let r = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&desk),
        Some(json!({ "name": "laptop" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let r = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&desk),
        Some(json!({ "name": "has space" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

#[tokio::test]
async fn the_operator_can_revoke_a_token_by_its_prefix() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, runner, token) = make_account(&s.db, "someone", false).await;
    let mut c = s.db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "cli-test").await.unwrap();
    let (t, r, _) =
        accounts::revoke_token_by_prefix(&s.db, &mut tx, &ctx, Actor::default(), &token[7..15])
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((t.prefix.as_str(), r.uid), (&token[7..15], runner));
    assert_eq!(
        get(&s.app, "/v1/me", &token).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn an_expired_token_is_refused() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, runner, token) = make_account(&s.db, "someone", false).await;
    let set = |when: &str| {
        s.db.s(&format!("UPDATE @@.access_tokens SET expires_at = clock_timestamp() {when} WHERE runner_uid = $1"))
    };
    sqlx::query(&set("+ interval '1 hour'"))
        .bind(runner)
        .execute(&s.db.pool)
        .await
        .unwrap();
    assert_eq!(get(&s.app, "/v1/me", &token).await.status, StatusCode::OK);
    sqlx::query(&set("- interval '1 second'"))
        .bind(runner)
        .execute(&s.db.pool)
        .await
        .unwrap();
    let r = get(&s.app, "/v1/me", &token).await;
    assert_eq!(
        (r.status, r.body),
        (StatusCode::UNAUTHORIZED, UNAUTHORIZED())
    );
}

#[tokio::test]
async fn a_suspended_account_gets_403_until_it_is_lifted() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, _, admin) = make_account(&s.db, "admin-one", true).await;
    let (member, _, token) = make_account(&s.db, "member-one", false).await;
    let until =
        barycenter::clock::rfc3339_auto(&(OffsetDateTime::now_utc() + time::Duration::hours(2)));
    let path = format!("/v1/admin/accounts/{member}/suspend");
    let r = send(
        &s.app,
        "POST",
        &path,
        Some(&admin),
        Some(json!({ "until": until, "reason": "testing" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = get(&s.app, "/v1/me", &token).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["error"], "account suspended");
    assert!(r.body["suspendedUntil"].as_str().unwrap().ends_with('Z'));
    // A time in the past is refused.
    let past =
        barycenter::clock::rfc3339_auto(&(OffsetDateTime::now_utc() - time::Duration::hours(1)));
    let r = send(
        &s.app,
        "POST",
        &path,
        Some(&admin),
        Some(json!({ "until": past, "reason": "testing" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{member}/lift"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["account"]["suspendedUntil"], Value::Null);
    assert_eq!(get(&s.app, "/v1/me", &token).await.status, StatusCode::OK);
    // A suspension that has ended no longer blocks.
    sqlx::query(&s.db.s("UPDATE @@.accounts SET suspended_until = clock_timestamp() - interval '1 second' WHERE uid = $1"))
        .bind(member)
        .execute(&s.db.pool)
        .await
        .unwrap();
    assert_eq!(get(&s.app, "/v1/me", &token).await.status, StatusCode::OK);
}

#[tokio::test]
async fn rotating_refuses_the_old_token_and_accepts_the_new() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, runner, old) = make_account(&s.db, "someone", false).await;
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/me/runners/{runner}/token"),
        Some(&old),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.no_store);
    let new = r.body["token"].as_str().unwrap().to_string();
    assert_ne!(new, old);
    assert_eq!(r.body["tokenPrefix"], &new[7..15]);
    assert_eq!(
        get(&s.app, "/v1/me", &old).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(get(&s.app, "/v1/me", &new).await.status, StatusCode::OK);
    assert_eq!(live_tokens(&s.db, runner).await, 1);
    // Another account's runner cannot be rotated: it does not exist for this caller.
    let (_, other_runner, other) = make_account(&s.db, "someone-else", false).await;
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/me/runners/{other_runner}/token"),
        Some(&new),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = send(
        &s.app,
        "DELETE",
        &format!("/v1/me/runners/{other_runner}"),
        Some(&new),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&s.app, "/v1/me", &other).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_rotations_at_once_leave_exactly_one_live_token() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (account, runner, token) = make_account(&s.db, "someone", false).await;
    // A second runner whose token stays valid while `laptop` is rotated.
    let desk = {
        let mut c = s.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "test").await.unwrap();
        let (_, t) =
            accounts::create_runner(&s.db, &mut tx, &ctx, Actor::default(), account, "desk")
                .await
                .unwrap();
        tx.commit().await.unwrap();
        t.expose().to_string()
    };
    let path = format!("/v1/me/runners/{runner}/token");
    let both = at_once(
        &s.app,
        vec![(path.clone(), desk.clone()), (path.clone(), desk.clone())],
    )
    .await;
    let (a, b) = (&both[0], &both[1]);
    assert_eq!(
        (a.status, b.status),
        (StatusCode::OK, StatusCode::OK),
        "{} {}",
        a.body,
        b.body
    );
    assert_eq!(live_tokens(&s.db, runner).await, 1);
    let mut working = 0;
    for r in [a, b] {
        if get(&s.app, "/v1/me", r.body["token"].as_str().unwrap())
            .await
            .status
            == StatusCode::OK
        {
            working += 1;
        }
    }
    assert_eq!(working, 1, "exactly one of the two new tokens works");
    assert_eq!(
        get(&s.app, "/v1/me", &token).await.status,
        StatusCode::UNAUTHORIZED
    );
    // More at once: still one.
    let replies = at_once(&s.app, vec![(path.clone(), desk.clone()); 8]).await;
    assert!(
        replies.iter().all(|r| r.status == StatusCode::OK),
        "every rotation ran"
    );
    assert_eq!(live_tokens(&s.db, runner).await, 1);
    let mut working = 0;
    for r in &replies {
        if get(&s.app, "/v1/me", r.body["token"].as_str().unwrap())
            .await
            .status
            == StatusCode::OK
        {
            working += 1;
        }
    }
    assert_eq!(
        working,
        1,
        "exactly one of {} new tokens works",
        replies.len()
    );
}

/// `POST path` with each `(path, token)` from its own task, all released by one barrier so
/// the requests really overlap (run the test on the multi-threaded runtime).
async fn at_once(app: &Router, requests: Vec<(String, String)>) -> Vec<Reply> {
    let barrier = Arc::new(tokio::sync::Barrier::new(requests.len()));
    let mut handles = Vec::new();
    for (path, token) in requests {
        let (app, barrier) = (app.clone(), barrier.clone());
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            send(&app, "POST", &path, Some(&token), None).await
        }));
    }
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test]
async fn admin_routes_are_for_admins_only() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (admin_uid, _, admin) = make_account(&s.db, "admin-one", true).await;
    let (member_uid, _, member) = make_account(&s.db, "member-one", false).await;
    for (method, path, body) in [
        ("GET", "/v1/admin/accounts".to_string(), None),
        (
            "POST",
            format!("/v1/admin/accounts/{admin_uid}/suspend"),
            Some(json!({ "until": "2999-01-01T00:00:00Z", "reason": "x" })),
        ),
        ("POST", format!("/v1/admin/accounts/{admin_uid}/lift"), None),
        (
            "POST",
            format!("/v1/admin/accounts/{admin_uid}/revoke"),
            None,
        ),
    ] {
        let r = send(&s.app, method, &path, Some(&member), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(r.body["error"], "admin only");
    }
    // The admin sees both accounts, paged, and nobody else's email.
    let r = get(&s.app, "/v1/admin/accounts?limit=1", &admin).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["accounts"].as_array().unwrap().len(), 1);
    let next = r.body["next"].as_str().unwrap().to_string();
    let r2 = get(
        &s.app,
        &format!("/v1/admin/accounts?limit=1&after={next}"),
        &admin,
    )
    .await;
    assert_eq!(r2.body["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(r2.body["next"], Value::Null);
    let all = [&r.body["accounts"][0], &r2.body["accounts"][0]];
    let uids: Vec<&str> = all.iter().map(|a| a["uid"].as_str().unwrap()).collect();
    assert_eq!(uids, vec![admin_uid.to_string(), member_uid.to_string()]);
    let member_row = all
        .iter()
        .find(|a| a["uid"] == member_uid.to_string())
        .unwrap();
    assert!(member_row.get("email").is_none(), "{member_row}");
    assert_eq!(member_row["liveRunners"], 1);
    for bad in [
        "?limit=0",
        "?limit=201",
        "?after=nope",
        "?limit=x",
        "?other=1",
    ] {
        let r = get(&s.app, &format!("/v1/admin/accounts{bad}"), &admin).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.body);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_admin_cannot_be_revoked_or_suspended() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (one_uid, _, one) = make_account(&s.db, "admin-one", true).await;
    let revoke = |uid: Uuid| format!("/v1/admin/accounts/{uid}/revoke");
    let r = send(&s.app, "POST", &revoke(one_uid), Some(&one), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["error"], "cannot revoke the last active admin");
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{one_uid}/suspend"),
        Some(&one),
        Some(json!({ "until": "2999-01-01T00:00:00Z", "reason": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    // With a second admin, one may revoke the other; then the survivor is the last.
    let (two_uid, two_runner, two) = make_account(&s.db, "admin-two", true).await;
    let r = send(
        &s.app,
        "POST",
        &revoke(two_uid),
        Some(&one),
        Some(json!({ "reason": "left the team" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body["account"]["revokedAt"].is_string());
    let r = get(&s.app, "/v1/me", &two).await;
    assert_eq!(
        (r.status, r.body),
        (StatusCode::UNAUTHORIZED, UNAUTHORIZED())
    );
    assert_eq!(
        live_tokens(&s.db, two_runner).await,
        0,
        "the account's tokens were revoked"
    );
    let r = send(&s.app, "POST", &revoke(one_uid), Some(&one), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = send(&s.app, "POST", &revoke(two_uid), Some(&one), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "already revoked");
    let r = send(&s.app, "POST", &revoke(Uuid::now_v7()), Some(&one), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // Two admins revoking each other at once: one wins, the last admin stays.
    let (three_uid, _, three) = make_account(&s.db, "admin-three", true).await;
    let both = at_once(
        &s.app,
        vec![
            (revoke(three_uid), one.clone()),
            (revoke(one_uid), three.clone()),
        ],
    )
    .await;
    let (a, b) = (&both[0], &both[1]);
    let ok = [a.status, b.status]
        .iter()
        .filter(|s| **s == StatusCode::OK)
        .count();
    assert_eq!(ok, 1, "{} / {}", a.body, b.body);
    // The loser was revoked before its token was checked (401) or before its change ran (403
    // on the re-check), or found itself the last active admin (409).
    let loser = if a.status == StatusCode::OK { b } else { a };
    assert!(
        [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::CONFLICT
        ]
        .contains(&loser.status),
        "{} {}",
        loser.status,
        loser.body
    );
    let admins: i64 = sqlx::query_scalar(
        &s.db
            .s("SELECT count(*) FROM @@.accounts WHERE role = 'admin' AND revoked_at IS NULL"),
    )
    .fetch_one(&s.db.pool)
    .await
    .unwrap();
    assert_eq!(admins, 1);
}

#[tokio::test]
async fn every_change_writes_an_audit_row_without_secrets_or_emails() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (admin_uid, admin_runner, admin) = make_account(&s.db, "admin-one", true).await;
    let (member_uid, _, _) = make_account(&s.db, "member-one", false).await;
    let created = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&admin),
        Some(json!({ "name": "desk" })),
    )
    .await;
    let desk_uid = created.body["runner"]["uid"].as_str().unwrap().to_string();
    let desk_token = created.body["token"].as_str().unwrap().to_string();
    let rotated = send(
        &s.app,
        "POST",
        &format!("/v1/me/runners/{desk_uid}/token"),
        Some(&admin),
        None,
    )
    .await;
    let rotated_token = rotated.body["token"].as_str().unwrap().to_string();
    let revoked = send(
        &s.app,
        "DELETE",
        &format!("/v1/me/runners/{desk_uid}"),
        Some(&admin),
        None,
    )
    .await;
    let susp = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{member_uid}/suspend"),
        Some(&admin),
        Some(json!({ "until": "2999-01-01T00:00:00Z", "reason": "testing" })),
    )
    .await;
    let lifted = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{member_uid}/lift"),
        Some(&admin),
        None,
    )
    .await;
    let gone = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{member_uid}/revoke"),
        Some(&admin),
        None,
    )
    .await;
    // A failed change writes nothing.
    let refused = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{admin_uid}/revoke"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let rows: Vec<AuditRow> = sqlx::query_as(&s.db.s(
        "SELECT action, target, actor_account_uid, actor_runner_uid, request_id, detail, at FROM @@.audit_log ORDER BY id",
    ))
    .fetch_all(&s.db.pool)
    .await
    .unwrap();
    let actions: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        actions,
        vec![
            "account.create",
            "runner.create",
            "account.create",
            "runner.create",
            "runner.create",
            "token.rotate",
            "runner.revoke",
            "account.suspend",
            "account.lift",
            "account.revoke",
        ]
    );
    // The CLI rows have no actor; the API rows carry the caller and the response's request id.
    assert!(rows[0].2.is_none() && rows[0].3.is_none() && rows[0].4.starts_with("cli-"));
    for (row, reply) in rows[4..]
        .iter()
        .zip([&created, &rotated, &revoked, &susp, &lifted, &gone])
    {
        assert_eq!(
            reply.status,
            StatusCode::OK.max(reply.status),
            "{}",
            reply.body
        );
        assert_eq!(row.2, Some(admin_uid));
        assert_eq!(row.3, Some(admin_runner));
        assert_eq!(row.4, reply.request_id);
    }
    assert_eq!(rows[5].1, format!("runner:{desk_uid}"));
    assert_eq!(rows[7].1, format!("account:{member_uid}"));
    assert_eq!(rows[7].5["reason"], "testing");
    let all = rows
        .iter()
        .map(|r| r.5.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for secret in [&admin, &desk_token, &rotated_token] {
        assert!(
            !all.contains(secret.as_str()) && !all.contains(&secret[16..]),
            "token text in the audit log"
        );
    }
    assert!(
        !all.contains("@example.com"),
        "an email in the audit log: {all}"
    );
}

#[tokio::test]
async fn last_used_is_written_at_most_once_a_minute() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (account, runner, token) = make_account(&s.db, "someone", false).await;
    let read = || async {
        sqlx::query_as::<
            _,
            (
                Option<OffsetDateTime>,
                Option<OffsetDateTime>,
                Option<OffsetDateTime>,
            ),
        >(&s.db.s(
            "SELECT t.last_used_at, r.last_seen_at, a.last_seen_at FROM @@.access_tokens t
             JOIN @@.runners r ON r.uid = t.runner_uid JOIN @@.accounts a ON a.uid = r.account_uid
             WHERE r.uid = $1 AND a.uid = $2",
        ))
        .bind(runner)
        .bind(account)
        .fetch_one(&s.db.pool)
        .await
        .unwrap()
    };
    assert_eq!(read().await, (None, None, None));
    assert_eq!(get(&s.app, "/v1/me", &token).await.status, StatusCode::OK);
    let first = read().await;
    assert!(first.0.is_some() && first.1.is_some() && first.2.is_some());
    for _ in 0..3 {
        get(&s.app, "/v1/me", &token).await;
    }
    assert_eq!(read().await, first, "no write within the minute");
    sqlx::query(&s.db.s("UPDATE @@.access_tokens SET last_used_at = last_used_at - interval '61 seconds' WHERE runner_uid = $1"))
        .bind(runner)
        .execute(&s.db.pool)
        .await
        .unwrap();
    get(&s.app, "/v1/me", &token).await;
    let later = read().await;
    assert!(later.0.unwrap() > first.0.unwrap() && later.1.unwrap() > first.1.unwrap());
}

#[tokio::test]
async fn nicknames_and_emails_are_unique_case_insensitively() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    make_account(&s.db, "Someone", false).await;
    let mut c = s.db.pool.acquire().await.unwrap();
    let try_create = |nick: &'static str, email: &'static str| {
        let db = s.db.clone();
        async move {
            let mut c = db.pool.acquire().await.unwrap();
            let mut tx = c.begin().await.unwrap();
            let ctx = Ctx::read(&mut tx, "test").await.unwrap();
            accounts::create_account(
                &db,
                &mut tx,
                &ctx,
                Actor::default(),
                email,
                nick,
                "local-cli",
                email,
                false,
            )
            .await
            .map_err(|e| e.operator_message(&db))?;
            tx.commit().await.unwrap();
            Ok::<(), String>(())
        }
    };
    let e = try_create("SOMEONE", "other@example.com")
        .await
        .unwrap_err();
    assert_eq!(e, "this nickname is taken");
    let e = try_create("other", "SomeOne@Example.com")
        .await
        .unwrap_err();
    assert_eq!(e, "an account with this email exists");
    let e = try_create("other", "someone@example.com.")
        .await
        .unwrap_err();
    assert_eq!(
        e, "an account with this email exists",
        "a trailing dot is dropped"
    );
    try_create("dotted", "Dotted@Example.ORG.").await.unwrap();
    let stored: String = sqlx::query_scalar(
        &s.db
            .s("SELECT email FROM @@.accounts WHERE nickname = 'dotted'"),
    )
    .fetch_one(&s.db.pool)
    .await
    .unwrap();
    assert_eq!(stored, "dotted@example.org");
    let e = try_create("kelvin", "\u{212A}elly@example.com")
        .await
        .unwrap_err();
    assert!(e.contains("only ASCII"), "{e}");
    let e = try_create("x", "x@example.com").await.unwrap_err();
    assert!(e.contains("2 to 32"), "{e}");
    // The database refuses a bad nickname even when Rust is bypassed.
    let r = sqlx::query(&s.db.s(
        "INSERT INTO @@.accounts (uid, nickname, email, provider, provider_subject) VALUES ($1, 'has space', 'z@example.com', 'local-cli', 'z@example.com')",
    ))
    .bind(Uuid::now_v7())
    .execute(&mut *c)
    .await;
    assert!(r.is_err());
    let r = sqlx::query(&s.db.s(
        "INSERT INTO @@.accounts (uid, nickname, email, provider, provider_subject) VALUES ($1, 'zed', 'Z@example.com', 'local-cli', 'z')",
    ))
    .bind(Uuid::now_v7())
    .execute(&mut *c)
    .await;
    assert!(r.is_err(), "upper-case email stored");
}

#[tokio::test]
async fn an_admin_cannot_revoke_itself_when_the_other_admins_are_suspended() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (a_uid, _, a) = make_account(&s.db, "admin-a", true).await;
    let (b_uid, _, _) = make_account(&s.db, "admin-b", true).await;
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{b_uid}/suspend"),
        Some(&a),
        Some(json!({ "until": "2999-01-01T00:00:00Z", "reason": "away" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = send(
        &s.app,
        "POST",
        &format!("/v1/admin/accounts/{a_uid}/revoke"),
        Some(&a),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["error"], "cannot revoke the last active admin");
    assert_eq!(get(&s.app, "/v1/me", &a).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_admin_suspended_or_revoked_after_its_token_check_is_refused_inside_the_change() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (a_uid, a_runner, _) = make_account(&s.db, "admin-a", true).await;
    let (b_uid, _, _) = make_account(&s.db, "admin-b", true).await;
    let (m_uid, _, _) = make_account(&s.db, "member-m", false).await;
    // A's token was checked; then B suspended A before A's change started its transaction.
    sqlx::query(&s.db.s(
        "UPDATE @@.accounts SET suspended_until = clock_timestamp() + interval '1 hour' WHERE uid = $1",
    ))
    .bind(a_uid)
    .execute(&s.db.pool)
    .await
    .unwrap();
    let actor = Actor {
        account: Some(a_uid),
        runner: Some(a_runner),
    };
    let until = OffsetDateTime::now_utc() + time::Duration::hours(2);
    for change in ["suspend", "lift", "revoke"] {
        let mut c = s.db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "req-recheck").await.unwrap();
        let r = match change {
            "suspend" => accounts::suspend(&s.db, &mut tx, &ctx, actor, m_uid, until, "x")
                .await
                .map(|_| ()),
            "lift" => accounts::lift(&s.db, &mut tx, &ctx, actor, b_uid, None)
                .await
                .map(|_| ()),
            _ => accounts::revoke_account(&s.db, &mut tx, &ctx, actor, m_uid, None)
                .await
                .map(|_| ()),
        };
        assert!(
            matches!(r, Err(accounts::Error::Forbidden("admin only"))),
            "{change}: {r:?}"
        );
    }
    // Revoked instead of suspended: also refused.
    sqlx::query(&s.db.s(
        "UPDATE @@.accounts SET suspended_until = NULL, revoked_at = clock_timestamp() WHERE uid = $1",
    ))
    .bind(a_uid)
    .execute(&s.db.pool)
    .await
    .unwrap();
    let mut c = s.db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "req-recheck").await.unwrap();
    let r = accounts::revoke_account(&s.db, &mut tx, &ctx, actor, m_uid, None).await;
    assert!(matches!(r, Err(accounts::Error::Forbidden(_))), "{r:?}");
    drop(tx);
    let audit: i64 = sqlx::query_scalar(
        &s.db
            .s("SELECT count(*) FROM @@.audit_log WHERE request_id = 'req-recheck'"),
    )
    .fetch_one(&s.db.pool)
    .await
    .unwrap();
    assert_eq!(audit, 0);
}

#[tokio::test]
async fn an_account_has_at_most_the_configured_number_of_live_runners() {
    let Some(url) = pg_url() else { return };
    let s = server_with(&url, &[("BARYCENTER_MAX_RUNNERS_PER_ACCOUNT", "2")]).await;
    let (_, laptop, token) = make_account(&s.db, "someone", false).await;
    let create = |name: &str, token: &str| {
        let (app, token) = (s.app.clone(), token.to_string());
        let body = json!({ "name": name });
        async move { send(&app, "POST", "/v1/me/runners", Some(&token), Some(body)).await }
    };
    let r = create("desk", &token).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let desk = r.body["token"].as_str().unwrap().to_string();
    let r = create("third", &token).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(
        r.body["error"],
        "an account has at most 2 live runners: revoke one before adding another"
    );
    // A revoked runner frees its place.
    let r = send(
        &s.app,
        "DELETE",
        &format!("/v1/me/runners/{laptop}"),
        Some(&desk),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(create("third", &desk).await.status, StatusCode::CREATED);
    assert_eq!(create("fourth", &desk).await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_version_1_database_migrates_to_the_latest_version_once() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "bc_acct");
    let schema = schema_guard.name.clone();
    let db = db_on(&url, &schema, Mode::Migrate);
    for bad in [0, migrate::SCHEMA_VERSION + 1] {
        let e = migrate::apply_to(&db, bad).await.unwrap_err();
        assert!(e.contains("not between 1 and"), "{e}");
    }
    let v1 = migrate::apply_to(&db, 1).await.unwrap();
    assert_eq!(v1.steps.len(), 1);
    let version: i64 = sqlx::query_scalar(&db.s("SELECT schema_version FROM @@.barycenter_meta"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(version, 1);
    let reg: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(db.s("@@.accounts"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(reg.is_none());
    // `serve` would not be ready on it.
    match migrate::check(&db).await {
        migrate::Check::NotReady { reason } => assert!(reason.contains("older"), "{reason}"),
        other => panic!("{other:?}"),
    }
    let plan = migrate::plan(&db).await.unwrap();
    assert_eq!(plan.from, Some(1));
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![
            2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
            26
        ]
    );
    assert!(plan.board_steps.is_empty());
    assert!(
        plan.render().contains("version 1 -> 26"),
        "{}",
        plan.render()
    );
    let done = migrate::apply(&db).await.unwrap();
    assert_eq!(done.steps.len(), 25);
    let ledger: Vec<i64> =
        sqlx::query_scalar(&db.s("SELECT version FROM @@.barycenter_migrations ORDER BY version"))
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        ledger,
        vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25, 26
        ]
    );
    let version: i64 = sqlx::query_scalar(&db.s("SELECT schema_version FROM @@.barycenter_meta"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(version, migrate::SCHEMA_VERSION);
    // Idempotent: nothing left, nothing changed.
    assert!(migrate::apply(&db).await.unwrap().up_to_date());
    assert!(migrate::plan(&db).await.unwrap().up_to_date());
    assert!(matches!(migrate::check(&db).await, migrate::Check::Ready));
    let types: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT data_type FROM information_schema.columns
         WHERE table_schema = $1 AND table_name IN ('accounts', 'runners', 'access_tokens', 'audit_log')
           AND column_name IN ('created_at', 'last_seen_at', 'last_used_at', 'expires_at', 'revoked_at', 'suspended_until', 'at')",
    )
    .bind(&schema)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(types, vec!["timestamp with time zone".to_string()]);
}

/// Without browser sign-in no session can exist: the account's token is its only credential
/// and keeps the runner and admin routes that a configured sign-in keeps for a person.
#[tokio::test]
async fn without_sign_in_a_token_keeps_the_runner_and_admin_routes() {
    let Some(url) = pg_url() else { return };
    let s = server(&url).await;
    let (_, _, admin) = make_account(&s.db, "keeper", true).await;
    let (member_uid, _, _) = make_account(&s.db, "kept-member", false).await;
    let r = send(
        &s.app,
        "POST",
        "/v1/me/runners",
        Some(&admin),
        Some(json!({ "name": "spare" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let other = r.body["runner"]["uid"].as_str().unwrap().to_string();
    let path = format!("/v1/me/runners/{other}/token");
    let r = send(&s.app, "POST", &path, Some(&admin), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let path = format!("/v1/me/runners/{other}");
    let r = send(&s.app, "DELETE", &path, Some(&admin), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = get(&s.app, "/v1/admin/accounts", &admin).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let path = format!("/v1/admin/accounts/{member_uid}/suspend");
    let body = json!({ "until": "2999-01-01T00:00:00Z", "reason": "x" });
    let r = send(&s.app, "POST", &path, Some(&admin), Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let path = format!("/v1/admin/accounts/{member_uid}/lift");
    let r = send(&s.app, "POST", &path, Some(&admin), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}
