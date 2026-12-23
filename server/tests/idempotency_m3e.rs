//! Stage M3e against a real PostgreSQL: the `Idempotency-Key` header on board writes. A replay
//! returns the first answer (status and bytes) with `Idempotency-Replayed: true` and writes
//! nothing; the key reused on another request is refused (422); keys are per account; two
//! identical requests in flight make one write; 5xx and 429 are not stored, refusals are; a bad
//! key is refused (400); keys expire after 24 h and are removed by `cleanup` and the sweeper;
//! an answer too large to keep is not kept; requests without the header are unchanged; the
//! migration from version 14. Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use barycenter::db::{Db, Mode};
use barycenter::idempotency;
use serde_json::json;
use sqlx::Connection;
use support::*;
use uuid::Uuid;

const LIMITS: &str = "board_rate_per_minute = 100000\nboard_account_writes_per_minute = 100000";

fn headers(tok: &str, key: Option<&str>) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ];
    if let Some(k) = key {
        h.push(("idempotency-key", k.to_string()));
    }
    h
}

async fn post(app: &Router, tok: &str, key: Option<&str>, path: &str, body: &str) -> Res {
    send(
        app,
        "POST",
        path,
        &headers(tok, key),
        Some(body.to_string()),
    )
    .await
}

async fn add(app: &Router, tok: &str, key: Option<&str>, team: &str, title: &str) -> Res {
    let body = json!({ "title": title, "type": "implement" }).to_string();
    post(app, tok, key, &format!("/v1/teams/{team}/tasks"), &body).await
}

fn replayed(r: &Res) -> bool {
    match r.headers.get("idempotency-replayed") {
        Some(v) => {
            assert_eq!(v, "true");
            true
        }
        None => false,
    }
}

async fn counts(db: &Db) -> (i64, i64, i64, i64) {
    (
        count(db, "SELECT count(*) FROM @@.tasks").await,
        count(db, "SELECT count(*) FROM @@.change_log").await,
        count(db, "SELECT count(*) FROM @@.audit_log").await,
        count(db, "SELECT count(*) FROM @@.task_attempts").await,
    )
}

async fn keys(db: &Db) -> i64 {
    count(db, "SELECT count(*) FROM @@.idempotency_keys").await
}

async fn alice(t: &T) -> (barycenter::accounts::Account, String) {
    let a = account(&t.db, "alice", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    (a, tok)
}

// ── 1. Replay ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_replay_returns_the_first_answer_and_writes_nothing() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    let first = add(&t.app, &tok, Some("add-1"), "alpha", "one").await;
    assert_eq!(first.status, 201, "{}", first.body);
    assert!(!replayed(&first));
    assert_eq!(keys(&t.db).await, 1);
    let before = counts(&t.db).await;
    for _ in 0..2 {
        let again = add(&t.app, &tok, Some("add-1"), "alpha", "one").await;
        assert_eq!(again.status, 201);
        assert!(replayed(&again));
        assert_eq!(again.body, first.body, "the same bytes");
        assert_eq!(again.headers["content-type"], "application/json");
    }
    assert_eq!(
        counts(&t.db).await,
        before,
        "no task, change, audit or attempt"
    );
    // Posts are covered too.
    let p = r#"{"kind":"note","text":"hello"}"#;
    let first = post(&t.app, &tok, Some("post-1"), "/v1/teams/alpha/posts", p).await;
    assert_eq!(first.status, 201, "{}", first.body);
    let before = counts(&t.db).await;
    let again = post(&t.app, &tok, Some("post-1"), "/v1/teams/alpha/posts", p).await;
    assert!(replayed(&again));
    assert_eq!((again.status, again.body), (first.status, first.body));
    assert_eq!(counts(&t.db).await, before);
}

#[tokio::test]
async fn the_same_claim_sent_twice_with_one_key_leaves_one_attempt() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    assert_eq!(add(&t.app, &tok, None, "alpha", "one").await.status, 201);
    let path = "/v1/teams/alpha/tasks/1/claim";
    let first = post(&t.app, &tok, Some("claim-1"), path, "{}").await;
    assert_eq!(first.status, 200, "{}", first.body);
    let epoch = first.json()["leaseEpoch"].as_i64().unwrap();
    let again = post(&t.app, &tok, Some("claim-1"), path, "{}").await;
    assert!(replayed(&again));
    assert_eq!((again.status, &again.body), (first.status, &first.body));
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.task_attempts").await,
        1
    );
    // Hours later the lease is gone: the replay still answers the old claim (same epoch), and
    // the first write with that epoch is refused as lease_lost.
    let r = post(
        &t.app,
        &tok,
        None,
        "/v1/teams/alpha/tasks/1/release",
        &json!({ "leaseEpoch": epoch, "reason": "stop" }).to_string(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let late = post(&t.app, &tok, Some("claim-1"), path, "{}").await;
    assert!(replayed(&late));
    assert_eq!(late.json()["leaseEpoch"], epoch);
    let done = post(
        &t.app,
        &tok,
        None,
        "/v1/teams/alpha/tasks/1/done",
        &json!({ "leaseEpoch": epoch }).to_string(),
    )
    .await;
    assert_eq!(done.status, 409, "{}", done.body);
    assert_eq!(done.json()["error"], "lease_lost", "{}", done.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.task_attempts").await,
        1
    );
}

#[tokio::test]
async fn a_refusal_from_the_board_is_kept_and_replayed() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    assert_eq!(add(&t.app, &tok, None, "alpha", "one").await.status, 201);
    let path = "/v1/teams/alpha/tasks/3/claim";
    let first = post(&t.app, &tok, Some("claim-3"), path, "{}").await;
    assert_eq!(first.status, 404, "{}", first.body);
    assert!(!replayed(&first));
    assert_eq!(keys(&t.db).await, 1);
    for title in ["two", "three"] {
        assert_eq!(add(&t.app, &tok, None, "alpha", title).await.status, 201);
    }
    // Task 3 exists now, but the key answers what it answered.
    let again = post(&t.app, &tok, Some("claim-3"), path, "{}").await;
    assert!(replayed(&again));
    assert_eq!((again.status, &again.body), (first.status, &first.body));
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.task_attempts").await,
        0
    );
    let fresh = post(&t.app, &tok, Some("claim-3b"), path, "{}").await;
    assert_eq!(fresh.status, 200, "{}", fresh.body);
    // Every covered route takes the header and replays what its board logic answered (an
    // answer or a refusal).
    let routes = [
        ("/v1/teams/alpha/tasks/claim-next", "{}"),
        ("/v1/teams/alpha/tasks/2/attempt", r#"{"leaseEpoch":1}"#),
        ("/v1/teams/alpha/tasks/2/supervise", r#"{"action":"take"}"#),
        ("/v1/teams/alpha/tasks/2/force-release", "{}"),
        (
            "/v1/teams/alpha/tasks/2/questions",
            r#"{"leaseEpoch":1,"text":"why?"}"#,
        ),
        (
            "/v1/teams/alpha/tasks/2/questions/1/answer",
            r#"{"text":"yes"}"#,
        ),
        ("/v1/teams/alpha/tasks/2/questions/1/withdraw", "{}"),
        ("/v1/teams/alpha/tasks/2/edit", r#"{"title":"renamed"}"#),
        ("/v1/teams/alpha/tasks/2/block", r#"{"leaseEpoch":1}"#),
        ("/v1/teams/alpha/tasks/2/cancel", "{}"),
        ("/v1/leases/tick", "{}"),
    ];
    for (i, (path, body)) in routes.iter().enumerate() {
        let k = format!("route-{i}");
        let a = post(&t.app, &tok, Some(&k), path, body).await;
        assert!(!replayed(&a), "{path}");
        assert!(a.status.as_u16() < 500, "{path}: {}", a.body);
        let b = post(&t.app, &tok, Some(&k), path, body).await;
        assert!(replayed(&b), "{path}: {} {}", a.status, a.body);
        assert_eq!((a.status, a.body), (b.status, b.body), "{path}");
    }
}

// ── 2. Reuse, accounts, runners ──────────────────────────────────────────

#[tokio::test]
async fn a_key_reused_on_another_request_is_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (a, tok) = alice(&t).await;
    assert_eq!(
        add(&t.app, &tok, Some("k"), "alpha", "one").await.status,
        201
    );
    let (_, tok2) = runner(&t.db, &a, "desktop").await;
    let before = counts(&t.db).await;
    // Another body, another path, another team.
    for r in [
        add(&t.app, &tok, Some("k"), "alpha", "two").await,
        add(&t.app, &tok, Some("k"), "beta", "one").await,
        post(
            &t.app,
            &tok,
            Some("k"),
            "/v1/teams/alpha/posts",
            r#"{"text":"x"}"#,
        )
        .await,
        // The same JSON with other spacing is another request (raw bytes).
        post(
            &t.app,
            &tok,
            Some("k"),
            "/v1/teams/alpha/tasks",
            &format!("{} ", json!({ "title": "one", "type": "implement" })),
        )
        .await,
    ] {
        assert_eq!(r.status, 422, "{}", r.body);
        assert_eq!(r.json()["error"], "idempotency_key_reused");
        assert!(!replayed(&r));
    }
    // Another runner of the same account: its fingerprint differs (a claim answer must never
    // reach a runner that does not hold the lease).
    let r = add(&t.app, &tok2, Some("k"), "alpha", "one").await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(counts(&t.db).await, before);
}

#[tokio::test]
async fn another_account_with_the_same_key_is_independent() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, ta) = alice(&t).await;
    let b = account(&t.db, "bob", false).await;
    let (_, tb) = runner(&t.db, &b, "box").await;
    let ra = add(&t.app, &ta, Some("shared"), "alpha", "one").await;
    let rb = add(&t.app, &tb, Some("shared"), "alpha", "one").await;
    assert_eq!((ra.status.as_u16(), rb.status.as_u16()), (201, 201));
    assert!(!replayed(&rb));
    assert_ne!(ra.json()["task"]["seq"], rb.json()["task"]["seq"]);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.tasks").await, 2);
    assert_eq!(keys(&t.db).await, 2);
    // Each replays its own answer.
    let again = add(&t.app, &tb, Some("shared"), "alpha", "one").await;
    assert!(replayed(&again));
    assert_eq!(again.body, rb.body);
}

#[tokio::test]
async fn a_bad_key_is_refused_and_no_header_means_todays_behaviour() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    let long = "a".repeat(129);
    for bad in ["", "a b", "tab\there", "ключ", long.as_str()] {
        let r = add(&t.app, &tok, Some(bad), "alpha", "one").await;
        assert_eq!(r.status, 400, "{bad:?}: {}", r.body);
        assert_eq!(r.json()["error"], "invalid_idempotency_key");
    }
    let mut two = headers(&tok, Some("one"));
    two.push(("idempotency-key", "two".into()));
    let body = json!({ "title": "one" }).to_string();
    let r = send(&t.app, "POST", "/v1/teams/alpha/tasks", &two, Some(body)).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.tasks").await, 0);
    // The longest key and every visible character are fine.
    let max = "!~".repeat(64);
    assert_eq!(
        add(&t.app, &tok, Some(&max), "alpha", "one").await.status,
        201
    );
    // Without the header: two identical requests are two writes, nothing kept, no header.
    let a = add(&t.app, &tok, None, "alpha", "same").await;
    let b = add(&t.app, &tok, None, "alpha", "same").await;
    assert_eq!((a.status.as_u16(), b.status.as_u16()), (201, 201));
    assert!(!replayed(&a) && !replayed(&b));
    assert_ne!(a.body, b.body);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.tasks").await, 3);
    assert_eq!(keys(&t.db).await, 1);
}

// ── 3. Concurrency and failures ──────────────────────────────────────────

/// Hold the key's advisory lock from outside the server (as a first request in flight would).
async fn hold(db: &Db, account: Uuid, key: &str) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    let mut c = db.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(idempotency::lock_id(&db.schema, account, key))
        .execute(&mut *c)
        .await
        .unwrap();
    c
}

async fn unhold(
    mut c: sqlx::pool::PoolConnection<sqlx::Postgres>,
    db: &Db,
    account: Uuid,
    key: &str,
) {
    let ok: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(idempotency::lock_id(&db.schema, account, key))
        .fetch_one(&mut *c)
        .await
        .unwrap();
    assert!(ok);
}

#[tokio::test]
async fn two_identical_requests_in_flight_make_one_write() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", &format!("{LIMITS}\nlock_timeout_secs = 5")).await;
    let (a, tok) = alice(&t).await;
    let held = hold(&t.db, a.uid, "both").await;
    let spawn = |app: Router, tok: String| {
        tokio::spawn(async move { add(&app, &tok, Some("both"), "alpha", "one").await })
    };
    let one = spawn(t.app.clone(), tok.clone());
    let two = spawn(t.app.clone(), tok.clone());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.tasks").await,
        0,
        "both wait"
    );
    unhold(held, &t.db, a.uid, "both").await;
    let (one, two) = (one.await.unwrap(), two.await.unwrap());
    assert_eq!((one.status.as_u16(), two.status.as_u16()), (201, 201));
    assert_eq!(one.body, two.body);
    assert_eq!(
        [replayed(&one), replayed(&two)]
            .iter()
            .filter(|r| **r)
            .count(),
        1
    );
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.tasks").await, 1);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.change_log").await, 1);
}

#[tokio::test]
async fn a_request_waiting_too_long_for_its_key_gets_in_progress_and_a_busy_answer_is_not_kept() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", &format!("{LIMITS}\nlock_timeout_secs = 1")).await;
    let (a, tok) = alice(&t).await;
    let held = hold(&t.db, a.uid, "slow").await;
    let r = add(&t.app, &tok, Some("slow"), "alpha", "one").await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.json()["error"], "in_progress");
    assert_eq!(r.headers["retry-after"], "1");
    assert_eq!(keys(&t.db).await, 0);
    unhold(held, &t.db, a.uid, "slow").await;
    let r = add(&t.app, &tok, Some("slow"), "alpha", "one").await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(!replayed(&r));
    // 503: the board's tables are locked past lock_timeout on every run; nothing is kept and
    // the same key then runs for real.
    let mut c = t.db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    sqlx::query(&t.db.s("LOCK TABLE @@.tasks IN ACCESS EXCLUSIVE MODE"))
        .execute(&mut *tx)
        .await
        .unwrap();
    let r = add(&t.app, &tok, Some("busy"), "alpha", "two").await;
    assert_eq!(r.status, 503, "{}", r.body);
    tx.rollback().await.unwrap();
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.idempotency_keys WHERE key = 'busy'"
        )
        .await,
        0
    );
    let r = add(&t.app, &tok, Some("busy"), "alpha", "two").await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(!replayed(&r));
}

#[tokio::test]
async fn a_rate_limited_request_is_not_kept_and_a_replay_is_not_charged_as_a_write() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(
        &url,
        "bc_m3e",
        "board_rate_per_minute = 100000\nboard_account_writes_per_minute = 1",
    )
    .await;
    let (_, tok) = alice(&t).await;
    let first = add(&t.app, &tok, Some("w1"), "alpha", "one").await;
    assert_eq!(first.status, 201, "{}", first.body);
    // The account's one write is spent; replays still answer.
    for _ in 0..3 {
        let r = add(&t.app, &tok, Some("w1"), "alpha", "one").await;
        assert_eq!(r.status, 201, "{}", r.body);
        assert!(replayed(&r));
    }
    let r = add(&t.app, &tok, Some("w2"), "alpha", "two").await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.idempotency_keys WHERE key = 'w2'"
        )
        .await,
        0
    );
    assert_eq!(add(&t.app, &tok, None, "alpha", "two").await.status, 429);
}

// ── 4. Expiry, cleanup, size ─────────────────────────────────────────────

async fn age(db: &Db, key: &str) {
    sqlx::query(&db.s(
        "UPDATE @@.idempotency_keys SET created_at = created_at - interval '25 hours' WHERE key = $1",
    ))
    .bind(key)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_key_older_than_a_day_can_be_used_again() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    assert_eq!(
        add(&t.app, &tok, Some("day"), "alpha", "one").await.status,
        201
    );
    age(&t.db, "day").await;
    let r = add(&t.app, &tok, Some("day"), "alpha", "two").await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(!replayed(&r));
    assert_eq!(keys(&t.db).await, 1);
    let again = add(&t.app, &tok, Some("day"), "alpha", "two").await;
    assert!(replayed(&again));
    assert_eq!(again.body, r.body);
}

#[tokio::test]
async fn cleanup_and_the_sweeper_remove_keys_older_than_a_day() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    for k in ["c1", "c2", "c3"] {
        assert_eq!(add(&t.app, &tok, Some(k), "alpha", k).await.status, 201);
    }
    age(&t.db, "c1").await;
    age(&t.db, "c2").await;
    let mut c = t.db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = barycenter::clock::Ctx::read(&mut tx, "test").await.unwrap();
    let n = idempotency::cleanup(&t.db, &mut tx, ctx.now).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(n, 2);
    assert_eq!(keys(&t.db).await, 1);
    age(&t.db, "c3").await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert!(s.ran);
    assert_eq!(s.idempotency_removed, 1);
    assert_eq!(keys(&t.db).await, 0);
}

#[tokio::test]
async fn an_answer_too_large_to_keep_is_not_kept_and_its_retry_runs_again() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    let mut db = Db::connect_lazy(&t.cfg, Mode::Serve);
    db.idempotency_answer_max = 64;
    let db = Arc::new(db);
    let app = app_for(&db, &t.cfg);
    let first = add(&app, &tok, Some("big"), "alpha", "one").await;
    assert_eq!(first.status, 201, "{}", first.body);
    assert!(first.body.len() > 64);
    assert_eq!(keys(&t.db).await, 0);
    let again = add(&app, &tok, Some("big"), "alpha", "one").await;
    assert_eq!(again.status, 201);
    assert!(!replayed(&again));
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.tasks").await, 2);
    // A small answer is kept by the same server.
    let r = post(
        &app,
        &tok,
        Some("small"),
        "/v1/teams/alpha/tasks/9/claim",
        "{}",
    )
    .await;
    assert_eq!(r.status, 404);
    assert!(r.body.len() <= 64, "{}", r.body);
    assert_eq!(keys(&t.db).await, 1);
}

// ── 5. Migration ─────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_14_database_migrates_to_15_with_no_keys() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3e_v14");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 14).await.unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    assert_eq!(keys(&mdb).await, 0);
    let a = Uuid::new_v4();
    let ok = "INSERT INTO @@.idempotency_keys (account_uid, key, fingerprint, status, response, created_at)
              VALUES ($1, 'k-1', decode(repeat('ab', 32), 'hex'), 201, '\\x7b7d'::bytea, now())";
    sqlx::query(&mdb.s(ok))
        .bind(a)
        .execute(&mdb.pool)
        .await
        .unwrap();
    for bad in [
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'a b', decode(repeat('ab', 32), 'hex'), 201, '\\x00'::bytea, now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, '', decode(repeat('ab', 32), 'hex'), 201, '\\x00'::bytea, now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'k-2', decode(repeat('ab', 31), 'hex'), 201, '\\x00'::bytea, now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'k-3', decode(repeat('ab', 32), 'hex'), 500, '\\x00'::bytea, now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'k-4', decode(repeat('ab', 32), 'hex'), 429, '\\x00'::bytea, now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'k-5', decode(repeat('ab', 32), 'hex'), 201, decode(repeat('00', 65537), 'hex'), now())",
        "INSERT INTO @@.idempotency_keys VALUES ($1, 'k-1', decode(repeat('ab', 32), 'hex'), 201, '\\x00'::bytea, now())",
    ] {
        let r = sqlx::query(&mdb.s(bad)).bind(a).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
}

// ── 6. Review follow-ups ─────────────────────────────────────────────────

/// What a team's rows look like (change rows, store task state and lease, open attempts,
/// audit rows): a refused request must leave all of it as it found it.
async fn team_rows(db: &Db, team: &str) -> (i64, Vec<(i64, String, Option<i64>)>, i64, i64) {
    let changes = sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.change_log WHERE team = $1"))
        .bind(team)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let tasks: Vec<(i64, String, Option<i64>)> = sqlx::query_as(&db.s(
        "SELECT t.seq, t.state, t.lease_until FROM @@.tasks t JOIN @@.teams m ON m.uid = t.team_uid
         WHERE m.team = $1 ORDER BY t.seq",
    ))
    .bind(team)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let open: i64 = sqlx::query_scalar(&db.s(
        "SELECT count(*) FROM @@.task_attempts a JOIN @@.task_meta m ON m.task_uid = a.task_uid
         WHERE m.team = $1 AND a.ended_at IS NULL",
    ))
    .bind(team)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    (
        changes,
        tasks,
        open,
        count(db, "SELECT count(*) FROM @@.audit_log").await,
    )
}

#[tokio::test]
async fn a_keyed_refusal_after_a_write_leaves_what_the_same_request_without_a_key_leaves() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3e", LIMITS).await;
    let (_, tok) = alice(&t).await;
    let mut seen = Vec::new();
    for (team, key) in [("plain", None), ("keyed", Some("late-claim"))] {
        // #2 depends on #1 (added while #2 is held), and #2's lease has run out: a claim of #2
        // first expires that lease (a write), then the store refuses it (#1 is not done).
        for title in ["one", "two"] {
            assert_eq!(add(&t.app, &tok, None, team, title).await.status, 201);
        }
        let path = format!("/v1/teams/{team}/tasks/2/claim");
        assert_eq!(post(&t.app, &tok, None, &path, "{}").await.status, 200);
        let dep = post(
            &t.app,
            &tok,
            None,
            &format!("/v1/teams/{team}/tasks/2/dep-add"),
            r#"{"on":1}"#,
        )
        .await;
        assert_eq!(dep.status, 200, "{}", dep.body);
        sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = 2
               AND team_uid = (SELECT uid FROM @@.teams WHERE team = $1)"))
        .bind(team)
        .execute(&t.db.pool)
        .await
        .unwrap();
        let before = team_rows(&t.db, team).await;
        let r = post(&t.app, &tok, key, &path, "{}").await;
        assert!((400..500).contains(&r.status.as_u16()), "{}", r.body);
        assert!(!replayed(&r));
        assert_eq!(team_rows(&t.db, team).await, before, "{team}: nothing kept");
        seen.push((r.status, r.json()["error"].clone(), before));
    }
    assert_eq!(seen[0].0, seen[1].0);
    assert_eq!(seen[0].1, seen[1].1);
    assert_eq!(keys(&t.db).await, 1);
    // The kept refusal is replayed and still writes nothing.
    let before = team_rows(&t.db, "keyed").await;
    let again = post(
        &t.app,
        &tok,
        Some("late-claim"),
        "/v1/teams/keyed/tasks/2/claim",
        "{}",
    )
    .await;
    assert!(replayed(&again));
    assert_eq!(
        (again.status, again.json()["error"].clone()),
        (seen[1].0, seen[1].1.clone())
    );
    assert_eq!(team_rows(&t.db, "keyed").await, before);
}
