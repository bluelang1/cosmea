//! Against a real PostgreSQL: questions and approvals on foreign attempts (the
//! runner's account is not the task's issuer). A foreign attempt cannot ask for an approval
//! (422 `foreign_attempt`); a foreign request that exists anyway (made before that rule) is never
//! approved by anybody and never listed, but can be denied and expires; questions still flow
//! to the issuer's side. Plain `setup` (the server's real defaults): the issuer widens the task
//! and the other account's runner opts in through the real API. Skipped without
//! `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;

const HASH: &str = "3f79bb7b435b05321651daefd374cdc681dc06faa65e374e38337b88ca046dea";
const SUMMARY: &str = "Bash: npm install left-pad";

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

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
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

async fn claim(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

fn ask_body(epoch: i64, rule: &str) -> Value {
    json!({ "leaseEpoch": epoch, "tool": "Bash", "rule": rule, "summary": SUMMARY, "actionHash": HASH })
}

async fn request(app: &Router, tok: &str, team: &str, seq: i64, body: Value) -> Res {
    op(app, tok, team, seq, "approvals", body).await
}

async fn decide(app: &Router, tok: &str, id: i64, d: &str) -> Res {
    let path = format!("/v1/approvals/{id}/decide");
    call(app, tok, "POST", &path, Some(json!({ "decision": d }))).await
}

async fn decide_as(app: &Router, cookie: &str, id: i64, d: &str) -> Res {
    let path = format!("/v1/approvals/{id}/decide");
    let body = json!({ "decision": d }).to_string();
    send(app, "POST", &path, &session_headers(cookie), Some(body)).await
}

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

async fn waiting_ids(app: &Router, tok: &str, what: &str) -> Vec<i64> {
    let r = call(app, tok, "GET", &format!("/v1/{what}?waiting=me"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()[what]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["id"].as_i64().unwrap())
        .collect()
}

async fn mcp_raw(app: &Router, tok: &str, name: &str, args: Value) -> Value {
    let h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", "2025-11-25".into()),
    ];
    let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": name, "arguments": args } });
    let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
    assert_eq!(r.status, 200, "{name}: {}", r.body);
    r.json()
}

async fn mcp(app: &Router, tok: &str, name: &str, args: Value) -> Value {
    mcp_raw(app, tok, name, args).await["result"].clone()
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

async fn task_state(db: &Db, team: &str, seq: i64) -> String {
    sqlx::query_scalar(&db.s(
        "SELECT t.state FROM @@.tasks t JOIN @@.task_meta m ON m.task_uid = t.id WHERE m.team = $1 AND m.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// A request row on the task's open attempt, written directly: what a foreign attempt could
/// have asked before that rule (or what v17 marked foreign). The task must be blocked, as a request
/// leaves it, or the next write closes the row as `unblocked`.
async fn old_request(db: &Db, team: &str, seq: i64, rule: &str, risk: &str) -> i64 {
    sqlx::query_scalar(&db.s(
        "INSERT INTO @@.approval_requests (task_uid, team, seq, attempt_id, lease_epoch, runner_uid,
           account_uid, tool, rule, risk, action_summary, action_hash, requested_at, expires_at)
         SELECT a.task_uid, m.team, m.seq, a.id, a.lease_epoch, a.runner_uid, a.account_uid,
           'Bash', $3, $4, $5, $6, clock_timestamp(), clock_timestamp() + interval '30 minutes'
         FROM @@.task_meta m JOIN @@.task_attempts a ON a.task_uid = m.task_uid AND a.ended_at IS NULL
         WHERE m.team = $1 AND m.seq = $2
         RETURNING id",
    ))
    .bind(team)
    .bind(seq)
    .bind(rule)
    .bind(risk)
    .bind(SUMMARY)
    .bind(HASH)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

/// alice issues; bob's runner works alice's tasks (foreign); carol and dave are other members.
struct Team {
    t: T,
    alice: (Account, String),
    bob: (Account, String),
    carol: (Account, String),
    dave: (Account, String),
}

async fn team(url: &str) -> Team {
    let t = setup(url, "bc_m4d", "").await;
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
    // bob's runner opts in to other accounts' read tasks, through the real presence API.
    let body = json!({
        "products": ["claude"], "types": ["implement", "research"], "poolMin": 0, "poolMax": 8,
        "clientVersion": "0.1.0", "accepts": { "scope": "any", "classes": ["read"] },
    });
    let r = call(&t.app, &out[1].1, "PUT", "/v1/runner/presence", Some(body)).await;
    assert!(r.status.is_success(), "{}", r.body);
    let mut it = out.into_iter();
    Team {
        t,
        alice: it.next().unwrap(),
        bob: it.next().unwrap(),
        carol: it.next().unwrap(),
        dave: it.next().unwrap(),
    }
}

/// alice adds a task another account may run (`scope: any`, `capability: read`) with this
/// decider; bob's runner claims it: a foreign attempt. Returns (seq, leaseEpoch).
async fn foreign_task(f: &Team, tm: &str, decider: &str) -> (i64, i64) {
    let app = &f.t.app;
    let n = add(
        app,
        &f.alice.1,
        tm,
        json!({ "title": "foreign", "type": "research", "scope": "any", "capability": "read",
                "decider": decider }),
    )
    .await;
    let e = claim(app, &f.bob.1, tm, n).await;
    let r = call(
        app,
        &f.bob.1,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n}/attempts"),
        None,
    )
    .await;
    assert_eq!(r.json()["attempts"][0]["foreign"], true, "{}", r.body);
    (n, e)
}

// ── 1. A foreign attempt cannot ask ──────────────────────────────────────

#[tokio::test]
async fn a_foreign_attempt_cannot_ask_for_an_approval_by_any_path() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, ta, tb) = (&f.t.app, &f.t.db, &f.alice.1, &f.bob.1);
    let tm = "ask";
    let (n, e) = foreign_task(&f, tm, "issuer").await;
    // HTTP: low and high risk alike, 422 foreign_attempt; nothing written, the task still claimed.
    for rule in ["profile.command_not_allowed", "profile.interpreter"] {
        let r = request(app, tb, tm, n, ask_body(e, rule)).await;
        assert_eq!(
            st(&r),
            (422, "foreign_attempt".into()),
            "{rule}: {}",
            r.body
        );
        assert!(
            r.json()["message"]
                .as_str()
                .unwrap()
                .contains("another account's task"),
            "{}",
            r.body
        );
    }
    // Fencing still comes first: a stale epoch learns nothing more.
    let r = request(
        app,
        tb,
        tm,
        n,
        ask_body(e + 1, "profile.command_not_allowed"),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    // The same Idempotency-Key replays the refusal (it is final, not temporary).
    let mut h = bearer(tb);
    h.push(("idempotency-key", "m4d-req-1".into()));
    let path = format!("/v1/teams/{tm}/tasks/{n}/approvals");
    let body = ask_body(e, "profile.command_not_allowed").to_string();
    let r1 = send(app, "POST", &path, &h, Some(body.clone())).await;
    let r2 = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!(st(&r1), (422, "foreign_attempt".into()), "{}", r1.body);
    assert_eq!((r2.status, &r2.body), (r1.status, &r1.body));
    assert_eq!(
        count(db, "SELECT count(*) FROM @@.approval_requests").await,
        0
    );
    assert_eq!(task_state(db, tm, n).await, "claimed");
    // MCP has no tool that creates a request (a lead agent never asks): the call is refused
    // before any route, and the tool list does not name one.
    let v = mcp_raw(
        app,
        tb,
        "approval_request",
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "tool": "Bash",
                "rule": "profile.command_not_allowed", "summary": SUMMARY, "actionHash": HASH }),
    )
    .await;
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("unknown tool"),
        "{v}"
    );
    let h = vec![
        ("authorization", format!("Bearer {tb}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", "2025-11-25".into()),
    ];
    let list = json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/list" }).to_string();
    let r = send(app, "POST", "/mcp", &h, Some(list)).await;
    let names: Vec<String> = r.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"approval_decide".to_string()), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("approval_") && n != "approval_decide" && n != "approval_list"),
        "{names:?}"
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM @@.approval_requests").await,
        0
    );
    // An own attempt asks exactly as before: alice's runner on her own task.
    let own = add(app, ta, tm, json!({ "title": "own" })).await;
    let eo = claim(app, ta, tm, own).await;
    let r = request(
        app,
        ta,
        tm,
        own,
        ask_body(eo, "profile.command_not_allowed"),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["task"]["state"], "blocked");
    // So does bob's runner on bob's own task.
    let bobs = add(app, tb, tm, json!({ "title": "bob's" })).await;
    let eb = claim(app, tb, tm, bobs).await;
    let r = request(
        app,
        tb,
        tm,
        bobs,
        ask_body(eb, "profile.command_not_allowed"),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
}

#[tokio::test]
async fn a_legacy_task_with_no_issuer_account_still_takes_requests() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db, tb, tc) = (&f.t.app, &f.t.db, &f.bob.1, &f.carol.1);
    let tm = "legacy";
    // A task the store holds with a creator that is not an account here (no meta row).
    {
        let mut c = db.pool.acquire().await.unwrap();
        let mut tx = sqlx::Connection::begin(&mut *c).await.unwrap();
        let now = barycenter::clock::Ctx::read(&mut tx, "t")
            .await
            .unwrap()
            .now_ms();
        let actor = board_store::Actor {
            id: "tab-7".into(),
            name: None,
            cli: None,
            host: None,
            root: false,
            human: false,
        };
        let ctx = board_store::Ctx {
            now,
            host: Some("barycenter".into()),
            instance: "x".into(),
        };
        let add = board_store::TaskOpInput {
            op: "add".into(),
            title: Some("old".into()),
            ..Default::default()
        };
        db.board
            .task_write(&mut tx, tm, &add, &actor, &ctx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    // Any member's runner works it, never as foreign work, and may ask as before.
    let e = claim(app, tb, tm, 1).await;
    let r = call(
        app,
        tb,
        "GET",
        &format!("/v1/teams/{tm}/tasks/1/attempts"),
        None,
    )
    .await;
    assert_eq!(r.json()["attempts"][0]["foreign"], false, "{}", r.body);
    let r = request(app, tb, tm, 1, ask_body(e, "profile.command_not_allowed")).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.json()["approval"]["id"].as_i64().unwrap();
    // Its decider is any_lead: another member approves the low-risk request as before.
    assert_eq!(waiting_ids(app, tc, "approvals").await, vec![id]);
    let r = decide(app, tc, id, "approve").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approval"]["state"], "approved");
}

// ── 2. A foreign request from before that rule ─────────────────────────────────

#[tokio::test]
async fn a_foreign_request_from_before_m4d_is_approved_by_nobody_and_listed_for_nobody() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb, tc, td) = (&f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let alice_s = session(db, &f.alice.0, "test").await;
    let carol_s = session(db, &f.carol.0, "test").await;
    let dave_s = session(db, &f.dave.0, "test").await;
    let bob_s = session(db, &f.bob.0, "test").await;
    let (_, tb2) = runner(db, &f.bob.0, "phone").await;
    let carol = format!("lead:{}", f.carol.0.uid);
    for (tm, decider) in [
        ("dissuer", "issuer"),
        ("dlead", carol.as_str()),
        ("dany", "any_lead"),
    ] {
        let (n, e) = foreign_task(&f, tm, decider).await;
        let r = op(
            app,
            tb,
            tm,
            n,
            "block",
            json!({ "leaseEpoch": e, "reason": "old" }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let low = old_request(db, tm, n, "profile.command_not_allowed", "low").await;
        // Approve: refused for every token (the issuer's, the decider's, any member's, the
        // working account's other runner) and every person (issuer, decider, any member, the
        // working account), with one code.
        for tok in [ta, tc, td, &tb2] {
            let r = decide(app, tok, low, "approve").await;
            assert_eq!(st(&r), (403, "foreign_attempt".into()), "{tm}: {}", r.body);
        }
        for cookie in [&alice_s, &carol_s, &dave_s, &bob_s] {
            let r = decide_as(app, cookie, low, "approve").await;
            assert_eq!(st(&r), (403, "foreign_attempt".into()), "{tm}: {}", r.body);
        }
        // Through MCP (a lead agent), and through the page's form.
        for tok in [ta, tc] {
            let r = mcp(
                app,
                tok,
                "approval_decide",
                json!({ "approval": low, "decision": "approve" }),
            )
            .await;
            assert_eq!(r["isError"], true, "{r}");
            assert_eq!(r["structuredContent"]["error"], "foreign_attempt", "{r}");
        }
        let csrf = csrf_of(&alice_s);
        let r = post_form(
            app,
            &format!("/approvals/{low}/decide"),
            &alice_s,
            &[("csrf", csrf.as_str()), ("decision", "approve")],
        )
        .await;
        assert_eq!(r.status, 403, "{}", r.body);
        assert_eq!(a_row(db, low).await.0, "open", "{tm}");
        // Listed for nobody: waiting=me (tokens and MCP) and the page.
        for tok in [ta, tb, tc, td, &tb2] {
            assert!(waiting_ids(app, tok, "approvals").await.is_empty(), "{tm}");
        }
        let r = mcp(app, ta, "approval_list", json!({ "waiting": "me" })).await;
        assert_eq!(
            r["structuredContent"]["facts"]["approvals"],
            json!([]),
            "{r}"
        );
        for cookie in [&alice_s, &carol_s, &dave_s, &bob_s] {
            let page = get(app, "/approvals", Some(cookie)).await;
            assert_eq!(page.status, 200);
            assert!(!page.body.contains("left-pad"), "{tm}: {}", page.body);
            assert!(
                !page.body.contains(&format!("/approvals/{low}/decide")),
                "{}",
                page.body
            );
        }
        // Deny by today's rights: the decider (any member for any_lead).
        let r = decide(app, if decider == "issuer" { ta } else { tc }, low, "deny").await;
        assert_eq!(r.status, 200, "{tm}: {}", r.body);
        assert_eq!(
            a_row(db, low).await,
            ("denied".into(), None, Some("agent".into()))
        );
    }
}

#[tokio::test]
async fn a_foreign_request_can_still_be_denied_by_both_sides_or_expire() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let (_, tb2) = runner(db, &f.bob.0, "phone").await;
    let bob_s = session(db, &f.bob.0, "test").await;
    let alice_s = session(db, &f.alice.0, "test").await;
    let tm = "deny";
    let (n, e) = foreign_task(&f, tm, "issuer").await;
    let block = |reason: &'static str| json!({ "leaseEpoch": e, "reason": reason });
    let unblock = json!({ "leaseEpoch": e });
    // Low risk: not the asking runner, not a member who is not the decider.
    assert_eq!(op(app, tb, tm, n, "block", block("a")).await.status, 200);
    let low = old_request(db, tm, n, "profile.command_not_allowed", "low").await;
    let r = decide(app, tb, low, "deny").await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    let r = decide(app, tc, low, "deny").await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The working account's other runner may deny (the action would have run on its own
    // computer).
    let r = decide(app, &tb2, low, "deny").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approval"]["decidedBy"]["name"], "bob");
    assert_eq!(r.json()["approval"]["decidedBy"]["kind"], "agent");
    let audit = audit(db).await;
    let row = audit
        .iter()
        .rev()
        .find(|a| a.0 == "board.task.approval.decide")
        .unwrap();
    assert_eq!(row.1["foreignAttempt"], true, "{:?}", row.1);
    assert_eq!(row.1["byAskingAccount"], true, "{:?}", row.1);
    assert_eq!(
        op(app, tb, tm, n, "unblock", unblock.clone()).await.status,
        200
    );
    // High risk: a token of either side is person_required; the working account's person
    // denies, and so does the issuer's.
    assert_eq!(op(app, tb, tm, n, "block", block("b")).await.status, 200);
    let high = old_request(db, tm, n, "profile.interpreter", "high").await;
    for tok in [ta, &tb2] {
        let r = decide(app, tok, high, "deny").await;
        assert_eq!(st(&r), (403, "person_required".into()), "{}", r.body);
    }
    let r = decide_as(app, &bob_s, high, "deny").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        a_row(db, high).await,
        ("denied".into(), None, Some("person".into()))
    );
    assert_eq!(
        op(app, tb, tm, n, "unblock", unblock.clone()).await.status,
        200
    );
    assert_eq!(op(app, tb, tm, n, "block", block("c")).await.status, 200);
    let high = old_request(db, tm, n, "profile.interpreter", "high").await;
    let r = decide_as(app, &alice_s, high, "deny").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approval"]["decidedBy"]["name"], "alice");
    assert_eq!(
        op(app, tb, tm, n, "unblock", unblock.clone()).await.status,
        200
    );
    // Nobody decides: it expires as before (the task stays blocked and held).
    assert_eq!(op(app, tb, tm, n, "block", block("d")).await.status, 200);
    let late = old_request(db, tm, n, "profile.command_not_allowed", "low").await;
    sqlx::query(&db.s(
        "UPDATE @@.approval_requests SET requested_at = clock_timestamp() - interval '31 minutes',
           expires_at = clock_timestamp() - interval '1 minute' WHERE id = $1",
    ))
    .bind(late)
    .execute(&db.pool)
    .await
    .unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.approvals_expired, 1, "{s:?}");
    assert_eq!(
        a_row(db, late).await,
        ("expired".into(), Some("timed_out".into()), None)
    );
    assert_eq!(task_state(db, tm, n).await, "blocked");
    // The asking runner withdraws as before.
    assert_eq!(
        op(app, tb, tm, n, "unblock", unblock.clone()).await.status,
        200
    );
    assert_eq!(op(app, tb, tm, n, "block", block("e")).await.status, 200);
    let gone = old_request(db, tm, n, "profile.command_not_allowed", "low").await;
    let r = op(
        app,
        tb,
        tm,
        n,
        &format!("approvals/{gone}/withdraw"),
        unblock.clone(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(a_row(db, gone).await.0, "withdrawn");
}

// ── 3. Questions on a foreign attempt ────────────────────────────────────

#[tokio::test]
async fn questions_on_a_foreign_attempt_go_to_the_issuers_side_only() {
    let Some(url) = pg_url() else { return };
    let f = team(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let (_, tb2) = runner(db, &f.bob.0, "phone").await;
    let bob_s = session(db, &f.bob.0, "test").await;
    let tm = "q";
    let (n, e) = foreign_task(&f, tm, "issuer").await;
    let ask = |text: &str| json!({ "leaseEpoch": e, "text": text });
    // The asking runner asks.
    let r = op(app, tb, tm, n, "questions", ask("Which file?")).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let q = r.json()["question"]["id"].as_i64().unwrap();
    assert_eq!(task_state(db, tm, n).await, "blocked");
    // Listed for the issuer (the decider), not for the working account or another member.
    assert_eq!(waiting_ids(app, ta, "questions").await, vec![q]);
    for tok in [tb, &tb2, tc] {
        assert!(waiting_ids(app, tok, "questions").await.is_empty());
    }
    // The working account answers its own runner's question by no channel (it is not the
    // issuer), nor does a member who is not the decider.
    let answer = json!({ "text": "config/app.toml" });
    let path = format!("questions/{q}/answer");
    for tok in [tb, &tb2, tc] {
        let r = op(app, tok, tm, n, &path, answer.clone()).await;
        assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    }
    let r = mcp(
        app,
        &tb2,
        "question_answer",
        json!({ "team": tm, "seq": n, "question": q, "text": "x" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/{path}"),
        &session_headers(&bob_s),
        Some(answer.to_string()),
    )
    .await;
    assert_eq!(st(&r), (403, "forbidden".into()), "{}", r.body);
    // The issuer answers (here its lead token).
    let r = op(app, ta, tm, n, &path, answer.clone()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["question"]["state"], "answered", "{}", r.body);
    // The runner unblocks, asks again and withdraws.
    assert_eq!(
        op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e }))
            .await
            .status,
        200
    );
    let r = op(app, tb, tm, n, "questions", ask("And the tests?")).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let q2 = r.json()["question"]["id"].as_i64().unwrap();
    let r = op(
        app,
        tb,
        tm,
        n,
        &format!("questions/{q2}/withdraw"),
        json!({ "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(task_state(db, tm, n).await, "claimed");
}
