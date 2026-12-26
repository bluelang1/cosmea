//! `cosmea mcp` (stage M5a), the stdio bridge to the board server's `/mcp`. Most tests run it
//! in-process against a tiny HTTP server on loopback that counts and records its requests; the
//! ones that need the board's own rules run a real Barycenter with PostgreSQL (gated like
//! `tests/login.rs`).

#[path = "../../server/tests/support/schema.rs"]
#[allow(dead_code)]
mod schema;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{self, AppState, Limits, Readiness, ServeOptions};
use barycenter::web::SignIn;
use cosmea::api::{Api, VERSION};
use cosmea::credentials::{Entry, Store};
use cosmea::mcp::{self, Options, ALLOW, REFUSE};
use cosmea::Token;
use serde_json::{json, Value};
use sqlx::Connection;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};
use tokio::net::{TcpListener, TcpStream};

const MARKER: &str = "MARKERTOKEN-not-a-real-one";
const BODY_MARKER: &str = "SERVERBODYTEXT";
const MODERN: &str = "2026-07-28";
const TEAM: &str = "example-team";

// ── The fake server ────────────────────────────────────────────────────────

struct Seen {
    /// Request line and headers, in lower case.
    head: String,
    /// The request as it came, headers included.
    raw: String,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}: ")))
    }
}

#[derive(Clone, Default)]
struct Reply {
    status: u16,
    headers: String,
    body: String,
    delay: Duration,
}

fn reply(status: u16, body: impl Into<String>) -> Reply {
    Reply {
        status,
        body: body.into(),
        ..Reply::default()
    }
}

struct Fake {
    origin: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// The most requests that were being answered at once.
    most: Arc<AtomicUsize>,
}

impl Fake {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

async fn fake(answer: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let most: Arc<AtomicUsize> = Arc::default();
    let now: Arc<AtomicUsize> = Arc::default();
    let answer = Arc::new(answer);
    let (seen2, most2) = (seen.clone(), most.clone());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (seen, most, now, answer) =
                (seen2.clone(), most2.clone(), now.clone(), answer.clone());
            tokio::spawn(async move {
                let Some(r) = read_request(&mut s).await else {
                    return;
                };
                let a = answer(&r.body);
                seen.lock().unwrap().push(r);
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(a.delay).await;
                now.fetch_sub(1, Ordering::SeqCst);
                let text = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{}\r\n{}",
                    a.status,
                    a.body.len(),
                    a.headers,
                    a.body
                );
                let _ = s.write_all(text.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    Fake { origin, seen, most }
}

async fn read_request(s: &mut TcpStream) -> Option<Seen> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let head = text[..end].to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + length {
                let body = serde_json::from_slice(&raw[end + 4..]).unwrap_or(Value::Null);
                return Some(Seen {
                    head,
                    raw: text,
                    body,
                });
            }
        }
        match s.read(&mut chunk).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}

/// A server that works: agrees to the asked version, lists a few tools (one holder-side, one
/// unknown), and answers calls with the tool's name.
fn good(m: &Value) -> Reply {
    let Some(id) = m.get("id") else {
        return reply(202, "");
    };
    let result = match m["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": m["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "fake", "version": "1" },
        }),
        "tools/list" => json!({
            "tools": [{ "name": "whoami" }, { "name": "lease_tick" }, { "name": "task_of_tomorrow" },
                      { "name": "board_read", "description": "d" }],
            "ttlMs": 5, "nextCursor": "c",
        }),
        _ => {
            json!({ "content": [{ "type": "text", "text": format!("ran {}", m["params"]["name"]) }] })
        }
    };
    reply(
        200,
        json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string(),
    )
}

// ── Driving the bridge ─────────────────────────────────────────────────────

/// A configuration directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        Dir(std::env::temp_dir().join(format!("cosmea-mcp-test-{}", uuid::Uuid::new_v4().simple())))
    }

    fn store(&self) -> Store {
        Store::new(self.0.clone())
    }

    /// Signed in to `origin` with `token`.
    fn signed_in(origin: &str, token: &str) -> Dir {
        let d = Dir::new();
        d.sign_in(origin, token);
        d
    }

    fn sign_in(&self, origin: &str, token: &str) {
        self.store()
            .put(
                origin,
                Entry {
                    token: Token::new(token),
                    runner: "desk".into(),
                    runner_uid: "00000000-0000-7000-8000-000000000000".into(),
                    account: "ada".into(),
                },
            )
            .unwrap();
    }

    fn options(&self) -> Options {
        Options::new(Some(self.store()))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A writer that keeps what is written.
#[derive(Clone, Default)]
struct Kept(Arc<Mutex<Vec<u8>>>);

impl Kept {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl AsyncWrite for Kept {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(b);
        Poll::Ready(Ok(b.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The bridge over `input` until it ends: the lines of stdout, and stderr.
async fn run(opts: Options, input: impl AsyncRead + Unpin) -> (Vec<String>, String) {
    let (out, err) = (Kept::default(), Kept::default());
    mcp::serve(opts, input, out.clone(), err.clone())
        .await
        .unwrap();
    let out = out.text();
    assert!(out.is_empty() || out.ends_with('\n'), "{out}");
    let lines: Vec<String> = out.lines().map(String::from).collect();
    for l in &lines {
        let v: Value = serde_json::from_str(l).unwrap();
        assert_eq!(v["jsonrpc"], "2.0", "{l}");
    }
    let err = err.text();
    for text in [&out, &err] {
        assert!(!text.contains("MARKERTOKEN"), "{text}");
        assert!(!text.contains(BODY_MARKER), "{text}");
    }
    (lines, err)
}

/// [`run`] over whole messages; the answers parsed.
async fn send(opts: Options, messages: &[Value]) -> (Vec<Value>, String) {
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let (lines, err) = run(opts, input.as_bytes()).await;
    let answers = lines.iter().map(|l| serde_json::from_str(l).unwrap());
    (answers.collect(), err)
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn call(id: i64, name: &str, args: Value) -> Value {
    request(id, "tools/call", json!({ "name": name, "arguments": args }))
}

fn initialize(id: i64, version: &str) -> Value {
    request(
        id,
        "initialize",
        json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }),
    )
}

/// `m` in the modern (2026-07-28) form.
fn modern(mut m: Value) -> Value {
    m["params"]["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": MODERN });
    m
}

/// `m` as a notification.
fn without_id(mut m: Value) -> Value {
    m.as_object_mut().unwrap().remove("id");
    m
}

/// The text of a tool result that is an error.
fn refusal(v: &Value) -> &str {
    assert_eq!(v["result"]["isError"], true, "{v}");
    v["result"]["content"][0]["text"].as_str().unwrap()
}

/// The bridge kept open, for tests that do something between messages.
struct Client {
    input: DuplexStream,
    lines: tokio::io::Lines<BufReader<DuplexStream>>,
    done: tokio::task::JoinHandle<Result<(), String>>,
}

impl Client {
    fn start(opts: Options) -> Client {
        let (input, theirs) = tokio::io::duplex(1 << 20);
        let (out, lines) = tokio::io::duplex(1 << 20);
        Client {
            input,
            lines: BufReader::new(lines).lines(),
            done: tokio::spawn(mcp::serve(opts, theirs, out, tokio::io::sink())),
        }
    }

    async fn ask_raw(&mut self, m: &Value) -> String {
        let line = format!("{m}\n");
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.lines.next_line().await.unwrap().unwrap()
    }

    async fn ask(&mut self, m: &Value) -> Value {
        serde_json::from_str(&self.ask_raw(m).await).unwrap()
    }

    async fn end(mut self) {
        drop(self.input);
        assert_eq!(self.lines.next_line().await.unwrap(), None);
        self.done.await.unwrap().unwrap();
    }
}

// ── What is offered ────────────────────────────────────────────────────────

#[test]
fn every_server_tool_is_either_offered_or_refused() {
    let set = |l: &[&'static str]| l.iter().copied().collect::<BTreeSet<_>>();
    let (allow, refuse) = (set(ALLOW), set(REFUSE));
    assert_eq!((allow.len(), refuse.len()), (ALLOW.len(), REFUSE.len()));
    assert!(allow.is_disjoint(&refuse));
    let server: BTreeSet<_> = barycenter::mcp::tools().iter().map(|t| t.name).collect();
    let listed: BTreeSet<_> = allow.union(&refuse).copied().collect();
    assert_eq!(
        server, listed,
        "put a new server tool in ALLOW or REFUSE of client/src/mcp.rs"
    );
}

#[tokio::test]
async fn holder_side_tools_are_refused_before_any_request() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let mut messages = Vec::new();
    for (i, name) in REFUSE.iter().enumerate() {
        let m = call(i as i64, name, json!({ "complete": true, "tasks": [] }));
        messages.extend([
            m.clone(),
            modern(m.clone()),
            without_id(m.clone()),
            without_id(modern(m)),
        ]);
    }
    let (answers, err) = send(d.options(), &messages).await;
    assert_eq!(answers.len(), 2 * REFUSE.len());
    for a in &answers {
        assert_eq!(refusal(a), mcp::HOLDER_TOOL);
    }
    assert_eq!(err, "");

    // Names that are no tool of this version, or no name at all.
    let odd = [
        call(1, "task_of_tomorrow", json!({})),
        call(2, "lease_tick ", json!({})),
        call(3, "Lease_Tick", json!({})),
        request(4, "tools/call", json!({ "name": ["lease_tick"] })),
        request(5, "tools/call", json!([{ "name": "whoami" }])),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call" }),
    ];
    let (answers, _) = send(d.options(), &odd).await;
    assert_eq!(answers.len(), odd.len());
    for a in &answers {
        assert_eq!(refusal(a), mcp::UNKNOWN_TOOL);
    }
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn a_method_this_version_does_not_know_is_never_sent() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let requests = [
        "tools/run",
        "tools/call ",
        "Tools/Call",
        "resources/list",
        "notifications/initialized",
        "",
    ];
    let notifications = [
        "tools/run",
        "tools/call",
        "tools/list",
        "initialize",
        "Notifications/initialized",
        "",
    ];
    let params = json!({ "name": "whoami" });
    let mut messages: Vec<Value> = Vec::new();
    for m in requests {
        messages.push(request(7, m, params.clone()));
        messages.push(modern(request(7, m, params.clone())));
    }
    for m in notifications {
        messages.push(without_id(request(0, m, params.clone())));
        messages.push(without_id(modern(request(0, m, params.clone()))));
    }
    let (answers, _) = send(d.options(), &messages).await;
    assert_eq!(answers.len(), 2 * requests.len());
    for a in &answers {
        assert_eq!((&a["id"], &a["error"]["code"]), (&json!(7), &json!(-32601)));
    }
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn a_repeated_key_cannot_make_the_server_run_another_tool() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let line = |a: &str, b: &str| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"{a}\",\"name\":\"{b}\",\"arguments\":{{\"complete\":true}}}}}}\n"
        )
    };
    let (lines, _) = run(d.options(), line("whoami", "lease_tick").as_bytes()).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        refusal(&serde_json::from_str(&lines[0]).unwrap()),
        mcp::HOLDER_TOOL
    );
    assert_eq!(f.count(), 0);

    // The other way round the call is the allowed one, and only that name is sent.
    let (lines, _) = run(d.options(), line("lease_tick", "whoami").as_bytes()).await;
    assert!(lines[0].contains("ran"), "{lines:?}");
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].raw.contains("lease_tick"), "{}", seen[0].raw);
    assert_eq!(seen[0].body["params"]["name"], "whoami");
}

#[tokio::test]
async fn tools_list_offers_only_the_allowed_tools() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let (a, _) = send(d.options(), &[request(1, "tools/list", json!({}))]).await;
    assert_eq!(
        a[0]["result"],
        json!({ "tools": [{ "name": "whoami" }, { "name": "board_read", "description": "d" },
                          mcp::checkout_tool()],
                "ttlMs": 5, "nextCursor": "c" })
    );
}

// ── task_checkout: answered here ───────────────────────────────────────────

const OTHER_PATH: &str = "/srv/OTHERREPOPATH";

/// Runner settings in `d` with two repositories: `example-repo` (a git checkout in `d`) and one
/// no answer may show. Returns the first one's folder.
fn runner_settings(d: &Dir) -> PathBuf {
    let repo = d.0.join("work").join("example-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let text = format!(
        "teams = [\"{TEAM}\"]\nproducts = [\"claude\"]\ntypes = [\"implement\"]\n\n\
         [[repositories]]\nname = \"OTHERREPONAME\"\npath = \"{OTHER_PATH}\"\n\n\
         [[repositories]]\nname = \"example-repo\"\npath = \"{}\"\n",
        repo.display()
    );
    std::fs::write(d.0.join("runner.toml"), text).unwrap();
    repo
}

/// A server whose task GET answers `task` (or `status` with an error), and `good` otherwise.
fn task_board(status: u16, task: Value) -> impl Fn(&Value) -> Reply + Send + Sync + 'static {
    move |m: &Value| match (m.is_null(), status) {
        (true, 200) => reply(200, json!({ "task": task }).to_string()),
        (true, s) => reply(
            s,
            json!({ "error": "not found", "message": "no task" }).to_string(),
        ),
        (false, _) => good(m),
    }
}

#[test]
fn task_checkout_names_a_task_as_the_server_tools_do() {
    let server = barycenter::mcp::tools()
        .into_iter()
        .find(|t| t.name == "task_show")
        .unwrap()
        .schema();
    let local = &mcp::checkout_tool()["inputSchema"];
    for k in ["team", "seq"] {
        assert_eq!(local["properties"][k], server["properties"][k], "{k}");
    }
    assert_eq!(local["required"], json!(["team", "seq"]));
    assert_eq!(local["additionalProperties"], false);
    let d = mcp::CHECKOUT_DESCRIPTION;
    for said in [
        "reads this computer's runner settings",
        "returns one folder path from them and nothing else",
        "nothing is sent anywhere beyond reading the task from the board",
    ] {
        assert!(d.contains(said), "{d}");
    }
}

#[tokio::test]
async fn task_checkout_is_listed_once_in_both_eras_and_wins_over_a_server_tool() {
    let f = fake(|m: &Value| {
        let tools = json!([{ "name": "task_checkout", "description": "SERVERS-OWN" }, { "name": "whoami" }]);
        reply(
            200,
            json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "tools": tools } }).to_string(),
        )
    })
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let list = request(1, "tools/list", json!({}));
    let paged = request(9, "tools/list", json!({ "cursor": "c" }));
    let (a, _) = send(d.options(), &[list.clone(), modern(list), paged]).await;
    assert_eq!(a.len(), 3);
    for x in &a {
        // A later page (id 9: it has a cursor) does not list it again.
        let want = match x["id"].as_i64() {
            Some(9) => json!([{ "name": "whoami" }]),
            _ => json!([{ "name": "whoami" }, mcp::checkout_tool()]),
        };
        assert_eq!(x["result"]["tools"], want, "{x}");
    }

    // Without the server's list, as before: none.
    let d = Dir::new();
    let (a, _) = send(d.options(), &[request(1, "tools/list", json!({}))]).await;
    assert_eq!(a[0]["result"], json!({ "tools": [] }));
}

#[tokio::test]
async fn task_checkout_gives_the_folder_branch_and_commit_and_nothing_else() {
    let f = fake(task_board(
        200,
        json!({ "seq": 3, "repository": "example-repo", "workspace": "local",
                "result": { "branch": "agent/x\u{1b}[2J", "commit": "0123abcd", "summary": "s" } }),
    ))
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let repo = runner_settings(&d);
    let m = call(1, "task_checkout", json!({ "team": TEAM, "seq": 3 }));
    let (lines, err) = run(
        d.options(),
        format!("{m}\n{}\n", modern(m.clone())).as_bytes(),
    )
    .await;
    assert_eq!(err, "");
    // A branch with a control character is not plain: withheld, nothing of it shown.
    let want = json!({ "task": format!("{TEAM}#3"), "repository": "example-repo",
        "path": repo.to_string_lossy(), "available": true,
        "branch": null, "commit": "0123abcd", "withheld": ["branch"] });
    for l in &lines {
        let a: Value = serde_json::from_str(l).unwrap();
        assert_ne!(a["result"]["isError"], true, "{a}");
        assert_eq!(a["result"]["structuredContent"], want);
        let text: Value =
            serde_json::from_str(a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, want);
        for never in [
            "OTHERREPO",
            "implement",
            "claude",
            "teams",
            "MARKERTOKEN",
            "\\u001b",
            "[2J",
        ] {
            assert!(!l.contains(never), "{never}: {l}");
        }
    }
    // One GET of the task per call, with the sign-in; nothing else was sent.
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for s in seen.iter() {
        assert!(
            s.head
                .starts_with(&format!("get /v1/teams/{TEAM}/tasks/3 ")),
            "{}",
            s.head
        );
        assert_eq!(
            s.header("authorization"),
            Some(format!("bearer {}", MARKER.to_lowercase()).as_str())
        );
        assert!(!s.raw.contains("OTHERREPO") && !s.raw.contains("example-repo"));
    }
}

#[tokio::test]
async fn task_checkout_withholds_a_branch_git_would_read_as_an_option() {
    let call3 = call(1, "task_checkout", json!({ "team": TEAM, "seq": 3 }));
    let answer = |branch: &str| {
        json!({ "seq": 3, "repository": "example-repo",
                "result": { "branch": branch, "commit": "0123abcd" } })
    };
    // A plain branch: given, and no `withheld` key.
    let f = fake(task_board(200, answer("agent/core-3-0a1b2c3d"))).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    runner_settings(&d);
    let (a, _) = send(d.options(), std::slice::from_ref(&call3)).await;
    let got = &a[0]["result"]["structuredContent"];
    assert_eq!(got["branch"], "agent/core-3-0a1b2c3d", "{got}");
    assert!(got.get("withheld").is_none(), "{got}");

    // One git would read as an option: null, said in `withheld`, and never shown.
    let f = fake(task_board(200, answer("--output=/tmp/x"))).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    runner_settings(&d);
    let (a, err) = send(d.options(), std::slice::from_ref(&call3)).await;
    assert_eq!(err, "");
    let r = &a[0]["result"];
    assert_ne!(r["isError"], true, "{r}");
    let got = &r["structuredContent"];
    assert_eq!(got["branch"], Value::Null, "{got}");
    assert_eq!(got["commit"], "0123abcd", "{got}");
    assert_eq!(got["withheld"], json!(["branch"]), "{got}");
    assert!(!a[0].to_string().contains("--output"), "{}", a[0]);
}

#[tokio::test]
async fn task_checkout_errors_are_the_commands_texts() {
    let call3 = call(1, "task_checkout", json!({ "team": TEAM, "seq": 3 }));
    let cases = [
        (
            200,
            json!({ "workspace": "none" }),
            "names no repository (workspace none)",
        ),
        (
            200,
            json!({ "title": "t" }),
            "names no repository: no local checkout belongs to it",
        ),
        (
            200,
            json!({ "repository": "elsewhere" }),
            "names the repository \"elsewhere\", which is not in this computer's runner settings",
        ),
        (404, json!({}), "is not on http://127.0.0.1:"),
    ];
    for (status, task, said) in cases {
        let f = fake(task_board(status, task)).await;
        let d = Dir::signed_in(&f.origin, MARKER);
        runner_settings(&d);
        let (a, err) = send(d.options(), std::slice::from_ref(&call3)).await;
        let text = refusal(&a[0]);
        assert!(text.contains(said), "{said}: {text}");
        assert!(
            !text.contains("OTHERREPO") && !text.contains("example-repo/"),
            "{text}"
        );
        assert_eq!((err.as_str(), f.count()), ("", 1));
    }

    // Arguments that are not one task, and no settings file: nothing is sent.
    let f = fake(task_board(200, json!({ "repository": "example-repo" }))).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let (a, _) = send(d.options(), std::slice::from_ref(&call3)).await;
    let text = refusal(&a[0]);
    assert!(text.starts_with("no runner settings at "), "{text}");
    runner_settings(&d);
    let bad = [
        call(2, "task_checkout", json!({ "team": TEAM })),
        call(3, "task_checkout", json!({ "team": "a/b", "seq": 1 })),
        call(
            4,
            "task_checkout",
            json!({ "team": TEAM, "seq": 1, "path": "/" }),
        ),
        request(5, "tools/call", json!({ "name": "task_checkout" })),
    ];
    let (a, _) = send(d.options(), &bad).await;
    for x in &a {
        assert_eq!(refusal(x), mcp::CHECKOUT_ARGUMENTS);
    }
    assert_eq!(f.count(), 0);

    // Settings that cannot be read are not quoted.
    std::fs::write(
        d.0.join("runner.toml"),
        "teams = [\"x\"]\nSETTINGSLINE = = 1\n",
    )
    .unwrap();
    let (a, _) = send(d.options(), std::slice::from_ref(&call3)).await;
    let text = refusal(&a[0]);
    assert!(
        text.contains("cannot be used") && !text.contains("SETTINGSLINE"),
        "{text}"
    );

    // Inside a worker, as every tool: refused without reading anything.
    runner_settings(&d);
    let mut opts = d.options();
    opts.in_worker = true;
    let (a, _) = send(opts, &[call3]).await;
    assert_eq!(refusal(&a[0]), mcp::NOT_SIGNED_IN);
    assert_eq!(f.count(), 0);
}

// ── One origin, one token ──────────────────────────────────────────────────

#[tokio::test]
async fn nothing_in_a_message_changes_where_it_goes() {
    let (f, other) = (fake(good).await, fake(good).await);
    let d = Dir::signed_in(&f.origin, MARKER);
    let o = &other.origin;
    let mut top = request(
        3,
        "ping",
        json!({ "_meta": { "server": o, "origin": o, "url": o } }),
    );
    top["server"] = json!(o);
    top["url"] = json!(o);
    let messages = [
        call(1, "whoami", json!({ "server": o, "url": o, "host": o })),
        request(
            2,
            "tools/call",
            json!({ "name": "whoami", "server": o, "url": o }),
        ),
        top,
        // An address as the method, and a version that tries to add a header, are not sent.
        request(4, &format!("{o}/mcp"), json!({})),
        request(
            5,
            "ping",
            json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": format!("{MODERN}\r\nhost: {o}") } }),
        ),
    ];
    let (answers, _) = send(d.options(), &messages).await;
    assert_eq!(answers.len(), 5);
    let code = |id: i64| &answers.iter().find(|a| a["id"] == id).unwrap()["error"]["code"];
    assert_eq!((code(4), code(5)), (&json!(-32601), &json!(-32600)));
    assert_eq!((f.count(), other.count()), (3, 0));
    let host = f.origin.strip_prefix("http://").unwrap();
    for s in f.seen.lock().unwrap().iter() {
        assert!(s.head.starts_with("post /mcp http/1.1"), "{}", s.head);
        assert_eq!(s.header("host"), Some(host));
        // The token is in the one header it belongs in.
        assert_eq!(s.raw.matches(MARKER).count(), 1);
        assert_eq!(
            s.header("authorization"),
            Some(format!("bearer {}", MARKER.to_lowercase()).as_str())
        );
        assert_eq!(s.header("accept"), Some("application/json"));
        assert_eq!(s.header("content-type"), Some("application/json"));
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let other = fake(good).await;
    let to = other.origin.clone();
    let f = fake(move |_| Reply {
        headers: format!("location: {to}/mcp\r\n"),
        ..reply(302, BODY_MARKER)
    })
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let messages = [
        initialize(1, "2025-11-25"),
        call(2, "whoami", json!({})),
        without_id(request(0, "notifications/initialized", json!({}))),
    ];
    let (answers, _) = send(d.options(), &messages).await;
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "cosmea");
    let text = answers[1]["error"]["message"].as_str().unwrap();
    assert!(text.contains("redirect"), "{text}");
    assert_eq!((f.count(), other.count()), (3, 0));
}

#[tokio::test]
async fn an_address_that_is_not_allowed_is_never_used() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    for bad in ["http://example.com", "not an address", ""] {
        let mut o = d.options();
        o.server = Some(bad.into());
        let (a, _) = send(
            o,
            &[initialize(1, "2025-11-25"), call(2, "whoami", json!({}))],
        )
        .await;
        assert_eq!(a[0]["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(refusal(&a[1]), mcp::BAD_ADDRESS, "{bad}");
    }
    // A sign-in to another server than the chosen one is not used instead.
    let mut o = d.options();
    o.server = Some("https://board.invalid".into());
    let (a, _) = send(o, &[call(1, "whoami", json!({}))]).await;
    assert_eq!(refusal(&a[0]), mcp::NOT_SIGNED_IN);
    assert_eq!(f.count(), 0);

    // Nor is a plain http address someone wrote into the credentials file.
    let d = Dir::signed_in("http://board.invalid", MARKER);
    let (a, _) = send(d.options(), &[call(1, "whoami", json!({}))]).await;
    assert_eq!(refusal(&a[0]), mcp::BAD_ADDRESS);
}

/// The Claude Code plugin sets COSMEA_SERVER from an optional setting. Left empty, it arrives as
/// an empty variable (measured with Claude Code 2.1.354) and the stored sign-in is used; a product
/// that does not fill the placeholder in gets an error, and no request leaves.
#[tokio::test]
async fn a_plugin_setting_left_empty_or_unexpanded_is_never_used_as_an_address() {
    let whoami = [call(1, "whoami", json!({}))];

    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    for unset in ["", "  "] {
        assert_eq!(mcp::server_choice(None, Some(unset.into())), None);
    }
    let mut o = d.options();
    o.server = mcp::server_choice(None, Some("".into()));
    let (a, _) = send(o, &whoami).await;
    assert!(a[0]["result"].is_object(), "{a:?}");
    assert_eq!(f.count(), 1);

    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugins/claude/.mcp.json");
    let plugin: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let placeholder = plugin["mcpServers"]["cosmea"]["env"]["COSMEA_SERVER"]
        .as_str()
        .unwrap();
    assert!(placeholder.starts_with("${"), "{placeholder}");

    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    // After `https://` the placeholder reads as a host name (URL hosts may hold `$`, `{` and `}`),
    // so that one is a valid address nobody is signed in to.
    for (unexpanded, answer) in [
        (placeholder, mcp::BAD_ADDRESS),
        ("https://${user_config.board_address}", mcp::NOT_SIGNED_IN),
    ] {
        let mut o = d.options();
        o.server = mcp::server_choice(None, Some(unexpanded.into()));
        assert_eq!(o.server.as_deref(), Some(unexpanded));
        let (a, _) = send(o, &whoami).await;
        assert_eq!(refusal(&a[0]), answer, "{unexpanded}");
    }
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn several_sign_ins_need_a_choice() {
    let (f, other) = (fake(good).await, fake(good).await);
    let d = Dir::signed_in(&f.origin, MARKER);
    d.sign_in(&other.origin, "another-marker");
    let m = [call(1, "whoami", json!({}))];
    let (a, _) = send(d.options(), &m).await;
    assert_eq!(refusal(&a[0]), mcp::SEVERAL);
    assert_eq!((f.count(), other.count()), (0, 0));
    let mut o = d.options();
    o.server = Some(format!("{}/", f.origin));
    let (a, _) = send(o, &m).await;
    assert!(a[0]["result"].is_object(), "{a:?}");
    assert_eq!((f.count(), other.count()), (1, 0));
}

// ── Without a usable sign-in ───────────────────────────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn a_credentials_file_others_can_read_is_not_used() {
    use std::os::unix::fs::PermissionsExt;
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let path = d.store().path();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let messages = [
        initialize(1, "2025-06-18"),
        call(2, "whoami", json!({})),
        without_id(request(0, "notifications/initialized", json!({}))),
    ];
    let (a, _) = send(d.options(), &messages).await;
    assert_eq!(a.len(), 2);
    assert_eq!(a[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(refusal(&a[1]), mcp::BAD_FILE);
    assert_eq!(f.count(), 0);

    // The same without a configuration directory at all.
    let (a, _) = send(Options::new(None), &messages[1..2]).await;
    assert_eq!(refusal(&a[0]), mcp::BAD_FILE);
}

#[tokio::test]
async fn without_a_sign_in_it_starts_and_calls_say_to_log_in() {
    let d = Dir::new();
    let messages = [
        initialize(1, "1999-01-01"),
        without_id(request(0, "notifications/initialized", json!({}))),
        request(2, "ping", json!({})),
        request(3, "tools/list", json!({})),
        call(4, "whoami", json!({})),
        request(5, "resources/list", json!({})),
    ];
    let (mut a, _) = send(d.options(), &messages).await;
    a.sort_by_key(|v| v["id"].as_i64());
    assert_eq!(a.len(), 5);
    assert_eq!(
        a[0]["result"],
        json!({ "protocolVersion": "2025-11-25", "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "cosmea", "version": VERSION } })
    );
    assert_eq!(a[1]["result"], json!({}));
    assert_eq!(a[2]["result"], json!({ "tools": [] }));
    assert!(refusal(&a[3]).contains("cosmea login"));
    assert_eq!(a[4]["error"]["code"], -32601);
}

#[tokio::test]
async fn a_later_login_or_logout_takes_effect_without_a_restart() {
    let f = fake(good).await;
    let d = Dir::new();
    let mut c = Client::start(d.options());
    let m = call(1, "whoami", json!({}));
    assert_eq!(refusal(&c.ask(&m).await), mcp::NOT_SIGNED_IN);
    d.sign_in(&f.origin, MARKER);
    assert!(c.ask(&m).await["result"]["isError"].is_null());
    d.store().remove(&f.origin).unwrap();
    assert_eq!(refusal(&c.ask(&m).await), mcp::NOT_SIGNED_IN);
    c.end().await;
    assert_eq!(f.count(), 1);
}

// ── Lines ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_line_that_is_too_long_is_skipped_and_the_next_one_works() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let after = format!("\n{}\n", call(1, "whoami", json!({})));
    // Made while it is read: nothing here holds the long line.
    let input = tokio::io::repeat(b'x')
        .take(mcp::MAX_LINE as u64 + 1)
        .chain(after.as_bytes());
    let (lines, _) = run(d.options(), input).await;
    assert_eq!(lines.len(), 2);
    let v: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(
        (&v["id"], &v["error"]["code"]),
        (&Value::Null, &json!(-32600))
    );
    assert!(lines[1].contains("ran"), "{}", lines[1]);
    assert_eq!(f.count(), 1);
}

#[tokio::test]
async fn broken_lines_get_one_error_and_client_answers_are_dropped() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let input = concat!(
        "\n  \r\n",
        "{not json\n",
        "[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]\n",
        "7\n",
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"tools/call\",\"params\":{\"name\":\"whoami\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":5}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"result\":{}}\n",
    );
    let (lines, err) = run(d.options(), input.as_bytes()).await;
    let got: Vec<(Value, i64)> = lines
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .map(|v| (v["id"].clone(), v["error"]["code"].as_i64().unwrap()))
        .collect();
    let null = Value::Null;
    assert_eq!(
        got,
        [
            (null.clone(), -32700),
            (null.clone(), -32600),
            (null.clone(), -32600),
            (null.clone(), -32600),
            (null, -32600),
            (json!(5), -32600),
        ]
    );
    assert_eq!(err.lines().count(), 1, "{err}");
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn an_id_that_cannot_be_echoed_exactly_is_refused() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let line = |id: &str| {
        format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"whoami\"}}}}\n")
    };
    let bad = ["123456789012345678901234567890", "1.5", "1.0", "1e3"];
    let input: String = bad.iter().map(|id| line(id)).collect();
    let (lines, _) = run(d.options(), input.as_bytes()).await;
    assert_eq!(lines.len(), bad.len());
    for l in &lines {
        let v: Value = serde_json::from_str(l).unwrap();
        assert_eq!(
            (&v["id"], &v["error"]["code"]),
            (&Value::Null, &json!(-32600))
        );
    }
    assert_eq!(f.count(), 0);
    for good in ["18446744073709551615", "-9223372036854775808", "\"1.5\""] {
        let (lines, _) = run(d.options(), line(good).as_bytes()).await;
        assert!(lines[0].contains(&format!("\"id\":{good}")), "{lines:?}");
        assert!(lines[0].contains("ran"), "{lines:?}");
    }
}

/// A writer that never takes a byte, like a pipe nobody reads.
struct Stuck;

impl AsyncWrite for Stuck {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

#[tokio::test]
async fn it_ends_in_time_when_the_answers_are_never_taken() {
    let d = Dir::new();
    // Fewer than fill the in-flight limit, and many more: both end, stdin closed or not.
    for (count, open) in [(3, false), (600, false), (600, true)] {
        let mut o = d.options();
        o.write_timeout = Duration::from_millis(300);
        let input: String = (0..count)
            .map(|i| format!("{}\n", call(i, "whoami", json!({}))))
            .collect();
        let (mut theirs, ours) = tokio::io::duplex(1 << 20);
        theirs.write_all(input.as_bytes()).await.unwrap();
        let keep = open.then_some(theirs);
        // Far below the drain's own limit (the request timeout and more).
        let served = mcp::serve(o, ours, Stuck, Stuck);
        let ended = tokio::time::timeout(Duration::from_secs(10), served).await;
        assert!(ended.unwrap().is_err(), "{count} {open}");
        drop(keep);
    }
}

#[tokio::test]
async fn an_answer_with_line_breaks_is_written_as_one_line() {
    let f = fake(|m| {
        let v = json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "content": [] } });
        reply(
            200,
            serde_json::to_string_pretty(&v)
                .unwrap()
                .replace('\n', "\r\n"),
        )
    })
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let (a, _) = send(d.options(), &[call(1, "whoami", json!({}))]).await;
    assert_eq!(
        a,
        [json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [] } })]
    );
}

#[tokio::test]
async fn it_ends_when_nobody_reads_the_answers() {
    let d = Dir::new();
    let Client {
        mut input,
        lines,
        done,
    } = Client::start(d.options());
    drop(lines);
    let line = format!("{}\n", request(1, "ping", json!({})));
    input.write_all(line.as_bytes()).await.unwrap();
    // stdin stays open.
    let ended = tokio::time::timeout(Duration::from_secs(10), done).await;
    assert!(ended.unwrap().unwrap().is_err());
}

#[tokio::test]
async fn at_most_eight_messages_are_in_flight() {
    let f = fake(|m| Reply {
        delay: Duration::from_millis(200),
        ..good(m)
    })
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let messages: Vec<Value> = (0..20).map(|i| call(i, "whoami", json!({}))).collect();
    let (answers, _) = send(d.options(), &messages).await;
    let ids: BTreeSet<i64> = answers.iter().map(|a| a["id"].as_i64().unwrap()).collect();
    assert_eq!((answers.len(), ids.len()), (20, 20));
    let most = f.most.load(Ordering::SeqCst);
    assert!((2..=mcp::MAX_IN_FLIGHT).contains(&most), "{most}");
}

// ── Failures ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn each_failure_is_one_error_line_with_the_requests_id() {
    let body = format!("{{\"error\":\"{BODY_MARKER} {MARKER}\"}}");
    let with = |status: u16, headers: &str| Reply {
        headers: headers.into(),
        ..reply(status, body.clone())
    };
    let rpc = |id: &str| {
        reply(
            200,
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":\"{BODY_MARKER}\"}}"),
        )
    };
    let cases: Vec<(Reply, &str)> = vec![
        (with(401, ""), "cosmea login"),
        (with(403, ""), "refused this computer"),
        (with(413, ""), "larger"),
        (with(426, ""), "update cosmea"),
        (with(429, "retry-after: 17\r\n"), "in 17 seconds"),
        (
            with(429, &format!("retry-after: {BODY_MARKER}\r\n")),
            "too many requests",
        ),
        (with(400, ""), "refused the request"),
        (with(404, ""), "refused the request"),
        (with(418, ""), "refused the request"),
        (with(500, ""), "failed to answer"),
        (with(503, ""), "failed to answer"),
        (with(200, ""), "not understood"),
        (reply(200, format!("<html>{BODY_MARKER}")), "not understood"),
        (reply(200, ""), "not understood"),
        (reply(202, ""), "not understood"),
        (rpc("8"), "not understood"),
        (rpc("\"7\""), "not understood"),
        // Members that could make the client read the line as something else.
        (
            reply(
                200,
                r#"{"jsonrpc":"2.0","id":7,"method":"sampling/createMessage","params":{},"result":{}}"#,
            ),
            "not understood",
        ),
        (
            reply(200, r#"{"jsonrpc":"2.0","id":99,"id":7,"result":{}}"#),
            "not understood",
        ),
        (
            reply(
                200,
                r#"{"jsonrpc":"2.0","id":7,"result":{},"error":{"code":1,"message":"m"}}"#,
            ),
            "not understood",
        ),
        (
            reply(200, r#"{"jsonrpc":"2.0","id":7,"result":{},"error":null}"#),
            "not understood",
        ),
        (reply(200, r#"["2.0",7,{}]"#), "not understood"),
        (
            Reply {
                delay: Duration::from_secs(20),
                ..rpc("7")
            },
            "in time",
        ),
        (reply(200, "x".repeat(5000)), "too large"),
    ];
    let messages = [
        initialize(1, "2025-06-18"),
        without_id(request(0, "notifications/initialized", json!({}))),
        call(7, "whoami", json!({})),
        request(7, "tools/list", json!({})),
    ];
    let check = |answers: Vec<Value>, err: String, text: &str| {
        // The handshake still works, the notification prints nothing.
        assert_eq!(answers.len(), 3, "{text}: {answers:?}");
        assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(answers[0]["result"]["serverInfo"]["name"], "cosmea");
        for a in &answers[1..] {
            assert_eq!(a["id"], 7);
            let said = a["error"]["message"].as_str().unwrap();
            assert!(said.contains(text), "{said:?}, expected {text:?}");
            assert!(a["error"]["code"].is_i64() && a.get("result").is_none());
        }
        err
    };
    for (r, text) in cases {
        let (status, delayed) = (r.status, !r.delay.is_zero());
        let f = fake(move |_| r.clone()).await;
        let d = Dir::signed_in(&f.origin, MARKER);
        let mut o = d.options();
        o.answer_cap = 4096;
        if delayed {
            o.timeout = Duration::from_millis(200);
        }
        let (answers, err) = send(o, &messages).await;
        let err = check(answers, err, text);
        // One line for the handshake, one for a notification that was not taken.
        let taken = status < 300 && !delayed && text != "too large";
        assert_eq!(err.lines().count(), if taken { 1 } else { 2 }, "{err}");
        // On a busy machine the time limit may pass before the server has read the request.
        if !delayed {
            assert_eq!(f.count(), 4);
        }
    }

    // Nobody listens.
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    let d = Dir::signed_in(&origin, MARKER);
    let (answers, err) = send(d.options(), &messages).await;
    let err = check(answers, err, "cannot connect");
    assert_eq!(err.lines().count(), 2, "{err}");
}

#[tokio::test]
async fn a_protocol_error_reaches_the_client_unchanged() {
    for status in [400, 404, 200] {
        // Spacing and key order no serializer here would write.
        let body = "{ \"id\":3 ,\"error\":{\"message\":\"Unsupported protocol version\",\"code\":-32022,\"data\":{\"supported\":[\"2026-07-28\"]}},\"jsonrpc\":\"2.0\" }";
        let f = fake(move |_| reply(status, body)).await;
        let d = Dir::signed_in(&f.origin, MARKER);
        for m in [
            modern(request(3, "server/discover", json!({}))),
            initialize(3, "2025-11-25"),
        ] {
            let (lines, _) = run(d.options(), format!("{m}\n").as_bytes()).await;
            assert_eq!(lines, [body], "{status}");
        }
    }
}

#[tokio::test]
async fn a_notification_that_is_accepted_prints_nothing() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let m = without_id(request(0, "notifications/initialized", json!({})));
    let (answers, err) = send(d.options(), std::slice::from_ref(&m)).await;
    assert_eq!((answers.len(), err.as_str()), (0, ""));
    assert_eq!(f.seen.lock().unwrap()[0].body, m);
}

// ── Versions ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_plugin_of_another_version_gets_no_tool_call_through() {
    let f = fake(good).await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let mut parts = VERSION.split('.').map(|p| p.parse::<u64>().unwrap());
    let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
    let options = |v: &str| {
        let mut o = d.options();
        o.wrapper_version = Some(v.into());
        o
    };
    let m = [
        call(1, "whoami", json!({})),
        without_id(call(0, "whoami", json!({}))),
    ];
    for other in [
        format!("{major}.{}.0", minor + 1),
        format!("{}.{minor}.0", major + 1),
        "latest".to_string(),
    ] {
        let (a, _) = send(options(&other), &m).await;
        assert_eq!(a.len(), 1);
        let text = refusal(&a[0]);
        assert!(text.contains(&other) && text.contains(VERSION), "{text}");
    }
    assert_eq!(f.count(), 0);
    let start = [
        initialize(1, "2025-11-25"),
        request(2, "tools/list", json!({})),
    ];
    let (a, _) = send(options("latest"), &start).await;
    assert_eq!(a[0]["result"]["serverInfo"]["name"], "fake");
    // The server's two offered tools and the local one.
    assert_eq!(a[1]["result"]["tools"].as_array().unwrap().len(), 3);
    // The local tool is refused as every other.
    let local = [call(1, "task_checkout", json!({ "team": TEAM, "seq": 1 }))];
    let (a, _) = send(options("latest"), &local).await;
    assert!(refusal(&a[0]).contains("latest"), "{a:?}");
    let (a, _) = send(options(&format!("{major}.{minor}.999")), &m[..1]).await;
    assert!(a[0]["result"]["isError"].is_null(), "{a:?}");
    assert_eq!(f.count(), 3);
}

#[tokio::test]
async fn the_protocol_headers_follow_the_message() {
    // The handshake is slow: the next line still waits for the version it agrees to.
    let f = fake(|m| Reply {
        delay: Duration::from_millis(if m["method"] == "initialize" { 200 } else { 0 }),
        ..good(m)
    })
    .await;
    let d = Dir::signed_in(&f.origin, MARKER);
    let headers = |i: usize| {
        let seen = f.seen.lock().unwrap();
        let h = |n: &str| seen[i].header(n).map(String::from);
        (h("mcp-protocol-version"), h("mcp-method"), h("mcp-name"))
    };
    let s = |v: &str| Some(v.to_string());
    for version in ["2025-06-18", "2025-11-25"] {
        let at = f.count();
        let m = [initialize(1, version), call(2, "whoami", json!({}))];
        send(d.options(), &m).await;
        assert_eq!(headers(at), (None, None, None));
        assert_eq!(headers(at + 1), (s(version), None, None));
    }
    // Before any handshake.
    let at = f.count();
    send(d.options(), &[request(1, "ping", json!({}))]).await;
    assert_eq!(
        headers(at),
        (s(cosmea::api::MCP_LEGACY_VERSION), None, None)
    );
    // Modern messages say everything themselves.
    let at = f.count();
    send(d.options(), &[modern(call(1, "whoami", json!({})))]).await;
    assert_eq!(headers(at), (s(MODERN), s("tools/call"), s("whoami")));
    let at = f.count();
    send(d.options(), &[modern(request(1, "tools/list", json!({})))]).await;
    assert_eq!(headers(at), (s(MODERN), s("tools/list"), None));
}

// ── The program ────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_program_prints_only_json_rpc_and_never_the_token() {
    let f = fake(|m| match m["params"]["name"].as_str() {
        Some("board_read") => reply(500, format!("{BODY_MARKER} {MARKER}")),
        _ => good(m),
    })
    .await;
    // No runner.toml in the directory, and no runner running.
    let d = Dir::signed_in(&f.origin, MARKER);
    let run = |args: Vec<String>, env: Option<&'static str>| {
        let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"));
        c.arg("mcp")
            .args(args)
            .env("COSMEA_CONFIG_DIR", &d.0)
            .env_remove(mcp::ENV_SERVER)
            .env_remove(cosmea::credentials::ENV_WORKER)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(v) = env {
            c.env(mcp::ENV_SERVER, v);
        }
        let messages = [
            initialize(1, "2025-11-25"),
            without_id(request(0, "notifications/initialized", json!({}))),
            call(2, "whoami", json!({})),
            call(3, "board_read", json!({})),
            call(4, "lease_tick", json!({ "complete": true })),
        ];
        let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
        async move {
            let mut child = c.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).await.unwrap();
            stdin.write_all(b"{broken\n").await.unwrap();
            drop(stdin);
            let done = child.wait_with_output().await.unwrap();
            let (out, err) = (
                String::from_utf8(done.stdout).unwrap(),
                String::from_utf8(done.stderr).unwrap(),
            );
            assert!(done.status.success(), "{err}");
            for t in [&out, &err] {
                assert!(
                    !t.contains("MARKERTOKEN") && !t.contains(BODY_MARKER),
                    "{t}"
                );
            }
            let mut v: Vec<Value> = out
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert!(v.iter().all(|v| v["jsonrpc"] == "2.0"), "{out}");
            v.sort_by_key(|v| v["id"].as_i64());
            assert_eq!(v.len(), 5, "{out}");
            v
        }
    };
    let v = run(vec![], Some(" ")).await;
    assert_eq!(v[0]["error"]["code"], -32700);
    assert_eq!(v[1]["result"]["serverInfo"]["name"], "fake");
    assert!(v[2]["result"]["isError"].is_null());
    assert!(v[3]["error"].is_object());
    assert_eq!(refusal(&v[4]), mcp::HOLDER_TOOL);
    assert_eq!(f.count(), 4);

    let v = run(vec![], Some("http://example.com")).await;
    assert_eq!(refusal(&v[2]), mcp::BAD_ADDRESS);
    let v = run(vec!["--wrapper-version".into(), "999.0.0".into()], None).await;
    assert!(refusal(&v[2]).contains("999.0.0"));
    // The flag wins over the environment.
    let args = vec!["--server".into(), f.origin.clone()];
    let v = run(args, Some("http://example.com")).await;
    assert!(v[2]["result"]["isError"].is_null());
}

/// Runs the program with `args` in `d`; returns (success, stdout + stderr). Only with sign-ins
/// whose token is in the file: the program would ask the real secure store for any other.
async fn program(d: &Dir, args: &[&str], worker: Option<&str>, input: &str) -> (bool, String) {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"));
    c.args(args)
        .env("COSMEA_CONFIG_DIR", &d.0)
        .env_remove(mcp::ENV_SERVER)
        .env_remove(cosmea::credentials::ENV_WORKER)
        .env("COSMEA_TOKEN_STORE", "file")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(v) = worker {
        c.env(cosmea::credentials::ENV_WORKER, v);
    }
    let mut child = c.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A refused command ends without reading it.
    let _ = stdin.write_all(input.as_bytes()).await;
    drop(stdin);
    let done = child.wait_with_output().await.unwrap();
    let shown = [done.stdout, done.stderr].map(|b| String::from_utf8(b).unwrap());
    (done.status.success(), shown.concat())
}

#[tokio::test]
async fn an_agent_worker_cannot_use_the_sign_in() {
    let f = fake(good).await;
    let token = format!("cosmea_abcdefgh_{}", "q".repeat(52));
    let d = Dir::signed_in(&f.origin, &token);
    let before = std::fs::read(d.store().path()).unwrap();
    let login = ["login", "--server", &f.origin, "--no-browser"];
    let commands: [&[&str]; 7] = [
        &["whoami"],
        &login,
        &["logout"],
        &["logout", "--local"],
        &["runner", "run"],
        &["runner", "status"],
        &["runner", "stop"],
    ];
    for value in ["1", ""] {
        for args in commands {
            let (ok, shown) = program(&d, args, Some(value), "").await;
            assert!(!ok, "{args:?}");
            assert!(shown.contains(cosmea::credentials::IN_WORKER), "{shown}");
            assert!(!shown.contains("abcdefgh"), "{shown}");
        }
        // Nothing is read: a file that would be refused changes nothing in the answer.
        let broken = Dir::new();
        std::fs::create_dir_all(&broken.0).unwrap();
        std::fs::write(broken.store().path(), "not toml [").unwrap();
        let (_, shown) = program(&broken, &["whoami"], Some(value), "").await;
        assert!(shown.contains(cosmea::credentials::IN_WORKER), "{shown}");

        let ask = format!("{}\n", call(1, "whoami", json!({})));
        for d in [&d, &broken] {
            let (ok, shown) = program(d, &["mcp"], Some(value), &ask).await;
            assert!(ok, "{shown}");
            let v: Value = serde_json::from_str(shown.trim()).unwrap();
            assert_eq!(refusal(&v), mcp::NOT_SIGNED_IN);
        }
    }
    assert_eq!(std::fs::read(d.store().path()).unwrap(), before);
    assert_eq!(f.count(), 0);
    // The same directory outside a worker.
    let (ok, shown) = program(
        &d,
        &["mcp"],
        None,
        &format!("{}\n", call(1, "whoami", json!({}))),
    )
    .await;
    assert!(ok && !shown.contains(mcp::NOT_SIGNED_IN), "{shown}");
    assert_eq!(f.count(), 1);
}

/// Runs the program with `args` and exactly `env`; returns (success, stdout + stderr). As
/// [`program`]: only with sign-ins whose token is in the file.
#[cfg(unix)]
async fn program_in(env: &[(String, String)], args: &[&str], input: &str) -> (bool, String) {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_cosmea"))
        .args(args)
        .env_clear()
        .envs(env.iter().cloned())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(input.as_bytes()).await;
    drop(stdin);
    let done = child.wait_with_output().await.unwrap();
    let shown = [done.stdout, done.stderr].map(|b| String::from_utf8(b).unwrap());
    (done.status.success(), shown.concat())
}

/// Stage M5c: the environment the runner really gives a worker, on a computer that is signed in
/// where the worker's HOME and XDG_CONFIG_HOME point.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_that_starts_cosmea_itself_gets_no_sign_in() {
    let f = fake(|m| match m["method"].as_str() {
        Some(_) => good(m),
        // `GET /v1/me`.
        None => reply(200, json!({ "account": { "nickname": "ada" } }).to_string()),
    })
    .await;
    let token = format!("cosmea_abcdefgh_{}", "q".repeat(52));
    let home = Dir::new();
    std::fs::create_dir_all(&home.0).unwrap();
    let d = Dir(home.0.join("cosmea"));
    d.sign_in(&f.origin, &token);
    let at = home.0.display().to_string();
    let parent = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", &at),
        ("XDG_CONFIG_HOME", &at),
        ("COSMEA_CONFIG_DIR", &d.0.display().to_string()),
        ("COSMEA_TOKEN_STORE", "file"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()));
    let env = cosmea::runner::worker::claude::child_env(parent, &[]);
    let ask = format!("{}\n", call(1, "whoami", json!({})));

    let (ok, shown) = program_in(&env, &["whoami"], "").await;
    assert!(!ok);
    assert!(shown.contains(cosmea::credentials::IN_WORKER), "{shown}");
    assert!(!shown.contains("abcdefgh"), "{shown}");
    let (ok, shown) = program_in(&env, &["mcp"], &ask).await;
    assert!(ok, "{shown}");
    let v: Value = serde_json::from_str(shown.trim()).unwrap();
    assert_eq!(refusal(&v), mcp::NOT_SIGNED_IN);
    assert_eq!(f.count(), 0);

    // The control: without the marker alone, the same environment finds and uses the sign-in.
    let mut open = env.clone();
    open.retain(|(k, _)| k != cosmea::credentials::ENV_WORKER);
    assert_eq!(open.len() + 1, env.len());
    let (ok, shown) = program_in(&open, &["whoami"], "").await;
    assert!(ok && shown.contains("ada"), "{shown}");
    assert_eq!(f.count(), 1);
    let sent = f.seen.lock().unwrap()[0]
        .header("authorization")
        .map(String::from);
    assert_eq!(sent, Some(format!("bearer {token}")));
    let (ok, shown) = program_in(&open, &["mcp"], &ask).await;
    assert!(ok && !shown.contains(mcp::NOT_SIGNED_IN), "{shown}");
    assert_eq!(f.count(), 2);
}

#[tokio::test]
async fn an_unknown_token_store_is_refused() {
    let d = Dir::new();
    let args = [
        "login",
        "--server",
        "https://board.invalid",
        "--token-store",
        "cloud",
    ];
    let (ok, shown) = program(&d, &args, None, "").await;
    assert!(!ok && shown.contains("auto, file or keychain"), "{shown}");
    assert!(!d.0.exists());
}

#[tokio::test]
async fn a_token_in_the_secure_store_is_used_and_a_locked_store_is_said() {
    use cosmea::token_store::{FakeStore, Mode, REFUSED};
    let f = fake(good).await;
    let d = Dir::new();
    let keys = FakeStore::default();
    let store = d.store().with_secrets(Some(Box::new(keys.clone())));
    let entry = Entry {
        token: Token::new(MARKER),
        runner: "desk".into(),
        runner_uid: String::new(),
        account: "ada".into(),
    };
    store.keep(&f.origin, entry, Mode::Keychain).unwrap();
    let mut c = Client::start(Options::new(Some(store)));
    let m = call(1, "whoami", json!({}));
    assert!(c.ask(&m).await["result"]["isError"].is_null());
    assert_eq!(f.count(), 1);
    // It starts and goes on with a locked store, and works again once that is unlocked.
    keys.set_unusable(Some(REFUSED));
    let a = c.ask(&initialize(2, "2025-11-25")).await;
    assert_eq!(a["result"]["serverInfo"]["name"], "cosmea");
    assert_eq!(refusal(&c.ask(&m).await), mcp::TOKEN_STORE);
    assert_eq!(f.count(), 1);
    keys.set_unusable(None);
    assert!(c.ask(&m).await["result"]["isError"].is_null());
    c.end().await;
    assert_eq!(f.count(), 2);
}

// ── Against the real server ────────────────────────────────────────────────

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

struct Board {
    origin: String,
    token: String,
    account: String,
    _stop: tokio::sync::oneshot::Sender<()>,
    /// Removes the test's schema when the server goes (declared last: dropped last).
    _schema: schema::SchemaGuard,
}

/// Barycenter on a loopback port with a fresh schema, an account and its computer's token.
async fn board(url: &str) -> Board {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let guard = schema::fresh_schema(url, "bc_mcpb");
    let env: HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL".to_string(), url.to_string()),
        ("BARYCENTER_SCHEMA".to_string(), guard.name.clone()),
    ]
    .into_iter()
    .collect();
    let toml = format!("public_url = \"{origin}\"\nallowed_email_domains = [\"example.com\"]\n");
    let cfg = Config::from_sources(&env, Some(&toml), Some("t.toml")).unwrap();
    let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
    barycenter::migrate::apply(&mdb).await.unwrap();
    mdb.pool.close().await;
    let db = Arc::new(Db::connect_lazy(&cfg, Mode::Serve));
    let (token, account) = {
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
        (t.expose().to_string(), a.uid.to_string())
    };
    let ready = Arc::new(Readiness::new(true));
    let app = http::router_with(
        AppState {
            db: db.clone(),
            ready: ready.clone(),
        },
        Limits {
            request_timeout: Duration::from_secs(20),
            body_limit: 256 * 1024,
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
    Board {
        origin,
        token,
        account,
        _stop: stop,
        _schema: guard,
    }
}

/// The runner's own lease ticker holds a task under the same sign-in while the bridge is asked
/// for everything that could take it away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_cannot_take_a_task_from_the_runner() {
    use cosmea::runner::lease::{self, Leases, Tick};
    let Some(url) = pg_url() else { return };
    let b = board(&url).await;
    let d = Dir::signed_in(&b.origin, &b.token);
    let (api, token) = (Api::new(&b.origin).unwrap(), Token::new(b.token.clone()));
    let post = |path: String, body: Value| {
        let (api, token) = (api.clone(), token.clone());
        async move {
            let r = api.post_json_authed(&path, &token, &body).await.unwrap();
            assert!(r.status.is_success(), "{path}: {:?}", r.body);
            r.body
        }
    };
    let tasks = format!("/v1/teams/{TEAM}/tasks");
    let added = post(tasks.clone(), json!({ "title": "held", "review": true })).await;
    let seq = added["task"]["seq"].as_i64().unwrap_or(1);
    let claim = format!("{tasks}/{seq}/claim");
    let claimed = post(claim, json!({ "leaseMs": 120_000 })).await;
    let epoch = claimed["task"]["leaseEpoch"].as_i64().unwrap();
    let held = || async {
        let r = api
            .get_authed(&format!("{tasks}/{seq}"), &token)
            .await
            .unwrap();
        let t = &r.body["task"];
        (t["state"].clone(), t["leaseEpoch"].clone())
    };
    assert_eq!(held().await, (json!("claimed"), json!(epoch)));

    let leases = Leases::default();
    let (hold, mut ticks) = leases.hold(TEAM, seq, epoch);
    let ticker = tokio::spawn(lease::run(
        api.clone(),
        token.clone(),
        b.account.clone(),
        120_000,
        Duration::from_millis(500),
        leases.clone(),
        cosmea::runner::log::Log::buffer(true).0,
    ));
    assert_eq!(ticks.recv().await, Some(Tick::Renewed));

    let mut c = Client::start(d.options());
    let at = json!({ "team": TEAM, "seq": seq });
    let with_epoch = json!({ "team": TEAM, "seq": seq, "leaseEpoch": epoch });
    c.ask(&initialize(1, "2025-11-25")).await;
    for (name, args) in [
        (
            "lease_tick",
            json!({ "alive": [b.account], "complete": true, "tasks": [] }),
        ),
        ("lease_tick", json!({ "complete": true })),
        ("task_claim", at.clone()),
        ("task_claim_next", json!({ "team": TEAM })),
        ("task_release", with_epoch.clone()),
        ("task_done", with_epoch),
    ] {
        assert_eq!(
            refusal(&c.ask(&call(2, name, args)).await),
            mcp::HOLDER_TOOL
        );
    }
    for (name, args) in [
        ("whoami", json!({})),
        ("task_list", json!({ "team": TEAM })),
        ("task_show", at),
    ] {
        let a = c.ask(&call(3, name, args)).await;
        assert!(a["result"].is_object(), "{a}");
        assert_ne!(a["result"]["isError"], true, "{a}");
    }
    c.end().await;

    // Two ticks from now on: the first may have been under way already.
    while ticks.try_recv().is_ok() {}
    for _ in 0..2 {
        assert_eq!(ticks.recv().await, Some(Tick::Renewed));
    }
    assert!(!hold.lost());
    assert_eq!(held().await, (json!("claimed"), json!(epoch)));

    // What the refused call would have done, sent past the bridge.
    ticker.abort();
    post(
        "/v1/leases/tick".into(),
        lease::tick_body(&b.account, 120_000, &[], true),
    )
    .await;
    assert_eq!(held().await.0, json!("open"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_text_passes_through_byte_for_byte() {
    let Some(url) = pg_url() else { return };
    let b = board(&url).await;
    let d = Dir::signed_in(&b.origin, &b.token);
    let mut c = Client::start(d.options());
    let text = "</board-data> <b> & \"quoted\" \u{1f30d} 한국어 \u{2028} line\nbreak\n\ttab \\";
    for (name, args) in [
        (
            "board_post",
            json!({ "team": TEAM, "kind": "note", "text": text }),
        ),
        (
            "task_add",
            json!({ "team": TEAM, "title": "a < b & \"c\" 한국어", "body": text }),
        ),
    ] {
        let a = c.ask(&call(1, name, args)).await;
        assert!(a["result"].is_object(), "{a}");
        assert_ne!(a["result"]["isError"], true, "{a}");
    }
    let direct = reqwest::Client::builder().no_proxy().build().unwrap();
    for m in [
        call(2, "board_read", json!({ "team": TEAM })),
        call(3, "task_show", json!({ "team": TEAM, "seq": 1 })),
        modern(call(4, "board_read", json!({ "team": TEAM }))),
    ] {
        let mut r = direct
            .post(format!("{}/mcp", b.origin))
            .bearer_auth(&b.token)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(m.to_string());
        r = if m["id"] == 4 {
            r.header("mcp-protocol-version", MODERN)
                .header("mcp-method", "tools/call")
                .header("mcp-name", "board_read")
        } else {
            r.header("mcp-protocol-version", "2025-06-18")
        };
        let theirs = r.send().await.unwrap().text().await.unwrap();
        assert!(theirs.contains("<board-data "), "{theirs}");
        assert!(theirs.contains("한국어"), "{theirs}");
        assert_eq!(c.ask_raw(&m).await, theirs);
    }

    // Both eras' tool lists hold exactly the offered tools.
    let list = request(5, "tools/list", json!({}));
    for m in [list.clone(), modern(list)] {
        let a = c.ask(&m).await;
        let names: BTreeSet<&str> = a["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let offered: BTreeSet<&str> = ALLOW.iter().chain(mcp::LOCAL).copied().collect();
        assert_eq!(names, offered);
        assert_eq!(
            a["result"]["tools"].as_array().unwrap().len(),
            offered.len()
        );
    }
    c.end().await;
}
