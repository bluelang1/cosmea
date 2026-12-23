//! Step S-R2 (M4l) against a real PostgreSQL and a temporary artifact folder: the neutral
//! no-changes ending of another account's bundle attempt (part A), allowed paths, the landing
//! record and the approve gate (part B). Alice (A) issues bundle tasks and lands their results
//! on her runners; Bob (B) works on them write-only; Carol (C) is a third member (a container
//! runner). Plain `setup_with` (the server's real defaults, the automatic pause off). Skipped
//! without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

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

#[allow(dead_code)]
struct F {
    t: T,
    _dir: TmpDir,
    alice: barycenter::accounts::Account,
    bob: barycenter::accounts::Account,
    carol: barycenter::accounts::Account,
    rb: Uuid,
    ta: String,
    ta2: String,
    tb: String,
    tc: String,
}

async fn fx(url: &str) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4l-land-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "m4lland", &extra, |c| {
        c.pause.failures = 0;
    })
    .await;
    if let Some(a) = &t.cfg.artifacts {
        barycenter::artifacts::init(a).unwrap();
    }
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let carol = account(&t.db, "carol", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let (_, ta2) = runner(&t.db, &alice, "lander").await;
    let (rb, tb) = runner(&t.db, &bob, "desktop").await;
    let (_, tc) = runner(&t.db, &carol, "tablet").await;
    let wo =
        json!({ "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true } });
    let r = present(&t.app, &tb, wo).await;
    assert!(r.status.is_success(), "{}", r.body);
    let ct = json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" });
    let r = present(&t.app, &tc, ct).await;
    assert!(r.status.is_success(), "{}", r.body);
    F {
        t,
        _dir: dir,
        alice,
        bob,
        carol,
        rb,
        ta,
        ta2,
        tb,
        tc,
    }
}

/// A browser session's headers (cookie, origin, CSRF).
fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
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

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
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

fn code(r: &Res) -> (u16, String) {
    let e = r.json()["error"].as_str().unwrap_or("").to_string();
    (r.status.as_u16(), e)
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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
    assert_eq!(status, 201, "{v}");
    v["artifact"]["id"].as_str().unwrap().to_string()
}

/// A bundle code task of Alice's (with a review) and its base stored; returns its number.
async fn bundle(f: &F, tm: &str) -> i64 {
    let n = add(
        &f.t.app,
        &f.ta,
        tm,
        json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true }),
    )
    .await;
    stored(
        &f.t.app,
        &f.ta,
        tm,
        n,
        "base",
        None,
        format!("base {n}").as_bytes(),
    )
    .await;
    n
}

/// `tok` claims #n; returns the lease epoch.
async fn claim(app: &Router, tok: &str, tm: &str, n: i64) -> i64 {
    let r = op(app, tok, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

fn no_changes(epoch: i64) -> Value {
    json!({ "leaseEpoch": epoch, "result": { "summary": "nothing needed changing: already done", "noChanges": true } })
}

/// The `no_changes` marks of the task's attempts, oldest first.
async fn no_changes_marks(db: &Db, team: &str, seq: i64) -> Vec<bool> {
    sqlx::query_scalar(&db.s(
        "SELECT x.no_changes FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid
         WHERE m.team = $1 AND m.seq = $2 ORDER BY x.id",
    ))
    .bind(team)
    .bind(seq)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

/// Gravity event kinds about `account`, oldest first.
async fn gravity_kinds(db: &Db, account: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        &db.s("SELECT kind FROM @@.gravity_events WHERE account_uid = $1 ORDER BY id"),
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

/// The foreign pause streak and counted failures of a subject (0 when no row).
async fn streak(db: &Db, subject: Uuid) -> (i64, i64) {
    sqlx::query_as(&db.s(
        "SELECT coalesce(max(foreign_streak), 0)::bigint, coalesce(sum(counted + foreign_counted), 0)::bigint
         FROM @@.failure_counts WHERE subject = $1",
    ))
    .bind(subject)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn set_streak(db: &Db, kind: &str, subject: Uuid, n: i64) {
    sqlx::query(&db.s(
        "INSERT INTO @@.failure_counts (kind, subject, foreign_streak) VALUES ($1, $2, $3)
         ON CONFLICT (kind, subject) DO UPDATE SET foreign_streak = $3",
    ))
    .bind(kind)
    .bind(subject)
    .bind(n)
    .execute(&db.pool)
    .await
    .unwrap();
}

// ── A. The no-changes ending ─────────────────────────────────────────────

#[tokio::test]
async fn a_no_changes_answer_goes_to_review_and_is_not_counted() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tb, tm) = (&f.t.app, &f.t.db, &f.tb, "nochange");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    set_streak(db, "runner", f.rb, 2).await;
    set_streak(db, "account", f.bob.uid, 2).await;
    let r = op(app, tb, tm, n, "submit", no_changes(e)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["to"], "review");
    let t = show(app, &f.ta, tm, n).await;
    assert_eq!(t["state"], "review");
    assert_eq!(t["noChanges"], true);
    assert_eq!(
        t["result"]["summary"], "nothing needed changing: already done",
        "{t}"
    );
    assert_eq!(no_changes_marks(db, tm, n).await, vec![true]);
    // Not counted, and the pause streak is untouched (neither raised nor ended).
    assert_eq!(streak(db, f.rb).await, (2, 0));
    assert_eq!(streak(db, f.bob.uid).await, (2, 0));
    assert!(gravity_kinds(db, f.bob.uid).await.is_empty());
    // A plain submit still ends the streak (unchanged behaviour), for comparison.
    let n2 = bundle(&f, tm).await;
    let e2 = claim(app, tb, tm, n2).await;
    let res = stored(app, tb, tm, n2, "result", Some(e2), b"result two").await;
    let r = op(
        app,
        tb,
        tm,
        n2,
        "submit",
        json!({ "leaseEpoch": e2, "result": { "summary": "done", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(streak(db, f.rb).await, (0, 0));
    assert!(show(app, &f.ta, tm, n2).await.get("noChanges").is_none());
}

#[tokio::test]
async fn a_no_changes_answer_carries_nothing_to_land_and_needs_a_summary() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, tb, tm) = (&f.t.app, &f.tb, "ncshape");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let res = stored(app, tb, tm, n, "result", Some(e), b"some result").await;
    for result in [
        json!({ "summary": "x", "noChanges": true, "artifacts": { "result": res } }),
        json!({ "summary": "x", "noChanges": true, "branch": "agent/x" }),
        json!({ "summary": "x", "noChanges": true, "commit": "abc123" }),
        json!({ "noChanges": true }),
        json!({ "summary": "  ", "noChanges": true }),
    ] {
        let r = op(
            app,
            tb,
            tm,
            n,
            "submit",
            json!({ "leaseEpoch": e, "result": result }),
        )
        .await;
        assert_eq!(
            code(&r),
            (422, "result_artifact".into()),
            "{result}: {}",
            r.body
        );
    }
    // Only with submit.
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "x", "noChanges": true } }),
    )
    .await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    // The lease check still runs first.
    let r = op(app, tb, tm, n, "submit", no_changes(e + 7)).await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    // `noChanges: false` is the plain submit.
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "done", "noChanges": false, "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(no_changes_marks(&f.t.db, tm, n).await, vec![false]);
}

#[tokio::test]
async fn own_and_non_bundle_tasks_do_not_take_no_changes() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "ncown");
    // Alice's own bundle task on her own runner: refused, and her plain submit is unchanged.
    let n = bundle(&f, tm).await;
    let e = claim(app, ta, tm, n).await;
    let r = op(app, ta, tm, n, "submit", no_changes(e)).await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    let r = op(
        app,
        ta,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "own", "branch": "agent/own" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Another account's read task with a local workspace: refused.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "read it", "scope": "any", "capability": "read", "review": true }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let r = op(app, tb, tm, n, "submit", no_changes(e)).await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
}

#[tokio::test]
async fn a_rejected_no_changes_answer_is_an_ordinary_rejection() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "ncrej");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    assert_eq!(
        op(app, tb, tm, n, "submit", no_changes(e)).await.status,
        200
    );
    let r = op(
        app,
        ta,
        tm,
        n,
        "reject",
        json!({ "reason": "it did need a change" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(gravity_kinds(db, f.bob.uid).await, vec!["work_rejected"]);
    // It can be taken again; an approved no-changes answer is approved work.
    let e = claim(app, tb, tm, n).await;
    assert_eq!(
        op(app, tb, tm, n, "submit", no_changes(e)).await.status,
        200
    );
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        gravity_kinds(db, f.bob.uid).await,
        vec!["work_rejected", "work_approved"]
    );
    assert_eq!(no_changes_marks(db, tm, n).await, vec![true, true]);
}

// ── B1. Allowed paths ────────────────────────────────────────────────────

#[tokio::test]
async fn allowed_paths_are_checked_and_only_the_issuer_widens_them() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tc, tm) = (&f.t.app, &f.ta, &f.tb, &f.tc, "paths");
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/tasks"),
        Some(json!({ "title": "x", "allowedPaths": ["../etc"] })),
    )
    .await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    let carol = f.carol.uid;
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "p", "workspace": "bundle", "scope": "any", "capability": "code",
                "review": true, "allowedPaths": ["src/**", "docs/"], "decider": format!("lead:{carol}") }),
    )
    .await;
    assert_eq!(
        show(app, ta, tm, n).await["allowedPaths"],
        json!(["src/**", "docs/"])
    );
    let edit = |p: Value| json!({ "allowedPaths": p });
    // The decider (Carol) may narrow but not widen or clear.
    let r = op(app, tc, tm, n, "edit", edit(json!(["src/**", "web/"]))).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = op(app, tc, tm, n, "edit", edit(json!([]))).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = op(app, tc, tm, n, "edit", edit(json!(["src/**"]))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The issuer widens.
    let r = op(app, ta, tm, n, "edit", edit(json!(["src/**", "web/"]))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        show(app, ta, tm, n).await["allowedPaths"],
        json!(["src/**", "web/"])
    );
    // Frozen while held.
    stored(app, ta, tm, n, "base", None, b"base").await;
    claim(app, tb, tm, n).await;
    let r = op(app, ta, tm, n, "edit", edit(json!(["src/**"]))).await;
    assert_eq!(r.status, 409, "{}", r.body);
    // Bob, who holds it, cannot change them either.
    let r = op(app, tb, tm, n, "edit", edit(json!(["src/**"]))).await;
    assert_eq!(r.status, 403, "{}", r.body);
}

// ── B2/B3. The landing record and the approve gate ───────────────────────

fn landing_path(tm: &str, n: i64) -> String {
    format!("/v1/teams/{tm}/tasks/{n}/landing")
}

/// Bob claims #n, uploads a result and submits it; returns (result id, its sha256).
async fn submitted(f: &F, tm: &str, n: i64, data: &[u8]) -> (String, String) {
    let app = &f.t.app;
    let e = claim(app, &f.tb, tm, n).await;
    let id = stored(app, &f.tb, tm, n, "result", Some(e), data).await;
    let r = op(
        app,
        &f.tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "work", "artifacts": { "result": id } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    (id, sha(data))
}

fn rec(id: &str, sha: &str, state: &str) -> Value {
    json!({ "resultArtifact": id, "sha256": sha, "state": state, "marks": [], "outsideAllowed": [],
            "review": { "verdict": "pass", "findings": [] }, "branch": "agent/x-1-ab", "commit": "abcdef1" })
}

async fn land(app: &Router, tok: &str, tm: &str, n: i64, body: Value) -> Res {
    call(app, tok, "POST", &landing_path(tm, n), Some(body)).await
}

async fn change_kinds(db: &Db, tm: &str, n: i64) -> Vec<(String, Value)> {
    sqlx::query_as(&db.s(
        "SELECT kind, payload FROM @@.change_log WHERE team = $1 AND task_seq = $2 AND kind LIKE 'landing.%' ORDER BY id",
    ))
    .bind(tm)
    .bind(n)
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn only_the_issuers_runner_posts_and_only_for_the_result_in_review() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "landwho");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let cp = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp").await;
    let res = stored(app, tb, tm, n, "result", Some(e), b"r1").await;
    // Not in review yet.
    let r = land(app, ta, tm, n, rec(&res, &sha(b"r1"), "landed")).await;
    assert_eq!(code(&r), (422, "landing_artifact".into()), "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "w", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The executor's runner, a third account's runner, a person's session: refused.
    for tok in [tb, tc] {
        let r = land(app, tok, tm, n, rec(&res, &sha(b"r1"), "landed")).await;
        assert_eq!(r.status, 403, "{}", r.body);
    }
    let cookie = session(db, &f.alice, "test").await;
    let r = send(
        app,
        "POST",
        &landing_path(tm, n),
        &session_headers(&cookie),
        Some(rec(&res, &sha(b"r1"), "landed").to_string()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    // Wrong artifacts: a checkpoint, an unknown id, a sha mismatch.
    for (id, s) in [
        (cp.clone(), sha(b"cp")),
        (Uuid::new_v4().to_string(), sha(b"r1")),
        (res.clone(), sha(b"other")),
    ] {
        let r = land(app, ta, tm, n, rec(&id, &s, "landed")).await;
        assert_eq!(code(&r), (422, "landing_artifact".into()), "{}", r.body);
    }
    // Text rules and caps.
    let mut bad = rec(&res, &sha(b"r1"), "held");
    bad["review"]["findings"] = json!(["\u{202E}evil"]);
    assert_eq!(
        code(&land(app, ta, tm, n, bad).await),
        (422, "invalid".into())
    );
    let mut bad = rec(&res, &sha(b"r1"), "held");
    bad["marks"] = json!([{ "kind": "ci", "path": "a\u{0007}b" }]);
    assert_eq!(
        code(&land(app, ta, tm, n, bad).await),
        (422, "invalid".into())
    );
    // The right one lands from Alice's second runner too.
    let r = land(app, &f.ta2, tm, n, rec(&res, &sha(b"r1"), "landed")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["landing"]["state"], "landed");
    // Final: no later post.
    let r = land(app, ta, tm, n, rec(&res, &sha(b"r1"), "held")).await;
    assert_eq!(code(&r), (409, "landing_final".into()), "{}", r.body);
}

#[tokio::test]
async fn landed_needs_a_clean_record_otherwise_a_person_confirms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "landrule");
    let n = bundle(&f, tm).await;
    let (res, s) = submitted(&f, tm, n, b"result one").await;
    let mut marked = rec(&res, &s, "landed");
    marked["marks"] = json!([{ "kind": "ci", "path": ".github/workflows/x.yml" }]);
    let mut doubt = rec(&res, &s, "landed");
    doubt["review"]["verdict"] = json!("doubt");
    let mut failed = rec(&res, &s, "landed");
    failed["checks"] = json!({ "state": "failed", "checkId": 3 });
    let mut outside = rec(&res, &s, "landed");
    outside["outsideAllowed"] = json!(["secret/x"]);
    for b in [marked.clone(), doubt, failed, outside] {
        let r = land(app, ta, tm, n, b).await;
        assert_eq!(code(&r), (422, "landing_rule".into()), "{}", r.body);
    }
    // Held, with marks and findings.
    let mut held = marked.clone();
    held["state"] = json!("held");
    held["review"]["findings"] = json!(["touches CI"]);
    let r = land(app, ta, tm, n, held.clone()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let k = r.json()["landing"]["id"].as_i64().unwrap();
    let rev = r.json()["landing"]["revision"].as_i64().unwrap();
    assert_eq!(r.json()["landing"]["wasHeld"], true);
    // Review fix: the issuer's second runner (other mark rules) cannot replace the held
    // record with a clean `landed`; a held update is accepted and keeps the held past.
    let clean = rec(&res, &s, "landed");
    let r = land(app, &f.ta2, tm, n, clean.clone()).await;
    assert_eq!(code(&r), (409, "landing_held".into()), "{}", r.body);
    // Approve before landing: 409 not_landed; reject is always allowed (checked later).
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(code(&r), (409, "not_landed".into()), "{}", r.body);
    // Confirm: not by a runner token, not by another account's session, not without CSRF.
    let confirm = format!("{}/{k}/confirm", landing_path(tm, n));
    let body = |r: i64| Some(json!({ "revision": r }).to_string());
    let r = call(app, ta, "POST", &confirm, Some(json!({ "revision": rev }))).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let bc = session(db, &f.bob, "test").await;
    let r = send(app, "POST", &confirm, &session_headers(&bc), body(rev)).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let ac = session(db, &f.alice, "test").await;
    let no_csrf = vec![
        ("cookie", ac.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
    ];
    let r = send(app, "POST", &confirm, &no_csrf, body(rev)).await;
    assert_eq!(r.status, 403, "{}", r.body);
    // No revision: 422; a held re-post since the person loaded it: 409 landing_changed.
    let r = send(
        app,
        "POST",
        &confirm,
        &session_headers(&ac),
        Some("{}".into()),
    )
    .await;
    assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
    let mut again = held.clone();
    again["review"]["findings"] = json!(["touches CI", "and the lock file"]);
    let r = land(app, &f.ta2, tm, n, again).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let rev2 = r.json()["landing"]["revision"].as_i64().unwrap();
    assert!(rev2 > rev);
    let r = send(app, "POST", &confirm, &session_headers(&ac), body(rev)).await;
    assert_eq!(code(&r), (409, "landing_changed".into()), "{}", r.body);
    let r = send(app, "POST", &confirm, &session_headers(&ac), body(rev2)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["landing"]["state"], "confirmed");
    assert_eq!(r.json()["landing"]["wasHeld"], true);
    // A confirmed record takes landed despite its marks.
    let r = land(app, ta, tm, n, marked).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["landing"]["state"], "landed");
    // Reads: the issuer sees paths and findings; the executor only kinds and counts.
    let r = call(app, ta, "GET", &landing_path(tm, n), None).await;
    let l = &r.json()["landings"][0];
    assert_eq!(l["marks"][0]["path"], ".github/workflows/x.yml", "{l}");
    assert_eq!(l["findings"][0], "touches CI");
    let r = call(app, tb, "GET", &landing_path(tm, n), None).await;
    let l = &r.json()["landings"][0];
    assert_eq!(l["markKinds"], json!(["ci"]));
    assert_eq!(l["verdict"], "pass");
    assert!(
        l.get("marks").is_none() && l.get("findings").is_none(),
        "{l}"
    );
    // Change rows: ids and states only.
    let rows = change_kinds(db, tm, n).await;
    let kinds: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "landing.held",
            "landing.held",
            "landing.confirmed",
            "landing.landed"
        ]
    );
    for (_, p) in &rows {
        let s = p.to_string();
        assert!(!s.contains(".github") && !s.contains("touches CI"), "{s}");
    }
    // Now approve works.
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn reject_rework_and_the_cases_the_gate_leaves_alone() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "landgate");
    // A held landing rejected by the issuer's person; rejecting the task needs no landing.
    let n = bundle(&f, tm).await;
    let (res, s) = submitted(&f, tm, n, b"first").await;
    let r = land(app, ta, tm, n, {
        let mut b = rec(&res, &s, "held");
        b["review"]["verdict"] = json!("fail");
        b
    })
    .await;
    let k = r.json()["landing"]["id"].as_i64().unwrap();
    let rev = r.json()["landing"]["revision"].as_i64().unwrap();
    let ac = session(db, &f.alice, "test").await;
    let reject = format!("{}/{k}/reject", landing_path(tm, n));
    let r = send(
        app,
        "POST",
        &reject,
        &session_headers(&ac),
        Some(json!({ "revision": rev }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["landing"]["state"], "refused");
    let r = op(app, ta, tm, n, "reject", json!({ "reason": "unsafe" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // The rejected attempt's record is superseded (not the accepted result).
    let r = call(app, ta, "GET", &landing_path(tm, n), None).await;
    assert_eq!(r.json()["landings"][0]["superseded"], true, "{}", r.body);
    // Rework: the new result needs its own landing.
    let (res2, s2) = submitted(&f, tm, n, b"second").await;
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(code(&r), (409, "not_landed".into()), "{}", r.body);
    let r = land(app, ta, tm, n, rec(&res2, &s2, "landed")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(op(app, ta, tm, n, "approve", json!({})).await.status, 200);
    // A no-changes result approves without a landing.
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    assert_eq!(
        op(app, tb, tm, n, "submit", no_changes(e)).await.status,
        200
    );
    assert_eq!(op(app, ta, tm, n, "approve", json!({})).await.status, 200);
    // An own bundle task (Alice's runner works on it) and a non-bundle task approve as before.
    let n = bundle(&f, tm).await;
    let e = claim(app, ta, tm, n).await;
    let r = op(
        app,
        ta,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "own", "branch": "agent/own" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let cc = session(db, &f.carol, "test").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/approve"),
        &session_headers(&cc),
        Some("{}".into()),
    )
    .await;
    assert_ne!(code(&r).1, "not_landed", "{}", r.body);
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "plain", "scope": "any", "capability": "read", "review": true }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "read" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(op(app, ta, tm, n, "approve", json!({})).await.status, 200);
}

// ── Review fixes ─────────────────────────────────────────────────────────

#[tokio::test]
async fn foreign_bundle_work_finishes_only_through_review_and_landing() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "landdone");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    let res = stored(app, tb, tm, n, "result", Some(e), b"done try").await;
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "s", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(code(&r), (409, "review_required".into()), "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "s", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.json()["to"], "review", "{}", r.body);
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(code(&r), (409, "not_landed".into()), "{}", r.body);
    // A bundle task without review is not offered to another account at all.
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
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks/claim-next"),
        Some(json!({})),
    )
    .await;
    assert!(r.json()["task"].is_null(), "{}", r.body);
}

#[tokio::test]
async fn no_changes_is_refused_once_the_attempt_uploaded_a_result() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, tm) = (&f.t.app, &f.ta, &f.tb, "ncupl");
    let n = bundle(&f, tm).await;
    let e = claim(app, tb, tm, n).await;
    stored(app, tb, tm, n, "result", Some(e), b"hidden result").await;
    let r = op(app, tb, tm, n, "submit", no_changes(e)).await;
    assert_eq!(code(&r), (422, "result_artifact".into()), "{}", r.body);
    assert_eq!(show(app, ta, tm, n).await["state"], "claimed");
}

#[tokio::test]
async fn other_issuers_suspended_issuers_replays_and_executor_deciders() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "landmore");
    // Carol's task (her runner is its issuer's runner): Alice's runner cannot post for it.
    let n = add(
        app,
        tc,
        tm,
        json!({ "title": "carol's", "workspace": "bundle", "scope": "any", "capability": "code", "review": true }),
    )
    .await;
    stored(app, tc, tm, n, "base", None, b"carol base").await;
    let (res, s) = submitted(&f, tm, n, b"for carol").await;
    let r = land(app, ta, tm, n, rec(&res, &s, "landed")).await;
    assert_eq!(r.status, 403, "{}", r.body);
    // Idempotency-Key replay: the same answer, one record, one change row.
    let n = bundle(&f, tm).await;
    let (res, s) = submitted(&f, tm, n, b"replayed").await;
    let mut h = vec![
        ("authorization", format!("Bearer {ta}")),
        ("content-type", "application/json".into()),
        ("idempotency-key", "land-replay-1".into()),
    ];
    let body = Some(rec(&res, &s, "landed").to_string());
    let r1 = send(app, "POST", &landing_path(tm, n), &h, body.clone()).await;
    assert_eq!(r1.status, 200, "{}", r1.body);
    let r2 = send(app, "POST", &landing_path(tm, n), &h, body.clone()).await;
    assert_eq!(r2.status, 200, "{}", r2.body);
    assert_eq!(r1.json()["landing"]["id"], r2.json()["landing"]["id"]);
    assert_eq!(change_kinds(db, tm, n).await.len(), 1);
    h.pop();
    // The executor as the task's named decider never sees findings, paths or the reason.
    let bob = f.bob.uid;
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "bob decides", "workspace": "bundle", "scope": "any", "capability": "code",
                "review": true, "decider": format!("lead:{bob}") }),
    )
    .await;
    stored(app, ta, tm, n, "base", None, b"base bob").await;
    let (res, s) = submitted(&f, tm, n, b"bob decides").await;
    let mut held = rec(&res, &s, "held");
    held["review"]["findings"] = json!(["secret finding"]);
    held["reason"] = json!("why held");
    assert_eq!(land(app, ta, tm, n, held).await.status, 200);
    let r = call(app, tb, "GET", &landing_path(tm, n), None).await;
    let l = &r.json()["landings"][0];
    assert_eq!(l["detailsShown"], false, "{l}");
    assert!(
        l.get("findings").is_none() && l.get("reason").is_none(),
        "{l}"
    );
    // A suspended issuer's runner cannot post.
    sqlx::query(&db.s("UPDATE @@.accounts SET suspended_until = clock_timestamp() + interval '1 day' WHERE nickname = 'alice'"))
        .execute(&db.pool)
        .await
        .unwrap();
    let r = land(app, ta, tm, n, rec(&res, &s, "refused")).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = call(app, &f.tc, "GET", &landing_path(tm, n), None).await;
    assert_eq!(r.json()["landings"][0]["state"], "held", "{}", r.body);
}

// ── Migration v24 → v25 ──────────────────────────────────────────────────

#[tokio::test]
async fn a_version_24_database_upgrades_to_25_with_no_landings() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4l_land_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 24).await.unwrap();
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, written_by, created_at, lease_epoch, workspace, scope, capability)
         VALUES ('u1', 'old', 1, 'implement', 'agent', clock_timestamp(), 0, 'bundle', 'any', 'code')",
    ))
    .execute(&mdb.pool)
    .await
    .unwrap();
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![25]
    );
    let n: i64 = sqlx::query_scalar(&mdb.s("SELECT count(*) FROM @@.task_landings"))
        .fetch_one(&mdb.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let paths: Vec<String> =
        sqlx::query_scalar(&mdb.s("SELECT allowed_paths FROM @@.task_meta WHERE task_uid = 'u1'"))
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert!(paths.is_empty());
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    mdb.pool.close().await;
}
