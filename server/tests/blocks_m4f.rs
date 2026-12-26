//! Stage M4f against a real PostgreSQL: personal block lists (both directions), suspension
//! releasing leases, the automatic pause of foreign claiming, and the score-based priority
//! rules (off by default). Two accounts in one team; plain `setup` (the server's real
//! defaults). Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).
#![allow(dead_code)]

mod support;

use std::time::Duration;

use axum::Router;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;
use uuid::Uuid;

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
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
}

async fn next(app: &Router, tok: &str, team: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/claim-next");
    call(app, tok, "POST", &path, Some(body)).await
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

async fn attempts(app: &Router, tok: &str, team: &str, seq: i64) -> Vec<Value> {
    let path = format!("/v1/teams/{team}/tasks/{seq}/attempts");
    let r = call(app, tok, "GET", &path, None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["attempts"].as_array().unwrap().clone()
}

fn code(r: &Res) -> (u16, String) {
    let e = r.json()["error"].as_str().unwrap_or("").to_string();
    (r.status.as_u16(), e)
}

/// A presence report with the given extra fields (`accepts`, `isolation`, `poolMax`).
async fn present(app: &Router, tok: &str, extra: Value) -> Res {
    let mut body = json!({
        "products": ["claude"], "types": ["implement", "research"], "poolMin": 0, "poolMax": 4,
        "clientVersion": "0.1.0",
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    call(app, tok, "PUT", "/v1/runner/presence", Some(body)).await
}

/// Alice (A) and Bob (B), one runner each; B's runner accepts every foreign class.
struct Two {
    t: T,
    alice: barycenter::accounts::Account,
    bob: barycenter::accounts::Account,
    ta: String,
    tb: String,
    ra: Uuid,
    rb: Uuid,
}

async fn two(url: &str, edit: impl FnOnce(&mut barycenter::config::Config)) -> Two {
    let t = setup_with(url, "bc_m4f", "", edit).await;
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let (ra, ta) = runner(&t.db, &alice, "laptop").await;
    let (rb, tb) = runner(&t.db, &bob, "desktop").await;
    let r = present(&t.app, &tb, accepts_all()).await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = present(&t.app, &ta, accepts_all()).await;
    assert!(r.status.is_success(), "{}", r.body);
    Two {
        t,
        alice,
        bob,
        ta,
        tb,
        ra,
        rb,
    }
}

fn accepts_all() -> Value {
    json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" })
}

/// A foreign-claimable task (scope any, class read).
async fn any_task(app: &Router, tok: &str, team: &str, title: &str) -> i64 {
    add(
        app,
        tok,
        team,
        json!({ "title": title, "type": "research", "scope": "any", "capability": "read" }),
    )
    .await
}

async fn block(app: &Router, tok: &str, who: Uuid, direction: Option<&str>) -> Res {
    let mut body = json!({ "account": who.to_string() });
    if let Some(d) = direction {
        body["direction"] = json!(d);
    }
    call(app, tok, "POST", "/v1/me/blocks", Some(body)).await
}

async fn unblock(app: &Router, tok: &str, who: Uuid, direction: Option<&str>) -> Res {
    let q = direction
        .map(|d| format!("?direction={d}"))
        .unwrap_or_default();
    call(app, tok, "DELETE", &format!("/v1/me/blocks/{who}{q}"), None).await
}

async fn blocks_of(app: &Router, tok: &str) -> Vec<Value> {
    let r = call(app, tok, "GET", "/v1/me/blocks", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["blocks"].as_array().unwrap().clone()
}

/// Poll `f` until it is true (at most ~5 s).
async fn until<F, Fut>(mut f: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if f().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

// ── A. Block lists ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_blocked_pair_never_matches_either_way() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "blk");
    let n = any_task(app, ta, tm, "a1").await;
    // Issuer direction: Alice's tasks never go to Bob's runners.
    let r = block(app, ta, f.bob.uid, Some("issuer")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Review fix: Bob is not told that Alice blocked him: the ordinary out-of-scope answer.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(
        !r.body.contains("alice"),
        "the refusal names nobody: {}",
        r.body
    );
    assert!(!r.body.contains("block"), "{}", r.body);
    let own = add(
        app,
        ta,
        tm,
        json!({ "title": "own-only", "type": "research", "capability": "read" }),
    )
    .await;
    let plain = op(app, tb, tm, own, "claim", json!({})).await;
    assert_eq!(code(&plain), code(&r), "{} vs {}", plain.body, r.body);
    let keys = |v: &Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(keys(&plain.json()), keys(&r.json()));
    for body in [json!({}), json!({ "type": "research" })] {
        let r = next(app, tb, tm, body).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.json()["task"].is_null(), "{}", r.body);
    }
    // Lifted: Bob may claim again.
    let r = unblock(app, ta, f.bob.uid, None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["blocks"].as_array().unwrap().is_empty());
    // Executor direction: Bob's runners never take Alice's tasks.
    let r = block(app, tb, f.alice.uid, Some("executor")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "blocked".into()), "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert!(r.json()["task"].is_null(), "{}", r.body);
    // Bob's executor block says nothing about Bob's tasks on Alice's runners.
    let m = any_task(app, tb, tm, "b1").await;
    let r = op(app, ta, tm, m, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Lifted: the task is Bob's to take.
    let r = unblock(app, tb, f.alice.uid, Some("executor")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
    // Bob's own executor block is his to know: 403 `blocked`, for every runner of his.
    let r = block(app, tb, f.alice.uid, Some("executor")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, tb2) = runner(&f.t.db, &f.bob, "second").await;
    assert!(present(app, &tb2, accepts_all()).await.status.is_success());
    let n2 = any_task(app, ta, tm, "a2").await;
    for tok in [tb.as_str(), tb2.as_str()] {
        let r = op(app, tok, tm, n2, "claim", json!({})).await;
        assert_eq!(code(&r), (403, "blocked".into()), "{}", r.body);
    }
    // claim-next skips the blocked foreign task and picks Bob's own one waiting behind it.
    let mine = any_task(app, tb, tm, "bob's own").await;
    let r = next(app, &tb2, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], mine, "{}", r.body);
}

#[tokio::test]
async fn blocks_leave_own_tasks_alone_and_each_account_sees_only_its_own() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "own");
    // Alice blocks Bob both ways (the default), twice (no duplicate rows).
    for _ in 0..2 {
        let r = block(app, ta, f.bob.uid, None).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let mine = blocks_of(app, ta).await;
    assert_eq!(mine.len(), 2, "{mine:?}");
    assert!(mine
        .iter()
        .all(|b| b["account"]["uid"] == f.bob.uid.to_string()));
    let mut dirs: Vec<&str> = mine
        .iter()
        .map(|b| b["direction"].as_str().unwrap())
        .collect();
    dirs.sort();
    assert_eq!(dirs, vec!["executor", "issuer"]);
    // Bob cannot see that Alice blocked him.
    assert!(blocks_of(app, tb).await.is_empty());
    // Own tasks are untouched: each account's own runner claims its own task.
    let a = any_task(app, ta, tm, "alice's").await;
    let b = any_task(app, tb, tm, "bob's").await;
    let r = op(app, ta, tm, a, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], b, "{}", r.body);
    // Refusals: oneself, an unknown account, a bad direction.
    let r = block(app, ta, f.alice.uid, None).await;
    assert_eq!(r.status, 422, "{}", r.body);
    let r = block(app, ta, Uuid::new_v4(), None).await;
    assert_eq!(r.status, 404, "{}", r.body);
    let r = block(app, ta, f.bob.uid, Some("sideways")).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // The audit trail has the block.
    assert!(audit(&f.t.db)
        .await
        .iter()
        .any(|(a, d)| a == "account.block" && d["blocked"] == f.bob.uid.to_string()));
}

// ── B. Suspension ────────────────────────────────────────────────────────

/// An admin's suspension through the API, from the admin's browser session (admin routes refuse
/// a runner's token while sign-in is on).
async fn suspend(app: &Router, admin_cookie: &str, who: Uuid) {
    let until = barycenter::clock::rfc3339_auto(
        &(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
    );
    let path = format!("/v1/admin/accounts/{who}/suspend");
    let h = vec![
        ("cookie", admin_cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(admin_cookie)),
    ];
    let body = json!({ "until": until, "reason": "test" }).to_string();
    let r = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

async fn failures_of(db: &Db, subject: Uuid) -> i64 {
    sqlx::query_scalar(
        &db.s("SELECT coalesce(sum(counted), 0)::bigint FROM @@.failure_counts WHERE subject = $1"),
    )
    .bind(subject)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn suspension_frees_leases_within_one_sweep_refuses_claims_and_posts_and_counts_nothing() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm, db) = (&f.t.app, &f.ta, &f.tb, "susp", &f.t.db);
    let root = account(db, "root", true).await;
    let troot = session(db, &root, "ops").await;
    let n = any_task(app, ta, tm, "alice's").await;
    let m = any_task(app, tb, tm, "bob's").await;
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tb, tm, m, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Nothing to release before the suspension.
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.suspended_released, 0, "{s:?}");
    suspend(app, &troot, f.bob.uid).await;
    // Claims and posts are refused while suspended.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        Some(json!({ "kind": "note", "text": "still here" })),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks"),
        Some(json!({ "title": "more" })),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    // One sweep releases both open attempts (the foreign one and its own).
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.suspended_released, 2, "{s:?}");
    for seq in [n, m] {
        let t = show(app, ta, tm, seq).await;
        assert_eq!(t["state"], "open", "{t}");
        assert_eq!(t["failuresSinceReset"], 0, "{t}");
        let a = attempts(app, ta, tm, seq).await;
        assert_eq!(a[0]["endReason"], "account_suspended", "{a:?}");
    }
    // No failure counted against the suspended account or its runner.
    assert_eq!(failures_of(db, f.bob.uid).await, 0);
    assert_eq!(failures_of(db, f.rb).await, 0);
    assert!(audit(db)
        .await
        .iter()
        .any(|(a, d)| a == "board.task.suspended_release" && d["reason"] == "account_suspended"));
    // A second sweep finds nothing; Alice's runner takes her task back.
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.suspended_released, 0, "{s:?}");
    let r = op(app, ta, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── C. Automatic pause ───────────────────────────────────────────────────

/// Bob's runner claims Alice's task `n` and fails it.
async fn claim_and_fail(app: &Router, tb: &str, tm: &str, n: i64) {
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = r.json()["leaseEpoch"].as_i64().unwrap();
    let r = op(
        app,
        tb,
        tm,
        n,
        "fail",
        json!({ "leaseEpoch": e, "error": "broke" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

async fn pauses(app: &Router, tok: &str) -> Value {
    let r = call(app, tok, "GET", "/v1/me/pauses", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

#[tokio::test]
async fn a_paused_runner_cannot_claim_foreign_tasks_but_can_claim_its_own_until_the_pause_ends() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |c| c.pause.failures = 2).await;
    let (app, ta, tb, tm, db) = (&f.t.app, &f.ta, &f.tb, "pause", &f.t.db);
    // Bob's own failures never count toward a pause.
    for i in 0..3 {
        let own = any_task(app, tb, tm, &format!("own {i}")).await;
        claim_and_fail(app, tb, tm, own).await;
    }
    assert_eq!(pauses(app, tb).await["account"]["paused"], false);
    // A success in between starts the streak again.
    let a = any_task(app, ta, tm, "a").await;
    claim_and_fail(app, tb, tm, a).await;
    let ok = any_task(app, ta, tm, "ok").await;
    let e = op(app, tb, tm, ok, "claim", json!({})).await.json()["leaseEpoch"].clone();
    let r = op(
        app,
        tb,
        tm,
        ok,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "done" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(pauses(app, tb).await["account"]["foreignStreak"], 0);
    // Two consecutive foreign failures pause the runner and the account.
    let b = any_task(app, ta, tm, "b").await;
    claim_and_fail(app, tb, tm, b).await;
    let c = any_task(app, ta, tm, "c").await;
    claim_and_fail(app, tb, tm, c).await;
    let p = pauses(app, tb).await;
    assert_eq!(p["account"]["paused"], true, "{p}");
    assert_eq!(p["runners"][0]["paused"], true, "{p}");
    assert_eq!(p["runners"][0]["reason"], "failed", "{p}");
    // Nobody else sees Bob's pause through this route.
    assert_eq!(pauses(app, ta).await["account"]["paused"], false);
    // Foreign: refused (direct) and skipped (next). Own: claimed.
    let d = any_task(app, ta, tm, "d").await;
    let r = op(app, tb, tm, d, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "paused".into()), "{}", r.body);
    let mine = any_task(app, tb, tm, "mine").await;
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], mine, "{}", r.body);
    // Alice's runner is not paused.
    let r = op(app, ta, tm, d, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(
        app,
        ta,
        tm,
        d,
        "release",
        json!({ "leaseEpoch": r.json()["leaseEpoch"] }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The audit trail has the pauses.
    let acts: Vec<String> = audit(db).await.into_iter().map(|(a, _)| a).collect();
    assert!(acts.contains(&"runner.paused".to_string()), "{acts:?}");
    assert!(acts.contains(&"account.paused".to_string()), "{acts:?}");
    // The pause lasts pause_secs from when it started; let it run out.
    let len: f64 = sqlx::query_scalar(&db.s(
        "SELECT extract(epoch FROM paused_until - paused_at)::float8 FROM @@.failure_counts WHERE kind = 'runner' AND subject = $1",
    ))
    .bind(f.rb)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(len, db.pause.pause_secs as f64);
    sqlx::query(&db.s(
        "UPDATE @@.failure_counts SET paused_at = paused_at - make_interval(secs => $1),
           paused_until = paused_until - make_interval(secs => $1) WHERE paused_until IS NOT NULL",
    ))
    .bind(db.pause.pause_secs as f64 + 1.0)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(until(|| async { op(app, tb, tm, d, "claim", json!({})).await.status == 200 }).await);
    assert_eq!(pauses(app, tb).await["account"]["paused"], false);
}

// ── D. Priority (off by default) ─────────────────────────────────────────

/// Move the task's creation back by `secs` (as if it had waited that long).
async fn age(db: &Db, team: &str, seq: i64, secs: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.tasks t SET created_at = t.created_at - $3 FROM @@.teams tm
         WHERE tm.uid = t.team_uid AND tm.team = $1 AND t.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .bind(secs * 1000)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn with_priority_off_nothing_score_based_applies() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "off");
    assert!(!f.t.db.priority.enabled);
    // A high min_gravity, no budget (probation would refuse), brand new (window): all ignored.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "scope": "any", "capability": "read", "minGravity": 1000 }),
    )
    .await;
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
}

#[tokio::test]
async fn probation_caps_the_budget_and_min_gravity_refuses_low_scores() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |c| {
        c.priority.enabled = true;
        c.priority.window_secs = 0;
        c.priority.probation_max_tokens = 1000;
    })
    .await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "prob");
    // Bob has no scored events: probation. No budget, or one over the cap: refused.
    let none = any_task(app, ta, tm, "no budget").await;
    let big = add(
        app,
        ta,
        tm,
        json!({ "title": "big", "scope": "any", "capability": "read",
        "budget": { "maxTokens": 1001 } }),
    )
    .await;
    let small = add(
        app,
        ta,
        tm,
        json!({ "title": "small", "scope": "any", "capability": "read",
        "budget": { "maxTokens": 1000 } }),
    )
    .await;
    for n in [none, big] {
        let r = op(app, tb, tm, n, "claim", json!({})).await;
        assert_eq!(code(&r), (403, "probation".into()), "{}", r.body);
    }
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], small, "{}", r.body);
    // Own tasks are untouched by probation.
    let r = op(app, ta, tm, none, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // min_gravity: Bob's score is 0.
    let high = add(
        app,
        ta,
        tm,
        json!({ "title": "high", "scope": "any", "capability": "read",
        "budget": { "maxTokens": 10 }, "minGravity": 5 }),
    )
    .await;
    let r = op(app, tb, tm, high, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "below_min_gravity".into()), "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert!(r.json()["task"].is_null(), "{}", r.body);
    // The issuer lowers it: claimable.
    let r = op(app, ta, tm, high, "edit", json!({ "minGravity": "none" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tb, tm, high, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn the_priority_window_cannot_be_skipped_by_a_direct_claim() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |c| {
        c.priority.enabled = true;
        c.priority.window_secs = 300;
        c.gravity.probation_tasks = 0;
    })
    .await;
    let (app, ta, tb, tm, db) = (&f.t.app, &f.ta, &f.tb, "win", &f.t.db);
    let n = any_task(app, ta, tm, "fresh").await;
    // Bob's score (0) is below window_min_points: not inside the window.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "priority_window".into()), "{}", r.body);
    let r = next(app, tb, tm, json!({})).await;
    assert!(r.json()["task"].is_null(), "{}", r.body);
    // Alice's own runner is not held back.
    let own = any_task(app, ta, tm, "own").await;
    let r = op(app, ta, tm, own, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Once the window has passed, the task is open to all.
    age(db, tm, n, 301).await;
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
}

// ── Migration v20 → v21 ──────────────────────────────────────────────────

#[tokio::test]
async fn a_version_20_database_upgrades_to_21_and_keeps_its_counts() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4f_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 20).await.unwrap();
    let bob = account(&mdb, "bob", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.failure_counts (kind, subject, counted, foreign_counted) VALUES ('account', $1, 4, 2)",
    ))
    .bind(bob.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, written_by, created_at, lease_epoch, issuer_account_uid)
         VALUES ('u1', 'old', 1, 'implement', 'agent', clock_timestamp(), 0, $1)",
    ))
    .bind(bob.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![21, 22, 23, 24, 25, 26]
    );
    // Counts kept, no streak and no pause; the old task has no min_gravity; no blocks.
    let (counted, streak, paused): (i64, i32, Option<time::OffsetDateTime>) =
        sqlx::query_as(&mdb.s(
            "SELECT counted, foreign_streak, paused_until FROM @@.failure_counts WHERE subject = $1",
        ))
        .bind(bob.uid)
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!((counted, streak, paused), (4, 0, None));
    let min: Option<i64> = sqlx::query_scalar(
        &mdb.s("SELECT min_gravity_micros FROM @@.task_meta WHERE task_uid = 'u1'"),
    )
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(min, None);
    assert_eq!(
        count(&mdb, "SELECT count(*) FROM @@.account_blocks").await,
        0
    );
    // Blocking oneself is refused by the table itself.
    let r = sqlx::query(&mdb.s(
        "INSERT INTO @@.account_blocks (account_uid, blocked_uid, direction, created_at) VALUES ($1, $1, 'issuer', clock_timestamp())",
    ))
    .bind(bob.uid)
    .execute(&mdb.pool)
    .await;
    assert!(r.is_err());
    mdb.pool.close().await;
}

// ── Review fixes ─────────────────────────────────────────────────────────

async fn release_with(app: &Router, tok: &str, tm: &str, n: i64, e: i64, reason: &str) {
    let r = op(
        app,
        tok,
        tm,
        n,
        "release",
        json!({ "leaseEpoch": e, "reason": reason }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

async fn claim_epoch(app: &Router, tok: &str, tm: &str, n: i64) -> i64 {
    let r = op(app, tok, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

#[tokio::test]
async fn issuer_caused_ends_never_raise_the_pause_streak() {
    let Some(url) = pg_url() else { return };
    // One bad end would pause at once.
    let f = two(&url, |c| c.pause.failures = 1).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "trap");
    // base_ref_missing and base_tree_refused: what the issuer put on the task.
    for (text, want) in [
        ("base ref not found on the remote", "base_ref_missing"),
        (
            "base tree refused (too large, submodules or links leaving it)",
            "base_tree_refused",
        ),
    ] {
        let n = any_task(app, ta, tm, want).await;
        let e = claim_epoch(app, tb, tm, n).await;
        release_with(app, tb, tm, n, e, text).await;
        let a = attempts(app, ta, tm, n).await;
        assert_eq!(a[0]["endReason"], want, "{a:?}");
        let p = pauses(app, tb).await;
        assert_eq!(p["account"]["paused"], false, "{want}: {p}");
        assert_eq!(p["runners"][0]["foreignStreak"], 0, "{want}: {p}");
    }
    // budget_exceeded: the task's own budget crossed (the server ends the lease).
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "tiny", "type": "research", "scope": "any",
        "capability": "read", "budget": { "maxTokens": 10 } }),
    )
    .await;
    let e = claim_epoch(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "attempt",
        json!({ "leaseEpoch": e, "model": "m-1", "costUsdEstimate": 0.0,
        "tokens": { "input": 11, "output": 0, "cacheRead": 0, "cacheWrite": 0 } }),
    )
    .await;
    assert_eq!(
        r.json()["attempt"]["endReason"],
        "budget_exceeded",
        "{}",
        r.body
    );
    let p = pauses(app, tb).await;
    assert_eq!(p["account"]["paused"], false, "{p}");
    assert_eq!(p["runners"][0]["foreignStreak"], 0, "{p}");
    // The control: the worker's own crash pauses at once.
    let n = any_task(app, ta, tm, "crash").await;
    let e = claim_epoch(app, tb, tm, n).await;
    release_with(app, tb, tm, n, e, "worker crashed").await;
    assert_eq!(pauses(app, tb).await["account"]["paused"], true);
}

#[tokio::test]
async fn a_suspended_accounts_lease_that_runs_out_first_is_not_counted() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm, db) = (&f.t.app, &f.ta, &f.tb, "short", &f.t.db);
    let root = account(db, "root", true).await;
    let troot = session(db, &root, "ops").await;
    let n = any_task(app, ta, tm, "short lease").await;
    claim_epoch(app, tb, tm, n).await;
    suspend(app, &troot, f.bob.uid).await;
    // The lease runs out before any sweep; a reader's expiry reaches it first.
    sqlx::query(&db.s(
        "UPDATE @@.tasks t SET lease_until = 1 FROM @@.teams tm WHERE tm.uid = t.team_uid AND tm.team = $1 AND t.seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .execute(&db.pool)
    .await
    .unwrap();
    let r = call(app, ta, "GET", &format!("/v1/teams/{tm}/tasks"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let a = attempts(app, ta, tm, n).await;
    assert_eq!(a[0]["endReason"], "account_suspended", "{a:?}");
    assert_eq!(show(app, ta, tm, n).await["failuresSinceReset"], 0);
    assert_eq!(failures_of(db, f.bob.uid).await, 0);
    assert_eq!(failures_of(db, f.rb).await, 0);
}

#[tokio::test]
async fn only_the_issuer_lowers_or_clears_min_gravity() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "mg");
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "decider": format!("lead:{}", f.bob.uid),
        "minGravity": 5 }),
    )
    .await;
    for v in [json!("none"), json!(4)] {
        let r = op(app, tb, tm, n, "edit", json!({ "minGravity": v })).await;
        assert_eq!(r.status, 403, "{v}: {}", r.body);
    }
    let r = op(app, tb, tm, n, "edit", json!({ "minGravity": 6 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, ta, tm, n, "edit", json!({ "minGravity": "none" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
}
