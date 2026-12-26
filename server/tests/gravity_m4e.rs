//! Stage M4e against a real PostgreSQL: gravity scores from the ledger. Plain `setup` (the
//! server's real defaults): alice issues tasks another account may run, bob's runner opts in
//! through the real presence API, outcomes go through the real board API, scores are read
//! through `GET /v1/gravity/scores[/{subject}]`. Rows written straight into `gravity_events`
//! stand for what the server wrote at another time (decay, old schema); the API never takes
//! them from a client. Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;
use time::{Duration, OffsetDateTime};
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

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
}

async fn add(app: &Router, tok: &str, team: &str, extra: Value) -> i64 {
    let mut body = json!({ "title": "g", "type": "research", "scope": "any",
                           "capability": "read", "review": true });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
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

async fn claim(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

async fn submit(app: &Router, tok: &str, team: &str, seq: i64) {
    let e = claim(app, tok, team, seq).await;
    let body = json!({ "result": { "summary": "did it" }, "leaseEpoch": e });
    let r = op(app, tok, team, seq, "submit", body).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

async fn decide(app: &Router, tok: &str, team: &str, seq: i64, what: &str) {
    let r = op(app, tok, team, seq, what, json!({ "reason": "judged" })).await;
    assert_eq!(r.status, 200, "{what}: {}", r.body);
}

async fn scores(app: &Router, tok: &str, query: &str) -> Value {
    let r = call(app, tok, "GET", &format!("/v1/gravity/scores{query}"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains('@'), "no email anywhere: {}", r.body);
    r.json()
}

/// One subject's score; checks that its events add up to it exactly.
async fn subject(app: &Router, tok: &str, id: &str) -> Value {
    let r = call(app, tok, "GET", &format!("/v1/gravity/scores/{id}"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains('@'), "no email anywhere: {}", r.body);
    let v = r.json();
    let sum: i64 = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["micros"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, v["scoreMicros"].as_i64().unwrap(), "{v}");
    v
}

fn rules(v: &Value) -> Vec<(String, String)> {
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_string(),
                e["rule"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

const P: i64 = 1_000_000;

/// `micros` is `points` minus at most the decay of a few minutes.
fn near(micros: i64, points: f64) {
    let want = (points * P as f64) as i64;
    assert!(
        (micros - want).abs() <= 2_000,
        "{micros} is not about {want}"
    );
}

/// Two reads of one score: each read decays to its own "now", so they may differ by a few
/// millionths (seen in CI: 17499999 and 17500000).
fn same_score(a: &Value, b: &Value) {
    let (a, b) = (a.as_i64().unwrap(), b.as_i64().unwrap());
    assert!((a - b).abs() <= 2_000, "{a} is not about {b}");
}

struct Team {
    t: T,
    alice: (Account, String),
    bob: (Account, String),
    bob_runner: Uuid,
    carol: (Account, String),
    dave: (Account, String),
}

async fn team(url: &str) -> Team {
    // Stage M4f: these scenarios fail another account's tasks on purpose; the automatic pause
    // would stop them, so it is off here (`[pause] failures = 0`).
    let t = setup_with(url, "bc_m4e", "", |c| c.pause.failures = 0).await;
    let mut out = Vec::new();
    for (nick, host) in [
        ("alice", "laptop"),
        ("bob", "desktop"),
        ("carol", "studio"),
        ("dave", "attic"),
    ] {
        let a = account(&t.db, nick, false).await;
        let (r, tok) = runner(&t.db, &a, host).await;
        out.push((a, tok, r));
    }
    let body = json!({
        "products": ["claude"], "types": ["implement", "research"], "poolMin": 0, "poolMax": 8,
        "clientVersion": "0.1.0", "accepts": { "scope": "any", "classes": ["read"] },
    });
    let r = call(&t.app, &out[1].1, "PUT", "/v1/runner/presence", Some(body)).await;
    assert!(r.status.is_success(), "{}", r.body);
    let bob_runner = out[1].2;
    let mut it = out.into_iter().map(|(a, t, _)| (a, t));
    Team {
        t,
        alice: it.next().unwrap(),
        bob: it.next().unwrap(),
        bob_runner,
        carol: it.next().unwrap(),
        dave: it.next().unwrap(),
    }
}

async fn db_now(db: &Db) -> OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// A ledger row as the server writes it (the test stands in for the server at `at`).
#[allow(clippy::too_many_arguments)]
async fn event(
    db: &Db,
    at: OffsetDateTime,
    worker: Uuid,
    kind: &str,
    task: &str,
    actor: Option<Uuid>,
    detail: Value,
) {
    sqlx::query(&db.s(
        "INSERT INTO @@.gravity_events (at, account_uid, kind, team, task_uid, task_seq, task_type,
           actor_account_uid, detail, product, model, is_foreign, first_submission)
         VALUES ($1, $2, $3, 'inserted', $4, 1, 'implement', $5, $6, 'claude', 'opus', true, true)",
    ))
    .bind(at)
    .bind(worker)
    .bind(kind)
    .bind(task)
    .bind(actor)
    .bind(detail)
    .execute(&db.pool)
    .await
    .unwrap();
}

// ── 1. Approvals: another account's count, repeats halve ─────────────────

#[tokio::test]
async fn another_accounts_approvals_raise_and_repeats_from_the_same_approver_halve() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, ta, tb) = (&f.t.app, &f.alice.1, &f.bob.1);
    let tm = "pairs";
    for _ in 0..3 {
        let n = add(app, ta, tm, json!({})).await;
        submit(app, tb, tm, n).await;
        decide(app, ta, tm, n, "approve").await;
    }
    let bob = format!("account:{}", f.bob.0.uid);
    let v = subject(app, tb, &bob).await;
    let ev = v["events"].as_array().unwrap();
    assert_eq!(ev.len(), 3, "{v}");
    for (i, (e, pts)) in ev.iter().zip([10.0, 5.0, 2.5]).enumerate() {
        assert_eq!(e["kind"], "work_approved");
        assert_eq!(e["rule"], "approved_first_submission");
        assert_eq!(e["pairRepeats"], i as i64);
        assert_eq!(e["counterpart"]["nickname"], "alice");
        near(e["micros"].as_i64().unwrap(), pts);
    }
    near(v["scoreMicros"].as_i64().unwrap(), 17.5);
    assert_eq!(v["account"]["nickname"], "bob");
    // Three tasks: still on probation (5), not listed (10).
    assert_eq!(v["scoredTasks"], 3);
    assert_eq!(v["probation"], true);
    assert_eq!(v["listed"], false);
    // The approver's own score is untouched (`review_done` is kept, not scored).
    let r = call(
        app,
        ta,
        "GET",
        &format!("/v1/gravity/scores/account:{}", f.alice.0.uid),
        None,
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);
    // The runner and the profile get the same events (read by bob: not listed yet, so only
    // bob's own account sees them; stage M4g).
    let rv = subject(app, tb, &format!("runner:{}", f.bob_runner)).await;
    same_score(&rv["scoreMicros"], &v["scoreMicros"]);
    assert_eq!(rv["account"]["nickname"], "bob");
    // The events carry the attempt's facts (v20 columns).
    let facts: Vec<(Option<Uuid>, Option<bool>, Option<bool>)> = sqlx::query_as(&f.t.db.s(
        "SELECT runner_uid, is_foreign, first_submission FROM @@.gravity_events WHERE kind = 'work_approved'",
    ))
    .fetch_all(&f.t.db.pool)
    .await
    .unwrap();
    assert_eq!(facts, vec![(Some(f.bob_runner), Some(true), Some(true)); 3]);
    // The profile's id from the same rows (product and model of the attempt).
    let (product, model): (String, String) = sqlx::query_as(&f.t.db.s(
        "SELECT coalesce(product, ''), coalesce(model, '') FROM @@.gravity_events
         WHERE kind = 'work_approved' LIMIT 1",
    ))
    .fetch_one(&f.t.db.pool)
    .await
    .unwrap();
    let profile = format!("profile:{}:{product}:research:{model}", f.bob.0.uid);
    let pv = subject(app, tb, &profile).await;
    assert_eq!(pv["taskType"], "research", "{pv}");
    same_score(&pv["scoreMicros"], &v["scoreMicros"]);
    // Not listed: absent from the list for everyone, bob included.
    let list = scores(app, tb, "?kind=profile&type=research").await;
    assert_eq!(list["total"], 0, "{list}");
}

#[tokio::test]
async fn same_account_approvals_and_approvals_after_a_rejection_add_nothing() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, ta, tb) = (&f.t.app, &f.t.db, &f.alice.1, &f.bob.1);
    let tm = "self";
    // Through the API the worker cannot approve its own work at all.
    let n = add(app, ta, tm, json!({})).await;
    submit(app, tb, tm, n).await;
    let r = op(app, tb, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    // Rejected first, approved at the second submission: -10, then 0.
    decide(app, ta, tm, n, "reject").await;
    submit(app, tb, tm, n).await;
    decide(app, ta, tm, n, "approve").await;
    let bob = format!("account:{}", f.bob.0.uid);
    let v = subject(app, tb, &bob).await;
    assert_eq!(
        rules(&v),
        vec![
            ("work_rejected".into(), "rejected".into()),
            ("work_approved".into(), "not_first_submission".into())
        ]
    );
    near(v["scoreMicros"].as_i64().unwrap(), -10.0);
    // A same-account approval in the ledger (written before the rule, or by a future path)
    // adds 0 and is not a scored event.
    let now = db_now(db).await;
    event(
        db,
        now,
        f.bob.0.uid,
        "work_approved",
        "t-self",
        Some(f.bob.0.uid),
        json!({}),
    )
    .await;
    let v2 = subject(app, tb, &bob).await;
    same_score(&v2["scoreMicros"], &v["scoreMicros"]);
    assert_eq!(
        v2["scoredEvents"], 1,
        "only the rejection is a scored event"
    );
    assert_eq!(rules(&v2)[2].1, "same_account");
    // The issuer deciding on its own runner's work (rejected, then approved at the second
    // submission, from its browser session) earns its account nothing and lifts no probation.
    let cookie = session(db, &f.alice.0, "browser").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let n = add(app, ta, tm, json!({})).await;
    for verb in ["reject", "approve"] {
        submit(app, ta, tm, n).await;
        let path = format!("/v1/teams/{tm}/tasks/{n}/{verb}");
        let r = send(
            app,
            "POST",
            &path,
            &h,
            Some(json!({ "reason": "x" }).to_string()),
        )
        .await;
        assert_eq!(r.status, 200, "{verb}: {}", r.body);
    }
    let alice = format!("account:{}", f.alice.0.uid);
    let va = subject(app, ta, &alice).await;
    assert_eq!(
        rules(&va),
        vec![
            ("work_rejected".into(), "same_account_rejected".into()),
            ("work_approved".into(), "same_account".into())
        ],
        "{va}"
    );
    assert_eq!(va["scoreMicros"].as_i64(), Some(0), "{va}");
    assert_eq!(va["scoredEvents"], 0, "{va}");
    // Bob's score is untouched by it.
    same_score(
        &subject(app, tb, &bob).await["scoreMicros"],
        &v["scoreMicros"],
    );
}

// ── 2. What lowers it, what does not ─────────────────────────────────────

#[tokio::test]
async fn failures_counted_releases_and_discards_lower_and_non_counted_reasons_do_not() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, ta, tb) = (&f.t.app, &f.t.db, &f.alice.1, &f.bob.1);
    let tm = "lower";
    // A failed attempt (maxAttempts 1: it also discards the task; a discard at the only attempt
    // the task allowed adds nothing beyond the failure).
    let n = add(app, ta, tm, json!({ "maxAttempts": 1 })).await;
    let e = claim(app, tb, tm, n).await;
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
    // A counted release (the worker crashed) and a voluntary one (usage limit).
    let n2 = add(app, ta, tm, json!({ "maxAttempts": 5 })).await;
    let e = claim(app, tb, tm, n2).await;
    let r = op(
        app,
        tb,
        tm,
        n2,
        "release",
        json!({ "leaseEpoch": e, "reason": "worker crashed" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = claim(app, tb, tm, n2).await;
    let r = op(
        app,
        tb,
        tm,
        n2,
        "release",
        json!({ "leaseEpoch": e, "reason": "product usage limit reached" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Two failures on a task allowing two attempts: the discard lowers it too.
    let n4 = add(app, ta, tm, json!({ "maxAttempts": 2 })).await;
    for i in 0..2 {
        if i > 0 {
            let r = op(app, ta, tm, n4, "retry", json!({})).await;
            assert!(r.status.is_success(), "{}", r.body);
        }
        let e = claim(app, tb, tm, n4).await;
        let r = op(
            app,
            tb,
            tm,
            n4,
            "fail",
            json!({ "leaseEpoch": e, "error": "broke" }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let bob = format!("account:{}", f.bob.0.uid);
    let v = subject(app, tb, &bob).await;
    let mut got = rules(&v);
    got.sort();
    assert_eq!(
        got,
        vec![
            ("attempt_failed".into(), "failed".into()),
            ("attempt_failed".into(), "failed".into()),
            ("attempt_failed".into(), "failed".into()),
            ("attempt_released".into(), "failed_release".into()),
            ("task_discarded".into(), "discarded".into()),
            ("task_discarded".into(), "single_attempt".into()),
        ],
        "{v}"
    );
    let single = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["rule"] == "single_attempt")
        .unwrap()
        .clone();
    assert_eq!(single["micros"], 0);
    assert!(
        single["why"].as_str().unwrap().contains("no second chance"),
        "{single}"
    );
    near(v["scoreMicros"].as_i64().unwrap(), -25.0);
    // Server-side ends: a counted expiry lowers it; hold_limit and question_timed_out do not.
    let now = db_now(db).await;
    for (task, reason, counted) in [
        ("t-exp", "lease_ran_out", true),
        ("t-hold", "hold_limit", false),
        ("t-ask", "question_timed_out", false),
    ] {
        let d = json!({ "reason": reason, "counted": counted });
        event(db, now, f.bob.0.uid, "lease_expired", task, None, d).await;
    }
    let v = subject(app, tb, &bob).await;
    near(v["scoreMicros"].as_i64().unwrap(), -30.0);
    let not: Vec<_> = rules(&v)
        .into_iter()
        .filter(|r| r.1 == "not_counted")
        .collect();
    assert_eq!(not.len(), 2, "{v}");
    // A rejection lowers by 10.
    let n3 = add(app, ta, tm, json!({})).await;
    submit(app, tb, tm, n3).await;
    decide(app, ta, tm, n3, "reject").await;
    near(
        subject(app, tb, &bob).await["scoreMicros"]
            .as_i64()
            .unwrap(),
        -40.0,
    );
}

#[tokio::test]
async fn ends_caused_by_what_the_issuer_put_on_the_task_do_not_lower_the_worker() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, ta, tb) = (&f.t.app, &f.alice.1, &f.bob.1);
    let tm = "issuer";
    // A tiny task budget, crossed by the worker's usage report: the server ends the lease.
    let n = add(
        app,
        ta,
        tm,
        json!({ "budget": { "maxTokens": 100 }, "maxAttempts": 5 }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let body = json!({ "leaseEpoch": e, "model": "m-1",
        "tokens": { "input": 100, "output": 1, "cacheRead": 0, "cacheWrite": 0 } });
    let r = op(app, tb, tm, n, "attempt", body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["budgetCheck"]["code"],
        "budget_exceeded",
        "{}",
        r.body
    );
    // A base ref the remote does not have, and a refused base tree (counted failures).
    let n2 = add(app, ta, tm, json!({ "maxAttempts": 5 })).await;
    for text in [
        "base ref not found on the remote",
        "base tree refused (too large, submodules or links leaving it)",
    ] {
        let e = claim(app, tb, tm, n2).await;
        let r = op(
            app,
            tb,
            tm,
            n2,
            "release",
            json!({ "leaseEpoch": e, "reason": text }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    // A task budget crossed at the only attempt: the discard is issuer-caused as well.
    let n3 = add(
        app,
        ta,
        tm,
        json!({ "budget": { "maxTokens": 10 }, "maxAttempts": 1 }),
    )
    .await;
    let e = claim(app, tb, tm, n3).await;
    let body = json!({ "leaseEpoch": e, "model": "m-1",
        "tokens": { "input": 11, "output": 0, "cacheRead": 0, "cacheWrite": 0 } });
    let r = op(app, tb, tm, n3, "attempt", body).await;
    assert_eq!(
        r.json()["budgetCheck"]["code"],
        "budget_exceeded",
        "{}",
        r.body
    );
    let v = subject(app, &f.bob.1, &format!("account:{}", f.bob.0.uid)).await;
    let ev = v["events"].as_array().unwrap();
    assert!(ev.len() >= 4, "{v}");
    for e in ev {
        assert_eq!(e["micros"], 0, "{e}");
        assert_eq!(e["rule"], "issuer_caused", "{e}");
        assert!(e["why"].as_str().unwrap().contains("issuer"), "{e}");
    }
    assert_eq!(v["scoreMicros"], 0);
    assert_eq!(v["scoredEvents"], 0);
    assert_eq!(v["listed"], false);
}

// ── 3. Decay, tokens, order ──────────────────────────────────────────────

#[tokio::test]
async fn decay_follows_event_time_and_tokens_and_insertion_order_do_not_matter() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (alice, carol, dave) = (f.alice.0.uid, f.carol.0.uid, f.dave.0.uid);
    let now = db_now(db).await;
    // Half-life 90 days: an approval 90 days old is worth half, 180 days a quarter.
    event(
        db,
        now - Duration::days(90),
        f.bob.0.uid,
        "work_approved",
        "t-old",
        Some(alice),
        json!({}),
    )
    .await;
    event(
        db,
        now - Duration::days(180),
        f.bob.0.uid,
        "work_approved",
        "t-older",
        Some(carol),
        json!({}),
    )
    .await;
    let v = subject(app, &f.bob.1, &format!("account:{}", f.bob.0.uid)).await;
    near(v["scoreMicros"].as_i64().unwrap(), 5.0 + 2.5);
    // carol and dave: the same history, inserted in opposite orders, with tokens 1 and 10^9.
    let history = [
        (40, "work_approved", "a"),
        (30, "work_approved", "b"),
        (20, "work_rejected", "c"),
        (10, "work_approved", "d"),
        (5, "attempt_failed", "e"),
    ];
    let tokens = |n: i64| json!({ "tokens": { "input": n, "output": n, "total": 2 * n } });
    for (days, kind, task) in history {
        let at = now - Duration::days(days);
        event(
            db,
            at,
            carol,
            kind,
            &format!("c-{task}"),
            Some(alice),
            tokens(1),
        )
        .await;
    }
    for (days, kind, task) in history.iter().rev() {
        let at = now - Duration::days(*days);
        event(
            db,
            at,
            dave,
            kind,
            &format!("d-{task}"),
            Some(alice),
            tokens(1_000_000_000),
        )
        .await;
    }
    let c = subject(app, &f.carol.1, &format!("account:{carol}")).await;
    let d = subject(app, &f.dave.1, &format!("account:{dave}")).await;
    same_score(&c["scoreMicros"], &d["scoreMicros"]);
    assert_eq!(rules(&c), rules(&d));
    // Everything order or tokens could change is equal. Each read decays at its own "now" (the
    // answer's `at`), so equal decay gives an equal contribution, and the later read (dave's) may
    // have decayed a little further (seen in CI: 4629374 and 4629373). The largest event here
    // loses about one micro per second, so 5 micros allows several seconds between the reads.
    let (ce, de) = (
        c["events"].as_array().unwrap(),
        d["events"].as_array().unwrap(),
    );
    assert_eq!(ce.len(), de.len(), "{c}\n{d}");
    for (x, y) in ce.iter().zip(de) {
        for k in ["at", "kind", "rule", "base", "pairRepeats"] {
            assert_eq!(x[k], y[k], "{k}: {x}\n{y}");
        }
        if x["decayPpb"] == y["decayPpb"] {
            assert_eq!(x["micros"], y["micros"], "{x}\n{y}");
        } else {
            assert!(
                y["decayPpb"].as_i64().unwrap() < x["decayPpb"].as_i64().unwrap(),
                "the later read decays further: {x}\n{y}"
            );
            let gap = (x["micros"].as_i64().unwrap() - y["micros"].as_i64().unwrap()).abs();
            assert!(gap <= 5, "{x}\n{y}");
        }
    }
    // Pair halving within 30 days: the approval 10 days ago follows one 20 days earlier.
    let repeats: Vec<i64> = c["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["pairRepeats"].as_i64().unwrap())
        .collect();
    assert_eq!(repeats, vec![0, 1, 0, 1, 0], "{c}");
}

// ── 4. Listing, probation, filters, privacy ──────────────────────────────

#[tokio::test]
async fn ten_scored_events_list_a_subject_and_five_tasks_end_probation() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, ta) = (&f.t.app, &f.t.db, &f.alice.1);
    let (alice, carol, dave) = (f.alice.0.uid, f.carol.0.uid, f.dave.0.uid);
    let now = db_now(db).await;
    // carol: 10 approvals; dave: 9. Probation lifts at the fifth task.
    for i in 0..10 {
        let at = now - Duration::days(60 - i);
        event(
            db,
            at,
            carol,
            "work_approved",
            &format!("c{i}"),
            Some(alice),
            json!({}),
        )
        .await;
        if i < 9 {
            event(
                db,
                at,
                dave,
                "work_approved",
                &format!("d{i}"),
                Some(alice),
                json!({}),
            )
            .await;
        }
        if i == 3 {
            let v = subject(app, &f.carol.1, &format!("account:{carol}")).await;
            assert_eq!(v["probation"], true);
        }
        if i == 4 {
            let v = subject(app, &f.carol.1, &format!("account:{carol}")).await;
            assert_eq!(v["probation"], false);
            assert_eq!(v["scoredTasks"], 5);
        }
    }
    // Only listed subjects (stage M4g): carol at 10, not dave at 9.
    let list = scores(app, ta, "?kind=account").await;
    let rows = list["scores"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{list}");
    assert_eq!(rows[0]["account"]["nickname"], "carol");
    assert_eq!(rows[0]["listed"], true);
    assert_eq!(rows[0]["rank"], 1);
    assert_eq!(list["total"], 1);
    assert_eq!(list["minEvents"], 10);
    // Filters and paging: carol's account and profile (dave's are below the minimum).
    let p = scores(app, ta, "?limit=1").await;
    assert_eq!(p["scores"].as_array().unwrap().len(), 1);
    assert_eq!(p["total"], 2);
    assert_eq!(p["next"], 1);
    let p = scores(
        app,
        ta,
        "?kind=profile&product=claude&model=opus&type=implement&limit=1",
    )
    .await;
    assert_eq!(p["scores"].as_array().unwrap().len(), 1);
    assert_eq!(p["scores"][0]["account"]["nickname"], "carol", "{p}");
    assert_eq!(p["total"], 1);
    assert!(p["next"].is_null());
    assert_eq!(scores(app, ta, "?product=other").await["total"], 0);
    assert_eq!(scores(app, ta, "?type=review").await["total"], 0);
    for bad in [
        "?kind=team",
        "?limit=0",
        "?limit=201",
        "?offset=-1",
        "?email=x",
    ] {
        let r = call(app, ta, "GET", &format!("/v1/gravity/scores{bad}"), None).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    let r = call(app, ta, "GET", "/v1/gravity/scores/account:nope", None).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // Members only.
    let r = send(app, "GET", "/v1/gravity/scores", &[], None).await;
    assert_eq!(r.status, 401, "{}", r.body);
    let _ = &f.dave;
}

#[tokio::test]
async fn approvals_count_per_ordered_pair_and_the_read_bound_says_truncated() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4e_bound", "", |c| c.gravity.max_events = 3).await;
    let a = account(&t.db, "ann", false).await;
    let b = account(&t.db, "ben", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    // Below the minimum each is read by its own account (stage M4g).
    let (_, btok) = runner(&t.db, &b, "desktop").await;
    let now = db_now(&t.db).await;
    // ann approves ben and ben approves ann: two ordered pairs, both at full weight.
    event(
        &t.db,
        now,
        b.uid,
        "work_approved",
        "t1",
        Some(a.uid),
        json!({}),
    )
    .await;
    event(
        &t.db,
        now,
        a.uid,
        "work_approved",
        "t2",
        Some(b.uid),
        json!({}),
    )
    .await;
    for (who, tok) in [(a.uid, &tok), (b.uid, &btok)] {
        let v = subject(&t.app, tok, &format!("account:{who}")).await;
        near(v["scoreMicros"].as_i64().unwrap(), 10.0);
        assert_eq!(v["events"][0]["pairRepeats"], 0);
        assert_eq!(v["truncated"], false);
    }
    assert_eq!(scores(&t.app, &tok, "").await["truncated"], false);
    // Past the bound (3 events), the oldest is left out and the answer says so.
    for i in 0..2 {
        let at = now - Duration::days(1 + i);
        event(
            &t.db,
            at,
            b.uid,
            "work_approved",
            &format!("o{i}"),
            Some(a.uid),
            json!({}),
        )
        .await;
    }
    let list = scores(&t.app, &tok, "").await;
    assert_eq!(list["truncated"], true, "{list}");
    let v = subject(&t.app, &btok, &format!("account:{}", b.uid)).await;
    assert_eq!(v["truncated"], true);
    assert_eq!(v["events"].as_array().unwrap().len(), 2, "{v}");
}

// ── 5. Clients cannot write ───────────────────────────────────────────────

#[tokio::test]
async fn clients_cannot_write_gravity_and_the_ledger_stays_append_only() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, ta) = (&f.t.app, &f.t.db, &f.alice.1);
    let now = db_now(db).await;
    event(
        db,
        now,
        f.bob.0.uid,
        "work_approved",
        "t",
        Some(f.alice.0.uid),
        json!({}),
    )
    .await;
    let id = format!("account:{}", f.bob.0.uid);
    for (m, p) in [
        ("POST", "/v1/gravity/events".to_string()),
        ("POST", "/v1/gravity/scores".to_string()),
        ("PUT", format!("/v1/gravity/scores/{id}")),
        ("DELETE", format!("/v1/gravity/scores/{id}")),
    ] {
        let r = call(app, ta, m, &p, Some(json!({ "kind": "work_approved" }))).await;
        assert!(r.status == 405 || r.status == 404, "{m} {p}: {}", r.status);
    }
    let r = sqlx::query(&db.s("UPDATE @@.gravity_events SET kind = 'work_rejected'"))
        .execute(&db.pool)
        .await;
    assert!(format!("{r:?}").contains("append-only"), "{r:?}");
    near(
        subject(app, &f.bob.1, &id).await["scoreMicros"]
            .as_i64()
            .unwrap(),
        10.0,
    );
}

// ── 6. Migration v19 → v20 ────────────────────────────────────────────────

#[tokio::test]
async fn events_written_before_v20_are_kept_and_scored() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4e_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 19).await.unwrap();
    let alice = account(&mdb, "alice", false).await;
    let bob = account(&mdb, "bob", false).await;
    let (bob_runner, _) = runner(&mdb, &bob, "desktop").await;
    // Two tasks as v19 recorded them: #1 rejected then approved, #2 approved at once.
    for (uid, seq, outcomes) in [("u1", 1, vec!["rejected", "done"]), ("u2", 2, vec!["done"])] {
        sqlx::query(&mdb.s(
            "INSERT INTO @@.task_meta (task_uid, team, seq, type, written_by, created_at, lease_epoch, issuer_account_uid)
             VALUES ($1, 'old', $2, 'implement', 'agent', clock_timestamp() - interval '2 days', 1, $3)",
        ))
        .bind(uid)
        .bind(seq)
        .bind(alice.uid)
        .execute(&mdb.pool)
        .await
        .unwrap();
        for (i, outcome) in outcomes.iter().enumerate() {
            let n = i as i32 + 1;
            let attempt: i64 = sqlx::query_scalar(&mdb.s(
                "INSERT INTO @@.task_attempts (task_uid, n, account_uid, runner_uid, lease_epoch, task_type,
                   claimed_at, ended_at, outcome, is_foreign, tokens_input, tokens_output,
                   tokens_cache_read, tokens_cache_write)
                 VALUES ($1, $2, $3, $4, $2, 'implement', clock_timestamp() - interval '1 day',
                   clock_timestamp() - interval '1 day', $5, true, 0, 0, 0, 0) RETURNING id",
            ))
            .bind(uid)
            .bind(n)
            .bind(bob.uid)
            .bind(bob_runner)
            .bind(outcome)
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
            let kind = if *outcome == "done" {
                "work_approved"
            } else {
                "work_rejected"
            };
            sqlx::query(&mdb.s(
                "INSERT INTO @@.gravity_events (at, account_uid, kind, team, task_uid, task_seq, task_type,
                   attempt_id, actor_account_uid)
                 VALUES (clock_timestamp() - interval '1 day' + make_interval(secs => $5), $1, $2, 'old', $3, $4,
                   'implement', $6, $7)",
            ))
            .bind(bob.uid)
            .bind(kind)
            .bind(uid)
            .bind(seq)
            .bind(f64::from(seq * 10 + n))
            .bind(attempt)
            .bind(alice.uid)
            .execute(&mdb.pool)
            .await
            .unwrap();
        }
    }
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![20, 21, 22, 23, 24, 25, 26]
    );
    let kept: i64 = sqlx::query_scalar(&mdb.s("SELECT count(*) FROM @@.gravity_events"))
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!(kept, 3);
    mdb.pool.close().await;
    let db = std::sync::Arc::new(Db::connect_lazy(&cfg, barycenter::db::Mode::Serve));
    let app = app_for(&db, &cfg);
    // Below the minimum: read by bob's own account (stage M4g).
    let (_, tok) = runner(&db, &bob, "laptop").await;
    let v = subject(&app, &tok, &format!("account:{}", bob.uid)).await;
    assert_eq!(
        rules(&v),
        vec![
            ("work_rejected".into(), "rejected".into()),
            ("work_approved".into(), "not_first_submission".into()),
            ("work_approved".into(), "approved_first_submission".into()),
        ],
        "{v}"
    );
    // -10 and +10 a day ago: about 0. The old rows' runner comes from their attempt.
    near(v["scoreMicros"].as_i64().unwrap(), 0.0);
    let rv = subject(&app, &tok, &format!("runner:{bob_runner}")).await;
    same_score(&rv["scoreMicros"], &v["scoreMicros"]);
    db.pool.close().await;
}
