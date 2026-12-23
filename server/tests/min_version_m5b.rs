//! Stage M5b against a real PostgreSQL: `min_client_version` refuses older `cosmea` clients with
//! 426 on every route but `/health`, `/ready` and `/version`, before anything is read or written.
//!
//! ann issues and holds tasks through two runners: `old` (the one whose client is too old) and
//! `new`. Requests without a `User-Agent` set the board up. Skipped without `BBARIT_TEST_PG_URL`
//! (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use barycenter::accounts::Account;
use barycenter::client_version::ClientVersion;
use barycenter::config::{Config, Source};
use barycenter::db::{Db, Mode};
use barycenter::sweeper::sweep_once;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;
use uuid::Uuid;

const MINIMUM: &str = "0.5.0";
const OLD: &str = "cosmea/0.4.9";
const REFUSED: &str = r#"{"error":"client_too_old","minimum":"0.5.0"}"#;
const TASKS: &str = "/v1/teams/nebula/tasks";

struct TmpDir(PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct F {
    t: T,
    _dir: TmpDir,
    ann: Account,
    old: String,
    new: String,
}

/// A server with the minimum [`MINIMUM`].
async fn fx(url: &str, edit: impl FnOnce(&mut Config)) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m5b-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "min_client_version = \"{MINIMUM}\"\n[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "bc_m5b", &extra, edit).await;
    barycenter::artifacts::init(t.cfg.artifacts.as_ref().unwrap()).unwrap();
    let ann = account(&t.db, "annissuer", false).await;
    let (_, old) = runner(&t.db, &ann, "old-laptop").await;
    let (_, new) = runner(&t.db, &ann, "new-desktop").await;
    F {
        t,
        _dir: dir,
        ann,
        old,
        new,
    }
}

/// The server restarted with another minimum: a second router and pool over the same database.
fn restarted(f: &F, minimum: Option<&str>) -> Router {
    let mut cfg = f.t.cfg.clone();
    cfg.min_client_version = minimum.map(|m| m.parse().unwrap());
    app_for(&Arc::new(Db::connect_lazy(&cfg, Mode::Serve)), &cfg)
}

/// One request; `ua` and `tok` are left out when None.
#[derive(Clone)]
struct Req {
    name: &'static str,
    method: &'static str,
    path: String,
    headers: Vec<(&'static str, String)>,
    body: Option<String>,
    /// The answer when the client is not refused.
    works: u16,
}

impl Req {
    fn json(
        name: &'static str,
        method: &'static str,
        path: String,
        body: Value,
        works: u16,
    ) -> Req {
        Req {
            name,
            method,
            path,
            headers: vec![("content-type", "application/json".into())],
            body: (!body.is_null()).then(|| body.to_string()),
            works,
        }
    }

    async fn send(&self, app: &Router, ua: Option<&str>, tok: Option<&str>) -> Res {
        let mut h = self.headers.clone();
        h.extend(ua.map(|v| ("user-agent", v.to_string())));
        h.extend(tok.map(|v| ("authorization", format!("Bearer {v}"))));
        send(app, self.method, &self.path, &h, self.body.clone()).await
    }
}

fn get_req(path: &str) -> Req {
    Req::json("read", "GET", path.into(), Value::Null, 200)
}

/// A request that must succeed, without a `User-Agent`; its JSON.
async fn ok(app: &Router, tok: &str, method: &'static str, path: &str, body: Value) -> Value {
    let r = Req::json("setup", method, path.into(), body, 0)
        .send(app, None, Some(tok))
        .await;
    assert!(r.status.is_success(), "{method} {path}: {}", r.body);
    r.json()
}

async fn add(app: &Router, tok: &str, body: Value) -> i64 {
    let v = ok(app, tok, "POST", TASKS, body).await;
    v["task"]["seq"].as_i64().unwrap()
}

async fn claim(app: &Router, tok: &str, n: i64) -> i64 {
    let v = ok(app, tok, "POST", &format!("{TASKS}/{n}/claim"), json!({})).await;
    v["leaseEpoch"].as_i64().unwrap()
}

fn tick(f: &F, n: i64, epoch: i64) -> Req {
    let body = json!({ "alive": [f.ann.uid.to_string()],
        "tasks": [{ "team": "nebula", "seq": n, "leaseEpoch": epoch }] });
    Req::json("lease tick", "POST", "/v1/leases/tick".into(), body, 200)
}

/// One request per way into the server, each valid for the runner `old`, which holds a task.
async fn requests(f: &F) -> Vec<Req> {
    let app = &f.t.app;
    let held = add(app, &f.old, json!({ "title": "held", "review": true })).await;
    let epoch = claim(app, &f.old, held).await;
    let open = add(app, &f.old, json!({ "title": "open" })).await;
    let bundle = json!({ "title": "bundle", "workspace": "bundle", "review": true });
    let bundle = add(app, &f.old, bundle).await;
    let data = "base bundle";
    let sum: String = Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut mcp = Req::json(
        "mcp",
        "POST",
        "/mcp".into(),
        json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": "task_list", "arguments": { "team": "nebula" } } }),
        200,
    );
    mcp.headers.extend([
        ("accept", "application/json, text/event-stream".to_string()),
        ("mcp-protocol-version", "2025-11-25".to_string()),
    ]);
    vec![
        get_req(TASKS),
        Req::json(
            "claim",
            "POST",
            format!("{TASKS}/{open}/claim"),
            json!({}),
            200,
        ),
        tick(f, held, epoch),
        Req::json(
            "submit",
            "POST",
            format!("{TASKS}/{held}/submit"),
            json!({ "leaseEpoch": epoch, "result": { "summary": "finished" } }),
            200,
        ),
        mcp,
        Req::json(
            "device code",
            "POST",
            "/auth/device/code".into(),
            json!({ "runner_name": "tablet", "client_name": "cosmea", "client_version": "0.4.9" }),
            200,
        ),
        Req {
            name: "artifact upload",
            method: "POST",
            path: format!("{TASKS}/{bundle}/artifacts/base"),
            headers: vec![
                ("x-artifact-sha256", sum),
                ("x-artifact-size", data.len().to_string()),
            ],
            body: Some(data.into()),
            works: 201,
        },
    ]
}

/// Forget every sign of life, so that the next authenticated request would write one.
async fn forget_use(db: &Db) {
    for sql in [
        "UPDATE @@.access_tokens SET last_used_at = NULL",
        "UPDATE @@.runners SET last_seen_at = NULL",
        "UPDATE @@.accounts SET last_seen_at = NULL",
    ] {
        sqlx::query(&db.s(sql)).execute(&db.pool).await.unwrap();
    }
}

/// How many of ann's tokens, runners and accounts show a use.
async fn uses(db: &Db) -> i64 {
    count(
        db,
        "SELECT (SELECT count(*) FROM @@.access_tokens WHERE last_used_at IS NOT NULL)
              + (SELECT count(*) FROM @@.runners WHERE last_seen_at IS NOT NULL)
              + (SELECT count(*) FROM @@.accounts WHERE last_seen_at IS NOT NULL)",
    )
    .await
}

/// Every table of the schema with its row count and a digest of its rows.
async fn everything(db: &Db) -> Vec<(String, i64, String)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
         WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY 1",
    )
    .bind(&db.schema)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert!(tables.len() > 10, "{tables:?}");
    let mut out = Vec::new();
    for t in tables {
        let (n, digest): (i64, String) = sqlx::query_as(&db.s(&format!(
            "SELECT count(*), md5(coalesce(string_agg(x::text, '|' ORDER BY x::text), ''))
             FROM @@.\"{t}\" x"
        )))
        .fetch_one(&db.pool)
        .await
        .unwrap();
        out.push((t, n, digest));
    }
    out
}

fn assert_refused(what: &str, r: &Res) {
    assert_eq!(r.status, 426, "{what}: {}", r.body);
    assert_eq!(r.body, REFUSED, "{what}");
    assert_eq!(r.headers["content-type"], "application/json", "{what}");
    assert!(r.headers.contains_key("x-request-id"), "{what}");
}

/// Below the minimum every way in is refused with the one body, although each request carries a
/// valid token and would work; no table of the schema changes, not even the times of last use.
/// The same requests at the minimum then do work and record the use (so the refusals were due to
/// the version alone).
#[tokio::test]
async fn an_old_client_is_refused_everywhere_and_nothing_is_written() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let reqs = requests(&f).await;
    forget_use(db).await;
    let before = everything(db).await;
    for q in &reqs {
        assert_refused(q.name, &q.send(app, Some(OLD), Some(&f.old)).await);
    }
    // Pages, sign-in, unknown paths and wrong methods are no way around it; a body over the limit
    // is refused for the version, not read or measured first.
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/account"),
        ("GET", "/auth/providers"),
        ("GET", "/v1/stream"),
        ("GET", "/nope"),
        ("GET", "/version/"),
        ("DELETE", TASKS),
    ] {
        let q = Req::json("other", method, path.into(), Value::Null, 0);
        assert_refused(path, &q.send(app, Some(OLD), Some(&f.old)).await);
    }
    let mut big = reqs[1].clone();
    big.body = Some("x".repeat(70 * 1024));
    big.headers
        .push(("content-length", (70 * 1024).to_string()));
    assert_refused("big", &big.send(app, Some(OLD), Some(&f.old)).await);
    assert_eq!(everything(db).await, before);
    assert_eq!(uses(db).await, 0);

    for q in &reqs {
        let r = q.send(app, Some("cosmea/0.5.0"), Some(&f.old)).await;
        assert_eq!(r.status.as_u16(), q.works, "{}: {}", q.name, r.body);
    }
    assert_ne!(everything(db).await, before);
    // The token, its runner and its account.
    assert_eq!(uses(db).await, 3);
}

/// The three open paths answer a too-old client, and `/version` names the minimum in force.
#[tokio::test]
async fn health_ready_and_version_answer_an_old_client() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    for (path, key, want) in [
        ("/health", "status", "ok"),
        ("/ready", "status", "ready"),
        ("/version", "minClientVersion", MINIMUM),
    ] {
        let r = get_req(path).send(&f.t.app, Some(OLD), None).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        assert_eq!(r.json()[key], want, "{path}: {}", r.body);
    }
}

/// At the minimum and above, an answer equals the one of a server without the setting, and the
/// use of the token is recorded.
#[tokio::test]
async fn at_the_minimum_and_above_nothing_changes() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let n = add(&f.t.app, &f.new, json!({ "title": "one" })).await;
    let without = restarted(&f, None);
    let read = get_req(&format!("{TASKS}/{n}"));
    let want = read.send(&without, Some(OLD), Some(&f.old)).await;
    assert_eq!(want.status, 200, "{}", want.body);
    for ua in [
        "cosmea/0.5.0",
        "cosmea/0.5",
        "cosmea/0.5.0.1",
        "cosmea/0.10.0",
        "cosmea/1",
        "cosmea/0.5.0 (macos)",
    ] {
        forget_use(&f.t.db).await;
        let r = read.send(&f.t.app, Some(ua), Some(&f.old)).await;
        assert_eq!((r.status, &r.body), (want.status, &want.body), "{ua}");
        assert_eq!(uses(&f.t.db).await, 3, "{ua}");
        // Without a token it is the usual 401, not a 426.
        let r = read.send(&f.t.app, Some(ua), None).await;
        assert_eq!(r.status, 401, "{ua}: {}", r.body);
    }
}

/// A `cosmea/` name without a readable version counts as too old; a request without the name is
/// somebody else's client and passes.
#[tokio::test]
async fn unreadable_versions_are_refused_and_foreign_clients_pass() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let me = get_req("/v1/me");
    for ua in [
        "cosmea/",
        "cosmea/abc",
        "cosmea/1.x",
        "cosmea/0.1.0-rc1",
        "cosmea/9.0.0-rc1",
        "cosmea/v1.0.0",
        "cosmea/ 9.0.0",
        "cosmea/9.0.0.0.0",
    ] {
        assert_refused(ua, &me.send(&f.t.app, Some(ua), Some(&f.old)).await);
    }
    for ua in [
        None,
        Some("claude-code/2.1"),
        Some("Mozilla/5.0"),
        Some("Cosmea/0.0.1"),
        Some("xcosmea/0.0.1"),
        Some("cosmea"),
    ] {
        let r = me.send(&f.t.app, ua, Some(&f.old)).await;
        assert_eq!(r.status, 200, "{ua:?}: {}", r.body);
    }
}

fn v(s: &str) -> ClientVersion {
    s.parse().unwrap()
}

/// Parts compare as numbers, not as text, and missing parts are 0.
#[test]
fn versions_compare_as_numbers_per_part() {
    assert!(v("0.10.0") > v("0.9.0"));
    assert_eq!(v("0.10"), v("0.10.0"));
    assert!(v("1") > v("0.99.99"));
    assert!(v("0.1.0.1") > v("0.1"));
    assert_eq!(v("999999999.0.0.0"), v("999999999"));
}

/// More than 4 parts, more than 9 digits, empty parts and anything but digits are no version.
#[test]
fn anything_else_is_not_a_version() {
    for bad in [
        "",
        ".",
        "1.",
        ".1",
        "1..2",
        "1.2.3.4.5",
        "1234567890",
        "0.1234567890",
        "v1.0.0",
        "1.x",
        "0.1.0-rc1",
        "0.1.0+b1",
        " 1.0",
        "1.0 ",
        "+1",
        "-1",
        "\u{0661}",
    ] {
        assert!(bad.parse::<ClientVersion>().is_err(), "{bad:?}");
    }
}

/// The refusal holds two keys and no address (a server must not send clients to a download).
#[tokio::test]
async fn the_refusal_names_the_minimum_and_no_address() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let r = get_req("/v1/me").send(&f.t.app, Some(OLD), None).await;
    assert_eq!(r.status, 426);
    let body = r.json();
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["error", "minimum"]);
    for address in ["http", "://", "www"] {
        assert!(!r.body.contains(address), "{}", r.body);
    }
    assert!(!r.headers.contains_key("location"));
}

/// A runner that becomes too old while it holds a task: its lease ticks are refused and are no
/// sign of life, so the sweeper hands the task back after the (shortened) time and a runner with
/// a current client claims it.
#[tokio::test]
async fn a_refused_runners_task_returns_to_the_list_for_another_runner() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| c.rescue_after_secs = 2).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let n = add(app, &f.new, json!({ "title": "handed back" })).await;
    let epoch = claim(app, &f.old, n).await;
    let tick = tick(&f, n, epoch);
    // The control: accepted ticks keep the task held past that time.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        let r = tick.send(app, Some("cosmea/0.5.0"), Some(&f.old)).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(sweep_once(db).await.unwrap().rescued, 0);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let start = Instant::now();
    loop {
        assert_refused("tick", &tick.send(app, Some(OLD), Some(&f.old)).await);
        if sweep_once(db).await.unwrap().rescued == 1 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "never rescued");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let claim = Req::json(
        "claim",
        "POST",
        format!("{TASKS}/{n}/claim"),
        json!({}),
        200,
    );
    assert_refused("claim", &claim.send(app, Some(OLD), Some(&f.old)).await);
    let r = claim.send(app, Some("cosmea/0.5.0"), Some(&f.new)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["leaseEpoch"], epoch + 1, "{}", r.body);
}

/// The server restarted with a lower minimum, or without one, lets the same client back in.
#[tokio::test]
async fn a_restart_with_a_lower_minimum_lets_the_client_back_in() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let me = get_req("/v1/me");
    assert_refused("before", &me.send(&f.t.app, Some(OLD), Some(&f.old)).await);
    for minimum in [Some("0.4"), None] {
        let app = restarted(&f, minimum);
        let r = me.send(&app, Some(OLD), Some(&f.old)).await;
        assert_eq!(r.status, 200, "{minimum:?}: {}", r.body);
        let r = get_req("/version").send(&app, None, None).await;
        assert_eq!(r.json()["minClientVersion"], json!(minimum), "{}", r.body);
    }
}

/// The setting comes from the file or the environment (which wins); a value that is not a version
/// stops the start with the setting named.
#[test]
fn the_setting_must_be_a_version() {
    let load = |env: Option<&str>, file: Option<&str>| {
        let mut e = HashMap::from([(
            "BARYCENTER_DATABASE_URL".to_string(),
            "postgres://barycenter:change-me@127.0.0.1:1/barycenter".to_string(),
        )]);
        if let Some(v) = env {
            e.insert("BARYCENTER_MIN_CLIENT_VERSION".into(), v.into());
        }
        let text = file.map(|v| format!("min_client_version = \"{v}\"\n"));
        Config::from_sources(&e, text.as_deref(), Some("b.toml"))
    };
    assert_eq!(load(None, None).unwrap().min_client_version, None);
    let c = load(None, Some("0.10")).unwrap();
    assert_eq!(c.min_client_version, Some(v("0.10.0")));
    assert_eq!(c.source("min_client_version"), Source::File);
    let c = load(Some("0.11.0"), Some("0.10")).unwrap();
    assert_eq!(c.min_client_version, Some(v("0.11")));
    assert_eq!(c.source("min_client_version"), Source::Env);
    for bad in ["v1.0.0", "0.1.0-rc1", "1.2.3.4.5", "latest"] {
        let e = load(Some(bad), None).unwrap_err();
        assert!(e.contains("BARYCENTER_MIN_CLIENT_VERSION"), "{e}");
        assert!(e.contains(bad), "{e}");
        let e = load(None, Some(bad)).unwrap_err();
        assert!(e.contains("min_client_version"), "{e}");
    }
    assert!(load(None, Some("")).is_err());
}
