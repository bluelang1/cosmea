//! Stage M3c against a real PostgreSQL: the supervision lease of a task (take, renew,
//! release, the holder-only approve and reject, a stale `supervisorEpoch`, admins lifting a
//! lease), the orphan fallback of an issuer-decided task whose issuer shows no lead activity,
//! what counts as lead activity, and the decider's force-release. Skipped without
//! `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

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

/// Claim and submit (the task goes to review); returns the epoch.
async fn submitted(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let e = claim(app, tok, team, seq).await;
    let r = op(
        app,
        tok,
        team,
        seq,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "did it" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    e
}

async fn supervise(app: &Router, tok: &str, team: &str, seq: i64, body: Value) -> Res {
    op(app, tok, team, seq, "supervise", body).await
}

/// Take the supervision lease; returns its epoch.
async fn take(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = supervise(app, tok, team, seq, json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["supervisorEpoch"].as_i64().unwrap()
}

async fn show(app: &Router, tok: &str, team: &str, seq: i64, history: bool) -> Value {
    let r = call(
        app,
        tok,
        "GET",
        &format!("/v1/teams/{team}/tasks/{seq}?history={history}"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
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

/// Make the task's supervision lease run out (server tables only).
async fn lapse(db: &Db, team: &str, seq: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.task_meta SET supervisor_lease_until = clock_timestamp() - interval '1 second'
         WHERE team = $1 AND seq = $2 AND supervisor_uid IS NOT NULL",
    ))
    .bind(team)
    .bind(seq)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// The account's last lead activity, as seconds before now (None: never).
async fn lead_age(db: &Db, a: &Account) -> Option<f64> {
    sqlx::query_scalar(&db.s(
        "SELECT extract(epoch FROM clock_timestamp() - last_lead_activity_at)::float8 FROM @@.accounts WHERE uid = $1",
    ))
    .bind(a.uid)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// Make the account's last lead activity (and its creation) `secs` old.
async fn silence(db: &Db, a: &Account, secs: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.accounts SET last_lead_activity_at = clock_timestamp() - make_interval(secs => $2),
           created_at = least(created_at, clock_timestamp() - make_interval(secs => $2))
         WHERE uid = $1",
    ))
    .bind(a.uid)
    .bind(secs as f64)
    .execute(&db.pool)
    .await
    .unwrap();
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

/// The issuer-decided setup: the orphan time is short (only code can set it below an hour).
async fn setup_orphan(url: &str, secs: u64) -> T {
    setup_open_with(url, "bc_m3c", "", |cfg| cfg.orphan_after_secs = secs).await
}

// ── 1. The supervision lease ─────────────────────────────────────────────

#[tokio::test]
async fn lead_a_holds_the_review_lead_b_is_refused_then_takes_it_after_expiry_and_approves() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "sup";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    // Nobody supervises yet: the view says so.
    assert!(show(app, tc, tm, n, false).await["task"]["supervisor"].is_null());
    // Lead A (alice) takes the review.
    let r = supervise(app, ta, tm, n, json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["supervisorEpoch"], 1, "{v}");
    assert!(v["until"].is_string(), "{v}");
    assert_eq!(v["task"]["supervisor"]["name"], "alice", "{v}");
    assert_eq!(v["task"]["supervisor"]["epoch"], 1, "{v}");
    assert!(v["task"]["supervisor"]["until"].is_string(), "{v}");
    assert!(v["task"]["times"]["reviewClaimedAt"].is_string(), "{v}");
    let task = show(app, tc, tm, n, false).await;
    assert_eq!(task["task"]["supervisor"]["name"], "alice", "{task}");
    // A second take, by anyone, is refused while the lease is held.
    let r = supervise(app, tc, tm, n, json!({ "action": "take" })).await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    // Lead B's approve and reject are refused, naming A (never an email).
    for verb in ["approve", "reject"] {
        let r = op(app, tc, tm, n, verb, json!({ "reason": "looks fine" })).await;
        assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
        let msg = r.json()["message"].as_str().unwrap().to_string();
        assert!(msg.contains("alice"), "{msg}");
        assert!(!msg.contains('@'), "{msg}");
    }
    // A renews (same epoch); a renew with another epoch is stale.
    let r = supervise(
        app,
        ta,
        tm,
        n,
        json!({ "action": "renew", "supervisorEpoch": 1 }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["supervisorEpoch"], 1);
    // A's lease runs out: B takes it (the epoch goes up) and approves with it.
    lapse(&t.db, tm, n).await;
    assert!(show(app, tc, tm, n, false).await["task"]["supervisor"].is_null());
    let e = take(app, tc, tm, n).await;
    assert_eq!(e, 2);
    // A's old epoch is refused now (B holds it).
    let r = supervise(
        app,
        ta,
        tm,
        n,
        json!({ "action": "renew", "supervisorEpoch": 1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    let r = op(app, tc, tm, n, "approve", json!({ "supervisorEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "done");
    // The decision ends the supervision.
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    let k = kinds(&rows);
    assert_eq!(
        k.iter().filter(|k| **k == "task.supervised").count(),
        3,
        "take, renew, take: {k:?}"
    );
    let sup = rows.iter().find(|r| r.0 == "task.supervised").unwrap();
    assert_eq!(sup.2["name"], "alice", "{rows:?}");
    assert_eq!(sup.2["supervisor"], f.alice.0.uid.to_string(), "{rows:?}");
    assert_eq!(sup.2["epoch"], 1, "{rows:?}");
    assert!(!sup.2.to_string().contains('@'), "{rows:?}");
    // The audit rows name the action, never text.
    let audits = audit(&t.db).await;
    assert!(audits
        .iter()
        .any(|(a, d)| a == "board.task.supervise" && d["action"] == "take"));
}

#[tokio::test]
async fn a_stale_supervisor_epoch_is_refused_and_without_a_lease_todays_rules_apply() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "stale";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    let e1 = take(app, tc, tm, n).await;
    // Renew and release need the epoch.
    let r = supervise(app, tc, tm, n, json!({ "action": "renew" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    let r = supervise(
        app,
        tc,
        tm,
        n,
        json!({ "action": "release", "supervisorEpoch": e1 }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(kinds(&rows).last(), Some(&"task.supervision_released"));
    let e2 = take(app, tc, tm, n).await;
    assert_eq!(e2, e1 + 1);
    // The old epoch is stale: renew, release and approve refuse it.
    for (path, body) in [
        (
            "supervise",
            json!({ "action": "renew", "supervisorEpoch": e1 }),
        ),
        (
            "supervise",
            json!({ "action": "release", "supervisorEpoch": e1 }),
        ),
        ("approve", json!({ "supervisorEpoch": e1 })),
        ("reject", json!({ "supervisorEpoch": e1 })),
    ] {
        let r = op(app, tc, tm, n, path, body.clone()).await;
        assert_eq!(
            st(&r),
            (409, "supervision_lost".into()),
            "{body}: {}",
            r.body
        );
    }
    // supervisorEpoch goes with approve, reject and supervise only.
    let r = op(app, tc, tm, n, "cancel", json!({ "supervisorEpoch": e2 })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // An unknown action is refused.
    let r = supervise(app, tc, tm, n, json!({ "action": "steal" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // After the lease ran out, an epoch sent with approve is refused (the lease is gone) ...
    lapse(&t.db, tm, n).await;
    let r = op(app, tc, tm, n, "approve", json!({ "supervisorEpoch": e2 })).await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    let r = supervise(
        app,
        tc,
        tm,
        n,
        json!({ "action": "renew", "supervisorEpoch": e2 }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    // ... and without one, today's rules apply: any lead approves (the existing client flow).
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn the_worker_cannot_supervise_its_own_work_and_only_eligible_deciders_take() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "own";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    // The worker's runner, and another runner of the worker's account.
    let (_, tb2) = runner(&t.db, &f.bob.0, "spare").await;
    for tok in [tb, &tb2] {
        let r = supervise(app, tok, tm, n, json!({ "action": "take" })).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
        assert!(r.json()["message"].as_str().unwrap().contains("own work"));
    }
    // An issuer-decided task: only the issuer takes it (its issuer is active).
    let n2 = add(app, ta, tm, json!({ "title": "y", "review": true })).await;
    submitted(app, tb, tm, n2).await;
    let r = supervise(app, tc, tm, n2, json!({ "action": "take" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    assert_eq!(take(app, ta, tm, n2).await, 1);
    // A finished task has nothing to supervise.
    let r = op(app, ta, tm, n2, "approve", json!({ "supervisorEpoch": 1 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = supervise(app, ta, tm, n2, json!({ "action": "take" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // A browser session (a person) can take supervision too.
    let cookie = session(&t.db, &f.carol.0, "test-browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/supervise"),
        &session_headers(&cookie),
        Some(json!({ "action": "take" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn only_the_holder_releases_and_an_admin_lifts_someone_elses_lease() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let root = account(&t.db, "root", true).await;
    let (_, tr) = runner(&t.db, &root, "console").await;
    let tm = "lift";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    // Another lead cannot release it, even with the right epoch.
    let r = supervise(
        app,
        td,
        tm,
        n,
        json!({ "action": "release", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    // An admin lifts it (no epoch needed).
    let r = supervise(app, &tr, tm, n, json!({ "action": "release" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    let last = rows.last().unwrap();
    assert_eq!(last.0, "task.supervision_released");
    assert_eq!(last.2["lifted"], true, "{rows:?}");
    assert_eq!(last.2["name"], "carol", "{rows:?}");
    // Releasing what nobody holds is a conflict.
    let r = supervise(
        app,
        tc,
        tm,
        n,
        json!({ "action": "release", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    // Dave takes it now and approves.
    let e = take(app, td, tm, n).await;
    assert_eq!(e, 2);
    let r = op(app, td, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── 2. Lead activity and the orphan fallback ─────────────────────────────

#[tokio::test]
async fn a_silent_issuers_task_is_approved_by_another_lead_and_history_says_why() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "orphan";
    let n = add(app, ta, tm, json!({ "title": "x", "review": true })).await;
    let n2 = add(app, ta, tm, json!({ "title": "y", "review": true })).await;
    submitted(app, tb, tm, n).await;
    submitted(app, tb, tm, n2).await;
    // The issuer is active: nobody else decides.
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The issuer goes silent past orphan_after: another lead approves, the worker still cannot.
    silence(&t.db, &f.alice.0, 120).await;
    let r = op(app, tb, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, tc, tm, n, "approve", json!({ "reason": "ok" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "done");
    assert!(r.json()["task"]["times"]["orphanFallbackAt"].is_string());
    // History says why (the store's event of the approve).
    let v = show(app, tc, tm, n, true).await;
    let events = v["events"].as_array().unwrap();
    let ap = events
        .iter()
        .find(|e| e["action"] == "approve")
        .unwrap_or_else(|| panic!("{v}"));
    let note = ap["note"].as_str().unwrap_or("");
    assert!(note.starts_with("ok"), "{note}");
    assert!(note.contains("issuer"), "{note}");
    assert!(note.contains("no lead activity"), "{note}");
    // The audit row and the change row.
    let audits = audit(&t.db).await;
    let a = audits
        .iter()
        .rev()
        .find(|(a, _)| a == "board.task.approve")
        .unwrap();
    assert_eq!(a.1["deciderFallback"], "issuer_silent", "{a:?}");
    let rows = change_rows(&t.db, tm, n).await;
    let k = kinds(&rows);
    assert_eq!(
        k.iter().filter(|k| **k == "task.orphan_fallback").count(),
        1,
        "{k:?}"
    );
    let row = rows.iter().find(|r| r.0 == "task.orphan_fallback").unwrap();
    assert_eq!(row.2["issuer"], f.alice.0.uid.to_string(), "{rows:?}");
    assert_eq!(row.2["decision"], "approve", "{rows:?}");
    // The other task: dave supervises it through the fallback (the first fallback decision on
    // it: one change row), then rejects; no second fallback row on that task.
    let e = take(app, td, tm, n2).await;
    let r = op(app, td, tm, n2, "reject", json!({ "supervisorEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let rows = change_rows(&t.db, tm, n2).await;
    assert_eq!(
        kinds(&rows)
            .iter()
            .filter(|k| **k == "task.orphan_fallback")
            .count(),
        1,
        "{rows:?}"
    );
    // The fallback decisions did not make the issuer active.
    assert!(lead_age(&t.db, &f.alice.0).await.unwrap() > 100.0);
}

#[tokio::test]
async fn an_issuer_whose_runner_ticks_but_who_leads_nothing_is_still_silent() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "ticks";
    let n = add(app, ta, tm, json!({ "title": "x", "review": true })).await;
    let w = add(app, tc, tm, json!({ "title": "alice works this" })).await;
    submitted(app, tb, tm, n).await;
    silence(&t.db, &f.alice.0, 120).await;
    let before = lead_age(&t.db, &f.alice.0).await.unwrap();
    // Alice's runner works: claim, tick, report, presence, reads, a worker's note, the change
    // page, the MCP read tools. None of it is lead activity.
    let e = claim(app, ta, tm, w).await;
    let r = call(
        app,
        ta,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [f.alice.0.uid.to_string()], "tasks": [{ "team": tm, "seq": w, "leaseEpoch": e }] })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        app,
        ta,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [f.alice.0.uid.to_string()] })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{w}/attempt"),
        Some(json!({ "leaseEpoch": e, "started": true })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(
        app,
        ta,
        "PUT",
        "/v1/runner/presence",
        Some(json!({ "products": ["claude"], "types": ["implement"], "poolMin": 0, "poolMax": 1, "clientVersion": "0.0.0", "accepts": { "scope": "any", "classes": ["read"] } })),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        Some(json!({ "kind": "note", "text": "worker note", "task": w })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    for path in [
        format!("/v1/teams/{tm}/tasks"),
        format!("/v1/teams/{tm}/tasks/{n}"),
        format!("/v1/teams/{tm}/posts"),
        "/v1/changes?cursor=0".to_string(),
    ] {
        let r = call(app, ta, "GET", &path, None).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
    }
    let r = tool(app, ta, "task_list", json!({ "team": tm })).await;
    assert_eq!(r["isError"], false, "{r}");
    let r = op(app, ta, tm, w, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let after = lead_age(&t.db, &f.alice.0).await.unwrap();
    assert!(after >= before, "{before} -> {after}");
    // So another lead may still decide alice's task.
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn recent_lead_activity_blocks_the_fallback_and_each_lead_act_counts() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "active";
    let n = add(app, ta, tm, json!({ "title": "x", "review": true })).await;
    submitted(app, tb, tm, n).await;
    let cookie = session(&t.db, &f.alice.0, "test-browser").await;
    // Each lead act moves the activity (silence first, then the act, then check it is fresh).
    let fresh = |age: Option<f64>| age.is_some_and(|a| a < 30.0);
    // 1. A task added with the runner's token.
    silence(&t.db, &f.alice.0, 120).await;
    add(app, ta, tm, json!({ "title": "more" })).await;
    assert!(fresh(lead_age(&t.db, &f.alice.0).await), "add");
    // 2. A post through the MCP endpoint (a lead agent).
    silence(&t.db, &f.alice.0, 120).await;
    let r = tool(
        app,
        ta,
        "board_post",
        json!({ "team": tm, "text": "plan", "kind": "note" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert!(fresh(lead_age(&t.db, &f.alice.0).await), "mcp post");
    // 3. A post from a browser session (a person).
    silence(&t.db, &f.alice.0, 120).await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        &session_headers(&cookie),
        Some(json!({ "kind": "note", "text": "hello" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(fresh(lead_age(&t.db, &f.alice.0).await), "session post");
    // 4. An edit through MCP.
    silence(&t.db, &f.alice.0, 120).await;
    let r = tool(
        app,
        ta,
        "task_edit",
        json!({ "team": tm, "seq": n, "priority": 3 }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert!(fresh(lead_age(&t.db, &f.alice.0).await), "mcp edit");
    // A refused lead request is activity too (the lead is there), recorded on its own.
    silence(&t.db, &f.alice.0, 120).await;
    let r = op(app, ta, tm, n, "approve", json!({ "supervisorEpoch": 9 })).await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(fresh(lead_age(&t.db, &f.alice.0).await), "refused");
    // A refused worker operation is not.
    silence(&t.db, &f.alice.0, 120).await;
    let r = op(app, ta, tm, n, "release", json!({ "leaseEpoch": 9 })).await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(
        !fresh(lead_age(&t.db, &f.alice.0).await),
        "refused worker op"
    );
    // The issuer was active within orphan_after: another lead is refused.
    add(app, ta, tm, json!({ "title": "again" })).await;
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = supervise(app, tc, tm, n, json!({ "action": "take" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
}

#[tokio::test]
async fn the_orphan_time_runs_on_the_database_clock() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 2).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "clock";
    let n = add(app, ta, tm, json!({ "title": "x", "review": true })).await;
    submitted(app, tb, tm, n).await;
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── 3. Force-release ─────────────────────────────────────────────────────

#[tokio::test]
async fn the_decider_force_releases_another_runners_task_and_others_cannot() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "force";
    let n = add(app, ta, tm, json!({ "title": "x" })).await;
    let e = claim(app, tb, tm, n).await;
    // Not the decider: refused, nothing written.
    let r = op(
        app,
        tc,
        tm,
        n,
        "force-release",
        json!({ "reason": "stuck" }),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The worker itself releases with its epoch, not by force.
    let r = op(app, tb, tm, n, "force-release", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The decider (the issuer) force-releases.
    let r = op(
        app,
        ta,
        tm,
        n,
        "force-release",
        json!({ "reason": "stuck" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["action"], "force-release", "{v}");
    assert_eq!(v["from"], "claimed", "{v}");
    assert_eq!(v["to"], "open", "{v}");
    assert_eq!(v["task"]["state"], "open", "{v}");
    assert_eq!(v["task"]["failuresSinceReset"], 0, "{v}");
    // The attempt ended as force_released, which never counts as a failure.
    let r = call(
        app,
        ta,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n}/attempts"),
        None,
    )
    .await;
    let a = &r.json()["attempts"][0];
    assert_eq!(a["outcome"], "expired", "{a}");
    assert_eq!(a["endReason"], "force_released", "{a}");
    // The old worker is fenced off.
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "late" } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    let last = rows.last().unwrap();
    assert_eq!(last.0, "task.expired", "{rows:?}");
    assert_eq!(last.2["reason"], "force_released", "{rows:?}");
    let audits = audit(&t.db).await;
    assert!(audits.iter().any(|(a, _)| a == "board.task.force_release"));
    // An open task has nothing to release.
    let r = op(app, ta, tm, n, "force-release", json!({})).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // Many force-releases never discard the task.
    for _ in 0..4 {
        claim(app, tb, tm, n).await;
        let r = op(app, ta, tm, n, "force-release", json!({})).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(show(app, ta, tm, n, false).await["task"]["state"], "open");
}

#[tokio::test]
async fn the_supervision_holder_force_releases_and_blocks_the_decider() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "hold";
    let n = add(app, ta, tm, json!({ "title": "x", "decider": "any_lead" })).await;
    claim(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    // Alice is a decider too (any_lead), but carol holds the supervision.
    let r = op(app, ta, tm, n, "force-release", json!({})).await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    let r = op(
        app,
        tc,
        tm,
        n,
        "force-release",
        json!({ "supervisorEpoch": e + 1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    let r = op(
        app,
        tc,
        tm,
        n,
        "force-release",
        json!({ "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "open");
}

// ── 4. MCP ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn lead_agents_supervise_and_force_release_over_mcp_without_emails() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    // Both tools are listed.
    let h = vec![
        ("authorization", format!("Bearer {ta}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", LEGACY.into()),
    ];
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
    let names: Vec<String> = r.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"task_supervise".to_string()), "{names:?}");
    assert!(
        names.contains(&"task_force_release".to_string()),
        "{names:?}"
    );
    let tm = "mcp";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    // Take.
    let r = tool(
        app,
        ta,
        "task_supervise",
        json!({ "team": tm, "seq": n, "action": "take" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let e = r["structuredContent"]["facts"]["supervisorEpoch"]
        .as_i64()
        .unwrap();
    assert_eq!(e, 1);
    assert!(!r.to_string().contains("@example.com"), "{r}");
    // Another lead's approve is refused, naming the holder.
    let r = tool(app, tc, "task_approve", json!({ "team": tm, "seq": n })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(
        r["structuredContent"]["error"], "supervised_by_other",
        "{r}"
    );
    assert!(r["structuredContent"]["message"]
        .as_str()
        .unwrap()
        .contains("alice"));
    assert!(!r.to_string().contains("@example.com"), "{r}");
    // A stale epoch on renew.
    let r = tool(
        app,
        ta,
        "task_supervise",
        json!({ "team": tm, "seq": n, "action": "renew", "supervisorEpoch": e + 1 }),
    )
    .await;
    assert_eq!(r["structuredContent"]["error"], "supervision_lost", "{r}");
    // Renew, then approve with the epoch.
    let r = tool(
        app,
        ta,
        "task_supervise",
        json!({ "team": tm, "seq": n, "action": "renew", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let r = tool(
        app,
        ta,
        "task_approve",
        json!({ "team": tm, "seq": n, "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    // The worker's account cannot take supervision over MCP either.
    let n2 = add(
        app,
        ta,
        tm,
        json!({ "title": "y", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n2).await;
    let r = tool(
        app,
        tb,
        "task_supervise",
        json!({ "team": tm, "seq": n2, "action": "take" }),
    )
    .await;
    assert_eq!(r["structuredContent"]["error"], "forbidden", "{r}");
    // Release over MCP.
    let r = tool(
        app,
        tc,
        "task_supervise",
        json!({ "team": tm, "seq": n2, "action": "take" }),
    )
    .await;
    let e2 = r["structuredContent"]["facts"]["supervisorEpoch"]
        .as_i64()
        .unwrap();
    let r = tool(
        app,
        tc,
        "task_supervise",
        json!({ "team": tm, "seq": n2, "action": "release", "supervisorEpoch": e2 }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    // Force-release over MCP: by the decider, and refused for another account's issuer task.
    let n3 = add(app, ta, tm, json!({ "title": "z" })).await;
    claim(app, tb, tm, n3).await;
    let r = tool(
        app,
        tc,
        "task_force_release",
        json!({ "team": tm, "seq": n3, "reason": "stuck" }),
    )
    .await;
    assert_eq!(r["structuredContent"]["error"], "forbidden", "{r}");
    let r = tool(
        app,
        ta,
        "task_force_release",
        json!({ "team": tm, "seq": n3, "reason": "stuck" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["facts"]["to"], "open", "{r}");
    // A silent issuer over MCP: another lead agent approves through the fallback.
    let n4 = add(app, ta, tm, json!({ "title": "w", "review": true })).await;
    submitted(app, tb, tm, n4).await;
    silence(&t.db, &f.alice.0, 120).await;
    let r = tool(app, tc, "task_approve", json!({ "team": tm, "seq": n4 })).await;
    assert_eq!(r["isError"], false, "{r}");
}

// ── 5. Schema v12 ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_11_database_migrates_to_12_with_nobody_silent_and_nothing_supervised() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3c_v11");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 11).await.unwrap();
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
        vec![12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    // The existing account counts as active from the upgrade on.
    let fresh: bool = sqlx::query_scalar(&mdb.s(
        "SELECT last_lead_activity_at > clock_timestamp() - interval '1 minute' FROM @@.accounts WHERE uid = $1",
    ))
    .bind(a.uid)
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert!(fresh);
    let row: (Option<uuid::Uuid>, i64, bool, bool) = sqlx::query_as(&mdb.s(
        "SELECT supervisor_uid, supervisor_epoch, review_claimed_at IS NULL, orphan_fallback_at IS NULL FROM @@.task_meta",
    ))
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (None, 0, true, true));
    // A holder needs its lease end (and the reverse); the epoch is never negative.
    for bad in [
        "UPDATE @@.task_meta SET supervisor_epoch = -1",
        "UPDATE @@.task_meta SET supervisor_uid = gen_random_uuid()",
        "UPDATE @@.task_meta SET supervisor_lease_until = clock_timestamp()",
    ] {
        let r = sqlx::query(&mdb.s(bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    sqlx::query(&mdb.s(
        "UPDATE @@.task_meta SET supervisor_uid = $1, supervisor_lease_until = clock_timestamp(), supervisor_epoch = 1",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
}

// ── 6. Review fixes ──────────────────────────────────────────────────────

/// The task's stored supervision row: (holder, lease end is in the future, epoch).
async fn sup_row(db: &Db, team: &str, seq: i64) -> (Option<uuid::Uuid>, Option<bool>, i64) {
    sqlx::query_as(&db.s(
        "SELECT supervisor_uid, supervisor_lease_until > clock_timestamp(), supervisor_epoch
         FROM @@.task_meta WHERE team = $1 AND seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// Move the current hold's start `taken_ago` seconds back; with `until_ago`, also end the
/// lease that many seconds ago.
async fn hold(db: &Db, team: &str, seq: i64, taken_ago: i64, until_ago: Option<i64>) {
    sqlx::query(&db.s(
        "UPDATE @@.task_meta SET supervisor_taken_at = clock_timestamp() - make_interval(secs => $3),
           supervisor_lease_until = CASE WHEN $4::float8 IS NULL THEN supervisor_lease_until
             ELSE clock_timestamp() - make_interval(secs => $4) END
         WHERE team = $1 AND seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .bind(taken_ago as f64)
    .bind(until_ago.map(|u| u as f64))
    .execute(&db.pool)
    .await
    .unwrap();
}

fn released_reasons(rows: &[(String, Option<String>, Value)]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.0 == "task.supervision_released")
        .map(|r| r.2["reason"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn a_returning_issuer_preempts_the_fallback_holder_and_a_refused_request_counts() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "back";
    let mut ns = Vec::new();
    for title in ["a", "b", "c"] {
        let n = add(app, ta, tm, json!({ "title": title, "review": true })).await;
        submitted(app, tb, tm, n).await;
        ns.push(n);
    }
    // Alice is silent; carol takes the review of #1 through the fallback.
    silence(&t.db, &f.alice.0, 120).await;
    take(app, tc, tm, ns[0]).await;
    // Alice comes back: her approve (by right) pre-empts carol's fallback lease.
    let r = op(app, ta, tm, ns[0], "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "done");
    let rows = change_rows(&t.db, tm, ns[0]).await;
    assert_eq!(released_reasons(&rows), vec!["preempted"], "{rows:?}");
    let audits = audit(&t.db).await;
    let a = audits
        .iter()
        .rev()
        .find(|(a, _)| a == "board.task.approve")
        .unwrap();
    assert_eq!(a.1["supervisionPreempted"], true, "{a:?}");
    // #2: alice's take pre-empts carol's fallback lease.
    silence(&t.db, &f.alice.0, 120).await;
    let e = take(app, tc, tm, ns[1]).await;
    let r = supervise(app, ta, tm, ns[1], json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["supervisorEpoch"], e + 1);
    assert_eq!(r.json()["task"]["supervisor"]["name"], "alice");
    let rows = change_rows(&t.db, tm, ns[1]).await;
    assert_eq!(released_reasons(&rows), vec!["preempted"], "{rows:?}");
    // #3: a refused request of alice on her own task already ends her silence: carol's
    // fallback lease then gives carol nothing.
    silence(&t.db, &f.alice.0, 120).await;
    let e = take(app, tc, tm, ns[2]).await;
    let r = op(app, ta, tm, ns[2], "force-release", json!({})).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(lead_age(&t.db, &f.alice.0).await.unwrap() < 30.0);
    let r = op(
        app,
        tc,
        tm,
        ns[2],
        "approve",
        json!({ "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = supervise(
        app,
        tc,
        tm,
        ns[2],
        json!({ "action": "renew", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // An any_lead holder is not pre-empted by the issuer (every lead decides by right there).
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "d", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    take(app, tc, tm, n).await;
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
}

#[tokio::test]
async fn the_lease_never_grants_rights_and_a_decider_change_ends_it() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "grant";
    let carol = format!("lead:{}", f.carol.0.uid);
    let dave = format!("lead:{}", f.dave.0.uid);
    // A claimed task: force-release.
    let n = add(app, ta, tm, json!({ "title": "x", "decider": carol })).await;
    claim(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    let r = op(app, ta, tm, n, "edit", json!({ "decider": dave })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(released_reasons(&rows), vec!["decider_changed"], "{rows:?}");
    let r = op(
        app,
        tc,
        tm,
        n,
        "force-release",
        json!({ "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r.status.as_u16() / 100, 4, "{}", r.body);
    assert_ne!(r.status, 200);
    let r = op(app, tc, tm, n, "force-release", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, td, tm, n, "force-release", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A task in review: approve.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "y", "review": true, "decider": carol }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    let r = op(app, ta, tm, n, "edit", json!({ "decider": dave })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tc, tm, n, "approve", json!({ "supervisorEpoch": e })).await;
    assert_eq!(r.status.as_u16() / 100, 4, "{}", r.body);
    let r = op(app, tc, tm, n, "approve", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, td, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn renewals_stop_at_the_hold_limit_and_the_holder_waits_one_lease() {
    let Some(url) = pg_url() else { return };
    let t = setup_open_with(&url, "bc_m3c", "", |cfg| {
        cfg.supervise_lease_secs = 600;
        cfg.supervise_hold_max_secs = 1200;
    })
    .await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "cap";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "x", "review": true, "decider": "any_lead" }),
    )
    .await;
    submitted(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    let renew = json!({ "action": "renew", "supervisorEpoch": e });
    // Near the limit, a renew is cut to the limit.
    hold(&t.db, tm, n, 1150, Some(-10)).await;
    let r = supervise(app, tc, tm, n, renew.clone()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let until = r.json()["until"].as_str().unwrap().to_string();
    let left: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM $1::timestamptz - clock_timestamp())::float8",
    )
    .bind(&until)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert!(left > 0.0 && left < 60.0, "{left}");
    // At the limit, no more renewals.
    hold(&t.db, tm, n, 1300, None).await;
    let r = supervise(app, tc, tm, n, renew.clone()).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(r.json()["message"].as_str().unwrap().contains("limit"));
    // The hold ran its full length: carol waits one lease length, others may take now.
    hold(&t.db, tm, n, 1300, Some(100)).await;
    let r = supervise(app, tc, tm, n, json!({ "action": "take" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    let e = take(app, td, tm, n).await;
    assert_eq!(e, 2);
    // Releasing and taking again does not start a new hold.
    hold(&t.db, tm, n, 1000, None).await;
    let r = supervise(
        app,
        td,
        tm,
        n,
        json!({ "action": "release", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = supervise(app, td, tm, n, json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let held: f64 = sqlx::query_scalar(&t.db.s(
        "SELECT extract(epoch FROM clock_timestamp() - supervisor_taken_at)::float8 FROM @@.task_meta WHERE team = $1 AND seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert!(held > 990.0, "{held}");
}

#[tokio::test]
async fn the_holder_claiming_the_task_ends_its_supervision() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tc) = (&t.app, &f.alice.1, &f.carol.1);
    let tm = "self";
    let n = add(app, ta, tm, json!({ "title": "x", "decider": "any_lead" })).await;
    take(app, tc, tm, n).await;
    let r = op(app, tc, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(released_reasons(&rows), vec!["holder_claimed"], "{rows:?}");
    // Others decide again: the issuer force-releases.
    let r = op(app, ta, tm, n, "force-release", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

/// A lease the issuer's runner took on the plain API (off the lead channel) while another
/// account did the work never becomes a lease on the issuer's own work: the claim that makes
/// the issuer's account the owner (claim-next here) ends it, so it blocks no other lead.
#[tokio::test]
async fn an_off_channel_lease_ends_when_the_holder_claims_the_task_next() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "self";
    let n = add(app, ta, tm, json!({ "title": "x", "decider": "any_lead" })).await;
    let e = claim(app, tb, tm, n).await;
    // Bob does the work: alice's runner token on /v1 may supervise it.
    take(app, ta, tm, n).await;
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!show(app, ta, tm, n, false).await["task"]["supervisor"].is_null());
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/tasks/claim-next"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["seq"].as_i64(), Some(n), "{}", r.body);
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(released_reasons(&rows), vec!["holder_claimed"], "{rows:?}");
    // Alice's runner, off the lead channel, cannot take it back on its own work...
    let r = supervise(app, ta, tm, n, json!({ "action": "take" })).await;
    assert_eq!(r.status, 403, "{}", r.body);
    // ...and nothing blocks another lead.
    take(app, tc, tm, n).await;
}

#[tokio::test]
async fn the_fallback_covers_reopen_and_retry_but_never_cancel_edit_or_the_decider() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "scope";
    // A done task, a discarded task, an open task.
    let done = add(app, ta, tm, json!({ "title": "done" })).await;
    let e = claim(app, tb, tm, done).await;
    let r = op(
        app,
        tb,
        tm,
        done,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "did it" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let gone = add(app, ta, tm, json!({ "title": "gone" })).await;
    for _ in 0..3 {
        let e = claim(app, tb, tm, gone).await;
        let r = op(
            app,
            tb,
            tm,
            gone,
            "release",
            json!({ "leaseEpoch": e, "reason": "worker crashed" }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let open = add(app, ta, tm, json!({ "title": "open" })).await;
    silence(&t.db, &f.alice.0, 120).await;
    // Refused through the fallback: cancel, edit, decider change.
    let r = op(app, tc, tm, open, "cancel", json!({})).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, tc, tm, open, "edit", json!({ "title": "mine" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = op(app, tc, tm, open, "edit", json!({ "decider": "any_lead" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // Allowed through the fallback: reopen and retry of a discarded task.
    let r = op(app, tc, tm, done, "reopen", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tc, tm, gone, "retry", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "open");
    for n in [done, gone] {
        let rows = change_rows(&t.db, tm, n).await;
        assert_eq!(
            kinds(&rows)
                .iter()
                .filter(|k| **k == "task.orphan_fallback")
                .count(),
            1,
            "#{n}: {rows:?}"
        );
    }
}

#[tokio::test]
async fn force_release_of_a_blocked_task_and_no_fallback_mark_when_nothing_was_released() {
    let Some(url) = pg_url() else { return };
    let t = setup_orphan(&url, 60).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "blocked";
    let n = add(app, ta, tm, json!({ "title": "x" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "block",
        json!({ "leaseEpoch": e, "reason": "waiting" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, ta, tm, n, "force-release", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["from"], "blocked");
    assert_eq!(r.json()["task"]["state"], "open");
    // A lease that already ran out, force-released through the fallback: nothing released,
    // so no fallback is recorded.
    let n = add(app, ta, tm, json!({ "title": "y" })).await;
    claim(app, tb, tm, n).await;
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $2
           AND team_uid = (SELECT uid FROM @@.teams WHERE team = $1)"))
    .bind(tm)
    .bind(n)
    .execute(&t.db.pool)
    .await
    .unwrap();
    silence(&t.db, &f.alice.0, 120).await;
    let r = op(app, tc, tm, n, "force-release", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["released"], false, "{}", r.body);
    assert!(
        r.json()["task"]["times"]["orphanFallbackAt"].is_null(),
        "{}",
        r.body
    );
    let rows = change_rows(&t.db, tm, n).await;
    assert!(!kinds(&rows).contains(&"task.orphan_fallback"), "{rows:?}");
}

#[tokio::test]
async fn approve_and_cancel_end_the_lease() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m3c", "").await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "ends";
    let body = json!({ "title": "x", "review": true, "decider": "any_lead" });
    let n = add(app, ta, tm, body.clone()).await;
    submitted(app, tb, tm, n).await;
    let e = take(app, tc, tm, n).await;
    let r = op(app, tc, tm, n, "approve", json!({ "supervisorEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(sup_row(&t.db, tm, n).await.0, None);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(released_reasons(&rows), vec!["decided"], "{rows:?}");
    let n = add(app, ta, tm, body).await;
    take(app, tc, tm, n).await;
    let r = op(app, ta, tm, n, "cancel", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"]["supervisor"].is_null(), "{}", r.body);
    assert_eq!(sup_row(&t.db, tm, n).await.0, None);
    let rows = change_rows(&t.db, tm, n).await;
    assert_eq!(released_reasons(&rows), vec!["decided"], "{rows:?}");
}
