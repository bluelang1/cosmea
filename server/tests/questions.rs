//! Against a real PostgreSQL: a worker asks a question about its task (fenced, the
//! task blocked with its lease kept), a decider or the supervision holder answers, the asking
//! runner withdraws, a question closes when its attempt ends, the sweeper expires a question
//! nobody answered (the task released, not counted as a failure), `waiting=me`, and the MCP
//! tools. Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;

const LEGACY: &str = "2025-11-25";

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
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

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks/{seq}/{op}"),
        Some(body),
    )
    .await
}

async fn claim(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

async fn ask(app: &Router, tok: &str, team: &str, seq: i64, body: Value) -> Res {
    op(app, tok, team, seq, "questions", body).await
}

/// Ask and return the question id.
async fn asked(app: &Router, tok: &str, team: &str, seq: i64, epoch: i64) -> i64 {
    let r = ask(
        app,
        tok,
        team,
        seq,
        json!({ "leaseEpoch": epoch, "text": "Which config file should the change go into?" }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["question"]["id"].as_i64().unwrap()
}

async fn answer(app: &Router, tok: &str, team: &str, seq: i64, q: i64, body: Value) -> Res {
    op(app, tok, team, seq, &format!("questions/{q}/answer"), body).await
}

async fn show(app: &Router, tok: &str, team: &str, seq: i64) -> Value {
    let r = call(
        app,
        tok,
        "GET",
        &format!("/v1/teams/{team}/tasks/{seq}"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["task"].clone()
}

async fn questions(app: &Router, tok: &str, team: &str, seq: i64) -> Vec<Value> {
    let r = call(
        app,
        tok,
        "GET",
        &format!("/v1/teams/{team}/tasks/{seq}/questions"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["questions"].as_array().unwrap().clone()
}

async fn waiting(app: &Router, tok: &str) -> Value {
    let r = call(app, tok, "GET", "/v1/questions?waiting=me", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains("@example.com"), "{}", r.body);
    r.json()
}

fn ids(v: &Value) -> Vec<i64> {
    v["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["id"].as_i64().unwrap())
        .collect()
}

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

/// The change rows of a task: (kind, state, payload).
async fn change_rows(db: &Db, team: &str, seq: i64) -> Vec<(String, Option<String>, Value)> {
    sqlx::query_as(&db.s(
        "SELECT kind, state, payload FROM @@.change_log WHERE team = $1 AND task_seq = $2 ORDER BY id",
    ))
    .bind(team)
    .bind(seq)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

fn kinds(rows: &[(String, Option<String>, Value)]) -> Vec<&str> {
    rows.iter().map(|r| r.0.as_str()).collect()
}

/// (state, close reason) of a question.
async fn q_row(db: &Db, id: i64) -> (String, Option<String>) {
    sqlx::query_as(&db.s("SELECT state, close_reason FROM @@.task_questions WHERE id = $1"))
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Make the question's timeout pass (server tables only).
async fn overdue(db: &Db, id: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.task_questions SET asked_at = clock_timestamp() - interval '61 minutes',
           timeout_at = clock_timestamp() - interval '1 minute' WHERE id = $1",
    ))
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// Age the open attempt's heartbeat and every runner's signs of life (as the fencing tests do).
async fn age(db: &Db, team: &str, seq: i64, heartbeat_secs: i64, presence_secs: Option<i64>) {
    sqlx::query(&db.s(
        "UPDATE @@.task_attempts SET last_heartbeat_at = clock_timestamp() - make_interval(secs => $3)
         WHERE ended_at IS NULL AND task_uid = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)",
    ))
    .bind(team)
    .bind(seq)
    .bind(heartbeat_secs as f64)
    .execute(&db.pool)
    .await
    .unwrap();
    if let Some(p) = presence_secs {
        for sql in [
            "UPDATE @@.runner_presence SET last_seen_at = clock_timestamp() - make_interval(secs => $1)",
            "UPDATE @@.runners SET last_seen_at = clock_timestamp() - make_interval(secs => $1)",
        ] {
            sqlx::query(&db.s(sql))
                .bind(p as f64)
                .execute(&db.pool)
                .await
                .unwrap();
        }
    }
}

/// (outcome, end_reason) of the attempt with this epoch.
async fn attempt_end(
    db: &Db,
    team: &str,
    seq: i64,
    epoch: i64,
) -> (Option<String>, Option<String>) {
    sqlx::query_as(&db.s(
        "SELECT a.outcome, a.end_reason FROM @@.task_attempts a JOIN @@.task_meta m ON m.task_uid = a.task_uid
         WHERE m.team = $1 AND m.seq = $2 AND a.lease_epoch = $3",
    ))
    .bind(team)
    .bind(seq)
    .bind(epoch)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn tool(app: &Router, tok: &str, name: &str, args: Value) -> Value {
    let h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", LEGACY.into()),
    ];
    let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": name, "arguments": args } });
    let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
    assert_eq!(r.status, 200, "{name}: {}", r.body);
    r.json()["result"].clone()
}

/// alice issues, bob works, carol and dave are other leads.
struct Four {
    alice: (Account, String),
    bob: (Account, String),
    carol: (Account, String),
    dave: (Account, String),
}

async fn four(t: &T) -> Four {
    let mut out = Vec::new();
    for (nick, host) in [
        ("alice", "laptop"),
        ("bob", "desktop"),
        ("carol", "studio"),
        ("dave", "attic"),
    ] {
        let a = account(&t.db, nick, false).await;
        let (_, tok) = runner(&t.db, &a, host).await;
        out.push((a, tok));
    }
    let mut it = out.into_iter();
    Four {
        alice: it.next().unwrap(),
        bob: it.next().unwrap(),
        carol: it.next().unwrap(),
        dave: it.next().unwrap(),
    }
}

async fn setup_q(url: &str) -> T {
    setup_open_with(url, "bc_m3d", "", |cfg| cfg.rescue_after_secs = 30).await
}

// ── 1. Ask and answer ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_worker_asks_the_task_blocks_and_the_issuer_answers_once() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "ask";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = ask(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "text": "Which config file should the change go into?", "timeoutSecs": 600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let v = r.json();
    let q = v["question"]["id"].as_i64().unwrap();
    assert_eq!(v["question"]["state"], "open");
    assert_eq!(v["question"]["askedBy"]["name"], "bob");
    assert_eq!(v["question"]["question"]["kind"], "question");
    assert_eq!(v["task"]["state"], "blocked");
    assert_eq!(v["task"]["question"]["id"], q);
    assert!(v["task"]["question"]["timeoutAt"].is_string());
    assert!(v["task"]["times"]["questionAskedAt"].is_string());
    // The task view shows the open question; the lease is kept (the store still holds it).
    let task = show(app, ta, tm, n).await;
    assert_eq!(task["state"], "blocked");
    assert_eq!(task["question"]["id"], q);
    // The issuer answers (a token: an agent).
    let r = answer(app, ta, tm, n, q, json!({ "text": "Use the server one." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["question"]["state"], "answered");
    assert_eq!(v["question"]["answeredBy"]["name"], "alice");
    assert_eq!(v["question"]["answeredBy"]["kind"], "agent");
    assert_eq!(v["question"]["answer"]["kind"], "decision");
    assert!(!r.body.contains("@example.com"), "{}", r.body);
    // Not unblocked by the answer: the runner unblocks when it delivered it.
    assert_eq!(v["task"]["state"], "blocked");
    assert!(v["task"]["question"].is_null());
    assert!(v["task"]["times"]["questionAnsweredAt"].is_string());
    // Answering twice is refused.
    let r = answer(app, ta, tm, n, q, json!({ "text": "Again." })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // The task's questions show both posts.
    let list = questions(app, tb, tm, n).await;
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0]["question"]["text"],
        "Which config file should the change go into?"
    );
    assert_eq!(list[0]["answer"]["text"], "Use the server one.");
    // The runner unblocks (fenced) and carries on; the question stays answered.
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(q_row(&t.db, q).await.0, "answered");
    // Change rows carry ids only, never text.
    let rows = change_rows(&t.db, tm, n).await;
    let k = kinds(&rows);
    assert!(k.contains(&"question.asked"), "{k:?}");
    assert!(k.contains(&"question.answered"), "{k:?}");
    for (_, _, p) in &rows {
        let s = p.to_string();
        assert!(
            !s.contains("config file") && !s.contains("server one"),
            "{s}"
        );
    }
    let row = rows.iter().find(|r| r.0 == "question.asked").unwrap();
    assert_eq!(row.2["question"], q);
    assert_eq!(row.1.as_deref(), Some("blocked"));
    let ans = rows.iter().find(|r| r.0 == "question.answered").unwrap();
    assert_eq!(ans.2["answeredBy"], f.alice.0.uid.to_string());
    // A second question after the first was answered is fine.
    let q2 = asked(app, tb, tm, n, e).await;
    assert!(q2 > q);
}

#[tokio::test]
async fn asking_is_fenced_and_one_question_is_open_at_a_time() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let (_, tb2) = runner(&t.db, &f.bob.0, "spare").await;
    let tm = "fence";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let text = "Is the old endpoint still used?";
    // Not claimed: no lease to ask under.
    let r = ask(app, tb, tm, n, json!({ "leaseEpoch": 1, "text": text })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let e = claim(app, tb, tm, n).await;
    for body in [
        json!({ "text": text }),
        json!({ "leaseEpoch": e + 1, "text": text }),
    ] {
        let r = ask(app, tb, tm, n, body).await;
        assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    }
    // Another runner of the same account is not the worker.
    let r = ask(app, &tb2, tm, n, json!({ "leaseEpoch": e, "text": text })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    // Another account, and a browser session, are refused.
    let r = ask(app, ta, tm, n, json!({ "leaseEpoch": e, "text": text })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let cookie = session(&t.db, &f.bob.0, "test-browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/questions"),
        &session_headers(&cookie),
        Some(json!({ "leaseEpoch": e, "text": text }).to_string()),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // Empty text, an out-of-range timeout and unknown fields are refused.
    for body in [
        json!({ "leaseEpoch": e, "text": " " }),
        json!({ "leaseEpoch": e, "text": text, "timeoutSecs": 5 }),
        json!({ "leaseEpoch": e, "text": text, "extra": 1 }),
    ] {
        let r = ask(app, tb, tm, n, body).await;
        assert_eq!(r.status, 422, "{}", r.body);
    }
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.task_questions").await,
        0
    );
    let q = asked(app, tb, tm, n, e).await;
    // A second open question is refused.
    let r = ask(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "text": "And another?" }),
    )
    .await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains(&q.to_string()));
    // The default timeout is 60 minutes.
    let mins: f64 = sqlx::query_scalar(&t.db.s(
        "SELECT extract(epoch FROM timeout_at - asked_at)::float8 / 60 FROM @@.task_questions WHERE id = $1",
    ))
    .bind(q)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(mins, 60.0);
}

// ── 2. Who answers ────────────────────────────────────────────────────────

#[tokio::test]
async fn only_the_decider_answers_and_the_worker_only_when_it_is_the_issuer() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "who";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    // A plain member (not the decider) and the worker are refused; nothing changes.
    for tok in [tc, tb] {
        let r = answer(app, tok, tm, n, q, json!({ "text": "Guess." })).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    // An unknown question, and a question of another task, are not found.
    let other = add(app, ta, tm, json!({ "title": "two" })).await;
    let r = answer(app, ta, tm, other, q, json!({ "text": "x" })).await;
    assert_eq!(r.status, 404, "{}", r.body);
    let r = answer(app, ta, tm, n, q + 1000, json!({ "text": "x" })).await;
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(q_row(&t.db, q).await.0, "open");
    // The issuer answers from a browser session: a person.
    let cookie = session(&t.db, &f.alice.0, "test-browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/questions/{q}/answer"),
        &session_headers(&cookie),
        Some(json!({ "text": "The new one." }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["question"]["answeredBy"]["kind"], "person");
    // A requester working its own task may clarify it: bob issues and works.
    let own = add(app, tb, tm, json!({ "title": "mine" })).await;
    let e2 = claim(app, tb, tm, own).await;
    let q2 = asked(app, tb, tm, own, e2).await;
    let r = answer(app, tc, tm, own, q2, json!({ "text": "x" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // Not from its runner's token (the runner that asked), but from its person's session.
    let r = answer(app, tb, tm, own, q2, json!({ "text": "x" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let bob_cookie = session(&t.db, &f.bob.0, "test-browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{own}/questions/{q2}/answer"),
        &session_headers(&bob_cookie),
        Some(json!({ "text": "I meant the new one." }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A named lead decides: it answers, the issuer (not the decider, not the worker) does not.
    let led = add(
        app,
        ta,
        tm,
        json!({ "title": "led", "decider": format!("lead:{}", f.dave.0.uid) }),
    )
    .await;
    let e3 = claim(app, tb, tm, led).await;
    let q3 = asked(app, tb, tm, led, e3).await;
    let r = answer(app, ta, tm, led, q3, json!({ "text": "x" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = answer(app, &f.dave.1, tm, led, q3, json!({ "text": "Yes." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn another_runner_of_the_issuer_answers_through_mcp_but_not_on_the_plain_api() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, tb) = (&t.app, &f.bob.1);
    let tm = "sibling";
    // bob issues the task and works on it himself.
    let n = add(app, tb, tm, json!({ "title": "mine" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    let args = json!({ "team": tm, "seq": n, "question": q, "text": "The new one." });
    // The runner that asked is refused through MCP too.
    let r = tool(app, tb, "question_answer", args.clone()).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("forbidden"), "{r}");
    // His other runner: refused on /v1, accepted through /mcp; each list agrees.
    let (_, tb2) = runner(&t.db, &f.bob.0, "phone").await;
    assert!(ids(&waiting(app, &tb2).await).is_empty());
    let r = answer(app, &tb2, tm, n, q, json!({ "text": "x" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    assert_eq!(q_row(&t.db, q).await.0, "open");
    let r = tool(app, &tb2, "question_list", json!({ "waiting": "me" })).await;
    assert_eq!(
        r["structuredContent"]["facts"]["questions"][0]["id"], q,
        "{r}"
    );
    let r = tool(app, &tb2, "question_answer", args).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(q_row(&t.db, q).await.0, "answered");
}

#[tokio::test]
async fn under_a_supervision_lease_only_the_holder_answers() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "sup";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "one", "decider": "any_lead" }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    let r = op(app, tc, tm, n, "supervise", json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let se = r.json()["supervisorEpoch"].as_i64().unwrap();
    // Everybody else, the issuer included, is refused while carol holds it.
    for tok in [td, ta] {
        let r = answer(app, tok, tm, n, q, json!({ "text": "x" })).await;
        assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
        assert!(!r.body.contains("@example.com"));
    }
    // waiting=me follows the lease.
    assert_eq!(ids(&waiting(app, tc).await), vec![q]);
    assert!(ids(&waiting(app, td).await).is_empty());
    // A stale supervisorEpoch is refused; the holder answers with its epoch.
    let r = answer(
        app,
        tc,
        tm,
        n,
        q,
        json!({ "text": "x", "supervisorEpoch": se + 1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    let r = answer(
        app,
        tc,
        tm,
        n,
        q,
        json!({ "text": "Go ahead.", "supervisorEpoch": se }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Answering is lead activity (as supervision defines it).
    let fresh: bool = sqlx::query_scalar(&t.db.s(
        "SELECT last_lead_activity_at > clock_timestamp() - interval '1 minute' FROM @@.accounts WHERE uid = $1",
    ))
    .bind(f.carol.0.uid)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert!(fresh);
}

// ── 3. Closing: withdraw, attempt end, timeout ────────────────────────────

#[tokio::test]
async fn the_attempt_ending_or_a_withdraw_closes_the_question() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "close";
    // Withdraw: only the asking runner with its epoch; the task is claimed again.
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    let path = format!("questions/{q}/withdraw");
    let r = op(app, tb, tm, n, &path, json!({ "leaseEpoch": e + 1 })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(app, ta, tm, n, &path, json!({ "leaseEpoch": e })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(app, tb, tm, n, &path, json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "claimed");
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("withdrawn".into()))
    );
    let r = answer(app, ta, tm, n, q, json!({ "text": "late" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // A release ends the attempt: its question closes in the same request.
    let q = asked(app, tb, tm, n, e).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "release",
        json!({ "leaseEpoch": e, "reason": "runner stopping" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("attempt_ended".into()))
    );
    // A plain unblock (the runner gave up waiting) closes it too.
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("unblocked".into()))
    );
    // The decider's force-release closes it.
    let q = asked(app, tb, tm, n, e).await;
    let r = op(
        app,
        ta,
        tm,
        n,
        "force-release",
        json!({ "reason": "taking over" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("attempt_ended".into()))
    );
    // The lease running out closes it (the sweeper's expiry, as a reader).
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(n)
        .execute(&t.db.pool)
        .await
        .unwrap();
    barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("attempt_ended".into()))
    );
    let rows = change_rows(&t.db, tm, n).await;
    let withdrawn: Vec<&Value> = rows
        .iter()
        .filter(|r| r.0 == "question.withdrawn")
        .map(|r| &r.2)
        .collect();
    assert_eq!(withdrawn.len(), 5, "{rows:?}");
    assert!(show(app, ta, tm, n).await["question"].is_null());
}

#[tokio::test]
async fn a_question_nobody_answers_times_out_and_the_task_is_released_without_a_failure() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "timeout";
    let n = add(app, ta, tm, json!({ "title": "one", "maxAttempts": 1 })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    // Not yet due: the sweeper leaves it.
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.questions_expired, 0, "{s:?}");
    overdue(&t.db, q).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.questions_expired, 1, "{s:?}");
    assert_eq!(
        q_row(&t.db, q).await,
        ("expired".into(), Some("timed_out".into()))
    );
    let task = show(app, ta, tm, n).await;
    assert_eq!(task["state"], "open", "{task}");
    assert_eq!(task["failuresSinceReset"], 0);
    assert!(task["discarded"].is_null());
    assert_eq!(
        attempt_end(&t.db, tm, n, e).await,
        (Some("expired".into()), Some("question_timed_out".into()))
    );
    // The thread names the question.
    let r = call(app, ta, "GET", &format!("/v1/teams/{tm}/posts"), None).await;
    let posts = r.json()["posts"].as_array().unwrap().clone();
    let note = posts
        .iter()
        .find(|p| p["kind"] == "note" && p["task"] == n)
        .unwrap_or_else(|| panic!("{posts:?}"));
    assert!(
        note["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Question {q}")),
        "{note}"
    );
    let rows = change_rows(&t.db, tm, n).await;
    let k = kinds(&rows);
    assert!(k.contains(&"question.expired"), "{k:?}");
    let ended = rows
        .iter()
        .find(|r| r.0 == "task.expired" && r.2["reason"] == "question_timed_out");
    assert!(ended.is_some(), "{rows:?}");
    // The worker's next write is fenced off; another runner may claim the task (it is not
    // discarded even with maxAttempts 1).
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    claim(app, tb, tm, n).await;
}

// ── 4. The sweeper and a waiting runner ───────────────────────────────────

#[tokio::test]
async fn a_live_runner_waiting_on_a_question_is_not_rescued_but_a_dead_one_is() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "wait";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    // The runner's presence is old, but it ticks the blocked task: no rescue.
    age(&t.db, tm, n, 60, Some(60)).await;
    let r = call(
        app,
        tb,
        "POST",
        "/v1/leases/tick",
        Some(
            json!({ "alive": [f.bob.0.uid.to_string()], "leaseMs": 600000,
                     "tasks": [{ "team": tm, "seq": n, "leaseEpoch": e }] }),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 1, "{}", r.body);
    age(&t.db, tm, n, 0, Some(60)).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 0, "{s:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "blocked");
    assert_eq!(q_row(&t.db, q).await.0, "open");
    // Answered, then the runner dies before it delivers: the rescue opens the task again.
    let r = answer(app, ta, tm, n, q, json!({ "text": "Yes." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    age(&t.db, tm, n, 60, Some(60)).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "open");
    assert_eq!(q_row(&t.db, q).await.0, "answered");
    // A dead runner's open question closes with the rescue.
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    age(&t.db, tm, n, 60, Some(60)).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("attempt_ended".into()))
    );
}

// ── 5. waiting=me ─────────────────────────────────────────────────────────

#[tokio::test]
async fn waiting_for_me_lists_only_what_the_caller_may_answer() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let n1 = add(app, ta, "w1", json!({ "title": "one" })).await;
    let n2 = add(app, tc, "w2", json!({ "title": "two" })).await;
    let e1 = claim(app, tb, "w1", n1).await;
    let e2 = claim(app, tb, "w2", n2).await;
    let q1 = asked(app, tb, "w1", n1, e1).await;
    let q2 = asked(app, tb, "w2", n2, e2).await;
    assert_eq!(ids(&waiting(app, ta).await), vec![q1]);
    assert_eq!(ids(&waiting(app, tc).await), vec![q2]);
    // The worker and an unrelated lead see nothing.
    assert!(ids(&waiting(app, tb).await).is_empty());
    assert!(ids(&waiting(app, &f.dave.1).await).is_empty());
    // Paging.
    let n3 = add(app, ta, "w1", json!({ "title": "three" })).await;
    let e3 = claim(app, tb, "w1", n3).await;
    let q3 = asked(app, tb, "w1", n3, e3).await;
    let r = call(app, ta, "GET", "/v1/questions?waiting=me&limit=1", None).await;
    let v = r.json();
    assert_eq!(ids(&v), vec![q1]);
    let next = v["next"].as_i64().unwrap();
    let r = call(
        app,
        ta,
        "GET",
        &format!("/v1/questions?waiting=me&after={next}"),
        None,
    )
    .await;
    assert_eq!(ids(&r.json()), vec![q3]);
    // Answered questions leave the list; waiting=me is required.
    let r = answer(app, ta, "w1", n1, q1, json!({ "text": "ok" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(ids(&waiting(app, ta).await), vec![q3]);
    let r = call(app, ta, "GET", "/v1/questions", None).await;
    assert_eq!(r.status, 422, "{}", r.body);
}

// ── 6. MCP and the existing client's plain question post ──────────────────

#[tokio::test]
async fn lead_agents_list_and_answer_over_mcp_without_emails() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "mcp";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    let r = tool(app, ta, "question_list", json!({ "waiting": "me" })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["facts"]["questions"][0]["id"], q);
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("<board-data"), "{text}");
    assert!(!r.to_string().contains("@example.com"), "{r}");
    // Another lead is refused with the route's code; the decider answers.
    let r = tool(
        app,
        tc,
        "question_answer",
        json!({ "team": tm, "seq": n, "question": q, "text": "x" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("forbidden"), "{r}");
    let r = tool(
        app,
        ta,
        "question_answer",
        json!({ "team": tm, "seq": n, "question": q, "text": "Ship it." }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        r["structuredContent"]["facts"]["question"]["state"],
        "answered"
    );
    assert!(!r.to_string().contains("@example.com"), "{r}");
    let r = tool(
        app,
        ta,
        "question_answer",
        json!({ "team": tm, "seq": n, "question": q, "text": "Again." }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
}

#[tokio::test]
async fn a_plain_question_post_still_works_and_is_not_linked() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "plain";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    claim(app, tb, tm, n).await;
    // What the client's ask_question sends today.
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        Some(json!({ "kind": "question", "text": "Should I keep going?", "task": n })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.task_questions").await,
        0
    );
    assert_eq!(show(app, ta, tm, n).await["state"], "claimed");
}

// ── 7. Migration ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_12_database_migrates_to_13_with_no_questions() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3d_v12");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 12).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch)
         VALUES ('t-1', 'alpha', 1, 'implement', 'issuer', $1, 'agent', clock_timestamp(), 1)",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let row: (bool, bool) = sqlx::query_as(
        &mdb.s("SELECT question_asked_at IS NULL, question_answered_at IS NULL FROM @@.task_meta"),
    )
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (true, true));
    assert_eq!(
        count(&mdb, "SELECT count(*) FROM @@.task_questions").await,
        0
    );
    // An attempt to hang questions on.
    let attempt: i64 = sqlx::query_scalar(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, lease_epoch, task_type, claimed_at,
           tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
         VALUES ('t-1', 1, $1, 1, 'implement', clock_timestamp(), 0, 0, 0, 0) RETURNING id",
    ))
    .bind(a.uid)
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    let insert = |state: &str, extra: &str| {
        format!(
            "INSERT INTO @@.task_questions (task_uid, team, seq, attempt_id, lease_epoch, question_post_uid,
               question_post_seq, asked_by_account, asked_by_runner, asked_at, timeout_at, state {extra_cols})
             VALUES ('t-1', 'alpha', 1, {attempt}, 1, 'p-1', 1, '{a}', gen_random_uuid(), clock_timestamp(),
               clock_timestamp() + interval '1 hour', '{state}' {extra})",
            a = a.uid,
            extra_cols = if extra.is_empty() { "" } else { ", closed_at, close_reason" },
        )
    };
    sqlx::query(&mdb.s(&insert("open", "")))
        .execute(&mdb.pool)
        .await
        .unwrap();
    // One open question per task; states and their columns go together.
    for bad in [
        insert("open", ""),
        insert("answered", ""),
        insert("expired", ""),
        insert("withdrawn", ", NULL, 'withdrawn'"),
        insert("closed", ", clock_timestamp(), 'withdrawn'"),
    ] {
        let r = sqlx::query(&mdb.s(&bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    sqlx::query(&mdb.s(&insert("withdrawn", ", clock_timestamp(), 'withdrawn'")))
        .execute(&mdb.pool)
        .await
        .unwrap();
}

// ── 8. More cases ───────────────────────────────────────────────────────

async fn setup_orphan(url: &str) -> T {
    setup_open_with(url, "bc_m3d", "", |cfg| {
        cfg.rescue_after_secs = 30;
        cfg.orphan_after_secs = 60;
    })
    .await
}

async fn lead_seen(db: &Db, a: &Account, secs_ago: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.accounts SET last_lead_activity_at = clock_timestamp() - make_interval(secs => $2),
           created_at = least(created_at, clock_timestamp() - make_interval(secs => $2)) WHERE uid = $1",
    ))
    .bind(a.uid)
    .bind(secs_ago as f64)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn lead_fresh(db: &Db, a: &Account) -> bool {
    sqlx::query_scalar(&db.s(
        "SELECT last_lead_activity_at > clock_timestamp() - interval '1 minute' FROM @@.accounts WHERE uid = $1",
    ))
    .bind(a.uid)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn ask_again(app: &Router, tb: &str, tm: &str, n: i64, e: i64) -> i64 {
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    asked(app, tb, tm, n, e).await
}

fn released_reasons(rows: &[(String, Option<String>, Value)]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.0 == "task.supervision_released")
        .map(|r| r.2["reason"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn answers_through_the_orphan_fallback_preemption_and_a_void_lease() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "orphan";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // (c) The issuer is silent: another lead answers through the fallback; the history says
    // so (first-fallback mark and change row, audit entry).
    let q = asked(app, tb, tm, n, e).await;
    lead_seen(&t.db, &f.alice.0, 3600).await;
    let r = answer(app, tc, tm, n, q, json!({ "text": "Use the new one." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["orphanFallback"]["decision"], "answer");
    assert!(show(app, ta, tm, n).await["times"]["orphanFallbackAt"].is_string());
    assert!(kinds(&change_rows(&t.db, tm, n).await).contains(&"task.orphan_fallback"));
    let rows = audit(&t.db).await;
    let a = rows
        .iter()
        .find(|r| r.0 == "board.task.question.answer")
        .unwrap();
    assert_eq!(a.1["deciderFallback"], "issuer_silent");
    // (b) carol takes the supervision through the fallback; the returning issuer pre-empts it
    // by answering.
    let q = ask_again(app, tb, tm, n, e).await;
    lead_seen(&t.db, &f.alice.0, 3600).await;
    let r = op(app, tc, tm, n, "supervise", json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = answer(app, ta, tm, n, q, json!({ "text": "I am back." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        released_reasons(&change_rows(&t.db, tm, n).await),
        vec!["preempted"]
    );
    // (a) A fallback lease whose holder is no longer eligible (the issuer came back) is void:
    // the answer ends it (`not_eligible`) instead of being blocked by it.
    let q = ask_again(app, tb, tm, n, e).await;
    lead_seen(&t.db, &f.alice.0, 3600).await;
    let r = op(
        app,
        &f.dave.1,
        tm,
        n,
        "supervise",
        json!({ "action": "take" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    lead_seen(&t.db, &f.alice.0, 0).await;
    let r = answer(app, ta, tm, n, q, json!({ "text": "Still me." })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        released_reasons(&change_rows(&t.db, tm, n).await),
        vec!["preempted", "not_eligible"]
    );
}

#[tokio::test]
async fn a_refused_answer_counts_as_lead_activity_and_timeout_bounds() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "bounds";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let text = "How long may this take?";
    for secs in [59, 86401] {
        let r = ask(
            app,
            tb,
            tm,
            n,
            json!({ "leaseEpoch": e, "text": text, "timeoutSecs": secs }),
        )
        .await;
        assert_eq!(r.status, 422, "{secs}: {}", r.body);
    }
    for secs in [60, 86400] {
        let r = ask(
            app,
            tb,
            tm,
            n,
            json!({ "leaseEpoch": e, "text": text, "timeoutSecs": secs }),
        )
        .await;
        assert_eq!(r.status, 201, "{secs}: {}", r.body);
        let q = r.json()["question"]["id"].as_i64().unwrap();
        let r = op(
            app,
            tb,
            tm,
            n,
            &format!("questions/{q}/withdraw"),
            json!({ "leaseEpoch": e }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let q = asked(app, tb, tm, n, e).await;
    lead_seen(&t.db, &f.carol.0, 3600).await;
    let r = answer(app, tc, tm, n, q, json!({ "text": "x" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    assert!(lead_fresh(&t.db, &f.carol.0).await);
}

#[tokio::test]
async fn an_answer_after_the_lease_ran_out_is_refused_and_the_question_closed() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "late";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(n)
        .execute(&t.db.pool)
        .await
        .unwrap();
    let r = answer(app, ta, tm, n, q, json!({ "text": "late answer" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // The expiry and the closing were kept.
    assert_eq!(
        q_row(&t.db, q).await,
        ("withdrawn".into(), Some("attempt_ended".into()))
    );
    assert_eq!(
        attempt_end(&t.db, tm, n, e).await,
        (Some("expired".into()), Some("lease_ran_out".into()))
    );
    let rows = change_rows(&t.db, tm, n).await;
    assert!(!kinds(&rows).contains(&"question.answered"), "{rows:?}");
    assert!(kinds(&rows).contains(&"question.withdrawn"), "{rows:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "open");
}

#[tokio::test]
async fn reads_never_close_questions_the_sweeper_does_and_deleted_tasks_close() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "reads";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let q = asked(app, tb, tm, n, e).await;
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(n)
        .execute(&t.db.pool)
        .await
        .unwrap();
    // A read expires the lease but writes nothing about the question.
    let r = call(app, ta, "GET", &format!("/v1/teams/{tm}/tasks"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(q_row(&t.db, q).await.0, "open");
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.questions_closed, 1, "{s:?}");
    let actor: Option<uuid::Uuid> = sqlx::query_scalar(
        &t.db
            .s("SELECT actor_uid FROM @@.change_log WHERE kind = 'question.withdrawn'"),
    )
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(actor, None);
    // (d) A deleted task's open question closes.
    let n2 = add(app, ta, tm, json!({ "title": "two" })).await;
    let e2 = claim(app, tb, tm, n2).await;
    let q2 = asked(app, tb, tm, n2, e2).await;
    sqlx::query(&t.db.s("UPDATE @@.tasks SET deleted_at = 1 WHERE seq = $1"))
        .bind(n2)
        .execute(&t.db.pool)
        .await
        .unwrap();
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.questions_closed, 1, "{s:?}");
    assert_eq!(
        q_row(&t.db, q2).await,
        ("withdrawn".into(), Some("task_deleted".into()))
    );
}

/// The sweeper's closing pass takes each team's lock before its question rows (lock order of
/// every write) and closes each team in its own transaction: while another transaction holds
/// team `zed`, team `abc` is closed and `zed` waits; the change rows are the usual ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweepers_closing_pass_takes_the_team_lock_first_one_team_at_a_time() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let mut qs = Vec::new();
    for tm in ["abc", "zed"] {
        let n = add(app, ta, tm, json!({ "title": tm })).await;
        let e = claim(app, tb, tm, n).await;
        qs.push(asked(app, tb, tm, n, e).await);
        sqlx::query(&t.db.s(
            "UPDATE @@.tasks SET deleted_at = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)",
        ))
        .bind(tm)
        .bind(n)
        .execute(&t.db.pool)
        .await
        .unwrap();
    }
    let mut holder = t.db.pool.begin().await.unwrap();
    sqlx::query(
        &t.db
            .s("SELECT 1 FROM @@.teams WHERE team = 'zed' FOR UPDATE"),
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    let db = t.db.clone();
    let sweep = tokio::spawn(async move { barycenter::sweeper::sweep_once(&db).await });
    let mut abc_closed = false;
    for _ in 0..100 {
        if q_row(&t.db, qs[0]).await.0 == "withdrawn" {
            abc_closed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(abc_closed, "team abc is closed in its own transaction");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        q_row(&t.db, qs[1]).await.0,
        "open",
        "team zed waits for its lock"
    );
    assert!(!sweep.is_finished());
    holder.commit().await.unwrap();
    let s = sweep.await.unwrap().unwrap();
    assert_eq!(s.questions_closed, 2, "{s:?}");
    for q in &qs {
        assert_eq!(
            q_row(&t.db, *q).await,
            ("withdrawn".into(), Some("task_deleted".into()))
        );
    }
    let rows: Vec<(String, Option<uuid::Uuid>, Value)> = sqlx::query_as(&t.db.s(
        "SELECT team, actor_uid, payload FROM @@.change_log WHERE kind = 'question.withdrawn' ORDER BY id",
    ))
    .fetch_all(&t.db.pool)
    .await
    .unwrap();
    let got: Vec<(&str, Option<uuid::Uuid>, &Value, &Value)> = rows
        .iter()
        .map(|(team, actor, p)| (team.as_str(), *actor, &p["question"], &p["reason"]))
        .collect();
    let (q0, q1, why) = (json!(qs[0]), json!(qs[1]), json!("task_deleted"));
    assert_eq!(
        got,
        vec![("abc", None, &q0, &why), ("zed", None, &q1, &why)],
        "{rows:?}"
    );
}

#[tokio::test]
async fn an_unexpirable_question_does_not_block_others_and_asks_are_capped() {
    let Some(url) = pg_url() else { return };
    let t = setup_q(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    // The first overdue question's team is no longer homed here (it can never be expired):
    // it is closed as task_gone, and a later one still expires in the same sweep.
    let n1 = add(app, ta, "gone", json!({ "title": "one" })).await;
    let e1 = claim(app, tb, "gone", n1).await;
    let q1 = asked(app, tb, "gone", n1, e1).await;
    let n2 = add(app, ta, "kept", json!({ "title": "two" })).await;
    let e2 = claim(app, tb, "kept", n2).await;
    let q2 = asked(app, tb, "kept", n2, e2).await;
    overdue(&t.db, q1).await;
    overdue(&t.db, q2).await;
    sqlx::query(
        &t.db
            .s("UPDATE @@.teams SET home_host = 'elsewhere' WHERE team = 'gone'"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.questions_expired, 2, "{s:?}");
    assert_eq!(
        q_row(&t.db, q1).await,
        ("expired".into(), Some("task_gone".into()))
    );
    assert_eq!(
        q_row(&t.db, q2).await,
        ("expired".into(), Some("timed_out".into()))
    );
    // At most five questions per attempt, withdrawn ones included.
    let tm = "cap";
    let n = add(app, ta, tm, json!({ "title": "three" })).await;
    let e = claim(app, tb, tm, n).await;
    for _ in 0..5 {
        let q = asked(app, tb, tm, n, e).await;
        let r = op(
            app,
            tb,
            tm,
            n,
            &format!("questions/{q}/withdraw"),
            json!({ "leaseEpoch": e }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let r = ask(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "text": "One more?" }),
    )
    .await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(r.body.contains("most one attempt may ask"), "{}", r.body);
}
