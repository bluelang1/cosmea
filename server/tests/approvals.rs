//! Against a real PostgreSQL: a worker's runner asks for one refused action
//! (fenced, the task blocked with its lease kept), the server classes it by rule, eligible
//! deciders decide low-risk requests, only a person's browser session decides high-risk ones,
//! the `/approvals` page, expiry by the sweeper (the task is not released), closing when the
//! attempt ends, the rescue of a dead runner's blocked task, `waiting=me`, MCP and the schema.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;

const LEGACY: &str = "2025-11-25";
const HASH: &str = "3f79bb7b435b05321651daefd374cdc681dc06faa65e374e38337b88ca046dea";

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

fn session_headers(cookie: &str, csrf: bool) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
    ];
    if csrf {
        h.push(("x-csrf-token", csrf_of(cookie)));
    }
    h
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

fn ask_body(epoch: i64, rule: &str, summary: &str) -> Value {
    json!({ "leaseEpoch": epoch, "tool": "Bash", "rule": rule, "summary": summary, "actionHash": HASH })
}

async fn request(app: &Router, tok: &str, team: &str, seq: i64, body: Value) -> Res {
    op(app, tok, team, seq, "approvals", body).await
}

/// Request and return the id.
async fn requested(app: &Router, tok: &str, team: &str, seq: i64, epoch: i64, rule: &str) -> i64 {
    let r = request(
        app,
        tok,
        team,
        seq,
        ask_body(epoch, rule, "Bash: npm install left-pad"),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["approval"]["id"].as_i64().unwrap()
}

async fn decide(app: &Router, tok: &str, id: i64, body: Value) -> Res {
    call(
        app,
        tok,
        "POST",
        &format!("/v1/approvals/{id}/decide"),
        Some(body),
    )
    .await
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

async fn waiting(app: &Router, tok: &str) -> Value {
    let r = call(app, tok, "GET", "/v1/approvals?waiting=me", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains("@example.com"), "{}", r.body);
    r.json()
}

fn ids(v: &Value) -> Vec<i64> {
    v["approvals"]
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

/// (state, close reason, decided_by_kind) of a request.
async fn a_row(db: &Db, id: i64) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        &db.s(
            "SELECT state, close_reason, decided_by_kind FROM @@.approval_requests WHERE id = $1",
        ),
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn overdue(db: &Db, id: i64) {
    sqlx::query(&db.s(
        "UPDATE @@.approval_requests SET requested_at = clock_timestamp() - interval '31 minutes',
           expires_at = clock_timestamp() - interval '1 minute' WHERE id = $1",
    ))
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// Age the open attempt's heartbeat and every runner's signs of life (as the fencing tests do).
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

/// alice decides (bob issues his tasks naming her), bob works, carol and dave are
/// other leads.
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

/// Bob's runner may ask for approvals only on bob's own tasks (a request from
/// another account's task is refused), so bob issues the task and names alice its decider.
/// Before that rule alice issued it and bob worked it: a foreign attempt.
async fn add_for_bob(app: &Router, f: &Four, team: &str, mut body: Value) -> i64 {
    if body.get("decider").is_none() {
        body["decider"] = json!(format!("lead:{}", f.alice.0.uid));
    }
    add(app, &f.bob.1, team, body).await
}

async fn setup_a(url: &str) -> T {
    setup_with(url, "bc_m3g", "", |cfg| cfg.rescue_after_secs = 30).await
}

// ── 1. Request, low risk, decided by an eligible lead ────────────────────

#[tokio::test]
async fn a_low_risk_request_blocks_the_task_and_the_issuers_lead_approves_it_once() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "low";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = request(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "tool": "Bash", "rule": "profile.command_not_allowed",
                "summary": "Bash: npm install left-pad", "actionHash": HASH, "timeoutSecs": 600 }),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let v = r.json();
    let id = v["approval"]["id"].as_i64().unwrap();
    assert_eq!(v["approval"]["state"], "open");
    assert_eq!(v["approval"]["risk"], "low");
    assert_eq!(v["approval"]["summary"], "Bash: npm install left-pad");
    assert_eq!(v["approval"]["requestedBy"]["name"], "bob");
    assert_eq!(v["task"]["state"], "blocked");
    assert_eq!(v["task"]["approval"]["id"], id);
    assert_eq!(v["task"]["approval"]["risk"], "low");
    assert!(v["task"]["approval"]["expiresAt"].is_string());
    // A second open request is refused.
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e, "profile.command_not_allowed", "Bash: ls"),
    )
    .await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // The asking runner, and a plain other lead, are refused; nothing changes.
    let r = decide(app, tb, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = decide(app, tc, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    assert_eq!(a_row(&t.db, id).await.0, "open");
    // The issuer's lead token (the decider) approves: an agent.
    let r = decide(
        app,
        ta,
        id,
        json!({ "decision": "approve", "reason": "fine once" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["approval"]["state"], "approved");
    assert_eq!(v["approval"]["decidedBy"]["name"], "alice");
    assert_eq!(v["approval"]["decidedBy"]["kind"], "agent");
    assert_eq!(v["approval"]["reason"], "fine once");
    assert!(!r.body.contains("@example.com"), "{}", r.body);
    // The decision does not unblock: the runner acts on it.
    assert_eq!(v["task"]["state"], "blocked");
    assert!(v["task"]["approval"].is_null());
    // Deciding twice is refused.
    let r = decide(app, ta, id, json!({ "decision": "deny" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // The runner unblocks (fenced) and carries on; the request stays approved.
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        a_row(&t.db, id).await,
        ("approved".into(), None, Some("agent".into()))
    );
    // The task's requests.
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n}/approvals"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approvals"][0]["id"], id);
    // Change rows carry ids, risk and decision, never the summary.
    let rows = change_rows(&t.db, tm, n).await;
    let k = kinds(&rows);
    assert!(k.contains(&"approval.requested"), "{k:?}");
    assert!(k.contains(&"approval.decided"), "{k:?}");
    for (_, _, p) in &rows {
        let s = p.to_string();
        assert!(
            !s.contains("npm") && !s.contains("left-pad") && !s.contains("fine once"),
            "{s}"
        );
    }
    let row = rows.iter().find(|r| r.0 == "approval.requested").unwrap();
    assert_eq!(row.2["approval"], id);
    assert_eq!(row.2["risk"], "low");
    let row = rows.iter().find(|r| r.0 == "approval.decided").unwrap();
    assert_eq!(row.2["decision"], "approved");
    assert_eq!(row.2["kind"], "agent");
    assert_eq!(row.2["decidedBy"], f.alice.0.uid.to_string());
    // Deciding is lead activity.
    let fresh: bool = sqlx::query_scalar(&t.db.s(
        "SELECT last_lead_activity_at > clock_timestamp() - interval '1 minute' FROM @@.accounts WHERE uid = $1",
    ))
    .bind(f.alice.0.uid)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert!(fresh);
}

// ── 2. What may be requested, and by whom ────────────────────────────────

#[tokio::test]
async fn requests_are_fenced_classed_by_the_server_and_never_rules_are_not_requestable() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "fence";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let s = "Bash: git push origin main";
    for rule in [
        "never.push",
        "never.credentials",
        "profile.tool_not_allowed",
        "product.rule",
    ] {
        let r = request(app, tb, tm, n, ask_body(e, rule, s)).await;
        assert_eq!(
            st(&r),
            (422, "not_requestable".into()),
            "{rule}: {}",
            r.body
        );
    }
    // A caller-sent risk is not accepted (the server computes it).
    let mut b = ask_body(e, "profile.outside_worktree", "Read: /etc/hosts");
    b["risk"] = json!("low");
    assert_eq!(st(&request(app, tb, tm, n, b).await).0, 422);
    for (field, bad) in [
        ("rule", json!("profile.made_up")),
        ("tool", json!("WebFetch")),
        ("summary", json!("Bash: ls \u{202E}txt")),
        ("summary", json!("Bash: ls\nrm -rf x")),
        (
            "summary",
            json!(format!("Bash: tool --{}=hunter2", concat!("pass", "word"))),
        ),
        (
            "summary",
            json!(format!(
                "Bash: curl https://{}@x.test",
                concat!("gh", "p_", "abcdefghij")
            )),
        ),
        ("summary", json!("x".repeat(321))),
        ("actionHash", json!("ABC")),
        ("timeoutSecs", json!(59)),
    ] {
        let mut b = ask_body(e, "profile.command_not_allowed", "Bash: npm test");
        b[field] = bad.clone();
        let r = request(app, tb, tm, n, b).await;
        assert_eq!(st(&r), (422, "invalid".into()), "{field}={bad}: {}", r.body);
    }
    // A stale epoch and another runner are refused as lease_lost; a session holds no lease.
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e + 1, "profile.command_not_allowed", "Bash: ls"),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = request(
        app,
        tc,
        tm,
        n,
        ask_body(e, "profile.command_not_allowed", "Bash: ls"),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let cookie = session(&t.db, &f.bob.0, "test").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/approvals"),
        &session_headers(&cookie, true),
        Some(ask_body(e, "profile.command_not_allowed", "Bash: ls").to_string()),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.approval_requests").await,
        0
    );
    assert_eq!(show(app, ta, tm, n).await["state"], "claimed");
    // At most 5 per attempt (withdrawn ones count); withdraw unblocks.
    for i in 0..5 {
        let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
        let r = op(
            app,
            tb,
            tm,
            n,
            &format!("approvals/{id}/withdraw"),
            json!({ "leaseEpoch": e }),
        )
        .await;
        assert_eq!(r.status, 200, "{i}: {}", r.body);
        assert_eq!(r.json()["task"]["state"], "claimed");
        assert_eq!(a_row(&t.db, id).await.1.as_deref(), Some("withdrawn"));
    }
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e, "profile.command_not_allowed", "Bash: ls"),
    )
    .await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(r.body.contains("most one attempt"), "{}", r.body);
}

// ── 3. High risk: a person only ──────────────────────────────────────────

#[tokio::test]
async fn a_high_risk_request_is_decided_only_by_a_persons_session_with_csrf() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "high";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.outside_worktree").await;
    assert_eq!(show(app, ta, tm, n).await["approval"]["risk"], "high");
    // Every kind of token is refused, the issuer's own lead token included.
    for tok in [ta, tb] {
        let r = decide(app, tok, id, json!({ "decision": "approve" })).await;
        assert_eq!(st(&r), (403, "person_required".into()), "{}", r.body);
    }
    let r = tool(
        app,
        ta,
        "approval_decide",
        json!({ "approval": id, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("person_required"), "{r}");
    // The token caller sees it listed as not decidable.
    let w = waiting(app, ta).await;
    assert_eq!(ids(&w), vec![id]);
    assert_eq!(w["approvals"][0]["decidable"], false);
    // A session without the CSRF token is refused before anything runs.
    let cookie = session(&t.db, &f.alice.0, "test").await;
    let path = format!("/v1/approvals/{id}/decide");
    let body = json!({ "decision": "approve" }).to_string();
    let r = send(
        app,
        "POST",
        &path,
        &session_headers(&cookie, false),
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(a_row(&t.db, id).await.0, "open");
    // Another account's session is not eligible (not the decider).
    let other = session(&t.db, &f.carol.0, "test").await;
    let r = send(
        app,
        "POST",
        &path,
        &session_headers(&other, true),
        Some(body.clone()),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The issuer's session with CSRF approves: a person.
    let r = send(
        app,
        "POST",
        &path,
        &session_headers(&cookie, true),
        Some(body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approval"]["decidedBy"]["kind"], "person");
    assert_eq!(
        a_row(&t.db, id).await,
        ("approved".into(), None, Some("person".into()))
    );
    let rows = change_rows(&t.db, tm, n).await;
    let row = rows.iter().find(|r| r.0 == "approval.decided").unwrap();
    assert_eq!(row.2["risk"], "high");
    assert_eq!(row.2["kind"], "person");
}

// ── 4. Supervision ───────────────────────────────────────────────────────

#[tokio::test]
async fn under_a_supervision_lease_only_the_holder_decides() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc, td) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "sup";
    let n = add_for_bob(
        app,
        &f,
        tm,
        json!({ "title": "one", "decider": "any_lead" }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    let r = op(app, tc, tm, n, "supervise", json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let se = r.json()["supervisorEpoch"].as_i64().unwrap();
    for tok in [td, ta] {
        let r = decide(app, tok, id, json!({ "decision": "approve" })).await;
        assert_eq!(st(&r), (409, "supervised_by_other".into()), "{}", r.body);
    }
    assert_eq!(ids(&waiting(app, tc).await), vec![id]);
    assert!(ids(&waiting(app, td).await).is_empty());
    let r = decide(
        app,
        tc,
        id,
        json!({ "decision": "deny", "supervisorEpoch": se + 1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "supervision_lost".into()), "{}", r.body);
    let r = decide(
        app,
        tc,
        id,
        json!({ "decision": "deny", "supervisorEpoch": se }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approval"]["state"], "denied");
}

// ── 5. Expiry, attempt end, rescue ───────────────────────────────────────

#[tokio::test]
async fn an_expired_request_changes_only_its_row_and_a_dead_runner_is_still_rescued() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "exp";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    overdue(&t.db, id).await;
    // Past its time but not swept yet: deciding is refused, and it is not listed.
    let r = decide(app, ta, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(ids(&waiting(app, ta).await).is_empty());
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.approvals_expired, 1, "{s:?}");
    assert_eq!(a_row(&t.db, id).await.0, "expired");
    // The task is not released: still blocked and held by bob's runner, no failure.
    let task = show(app, ta, tm, n).await;
    assert_eq!(task["state"], "blocked");
    assert!(task["approval"].is_null());
    assert_eq!(task["failuresSinceReset"], 0);
    let rows = change_rows(&t.db, tm, n).await;
    let row = rows.iter().find(|r| r.0 == "approval.expired").unwrap();
    assert_eq!(row.2["approval"], id);
    assert!(!kinds(&rows).contains(&"task.expired"), "{rows:?}");
    let r = decide(app, ta, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    // The live runner was told "denied by timeout": it unblocks and carries on.
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A runner that dies while waiting: the rescue opens the task and closes the request.
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    age(&t.db, tm, n, 60).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "open");
    assert_eq!(
        a_row(&t.db, id).await,
        ("withdrawn".into(), Some("attempt_ended".into()), None)
    );
    // A runner that dies after its request expired: rescued all the same.
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    overdue(&t.db, id).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.approvals_expired, 1, "{s:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "blocked");
    age(&t.db, tm, n, 60).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.rescued, 1, "{s:?}");
    assert_eq!(show(app, ta, tm, n).await["state"], "open");
}

#[tokio::test]
async fn the_attempt_ending_closes_the_request_and_a_decision_after_it_is_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "end";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "release",
        json!({ "leaseEpoch": e, "reason": "stopping" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        a_row(&t.db, id).await,
        ("withdrawn".into(), Some("attempt_ended".into()), None)
    );
    let r = decide(app, ta, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    let row = rows.iter().find(|r| r.0 == "approval.withdrawn").unwrap();
    assert_eq!(row.2["reason"], "attempt_ended");
    assert!(!rows.iter().any(|r| r.0 == "approval.decided"));
}

// ── 6. waiting=me, MCP, Idempotency-Key ──────────────────────────────────

#[tokio::test]
async fn waiting_for_me_mcp_and_idempotency_keys() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "mcp";
    let n = add_for_bob(app, &f, tm, json!({ "title": "one" })).await;
    let e = claim(app, tb, tm, n).await;
    // The same Idempotency-Key replays the first answer and makes one request.
    let mut h = bearer(tb);
    h.push(("idempotency-key", "m3g-req-1".into()));
    let path = format!("/v1/teams/{tm}/tasks/{n}/approvals");
    let body = ask_body(e, "profile.command_not_allowed", "Bash: npm ci").to_string();
    let r1 = send(app, "POST", &path, &h, Some(body.clone())).await;
    let r2 = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!(r1.status, 201, "{}", r1.body);
    assert_eq!((r2.status, &r2.body), (r1.status, &r1.body));
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.approval_requests").await,
        1
    );
    let id = r1.json()["approval"]["id"].as_i64().unwrap();
    // waiting=me: the decider sees it (decidable), the asking runner and others do not.
    let w = waiting(app, ta).await;
    assert_eq!(ids(&w), vec![id]);
    assert_eq!(w["approvals"][0]["decidable"], true);
    assert!(ids(&waiting(app, tb).await).is_empty());
    assert!(ids(&waiting(app, tc).await).is_empty());
    let r = call(app, ta, "GET", "/v1/approvals", None).await;
    assert_eq!(st(&r).0, 422, "{}", r.body);
    // MCP: list and a low-risk decision (with a key on the decide route too).
    let r = tool(app, ta, "approval_list", json!({ "waiting": "me" })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["facts"]["approvals"][0]["id"], id);
    assert_eq!(
        r["structuredContent"]["facts"]["approvals"][0]["risk"],
        "low"
    );
    assert!(!r.to_string().contains("@example.com"), "{r}");
    let r = tool(
        app,
        tc,
        "approval_decide",
        json!({ "approval": id, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    let r = tool(
        app,
        ta,
        "approval_decide",
        json!({ "approval": id, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        r["structuredContent"]["facts"]["approval"]["state"],
        "approved"
    );
    assert_eq!(a_row(&t.db, id).await.2.as_deref(), Some("agent"));
    let r = decide(app, ta, 999_999, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (404, "not_found".into()), "{}", r.body);
    let r = decide(app, ta, id, json!({ "decision": "maybe" })).await;
    assert_eq!(st(&r).0, 422, "{}", r.body);
}

// ── 7. The /approvals page ───────────────────────────────────────────────

#[tokio::test]
async fn the_page_shows_the_exact_action_escaped_and_its_buttons_decide() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, tb) = (&t.app, &f.bob.1);
    let tm = "page";
    let n = add_for_bob(
        app,
        &f,
        tm,
        json!({ "title": "Fix <b>the</b> build & ship" }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let summary = "Bash: echo <script>alert(1)</script> & ls";
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e, "profile.outside_worktree", summary),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.json()["approval"]["id"].as_i64().unwrap();
    let cookie = session(&t.db, &f.alice.0, "test").await;
    // The account page links to it.
    let r = get(app, "/account", Some(&cookie)).await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("<a href=\"/approvals\""), "{}", r.body);
    // Signed out: to the sign-in page.
    let r = get(app, "/approvals", None).await;
    assert_eq!(r.status, 303);
    let r = get(app, "/approvals", Some(&cookie)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    security_headers_ok(&r.headers);
    let html = &r.body;
    assert!(
        html.contains(
            "<pre class=\"action\">Bash: echo &lt;script&gt;alert(1)&lt;/script&gt; &amp; ls</pre>"
        ),
        "{html}"
    );
    assert!(!html.contains("<script"), "{html}");
    assert!(
        html.contains("#1 Fix &lt;b&gt;the&lt;/b&gt; build &amp; ship"),
        "{html}"
    );
    assert!(html.contains("profile.outside_worktree"), "{html}");
    assert!(
        html.contains("<span class=\"tag bad\">high</span>"),
        "{html}"
    );
    assert!(
        html.contains("run exactly the action shown below, once"),
        "{html}"
    );
    assert!(
        html.contains(&format!("action=\"/approvals/{id}/decide\"")),
        "{html}"
    );
    let csrf = hidden(html, "csrf");
    // Without the CSRF token: refused, nothing decided.
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &cookie,
        &[("decision", "approve")],
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(a_row(&t.db, id).await.0, "open");
    // Another person who may not decide gets the refusal as a page.
    let other = session(&t.db, &f.carol.0, "test").await;
    let page = get(app, "/approvals", Some(&other)).await;
    assert!(!page.body.contains("alert(1)"), "{}", page.body);
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &other,
        &[
            ("csrf", &hidden(&page.body, "csrf")),
            ("decision", "approve"),
        ],
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    // A suspended account opens nothing here and decides nothing, as the API refuses its
    // session; lifting the suspension gives the page back.
    let suspend = |until: &'static str| {
        let db = &t.db;
        let uid = f.alice.0.uid;
        async move {
            sqlx::query(&db.s(&format!(
                "UPDATE @@.accounts SET suspended_until = {until} WHERE uid = $1"
            )))
            .bind(uid)
            .execute(&db.pool)
            .await
            .unwrap();
        }
    };
    suspend("clock_timestamp() + interval '1 day'").await;
    let r = get(app, "/approvals", Some(&cookie)).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(
        !r.body.contains("alert(1)") && !r.body.contains("/decide"),
        "{}",
        r.body
    );
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &cookie,
        &[("csrf", &csrf), ("decision", "approve")],
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(a_row(&t.db, id).await.0, "open");
    suspend("NULL").await;
    let r = get(app, "/approvals", Some(&cookie)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Approve with the token: a person's decision; the page says so and lists nothing more.
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &cookie,
        &[
            ("csrf", &csrf),
            ("decision", "approve"),
            ("reason", "checked <it>"),
        ],
    )
    .await;
    assert_eq!(r.status, 303, "{}", r.body);
    assert_eq!(r.location(), "/approvals?done=approved");
    assert_eq!(
        a_row(&t.db, id).await,
        ("approved".into(), None, Some("person".into()))
    );
    let r = get(app, "/approvals?done=approved", Some(&cookie)).await;
    assert!(
        r.body
            .contains("Approved: the worker may run that action once."),
        "{}",
        r.body
    );
    assert!(
        r.body.contains("Nothing waits for your decision."),
        "{}",
        r.body
    );
    // Deciding again from a stale page: the refusal as a page (409).
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &cookie,
        &[("csrf", &csrf), ("decision", "deny")],
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    // The deny button.
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    let r = post_form(
        app,
        &format!("/approvals/{id}/decide"),
        &cookie,
        &[("csrf", &csrf), ("decision", "deny")],
    )
    .await;
    assert_eq!(r.location(), "/approvals?done=denied");
    assert_eq!(a_row(&t.db, id).await.0, "denied");
}

// ── 8. Schema ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_15_database_migrates_to_16_with_no_requests() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3g_v15");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 15).await.unwrap();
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
        vec![16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    assert_eq!(
        count(&mdb, "SELECT count(*) FROM @@.approval_requests").await,
        0
    );
    let attempt: i64 = sqlx::query_scalar(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, lease_epoch, task_type, claimed_at,
           tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
         VALUES ('t-1', 1, $1, 1, 'implement', clock_timestamp(), 0, 0, 0, 0) RETURNING id",
    ))
    .bind(a.uid)
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    let insert = |risk: &str, hash: &str, state: &str, extra_cols: &str, extra: &str| {
        format!(
            "INSERT INTO @@.approval_requests (task_uid, team, seq, attempt_id, lease_epoch, runner_uid,
               account_uid, tool, rule, risk, action_summary, action_hash, requested_at, expires_at, state {extra_cols})
             VALUES ('t-1', 'alpha', 1, {attempt}, 1, gen_random_uuid(), '{a}', 'Bash', 'profile.command_not_allowed',
               '{risk}', 'Bash: ls', '{hash}', clock_timestamp(), clock_timestamp() + interval '30 minutes', '{state}' {extra})",
            a = a.uid,
        )
    };
    sqlx::query(&mdb.s(&insert("low", HASH, "open", "", "")))
        .execute(&mdb.pool)
        .await
        .unwrap();
    // One open request per task; risk, hash, states and their columns are checked.
    for bad in [
        insert("low", HASH, "open", "", ""),
        insert(
            "medium",
            HASH,
            "withdrawn",
            ", closed_at, close_reason",
            ", clock_timestamp(), 'withdrawn'",
        ),
        insert(
            "low",
            "ABC",
            "withdrawn",
            ", closed_at, close_reason",
            ", clock_timestamp(), 'withdrawn'",
        ),
        insert("low", HASH, "approved", "", ""),
        insert("low", HASH, "expired", "", ""),
        insert(
            "low",
            HASH,
            "withdrawn",
            ", reason, closed_at, close_reason",
            ", 'x', clock_timestamp(), 'withdrawn'",
        ),
    ] {
        let r = sqlx::query(&mdb.s(&bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    sqlx::query(&mdb.s(&insert(
        "high",
        HASH,
        "withdrawn",
        ", closed_at, close_reason",
        ", clock_timestamp(), 'withdrawn'",
    )))
    .execute(&mdb.pool)
    .await
    .unwrap();
}

// ── 9. More cases ───────────────────────────────────────────────────────

#[tokio::test]
async fn the_orphan_fallback_never_decides_an_approval() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m3g_orph", "", |cfg| {
        cfg.rescue_after_secs = 30;
        cfg.orphan_after_secs = 60;
    })
    .await;
    let f = four(&t).await;
    let (app, tb, td) = (&t.app, &f.bob.1, &f.dave.1);
    let tm = "orph";
    // Bob issues it (decider: the issuer) and works it himself (an own attempt).
    let n = add(app, tb, tm, json!({ "title": "o" })).await;
    let e = claim(app, tb, tm, n).await;
    let high = requested(app, tb, tm, n, e, "profile.interpreter").await;
    // The issuer has been silent for two days: the fallback would let any lead decide.
    sqlx::query(&t.db.s(
        "UPDATE @@.accounts SET last_lead_activity_at = clock_timestamp() - interval '2 days' WHERE uid = $1",
    ))
    .bind(f.bob.0.uid)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let cookie = session(&t.db, &f.dave.0, "test").await;
    let path = format!("/v1/approvals/{high}/decide");
    for d in ["approve", "deny"] {
        let body = json!({ "decision": d }).to_string();
        let r = send(
            app,
            "POST",
            &path,
            &session_headers(&cookie, true),
            Some(body),
        )
        .await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    assert_eq!(a_row(&t.db, high).await.0, "open");
    assert!(ids(&waiting(app, td).await).is_empty());
    // Low risk through a token: refused the same way.
    let r = op(
        app,
        tb,
        tm,
        n,
        &format!("approvals/{high}/withdraw"),
        json!({ "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let low = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    for d in ["approve", "deny"] {
        let r = decide(app, td, low, json!({ "decision": d })).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    let r = tool(
        app,
        td,
        "approval_decide",
        json!({ "approval": low, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(a_row(&t.db, low).await.0, "open");
}

#[tokio::test]
async fn the_asking_runner_never_decides_even_as_the_issuer_through_mcp() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta) = (&t.app, &f.alice.1);
    let tm = "self";
    // alice issues and works on it herself.
    let n = add(app, ta, tm, json!({ "title": "own" })).await;
    let e = claim(app, ta, tm, n).await;
    let id = requested(app, ta, tm, n, e, "profile.command_not_allowed").await;
    let r = tool(
        app,
        ta,
        "approval_decide",
        json!({ "approval": id, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("forbidden"), "{r}");
    assert_eq!(a_row(&t.db, id).await.0, "open");
    // waiting=me over MCP leaves out the asking runner's own request.
    let r = tool(app, ta, "approval_list", json!({ "waiting": "me" })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        r["structuredContent"]["facts"]["approvals"],
        json!([]),
        "{r}"
    );
    // Another runner of the issuer's account, through MCP, may (the issuer exception).
    let (_, ta2) = runner(&t.db, &f.alice.0, "phone").await;
    let r = tool(app, &ta2, "approval_list", json!({ "waiting": "me" })).await;
    assert_eq!(
        r["structuredContent"]["facts"]["approvals"][0]["id"], id,
        "{r}"
    );
    let r = tool(
        app,
        &ta2,
        "approval_decide",
        json!({ "approval": id, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(a_row(&t.db, id).await.0, "approved");
}

#[tokio::test]
async fn another_runner_of_the_issuer_is_refused_on_the_plain_api() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta) = (&t.app, &f.alice.1);
    let tm = "sibling";
    // alice issues, decides and works on it herself; her other runner calls /v1, not /mcp.
    let n = add(app, ta, tm, json!({ "title": "own" })).await;
    let e = claim(app, ta, tm, n).await;
    let id = requested(app, ta, tm, n, e, "profile.command_not_allowed").await;
    let (_, ta2) = runner(&t.db, &f.alice.0, "phone").await;
    assert!(ids(&waiting(app, &ta2).await).is_empty());
    for d in ["approve", "deny"] {
        let r = decide(app, &ta2, id, json!({ "decision": d })).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    assert_eq!(a_row(&t.db, id).await.0, "open");
}

#[tokio::test]
async fn the_issuer_working_its_own_task_does_not_decide_for_a_named_lead() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "named";
    // bob issues the task, names alice its decider and works on it himself.
    let n = add_for_bob(app, &f, tm, json!({ "title": "named" })).await;
    let e = claim(app, tb, tm, n).await;
    let low = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    // bob's other runner, through MCP: the request is neither decided by it nor listed for it.
    let (_, tb2) = runner(&t.db, &f.bob.0, "phone").await;
    for d in ["approve", "deny"] {
        let r = tool(
            app,
            &tb2,
            "approval_decide",
            json!({ "approval": low, "decision": d }),
        )
        .await;
        assert_eq!(r["isError"], true, "{d}: {r}");
        assert!(r.to_string().contains("forbidden"), "{r}");
    }
    assert_eq!(a_row(&t.db, low).await.0, "open");
    let r = tool(app, &tb2, "approval_list", json!({ "waiting": "me" })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        r["structuredContent"]["facts"]["approvals"],
        json!([]),
        "{r}"
    );
    // The lead it names sees and approves it.
    let r = tool(app, ta, "approval_list", json!({ "waiting": "me" })).await;
    let listed = &r["structuredContent"]["facts"]["approvals"][0];
    assert_eq!(listed["id"], low, "{r}");
    assert_eq!(listed["decidable"], true, "{r}");
    let r = tool(
        app,
        ta,
        "approval_decide",
        json!({ "approval": low, "decision": "approve" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(a_row(&t.db, low).await.0, "approved");

    // The same for a high-risk request and the two persons' browser sessions.
    let n = add_for_bob(app, &f, tm, json!({ "title": "high" })).await;
    let e = claim(app, tb, tm, n).await;
    let high = requested(app, tb, tm, n, e, "profile.interpreter").await;
    let path = format!("/v1/approvals/{high}/decide");
    let bob = session(&t.db, &f.bob.0, "test").await;
    let r = send(
        app,
        "GET",
        "/v1/approvals?waiting=me",
        &session_headers(&bob, false),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(ids(&r.json()).is_empty(), "{}", r.body);
    for d in ["approve", "deny"] {
        let r = send(
            app,
            "POST",
            &path,
            &session_headers(&bob, true),
            Some(json!({ "decision": d }).to_string()),
        )
        .await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    assert_eq!(a_row(&t.db, high).await.0, "open");
    let alice = session(&t.db, &f.alice.0, "test").await;
    let r = send(
        app,
        "POST",
        &path,
        &session_headers(&alice, true),
        Some(json!({ "decision": "approve" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // Naming the issuer's own account, or any lead, leaves the issuer a decider: its other
    // runner approves through MCP as on a task that names nobody.
    for decider in [format!("lead:{}", f.bob.0.uid), "any_lead".to_string()] {
        let n = add(app, tb, tm, json!({ "title": "own", "decider": decider })).await;
        let e = claim(app, tb, tm, n).await;
        let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
        let r = tool(app, &tb2, "approval_list", json!({ "waiting": "me" })).await;
        let listed = &r["structuredContent"]["facts"]["approvals"][0];
        assert_eq!(listed["id"], id, "{decider}: {r}");
        assert_eq!(listed["decidable"], true, "{decider}: {r}");
        let r = tool(
            app,
            &tb2,
            "approval_decide",
            json!({ "approval": id, "decision": "approve" }),
        )
        .await;
        assert_eq!(r["isError"], false, "{decider}: {r}");
        assert_eq!(a_row(&t.db, id).await.0, "approved");
    }
}

#[tokio::test]
async fn the_named_lead_denies_and_the_asking_runner_sees_it_denied() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "named-deny";
    // bob issues the task, names alice its decider and works on it himself. alice denies a
    // low-risk request: through MCP, and with her plain /v1 token (both are allowed to a
    // decider that is not doing the work).
    for mcp in [true, false] {
        let n = add_for_bob(app, &f, tm, json!({ "title": "named" })).await;
        let e = claim(app, tb, tm, n).await;
        let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
        if mcp {
            let r = tool(
                app,
                ta,
                "approval_decide",
                json!({ "approval": id, "decision": "deny", "reason": "not needed" }),
            )
            .await;
            assert_eq!(r["isError"], false, "{r}");
            assert_eq!(
                r["structuredContent"]["facts"]["approval"]["state"],
                "denied"
            );
        } else {
            let body = json!({ "decision": "deny", "reason": "not needed" });
            let r = decide(app, ta, id, body).await;
            assert_eq!(r.status, 200, "{}", r.body);
            assert_eq!(r.json()["approval"]["state"], "denied");
        }
        // The asking runner reads it as denied, with who decided and why.
        let path = format!("/v1/teams/{tm}/tasks/{n}/approvals");
        let r = call(app, tb, "GET", &path, None).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        assert_eq!(v["approvals"][0]["id"], id, "{}", r.body);
        assert_eq!(v["approvals"][0]["state"], "denied", "{}", r.body);
        assert_eq!(v["approvals"][0]["reason"], "not needed", "{}", r.body);
        assert_eq!(
            v["approvals"][0]["decidedBy"]["name"], "alice",
            "{}",
            r.body
        );
        assert!(show(app, tb, tm, n).await["approval"].is_null());
    }
}

#[tokio::test]
async fn the_action_hash_is_shown_only_to_the_asking_runner() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb, tc) = (&t.app, &f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "hash";
    let n = add_for_bob(app, &f, tm, json!({ "title": "h" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e, "profile.command_not_allowed", "Bash: npm ci"),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(r.body.contains(HASH), "{}", r.body);
    let id = r.json()["approval"]["id"].as_i64().unwrap();
    let list = format!("/v1/teams/{tm}/tasks/{n}/approvals");
    let r = call(app, tb, "GET", &list, None).await;
    assert!(r.body.contains(HASH), "{}", r.body);
    for tok in [ta, tc] {
        let r = call(app, tok, "GET", &list, None).await;
        assert_eq!(r.status, 200);
        assert!(!r.body.contains(HASH), "{}", r.body);
    }
    assert!(!waiting(app, ta).await.to_string().contains(HASH));
    let r = tool(app, ta, "approval_list", json!({ "waiting": "me" })).await;
    assert!(!r.to_string().contains(HASH), "{r}");
    let cookie = session(&t.db, &f.alice.0, "test").await;
    assert!(!get(app, "/approvals", Some(&cookie))
        .await
        .body
        .contains(HASH));
    let r = decide(app, ta, id, json!({ "decision": "approve" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(HASH), "{}", r.body);
    for (_, _, p) in change_rows(&t.db, tm, n).await {
        assert!(!p.to_string().contains(HASH), "{p}");
    }
}

#[tokio::test]
async fn decide_expires_a_ran_out_lease_first_and_withdraw_needs_the_same_attempt() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "ranout";
    let n = add_for_bob(app, &f, tm, json!({ "title": "d" })).await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    sqlx::query(&t.db.s(
        "UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)",
    ))
    .bind(tm)
    .bind(n)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = decide(app, ta, id, json!({ "decision": "approve" })).await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert_eq!(
        a_row(&t.db, id).await,
        ("withdrawn".into(), Some("attempt_ended".into()), None)
    );
    assert!(!kinds(&change_rows(&t.db, tm, n).await).contains(&"approval.decided"));
    // Withdraw only in the attempt that asked.
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    let n2 = add_for_bob(app, &f, tm, json!({ "title": "other" })).await;
    claim(app, tb, tm, n2).await;
    sqlx::query(&t.db.s(
        "UPDATE @@.approval_requests SET attempt_id = (SELECT a.id FROM @@.task_attempts a JOIN @@.task_meta m ON m.task_uid = a.task_uid WHERE m.team = $1 AND m.seq = $2) WHERE id = $3",
    ))
    .bind(tm)
    .bind(n2)
    .bind(id)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = op(
        app,
        tb,
        tm,
        n,
        &format!("approvals/{id}/withdraw"),
        json!({ "leaseEpoch": e }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    assert_eq!(a_row(&t.db, id).await.0, "open");
}

#[tokio::test]
async fn a_request_needs_a_claimed_task_and_a_matching_tool() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, tb) = (&t.app, &f.bob.1);
    let tm = "claimed";
    let n = add_for_bob(app, &f, tm, json!({ "title": "c" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "block",
        json!({ "leaseEpoch": e, "reason": "waiting on CI" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e, "profile.command_not_allowed", "Bash: ls"),
    )
    .await;
    assert_eq!(st(&r), (409, "conflict".into()), "{}", r.body);
    assert!(
        r.body.contains("only while the task is claimed"),
        "{}",
        r.body
    );
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A command rule from a file tool, or the other way round, is refused; a path rule takes either.
    let mut b = ask_body(e, "profile.command_not_allowed", "Read: ./x");
    b["tool"] = json!("Read");
    assert_eq!(
        st(&request(app, tb, tm, n, b).await),
        (422, "invalid".into())
    );
    let mut b = ask_body(e, "profile.outside_worktree", "Read: /etc/hosts");
    b["tool"] = json!("Read");
    assert_eq!(request(app, tb, tm, n, b).await.status, 201);
}

#[tokio::test]
async fn expiry_posts_a_note_the_sweeper_closes_what_reads_leave_and_decide_keys_replay() {
    let Some(url) = pg_url() else { return };
    let t = setup_a(&url).await;
    let f = four(&t).await;
    let (app, ta, tb) = (&t.app, &f.alice.1, &f.bob.1);
    let tm = "note";
    let n = add_for_bob(app, &f, tm, json!({ "title": "n" })).await;
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    overdue(&t.db, id).await;
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.approvals_expired, 1, "{s:?}");
    let r = call(
        app,
        ta,
        "GET",
        &format!("/v1/teams/{tm}/posts?kind=note"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let note = format!(
        "Approval request {id} (Bash, profile.command_not_allowed) had no decision within 30 min"
    );
    assert!(r.body.contains(&note), "{}", r.body);
    assert!(!r.body.contains("left-pad"), "{}", r.body);
    let rows = change_rows(&t.db, tm, n).await;
    let row = rows.iter().find(|r| r.0 == "approval.expired").unwrap();
    assert!(row.2["note"].is_i64(), "{rows:?}");
    // A read that ends the attempt leaves the request open; the sweeper's pass closes it.
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    sqlx::query(&t.db.s(
        "UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)",
    ))
    .bind(tm)
    .bind(n)
    .execute(&t.db.pool)
    .await
    .unwrap();
    show(app, ta, tm, n).await;
    assert_eq!(a_row(&t.db, id).await.0, "open");
    let s = barycenter::sweeper::sweep_once(&t.db).await.unwrap();
    assert_eq!(s.approvals_closed, 1, "{s:?}");
    assert_eq!(a_row(&t.db, id).await.1.as_deref(), Some("attempt_ended"));
    // An Idempotency-Key on decide replays the first answer, even after the request closed.
    let e = claim(app, tb, tm, n).await;
    let id = requested(app, tb, tm, n, e, "profile.command_not_allowed").await;
    let mut h = bearer(ta);
    h.push(("idempotency-key", "m3g-decide-1".into()));
    let path = format!("/v1/approvals/{id}/decide");
    let body = json!({ "decision": "approve" }).to_string();
    let r1 = send(app, "POST", &path, &h, Some(body.clone())).await;
    assert_eq!(r1.status, 200, "{}", r1.body);
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r2 = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!((r2.status, &r2.body), (r1.status, &r1.body));
    let decided = kinds(&change_rows(&t.db, tm, n).await)
        .iter()
        .filter(|k| **k == "approval.decided")
        .count();
    assert_eq!(decided, 1);
}
