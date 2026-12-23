//! `cosmea login`, `whoami` and `logout` against a real Barycenter served in-process over TCP
//! on loopback, with PostgreSQL. Gated like the server's PostgreSQL tests: it runs only when
//! `BBARIT_TEST_PG_URL` points at a throwaway server (`BBARIT_TEST_PG_REQUIRED=1` turns a
//! missing URL into a failure) and migrates a fresh schema of its own.
//!
//! The person in the browser is played by the test's [`Prompt`]: it receives the address with
//! the code filled in and approves through the server's own pages over HTTP, with a session made
//! by the server's session function (what a GitHub or OpenID Connect sign-in ends with).

#[path = "../../server/tests/support/schema.rs"]
#[allow(dead_code)]
mod schema;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{self, AppState, Limits, Readiness, ServeOptions};
use barycenter::web::SignIn;
use cosmea::credentials::Store;
use cosmea::login::{self, LoggedOut, Prompt};
use cosmea::token_store::{FakeStore, Mode as TokenMode, REFUSED};
use sqlx::Connection;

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
        eprintln!("skipped: set BBARIT_TEST_PG_URL to run the PostgreSQL tests");
    }
    url
}

struct Server {
    origin: String,
    db: Arc<Db>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// Removes the test's schema when the server goes (declared last: dropped last).
    _schema: schema::SchemaGuard,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

/// A migrated fresh schema and Barycenter listening on a loopback port, with sign-in on.
async fn serve(url: &str) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let guard = schema::fresh_schema(url, "bc_cli");
    let env: HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL", url.to_string()),
        ("BARYCENTER_SCHEMA", guard.name.clone()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let toml = format!(
        "public_url = \"{origin}\"\nallowed_email_domains = [\"example.com\"]\nauth_rate_per_minute = 10000\n[github]\nclient_id = \"gh-client\"\nclient_secret = \"not-real-not-real\"\ntoken_url = \"http://127.0.0.1:9/token\"\n"
    );
    let cfg = Config::from_sources(&env, Some(&toml), Some("t.toml")).unwrap();
    let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
    barycenter::migrate::apply(&mdb).await.unwrap();
    mdb.pool.close().await;
    let db = Arc::new(Db::connect_lazy(&cfg, Mode::Serve));
    let ready = Arc::new(Readiness::new(true));
    let app = http::router_with(
        AppState {
            db: db.clone(),
            ready: ready.clone(),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 64 * 1024,
        },
        SignIn::from_config(&cfg).unwrap(),
    );
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(http::serve(
        listener,
        app,
        ServeOptions {
            header_read_timeout: Duration::from_secs(5),
            max_connections: 64,
            shutdown_grace: Duration::from_secs(1),
        },
        async move {
            let _ = rx.await;
        },
        ready,
    ));
    Server {
        origin,
        db,
        stop: Some(stop),
        _schema: guard,
    }
}

/// An account and a browser session for it; returns the session cookie `name=value`.
async fn signed_in_person(db: &Db, nickname: &str) -> String {
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "test").await.unwrap();
    let email = format!("{nickname}@example.com");
    let a = accounts::create_account(
        db,
        &mut tx,
        &ctx,
        Actor::default(),
        &email,
        nickname,
        accounts::PROVIDER_LOCAL_CLI,
        &email,
        false,
    )
    .await
    .unwrap();
    let id = barycenter::session::create(db, &mut tx, &ctx, &a, Duration::from_secs(3600), "test")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    format!("cosmea_session={id}")
}

/// Plays the person: opens the link (which only fills the code in), types the code, approves.
struct Person {
    origin: String,
    cookie: String,
    approve: bool,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Prompt for Person {
    fn open(&mut self, url: &str, user_code: &str) -> bool {
        self.seen.lock().unwrap().push(format!("{url} {user_code}"));
        let (origin, cookie, url, code, approve) = (
            self.origin.clone(),
            self.cookie.clone(),
            url.to_string(),
            user_code.to_string(),
            self.approve,
        );
        let seen = self.seen.clone();
        tokio::spawn(async move {
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();
            let page = http
                .get(&url)
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(page.contains(&format!("value=\"{code}\"")), "{page}");
            assert!(!page.contains("/auth/device/decision"));
            let csrf = barycenter::session::csrf_for(cookie.split_once('=').unwrap().1);
            let post = |path: &str, body: String| {
                http.post(format!("{origin}{path}"))
                    .header("cookie", &cookie)
                    .header("origin", &origin)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
            };
            let confirm = post("/auth/device", format!("code={code}&csrf={csrf}"))
                .await
                .unwrap();
            assert_eq!(confirm.status(), 200);
            let decision = if approve { "approve" } else { "deny" };
            let done = post(
                "/auth/device/decision",
                format!("code={code}&decision={decision}&csrf={csrf}"),
            )
            .await
            .unwrap();
            assert_eq!(done.status(), 303);
            seen.lock().unwrap().push(format!("decided {decision}"));
        });
        true
    }
}

fn temp_store() -> Store {
    let dir = std::env::temp_dir().join(format!(
        "cosmea-login-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    Store::new(dir)
}

/// Wait a quarter of what the server asks, so the test does not take 5 s per poll; the server's
/// own `slow_down` answer is then part of what the client must handle.
async fn quick(d: Duration) {
    tokio::time::sleep(d / 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn login_whoami_and_logout_against_a_real_server() {
    let Some(url) = pg_url() else { return };
    let srv = serve(&url).await;
    let cookie = signed_in_person(&srv.db, "cli-person").await;
    let store = temp_store();
    let seen = Arc::new(Mutex::new(vec![]));
    let mut person = Person {
        origin: srv.origin.clone(),
        cookie,
        approve: true,
        seen: seen.clone(),
    };
    let mut out = Vec::new();
    let done = login::login(
        &srv.origin,
        "test-box",
        &store,
        &mut person,
        &mut out,
        quick,
    )
    .await
    .unwrap();
    let printed = String::from_utf8(out).unwrap();
    assert_eq!(done.account, "cli-person");
    assert_eq!(done.runner, "test-box");
    assert!(printed.contains("enter this code"), "{printed}");
    assert!(seen.lock().unwrap().iter().any(|s| s == "decided approve"));
    // The token is in the file and nowhere in what was printed.
    let (server, entry) = store.pick(None).unwrap();
    assert_eq!(server, srv.origin);
    let token = entry.token.expose().to_string();
    assert!(token.starts_with("cosmea_"));
    assert!(!printed.contains(&token[16..]), "{printed}");
    assert!(!format!("{entry:?}").contains(&token[16..]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let (_, me) = login::whoami(None, &store).await.unwrap();
    assert_eq!(me["account"]["nickname"], "cli-person");
    assert_eq!(me["runner"]["name"], "test-box");
    // Logout revokes the runner on the server: the token is refused afterwards.
    let (r, note) = login::logout(None, &store, false).await.unwrap();
    assert_eq!(note, None);
    assert_eq!(
        r,
        LoggedOut::Revoked {
            server: srv.origin.clone(),
            runner: "test-box".into()
        }
    );
    assert!(store.load().unwrap().servers.is_empty());
    let status = reqwest::Client::new()
        .get(format!("{}/v1/me", srv.origin))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 401);
    let revoked: i64 =
        sqlx::query_scalar(&srv.db.s(
            "SELECT count(*) FROM @@.runners WHERE name = 'test-box' AND revoked_at IS NOT NULL",
        ))
        .fetch_one(&srv.db.pool)
        .await
        .unwrap();
    assert_eq!(revoked, 1);
    assert!(login::whoami(None, &store)
        .await
        .unwrap_err()
        .contains("not signed in"));
    let _ = std::fs::remove_dir_all(&store.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_login_stores_nothing_and_local_logout_keeps_the_server_runner() {
    let Some(url) = pg_url() else { return };
    let srv = serve(&url).await;
    let cookie = signed_in_person(&srv.db, "denier").await;
    let store = temp_store();
    let mut person = Person {
        origin: srv.origin.clone(),
        cookie: cookie.clone(),
        approve: false,
        seen: Arc::new(Mutex::new(vec![])),
    };
    let e = login::login(
        &srv.origin,
        "box",
        &store,
        &mut person,
        &mut Vec::new(),
        quick,
    )
    .await
    .unwrap_err();
    assert!(e.contains("denied"), "{e}");
    assert!(store.load().unwrap().servers.is_empty());
    // Approved this time; then forget it locally only.
    person.approve = true;
    login::login(
        &srv.origin,
        "box",
        &store,
        &mut person,
        &mut Vec::new(),
        quick,
    )
    .await
    .unwrap();
    let token = store.pick(None).unwrap().1.token;
    let (r, _) = login::logout(None, &store, true).await.unwrap();
    assert_eq!(
        r,
        LoggedOut::LocalOnly {
            server: srv.origin.clone()
        }
    );
    let status = reqwest::Client::new()
        .get(format!("{}/v1/me", srv.origin))
        .header("authorization", format!("Bearer {}", token.expose()))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 200);
    let _ = std::fs::remove_dir_all(&store.dir);
}

// ── Where the token goes (a scripted server, no database, a store in memory) ───────────────

/// The runner of every scripted login.
const RUNNER: &str = "01a2030f-e998-70d0-96a2-441d68fad863";

/// A board server that approves every login; its n-th login hands out `scripted_token(n)`.
/// `DELETE` of the runner always works.
async fn scripted() -> String {
    scripted_with(200).await.0
}

/// The same, answering `DELETE` with this status; and what `DELETE` was asked for: the uid and
/// the `authorization` header.
async fn scripted_with(status: u16) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    use axum::extract::Path;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    use serde_json::json;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let code = json!({
        "device_code": "d", "user_code": "BCDF-GHJK",
        "verification_uri": format!("{origin}/auth/device"), "expires_in": 600, "interval": 1,
    });
    let logins = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runner = json!({ "uid": RUNNER, "name": "box" });
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let seen = deleted.clone();
    let remove = move |Path(uid): Path<String>, h: HeaderMap| async move {
        let auth = h["authorization"].to_str().unwrap().to_string();
        seen.lock().unwrap().push((uid, auth));
        (StatusCode::from_u16(status).unwrap(), Json(json!({})))
    };
    let me = json!({ "account": { "nickname": "ada" }, "runner": runner.clone() });
    let app = Router::new()
        .route("/auth/device/code", post(move || async move { Json(code) }))
        .route(
            "/auth/device/token",
            post(move || async move {
                let n = logins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({
                    "access_token": scripted_token(n), "runner": runner,
                    "account": { "nickname": "ada" },
                }))
            }),
        )
        .route("/v1/me", get(move || async move { Json(me) }))
        .route("/v1/me/runners/{uid}", delete(remove));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, deleted)
}

fn scripted_token(n: usize) -> String {
    let letter = (b'a' + n as u8) as char;
    format!("cosmea_prefixxx_{}", letter.to_string().repeat(52))
}

/// No part of a scripted token's secret is in `text`.
fn no_secret(text: &str) {
    for n in 0..4 {
        assert!(!text.contains(&scripted_token(n)[16..]), "{text}");
    }
}

/// Opens no browser.
struct Nobody;

impl Prompt for Nobody {
    fn open(&mut self, _: &str, _: &str) -> bool {
        false
    }
}

/// One login; returns what was printed, or the error.
async fn sign_in(origin: &str, store: &Store, mode: TokenMode) -> Result<String, String> {
    let mut out = Vec::new();
    let r = login::login_with(
        origin,
        "box",
        store,
        mode,
        &mut Nobody,
        &mut out,
        |_| async {},
    )
    .await;
    let printed = String::from_utf8(out).unwrap();
    no_secret(&printed);
    match r {
        Ok(done) => {
            no_secret(&format!("{done:?}"));
            Ok(printed)
        }
        Err(e) => {
            no_secret(&e);
            Err(e)
        }
    }
}

fn file_text(store: &Store) -> String {
    std::fs::read_to_string(store.path()).unwrap()
}

#[tokio::test]
async fn the_token_goes_to_the_secure_store_and_leaves_it_at_logout() {
    let origin = scripted().await;
    let keys = FakeStore::default();
    let store = temp_store().with_secrets(Some(Box::new(keys.clone())));
    // First in the file, as an older version left it; the next login moves it.
    let printed = sign_in(&origin, &store, TokenMode::File).await.unwrap();
    let path = store.path().display().to_string();
    assert!(printed.ends_with(&format!("The token is in {path}.\n")));
    assert!(file_text(&store).contains(&scripted_token(0)));
    assert_eq!(
        login::token_line(&origin, &store).unwrap(),
        format!("token: in the credentials file {path}")
    );
    assert!(keys.asked().is_empty());

    let printed = sign_in(&origin, &store, TokenMode::Auto).await.unwrap();
    assert!(
        printed.ends_with("The token is in the macOS Keychain.\n"),
        "{printed}"
    );
    let text = file_text(&store);
    no_secret(&text);
    assert!(
        !text.contains("cosmea_") && text.contains("token_store = \"keychain\""),
        "{text}"
    );
    assert_eq!(keys.item(&origin).unwrap().expose(), scripted_token(1));
    login::whoami(None, &store).await.unwrap();
    let line = login::token_line(&origin, &store).unwrap();
    assert_eq!(line, "token: in the macOS Keychain");

    // And back to the file.
    sign_in(&origin, &store, TokenMode::File).await.unwrap();
    assert!(keys.item(&origin).is_none());
    assert!(file_text(&store).contains(&scripted_token(2)));

    sign_in(&origin, &store, TokenMode::Keychain).await.unwrap();
    let (r, note) = login::logout(None, &store, false).await.unwrap();
    assert!(matches!(r, LoggedOut::Revoked { .. }) && note.is_none());
    assert!(keys.item(&origin).is_none());
    assert!(store.load().unwrap().servers.is_empty());
    let _ = std::fs::remove_dir_all(&store.dir);
}

#[tokio::test]
async fn without_a_working_secure_store_auto_uses_the_file_and_says_why() {
    let origin = scripted().await;
    let keys = FakeStore::default();
    keys.set_unusable(Some(REFUSED));
    let broken = temp_store().with_secrets(Some(Box::new(keys)));
    let printed = sign_in(&origin, &broken, TokenMode::Auto).await.unwrap();
    let place = format!(
        "The token is in {} (the macOS Keychain was not used: {REFUSED}).\n",
        broken.path().display()
    );
    assert!(printed.ends_with(&place), "{printed}");
    assert!(file_text(&broken).contains(&scripted_token(0)));
    let none = temp_store();
    let printed = sign_in(&origin, &none, TokenMode::Auto).await.unwrap();
    assert!(
        printed.contains("there is no secure store here"),
        "{printed}"
    );
    assert!(file_text(&none).contains(&scripted_token(1)));
    for s in [broken, none] {
        let _ = std::fs::remove_dir_all(&s.dir);
    }
}

#[tokio::test]
async fn keychain_without_a_working_secure_store_stores_nothing() {
    let origin = scripted().await;
    let keys = FakeStore::default();
    let store = temp_store().with_secrets(Some(Box::new(keys.clone())));
    sign_in(&origin, &store, TokenMode::File).await.unwrap();
    let before = std::fs::read(store.path()).unwrap();
    // It answers before the login and does not keep the token afterwards.
    keys.set_loses_writes(true);
    let e = sign_in(&origin, &store, TokenMode::Keychain)
        .await
        .unwrap_err();
    assert!(e.contains("not stored"), "{e}");
    // Locked, or not there: found out before anyone is asked to approve.
    keys.set_unusable(Some(REFUSED));
    let none = Store::new(store.dir.clone());
    for (s, why) in [(&store, REFUSED), (&none, "no secure store")] {
        let mut out = Vec::new();
        let e = login::login_with(
            &origin,
            "box",
            s,
            TokenMode::Keychain,
            &mut Nobody,
            &mut out,
            |_| async {},
        )
        .await
        .unwrap_err();
        assert!(e.contains(why), "{e}");
        assert!(out.is_empty());
    }
    assert_eq!(std::fs::read(store.path()).unwrap(), before);
    keys.set_unusable(None);
    assert!(keys.item(&origin).is_none());
    let _ = std::fs::remove_dir_all(&store.dir);
}

#[tokio::test]
async fn a_copy_that_may_stay_in_the_secure_store_is_said_at_login_and_logout() {
    let origin = scripted().await;
    let keys = FakeStore::default();
    let store = temp_store().with_secrets(Some(Box::new(keys.clone())));
    keys.set_read_back_fails(Some(REFUSED));
    keys.set_delete_fails(Some(REFUSED));
    let copy = format!("A copy of the token may be left in the macOS Keychain. Delete the item \"cosmea\" with the account {origin} there yourself");
    let printed = sign_in(&origin, &store, TokenMode::Auto).await.unwrap();
    let in_file = format!("The token is in {} (", store.path().display());
    assert!(printed.contains(&in_file), "{printed}");
    assert!(printed.ends_with(&format!("{copy}.\n")), "{printed}");
    assert!(keys.item(&origin).is_some());
    // Logout works, and says that it could not look after the copy.
    for local in [false, true] {
        let (_, note) = login::logout(None, &store, local).await.unwrap();
        assert_eq!(note, Some(format!("{copy}.")));
        assert!(store.load().unwrap().servers.is_empty());
        sign_in(&origin, &store, TokenMode::File).await.unwrap();
    }
    // Once the secure store works again, logout deletes the copy.
    keys.set_delete_fails(None);
    let (_, note) = login::logout(None, &store, false).await.unwrap();
    assert_eq!((note, keys.item(&origin)), (None, None));

    keys.set_delete_fails(Some(REFUSED));
    keys.set_read_back_fails(Some(REFUSED));
    let e = sign_in(&origin, &store, TokenMode::Keychain)
        .await
        .unwrap_err();
    assert!(e.contains("not stored") && e.contains(&copy), "{e}");
    let _ = std::fs::remove_dir_all(&store.dir);
}

#[tokio::test]
async fn a_login_whose_token_cannot_be_stored_does_not_leave_the_computer_on_the_server() {
    for (status, says) in [
        (200, "was removed from the server again"),
        (500, "has already registered the new computer \"box\""),
    ] {
        let (origin, deleted) = scripted_with(status).await;
        let keys = FakeStore::default();
        let store = temp_store().with_secrets(Some(Box::new(keys.clone())));
        sign_in(&origin, &store, TokenMode::Keychain).await.unwrap();
        assert!(deleted.lock().unwrap().is_empty());
        keys.set_read_back_fails(Some(REFUSED));
        let e = sign_in(&origin, &store, TokenMode::Keychain)
            .await
            .unwrap_err();
        assert!(e.contains("not stored") && e.contains(says), "{e}");
        assert!(e.contains("The earlier sign-in to"), "{e}");
        let page = format!("remove it at {origin}/account/computers");
        assert_eq!(e.contains(&page), status == 500, "{e}");
        // With the token of the login that failed.
        let bearer = format!("Bearer {}", scripted_token(1));
        assert_eq!(*deleted.lock().unwrap(), [(RUNNER.to_string(), bearer)]);
        let _ = std::fs::remove_dir_all(&store.dir);
    }
}

#[tokio::test]
async fn a_locked_secure_store_is_said_at_whoami_and_logout() {
    let origin = scripted().await;
    let keys = FakeStore::default();
    let store = temp_store().with_secrets(Some(Box::new(keys.clone())));
    sign_in(&origin, &store, TokenMode::Keychain).await.unwrap();
    keys.set_unusable(Some(REFUSED));
    let e = login::whoami(None, &store).await.unwrap_err();
    assert!(e.contains("Unlock the store") && e.contains(&origin), "{e}");
    no_secret(&e);
    let before = file_text(&store);
    let e = login::logout(None, &store, false).await.unwrap_err();
    assert!(
        e.contains("nothing removed") && e.contains("--local"),
        "{e}"
    );
    assert_eq!(file_text(&store), before);
    // The server forgets the computer, but the store does not delete the token.
    keys.set_unusable(None);
    keys.set_delete_fails(Some(REFUSED));
    let e = login::logout(None, &store, false).await.unwrap_err();
    assert!(e.contains("was removed from"), "{e}");
    assert!(e.contains("still in the macOS Keychain"), "{e}");
    no_secret(&e);
    assert!(store.load().unwrap().servers.is_empty());
    // The same with `--local`, which does not need to read the token.
    keys.set_delete_fails(None);
    sign_in(&origin, &store, TokenMode::Keychain).await.unwrap();
    keys.set_unusable(Some(REFUSED));
    let e = login::logout(None, &store, true).await.unwrap_err();
    assert!(e.contains("still in the macOS Keychain"), "{e}");
    assert!(store.load().unwrap().servers.is_empty());
    let _ = std::fs::remove_dir_all(&store.dir);
}
