//! Stage M5b, the client's side of the server's `min_client_version`: a refused command says so
//! in fixed text and exits with 3; a refused runner takes no work, sends next to nothing, says
//! why in its status and goes on by itself once the server lets it in again.
//!
//! Two servers: a real Barycenter (PostgreSQL, `BBARIT_TEST_PG_URL`; a missing one is a failure
//! with `BBARIT_TEST_PG_REQUIRED=1`), restarted on the same address with another minimum, and a
//! scripted one that counts requests and can answer what a Barycenter never would.
#![cfg(unix)]

#[path = "../../server/tests/support/schema.rs"]
#[allow(dead_code)]
mod schema;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{self, AppState, Limits, Readiness, ServeOptions};
use barycenter::web::SignIn;
use cosmea::api::{explain, is_too_old, too_old_text, Api, VERSION};
use cosmea::credentials::{Entry, Store};
use cosmea::runner::log::{Buffer, Log};
use cosmea::runner::settings::Settings;
use cosmea::runner::worker::fake::{Fake, Script};
use cosmea::runner::{control, Runner, SharedStatus, Timing};
use cosmea::Token;
use serde_json::{json, Value};
use sqlx::Connection;
use tokio::sync::{oneshot, watch};

const TEAM: &str = "core";
const TOKEN: &str = "tok-of-the-test";
/// How long a wait for something that must happen lasts (a loaded CI machine is slow).
const WAIT: Duration = Duration::from_secs(60);

// ---- Helpers ----

/// A private scratch directory (short: socket paths are limited), removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        use std::os::unix::fs::PermissionsExt;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let d = PathBuf::from(format!("/tmp/cv-{}", &id[..10]));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        Scratch(d)
    }

    /// A credentials store with a computer signed in to `server`.
    fn signed_in(server: &str, token: &str) -> (Scratch, Store) {
        let d = Scratch::new();
        let store = Store::new(d.0.clone());
        let entry = Entry {
            token: Token::new(token),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        store.put(server, entry).unwrap();
        (d, store)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The program itself, with `dir` as its credentials directory: exit code, stdout, stderr.
async fn cosmea(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"))
        .args(args)
        .env_clear()
        .env("HOME", dir)
        .env("COSMEA_CONFIG_DIR", dir)
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

async fn until(what: &str, log: &Buffer, mut f: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(
            tokio::time::Instant::now() < end,
            "{what}; log:\n{}",
            log.text()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn timing() -> Timing {
    Timing {
        poll: Duration::from_millis(100),
        presence: Duration::from_millis(500),
        stream_idle: Duration::from_secs(30),
        backoff_min: Duration::from_millis(100),
        backoff_max: Duration::from_millis(300),
        stream_healthy_after: Duration::from_secs(30),
    }
}

/// `clientVersion` of the status, as the control socket sends it.
fn client_version(s: &SharedStatus) -> Value {
    serde_json::to_value(&*s.lock().unwrap()).unwrap()["clientVersion"].take()
}

// ---- A real Barycenter that can be restarted with another minimum ----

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

struct Barycenter {
    origin: String,
    cfg: Config,
    running: Option<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)>,
    _schema: schema::SchemaGuard,
}

impl Barycenter {
    async fn start(url: &str, minimum: Option<&str>) -> Barycenter {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let guard = schema::fresh_schema(url, "bc_mv");
        let env: HashMap<String, String> = [
            ("BARYCENTER_DATABASE_URL".to_string(), url.to_string()),
            ("BARYCENTER_SCHEMA".to_string(), guard.name.clone()),
        ]
        .into_iter()
        .collect();
        let toml = format!(
            "public_url = \"{origin}\"\nallowed_email_domains = [\"example.com\"]\n[github]\nclient_id = \"gh-client\"\nclient_secret = \"not-real-not-real\"\ntoken_url = \"http://127.0.0.1:9/token\"\n"
        );
        let cfg = Config::from_sources(&env, Some(&toml), Some("t.toml")).unwrap();
        let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
        barycenter::migrate::apply(&mdb).await.unwrap();
        mdb.pool.close().await;
        let mut b = Barycenter {
            origin,
            cfg,
            running: None,
            _schema: guard,
        };
        b.restart(minimum).await;
        b
    }

    /// Stop it and serve the same database on the same address with another minimum.
    async fn restart(&mut self, minimum: Option<&str>) {
        if let Some((stop, done)) = self.running.take() {
            let _ = stop.send(());
            done.await.unwrap();
        }
        self.cfg.min_client_version = minimum.map(|m| m.parse().unwrap());
        let ready = Arc::new(Readiness::new(true));
        let app = http::router_with(
            AppState {
                db: Arc::new(Db::connect_lazy(&self.cfg, Mode::Serve)),
                ready: ready.clone(),
            },
            Limits {
                request_timeout: Duration::from_secs(20),
                body_limit: 64 * 1024,
            },
            SignIn::from_config(&self.cfg).unwrap(),
        );
        let addr = self.origin.strip_prefix("http://").unwrap();
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let (stop, rx) = oneshot::channel::<()>();
        let done = tokio::spawn(async move {
            let options = ServeOptions {
                header_read_timeout: Duration::from_secs(5),
                max_connections: 64,
                shutdown_grace: Duration::from_millis(200),
            };
            let stopped = async move {
                let _ = rx.await;
            };
            let _ = http::serve(listener, app, options, stopped, ready).await;
        });
        self.running = Some((stop, done));
    }

    /// A computer's token of a new account.
    async fn token(&self) -> String {
        let db = Db::connect_lazy(&self.cfg, Mode::Serve);
        let mut c = db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "test").await.unwrap();
        let a = accounts::create_account(
            &db,
            &mut tx,
            &ctx,
            Actor::default(),
            "ada@example.com",
            "ada",
            accounts::PROVIDER_LOCAL_CLI,
            "ada@example.com",
            false,
        )
        .await
        .unwrap();
        let (_, t) = accounts::create_runner(&db, &mut tx, &ctx, Actor::default(), a.uid, "desk")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        t.expose().to_string()
    }
}

// ---- The scripted board ----

#[derive(Default)]
struct Board {
    /// While set, every request gets this status and body.
    refuse: Mutex<Option<(u16, String)>>,
    /// `METHOD path` of every request, and whether it was refused.
    seen: Mutex<Vec<(String, bool)>>,
    /// Open tasks.
    open: Mutex<Vec<i64>>,
}

type S = Arc<Board>;

impl Board {
    async fn serve(self: &S) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer).with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        origin
    }

    fn refuse(&self, status: u16, body: Value) {
        *self.refuse.lock().unwrap() = Some((status, body.to_string()));
    }

    fn too_old(&self) {
        self.refuse(
            426,
            json!({ "error": "client_too_old", "minimum": "9.1.0" }),
        );
    }

    fn allow(&self) {
        *self.refuse.lock().unwrap() = None;
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The answered requests from number `from` on that hold `text`.
    fn answered(&self, from: usize, text: &str) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen[from..]
            .iter()
            .filter(|(r, refused)| !refused && r.contains(text))
            .map(|(r, _)| r.clone())
            .collect()
    }
}

const ME: &str = "0190aaaa-0000-7000-8000-000000000001";

async fn answer(State(b): State<S>, method: Method, uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_string();
    let refusal = b.refuse.lock().unwrap().clone();
    b.seen
        .lock()
        .unwrap()
        .push((format!("{method} {path}"), refusal.is_some()));
    if let Some((status, body)) = refusal {
        return (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", "application/json")],
            body,
        )
            .into_response();
    }
    let task = |seq: i64, state: &str| {
        json!({ "seq": seq, "state": state, "waiting": false, "waitingOn": [], "issuer": ME,
                "type": "implement", "product": "claude", "repository": "demo",
                "title": "a task", "body": "work", "needsReview": true })
    };
    let tasks = format!("/v1/teams/{TEAM}/tasks");
    let rest = path.strip_prefix(&tasks).unwrap_or("-");
    let v = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/me") => json!({
            "account": { "uid": ME, "nickname": "ada" },
            "runner": { "uid": "0190cccc-0000-7000-8000-000000000003", "name": "desk" },
        }),
        ("GET", "/v1/changes") => {
            json!({ "changes": [], "cursor": 1, "head": 1, "more": false, "reset": false })
        }
        // No stream: the runner polls.
        ("GET", "/v1/stream") => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        ("POST", "/v1/leases/tick") => {
            let t: Value = serde_json::from_slice(&body).unwrap();
            json!({ "renewed": t["tasks"].as_array().unwrap().len(), "lost": [] })
        }
        ("GET", _) if rest.is_empty() => {
            let open = b.open.lock().unwrap();
            json!({ "tasks": open.iter().map(|n| task(*n, "open")).collect::<Vec<_>>(), "more": 0 })
        }
        ("POST", _) if rest.ends_with("/claim") => {
            let n: i64 = rest.split('/').nth(1).unwrap().parse().unwrap();
            b.open.lock().unwrap().retain(|x| *x != n);
            json!({ "leaseEpoch": 1, "task": task(n, "claimed") })
        }
        ("GET", _) if rest.starts_with('/') => {
            let n = rest[1..].split('/').next().unwrap().parse().unwrap();
            json!({ "task": task(n, "claimed") })
        }
        _ => json!({}),
    };
    Json(v).into_response()
}

// ---- Commands ----

/// a: against a real server whose minimum is above this version, `whoami` and `login` print the
/// fixed text with the minimum, no address but the one the user gave, and exit with 3; the same
/// commands get past the version check when the server sets no minimum.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_command_says_to_update_and_exits_with_3() {
    let Some(url) = pg_url() else { return };
    let mut srv = Barycenter::start(&url, Some("999.0")).await;
    let origin = srv.origin.clone();
    let (d, _) = Scratch::signed_in(&origin, TOKEN);
    let text = format!(
        "this server needs cosmea 999.0 or newer (this is cosmea {VERSION}): update cosmea, then run the command again"
    );
    assert!(!text.contains("http") && !text.contains("://"));

    let (code, out, err) = cosmea(&d.0, &["whoami"]).await;
    assert_eq!(err, format!("cosmea: {origin}: {text}\n"));
    assert_eq!((code, out.as_str()), (3, ""));

    let login = ["login", "--no-browser", "--server", &origin];
    let (code, out, err) = cosmea(&d.0, &login).await;
    assert_eq!(
        err,
        format!("cosmea: the server refused to start a login: {text}\n")
    );
    assert_eq!((code, out.as_str()), (3, ""));

    // No minimum: the made-up token is what fails, with the ordinary exit code.
    srv.restart(None).await;
    let (code, _, err) = cosmea(&d.0, &["whoami"]).await;
    assert!(
        err.contains("no longer accepts this computer's token"),
        "{err}"
    );
    assert_eq!(code, 1);
}

/// b: nothing a hostile server puts into the refusal is printed; a `minimum` that is not a
/// version counts as unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_a_hostile_refusal_is_printed() {
    let b = S::default();
    let origin = b.serve().await;
    let (d, _) = Scratch::signed_in(&origin, TOKEN);
    let extra = |minimum: &str| {
        json!({ "error": "client_too_old", "minimum": minimum, "url": "https://evil.invalid/x",
                "error_description": "get it at https://evil.invalid/x",
                "message": "get it at https://evil.invalid/x" })
    };
    for (minimum, shown) in [
        ("1.0 see https://evil.invalid/x", None),
        ("9.1.0", Some("9.1.0")),
    ] {
        b.refuse(426, extra(minimum));
        let text = too_old_text(VERSION, shown);
        let (code, out, err) = cosmea(&d.0, &["whoami"]).await;
        assert_eq!(err, format!("cosmea: {origin}: {text}\n"));
        assert_eq!((code, out.as_str()), (3, ""));
        let (code, out, err) = cosmea(&d.0, &["login", "--no-browser", "--server", &origin]).await;
        assert!(err.ends_with(&format!(": {text}\n")), "{err}");
        assert!(!format!("{out}{err}").contains("evil"), "{out}{err}");
        assert_eq!(code, 3);
    }
}

/// c: a 426 with another error, and the error with another status, are ordinary failures: exit
/// code 1, no advice to update, and the next request is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_426_is_an_ordinary_failure() {
    let b = S::default();
    let origin = b.serve().await;
    let (d, _) = Scratch::signed_in(&origin, TOKEN);
    let api = Api::new(&origin).unwrap();
    for (status, error) in [(426, "upgrade_required"), (400, "client_too_old")] {
        b.refuse(status, json!({ "error": error, "minimum": "9.1.0" }));
        let (code, _, err) = cosmea(&d.0, &["whoami"]).await;
        assert_eq!(code, 1, "{err}");
        assert!(
            err.contains(error) && !err.contains("update cosmea"),
            "{err}"
        );
        for _ in 0..2 {
            let before = b.count();
            api.get_authed("/v1/me", &Token::new(TOKEN)).await.unwrap();
            assert_eq!(b.count(), before + 1, "not sent");
        }
        assert!(api.too_old().is_none());
    }
}

// ---- The gate ----

/// d: after one refusal nothing is sent until the wait is over, whichever call is made on
/// whichever clone; then exactly one of many requests at once is; the wait then is longer. (The
/// doubling up to the cap is a unit test in `api.rs`, without a clock.) e: the first answer that
/// is not the refusal lets the same `Api` in again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_client_sends_one_probe_per_wait_and_comes_back() {
    let b = S::default();
    let origin = b.serve().await;
    let api = Api::new(&origin).unwrap();
    let tok = Token::new(TOKEN);
    b.too_old();
    api.gate().set_waits(Duration::from_secs(1), WAIT);
    let text = too_old_text(VERSION, Some("9.1.0"));
    let r = api.get_authed("/v1/me", &tok).await.unwrap();
    assert_eq!((r.status.as_u16(), explain(&r)), (426, text.clone()));
    let refused_at = tokio::time::Instant::now();
    assert_eq!(b.count(), 1);

    let clone = api.clone();
    for _ in 0..5 {
        let empty = json!({});
        let replies = [
            clone.get_authed("/v1/me", &tok).await.unwrap(),
            clone.post_json("/auth/device/code", &empty).await.unwrap(),
            clone.put_json_authed("/v1/x", &tok, &empty).await.unwrap(),
            clone.post_json_authed("/v1/x", &tok, &empty).await.unwrap(),
            clone.delete_authed("/v1/x", &tok).await.unwrap(),
            clone.post_mcp(&tok, &empty).await.unwrap(),
            clone
                .upload_authed("/v1/x", &tok, "00", vec![1])
                .await
                .unwrap(),
            clone
                .open_stream("/v1/x", &tok, None)
                .await
                .unwrap()
                .unwrap_err(),
            clone
                .download_authed("/v1/x", &tok)
                .await
                .unwrap()
                .unwrap_err(),
        ];
        for r in replies {
            assert!(is_too_old(&r), "{r:?}");
            assert_eq!(explain(&r), text);
        }
    }
    if refused_at.elapsed() < Duration::from_secs(1) {
        assert_eq!(b.count(), 1, "sent while the server refuses");
    }

    // The wait is over: ten at once, one is sent; it is refused, so the next wait is 2 s.
    tokio::time::sleep_until(refused_at + Duration::from_millis(1100)).await;
    let ten: Vec<_> = (0..10)
        .map(|_| {
            let (api, tok) = (api.clone(), tok.clone());
            tokio::spawn(async move { api.get_authed("/v1/me", &tok).await.unwrap() })
        })
        .collect();
    for t in ten {
        assert!(is_too_old(&t.await.unwrap()));
    }
    assert_eq!(b.count(), 2, "one probe");

    // Allowed again: the same `Api` gets in with its next probe.
    b.allow();
    let since = api.too_old().unwrap().since;
    let end = tokio::time::Instant::now() + WAIT;
    while !api
        .get_authed("/v1/me", &tok)
        .await
        .unwrap()
        .status
        .is_success()
    {
        assert_eq!(api.too_old().unwrap().since, since);
        assert!(tokio::time::Instant::now() < end, "not let in again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(api.too_old().is_none());
    assert_eq!(b.count(), 3, "the probe that was let in");
    api.get_authed("/v1/me", &tok).await.unwrap();
    assert_eq!(b.count(), 4);
}

// ---- The runner ----

/// e: a runner follows a real server that is restarted with a minimum above its version, then
/// with none: its status goes ok, too_old (with the minimum and since when), ok, in one process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runner_comes_back_when_a_restarted_server_allows_it() {
    let Some(url) = pg_url() else { return };
    let mut srv = Barycenter::start(&url, None).await;
    let token = srv.token().await;
    let settings = Settings::parse(&format!(
        "teams = [\"{TEAM}\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n"
    ))
    .unwrap();
    let (log, buf) = Log::buffer(false);
    let r = Runner::new(&srv.origin, Token::new(token), settings, timing(), log)
        .await
        .unwrap();
    r.set_probe_waits(Duration::from_millis(300), Duration::from_secs(1));
    let status = r.status();
    let ok = json!({ "state": "ok", "version": VERSION, "minimum": null, "since": null });
    let (stop, rx) = watch::channel(false);
    let done = tokio::spawn(r.run(rx));
    let follows = || status.lock().unwrap().mode == "stream";
    until("not following", &buf, follows).await;
    assert_eq!(client_version(&status), ok);

    srv.restart(Some("999.0")).await;
    until("not refused", &buf, || client_version(&status) != ok).await;
    let v = client_version(&status);
    assert_eq!(v["state"], "too_old");
    assert_eq!(v["version"], VERSION);
    assert_eq!(v["minimum"], "999.0");
    let since = v["since"].as_str().unwrap();
    assert!(since.starts_with("20") && since.ends_with('Z'), "{since}");
    assert!(!done.is_finished(), "the runner ended");

    srv.restart(None).await;
    until("not let in again", &buf, || client_version(&status) == ok).await;
    until("not following again", &buf, follows).await;
    assert!(!done.is_finished(), "the runner ended");
    stop.send(true).unwrap();
    done.await.unwrap().unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Workers for `demo` under `dir`: ticks every 200 ms, a self-stop of 2 s, a lease of 3 s.
fn work_setup(dir: &Path, worker: &Fake) -> cosmea::runner::job::WorkSetup {
    let secs = Duration::from_secs;
    cosmea::runner::job::WorkSetup {
        product: Arc::new(worker.clone()),
        work_dir: dir.join("work"),
        socket: dir.join("w.sock"),
        worker_mcp: vec!["/nonexistent".into()],
        lease_ms: 3_000,
        tick: Duration::from_millis(200),
        self_stop: secs(2),
        tampered_keep_max: 20,
        tampered_keep: secs(7 * 86_400),
        turn_timeout: secs(120),
        retry_after: secs(600),
        commit_identity: None,
        deny_dirs: vec![],
        hook: vec!["/nonexistent".into()],
        home: None,
        checkouts: vec![],
        commit_timeout: secs(60),
        commit_max_bytes: 1024,
        allow_temp_work_dir: true,
        grow_cooldown: Duration::from_millis(200),
        pool_idle: secs(600),
        limit_backoff: secs(600),
        more_products: vec![],
        budget: Default::default(),
        product_budgets: Default::default(),
        prices: Default::default(),
        worker_idle: secs(900),
        task_deadline: None,
        shutdown_timeout: secs(30),
        commit_hold: None,
        net: Default::default(),
        answer_wait: secs(3600),
        answer_wait_total: secs(7200),
        answer_poll: secs(60),
        answer_grace: secs(120),
        approval_requests_max: 3,
        check_wait: secs(2100),
        foreign_hold: secs(7200),
        check_submit_margin: secs(1200),
        check_min_left: cosmea::runner::job::CHECK_MIN_LEFT,
        safe_tools: Default::default(),
    }
}

/// f, g: a runner works on task 1 with task 2 waiting for its only slot when the server starts
/// to refuse it. The worker is stopped by the self-stop and nothing is written for task 1; the
/// freed slot does not claim task 2; only the back-off's probes are sent; `runner status` says
/// why. Allowed again, the same process claims task 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_runner_stops_its_worker_claims_nothing_and_says_why() {
    let b = S::default();
    b.open.lock().unwrap().extend([1, 2]);
    let origin = b.serve().await;
    let (d, store) = Scratch::signed_in(&origin, TOKEN);
    let repo = d.0.join("demo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let settings = Settings::parse(&format!(
        "teams = [\"{TEAM}\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\npool_max = 1\nworkers = true\n[[repositories]]\nname = \"demo\"\npath = \"{}\"\n",
        repo.display()
    ))
    .unwrap();
    let worker = Fake::new(Script::Hang);
    let (log, buf) = Log::buffer(false);
    let mut r = Runner::new(&origin, Token::new(TOKEN), settings, timing(), log)
        .await
        .unwrap();
    r.set_probe_waits(Duration::from_secs(1), Duration::from_secs(2));
    r.enable_work(work_setup(&d.0, &worker));
    let status = r.status();
    let (stop, rx) = watch::channel(false);
    let held = control::hold(&store.dir, &origin).unwrap();
    let served = tokio::spawn({
        let (status, stop, rx) = (status.clone(), stop.clone(), rx.clone());
        async move { control::serve(&held.listener, status, stop, rx).await }
    });
    let done = tokio::spawn(r.run(rx));
    let worker_state = || {
        let st = status.lock().unwrap();
        st.workers.first().map(|w| w.state.clone())
    };
    until("no worker", &buf, || {
        worker_state().as_deref() == Some("working")
    })
    .await;
    let waits = "core#2".to_string();
    assert!(status.lock().unwrap().would_take.contains(&waits));

    let from = b.count();
    let refused_at = tokio::time::Instant::now();
    b.too_old();
    let slot_free = || worker_state().as_deref() == Some("idle");
    until("the slot is not free", &buf, slot_free).await;
    assert!(worker.seen()[0].killed, "the worker was not stopped");
    // The pool is looked at every 50 ms: time enough to claim task 2.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let secs = refused_at.elapsed().as_secs() as usize;
    let sent = b.count() - from;
    let text = buf.text();
    assert!(!text.contains("taking core#2"), "{text}");
    // At most three requests under way at the first refusal (a poll, a presence report, a
    // tick), then a probe after 1 s and one every 2 s. Without the gate: over ten a second.
    assert!(sent <= 3 + 1 + secs / 2, "{sent} requests in {secs} s");
    // Said once by the ticks, not every 200 ms.
    let said = text.matches("no lease is renewed while").count();
    assert_eq!(said, 1, "{text}");

    let (code, out, err) = cosmea(&d.0, &["runner", "status", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    let v = &v["clientVersion"];
    assert_eq!(
        (&v["state"], &v["minimum"]),
        (&json!("too_old"), &json!("9.1.0"))
    );
    assert_eq!(v["version"], VERSION);
    let since = v["since"].as_str().unwrap();
    let (_, out, _) = cosmea(&d.0, &["runner", "status"]).await;
    let line = format!(
        "refused:    since {since}: {}; no work is taken\n",
        too_old_text(VERSION, Some("9.1.0"))
    );
    assert!(out.contains(&line), "{out}");

    b.allow();
    let claims = || b.answered(from, "POST /v1/teams/core/tasks/2/claim").len();
    until("task 2 is not claimed", &buf, || claims() == 1).await;
    let written = b.answered(from, "POST /v1/teams/core/tasks/1/");
    assert!(written.is_empty(), "written for task 1: {written:?}");
    let (_, out, _) = cosmea(&d.0, &["runner", "status", "--json"]).await;
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["clientVersion"]["state"], "ok");
    let (_, out, _) = cosmea(&d.0, &["runner", "status"]).await;
    assert!(!out.contains("refused:"), "{out}");
    assert!(!done.is_finished(), "the runner ended");
    stop.send(true).unwrap();
    done.await.unwrap().unwrap();
    served.await.unwrap();
}
