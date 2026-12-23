//! Stage M4a against a real PostgreSQL: trust scope and capability class, enforced by the
//! server at every claim path (direct claim, claim-next typed and untyped, MCP), foreign
//! attempts, the hold limit for them, and the per-runner pool cap. Two accounts in one team;
//! plain `setup` (the server's real defaults, no test opt-in). Skipped without
//! `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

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

async fn mcp(app: &Router, tok: &str, name: &str, args: Value) -> Value {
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
    r.json()["result"].clone()
}

/// Alice (A) and Bob (B), one runner each, in a strict schema.
struct Two {
    t: T,
    alice: barycenter::accounts::Account,
    ta: String,
    tb: String,
    ra: Uuid,
    rb: Uuid,
}

async fn two(url: &str, edit: impl FnOnce(&mut barycenter::config::Config)) -> Two {
    let t = setup_with(url, "bc_m4a", "", edit).await;
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let (ra, ta) = runner(&t.db, &alice, "laptop").await;
    let (rb, tb) = runner(&t.db, &bob, "desktop").await;
    Two {
        t,
        alice,
        ta,
        tb,
        ra,
        rb,
    }
}

/// B's runner declares the strongest acceptance there is.
fn accepts_all() -> Value {
    json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" })
}

async fn state(db: &Db, team: &str, seq: i64) -> String {
    sqlx::query_scalar(&db.s(
        "SELECT t.state FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid WHERE tm.team = $1 AND t.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

// ── 1. Scope own: no claim path gives B's runner A's task ────────────────

#[tokio::test]
async fn bs_runner_cannot_get_as_own_task_by_any_claim_path() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "own");
    // Whatever B declares, an `own` task (the default) is A's runners' only.
    assert!(present(app, tb, accepts_all()).await.status.is_success());
    for capability in ["read", "code", "secrets"] {
        let n = add(
            app,
            ta,
            tm,
            json!({ "title": capability, "type": "research", "capability": capability }),
        )
        .await;
        let task = show(app, ta, tm, n).await;
        assert_eq!(
            (task["scope"].as_str(), task["capability"].as_str()),
            (Some("own"), Some(capability))
        );
        let r = op(app, tb, tm, n, "claim", json!({})).await;
        assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
        assert!(r.json()["message"]
            .as_str()
            .unwrap()
            .contains("scope is own"));
    }
    // claim-next, untyped and typed, skips them (no task, nothing claimed).
    for body in [json!({}), json!({ "type": "research" })] {
        let r = next(app, tb, tm, body).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.json()["task"].is_null(), "{}", r.body);
    }
    // MCP: the same refusal and the same skip.
    let r = mcp(app, tb, "task_claim", json!({ "team": tm, "seq": 1 })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["error"], "not_in_scope", "{r}");
    let r = mcp(app, tb, "task_claim_next", json!({ "team": tm })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert!(r["structuredContent"]["facts"]["task"].is_null(), "{r}");
    for n in 1..=3 {
        assert_eq!(state(&f.t.db, tm, n).await, "open");
    }
    // A's own runner claims as before, with no presence report at all (direct and next).
    let r = op(app, ta, tm, 1, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = next(app, ta, tm, json!({ "type": "research" })).await;
    assert_eq!(r.json()["task"]["seq"], 2, "{}", r.body);
    let a = attempts(app, ta, tm, 1).await;
    assert_eq!(a[0]["foreign"], false);
    let r = mcp(app, ta, "task_claim", json!({ "team": tm, "seq": 3 })).await;
    assert_eq!(r["isError"], false, "{r}");
}

// ── 2. Scope any: both sides must opt in ─────────────────────────────────

#[tokio::test]
async fn scope_any_needs_a_runner_that_accepts_any_and_an_old_client_is_own_only() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "any");
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "read me", "scope": "any", "capability": "read" }),
    )
    .await;
    // No presence yet: own-only.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    // An old client's presence (no accepts, no isolation): own-only.
    assert!(present(app, tb, json!({})).await.status.is_success());
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("accepts only its own"));
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    let r = call(app, tb, "GET", "/v1/runners", None).await;
    let me = r.json()["runners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["uid"] == f.rb.to_string())
        .cloned()
        .unwrap();
    assert_eq!(
        me["accepts"],
        json!({ "scope": "own", "classes": [], "writeOnly": false, "companyOnly": false })
    );
    assert_eq!(me["isolation"], "none");
    // Scope any but not the class: refused.
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["code"] }, "isolation": "container" })
    )
    .await
    .status
    .is_success());
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    // Both opt in for read: granted (claim-next), and the attempt is foreign.
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } })
    )
    .await
    .status
    .is_success());
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
    let a = attempts(app, ta, tm, n).await;
    assert_eq!(
        (a[0]["foreign"].clone(), a[0]["runner"]["uid"].clone()),
        (json!(true), json!(f.rb.to_string()))
    );
    // A's own claim of its own any task is not foreign.
    let m = add(
        app,
        ta,
        tm,
        json!({ "title": "mine too", "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(op(app, ta, tm, m, "claim", json!({})).await.status, 200);
    assert_eq!(attempts(app, ta, tm, m).await[0]["foreign"], false);
    let _ = f.ra;
}

#[tokio::test]
async fn claim_next_skips_what_the_runner_may_not_run_and_keeps_the_order() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "order");
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } })
    )
    .await
    .status
    .is_success());
    // Higher priority first, but B may not run these: own, secrets, code without container.
    add(app, ta, tm, json!({ "title": "own", "priority": 3 })).await;
    add(
        app,
        ta,
        tm,
        json!({ "title": "secret", "priority": 3, "scope": "any", "capability": "secrets" }),
    )
    .await;
    add(
        app,
        ta,
        tm,
        json!({ "title": "code", "priority": 3, "scope": "any" }),
    )
    .await;
    let low = add(
        app,
        ta,
        tm,
        json!({ "title": "read 1", "priority": 2, "scope": "any", "capability": "read" }),
    )
    .await;
    let lower = add(
        app,
        ta,
        tm,
        json!({ "title": "read 2", "priority": 1, "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(
        next(app, tb, tm, json!({})).await.json()["task"]["seq"],
        low
    );
    assert_eq!(
        next(app, tb, tm, json!({})).await.json()["task"]["seq"],
        lower
    );
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    // A takes its own highest first.
    assert_eq!(next(app, ta, tm, json!({})).await.json()["task"]["seq"], 1);
}

// ── 3. Capability classes ────────────────────────────────────────────────

#[tokio::test]
async fn secrets_never_goes_to_another_account_whatever_both_sides_declare() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "sec");
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "keys", "scope": "any", "capability": "secrets" }),
    )
    .await;
    assert!(present(app, tb, accepts_all()).await.status.is_success());
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.json()["message"].as_str().unwrap().contains("secrets"));
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    let r = mcp(app, tb, "task_claim", json!({ "team": tm, "seq": n })).await;
    assert_eq!(r["structuredContent"]["error"], "not_in_scope", "{r}");
    // A runner cannot even declare it.
    let r = present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read", "secrets"] } }),
    )
    .await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    // The issuer's own runner runs it.
    assert_eq!(op(app, ta, tm, n, "claim", json!({})).await.status, 200);
}

#[tokio::test]
async fn code_with_a_local_workspace_is_never_granted_even_with_isolation_container() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "code");
    let n = add(app, ta, tm, json!({ "title": "change it", "scope": "any" })).await;
    assert_eq!(show(app, ta, tm, n).await["capability"], "code");
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["code"] } })
    )
    .await
    .status
    .is_success());
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("workspace bundle"));
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    // Stage M4j (S-W1): a container no longer opens another account's code task with a local
    // workspace (only a bundle one goes, see writeonly_m4j.rs).
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["code"] }, "isolation": "container" })
    )
    .await
    .status
    .is_success());
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("workspace bundle"));
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    // The issuer's own runner takes it as before.
    assert_eq!(op(app, ta, tm, n, "claim", json!({})).await.status, 200);
    assert_eq!(attempts(app, ta, tm, n).await[0]["foreign"], false);
}

// ── 4. Who changes scope and capability, and when ────────────────────────

#[tokio::test]
async fn scope_and_capability_change_only_by_issuer_or_decider_and_never_while_held() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "edit");
    let n = add(app, ta, tm, json!({ "title": "t" })).await;
    // Bad values.
    for (body, word) in [
        (
            json!({ "scope": "group:core" }),
            "groups come in a later stage",
        ),
        (json!({ "scope": "everyone" }), "invalid scope"),
        (json!({ "capability": "root" }), "invalid capability"),
    ] {
        let r = op(app, ta, tm, n, "edit", body.clone()).await;
        assert_eq!(code(&r), (422, "invalid".into()), "{body}: {}", r.body);
        assert!(r.body.contains(word), "{}", r.body);
        let mut create = body.clone();
        create["title"] = json!("x");
        let r = call(
            app,
            ta,
            "POST",
            &format!("/v1/teams/{tm}/tasks"),
            Some(create),
        )
        .await;
        assert_eq!(r.status, 422, "{}", r.body);
    }
    // Not with another operation.
    let r = op(app, ta, tm, n, "claim", json!({ "scope": "any" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // Neither the issuer nor its decider: refused.
    let r = op(app, tb, tm, n, "edit", json!({ "scope": "any" })).await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    // The issuer: granted, shown, and a change row says which fields.
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        (
            r.json()["task"]["scope"].clone(),
            r.json()["task"]["capability"].clone()
        ),
        (json!("any"), json!("read"))
    );
    // While held (by B, who opted in): nobody changes them; B is refused as the owner.
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } })
    )
    .await
    .status
    .is_success());
    assert_eq!(op(app, tb, tm, n, "claim", json!({})).await.status, 200);
    let r = op(app, ta, tm, n, "edit", json!({ "scope": "own" })).await;
    assert_eq!(code(&r), (409, "conflict".into()), "{}", r.body);
    let r = op(app, ta, tm, n, "edit", json!({ "capability": "secrets" })).await;
    assert_eq!(code(&r), (409, "conflict".into()), "{}", r.body);
    let r = op(app, tb, tm, n, "edit", json!({ "capability": "secrets" })).await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["capability"], "read");
    // Review fix: a named decider may only narrow, never widen.
    let decider = format!("lead:{}", bob_uid(&f.t.db).await);
    let m = add(
        app,
        ta,
        tm,
        json!({ "title": "decided by bob", "decider": decider }),
    )
    .await;
    for widen in [json!({ "capability": "read" }), json!({ "scope": "any" })] {
        let r = op(app, tb, tm, m, "edit", widen.clone()).await;
        assert_eq!(code(&r), (403, "forbidden".into()), "{widen}: {}", r.body);
        assert!(r.body.contains("only its issuer can widen"), "{}", r.body);
    }
    let r = op(app, tb, tm, m, "edit", json!({ "capability": "secrets" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The chain: the named lead sets any_lead, then (now a decider like everybody) widens.
    let r = op(app, tb, tm, m, "edit", json!({ "decider": "any_lead" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        m,
        "edit",
        json!({ "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    // An any_lead member narrows; only the issuer widens it back. The task is `secrets` now:
    // moving it away needs the issuer's person (browser session), not the issuer's token.
    let r = op(app, tb, tm, m, "edit", json!({ "scope": "own" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let widen = json!({ "scope": "any", "capability": "read" });
    let r = op(app, ta, tm, m, "edit", widen.clone()).await;
    assert_eq!(code(&r), (403, "forbidden".into()), "{}", r.body);
    assert!(
        r.body.contains("away from capability secrets"),
        "{}",
        r.body
    );
    let cookie = session(&f.t.db, &f.alice, "m4a").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let path = format!("/v1/teams/{tm}/tasks/{m}/edit");
    let r = send(app, "POST", &path, &h, Some(widen.to_string())).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // own→any and code→read stay allowed to the issuer's token.
    let k = add(app, ta, tm, json!({ "title": "code task" })).await;
    let r = op(
        app,
        ta,
        tm,
        k,
        "edit",
        json!({ "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let t = show(app, ta, tm, m).await;
    assert_eq!(
        (t["scope"].clone(), t["capability"].clone()),
        (json!("any"), json!("read"))
    );
    // MCP add and edit accept both fields and show them.
    let r = mcp(
        app,
        ta,
        "task_add",
        json!({ "team": tm, "title": "via mcp", "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let facts = &r["structuredContent"]["facts"]["task"];
    assert_eq!(
        (facts["scope"].clone(), facts["capability"].clone()),
        (json!("any"), json!("read"))
    );
    let seq = facts["seq"].as_i64().unwrap();
    let r = mcp(
        app,
        ta,
        "task_edit",
        json!({ "team": tm, "seq": seq, "scope": "own" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(show(app, ta, tm, seq).await["scope"], "own");
}

async fn bob_uid(db: &Db) -> String {
    sqlx::query_scalar::<_, Uuid>(&db.s("SELECT uid FROM @@.accounts WHERE nickname = 'bob'"))
        .fetch_one(&db.pool)
        .await
        .unwrap()
        .to_string()
}

// ── 5. The hold limit for foreign attempts ───────────────────────────────

#[tokio::test]
async fn the_hold_limit_ends_a_foreign_attempt_and_never_an_own_one() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |cfg| cfg.foreign_hold_max_secs = 3600).await;
    let (app, ta, tb, tm, db) = (&f.t.app, &f.ta, &f.tb, "hold", &f.t.db);
    assert!(present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } })
    )
    .await
    .status
    .is_success());
    assert!(present(app, ta, json!({})).await.status.is_success());
    let theirs = add(
        app,
        ta,
        tm,
        json!({ "title": "foreign", "scope": "any", "capability": "read", "review": true }),
    )
    .await;
    let mine = add(app, ta, tm, json!({ "title": "own" })).await;
    let eb = op(app, tb, tm, theirs, "claim", json!({})).await.json()["leaseEpoch"]
        .as_i64()
        .unwrap();
    let ea = op(app, ta, tm, mine, "claim", json!({})).await.json()["leaseEpoch"]
        .as_i64()
        .unwrap();
    // Within the limit nothing happens.
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!((s.hold_limited, s.rescued), (0, 0));
    // Both claimed 3 h ago; heartbeats and presence stay fresh (no rescue).
    sqlx::query(
        &db.s("UPDATE @@.task_attempts SET claimed_at = clock_timestamp() - interval '3 hours'"),
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!((s.hold_limited, s.rescued), (1, 0));
    assert_eq!(state(db, tm, theirs).await, "open");
    assert_eq!(state(db, tm, mine).await, "claimed");
    let a = attempts(app, ta, tm, theirs).await;
    assert_eq!(
        (a[0]["endReason"].clone(), a[0]["foreign"].clone()),
        (json!("hold_limit"), json!(true))
    );
    let own = attempts(app, ta, tm, mine).await;
    assert!(own[0]["endedAt"].is_null(), "{own:?}");
    // Not a failure of the task, and a change row says why.
    let t = show(app, ta, tm, theirs).await;
    assert_eq!(t["failuresSinceReset"], 0, "{t}");
    let reasons: Vec<Option<String>> = sqlx::query_scalar(&db.s(
        "SELECT payload->>'reason' FROM @@.change_log WHERE team = $1 AND task_seq = $2 AND kind = 'task.expired'",
    ))
    .bind(tm)
    .bind(theirs)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(reasons, vec![Some("hold_limit".to_string())]);
    // The late write of the ended attempt is lease_lost.
    let r = op(
        app,
        tb,
        tm,
        theirs,
        "submit",
        json!({ "leaseEpoch": eb, "result": { "summary": "late" } }),
    )
    .await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    // The own attempt still writes.
    let r = op(
        app,
        ta,
        tm,
        mine,
        "done",
        json!({ "leaseEpoch": ea, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let audits = audit(db).await;
    assert!(audits
        .iter()
        .any(|(a, d)| a == "board.task.hold_limit" && d["reason"] == "hold_limit"));
}

// ── 6. The per-runner pool cap ───────────────────────────────────────────

#[tokio::test]
async fn a_runner_holds_at_most_its_declared_pool_max_open_attempts() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tm) = (&f.t.app, &f.ta, "pool");
    assert!(present(app, ta, json!({ "poolMax": 1 }))
        .await
        .status
        .is_success());
    let one = add(app, ta, tm, json!({ "title": "1" })).await;
    let two_ = add(app, ta, tm, json!({ "title": "2" })).await;
    let e = op(app, ta, tm, one, "claim", json!({})).await.json()["leaseEpoch"]
        .as_i64()
        .unwrap();
    let r = op(app, ta, tm, two_, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "pool_full".into()), "{}", r.body);
    let r = next(app, ta, tm, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"].is_null(), "{}", r.body);
    assert!(r.json()["none"].as_str().unwrap().contains("poolMax"));
    let r = mcp(app, ta, "task_claim", json!({ "team": tm, "seq": two_ })).await;
    assert_eq!(r["structuredContent"]["error"], "pool_full", "{r}");
    assert_eq!(state(&f.t.db, tm, two_).await, "open");
    // Released: room again.
    let r = op(app, ta, tm, one, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(op(app, ta, tm, two_, "claim", json!({})).await.status, 200);
    // poolMax 0: nothing at all.
    assert!(present(app, ta, json!({ "poolMax": 0 }))
        .await
        .status
        .is_success());
    let r = op(app, ta, tm, one, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "pool_full".into()), "{}", r.body);
    let _ = (f.ra, f.rb);
}

// ── 7. Schema ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_16_database_migrates_to_17_with_the_safe_defaults() {
    let Some(url) = pg_url() else { return };
    let guard = support::fresh_schema(&url, "m4a_v16");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 16).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    let b = account(&mdb, "bob", false).await;
    let (ra, _) = runner(&mdb, &a, "laptop").await;
    let (rb, _) = runner(&mdb, &b, "desktop").await;
    // Two store tasks of alice's, held at v16 as the v16 server held them: #1 by bob's runner,
    // #2 by alice's own; both claimed 3 h ago.
    let db = Db::connect_lazy(&cfg, barycenter::db::Mode::Serve);
    // #3: a legacy task with no issuer account (created by a desktop tab id), worked by alice.
    for (seq, holder, runner_uid, issuer) in [
        (1, b.uid, rb, Some(a.uid)),
        (2, a.uid, ra, Some(a.uid)),
        (3, a.uid, ra, None),
    ] {
        let mut c = db.pool.acquire().await.unwrap();
        let mut tx = sqlx::Connection::begin(&mut *c).await.unwrap();
        let now = barycenter::clock::Ctx::read(&mut tx, "t")
            .await
            .unwrap()
            .now_ms();
        let actor = |id: uuid::Uuid| board_store::Actor {
            id: id.to_string(),
            name: None,
            cli: None,
            host: None,
            root: false,
            human: false,
        };
        let ctx = board_store::Ctx {
            now,
            host: Some("barycenter".into()),
            instance: runner_uid.to_string(),
        };
        let add = board_store::TaskOpInput {
            op: "add".into(),
            title: Some(format!("t{seq}")),
            ..Default::default()
        };
        let mut creator = actor(a.uid);
        if issuer.is_none() {
            creator.id = "tab-7".into();
        }
        let v = db
            .board
            .task_write(&mut tx, "alpha", &add, &creator, &ctx)
            .await
            .unwrap();
        let uid = v["task"]["id"].as_str().unwrap().to_string();
        let claim = board_store::TaskOpInput {
            op: "claim".into(),
            task: Some(seq),
            ..Default::default()
        };
        db.board
            .task_write(&mut tx, "alpha", &claim, &actor(holder), &ctx)
            .await
            .unwrap();
        sqlx::query(&db.s(
            "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch)
             VALUES ($1, 'alpha', $2, 'implement', $4, $3, 'agent', clock_timestamp(), 1)",
        ))
        .bind(&uid)
        .bind(seq)
        .bind(issuer)
        .bind(if issuer.is_some() { "issuer" } else { "any_lead" })
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(&db.s(
            "INSERT INTO @@.task_attempts (task_uid, n, account_uid, runner_uid, lease_epoch, task_type, claimed_at,
               last_heartbeat_at, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
             VALUES ($1, 1, $2, $3, 1, 'implement', clock_timestamp() - interval '3 hours', clock_timestamp(), 0, 0, 0, 0)",
        ))
        .bind(&uid)
        .bind(holder)
        .bind(runner_uid)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    sqlx::query(&mdb.s(
        "INSERT INTO @@.runner_presence (runner_uid, products, types, repositories, pool_min, pool_max, workers_idle,
           workers_busy, client_version, first_seen_at, last_seen_at, serves_changed_at)
         VALUES ($1, '{claude}', '{}', '{}', 0, 2, 0, 0, '0.1.0', clock_timestamp(), clock_timestamp(), clock_timestamp())",
    ))
    .bind(rb)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let (scope, capability): (String, String) =
        sqlx::query_as(&mdb.s("SELECT scope, capability FROM @@.task_meta"))
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert_eq!((scope.as_str(), capability.as_str()), ("own", "code"));
    let (s, c, i): (String, Vec<String>, String) = sqlx::query_as(
        &mdb.s("SELECT accepts_scope, accepts_classes, isolation FROM @@.runner_presence"),
    )
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!((s.as_str(), c.len(), i.as_str()), ("own", 0, "none"));
    // Review fix: an attempt made before v17 by another account than the issuer is foreign,
    // and the hold limit applies to it from its own claim time; alice's own attempt is not.
    let foreign: Vec<(i64, bool)> = sqlx::query_as(&mdb.s(
        "SELECT m.seq, x.is_foreign FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid ORDER BY m.seq",
    ))
    .fetch_all(&mdb.pool)
    .await
    .unwrap();
    // Re-review fix: the no-issuer task's attempt is nobody's foreign work.
    assert_eq!(foreign, vec![(1, true), (2, false), (3, false)]);
    let s = barycenter::sweeper::sweep_once(&db).await.unwrap();
    assert_eq!(s.hold_limited, 1, "{s:?}");
    let ended: Vec<(i64, Option<String>)> = sqlx::query_as(&mdb.s(
        "SELECT m.seq, x.end_reason FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid ORDER BY m.seq",
    ))
    .fetch_all(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(
        ended,
        vec![(1, Some("hold_limit".to_string())), (2, None), (3, None)]
    );
    // The checks hold.
    for sql in [
        "UPDATE @@.task_meta SET scope = 'group:x'",
        "UPDATE @@.task_meta SET capability = 'admin'",
        "UPDATE @@.runner_presence SET accepts_classes = '{secrets}'",
        "UPDATE @@.runner_presence SET isolation = 'vm'",
    ] {
        assert!(
            sqlx::query(&mdb.s(sql)).execute(&mdb.pool).await.is_err(),
            "{sql}"
        );
    }
}

// ── 8. Review fixes ──────────────────────────────────────────────────────

#[tokio::test]
async fn after_the_hold_limit_that_accounts_runners_wait_out_the_cooldown() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4a", "", |cfg| cfg.foreign_hold_max_secs = 3600).await;
    let (app, db, tm) = (&t.app, &t.db, "cool");
    let alice = account(db, "alice", false).await;
    let bob = account(db, "bob", false).await;
    let carol = account(db, "carol", false).await;
    let (_, ta) = runner(db, &alice, "laptop").await;
    let (_, tb1) = runner(db, &bob, "desktop").await;
    let (_, tb2) = runner(db, &bob, "spare").await;
    let (_, tc) = runner(db, &carol, "studio").await;
    let read = json!({ "accepts": { "scope": "any", "classes": ["read"] } });
    for tok in [&tb1, &tb2, &tc] {
        assert!(present(app, tok, read.clone()).await.status.is_success());
    }
    let n = add(
        app,
        &ta,
        tm,
        json!({ "title": "t", "scope": "any", "capability": "read" }),
    )
    .await;
    assert_eq!(op(app, &tb1, tm, n, "claim", json!({})).await.status, 200);
    sqlx::query(
        &db.s("UPDATE @@.task_attempts SET claimed_at = clock_timestamp() - interval '3 hours'"),
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        barycenter::sweeper::sweep_once(db)
            .await
            .unwrap()
            .hold_limited,
        1
    );
    // Bob's runners, the same one and another, wait: direct claim and claim-next.
    for tok in [&tb1, &tb2] {
        let r = op(app, tok, tm, n, "claim", json!({})).await;
        assert_eq!(code(&r), (409, "hold_cooldown".into()), "{}", r.body);
        assert!(next(app, tok, tm, json!({})).await.json()["task"].is_null());
    }
    // Another account that opted in may take it; then the issuer's own runner.
    let r = next(app, &tc, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
    let e = r.json()["leaseEpoch"].as_i64().unwrap();
    assert_eq!(
        op(app, &tc, tm, n, "release", json!({ "leaseEpoch": e }))
            .await
            .status,
        200
    );
    assert_eq!(op(app, &ta, tm, n, "claim", json!({})).await.status, 200);
}

#[tokio::test]
async fn a_runner_that_names_read_but_accepts_only_own_is_refused_on_both_paths() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "ownread");
    let body =
        json!({ "accepts": { "scope": "own", "classes": ["read"] }, "isolation": "container" });
    assert!(present(app, tb, body).await.status.is_success());
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "t", "scope": "any", "capability": "read" }),
    )
    .await;
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(next(app, tb, tm, json!({})).await.json()["task"].is_null());
    // A claim of a task or team that does not exist is refused before the store.
    let r = op(app, tb, tm, 99, "claim", json!({})).await;
    assert_eq!(code(&r), (404, "not_found".into()), "{}", r.body);
    let r = op(app, tb, "no-such-team", 1, "claim", json!({})).await;
    assert_eq!(r.status, 404, "{}", r.body);
}

#[tokio::test]
async fn parallel_claims_in_many_teams_never_pass_pool_max() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta) = (&f.t.app, &f.ta);
    assert!(present(app, ta, json!({ "poolMax": 2 }))
        .await
        .status
        .is_success());
    for i in 0..6 {
        add(app, ta, &format!("par{i}"), json!({ "title": "t" })).await;
    }
    let mut handles = Vec::new();
    for i in 0..6 {
        let (app, ta) = (app.clone(), ta.clone());
        handles.push(tokio::spawn(async move {
            op(&app, &ta, &format!("par{i}"), 1, "claim", json!({}))
                .await
                .status
                .as_u16()
        }));
    }
    let mut got = Vec::new();
    for h in handles {
        got.push(h.await.unwrap());
    }
    got.sort();
    assert_eq!(got, vec![200, 200, 409, 409, 409, 409], "{got:?}");
}

#[tokio::test]
async fn a_pool_full_refusal_is_not_replayed_for_its_idempotency_key() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tm) = (&f.t.app, &f.ta, "idem");
    assert!(present(app, ta, json!({ "poolMax": 1 }))
        .await
        .status
        .is_success());
    let one = add(app, ta, tm, json!({ "title": "1" })).await;
    let two_ = add(app, ta, tm, json!({ "title": "2" })).await;
    let e = op(app, ta, tm, one, "claim", json!({})).await.json()["leaseEpoch"]
        .as_i64()
        .unwrap();
    let mut h = bearer(ta);
    h.push(("idempotency-key", "claim-two".into()));
    let path = format!("/v1/teams/{tm}/tasks/{two_}/claim");
    let r = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(code(&r), (409, "pool_full".into()), "{}", r.body);
    assert_eq!(
        op(app, ta, tm, one, "release", json!({ "leaseEpoch": e }))
            .await
            .status,
        200
    );
    let r = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn a_legacy_task_with_no_issuer_account_is_claimed_and_worked_as_before() {
    let Some(url) = pg_url() else { return };
    let f = two(&url, |_| {}).await;
    let (app, ta, tb, db, tm) = (&f.t.app, &f.ta, &f.tb, &f.t.db, "legacy");
    // Two tasks the store holds with a creator that is not an account here (no meta row).
    for title in ["one", "two"] {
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
            title: Some(title.into()),
            ..Default::default()
        };
        db.board
            .task_write(&mut tx, tm, &add, &actor, &ctx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let t = show(app, ta, tm, 1).await;
    assert_eq!(
        (t["scope"].clone(), t["decider"].clone()),
        (json!("own"), json!("any_lead"))
    );
    // A member's runner (no presence, own-only) claims and finishes it, not as foreign work.
    let r = op(app, ta, tm, 1, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = r.json()["leaseEpoch"].as_i64().unwrap();
    assert_eq!(attempts(app, ta, tm, 1).await[0]["foreign"], false);
    let r = op(
        app,
        ta,
        tm,
        1,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // claim-next finds the other one, for any member's runner.
    let r = next(app, tb, tm, json!({})).await;
    assert_eq!(r.json()["task"]["seq"], 2, "{}", r.body);
    assert_eq!(attempts(app, tb, tm, 2).await[0]["foreign"], false);
    // A held legacy task is never ended by the hold limit (it is nobody's foreign work).
    sqlx::query(
        &db.s("UPDATE @@.task_attempts SET claimed_at = clock_timestamp() - interval '3 hours'"),
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        barycenter::sweeper::sweep_once(db)
            .await
            .unwrap()
            .hold_limited,
        0
    );
    assert_eq!(state(db, tm, 2).await, "claimed");
}
