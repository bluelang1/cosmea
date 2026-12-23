//! Step S-R1 (M4l) against a real PostgreSQL and a temporary artifact folder: the check round
//! trip. Alice (A) issues bundle tasks and runs their checks on her runners; Bob (B) works on
//! them write-only and asks for checks; Carol (C) is a third member (a container runner).
//! Plain `setup_with` (the server's real defaults, the automatic pause off so the lease
//! expiries below do not pause anybody). Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use barycenter::db::Db;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;
use tower::ServiceExt;
use uuid::Uuid;

/// A temporary artifact folder, removed when the test ends.
struct TmpDir(PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct F {
    t: T,
    _dir: TmpDir,
    alice: barycenter::accounts::Account,
    bob: barycenter::accounts::Account,
    rb: Uuid,
    ta: String,
    ta2: String,
    tb: String,
    /// Bob's second runner (write-only too).
    tb2: String,
    tc: String,
}

async fn fx(url: &str, edit: impl FnOnce(&mut barycenter::config::Config)) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4l-art-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "m4l", &extra, |c| {
        c.pause.failures = 0;
        edit(c)
    })
    .await;
    if let Some(a) = &t.cfg.artifacts {
        barycenter::artifacts::init(a).unwrap();
    }
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let carol = account(&t.db, "carol", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let (_, ta2) = runner(&t.db, &alice, "checker").await;
    let (rb, tb) = runner(&t.db, &bob, "desktop").await;
    let (_, tc) = runner(&t.db, &carol, "tablet").await;
    let (_, tb2) = runner(&t.db, &bob, "spare").await;
    let wo =
        json!({ "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true } });
    for tok in [&tb, &tb2] {
        let r = present(&t.app, tok, wo.clone()).await;
        assert!(r.status.is_success(), "{}", r.body);
    }
    let ct = json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" });
    let r = present(&t.app, &tc, ct).await;
    assert!(r.status.is_success(), "{}", r.body);
    F {
        t,
        _dir: dir,
        alice,
        bob,
        rb,
        ta,
        ta2,
        tb,
        tb2,
        tc,
    }
}

/// A browser session's headers (cookie, origin, CSRF).
fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

/// Move a task's store lease into the past (the lease ran out; nobody expired it yet).
async fn lease_ran_out(db: &Db, tm: &str, n: i64) {
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"))
        .bind(tm)
        .bind(n)
        .execute(&db.pool)
        .await
        .unwrap();
}

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

async fn present(app: &Router, tok: &str, extra: Value) -> Res {
    let mut body = json!({
        "products": ["claude"], "types": ["implement"], "poolMin": 0, "poolMax": 4,
        "clientVersion": "0.1.0",
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    call(app, tok, "PUT", "/v1/runner/presence", Some(body)).await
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
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
}

fn code(r: &Res) -> (u16, String) {
    let e = r.json()["error"].as_str().unwrap_or("").to_string();
    (r.status.as_u16(), e)
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Upload and return the stored artifact's id.
async fn stored(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    data: &[u8],
) -> String {
    let q = epoch
        .map(|e| format!("?leaseEpoch={e}"))
        .unwrap_or_default();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/teams/{team}/tasks/{seq}/artifacts/{kind}{q}"))
        .header("authorization", format!("Bearer {tok}"))
        .header("x-artifact-sha256", sha(data))
        .header("x-artifact-size", data.len().to_string())
        .body(Body::from(data.to_vec()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    assert_eq!(status, 201, "{v}");
    v["artifact"]["id"].as_str().unwrap().to_string()
}

/// A bundle code task of Alice's with its base stored; returns its number.
async fn bundle(f: &F, tm: &str) -> i64 {
    let n = add(
        &f.t.app,
        &f.ta,
        tm,
        json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true }),
    )
    .await;
    stored(
        &f.t.app,
        &f.ta,
        tm,
        n,
        "base",
        None,
        format!("base {n}").as_bytes(),
    )
    .await;
    n
}

/// `tok` claims #n; returns the lease epoch.
async fn claim(app: &Router, tok: &str, tm: &str, n: i64) -> i64 {
    let r = op(app, tok, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

fn checks_path(tm: &str, n: i64) -> String {
    format!("/v1/teams/{tm}/tasks/{n}/checks")
}

async fn ask(app: &Router, tok: &str, tm: &str, n: i64, epoch: Option<i64>, cp: &str) -> Res {
    let mut body = json!({ "checkpoint": cp });
    if let Some(e) = epoch {
        body["leaseEpoch"] = json!(e);
    }
    call(app, tok, "POST", &checks_path(tm, n), Some(body)).await
}

/// Request a check that must be accepted; returns its id.
async fn ask_ok(app: &Router, tok: &str, tm: &str, n: i64, epoch: i64, cp: &str) -> i64 {
    let r = ask(app, tok, tm, n, Some(epoch), cp).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["check"]["state"], "requested");
    r.json()["check"]["id"].as_i64().unwrap()
}

async fn take(app: &Router, tok: &str, tm: &str, n: i64, k: i64) -> Res {
    let path = format!("{}/{k}/claim", checks_path(tm, n));
    call(app, tok, "POST", &path, Some(json!({}))).await
}

async fn post_result(app: &Router, tok: &str, tm: &str, n: i64, k: i64, body: Value) -> Res {
    let path = format!("{}/{k}/result", checks_path(tm, n));
    call(app, tok, "POST", &path, Some(body)).await
}

fn outcome(state: &str, output: &str) -> Value {
    json!({ "state": state, "exitCode": 1, "output": output, "truncated": false, "durationMs": 4200 })
}

async fn one(app: &Router, tok: &str, tm: &str, n: i64, k: i64) -> Value {
    let r = call(
        app,
        tok,
        "GET",
        &format!("{}/{k}", checks_path(tm, n)),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["check"].clone()
}

/// (state, close reason) of a check.
async fn row(db: &Db, k: i64) -> (String, Option<String>) {
    sqlx::query_as(&db.s("SELECT state, close_reason FROM @@.task_checks WHERE id = $1"))
        .bind(k)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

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

async fn task_state(app: &Router, tok: &str, tm: &str, n: i64) -> String {
    let r = call(app, tok, "GET", &format!("/v1/teams/{tm}/tasks/{n}"), None).await;
    r.json()["task"]["state"].as_str().unwrap().to_string()
}

/// Counted failures of a subject (runner or account), and gravity failure events.
async fn failures(db: &Db, subject: Uuid) -> (i64, i64) {
    let counted: i64 = sqlx::query_scalar(&db.s(
        "SELECT coalesce(sum(counted + foreign_counted), 0)::bigint FROM @@.failure_counts WHERE subject = $1",
    ))
    .bind(subject)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let events: i64 = sqlx::query_scalar(&db.s(
        "SELECT count(*) FROM @@.gravity_events WHERE kind IN ('attempt_failed','lease_expired')",
    ))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    (counted, events)
}

/// Move a check's time into the past (server tables only).
async fn overdue(db: &Db, k: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.task_checks SET requested_at = requested_at - interval '2 hours',
           expires_at = clock_timestamp() - interval '1 second' WHERE id = $1",
    ))
    .bind(k)
    .execute(&db.pool)
    .await
    .unwrap();
}

// ── 1. The round trip and who may do and read what ───────────────────────

#[tokio::test]
async fn a_check_goes_from_the_executor_to_the_issuers_runner_and_back() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, ta2, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.ta2, &f.tb, &f.tc, "trip");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"checkpoint 1").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    let v = one(app, tb, tm, n, k).await;
    assert_eq!(v["checkpoint"], cp.as_str());
    assert_eq!(v["leaseEpoch"], e);
    assert!(v["expiresAt"].is_string() && v["claimedBy"].is_null());
    // Claims: the executor, a third account and the issuer's person (a session) are refused.
    assert_eq!(
        code(&take(app, tb, tm, n, k).await),
        (403, "forbidden".into())
    );
    assert_eq!(
        code(&take(app, tc, tm, n, k).await),
        (403, "forbidden".into())
    );
    let cookie = session(db, &f.alice, "test").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let path = format!("{}/{k}/claim", checks_path(tm, n));
    let r = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    // A check of another task is not found under this one.
    let other = bundle(&f, tm).await;
    assert_eq!(take(app, ta, tm, other, k).await.status, 404);
    // The issuer's runner claims it, once.
    let r = take(app, ta, tm, n, k).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["check"]["state"], "running");
    assert_eq!(
        r.json()["check"]["claimedBy"]["account"],
        f.alice.uid.to_string()
    );
    assert_eq!(
        code(&take(app, ta, tm, n, k).await),
        (409, "conflict".into())
    );
    assert_eq!(
        code(&take(app, ta2, tm, n, k).await),
        (409, "conflict".into())
    );
    // Results: only the runner that claimed it.
    let secret = "test x ... FAILED at /home/alice/src/lib.rs:12\n";
    for tok in [tb, tc, ta2] {
        let r = post_result(app, tok, tm, n, k, outcome("failed", secret)).await;
        assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    }
    // Output: at most 16000 characters, and board text (no control characters).
    let long = "x".repeat(16_001);
    let r = post_result(app, ta, tm, n, k, outcome("failed", &long)).await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    let r = post_result(
        app,
        ta,
        tm,
        n,
        k,
        outcome("failed", "\u{1b}[31mred\u{1b}[0m"),
    )
    .await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    assert!(r.json()["message"].as_str().unwrap().contains("output"));
    let r = post_result(app, ta, tm, n, k, outcome("running", "")).await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    let r = post_result(app, ta, tm, n, k, outcome("failed", secret)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["check"]["state"], "failed");
    assert_eq!(r.json()["check"]["exitCode"], 1);
    assert_eq!(r.json()["check"]["durationMs"], 4200);
    let r = post_result(app, ta, tm, n, k, outcome("passed", "again")).await;
    assert_eq!(code(&r), (409, "conflict".into()), "{}", r.body);
    // Reads: the requesting runner and the issuer's account see the output; a third member
    // sees the state and times only.
    for tok in [tb, ta, ta2] {
        let v = one(app, tok, tm, n, k).await;
        assert_eq!(v["output"], secret, "{v}");
        assert_eq!(v["outputShown"], true);
    }
    let r = get(app, &checks_path(tm, n), Some(&cookie)).await;
    assert_eq!(r.json()["checks"][0]["output"], secret, "{}", r.body);
    let v = one(app, tc, tm, n, k).await;
    assert!(v["output"].is_null() && v["outputShown"] == false, "{v}");
    assert_eq!(
        (v["state"].as_str(), v["durationMs"].as_i64()),
        (Some("failed"), Some(4200))
    );
    let r = call(app, tc, "GET", &checks_path(tm, n), None).await;
    assert!(r.json()["checks"][0]["output"].is_null(), "{}", r.body);
    assert!(!r.body.contains("/home/alice"));
    // The check never touched the task or anybody's failures.
    assert_eq!(task_state(app, tb, tm, n).await, "claimed");
    assert_eq!(failures(db, f.rb).await, (0, 0));
    // Change rows: requested, running, done; ids and states, never the output.
    let rows = change_rows(db, tm, n).await;
    let kinds: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    for kind in ["check.requested", "check.running", "check.done"] {
        assert_eq!(kinds.iter().filter(|x| **x == kind).count(), 1, "{kinds:?}");
    }
    let done = rows.iter().find(|r| r.0 == "check.done").unwrap();
    assert_eq!(
        (done.1.as_deref(), done.2["check"].as_i64()),
        (Some("failed"), Some(k))
    );
    for (_, _, p) in &rows {
        assert!(!p.to_string().contains("FAILED") && !p.to_string().contains("alice/src"));
    }
    // Bob lets the task go: his runner no longer reads the output; a later attempt's runner of
    // another account never does; the issuer still does.
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(one(app, tb, tm, n, k).await["output"].is_null());
    let e2 = claim(app, tc, tm, n).await;
    assert!(one(app, tc, tm, n, k).await["output"].is_null());
    assert_eq!(one(app, ta, tm, n, k).await["output"], secret);
    // The later attempt cannot use the earlier attempt's checkpoint.
    let r = ask(app, tc, tm, n, Some(e2), &cp).await;
    assert_eq!(code(&r), (422, "not_checkpoint".into()), "{}", r.body);
}

// ── 2. What a request must name ──────────────────────────────────────────

#[tokio::test]
async fn a_request_is_fenced_and_names_a_stored_checkpoint_of_its_own_attempt() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "fence");
    let n = bundle(&f, tm).await;
    let other = bundle(&f, tm).await;
    // Bob's first attempt stores a checkpoint, then lets go; his second attempt is the current.
    let e1 = claim(app, tb, tm, n).await;
    let old = stored(app, tb, tm, n, "checkpoint", Some(e1), b"old checkpoint").await;
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e1 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"new checkpoint").await;
    let result = stored(app, tb, tm, n, "result", Some(e), b"a result").await;
    let base: String = sqlx::query_scalar(
        &db.s("SELECT id::text FROM @@.artifacts WHERE kind = 'base' AND seq = $1"),
    )
    .bind(n)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let eo = claim(app, tc, tm, other).await;
    let foreign_cp = stored(app, tc, tm, other, "checkpoint", Some(eo), b"other task").await;
    // Old, missing and borrowed epochs get the fencing answer.
    for (tok, epoch) in [
        (tb, Some(e1)),
        (tb, None),
        (tb, Some(e + 1)),
        (tc, Some(e)),
        (ta, Some(e)),
    ] {
        let r = ask(app, tok, tm, n, epoch, &cp).await;
        assert_eq!(
            code(&r),
            (409, "lease_lost".into()),
            "{epoch:?}: {}",
            r.body
        );
    }
    // Anything but a stored checkpoint of this attempt.
    let writing = Uuid::new_v4();
    sqlx::query(&db.s(
        "INSERT INTO @@.artifacts (id, task_uid, team, seq, kind, attempt_id, lease_epoch, sha256, size,
           uploader_runner_uid, uploader_account_uid, created_at, state)
         SELECT $1, x.task_uid, $2, $3, 'checkpoint', x.id, x.lease_epoch, repeat('0', 64), 1, x.runner_uid,
           x.account_uid, clock_timestamp(), 'writing'
         FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid
         WHERE m.team = $2 AND m.seq = $3 AND x.ended_at IS NULL",
    ))
    .bind(writing)
    .bind(tm)
    .bind(n)
    .execute(&db.pool)
    .await
    .unwrap();
    let missing = Uuid::new_v4().to_string();
    let writing = writing.to_string();
    for bad in [
        old.as_str(),
        foreign_cp.as_str(),
        base.as_str(),
        result.as_str(),
        writing.as_str(),
        missing.as_str(),
        "not-an-id",
        "",
    ] {
        let r = ask(app, tb, tm, n, Some(e), bad).await;
        assert_eq!(
            code(&r),
            (422, "not_checkpoint".into()),
            "{bad}: {}",
            r.body
        );
    }
    // A browser session never requests.
    let cookie = session(db, &f.alice, "test").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let body = json!({ "leaseEpoch": e, "checkpoint": cp }).to_string();
    let r = send(app, "POST", &checks_path(tm, n), &h, Some(body)).await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    // One open check per attempt.
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    let r = ask(app, tb, tm, n, Some(e), &cp).await;
    assert_eq!(code(&r), (409, "check_open".into()), "{}", r.body);
    // Twenty per attempt, whatever became of them.
    sqlx::query(
        &db.s(
            "UPDATE @@.task_checks SET state = 'passed', claimed_at = requested_at WHERE id = $1",
        ),
    )
    .bind(k)
    .execute(&db.pool)
    .await
    .unwrap();
    for _ in 1..20 {
        let k = ask_ok(app, tb, tm, n, e, &cp).await;
        sqlx::query(&db.s(
            "UPDATE @@.task_checks SET state = 'refused', claimed_at = requested_at WHERE id = $1",
        ))
        .bind(k)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let r = ask(app, tb, tm, n, Some(e), &cp).await;
    assert_eq!(code(&r), (409, "check_limit".into()), "{}", r.body);
    // A task that is not a bundle, and the issuer's own attempt, take no checks.
    let plain = add(app, ta, tm, json!({ "title": "plain" })).await;
    let ep = claim(app, ta, tm, plain).await;
    let r = ask(app, ta, tm, plain, Some(ep), &cp).await;
    assert_eq!(code(&r), (422, "not_bundle".into()), "{}", r.body);
    let own = bundle(&f, tm).await;
    let eo = claim(app, ta, tm, own).await;
    let own_cp = stored(app, ta, tm, own, "checkpoint", Some(eo), b"own").await;
    let r = ask(app, ta, tm, own, Some(eo), &own_cp).await;
    assert_eq!(code(&r), (422, "own_attempt".into()), "{}", r.body);
}

#[tokio::test]
async fn an_issuer_has_a_cap_on_open_checks_over_all_its_tasks() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| c.checks.issuer_open_max = 2).await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "cap");
    let mut asks = Vec::new();
    for tok in [tb, tb, tc] {
        let n = bundle(&f, tm).await;
        let e = claim(app, tok, tm, n).await;
        let cp = stored(
            app,
            tok,
            tm,
            n,
            "checkpoint",
            Some(e),
            format!("cp {n}").as_bytes(),
        )
        .await;
        asks.push((tok, n, e, cp));
    }
    let k1 = ask_ok(app, asks[0].0, tm, asks[0].1, asks[0].2, &asks[0].3).await;
    ask_ok(app, asks[1].0, tm, asks[1].1, asks[1].2, &asks[1].3).await;
    let (tok, n, e, cp) = &asks[2];
    let r = ask(app, tok, tm, *n, Some(*e), cp).await;
    assert_eq!(code(&r), (409, "check_queue_full".into()), "{}", r.body);
    // A finished check frees its place.
    assert_eq!(take(app, ta, tm, asks[0].1, k1).await.status, 200);
    let r = post_result(app, ta, tm, asks[0].1, k1, outcome("passed", "ok")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    ask_ok(app, tok, tm, *n, *e, cp).await;
}

// ── 3. Expiry and closing ────────────────────────────────────────────────

#[tokio::test]
async fn an_open_check_expires_or_closes_with_its_attempt_and_counts_against_nobody() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "expire");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp").await;
    // Requested, then past its time: a claim is refused before the sweeper marks it.
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    overdue(db, k).await;
    assert_eq!(
        code(&take(app, ta, tm, n, k).await),
        (409, "conflict".into())
    );
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.checks_expired, 1);
    assert_eq!(
        row(db, k).await,
        ("expired".into(), Some("timed_out".into()))
    );
    // Running, then past its time: the result is refused, the sweeper expires it.
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    assert_eq!(take(app, ta, tm, n, k).await.status, 200);
    overdue(db, k).await;
    let r = post_result(app, ta, tm, n, k, outcome("passed", "late")).await;
    assert_eq!(code(&r), (409, "conflict".into()), "{}", r.body);
    // A new request expires the overdue one on its way.
    let k2 = ask_ok(app, tb, tm, n, e, &cp).await;
    assert_eq!(row(db, k).await.0, "expired");
    let rows = change_rows(db, tm, n).await;
    let expired: Vec<_> = rows
        .iter()
        .filter(|r| r.0 == "check.done" && r.1.as_deref() == Some("expired"))
        .collect();
    assert_eq!(expired.len(), 2, "{rows:?}");
    // Nothing was counted, and the task is still Bob's.
    assert_eq!(task_state(app, tb, tm, n).await, "claimed");
    assert_eq!(failures(db, f.rb).await, (0, 0));
    // Submit ends the attempt: its open check closes in the same write.
    let res = stored(app, tb, tm, n, "result", Some(e), b"result").await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "s", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        row(db, k2).await,
        ("closed".into(), Some("attempt_ended".into()))
    );
    let rows = change_rows(db, tm, n).await;
    assert!(rows
        .iter()
        .any(|r| r.0 == "check.done" && r.2["check"] == k2 && r.2["reason"] == "attempt_ended"));
    // Release closes it the same way.
    let n2 = bundle(&f, tm).await;
    let e2 = claim(app, tb, tm, n2).await;
    let cp2 = stored(app, tb, tm, n2, "checkpoint", Some(e2), b"cp2").await;
    let k3 = ask_ok(app, tb, tm, n2, e2, &cp2).await;
    assert_eq!(take(app, ta, tm, n2, k3).await.status, 200);
    let r = op(app, tb, tm, n2, "release", json!({ "leaseEpoch": e2 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(row(db, k3).await.0, "closed");
    // The claimer's late result is refused.
    let r = post_result(app, ta, tm, n2, k3, outcome("passed", "ok")).await;
    assert_eq!(code(&r), (409, "conflict".into()), "{}", r.body);
    // A lease that runs out: the sweeper's expiry ends the attempt, its pass closes the check.
    let e3 = claim(app, tb, tm, n2).await;
    let cp3 = stored(app, tb, tm, n2, "checkpoint", Some(e3), b"cp3").await;
    let k4 = ask_ok(app, tb, tm, n2, e3, &cp3).await;
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"))
        .bind(tm)
        .bind(n2)
        .execute(&db.pool)
        .await
        .unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.checks_closed, 1, "{s:?}");
    assert_eq!(
        row(db, k4).await,
        ("closed".into(), Some("attempt_ended".into()))
    );
}

// ── 4. Review fixes: pair caps, the gate row, checkpoints, deadlines, output ──

#[tokio::test]
async fn one_executor_cannot_loop_releases_to_queue_unbounded_checks() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| {
        c.checks.pair_open_max = 1;
        c.checks.pair_daily_max = 3;
    })
    .await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "pair");
    let n = bundle(&f, tm).await;
    let m = bundle(&f, tm).await;
    // One open check per (executor, issuer): Bob's second task waits.
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp 1").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    assert_eq!(take(app, ta, tm, n, k).await.status, 200);
    let em = claim(app, tb, tm, m).await;
    let cpm = stored(app, tb, tm, m, "checkpoint", Some(em), b"cp m").await;
    let r = ask(app, tb, tm, m, Some(em), &cpm).await;
    assert_eq!(code(&r), (409, "check_pair_open".into()), "{}", r.body);
    let r = op(app, tb, tm, m, "release", json!({ "leaseEpoch": em })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Release and claim again: the closed check stops counting as open, but every request
    // counts for 24 hours.
    let mut e = e;
    for i in 2..=3 {
        let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
        assert_eq!(r.status, 200, "{}", r.body);
        e = claim(app, tb, tm, n).await;
        let cp = stored(
            app,
            tb,
            tm,
            n,
            "checkpoint",
            Some(e),
            format!("cp {i}").as_bytes(),
        )
        .await;
        ask_ok(app, tb, tm, n, e, &cp).await;
    }
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp 4").await;
    let r = ask(app, tb, tm, n, Some(e), &cp).await;
    assert_eq!(code(&r), (409, "check_pair_daily".into()), "{}", r.body);
    // Another executor of the same issuer is not held back by Bob.
    let ec = claim(app, tc, tm, m).await;
    let cpc = stored(app, tc, tm, m, "checkpoint", Some(ec), b"cp c").await;
    ask_ok(app, tc, tm, m, ec, &cpc).await;
}

#[tokio::test]
async fn two_requests_for_the_last_place_get_exactly_one() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| c.checks.issuer_open_max = 1).await;
    let (app, db, tb, tc, tm) = (&f.t.app, &f.t.db, &f.tb, &f.tc, "race");
    for round in 0..3 {
        let n = bundle(&f, tm).await;
        let m = bundle(&f, tm).await;
        let eb = claim(app, tb, tm, n).await;
        let ec = claim(app, tc, tm, m).await;
        let cb = stored(
            app,
            tb,
            tm,
            n,
            "checkpoint",
            Some(eb),
            format!("b{round}").as_bytes(),
        )
        .await;
        let cc = stored(
            app,
            tc,
            tm,
            m,
            "checkpoint",
            Some(ec),
            format!("c{round}").as_bytes(),
        )
        .await;
        let (rb, rc) = tokio::join!(
            ask(app, tb, tm, n, Some(eb), &cb),
            ask(app, tc, tm, m, Some(ec), &cc)
        );
        let mut got = vec![code(&rb), code(&rc)];
        got.sort();
        assert_eq!(
            got,
            vec![(201, String::new()), (409, "check_queue_full".into())],
            "{} / {}",
            rb.body,
            rc.body
        );
        // Free the place for the next round.
        sqlx::query(&db.s(
            "UPDATE @@.task_checks SET state = 'closed', close_reason = 'test' WHERE state = 'requested'",
        ))
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

/// The gate row under REPEATABLE READ: a request whose snapshot predates another request's
/// committed write cannot write the row (40001, which the board retries with a fresh
/// snapshot), so it never counts from a stale view.
#[tokio::test]
async fn the_gate_row_refuses_a_stale_snapshot_under_repeatable_read() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let db = &f.t.db;
    let upsert = db.s(
        "INSERT INTO @@.check_gates (issuer_uid, requests, last_request_at) VALUES ($1, 1, clock_timestamp())
         ON CONFLICT (issuer_uid) DO UPDATE SET requests = @@.check_gates.requests + 1",
    );
    sqlx::query(&upsert)
        .bind(f.alice.uid)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut slow = db.pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *slow)
        .await
        .unwrap();
    let before: i64 = sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.task_checks"))
        .fetch_one(&mut *slow)
        .await
        .unwrap();
    assert_eq!(before, 0);
    // Another request commits in between.
    sqlx::query(&upsert)
        .bind(f.alice.uid)
        .execute(&db.pool)
        .await
        .unwrap();
    let e = sqlx::query(&upsert)
        .bind(f.alice.uid)
        .execute(&mut *slow)
        .await
        .unwrap_err();
    let code = match &e {
        sqlx::Error::Database(d) => d.code().map(|c| c.to_string()),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("40001"), "{e}");
    slow.rollback().await.unwrap();
}

#[tokio::test]
async fn a_checkpoint_under_an_open_check_stays_and_a_missing_one_closes_the_check() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| {
        c.artifacts.as_mut().unwrap().max_checkpoints_per_attempt = 1;
        c.checks.run = std::time::Duration::from_secs(600);
    })
    .await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "cpkeep");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp1 = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp 1").await;
    let k = ask_ok(app, tb, tm, n, e, &cp1).await;
    // A newer checkpoint would replace cp1 (one kept per attempt), but cp1 is under a check.
    let cp2 = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp 2").await;
    let state: String =
        sqlx::query_scalar(&db.s("SELECT state FROM @@.artifacts WHERE id = $1::uuid"))
            .bind(&cp1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(state, "stored");
    // The claim starts the check's own run time (run_secs from the claim).
    let r = take(app, ta, tm, n, k).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let secs: f64 = sqlx::query_scalar(&db.s(
        "SELECT extract(epoch FROM expires_at - claimed_at)::float8 FROM @@.task_checks WHERE id = $1",
    ))
    .bind(k)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(secs, 600.0);
    let r = post_result(app, ta, tm, n, k, outcome("passed", "ok")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A checkpoint that is no longer stored: the claim is refused and the check closes.
    let k2 = ask_ok(app, tb, tm, n, e, &cp2).await;
    sqlx::query(&db.s("UPDATE @@.artifacts SET state = 'deleting' WHERE id = $1::uuid"))
        .bind(&cp2)
        .execute(&db.pool)
        .await
        .unwrap();
    let r = take(app, ta, tm, n, k2).await;
    assert_eq!(code(&r), (409, "checkpoint_gone".into()), "{}", r.body);
    assert_eq!(
        row(db, k2).await,
        ("closed".into(), Some("checkpoint_gone".into()))
    );
    let rows = change_rows(db, tm, n).await;
    assert!(rows
        .iter()
        .any(|r| r.0 == "check.done" && r.2["check"] == k2 && r.2["reason"] == "checkpoint_gone"));
    assert!(!rows
        .iter()
        .any(|r| r.0 == "check.running" && r.2["check"] == k2));
}

#[tokio::test]
async fn the_requesting_runner_loses_the_output_with_its_lease_and_other_bob_channels_never_see_it()
{
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, tb, tb2, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tb2, "lease");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp").await;
    // Bob's other runner cannot borrow the epoch.
    let r = ask(app, tb2, tm, n, Some(e), &cp).await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    assert_eq!(take(app, ta, tm, n, k).await.status, 200);
    let r = post_result(app, ta, tm, n, k, outcome("passed", "all good")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(one(app, tb, tm, n, k).await["output"], "all good");
    // Bob's other runner and Bob's browser session: no output.
    assert!(one(app, tb2, tm, n, k).await["output"].is_null());
    let cookie = session(db, &f.bob, "test").await;
    let r = send(
        app,
        "GET",
        &format!("{}/{k}", checks_path(tm, n)),
        &session_headers(&cookie),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["check"]["output"].is_null(), "{}", r.body);
    // The lease ran out (nobody has expired it yet): the requesting runner loses it at once.
    lease_ran_out(db, tm, n).await;
    let v = one(app, tb, tm, n, k).await;
    assert!(v["output"].is_null() && v["outputShown"] == false, "{v}");
    assert_eq!(one(app, ta, tm, n, k).await["output"], "all good");
}

#[tokio::test]
async fn outputs_of_finished_tasks_are_cleared_after_keep_days() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "keep");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    assert_eq!(take(app, ta, tm, n, k).await.status, 200);
    let r = post_result(app, ta, tm, n, k, outcome("failed", "old output")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Alice cancels the task; it is finished. Within keep_days the output stays.
    let r = op(app, ta, tm, n, "cancel", json!({ "reason": "enough" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let s = barycenter::artifacts::cleanup(db).await.unwrap();
    assert_eq!(s.check_outputs_cleared, 0);
    assert_eq!(one(app, ta, tm, n, k).await["output"], "old output");
    sqlx::query(&db.s(
        "UPDATE @@.task_meta SET finalized_at = clock_timestamp() - interval '15 days' WHERE team = $1 AND seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .execute(&db.pool)
    .await
    .unwrap();
    let s = barycenter::artifacts::cleanup(db).await.unwrap();
    assert_eq!(s.check_outputs_cleared, 1);
    let v = one(app, ta, tm, n, k).await;
    assert!(v["output"].is_null(), "{v}");
    assert_eq!(
        (v["state"].as_str(), v["durationMs"].as_i64()),
        (Some("failed"), Some(4200))
    );
}

/// Clearing check outputs that fails (here: `task_checks` locked by another session past
/// `lock_timeout`) is logged and leaves the rest of the artifact cleanup to run.
#[tokio::test]
async fn a_failure_clearing_check_outputs_does_not_stop_the_artifact_cleanup() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |c| c.lock_timeout_secs = 1).await;
    let db = &f.t.db;
    let store = f.t.cfg.artifacts.as_ref().unwrap().dir.clone();
    // An orphan file (old enough), as the artifact tests plant one.
    let orphan = Uuid::new_v4();
    let od = barycenter::artifacts::folder::folder_of(&store, orphan);
    std::fs::create_dir_all(&od).unwrap();
    let op_path = od.join(orphan.simple().to_string());
    std::fs::write(&op_path, b"orphan").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&op_path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
        .unwrap();
    let mut holder = db.pool.begin().await.unwrap();
    sqlx::query(&db.s("LOCK TABLE @@.task_checks IN ACCESS EXCLUSIVE MODE"))
        .execute(&mut *holder)
        .await
        .unwrap();
    let c = barycenter::artifacts::cleanup(db).await.unwrap();
    holder.rollback().await.unwrap();
    assert!(c.ran && c.check_outputs_failed, "{c:?}");
    assert_eq!(c.orphan_files, 1, "{c:?}");
    assert!(!op_path.exists());
}

#[tokio::test]
async fn cancel_hold_limit_and_suspension_close_open_checks() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, |_| {}).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "ends");
    // Cancel by the issuer.
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    let r = op(app, ta, tm, n, "cancel", json!({ "reason": "stop" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let _ = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(row(db, k).await.0, "closed");
    // Hold limit.
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp h").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    sqlx::query(&db.s("UPDATE @@.task_attempts SET claimed_at = clock_timestamp() - interval '3 hours' WHERE ended_at IS NULL"))
        .execute(&db.pool)
        .await
        .unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.hold_limited, 1, "{s:?}");
    assert_eq!(
        row(db, k).await,
        ("closed".into(), Some("attempt_ended".into()))
    );
    // Suspension of the executor's account.
    let n = bundle(&f, tm).await;
    let e = claim(app, tc, tm, n).await;
    let cp = stored(app, tc, tm, n, "checkpoint", Some(e), b"cp s").await;
    let k = ask_ok(app, tc, tm, n, e, &cp).await;
    sqlx::query(&db.s("UPDATE @@.accounts SET suspended_until = clock_timestamp() + interval '1 day' WHERE nickname = 'carol'"))
        .execute(&db.pool)
        .await
        .unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.suspended_released, 1, "{s:?}");
    assert_eq!(row(db, k).await.0, "closed");
    // A suspended issuer's runner cannot claim.
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp i").await;
    let k = ask_ok(app, tb, tm, n, e, &cp).await;
    sqlx::query(&db.s("UPDATE @@.accounts SET suspended_until = clock_timestamp() + interval '1 day' WHERE nickname = 'alice'"))
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(take(app, ta, tm, n, k).await.status, 403);
    assert_eq!(row(db, k).await.0, "requested");
}

// ── 5. Migration v23 → v24 ───────────────────────────────────────────────

#[tokio::test]
async fn a_version_23_database_upgrades_to_24_with_no_checks() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4l_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 23).await.unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, written_by, created_at, lease_epoch, workspace, scope, capability)
         VALUES ('u1', 'old', 1, 'implement', 'agent', clock_timestamp(), 0, 'bundle', 'any', 'code')",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![24, 25]
    );
    let n: i64 = sqlx::query_scalar(&mdb.s("SELECT count(*) FROM @@.task_checks"))
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let meta: i64 = sqlx::query_scalar(&mdb.s("SELECT count(*) FROM @@.task_meta"))
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!(meta, 1);
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    mdb.pool.close().await;
}
