//! `cosmea init` as security properties: every file it writes is one the runner
//! accepts, an existing one is never changed, nothing outside cosmea's own folder changes, no
//! secret is asked for, and without a terminal every choice must be named. In section 9,
//! the other products are changed through their own commands only; the service (section 10)
//! is installed only after a yes, and never by a real launchd or systemd.
//!
//! No real product and no real server: `PATH` is an empty folder or one with scripts that stand
//! in for the products and record how they are started, and the board is a small local server
//! that records what it is asked and signs everybody in.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State as Shared;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use cosmea::credentials::{Entry, Store, ENV_WORKER, IN_WORKER};
use cosmea::init::{self, Ask, Flags, Limits, Options, Product, Question, STEPS};
use cosmea::login::Prompt;
use cosmea::runner::service::{Host, Kind, Manager, ManagerState, Surroundings, Unit, NOT_AS_ROOT};
use cosmea::runner::settings::{FirstFile, Settings, MAX_TEAMS, POOL_MAX, TASK_TYPES};
use cosmea::runner::worker::claude::{ENV_ALLOW, ENV_SET};
use cosmea::skill;
use cosmea::token_store::Mode;
use cosmea::Token;
use serde_json::{json, Value};

/// Shaped like a token, never issued by anything.
const FAKE_TOKEN: &str = "cosmea_fakefake_NOTREALNOTREALNOTREALNOTREAL";
/// How long something that must happen may take (a loaded CI machine is slow).
const WAIT: Duration = Duration::from_secs(60);
/// What `--wrappers` needs in a checkout's plugin list.
const MARKETPLACE: &str =
    r#"{"name":"cosmea","plugins":[{"name":"cosmea","source":"./plugins/claude"}]}"#;

// ---- The board ----

struct Board {
    origin: String,
    /// Status and body of `GET /v1/teams`.
    teams: (u16, Value),
    asked: Mutex<Vec<String>>,
}

impl Board {
    async fn start() -> Arc<Board> {
        let teams = json!([
            { "team": "core", "teamName": "Core team" },
            { "team": "web" },
        ]);
        Board::with_teams(200, json!({ "teams": teams })).await
    }

    async fn with_teams(status: u16, body: Value) -> Arc<Board> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = Arc::new(Board {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            teams: (status, body),
            asked: Mutex::default(),
        });
        let app = Router::new().fallback(answer).with_state(b.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        b
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

async fn answer(Shared(b): Shared<Arc<Board>>, method: Method, uri: Uri) -> Response {
    let what = format!("{method} {uri}");
    b.asked.lock().unwrap().push(what.clone());
    let account = json!({ "nickname": "ada", "role": "member", "email": "ada@example.com" });
    let (status, body) = match what.as_str() {
        "GET /version" => (
            200,
            json!({ "name": "barycenter", "version": "9.9.9", "minClientVersion": null }),
        ),
        "GET /v1/me" => (
            200,
            json!({ "account": account, "runner": { "name": "desk" } }),
        ),
        "GET /v1/teams" => b.teams.clone(),
        "POST /auth/device/code" => (
            200,
            json!({
                "device_code": "device",
                "user_code": "ABCD-EFGH",
                "verification_uri": format!("{}/device", b.origin),
                "expires_in": 600,
                "interval": 1,
            }),
        ),
        "POST /auth/device/token" => (
            200,
            json!({
                "access_token": FAKE_TOKEN,
                "account": account,
                "runner": { "name": "desk", "uid": "0190a0a0-0000-7000-8000-000000000001" },
            }),
        ),
        _ => (404, json!({ "error": "not_found" })),
    };
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

// ---- The computer ----

/// A private home folder, removed at the end: `cfg` is cosmea's folder (not made here), `bin`
/// the (empty) `PATH`, `file` something of the user's.
struct Computer {
    root: PathBuf,
    /// The program Codex is told to start (never started here).
    exe: PathBuf,
    /// Stands in for launchd or systemd.
    manager: FakeManager,
    /// Why this computer has no user service, when it has none.
    no_service: Option<&'static str>,
}

impl Computer {
    fn new() -> Computer {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("ci-{}", &id[..10]));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(root.join("file"), "mine").unwrap();
        // The program a service would start (never started here).
        fs::write(root.join("cosmea"), "#!/bin/sh\n").unwrap();
        chmod(&root.join("cosmea"), 0o755);
        let exe = root.join("cosmea of ada/cosmea");
        fs::create_dir(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        for p in [exe.parent().unwrap(), &exe] {
            chmod(p, 0o755);
        }
        Computer {
            root,
            exe,
            manager: FakeManager::default(),
            no_service: None,
        }
    }

    /// The service's surroundings: everything below `root`, never the real manager.
    fn host(&self, path: &Path) -> Host {
        Host::new(
            Kind::host().unwrap(),
            |k| match k {
                "HOME" => Some(self.root.clone().into()),
                "PATH" => Some(path.into()),
                _ => None,
            },
            self.cfg(),
            fs::metadata(&self.root).unwrap().uid(),
            self.root.join("cosmea"),
        )
        .unwrap()
    }

    /// The file of the service for `server`.
    fn unit(&self, server: &str) -> PathBuf {
        self.host(Path::new("")).unit(server).path
    }

    fn signed_in(server: &str) -> Computer {
        let c = Computer::new();
        c.sign_in(server);
        c
    }

    fn sign_in(&self, server: &str) {
        let entry = Entry {
            token: Token::new(FAKE_TOKEN),
            runner: "desk".into(),
            runner_uid: String::new(),
            account: "ada".into(),
        };
        self.store().put(server, entry).unwrap();
    }

    fn cfg(&self) -> PathBuf {
        self.root.join("cfg")
    }

    fn file(&self) -> PathBuf {
        self.cfg().join("runner.toml")
    }

    fn token_in_file(&self) -> bool {
        fs::read_to_string(self.cfg().join("credentials.toml"))
            .unwrap()
            .contains(FAKE_TOKEN)
    }

    fn store(&self) -> Store {
        Store::new(self.cfg())
    }

    /// `init::run` at a terminal where `answers` are typed.
    async fn init(&self, flags: Flags, answers: Answers) -> Ran {
        let bin = self.root.join("bin");
        self.init_with(flags, answers, &bin, Limits::default())
            .await
    }

    async fn init_with(&self, flags: Flags, answers: Answers, path: &Path, limits: Limits) -> Ran {
        let mut answers = answers;
        let mut browser = Browser(0);
        let mut out = Vec::new();
        let o = Options {
            flags,
            store: self.store(),
            mode: Mode::File,
            terminal: true,
            path: Some(path.into()),
            home: Some(self.root.clone()),
            exe: Some(self.exe.clone()),
            limits,
            service: match self.no_service {
                Some(why) => Err(why.into()),
                None => Ok(Surroundings {
                    host: self.host(path),
                    manager: Box::new(self.manager.clone()),
                }),
            },
        };
        let run = init::run(o, &mut answers, &mut browser, &mut out, |_| async {});
        let result = tokio::time::timeout(WAIT, run).await.expect("init ends");
        let out = String::from_utf8(out).unwrap();
        // What holds for every run: no token, nothing that moves the cursor.
        assert!(!out.contains("NOTREAL"), "{out}");
        assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
        Ran {
            result,
            out,
            asked: answers.asked,
            opened: browser.0,
        }
    }

    /// The built program. Its input stays open and empty until it has ended: a program that
    /// reads it never ends.
    async fn cosmea(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.root)
            .env("COSMEA_CONFIG_DIR", self.cfg())
            .env("PATH", self.root.join("bin"))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("cosmea ends without reading its input")
            .unwrap();
        drop(stdin);
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A service manager that writes down every call, also one that only asks.
#[derive(Default, Clone)]
struct FakeManager {
    calls: Arc<Mutex<Vec<&'static str>>>,
    fail_load: bool,
}

impl FakeManager {
    fn call(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }

    /// The calls since the last time.
    fn calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

impl Manager for FakeManager {
    fn load(&self, u: &Unit) -> Result<(), String> {
        assert!(u.path.is_file(), "loaded before it was written");
        self.call("load");
        if self.fail_load {
            return Err("no room".into());
        }
        Ok(())
    }

    fn unload(&self, _: &Unit) -> Result<(), String> {
        self.call("unload");
        Ok(())
    }

    fn forget(&self, _: &Unit) -> Result<(), String> {
        self.call("forget");
        Ok(())
    }

    fn state(&self, _: &Unit) -> ManagerState {
        self.call("state");
        ManagerState::Running
    }
}

struct Browser(usize);

impl Prompt for Browser {
    fn open(&mut self, _: &str, _: &str) -> bool {
        self.0 += 1;
        true
    }
}

/// What is typed: for each question its answers in turn, then only Enter.
#[derive(Default)]
struct Answers {
    typed: Vec<(Question, String)>,
    asked: Vec<(Question, String)>,
    /// Runs before the answer to the pool question, or to the one about adding a repository.
    meanwhile: Option<Box<dyn FnOnce()>>,
    /// How this question ends once its answers are used up.
    end: Option<(Question, init::NoAnswer)>,
}

fn typed(a: &[(Question, &str)]) -> Answers {
    Answers {
        typed: a.iter().map(|(q, s)| (*q, s.to_string())).collect(),
        ..Answers::default()
    }
}

impl Ask for Answers {
    fn ask(&mut self, q: Question, prompt: &str) -> Result<String, init::NoAnswer> {
        self.asked.push((q, prompt.to_string()));
        if let Some((at, why)) = &self.end {
            if *at == q && !self.typed.iter().any(|(t, _)| *t == q) {
                return Err(why.clone());
            }
        }
        if [Question::Pool, Question::RepositoryAdd].contains(&q) {
            if let Some(f) = self.meanwhile.take() {
                f();
            }
        }
        match self.typed.iter().position(|(t, _)| *t == q) {
            Some(i) => Ok(self.typed.remove(i).1),
            None => Ok(String::new()),
        }
    }
}

struct Ran {
    result: Result<(), String>,
    out: String,
    asked: Vec<(Question, String)>,
    opened: usize,
}

impl Ran {
    fn questions(&self) -> Vec<Question> {
        self.asked.iter().map(|(q, _)| *q).collect()
    }

    /// The last line of the step `id`: its state and text.
    fn step(&self, id: &str) -> (String, String) {
        steps(&self.out)
            .into_iter()
            .rfind(|s| s.1 == id)
            .map(|s| (s.0, s.2))
            .unwrap_or_else(|| panic!("no step {id}:\n{}", self.out))
    }

    /// Every step printed, in order.
    fn all_steps(&self) {
        assert_all_steps(&self.out);
    }
}

fn assert_all_steps(out: &str) {
    let mut ids: Vec<String> = steps(out).into_iter().map(|s| s.1).collect();
    ids.dedup();
    assert_eq!(ids, STEPS, "{out}");
}

/// State, id and text of every step line.
fn steps(out: &str) -> Vec<(String, String, String)> {
    out.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (state, id) = (w.next()?, w.next()?);
            let known = ["done", "chosen", "skipped", "failed", "would", "now"].contains(&state);
            let text = w.collect::<Vec<_>>().join(" ");
            (known && STEPS.contains(&id)).then(|| (state.into(), id.into(), text))
        })
        .collect()
}

/// Everything below `root` outside `but`: mode, inode, change time and content.
type Tree = BTreeMap<PathBuf, (u32, u64, i64, i64, Vec<u8>)>;

fn tree(root: &Path, but: Option<&Path>) -> Tree {
    let mut out = Tree::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(p) = todo.pop() {
        if but == Some(p.as_path()) {
            continue;
        }
        let m = fs::symlink_metadata(&p).unwrap();
        let content = if m.is_file() {
            fs::read(&p).unwrap()
        } else {
            Vec::new()
        };
        if m.is_dir() {
            todo.extend(fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        }
        // The folder that holds cosmea's own changes when that is made.
        let times = if but.is_some() && p == root {
            (0, 0)
        } else {
            (m.ctime(), m.ctime_nsec())
        };
        out.insert(p, (m.mode(), m.ino(), times.0, times.1, content));
    }
    out
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Every choice named.
fn all_flags(server: &str) -> Flags {
    Flags {
        server: Some(server.into()),
        workers: Some(true),
        products: strings(&["claude"]),
        teams: strings(&["core"]),
        types: strings(&["implement"]),
        pool: Some(2),
        register: strings(&["none"]),
        service: Some(false),
        yes: true,
        ..Flags::default()
    }
}

/// The program looks at this computer's real service manager, so it only ever gets a no here.
fn all_args(server: &str) -> Vec<&str> {
    let mut v = vec!["init", "--yes", "--server", server, "--workers", "yes"];
    v.extend(["--product", "claude", "--team", "core"]);
    v.extend(["--type", "implement", "--pool", "2"]);
    v.extend(["--register", "none", "--service", "no"]);
    v
}

const YES: (Question, &str) = (Question::Workers, "yes");

// ---- 1. Every file init can write is one the runner accepts ----

#[test]
fn every_choice_makes_a_file_the_runner_accepts() {
    let long = "x".repeat(128);
    let most: Vec<String> = (0..MAX_TEAMS).map(|n| format!("team_{n}-A")).collect();
    let teams = [strings(&["core"]), vec!["b".into(), long, "1".into()], most];
    // Every set of task types but the empty one.
    for set in 1..1u32 << TASK_TYPES.len() {
        let types: Vec<String> = TASK_TYPES
            .iter()
            .enumerate()
            .filter(|(i, _)| set & (1 << i) != 0)
            .map(|(_, t)| t.to_string())
            .collect();
        for teams in &teams {
            for pool_max in [1, 2, POOL_MAX - 1, POOL_MAX] {
                let f = FirstFile {
                    server: "https://board.example.com".into(),
                    teams: teams.clone(),
                    repository: None,
                    products: init::WORKER_PRODUCTS.map(String::from).to_vec(),
                    types: types.clone(),
                    pool_max,
                };
                let s = Settings::parse(&f.text().unwrap()).unwrap();
                assert_eq!((&s.teams, s.pool_max), (teams, pool_max));
                assert!(s
                    .types
                    .iter()
                    .eq(types.iter().collect::<std::collections::BTreeSet<_>>()));
                assert!(s.workers.enabled);
            }
        }
    }
}

#[tokio::test]
async fn whatever_is_answered_the_file_is_accepted_or_not_written() {
    let b = Board::start().await;
    let all_types = TASK_TYPES.join(" ");
    let most: Vec<String> = (0..MAX_TEAMS).map(|n| format!("t{n}")).collect();
    let most = most.join(",");
    let too_many = format!("{most},one-more");
    let max = POOL_MAX.to_string();
    let over = (POOL_MAX + 1).to_string();
    for workers in ["", "no", "yes"] {
        for product in ["", "claude", "codex", "claude, gemini"] {
            for (team, types, pool) in [
                ("core", "implement", ""),
                ("core, web core", "Test,implement", "1"),
                (most.as_str(), all_types.as_str(), max.as_str()),
                ("", "implement", "1"),
                ("core", "", "1"),
                ("bad name!", "implement", "1"),
                (too_many.as_str(), "implement", "1"),
                ("core", "cook", "1"),
                ("core", "implement", "0"),
                ("core", "implement", over.as_str()),
            ]
            .into_iter()
            // Each run ends with a whole doctor: the other answers only with workers and the
            // default product (they are not asked for, or do not depend on it).
            .take(if (workers, product) == ("yes", "") {
                10
            } else {
                2
            }) {
                let c = Computer::signed_in(&b.origin);
                // A refused answer is asked again and then gets Enter only.
                let r = c
                    .init(
                        Flags::default(),
                        typed(&[
                            (Question::Workers, workers),
                            (Question::Products, product),
                            (Question::Teams, team),
                            (Question::Types, types),
                            (Question::Pool, pool),
                        ]),
                    )
                    .await;
                let what = format!(
                    "{workers:?} {product:?} {team:?} {types:?} {pool:?}\n{}",
                    r.out
                );
                assert_eq!(r.result, Ok(()), "{what}");
                r.all_steps();
                let written = c.file().exists();
                let full =
                    !["", "bad name!", &too_many].contains(&team) && !["", "cook"].contains(&types);
                assert_eq!(written, workers == "yes" && full, "{what}");
                if written {
                    let s = Settings::load(&c.file()).unwrap();
                    assert!(s.workers.enabled && s.server.as_deref() == Some(&b.origin));
                    assert!(s.products.iter().eq(["claude"]), "{what}");
                    let mode = fs::metadata(c.file()).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o600);
                    let chosen = r.step("pool").1;
                    assert_eq!(chosen, s.pool_max.to_string(), "{what}");
                } else {
                    assert_eq!(r.step("settings").0, "skipped", "{what}");
                    assert!(r.step("settings").1.starts_with("not written: "), "{what}");
                }
            }
        }
    }
}

#[tokio::test]
async fn the_suggested_pool_size_comes_with_its_reasoning() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let a = typed(&[YES, (Question::Teams, "core"), (Question::Types, "test")]);
    let r = c.init(Flags::default(), a).await;
    let n = Settings::load(&c.file()).unwrap().pool_max;
    let line = format!("Suggested pool size: {n} (");
    let line = r.out.lines().find(|l| l.starts_with(&line)).unwrap();
    assert!(
        line.contains(" cores, ") && line.contains(" per worker after "),
        "{line}"
    );
    assert!(
        r.out
            .contains("Not available as a worker yet: codex, gemini."),
        "{}",
        r.out
    );
}

// ---- 2. Nothing outside cosmea's own folder ----

#[tokio::test]
async fn nothing_outside_cosmeas_own_folder_changes() {
    let b = Board::start().await;
    let server = (Question::Server, b.origin.as_str());
    for (flags, a) in [
        // Only Enter, after the one question that has no default.
        (Flags::default(), typed(&[server])),
        (Flags::default(), typed(&[server, YES])),
        (all_flags(&b.origin), typed(&[])),
    ] {
        let c = Computer::new();
        let before = tree(&c.root, Some(&c.cfg()));
        let wrote = flags.yes;
        let r = c.init(flags, a).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(before, tree(&c.root, Some(&c.cfg())));
        let mut names: Vec<_> = fs::read_dir(c.cfg())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut want = vec![".credentials.lock", "credentials.toml"];
        if wrote {
            want.push("runner.toml");
        }
        assert_eq!(names, want);
    }
}

// ---- 3. An existing runner.toml is never changed ----

#[tokio::test]
async fn an_existing_settings_file_is_never_changed() {
    let b = Board::start().await;
    let good = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"test\"]\n";
    for (text, fine) in [(good, true), ("not = [toml", false), ("", false)] {
        for flags in [Flags::default(), all_flags(&b.origin)] {
            let c = Computer::signed_in(&b.origin);
            fs::write(c.file(), text).unwrap();
            fs::set_permissions(c.file(), fs::Permissions::from_mode(0o644)).unwrap();
            let before = tree(&c.root, None);
            // The service is offered for settings a runner can use.
            let offered = fine && !flags.yes;
            let r = c.init(flags, typed(&[YES])).await;
            assert_eq!(before, tree(&c.root, None));
            let asked: &[Question] = if offered { &[Question::Service] } else { &[] };
            assert_eq!(r.questions(), asked);
            r.all_steps();
            let (state, why) = r.step("settings");
            assert_eq!(state, "skipped");
            let path = c.file().display().to_string();
            assert!(
                why.starts_with(&path) && why.contains("was not changed"),
                "{why}"
            );
            // A broken one is for doctor to report.
            assert_eq!(r.result.is_ok(), fine, "{}", r.out);
        }
    }
}

#[tokio::test]
async fn an_existing_file_that_names_another_server_is_said_and_not_changed() {
    let b = Board::start().await;
    let other = "https://other.example.com";
    for (named, dry_run) in [(other, false), (other, true), (b.origin.as_str(), false)] {
        let c = Computer::signed_in(&b.origin);
        let text = format!(
            "server = \"{named}\"\nteams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"test\"]\n"
        );
        fs::write(c.file(), text).unwrap();
        fs::set_permissions(c.file(), fs::Permissions::from_mode(0o600)).unwrap();
        let before = tree(&c.root, None);
        let mut f = all_flags(&b.origin);
        f.dry_run = dry_run;
        let r = c.init(f, typed(&[])).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(before, tree(&c.root, None));
        r.all_steps();
        let said = format!(
            "runner.toml names {other}, not {}; the runner will use {other}\n",
            b.origin
        );
        assert_eq!(r.out.contains(&said), named == other, "{}", r.out);
        assert_eq!(r.out.contains("runner.toml names"), named == other);
    }
}

#[tokio::test]
async fn a_link_in_its_place_is_not_followed() {
    let b = Board::start().await;
    for target in ["file", "nothing"] {
        let c = Computer::signed_in(&b.origin);
        symlink(c.root.join(target), c.file()).unwrap();
        let before = tree(&c.root, None);
        let r = c.init(all_flags(&b.origin), typed(&[])).await;
        assert_eq!(before, tree(&c.root, None));
        assert_eq!(r.step("settings").0, "skipped");
    }
}

#[tokio::test]
async fn a_file_made_while_init_asks_is_not_changed() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let file = c.file();
    let mut a = typed(&[YES, (Question::Teams, "core"), (Question::Types, "test")]);
    a.meanwhile = Some(Box::new(move || fs::write(file, "# mine\n").unwrap()));
    let r = c.init(Flags::default(), a).await;
    assert_eq!(fs::read_to_string(c.file()).unwrap(), "# mine\n");
    assert_eq!(r.step("settings").0, "skipped");
    assert!(
        r.step("settings").1.contains("was not changed"),
        "{}",
        r.out
    );
}

// ---- 3b. A repository for the workers ----

/// Settings of the user's own, without a line end at the end.
const MINE: &str = "# mine\nteams = [\"t\"]   # a team\nproducts = [\"claude\"]\ntypes = [\"test\"]\nworkers = true\n\n[review]\n# the end";

/// A folder with a `.git` in it.
fn checkout(c: &Computer, name: &str) -> String {
    let p = c.root.join(name);
    fs::create_dir_all(p.join(".git")).unwrap();
    p.to_str().unwrap().to_string()
}

fn put_settings(c: &Computer, text: &str, mode: u32) {
    fs::write(c.file(), text).unwrap();
    chmod(&c.file(), mode);
}

fn with_repository(server: &str, path: &str, commands: &[&str]) -> Flags {
    Flags {
        repository: Some(path.into()),
        commands: strings(commands),
        ..all_flags(server)
    }
}

#[tokio::test]
async fn the_first_file_gets_the_repository_and_its_commands() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let app = checkout(&c, "app");
    let root = c.root.to_str().unwrap().to_string();
    use Question::*;
    let a = typed(&[
        YES,
        (Teams, "core"),
        (Types, "test"),
        (Repository, "src/app"),
        (Repository, &root),
        (Repository, &app),
        (RepositoryName, "two words"),
        (RepositoryCommand, "npm ci"),
        (RepositoryCommand, "cargo test"),
        (RepositoryCommand, "npm  run lint"),
    ]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    r.all_steps();
    // Every refusal is in the rule's own words, and the question comes again.
    for why in [
        "the path must be absolute\n",
        init::NO_CHECKOUT,
        "one word, without spaces or control characters\n",
        "`npm ci` fetches or runs outside code\n",
    ] {
        assert!(r.out.contains(why), "{why}\n{}", r.out);
    }
    let times = |q| r.questions().iter().filter(|a| **a == q).count();
    assert_eq!(
        (
            times(Repository),
            times(RepositoryName),
            times(RepositoryCommand)
        ),
        (3, 2, 4)
    );
    // The new file is not one to be added to.
    assert_eq!(times(RepositoryAdd), 0);
    let s = Settings::load(&c.file()).unwrap();
    let [repo] = s.repositories.as_slice() else {
        panic!("{:?}", s.repositories)
    };
    assert_eq!(repo.names, ["app"]);
    assert_eq!(repo.path, Path::new(&app));
    assert_eq!(
        repo.policy.commands,
        [
            strings(&["cargo", "test"]),
            strings(&["npm", "run", "lint"])
        ]
    );
    assert!(r.out.contains("    [[repositories]]\n    name = \"app\"\n"));
}

#[tokio::test]
async fn three_refused_commands_keep_the_answers_before_them() {
    let b = Board::start().await;
    use Question::*;
    let bad = (RepositoryCommand, "npm ci");
    let good = (RepositoryCommand, "cargo test");
    // A command that is taken starts the count again.
    for (commands, kept, asked) in [
        (vec![bad, bad, good, bad, bad, bad], "cargo test", 6),
        (vec![bad, bad, bad], "none", 3),
    ] {
        for exists in [false, true] {
            let c = Computer::signed_in(&b.origin);
            let app = checkout(&c, "app");
            if exists {
                put_settings(&c, MINE, 0o600);
            }
            let mut a = vec![YES, (Teams, "core"), (Types, "test"), (Repository, &app)];
            a.extend(&commands);
            // Never read: no more commands are asked for.
            a.extend([(RepositoryCommand, "cargo build"), (RepositoryAdd, "yes")]);
            let r = c.init(Flags::default(), typed(&a)).await;
            assert_eq!(r.result, Ok(()), "{}", r.out);
            r.all_steps();
            let times = |q| r.questions().iter().filter(|a| **a == q).count();
            assert_eq!(times(RepositoryCommand), asked);
            let said = format!("3 refused commands in a row: no more are asked for. Commands kept: {kept}. Add more later by editing the settings file.\n");
            assert_eq!(r.out.matches(&said).count(), 1, "{}", r.out);
            let s = Settings::load(&c.file()).unwrap();
            let want: &[Vec<String>] = match kept {
                "none" => &[],
                _ => &[strings(&["cargo", "test"])],
            };
            assert_eq!(s.repositories[0].policy.commands, want);
        }
    }
    // The other questions end as before.
    let c = Computer::signed_in(&b.origin);
    put_settings(&c, MINE, 0o600);
    let no_folder = (Repository, "relative");
    let a = typed(&[no_folder, no_folder, no_folder]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Err(init::NO_USABLE_ANSWER.into()));
}

#[tokio::test]
async fn enter_names_no_repository() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let a = typed(&[YES, (Question::Teams, "core"), (Question::Types, "test")]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    assert_eq!(r.step("repository").0, "skipped");
    assert!(Settings::load(&c.file()).unwrap().repositories.is_empty());
}

#[tokio::test]
async fn a_repository_is_added_at_the_end_of_an_existing_file() {
    let b = Board::start().await;
    for (old, mode) in [
        (MINE.to_string(), 0o600),
        (format!("{MINE}\n"), 0o644),
        (
            format!("{MINE}\n[[repositories]]\nname = \"x\"\npath = \"/x\"\n"),
            0o600,
        ),
    ] {
        for yes in [false, true] {
            let c = Computer::signed_in(&b.origin);
            let app = checkout(&c, "app");
            put_settings(&c, &old, mode);
            let outside = tree(&c.root, Some(&c.cfg()));
            let (f, a) = if yes {
                let f = with_repository(&b.origin, &app, &["cargo test"]);
                (f, typed(&[]))
            } else {
                let a = typed(&[
                    (Question::Repository, &app),
                    (Question::RepositoryCommand, "cargo test"),
                    (Question::RepositoryAdd, "y"),
                ]);
                (Flags::default(), a)
            };
            let r = c.init(f, a).await;
            assert_eq!(r.result, Ok(()), "{}", r.out);
            r.all_steps();
            let new = fs::read_to_string(c.file()).unwrap();
            let added = new.strip_prefix(&old).expect("the old bytes stay");
            let block = format!(
                "[[repositories]]\nname = \"app\"\npath = \"{app}\"\ncommands = [\"cargo test\"]\n"
            );
            assert_eq!(added.trim_start(), block);
            // Exactly that was shown, with the file's path.
            let shown: String = block.lines().map(|l| format!("    {l}\n")).collect();
            assert!(r.out.contains(&shown), "{}", r.out);
            assert!(r.out.contains(&c.file().display().to_string()));
            assert_eq!(r.out.matches(init::RESTART).count(), 1, "{}", r.out);
            let (was, is) = (
                Settings::parse(&old).unwrap(),
                Settings::load(&c.file()).unwrap(),
            );
            assert_eq!(is.repositories.len(), was.repositories.len() + 1);
            let now = fs::metadata(c.file()).unwrap().permissions().mode();
            assert_eq!(now & 0o777, mode);
            assert_eq!(r.step("settings").0, "done");
            assert_eq!(outside, tree(&c.root, Some(&c.cfg())));
            assert_eq!(fs::read_dir(c.cfg()).unwrap().count(), 3, "no file is left");
        }
    }
}

#[tokio::test]
async fn without_a_yes_the_existing_file_stays_as_it_is() {
    let b = Board::start().await;
    for (folder, answer) in [(true, ""), (true, "no"), (false, "yes")] {
        let c = Computer::signed_in(&b.origin);
        let app = checkout(&c, "app");
        put_settings(&c, MINE, 0o600);
        let before = tree(&c.root, None);
        let a = typed(&[
            (Question::Repository, if folder { app.as_str() } else { "" }),
            (Question::RepositoryAdd, answer),
        ]);
        let r = c.init(Flags::default(), a).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(r.questions().contains(&Question::RepositoryAdd), folder);
        assert!(r.step("settings").1.contains("was not changed"));
        assert!(!r.out.contains(init::RESTART));
        assert_eq!(before, tree(&c.root, None));
    }
    // No workers: no question.
    let c = Computer::signed_in(&b.origin);
    put_settings(&c, MINE, 0o600);
    let f = Flags {
        workers: Some(false),
        ..Flags::default()
    };
    let r = c.init(f, typed(&[])).await;
    assert_eq!(r.questions(), [Question::Service], "{}", r.out);
}

#[tokio::test]
async fn a_repository_that_is_there_is_not_added_again() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let (app, web) = (checkout(&c, "app"), checkout(&c, "web"));
    let link = c.root.join("link").to_str().unwrap().to_string();
    symlink(&app, &link).unwrap();
    let text = format!("{MINE}\n[[repositories]]\nname = \"app\"\npath = \"{app}\"\n");
    put_settings(&c, &text, 0o600);
    let before = tree(&c.root, None);
    let named = |path: &str, name: &str| Flags {
        repository_name: Some(name.into()),
        ..with_repository(&b.origin, path, &[])
    };
    for (path, name, why) in [
        (&web, "app", "already have a repository with that name"),
        (&app, "other", "already have that folder, as app"),
        (&link, "other", "already have that folder, as app"),
    ] {
        let r = c.init(named(path, name), typed(&[])).await;
        let (state, said) = r.step("settings");
        assert_eq!(state, "failed");
        assert!(said.contains(why), "{said}");
        let want = "the repository was not added to the settings";
        assert_eq!(r.result, Err(want.into()));
    }
    // The same one again is done already.
    let r = c.init(named(&app, "app"), typed(&[])).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    assert_eq!(r.step("settings").0, "skipped");
    // At a terminal the question comes again.
    let a = typed(&[
        (Question::Repository, &link),
        (Question::Repository, &web),
        (Question::RepositoryName, "app"),
    ]);
    let r = c.init(Flags::default(), a).await;
    assert!(r.out.contains("already have that folder, as app"));
    assert!(r.out.contains("already have a repository with that name"));
    assert_eq!(r.step("repository").1, format!("web ({web})"));
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test]
async fn nothing_is_added_to_a_file_that_cannot_be_used_or_is_a_link() {
    let b = Board::start().await;
    for (text, mode, linked) in [
        ("not = [toml", 0o600, false),
        ("nonsense = 1\n", 0o600, false),
        (MINE, 0o622, false),
        (MINE, 0o600, true),
    ] {
        let c = Computer::signed_in(&b.origin);
        let app = checkout(&c, "app");
        put_settings(&c, text, mode);
        if linked {
            fs::rename(c.file(), c.root.join("target")).unwrap();
            symlink(c.root.join("target"), c.file()).unwrap();
        }
        let before = tree(&c.root, None);
        let r = c
            .init(with_repository(&b.origin, &app, &[]), typed(&[]))
            .await;
        assert_eq!(before, tree(&c.root, None));
        assert_eq!(r.step("settings").0, "failed", "{}", r.out);
        assert!(r.result.unwrap_err().contains("repository was not added"));
    }
}

#[tokio::test]
async fn a_file_that_changes_during_the_question_is_not_overwritten() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let app = checkout(&c, "app");
    put_settings(&c, MINE, 0o600);
    let (file, theirs) = (c.file(), format!("{MINE}\n# theirs\n"));
    let text = theirs.clone();
    let mut a = typed(&[
        (Question::Repository, &app),
        (Question::RepositoryAdd, "yes"),
    ]);
    a.meanwhile = Some(Box::new(move || fs::write(file, text).unwrap()));
    let r = c.init(Flags::default(), a).await;
    assert!(r.step("settings").1.contains("was changed meanwhile"));
    assert!(r.result.is_err());
    assert_eq!(fs::read_to_string(c.file()).unwrap(), theirs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_repository_options_are_checked_before_anything_is_done() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let app = checkout(&c, "app");
    let odd = checkout(&c, "two words");
    let before = tree(&c.root, None);
    let root = c.root.to_str().unwrap();
    for (more, want) in [
        (
            vec!["--command", "cargo test"],
            "--command: only with --repository",
        ),
        (
            vec!["--repository-name", "x"],
            "--repository-name: only with --repository",
        ),
        (
            vec!["--repository", "app"],
            "--repository: the path must be absolute",
        ),
        (
            vec!["--repository", root],
            "--repository: that is not a git checkout (a folder that holds .git)",
        ),
        (
            vec!["--repository", &odd],
            "--repository: the folder's name cannot be the repository's name; add --repository-name",
        ),
        (
            vec!["--repository", &app, "--repository-name", "a b"],
            "--repository-name: one word, without spaces or control characters",
        ),
        (
            vec!["--repository", &app, "--command", "npm ci"],
            "--command: `npm ci` fetches or runs outside code",
        ),
    ] {
        let mut args = all_args(&b.origin);
        args.extend(more);
        let (code, out, err) = c.cosmea(&args, &[]).await;
        assert_eq!((code, out.as_str()), (1, ""), "{want}");
        assert_eq!(err, format!("cosmea: {want}\n"));
    }
    let mut f = with_repository(&b.origin, &app, &[]);
    f.workers = Some(false);
    let r = c.init(f, typed(&[])).await;
    let want = "--repository: only with `--workers yes`";
    assert_eq!((r.result, r.out.as_str()), (Err(want.into()), ""));
    assert_eq!(before, tree(&c.root, None));
    assert_eq!(b.asked(), Vec::<String>::new());

    // The good ones, with the program: a dry run, then the file.
    let mut args = all_args(&b.origin);
    args.extend(["--repository", &app, "--repository-name", "example"]);
    args.extend(["--command", "cargo test", "--command", "npm run lint"]);
    let mut dry = args.clone();
    dry.push("--dry-run");
    let (code, out, _) = c.cosmea(&dry, &[]).await;
    assert!(code == 0 && out.contains("write the new file "), "{out}");
    assert!(out.contains("    name = \"example\"\n"), "{out}");
    assert_eq!(before, tree(&c.root, None));
    let (code, out, err) = c.cosmea(&args, &[]).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let s = Settings::load(&c.file()).unwrap();
    assert_eq!(s.repositories[0].names, ["example"]);
    assert_eq!(s.repositories[0].policy.commands.len(), 2);
}

#[tokio::test]
async fn a_dry_run_shows_what_would_be_added_and_writes_nothing() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let app = checkout(&c, "app");
    put_settings(&c, MINE, 0o600);
    let before = tree(&c.root, None);
    for yes in [true, false] {
        let f = Flags {
            dry_run: true,
            yes,
            ..with_repository(&b.origin, &app, &["cargo test"])
        };
        let r = c.init(f, typed(&[])).await;
        assert_eq!((r.result.clone(), r.asked.len()), (Ok(()), 0), "{}", r.out);
        r.all_steps();
        let text = r.step("settings").1;
        assert!(text.contains("add this at the end of "), "{text}");
        assert_eq!(text.starts_with("after a yes, "), !yes, "{text}");
        assert!(r.out.contains("    commands = [\"cargo test\"]\n"));
    }
    let f = Flags {
        dry_run: true,
        ..Flags::default()
    };
    let r = c.init(f, typed(&[])).await;
    assert!(r.step("repository").1.starts_with("ask for "), "{}", r.out);
    assert_eq!(before, tree(&c.root, None));
}

/// Only a question whose tries were all refused goes on: Ctrl-C and the end of the input stop
/// `init`, with commands accepted already, and nothing is written.
#[tokio::test]
async fn a_stop_at_a_command_ends_init_and_writes_nothing() {
    use init::NoAnswer::{Refused, Stopped};
    use Question::*;
    let b = Board::start().await;
    for exists in [true, false] {
        for end in [
            Stopped(init::STOPPED.into()),
            Stopped(init::INPUT_ENDED.into()),
            // The kind decides, not the text.
            Stopped(init::NO_TEXT_ANSWER.into()),
            Refused(init::NO_TEXT_ANSWER.into()),
        ] {
            let c = Computer::signed_in(&b.origin);
            let app = checkout(&c, "app");
            if exists {
                put_settings(&c, MINE, 0o600);
            }
            let before = tree(&c.root, None);
            let mut a = typed(&[
                YES,
                (Teams, "core"),
                (Types, "test"),
                (Repository, &app),
                (RepositoryCommand, "cargo test"),
                (RepositoryAdd, "yes"),
            ]);
            a.end = Some((RepositoryCommand, end.clone()));
            let r = c.init(Flags::default(), a).await;
            if let Stopped(why) = end {
                assert_eq!(r.result, Err(why));
                assert_eq!(r.questions().last(), Some(&RepositoryCommand));
                assert_eq!(before, tree(&c.root, None));
            } else {
                assert_eq!(r.result, Ok(()), "{}", r.out);
                let s = Settings::load(&c.file()).unwrap();
                assert_eq!(s.repositories[0].policy.commands.len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn windows_line_ends_and_a_byte_order_mark_stay() {
    let b = Board::start().await;
    let windows = MINE.replace('\n', "\r\n");
    for old in [
        windows.clone(),
        format!("{windows}\r\n"),
        format!("\u{feff}{MINE}\n"),
    ] {
        let c = Computer::signed_in(&b.origin);
        let app = checkout(&c, "app");
        put_settings(&c, &old, 0o600);
        let f = with_repository(&b.origin, &app, &["cargo test"]);
        let r = c.init(f, typed(&[])).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        let new = fs::read(c.file()).unwrap();
        assert!(new.starts_with(old.as_bytes()));
        let s = Settings::load(&c.file()).unwrap();
        assert_eq!(s.repositories.len(), 1);
    }
}

#[tokio::test]
async fn nothing_is_added_where_workers_are_off_or_the_file_has_two_names() {
    let b = Board::start().await;
    let off = MINE.replace("workers = true", "workers = false");
    for (text, linked, why) in [
        (off.as_str(), false, "workers turned off"),
        (MINE, true, "has another name too (a hard link)"),
    ] {
        let c = Computer::signed_in(&b.origin);
        let app = checkout(&c, "app");
        put_settings(&c, text, 0o600);
        if linked {
            fs::hard_link(c.file(), c.root.join("other name")).unwrap();
        }
        let before = tree(&c.root, None);
        let f = with_repository(&b.origin, &app, &["cargo test"]);
        let dry = Flags {
            dry_run: true,
            ..f.clone()
        };
        let r = c.init(f, typed(&[])).await;
        let (state, said) = r.step("settings");
        assert!(state == "failed" && said.contains(why), "{}", r.out);
        let want = "the repository was not added to the settings";
        assert!(r.result.unwrap_err().contains(want));
        let said = c.init(dry, typed(&[])).await.step("settings").1;
        assert!(said.contains("add nothing") && said.contains(why), "{said}");
        // Without the option nothing is asked about a repository either.
        let r = c.init(Flags::default(), typed(&[])).await;
        assert!(!r.questions().contains(&Question::Repository));
        assert_eq!(before, tree(&c.root, None));
    }
}

#[tokio::test]
async fn cosmeas_folder_and_paths_that_mislead_are_refused() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    put_settings(&c, MINE, 0o600);
    let (cfg, inside) = (checkout(&c, "cfg"), checkout(&c, "cfg/inside"));
    let link = c.root.join("link").to_str().unwrap().to_string();
    symlink(&inside, &link).unwrap();
    let up = format!("{}/../app", checkout(&c, "app"));
    let (zero, filler) = (checkout(&c, "a\u{200b}b"), checkout(&c, "a\u{3164}b"));
    let before = tree(&c.root, None);
    for (path, why) in [
        (&cfg, "cosmea's own settings folder"),
        (&inside, "cosmea's own settings folder"),
        (&link, "cosmea's own settings folder"),
        (&up, "must not contain `..`"),
        (&zero, "characters that cannot be shown"),
        (&filler, "characters that cannot be shown"),
    ] {
        let r = c
            .init(with_repository(&b.origin, path, &[]), typed(&[]))
            .await;
        let said = r.result.unwrap_err();
        assert!(said.starts_with("--repository: "), "{said}");
        assert!(said.contains(why) && r.out.is_empty(), "{said}");
        // At a terminal it is asked again.
        let a = typed(&[(Question::Repository, path)]);
        let r = c.init(Flags::default(), a).await;
        assert!(r.out.contains(why), "{}", r.out);
        let asked = r.questions();
        let times = asked.iter().filter(|q| **q == Question::Repository);
        assert_eq!(times.count(), 2);
    }
    let named = Flags {
        repository_name: Some("a\u{200b}b".into()),
        ..with_repository(&b.origin, c.root.join("app").to_str().unwrap(), &[])
    };
    let said = c.init(named, typed(&[])).await.result.unwrap_err();
    assert!(said.contains("characters that cannot be shown"), "{said}");
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test]
async fn the_home_folder_needs_a_yes_of_its_own() {
    use Question::*;
    let b = Board::start().await;
    for exists in [true, false] {
        for option in [true, false] {
            for (answer, yes) in [("", false), ("no", false), ("yes", true)] {
                let c = Computer::signed_in(&b.origin);
                let home = c.root.to_str().unwrap().to_string();
                fs::create_dir(c.root.join(".git")).unwrap();
                if exists {
                    put_settings(&c, MINE, 0o600);
                }
                let before = tree(&c.root, None);
                let with_yes = with_repository(&b.origin, &home, &[]);
                let f = if option {
                    Flags {
                        yes: false,
                        ..with_yes.clone()
                    }
                } else {
                    Flags::default()
                };
                // With --yes nobody can confirm it.
                let r = c.init(with_yes, typed(&[])).await;
                let said = r.result.unwrap_err();
                assert!(said.contains("home folder") && r.out.is_empty(), "{said}");
                assert_eq!(before, tree(&c.root, None));

                let a = typed(&[
                    YES,
                    (Teams, "core"),
                    (Types, "test"),
                    (Repository, &home),
                    (RepositoryHome, answer),
                    (RepositoryAdd, "yes"),
                ]);
                let r = c.init(f, a).await;
                assert_eq!(r.result, Ok(()), "{}", r.out);
                let asked = r.questions();
                assert_eq!(asked.iter().filter(|q| **q == RepositoryHome).count(), 1);
                assert!(r.out.contains("Warning: that is your home folder"));
                let s = Settings::load(&c.file()).unwrap();
                assert_eq!(s.repositories.len(), usize::from(yes), "{}", r.out);
                if exists && !yes {
                    assert_eq!(before, tree(&c.root, None));
                }
            }
        }
    }
}

#[tokio::test]
async fn what_init_leaves_out_is_said() {
    use Question::*;
    let b = Board::start().await;
    for exists in [true, false] {
        let c = Computer::signed_in(&b.origin);
        let app = checkout(&c, "app");
        if exists {
            put_settings(&c, MINE, 0o600);
        }
        let a = typed(&[
            YES,
            (Teams, "core"),
            (Types, "test"),
            (Repository, &app),
            (RepositoryCommand, "cargo test"),
            (RepositoryCommand, "cargo  test"),
            (RepositoryAdd, "yes"),
        ]);
        let r = c.init(Flags::default(), a).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        for said in [
            "that command is in the list already\n",
            "init does not ask for `read` and `network`: ",
        ] {
            assert_eq!(r.out.matches(said).count(), 1, "{}", r.out);
        }
    }
}

// ---- 4. No secret is read ----

#[tokio::test]
async fn no_question_asks_for_a_secret() {
    let b = Board::start().await;
    let c = Computer::new();
    let a = typed(&[
        (Question::Server, &b.origin),
        YES,
        (Question::Teams, "core"),
        (Question::Types, "test"),
    ]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    // Signed in by the device flow: every question there is was asked, none by the sign-in.
    use Question::*;
    assert_eq!(
        r.questions(),
        [Server, Workers, Products, Teams, Types, Pool, Repository, Service]
    );
    for (_, prompt) in &r.asked {
        let p = prompt.to_lowercase();
        for word in ["token", "password", "secret", "key", "code"] {
            assert!(!p.contains(word), "{prompt}");
        }
    }
    assert_eq!(r.opened, 1);
    // The sign-in did happen (this run names the file as the place; the default is proven with
    // the program below), and its token is not in the settings.
    assert!(c.token_in_file());
    assert!(!fs::read_to_string(c.file()).unwrap().contains("NOTREAL"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_program_signs_in_and_sets_up_without_reading_its_input() {
    let b = Board::start().await;
    let c = Computer::new();
    let (code, out, err) = c.cosmea(&all_args(&b.origin), &[]).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert_all_steps(&out);
    assert!(
        out.contains("ABCD-EFGH") && !out.contains("NOTREAL"),
        "{out}"
    );
    // Nothing here says where the token goes: the default is the credentials file.
    assert!(c.token_in_file(), "{out}");
    let s = Settings::load(&c.file()).unwrap();
    assert_eq!((s.teams, s.pool_max), (strings(&["core"]), 2));
}

// ---- 5. Without a terminal every choice is named ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_terminal_and_yes_nothing_happens() {
    let b = Board::start().await;
    let c = Computer::new();
    let before = tree(&c.root, None);
    let no_yes: Vec<&str> = all_args(&b.origin)
        .into_iter()
        .filter(|a| *a != "--yes")
        .collect();
    for args in [vec!["init"], vec!["init", "--dry-run"], no_yes] {
        let (code, out, err) = c.cosmea(&args, &[]).await;
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}");
        assert_eq!(err, format!("cosmea: {}\n", init::NOT_A_TERMINAL));
    }
    assert_eq!(before, tree(&c.root, None));
    assert_eq!(b.asked(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yes_needs_every_choice_by_name() {
    let b = Board::start().await;
    // What is set up already makes no difference.
    let c = Computer::signed_in(&b.origin);
    let before = tree(&c.root, None);
    let refused = |missing: &str| {
        format!("--yes needs every choice named as an option; missing: {missing}; nothing was done")
    };
    let all = all_args(&b.origin);
    for name in [
        "--server",
        "--workers",
        "--product",
        "--team",
        "--type",
        "--pool",
        "--register",
        "--service",
    ] {
        let at = all.iter().position(|a| *a == name).unwrap();
        let mut args = all.clone();
        args.drain(at..at + 2);
        let (code, out, err) = c.cosmea(&args, &[]).await;
        assert_eq!((code, out.as_str()), (1, ""), "{name}");
        assert_eq!(err, format!("cosmea: {}\n", refused(name)));
    }
    let (_, _, err) = c.cosmea(&["init", "--yes"], &[]).await;
    let every = "--server, --workers, --product, --team, --type, --pool, --register, --service";
    assert_eq!(err, format!("cosmea: {}\n", refused(every)));
    for product in ["claude", "gemini"] {
        let mut args = all.clone();
        args.extend(["--register", product]);
        let (code, out, err) = c.cosmea(&args, &[]).await;
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err, format!("cosmea: {}\n", refused("--wrappers")));
    }
    // At a terminal too: --yes never falls back to a question or a default.
    let r = c
        .init(
            Flags {
                yes: true,
                ..Flags::default()
            },
            typed(&[YES]),
        )
        .await;
    assert_eq!((r.result, r.asked.len()), (Err(refused(every)), 0));
    assert_eq!(before, tree(&c.root, None));
    assert_eq!(b.asked(), Vec::<String>::new());
}

#[tokio::test]
async fn a_bad_option_is_refused_before_anything_is_done() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let before = tree(&c.root, None);
    type Case = (fn(&mut Flags), String);
    let bad: [Case; 10] = [
        (
            |f| f.register = strings(&["none", "codex"]),
            format!("--register: {}", init::BAD_REGISTER),
        ),
        (
            |f| f.register = strings(&["MARKER"]),
            format!("--register: {}", init::BAD_REGISTER),
        ),
        (
            |f| f.wrappers = Some("MARKER/relative".into()),
            format!("--wrappers: {}", init::WRAPPERS_NOT_A_FOLDER),
        ),
        (
            |f| f.server = Some("https://u:MARKER@h.example".into()),
            format!("--server: {}", init::BAD_SERVER),
        ),
        (
            |f| f.products = strings(&["codex"]),
            format!("--product: {}", init::NOT_A_WORKER_YET),
        ),
        (
            |f| f.products = strings(&["MARKER"]),
            "--product: choose from: claude".into(),
        ),
        (
            |f| f.teams = strings(&["core", "a MARKER"]),
            format!("--team: {}", init::BAD_TEAM),
        ),
        (
            |f| f.types = strings(&["MARKER"]),
            format!("--type: choose from: {}", TASK_TYPES.join(", ")),
        ),
        (|f| f.pool = Some(0), "--pool: a number from 1 to 64".into()),
        (
            |f| f.pool = Some(65),
            "--pool: a number from 1 to 64".into(),
        ),
    ];
    for (change, want) in bad {
        let mut f = all_flags(&b.origin);
        change(&mut f);
        let r = c.init(f, typed(&[])).await;
        assert_eq!((r.result, r.out.as_str()), (Err(want), ""));
    }
    assert_eq!(before, tree(&c.root, None));
    assert_eq!(b.asked(), Vec::<String>::new());
}

#[tokio::test]
async fn yes_without_workers_needs_no_choice_about_workers() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Flags {
        server: Some(b.origin.clone()),
        workers: Some(false),
        register: strings(&["none"]),
        service: Some(false),
        yes: true,
        ..Flags::default()
    };
    let r = c.init(f, typed(&[])).await;
    assert_eq!((r.result.clone(), r.asked.len()), (Ok(()), 0), "{}", r.out);
    r.all_steps();
    assert!(!c.file().exists());
}

// ---- 6. A dry run does nothing ----

#[tokio::test]
async fn a_dry_run_prints_every_step_and_does_nothing() {
    let b = Board::start().await;
    for signed_in in [false, true] {
        for file in [false, true] {
            for (named, workers) in [(false, None), (true, Some(true)), (true, Some(false))] {
                let c = Computer::new();
                if signed_in {
                    c.sign_in(&b.origin);
                }
                if file {
                    fs::create_dir_all(c.cfg()).unwrap();
                    fs::write(c.file(), "# mine\n").unwrap();
                }
                let before = tree(&c.root, None);
                let mut f = Flags::default();
                if named {
                    f = all_flags(&b.origin);
                    f.workers = workers;
                }
                f.dry_run = true;
                let r = c.init(f, typed(&[YES])).await;
                assert_eq!(r.result, Ok(()), "{}", r.out);
                assert_eq!((r.asked.len(), r.opened), (0, 0));
                assert_eq!(before, tree(&c.root, None));
                r.all_steps();
                assert!(steps(&r.out).iter().all(|s| s.0 == "would"), "{}", r.out);
                // The whole file is shown when every choice is known.
                let shown = r.out.contains("    teams = [\"core\"]");
                assert_eq!(shown, workers == Some(true) && !file, "{}", r.out);
            }
        }
    }
    assert_eq!(b.asked(), Vec::<String>::new());
}

// ---- 7. Twice is once ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_run_changes_nothing() {
    let b = Board::start().await;
    let c = Computer::new();
    let args = all_args(&b.origin);
    let (code, _, err) = c.cosmea(&args, &[]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    let (before, asked) = (tree(&c.root, None), b.asked().len());
    let (code, out, err) = c.cosmea(&args, &[]).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert_eq!(before, tree(&c.root, None));
    assert_all_steps(&out);
    for (state, id, _) in steps(&out) {
        assert_eq!(
            state,
            if id == "doctor" { "now" } else { "skipped" },
            "{id}"
        );
    }
    // Only what doctor asks.
    let mut second = b.asked().split_off(asked);
    second.sort();
    assert_eq!(second, ["GET /v1/me", "GET /version"]);
    // With the questions of a terminal it is the same.
    let r = c.init(Flags::default(), typed(&[YES])).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    // No repository was named and the service is not installed, so both are offered again.
    assert_eq!(r.questions(), [Question::Repository, Question::Service]);
    assert_eq!(before, tree(&c.root, None));
}

// ---- 8. What the server says ----

#[tokio::test]
async fn the_servers_team_names_cannot_write_to_the_terminal_or_the_file() {
    let teams = json!([
        { "team": "core", "teamName": "Co\u{1b}[2Jre\r\n\u{202e}done     settings  x" },
        { "team": "evil\"]\nworkers = false", "teamName": "MARKER-ONE" },
        { "team": "\u{1b}]0;MARKER-TWO\u{7}" },
        { "team": 7 },
    ]);
    let b = Board::with_teams(200, json!({ "teams": teams })).await;
    let c = Computer::signed_in(&b.origin);
    let a = typed(&[
        YES,
        (Question::Teams, "core, other"),
        (Question::Types, "test"),
    ]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    // `init` has checked that no control character is in the output.
    assert!(
        !r.out.contains("MARKER") && !r.out.contains('\u{202e}'),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("    core  (Co[2Jredone     settings  x)\n"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains("3 more with a name the settings cannot hold."),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("Note: other is not in the server's list."),
        "{}",
        r.out
    );
    let s = Settings::load(&c.file()).unwrap();
    assert_eq!(s.teams, ["core", "other"]);
}

#[tokio::test]
async fn a_team_can_be_named_when_the_list_cannot_be_read() {
    for (status, body) in [
        (500, json!({ "error": "MARKER\u{1b}[2J" })),
        (200, json!({ "teams": "MARKER" })),
        (200, json!({ "teams": [] })),
    ] {
        let b = Board::with_teams(status, body).await;
        let c = Computer::signed_in(&b.origin);
        let a = typed(&[YES, (Question::Teams, "core"), (Question::Types, "test")]);
        let r = c.init(Flags::default(), a).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert!(!r.out.contains("MARKER"), "{}", r.out);
        assert_eq!(Settings::load(&c.file()).unwrap().teams, ["core"]);
    }
}

#[tokio::test]
async fn a_sign_in_the_server_no_longer_accepts_writes_no_file() {
    let b = Board::with_teams(401, json!({ "error": "MARKER" })).await;
    let c = Computer::signed_in(&b.origin);
    let before = tree(&c.root, None);
    let a = typed(&[YES, (Question::Teams, "core"), (Question::Types, "test")]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(before, tree(&c.root, None));
    use Question::*;
    assert_eq!(r.questions(), [Workers, Products], "{}", r.out);
    r.all_steps();
    let why = format!("{} no longer accepts this computer's sign-in", b.origin);
    for id in ["teams", "types", "pool"] {
        assert_eq!(r.step(id), ("skipped".into(), why.clone()));
    }
    let text = format!(
        "not written: {why}: run `cosmea login --server {}`, then `cosmea init` again",
        b.origin
    );
    assert_eq!(r.step("settings"), ("skipped".into(), text));
    assert!(!r.out.contains("MARKER"), "{}", r.out);
}

// ---- 9. The other products ----

/// Stand-ins for the products, outside the home folder: `bin` holds them, `wrappers of ada` a
/// checkout. Each writes down how it was started (`<name>.args`, a line per start, and
/// `<name>.env`) and answers its lists from the files its changing commands write. The command
/// in the file `hang` never ends, the one in `fail` fails, the one in `noisy` first writes 2 MiB
/// to its output and to its error output, and fails when nobody takes them.
struct Fakes {
    dir: PathBuf,
}

const CLAUDE: &str = r#"
'plugin marketplace list --json') /bin/cat "$D/marketplaces" ;;
'plugin list --json') /bin/cat "$D/plugins" ;;
'plugin marketplace add '*)
  printf '[{"name":"cosmea","source":"directory","path":"%s"}]' "$4" > "$D/marketplaces" ;;
'plugin install cosmea@cosmea')
  echo '[{"id":"cosmea@cosmea","version":"0.1.0","scope":"user","enabled":true}]' > "$D/plugins" ;;
'auth status') echo '{"loggedIn": true}' ;;"#;
const CODEX: &str = r#"
'mcp list --json') /bin/cat "$D/servers" ;;
'mcp add cosmea -- '*)
  printf '[{"name":"cosmea","transport":{"type":"stdio","command":"%s","args":["%s"]}}]' "$5" "$6" > "$D/servers" ;;
'login status') ;;"#;
/// While the file `unlisted` is there, its list does not change; with `late` it registers and then
/// does not end.
const GEMINI: &str = r#"
'extensions list -o json') /bin/cat "$D/extensions" ;;
'extensions install '*' --consent --skip-settings')
  /bin/mkdir -p "$HOME/.gemini/extensions/cosmea"
  echo theirs > "$HOME/.gemini/extensions/cosmea/gemini-extension.json"
  [ -e "$D/unlisted" ] ||
    printf '[{"name":"cosmea","version":"0.1.0","installMetadata":{"source":"%s","type":"local"}}]' "$3" > "$D/extensions"
  [ ! -e "$D/late" ] || /bin/sleep 600 ;;"#;
/// The manifest of the extension in the checkout: the shipped one, in version 0.1.0.
fn extension_manifest() -> Value {
    let shipped = include_str!("../../plugins/gemini/gemini-extension.json");
    let mut v: Value = serde_json::from_str(shipped).unwrap();
    v["version"] = json!("0.1.0");
    v["mcpServers"]["cosmea"]["args"] = json!(["mcp", "--wrapper-version", "0.1.0"]);
    v
}

const READ_EXTENSIONS: &str = "extensions|list|-o|json|";
const READ_MARKETS: &str = "plugin|marketplace|list|--json|";
const READ_PLUGINS: &str = "plugin|list|--json|";
const INSTALL: &str = "plugin|install|cosmea@cosmea|";
const READ_SERVERS: &str = "mcp|list|--json|";

impl Fakes {
    fn new() -> Fakes {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let dir = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("cf-{}", &id[..10]));
        let f = Fakes { dir };
        for d in [
            "",
            "bin",
            "wrappers of ada/.claude-plugin",
            "wrappers of ada/plugins/claude",
            "wrappers of ada/plugins/gemini",
        ] {
            fs::create_dir_all(f.dir.join(d)).unwrap();
        }
        fs::write(f.marketplace_file(), MARKETPLACE).unwrap();
        f.put("gemini-extension.json", &extension_manifest().to_string());
        f.put("GEMINI.md", "context");
        f.put("LICENSE", "license");
        for (file, text) in skill::FILES {
            f.put(&format!("skills/cosmea/{file}"), text);
        }
        for (p, mode) in [
            (f.dir.clone(), 0o755),
            (f.bin(), 0o755),
            (f.wrappers(), 0o755),
            (f.wrappers().join(".claude-plugin"), 0o755),
            (f.wrappers().join("plugins"), 0o755),
            (f.wrappers().join("plugins/claude"), 0o755),
            (f.extension(), 0o755),
            (f.marketplace_file(), 0o644),
        ] {
            chmod(&p, mode);
        }
        for list in ["marketplaces", "plugins", "servers", "extensions"] {
            f.list(list, "[]");
        }
        for (name, cases) in [("claude", CLAUDE), ("codex", CODEX), ("gemini", GEMINI)] {
            let text = format!(
                r#"#!/bin/sh
D='{}'
{{ printf '%s|' "$@"; echo; }} >> "$D/{name}.args"
{{ echo "in:$(/bin/cat)"; echo "cwd:$PWD"; /usr/bin/env; }} >> "$D/{name}.env"
if [ -e "$D/hang" ] && [ "$*" = "$(/bin/cat "$D/hang")" ]; then
  /bin/sleep 600 & echo $! > "$D/child"; wait
fi
if [ -e "$D/fail" ] && [ "$*" = "$(/bin/cat "$D/fail")" ]; then
  echo MARKER; echo MARKER >&2; exit 3
fi
if [ -e "$D/noisy" ] && [ "$*" = "$(/bin/cat "$D/noisy")" ]; then
  /bin/dd if=/dev/zero bs=65536 count=32 >&2 2>/dev/null || exit 7
  if [ "$3" != --json ] && [ "$4" != json ]; then /bin/dd if=/dev/zero bs=65536 count=32 2>/dev/null || exit 7; fi
fi
case "$*" in{cases}
--version) echo 1.2.3 ;;
*) exit 9 ;;
esac
"#,
                f.dir.display()
            );
            fs::write(f.bin().join(name), text).unwrap();
            chmod(&f.bin().join(name), 0o755);
        }
        f
    }

    fn bin(&self) -> PathBuf {
        self.dir.join("bin")
    }

    fn wrappers(&self) -> PathBuf {
        self.dir.join("wrappers of ada")
    }

    fn marketplace_file(&self) -> PathBuf {
        self.wrappers().join(".claude-plugin/marketplace.json")
    }

    /// The extension's folder in the checkout.
    fn extension(&self) -> PathBuf {
        self.wrappers().join("plugins/gemini")
    }

    fn extension_file(&self) -> PathBuf {
        self.extension().join("gemini-extension.json")
    }

    /// A file of the extension that only we can change, with its folders.
    fn put(&self, file: &str, text: &str) {
        let p = self.extension().join(file);
        let folder = p.parent().unwrap();
        fs::create_dir_all(folder).unwrap();
        for d in folder.ancestors() {
            if d == self.wrappers() {
                break;
            }
            chmod(d, 0o755);
        }
        fs::write(&p, text).unwrap();
        chmod(&p, 0o644);
    }

    /// Its manifest with one thing changed.
    fn manifest(&self, change: fn(&mut Value)) {
        let mut v = extension_manifest();
        change(&mut v);
        self.put("gemini-extension.json", &v.to_string());
    }

    /// The arguments of the install as the stand-in writes them down.
    fn add_extension(&self) -> String {
        let folder = self.extension().display().to_string();
        format!("extensions|install|{folder}|--consent|--skip-settings|")
    }

    /// The install as it is shown to be typed.
    fn install_by_hand(&self) -> String {
        format!(
            "`gemini extensions install '{}' --consent --skip-settings`",
            self.extension().display()
        )
    }

    /// What Gemini CLI lists for an extension.
    fn listed(&self, name: &str, version: &str, kind: &str, source: &Path) -> Value {
        json!({ "name": name, "version": version, "isActive": true, "path": "/x",
            "installMetadata": { "source": source, "type": kind } })
    }

    fn list(&self, name: &str, text: &str) {
        fs::write(self.dir.join(name), text).unwrap();
    }

    /// How `name` was started by `init` itself, and since the last call: without the questions
    /// `doctor` asks after it.
    fn started(&self, name: &str) -> Vec<String> {
        let log = self.dir.join(format!("{name}.args"));
        let all = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        all.lines()
            .filter(|l| !["--version|", "auth|status|", "login|status|"].contains(l))
            .map(String::from)
            .collect()
    }

    fn add_market(&self) -> String {
        format!("plugin|marketplace|add|{}|", self.wrappers().display())
    }

    /// Every choice named, these products chosen.
    fn flags_for(&self, server: &str, register: &[&str]) -> Flags {
        Flags {
            register: strings(register),
            wrappers: Some(self.wrappers()),
            ..all_flags(server)
        }
    }

    /// Claude Code and Codex chosen.
    fn flags(&self, server: &str) -> Flags {
        self.flags_for(server, &["claude", "codex"])
    }

    fn all_three(&self, server: &str) -> Flags {
        self.flags_for(server, &["claude", "codex", "gemini"])
    }

    async fn init(&self, c: &Computer, flags: Flags) -> Ran {
        c.init_with(flags, typed(&[]), &self.bin(), Limits::default())
            .await
    }
}

impl Drop for Fakes {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

fn add_server(exe: &str) -> String {
    format!("mcp|add|cosmea|--|{exe}|mcp|")
}

/// The products' own folders, with something in each.
fn fill_product_folders(c: &Computer) {
    for f in [
        ".claude/settings.json",
        ".claude/plugins/known_marketplaces.json",
        ".codex/config.toml",
        ".gemini/settings.json",
        ".agents/skills/other/SKILL.md",
    ] {
        let p = c.root.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!("mine: {f}")).unwrap();
    }
}

/// The files of the skill copy, by their path in it.
fn skill_copy(c: &Computer) -> BTreeMap<String, Vec<u8>> {
    let dir = skill::folder(&c.root);
    tree(&dir, None)
        .into_iter()
        .filter(|(p, _)| p.is_file())
        .map(|(p, v)| (p.strip_prefix(&dir).unwrap().display().to_string(), v.4))
        .collect()
}

fn whole_skill() -> BTreeMap<String, Vec<u8>> {
    let mut want: BTreeMap<String, Vec<u8>> = skill::FILES
        .iter()
        .map(|(f, t)| (f.to_string(), t.as_bytes().to_vec()))
        .collect();
    let version = format!("{}\n", env!("CARGO_PKG_VERSION"));
    want.insert(skill::MARKER.into(), version.into());
    want
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn products_get_the_fixed_commands_and_only_the_allowed_environment() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let mut args = all_args(&b.origin);
    let none = args.iter().position(|a| *a == "none").unwrap();
    args[none] = "claude";
    let (path, folder) = (f.bin(), f.wrappers());
    args.extend(["--register", "codex", "--register", "gemini", "--wrappers"]);
    args.push(folder.to_str().unwrap());
    let mut env: Vec<(&str, &str)> = [
        "COSMEA_INIT_TEST_SECRET",
        "AWS_SECRET_ACCESS_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GEMINI_CLI_HOME",
        "GEMINI_CLI_TRUST_WORKSPACE",
        "GITHUB_TOKEN",
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "LD_LIBRARY_PATH",
    ]
    .map(|k| (k, "MARKER-ENV"))
    .to_vec();
    let path = format!("{}:some/relative", path.display());
    env.push(("PATH", &path));
    env.push(("LANG", "C"));
    let (code, out, err) = c.cosmea(&args, &env).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert_all_steps(&out);

    // Every start's arguments, in order, before `started` takes them.
    let args_of = |name: &str| fs::read_to_string(f.dir.join(format!("{name}.args"))).unwrap();
    let all_args = ["claude", "codex", "gemini"].map(|n| (n, args_of(n)));
    assert_eq!(
        f.started("claude"),
        [READ_MARKETS, READ_PLUGINS, &f.add_market(), INSTALL]
    );
    let this = add_server(env!("CARGO_BIN_EXE_cosmea"));
    assert_eq!(f.started("codex"), [READ_SERVERS, &this]);
    assert_eq!(
        f.started("gemini"),
        [READ_EXTENSIONS, &f.add_extension(), READ_EXTENSIONS]
    );
    assert_eq!(skill_copy(&c), whole_skill());

    let extension = format!("cwd:{}", f.extension().display());
    for (name, starts) in [("claude", 6), ("codex", 4), ("gemini", 4)] {
        let log = fs::read_to_string(f.dir.join(format!("{name}.env"))).unwrap();
        assert!(!log.contains("MARKER"), "{log}");
        // Nothing to read, and not the caller's folder: Gemini CLI would trust the one it
        // installs in from then on, so that is the extension's own, never `/`.
        assert_eq!(log.lines().filter(|l| *l == "in:").count(), starts);
        let cwds: Vec<&str> = log.lines().filter(|l| l.starts_with("cwd:")).collect();
        let mut want = vec!["cwd:/"; starts];
        if name == "gemini" {
            want[1] = &extension;
        }
        assert_eq!(cwds, want, "{name}");
        let home = format!("HOME={}", c.root.display());
        assert_eq!(log.lines().filter(|l| *l == home).count(), starts);
        for v in log
            .lines()
            .filter(|l| !l.starts_with("in:") && !l.starts_with("cwd:"))
        {
            let (k, value) = v.split_once('=').unwrap();
            let shell_makes = ["PWD", "OLDPWD", "SHLVL", "_"].contains(&k);
            let set = ENV_SET.iter().any(|(s, _)| *s == k);
            assert!(shell_makes || set || ENV_ALLOW.contains(&k), "{name}: {v}");
            assert!(k != "PATH" || Path::new(value) == f.bin(), "{name}: {v}");
        }
        // Init's own commands do not start a worker: no worker marker (doctor's questions are
        // doctor's).
        let mut each: Vec<Vec<&str>> = Vec::new();
        for l in log.lines() {
            if l.starts_with("in:") {
                each.push(Vec::new());
            }
            each.last_mut().unwrap().push(l);
        }
        let (_, args) = all_args.iter().find(|(n, _)| *n == name).unwrap();
        assert_eq!(each.len(), args.lines().count(), "{name}");
        for (env, a) in each.iter().zip(args.lines()) {
            let doctors = ["--version|", "auth|status|", "login|status|"].contains(&a);
            let marker = env.iter().any(|l| l.starts_with(&format!("{ENV_WORKER}=")));
            assert!(doctors || !marker, "{name} {a}: the worker marker was set");
        }
    }
}

#[tokio::test]
async fn nothing_of_another_product_changes_but_the_skill_copy() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    fill_product_folders(&c);
    let f = Fakes::new();
    // Everything but the skill's folder; the one that holds it changes its time.
    let rest = || {
        let mut t = tree(&c.root, Some(&c.cfg()));
        t.retain(|p, _| !p.starts_with(skill::folder(&c.root)));
        t.get_mut(&c.root.join(".agents/skills")).unwrap().2 = 0;
        t.get_mut(&c.root.join(".agents/skills")).unwrap().3 = 0;
        t
    };
    let before = rest();
    let r = f.init(&c, f.flags(&b.origin)).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    for id in ["claude_code", "codex"] {
        assert_eq!(r.step(id).0, "done", "{}", r.out);
    }
    assert_eq!(before, rest());
    assert_eq!(skill_copy(&c), whole_skill());
    // The one direct write is named as such, before anything is run.
    let folder = skill::folder(&c.root).display().to_string();
    let named = r.out.find("the only folder of another product").unwrap();
    assert!(r.out.find(&folder).unwrap() < named);
    assert!(named < r.out.find("now      codex").unwrap(), "{}", r.out);
}

#[tokio::test]
async fn the_path_and_the_commands_are_shown_before_the_question() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let flags = Flags {
        wrappers: Some(f.wrappers()),
        ..Flags::default()
    };
    // Enter is no: nothing but doctor starts a product.
    let limits = Limits::default();
    let r = c
        .init_with(flags.clone(), typed(&[]), &f.bin(), limits)
        .await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    r.all_steps();
    use Question::*;
    let asked = [
        Workers,
        Register(Product::Claude),
        Register(Product::Codex),
        Register(Product::Gemini),
    ];
    assert_eq!(r.questions(), asked);
    for (id, name) in [
        ("claude_code", "claude"),
        ("codex", "codex"),
        ("gemini", "gemini"),
    ] {
        assert_eq!(r.step(id), ("skipped".into(), "not chosen".into()));
        assert_eq!(f.started(name), Vec::<String>::new());
    }
    assert!(!c.root.join(".agents").exists());
    for (_, prompt) in &r.asked {
        let p = prompt.to_lowercase().replace("claude code", "");
        for word in ["token", "password", "secret", "key", "code "] {
            assert!(!p.contains(word), "{prompt}");
        }
    }

    // Yes to all.
    let a = typed(&[
        (Register(Product::Claude), "y"),
        (Register(Product::Codex), "yes"),
        (Register(Product::Gemini), "y"),
    ]);
    let r = c.init_with(flags, a, &f.bin(), limits).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let at = |what: &str| {
        r.out
            .find(what)
            .unwrap_or_else(|| panic!("{what}:\n{}", r.out))
    };
    let bin = f.bin().display().to_string();
    for (title, name, id, commands) in [
        (
            "Claude Code",
            "claude",
            "claude_code",
            vec![
                "plugin marketplace list --json".to_string(),
                "plugin list --json".into(),
                format!("plugin marketplace add '{}'", f.wrappers().display()),
                "plugin install cosmea@cosmea".into(),
            ],
        ),
        (
            "Codex",
            "codex",
            "codex",
            vec![
                "mcp list --json".into(),
                format!("mcp add cosmea -- '{}' mcp", c.exe.display()),
            ],
        ),
        (
            "Gemini CLI",
            "gemini",
            "gemini",
            vec![
                "extensions list -o json".into(),
                format!(
                    "extensions install '{}' --consent --skip-settings",
                    f.extension().display()
                ),
            ],
        ),
    ] {
        let mut last = at(&format!("\n{title}: {bin}/{name}\n"));
        // Gemini CLI's list is read once more after the change.
        let again = usize::from(name == "gemini");
        assert_eq!(f.started(name).len(), commands.len() + again);
        for c in commands {
            let here = at(&format!("\n    {bin}/{name} {c}\n"));
            assert!(last < here, "{}", r.out);
            last = here;
        }
        // `now` is printed before the first start, `done` after the last.
        let (now, done) = (
            at(&format!("\nnow      {id} ")),
            at(&format!("\ndone     {id} ")),
        );
        assert!(last < now && now < done, "{}", r.out);
    }
}

#[tokio::test]
async fn a_product_others_can_replace_is_not_started() {
    let b = Board::start().await;
    let cwd = fs::canonicalize(".").unwrap();
    let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    for open in [false, true] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let path = if open {
            chmod(&f.bin(), 0o777);
            f.bin()
        } else {
            up.join(f.bin().strip_prefix("/").unwrap())
        };
        let flags = f.all_three(&b.origin);
        let r = c
            .init_with(flags, typed(&[]), &path, Limits::default())
            .await;
        // Doctor's finding, not a failed registration.
        let err = r.result.clone().unwrap_err();
        assert!(err.starts_with("doctor: "), "{err}");
        r.all_steps();
        for id in ["claude_code", "codex", "gemini"] {
            let (state, why) = r.step(id);
            assert_eq!(state, "skipped");
            assert!(why.contains("not started"), "{why}");
            let named = if open {
                f.bin().display().to_string()
            } else {
                format!("the relative entry \"{}\"", path.display())
            };
            assert!(why.contains(&named), "{why}");
        }
        for name in ["claude", "codex", "gemini"] {
            assert!(!f.dir.join(format!("{name}.args")).exists(), "{name}");
        }
        assert!(!c.root.join(".agents").exists());
    }
}

#[tokio::test]
async fn a_product_its_group_can_change_is_not_started_to_register() {
    let b = Board::start().await;
    use Question::*;
    // With --yes nobody reads doctor's note; without it the question is not even asked.
    for yes in [true, false] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        chmod(&f.bin(), 0o775);
        let (flags, answers) = if yes {
            (f.all_three(&b.origin), typed(&[]))
        } else {
            let flags = Flags {
                wrappers: Some(f.wrappers()),
                ..Flags::default()
            };
            let all = [
                (Register(Product::Claude), "y"),
                (Register(Product::Codex), "y"),
                (Register(Product::Gemini), "y"),
            ];
            (flags, typed(&all))
        };
        let r = c
            .init_with(flags, answers, &f.bin(), Limits::default())
            .await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        r.all_steps();
        if !yes {
            assert_eq!(r.questions(), [Workers]);
        }
        let fix = format!("run `chmod g-w '{}'`", f.bin().display());
        for (id, name) in [
            ("claude_code", "claude"),
            ("codex", "codex"),
            ("gemini", "gemini"),
        ] {
            let (state, why) = r.step(id);
            assert_eq!(state, "skipped", "{why}");
            assert!(why.contains("was not started"), "{why}");
            assert!(why.contains(&fix), "{why}");
            assert_eq!(f.started(name), Vec::<String>::new(), "{yes}");
        }
        assert!(!c.root.join(".agents").exists());
    }
}

#[tokio::test]
async fn an_entry_with_other_content_is_left_alone_and_reported() {
    let b = Board::start().await;
    let other_folder = r#"[{"name":"cosmea","source":"directory","path":"/tmp"}]"#;
    let github =
        r#"[{"name":"x","source":"github"},{"name":"cosmea","source":"github","repo":"a/cosmea"}]"#;
    let elsewhere = r#"[{"name":"cosmea","transport":{"type":"stdio","command":"/other/cosmea","args":["mcp"]}}]"#;
    // This program (`EXE`), started another way.
    let more = r#"[{"name":"cosmea","command":"EXE","args":["mcp","--server","x"]}]"#;
    let altered = r#"[{"name":"cosmea","transport":{"command":"EXE","args":["mcp"],"env":{"COSMEA_CONFIG_DIR":"/x"}}}]"#;
    let off = r#"[{"name":"cosmea","enabled":false,"transport":{"command":"EXE","args":["mcp"]}}]"#;
    for (markets, servers) in [
        (other_folder, elsewhere),
        (github, more),
        (github, altered),
        (github, off),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        f.list("marketplaces", markets);
        f.list("servers", &servers.replace("EXE", c.exe.to_str().unwrap()));
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(f.started("claude"), [READ_MARKETS]);
        assert_eq!(f.started("codex"), [READ_SERVERS]);
        let (state, why) = r.step("claude_code");
        assert_eq!(state, "skipped");
        assert_eq!(
            why,
            "a marketplace named cosmea exists with another source; nothing was changed"
        );
        let (state, why) = r.step("codex");
        assert_eq!(state, "skipped");
        assert!(
            why.starts_with("an MCP server named cosmea exists")
                && why.ends_with("nothing was changed"),
            "{why}"
        );
        assert!(!c.root.join(".agents").exists());
    }
}

#[tokio::test]
async fn a_skill_folder_cosmea_did_not_make_is_left_alone() {
    let b = Board::start().await;
    for link in [false, true] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let folder = skill::folder(&c.root);
        let mine = if link {
            c.root.join("my-skill")
        } else {
            folder.clone()
        };
        fs::create_dir_all(folder.parent().unwrap()).unwrap();
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("SKILL.md"), "mine").unwrap();
        if link {
            // Even one that holds the marker.
            fs::write(mine.join(skill::MARKER), "0.0.1\n").unwrap();
            symlink(&mine, &folder).unwrap();
        }
        let before = tree(&c.root, Some(&c.cfg()));
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(before, tree(&c.root, Some(&c.cfg())));
        let why = r.step("codex").1;
        assert!(why.contains("the skill was not copied"), "{why}");
        assert!(why.contains(&folder.display().to_string()), "{why}");
    }
}

#[tokio::test]
async fn registering_twice_is_registering_once() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    fill_product_folders(&c);
    let f = Fakes::new();
    let r = f.init(&c, f.flags(&b.origin)).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let before = tree(&c.root, None);
    assert_eq!(f.started("claude").len(), 4);
    assert_eq!(f.started("codex").len(), 2);
    let r = f.init(&c, f.flags(&b.origin)).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    assert_eq!(f.started("claude"), [READ_MARKETS, READ_PLUGINS]);
    assert_eq!(f.started("codex"), [READ_SERVERS]);
    assert_eq!(before, tree(&c.root, None));
    for id in ["claude_code", "codex"] {
        let (state, why) = r.step(id);
        assert!(state == "skipped" && why.contains("already"), "{}", r.out);
    }
}

#[tokio::test]
async fn a_dry_run_starts_no_product() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    fill_product_folders(&c);
    let f = Fakes::new();
    let before = tree(&c.root, None);
    for all in [true, false] {
        let mut flags = Flags {
            wrappers: Some(f.wrappers()),
            ..Flags::default()
        };
        if all {
            flags = f.all_three(&b.origin);
        }
        flags.dry_run = true;
        let r = f.init(&c, flags).await;
        assert_eq!((r.result.clone(), r.asked.len()), (Ok(()), 0), "{}", r.out);
        r.all_steps();
        assert!(steps(&r.out).iter().all(|s| s.0 == "would"), "{}", r.out);
        for shown in [
            "    claude plugin marketplace list --json\n",
            "    claude plugin install cosmea@cosmea\n",
            &format!("    codex mcp add cosmea -- '{}' mcp\n", c.exe.display()),
            &skill::folder(&c.root).display().to_string(),
            "    gemini extensions list -o json\n",
            &format!("    {}\n", f.install_by_hand().replace('`', "")),
            "acknowledge the security risks",
        ] {
            assert!(r.out.contains(shown), "{shown}:\n{}", r.out);
        }
        for id in ["codex", "gemini"] {
            assert_eq!(r.step(id).1.contains("ask, then"), !all);
        }
    }
    for name in ["claude", "codex", "gemini"] {
        assert!(!f.dir.join(format!("{name}.args")).exists(), "{name}");
    }
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test]
async fn only_the_named_products_are_started() {
    let b = Board::start().await;
    for (register, claude, codex, gemini) in [
        ("none", 0, 0, 0),
        ("claude", 4, 0, 0),
        ("codex", 0, 2, 0),
        ("gemini", 0, 0, 3),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let mut flags = f.flags(&b.origin);
        flags.register = strings(&[register]);
        let r = f.init(&c, flags).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        r.all_steps();
        assert_eq!(f.started("claude").len(), claude, "{register}");
        assert_eq!(f.started("codex").len(), codex, "{register}");
        assert_eq!(f.started("gemini").len(), gemini, "{register}");
        for (id, n) in [
            ("claude_code", claude),
            ("codex", codex),
            ("gemini", gemini),
        ] {
            if n == 0 {
                assert_eq!(r.step(id), ("skipped".into(), "not chosen".into()));
            }
        }
        assert_eq!(c.root.join(".agents").exists(), codex > 0);
    }
    // At a terminal without the folder: said, not asked, not started.
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let r = f.init(&c, Flags::default()).await;
    let codex = Question::Register(Product::Codex);
    assert_eq!(r.questions(), [Question::Workers, codex]);
    for (id, name) in [("claude_code", "claude"), ("gemini", "gemini")] {
        let (state, why) = r.step(id);
        assert_eq!(state, "skipped");
        assert!(why.contains("no public home yet") && why.contains("--wrappers"));
        assert_eq!(f.started(name), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_wrappers_folder_others_can_change_is_refused() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let before = tree(&c.root, None);
    let refused = |folder: PathBuf| {
        let mut flags = f.flags(&b.origin);
        flags.wrappers = Some(folder);
        c.init_with(flags, typed(&[]), Path::new(""), Limits::default())
    };
    let link = f.dir.join("link");
    symlink(f.wrappers(), &link).unwrap();
    for p in [
        link.clone(),
        link.join(""),
        f.dir.join("none"),
        "bin".into(),
    ] {
        let want = format!("--wrappers: {}", init::WRAPPERS_NOT_A_FOLDER);
        assert_eq!(refused(p).await.result, Err(want));
    }
    let want = format!("--wrappers: {}", init::WRAPPERS_NO_FILE);
    assert_eq!(refused(f.bin()).await.result, Err(want));
    let want = format!("--wrappers: {}", init::WRAPPERS_OPEN);
    for (p, mode, back) in [
        (f.dir.clone(), 0o777, 0o755),
        (f.wrappers(), 0o775, 0o755),
        (f.wrappers().join(".claude-plugin"), 0o777, 0o755),
        (f.marketplace_file(), 0o666, 0o644),
    ] {
        chmod(&p, mode);
        assert_eq!(refused(f.wrappers()).await.result, Err(want.clone()));
        chmod(&p, back);
    }
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test]
async fn a_wrappers_folder_that_is_not_cosmeas_is_refused_before_a_product_starts() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let refused = |folder: PathBuf| {
        let mut flags = f.flags(&b.origin);
        flags.wrappers = Some(folder);
        f.init(&c, flags)
    };
    let want = format!("--wrappers: {}", init::WRAPPERS_NOT_COSMEA);
    for text in [
        "",
        "{}",
        "[]",
        r#"{"name":"cosmea"}"#,
        r#"{"name":"cosmea","plugins":{"name":"cosmea"}}"#,
        r#"{"name":"cosmea","plugins":[{"name":"other"},"cosmea"]}"#,
        r#"{"name":"other","plugins":[{"name":"cosmea"}]}"#,
        // Good, but over 1 MiB.
        &format!("{MARKETPLACE}{}", " ".repeat(1024 * 1024)),
    ] {
        fs::write(f.marketplace_file(), text).unwrap();
        let r = refused(f.wrappers()).await;
        assert_eq!(r.result, Err(want.clone()), "{:.80}", text);
    }

    // The plugin's own source: a folder inside, by a plain `./` path, that only we can change.
    let outside = f.dir.join("outside");
    fs::create_dir(&outside).unwrap();
    chmod(&outside, 0o755);
    symlink(&outside, f.wrappers().join("plugins/away")).unwrap();
    let file = f.wrappers().join(".claude-plugin/marketplace.json");
    let want = format!("--wrappers: {}", init::WRAPPERS_SOURCE);
    let bad = [
        Value::Null,
        json!("plugins/claude"),
        json!("./"),
        json!("."),
        json!("./../outside"),
        json!("./plugins/../../outside"),
        json!(outside.display().to_string()),
        json!(f.wrappers().join("plugins/claude").display().to_string()),
        json!("https://example.com/cosmea.git"),
        json!({"source": "github", "repo": "a/b"}),
        json!({"source": "./plugins/claude"}),
        json!("./plugins/missing"),
        json!("./plugins/away"),
        json!("./.claude-plugin/marketplace.json"),
    ];
    let write = |sources: &[&Value]| {
        let plugins: Vec<Value> = sources
            .iter()
            .map(|s| json!({"name": "cosmea", "source": s}))
            .collect();
        fs::write(
            &file,
            json!({"name": "cosmea", "plugins": plugins}).to_string(),
        )
        .unwrap();
    };
    let good = json!("./plugins/claude");
    for source in &bad {
        for both in [false, true] {
            if both {
                write(&[&good, source]);
            } else {
                write(&[source]);
            }
            let r = refused(f.wrappers()).await;
            assert_eq!(r.result, Err(want.clone()), "{source} {both}");
        }
    }
    // Others can change the plugin's folder.
    write(&[&good]);
    for (p, mode) in [("plugins", 0o777), ("plugins/claude", 0o775)] {
        chmod(&f.wrappers().join(p), mode);
        let r = refused(f.wrappers()).await;
        assert_eq!(r.result, Err(want.clone()), "{p}");
        chmod(&f.wrappers().join(p), 0o755);
    }
    // Or something far inside it, where Claude Code runs hooks from.
    let inside = f.wrappers().join("plugins/claude/hooks/deep");
    fs::create_dir_all(&inside).unwrap();
    for d in [inside.parent().unwrap(), &inside] {
        chmod(d, 0o755);
    }
    let file = inside.join("hooks.json");
    fs::write(&file, "{}").unwrap();
    chmod(&file, 0o644);
    assert_eq!(
        refused(f.wrappers()).await.result,
        Ok(()),
        "closed: accepted"
    );
    // Only what this run started (also `doctor`'s questions) is forgotten.
    for name in ["claude", "codex", "gemini"] {
        f.started(name);
    }
    for mode in [0o664, 0o666] {
        chmod(&file, mode);
        let r = refused(f.wrappers()).await;
        assert_eq!(r.result, Err(want.clone()), "a file inside, {mode:o}");
    }
    chmod(&file, 0o644);
    chmod(&inside, 0o775);
    assert_eq!(refused(f.wrappers()).await.result, Err(want.clone()));
    chmod(&inside, 0o755);
    symlink(&outside, inside.join("away")).unwrap();
    assert_eq!(refused(f.wrappers()).await.result, Err(want.clone()));
    fs::remove_file(inside.join("away")).unwrap();
    assert_eq!(f.started("claude"), Vec::<String>::new());
    fs::write(f.marketplace_file(), MARKETPLACE).unwrap();

    // The command shown would not be the command run.
    let want = format!("--wrappers: {}", init::WRAPPERS_INVISIBLE);
    for name in ["zero\u{200b}width", "be\u{7}ll", "right\u{202e}left"] {
        let odd = f.dir.join(name);
        fs::rename(f.wrappers(), &odd).unwrap();
        assert_eq!(refused(odd.clone()).await.result, Err(want.clone()));
        fs::rename(&odd, f.wrappers()).unwrap();
    }
    // Nor when only a link on the way leads there.
    let odd = f.dir.join("zero\u{200b}width");
    fs::create_dir(&odd).unwrap();
    chmod(&odd, 0o755);
    fs::rename(f.wrappers(), odd.join("w")).unwrap();
    symlink(&odd, f.dir.join("plain")).unwrap();
    let r = refused(f.dir.join("plain/w")).await;
    assert_eq!(r.result, Err(want));

    for name in ["claude", "codex", "gemini"] {
        assert!(!f.dir.join(format!("{name}.args")).exists(), "{name}");
    }
}

#[tokio::test]
async fn only_a_plugin_that_is_on_for_the_user_counts_as_installed() {
    let b = Board::start().await;
    let entry = |rest: &str| format!(r#"[{{"id":"cosmea@cosmea","version":"0.1.0"{rest}}}]"#);
    let off = "the plugin is installed but turned off; nothing was changed; turn it on with `claude plugin enable cosmea@cosmea`";
    let unreadable = "could not read Claude Code's list; nothing was changed";
    for (rest, state, why, changes) in [
        (r#","scope":"user","enabled":false"#, "skipped", off, false),
        (
            r#","scope":"project","enabled":true"#,
            "done",
            "the marketplace cosmea was added, the plugin was installed",
            true,
        ),
        ("", "failed", unreadable, false),
        (r#","scope":"user""#, "failed", unreadable, false),
        (r#","scope":7,"enabled":true"#, "failed", unreadable, false),
        (
            r#","scope":"user","enabled":"yes""#,
            "failed",
            unreadable,
            false,
        ),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        f.list("plugins", &entry(rest));
        let r = f.init(&c, f.flags(&b.origin)).await;
        let result = match state {
            "failed" => Err("not registered with: Claude Code".to_string()),
            _ => Ok(()),
        };
        assert_eq!(r.result, result, "{}", r.out);
        assert_eq!(r.step("claude_code"), (state.into(), why.into()));
        let add = f.add_market();
        let all = [READ_MARKETS, READ_PLUGINS, add.as_str(), INSTALL];
        let n = if changes { 4 } else { 2 };
        assert_eq!(f.started("claude"), all[..n], "{rest}");
    }
}

#[tokio::test]
async fn a_link_to_this_program_is_this_program() {
    let b = Board::start().await;
    let mut c = Computer::signed_in(&b.origin);
    let real = c.exe.clone();
    let link = c.root.join("bin/cosmea");
    symlink(&real, &link).unwrap();
    let this = add_server(real.to_str().unwrap());
    // Registered by its real path also when it was started through the link.
    for (first, second) in [(&real, &link), (&link, &real)] {
        let f = Fakes::new();
        c.exe = first.clone();
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(f.started("codex"), [READ_SERVERS, &this]);
        c.exe = second.clone();
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(f.started("codex"), [READ_SERVERS]);
        let (state, why) = r.step("codex");
        assert_eq!(state, "skipped");
        assert!(why.contains("is registered already"), "{why}");
    }
    // An entry that names the link; a relative name says nothing about the program.
    for (command, kept) in [(link.to_str().unwrap(), true), ("cosmea", false)] {
        let f = Fakes::new();
        let entry = json!([{ "name": "cosmea", "command": command, "args": ["mcp"] }]);
        f.list("servers", &entry.to_string());
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(f.started("codex"), [READ_SERVERS]);
        let why = r.step("codex").1;
        assert_eq!(why.contains("is registered already"), kept, "{why}");
    }
}

#[tokio::test]
async fn a_program_others_can_replace_is_not_registered_with_codex() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let folder = c.exe.parent().unwrap();
    chmod(folder, 0o777);
    let r = f.init(&c, f.flags(&b.origin)).await;
    assert_eq!(r.result, Err("not registered with: Codex".into()));
    r.all_steps();
    let (state, why) = r.step("codex");
    assert_eq!(state, "failed");
    let want = format!(
        "{} can be written by other users (mode 777)",
        folder.display()
    );
    assert!(why.contains(&want), "{why}");
    assert!(why.ends_with("nothing was changed"), "{why}");
    assert_eq!(f.started("codex"), Vec::<String>::new());
    assert!(!c.root.join(".agents").exists());
    assert_eq!(r.step("claude_code").0, "done");
}

#[tokio::test]
async fn a_product_that_prints_a_lot_is_not_ended_by_it() {
    let b = Board::start().await;
    for (noisy, id) in [
        ("plugin list --json", "claude_code"),
        ("plugin install cosmea@cosmea", "claude_code"),
        ("mcp list --json", "codex"),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        fs::write(f.dir.join("noisy"), noisy).unwrap();
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{noisy}: {}", r.out);
        assert_eq!(r.step(id).0, "done", "{}", r.out);
        // It got to its end.
        assert!(fs::read_to_string(f.dir.join("plugins"))
            .unwrap()
            .contains("cosmea@cosmea"));
        assert_eq!(f.started("claude").len(), 4);
        assert_eq!(f.started("codex").len(), 2);
    }
}

#[tokio::test]
async fn a_product_that_never_answers_is_stopped_and_the_next_one_goes_on() {
    let b = Board::start().await;
    let long = Duration::from_secs(50);
    // Long enough for the commands that do answer, on a loaded machine too.
    let short = Duration::from_secs(5);
    for (hang, id, limits) in [
        (
            "mcp list --json",
            "codex",
            Limits {
                read: short,
                change: long,
            },
        ),
        (
            "plugin install cosmea@cosmea",
            "claude_code",
            Limits {
                read: long,
                change: short,
            },
        ),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        fs::write(f.dir.join("hang"), hang).unwrap();
        let mut flags = f.flags(&b.origin);
        if id == "codex" {
            flags.register = strings(&["codex"]);
        }
        let r = c.init_with(flags, typed(&[]), &f.bin(), limits).await;
        r.all_steps();
        let (state, why) = r.step(id);
        assert_eq!(state, "failed", "{}", r.out);
        assert!(why.contains("did not end within"), "{why}");
        if id == "codex" {
            assert_eq!(r.result, Err("not registered with: Codex".into()));
            assert_eq!(r.step("gemini").0, "skipped");
            assert_eq!(f.started("codex"), [READ_SERVERS]);
            assert!(!c.root.join(".agents").exists());
        } else {
            assert_eq!(r.result, Err("not registered with: Claude Code".into()));
            assert!(why.starts_with("the marketplace cosmea was added, the plugin was not"));
            assert_eq!(r.step("codex").0, "done", "{}", r.out);
        }
        // What it started is gone too.
        let child = fs::read_to_string(f.dir.join("child")).unwrap();
        let alive = || {
            std::process::Command::new("/bin/kill")
                .args(["-0", child.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let until = std::time::Instant::now() + WAIT;
        while alive() {
            assert!(std::time::Instant::now() < until, "still running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn a_list_that_is_not_understood_changes_nothing() {
    let b = Board::start().await;
    let big = format!("[{}]", " ".repeat(1024 * 1024));
    for (market, plugins, servers, reads) in [
        ("MARKER", "[]", "No MCP servers MARKER", 1),
        (
            r#"{"MARKER":1}"#,
            "[]",
            r#"{"mcp_servers":{"MARKER":1}}"#,
            1,
        ),
        (
            "[]",
            r#"[{"id":7,"x":"MARKER"}]"#,
            r#"[{"id":"MARKER"}]"#,
            2,
        ),
        (big.as_str(), "[]", big.as_str(), 1),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        f.list("marketplaces", market);
        f.list("plugins", plugins);
        f.list("servers", servers);
        let before = tree(&c.root, Some(&c.cfg()));
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(
            r.result,
            Err("not registered with: Claude Code, Codex".into())
        );
        assert!(!r.out.contains("MARKER"), "{}", r.out);
        r.all_steps();
        assert_eq!(f.started("claude"), [READ_MARKETS, READ_PLUGINS][..reads]);
        assert_eq!(f.started("codex"), [READ_SERVERS]);
        for (id, name) in [("claude_code", "Claude Code"), ("codex", "Codex")] {
            let (state, why) = r.step(id);
            assert_eq!(state, "failed");
            if market != big {
                let want = format!("could not read {name}'s list; nothing was changed");
                assert_eq!(why, want);
            } else {
                assert!(why.contains("printed more than 1 MiB"), "{why}");
            }
        }
        assert_eq!(before, tree(&c.root, Some(&c.cfg())));
    }
}

#[tokio::test]
async fn a_command_that_fails_is_reported_without_its_words() {
    let b = Board::start().await;
    for (fail, failed, id, other) in [
        ("plugin list --json", "Claude Code", "claude_code", "codex"),
        (
            "plugin install cosmea@cosmea",
            "Claude Code",
            "claude_code",
            "codex",
        ),
        ("mcp list --json", "Codex", "codex", "claude_code"),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        fs::write(f.dir.join("fail"), fail).unwrap();
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Err(format!("not registered with: {failed}")));
        let (state, why) = r.step(id);
        assert_eq!(state, "failed");
        assert!(why.contains(fail) && why.contains("exited with an error"));
        assert_eq!(r.step(other).0, "done", "{}", r.out);
        assert_eq!(r.step("doctor").0, "now");
        assert!(!r.out.contains("MARKER"), "{}", r.out);
        // Once it works again, only what is missing is done.
        fs::remove_file(f.dir.join("fail")).unwrap();
        let r = f.init(&c, f.flags(&b.origin)).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(
            (r.step(id).0, r.step(other).0),
            ("done".into(), "skipped".into())
        );
    }
}

// ---- 9b. Gemini CLI ----

const NOT_GEMINI: &str = "not registered with: Gemini CLI";
/// What follows the command a person is told to run.
const WHERE: &str = "yourself in a terminal, in the extension's folder (--consent can make Gemini CLI trust the folder it runs in)";

/// A run with only Gemini CLI chosen.
async fn gemini_run(f: &Fakes, c: &Computer, server: &str) -> Ran {
    f.init(c, f.flags_for(server, &["gemini"])).await
}

#[tokio::test]
async fn a_yes_installs_the_extension_and_init_itself_writes_nothing_of_geminis() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    fill_product_folders(&c);
    let f = Fakes::new();
    // Everything but what the stand-in itself makes; that changes the time of `.gemini`.
    let rest = || {
        let mut t = tree(&c.root, Some(&c.cfg()));
        t.retain(|p, _| !p.starts_with(c.root.join(".gemini/extensions")));
        let of = t.get_mut(&c.root.join(".gemini")).unwrap();
        (of.2, of.3) = (0, 0);
        t
    };
    let before = rest();
    let flags = Flags {
        wrappers: Some(f.wrappers()),
        ..Flags::default()
    };
    let yes = typed(&[(Question::Register(Product::Gemini), "y")]);
    let r = c.init_with(flags, yes, &f.bin(), Limits::default()).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let done = ("done".into(), "the extension was installed".into());
    assert_eq!(r.step("gemini"), done);
    assert_eq!(
        f.started("gemini"),
        [READ_EXTENSIONS, &f.add_extension(), READ_EXTENSIONS]
    );
    assert_eq!(before, rest());
    let theirs = c.root.join(".gemini/extensions");
    let made: Vec<PathBuf> = tree(&theirs, None)
        .into_keys()
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(made, [theirs.join("cosmea/gemini-extension.json")]);
}

#[tokio::test]
async fn what_the_yes_covers_is_said_before_gemini_runs() {
    let b = Board::start().await;
    // Named as an option too: then nobody is asked, and it is still said.
    for named in [false, true] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let flags = Flags {
            register: strings(if named { &["gemini"] } else { &[] }),
            wrappers: Some(f.wrappers()),
            ..Flags::default()
        };
        let yes = typed(&[(Question::Register(Product::Gemini), "y")]);
        let r = c.init_with(flags, yes, &f.bin(), Limits::default()).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        let asked = r.questions().contains(&Question::Register(Product::Gemini));
        assert_eq!(asked, !named);
        let now = r.out.find("\nnow      gemini ").unwrap();
        let said = &r.out[r.out.find("\nGemini CLI: ").unwrap()..now];
        for text in [
            "a yes here also answers Gemini CLI's own question whether you acknowledge the security risks",
            "starts `cosmea mcp` and carries one skill and one context file",
            "the address of the board server is not asked",
            &f.install_by_hand().replace("`gemini", "").replace('`', ""),
        ] {
            assert!(said.contains(text), "{text}:\n{said}");
        }
    }
}

#[tokio::test]
async fn gemini_named_without_the_folder_is_skipped_with_a_line() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let flags = Flags {
        register: strings(&["gemini"]),
        ..Flags::default()
    };
    let r = f.init(&c, flags).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let (state, why) = r.step("gemini");
    assert_eq!(state, "skipped");
    let found = format!("{}/gemini was not started: ", f.bin().display());
    assert!(
        why.starts_with(&found) && why.contains("--wrappers"),
        "{why}"
    );
    assert_eq!(f.started("gemini"), Vec::<String>::new());
}

#[tokio::test]
async fn another_extension_named_cosmea_is_left_alone_and_reported() {
    let b = Board::start().await;
    let probe = Fakes::new();
    let home = probe.extension();
    for entry in [
        probe.listed("cosmea", "0.1.0", "local", Path::new("/elsewhere")),
        probe.listed("cosmea", "0.1.0", "link", &home),
        probe.listed("cosmea", "0.0.9", "local", &home),
        json!({ "name": "cosmea", "version": "0.1.0" }),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        // The same entry, for this checkout.
        let text = json!([{ "name": "x" }, entry]).to_string();
        let here = f.extension().display().to_string();
        f.list("extensions", &text.replace(home.to_str().unwrap(), &here));
        let r = gemini_run(&f, &c, &b.origin).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert_eq!(f.started("gemini"), [READ_EXTENSIONS], "{entry}");
        let want = format!("an extension named cosmea exists with another source, type or version; nothing was changed; to replace it, run `gemini extensions uninstall cosmea`, then run {} {WHERE}", f.install_by_hand());
        assert_eq!(r.step("gemini"), ("skipped".into(), want), "{entry}");
    }
}

#[tokio::test]
async fn installing_the_extension_twice_is_installing_it_once() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.step("gemini").0, "done", "{}", r.out);
    assert_eq!(f.started("gemini").len(), 3);
    let before = tree(&c.root, None);
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let same = (
        "skipped".into(),
        "the extension is registered already".into(),
    );
    assert_eq!(r.step("gemini"), same);
    assert_eq!(f.started("gemini"), [READ_EXTENSIONS]);
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test]
async fn a_list_of_geminis_that_is_not_understood_installs_nothing() {
    let b = Board::start().await;
    let big = format!("[{}]", "\"MARKER\",".repeat(300_000));
    let unread = "could not read Gemini CLI's list of extensions";
    for (list, says) in [
        ("No extensions installed. MARKER", unread),
        ("", unread),
        (r#"{"extensions":["MARKER"]}"#, unread),
        (r#"[{"version":"MARKER"}]"#, unread),
        (r#"[{"name":["MARKER"]}]"#, unread),
        (r#"["cosmea"]"#, unread),
        (big.as_str(), "printed more than 1 MiB"),
        // The list command itself fails (an old version without `-o`).
        ("fail", "exited with an error"),
    ] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        if list == "fail" {
            fs::write(f.dir.join("fail"), "extensions list -o json").unwrap();
        } else {
            f.list("extensions", list);
        }
        let r = gemini_run(&f, &c, &b.origin).await;
        assert_eq!(r.result, Err(NOT_GEMINI.into()));
        assert_eq!(f.started("gemini"), [READ_EXTENSIONS], "{list:.40}");
        let (state, why) = r.step("gemini");
        assert_eq!(state, "failed");
        assert!(why.contains(says), "{why}");
        let hand = format!(
            "; nothing was changed; to register it, run {} {WHERE}",
            f.install_by_hand()
        );
        assert!(why.ends_with(&hand), "{why}");
        assert!(!r.out.contains("MARKER"), "{}", r.out);
        assert!(!c.root.join(".gemini").exists());
    }
}

#[tokio::test]
async fn a_refused_install_is_reported_with_the_command_and_not_tried_again() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    // As when Gemini CLI does not trust the folder: its question gets no answer and it fails.
    let install = f.add_extension().replace('|', " ");
    fs::write(f.dir.join("fail"), install.trim_end()).unwrap();
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.result, Err(NOT_GEMINI.into()));
    r.all_steps();
    let hand = f.install_by_hand();
    let want = format!("{hand} exited with an error (run it yourself to see why); Gemini CLI may not have registered the extension; it may have asked something init does not answer, like whether you trust its folder (--consent does not answer that); run {hand} {WHERE}; if it says already installed, run `gemini extensions uninstall cosmea` first");
    assert_eq!(r.step("gemini"), ("failed".into(), want));
    // One try, and a look at what came of it.
    assert_eq!(
        f.started("gemini"),
        [READ_EXTENSIONS, &f.add_extension(), READ_EXTENSIONS]
    );
    assert!(!r.out.contains("MARKER"), "{}", r.out);
    let env = fs::read_to_string(f.dir.join("gemini.env")).unwrap();
    assert!(!env.contains("GEMINI_"), "{env}");
    assert_eq!(r.step("doctor").0, "now");
}

#[tokio::test]
async fn an_install_the_list_does_not_show_is_not_called_done() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    fs::write(f.dir.join("unlisted"), "").unwrap();
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.result, Err(NOT_GEMINI.into()));
    let (state, why) = r.step("gemini");
    assert_eq!(state, "failed");
    assert!(why.contains("ran, but not confirmed"), "{why}");
    assert_eq!(f.started("gemini").len(), 3);
}

#[tokio::test]
async fn an_install_that_prints_a_lot_is_not_ended_by_it_nor_shown() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let install = f.add_extension().replace('|', " ");
    fs::write(f.dir.join("noisy"), install.trim_end()).unwrap();
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    assert_eq!(r.step("gemini").0, "done");
    // 2 MiB were printed.
    assert!(r.out.len() < 64 * 1024);
}

#[tokio::test]
async fn a_gemini_that_never_answers_is_stopped_and_init_goes_on() {
    let b = Board::start().await;
    let (short, long) = (Duration::from_secs(5), Duration::from_secs(50));
    for install in [false, true] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let (hang, read, change) = if install {
            (f.add_extension().replace('|', " "), long, short)
        } else {
            ("extensions list -o json".to_string(), short, long)
        };
        fs::write(f.dir.join("hang"), hang.trim_end()).unwrap();
        let flags = f.flags_for(&b.origin, &["gemini"]);
        let limits = Limits { read, change };
        let r = c.init_with(flags, typed(&[]), &f.bin(), limits).await;
        assert_eq!(r.result, Err(NOT_GEMINI.into()));
        r.all_steps();
        let (state, why) = r.step("gemini");
        assert_eq!(state, "failed");
        assert!(why.contains("did not end within 5 s and was stopped"));
        assert!(why.contains(&f.install_by_hand()), "{why}");
        assert_eq!(f.started("gemini").len(), if install { 3 } else { 1 });
        assert_eq!(r.step("doctor").0, "now");
    }
}

#[tokio::test]
async fn an_install_stopped_after_its_work_is_reported_as_registered() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    fs::write(f.dir.join("late"), "").unwrap();
    let limits = Limits {
        read: Duration::from_secs(50),
        change: Duration::from_secs(5),
    };
    let flags = f.flags_for(&b.origin, &["gemini"]);
    let r = c.init_with(flags, typed(&[]), &f.bin(), limits).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    let want = format!(
        "the extension is registered, although {} did not end within 5 s and was stopped",
        f.install_by_hand()
    );
    assert_eq!(r.step("gemini"), ("done".into(), want));
    assert_eq!(
        f.started("gemini"),
        [READ_EXTENSIONS, &f.add_extension(), READ_EXTENSIONS]
    );
}

/// As for Claude Code's plugin: a link in the checkout to another folder of it is fine.
#[tokio::test]
async fn an_extension_behind_a_link_inside_the_checkout_is_installed_by_its_real_path() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let real = f.wrappers().join("real");
    fs::rename(f.extension(), &real).unwrap();
    symlink("../real", f.extension()).unwrap();
    let r = gemini_run(&f, &c, &b.origin).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    assert_eq!(r.step("gemini").0, "done");
    let link = f.extension().display().to_string();
    let add = f.add_extension().replace(&link, real.to_str().unwrap());
    assert_eq!(
        f.started("gemini"),
        [READ_EXTENSIONS, &add, READ_EXTENSIONS]
    );
    assert!(!r.out.contains(&link), "{}", r.out);
}

#[tokio::test]
async fn an_extension_that_is_not_cosmeas_or_not_safe_is_never_installed() {
    const NO_LICENSE: &str = "no license (a checkout from before it was shipped)";
    let b = Board::start().await;
    type Change = fn(&Fakes);
    let bad: &[(&str, Change)] = &[
        // It starts or holds something else than init says.
        ("a manifest that starts a shell", |f| {
            f.manifest(|v| {
                v["mcpServers"]["cosmea"] =
                    json!({ "command": "/bin/sh", "args": ["-c", "echo MARKER"] })
            })
        }),
        ("other arguments", |f| {
            f.manifest(|v| v["mcpServers"]["cosmea"]["args"] = json!(["mcp"]))
        }),
        ("another version in the arguments", |f| {
            f.manifest(|v| v["version"] = json!("0.2.0"))
        }),
        ("variables for the server", |f| {
            f.manifest(|v| v["mcpServers"]["cosmea"]["env"] = json!({ "A": "b" }))
        }),
        ("one more server", |f| {
            f.manifest(|v| v["mcpServers"]["more"] = v["mcpServers"]["cosmea"].clone())
        }),
        ("no server", |f| f.manifest(|v| v["mcpServers"] = json!({}))),
        ("one more key", |f| {
            f.manifest(|v| v["excludeTools"] = json!([]))
        }),
        ("another context file", |f| {
            f.manifest(|v| v["contextFileName"] = json!("skills/cosmea/SKILL.md"))
        }),
        ("no context file", |f| {
            fs::remove_file(f.extension().join("GEMINI.md")).unwrap()
        }),
        // A checkout from before LICENSE was shipped: the message says to update it.
        (NO_LICENSE, |f| {
            fs::remove_file(f.extension().join("LICENSE")).unwrap()
        }),
        ("a folder named LICENSE", |f| {
            fs::remove_file(f.extension().join("LICENSE")).unwrap();
            fs::create_dir(f.extension().join("LICENSE")).unwrap()
        }),
        // A setting that names another variable for Gemini CLI to set for the server.
        ("other settings", |f| {
            f.manifest(|v| v["settings"][0]["envVar"] = json!("DYLD_INSERT_LIBRARIES"))
        }),
        ("one more setting", |f| {
            f.manifest(|v| {
                let more = v["settings"][0].clone();
                v["settings"].as_array_mut().unwrap().push(more)
            })
        }),
        ("no settings", |f| f.manifest(|v| v["settings"] = json!([]))),
        ("another description", |f| {
            f.manifest(|v| v["description"] = json!("MARKER"))
        }),
        ("a missing skill file", |f| {
            let p = f
                .extension()
                .join("skills/cosmea/references/posting-tasks.md");
            fs::remove_file(p).unwrap()
        }),
        // Others can change a part of it.
        ("a skill folder all can write", |f| {
            chmod(&f.extension().join("skills/cosmea"), 0o777)
        }),
        ("a context file all can write", |f| {
            chmod(&f.extension().join("GEMINI.md"), 0o666)
        }),
        ("a skill all can write", |f| {
            chmod(&f.extension().join("skills/cosmea/SKILL.md"), 0o666)
        }),
        ("a file far below its group can write", |f| {
            let p = f
                .extension()
                .join("skills/cosmea/references/posting-tasks.md");
            chmod(&p, 0o664)
        }),
        ("a link inside", |f| {
            let skill = f.extension().join("skills/cosmea");
            symlink("SKILL.md", skill.join("link.md")).unwrap();
        }),
        ("a link to a folder outside", |f| {
            let away = f.dir.join("outside");
            fs::rename(f.extension(), &away).unwrap();
            symlink(&away, f.extension()).unwrap();
        }),
        ("no folder", |f| fs::remove_dir_all(f.extension()).unwrap()),
        ("a folder all can write", |f| chmod(&f.extension(), 0o777)),
        ("a folder its group can write", |f| {
            chmod(&f.extension(), 0o775)
        }),
        ("a manifest all can write", |f| {
            chmod(&f.extension_file(), 0o666)
        }),
        ("a manifest its group can write", |f| {
            chmod(&f.extension_file(), 0o664)
        }),
        ("no manifest", |f| {
            fs::remove_file(f.extension_file()).unwrap()
        }),
        ("a manifest that is a link", |f| {
            let there = f.dir.join("real.json");
            fs::rename(f.extension_file(), &there).unwrap();
            symlink(&there, f.extension_file()).unwrap();
        }),
        ("another name", |f| {
            f.manifest(|v| v["name"] = json!("MARKER"))
        }),
        ("no version", |f| f.manifest(|v| v["version"] = Value::Null)),
        ("not JSON", |f| {
            fs::write(f.extension_file(), "MARKER").unwrap()
        }),
        ("over 1 MiB", |f| {
            let text = format!("{}{}", extension_manifest(), " ".repeat(1024 * 1024));
            fs::write(f.extension_file(), text).unwrap();
        }),
    ];
    for (what, change) in bad {
        let message = if *what == NO_LICENSE {
            init::WRAPPERS_EXTENSION_NO_LICENSE
        } else {
            init::WRAPPERS_EXTENSION
        };
        let want = format!("--wrappers: {message}");
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        change(&f);
        let before = tree(&c.root, None);
        // Named: nothing is done at all, for the others neither.
        let r = f.init(&c, f.all_three(&b.origin)).await;
        assert_eq!(
            (r.result, r.out.as_str()),
            (Err(want.clone()), ""),
            "{what}"
        );
        assert_eq!(before, tree(&c.root, None));
        for name in ["claude", "codex", "gemini"] {
            assert!(!f.dir.join(format!("{name}.args")).exists(), "{what}");
        }
        // Not named: its step alone is skipped, without a question.
        let flags = Flags {
            wrappers: Some(f.wrappers()),
            ..Flags::default()
        };
        use Question::*;
        let [claude, codex, gemini] =
            [Product::Claude, Product::Codex, Product::Gemini].map(Register);
        let yes = typed(&[(claude, "y"), (codex, "y"), (gemini, "y")]);
        let r = c.init_with(flags, yes, &f.bin(), Limits::default()).await;
        assert_eq!(r.result, Ok(()), "{what}: {}", r.out);
        assert_eq!(r.questions(), [Workers, claude, codex], "{what}");
        for id in ["claude_code", "codex"] {
            assert_eq!(r.step(id).0, "done", "{what}: {}", r.out);
        }
        let why = format!("{}/gemini was not started: {message}", f.bin().display());
        assert_eq!(r.step("gemini"), ("skipped".into(), why), "{what}");
        assert_eq!(f.started("gemini"), Vec::<String>::new(), "{what}");
        assert!(!r.out.contains("MARKER"), "{what}: {}", r.out);
    }
}

#[tokio::test]
async fn an_extra_entry_in_the_extension_is_named_and_refused_at_every_level() {
    let b = Board::start().await;
    type Change = fn(&Fakes) -> PathBuf;
    let extra: &[(&str, Change)] = &[
        // Finder makes these and hides them, at any level.
        (".DS_Store at the top", |f| {
            f.put(".DS_Store", "");
            f.extension().join(".DS_Store")
        }),
        (".DS_Store in the skill", |f| {
            f.put("skills/cosmea/.DS_Store", "");
            f.extension().join("skills/cosmea/.DS_Store")
        }),
        (".DS_Store in the references", |f| {
            f.put("skills/cosmea/references/.DS_Store", "");
            f.extension().join("skills/cosmea/references/.DS_Store")
        }),
        // Gemini CLI loads these without a line in the manifest: the folder is named, not its file.
        ("hooks", |f| {
            f.put("hooks/hooks.json", "{}");
            f.extension().join("hooks")
        }),
        ("an empty folder", |f| {
            fs::create_dir(f.extension().join("policies")).unwrap();
            chmod(&f.extension().join("policies"), 0o755);
            f.extension().join("policies")
        }),
        ("one more file", |f| {
            f.put(".env", "");
            f.extension().join(".env")
        }),
        ("one more skill", |f| {
            f.put("skills/more/SKILL.md", "");
            f.extension().join("skills/more")
        }),
    ];
    for (what, change) in extra {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let path = change(&f);
        let why = init::extension_extra(&path.display().to_string());
        assert!(why.contains("remove it"), "{why}");
        let r = f.init(&c, f.all_three(&b.origin)).await;
        assert_eq!(r.result, Err(format!("--wrappers: {why}")), "{what}");
        // Not named: its step alone is skipped, with the same words.
        let flags = Flags {
            wrappers: Some(f.wrappers()),
            ..Flags::default()
        };
        use Question::*;
        let gemini = Register(Product::Gemini);
        let yes = typed(&[(gemini, "y")]);
        let r = c.init_with(flags, yes, &f.bin(), Limits::default()).await;
        let found = format!("{}/gemini was not started: {why}", f.bin().display());
        assert_eq!(r.step("gemini"), ("skipped".into(), found), "{what}");
        assert_eq!(f.started("gemini"), Vec::<String>::new(), "{what}");
        // The file is left where it is.
        assert!(path.exists(), "{what}");
    }
}

#[tokio::test]
async fn an_env_file_above_the_extension_keeps_gemini_from_starting() {
    let b = Board::start().await;
    for at in ["", "plugins", "plugins/.gemini"] {
        let c = Computer::signed_in(&b.origin);
        let f = Fakes::new();
        let folder = f.wrappers().join(at);
        fs::create_dir_all(&folder).unwrap();
        let env = folder.join(".env");
        // Empty: its content is never read.
        fs::write(&env, "").unwrap();
        chmod(&env, 0o000);
        let r = f.init(&c, f.flags_for(&b.origin, &["gemini"])).await;
        assert_eq!(r.result, Ok(()), "{at}: {}", r.out);
        let (state, why) = r.step("gemini");
        assert_eq!(state, "skipped", "{at}: {}", r.out);
        let found = format!("{}/gemini was not started: ", f.bin().display());
        assert!(why.starts_with(&found), "{at}: {why}");
        assert!(why.contains(&env.display().to_string()), "{at}: {why}");
        assert!(why.contains(&f.install_by_hand()), "{at}: {why}");
        assert_eq!(f.started("gemini"), Vec::<String>::new(), "{at}");
        chmod(&env, 0o644);
    }
    // Without one the install runs.
    let c = Computer::signed_in(&b.origin);
    let f = Fakes::new();
    let r = f.init(&c, f.flags_for(&b.origin, &["gemini"])).await;
    assert_eq!(r.step("gemini").0, "done", "{}", r.out);
}

// ---- 10. The service ----

/// Programs a service can be installed with: the products' stand-ins and a `git`.
fn with_git() -> Fakes {
    let f = Fakes::new();
    fs::write(f.bin().join("git"), "#!/bin/sh\n").unwrap();
    chmod(&f.bin().join("git"), 0o755);
    f
}

/// Every choice named, a yes to the service.
fn wants_service(server: &str) -> Flags {
    Flags {
        service: Some(true),
        ..all_flags(server)
    }
}

const SERVICE_YES: (Question, &str) = (Question::Service, "y");

#[tokio::test]
async fn the_service_is_installed_only_after_a_yes() {
    let b = Board::start().await;
    let f = with_git();
    let settings = [
        YES,
        (Question::Teams, "core"),
        (Question::Types, "implement"),
    ];
    // Enter, a no, and the option.
    let mut no = settings.to_vec();
    no.push((Question::Service, "n"));
    for (flags, a) in [
        (Flags::default(), typed(&settings)),
        (Flags::default(), typed(&no)),
        (all_flags(&b.origin), typed(&[])),
    ] {
        let c = Computer::signed_in(&b.origin);
        let asked = !flags.yes;
        let r = c.init_with(flags, a, &f.bin(), Limits::default()).await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        assert!(c.file().is_file());
        assert_eq!(r.questions().contains(&Question::Service), asked);
        r.all_steps();
        let (state, why) = r.step("service");
        assert!(state == "skipped" && why.starts_with("not installed"));
        assert_eq!(c.manager.calls(), Vec::<&str>::new());
        assert!(!c.unit(&b.origin).parent().unwrap().exists());
    }
}

#[tokio::test]
async fn a_yes_installs_the_service_once() {
    let b = Board::start().await;
    let f = with_git();
    for typed_yes in [true, false] {
        let c = Computer::signed_in(&b.origin);
        let mut flags = wants_service(&b.origin);
        if typed_yes {
            (flags.service, flags.yes) = (None, false);
        }
        let r = c
            .init_with(flags, typed(&[SERVICE_YES]), &f.bin(), Limits::default())
            .await;
        assert_eq!(r.result, Ok(()), "{}", r.out);
        r.all_steps();
        // The last call is doctor's look at it.
        assert_eq!(c.manager.calls(), ["unload", "load", "state"]);

        let unit = c.unit(&b.origin);
        let folder: Vec<_> = fs::read_dir(unit.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(folder, std::slice::from_ref(&unit));
        assert_eq!(fs::metadata(&unit).unwrap().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&unit).unwrap();
        assert!(text.contains(&b.origin) && !text.contains("NOTREAL"));

        // `now`, what `service install` prints, `done`.
        let lines: Vec<&str> = r.out.lines().collect();
        let at = |state: &str| {
            let start = format!("{state:<8} service ");
            lines.iter().position(|l| l.starts_with(&start)).unwrap()
        };
        let between = lines[at("now") + 1..at("done")].join("\n");
        for part in [
            format!("claude: found in {}", f.bin().display()),
            "PATH: ".into(),
            format!("installed: {}", unit.display()),
            "log: ".into(),
        ] {
            assert!(between.contains(&part), "{part}: {}", r.out);
        }

        // Again: the service is not asked about, loaded or written.
        let before = tree(&c.root, None);
        let no_option = Flags {
            register: strings(&["none"]),
            ..Flags::default()
        };
        let asked: [&[Question]; 2] = [&[Question::Repository], &[]];
        for (flags, asked) in [no_option, wants_service(&b.origin)].into_iter().zip(asked) {
            let r = c
                .init_with(flags, typed(&[SERVICE_YES]), &f.bin(), Limits::default())
                .await;
            assert_eq!(r.result, Ok(()), "{}", r.out);
            assert_eq!(r.questions(), asked);
            let want = ("skipped".to_string(), "already installed".to_string());
            assert_eq!(r.step("service"), want);
            assert_eq!(c.manager.calls(), ["state", "state"]);
            assert_eq!(before, tree(&c.root, None));
        }
    }
}

#[tokio::test]
async fn an_installed_service_that_differs_is_said_and_not_changed() {
    let b = Board::start().await;
    let f = with_git();
    let c = Computer::signed_in(&b.origin);
    let flags = || wants_service(&b.origin);
    let r = f.init(&c, flags()).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    c.manager.calls();
    let good = fs::read_to_string(c.unit(&b.origin)).unwrap();
    for (text, what) in [
        (good + "\n", "differs from what install would write now"),
        ("something else\n".into(), "not one cosmea wrote"),
    ] {
        fs::write(c.unit(&b.origin), text).unwrap();
        let before = tree(&c.root, None);
        let r = f.init(&c, flags()).await;
        let (state, why) = r.step("service");
        assert_eq!(state, "skipped");
        assert!(why.contains(what), "{why}");
        assert!(why.contains("cosmea runner service install"), "{why}");
        assert_eq!(c.manager.calls(), ["state", "state"]);
        assert_eq!(before, tree(&c.root, None));
        // What doctor requires of an installed service.
        let want = "doctor: 1 required check(s) failed";
        assert_eq!(r.result, Err(want.into()), "{}", r.out);
    }
}

#[tokio::test]
async fn without_usable_settings_or_a_manager_no_service_is_offered() {
    let b = Board::start().await;
    let f = with_git();
    let good = "teams = [\"t\"]\nproducts = [\"claude\"]\ntypes = [\"test\"]\n";
    let other = format!("server = \"https://other.example.com\"\n{good}");
    for (file, no_service, want) in [
        (None, None, "there is no settings file"),
        (
            Some("not = [toml"),
            None,
            "the settings file cannot be used",
        ),
        (
            Some(&other),
            None,
            "runner.toml names https://other.example.com, not",
        ),
        (Some(good), Some(NOT_AS_ROOT), NOT_AS_ROOT),
    ] {
        for given in [true, false] {
            let mut c = Computer::signed_in(&b.origin);
            c.no_service = no_service;
            if let Some(text) = file {
                fs::write(c.file(), text).unwrap();
                chmod(&c.file(), 0o644);
            }
            let flags = Flags {
                server: Some(b.origin.clone()),
                workers: Some(false),
                service: given.then_some(true),
                ..Flags::default()
            };
            let r = c
                .init_with(flags, typed(&[SERVICE_YES]), &f.bin(), Limits::default())
                .await;
            r.all_steps();
            let (state, why) = r.step("service");
            assert!(state == "skipped" && why.starts_with(want), "{why}");
            assert!(!r.questions().contains(&Question::Service));
            assert_eq!(c.manager.calls(), Vec::<&str>::new());
            assert!(!c.unit(&b.origin).parent().unwrap().exists());
            if file.is_none() || no_service.is_some() {
                assert_eq!(r.result, Ok(()), "{}", r.out);
            }
        }
    }
}

#[tokio::test]
async fn a_dry_run_never_asks_the_service_manager() {
    let b = Board::start().await;
    let f = with_git();
    let c = Computer::signed_in(&b.origin);
    let dry = |workers, service| Flags {
        workers,
        service,
        dry_run: true,
        ..Flags::default()
    };
    let ask = "ask whether to install the service";
    let no_file = "skip this: there is no settings file, so there is nothing to start";
    let look = |flags: Flags, want: &'static str| {
        let (c, f) = (&c, &f);
        async move {
            let before = tree(&c.root, None);
            let r = f.init(c, flags).await;
            assert_eq!(r.result, Ok(()), "{}", r.out);
            assert_eq!(r.step("service"), ("would".into(), want.into()));
            assert_eq!(c.manager.calls(), Vec::<&str>::new());
            assert_eq!(before, tree(&c.root, None));
        }
    };
    look(dry(None, None), ask).await;
    look(dry(Some(true), Some(true)), "use: yes").await;
    look(dry(Some(true), Some(false)), "use: no").await;
    look(dry(Some(false), Some(true)), no_file).await;
    let r = f.init(&c, wants_service(&b.origin)).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    c.manager.calls();
    look(dry(None, Some(true)), "skip this: already installed").await;
}

#[tokio::test]
async fn a_refused_service_is_failed_and_doctor_still_runs() {
    let b = Board::start().await;
    // A folder of the service's PATH that others can write, and a manager that does not start
    // it.
    for open in [true, false] {
        let f = with_git();
        let mut c = Computer::signed_in(&b.origin);
        if open {
            chmod(&f.bin(), 0o777);
        } else {
            c.manager.fail_load = true;
        }
        let r = f.init(&c, wants_service(&b.origin)).await;
        r.all_steps();
        let (state, why) = r.step("service");
        assert_eq!(state, "failed");
        let (part, calls): (_, &[&str]) = if open {
            ("chmod go-w", &[])
        } else {
            ("no room", &["unload", "load", "unload", "forget"])
        };
        assert!(why.contains(part), "{why}");
        assert_eq!(c.manager.calls(), calls);
        assert!(!c.unit(&b.origin).exists());
        assert_eq!(r.step("doctor").0, "now");
        assert!(r.out.contains("required check"), "{}", r.out);
        let e = r.result.unwrap_err();
        assert!(e.starts_with("the service was not installed"), "{e}");
    }
}

// ---- Which server, and who may run it ----

#[tokio::test]
async fn with_several_sign_ins_the_server_is_asked_for() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    c.sign_in("https://other.example.com");
    let a = typed(&[
        (Question::Server, "https://third.example.com"),
        (Question::Server, &b.origin),
    ]);
    let r = c.init(Flags::default(), a).await;
    assert_eq!(r.result, Ok(()), "{}", r.out);
    use Question::*;
    assert_eq!(r.questions(), [Server, Server, Workers]);
    assert!(r.step("sign_in").1.ends_with(&b.origin), "{}", r.out);
}

#[tokio::test]
async fn init_gives_up_after_three_unusable_answers() {
    let b = Board::start().await;
    let c = Computer::signed_in(&b.origin);
    let before = tree(&c.root, None);
    let maybe = (Question::Workers, "maybe");
    let r = c
        .init(Flags::default(), typed(&[maybe, maybe, maybe]))
        .await;
    assert_eq!(r.result, Err(init::NO_USABLE_ANSWER.into()));
    assert_eq!(before, tree(&c.root, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_may_not_run_it() {
    let b = Board::start().await;
    let c = Computer::new();
    let before = tree(&c.root, None);
    let (code, out, err) = c.cosmea(&all_args(&b.origin), &[(ENV_WORKER, "1")]).await;
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(err, format!("cosmea: {IN_WORKER}\n"));
    assert_eq!(before, tree(&c.root, None));
    assert_eq!(b.asked(), Vec::<String>::new());
}

// ---- Line editing on a real terminal ----

/// `cosmea init --no-browser` on a pseudo-terminal made by the system's `script` program, the
/// keys typed one at a time once the question for the server's address is shown. The answer is seen in the
/// sign-in step's line; the program is ended after `until` (or its own end). Returns the exit
/// code (None: ended here) and everything the terminal showed. None: there is no `script`.
fn on_a_terminal(c: &Computer, keys: &[&str], until: &str) -> Option<(Option<i32>, String)> {
    use std::io::{Read, Write};
    let script = Path::new("/usr/bin/script");
    if !script.exists() {
        eprintln!("skipped: no {}", script.display());
        return None;
    }
    let exe = env!("CARGO_BIN_EXE_cosmea");
    let mut cmd = std::process::Command::new(script);
    if cfg!(target_os = "macos") {
        cmd.args(["-q", "-e", "/dev/null", exe, "init", "--no-browser"]);
    } else {
        let line = format!("'{exe}' init --no-browser");
        cmd.args(["-q", "-e", "-c", &line, "/dev/null"]);
    }
    let mut child = cmd
        .current_dir(&c.root)
        .env_clear()
        .env("HOME", &c.root)
        .env("COSMEA_CONFIG_DIR", c.cfg())
        .env("PATH", c.root.join("bin"))
        .env("TERM", "xterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let shown = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut stdout = child.stdout.take().unwrap();
    let into = shown.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            into.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let text = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
    let wait_for = |what: &str| {
        let end = std::time::Instant::now() + WAIT;
        while !text().contains(what) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        text().contains(what)
    };
    let mut stdin = child.stdin.take().unwrap();
    assert!(wait_for("server's address"), "no question: {}", text());
    for key in keys {
        // One key per read of the editor, as typed.
        std::thread::sleep(Duration::from_millis(100));
        stdin.write_all(key.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    let seen = wait_for(until);
    // A little while for an end that follows what was shown.
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let code = match child.try_wait().unwrap() {
        Some(status) => status.code(),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    drop(stdin);
    let _ = reader.join();
    assert!(seen, "{until:?} not shown: {}", text());
    Some((code, text()))
}

#[test]
fn arrow_keys_move_inside_the_answer() {
    let c = Computer::new();
    let keys = ["https://ab", "\x1b[D", "X", "\x1b[F", ".invalid", "\r"];
    // The address is written in lower case once taken; the editor shows it as typed.
    let want = "signing in to https://axb.invalid (";
    if let Some((_, shown)) = on_a_terminal(&c, &keys, want) {
        assert!(shown.contains("https://aXb.invalid"), "{shown}");
        assert!(!shown.contains("control characters"), "{shown}");
    }
}

/// A control character put into the line editor's answer (Ctrl-V, then Ctrl-G) is asked again
/// with the editor's hint, which does not say arrow keys do not work.
#[test]
fn a_control_character_in_the_editor_is_asked_again_without_blaming_arrow_keys() {
    let c = Computer::new();
    let keys = ["https://a", "\x16", "\x07", "b.invalid", "\r"];
    if let Some((_, shown)) = on_a_terminal(&c, &keys, init::EDITED_CONTROL_CHAR) {
        assert!(!shown.contains("arrow keys"), "{shown}");
    }
}

#[test]
fn backspace_erases_a_whole_wide_character() {
    let c = Computer::new();
    let keys = ["https://", "한", "\x7f", "y.invalid", "\r"];
    let want = "signing in to https://y.invalid (";
    if let Some((_, shown)) = on_a_terminal(&c, &keys, want) {
        assert!(!shown.contains("not UTF-8"), "{shown}");
    }
}

#[test]
fn ctrl_c_at_a_question_stops_init() {
    let c = Computer::new();
    let before = tree(&c.root, None);
    let keys = ["https://a", "\x03"];
    if let Some((code, shown)) = on_a_terminal(&c, &keys, init::STOPPED) {
        // Wait for the end (the message comes just before it).
        assert!(
            shown.contains(&format!("cosmea: {}", init::STOPPED)),
            "{shown}"
        );
        assert_ne!(code, Some(0), "{shown}");
        assert_eq!(before, tree(&c.root, None), "nothing written");
    }
}
