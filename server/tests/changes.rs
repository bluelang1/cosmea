//! Stage M1f against a real PostgreSQL: the change stream (`GET /v1/stream`) and the paged
//! read (`GET /v1/changes`). Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use barycenter::changes::{self, Filter, NewChange};
use barycenter::clock::Ctx;
use barycenter::db::Db;
use barycenter::http::{router_with, AppState, Limits, Readiness};
use barycenter::web::SignIn;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::Connection;
use support::*;
use tower::ServiceExt;

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

async fn post(app: &Router, tok: &str, team: &str, text: &str) -> i64 {
    let r = call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/posts"),
        Some(json!({ "kind": "note", "text": text })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["seq"].as_i64().unwrap()
}

async fn add(app: &Router, tok: &str, team: &str, body: Value) -> i64 {
    let r = call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks"),
        Some(body),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["task"]["seq"].as_i64().unwrap()
}

#[derive(Debug, Clone)]
struct Ev {
    id: Option<i64>,
    event: String,
    data: Value,
}

/// An open SSE response, read frame by frame.
struct Sse {
    body: Body,
    buf: String,
    /// The last `id:` line seen (events and heartbeats): what an EventSource would resume from.
    last_id: Option<i64>,
}

enum Next {
    Event(Ev),
    Timeout,
    Ended,
}

impl Sse {
    async fn open(app: &Router, headers: &[(&str, String)], query: &str) -> Result<Sse, Box<Res>> {
        let mut req = Request::get(format!("/v1/stream{query}"));
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        if res.status() != 200 {
            let status = res.status();
            let headers = res.headers().clone();
            let b = res.into_body().collect().await.unwrap().to_bytes();
            return Err(Box::new(Res {
                status,
                headers,
                body: String::from_utf8_lossy(&b).to_string(),
            }));
        }
        assert_eq!(res.headers()["content-type"], "text/event-stream");
        Ok(Sse {
            body: res.into_body(),
            buf: String::new(),
            last_id: None,
        })
    }

    async fn token(app: &Router, tok: &str, query: &str) -> Sse {
        match Sse::open(app, &bearer(tok), query).await {
            Ok(s) => s,
            Err(r) => panic!("{} {}", r.status, r.body),
        }
    }

    /// The next event (comments skipped), within `wait`.
    async fn next(&mut self, wait: Duration) -> Next {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            while let Some(i) = self.buf.find("\n\n") {
                let frame: String = self.buf.drain(..i + 2).collect();
                let mut ev = Ev {
                    id: None,
                    event: String::new(),
                    data: Value::Null,
                };
                for line in frame.lines() {
                    if let Some(v) = line.strip_prefix("id: ") {
                        ev.id = v.parse().ok();
                        self.last_id = ev.id;
                    } else if let Some(v) = line.strip_prefix("event: ") {
                        ev.event = v.to_string();
                    } else if let Some(v) = line.strip_prefix("data: ") {
                        ev.data = serde_json::from_str(v).unwrap();
                    }
                }
                if !ev.event.is_empty() {
                    return Next::Event(ev);
                }
            }
            match tokio::time::timeout_at(deadline, self.body.frame()).await {
                Err(_) => return Next::Timeout,
                Ok(None) | Ok(Some(Err(_))) => return Next::Ended,
                Ok(Some(Ok(f))) => {
                    if let Ok(d) = f.into_data() {
                        self.buf.push_str(&String::from_utf8_lossy(&d));
                    }
                }
            }
        }
    }

    async fn event(&mut self) -> Ev {
        match self.next(Duration::from_secs(10)).await {
            Next::Event(e) => e,
            Next::Timeout => panic!("no event within 10 s"),
            Next::Ended => panic!("the stream ended"),
        }
    }

    async fn none_within(&mut self, wait: Duration) {
        match self.next(wait).await {
            Next::Timeout => {}
            Next::Event(e) => panic!("unexpected event {e:?}"),
            Next::Ended => panic!("the stream ended"),
        }
    }

    async fn ends_within(&mut self, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.next(left).await {
                Next::Ended => return true,
                Next::Timeout => return false,
                Next::Event(_) => {}
            }
        }
    }
}

struct Two {
    t: T,
    a: (barycenter::accounts::Account, String),
    b: (barycenter::accounts::Account, String),
}

async fn two(url: &str, extra: &str) -> Two {
    let t = setup_open(url, "bc_m1f", extra).await;
    let a = account(&t.db, "alice", false).await;
    let (_, ta) = runner(&t.db, &a, "laptop").await;
    let b = account(&t.db, "bob", false).await;
    let (_, tb) = runner(&t.db, &b, "desktop").await;
    Two {
        t,
        a: (a, ta),
        b: (b, tb),
    }
}

async fn head(db: &Db) -> i64 {
    changes::head(db, &db.pool).await.unwrap().0
}

#[tokio::test]
async fn a_write_appears_on_another_accounts_stream_after_commit_and_never_after_rollback() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let (app, db) = (&w.t.app, &w.t.db);
    let mut s = Sse::token(app, &w.a.1, "").await;
    let n = post(app, &w.b.1, "alpha", "first note").await;
    let e = s.event().await;
    assert_eq!(e.event, "post");
    assert_eq!(e.data["team"], "alpha");
    assert_eq!(e.data["post"], n);
    assert_eq!(e.data["actor"], w.b.0.uid.to_string());
    assert_eq!(e.id, Some(e.data["id"].as_i64().unwrap()));
    let first = e.id.unwrap();

    // A write that fails after the store call (the audit insert is refused): rolled back with
    // everything else, so no change row and no event.
    sqlx::query(&db.s(
        "ALTER TABLE @@.audit_log ADD CONSTRAINT no_board_posts CHECK (action <> 'board.post') NOT VALID",
    ))
    .execute(&db.pool)
    .await
    .unwrap();
    let r = call(
        app,
        &w.b.1,
        "POST",
        "/v1/teams/alpha/posts",
        Some(json!({ "kind": "note", "text": "never saved" })),
    )
    .await;
    assert_eq!(r.status, 500, "{}", r.body);
    s.none_within(Duration::from_millis(1500)).await;
    assert_eq!(head(db).await, first, "a rolled-back write takes no id");
    sqlx::query(&db.s("ALTER TABLE @@.audit_log DROP CONSTRAINT no_board_posts"))
        .execute(&db.pool)
        .await
        .unwrap();

    // The next write gets the next id: no gap.
    add(
        app,
        &w.b.1,
        "alpha",
        json!({ "title": "t", "type": "implement" }),
    )
    .await;
    let e = s.event().await;
    assert_eq!(e.event, "task.add");
    assert_eq!(e.id, Some(first + 1));
    assert_eq!(e.data["type"], "implement");
    assert_eq!(e.data["state"], "open");
    assert_eq!(e.data["task"], 1);
}

/// The classic sequence gap: T1 takes an id, T2 takes a larger one and commits first, a reader
/// advances past T1's id and never sees it. Here T2 cannot take an id until T1 has ended, so
/// commit order is id order; shown with two open transactions.
#[tokio::test]
async fn ids_follow_commit_order_so_a_later_commit_never_hides_an_earlier_id() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let db = w.t.db.clone();
    let actor = w.a.0.uid;
    let one = |team: &str| {
        vec![NewChange {
            team: team.into(),
            kind: "post".into(),
            post: Some(1),
            ..Default::default()
        }]
    };
    let start = head(&db).await;

    let mut c1 = db.pool.acquire().await.unwrap();
    let mut t1 = c1.begin().await.unwrap();
    let ctx = Ctx::read(&mut t1, "t1").await.unwrap();
    changes::record(&db, &mut t1, &ctx, Some(actor), &one("first"))
        .await
        .unwrap();

    // T2 records while T1 is open: it waits for T1's id row.
    let db2 = db.clone();
    let list2 = one("second");
    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<i32>();
    let t2 = tokio::spawn(async move {
        let mut c2 = db2.pool.acquire().await.unwrap();
        let mut t2 = c2.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *t2)
            .await
            .unwrap();
        pid_tx.send(pid).unwrap();
        let ctx = Ctx::read(&mut t2, "t2").await.unwrap();
        changes::record(&db2, &mut t2, &ctx, Some(actor), &list2)
            .await
            .unwrap();
        t2.commit().await.unwrap();
    });
    let pid = pid_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!t2.is_finished(), "T2 got an id while T1 was still open");
    // T2 waits on a lock (T1's head row), not on anything else.
    let wait: Option<String> =
        sqlx::query_scalar("SELECT wait_event_type FROM pg_stat_activity WHERE pid = $1")
            .bind(pid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(wait.as_deref(), Some("Lock"));
    // A reader sees nothing yet: T1's row is not committed and T2 has no id.
    let p = changes::page(&db, start, 100, &Filter::default())
        .await
        .unwrap();
    assert!(p.changes.is_empty(), "{:?}", p.changes);
    assert_eq!(p.cursor, start);

    t1.commit().await.unwrap();
    t2.await.unwrap();
    let p = changes::page(&db, start, 100, &Filter::default())
        .await
        .unwrap();
    let got: Vec<(i64, String)> = p.changes.iter().map(|c| (c.id, c.team.clone())).collect();
    assert_eq!(
        got,
        vec![(start + 1, "first".into()), (start + 2, "second".into())]
    );

    // T1 rolls back while T2 waits: T2 gets T1's id (no gap at all).
    let mut c1 = db.pool.acquire().await.unwrap();
    let mut t1 = c1.begin().await.unwrap();
    let ctx = Ctx::read(&mut t1, "t1").await.unwrap();
    changes::record(&db, &mut t1, &ctx, Some(actor), &one("gone"))
        .await
        .unwrap();
    let db2 = db.clone();
    let list2 = one("third");
    let t2 = tokio::spawn(async move {
        let mut c2 = db2.pool.acquire().await.unwrap();
        let mut t2 = c2.begin().await.unwrap();
        let ctx = Ctx::read(&mut t2, "t2").await.unwrap();
        changes::record(&db2, &mut t2, &ctx, Some(actor), &list2)
            .await
            .unwrap();
        t2.commit().await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    t1.rollback().await.unwrap();
    t2.await.unwrap();
    let p = changes::page(&db, start + 2, 100, &Filter::default())
        .await
        .unwrap();
    let got: Vec<(i64, String)> = p.changes.iter().map(|c| (c.id, c.team.clone())).collect();
    assert_eq!(got, vec![(start + 3, "third".into())]);
}

#[tokio::test]
async fn concurrent_writers_reach_a_stream_in_order_without_a_skipped_id() {
    let Some(url) = pg_url() else { return };
    let w = two(
        &url,
        "board_rate_burst = 1000\nboard_rate_per_minute = 100000",
    )
    .await;
    let app = w.t.app.clone();
    let mut s = Sse::token(&app, &w.a.1, "").await;
    let start = head(&w.t.db).await;
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (app, tok) = (app.clone(), w.b.1.clone());
        tasks.push(tokio::spawn(async move {
            for k in 0..10 {
                post(&app, &tok, &format!("team{}", i % 3), &format!("n{k}")).await;
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let mut ids = Vec::new();
    while ids.len() < 80 {
        ids.push(s.event().await.id.unwrap());
    }
    assert_eq!(ids, ((start + 1)..=(start + 80)).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_stream_resumes_from_last_event_id_or_cursor_and_an_old_cursor_gets_reset() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "change_retention_count = 3").await;
    let (app, db) = (&w.t.app, &w.t.db);
    let mut s = Sse::token(app, &w.a.1, "").await;
    post(app, &w.b.1, "alpha", "one").await;
    let k = s.event().await.id.unwrap();
    drop(s);
    post(app, &w.b.1, "alpha", "two").await;
    post(app, &w.b.1, "alpha", "three").await;

    let mut h = bearer(&w.a.1);
    h.push(("last-event-id", k.to_string()));
    // Last-Event-ID wins over cursor= (an EventSource reconnects with its original URL).
    let mut s = match Sse::open(app, &h, "?cursor=0").await {
        Ok(s) => s,
        Err(r) => panic!("{}", r.body),
    };
    assert_eq!(s.event().await.id, Some(k + 1));
    assert_eq!(s.event().await.id, Some(k + 2));
    drop(s);
    let mut s = Sse::token(app, &w.a.1, &format!("?cursor={}", k + 1)).await;
    assert_eq!(s.event().await.id, Some(k + 2));
    drop(s);

    // The cleanup keeps the newest 3 rows; a cursor before them gets one reset event.
    for i in 0..4 {
        post(app, &w.b.1, "alpha", &format!("more {i}")).await;
    }
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "cleanup").await.unwrap();
    let removed = changes::cleanup(db, &mut tx, ctx.now).await.unwrap();
    tx.commit().await.unwrap();
    let last = head(db).await;
    assert_eq!(removed as i64, last - 3);
    let mut s = Sse::token(app, &w.a.1, &format!("?cursor={k}")).await;
    let e = s.event().await;
    assert_eq!(e.event, "reset");
    assert_eq!(e.id, Some(last));
    assert_eq!(e.data["cursor"], last);
    post(app, &w.b.1, "alpha", "after reset").await;
    assert_eq!(s.event().await.id, Some(last + 1));
    // A cursor ahead of the head is reset too.
    let mut s = Sse::token(app, &w.a.1, "?cursor=999999").await;
    assert_eq!(s.event().await.event, "reset");

    // The paged read says the same.
    let r = call(app, &w.a.1, "GET", &format!("/v1/changes?cursor={k}"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["reset"], true);
    assert_eq!(r.json()["cursor"], last + 1);
    let r = call(
        app,
        &w.a.1,
        "GET",
        &format!("/v1/changes?cursor={}&limit=2", last - 2),
        None,
    )
    .await;
    let v = r.json();
    assert_eq!(v["reset"], false);
    assert_eq!(v["more"], true);
    assert_eq!(v["changes"].as_array().unwrap().len(), 2);
    assert_eq!(v["cursor"], last);
    let r = call(
        app,
        &w.a.1,
        "GET",
        &format!("/v1/changes?cursor={last}"),
        None,
    )
    .await;
    assert_eq!(r.json()["changes"].as_array().unwrap().len(), 1);
    assert_eq!(r.json()["more"], false);
    assert_eq!(r.json()["cursor"], last + 1);
    for bad in [
        "?limit=0",
        "?limit=501",
        "?teams=a/b",
        "?types=nope",
        "?actor=x",
    ] {
        let r = call(app, &w.a.1, "GET", &format!("/v1/changes{bad}"), None).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
}

#[tokio::test]
async fn filters_by_team_and_task_type_and_moves_the_cursor_past_filtered_rows() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "stream_heartbeat_secs = 1").await;
    let (app, tb) = (&w.t.app, &w.b.1);
    let mut by_team = Sse::token(app, &w.a.1, "?teams=alpha,gamma").await;
    let mut by_type = Sse::token(app, &w.a.1, "?types=implement,test").await;
    post(app, tb, "beta", "beta note").await;
    add(
        app,
        tb,
        "beta",
        json!({ "title": "b", "type": "implement" }),
    )
    .await;
    post(app, tb, "alpha", "alpha note").await;
    add(app, tb, "alpha", json!({ "title": "a", "type": "review" })).await;

    let e = by_team.event().await;
    assert_eq!(
        (e.event.as_str(), &e.data["team"]),
        ("post", &json!("alpha"))
    );
    let e = by_team.event().await;
    assert_eq!(
        (e.event.as_str(), &e.data["type"]),
        ("task.add", &json!("review"))
    );
    by_team.none_within(Duration::from_millis(500)).await;

    let e = by_type.event().await;
    assert_eq!(e.data["team"], "beta");
    assert_eq!(e.data["type"], "implement");
    by_type.none_within(Duration::from_millis(500)).await;

    // A heartbeat carries the cursor past filtered-out rows.
    let last = head(&w.t.db).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while by_type.last_id != Some(last) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{:?}",
            by_type.last_id
        );
        by_type.none_within(Duration::from_millis(300)).await;
    }
    for bad in ["?teams=a%2Fb", "?types=nope", "?cursor=x", "?mine=1"] {
        let r = Sse::open(app, &bearer(&w.a.1), bad).await.err().unwrap();
        assert_eq!(r.status, 422, "{bad}");
    }
}

#[tokio::test]
async fn every_board_write_and_a_lease_expiry_seen_by_a_read_are_changes_without_text() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let (app, db, ta, tb) = (&w.t.app, &w.t.db, &w.a.1, &w.b.1);
    let mut s = Sse::token(app, ta, "").await;
    let secret = "HIDDEN-TEXT-7d1";
    post(app, tb, "work", &format!("note {secret}")).await;
    let n = add(
        app,
        tb,
        "work",
        json!({ "title": format!("title {secret}"), "body": format!("body {secret}"), "review": true, "type": "test" }),
    )
    .await;
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/work/tasks/{n}/claim"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let epoch = r.json()["leaseEpoch"].as_i64().unwrap();
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/work/tasks/{n}/attempt"),
        Some(json!({ "leaseEpoch": epoch, "model": "m", "product": "p", "started": true })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/work/tasks/{n}/submit"),
        Some(json!({ "leaseEpoch": epoch, "result": { "summary": format!("did {secret}") } })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/work/tasks/{n}/approve"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // A lease that ran out, revealed by B's read.
    let m = add(app, tb, "work", json!({ "title": "x" })).await;
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/work/tasks/{m}/claim"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(m)
        .execute(&db.pool)
        .await
        .unwrap();
    let r = call(app, tb, "GET", "/v1/teams/work/tasks", None).await;
    assert_eq!(r.status, 200);

    let mut kinds = Vec::new();
    let mut raw = Vec::new();
    while kinds.len() < 9 {
        let e = s.event().await;
        raw.push(e.data.to_string());
        kinds.push((e.event.clone(), e.data["state"].clone()));
    }
    let want = [
        ("post", Value::Null),
        ("task.add", json!("open")),
        ("task.claim", json!("claimed")),
        ("attempt", Value::Null),
        ("task.submit", json!("review")),
        ("task.approve", json!("done")),
        ("task.add", json!("open")),
        ("task.claim", json!("claimed")),
        ("task.expired", json!("open")),
    ];
    let want: Vec<(String, Value)> = want
        .iter()
        .map(|(k, s)| (k.to_string(), s.clone()))
        .collect();
    assert_eq!(kinds, want);
    for r in &raw {
        assert!(!r.contains(secret), "{r}");
        assert!(!r.contains("did ") && !r.contains("title"), "{r}");
    }
    let stored: Vec<String> =
        sqlx::query_scalar(&db.s("SELECT row_to_json(c)::text FROM @@.change_log c"))
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert!(stored.iter().all(|r| !r.contains(secret)), "{stored:?}");
}

#[tokio::test]
async fn a_listener_reconnect_loses_nothing() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let (app, db) = (&w.t.app, &w.t.db);
    let mut s = Sse::token(app, &w.a.1, "").await;
    post(app, &w.b.1, "alpha", "before").await;
    let first = s.event().await.id.unwrap();

    let channel = db.changes.channel.clone();
    let mut killed = false;
    for _ in 0..50 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
             WHERE application_name = 'barycenter-listen' AND query LIKE '%' || $1 || '%'",
        )
        .bind(&channel)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if n > 0 {
            killed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(killed, "the listener backend was not found");
    // Written while the listener is down or reconnecting.
    post(app, &w.b.1, "alpha", "during").await;
    post(app, &w.b.1, "alpha", "during 2").await;
    assert_eq!(s.event().await.id, Some(first + 1));
    assert_eq!(s.event().await.id, Some(first + 2));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while db
        .changes
        .connects
        .load(std::sync::atomic::Ordering::SeqCst)
        < 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the listener did not reconnect"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    post(app, &w.b.1, "alpha", "after").await;
    assert_eq!(s.event().await.id, Some(first + 3));
}

#[tokio::test]
async fn a_revoked_token_a_suspended_account_or_shutdown_ends_the_stream() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "stream_recheck_secs = 1").await;
    let (app, db) = (&w.t.app, &w.t.db);
    let mut s = Sse::token(app, &w.a.1, "").await;
    let mut other = Sse::token(app, &w.b.1, "").await;
    sqlx::query(&db.s(
        "UPDATE @@.access_tokens SET revoked_at = now() WHERE runner_uid IN (SELECT uid FROM @@.runners WHERE account_uid = $1)",
    ))
    .bind(w.a.0.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(
        s.ends_within(Duration::from_secs(5)).await,
        "revoked: still open"
    );
    sqlx::query(
        &db.s("UPDATE @@.accounts SET suspended_until = now() + interval '1 hour' WHERE uid = $1"),
    )
    .bind(w.b.0.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(
        other.ends_within(Duration::from_secs(5)).await,
        "suspended: still open"
    );

    // Shutdown (draining) ends open streams; the request timeout layer does not.
    let c = account(db, "carol", false).await;
    let (_, tc) = runner(db, &c, "studio").await;
    let ready = Arc::new(Readiness::new(true));
    let short = router_with(
        AppState {
            db: db.clone(),
            ready: ready.clone(),
        },
        Limits {
            request_timeout: Duration::from_secs(1),
            body_limit: 64 * 1024,
        },
        SignIn::from_config(&w.t.cfg).unwrap(),
    );
    let mut s = Sse::token(&short, &tc, "").await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    post(&short, &tc, "alpha", "after the request timeout").await;
    assert_eq!(s.event().await.event, "post");
    ready.start_draining();
    assert!(
        s.ends_within(Duration::from_secs(3)).await,
        "draining: still open"
    );
}

#[tokio::test]
async fn stream_caps_per_account_and_per_server() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "stream_max_per_account = 2\nstream_max_total = 3").await;
    let app = &w.t.app;
    let s1 = Sse::token(app, &w.a.1, "").await;
    let _s2 = Sse::token(app, &w.a.1, "").await;
    let r = Sse::open(app, &bearer(&w.a.1), "").await.err().unwrap();
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.json()["error"], "rate_limited");
    let _s3 = Sse::token(app, &w.b.1, "").await;
    let r = Sse::open(app, &bearer(&w.b.1), "").await.err().unwrap();
    assert_eq!(r.status, 503, "{}", r.body);
    assert!(r.headers.contains_key("retry-after"));
    drop(s1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while w.t.db.changes.open_streams() > 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the slot was not given back"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _again = Sse::token(app, &w.a.1, "").await;
    // No credentials: 401 as everywhere on /v1.
    let r = Sse::open(app, &[], "").await.err().unwrap();
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn a_browser_session_can_follow_the_stream() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let cookie = session(&w.t.db, &w.a.0, "test-browser").await;
    let mut s = match Sse::open(&w.t.app, &[("cookie", cookie)], "").await {
        Ok(s) => s,
        Err(r) => panic!("{} {}", r.status, r.body),
    };
    post(&w.t.app, &w.b.1, "alpha", "hello").await;
    assert_eq!(s.event().await.event, "post");
}

#[tokio::test]
async fn the_changes_of_one_transaction_keep_their_order_and_a_backlog_of_600_reaches_the_client() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "").await;
    let (app, db) = (&w.t.app, &w.t.db);
    let start = head(db).await;
    let list: Vec<NewChange> = (0..600)
        .map(|n| NewChange {
            team: format!("t{}", n % 7),
            kind: "post".into(),
            post: Some(n),
            ..Default::default()
        })
        .collect();
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "many").await.unwrap();
    changes::record(db, &mut tx, &ctx, Some(w.a.0.uid), &list)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let p = changes::page(db, start, 500, &Filter::default())
        .await
        .unwrap();
    let got: Vec<(i64, Option<i64>)> = p.changes.iter().map(|c| (c.id, c.post)).collect();
    let want: Vec<(i64, Option<i64>)> = (0..500).map(|n| (start + 1 + n, Some(n))).collect();
    assert_eq!(got, want);
    assert!(p.more);
    // A resume over 600 rows (more than the client buffer) does not disconnect a reader.
    let mut s = Sse::token(app, &w.a.1, &format!("?cursor={start}")).await;
    for n in 0..600 {
        let e = s.event().await;
        assert_eq!(e.id, Some(start + 1 + n));
        assert_eq!(e.data["post"], n);
    }
}

#[tokio::test]
async fn a_page_and_a_cleanup_never_interleave() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "change_retention_count = 2").await;
    let (app, db) = (&w.t.app, &w.t.db);
    for i in 0..5 {
        post(app, &w.b.1, "alpha", &format!("p{i}")).await;
    }
    let last = head(db).await;
    // The cleanup has removed rows but not committed: a page reads the old snapshot whole.
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "cleanup").await.unwrap();
    let (n, done) = changes::cleanup_step(db, &mut tx, ctx.now, 2)
        .await
        .unwrap();
    assert_eq!((n, done), (2, false), "a bounded batch");
    let (n, done) = changes::cleanup_step(db, &mut tx, ctx.now, 2)
        .await
        .unwrap();
    assert_eq!((n, done), (1, true));
    let p = changes::page(db, last - 5, 100, &Filter::default())
        .await
        .unwrap();
    assert!(!p.reset);
    assert_eq!(p.changes.len(), 5);
    tx.commit().await.unwrap();
    // After the commit: the removed rows and the moved window are seen together.
    let p = changes::page(db, last - 5, 100, &Filter::default())
        .await
        .unwrap();
    assert!(p.reset, "{p:?}");
    let p = changes::page(db, last - 2, 100, &Filter::default())
        .await
        .unwrap();
    assert!(!p.reset);
    assert_eq!(p.changes.len(), 2);
}

#[tokio::test]
async fn an_idle_transaction_holding_the_counter_is_ended_and_writers_go_on() {
    let Some(url) = pg_url() else { return };
    let w = two(
        &url,
        "idle_in_transaction_timeout_secs = 1\nlock_timeout_secs = 8",
    )
    .await;
    let (app, db) = (&w.t.app, &w.t.db);
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "stuck").await.unwrap();
    let one = vec![NewChange {
        team: "x".into(),
        kind: "post".into(),
        ..Default::default()
    }];
    changes::record(db, &mut tx, &ctx, Some(w.a.0.uid), &one)
        .await
        .unwrap();
    // The transaction now sits idle with the head row locked.
    let t = std::time::Instant::now();
    post(app, &w.b.1, "alpha", "goes through").await;
    let waited = t.elapsed();
    assert!(waited >= Duration::from_millis(700), "{waited:?}");
    assert!(waited < Duration::from_secs(6), "{waited:?}");
    assert!(tx.commit().await.is_err(), "the idle transaction was ended");
    drop(c);
    post(app, &w.b.1, "alpha", "and again").await;
}

#[tokio::test]
async fn an_ended_browser_session_ends_its_stream_and_the_checks_do_not_keep_it_alive() {
    let Some(url) = pg_url() else { return };
    let w = two(&url, "stream_recheck_secs = 1").await;
    let db = &w.t.db;
    let cookie = session(db, &w.a.0, "test-browser").await;
    let mut s = match Sse::open(&w.t.app, &[("cookie", cookie)], "").await {
        Ok(s) => s,
        Err(r) => panic!("{} {}", r.status, r.body),
    };
    sqlx::query(&db.s(
        "UPDATE @@.sessions SET last_seen_at = clock_timestamp() - interval '10 minutes' WHERE account_uid = $1",
    ))
    .bind(w.a.0.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let fresh: bool = sqlx::query_scalar(&db.s(
        "SELECT bool_or(last_seen_at > clock_timestamp() - interval '5 minutes') FROM @@.sessions WHERE account_uid = $1",
    ))
    .bind(w.a.0.uid)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!fresh, "the stream's checks refreshed the session");
    s.none_within(Duration::from_millis(100)).await;
    sqlx::query(
        &db.s("UPDATE @@.sessions SET expires_at = clock_timestamp() WHERE account_uid = $1"),
    )
    .bind(w.a.0.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(
        s.ends_within(Duration::from_secs(5)).await,
        "ended session: still open"
    );
}

/// One fresh schema (so a fresh hub whose head is unknown): a stream opens from 0 and a
/// change commits `delay` later, before or after the hub's first read of the head. True when
/// the change reaches the stream within 3 s.
async fn first_change_on_a_fresh_hub(url: &str, delay: Duration) -> bool {
    let t = setup_open(url, "bc_m1f_first", "pool_min = 0").await;
    let a = account(&t.db, "alice", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    // Opened beforehand so the commit itself is quick.
    let mut w = sqlx::PgConnection::connect(url).await.unwrap();
    let mut s = Sse::token(&t.app, &tok, "?cursor=0").await;
    tokio::time::sleep(delay).await;
    let mut c = w.begin().await.unwrap();
    let ctx = Ctx::read(&mut c, "first-change").await.unwrap();
    let change = NewChange {
        team: "alpha".into(),
        kind: "task.add".into(),
        task: Some(1),
        task_type: Some("implement".into()),
        state: Some("open".into()),
        ..Default::default()
    };
    changes::record(&t.db, &mut c, &ctx, Some(a.uid), &[change])
        .await
        .unwrap();
    c.commit().await.unwrap();
    w.close().await.unwrap();
    // Shorter than the hub's poll on purpose: the poll reads forward from the hub's head, so
    // a row the hub skipped would never come from it anyway.
    matches!(s.next(Duration::from_secs(3)).await, Next::Event(e) if e.event == "task.add")
}

/// Each trial runs on a runtime of its own. A server's hub tasks (listener and poll) hold its
/// `Db` for as long as their runtime lives, so on one shared runtime the pools and listener
/// connections of all 20 trials stayed open until the test ended (about 100 connections, the
/// whole of a default PostgreSQL server). Dropping a trial's runtime ends its tasks and closes
/// its connections, so only the four running trials hold any.
#[test]
fn a_change_committed_while_the_hub_reads_its_first_head_still_reaches_the_stream() {
    let Some(url) = pg_url() else { return };
    let mut lost = Vec::new();
    // Four at a time: the shared database serves other tests too.
    for batch in 0..5u64 {
        let mut trials = Vec::new();
        for k in 0..4u64 {
            let url = url.clone();
            let delay = Duration::from_micros(((batch * 4 + k) % 8) * 500);
            trials.push(std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                let got = rt.block_on(first_change_on_a_fresh_hub(&url, delay));
                drop(rt);
                (delay, got)
            }));
        }
        for t in trials {
            let (delay, got) = t.join().unwrap();
            if !got {
                lost.push(delay);
            }
        }
    }
    assert!(
        lost.is_empty(),
        "{} of 20 streams never got the change (commit delays {lost:?})",
        lost.len()
    );
}
