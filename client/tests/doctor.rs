//! `cosmea doctor` and `cosmea status` as security properties: nothing secret is
//! printed, nothing changes on disk or on the server, only the configured server is asked, and a
//! product is started only when it is safe, with fixed arguments and a small environment.
//!
//! No real product is ever started: every run gets a `PATH` of folders of fake programs. The
//! server is a real Barycenter (PostgreSQL, `BBARIT_TEST_PG_URL`; a missing one is a failure
//! with `BBARIT_TEST_PG_REQUIRED=1`) or one that records what it is asked.
#![cfg(unix)]

#[path = "../../server/tests/support/schema.rs"]
#[allow(dead_code)]
mod schema;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State as Shared;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{self, AppState, Limits, Readiness, ServeOptions};
use barycenter::web::SignIn;
use cosmea::api::VERSION;
use cosmea::credentials::{Entry, Store, IN_WORKER};
use cosmea::doctor::{self, Check, Options, Report, State};
use cosmea::login;
use cosmea::runner::log::Log;
use cosmea::runner::settings::Settings;
use cosmea::runner::worker::claude::{ENV_ALLOW, ENV_SET};
use cosmea::runner::{control, Runner, Timing};
use cosmea::Token;
use serde_json::{json, Value};
use sqlx::Connection;
use tokio::io::AsyncWriteExt;
use tokio::sync::{oneshot, watch};

/// Shaped like a token, never issued by anything.
const FAKE_TOKEN: &str = "cosmea_fakefake_NOTREALNOTREALNOTREALNOTREAL";
/// How long something that must happen may take (a loaded CI machine is slow).
const WAIT: Duration = Duration::from_secs(60);

/// Every check id, in the order of the report.
const IDS: [&str; 15] = [
    "config_folder",
    "signed_in",
    "token_place",
    "server",
    "version",
    "account",
    "settings",
    "runner",
    "product_claude",
    "product_codex",
    "product_gemini",
    "accept",
    "memory",
    "container",
    "service",
];

// ---- A computer: a config folder, a PATH folder, a home ----

/// A private folder (short: socket paths are limited), removed at the end: `cfg` is the config
/// folder (not made here), `bin` the `PATH`, `out` where fake programs write.
struct Computer {
    root: PathBuf,
}

impl Computer {
    fn new() -> Computer {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("cd-{}", &id[..10]));
        fs::create_dir(&root).unwrap();
        chmod(&root, 0o700);
        let c = Computer { root };
        for d in ["bin", "out"] {
            fs::create_dir(c.at(d)).unwrap();
            chmod(&c.at(d), 0o755);
        }
        c
    }

    /// With healthy fake products, signed in to `server`.
    fn signed_in(server: &str, token: &str) -> Computer {
        let c = Computer::new();
        c.healthy_products();
        c.sign_in(server, token);
        c
    }

    fn sign_in(&self, server: &str, token: &str) {
        let entry = Entry {
            token: Token::new(token),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        self.store().put(server, entry).unwrap();
        // Made by the sign-in, not by doctor: without it a doctor that locks is seen.
        let _ = fs::remove_file(self.at("cfg").join(cosmea::credentials::LOCK));
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn store(&self) -> Store {
        Store::new(self.at("cfg"))
    }

    /// A shell script `dir/name`. `PATH` is only the test's folder: absolute programs only.
    fn program(&self, dir: &str, name: &str, body: &str) -> PathBuf {
        let p = self.at(dir).join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        chmod(&p, 0o755);
        p
    }

    fn healthy_products(&self) {
        self.program(
            "bin",
            "claude",
            r#"case "$1" in
--version) echo "2.1.325 (Claude Code)";;
auth) echo '{"loggedIn": true, "email": "marker-person@example.com", "orgName": "MARKER-ORG"}';;
esac
echo MARKER-CLAUDE-STDERR >&2"#,
        );
        self.program(
            "bin",
            "codex",
            r#"case "$1" in
--version) echo "codex-cli 0.77.0";;
login) echo "Logged in using an API key - MARKER-CODEX-KEY sk-MARKER0123456789012345";;
esac
echo MARKER-CODEX-STDERR >&2"#,
        );
        self.program("bin", "gemini", "echo 0.21.0");
    }

    fn settings(&self, text: &str) -> PathBuf {
        let p = self.at("cfg").join("runner.toml");
        fs::write(&p, text).unwrap();
        chmod(&p, 0o600);
        p
    }

    /// `doctor::run` with `bin` as the whole `PATH`; the report keeps the rules of every report.
    async fn doctor(&self) -> Report {
        self.doctor_with(|_| ()).await
    }

    async fn doctor_with(&self, change: impl FnOnce(&mut Options)) -> Report {
        let mut o = Options {
            store: self.store(),
            server: None,
            config: None,
            path: Some(self.at("bin").into()),
            home: Some(self.root.clone()),
        };
        change(&mut o);
        let r = doctor::run(o).await;
        well_formed(&r.json());
        r
    }

    /// The built program with this computer's folders and nothing else in its environment.
    async fn cosmea(&self, args: &[&str]) -> Ran {
        self.cosmea_with(args, &[]).await
    }

    async fn cosmea_with(&self, args: &[&str], env: &[(&str, &OsStr)]) -> Ran {
        self.cosmea_in(&self.root, args, env).await
    }

    async fn cosmea_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Ran {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"))
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &self.root)
            .env("COSMEA_CONFIG_DIR", self.at("cfg"))
            .env("PATH", self.at("bin"))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Nothing reads it: a product that could would show it in its log.
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(b"MARKER-STDIN\n").await;
        drop(stdin);
        let out = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("cosmea ends")
            .unwrap();
        Ran {
            code: out.status.code().unwrap_or(-1),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    /// The `--json` report, checked against the rules of every report.
    fn report(&self) -> Value {
        let v: Value = serde_json::from_str(&self.out).unwrap_or_else(|e| {
            panic!("not one JSON value ({e}):\n{}\n{}", self.out, self.err);
        });
        well_formed(&v);
        let failed = v["ok"] == false;
        assert_eq!(self.code, i32::from(failed), "{v}\n{}", self.err);
        assert_eq!(self.err.is_empty(), !failed, "{}", self.err);
        v
    }
}

fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

fn check<'a>(r: &'a Report, id: &str) -> &'a Check {
    r.checks.iter().find(|c| c.id == id).unwrap()
}

/// The check `id` of a `--json` report.
fn entry<'a>(v: &'a Value, id: &str) -> &'a Value {
    let checks = v["checks"].as_array().unwrap();
    checks.iter().find(|c| c["id"] == id).unwrap()
}

/// What holds for every report: the documented keys and ids, one-line texts without control
/// characters, one fix for each failed check and none for others.
fn well_formed(v: &Value) {
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(keys(v), ["checks", "ok", "server", "version"]);
    assert_eq!(v["version"], VERSION);
    let checks = v["checks"].as_array().unwrap();
    let ids: Vec<_> = checks.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, IDS);
    let mut failed = false;
    for c in checks {
        assert_eq!(keys(c), ["fix", "id", "required", "state", "text"], "{c}");
        let one_line = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
        assert!(one_line(c["text"].as_str().unwrap()), "{c}");
        match c["state"].as_str().unwrap() {
            "failed" => {
                failed = true;
                assert_eq!(c["required"], true, "{c}");
                assert!(c["fix"].as_str().is_some_and(one_line), "{c}");
            }
            "ok" | "note" | "skipped" => assert!(c["fix"].is_null(), "{c}"),
            s => panic!("state {s:?}"),
        }
    }
    assert_eq!(v["ok"], !failed);
}

/// Everything below `root` (and itself): kind and mode, owner, inode, size, both change times,
/// content. Empty when there is no `root`.
type Tree = BTreeMap<PathBuf, (u32, u32, u64, u64, (i64, i64), (i64, i64), Vec<u8>)>;

fn tree(root: &Path) -> Tree {
    let mut out = Tree::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(p) = todo.pop() {
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        let content = if m.is_file() {
            fs::read(&p).unwrap()
        } else {
            Vec::new()
        };
        if m.is_dir() {
            todo.extend(fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        }
        let v = (
            m.mode(),
            m.uid(),
            m.ino(),
            m.size(),
            (m.mtime(), m.mtime_nsec()),
            (m.ctime(), m.ctime_nsec()),
            content,
        );
        out.insert(p, v);
    }
    out
}

fn assert_same_tree(before: &Tree, after: &Tree) {
    let names = |t: &Tree| t.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(before), names(after));
    for (p, v) in before {
        assert_eq!(v, &after[p], "{} changed", p.display());
    }
}

fn assert_absent(markers: &[&str], what: &str, text: &str) {
    for m in markers {
        assert!(!text.contains(m), "{what} holds {m:?}:\n{text}");
    }
}

/// [`assert_absent`] in the text of `r` in every language.
fn assert_absent_in_text(markers: &[&str], r: &Report) {
    use cosmea::help_i18n::Lang;
    for lang in [Lang::En, Lang::Ko, Lang::Ja] {
        assert_absent(markers, "the text", &r.text_in(lang));
    }
}

// ---- A real Barycenter (as in `min_version.rs`) ----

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
    db: Db,
    stop: Option<oneshot::Sender<()>>,
    schema: schema::SchemaGuard,
}

impl Barycenter {
    async fn start(url: &str, minimum: Option<&str>) -> Barycenter {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let guard = schema::fresh_schema(url, "bc_dr");
        let env: HashMap<String, String> = [
            ("BARYCENTER_DATABASE_URL".to_string(), url.to_string()),
            ("BARYCENTER_SCHEMA".to_string(), guard.name.clone()),
        ]
        .into_iter()
        .collect();
        let toml = format!(
            "public_url = \"{origin}\"\nallowed_email_domains = [\"example.com\"]\n[github]\nclient_id = \"gh-client\"\nclient_secret = \"not-real-not-real\"\ntoken_url = \"http://127.0.0.1:9/token\"\n"
        );
        let mut cfg = Config::from_sources(&env, Some(&toml), Some("t.toml")).unwrap();
        let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
        barycenter::migrate::apply(&mdb).await.unwrap();
        mdb.pool.close().await;
        cfg.min_client_version = minimum.map(|m| m.parse().unwrap());
        let ready = Arc::new(Readiness::new(true));
        let app = http::router_with(
            AppState {
                db: Arc::new(Db::connect_lazy(&cfg, Mode::Serve)),
                ready: ready.clone(),
            },
            Limits {
                request_timeout: Duration::from_secs(20),
                body_limit: 64 * 1024,
            },
            SignIn::from_config(&cfg).unwrap(),
        );
        let (stop, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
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
        Barycenter {
            origin,
            db: Db::connect_lazy(&cfg, Mode::Serve),
            stop: Some(stop),
            schema: guard,
        }
    }

    /// A computer's token of a new account.
    async fn token(&self) -> String {
        let db = &self.db;
        let mut c = db.pool.acquire().await.unwrap();
        let mut tx = c.begin().await.unwrap();
        let ctx = Ctx::read(&mut tx, "test").await.unwrap();
        let a = accounts::create_account(
            db,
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
        let (_, t) = accounts::create_runner(db, &mut tx, &ctx, Actor::default(), a.uid, "desk")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        t.expose().to_string()
    }

    /// Every row of every table, as sorted JSON text, without the one thing a signed-in read
    /// may write: when the token, the computer and the account were last seen.
    async fn tables(&self) -> BTreeMap<String, Vec<String>> {
        let names: Vec<String> =
            sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname = $1")
                .bind(&self.schema.name)
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
        assert!(names.len() > 10, "{names:?}");
        let mut out = BTreeMap::new();
        for table in names {
            let row = match table.as_str() {
                "access_tokens" => "(to_jsonb(x) - 'last_used_at')::text",
                "runners" | "accounts" => "(to_jsonb(x) - 'last_seen_at')::text",
                _ => "row_to_json(x)::text",
            };
            let sql = self.db.s(&format!("SELECT {row} FROM @@.\"{table}\" x"));
            let mut rows: Vec<String> = sqlx::query_scalar(&sql)
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
            rows.sort();
            out.insert(table, rows);
        }
        out
    }

    /// How many tokens were ever used.
    async fn used_tokens(&self) -> i64 {
        let sql = "SELECT count(*) FROM @@.access_tokens WHERE last_used_at IS NOT NULL";
        sqlx::query_scalar(&self.db.s(sql))
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
    }
}

impl Drop for Barycenter {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

// ---- A server that records what it is asked ----

#[derive(Debug, Clone, PartialEq)]
struct Asked {
    /// `METHOD path?query`.
    what: String,
    headers: HeaderMap,
    body: usize,
}

struct Recorder {
    asked: Mutex<Vec<Asked>>,
    /// Status, `Location` and body for `/version` and for everything else.
    version: (u16, String, String),
    me: (u16, String, String),
}

type R = Arc<Recorder>;

fn good_version() -> (u16, String, String) {
    let v = json!({ "name": "barycenter", "version": "9.9.9", "minClientVersion": null });
    (200, String::new(), v.to_string())
}

fn good_me() -> (u16, String, String) {
    let v = json!({
        "account": { "nickname": "ada", "role": "member", "email": "marker-person@example.com" },
        "runner": { "name": "desk", "tokenPrefix": "MARKER-PREFIX" },
    });
    (200, String::new(), v.to_string())
}

impl Recorder {
    async fn serve(version: (u16, String, String), me: (u16, String, String)) -> (R, String) {
        let r = Arc::new(Recorder {
            asked: Mutex::default(),
            version,
            me,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(record).with_state(r.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (r, origin)
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    fn whats(&self) -> Vec<String> {
        self.asked().into_iter().map(|a| a.what).collect()
    }
}

async fn record(
    Shared(r): Shared<R>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (status, location, text) = if uri.path() == "/version" {
        r.version.clone()
    } else {
        r.me.clone()
    };
    r.asked.lock().unwrap().push(Asked {
        what: format!("{method} {uri}"),
        headers,
        body: body.len(),
    });
    let mut out = HeaderMap::new();
    out.insert("content-type", "application/json".parse().unwrap());
    if !location.is_empty() {
        out.insert("location", location.parse().unwrap());
    }
    (StatusCode::from_u16(status).unwrap(), out, text).into_response()
}

// ---- 1. No secret is printed ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_token_address_or_product_answer_is_printed() {
    let Some(url) = pg_url() else { return };
    let srv = Barycenter::start(&url, None).await;
    let token = srv.token().await;
    let c = Computer::signed_in(&srv.origin, &token);
    // Beside the credentials: a second sign-in, a copy of the file, a comment in the settings.
    c.sign_in("https://other.example.com", FAKE_TOKEN);
    fs::write(c.at("cfg").join("credentials.toml.bak"), "MARKER-COPY").unwrap();
    c.settings(&format!(
        "server = \"{}\"\nteams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n# MARKER-COMMENT\n",
        srv.origin
    ));
    let mut parts = token.splitn(3, '_');
    let (prefix, secret) = (parts.nth(1).unwrap(), parts.next().unwrap());
    assert!(prefix.len() == 8 && secret.len() >= 16);
    let markers = [
        token.as_str(),
        prefix,
        secret,
        FAKE_TOKEN,
        "fakefake",
        "NOTREAL",
        "@example.com",
        "MARKER",
    ];

    let r = c.doctor().await;
    assert!(!r.failed(), "{}", r.text());
    // No unit file under this computer's home: said, and no service manager is asked.
    let s = check(&r, "service");
    assert_eq!(s.state, State::Note, "{}", r.text());
    assert!(s.text.starts_with("not installed"), "{}", r.text());
    // The products did answer with the markers: their sign-in was read.
    for id in ["product_claude", "product_codex"] {
        assert!(check(&r, id).text.ends_with(", signed in"), "{}", r.text());
    }
    assert_absent_in_text(&markers, &r);
    assert_absent(&markers, "the JSON", &r.json().to_string());

    for args in [&["doctor"][..], &["doctor", "--json"]] {
        let ran = c.cosmea(args).await;
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
        assert!(ran.out.contains("signed in to "), "{}", ran.out);
        assert_absent(&markers, "stdout", &ran.out);
        assert_absent(&markers, "stderr", &ran.err);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_file_or_a_server_that_echoes_the_token_puts_no_secret_in_the_report() {
    // The server puts the token in every answer.
    let version = json!({ "version": format!("1 {FAKE_TOKEN}") }).to_string();
    let error = json!({ "error": format!("bad token {FAKE_TOKEN}") }).to_string();
    let (_rec, origin) = Recorder::serve(
        (200, String::new(), version),
        (500, String::new(), error.clone()),
    )
    .await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let markers = ["NOTREAL", "MARKER"];
    let bad = [
        // The settings: a syntax error in a line that holds a secret.
        (
            "runner.toml",
            format!("server = \"{origin}\"\nkey = MARKER-SETTINGS {FAKE_TOKEN}\n"),
            "settings",
        ),
        // The credentials file: the same.
        (
            "credentials.toml",
            format!("token = MARKER-CREDENTIALS {FAKE_TOKEN}\n"),
            "signed_in",
        ),
    ];
    let r = c.doctor().await;
    assert_eq!(check(&r, "account").state, State::Failed, "{}", r.text());
    assert_absent_in_text(&markers, &r);
    for (file, text, id) in bad {
        let p = c.at("cfg").join(file);
        fs::write(&p, text).unwrap();
        chmod(&p, 0o600);
        let r = c.doctor().await;
        assert_eq!(check(&r, id).state, State::Failed, "{}", r.text());
        assert_absent_in_text(&markers, &r);
        assert_absent(&markers, "the JSON", &r.json().to_string());
        let ran = c.cosmea(&["doctor"]).await;
        assert_eq!(ran.code, 1);
        assert_absent(&markers, "stdout", &ran.out);
        assert_absent(&markers, "stderr", &ran.err);
    }
}

// ---- 2. Nothing changes on disk ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_on_disk_changes_signed_in_or_not() {
    let (_rec, origin) = Recorder::serve(good_version(), good_me()).await;
    // Signed in, with settings.
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    c.settings("teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n");
    // An empty config folder.
    let empty = Computer::new();
    empty.healthy_products();
    fs::create_dir(empty.at("cfg")).unwrap();
    chmod(&empty.at("cfg"), 0o700);
    // None at all.
    let none = Computer::new();
    none.healthy_products();
    for (c, failed) in [(&c, false), (&empty, true), (&none, true)] {
        // The whole folder: the config, the PATH folder and the program's HOME.
        let before = tree(&c.root);
        assert!(before.len() >= 6);
        let r = c.doctor().await;
        assert_eq!(r.failed(), failed, "{}", r.text());
        assert_same_tree(&before, &tree(&c.root));
        let ran = c.cosmea(&["doctor"]).await;
        assert_eq!(ran.code, i32::from(failed), "{}{}", ran.out, ran.err);
        let ran = c.cosmea(&["doctor", "--json"]).await;
        assert_eq!(ran.report()["ok"], !failed);
        c.cosmea(&["status"]).await;
        assert_same_tree(&before, &tree(&c.root));
    }
    assert!(!none.at("cfg").exists());
}

// ---- 3. The server: only what a signed-in read causes ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_table_of_the_server_changes() {
    let Some(url) = pg_url() else { return };
    let srv = Barycenter::start(&url, None).await;
    let c = Computer::signed_in(&srv.origin, &srv.token().await);
    let before = srv.tables().await;
    assert_eq!(srv.used_tokens().await, 0);
    let r = c.doctor().await;
    assert!(!r.failed(), "{}", r.text());
    assert_eq!(
        check(&r, "account").text,
        "ada (member), this computer is \"desk\""
    );
    assert!(check(&r, "version").text.contains("sets no minimum"));
    // It was a signed-in read, and nothing but its time was written.
    assert_eq!(srv.used_tokens().await, 1);
    assert_eq!(srv.tables().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_needs_a_newer_version_is_said_and_unchanged() {
    let Some(url) = pg_url() else { return };
    let srv = Barycenter::start(&url, Some("999.0")).await;
    let c = Computer::signed_in(&srv.origin, &srv.token().await);
    let before = srv.tables().await;
    let r = c.doctor().await;
    assert!(r.failed());
    assert_eq!(r.failures(), 1, "{}", r.text());
    assert_eq!(check(&r, "server").state, State::Ok);
    assert_eq!(check(&r, "version").state, State::Failed);
    let fix = check(&r, "version").fix.as_ref().unwrap();
    assert!(
        fix.contains("999.0") && fix.contains("update cosmea"),
        "{fix}"
    );
    assert_eq!(check(&r, "account").state, State::Skipped);
    // A failed check, not the "too old" of a refused command (3).
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    assert_eq!(entry(&v, "version")["state"], "failed");
    assert_eq!(srv.used_tokens().await, 0);
    assert_eq!(srv.tables().await, before);
}

// ---- 4. Only the configured server, only two requests ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_run_sends_get_version_and_the_read_of_whoami_and_nothing_else() {
    let (rec, origin) = Recorder::serve(good_version(), good_me()).await;
    let (other, elsewhere) = Recorder::serve(good_version(), good_me()).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    c.sign_in(&elsewhere, FAKE_TOKEN);
    let r = c.doctor_with(|o| o.server = Some(origin.clone())).await;
    assert!(!r.failed(), "{}", r.text());
    let asked = rec.asked();
    assert_eq!(rec.whats(), ["GET /version", "GET /v1/me"]);
    assert!(asked.iter().all(|a| a.body == 0));
    let version = format!("{:?}", asked[0].headers);
    assert!(!asked[0].headers.contains_key("authorization"));
    assert_absent(&["NOTREAL", "fakefake"], "the /version request", &version);
    // Header for header what `cosmea whoami` sends.
    login::whoami(Some(&origin), &c.store()).await.unwrap();
    assert_eq!(rec.asked()[2], asked[1]);

    // The program itself, with a proxy set that is another server.
    let proxy = OsStr::new(&elsewhere);
    let env = [
        ("http_proxy", proxy),
        ("HTTP_PROXY", proxy),
        ("ALL_PROXY", proxy),
    ];
    let args = ["doctor", "--json", "--server", &origin];
    let v = c.cosmea_with(&args, &env).await.report();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(rec.whats()[3..], ["GET /version", "GET /v1/me"]);
    assert_eq!(other.whats(), [""; 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_is_not_followed() {
    let (other, elsewhere) = Recorder::serve(good_version(), good_me()).await;
    let to = |path: &str| (302, format!("{elsewhere}{path}"), String::new());
    let (rec, origin) = Recorder::serve(to("/version"), to("/v1/me")).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let r = c.doctor().await;
    assert_eq!(rec.whats(), ["GET /version", "GET /v1/me"]);
    assert_eq!(other.whats(), [""; 0]);
    assert_eq!(check(&r, "server").state, State::Failed);
    assert_eq!(check(&r, "version").state, State::Skipped);
    assert_eq!(check(&r, "account").state, State::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_is_down_is_said_and_later_checks_are_skipped() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let started = Instant::now();
    let r = c.doctor().await;
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(r.failures(), 1, "{}", r.text());
    assert_eq!(check(&r, "server").state, State::Failed);
    for id in ["version", "account"] {
        assert_eq!(check(&r, id).state, State::Skipped, "{id}");
    }
}

// ---- 5. Products ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_healthy_products_path_version_and_sign_in_are_shown() {
    let c = Computer::new();
    c.healthy_products();
    let r = c.doctor().await;
    let bin = c.at("bin");
    let line = |name: &str, rest: &str| format!("{}, {rest}", bin.join(name).display());
    let text = |r: &Report, id: &str| check(r, id).text.clone();
    assert_eq!(
        text(&r, "product_claude"),
        line("claude", "version 2.1.325, signed in")
    );
    assert_eq!(
        text(&r, "product_codex"),
        line("codex", "version 0.77.0, signed in")
    );
    assert!(text(&r, "product_gemini")
        .starts_with(&line("gemini", "version 0.21.0, sign-in state not read")));
    for id in ["product_claude", "product_codex", "product_gemini"] {
        assert_eq!(check(&r, id).state, State::Ok, "{id}");
    }

    // Signed out: the codex answer is its exit code, whatever it prints.
    c.program(
        "bin",
        "claude",
        r#"[ "$1" = auth ] && { echo '{"loggedIn": false}'; exit 1; }; echo 2.1.325"#,
    );
    c.program(
        "bin",
        "codex",
        r#"[ "$1" = login ] && { echo "Logged in"; exit 1; }; echo 0.77.0"#,
    );
    let r = c.doctor().await;
    assert_eq!(
        text(&r, "product_claude"),
        line("claude", "version 2.1.325, not signed in")
    );
    assert_eq!(
        text(&r, "product_codex"),
        line("codex", "version 0.77.0, not signed in (or not readable)")
    );
    for id in ["product_claude", "product_codex"] {
        assert_eq!(check(&r, id).state, State::Note, "{id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_accept_line_says_what_other_accounts_tasks_this_computer_would_take() {
    let c = Computer::new();
    c.healthy_products();
    const BASE: &str = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    let own =
        "no other account's tasks, only this account's own (the default, [accept] scope = \"own\")";
    // No settings file, and the default table: nothing from other accounts, never a failure.
    let r = c.doctor().await;
    let a = check(&r, "accept");
    assert_eq!((a.state, a.required), (State::Note, false), "{}", r.text());
    assert!(
        a.text.contains("no settings file: the default"),
        "{}",
        a.text
    );
    fs::create_dir(c.at("cfg")).unwrap();
    chmod(&c.at("cfg"), 0o700);
    c.settings(&format!("{BASE}[accept]\nscope = \"own\"\n"));
    let r = c.doctor().await;
    assert_eq!(check(&r, "accept").text, own);

    // same_company on a personal subscription (the fake prints no plan): not met, and why.
    let wide =
        format!("{BASE}[accept]\nscope = \"any\"\nclasses = [\"read\"]\nsame_company = true\n");
    c.settings(&wide);
    let r = c.doctor().await;
    let a = check(&r, "accept");
    assert_eq!(a.state, State::Note, "{}", r.text());
    assert!(a.text.starts_with("[accept] scope = \"any\" takes other accounts' tasks only with a model sign-in kind that is read and is not a personal subscription"), "{}", a.text);
    assert!(
        a.text.contains("model sign-in kind here: consumer (read (no API key, cloud or company plan named)); this computer does not meet it: takes own account's tasks only; not taken: consumer plan: same_company = true has no effect"),
        "{}",
        a.text
    );
    // Only the sign-in fails here (this computer is not signed in); never the accept line.
    let failed: Vec<&str> = r
        .checks
        .iter()
        .filter(|c| c.state == State::Failed)
        .map(|c| c.id)
        .collect();
    assert_eq!(failed, ["signed_in"], "{}", r.text());

    // The same settings with a company plan: met, same company only.
    c.program(
        "bin",
        "claude",
        r#"[ "$1" = auth ] && { echo '{"loggedIn": true, "subscriptionType": "team"}'; exit 0; }; echo 2.1.325"#,
    );
    let r = c.doctor().await;
    let a = check(&r, "accept");
    assert!(
        a.text.ends_with("model sign-in kind here: company (read); this computer meets it: takes other accounts' read (workspace none), same company only"),
        "{}",
        a.text
    );

    // A settings file the runner would not start with: said, the settings check fails.
    c.settings(&format!("{BASE}[accept]\nscope = \"everyone\"\n"));
    let r = c.doctor().await;
    assert_eq!(check(&r, "settings").state, State::Failed);
    let a = check(&r, "accept");
    assert_eq!(
        (a.state, a.text.as_str()),
        (
            State::Skipped,
            "not read: the runner would not start with this settings file (see settings)"
        )
    );
    assert!(!a.text.contains("everyone"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_gets_fixed_arguments_a_small_environment_and_no_input() {
    let c = Computer::new();
    for name in ["claude", "codex", "gemini"] {
        // `[ -t 0 ]` and `cat` say what the standard input is.
        let log = c.at("out").join(name);
        c.program(
            "bin",
            name,
            &format!(
                "{{ echo \"call:$#:$*\"; echo \"cwd:$(pwd)\"; [ -t 0 ] && echo terminal; echo \"stdin:$(/bin/cat)\"; /usr/bin/env | while IFS= read -r l; do printf 'env:%s\\n' \"$l\"; done; }} >> '{}' 2>&1\necho 1.0",
                log.display()
            ),
        );
    }
    let open = c.at("open");
    fs::create_dir(&open).unwrap();
    chmod(&open, 0o777);
    let bin = c.at("bin");
    let path = format!("{}:some/relative:{}", bin.display(), open.display());
    let marker = OsStr::new("MARKER-ENV");
    let mut env: Vec<(&str, &OsStr)> = [
        "COSMEA_DOCTOR_TEST_SECRET",
        "COSMEA_TOKEN_STORE",
        "AWS_SECRET_ACCESS_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GITHUB_TOKEN",
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "BASH_ENV",
        "ENV",
        "LD_LIBRARY_PATH",
    ]
    .map(|k| (k, marker))
    .to_vec();
    env.retain(|(k, _)| *k != "COSMEA_TOKEN_STORE");
    env.push(("PATH", OsStr::new(&path)));
    env.push(("LANG", OsStr::new("C")));
    c.cosmea_with(&["doctor", "--json"], &env).await.report();

    let calls: [(&str, &[&str]); 3] = [
        ("claude", &["1:--version", "2:auth status"]),
        ("codex", &["1:--version", "2:login status"]),
        ("gemini", &["1:--version"]),
    ];
    for (name, want) in calls {
        let log = fs::read_to_string(c.at("out").join(name)).unwrap();
        let of =
            |key: &str| -> Vec<&str> { log.lines().filter_map(|l| l.strip_prefix(key)).collect() };
        assert_eq!(of("call:"), want, "{name}");
        assert_eq!(of("cwd:"), vec!["/"; want.len()], "{name}");
        assert_eq!(of("stdin:"), vec![""; want.len()], "{name}");
        assert_absent(&["MARKER", "terminal"], name, &log);
        let vars = of("env:");
        assert!(vars.contains(&"LANG=C"), "{log}");
        for v in vars {
            let (k, value) = v.split_once('=').unwrap();
            let shell_makes = ["PWD", "OLDPWD", "SHLVL", "_"].contains(&k);
            let set = ENV_SET.iter().any(|(s, _)| *s == k);
            assert!(shell_makes || set || ENV_ALLOW.contains(&k), "{name}: {v}");
            // Neither the relative folder nor the one everybody can write.
            assert!(k != "PATH" || Path::new(value) == bin, "{name}: {v}");
        }
    }
}

/// Also a server that accepts and never answers: both limits run at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_and_a_server_that_never_answer_are_given_up() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let pids = c.at("out").join("pids");
    c.program(
        "bin",
        "claude",
        &format!(
            "echo $$ >> '{0}'\n/bin/sleep 600 &\necho $! >> '{0}'\nexec /bin/sleep 600",
            pids.display()
        ),
    );
    let started = Instant::now();
    let r = c.doctor().await;
    let took = started.elapsed();
    // Two calls of 10 s each.
    assert!(took < Duration::from_secs(45), "{took:?}");
    let claude = check(&r, "product_claude");
    assert_eq!(claude.state, State::Note);
    assert!(
        claude.text.contains("not read (it timed out)"),
        "{}",
        claude.text
    );
    assert!(check(&r, "product_codex").text.ends_with(", signed in"));
    assert_eq!(check(&r, "server").state, State::Failed);
    assert_eq!(check(&r, "account").state, State::Skipped);

    // The programs and what they started are gone.
    let pids = fs::read_to_string(&pids).unwrap();
    let pids: Vec<u32> = pids.lines().map(|l| l.parse().unwrap()).collect();
    assert!(pids.len() >= 2, "{pids:?}");
    let end = Instant::now() + WAIT;
    for p in pids {
        let alive = || {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", &format!("kill -0 {p}")])
                .stderr(Stdio::null());
            c.status().unwrap().success()
        };
        while alive() {
            assert!(Instant::now() < end, "process {p} is still there");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_that_prints_megabytes_does_not_grow_the_report() {
    let c = Computer::new();
    c.healthy_products();
    let flood = "/usr/bin/yes FLOODFLOODFLOOD | /usr/bin/head -c 8000000";
    c.program("bin", "claude", flood);
    c.program("bin", "codex", &format!("{flood}\n{flood} >&2"));
    let started = Instant::now();
    let r = c.doctor().await;
    assert!(started.elapsed() < Duration::from_secs(40));
    let text = r.text();
    assert!(text.len() < 6 * 1024, "{} bytes", text.len());
    assert_absent_in_text(&["FLOOD"], &r);
    assert!(
        check(&r, "product_claude").text.contains("over 16 KiB"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_found_through_a_relative_path_is_not_started() {
    let c = Computer::new();
    c.healthy_products();
    let started = c.at("out").join("started");
    fs::create_dir(c.at("rel")).unwrap();
    chmod(&c.at("rel"), 0o755);
    let body = format!("echo started > '{}'\necho 1.0", started.display());
    c.program("rel", "claude", &body);
    let bin = c.at("bin");
    // A named folder, and an empty entry: the current folder. The good one comes later.
    for (cwd, first) in [(c.root.clone(), "rel"), (c.at("rel"), "")] {
        let path = format!("{first}:{}", bin.display());
        let env = [("PATH", OsStr::new(&path))];
        let v = c
            .cosmea_in(&cwd, &["doctor", "--json"], &env)
            .await
            .report();
        let claude = entry(&v, "product_claude");
        assert_eq!(claude["state"], "failed", "{claude}");
        assert!(
            claude["text"].as_str().unwrap().contains("not started"),
            "{claude}"
        );
        assert!(
            claude["fix"].as_str().unwrap().contains("from PATH"),
            "{claude}"
        );
        assert_eq!(entry(&v, "product_codex")["state"], "ok");
        assert!(!started.exists(), "it was started");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_in_a_folder_everybody_can_write_is_not_started() {
    let c = Computer::new();
    let started = c.at("out").join("started");
    let body = format!("echo started > '{}'\necho 1.0", started.display());
    for name in ["claude", "codex", "gemini"] {
        c.program("bin", name, &body);
    }
    chmod(&c.at("bin"), 0o777);
    let r = c.doctor().await;
    for id in ["product_claude", "product_codex", "product_gemini"] {
        let p = check(&r, id);
        assert_eq!(p.state, State::Failed, "{p:?}");
        assert!(p.text.contains("was not started"), "{p:?}");
        assert!(p.fix.as_ref().unwrap().contains("chmod o-w"), "{p:?}");
    }
    assert!(!started.exists(), "it was started");
    // The same program once the folder is closed: the mode was the reason.
    chmod(&c.at("bin"), 0o755);
    assert_eq!(check(&c.doctor().await, "product_gemini").state, State::Ok);
    assert!(started.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_a_hostile_version_line_only_a_version_is_shown() {
    let c = Computer::new();
    c.healthy_products();
    let long = "x".repeat(3000);
    for (first, want) in [
        ("", "version not read (its first line holds none)"),
        ("MARKER 1.2.3", "version 1.2.3"),
    ] {
        c.program(
            "bin",
            "gemini",
            &format!(
                r"printf '{first} \033[31mred\033[0m\007\033]0;title\007\r\302\233 marker-person@example.com {FAKE_TOKEN} {long}\nMARKER-SECOND 9.9 ok  server  fine\n'"
            ),
        );
        let r = c.doctor().await;
        let gemini = c.at("bin").join("gemini");
        assert_eq!(
            check(&r, "product_gemini").text,
            format!(
                "{}, {want}, sign-in state not read (Gemini CLI has no command for it)",
                gemini.display()
            )
        );
        assert_absent_in_text(&["@example.com", "NOTREAL", "MARKER"], &r);
    }
}

/// `kill` is run after every started program, to end what it left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_planted_on_path_is_not_started() {
    let c = Computer::new();
    c.healthy_products();
    let started = c.at("out").join("kill-started");
    let rel = c.at("rel");
    fs::create_dir(&rel).unwrap();
    chmod(&rel, 0o755);
    c.program("rel", "kill", &format!("echo x > '{}'", started.display()));
    let bin = c.at("bin");
    // The current folder, by name and as an empty entry, and an absolute one.
    for first in [".", "", rel.to_str().unwrap()] {
        let path = format!("{first}:{}", bin.display());
        let env = [("PATH", OsStr::new(&path))];
        let ran = c.cosmea_in(&rel, &["doctor", "--json"], &env).await;
        let v = ran.report();
        assert_eq!(entry(&v, "product_claude")["state"], "ok", "{v}");
        assert!(!started.exists(), "started with PATH={path}");
    }
}

// ---- 6. The report ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_file_named_on_the_command_line_must_exist() {
    let (_rec, origin) = Recorder::serve(good_version(), good_me()).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["server"], origin);
    assert!(entry(&v, "settings")["text"]
        .as_str()
        .unwrap()
        .contains("defaults"));
    let none = c.at("none.toml").display().to_string();
    let v = c
        .cosmea(&["doctor", "--json", "--config", &none])
        .await
        .report();
    assert_eq!(v["ok"], false);
    let s = entry(&v, "settings");
    assert_eq!(s["state"], "failed");
    assert!(s["fix"].as_str().unwrap().contains(&none), "{s}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_is_refused_as_whoami_refuses_it() {
    let (rec, origin) = Recorder::serve(good_version(), good_me()).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let started = c.at("out").join("started");
    c.program(
        "bin",
        "claude",
        &format!("echo x > '{}'", started.display()),
    );
    let env = [("COSMEA_WORKER", OsStr::new("1"))];
    for args in [
        &["whoami"][..],
        &["doctor"],
        &["doctor", "--json"],
        &["status"],
        &["status", "--json"],
    ] {
        let ran = c.cosmea_with(args, &env).await;
        assert_eq!(ran.code, 1, "{args:?}");
        assert_eq!(ran.err, format!("cosmea: {IN_WORKER}\n"), "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
    }
    assert_eq!(rec.whats(), [""; 0]);
    assert!(!started.exists());
}

// ---- 7. `cosmea status` ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_without_a_runner_is_the_version_and_runner_status() {
    let (rec, origin) = Recorder::serve(good_version(), good_me()).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let old = c.cosmea(&["runner", "status"]).await;
    let new = c.cosmea(&["status"]).await;
    assert_eq!((old.code, new.code), (0, 0), "{}{}", old.err, new.err);
    assert!(old.out.contains("no runner is running for "), "{}", old.out);
    assert_eq!(new.out, format!("version:    {VERSION}\n{}", old.out));
    let old = c.cosmea(&["runner", "status", "--json"]).await;
    let new = c.cosmea(&["status", "--json"]).await;
    assert_eq!(new.out, old.out);
    let v: Value = serde_json::from_str(&new.out).unwrap();
    assert_eq!(v, json!({ "running": false, "server": origin }));
    assert_eq!(rec.whats(), [""; 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_doctor_see_a_running_runner() {
    let Some(url) = pg_url() else { return };
    let srv = Barycenter::start(&url, None).await;
    let token = srv.token().await;
    let c = Computer::signed_in(&srv.origin, &token);
    let settings = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    let timing = Timing {
        poll: Duration::from_millis(100),
        presence: Duration::from_millis(500),
        stream_idle: Duration::from_secs(30),
        backoff_min: Duration::from_millis(100),
        backoff_max: Duration::from_millis(300),
        stream_healthy_after: Duration::from_secs(30),
    };
    let (log, buf) = Log::buffer(false);
    let settings = Settings::parse(settings).unwrap();
    let r = Runner::new(&srv.origin, Token::new(token), settings, timing, log)
        .await
        .unwrap();
    let status = r.status();
    let (stop, rx) = watch::channel(false);
    let held = control::hold(&c.at("cfg"), &srv.origin).unwrap();
    let served = tokio::spawn({
        let (status, stop, rx) = (status.clone(), stop.clone(), rx.clone());
        async move { control::serve(&held.listener, status, stop, rx).await }
    });
    let done = tokio::spawn(r.run(rx));
    let end = Instant::now() + WAIT;
    while status.lock().unwrap().mode != "stream" {
        assert!(Instant::now() < end, "not following:\n{}", buf.text());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let before = tree(&c.root);
    let ran = c.cosmea(&["status"]).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    let first = format!(
        "version:    {VERSION} (accepted)\nserver:     {}\n",
        srv.origin
    );
    assert!(ran.out.starts_with(&first), "{}", ran.out);
    let ran = c.cosmea(&["status", "--json"]).await;
    let v: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(v["running"], true);
    let r = c.doctor().await;
    assert_eq!(
        check(&r, "runner").text,
        format!("a runner is running (cosmea {VERSION}, accepted by the server)")
    );
    // Asking changes nothing beside a running runner either, and does not stop it.
    assert_same_tree(&before, &tree(&c.root));
    assert!(!done.is_finished(), "the runner ended");
    stop.send(true).unwrap();
    done.await.unwrap().unwrap();
    served.await.unwrap();
}

// ---- 8. The container runtime ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_container_runtime_is_asked_only_in_container_mode() {
    let (_rec, origin) = Recorder::serve(good_version(), good_me()).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let log = c.at("out").join("docker");
    let docker = |end: &str| {
        c.program(
            "bin",
            "docker",
            &format!(
                "echo \"$1 $DOCKER_CONFIG\" >> '{}'\ncase \"$1\" in\ncontext) echo unix:///nonexistent/fake.sock;;\nversion) {end};;\nesac",
                log.display()
            ),
        );
    };
    docker("echo 27.0.1");
    let base = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    c.settings(base);
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    assert_eq!(entry(&v, "container")["state"], "skipped");
    assert!(!log.exists(), "docker was started in host mode");

    let key = c.at("cfg").join("model-key");
    fs::write(&key, "MARKER-MODEL-KEY").unwrap();
    chmod(&key, 0o600);
    c.settings(&format!(
        "{base}[isolation]\nmode = \"container\"\nimage = \"example/worker@sha256:{}\"\n[egress]\ncredential = \"api_key\"\napi_key_file = \"{}\"\n",
        "0".repeat(64),
        key.display()
    ));
    let before = tree(&c.at("cfg"));
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    assert_absent(&["MARKER"], "the report", &v.to_string());
    let s = entry(&v, "container");
    assert_eq!(s["state"], "ok", "{v}");
    assert!(s["text"].as_str().unwrap().contains("27.0.1"), "{s}");
    // Two reading calls, the second without the user's configuration.
    let calls = fs::read_to_string(&log).unwrap();
    let calls: Vec<_> = calls.lines().collect();
    assert_eq!(calls, ["context ", "version /nonexistent/cosmea-doctor"]);

    docker("echo 'Cannot connect' >&2; exit 1");
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    let s = entry(&v, "container");
    assert_eq!(s["state"], "failed", "{v}");
    assert!(s["fix"].as_str().unwrap().contains("runtime"), "{s}");
    assert_same_tree(&before, &tree(&c.at("cfg")));
}

/// Signed in nowhere, with settings that ask for container mode with this `docker`: a name, or
/// a path below the computer's folder.
fn container_mode(docker: &str) -> Computer {
    let c = Computer::new();
    c.healthy_products();
    fs::create_dir(c.at("cfg")).unwrap();
    chmod(&c.at("cfg"), 0o700);
    let key = c.at("cfg").join("model-key");
    fs::write(&key, "MARKER-MODEL-KEY").unwrap();
    chmod(&key, 0o600);
    let docker = if docker.contains('/') {
        c.at(docker)
    } else {
        docker.into()
    };
    c.settings(&format!(
        "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n[isolation]\nmode = \"container\"\nimage = \"example/worker@sha256:{}\"\ndocker = \"{}\"\n[egress]\ncredential = \"api_key\"\napi_key_file = \"{}\"\n",
        "0".repeat(64),
        docker.display(),
        key.display()
    ));
    c
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_docker_given_by_its_path_is_judged_like_a_product() {
    let c = container_mode("open/docker");
    let docker = c.at("open/docker");
    let started = c.at("out").join("started");
    let open = docker.parent().unwrap();
    fs::create_dir_all(open).unwrap();
    fs::write(
        &docker,
        format!(
            "#!/bin/sh\necho \"PATH=$PATH\" >> '{}'\ncase \"$1\" in\ncontext) echo unix:///nonexistent/fake.sock;;\nversion) echo 27.0.1;;\nesac\n",
            started.display()
        ),
    )
    .unwrap();
    chmod(&docker, 0o755);
    let path = format!("rel:{}", c.at("bin").display());
    let env = [("PATH", OsStr::new(&path))];
    for (what, mode) in [(open, 0o755), (docker.as_path(), 0o755)] {
        chmod(what, 0o777);
        let v = c.cosmea_with(&["doctor", "--json"], &env).await.report();
        let s = entry(&v, "container");
        assert_eq!(s["state"], "failed", "{s}");
        assert!(s["text"].as_str().unwrap().contains("was not started"));
        let fix = format!("run `chmod o-w '{}'`", what.display());
        assert_eq!(s["fix"], fix);
        assert!(!started.exists(), "it was started");
        chmod(what, mode);
    }
    let v = c.cosmea_with(&["doctor", "--json"], &env).await.report();
    assert_eq!(entry(&v, "container")["state"], "ok", "{v}");
    // Both calls got only the safe entries of PATH.
    let line = format!("PATH={}\n", c.at("bin").display());
    assert_eq!(fs::read_to_string(&started).unwrap(), line.repeat(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_docker_that_hangs_is_given_up() {
    let c = container_mode("docker");
    let pids = c.at("out").join("pids");
    c.program(
        "bin",
        "docker",
        &format!(
            "echo $$ >> '{0}'\n/bin/sleep 600 &\necho $! >> '{0}'\nexec /bin/sleep 600",
            pids.display()
        ),
    );
    let started = Instant::now();
    let v = c.cosmea(&["doctor", "--json"]).await.report();
    // One call of 20 s: the second is not made.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(40), "{took:?}");
    let s = entry(&v, "container");
    assert_eq!(s["state"], "failed", "{s}");
    let text = s["text"].as_str().unwrap();
    assert!(text.ends_with("did not answer in time"), "{text}");
    // What it started is gone too.
    let pids = fs::read_to_string(&pids).unwrap();
    assert_eq!(pids.lines().count(), 2, "{pids}");
    let end = Instant::now() + WAIT;
    for p in pids.lines() {
        let mut kill = std::process::Command::new("/bin/kill");
        kill.args(["-0", p]).stderr(Stdio::null());
        while kill.status().unwrap().success() {
            assert!(Instant::now() < end, "process {p} is still there");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_docker_says_or_its_address_holds_is_printed() {
    let c = container_mode("docker");
    let remote = "tcp://ci:MARKERPW@10.0.0.5:2376";
    let local = "echo unix:///nonexistent/fake.sock";
    let fails = "echo MARKER-OUT; echo MARKER-ERR >&2; exit 1";
    let to_remote = format!("echo {remote}");
    // `DOCKER_HOST`, what `context` and `version` do, the state and the end of the text.
    for (host, context, version, state, want) in [
        (
            Some(remote),
            local,
            "echo 27.0.1",
            "failed",
            "names a remote one)",
        ),
        (
            None,
            &to_remote,
            "echo 27.0.1",
            "failed",
            "names a remote one)",
        ),
        (
            None,
            fails,
            "echo 27.0.1",
            "failed",
            "docker context inspect failed",
        ),
        (
            None,
            local,
            fails,
            "failed",
            "did not answer (is it running?)",
        ),
        (
            None,
            local,
            "echo MARKER 27",
            "ok",
            "(server version not read)",
        ),
        (
            None,
            local,
            "echo MARKER 27.0.1",
            "ok",
            "(server version 27.0.1)",
        ),
    ] {
        c.program(
            "bin",
            "docker",
            &format!("case \"$1\" in\ncontext) {context};;\nversion) {version};;\nesac"),
        );
        let env: Vec<_> = host
            .iter()
            .map(|h| ("DOCKER_HOST", OsStr::new(h)))
            .collect();
        let ran = c.cosmea_with(&["doctor", "--json"], &env).await;
        let v = ran.report();
        let s = entry(&v, "container");
        assert_eq!(s["state"], state, "{s}");
        assert!(s["text"].as_str().unwrap().ends_with(want), "{want}: {s}");
        assert_absent(&["MARKER", "10.0.0.5"], "the JSON", &ran.out);
        for lang in ["en", "ko", "ja"] {
            let mut env = env.clone();
            env.push(("COSMEA_LANG", OsStr::new(lang)));
            let ran = c.cosmea_with(&["doctor"], &env).await;
            assert_absent(&["MARKER", "10.0.0.5"], "the text", &ran.out);
            assert_absent(&["MARKER", "10.0.0.5"], "stderr", &ran.err);
        }
    }
}

// ---- 9. Words of others ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_values_and_server_errors_are_not_quoted() {
    // Put together here, so that no scanner takes it for a real key.
    let key = format!("{}_{}", "ghp", "MARKER".repeat(6));
    let error = json!({ "error": format!("no: {key}"), "message": key }).to_string();
    let version = json!({ "version": format!("{key} 1.4.2 {key}"), "minClientVersion": key });
    let (_rec, origin) = Recorder::serve(
        (200, String::new(), version.to_string()),
        (503, String::new(), error),
    )
    .await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let base = "teams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n";
    c.settings(&format!(
        "{base}[[remote]]\npush = false\nurl = \"https://{key}:x-oauth-basic@github.com/o/r\"\n"
    ));
    let markers = ["MARKER", "ghp_"];
    let v = c.cosmea(&["doctor", "--json"]).await;
    assert_absent(&markers, "the JSON", &v.out);
    let v = v.report();
    assert_eq!(entry(&v, "settings")["state"], "failed");
    assert_eq!(
        entry(&v, "server")["text"],
        format!("{origin} answers (version 1.4.2)")
    );
    assert_eq!(
        entry(&v, "account")["text"],
        format!("{origin}: it gave no account (HTTP 503)")
    );
    // An address given by hand, refused with its password.
    let given = format!("http://u:{key}@board.example.com");
    let runs = [&["doctor", "--server", &given][..], &["doctor"]];
    for (args, lang) in runs
        .iter()
        .flat_map(|args| ["en", "ko", "ja"].map(|lang| (*args, lang)))
    {
        let env = [("COSMEA_LANG", OsStr::new(lang))];
        let ran = c.cosmea_with(args, &env).await;
        assert_eq!(ran.code, 1);
        assert_absent(&markers, "stdout", &ran.out);
        assert_absent(&markers, "stderr", &ran.err);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_any_config_folder_there_is_still_a_report() {
    let c = Computer::new();
    let none = OsStr::new("");
    let env = [("HOME", none), ("COSMEA_CONFIG_DIR", none)];
    let v = c.cosmea_with(&["doctor", "--json"], &env).await.report();
    assert_eq!(v["ok"], false);
    let s = entry(&v, "config_folder");
    assert_eq!(s["state"], "failed", "{s}");
    assert!(s["fix"].as_str().unwrap().contains("COSMEA_CONFIG_DIR"));
    let ran = c.cosmea_with(&["doctor"], &env).await;
    assert_eq!(ran.code, 1);
    assert!(ran.out.contains("\nFAILED   config_folder"), "{}", ran.out);
}

// ---- 10. `cosmea runner status --task` ----

/// A board whose every authed answer is this task.
fn task_answer(repository: Value) -> (u16, String, String) {
    let t = json!({ "task": {
        "seq": 12, "state": "review", "repository": repository, "workspace": "local",
        "result": { "branch": "agent/core-12-0a1b2c3d", "commit": "0123456789abcdef0123456789abcdef01234567",
                    "summary": "MARKER-SUMMARY" },
    }});
    (200, String::new(), t.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_status_task_prints_the_local_path_without_a_runner_and_nothing_secret() {
    let (rec, origin) = Recorder::serve(good_version(), task_answer(json!("app"))).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let app = c.at("src-app");
    fs::create_dir_all(app.join(".git")).unwrap();
    fs::create_dir_all(c.at("src-other").join(".git")).unwrap();
    c.settings(&format!(
        "server = \"{origin}\"\nteams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n# MARKER-COMMENT\n\n[[repositories]]\nname = \"other\"\npath = \"{}\"\n\n[[repositories]]\nname = \"app\"\npath = \"{}\"\n",
        c.at("src-other").display(),
        app.display()
    ));
    let markers = [FAKE_TOKEN, "fakefake", "NOTREAL", "MARKER", "src-other"];
    let before = tree(&c.at("cfg"));

    let ran = c.cosmea(&["runner", "status", "--task", "core#12"]).await;
    assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
    assert_eq!(
        ran.out,
        format!(
            "task: core#12\nrepository: app\npath: {}\nbranch: agent/core-12-0a1b2c3d\ncommit: 0123456789abcdef0123456789abcdef01234567\n",
            app.display()
        )
    );
    let ran = c
        .cosmea(&["runner", "status", "--task", "core#12", "--json"])
        .await;
    assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
    let v: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        v,
        json!({ "task": "core#12", "repository": "app", "path": app.to_string_lossy(),
                "available": true, "branch": "agent/core-12-0a1b2c3d",
                "commit": "0123456789abcdef0123456789abcdef01234567" })
    );
    for out in [&ran.out, &ran.err] {
        assert_absent(&markers, "the output", out);
    }
    // Only the task is read, and nothing is sent or written.
    assert_eq!(
        rec.whats(),
        ["GET /v1/teams/core/tasks/12", "GET /v1/teams/core/tasks/12"]
    );
    assert!(rec.asked().iter().all(|a| a.body == 0));
    assert_same_tree(&before, &tree(&c.at("cfg")));

    // A bad task is said before anything is asked.
    let ran = c.cosmea(&["runner", "status", "--task", "core/12"]).await;
    assert_ne!(ran.code, 0);
    assert!(ran.err.contains("<team>#<n>"), "{}", ran.err);
    assert_eq!(rec.whats().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_status_task_explains_in_the_language_asked_for() {
    let t = json!({ "task": {
        "seq": 12, "state": "review", "repository": "app", "workspace": "fork",
        "result": { "branch": "--upload-pack=x", "commit": "0123abcd" },
    }});
    let (_rec, origin) = Recorder::serve(good_version(), (200, String::new(), t.to_string())).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let app = c.at("src-app");
    fs::create_dir_all(&app).unwrap();
    c.settings(&format!(
        "server = \"{origin}\"\nteams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n\n[[repositories]]\nname = \"app\"\npath = \"{}\"\n",
        app.display()
    ));
    let args = ["runner", "status", "--task", "core#12", "--json"];
    let mut json = Vec::new();
    for (lang, gone, branch, remote, note) in [
        (
            "en",
            "not a git checkout now",
            "not shown (the result names one that is not a plain branch name)",
            "none (the task has no result with a remote)",
            "the branch of a fork task is on the remote its result names, not in this checkout",
        ),
        (
            "ko",
            "지금은 git 체크아웃이 아닙니다",
            "표시하지 않습니다(결과에 적힌 값이 일반적인 브랜치 이름이 아닙니다)",
            "없습니다(작업에 원격이 있는 결과가 없습니다)",
            "fork 작업의 브랜치는 이 체크아웃이 아니라 결과에 적힌 원격에 있습니다",
        ),
        (
            "ja",
            "現在は git のチェックアウトではありません",
            "表示しません(結果にある値が通常のブランチ名ではありません)",
            "ありません(タスクにリモートのある結果がありません)",
            "fork タスクのブランチは、このチェックアウトではなく、結果にあるリモートにあります",
        ),
    ] {
        let env = [("COSMEA_LANG", OsStr::new(lang))];
        let ran = c.cosmea_with(&args[..4], &env).await;
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
        assert_eq!(
            ran.out,
            format!(
                "task: core#12\nrepository: app\npath: {} ({gone})\nbranch: {branch}\ncommit: 0123abcd\nremote: {remote}\nnote: {note}\n",
                app.display()
            )
        );
        let ran = c.cosmea_with(&args, &env).await;
        assert_eq!(ran.code, 0, "{}{}", ran.out, ran.err);
        json.push(ran.out);
    }
    assert!(json[0].contains("the branch of a fork task"), "{}", json[0]);
    assert!(json.iter().all(|j| *j == json[0]), "{json:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_status_task_says_when_the_repository_is_not_here_or_not_named() {
    for (repository, said) in [
        (
            json!("elsewhere"),
            "\"elsewhere\", which has no [[repositories]] entry in this computer's runner settings",
        ),
        (Value::Null, "names no repository"),
    ] {
        let (_rec, origin) = Recorder::serve(good_version(), task_answer(repository)).await;
        let c = Computer::signed_in(&origin, FAKE_TOKEN);
        fs::create_dir_all(c.at("src-app").join(".git")).unwrap();
        c.settings(&format!(
            "server = \"{origin}\"\nteams = [\"core\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n\n[[repositories]]\nname = \"app\"\npath = \"{}\"\n",
            c.at("src-app").display()
        ));
        let ran = c.cosmea(&["runner", "status", "--task", "core#12"]).await;
        assert_ne!(ran.code, 0, "{}", ran.out);
        assert!(ran.out.is_empty(), "{}", ran.out);
        assert!(ran.err.contains(said), "{}", ran.err);
        assert_absent(&["src-app", "NOTREAL"], "stderr", &ran.err);
    }
    // Without settings there is no path to give: said.
    let (rec, origin) = Recorder::serve(good_version(), task_answer(json!("app"))).await;
    let c = Computer::signed_in(&origin, FAKE_TOKEN);
    let ran = c.cosmea(&["runner", "status", "--task", "core#12"]).await;
    assert_ne!(ran.code, 0);
    assert!(ran.err.contains("no runner settings at "), "{}", ran.err);
    assert_eq!(rec.whats(), [""; 0]);
}
