//! Stage M3a against a real PostgreSQL: worker writes bound to the runner that holds the open
//! attempt, the complete lease tick, and the sweeper (expiry without readers, rescue of a dead
//! runner's task). Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::sync::Arc;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;
use tokio::sync::Barrier;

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

async fn report(app: &Router, tok: &str, team: &str, seq: i64, body: Value) -> Res {
    call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks/{seq}/attempt"),
        Some(body),
    )
    .await
}

async fn tick(app: &Router, tok: &str, a: &Account, extra: Value) -> Res {
    let mut body = json!({ "alive": [a.uid.to_string()], "leaseMs": 600000 });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    call(app, tok, "POST", "/v1/leases/tick", Some(body)).await
}

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

/// The store's state, owner instance and lease end of a task (read directly: no expiry).
async fn task_row(db: &Db, team: &str, seq: i64) -> (String, Option<String>, Option<i64>) {
    sqlx::query_as(&db.s(
        "SELECT t.state, t.owner_instance, t.lease_until FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND t.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// (outcome, end_reason, runner) of the attempt with this epoch.
async fn attempt_row(
    db: &Db,
    team: &str,
    seq: i64,
    epoch: i64,
) -> (Option<String>, Option<String>, Option<uuid::Uuid>) {
    sqlx::query_as(&db.s(
        "SELECT x.outcome, x.end_reason, x.runner_uid FROM @@.task_attempts x
           JOIN @@.task_meta m ON m.task_uid = x.task_uid
         WHERE m.team = $1 AND m.seq = $2 AND x.lease_epoch = $3",
    ))
    .bind(team)
    .bind(seq)
    .bind(epoch)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// The `task.expired` change rows of a task: their payload `reason`s.
async fn expired_reasons(db: &Db, team: &str, seq: i64) -> Vec<Option<String>> {
    sqlx::query_scalar(&db.s(
        "SELECT payload->>'reason' FROM @@.change_log WHERE team = $1 AND task_seq = $2 AND kind = 'task.expired'
         ORDER BY id",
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

/// Make the attempt's heartbeat and the runner's presence `secs` old (server tables only).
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
        // Both signs of life: the presence report and the token's last use (runners.last_seen_at).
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

/// A server whose rescue comes after `secs`, below the configured minimum (60): the loaded
/// configuration's field is set directly, which only code can do (tests only).
async fn setup_rescue(url: &str, secs: u64, extra: &str) -> T {
    setup_open_with(url, "bc_m3a", extra, |cfg| cfg.rescue_after_secs = secs).await
}

fn presence() -> Value {
    json!({
        "products": ["claude"], "types": ["implement"], "repositories": ["cosmea"],
        "poolMin": 0, "poolMax": 1, "workersIdle": 0, "workersBusy": 1,
        "limited": [], "clientVersion": "0.1.0",
        // Stage M4a: these runners work on other accounts' tasks.
        "accepts": { "scope": "any", "classes": ["read"] },
    })
}

async fn present(app: &Router, tok: &str) {
    let r = call(app, tok, "PUT", "/v1/runner/presence", Some(presence())).await;
    assert!(r.status.is_success(), "{}", r.body);
}

struct Two {
    alice: (Account, String),
    bob: (Account, String),
    bob2: (uuid::Uuid, String),
    bob1: uuid::Uuid,
}

async fn two(t: &T) -> Two {
    let alice = account(&t.db, "alice", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let bob = account(&t.db, "bob", false).await;
    let (b1, tb) = runner(&t.db, &bob, "desktop").await;
    let bob2 = runner(&t.db, &bob, "spare").await;
    Two {
        alice: (alice, ta),
        bob: (bob, tb),
        bob2,
        bob1: b1,
    }
}

// ── 1. Runner binding ────────────────────────────────────────────────────

#[tokio::test]
async fn a_late_submit_with_an_old_epoch_is_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "late";
    let n = add(app, ta, tm, json!({ "title": "late", "review": true })).await;
    let e1 = claim(app, tb, tm, n).await;
    expire(&t.db, tm, n).await;
    // A read expires the lease; the same runner claims again: a new epoch, the old one is dead.
    let r = call(app, ta, "GET", &format!("/v1/teams/{tm}/tasks"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e2 = claim(app, tb, tm, n).await;
    assert_eq!((e1, e2), (1, 2));
    let audits = count(&t.db, "SELECT count(*) FROM @@.audit_log").await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e1, "result": { "summary": "late" } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
        audits
    );
    assert_eq!(task_row(&t.db, tm, n).await.0, "claimed");
}

#[tokio::test]
async fn a_second_runner_of_the_same_account_with_the_current_epoch_is_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb, tb2) = (&t.app, &f.alice.1, &f.bob.1, &f.bob2.1);
    let tm = "bound";
    for (o, body) in [
        ("block", json!({ "reason": "wait" })),
        ("unblock", json!({})),
        ("release", json!({})),
        ("done", json!({ "result": { "summary": "mine" } })),
        ("submit", json!({ "result": { "summary": "mine" } })),
        ("fail", json!({ "error": "mine" })),
    ] {
        let n = add(app, ta, tm, json!({ "title": o, "review": o == "submit" })).await;
        let e = claim(app, tb, tm, n).await;
        if o == "unblock" {
            let r = op(
                app,
                tb,
                tm,
                n,
                "block",
                json!({ "leaseEpoch": e, "reason": "x" }),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.body);
        }
        let before = task_row(&t.db, tm, n).await;
        let audits = count(&t.db, "SELECT count(*) FROM @@.audit_log").await;
        let mut body = body.clone();
        body["leaseEpoch"] = json!(e);
        let r = op(app, tb2, tm, n, o, body.clone()).await;
        assert_eq!(st(&r), (409, "lease_lost".into()), "{o}: {}", r.body);
        assert_eq!(
            count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
            audits,
            "{o}"
        );
        // Nothing moved: same state, same instance, attempt open on the first runner.
        assert_eq!(task_row(&t.db, tm, n).await, before, "{o}");
        assert_eq!(
            attempt_row(&t.db, tm, n, e).await,
            (None, None, Some(f.bob1)),
            "{o}"
        );
        // The holder itself may.
        let r = op(app, tb, tm, n, o, body).await;
        assert_eq!(r.status, 200, "{o}: {}", r.body);
    }
    // The attempt report: the second runner and another account are refused, the holder is not.
    let n = add(app, ta, tm, json!({ "title": "report" })).await;
    let e = claim(app, tb, tm, n).await;
    for tok in [tb2, ta] {
        let r = report(
            app,
            tok,
            tm,
            n,
            json!({ "leaseEpoch": e, "tokens": { "input": 5 } }),
        )
        .await;
        assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    }
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "tokens": { "input": 5 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // After the holder finished, a usage report from the second runner is still refused.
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
    let r = report(
        app,
        tb2,
        tm,
        n,
        json!({ "leaseEpoch": e, "tokens": { "input": 9 } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "tokens": { "input": 9 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── 3. The lease tick ────────────────────────────────────────────────────

#[tokio::test]
async fn a_tick_renews_only_what_it_lists_and_complete_releases_the_rest() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let bob = &f.bob.0;
    let tm = "ticks";
    let n1 = add(app, ta, tm, json!({ "title": "one" })).await;
    let n2 = add(app, ta, tm, json!({ "title": "two" })).await;
    let e1 = claim(app, tb, tm, n1).await;
    let e2 = claim(app, tb, tm, n2).await;
    let before2 = task_row(&t.db, tm, n2).await.2.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Without `complete`: only the listed task is renewed.
    let r = tick(
        app,
        tb,
        bob,
        json!({ "tasks": [{ "team": tm, "seq": n1, "leaseEpoch": e1 }] }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 1, "{}", r.body);
    assert_eq!(r.json()["lost"], json!([]));
    assert_eq!(task_row(&t.db, tm, n2).await.2.unwrap(), before2);

    // An alive-only tick (no tasks, no complete) keeps the old meaning: everything held.
    let r = tick(app, tb, bob, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 2, "{}", r.body);
    assert!(task_row(&t.db, tm, n2).await.2.unwrap() > before2);

    // `complete: true`: #1 renewed, #2 released as not held.
    let r = tick(
        app,
        tb,
        bob,
        json!({ "complete": true, "tasks": [{ "team": tm, "seq": n1, "leaseEpoch": e1 }] }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["renewed"], 1, "{v}");
    assert_eq!(
        v["released"],
        json!([{ "team": tm, "seq": n2, "leaseEpoch": e2, "reason": "not_held" }]),
        "{v}"
    );
    assert_eq!(task_row(&t.db, tm, n2).await.0, "open");
    assert_eq!(
        attempt_row(&t.db, tm, n2, e2).await.0.as_deref(),
        Some("expired")
    );
    assert_eq!(
        attempt_row(&t.db, tm, n2, e2).await.1.as_deref(),
        Some("not_held")
    );
    assert_eq!(
        expired_reasons(&t.db, tm, n2).await,
        vec![Some("not_held".into())]
    );
    // The late worker of #2 is fenced.
    let r = op(
        app,
        tb,
        tm,
        n2,
        "done",
        json!({ "leaseEpoch": e2, "result": { "summary": "late" } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    // A complete tick listing nothing releases everything this runner holds.
    let r = tick(app, tb, bob, json!({ "complete": true })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["released"][0]["seq"], n1, "{}", r.body);
    assert_eq!(task_row(&t.db, tm, n1).await.0, "open");
    // `complete` must be a boolean.
    let r = tick(app, tb, bob, json!({ "complete": "yes" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
}

#[tokio::test]
async fn a_complete_tick_does_not_touch_another_runners_tasks() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb, tb2) = (&t.app, &f.alice.1, &f.bob.1, &f.bob2.1);
    let tm = "sibling";
    // Runner B (`desktop`) holds two tasks, runner A (`spare`) of the same account one.
    let b1 = add(app, ta, tm, json!({ "title": "b1" })).await;
    let b2 = add(app, ta, tm, json!({ "title": "b2" })).await;
    let a1 = add(app, ta, tm, json!({ "title": "a1" })).await;
    let eb1 = claim(app, tb, tm, b1).await;
    let eb2 = claim(app, tb, tm, b2).await;
    let ea1 = claim(app, tb2, tm, a1).await;
    // A lists nothing: only A's own task is released.
    let r = tick(app, tb2, &f.bob.0, json!({ "complete": true })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["released"],
        json!([{ "team": tm, "seq": a1, "leaseEpoch": ea1, "reason": "not_held" }])
    );
    assert_eq!(task_row(&t.db, tm, a1).await.0, "open");
    for (n, e) in [(b1, eb1), (b2, eb2)] {
        assert_eq!(task_row(&t.db, tm, n).await.0, "claimed");
        assert_eq!(
            attempt_row(&t.db, tm, n, e).await,
            (None, None, Some(f.bob1))
        );
    }
    // A naming B's tasks with their current epochs neither renews nor releases them.
    let r = tick(
        app,
        tb2,
        &f.bob.0,
        json!({ "complete": true, "tasks": [{ "team": tm, "seq": b1, "leaseEpoch": eb1 }] }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 0, "{}", r.body);
    assert_eq!(r.json()["lost"][0]["seq"], b1, "{}", r.body);
    assert_eq!(r.json()["released"], json!([]), "{}", r.body);
    // B's own complete tick keeps both.
    let r = tick(
        app,
        tb,
        &f.bob.0,
        json!({ "complete": true, "tasks": [
            { "team": tm, "seq": b1, "leaseEpoch": eb1 }, { "team": tm, "seq": b2, "leaseEpoch": eb2 }] }),
    )
    .await;
    assert_eq!(
        (r.json()["renewed"].clone(), r.json()["released"].clone()),
        (json!(2), json!([])),
        "{}",
        r.body
    );
}

// ── 4. The sweeper ───────────────────────────────────────────────────────

#[tokio::test]
async fn the_sweeper_expires_ran_out_leases_without_any_reader() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "lazy";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    expire(&t.db, tm, n).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert!(s.ran);
    assert_eq!(s.expired, 1, "{s:?}");
    assert_eq!(task_row(&t.db, tm, n).await.0, "open");
    assert_eq!(
        attempt_row(&t.db, tm, n, e).await,
        (
            Some("expired".into()),
            Some("lease_ran_out".into()),
            Some(f.bob1)
        )
    );
    assert_eq!(
        expired_reasons(&t.db, tm, n).await,
        vec![Some("lease_ran_out".into())]
    );
    // A second sweep finds nothing.
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!((s.expired, s.rescued), (0, 0));
}

#[tokio::test]
async fn a_dead_runners_task_is_rescued_by_the_background_sweeper() {
    let Some(url) = pg_url() else { return };
    let t = setup_rescue(&url, 30, "sweep_every_secs = 1").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    present(app, tb).await;
    let tm = "rescue";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // The runner died a minute ago: no heartbeat, no presence; the lease is still valid.
    age(&t.db, tm, n, 60, Some(60)).await;
    let changes_before = count(&t.db, "SELECT count(*) FROM @@.change_log").await;
    barycenter::sweeper::start(&t.db);
    let mut open = false;
    for _ in 0..50 {
        if task_row(&t.db, tm, n).await.0 == "open" {
            open = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(open, "the sweeper did not rescue #{n}");
    assert_eq!(
        attempt_row(&t.db, tm, n, e).await,
        (
            Some("expired".into()),
            Some("runner_gone".into()),
            Some(f.bob1)
        )
    );
    assert_eq!(
        expired_reasons(&t.db, tm, n).await,
        vec![Some("runner_gone".into())]
    );
    assert!(count(&t.db, "SELECT count(*) FROM @@.change_log").await > changes_before);
    // The store recorded a release by the holder (its account, on its runner); the store
    // keeps no release reason, Barycenter keeps it as the attempt's end reason.
    let who: (Option<String>, Option<String>) = sqlx::query_as(&t.db.s(
        "SELECT e.actor_id, e.actor_host FROM @@.task_events e JOIN @@.tasks x ON x.id = e.task_id
         WHERE x.seq = $1 AND e.action = 'release'",
    ))
    .bind(n)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(
        who,
        (Some(f.bob.0.uid.to_string()), Some("desktop".to_string()))
    );
    let audits = audit(&t.db).await;
    assert!(
        audits
            .iter()
            .any(|(a, d)| a == "board.task.rescue" && d["reason"] == "runner_gone"),
        "{audits:?}"
    );
    // The holder's late submit is fenced.
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "late" } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
}

#[tokio::test]
async fn a_live_runner_with_a_slow_tick_is_not_rescued() {
    let Some(url) = pg_url() else { return };
    let t = setup_rescue(&url, 30, "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    present(app, tb).await;
    let tm = "slow";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // The tick is late but the runner reports presence: not rescued.
    age(&t.db, tm, n, 60, None).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 0, "{s:?}");
    assert_eq!(task_row(&t.db, tm, n).await.0, "claimed");
    // Presence stale but heartbeat fresh: not rescued either.
    age(&t.db, tm, n, 0, Some(60)).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 0, "{s:?}");
    assert_eq!(attempt_row(&t.db, tm, n, e).await.0, None);
    // Heartbeat and presence report stale, but the runner's token was used just now (a lead
    // agent over MCP reports no presence): present, not rescued.
    age(&t.db, tm, n, 60, Some(60)).await;
    sqlx::query(
        &t.db
            .s("UPDATE @@.runners SET last_seen_at = clock_timestamp()"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 0, "{s:?}");
    // A runner that never reported presence, whose token is quiet and whose heartbeat is
    // stale is rescued.
    sqlx::query(&t.db.s("DELETE FROM @@.runner_presence"))
        .execute(&t.db.pool)
        .await
        .unwrap();
    age(&t.db, tm, n, 60, Some(60)).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
}

#[tokio::test]
async fn two_sweepers_do_not_release_twice() {
    let Some(url) = pg_url() else { return };
    let t = setup_rescue(&url, 30, "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "twice";
    let mut seqs = Vec::new();
    for i in 0..3 {
        let n = add(app, ta, tm, json!({ "title": format!("t{i}") })).await;
        claim(app, tb, tm, n).await;
        age(&t.db, tm, n, 60, Some(60)).await;
        seqs.push(n);
    }
    // A second server process on the same schema.
    let other = Arc::new(Db::connect_lazy(&t.cfg, barycenter::db::Mode::Serve));
    let gate = Arc::new(Barrier::new(2));
    let mut hs = Vec::new();
    for db in [t.db.clone(), other.clone()] {
        let gate = gate.clone();
        hs.push(tokio::spawn(async move {
            gate.wait().await;
            barycenter::sweeper::sweep_once(&db).await.unwrap()
        }));
    }
    let mut rescued = 0;
    for h in hs {
        rescued += h.await.unwrap().rescued;
    }
    assert_eq!(rescued, 3);
    for n in seqs {
        assert_eq!(task_row(&t.db, tm, n).await.0, "open");
        assert_eq!(expired_reasons(&t.db, tm, n).await.len(), 1);
        let releases: i64 = sqlx::query_scalar(&t.db.s(
            "SELECT count(*) FROM @@.task_events e JOIN @@.tasks x ON x.id = e.task_id
             WHERE x.seq = $1 AND e.action = 'release'",
        ))
        .bind(n)
        .fetch_one(&t.db.pool)
        .await
        .unwrap();
        assert_eq!(releases, 1);
    }
}

// ── 5. Schema v10 ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_9_database_with_open_attempts_migrates_to_10() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3a_v9");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 9).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch)
         VALUES ('t-1', 'alpha', 1, 'implement', 'issuer', $1, 'agent', clock_timestamp(), 1)",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, lease_epoch, claimed_at, last_heartbeat_at,
           task_type, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
         VALUES ('t-1', 1, $1, 1, clock_timestamp(), clock_timestamp(), 'implement', 0, 0, 0, 0)",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let reason: Option<String> =
        sqlx::query_scalar(&mdb.s("SELECT end_reason FROM @@.task_attempts"))
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert_eq!(reason, None);
    // The column refuses what is not a reason code.
    let bad = sqlx::query(&mdb.s("UPDATE @@.task_attempts SET end_reason = 'Not A Code'"))
        .execute(&mdb.pool)
        .await;
    assert!(bad.is_err());
    let idx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_indexes WHERE schemaname = $1 AND indexname = 'task_attempts_open_heartbeat'",
    )
    .bind(&schema)
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(idx, 1);
}

#[tokio::test]
async fn a_lead_agent_that_ticks_alive_only_keeps_its_task() {
    let Some(url) = pg_url() else { return };
    let t = setup_rescue(&url, 2, "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "lead";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // An MCP lead: a runner token, no presence report, alive-only ticks every 0.5 s.
    for _ in 0..8 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let r = tick(app, tb, &f.bob.0, json!({})).await;
        assert_eq!(r.status, 200, "{}", r.body);
        // The token's own last use is throttled to once a minute; only the tick counts here.
        sqlx::query(&t.db.s(
            "UPDATE @@.runners SET last_seen_at = clock_timestamp() - make_interval(secs => 600)",
        ))
        .execute(&t.db.pool)
        .await
        .unwrap();
        let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
        assert_eq!(s.rescued, 0, "{s:?}");
    }
    assert_eq!(task_row(&t.db, tm, n).await.0, "claimed");
    assert_eq!(attempt_row(&t.db, tm, n, e).await.0, None);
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
}

#[tokio::test]
async fn duplicate_tick_entries_count_once() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "dupes";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let entry = json!({ "team": tm, "seq": n, "leaseEpoch": e });
    for complete in [false, true] {
        let r = tick(
            app,
            tb,
            &f.bob.0,
            json!({ "complete": complete, "tasks": [entry, entry, entry] }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.json()["renewed"], 1, "{}", r.body);
        assert_eq!(r.json()["lost"], json!([]), "{}", r.body);
    }
    assert_eq!(task_row(&t.db, tm, n).await.0, "claimed");
}

/// The tick checks its entries without the team lock; when the task is released between that
/// check and the renewal, the entry must come back in `lost`, never as silently renewed.
#[tokio::test]
async fn a_task_released_while_the_tick_runs_is_lost_not_renewed() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "between";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // Another transaction holds the task row (as a rescue would) while the tick starts.
    let mut other = t.db.pool.begin().await.unwrap();
    let uid: String = sqlx::query_scalar(&t.db.s(
        "SELECT t.id FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND t.seq = $2 FOR UPDATE OF t",
    ))
    .bind(tm)
    .bind(n)
    .fetch_one(&mut *other)
    .await
    .unwrap();
    let (app2, tb2, bob) = (t.app.clone(), tb.clone(), f.bob.0.clone());
    let entry = json!({ "team": tm, "seq": n, "leaseEpoch": e });
    let ticking =
        tokio::spawn(async move { tick(&app2, &tb2, &bob, json!({ "tasks": [entry] })).await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // What a release does to the store row and the attempt (test-only emulation), then commit.
    sqlx::query(&t.db.s(
        "UPDATE @@.tasks SET state = 'open', owner_id = NULL, owner_name = NULL, owner_host = NULL,
           owner_instance = NULL, lease_until = NULL WHERE id = $1",
    ))
    .bind(&uid)
    .execute(&mut *other)
    .await
    .unwrap();
    sqlx::query(&t.db.s(
        "UPDATE @@.task_attempts SET ended_at = clock_timestamp(), outcome = 'expired', end_reason = 'runner_gone'
         WHERE task_uid = $1 AND ended_at IS NULL",
    ))
    .bind(&uid)
    .execute(&mut *other)
    .await
    .unwrap();
    other.commit().await.unwrap();
    let r = ticking.await.unwrap();
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 0, "{}", r.body);
    assert_eq!(r.json()["lost"][0]["seq"], n, "{}", r.body);
    assert_eq!(task_row(&t.db, tm, n).await.0, "open");
}

/// A tick and a sweep at once: whichever wins, the answer and the board agree (not lost ⇔
/// still claimed).
#[tokio::test]
async fn a_tick_racing_a_sweep_never_claims_a_rescued_task() {
    let Some(url) = pg_url() else { return };
    let t = setup_rescue(&url, 30, "").await;
    let f = two(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "race";
    for i in 0..8 {
        let n = add(app, ta, tm, json!({ "title": format!("r{i}") })).await;
        let e = claim(app, tb, tm, n).await;
        age(&t.db, tm, n, 60, Some(60)).await;
        let gate = Arc::new(Barrier::new(2));
        let (db, g1) = (t.db.clone(), gate.clone());
        let sweep = tokio::spawn(async move {
            g1.wait().await;
            barycenter::sweeper::sweep_once(&db).await.unwrap()
        });
        let (app2, tb2, bob, g2) = (t.app.clone(), tb.clone(), f.bob.0.clone(), gate.clone());
        let entry = json!({ "team": tm, "seq": n, "leaseEpoch": e });
        let ticking = tokio::spawn(async move {
            g2.wait().await;
            tick(&app2, &tb2, &bob, json!({ "tasks": [entry] })).await
        });
        let s = sweep.await.unwrap();
        let r = ticking.await.unwrap();
        assert_eq!(r.status, 200, "{}", r.body);
        let lost = !r.json()["lost"].as_array().unwrap().is_empty();
        let state = task_row(&t.db, tm, n).await.0;
        assert_eq!(lost, state == "open", "round {i}: {s:?} {} {state}", r.body);
        assert_eq!(lost, s.rescued == 1, "round {i}: {s:?} {}", r.body);
    }
}

/// A sweep that panics while holding the sweep lock must not leave the lock held by a pooled
/// connection: another replica sweeps again soon after.
#[tokio::test]
async fn a_panicking_sweep_does_not_keep_the_sweep_lock() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3a", "").await;
    let db = t.db.clone();
    let h = tokio::spawn(async move {
        let lock = barycenter::sweeper::SweepLock::take(&db).await.unwrap();
        assert!(lock.is_some());
        panic!("a sweep goes wrong");
    });
    assert!(h.await.unwrap_err().is_panic());
    // The same process keeps its pool; a second replica (its own pool) must get the lock.
    let other = Arc::new(Db::connect_lazy(&t.cfg, barycenter::db::Mode::Serve));
    let mut ran = false;
    for _ in 0..40 {
        if barycenter::sweeper::sweep_once(&other).await.unwrap().ran {
            ran = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ran, "the panicked sweep's lock is still held");
    // And this process sweeps too.
    assert!(barycenter::sweeper::sweep_once(&t.db).await.unwrap().ran);
}
