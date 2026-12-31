//! Against a real PostgreSQL: a task's workspace (`local`/`git`/`none`), base ref
//! and own budget on add and edit (the rights of `repository`, every refusal, nothing with a
//! credential), a checkpoint location on the attempt report and `lastCheckpoint` on the task
//! view across attempts, the runner's usage detail on the attempt, the two classifications of
//! a `budget exceeded` release and `no_price`, change rows, the MCP tools, and the migration
//! from version 13. Skipped without `BBARIT_TEST_PG_URL` (a failure with
//! `BBARIT_TEST_PG_REQUIRED=1`).
//!
//! Credential-looking fixtures are built with `concat!` from parts: the repository's secret
//! scanner flags whole literals.

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;

const LEGACY: &str = "2025-11-25";
const SHA1_A: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA1_B: &str = "89abcdef0123456789abcdef0123456789abcdef";
const REMOTE: &str = "https://git.example.com/org/repo.git";

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

async fn add_res(app: &Router, tok: &str, team: &str, body: Value) -> Res {
    call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks"),
        Some(body),
    )
    .await
}

async fn add(app: &Router, tok: &str, team: &str, body: Value) -> i64 {
    let r = add_res(app, tok, team, body).await;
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
    op(app, tok, team, seq, "attempt", body).await
}

async fn release(app: &Router, tok: &str, team: &str, seq: i64, epoch: i64, reason: &str) {
    let r = op(
        app,
        tok,
        team,
        seq,
        "release",
        json!({ "leaseEpoch": epoch, "reason": reason }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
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
    let r = call(
        app,
        tok,
        "GET",
        &format!("/v1/teams/{team}/tasks/{seq}/attempts"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["attempts"].as_array().unwrap().clone()
}

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

async fn end_reason(db: &Db, team: &str, seq: i64, epoch: i64) -> Option<String> {
    sqlx::query_scalar(&db.s(
        "SELECT a.end_reason FROM @@.task_attempts a JOIN @@.task_meta m ON m.task_uid = a.task_uid
         WHERE m.team = $1 AND m.seq = $2 AND a.lease_epoch = $3",
    ))
    .bind(team)
    .bind(seq)
    .bind(epoch)
    .fetch_one(&db.pool)
    .await
    .unwrap()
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

/// alice issues, bob works, carol is another lead.
async fn three(t: &T) -> [(Account, String); 3] {
    let mut out = Vec::new();
    for (nick, host) in [("alice", "laptop"), ("bob", "desktop"), ("carol", "studio")] {
        let a = account(&t.db, nick, false).await;
        let (_, tok) = runner(&t.db, &a, host).await;
        out.push((a, tok));
    }
    out.try_into().map_err(|_| ()).unwrap()
}

async fn setup_f(url: &str) -> T {
    setup_open(url, "bc_m3f", "").await
}

// ── 1. Workspace, base ref and budget on add ─────────────────────────────

#[tokio::test]
async fn a_git_task_shows_its_workspace_base_ref_and_budget_in_every_view() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "ws";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "git one", "workspace": "git", "repository": REMOTE, "baseRef": "main",
                "budget": { "maxTokens": 500, "maxCostUsd": 0.25 } }),
    )
    .await;
    let v = show(app, tb, tm, n).await;
    assert_eq!(v["workspace"], "git");
    assert_eq!(v["repository"], REMOTE);
    assert_eq!(v["baseRef"], "main");
    // Exactly the keys the runner reads (client/src/runner/usage.rs `task_budget`:
    // `budget.maxTokens` as an unsigned integer, `budget.maxCostUsd` as dollars).
    assert_eq!(v["budget"], json!({ "maxTokens": 500, "maxCostUsd": 0.25 }));
    assert_eq!(v["budget"]["maxTokens"].as_u64(), Some(500));
    assert_eq!(
        (v["budget"]["maxCostUsd"].as_f64().unwrap() * 1e6).round() as u64,
        250_000
    );
    assert!(v["lastCheckpoint"].is_null());
    // Stored as integers (micro-dollars), never a float.
    let stored: (Option<i64>, Option<i64>) = sqlx::query_as(&t.db.s(
        "SELECT budget_max_tokens, budget_max_cost_micros FROM @@.task_meta WHERE team = $1 AND seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some(500), Some(250_000)));
    // The list and the add answer show them too; a task without them is `local`, no budget.
    let plain = add(
        app,
        ta,
        tm,
        json!({ "title": "plain", "repository": "cosmea" }),
    )
    .await;
    let r = call(app, tb, "GET", &format!("/v1/teams/{tm}/tasks"), None).await;
    let list = r.json()["tasks"].as_array().unwrap().clone();
    let of = |seq: i64| list.iter().find(|x| x["seq"] == seq).unwrap().clone();
    assert_eq!(of(n)["workspace"], "git");
    assert_eq!(of(n)["budget"]["maxTokens"], 500);
    assert_eq!(of(plain)["workspace"], "local");
    assert!(of(plain)["baseRef"].is_null());
    assert!(of(plain)["budget"].is_null());
    let r = add_res(app, ta, tm, json!({ "title": "none", "workspace": "none" })).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["task"]["workspace"], "none");
    assert!(r.json()["task"]["repository"].is_null());
    // MCP task_show shows the same.
    let res = tool(app, tb, "task_show", json!({ "team": tm, "seq": n })).await;
    let text = res["content"][0]["text"].as_str().unwrap();
    for want in [
        "\"workspace\":\"git\"",
        "\"baseRef\":\"main\"",
        "\"budget\":{\"maxCostUsd\":0.25,\"maxTokens\":500}",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
}

#[tokio::test]
async fn every_workspace_refusal_on_add() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "wsno";
    let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
    let tok_user = concat!(
        "https://",
        "gh",
        "p_abcdefghij0123456789",
        "@git.example.com/r.git"
    );
    let query = concat!("https://git.example.com/r.git?private", "_token=abc");
    let tok_ref = concat!("gh", "p_abcdefghij0123456789");
    for (body, want) in [
        (json!({ "workspace": "git" }), "repository"),
        (
            json!({ "workspace": "git", "baseRef": "main" }),
            "repository",
        ),
        (
            json!({ "workspace": "none", "repository": "cosmea" }),
            "repository",
        ),
        (json!({ "workspace": "none", "baseRef": "main" }), "baseRef"),
        (
            json!({ "workspace": "clone", "repository": "cosmea" }),
            "invalid workspace",
        ),
        (
            json!({ "workspace": "git", "repository": pass }),
            "credentials",
        ),
        (
            json!({ "workspace": "git", "repository": tok_user }),
            "token",
        ),
        (
            json!({ "workspace": "git", "repository": query }),
            "credential",
        ),
        (
            json!({ "repository": "cosmea", "baseRef": tok_ref }),
            "token",
        ),
        (json!({ "repository": "cosmea", "baseRef": "a..b" }), "ref"),
        (json!({ "repository": "cosmea", "baseRef": "-x" }), "ref"),
        (
            json!({ "repository": "cosmea", "baseRef": "has space" }),
            "ref",
        ),
        (
            json!({ "repository": "cosmea", "baseRef": "x.lock" }),
            "ref",
        ),
        (json!({ "repository": "cosmea", "baseRef": "a:b" }), "ref"),
        (json!({ "repository": "cosmea", "baseRef": "" }), "ref"),
        (json!({ "budget": { "maxTokens": 0 } }), "maxTokens"),
        (json!({ "budget": { "maxTokens": -1 } }), "maxTokens"),
        (
            json!({ "budget": { "maxTokens": 1_000_000_000_001i64 } }),
            "maxTokens",
        ),
        (json!({ "budget": { "maxCostUsd": 0 } }), "maxCostUsd"),
        (
            json!({ "budget": { "maxCostUsd": 2_000_000 } }),
            "maxCostUsd",
        ),
        (json!({ "budget": { "maxCostUsd": "1" } }), "maxCostUsd"),
        (json!({ "budget": { "maxDollars": 1 } }), "unknown"),
        (json!({ "budget": 5 }), "budget"),
    ] {
        let mut b = body.clone();
        b["title"] = json!("x");
        let r = add_res(app, ta, tm, b).await;
        let (code, msg) = st(&r);
        assert_eq!(code, 422, "{body}: {}", r.body);
        assert_eq!(msg, "invalid", "{body}");
        assert!(r.body.contains(want), "{body}: {}", r.body);
        // Nothing with a credential is ever echoed back.
        assert!(
            !r.body.contains("hunter2") && !r.body.contains(tok_ref),
            "{}",
            r.body
        );
    }
    // Nothing was added.
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.task_meta WHERE team = 'wsno'"
        )
        .await,
        0
    );
    // The fields go with add and edit only.
    let n = add(app, ta, tm, json!({ "title": "ok" })).await;
    let r = op(app, ta, tm, n, "claim", json!({ "workspace": "git" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
}

/// A `local` (or unset) task without a repository is added, with a warning that no runner
/// takes it; a task with a repository, or of another workspace, has none. The MCP tool passes
/// the warning on.
#[tokio::test]
async fn a_local_task_without_a_repository_is_added_with_a_warning() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "wswarn";
    for body in [
        json!({ "title": "a" }),
        json!({ "title": "b", "workspace": "local" }),
    ] {
        let r = add_res(app, ta, tm, body).await;
        assert_eq!(r.status, 201, "{}", r.body);
        assert_eq!(
            r.json()["warning"],
            json!(barycenter::board::LOCAL_WITHOUT_REPOSITORY),
            "{}",
            r.body
        );
    }
    assert!(barycenter::board::LOCAL_WITHOUT_REPOSITORY.contains("[[repositories]]"));
    for body in [
        json!({ "title": "c", "repository": "cosmea" }),
        json!({ "title": "d", "workspace": "none" }),
        json!({ "title": "e", "workspace": "git", "repository": REMOTE }),
    ] {
        let r = add_res(app, ta, tm, body).await;
        assert_eq!(r.status, 201, "{}", r.body);
        assert!(r.json().get("warning").is_none(), "{}", r.body);
    }
    // An edit carries no warning.
    let n = add(app, ta, tm, json!({ "title": "f", "repository": "cosmea" })).await;
    let r = op(app, ta, tm, n, "edit", json!({ "priority": 2 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json().get("warning").is_none(), "{}", r.body);
    // Through the MCP tool.
    let out = tool(app, ta, "task_add", json!({ "team": tm, "title": "g" })).await;
    assert!(
        out.to_string().contains("no runner takes this task"),
        "{out}"
    );
}

// ── 2. Edit: merged state, rights, change rows ───────────────────────────

#[tokio::test]
async fn edits_are_checked_against_the_stored_fields_with_the_rights_of_repository() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, carol] = three(&t).await;
    let (app, ta, tb, tc) = (&t.app, &alice.1, &bob.1, &carol.1);
    let tm = "wsed";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "edit me", "repository": REMOTE, "baseRef": "main" }),
    )
    .await;
    // `none` with the stored repository and base ref: refused.
    let r = op(app, ta, tm, n, "edit", json!({ "workspace": "none" })).await;
    assert_eq!(st(&r).0, 422, "{}", r.body);
    // With a store field too: refused, and the store's edit is rolled back.
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "title": "renamed", "workspace": "none" }),
    )
    .await;
    assert_eq!(st(&r).0, 422, "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["title"], "edit me");
    // Clearing the repository of a `git` task: refused.
    let r = op(app, ta, tm, n, "edit", json!({ "workspace": "git" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, ta, tm, n, "edit", json!({ "repository": "" })).await;
    assert_eq!(st(&r).0, 422, "{}", r.body);
    // All three at once is fine: none, no repository, no base ref.
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "workspace": "none", "repository": "", "baseRef": "" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = show(app, ta, tm, n).await;
    assert_eq!(v["workspace"], "none");
    assert!(v["repository"].is_null() && v["baseRef"].is_null());
    // "" goes back to local; a budget is replaced as a whole; {} clears it.
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "workspace": "", "budget": { "maxTokens": 9000 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = show(app, ta, tm, n).await;
    assert_eq!(v["workspace"], "local");
    assert_eq!(
        v["budget"],
        json!({ "maxTokens": 9000, "maxCostUsd": null })
    );
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "budget": { "maxCostUsd": 1.5 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["budget"],
        json!({ "maxTokens": null, "maxCostUsd": 1.5 })
    );
    let r = op(app, ta, tm, n, "edit", json!({ "budget": {} })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, n).await["budget"].is_null());
    // Rights: only the issuer or the decider; never the holder while it holds the task.
    for body in [
        json!({ "workspace": "local" }),
        json!({ "baseRef": "dev" }),
        json!({ "budget": { "maxTokens": 1 } }),
    ] {
        let r = op(app, tc, tm, n, "edit", body.clone()).await;
        assert_eq!(r.status, 403, "{body}: {}", r.body);
    }
    let n2 = add(
        app,
        tb,
        tm,
        json!({ "title": "bob's", "repository": "cosmea" }),
    )
    .await;
    let _ = claim(app, tb, tm, n2).await;
    let r = op(
        app,
        tb,
        tm,
        n2,
        "edit",
        json!({ "budget": { "maxTokens": 99999 } }),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.body.contains("owner cannot change"), "{}", r.body);
    // A workspace-only edit writes the usual `task.edit` change row (text-free).
    let rows: Vec<(String, Value)> = sqlx::query_as(&t.db.s(
        "SELECT kind, payload FROM @@.change_log WHERE team = $1 AND task_seq = $2 ORDER BY id",
    ))
    .bind(tm)
    .bind(n)
    .fetch_all(&t.db.pool)
    .await
    .unwrap();
    let edits = rows.iter().filter(|(k, _)| k == "task.edit").count();
    assert_eq!(edits, 5, "{rows:?}");
    assert!(rows.iter().all(|(_, p)| !p.to_string().contains(REMOTE)));
    // MCP task_add / task_edit take the fields.
    let res = tool(
        app,
        ta,
        "task_add",
        json!({ "team": tm, "title": "over mcp", "workspace": "git", "repository": REMOTE, "baseRef": "release/1.2",
                "budget": { "maxCostUsd": 3 } }),
    )
    .await;
    assert_ne!(res["isError"], true, "{res}");
    let m = res["structuredContent"]["facts"]["task"]["seq"]
        .as_i64()
        .unwrap_or_else(|| panic!("{res}"));
    let v = show(app, ta, tm, m).await;
    assert_eq!(v["workspace"], "git");
    assert_eq!(v["baseRef"], "release/1.2");
    assert_eq!(v["budget"]["maxCostUsd"], 3.0);
    let res = tool(
        app,
        ta,
        "task_edit",
        json!({ "team": tm, "seq": m, "workspace": "none" }),
    )
    .await;
    assert_eq!(res["isError"], true, "{res}");
}

// ── 3. Checkpoint locations and lastCheckpoint ───────────────────────────

#[tokio::test]
async fn the_last_checkpoint_follows_the_attempts_and_bad_locations_are_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "cp";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "cp", "workspace": "git", "repository": REMOTE, "baseRef": "main" }),
    )
    .await;
    let e1 = claim(app, tb, tm, n).await;
    let loc = |branch: &str, commit: &str| json!({ "remote": REMOTE, "branch": branch, "commit": commit });
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e1, "checkpoint": loc(&format!("agent/{tm}-{n}-e{e1}"), SHA1_A) }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let a = attempts(app, ta, tm, n).await;
    assert_eq!(a[0]["checkpoint"]["commit"], SHA1_A);
    assert_eq!(a[0]["checkpoint"]["remote"], REMOTE);
    assert!(a[0]["lastCheckpointAt"].is_string());
    let v = show(app, ta, tm, n).await;
    assert_eq!(v["lastCheckpoint"]["attempt"], 1);
    assert_eq!(v["lastCheckpoint"]["commit"], SHA1_A);
    assert_eq!(
        v["lastCheckpoint"]["branch"],
        format!("agent/{tm}-{n}-e{e1}")
    );
    assert!(v["lastCheckpoint"]["at"].is_string());
    // Refusals: nothing stored.
    let pass = concat!("https://bob:", "hunter2", "@git.example.com/org/repo.git");
    let query = concat!("https://git.example.com/r.git?access", "_token=abc");
    for (cp, want) in [
        (loc("main", SHA1_B), "agent/"),
        (loc("agent/../main", SHA1_B), "ref"),
        (loc("agent/x y", SHA1_B), "ref"),
        (loc("agent/x", "abc123"), "commit"),
        (
            json!({ "remote": pass, "branch": "agent/x", "commit": SHA1_B }),
            "credentials",
        ),
        (
            json!({ "remote": query, "branch": "agent/x", "commit": SHA1_B }),
            "credential",
        ),
        (json!({ "remote": REMOTE, "commit": SHA1_B }), "branch"),
    ] {
        let r = report(
            app,
            tb,
            tm,
            n,
            json!({ "leaseEpoch": e1, "checkpoint": cp }),
        )
        .await;
        let (code, msg) = st(&r);
        assert_eq!(code, 422, "{cp}: {}", r.body);
        assert_eq!(msg, "invalid", "{cp}");
        assert!(r.body.contains(want), "{cp}: {}", r.body);
        assert!(!r.body.contains("hunter2"), "{}", r.body);
    }
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e1, "checkpoint": "yes" }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
    // Fenced like the rest of the report: a stale epoch and another runner are refused.
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e1 + 1, "checkpoint": loc("agent/x", SHA1_B) }),
    )
    .await;
    assert_eq!(st(&r).1, "lease_lost", "{}", r.body);
    let r = report(
        app,
        ta,
        tm,
        n,
        json!({ "leaseEpoch": e1, "checkpoint": loc("agent/x", SHA1_B) }),
    )
    .await;
    assert_eq!(st(&r).1, "lease_lost", "{}", r.body);
    // The attempt ends; a location after that is refused like `checkpoint: true`.
    release(app, tb, tm, n, e1, "runner stopping").await;
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e1, "checkpoint": loc("agent/x", SHA1_B) }),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    // The next attempt sees attempt 1's checkpoint, and then its own.
    let e2 = claim(app, tb, tm, n).await;
    let v = show(app, tb, tm, n).await;
    assert_eq!(v["lastCheckpoint"]["attempt"], 1);
    // A plain mark does not move the location.
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e2, "checkpoint": true }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(show(app, tb, tm, n).await["lastCheckpoint"]["attempt"], 1);
    let upper = SHA1_B.to_ascii_uppercase();
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e2, "checkpoint": { "branch": format!("agent/{tm}-{n}-e{e2}"), "commit": upper } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = show(app, tb, tm, n).await;
    assert_eq!(v["lastCheckpoint"]["attempt"], 2);
    assert_eq!(v["lastCheckpoint"]["commit"], SHA1_B);
    assert!(v["lastCheckpoint"]["remote"].is_null());
    let a = attempts(app, ta, tm, n).await;
    assert_eq!(a[0]["checkpoint"]["commit"], SHA1_A);
    assert_eq!(a[1]["checkpoint"]["commit"], SHA1_B);
    // Over MCP: attempt_report takes the location.
    let res = tool(
        app,
        tb,
        "attempt_report",
        json!({ "team": tm, "seq": n, "leaseEpoch": e2,
                "checkpoint": { "remote": REMOTE, "branch": "agent/mcp", "commit": SHA1_A } }),
    )
    .await;
    assert_ne!(res["isError"], true, "{res}");
    assert_eq!(
        show(app, tb, tm, n).await["lastCheckpoint"]["branch"],
        "agent/mcp"
    );
}

// ── 4. Usage detail ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_runners_usage_detail_is_kept_on_the_attempt_and_bounded() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "use";
    let n = add(app, ta, tm, json!({ "title": "u", "repository": "cosmea" })).await;
    let e = claim(app, tb, tm, n).await;
    assert!(attempts(app, ta, tm, n).await[0]["usage"].is_null());
    // The runner's `TaskUsage` (client/src/runner/usage.rs) as it serialises.
    let usage = json!({
        "tokens": { "input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 1, "total": 36 },
        "models": [{ "model": "claude-x-1", "tokens": { "input": 10, "output": 20, "cacheRead": 5, "cacheWrite": 1, "total": 36 } }],
        "costUsd": 0.0251, "requests": 3, "durationSecs": 12, "maxTokens": 1000, "maxCostUsd": null
    });
    let r = report(app, tb, tm, n, json!({ "leaseEpoch": e, "usage": usage })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(attempts(app, ta, tm, n).await[0]["usage"], usage);
    for bad in [
        json!({ "requests": -1 }),
        json!({ "durationSecs": 999_999_999_999i64 }),
        json!({ "models": [{ "model": "a b", "tokens": {} }] }),
        json!({ "note": "free text" }),
        json!({ "costUsd": "1" }),
    ] {
        let r = report(app, tb, tm, n, json!({ "leaseEpoch": e, "usage": bad })).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    assert_eq!(attempts(app, ta, tm, n).await[0]["usage"], usage);
}

// ── 5. Budget releases ───────────────────────────────────────────────────

#[tokio::test]
async fn budget_exceeded_counts_only_when_the_tasks_own_budget_was_crossed() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "bud";
    let tokens =
        |n: i64| json!({ "input": n / 2, "output": n / 4, "cacheRead": n / 4, "cacheWrite": 0 });
    // (task budget, reported tokens, reported cost, release text, end reason, counts)
    for (budget, used, cost, text, want, counts) in [
        // The task's own token budget crossed (every kind counted, cache reads too).
        (
            json!({ "maxTokens": 1000 }),
            1200,
            None,
            "budget exceeded",
            "budget_exceeded",
            true,
        ),
        // Below the task's budget: the runner's own lower limit was crossed.
        (
            json!({ "maxTokens": 1000 }),
            800,
            None,
            "budget exceeded",
            "runner_budget_exceeded",
            false,
        ),
        // Equal is not crossed (the runner's rule: above).
        (
            json!({ "maxTokens": 1000 }),
            1000,
            None,
            "budget exceeded",
            "runner_budget_exceeded",
            false,
        ),
        // The task's cost budget crossed by the attempt's estimate.
        (
            json!({ "maxCostUsd": 0.25 }),
            10,
            Some(0.30),
            "budget exceeded",
            "budget_exceeded",
            true,
        ),
        (
            json!({ "maxCostUsd": 0.25 }),
            10,
            Some(0.20),
            "budget exceeded",
            "runner_budget_exceeded",
            false,
        ),
        // No task budget: always the runner's.
        (
            Value::Null,
            1_000_000,
            Some(100.0),
            "budget exceeded",
            "runner_budget_exceeded",
            false,
        ),
        // A runner sending a code is decided the same way.
        (
            json!({ "maxTokens": 1000 }),
            500,
            None,
            "budget_exceeded",
            "runner_budget_exceeded",
            false,
        ),
        (
            json!({ "maxTokens": 1000 }),
            5000,
            None,
            "runner_budget_exceeded",
            "budget_exceeded",
            true,
        ),
        // A missing price never counts.
        (
            json!({ "maxCostUsd": 0.25 }),
            10,
            Some(5.0),
            "no price for the model",
            "no_price",
            false,
        ),
    ] {
        let mut body = json!({ "title": "b", "repository": "cosmea", "maxAttempts": 1 });
        if !budget.is_null() {
            body["budget"] = budget.clone();
        }
        let n = add(app, ta, tm, body).await;
        let e = claim(app, tb, tm, n).await;
        let mut rep = json!({ "leaseEpoch": e, "tokens": tokens(used) });
        if let Some(c) = cost {
            rep["costUsdEstimate"] = json!(c);
        }
        let r = report(app, tb, tm, n, rep).await;
        assert_eq!(r.status, 200, "{}", r.body);
        // A report above the task's token budget already ended the lease on the
        // server (same end reason, same count); the runner's release is then lease_lost.
        if r.json()["budgetCheck"]["code"] != "budget_exceeded" {
            release(app, tb, tm, n, e, text).await;
        }
        let case = format!("{budget} {used} {cost:?} {text}");
        assert_eq!(
            end_reason(&t.db, tm, n, e).await.as_deref(),
            Some(want),
            "{case}"
        );
        let v = show(app, ta, tm, n).await;
        assert_eq!(v["failuresSinceReset"], i64::from(counts), "{case}: {v}");
        // maxAttempts 1: a counted failure discards the task; a voluntary release leaves it open.
        assert_eq!(
            v["state"],
            if counts { "discarded" } else { "open" },
            "{case}"
        );
        if counts {
            assert_eq!(v["discarded"]["reason"], "budget_exceeded", "{case}");
        }
    }
}

// ── 6. Migration ─────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_13_database_migrates_to_14_with_local_tasks_and_no_checkpoints() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m3f_v13");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 13).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch, repository)
         VALUES ('t-1', 'alpha', 1, 'implement', 'issuer', $1, 'agent', clock_timestamp(), 1, 'cosmea')",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, lease_epoch, task_type, claimed_at,
           tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
         VALUES ('t-1', 1, $1, 1, 'implement', clock_timestamp(), 0, 0, 0, 0)",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27]
    );
    barycenter::migrate::apply(&mdb).await.unwrap();
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let row: (Option<String>, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(&mdb.s(
        "SELECT workspace, base_ref, budget_max_tokens, budget_max_cost_micros FROM @@.task_meta",
    ))
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (None, None, None, None));
    let row: (Option<String>, Option<String>, Value) = sqlx::query_as(
        &mdb.s("SELECT checkpoint_commit, checkpoint_branch, usage_detail FROM @@.task_attempts"),
    )
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (None, None, json!({})));
    // The columns hold the rules too.
    for bad in [
        "UPDATE @@.task_meta SET workspace = 'clone'",
        "UPDATE @@.task_meta SET workspace = 'fork', repository = NULL",
        "UPDATE @@.task_meta SET workspace = 'none'",
        "UPDATE @@.task_meta SET workspace = 'git', repository = NULL",
        "UPDATE @@.task_meta SET budget_max_tokens = 0",
        "UPDATE @@.task_meta SET budget_max_cost_micros = -1",
        "UPDATE @@.task_attempts SET checkpoint_branch = 'main', checkpoint_commit = '0123456789abcdef0123456789abcdef01234567', checkpoint_at = now()",
        "UPDATE @@.task_attempts SET checkpoint_branch = 'agent/x', checkpoint_commit = 'abc', checkpoint_at = now()",
        "UPDATE @@.task_attempts SET checkpoint_branch = 'agent/x', checkpoint_commit = '0123456789abcdef0123456789abcdef01234567'",
        "UPDATE @@.task_attempts SET checkpoint_remote = 'r'",
        "UPDATE @@.task_attempts SET usage_detail = '[]'::jsonb",
    ] {
        let r = sqlx::query(&mdb.s(bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    sqlx::query(&mdb.s(
        "UPDATE @@.task_attempts SET checkpoint_branch = 'agent/x', checkpoint_at = now(),
           checkpoint_commit = '0123456789abcdef0123456789abcdef01234567'",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "UPDATE @@.task_meta SET workspace = 'git', base_ref = 'main', budget_max_cost_micros = 250000",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_version_26_database_migrates_to_27_keeping_its_rows_and_allowing_fork() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "fork_v26");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 26).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch, repository, workspace)
         VALUES ('t-1', 'alpha', 1, 'implement', 'issuer', $1, 'agent', clock_timestamp(), 1, 'https://git.example.com/org/repo.git', 'git')",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, lease_epoch, task_type, claimed_at,
           tokens_input, tokens_output, tokens_cache_read, tokens_cache_write,
           checkpoint_remote, checkpoint_branch, checkpoint_commit, checkpoint_at)
         VALUES ('t-1', 1, $1, 1, 'implement', clock_timestamp(), 0, 0, 0, 0,
           'https://git.example.com/org/repo.git', 'agent/x', '0123456789abcdef0123456789abcdef01234567', clock_timestamp())",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    // Version 26 knows no fork.
    let fork = "UPDATE @@.task_meta SET workspace = 'fork'";
    assert!(sqlx::query(&mdb.s(fork)).execute(&mdb.pool).await.is_err());
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![27]
    );
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let row: (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(&mdb.s("SELECT workspace, repository, result_remote FROM @@.task_meta"))
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert_eq!(row, (Some("git".into()), Some(REMOTE.into()), None));
    let row: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(&mdb.s(
        "SELECT checkpoint_remote, checkpoint_commit, checkpoint_repository FROM @@.task_attempts",
    ))
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!(row, (Some(REMOTE.into()), Some(SHA1_A.into()), None));
    for bad in [
        "UPDATE @@.task_meta SET workspace = 'fork', repository = NULL",
        "UPDATE @@.task_meta SET workspace = 'git', repository = NULL",
        "UPDATE @@.task_meta SET workspace = 'none'",
        "UPDATE @@.task_meta SET workspace = 'clone'",
        "UPDATE @@.task_meta SET result_remote = ''",
    ] {
        let r = sqlx::query(&mdb.s(bad)).execute(&mdb.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    for good in [
        fork,
        "UPDATE @@.task_meta SET workspace = 'local', repository = NULL",
        "UPDATE @@.task_meta SET workspace = NULL, repository = NULL",
        "UPDATE @@.task_meta SET workspace = 'bundle', repository = 'cosmea'",
    ] {
        let r = sqlx::query(&mdb.s(good)).execute(&mdb.pool).await;
        assert!(r.is_ok(), "{good}: {r:?}");
    }
}

// ── 7. The fork workspace ──────────────────────────────────────────────

/// Where a runner pushes a fork task's branches: never the task's repository.
const FORK: &str = "git@git.example.com:me/repo.git";
const FORK_2: &str = "https://git.example.com/other/repo.git";

#[tokio::test]
async fn a_fork_task_needs_a_repository_and_takes_a_base_ref() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "fk";
    for body in [
        json!({ "title": "x", "workspace": "fork" }),
        json!({ "title": "x", "workspace": "fork", "baseRef": "main" }),
    ] {
        let r = add_res(app, ta, tm, body.clone()).await;
        assert_eq!(r.status, 422, "{body}: {}", r.body);
        assert!(
            r.body.contains("workspace fork needs a repository"),
            "{body}: {}",
            r.body
        );
    }
    // The strict remote rule of git, on add and on edit.
    for bad in UNSAFE_REMOTES {
        let r = add_res(
            app,
            ta,
            tm,
            json!({ "title": "x", "workspace": "fork", "repository": bad }),
        )
        .await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
        assert!(!r.body.contains("invalid workspace"), "{bad}: {}", r.body);
    }
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "fork", "repository": REMOTE, "baseRef": "main" }),
    )
    .await;
    let v = show(app, ta, tm, n).await;
    assert_eq!(
        (&v["workspace"], &v["repository"], &v["baseRef"]),
        (&json!("fork"), &json!(REMOTE), &json!("main"))
    );
    for bad in ["", "cosmea", "ext::sh"] {
        let r = op(app, ta, tm, n, "edit", json!({ "repository": bad })).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    // To fork by an edit: checked with the stored repository.
    let local = add(app, ta, tm, json!({ "title": "l", "repository": "cosmea" })).await;
    let r = op(app, ta, tm, local, "edit", json!({ "workspace": "fork" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    let body = json!({ "workspace": "fork", "repository": REMOTE });
    let r = op(app, ta, tm, local, "edit", body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(show(app, ta, tm, local).await["workspace"], "fork");
    // The MCP tool knows the kind.
    let args = json!({ "team": tm, "title": "m", "workspace": "fork", "repository": REMOTE });
    let res = tool(app, ta, "task_add", args).await;
    assert_ne!(res["isError"], true, "{res}");
}

#[tokio::test]
async fn a_fork_checkpoint_may_name_another_remote_and_comes_back_as_last_checkpoint() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (_, second) = runner(&t.db, &alice.0, "tower").await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "fkcp";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "fork", "repository": REMOTE }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    // The form check stays, and nothing is stored on a refusal.
    for bad in UNSAFE_REMOTES {
        let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": bad, "branch": "agent/a", "commit": SHA1_A } });
        let r = report(app, ta, tm, n, body).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    assert!(show(app, ta, tm, n).await["lastCheckpoint"].is_null());
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK, "branch": "agent/a", "commit": SHA1_A } });
    let r = report(app, ta, tm, n, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, ta, tm, n, e, "runner stopping").await;
    let v = show(app, ta, tm, n).await;
    let mut cp = v["lastCheckpoint"].clone();
    assert!(cp["at"].is_string(), "{cp}");
    cp.as_object_mut().unwrap().remove("at");
    // The shape is the one a git task has.
    assert_eq!(
        cp,
        json!({ "attempt": 1, "remote": FORK, "branch": "agent/a", "commit": SHA1_A })
    );
    // The newest one wins, whichever fork it is on.
    let e = claim(app, &second, tm, n).await;
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK_2, "branch": "agent/b", "commit": SHA1_B } });
    let r = report(app, &second, tm, n, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, &second, tm, n, e, "runner stopping").await;
    let cp = show(app, ta, tm, n).await["lastCheckpoint"].clone();
    assert_eq!((&cp["remote"], &cp["attempt"]), (&json!(FORK_2), &json!(2)));
}

#[tokio::test]
async fn a_git_checkpoint_must_still_name_the_tasks_own_repository() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "gtcp";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "g", "workspace": "git", "repository": REMOTE }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let cp = |remote: &str| json!({ "leaseEpoch": e, "checkpoint": { "remote": remote, "branch": "agent/a", "commit": SHA1_A } });
    let r = report(app, ta, tm, n, cp(FORK)).await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(
        r.body
            .contains("checkpoint.remote must be the task's repository exactly"),
        "{}",
        r.body
    );
    assert!(show(app, ta, tm, n).await["lastCheckpoint"].is_null());
    let r = report(app, ta, tm, n, cp(REMOTE)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, ta, tm, n, e, "runner stopping").await;
    let r = add_res(app, ta, tm, json!({ "title": "l", "repository": "cosmea" })).await;
    let local = r.json()["task"]["seq"].as_i64().unwrap();
    let e = claim(app, ta, tm, local).await;
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK, "branch": "agent/a", "commit": SHA1_A } });
    let r = report(app, ta, tm, local, body).await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(
        r.body
            .contains("checkpoint.remote goes with a git or fork workspace only"),
        "{}",
        r.body
    );
    // A fork's checkpoint is not a git task's: it hides when the task becomes a git task.
    let fork = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "fork", "repository": REMOTE }),
    )
    .await;
    let e = claim(app, ta, tm, fork).await;
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK, "branch": "agent/a", "commit": SHA1_A } });
    let r = report(app, ta, tm, fork, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, ta, tm, fork, e, "runner stopping").await;
    let r = op(app, ta, tm, fork, "edit", json!({ "workspace": "git" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, fork).await["lastCheckpoint"].is_null());
}

#[tokio::test]
async fn a_fork_checkpoint_is_not_offered_after_the_repository_changed_and_is_again_when_changed_back(
) {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, _] = three(&t).await;
    let (app, ta) = (&t.app, &alice.1);
    let tm = "fkrp";
    const OTHER: &str = "https://git.example.com/org/other.git";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "fork", "repository": REMOTE, "baseRef": "main" }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK, "branch": "agent/a", "commit": SHA1_A } });
    let r = report(app, ta, tm, n, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Held by the issuer's own runner: the repository cannot change.
    let r = op(app, ta, tm, n, "edit", json!({ "repository": OTHER })).await;
    assert_eq!(r.status, 403, "{}", r.body);
    release(app, ta, tm, n, e, "runner stopping").await;
    // Another base ref keeps it; another repository hides it.
    let r = op(app, ta, tm, n, "edit", json!({ "baseRef": "dev" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
    let r = op(app, ta, tm, n, "edit", json!({ "repository": OTHER })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, n).await["lastCheckpoint"].is_null());
    // The same attempt remotes, made from the other repository: that one shows there only.
    let e = claim(app, ta, tm, n).await;
    let body = json!({ "leaseEpoch": e, "checkpoint": { "remote": FORK, "branch": "agent/b", "commit": SHA1_B } });
    let r = report(app, ta, tm, n, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, ta, tm, n, e, "runner stopping").await;
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_B
    );
    let r = op(app, ta, tm, n, "edit", json!({ "repository": REMOTE })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
}

#[tokio::test]
async fn another_accounts_runner_is_refused_a_fork_task_of_every_capability() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_fork", "", |_| {}).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    // Bob's runner takes everything a runner may take from other accounts.
    let presence = json!({
        "products": ["claude"], "types": ["implement"], "poolMin": 0, "poolMax": 4,
        "clientVersion": "0.1.0", "isolation": "container",
        "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true },
    });
    let r = call(app, tb, "PUT", "/v1/runner/presence", Some(presence)).await;
    assert!(r.status.is_success(), "{}", r.body);
    let tm = "fkof";
    let mut forks = Vec::new();
    for cap in ["read", "code", "secrets"] {
        let n = add(
            app,
            ta,
            tm,
            json!({ "title": cap, "workspace": "fork", "repository": REMOTE, "scope": "any",
                    "capability": cap, "priority": 3 }),
        )
        .await;
        let r = op(app, tb, tm, n, "claim", json!({})).await;
        assert_eq!(st(&r), (403, "not_in_scope".into()), "{cap}: {}", r.body);
        assert!(
            r.body.contains(barycenter::board_meta::FORK_OWN_ONLY),
            "{cap}: {}",
            r.body
        );
        forks.push(n);
    }
    // claim-next never offers one; it passes over them to a task Bob may take.
    let next = format!("/v1/teams/{tm}/tasks/claim-next");
    let r = call(app, tb, "POST", &next, Some(json!({}))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"].is_null(), "{}", r.body);
    let git = add(
        app,
        ta,
        tm,
        json!({ "title": "g", "workspace": "git", "repository": REMOTE, "scope": "any",
                "capability": "read" }),
    )
    .await;
    let r = call(app, tb, "POST", &next, Some(json!({}))).await;
    assert_eq!(r.json()["task"]["seq"], git, "{}", r.body);
    // The issuer's own runner takes them, by number and by claim-next.
    claim(app, ta, tm, forks[2]).await;
    let r = call(app, ta, "POST", &next, Some(json!({}))).await;
    assert_eq!(r.json()["task"]["seq"], forks[0], "{}", r.body);
}

#[tokio::test]
async fn a_fork_result_carries_its_remote_and_other_kinds_refuse_one() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, _, carol] = three(&t).await;
    let (app, ta, tc) = (&t.app, &alice.1, &carol.1);
    let tm = "fkrs";
    let result = |e: i64, remote: Option<&str>| {
        let mut r = json!({ "summary": "did it", "branch": "agent/a", "commit": SHA1_A });
        if let Some(x) = remote {
            r["remote"] = json!(x);
        }
        json!({ "leaseEpoch": e, "result": r })
    };
    // Other kinds: one fixed sentence, for submit and done, over HTTP and MCP.
    for (ws, repo) in [
        (Some("git"), Some(REMOTE)),
        (Some("local"), Some("cosmea")),
        (None, Some("cosmea")),
        (Some("none"), None),
    ] {
        let mut body = json!({ "title": "x", "review": true });
        if let Some(w) = ws {
            body["workspace"] = json!(w);
        }
        if let Some(r) = repo {
            body["repository"] = json!(r);
        }
        let n = add(app, ta, tm, body).await;
        let e = claim(app, ta, tm, n).await;
        for name in ["submit", "done"] {
            let r = op(app, ta, tm, n, name, result(e, Some(FORK))).await;
            assert_eq!(r.status, 422, "{ws:?} {name}: {}", r.body);
            assert!(
                r.body
                    .contains("result.remote goes with a fork workspace only"),
                "{ws:?} {name}: {}",
                r.body
            );
        }
        let mut args = result(e, Some(FORK));
        args["team"] = json!(tm);
        args["seq"] = json!(n);
        let res = tool(app, ta, "task_submit", args).await;
        assert_eq!(res["isError"], true, "{res}");
        assert_eq!(show(app, ta, tm, n).await["state"], "claimed");
        // Without a remote the answer is as before: no such key.
        let r = op(app, ta, tm, n, "submit", result(e, None)).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.json()["task"]["result"].get("remote").is_none());
    }
    // A fork task: checked like `repository`.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "fork", "repository": REMOTE, "review": true,
                "decider": "any_lead" }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let long = format!("https://git.example.com/{}", "a".repeat(500));
    for bad in [
        concat!("https://bob:", "hunter2", "@git.example.com/r.git"),
        concat!("https://git.example.com/r.git?private", "_token=abc"),
        "has space",
        "",
        long.as_str(),
        "--upload-pack=x",
        "/srv/x",
    ] {
        for name in ["submit", "done"] {
            let r = op(app, ta, tm, n, name, result(e, Some(bad))).await;
            assert_eq!(r.status, 422, "{name} {bad}: {}", r.body);
            assert!(r.body.contains("result.remote"), "{name} {bad}: {}", r.body);
        }
    }
    let r = op(app, ta, tm, n, "submit", result(e, Some(FORK))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The answer, the task, the list and the MCP tool all show it beside branch and commit.
    let r = r.json()["task"]["result"].clone();
    assert_eq!(
        (&r["remote"], &r["branch"], &r["commit"]),
        (&json!(FORK), &json!("agent/a"), &json!(SHA1_A))
    );
    assert_eq!(show(app, tc, tm, n).await["result"], r);
    let path = format!("/v1/teams/{tm}/tasks?all=true");
    let list = call(app, ta, "GET", &path, None).await.json();
    let of = |v: &Value| {
        let tasks = v["tasks"].as_array().unwrap();
        tasks.iter().find(|x| x["seq"] == n).unwrap().clone()
    };
    assert_eq!(of(&list)["result"]["remote"], FORK);
    let res = tool(app, ta, "task_show", json!({ "team": tm, "seq": n })).await;
    assert!(res.to_string().contains(FORK), "{res}");
    // A second result replaces it, and one without a remote leaves none behind.
    let r = op(app, tc, tm, n, "reject", json!({ "reason": "again" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["result"]["remote"], FORK);
    // Edited to a git task it says nothing of a remote; as a fork task again it does.
    let r = op(app, ta, tm, n, "edit", json!({ "workspace": "git" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = show(app, ta, tm, n).await;
    assert_eq!(v["result"]["branch"], "agent/a");
    assert!(v["result"].get("remote").is_none(), "{v}");
    let list = call(app, ta, "GET", &path, None).await.json();
    assert!(of(&list)["result"].get("remote").is_none());
    let r = op(app, ta, tm, n, "edit", json!({ "workspace": "fork" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["result"]["remote"], FORK);
    let e = claim(app, ta, tm, n).await;
    let r = op(app, ta, tm, n, "submit", result(e, None)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, n).await["result"].get("remote").is_none());
    // done takes one too, through the MCP tool.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "d", "workspace": "fork", "repository": REMOTE }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let mut args = result(e, Some(FORK_2));
    args["team"] = json!(tm);
    args["seq"] = json!(n);
    let res = tool(app, ta, "task_done", args).await;
    assert_ne!(res["isError"], true, "{res}");
    let v = show(app, ta, tm, n).await;
    assert_eq!(
        (&v["state"], &v["result"]["remote"]),
        (&json!("done"), &json!(FORK_2))
    );
}

// ── 8. More cases ──────────────────────────────────────────────────────

/// Values a runner's git on another computer would run or read.
const UNSAFE_REMOTES: [&str; 12] = [
    "--upload-pack=touch",
    "-c",
    "ext::/tmp/evil",
    "fd::3",
    "file:///etc",
    "/etc/passwd",
    "../../other",
    "ssh://-oProxyCommand=x/repo",
    "git@-x:org/r.git",
    "git://git.example.com/org/repo.git",
    "http://git.example.com/org/repo.git",
    "cosmea",
];

#[tokio::test]
async fn a_git_workspace_takes_only_remotes_git_cannot_turn_into_commands() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "gitrm";
    for bad in UNSAFE_REMOTES {
        let r = add_res(
            app,
            ta,
            tm,
            json!({ "title": "x", "workspace": "git", "repository": bad }),
        )
        .await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
        let res = tool(
            app,
            ta,
            "task_add",
            json!({ "team": tm, "title": "x", "workspace": "git", "repository": bad }),
        )
        .await;
        assert_eq!(res["isError"], true, "{bad}: {res}");
    }
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.task_meta WHERE team = 'gitrm'"
        )
        .await,
        0
    );
    // A local workspace keeps its lenient name (matched against the runner's settings only).
    let local = add(app, ta, tm, json!({ "title": "l", "repository": "cosmea" })).await;
    // Switching it to git is checked with the stored repository.
    let r = op(app, ta, tm, local, "edit", json!({ "workspace": "git" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
    let r = op(
        app,
        ta,
        tm,
        local,
        "edit",
        json!({ "workspace": "git", "repository": "ext::sh" }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    let r = op(
        app,
        ta,
        tm,
        local,
        "edit",
        json!({ "workspace": "git", "repository": REMOTE }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Editing the repository of a git task: the strict rule.
    for bad in UNSAFE_REMOTES {
        let r = op(app, ta, tm, local, "edit", json!({ "repository": bad })).await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    assert_eq!(show(app, ta, tm, local).await["repository"], REMOTE);
    // A checkpoint remote: the same rule.
    let e = claim(app, tb, tm, local).await;
    for bad in UNSAFE_REMOTES {
        let r = report(
            app,
            tb,
            tm,
            local,
            json!({ "leaseEpoch": e, "checkpoint": { "remote": bad, "branch": "agent/x", "commit": SHA1_A } }),
        )
        .await;
        assert_eq!(r.status, 422, "{bad}: {}", r.body);
    }
    assert!(show(app, ta, tm, local).await["lastCheckpoint"].is_null());
}

#[tokio::test]
async fn a_checkpoint_remote_must_be_the_tasks_own_repository() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "cprm";
    let git = add(
        app,
        ta,
        tm,
        json!({ "title": "g", "workspace": "git", "repository": REMOTE }),
    )
    .await;
    let e = claim(app, tb, tm, git).await;
    let cp = |remote: Option<&str>| match remote {
        Some(r) => {
            json!({ "leaseEpoch": e, "checkpoint": { "remote": r, "branch": "agent/x", "commit": SHA1_A } })
        }
        None => json!({ "leaseEpoch": e, "checkpoint": { "branch": "agent/x", "commit": SHA1_A } }),
    };
    // Another (well-formed) remote: refused, over HTTP and MCP.
    let r = report(app, tb, tm, git, cp(Some("https://evil.example/x.git"))).await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(r.body.contains("repository"), "{}", r.body);
    let res = tool(
        app,
        tb,
        "attempt_report",
        json!({ "team": tm, "seq": git, "leaseEpoch": e,
                "checkpoint": { "remote": "git@evil.example:x.git", "branch": "agent/x", "commit": SHA1_A } }),
    )
    .await;
    assert_eq!(res["isError"], true, "{res}");
    assert!(show(app, ta, tm, git).await["lastCheckpoint"].is_null());
    // Its own repository, or none: accepted.
    let r = report(app, tb, tm, git, cp(Some(REMOTE))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, git).await["lastCheckpoint"]["remote"],
        REMOTE
    );
    let r = report(app, tb, tm, git, cp(None)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A local task: no remote at all.
    let local = add(app, ta, tm, json!({ "title": "l", "repository": "cosmea" })).await;
    let e = claim(app, tb, tm, local).await;
    let r = report(
        app,
        tb,
        tm,
        local,
        json!({ "leaseEpoch": e, "checkpoint": { "remote": REMOTE, "branch": "agent/x", "commit": SHA1_A } }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    let r = report(
        app,
        tb,
        tm,
        local,
        json!({ "leaseEpoch": e, "checkpoint": { "branch": "agent/x", "commit": SHA1_A } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, local).await["lastCheckpoint"]["remote"].is_null());
}

#[tokio::test]
async fn workspace_fields_are_frozen_while_held_and_an_edit_hides_old_checkpoints() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "frz";
    const OTHER: &str = "https://git.example.com/org/other.git";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "f", "workspace": "git", "repository": REMOTE, "baseRef": "main",
                "budget": { "maxTokens": 1000 } }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    // Held: workspace, repository and baseRef are refused (409); the budget is not.
    for body in [
        json!({ "repository": OTHER }),
        json!({ "baseRef": "dev" }),
        json!({ "workspace": "local" }),
        json!({ "title": "t", "baseRef": "dev" }),
    ] {
        let r = op(app, ta, tm, n, "edit", body.clone()).await;
        let (code, err) = st(&r);
        assert_eq!(
            (code, err.as_str()),
            (409, "conflict"),
            "{body}: {}",
            r.body
        );
        assert!(r.body.contains("release"), "{}", r.body);
    }
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "budget": { "maxTokens": 10 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = show(app, ta, tm, n).await;
    assert_eq!(
        (v["repository"].as_str(), v["baseRef"].as_str()),
        (Some(REMOTE), Some("main"))
    );
    // Blocked counts as held too.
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
    let r = op(app, ta, tm, n, "edit", json!({ "baseRef": "dev" })).await;
    assert_eq!(r.status, 409, "{}", r.body);
    let r = op(app, tb, tm, n, "unblock", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Two checkpoints: one on the repository, one without a remote.
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "checkpoint": { "remote": REMOTE, "branch": "agent/a", "commit": SHA1_A } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, tb, tm, n, e, "runner stopping").await;
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
    // Open: a baseRef edit keeps a checkpoint whose remote is still the repository.
    let r = op(app, ta, tm, n, "edit", json!({ "baseRef": "dev" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
    // A checkpoint without a remote, then the repository changes: neither is shown.
    let e2 = claim(app, tb, tm, n).await;
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e2, "checkpoint": { "branch": "agent/b", "commit": SHA1_B } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    release(app, tb, tm, n, e2, "runner stopping").await;
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_B
    );
    let r = op(app, ta, tm, n, "edit", json!({ "repository": OTHER })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(show(app, ta, tm, n).await["lastCheckpoint"].is_null());
    // Back to the old repository: its own checkpoint shows again, the remote-less one not.
    let r = op(app, ta, tm, n, "edit", json!({ "repository": REMOTE })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["lastCheckpoint"]["commit"],
        SHA1_A
    );
    // The edit's change row names the fields, never their values.
    let rows: Vec<Value> = sqlx::query_scalar(&t.db.s(
        "SELECT payload FROM @@.change_log WHERE team = $1 AND task_seq = $2 AND kind = 'task.edit' ORDER BY id",
    ))
    .bind(tm)
    .bind(n)
    .fetch_all(&t.db.pool)
    .await
    .unwrap();
    let fields: Vec<Value> = rows.iter().map(|p| p["fields"].clone()).collect();
    assert_eq!(
        fields,
        vec![
            json!(["budget"]),
            json!(["baseRef"]),
            json!(["repository"]),
            json!(["repository"])
        ],
        "{rows:?}"
    );
    assert!(rows.iter().all(|p| !p.to_string().contains("example.com")));
}

#[tokio::test]
async fn oversized_usage_and_bad_reports_are_refused_over_http_and_mcp() {
    let Some(url) = pg_url() else { return };
    let t = setup_f(&url).await;
    let [alice, bob, _] = three(&t).await;
    let (app, ta, tb) = (&t.app, &alice.1, &bob.1);
    let tm = "big";
    let n = add(app, ta, tm, json!({ "title": "u", "repository": "cosmea" })).await;
    let e = claim(app, tb, tm, n).await;
    // 32 models of 4-byte names: a 422, never the column's 500.
    let models: Vec<Value> = (0..32)
        .map(|i| json!({ "model": format!("{}{i:02}", "\u{20000}".repeat(126)), "tokens": { "input": 1 } }))
        .collect();
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "usage": { "models": models } }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    let models: Vec<Value> = (0..32)
        .map(
            |i| json!({ "model": format!("{}{i:02}", "\"".repeat(126)), "tokens": { "input": 1 } }),
        )
        .collect();
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "usage": { "models": models } }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    // MCP attempt_report refuses what HTTP refuses.
    for args in [
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "checkpoint": { "branch": "main", "commit": SHA1_A } }),
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "checkpoint": { "branch": "agent/-x", "commit": SHA1_A } }),
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "checkpoint": { "branch": "agent/x", "commit": "abc" } }),
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "usage": { "requests": -1 } }),
    ] {
        let res = tool(app, tb, "attempt_report", args.clone()).await;
        assert_eq!(res["isError"], true, "{args}: {res}");
    }
    // A checkpoint location on an ended attempt: refused over HTTP and MCP.
    release(app, tb, tm, n, e, "runner stopping").await;
    let r = report(
        app,
        tb,
        tm,
        n,
        json!({ "leaseEpoch": e, "checkpoint": { "branch": "agent/z", "commit": SHA1_B } }),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    let res = tool(
        app,
        tb,
        "attempt_report",
        json!({ "team": tm, "seq": n, "leaseEpoch": e, "checkpoint": { "branch": "agent/z", "commit": SHA1_B } }),
    )
    .await;
    assert_eq!(res["isError"], true, "{res}");
    assert!(show(app, ta, tm, n).await["lastCheckpoint"].is_null());
    // MCP task_add refuses a sub-micro-dollar budget and a HEAD base ref.
    for args in [
        json!({ "team": tm, "title": "m", "budget": { "maxCostUsd": 0.0000005 } }),
        json!({ "team": tm, "title": "m", "budget": { "maxCostUsd": 0.0000015 } }),
        json!({ "team": tm, "title": "m", "repository": "cosmea", "baseRef": "HEAD" }),
        json!({ "team": tm, "title": "m", "repository": "cosmea", "baseRef": "$(id)" }),
    ] {
        let res = tool(app, ta, "task_add", args.clone()).await;
        assert_eq!(res["isError"], true, "{args}: {res}");
    }
}
