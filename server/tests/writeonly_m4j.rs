//! Stage M4j step S-W1 against a real PostgreSQL and a temporary artifact folder: another
//! account's `code` task goes only with a `bundle` workspace and only to a runner that declares
//! a container or write-only mode; another account's runner claims a bundle task only once its
//! base is stored; the result of such an attempt is the stored result artifact of that very
//! attempt. Alice (A) issues, Bob (B) runs write-only, Carol (C) runs in a container. Plain
//! `setup` (the server's real defaults). Skipped without `BBARIT_TEST_PG_URL` (a failure with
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
    tb: String,
    tc: String,
}

/// Bob's runner: other accounts' read and code tasks, write-only, no container.
fn write_only() -> Value {
    json!({ "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true } })
}

fn container() -> Value {
    json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" })
}

async fn fx(url: &str) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4j-art-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "m4j", &extra, |_| {}).await;
    if let Some(a) = &t.cfg.artifacts {
        barycenter::artifacts::init(a).unwrap();
    }
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let carol = account(&t.db, "carol", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let (rb, tb) = runner(&t.db, &bob, "desktop").await;
    let (_, tc) = runner(&t.db, &carol, "tablet").await;
    let r = present(&t.app, &tb, write_only()).await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = present(&t.app, &tc, container()).await;
    assert!(r.status.is_success(), "{}", r.body);
    F {
        t,
        _dir: dir,
        alice,
        bob,
        rb,
        ta,
        tb,
        tc,
    }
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

/// A code task anyone may run with a bundle workspace and a review, issued by `tok`.
async fn bundle_task(app: &Router, tok: &str, team: &str) -> i64 {
    add(
        app,
        tok,
        team,
        json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true }),
    )
    .await
}

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
}

async fn next(app: &Router, tok: &str, team: &str) -> Res {
    let path = format!("/v1/teams/{team}/tasks/claim-next");
    call(app, tok, "POST", &path, Some(json!({}))).await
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

fn code(r: &Res) -> (u16, String) {
    let e = r.json()["error"].as_str().unwrap_or("").to_string();
    (r.status.as_u16(), e)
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

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An artifact upload: (status, error code, body).
async fn upload(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    data: &[u8],
) -> (u16, String, Value) {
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
    (status, v["error"].as_str().unwrap_or("").to_string(), v)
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
    let (status, _, v) = upload(app, tok, team, seq, kind, epoch, data).await;
    assert_eq!(status, 201, "{v}");
    v["artifact"]["id"].as_str().unwrap().to_string()
}

/// The `write_only` marks of the task's attempts, oldest first.
async fn write_only_marks(db: &Db, team: &str, seq: i64) -> Vec<bool> {
    sqlx::query_scalar(&db.s(
        "SELECT x.write_only FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid
         WHERE m.team = $1 AND m.seq = $2 ORDER BY x.id",
    ))
    .bind(team)
    .bind(seq)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

// ── 1. Which foreign code tasks may go, on every claim path ──────────────

#[tokio::test]
async fn foreign_code_with_git_or_local_workspace_is_refused_on_every_claim_path() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "ws");
    let local = add(app, ta, tm, json!({ "title": "local", "scope": "any" })).await;
    let named = add(
        app,
        ta,
        tm,
        json!({ "title": "named local", "scope": "any", "workspace": "local" }),
    )
    .await;
    let git = add(
        app,
        ta,
        tm,
        json!({ "title": "git", "scope": "any", "workspace": "git", "repository": "https://git.example.com/core.git" }),
    )
    .await;
    // Neither write-only (B) nor a container (C) opens them.
    for tok in [tb, tc] {
        for n in [local, named, git] {
            let r = op(app, tok, tm, n, "claim", json!({})).await;
            assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
            assert!(r.body.contains("workspace bundle"), "{}", r.body);
            let r = mcp(app, tok, "task_claim", json!({ "team": tm, "seq": n })).await;
            assert_eq!(r["structuredContent"]["error"], "not_in_scope", "{r}");
        }
        let r = next(app, tok, tm).await;
        assert!(r.json()["task"].is_null(), "{}", r.body);
    }
    // The issuer's own runner still takes them.
    for n in [local, named, git] {
        let r = op(app, ta, tm, n, "claim", json!({})).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.json().get("writeOnly").is_none(), "{}", r.body);
    }
}

#[tokio::test]
async fn write_only_needs_the_code_class_and_old_clients_stay_own_only() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "decl");
    for accepts in [
        json!({ "scope": "any", "classes": ["read"], "writeOnly": true }),
        json!({ "scope": "any", "writeOnly": true }),
    ] {
        let r = present(app, tb, json!({ "accepts": accepts })).await;
        assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
        assert!(r.body.contains("accepts.writeOnly"), "{}", r.body);
    }
    // The runner list shows the declaration.
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    let bob = r.json()["runners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["uid"] == f.rb.to_string())
        .unwrap()
        .clone();
    assert_eq!(bob["accepts"]["writeOnly"], true, "{bob}");
    // An old client sends no accepts at all: own-only, even for a ready bundle task.
    let n = bundle_task(app, ta, tm).await;
    stored(app, ta, tm, n, "base", None, b"base").await;
    let r = present(app, tb, json!({})).await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
}

#[tokio::test]
async fn secrets_never_goes_to_another_account_even_as_a_write_only_bundle() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "sec");
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "keys", "scope": "any", "capability": "secrets", "workspace": "bundle" }),
    )
    .await;
    stored(app, ta, tm, n, "base", None, b"base").await;
    for tok in [tb, tc] {
        let r = op(app, tok, tm, n, "claim", json!({})).await;
        assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
        assert!(r.body.contains("secrets"), "{}", r.body);
        assert!(next(app, tok, tm).await.json()["task"].is_null());
        let r = mcp(app, tok, "task_claim", json!({ "team": tm, "seq": n })).await;
        assert_eq!(r["structuredContent"]["error"], "not_in_scope", "{r}");
    }
}

// ── 2. The base must exist ───────────────────────────────────────────────

#[tokio::test]
async fn a_bundle_task_goes_to_another_account_only_once_its_base_is_stored() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "base");
    let n = bundle_task(app, ta, tm).await;
    assert_eq!(show(app, tb, tm, n).await["baseReady"], false);
    // No base: the direct claim says so, claim-next and MCP skip or refuse it.
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "base_missing".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    assert!(next(app, tc, tm).await.json()["task"].is_null());
    let r = mcp(app, tb, "task_claim", json!({ "team": tm, "seq": n })).await;
    assert_eq!(r["structuredContent"]["error"], "base_missing", "{r}");
    // Other tasks keep their view: no baseReady on a task that is not a bundle.
    let plain = add(app, ta, tm, json!({ "title": "plain" })).await;
    assert!(show(app, ta, tm, plain).await.get("baseReady").is_none());
    // A base still being uploaded (its row is `writing`) does not count as ready.
    sqlx::query(&db.s(
        "INSERT INTO @@.artifacts (id, task_uid, team, seq, kind, sha256, size, uploader_runner_uid,
           uploader_account_uid, created_at, state)
         SELECT $1, m.task_uid, m.team, m.seq, 'base', repeat('0', 64), 1, $2, $3, clock_timestamp(), 'writing'
         FROM @@.task_meta m WHERE m.team = $4 AND m.seq = $5",
    ))
    .bind(Uuid::new_v4())
    .bind(f.rb)
    .bind(f.alice.uid)
    .bind(tm)
    .bind(n)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(show(app, tb, tm, n).await["baseReady"], false);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "base_missing".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    sqlx::query(&db.s("DELETE FROM @@.artifacts WHERE state = 'writing'"))
        .execute(&db.pool)
        .await
        .unwrap();
    // The base is stored: B's claim-next takes it, in write-only mode.
    stored(app, ta, tm, n, "base", None, b"the base").await;
    assert_eq!(show(app, tb, tm, n).await["baseReady"], true);
    let r = next(app, tb, tm).await;
    assert_eq!(r.json()["task"]["seq"], n, "{}", r.body);
    assert_eq!(r.json()["writeOnly"], true, "{}", r.body);
    let e = r.json()["leaseEpoch"].clone();
    assert_eq!(write_only_marks(db, tm, n).await, vec![true]);
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A container runner's attempt is not a write-only one.
    let r = op(app, tc, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json().get("writeOnly").is_none(), "{}", r.body);
    assert_eq!(write_only_marks(db, tm, n).await, vec![true, false]);
}

#[tokio::test]
async fn own_bundle_tasks_are_unchanged_without_a_base_and_with_a_branch() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "own");
    let n = bundle_task(app, ta, tm).await;
    let r = op(app, ta, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json().get("writeOnly").is_none(), "{}", r.body);
    let e = r.json()["leaseEpoch"].clone();
    let r = op(
        app,
        ta,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "done", "branch": "agent/x", "commit": "abc1234" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(write_only_marks(db, tm, n).await, vec![false]);
}

// ── 3. The result is tied to the attempt ─────────────────────────────────

#[tokio::test]
async fn a_foreign_bundle_submit_names_the_stored_result_of_that_attempt() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "res");
    let n = bundle_task(app, ta, tm).await;
    let other = bundle_task(app, ta, tm).await;
    let base = stored(app, ta, tm, n, "base", None, b"base n").await;
    stored(app, ta, tm, other, "base", None, b"base other").await;
    // C holds the other task and stores a result for it.
    let r = op(app, tc, tm, other, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let ec = r.json()["leaseEpoch"].as_i64().unwrap();
    let others = stored(app, tc, tm, other, "result", Some(ec), b"c's result").await;
    // B's first attempt stores a result, then lets the task go.
    let e1 = op(app, tb, tm, n, "claim", json!({})).await.json()["leaseEpoch"]
        .as_i64()
        .unwrap();
    let first = stored(app, tb, tm, n, "result", Some(e1), b"first result").await;
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e1 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e2 = r.json()["leaseEpoch"].as_i64().unwrap();
    // An upload with the old epoch is still fenced.
    let (status, err, v) = upload(app, tb, tm, n, "result", Some(e1), b"late").await;
    assert_eq!((status, err.as_str()), (409, "lease_lost"), "{v}");
    let submit = |result: Value| {
        op(
            app,
            tb,
            tm,
            n,
            "submit",
            json!({ "leaseEpoch": e2, "result": result }),
        )
    };
    let refused = [
        json!({ "summary": "no artifact" }),
        json!({ "summary": "s", "artifacts": { "result": "not-an-id" } }),
        json!({ "summary": "s", "artifacts": { "result": Uuid::new_v4().to_string() } }),
        json!({ "summary": "s", "artifacts": { "result": base } }),
        json!({ "summary": "s", "artifacts": { "result": others } }),
        json!({ "summary": "s", "artifacts": { "result": first } }),
    ];
    for result in refused {
        let r = submit(result.clone()).await;
        assert_eq!(
            code(&r),
            (422, "result_artifact".into()),
            "{result}: {}",
            r.body
        );
    }
    let r = op(app, tb, tm, n, "submit", json!({ "leaseEpoch": e2 })).await;
    assert_eq!(code(&r), (422, "result_artifact".into()), "{}", r.body);
    // This attempt's own result, but with a branch or a commit: refused too.
    let mine = stored(app, tb, tm, n, "result", Some(e2), b"second result").await;
    for extra in [
        json!({ "branch": "agent/x" }),
        json!({ "commit": "abc1234" }),
        json!({ "worktree": "/work/x" }),
        json!({ "artifacts": { "result": mine, "log": mine } }),
    ] {
        let mut result = json!({ "summary": "s", "artifacts": { "result": mine } });
        for (k, v) in extra.as_object().unwrap() {
            result[k] = v.clone();
        }
        let r = submit(result.clone()).await;
        assert_eq!(
            code(&r),
            (422, "result_artifact".into()),
            "{result}: {}",
            r.body
        );
    }
    // A result this attempt replaced is refused too (only the stored one counts).
    let newer = stored(app, tb, tm, n, "result", Some(e2), b"third result").await;
    let r = submit(json!({ "summary": "s", "artifacts": { "result": mine } })).await;
    assert_eq!(code(&r), (422, "result_artifact".into()), "{}", r.body);
    let mine = newer;
    // A stale epoch is a lost lease before anything else.
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e1, "result": { "artifacts": { "result": mine } } }),
    )
    .await;
    assert_eq!(code(&r).0, 409, "{}", r.body);
    // The task is still B's after every refusal; the right artifact is accepted.
    let r = submit(json!({ "summary": "done", "artifacts": { "result": mine } })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["to"], "review", "{}", r.body);
    // S-R2 review fix: a bundle task without review is not offered to another account (it
    // would end with `done`, skipping review and landing), and `done` is refused anyway.
    let d = add(
        app,
        ta,
        tm,
        json!({ "title": "no review", "workspace": "bundle", "scope": "any", "capability": "code" }),
    )
    .await;
    stored(app, ta, tm, d, "base", None, b"base d").await;
    let r = op(app, tb, tm, d, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "review_required".into()), "{}", r.body);
    let d = bundle_task(app, ta, tm).await;
    stored(app, ta, tm, d, "base", None, b"base d2").await;
    let e = op(app, tb, tm, d, "claim", json!({})).await.json()["leaseEpoch"].clone();
    let id = stored(app, tb, tm, d, "result", e.as_i64(), b"d result").await;
    let r = op(
        app,
        tb,
        tm,
        d,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "s", "artifacts": { "result": id } } }),
    )
    .await;
    assert_eq!(code(&r), (409, "review_required".into()), "{}", r.body);
}

// ── 4. M4f filters still apply to a write-only claim ─────────────────────

#[tokio::test]
async fn blocks_and_pauses_still_apply_to_a_write_only_claim() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "m4f");
    let n = bundle_task(app, ta, tm).await;
    stored(app, ta, tm, n, "base", None, b"base").await;
    // The issuer blocks B: not offered, on both paths.
    let r = call(
        app,
        ta,
        "POST",
        "/v1/me/blocks",
        Some(json!({ "account": f.bob.uid.to_string() })),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    let r = call(
        app,
        ta,
        "DELETE",
        &format!("/v1/me/blocks/{}", f.bob.uid),
        None,
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    // B's runner is paused: no other account's task until then.
    sqlx::query(&db.s(
        "INSERT INTO @@.failure_counts (kind, subject, counted, foreign_counted, paused_until, paused_at, pause_reason)
         VALUES ('runner', $1, 0, 0, clock_timestamp() + interval '1 hour', clock_timestamp(), 'test')",
    ))
    .bind(f.rb)
    .execute(&db.pool)
    .await
    .unwrap();
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "paused".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    // The pause ends: the task goes to B in write-only mode.
    sqlx::query(&db.s("UPDATE @@.failure_counts SET paused_until = NULL, paused_at = NULL"))
        .execute(&db.pool)
        .await
        .unwrap();
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["writeOnly"], true, "{}", r.body);
    // The write-only worker's account is not the issuer: it never decides on this work, on the
    // plain API or through the MCP endpoint (the issuer exception is the issuer's only).
    for verb in ["approve", "reject"] {
        let r = op(app, tb, tm, n, verb, json!({ "reason": "x" })).await;
        assert_eq!(r.status, 403, "{verb}: {}", r.body);
        assert!(r.body.contains("your own work"), "{verb}: {}", r.body);
        let r = mcp(
            app,
            tb,
            &format!("task_{verb}"),
            json!({ "team": tm, "seq": n, "reason": "x" }),
        )
        .await;
        assert_eq!(r["isError"], true, "{verb}: {r}");
        assert!(r.to_string().contains("your own work"), "{verb}: {r}");
    }
    let _ = &f.alice;
}

// ── 5. Migration v21 → v22 ───────────────────────────────────────────────

#[tokio::test]
async fn a_version_21_database_upgrades_to_22_with_nothing_write_only() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4j_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 21).await.unwrap();
    let bob = account(&mdb, "bob", false).await;
    let (rb, _) = runner(&mdb, &bob, "desktop").await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.runner_presence (runner_uid, products, types, repositories, pool_min, pool_max,
           workers_idle, workers_busy, limited_until, client_version, first_seen_at, last_seen_at,
           serves_changed_at, accepts_scope, accepts_classes, isolation)
         VALUES ($1, '{claude}', '{}', '{}', 0, 2, 0, 0, '{}'::jsonb, '0.1.0', clock_timestamp(),
           clock_timestamp(), clock_timestamp(), 'any', '{code}', 'container')",
    ))
    .bind(rb)
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, written_by, created_at, lease_epoch, workspace, scope, capability)
         VALUES ('u1', 'old', 1, 'implement', 'agent', clock_timestamp(), 1, 'bundle', 'any', 'code')",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_attempts (task_uid, n, account_uid, runner_uid, lease_epoch, task_type, claimed_at,
           last_heartbeat_at, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, is_foreign)
         VALUES ('u1', 1, $1, $2, 1, 'implement', clock_timestamp(), clock_timestamp(), 0, 0, 0, 0, true)",
    ))
    .bind(bob.uid)
    .bind(rb)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![22, 23, 24, 25]
    );
    let (accepts, isolation): (bool, String) =
        sqlx::query_as(&mdb.s(
            "SELECT accepts_write_only, isolation FROM @@.runner_presence WHERE runner_uid = $1",
        ))
        .bind(rb)
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!((accepts, isolation.as_str()), (false, "container"));
    let marks: Vec<bool> = sqlx::query_scalar(&mdb.s("SELECT write_only FROM @@.task_attempts"))
        .fetch_all(&mdb.pool)
        .await
        .unwrap();
    assert_eq!(marks, vec![false]);
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    mdb.pool.close().await;
}
