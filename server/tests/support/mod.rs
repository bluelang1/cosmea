//! Helpers shared by `tests/device.rs` and `tests/pages.rs`: a migrated fresh schema, the app
//! with browser sign-in on (a plain-http loopback `public_url`, one GitHub provider that is
//! never contacted), accounts and sessions made through the server's own functions, and
//! requests that send what a browser sends.
#![allow(dead_code)]

pub mod schema;
pub use schema::{fresh_schema, SchemaGuard};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use barycenter::accounts::{self, Account, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{router_with, AppState, Limits, Readiness};
use barycenter::migrate;
use barycenter::web::SignIn;
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::Connection;
use tower::ServiceExt;
use uuid::Uuid;

pub fn pg_url() -> Option<String> {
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

pub const ORIGIN: &str = "http://127.0.0.1:8787";
pub const SESSION: &str = "cosmea_session";

pub struct T {
    pub db: Arc<Db>,
    pub app: Router,
    pub cfg: Config,
    /// Removes the test's schema when the test ends (declared last: dropped last).
    pub schema: SchemaGuard,
}

/// The configuration: `public_url`, a generous rate limit, a GitHub provider (placeholders;
/// never called by these tests) and `extra` top-level lines.
pub fn toml(extra: &str) -> String {
    format!(
        r#"public_url = "{ORIGIN}"
allowed_email_domains = ["example.com"]
auth_rate_per_minute = 100000
{extra}

[github]
client_id = "gh-client"
client_secret = "not-real-not-real"
authorize_url = "http://127.0.0.1:9/gh/authorize"
token_url = "http://127.0.0.1:9/gh/token"
api_url = "http://127.0.0.1:9/gh/api"
"#
    )
}

pub fn config(url: &str, schema: &str, extra: &str) -> Config {
    let env: HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL", url.to_string()),
        ("BARYCENTER_SCHEMA", schema.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    Config::from_sources(&env, Some(&toml(extra)), Some("t.toml")).unwrap()
}

pub async fn setup(url: &str, prefix: &str, extra: &str) -> T {
    setup_with(url, prefix, extra, |_| {}).await
}

/// [`setup`] with the loaded configuration changed by `edit` before the server is built (for
/// values the configuration loading refuses, such as a short `rescue_after_secs`).
pub async fn setup_with(url: &str, prefix: &str, extra: &str, edit: impl FnOnce(&mut Config)) -> T {
    let schema = fresh_schema(url, prefix);
    let mut cfg = config(url, &schema.name, extra);
    edit(&mut cfg);
    let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
    migrate::apply(&mdb).await.unwrap();
    mdb.pool.close().await;
    let db = Arc::new(Db::connect_lazy(&cfg, Mode::Serve));
    let app = app_for(&db, &cfg);
    T {
        db,
        app,
        cfg,
        schema,
    }
}

/// **NEVER use this in tests of scope, capability or claim rights: new tests use [`setup`].**
///
/// [`setup`] for the tests written before stage M4a, whose premise is that one account's
/// runner works on another account's task (fencing, supervision, questions, …). Stage M4a
/// refuses that unless both sides opt in, so this schema opts everybody in with test-only
/// triggers: every new task whose meta row says `own`/`code` becomes `any`/`read` (the
/// trigger cannot tell an explicit `own`/`code` in the request from the defaults, so it
/// rewrites those too), and every new runner gets a presence row that accepts `any`/`read`
/// (seen long ago, so it never looks alive to the rescue). A presence report through the API
/// replaces that row as the server always does: a test that reports presence and still works
/// on other accounts' tasks sends `accepts` itself. It also turns the M4f automatic pause off.
/// Follow-up: declare scope and accepts
/// through the real API in these tests and drop this (stage M4a design notes, not in this repository).
pub async fn setup_open(url: &str, prefix: &str, extra: &str) -> T {
    setup_open_with(url, prefix, extra, |_| {}).await
}

/// [`setup_with`] with the opt-in of [`setup_open`].
pub async fn setup_open_with(
    url: &str,
    prefix: &str,
    extra: &str,
    edit: impl FnOnce(&mut Config),
) -> T {
    // Stage M4f: these tests have one account's runner fail another account's tasks on
    // purpose (the pre-M4a premise); the automatic pause would stop them after a few, so it is
    // off here (`[pause] failures = 0`). The M4f tests use plain `setup` with the defaults.
    let t = setup_with(url, prefix, extra, |c| {
        c.pause.failures = 0;
        edit(c)
    })
    .await;
    open_trust(&t.db).await;
    t
}

/// The test-only triggers of [`setup_open`] on an already migrated schema.
pub async fn open_trust(db: &Db) {
    for sql in [
        "CREATE FUNCTION @@.test_open_task() RETURNS trigger LANGUAGE plpgsql AS $f$
         BEGIN
           IF NEW.scope = 'own' AND NEW.capability = 'code' THEN
             NEW.scope := 'any'; NEW.capability := 'read';
           END IF;
           RETURN NEW;
         END $f$",
        "CREATE TRIGGER test_open_task BEFORE INSERT ON @@.task_meta
         FOR EACH ROW EXECUTE FUNCTION @@.test_open_task()",
        "CREATE FUNCTION @@.test_open_runner() RETURNS trigger LANGUAGE plpgsql AS $f$
         BEGIN
           INSERT INTO @@.runner_presence (runner_uid, products, types, repositories, pool_min, pool_max,
             workers_idle, workers_busy, client_version, first_seen_at, last_seen_at, serves_changed_at,
             accepts_scope, accepts_classes)
           VALUES (NEW.uid, '{}', '{}', '{}', 0, 64, 0, 0, 'test', '2000-01-01', '2000-01-01', '2000-01-01',
             'any', '{read}');
           RETURN NEW;
         END $f$",
        "CREATE TRIGGER test_open_runner AFTER INSERT ON @@.runners
         FOR EACH ROW EXECUTE FUNCTION @@.test_open_runner()",
    ] {
        sqlx::query(&db.s(sql)).execute(&db.pool).await.unwrap();
    }
}

pub fn app_for(db: &Arc<Db>, cfg: &Config) -> Router {
    router_with(
        AppState {
            db: db.clone(),
            ready: Arc::new(Readiness::new(true)),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 64 * 1024,
        },
        SignIn::from_config(cfg).unwrap(),
    )
}

/// One change in its own transaction with the database clock read first (like the CLI).
pub async fn tx<R>(
    db: &Db,
    f: impl for<'c> FnOnce(
        &'c Db,
        &'c mut sqlx::PgConnection,
        &'c Ctx,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = accounts::Result<R>> + Send + 'c>,
    >,
) -> R {
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, format!("test-{}", Uuid::new_v4()))
        .await
        .unwrap();
    let out = match f(db, &mut tx, &ctx).await {
        Ok(v) => v,
        Err(e) => panic!("{e:?}"),
    };
    tx.commit().await.unwrap();
    out
}

/// An account as `barycenter account create` makes it (no runner).
pub async fn account(db: &Db, nickname: &str, admin: bool) -> Account {
    let nickname = nickname.to_string();
    tx(db, move |db, c, ctx| {
        Box::pin(async move {
            let email = format!("{}@example.com", nickname.to_lowercase());
            accounts::create_account(
                db,
                c,
                ctx,
                Actor::default(),
                &email,
                &nickname,
                accounts::PROVIDER_LOCAL_CLI,
                &email,
                admin,
            )
            .await
        })
    })
    .await
}

/// A runner of `a`; returns (runner uid, token text).
pub async fn runner(db: &Db, a: &Account, name: &str) -> (Uuid, String) {
    let (uid, name) = (a.uid, name.to_string());
    tx(db, move |db, c, ctx| {
        Box::pin(async move {
            let (r, t) = accounts::create_runner(db, c, ctx, Actor::default(), uid, &name).await?;
            Ok((r.uid, t.expose().to_string()))
        })
    })
    .await
}

/// A browser session for `a` (what a sign-in ends with); returns the cookie `name=value`.
pub async fn session(db: &Db, a: &Account, ua: &str) -> String {
    let (a, ua) = (a.clone(), ua.to_string());
    let id = tx(db, move |db, c, ctx| {
        Box::pin(async move {
            barycenter::session::create(db, c, ctx, &a, Duration::from_secs(3600), &ua).await
        })
    })
    .await;
    format!("{SESSION}={id}")
}

pub struct Res {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Res {
    pub fn location(&self) -> String {
        self.headers
            .get("location")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default()
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub async fn send(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Option<String>,
) -> Res {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let req = req
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).to_string(),
    }
}

pub async fn get(app: &Router, path: &str, cookie: Option<&str>) -> Res {
    let h: Vec<(&str, String)> = cookie
        .map(|c| ("cookie", c.to_string()))
        .into_iter()
        .collect();
    send(app, "GET", path, &h, None).await
}

/// What a browser sends with a form POST from this server's own page under
/// `Referrer-Policy: same-origin`: `Origin: null` and `Sec-Fetch-Site: same-origin`.
pub async fn post_form(app: &Router, path: &str, cookie: &str, form: &[(&str, &str)]) -> Res {
    let body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    send(
        app,
        "POST",
        path,
        &[
            ("cookie", cookie.to_string()),
            ("origin", "null".into()),
            ("sec-fetch-site", "same-origin".into()),
            ("content-type", "application/x-www-form-urlencoded".into()),
        ],
        Some(body),
    )
    .await
}

/// A JSON POST without credentials (the CLI).
pub async fn post_json(app: &Router, path: &str, body: Value) -> Res {
    send(
        app,
        "POST",
        path,
        &[("content-type", "application/json".into())],
        Some(body.to_string()),
    )
    .await
}

/// The value of the first `<input … name="NAME" value="…">` in a page.
pub fn hidden(html: &str, name: &str) -> String {
    let key = format!("name=\"{name}\" value=\"");
    let i = html.find(&key).unwrap_or_else(|| panic!("no {name} field")) + key.len();
    let j = html[i..].find('"').unwrap();
    html[i..i + j].to_string()
}

pub fn csrf_of(cookie: &str) -> String {
    barycenter::session::csrf_for(cookie.split_once('=').unwrap().1)
}

pub async fn count(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(&db.s(sql))
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

pub async fn audit(db: &Db) -> Vec<(String, Value)> {
    sqlx::query_as(&db.s("SELECT action, detail FROM @@.audit_log ORDER BY id"))
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

pub fn security_headers_ok(h: &HeaderMap) {
    assert_eq!(h["content-security-policy"], barycenter::ui::CSP);
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["referrer-policy"], "same-origin");
    assert_eq!(h["cache-control"], "no-store");
}
