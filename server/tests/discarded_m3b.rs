//! Stage M3b against a real PostgreSQL: failed attempts counted per task, a task discarded
//! when the count reaches its `maxAttempts`, every claim path refusing it, and the decider's
//! `retry` opening it again. Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::time::Duration;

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

async fn claim_next(app: &Router, tok: &str, team: &str, body: Value) -> Value {
    let r = call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks/claim-next"),
        Some(body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// Claim and release with `reason` (as the M2 runner does after a crash or when stopping).
async fn claim_release(app: &Router, tok: &str, team: &str, seq: i64, reason: Option<&str>) -> Res {
    let e = claim(app, tok, team, seq).await;
    let mut body = json!({ "leaseEpoch": e });
    if let Some(r) = reason {
        body["reason"] = json!(r);
    }
    let r = op(app, tok, team, seq, "release", body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r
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

async fn list(app: &Router, tok: &str, team: &str, query: &str) -> Value {
    let r = call(
        app,
        tok,
        "GET",
        &format!("/v1/teams/{team}/tasks?{query}"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{query}: {}", r.body);
    r.json()
}

fn seqs(v: &Value) -> Vec<i64> {
    v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["seq"].as_i64().unwrap())
        .collect()
}

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

/// The store's own state of a task (read directly: no expiry).
async fn store_state(db: &Db, team: &str, seq: i64) -> String {
    sqlx::query_scalar(&db.s(
        "SELECT t.state FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND t.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// (failures_since_reset, discarded_at is set, discard_reason).
async fn meta_row(db: &Db, team: &str, seq: i64) -> (i32, bool, Option<String>) {
    sqlx::query_as(&db.s(
        "SELECT failures_since_reset, discarded_at IS NOT NULL, discard_reason FROM @@.task_meta
         WHERE team = $1 AND seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// The change rows of a task: (kind, state, payload reason).
async fn change_rows(
    db: &Db,
    team: &str,
    seq: i64,
) -> Vec<(String, Option<String>, Option<String>)> {
    sqlx::query_as(&db.s(
        "SELECT kind, state, payload->>'reason' FROM @@.change_log WHERE team = $1 AND task_seq = $2 ORDER BY id",
    ))
    .bind(team)
    .bind(seq)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

async fn expire(db: &Db, team: &str, seq: i64) {
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $2
           AND team_uid = (SELECT uid FROM @@.teams WHERE team = $1)"))
    .bind(team)
    .bind(seq)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// Make the open attempt's heartbeat and every runner's signs of life `secs` old.
async fn age(db: &Db, team: &str, seq: i64, secs: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.task_attempts SET last_heartbeat_at = clock_timestamp() - make_interval(secs => $3)
         WHERE ended_at IS NULL AND task_uid = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)",
    ))
    .bind(team)
    .bind(seq)
    .bind(secs as f64)
    .execute(&db.pool)
    .await
    .unwrap();
    for sql in [
        "UPDATE @@.runner_presence SET last_seen_at = clock_timestamp() - make_interval(secs => $1)",
        "UPDATE @@.runners SET last_seen_at = clock_timestamp() - make_interval(secs => $1)",
    ] {
        sqlx::query(&db.s(sql))
            .bind(secs as f64)
            .execute(&db.pool)
            .await
            .unwrap();
    }
}

/// tools/call over the legacy protocol; returns the tool result.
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

/// alice issues (and decides), bob works, carol is another account.
struct Three {
    alice: (Account, String),
    bob: (Account, String),
    carol: (Account, String),
}

async fn three(t: &T) -> Three {
    let alice = account(&t.db, "alice", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let bob = account(&t.db, "bob", false).await;
    let (_, tb) = runner(&t.db, &bob, "desktop").await;
    let carol = account(&t.db, "carol", false).await;
    let (_, tc) = runner(&t.db, &carol, "studio").await;
    Three {
        alice: (alice, ta),
        bob: (bob, tb),
        carol: (carol, tc),
    }
}

/// Three crashed attempts: the task is discarded.
async fn crash_three_times(app: &Router, tok: &str, team: &str, seq: i64) {
    for i in 0..3 {
        claim_release(app, tok, team, seq, Some("worker crashed")).await;
        let want = if i < 2 { "open" } else { "discarded" };
        assert_eq!(show(app, tok, team, seq).await["state"], want, "crash {i}");
    }
}

// ── 1. Counting and discarding ───────────────────────────────────────────

#[tokio::test]
async fn three_crashes_discard_the_task_and_every_claim_path_refuses_it() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "crash";
    let n = add(app, ta, tm, json!({ "title": "boom", "type": "implement" })).await;
    crash_three_times(app, tb, tm, n).await;
    let v = show(app, tb, tm, n).await;
    assert_eq!(v["state"], "discarded", "{v}");
    assert_eq!(v["discarded"]["reason"], "worker_crashed", "{v}");
    assert!(v["discarded"]["at"].is_string(), "{v}");
    assert_eq!(v["failuresSinceReset"], 3, "{v}");
    // The store's own state is unchanged: open.
    assert_eq!(store_state(&t.db, tm, n).await, "open");
    assert_eq!(
        meta_row(&t.db, tm, n).await,
        (3, true, Some("worker_crashed".into()))
    );
    // One task.discarded change row, after the third release.
    let rows = change_rows(&t.db, tm, n).await;
    let last: Vec<_> = rows.iter().rev().take(2).rev().cloned().collect();
    assert_eq!(
        last,
        vec![
            ("task.release".into(), Some("discarded".into()), None),
            (
                "task.discarded".into(),
                Some("discarded".into()),
                Some("worker_crashed".into())
            ),
        ],
        "{rows:?}"
    );
    assert_eq!(
        rows.iter().filter(|r| r.0 == "task.discarded").count(),
        1,
        "{rows:?}"
    );
    let audits = count(&t.db, "SELECT count(*) FROM @@.audit_log").await;
    // Direct claim.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(st(&r), (409, "discarded".into()), "{}", r.body);
    // Untyped claim-next (the path that used to go straight to the store).
    let v = claim_next(app, tb, tm, json!({})).await;
    assert!(v["task"].is_null(), "{v}");
    assert!(v["none"].is_string(), "{v}");
    assert_eq!(v["open"], 0, "{v}");
    // Typed claim-next.
    let v = claim_next(app, tb, tm, json!({ "type": "implement" })).await;
    assert!(v["task"].is_null(), "{v}");
    // The MCP claim tools.
    let r = tool(app, tb, "task_claim", json!({ "team": tm, "seq": n })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["error"], "discarded", "{r}");
    let r = tool(app, tb, "task_claim_next", json!({ "team": tm })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["facts"]["none"], true, "{r}");
    let r = tool(
        app,
        tb,
        "task_claim_next",
        json!({ "team": tm, "type": "implement" }),
    )
    .await;
    assert_eq!(r["structuredContent"]["facts"]["none"], true, "{r}");
    // Nothing was written by the refusals.
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
        audits
    );
    assert_eq!(store_state(&t.db, tm, n).await, "open");
    // A later open task is still picked by both claim-next shapes past the discarded one.
    let n2 = add(app, ta, tm, json!({ "title": "fine", "type": "implement" })).await;
    let v = claim_next(app, tb, tm, json!({})).await;
    assert_eq!(v["task"]["seq"], n2, "{v}");
    let e = v["leaseEpoch"].as_i64().unwrap();
    let r = op(app, tb, tm, n2, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = claim_next(app, tb, tm, json!({ "type": "implement" })).await;
    assert_eq!(v["task"]["seq"], n2, "{v}");
}

#[tokio::test]
async fn voluntary_releases_never_discard() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "calm";
    let n = add(app, ta, tm, json!({ "title": "calm", "maxAttempts": 1 })).await;
    for reason in [
        Some("runner stopping"),
        Some("runner restarted"),
        Some("lease could not be renewed"),
        Some("workspace could not be prepared"),
        Some("worker could not start"),
        Some("product usage limit reached"),
        Some("repository uses git filters (not supported yet)"),
        Some("submit was refused"),
        None,
        Some("going for lunch"),
        Some("runner stopping"),
    ] {
        claim_release(app, tb, tm, n, reason).await;
        let v = show(app, tb, tm, n).await;
        assert_eq!(v["state"], "open", "{reason:?}: {v}");
        assert!(v["discarded"].is_null(), "{reason:?}: {v}");
        assert_eq!(v["failuresSinceReset"], 0, "{reason:?}: {v}");
    }
    // Submitting and having the work rejected is a decision, not a failure.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "judged", "review": true, "maxAttempts": 1 }),
    )
    .await;
    for _ in 0..2 {
        let e = claim(app, tb, tm, n).await;
        let r = op(
            app,
            tb,
            tm,
            n,
            "submit",
            json!({ "leaseEpoch": e, "result": { "summary": "try" } }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let r = op(app, ta, tm, n, "reject", json!({ "reason": "again" })).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
    assert_eq!(show(app, tb, tm, n).await["state"], "open");
}

#[tokio::test]
async fn expiry_not_held_and_fail_count_and_only_the_decider_retries() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "mixed";
    let n = add(app, ta, tm, json!({ "title": "mixed" })).await;
    // 1: the lease runs out (the sweeper's expiry, no reader).
    claim(app, tb, tm, n).await;
    expire(&t.db, tm, n).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.expired, 1, "{s:?}");
    assert_eq!(meta_row(&t.db, tm, n).await, (1, false, None));
    // 2: a complete tick that does not list it (not_held).
    claim(app, tb, tm, n).await;
    let r = call(
        app,
        tb,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [f.bob.0.uid.to_string()], "leaseMs": 600000, "tasks": [], "complete": true })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["released"].as_array().unwrap().len(),
        1,
        "{}",
        r.body
    );
    assert_eq!(meta_row(&t.db, tm, n).await, (2, false, None));
    // 3: the worker gives up (fail): the store says failed, every view says discarded.
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "fail",
        json!({ "leaseEpoch": e, "error": "no" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "discarded", "{}", r.body);
    assert_eq!(store_state(&t.db, tm, n).await, "failed");
    assert_eq!(
        meta_row(&t.db, tm, n).await,
        (3, true, Some("failed".into()))
    );
    let kinds: Vec<String> = change_rows(&t.db, tm, n)
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("task.discarded"),
        "{kinds:?}"
    );
    // Retry: the worker and another account are refused, the decider is not.
    for tok in [tb, tc] {
        let r = op(app, tok, tm, n, "retry", json!({})).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    assert_eq!(
        meta_row(&t.db, tm, n).await,
        (3, true, Some("failed".into()))
    );
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "open", "{}", r.body);
    assert!(r.json()["task"]["discarded"].is_null(), "{}", r.body);
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
    claim(app, tb, tm, n).await;
}

#[tokio::test]
async fn the_deciders_retry_reopens_a_discarded_task_and_the_count_starts_again() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "again";
    let n = add(app, ta, tm, json!({ "title": "again" })).await;
    crash_three_times(app, tb, tm, n).await;
    // A non-decider's retry is refused with the existing forbidden error; nothing changes.
    for tok in [tb, tc] {
        let r = op(app, tok, tm, n, "retry", json!({})).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
        assert!(
            r.json()["message"].as_str().unwrap().contains("decider"),
            "{}",
            r.body
        );
    }
    assert_eq!(show(app, tb, tm, n).await["state"], "discarded");
    let version = show(app, tb, tm, n).await["version"].clone();
    // The decider's retry: no store write (its state is open), the mark goes, the count resets.
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(
        (v["from"].clone(), v["to"].clone()),
        (json!("discarded"), json!("open")),
        "{v}"
    );
    assert_eq!(v["task"]["state"], "open", "{v}");
    assert_eq!(v["task"]["version"], version, "{v}");
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(
        rows.last().unwrap(),
        &("task.retry".to_string(), Some("open".to_string()), None),
        "{rows:?}"
    );
    let audits = audit(&t.db).await;
    assert!(
        audits.iter().any(|(a, _)| a == "board.task.retry"),
        "{audits:?}"
    );
    // A retry of a task that is not discarded and not failed is still the store's refusal.
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 409, "{}", r.body);
    // The count starts again: two crashes leave it open, the third discards it again.
    crash_three_times(app, tb, tm, n).await;
    assert_eq!(
        meta_row(&t.db, tm, n).await,
        (3, true, Some("worker_crashed".into()))
    );
}

#[tokio::test]
async fn reopening_a_done_task_resets_the_count() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "reopen";
    let n = add(app, ta, tm, json!({ "title": "reopen" })).await;
    for _ in 0..2 {
        claim_release(app, tb, tm, n, Some("worker crashed")).await;
    }
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(meta_row(&t.db, tm, n).await, (2, false, None));
    let r = op(app, ta, tm, n, "reopen", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
    claim_release(app, tb, tm, n, Some("worker crashed")).await;
    assert_eq!(show(app, tb, tm, n).await["state"], "open");
}

// ── 2. The sweeper ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_rescue_that_is_the_third_failure_discards_in_the_sweepers_transaction() {
    let Some(url) = pg_url() else { return };
    let t = setup_open_with(&url, "bc_m3b", "", |cfg| cfg.rescue_after_secs = 30).await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "gone";
    let n = add(app, ta, tm, json!({ "title": "gone" })).await;
    let other = add(app, ta, tm, json!({ "title": "busy" })).await;
    for _ in 0..2 {
        claim_release(app, tb, tm, n, Some("worker timed out")).await;
    }
    claim(app, tb, tm, n).await;
    age(&t.db, tm, n, 60).await;
    // Readers and a claim of another task of the team run while the sweep rescues.
    let sweep = barycenter::sweeper::sweep_once(&t.db);
    let read = list(app, ta, tm, "");
    let claim_other = op(app, tb, tm, other, "claim", json!({}));
    let (s, v, c) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(sweep, read, claim_other)
    })
    .await
    .expect("the sweep, the read and the claim finish");
    let s = s.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
    assert!(v["tasks"].is_array(), "{v}");
    assert_eq!(c.status, 200, "{}", c.body);
    assert_eq!(store_state(&t.db, tm, n).await, "open");
    assert_eq!(
        meta_row(&t.db, tm, n).await,
        (3, true, Some("runner_gone".into()))
    );
    let rows = change_rows(&t.db, tm, n).await;
    let tail: Vec<_> = rows.iter().rev().take(2).rev().cloned().collect();
    assert_eq!(
        tail,
        vec![
            (
                "task.expired".into(),
                Some("open".into()),
                Some("runner_gone".into())
            ),
            (
                "task.discarded".into(),
                Some("discarded".into()),
                Some("runner_gone".into())
            ),
        ],
        "{rows:?}"
    );
    let v = show(app, tb, tm, n).await;
    assert_eq!(v["state"], "discarded", "{v}");
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(st(&r), (409, "discarded".into()), "{}", r.body);
    // A second sweep finds nothing to do.
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!((s.expired, s.rescued), (0, 0));
}

// ── 3. Lists ─────────────────────────────────────────────────────────────

/// `counts.waiting` (open tasks with an unmet dependency) leaves out discarded tasks, as
/// `counts.open` does.
#[tokio::test]
async fn counts_waiting_leaves_out_discarded_tasks() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "waits";
    let dep = add(app, ta, tm, json!({ "title": "dep" })).await;
    let gone = add(app, ta, tm, json!({ "title": "gone" })).await;
    let waits = add(app, ta, tm, json!({ "title": "waits" })).await;
    crash_three_times(app, tb, tm, gone).await;
    for n in [gone, waits] {
        let r = op(app, ta, tm, n, "dep-add", json!({ "on": dep })).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let v = list(app, ta, tm, "").await;
    assert_eq!(v["counts"]["waiting"], 1, "{v}");
    assert_eq!(v["counts"]["open"], 2, "{v}");
    assert_eq!(v["counts"]["discarded"], 1, "{v}");
    // Once the dependency is met (cancelled) nothing waits.
    let r = op(app, ta, tm, dep, "cancel", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = list(app, ta, tm, "").await;
    assert_eq!(v["counts"]["waiting"], 0, "{v}");
}

#[tokio::test]
async fn lists_filtered_by_state_show_discarded_apart_from_open_and_failed() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "lists";
    let gone = add(app, ta, tm, json!({ "title": "gone" })).await;
    let open = add(app, ta, tm, json!({ "title": "open" })).await;
    let failed = add(app, ta, tm, json!({ "title": "failed" })).await;
    crash_three_times(app, tb, tm, gone).await;
    let e = claim(app, tb, tm, failed).await;
    let r = op(
        app,
        tb,
        tm,
        failed,
        "fail",
        json!({ "leaseEpoch": e, "error": "x" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The default list shows all three, each with its own state.
    let v = list(app, ta, tm, "").await;
    let states: Vec<(i64, String)> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["seq"].as_i64().unwrap(),
                t["state"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(states.contains(&(gone, "discarded".into())), "{states:?}");
    assert!(states.contains(&(open, "open".into())), "{states:?}");
    assert!(states.contains(&(failed, "failed".into())), "{states:?}");
    assert_eq!(v["counts"]["discarded"], 1, "{v}");
    assert_eq!(v["counts"]["open"], 1, "{v}");
    assert_eq!(v["counts"]["failed"], 1, "{v}");
    for (q, want) in [
        ("state=open", vec![open]),
        ("state=discarded", vec![gone]),
        ("state=failed", vec![failed]),
        ("ready=true", vec![open]),
        ("state=ready", vec![open]),
        ("state=open,discarded", vec![open, gone]),
        ("state=discarded&limit=1", vec![gone]),
    ] {
        let v = list(app, ta, tm, q).await;
        let mut got = seqs(&v);
        got.sort();
        let mut want = want.clone();
        want.sort();
        assert_eq!(got, want, "{q}: {v}");
        assert_eq!(v["matched"], want.len(), "{q}: {v}");
        assert_eq!(v["more"], 0, "{q}: {v}");
    }
    // A limit below the matches says how many more there are.
    let v = list(app, ta, tm, "state=open,discarded&limit=1").await;
    assert_eq!(
        (v["matched"].clone(), v["more"].clone()),
        (json!(2), json!(1)),
        "{v}"
    );
    // MCP's list takes the state too.
    let r = tool(
        app,
        ta,
        "task_list",
        json!({ "team": tm, "state": "discarded" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["facts"]["matched"], 1, "{r}");
}

// ── 4. Schema v11 ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_10_database_migrates_to_11_with_nothing_discarded() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3b_v10");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 10).await.unwrap();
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
        vec![11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let row: (i32, Option<chrono::DateTime<chrono::Utc>>, Option<String>) = sqlx::query_as(
        &mdb.s("SELECT failures_since_reset, discarded_at, discard_reason FROM @@.task_meta"),
    )
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (0, None, None));
    // The columns refuse a negative count, a reason that is not a code, and a mark without
    // a reason.
    for bad in [
        "UPDATE @@.task_meta SET failures_since_reset = -1",
        "UPDATE @@.task_meta SET discarded_at = clock_timestamp(), discard_reason = 'Not A Code'",
        "UPDATE @@.task_meta SET discarded_at = clock_timestamp()",
    ] {
        let r = sqlx::query(&mdb.s(bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    sqlx::query(&mdb.s(
        "UPDATE @@.task_meta SET discarded_at = clock_timestamp(), discard_reason = 'runner_gone', failures_since_reset = 3",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
}

// ── 5. Review fixes ──────────────────────────────────────────────────────

/// Two crashes, then a third claim whose lease runs out with nobody reading the team: the
/// expiry is the task's last allowed failure.
async fn last_failure_pending(t: &T, tok: &str, team: &str, body: Value) -> i64 {
    let n = add(&t.app, tok, team, body).await;
    for _ in 0..2 {
        claim_release(&t.app, tok, team, n, Some("worker crashed")).await;
    }
    claim(&t.app, tok, team, n).await;
    expire(&t.db, team, n).await;
    assert_eq!(meta_row(&t.db, team, n).await, (2, false, None));
    n
}

async fn discarded_by_expiry(t: &T, team: &str, n: i64) {
    assert_eq!(
        meta_row(&t.db, team, n).await,
        (3, true, Some("lease_ran_out".into())),
        "#{n}"
    );
    assert_eq!(store_state(&t.db, team, n).await, "open", "#{n}");
    let rows = change_rows(&t.db, team, n).await;
    assert!(
        rows.iter()
            .any(|r| r.0 == "task.discarded" && r.2.as_deref() == Some("lease_ran_out")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_claim_whose_store_write_would_expire_the_last_failure_is_refused_on_every_path() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, tb, tc) = (&t.app, &f.bob.1, &f.carol.1);
    // Direct claim by number.
    let n = last_failure_pending(&t, tb, "lazy1", json!({ "title": "x" })).await;
    let r = op(app, tc, "lazy1", n, "claim", json!({})).await;
    assert_eq!(st(&r), (409, "discarded".into()), "{}", r.body);
    discarded_by_expiry(&t, "lazy1", n).await;
    // The same runner claiming its own ran-out task again.
    let n = last_failure_pending(&t, tb, "lazy2", json!({ "title": "x" })).await;
    let r = op(app, tb, "lazy2", n, "claim", json!({})).await;
    assert_eq!(st(&r), (409, "discarded".into()), "{}", r.body);
    discarded_by_expiry(&t, "lazy2", n).await;
    // MCP task_claim.
    let n = last_failure_pending(&t, tb, "lazy3", json!({ "title": "x" })).await;
    let r = tool(app, tc, "task_claim", json!({ "team": "lazy3", "seq": n })).await;
    assert_eq!(r["structuredContent"]["error"], "discarded", "{r}");
    discarded_by_expiry(&t, "lazy3", n).await;
    // claim-next, untyped and typed, and MCP task_claim_next.
    for (tm, body) in [
        ("lazy4", json!({})),
        ("lazy5", json!({ "type": "implement" })),
    ] {
        let n =
            last_failure_pending(&t, tb, tm, json!({ "title": "x", "type": "implement" })).await;
        let v = claim_next(app, tc, tm, body).await;
        assert!(v["task"].is_null(), "{v}");
        discarded_by_expiry(&t, tm, n).await;
    }
    let n = last_failure_pending(&t, tb, "lazy6", json!({ "title": "x" })).await;
    let r = tool(app, tc, "task_claim_next", json!({ "team": "lazy6" })).await;
    assert_eq!(r["structuredContent"]["facts"]["none"], true, "{r}");
    discarded_by_expiry(&t, "lazy6", n).await;
}

#[tokio::test]
async fn a_state_list_leaves_out_the_task_its_own_read_discards() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "sameread";
    let open = add(app, ta, tm, json!({ "title": "open" })).await;
    for (q, want_open) in [
        ("state=open", true),
        ("ready=true", true),
        ("state=failed", false),
    ] {
        let n = last_failure_pending(&t, tb, tm, json!({ "title": q })).await;
        // The list itself expires the lease, which discards the task.
        let v = list(app, ta, tm, q).await;
        let got = seqs(&v);
        assert!(!got.contains(&n), "{q}: {v}");
        assert_eq!(got.contains(&open), want_open, "{q}: {v}");
        assert!(v["counts"]["discarded"].as_i64().unwrap() >= 1, "{q}: {v}");
        discarded_by_expiry(&t, tm, n).await;
        let v = list(app, ta, tm, "state=discarded").await;
        assert!(seqs(&v).contains(&n), "{q}: {v}");
    }
}

#[tokio::test]
async fn an_attempt_left_open_on_a_finished_task_is_ended_but_not_counted() {
    let Some(url) = pg_url() else { return };
    let t = setup_open_with(&url, "bc_m3b", "", |cfg| cfg.rescue_after_secs = 30).await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "orphan";
    let n = add(app, ta, tm, json!({ "title": "done", "maxAttempts": 1 })).await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The store finished the task but the attempt was left open (Barycenter's own row).
    sqlx::query(
        &t.db
            .s("UPDATE @@.task_attempts SET ended_at = NULL, outcome = NULL
         WHERE task_uid = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"),
    )
    .bind(tm)
    .bind(n)
    .execute(&t.db.pool)
    .await
    .unwrap();
    age(&t.db, tm, n, 60).await;
    barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    let ended: (Option<String>, Option<String>) =
        sqlx::query_as(&t.db.s("SELECT outcome, end_reason FROM @@.task_attempts
         WHERE task_uid = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"))
        .bind(tm)
        .bind(n)
        .fetch_one(&t.db.pool)
        .await
        .unwrap();
    assert_eq!(ended, (Some("expired".into()), Some("runner_gone".into())));
    assert_eq!(store_state(&t.db, tm, n).await, "done");
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
}

#[tokio::test]
async fn a_task_failed_by_its_own_decider_can_be_retried_by_its_issuer() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3b", "").await;
    let f = three(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "selfdecide";
    // alice issues, bob decides and works: bob's fail discards it with bob as the store's owner.
    let bob = f.bob.0.uid;
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "maxAttempts": 1, "decider": format!("lead:{bob}") }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "fail",
        json!({ "leaseEpoch": e, "error": "no" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["state"], "discarded");
    // The decider is the worker: its own retry is still refused, so is another account's.
    for tok in [tb, tc] {
        let r = op(app, tok, tm, n, "retry", json!({})).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    // The issuer may.
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "open", "{}", r.body);
    assert_eq!(meta_row(&t.db, tm, n).await, (0, false, None));
    let audits = audit(&t.db).await;
    assert!(
        audits
            .iter()
            .any(|(a, d)| a == "board.task.retry" && d["deciderFallback"] == "decider_is_worker"),
        "{audits:?}"
    );
    // Issuer, decider and worker all one account (an issuer running its own task): the issuer
    // retries it (nobody else could).
    let n = add(app, tb, tm, json!({ "title": "own", "maxAttempts": 1 })).await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "fail",
        json!({ "leaseEpoch": e, "error": "no" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tc, tm, n, "retry", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, tb, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn a_list_past_the_stores_page_says_what_it_could_not_see() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(
        &url,
        "bc_m3b",
        "board_rate_per_minute = 100000\nboard_account_writes_per_minute = 100000",
    )
    .await;
    let f = three(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "big";
    // One discarded task inside the store's 500-task page, 501 open ones, one discarded past it.
    let early = add(app, ta, tm, json!({ "title": "early" })).await;
    let mut open = Vec::new();
    for i in 0..501 {
        open.push(add(app, ta, tm, json!({ "title": format!("t{i}") })).await);
    }
    let late = add(app, ta, tm, json!({ "title": "late" })).await;
    crash_three_times(app, tb, tm, early).await;
    crash_three_times(app, tb, tm, late).await;
    // state=discarded: the store is asked for its largest page of open and failed tasks; the
    // late one is past it, so the answer is incomplete rather than wrong.
    let v = list(app, ta, tm, "state=discarded").await;
    assert_eq!(seqs(&v), vec![early], "{}", v["matched"]);
    assert_eq!(v["incomplete"], true);
    assert!(v["more"].is_null());
    assert_eq!(v["counts"]["discarded"], 2);
    assert_eq!(v["counts"]["open"], 501);
    // state=open: a page of open tasks, never a discarded one, cut at the asked limit.
    let v = list(app, ta, tm, "state=open&limit=10").await;
    assert_eq!(seqs(&v), open[..10].to_vec());
    assert_eq!(v["incomplete"], true);
    // The default list is the store's own page: the early task shows as discarded in it.
    let v = list(app, ta, tm, "limit=3").await;
    let shown: Vec<(i64, String)> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["seq"].as_i64().unwrap(),
                t["state"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        vec![
            (early, "discarded".into()),
            (open[0], "open".into()),
            (open[1], "open".into())
        ]
    );
    assert_eq!(v["matched"], 503);
    assert_eq!(v["more"], 500);
}
