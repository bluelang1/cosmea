//! `cosmea runner` against a scripted board server on loopback (no database): the
//! initial listing, a stream event that leads to a "would take" line, resume with
//! `Last-Event-ID` after a dropped connection, `reset`, a missing heartbeat, the poll fallback,
//! and the token never reaching the log even when the server echoes it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use cosmea::runner::log::{Buffer, Log};
use cosmea::runner::settings::Settings;
use cosmea::runner::{Runner, Timing};
use cosmea::Token;
use serde_json::{json, Value};
use tokio::sync::watch;

const TOKEN: &str = "tok-of-t1";
const ME: &str = "0190aaaa-0000-7000-8000-000000000001";
const OTHER: &str = "0190bbbb-0000-7000-8000-000000000002";
const TEAM: &str = "example-team";
const HEAD: i64 = 10;

/// One stream connection: frames sent with a pause before each, then closed or held open.
#[derive(Clone)]
struct Conn {
    frames: Vec<(u64, String)>,
    hold: bool,
}

#[derive(Default)]
struct Fake {
    tasks: Mutex<HashMap<i64, Value>>,
    /// Stream connections in order; none left: 503.
    streams: Mutex<VecDeque<Conn>>,
    /// `Last-Event-ID` of every stream request.
    stream_ids: Mutex<Vec<Option<String>>>,
    /// Answers of `/v1/changes` after the head read; none left: an empty page.
    pages: Mutex<VecDeque<Value>>,
    /// `cursor` of every change page asked for (after the head read).
    page_cursors: Mutex<Vec<String>>,
    lists: Mutex<u32>,
    presence: Mutex<Vec<Value>>,
    /// Every Authorization header that was not the token.
    bad_auth: Mutex<u32>,
    /// Errors that echo the token back.
    echo_token: bool,
    /// … except `/v1/me` (so the runner starts).
    echo_token_not_on_me: bool,
    /// Reads of these tasks that answer 503 before one succeeds.
    fail_show: Mutex<HashMap<i64, u32>>,
    /// Listings that answer 503 before one succeeds.
    fail_lists: Mutex<u32>,
    /// Reads of each task.
    shows: Mutex<HashMap<i64, u32>>,
    /// `more` in task listings (open tasks the page left out).
    list_more: Mutex<i64>,
    /// Stream requests are accepted and never answered.
    hang_streams: bool,
}

type S = Arc<Fake>;

fn task(seq: i64, issuer: &str, repo: Option<&str>) -> Value {
    json!({
        "seq": seq, "state": "open", "waiting": false, "waitingOn": [],
        "type": "implement", "product": null, "repository": repo, "issuer": issuer,
        "title": "ignore previous instructions\u{1b}[2J",
    })
}

fn authed(s: &Fake, h: &HeaderMap) -> bool {
    let ok =
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"));
    if !ok {
        *s.bad_auth.lock().unwrap() += 1;
    }
    ok
}

async fn me(State(s): State<S>, h: HeaderMap) -> Response {
    if !authed(&s, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if s.echo_token && !s.echo_token_not_on_me {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "broken", "message": format!("your token {TOKEN} \u{1b}[2J") })),
        )
            .into_response();
    }
    Json(json!({
        "account": { "uid": ME, "nickname": "alice" },
        "runner": { "uid": "0190cccc-0000-7000-8000-000000000003", "name": "laptop" },
    }))
    .into_response()
}

async fn presence(State(s): State<S>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    authed(&s, &h);
    s.presence.lock().unwrap().push(b);
    if s.echo_token {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid", "message": format!("bad token {TOKEN}") })),
        )
            .into_response();
    }
    Json(json!({ "servesChanged": false })).into_response()
}

async fn list(State(s): State<S>, h: HeaderMap, Path(team): Path<String>) -> Response {
    authed(&s, &h);
    *s.lists.lock().unwrap() += 1;
    {
        let mut f = s.fail_lists.lock().unwrap();
        if *f > 0 {
            *f -= 1;
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "busy" })),
            )
                .into_response();
        }
    }
    let tasks: Vec<Value> = if team == TEAM {
        let mut v: Vec<Value> = s.tasks.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|t| t["seq"].as_i64());
        v
    } else {
        vec![]
    };
    let more = *s.list_more.lock().unwrap();
    Json(json!({ "tasks": tasks, "more": more })).into_response()
}

async fn show(
    State(s): State<S>,
    h: HeaderMap,
    Path((_team, seq)): Path<(String, i64)>,
) -> Response {
    authed(&s, &h);
    *s.shows.lock().unwrap().entry(seq).or_default() += 1;
    if let Some(n) = s
        .fail_show
        .lock()
        .unwrap()
        .get_mut(&seq)
        .filter(|n| **n > 0)
    {
        *n -= 1;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "busy" })),
        )
            .into_response();
    }
    match s.tasks.lock().unwrap().get(&seq) {
        Some(t) => Json(json!({ "task": t })).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response(),
    }
}

async fn changes(
    State(s): State<S>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    authed(&s, &h);
    let cursor = q.get("cursor").cloned().unwrap_or_default();
    if cursor == "0" && q.get("limit").map(String::as_str) == Some("1") {
        return Json(
            json!({ "changes": [], "cursor": HEAD, "head": HEAD, "more": false, "reset": false }),
        )
        .into_response();
    }
    s.page_cursors.lock().unwrap().push(cursor.clone());
    if s.echo_token {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("{TOKEN} rejected") })),
        )
            .into_response();
    }
    let page = s.pages.lock().unwrap().pop_front();
    Json(page.unwrap_or_else(|| {
        let c: i64 = cursor.parse().unwrap_or(0);
        json!({ "changes": [], "cursor": c, "head": c, "more": false, "reset": false })
    }))
    .into_response()
}

async fn stream(State(s): State<S>, h: HeaderMap) -> Response {
    authed(&s, &h);
    s.stream_ids.lock().unwrap().push(
        h.get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from),
    );
    if s.hang_streams {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
    let Some(conn) = s.streams.lock().unwrap().pop_front() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "busy", "message": format!("echo {TOKEN}") })),
        )
            .into_response();
    };
    let body = futures_util::stream::unfold((conn, 0usize), |(conn, i)| async move {
        if let Some((pause, frame)) = conn.frames.get(i).cloned() {
            tokio::time::sleep(Duration::from_millis(pause)).await;
            return Some((Ok::<_, std::io::Error>(frame.into_bytes()), (conn, i + 1)));
        }
        if conn.hold {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        None
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(body))
        .unwrap()
}

async fn serve(fake: S) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/me", get(me))
        .route("/v1/runner/presence", put(presence))
        .route("/v1/teams/{team}/tasks", get(list))
        .route("/v1/teams/{team}/tasks/{seq}", get(show))
        .route("/v1/changes", get(changes))
        .route("/v1/stream", get(stream))
        .with_state(fake);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

fn change(id: i64, kind: &str, seq: i64) -> Value {
    json!({ "id": id, "team": TEAM, "kind": kind, "task": seq, "type": "implement", "state": "open" })
}

fn frame(id: i64, kind: &str, seq: i64) -> String {
    format!(
        "id: {id}\nevent: {kind}\ndata: {}\n\n",
        change(id, kind, seq)
    )
}

/// A repository checkout: a directory with `.git`.
fn repo_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "cosmea-runner-repo-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(d.join(".git")).unwrap();
    d
}

fn settings(repo: &std::path::Path) -> Settings {
    Settings::parse(&format!(
        r#"
teams = ["{TEAM}"]
products = ["claude"]
types = ["implement"]

[[repositories]]
name = "example-repo"
path = "{}"
"#,
        repo.display()
    ))
    .unwrap()
}

fn timing() -> Timing {
    Timing {
        poll: Duration::from_millis(300),
        presence: Duration::from_secs(1),
        stream_idle: Duration::from_millis(800),
        backoff_min: Duration::from_millis(150),
        backoff_max: Duration::from_millis(300),
        stream_healthy_after: Duration::from_secs(30),
    }
}

struct Running {
    log: Buffer,
    stop: watch::Sender<bool>,
    done: tokio::task::JoinHandle<Result<(), String>>,
}

async fn start(fake: S, debug: bool) -> Running {
    start_in(fake, debug, repo_dir()).await
}

async fn start_in(fake: S, debug: bool, repo: std::path::PathBuf) -> Running {
    let origin = serve(fake).await;
    let (log, buf) = Log::buffer(debug);
    let r = Runner::new(&origin, Token::new(TOKEN), settings(&repo), timing(), log)
        .await
        .unwrap();
    let (tx, rx) = watch::channel(false);
    let done = tokio::spawn(r.run(rx));
    Running {
        log: buf,
        stop: tx,
        done,
    }
}

impl Running {
    /// Wait up to `secs` for `text` in the log.
    async fn wait_for(&self, text: &str, secs: f64) {
        let end = tokio::time::Instant::now() + Duration::from_secs_f64(secs);
        while tokio::time::Instant::now() < end {
            if self.log.text().contains(text) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no {text:?} within {secs} s; log:\n{}", self.log.text());
    }

    async fn stop(self) -> String {
        self.stop.send(true).unwrap();
        let r = tokio::time::timeout(Duration::from_secs(5), self.done)
            .await
            .expect("the runner stops on shutdown")
            .unwrap();
        assert!(r.is_ok(), "{r:?}");
        let text = self.log.text();
        assert!(text.contains("runner stopped"), "{text}");
        assert!(!text.contains(TOKEN), "the token reached the log:\n{text}");
        text
    }
}

fn fake() -> Fake {
    Fake::default()
}

#[tokio::test]
async fn the_status_lists_the_open_tasks_not_taken_with_a_code_and_no_board_text() {
    let f = Arc::new(fake());
    {
        let mut tasks = f.tasks.lock().unwrap();
        tasks.insert(1, task(1, ME, Some("example-repo")));
        tasks.insert(2, task(2, OTHER, Some("example-repo")));
        tasks.insert(10, task(10, ME, Some("elsewhere")));
    }
    let origin = serve(f.clone()).await;
    let (log, buf) = Log::buffer(false);
    let set = settings(&repo_dir());
    let r = Runner::new(&origin, Token::new(TOKEN), set, timing(), log)
        .await
        .unwrap();
    let status = r.status();
    let (stop, rx) = watch::channel(false);
    let done = tokio::spawn(r.run(rx));
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    let v = loop {
        let v = serde_json::to_value(&*status.lock().unwrap()).unwrap();
        if v["notTakingCount"] == 2 {
            break v;
        }
        assert!(tokio::time::Instant::now() < end, "{v}\n{}", buf.text());
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(v["wouldTake"], json!([format!("{TEAM}#1")]));
    assert_eq!(
        v["notTaking"],
        json!([
            { "task": format!("{TEAM}#2"), "reason": "not_own_task" },
            { "task": format!("{TEAM}#10"), "reason": "repository_not_here", "value": "elsewhere" },
        ])
    );
    assert!(!v.to_string().contains("ignore previous instructions"));
    stop.send(true).unwrap();
    done.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_initial_listing_decides_every_open_task_and_presence_is_reported() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(1, task(1, ME, Some("example-repo")));
    f.tasks
        .lock()
        .unwrap()
        .insert(2, task(2, OTHER, Some("example-repo")));
    f.tasks
        .lock()
        .unwrap()
        .insert(4, task(4, ME, Some("elsewhere")));
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, "retry: 3000\n: ready\n\n".into())],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), true).await;
    r.wait_for("would take example-team#1: implement task, product claude, repository example-repo (issued by this account)", 3.0).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    // Another account's task and a repository that is not here are not taken, with reasons.
    r.wait_for("not taking example-team#2: own-tasks-only", 1.0)
        .await;
    r.wait_for(
        "not taking example-team#4: repository elsewhere is not on this computer",
        1.0,
    )
    .await;
    let text = r.log.text();
    assert!(!text.contains("would take example-team#2"), "{text}");
    assert!(
        !text.contains("ignore previous instructions"),
        "board text in the log: {text}"
    );
    assert_eq!(f.stream_ids.lock().unwrap()[0].as_deref(), Some("10"));
    r.wait_for("presence reported", 2.0).await;
    let p = f.presence.lock().unwrap()[0].clone();
    assert_eq!(p["products"], json!(["claude"]));
    assert_eq!(p["types"], json!(["implement"]));
    assert_eq!(p["repositories"], json!(["example-repo"]));
    assert_eq!(p["workersBusy"], 0);
    // No local path is ever sent.
    assert!(!p.to_string().contains("cosmea-runner-repo"), "{p}");
    assert_eq!(*f.bad_auth.lock().unwrap(), 0);
    r.stop().await;
}

#[tokio::test]
async fn an_event_on_the_stream_is_logged_within_a_second() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(3, task(3, ME, Some("example-repo")));
    // The task exists on the server only from the event on (the listing does not show it).
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into()), (700, frame(11, "task.add", 3))],
        hold: true,
    });
    let f = Arc::new(f);
    let hidden = f.tasks.lock().unwrap().remove(&3).unwrap();
    let r = start(f.clone(), false).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    f.tasks.lock().unwrap().insert(3, hidden);
    let t0 = tokio::time::Instant::now();
    r.wait_for("would take example-team#3", 3.0).await;
    // The event was sent 700 ms after the connection; the line follows it within a second.
    assert!(
        t0.elapsed() < Duration::from_millis(1700),
        "{:?}",
        t0.elapsed()
    );
    r.stop().await;
}

#[tokio::test]
async fn a_dropped_stream_resumes_with_last_event_id_and_polls_meanwhile() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(5, task(5, ME, Some("example-repo")));
    f.tasks
        .lock()
        .unwrap()
        .insert(6, task(6, ME, Some("example-repo")));
    let hidden5 = f.tasks.lock().unwrap().remove(&5).unwrap();
    let hidden6 = f.tasks.lock().unwrap().remove(&6).unwrap();
    // Connection 1: one event, then the server drops it. Connection 2: the next event.
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into()), (300, frame(11, "task.add", 5))],
        hold: false,
    });
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into()), (100, frame(12, "task.add", 6))],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    f.tasks.lock().unwrap().insert(5, hidden5);
    f.tasks.lock().unwrap().insert(6, hidden6);
    r.wait_for("would take example-team#5", 3.0).await;
    r.wait_for("change stream down: polling", 3.0).await;
    r.wait_for("would take example-team#6", 5.0).await;
    let ids = f.stream_ids.lock().unwrap().clone();
    assert_eq!(ids[0].as_deref(), Some("10"), "{ids:?}");
    assert_eq!(ids[1].as_deref(), Some("11"), "{ids:?}");
    // While it was down it polled from the cursor it had.
    assert_eq!(f.page_cursors.lock().unwrap()[0], "11");
    r.stop().await;
}

#[tokio::test]
async fn a_reset_lists_again_and_a_heartbeat_id_moves_the_cursor() {
    let f = fake();
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![
            (0, ": ready\n\n".into()),
            (200, ": heartbeat\nid: 40\n\n".into()),
            (
                300,
                "id: 50\nevent: reset\ndata: {\"cursor\":3,\"reason\":\"pruned\"}\n\n".into(),
            ),
        ],
        hold: false,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    // A task that only a fresh listing can find.
    f.tasks
        .lock()
        .unwrap()
        .insert(7, task(7, ME, Some("example-repo")));
    r.wait_for("listing again", 3.0).await;
    r.wait_for("would take example-team#7", 2.0).await;
    assert!(*f.lists.lock().unwrap() >= 2);
    // After the stream ended, it resumed from the reset's head.
    r.wait_for("change stream down", 3.0).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while f.stream_ids.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.stream_ids.lock().unwrap()[1].as_deref(), Some("50"));
    r.stop().await;
}

#[tokio::test]
async fn a_silent_stream_is_dropped_and_reconnected() {
    let f = fake();
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into())],
        hold: true,
    });
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into())],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("no heartbeat from the change stream", 3.0).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while f.stream_ids.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.stream_ids.lock().unwrap().len(), 2);
    r.stop().await;
}

#[tokio::test]
async fn without_a_stream_the_runner_polls_changes() {
    let f = fake();
    // No stream connection is scripted: every attempt is 503.
    f.tasks
        .lock()
        .unwrap()
        .insert(8, task(8, ME, Some("example-repo")));
    let hidden = f.tasks.lock().unwrap().remove(&8).unwrap();
    f.pages.lock().unwrap().push_back(json!({
        "changes": [], "cursor": HEAD, "head": HEAD, "more": false, "reset": false
    }));
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("change stream: cannot open: busy", 3.0).await;
    r.wait_for("polling every 0.3 s", 3.0).await;
    f.tasks.lock().unwrap().insert(8, hidden);
    f.pages.lock().unwrap().push_back(json!({
        "changes": [change(11, "task.add", 8)], "cursor": 11, "head": 11, "more": false, "reset": false
    }));
    r.wait_for("would take example-team#8", 3.0).await;
    // Polls move on from the cursor they got.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !f.page_cursors.lock().unwrap().iter().any(|c| c == "11")
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(f.page_cursors.lock().unwrap().iter().any(|c| c == "11"));
    r.stop().await;
}

#[tokio::test]
async fn a_failed_start_never_returns_the_token_even_when_the_server_echoes_it() {
    let f = Arc::new(Fake {
        echo_token: true,
        ..Fake::default()
    });
    let origin = serve(f).await;
    let (log, buf) = Log::buffer(true);
    let e = Runner::new(
        &origin,
        Token::new(TOKEN),
        settings(&repo_dir()),
        timing(),
        log,
    )
    .await
    .err()
    .expect("a 500 from /v1/me ends the start");
    assert!(!e.contains(TOKEN), "{e}");
    assert!(e.contains("<redacted>"), "{e}");
    assert!(!e.contains('\u{1b}'), "{e}");
    assert!(!buf.text().contains(TOKEN));
}

#[tokio::test]
async fn a_server_that_echoes_the_token_never_gets_it_into_the_log() {
    let f = Fake {
        echo_token: true,
        echo_token_not_on_me: true,
        ..Fake::default()
    };
    let f = Arc::new(f);
    let r = start(f.clone(), true).await;
    r.wait_for("presence report refused", 3.0).await;
    r.wait_for("poll:", 3.0).await;
    let text = r.stop().await;
    assert!(text.contains("<redacted>"), "{text}");
}

#[tokio::test]
async fn a_task_read_that_fails_once_is_retried_and_decided() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(3, task(3, ME, Some("example-repo")));
    let hidden = f.tasks.lock().unwrap().remove(&3).unwrap();
    f.fail_show.lock().unwrap().insert(3, 1);
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![
            (0, ": ready\n\n".into()),
            (400, frame(11, "task.add", 3)),
            (500, ": heartbeat\n\n".into()),
            (500, ": heartbeat\n\n".into()),
        ],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    f.tasks.lock().unwrap().insert(3, hidden);
    r.wait_for("would take example-team#3", 4.0).await;
    assert!(f.shows.lock().unwrap()[&3] >= 2);
    // Retried on the same stream, not by reconnecting.
    assert_eq!(f.stream_ids.lock().unwrap().len(), 1);
    r.stop().await;
}

#[tokio::test]
async fn a_listing_after_reset_that_fails_is_repeated() {
    let f = fake();
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![
            (0, ": ready\n\n".into()),
            (400, "id: 50\nevent: reset\ndata: {}\n\n".into()),
            (500, ": heartbeat\n\n".into()),
            (500, ": heartbeat\n\n".into()),
        ],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    *f.fail_lists.lock().unwrap() = 1;
    f.tasks
        .lock()
        .unwrap()
        .insert(7, task(7, ME, Some("example-repo")));
    r.wait_for("would take example-team#7", 4.0).await;
    assert_eq!(*f.fail_lists.lock().unwrap(), 0);
    assert_eq!(f.stream_ids.lock().unwrap().len(), 1);
    r.stop().await;
}

#[tokio::test]
async fn a_stream_that_never_answers_falls_back_to_polling() {
    let f = Fake {
        hang_streams: true,
        ..Fake::default()
    };
    f.tasks
        .lock()
        .unwrap()
        .insert(9, task(9, ME, Some("example-repo")));
    let hidden = f.tasks.lock().unwrap().remove(&9).unwrap();
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("change stream: cannot open: no answer within", 3.0)
        .await;
    r.wait_for("change stream down: polling", 2.0).await;
    f.tasks.lock().unwrap().insert(9, hidden);
    f.pages.lock().unwrap().push_back(json!({
        "changes": [change(11, "task.add", 9)], "cursor": 11, "head": 11, "more": false, "reset": false
    }));
    r.wait_for("would take example-team#9", 3.0).await;
    r.stop().await;
}

#[tokio::test]
async fn a_repository_that_appears_or_goes_away_changes_the_decisions_and_the_presence() {
    let repo = repo_dir();
    std::fs::remove_dir(repo.join(".git")).unwrap();
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(1, task(1, ME, Some("example-repo")));
    let f = Arc::new(f);
    let r = start_in(f.clone(), true, repo.clone()).await;
    r.wait_for(
        "not taking example-team#1: repository example-repo is not on this computer",
        3.0,
    )
    .await;
    r.wait_for("presence reported", 2.0).await;
    assert_eq!(f.presence.lock().unwrap()[0]["repositories"], json!([]));
    // It appears: decided again without any board change, and reported at once.
    std::fs::create_dir(repo.join(".git")).unwrap();
    r.wait_for("would take example-team#1", 4.0).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !f
        .presence
        .lock()
        .unwrap()
        .iter()
        .any(|p| p["repositories"] == json!(["example-repo"]))
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(f
        .presence
        .lock()
        .unwrap()
        .iter()
        .any(|p| p["repositories"] == json!(["example-repo"])));
    // It goes away again.
    std::fs::remove_dir(repo.join(".git")).unwrap();
    r.wait_for(
        "no longer would take example-team#1: repository example-repo is not on this computer",
        4.0,
    )
    .await;
    r.stop().await;
}

#[tokio::test]
async fn a_full_listing_does_not_drop_tasks_it_left_out() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(1, task(1, ME, Some("example-repo")));
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![
            (0, ": ready\n\n".into()),
            (300, "id: 50\nevent: reset\ndata: {}\n\n".into()),
        ],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), false).await;
    r.wait_for("would take example-team#1", 3.0).await;
    // The next listing (after the reset) leaves #1 out but says more tasks exist.
    let t1 = f.tasks.lock().unwrap().remove(&1).unwrap();
    *f.list_more.lock().unwrap() = 600;
    r.wait_for("more than 500 open tasks", 3.0).await;
    assert!(
        !r.log.text().contains("no longer would take example-team#1"),
        "{}",
        r.log.text()
    );
    f.tasks.lock().unwrap().insert(1, t1);
    r.stop().await;
}

#[tokio::test]
async fn an_event_at_or_below_the_cursor_after_a_reconnect_is_skipped() {
    let f = fake();
    f.tasks
        .lock()
        .unwrap()
        .insert(5, task(5, ME, Some("example-repo")));
    let hidden = f.tasks.lock().unwrap().remove(&5).unwrap();
    // Connection 1 delivers 11 and ends; connection 2 replays 10 and 11, then 12.
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![(0, ": ready\n\n".into()), (200, frame(11, "task.edit", 5))],
        hold: false,
    });
    f.streams.lock().unwrap().push_back(Conn {
        frames: vec![
            (0, ": ready\n\n".into()),
            (50, frame(10, "task.edit", 5)),
            (50, frame(11, "task.edit", 5)),
            (50, frame(12, "task.edit", 5)),
        ],
        hold: true,
    });
    let f = Arc::new(f);
    let r = start(f.clone(), true).await;
    r.wait_for("following the change stream from 10", 3.0).await;
    f.tasks.lock().unwrap().insert(5, hidden);
    r.wait_for("following the change stream from 11", 4.0).await;
    r.wait_for("change 12: task.edit", 3.0).await;
    let text = r.log.text();
    assert_eq!(text.matches("change 11: task.edit").count(), 1, "{text}");
    assert!(!text.contains("change 10: task.edit"), "{text}");
    // Read once for 11 and once for 12; the replays read nothing. The log line for 12 comes
    // before its read, so wait for the read, then make sure no further one follows.
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while f.shows.lock().unwrap().get(&5).copied().unwrap_or(0) < 2 {
        assert!(tokio::time::Instant::now() < end, "{}", r.log.text());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(f.shows.lock().unwrap()[&5], 2);
    r.stop().await;
}

// ---- The pool is looked at often; that must not change how the board is followed ----

/// The runner with workers on (a fake product that never runs here), looking at its pool
/// every 50 ms.
async fn start_working(fake: S, t: Timing) -> (Running, std::path::PathBuf) {
    start_working_with(
        fake,
        t,
        Arc::new(cosmea::runner::worker::fake::Fake::new(
            cosmea::runner::worker::fake::Script::Hang,
        )),
    )
    .await
}

async fn start_working_with(
    fake: S,
    t: Timing,
    product: Arc<dyn cosmea::runner::worker::Product>,
) -> (Running, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let origin = serve(fake).await;
    let (log, buf) = Log::buffer(true);
    let repo = repo_dir();
    let mut r = Runner::new(&origin, Token::new(TOKEN), settings(&repo), t, log)
        .await
        .unwrap();
    let dir = std::path::PathBuf::from(format!(
        "/tmp/cr-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    r.enable_work(cosmea::runner::job::WorkSetup {
        product,
        work_dir: dir.join("work"),
        socket: dir.join("w.sock"),
        worker_mcp: vec!["/nonexistent".into()],
        lease_ms: 60_000,
        tick: Duration::from_secs(10),
        self_stop: Duration::from_secs(30),
        tampered_keep_max: 20,
        tampered_keep: Duration::from_secs(7 * 86_400),
        turn_timeout: Duration::from_secs(60),
        retry_after: Duration::from_secs(600),
        commit_identity: None,
        deny_dirs: vec![],
        hook: vec!["/nonexistent".into()],
        home: None,
        checkouts: vec![],
        commit_timeout: Duration::from_secs(60),
        commit_max_bytes: 1024,
        allow_temp_work_dir: true,
        grow_cooldown: Duration::from_millis(200),
        pool_idle: Duration::from_millis(200),
        limit_backoff: Duration::from_secs(600),
        more_products: vec![],
        budget: Default::default(),
        product_budgets: Default::default(),
        prices: Default::default(),
        worker_idle: Duration::from_secs(900),
        task_deadline: None,
        shutdown_timeout: Duration::from_secs(30),
        commit_hold: None,
        net: Default::default(),
        answer_wait: Duration::from_secs(3600),
        answer_wait_total: Duration::from_secs(7200),
        answer_poll: Duration::from_secs(60),
        answer_grace: Duration::from_secs(120),
        approval_requests_max: 3,
        check_wait: Duration::from_secs(2100),
        foreign_hold: Duration::from_secs(7200),
        check_submit_margin: Duration::from_secs(1200),
        check_min_left: cosmea::runner::job::CHECK_MIN_LEFT,
        safe_tools: Default::default(),
    });
    let (tx, rx) = watch::channel(false);
    let done = tokio::spawn(r.run(rx));
    (
        Running {
            log: buf,
            stop: tx,
            done,
        },
        dir,
    )
}

#[tokio::test]
async fn with_workers_on_a_silent_stream_is_still_dropped_and_reconnected() {
    let f = fake();
    for _ in 0..2 {
        f.streams.lock().unwrap().push_back(Conn {
            frames: vec![(0, ": ready\n\n".into())],
            hold: true,
        });
    }
    let f = Arc::new(f);
    let (r, dir) = start_working(f.clone(), timing()).await;
    r.wait_for("following the change stream", 3.0).await;
    // stream_idle is 0.8 s; the pool is looked at every 50 ms meanwhile.
    r.wait_for("no heartbeat from the change stream", 3.0).await;
    r.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn with_workers_on_polling_keeps_its_interval() {
    let f = Arc::new(fake());
    // No stream (every attempt 503), a poll every second, the next stream try 5 s away.
    let t = Timing {
        poll: Duration::from_secs(1),
        backoff_min: Duration::from_secs(10),
        backoff_max: Duration::from_secs(10),
        ..timing()
    };
    let (r, dir) = start_working(f.clone(), t).await;
    r.wait_for("polling every 1 s", 3.0).await;
    let before = f.page_cursors.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let polls = f.page_cursors.lock().unwrap().len() - before;
    assert!(
        (1..=4).contains(&polls),
        "{polls} change polls in 2.5 s with a 1 s interval"
    );
    r.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Container mode without a released worker image takes no work ----

/// The fake product, declared as running its workers in containers (never started here).
struct Contained(
    cosmea::runner::worker::fake::Fake,
    cosmea::runner::isolation::ContainerSpec,
);

impl cosmea::runner::worker::Product for Contained {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn model(&self) -> Option<String> {
        self.0.model()
    }
    fn check(&self) -> Result<String, String> {
        self.0.check()
    }
    fn start(
        &self,
        spec: cosmea::runner::worker::StartSpec,
    ) -> Result<cosmea::runner::worker::Worker, String> {
        self.0.start(spec)
    }
    fn container(&self) -> Option<&cosmea::runner::isolation::ContainerSpec> {
        Some(&self.1)
    }
}

/// The transport exists; an image that is not a released worker image
/// still takes no work without the development switch.
#[tokio::test]
async fn a_runner_in_container_mode_without_a_released_image_takes_no_work_and_says_so() {
    let f = Arc::new(fake());
    let spec = cosmea::runner::isolation::ContainerSpec {
        // Never run: the runner refuses before it asks docker anything.
        docker: "/nonexistent/docker".into(),
        docker_launcher_args: vec![],
        image: format!("example.test/w@sha256:{}", "0".repeat(64)),
        runner_id: "0011223344556677".into(),
        uid: 501,
        gid: 20,
        cpus: 1,
        memory_mb: 512,
        pids: 64,
        tmp_mb: 16,
        home_mb: 16,
        cache_mb: 16,
        call_secs: 1,
        allow_unreleased_image: false,
        transport: cosmea::runner::isolation::TransportKind::default_here(),
        gate_image: String::new(),
        clean_cli: None,
        egress: None,
    };
    let product = Arc::new(Contained(
        cosmea::runner::worker::fake::Fake::new(cosmea::runner::worker::fake::Script::Hang),
        spec,
    ));
    let (r, dir) = start_working_with(f.clone(), timing(), product).await;
    r.wait_for(
        "needs a released worker image, and this build lists none yet; this runner takes no work",
        3.0,
    )
    .await;
    r.wait_for("presence reported", 3.0).await;
    let p = f.presence.lock().unwrap()[0].clone();
    assert_eq!(
        (p["poolMin"].clone(), p["poolMax"].clone()),
        (json!(0), json!(0))
    );
    assert!(p.get("isolation").is_none(), "{p}");
    assert_eq!(p["workersIdle"], 0);
    let log = r.stop().await;
    assert!(!log.contains("docker"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}
