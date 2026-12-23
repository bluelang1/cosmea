//! Stage M4c against a real PostgreSQL and a temporary folder: the artifact store and the
//! `bundle` workspace. Three accounts: Alice (A, the issuer), Bob (B, the executor) and Carol
//! (C, a member with no part in the task). Plain `setup` (the server's real defaults); scope
//! and accepts are declared through the API. Skipped without `BBARIT_TEST_PG_URL` (a failure
//! with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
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

impl TmpDir {
    fn new() -> TmpDir {
        let p = std::env::temp_dir().join(format!("m4c-art-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct F {
    t: T,
    dir: TmpDir,
    alice: barycenter::accounts::Account,
    carol: barycenter::accounts::Account,
    ta: String,
    tb: String,
    tc: String,
}

/// The fixture: `[artifacts]` with `dir` and `extra` keys (None: the feature is off).
async fn fx(
    url: &str,
    artifacts: Option<&str>,
    edit: impl FnOnce(&mut barycenter::config::Config),
) -> F {
    let dir = TmpDir::new();
    let extra = match artifacts {
        Some(more) => format!(
            "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n{more}\n",
            dir.0.join("store").display()
        ),
        None => String::new(),
    };
    let t = setup_with(url, "m4c", &extra, edit).await;
    // What `serve` does at startup.
    if let Some(a) = &t.cfg.artifacts {
        barycenter::artifacts::init(a).unwrap();
    }
    let alice = account(&t.db, "alice", false).await;
    let bob = account(&t.db, "bob", false).await;
    let carol = account(&t.db, "carol", false).await;
    let (_, ta) = runner(&t.db, &alice, "laptop").await;
    let (_, tb) = runner(&t.db, &bob, "desktop").await;
    let (_, tc) = runner(&t.db, &carol, "tablet").await;
    let accepts = json!({ "accepts": { "scope": "any", "classes": ["read", "code"] }, "isolation": "container" });
    for tok in [&tb, &tc] {
        let r = present(&t.app, tok, accepts.clone()).await;
        assert!(r.status.is_success(), "{}", r.body);
    }
    F {
        t,
        dir,
        alice,
        carol,
        ta,
        tb,
        tc,
    }
}

impl F {
    fn store(&self) -> PathBuf {
        self.dir.0.join("store")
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

/// A bundle task anyone may run (code class), issued by `tok`.
async fn bundle_task(app: &Router, tok: &str, team: &str, more: Value) -> i64 {
    // S-R2: another account takes a bundle task only when it has review.
    let mut body = json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true });
    for (k, v) in more.as_object().unwrap() {
        body[k] = v.clone();
    }
    add(app, tok, team, body).await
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

struct Raw {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Raw {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn code(&self) -> (u16, String) {
        (
            self.status.as_u16(),
            self.json()["error"].as_str().unwrap_or("").to_string(),
        )
    }
}

async fn raw(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Body,
) -> Raw {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    Raw {
        status,
        headers,
        body,
    }
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn art_path(team: &str, seq: i64, rest: &str) -> String {
    format!("/v1/teams/{team}/tasks/{seq}/artifacts{rest}")
}

fn q(epoch: Option<i64>) -> String {
    epoch
        .map(|e| format!("?leaseEpoch={e}"))
        .unwrap_or_default()
}

/// An upload with a declared hash and size and any body.
#[allow(clippy::too_many_arguments)]
async fn upload_as(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    declared: (&str, u64),
    body: Body,
) -> Raw {
    let h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("x-artifact-sha256", declared.0.to_string()),
        ("x-artifact-size", declared.1.to_string()),
    ];
    let path = art_path(team, seq, &format!("/{kind}{}", q(epoch)));
    raw(app, "POST", &path, &h, body).await
}

async fn upload(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    data: &[u8],
) -> Raw {
    let s = sha(data);
    upload_as(
        app,
        tok,
        team,
        seq,
        kind,
        epoch,
        (&s, data.len() as u64),
        Body::from(data.to_vec()),
    )
    .await
}

/// Upload and return the new artifact's id.
async fn stored(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    data: &[u8],
) -> String {
    let r = upload(app, tok, team, seq, kind, epoch, data).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    r.json()["artifact"]["id"].as_str().unwrap().to_string()
}

async fn download(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    id: &str,
    epoch: Option<i64>,
) -> Raw {
    let h = vec![("authorization", format!("Bearer {tok}"))];
    raw(
        app,
        "GET",
        &art_path(team, seq, &format!("/{id}{}", q(epoch))),
        &h,
        Body::empty(),
    )
    .await
}

async fn list(app: &Router, tok: &str, team: &str, seq: i64) -> Vec<Value> {
    let r = call(app, tok, "GET", &art_path(team, seq, ""), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["artifacts"].as_array().unwrap().clone()
}

/// Every regular file under `root` but the store's marker (links not followed).
fn files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for e in rd.flatten() {
        let ft = e.file_type().unwrap();
        if ft.is_dir() {
            out.extend(files(&e.path()));
        } else if ft.is_file() && e.file_name() != barycenter::artifacts::MARKER {
            out.push(e.path());
        }
    }
    out
}

async fn rows(db: &Db, state: &str) -> i64 {
    sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.artifacts WHERE state = $1"))
        .bind(state)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// ── 1. Feature off ───────────────────────────────────────────────────────

#[tokio::test]
async fn with_the_store_off_every_route_is_artifacts_off_and_bundle_tasks_are_refused() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, None, |_| {}).await;
    let (app, ta) = (&f.t.app, &f.ta);
    let r = call(
        app,
        ta,
        "POST",
        "/v1/teams/off/tasks",
        Some(json!({ "title": "b", "workspace": "bundle" })),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (422, json!("artifacts_off")),
        "{}",
        r.body
    );
    let n = add(app, ta, "off", json!({ "title": "local" })).await;
    let r = op(app, ta, "off", n, "edit", json!({ "workspace": "bundle" })).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (422, json!("artifacts_off")),
        "{}",
        r.body
    );
    let r = call(app, ta, "GET", &art_path("off", n, ""), None).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (404, json!("artifacts_off"))
    );
    assert_eq!(
        upload(app, ta, "off", n, "base", None, b"x").await.code(),
        (404, "artifacts_off".into())
    );
    let id = Uuid::new_v4().simple().to_string();
    assert_eq!(
        download(app, ta, "off", n, &id, None).await.code(),
        (404, "artifacts_off".into())
    );
    assert!(files(&f.store()).is_empty());
}

// ── 2. Base: upload and download rights ──────────────────────────────────

#[tokio::test]
async fn the_base_goes_from_the_issuer_to_the_open_attempt_only() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |cfg| cfg.foreign_hold_max_secs = 3600).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "base");
    let n = bundle_task(app, ta, tm, json!({})).await;
    // A bundle task keeps no remote on the board.
    let r = call(app, ta, "POST", "/v1/teams/base/tasks",
        Some(json!({ "title": "x", "workspace": "bundle", "repository": "https://example.com/r.git" }))).await;
    assert_eq!(r.status, 422, "{}", r.body);
    // Only the issuer's runner uploads the base.
    assert_eq!(
        upload(app, tb, tm, n, "base", None, b"bob's").await.code(),
        (403, "forbidden".into())
    );
    assert_eq!(
        upload(app, tc, tm, n, "base", None, b"carol's")
            .await
            .code(),
        (403, "forbidden".into())
    );
    let base = b"PACK base bundle bytes".to_vec();
    let id = stored(app, ta, tm, n, "base", None, &base).await;
    // Private folder and file, named by the id only.
    let fs = files(&f.store());
    assert_eq!(fs.len(), 1);
    assert_eq!(fs[0].file_name().unwrap().to_str().unwrap(), id);
    assert_eq!(
        barycenter::artifacts::folder::mode_of(&fs[0]).await,
        Some(0o600)
    );
    assert_eq!(
        barycenter::artifacts::folder::mode_of(fs[0].parent().unwrap()).await,
        Some(0o700)
    );
    // Carol sees the metadata, never the content.
    let l = list(app, tc, tm, n).await;
    assert_eq!(l.len(), 1);
    assert_eq!(
        (
            l[0]["kind"].clone(),
            l[0]["sha256"].clone(),
            l[0]["size"].clone()
        ),
        (json!("base"), json!(sha(&base)), json!(base.len()))
    );
    assert_eq!(
        download(app, tc, tm, n, &id, None).await.code(),
        (403, "forbidden".into())
    );
    // Bob before claiming: nothing.
    assert_eq!(
        download(app, tb, tm, n, &id, None).await.code(),
        (403, "forbidden".into())
    );
    assert_eq!(download(app, tb, tm, n, &id, Some(1)).await.status, 409);
    let e = claim(app, tb, tm, n).await;
    let d = download(app, tb, tm, n, &id, Some(e)).await;
    assert_eq!(d.status, 200);
    assert_eq!(d.body, base);
    assert_eq!(d.headers["content-type"], "application/octet-stream");
    assert!(d.headers["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    assert_eq!(d.headers["x-content-type-options"], "nosniff");
    assert_eq!(d.headers["x-artifact-sha256"], sha(&base).as_str());
    // A wrong epoch, Carol with Bob's epoch, Bob without one: refused.
    assert_eq!(
        download(app, tb, tm, n, &id, Some(e + 1)).await.code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        download(app, tc, tm, n, &id, Some(e)).await.code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        download(app, tb, tm, n, &id, None).await.code(),
        (403, "forbidden".into())
    );
    // The issuer's runner always reads it; it cannot replace it under Bob.
    assert_eq!(download(app, ta, tm, n, &id, None).await.status, 200);
    assert_eq!(
        upload(app, ta, tm, n, "base", None, b"new").await.code(),
        (409, "task_held".into())
    );
    // Bob cannot upload a base while holding the task either.
    assert_eq!(
        upload(app, tb, tm, n, "base", None, b"b").await.code(),
        (403, "forbidden".into())
    );
    // Released: Bob loses it.
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        download(app, tb, tm, n, &id, Some(e)).await.code(),
        (409, "lease_lost".into())
    );
    // Hold limit: Bob claims again, the sweeper ends the attempt, Bob loses it.
    let e2 = claim(app, tb, tm, n).await;
    assert_eq!(download(app, tb, tm, n, &id, Some(e2)).await.status, 200);
    sqlx::query(&db.s("UPDATE @@.task_attempts SET claimed_at = clock_timestamp() - interval '3 hours' WHERE ended_at IS NULL"))
        .execute(&db.pool).await.unwrap();
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(s.hold_limited, 1);
    assert_eq!(
        download(app, tb, tm, n, &id, Some(e2)).await.code(),
        (409, "lease_lost".into())
    );
    // Lease ran out: Carol (after the cooldown keeps Bob out) claims, the lease runs out.
    let e3 = claim(app, tc, tm, n).await;
    assert_eq!(download(app, tc, tm, n, &id, Some(e3)).await.status, 200);
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"))
        .bind(tm).bind(n).execute(&db.pool).await.unwrap();
    let _ = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert_eq!(
        download(app, tc, tm, n, &id, Some(e3)).await.code(),
        (409, "lease_lost".into())
    );
    // Open again: the issuer replaces the base; the old file goes.
    let id2 = stored(app, ta, tm, n, "base", None, b"second base").await;
    assert_ne!(id, id2);
    assert_eq!(files(&f.store()).len(), 1);
    assert_eq!(rows(db, "stored").await, 1);
    // The same content again is answered from the row.
    let r = upload(app, ta, tm, n, "base", None, b"second base").await;
    assert_eq!(
        (r.status.as_u16(), r.json()["stored"].clone()),
        (200, json!(false))
    );
    // Every store and read is in the audit log.
    let acts: Vec<String> = audit(db).await.into_iter().map(|(a, _)| a).collect();
    assert!(
        acts.iter().filter(|a| *a == "artifact.store").count() == 2,
        "{acts:?}"
    );
    assert!(acts.iter().any(|a| a == "artifact.read"));
}

// ── 3. Checkpoints and results ───────────────────────────────────────────

#[tokio::test]
async fn checkpoints_and_results_belong_to_the_fenced_attempt() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some("max_checkpoints_per_attempt = 2"), |_| {}).await;
    let (app, db, ta, tb, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.tc, "work");
    let decider = format!("lead:{}", f.carol.uid);
    let n = bundle_task(app, ta, tm, json!({ "decider": decider })).await;
    stored(app, ta, tm, n, "base", None, b"base").await;
    // No attempt yet: nobody uploads a checkpoint.
    assert_eq!(
        upload(app, tb, tm, n, "checkpoint", Some(1), b"c")
            .await
            .status,
        409
    );
    let e = claim(app, tb, tm, n).await;
    let c1 = stored(app, tb, tm, n, "checkpoint", Some(e), b"cp-1").await;
    // Old or missing epoch, the issuer or Carol writing into Bob's attempt: refused.
    assert_eq!(
        upload(app, tb, tm, n, "checkpoint", Some(e + 1), b"x")
            .await
            .code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        upload(app, tb, tm, n, "checkpoint", None, b"x")
            .await
            .code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        upload(app, ta, tm, n, "result", Some(e), b"x").await.code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        upload(app, tc, tm, n, "result", Some(e), b"x").await.code(),
        (409, "lease_lost".into())
    );
    // At most two checkpoints per attempt: the newest are kept.
    stored(app, tb, tm, n, "checkpoint", Some(e), b"cp-2").await;
    stored(app, tb, tm, n, "checkpoint", Some(e), b"cp-3").await;
    let cps: Vec<Value> = list(app, tc, tm, n)
        .await
        .into_iter()
        .filter(|a| a["kind"] == "checkpoint")
        .collect();
    assert_eq!(
        cps.iter().map(|a| a["sha256"].clone()).collect::<Vec<_>>(),
        vec![json!(sha(b"cp-2")), json!(sha(b"cp-3"))]
    );
    assert_eq!(
        download(app, tb, tm, n, &c1, Some(e)).await.code(),
        (404, "not_found".into())
    );
    // One result per attempt: a second replaces the first.
    let r1 = stored(app, tb, tm, n, "result", Some(e), b"result one").await;
    let r2 = stored(app, tb, tm, n, "result", Some(e), b"result two").await;
    let results: Vec<Value> = list(app, ta, tm, n)
        .await
        .into_iter()
        .filter(|a| a["kind"] == "result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["id"], json!(r2));
    assert_eq!(download(app, ta, tm, n, &r1, None).await.status, 404);
    assert_eq!(files(&f.store()).len(), 4); // base, two checkpoints, one result
                                            // The result: the issuer's runners and the named decider (Carol); not the executor.
    assert_eq!(
        download(app, ta, tm, n, &r2, None).await.body,
        b"result two"
    );
    assert_eq!(download(app, tc, tm, n, &r2, None).await.status, 200);
    assert_eq!(
        download(app, tb, tm, n, &r2, Some(e)).await.code(),
        (403, "forbidden".into())
    );
    // Bob releases; an upload with the ended epoch is refused.
    let cp = list(app, tc, tm, n)
        .await
        .into_iter()
        .find(|a| a["kind"] == "checkpoint")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        op(app, tb, tm, n, "release", json!({ "leaseEpoch": e }))
            .await
            .status,
        200
    );
    assert_eq!(
        upload(app, tb, tm, n, "checkpoint", Some(e), b"late")
            .await
            .code(),
        (409, "lease_lost".into())
    );
    assert_eq!(
        download(app, tb, tm, n, &cp, Some(e)).await.code(),
        (409, "lease_lost".into())
    );
    // A later attempt continues from the earlier attempt's checkpoint.
    let e2 = claim(app, tb, tm, n).await;
    assert_eq!(download(app, tb, tm, n, &cp, Some(e2)).await.status, 200);
    assert_eq!(download(app, ta, tm, n, &cp, None).await.status, 200);
    assert_eq!(
        download(app, tc, tm, n, &cp, None).await.code(),
        (403, "forbidden".into())
    );
    // Change rows carry ids and kinds only.
    let kinds: Vec<(String, Value)> = sqlx::query_as(
        &db.s("SELECT kind, payload FROM @@.change_log WHERE kind = 'artifact.stored' ORDER BY id"),
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(kinds.len(), 6);
    for (_, p) in &kinds {
        let text = p.to_string();
        assert!(
            text.contains("\"artifact\"") && text.contains("\"kind\""),
            "{text}"
        );
        assert!(!text.contains("sha256") && !text.contains("size"), "{text}");
    }
}

// ── 4. Size, hash and limits ─────────────────────────────────────────────

#[tokio::test]
async fn bad_bodies_are_refused_while_streaming_and_leave_nothing_behind() {
    let Some(url) = pg_url() else { return };
    let f = fx(
        &url,
        Some("max_bytes = 2000\nmax_total_bytes = 3000"),
        |_| {},
    )
    .await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "size");
    let n = bundle_task(app, ta, tm, json!({})).await;
    let data = vec![7u8; 1000];
    let good = sha(&data);
    let up = |declared: (String, u64), body: Body| {
        let (app, ta) = (app.clone(), ta.clone());
        async move {
            upload_as(
                &app,
                &ta,
                tm,
                n,
                "base",
                None,
                (&declared.0, declared.1),
                body,
            )
            .await
        }
    };
    // Wrong hash.
    let r = up((sha(b"other"), 1000), Body::from(data.clone())).await;
    assert_eq!(r.code(), (422, "sha256_mismatch".into()));
    // Short and long bodies.
    assert_eq!(
        up((good.clone(), 1000), Body::from(vec![7u8; 999]))
            .await
            .code(),
        (400, "size_mismatch".into())
    );
    assert_eq!(
        up((good.clone(), 1000), Body::from(vec![7u8; 1001]))
            .await
            .code(),
        (413, "size_mismatch".into())
    );
    // Over max_bytes as declared: refused before any byte is read.
    assert_eq!(
        up((good.clone(), 2001), Body::from(vec![7u8; 2001]))
            .await
            .code(),
        (413, "too_large".into())
    );
    // An endless body is cut as soon as it passes the declared size (never read to the end).
    let endless = futures_util::stream::repeat_with(|| {
        Ok::<Bytes, std::io::Error>(Bytes::from(vec![1u8; 4096]))
    });
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        up((good.clone(), 1500), Body::from_stream(endless)),
    )
    .await
    .expect("the endless body was not cut");
    assert_eq!(r.code(), (413, "size_mismatch".into()));
    // Missing or contradictory declarations.
    let h = vec![("authorization", format!("Bearer {ta}"))];
    let r = raw(
        app,
        "POST",
        &art_path(tm, n, "/base"),
        &h,
        Body::from(data.clone()),
    )
    .await;
    assert_eq!(r.code(), (400, "invalid_upload".into()));
    for bad in ["ABC", "../../etc/passwd", &good.to_uppercase()] {
        assert_eq!(
            up((bad.to_string(), 1000), Body::from(data.clone()))
                .await
                .code(),
            (400, "invalid_upload".into()),
            "{bad}"
        );
    }
    let mut h2 = h.clone();
    h2.extend([
        ("x-artifact-sha256", good.clone()),
        ("x-artifact-size", "1000".into()),
        ("content-length", "999".into()),
    ]);
    assert_eq!(
        raw(
            app,
            "POST",
            &art_path(tm, n, "/base"),
            &h2,
            Body::from(vec![7u8; 999])
        )
        .await
        .code(),
        (400, "invalid_upload".into())
    );
    // No Idempotency-Key on uploads.
    let mut h3 = h.clone();
    h3.extend([
        ("x-artifact-sha256", good.clone()),
        ("x-artifact-size", "1000".into()),
        ("idempotency-key", "k-1".into()),
    ]);
    assert_eq!(
        raw(
            app,
            "POST",
            &art_path(tm, n, "/base"),
            &h3,
            Body::from(data.clone())
        )
        .await
        .code(),
        (400, "invalid_idempotency_key".into())
    );
    // Nothing was left: no file, no row.
    assert!(files(&f.store()).is_empty(), "{:?}", files(&f.store()));
    assert_eq!(count(db, "SELECT count(*) FROM @@.artifacts").await, 0);
    // max_total_bytes per task: a base of 1500 and a checkpoint of 1600 do not fit.
    stored(app, ta, tm, n, "base", None, &vec![1u8; 1500]).await;
    let e = claim(app, ta, tm, n).await;
    assert_eq!(
        upload(app, ta, tm, n, "checkpoint", Some(e), &vec![2u8; 1600])
            .await
            .code(),
        (413, "task_quota".into())
    );
    stored(app, ta, tm, n, "checkpoint", Some(e), &vec![2u8; 1500]).await;
    assert_eq!(files(&f.store()).len(), 2);
}

#[tokio::test]
async fn a_runner_has_a_daily_upload_budget() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some("runner_daily_uploads = 2"), |_| {}).await;
    let (app, ta, tm) = (&f.t.app, &f.ta, "budget");
    let n = bundle_task(app, ta, tm, json!({})).await;
    stored(app, ta, tm, n, "base", None, b"one").await;
    // A refused upload still counts.
    let r = upload_as(
        app,
        ta,
        tm,
        n,
        "base",
        None,
        (&sha(b"x"), 1),
        Body::from("y"),
    )
    .await;
    assert_eq!(r.code(), (422, "sha256_mismatch".into()));
    assert_eq!(
        upload(app, ta, tm, n, "base", None, b"three").await.code(),
        (429, "upload_budget".into())
    );
    // Another computer of the same account has its own.
    let (_, ta2) = runner(&f.t.db, &f.alice, "second").await;
    stored(app, &ta2, tm, n, "base", None, b"four").await;
}

// ── 5. Traversal ─────────────────────────────────────────────────────────

#[tokio::test]
async fn names_from_the_client_never_reach_the_file_system() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, ta, tm) = (&f.t.app, &f.ta, "trav");
    let n = bundle_task(app, ta, tm, json!({})).await;
    let other = bundle_task(app, ta, tm, json!({})).await;
    let id = stored(app, ta, tm, n, "base", None, b"base").await;
    // A secret outside the store, next to it.
    std::fs::write(f.dir.0.join("secret"), b"outside").unwrap();
    let h = vec![("authorization", format!("Bearer {ta}"))];
    for name in [
        "..%2Fsecret",
        "..%2F..%2Fsecret",
        "%2e%2e",
        "..",
        "secret",
        &id.to_uppercase(),
        &format!("{id}%2F..%2F..%2F..%2Fsecret"),
        &format!("{}%00", id),
        &format!("{}.part", id),
        &format!("{}/..", &id[0..2]),
    ] {
        let r = raw(
            app,
            "GET",
            &art_path(tm, n, &format!("/{name}")),
            &h,
            Body::empty(),
        )
        .await;
        assert!(
            matches!(r.status.as_u16(), 400 | 404),
            "{name}: {}",
            r.status
        );
        assert_ne!(r.body, b"outside", "{name}");
    }
    // Another task's path does not reach this task's artifact.
    assert_eq!(
        download(app, ta, tm, other, &id, None).await.code(),
        (404, "not_found".into())
    );
    // Kinds, teams and task numbers that are not names the server knows.
    for kind in ["..%2Fbase", "base%2F..", "BASE", "secret"] {
        let r = upload(app, ta, tm, n, kind, None, b"z").await;
        assert!(
            matches!(r.status.as_u16(), 404 | 405),
            "{kind}: {}",
            r.status
        );
    }
    for (team, seq) in [("..", "1"), ("%2e%2e", "1"), (tm, "..%2F1"), (tm, "-1")] {
        let r = raw(
            app,
            "GET",
            &format!("/v1/teams/{team}/tasks/{seq}/artifacts/{id}"),
            &h,
            Body::empty(),
        )
        .await;
        assert!(
            matches!(r.status.as_u16(), 404 | 422),
            "{team}/{seq}: {}",
            r.status
        );
    }
    // Only the one stored file exists, inside the store.
    let fs = files(&f.dir.0);
    assert_eq!(fs.len(), 2, "{fs:?}"); // the base and the planted secret
    assert_eq!(std::fs::read(f.dir.0.join("secret")).unwrap(), b"outside");
}

// ── 6. Concurrency ───────────────────────────────────────────────────────

#[tokio::test]
async fn two_bases_uploaded_at_once_leave_exactly_one() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "race");
    let n = bundle_task(app, ta, tm, json!({})).await;
    let (one, two) = (vec![1u8; 300_000], vec![2u8; 300_000]);
    let (a, b) = tokio::join!(
        upload(app, ta, tm, n, "base", None, &one),
        upload(app, ta, tm, n, "base", None, &two),
    );
    assert!(
        a.status.is_success() && b.status.is_success(),
        "{:?} {:?}",
        a.json(),
        b.json()
    );
    assert_eq!(rows(db, "stored").await, 1);
    // The loser's file is removed right after the winner's commit; wait for it.
    for _ in 0..100 {
        if files(&f.store()).len() == 1 && count(db, "SELECT count(*) FROM @@.artifacts").await == 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(files(&f.store()).len(), 1);
    assert_eq!(count(db, "SELECT count(*) FROM @@.artifacts").await, 1);
}

// ── 7. Retention and reconciliation ──────────────────────────────────────

#[tokio::test]
async fn retention_and_reconciliation_stay_inside_the_folder() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some("keep_days = 14"), |_| {}).await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "keep");
    let n = bundle_task(app, ta, tm, json!({ "review": false })).await;
    let base = stored(app, ta, tm, n, "base", None, b"kept base").await;
    let e = claim(app, ta, tm, n).await;
    let r = op(
        app,
        ta,
        tm,
        n,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A second task whose stored file will be replaced by a link to a file outside.
    let m = bundle_task(app, ta, tm, json!({})).await;
    let linked = stored(app, ta, tm, m, "base", None, b"linked").await;
    let outside = f.dir.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("target"), b"do not touch").unwrap();
    let lp = barycenter::artifacts::folder::path_of(&f.store(), Uuid::parse_str(&linked).unwrap());
    std::fs::remove_file(&lp).unwrap();
    std::os::unix::fs::symlink(outside.join("target"), &lp).unwrap();
    assert_eq!(
        download(app, ta, tm, m, &linked, None).await.code(),
        (410, "artifact_missing".into())
    );
    // A planted fan-out folder that is a link, an orphan file (old), a foreign name.
    // The link takes a fan-out name no stored file uses: `base` and `linked` are random ids, and
    // in one run in 128 one of them starts with `ff`, so that folder already exists (seen in CI
    // as "File exists").
    let hex = |id: &str| Uuid::parse_str(id).unwrap().simple().to_string();
    let (bh, lh) = (hex(&base), hex(&linked));
    let fan = (0..=255u8)
        .rev()
        .map(|b| format!("{b:02x}"))
        .find(|p| !bh.starts_with(p.as_str()) && !lh.starts_with(p.as_str()))
        .unwrap();
    std::fs::create_dir_all(outside.join("ee")).unwrap();
    let victim_id = format!("{fan}ee{}", &Uuid::new_v4().simple().to_string()[4..]);
    std::fs::write(outside.join("ee").join(&victim_id), b"victim").unwrap();
    // As old as the orphan below: a cleanup that followed the link would then remove it (a fresh
    // file is spared by the grace period whether or not the link is followed).
    std::fs::File::options()
        .write(true)
        .open(outside.join("ee").join(&victim_id))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    std::os::unix::fs::symlink(&outside, f.store().join(&fan)).unwrap();
    // Not under `fan`: that fan-out folder is the planted link, and one random id in 256 starts
    // with it (the orphan then lands outside the store and is rightly left alone: seen as a
    // rare failure in CI and locally).
    let orphan = loop {
        let id = Uuid::new_v4();
        if !id.simple().to_string().starts_with(fan.as_str()) {
            break id;
        }
    };
    let od = barycenter::artifacts::folder::folder_of(&f.store(), orphan);
    std::fs::create_dir_all(&od).unwrap();
    let op_path = od.join(orphan.simple().to_string());
    std::fs::write(&op_path, b"orphan").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&op_path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    std::fs::write(f.store().join("README"), b"operator notes").unwrap();
    // The sweeper's first round runs the cleanup: within keep_days the done task's base stays.
    let s = barycenter::sweeper::sweep_once(db).await.unwrap();
    assert!(s.ran);
    assert!(files(&f.store()).iter().any(|p| p.ends_with(&base)));
    assert!(!op_path.exists(), "the orphan file is removed");
    assert_eq!(
        count(
            db,
            &format!("SELECT count(*) FROM @@.artifacts WHERE id = '{linked}' AND missing_since IS NOT NULL")
        )
        .await,
        1,
        "the row without a usable file is marked first, not removed"
    );
    assert!(outside.join("target").exists() && outside.join("ee").join(&victim_id).exists());
    assert!(f.store().join("README").exists());
    // Past keep_days: the file and the row go.
    sqlx::query(&db.s("UPDATE @@.task_meta SET finalized_at = clock_timestamp() - interval '15 days' WHERE team = $1 AND seq = $2"))
        .bind(tm).bind(n).execute(&db.pool).await.unwrap();
    // A run right after the marking keeps the marked row; one a cleanup interval later removes it.
    let c = barycenter::artifacts::cleanup(db).await.unwrap();
    assert!(c.ran && c.removed == 1 && c.missing_files == 0, "{c:?}");
    sqlx::query(
        &db.s("UPDATE @@.artifacts SET missing_since = missing_since - interval '2 hours'"),
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let c = barycenter::artifacts::cleanup(db).await.unwrap();
    assert!(c.ran && c.missing_files == 1, "{c:?}");
    assert!(!files(&f.store()).iter().any(|p| p.ends_with(&base)));
    assert_eq!(count(db, "SELECT count(*) FROM @@.artifacts").await, 0);
    // Nothing outside the store was touched; links were never followed.
    assert_eq!(
        std::fs::read(outside.join("target")).unwrap(),
        b"do not touch"
    );
    assert_eq!(
        std::fs::read(outside.join("ee").join(&victim_id)).unwrap(),
        b"victim"
    );
    assert!(std::fs::symlink_metadata(f.store().join(&fan))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(c.skipped >= 2, "{c:?}");
}

// ── 8. Schema ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_18_database_migrates_to_19_and_takes_bundle_tasks() {
    let Some(url) = pg_url() else { return };
    let dir = TmpDir::new();
    let guard = support::fresh_schema(&url, "m4c_v18");
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.display()
    );
    let cfg = config(&url, &guard.name, &extra);
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 18).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    let (_, tok) = runner(&mdb, &a, "laptop").await;
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![19, 20, 21, 22, 23, 24, 25]
    );
    mdb.pool.close().await;
    barycenter::artifacts::init(cfg.artifacts.as_ref().unwrap()).unwrap();
    let db = std::sync::Arc::new(Db::connect_lazy(&cfg, barycenter::db::Mode::Serve));
    let app = app_for(&db, &cfg);
    let n = add(
        &app,
        &tok,
        "mig",
        json!({ "title": "b", "workspace": "bundle" }),
    )
    .await;
    let ws: Option<String> =
        sqlx::query_scalar(&db.s("SELECT workspace FROM @@.task_meta WHERE seq = $1"))
            .bind(n)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(ws.as_deref(), Some("bundle"));
    let bad = sqlx::query(&db.s("UPDATE @@.task_meta SET workspace = 'elsewhere'"))
        .execute(&db.pool)
        .await;
    assert!(bad.is_err());
    stored(&app, &tok, "mig", n, "base", None, b"after migration").await;
    db.pool.close().await;
    drop(guard);
}

// ── 9. Review fixes: mid-stream rechecks, races, dropped uploads, an unavailable folder ──

/// A body fed chunk by chunk by the test.
fn chan_body() -> (tokio::sync::mpsc::Sender<Bytes>, Body) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
    let s = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<Bytes, std::io::Error>(b), rx))
    });
    (tx, Body::from_stream(s))
}

/// An upload of `data` whose body the test feeds; returns the feeder and the running request.
fn spawn_upload(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    kind: &str,
    epoch: Option<i64>,
    data: &[u8],
) -> (
    tokio::sync::mpsc::Sender<Bytes>,
    tokio::task::JoinHandle<Raw>,
) {
    let (tx, body) = chan_body();
    let (app, tok, team, kind, s, n) = (
        app.clone(),
        tok.to_string(),
        team.to_string(),
        kind.to_string(),
        sha(data),
        data.len() as u64,
    );
    let h = tokio::spawn(async move {
        upload_as(&app, &tok, &team, seq, &kind, epoch, (&s, n), body).await
    });
    (tx, h)
}

async fn wait_for(db: &Db, sql: &str, want: i64) {
    for _ in 0..200 {
        if count(db, sql).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(count(db, sql).await, want, "{sql}");
}

const WRITING: &str = "SELECT count(*) FROM @@.artifacts WHERE state = 'writing'";
const ALL: &str = "SELECT count(*) FROM @@.artifacts";

#[tokio::test]
async fn rights_lost_while_the_body_streams_end_the_upload_with_nothing_left() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "mid");
    let data = vec![5u8; 2000];
    // A checkpoint whose attempt is released mid-stream.
    let n = bundle_task(app, ta, tm, json!({})).await;
    // Stage M4j (S-W1): another account's runner claims a bundle task only once its base is
    // stored, so each task here has one stored base (and its file) that stays.
    stored(app, ta, tm, n, "base", None, b"base n").await;
    let e = claim(app, tb, tm, n).await;
    let (tx, h) = spawn_upload(app, tb, tm, n, "checkpoint", Some(e), &data);
    tx.send(Bytes::from(data[..1000].to_vec())).await.unwrap();
    wait_for(db, WRITING, 1).await;
    assert_eq!(
        op(app, tb, tm, n, "release", json!({ "leaseEpoch": e }))
            .await
            .status,
        200
    );
    tx.send(Bytes::from(data[1000..].to_vec())).await.unwrap();
    drop(tx);
    assert_eq!(h.await.unwrap().code(), (409, "lease_lost".into()));
    wait_for(db, ALL, 1).await;
    assert_eq!(files(&f.store()).len(), 1);
    // A result whose lease runs out mid-stream.
    let e = claim(app, tb, tm, n).await;
    let (tx, h) = spawn_upload(app, tb, tm, n, "result", Some(e), &data);
    tx.send(Bytes::from(data[..1000].to_vec())).await.unwrap();
    wait_for(db, WRITING, 1).await;
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE id = (SELECT task_uid FROM @@.task_meta WHERE team = $1 AND seq = $2)"))
        .bind(tm).bind(n).execute(&db.pool).await.unwrap();
    let _ = barycenter::sweeper::sweep_once(db).await.unwrap();
    tx.send(Bytes::from(data[1000..].to_vec())).await.unwrap();
    drop(tx);
    assert_eq!(h.await.unwrap().code(), (409, "lease_lost".into()));
    wait_for(db, ALL, 1).await;
    assert_eq!(files(&f.store()).len(), 1);
    // A new base while another account's attempt opens mid-stream.
    let m = bundle_task(app, ta, tm, json!({})).await;
    stored(app, ta, tm, m, "base", None, b"base m").await;
    let (tx, h) = spawn_upload(app, ta, tm, m, "base", None, &data);
    tx.send(Bytes::from(data[..1000].to_vec())).await.unwrap();
    wait_for(db, WRITING, 1).await;
    claim(app, tb, tm, m).await;
    tx.send(Bytes::from(data[1000..].to_vec())).await.unwrap();
    drop(tx);
    assert_eq!(h.await.unwrap().code(), (409, "task_held".into()));
    wait_for(db, ALL, 2).await;
    assert_eq!(files(&f.store()).len(), 2);
}

#[tokio::test]
async fn racing_uploads_pass_max_total_bytes_only_as_far_as_allowed() {
    let Some(url) = pg_url() else { return };
    let f = fx(
        &url,
        Some("max_bytes = 2000\nmax_total_bytes = 2000"),
        |_| {},
    )
    .await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "quota");
    let n = bundle_task(app, ta, tm, json!({})).await;
    let e = claim(app, ta, tm, n).await;
    let (one, two) = (vec![1u8; 1500], vec![2u8; 1500]);
    let (a, b) = tokio::join!(
        upload(app, ta, tm, n, "checkpoint", Some(e), &one),
        upload(app, ta, tm, n, "checkpoint", Some(e), &two),
    );
    let mut codes = vec![a.status.as_u16(), b.status.as_u16()];
    codes.sort();
    assert_eq!(codes, vec![201, 413], "{:?} {:?}", a.json(), b.json());
    assert_eq!(rows(db, "stored").await, 1);
    wait_for(db, ALL, 1).await;
    assert_eq!(files(&f.store()).len(), 1);
    // The account quota over tasks.
    let g = fx(
        &url,
        Some("max_bytes = 2000\naccount_max_bytes = 2000"),
        |_| {},
    )
    .await;
    let (app, ta) = (&g.t.app, &g.ta);
    let x = bundle_task(app, ta, tm, json!({})).await;
    let y = bundle_task(app, ta, tm, json!({})).await;
    stored(app, ta, tm, x, "base", None, &vec![1u8; 1500]).await;
    assert_eq!(
        upload(app, ta, tm, y, "base", None, &vec![1u8; 1000])
            .await
            .code(),
        (413, "account_quota".into())
    );
}

#[tokio::test]
async fn a_dropped_or_stalled_upload_leaves_nothing_and_a_runner_uploads_two_at_once() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some("idle_timeout_secs = 5"), |_| {}).await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "drop");
    let data = vec![3u8; 2000];
    let n = bundle_task(app, ta, tm, json!({})).await;
    let e = claim(app, ta, tm, n).await;
    // Two uploads in progress: a third of the same runner waits its turn.
    let (tx1, h1) = spawn_upload(app, ta, tm, n, "checkpoint", Some(e), &data);
    let (tx2, h2) = spawn_upload(app, ta, tm, n, "checkpoint", Some(e), &vec![4u8; 2000]);
    tx1.send(Bytes::from(data[..1000].to_vec())).await.unwrap();
    tx2.send(Bytes::from(vec![4u8; 1000])).await.unwrap();
    wait_for(db, WRITING, 2).await;
    let r = upload(app, ta, tm, n, "checkpoint", Some(e), b"third").await;
    assert_eq!(r.code(), (429, "too_many_uploads".into()));
    // The client goes away: the handler is dropped, its guard removes the row and the file.
    h1.abort();
    let _ = h1.await;
    wait_for(db, WRITING, 1).await;
    // A stalled body is cut after idle_timeout_secs.
    let r = h2.await.unwrap();
    assert_eq!(r.code(), (408, "upload_stalled".into()));
    drop((tx1, tx2));
    wait_for(db, ALL, 0).await;
    for _ in 0..100 {
        if files(&f.store()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(files(&f.store()).is_empty(), "{:?}", files(&f.store()));
}

#[tokio::test]
async fn an_unmounted_or_unreadable_folder_deletes_nothing() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, db, ta, tm) = (&f.t.app, &f.t.db, &f.ta, "gone");
    let n = bundle_task(app, ta, tm, json!({})).await;
    let id = stored(app, ta, tm, n, "base", None, b"keep me").await;
    let store = f.store();
    // Unmounted: the folder is not there (moved aside). Uploads 503, the cleanup does nothing
    // and never makes the folder again.
    let aside = f.dir.0.join("aside");
    std::fs::rename(&store, &aside).unwrap();
    let r = upload(app, ta, tm, n, "base", None, b"other").await;
    assert_eq!(r.code(), (503, "artifacts_unavailable".into()));
    let c = barycenter::artifacts::cleanup(db).await.unwrap();
    assert!(c.unavailable && !c.ran, "{c:?}");
    assert!(!store.exists(), "the folder was made again");
    // A folder without the marker (an empty mount point): the same.
    std::fs::create_dir(&store).unwrap();
    assert_eq!(
        upload(app, ta, tm, n, "base", None, b"other").await.code(),
        (503, "artifacts_unavailable".into())
    );
    assert!(
        barycenter::artifacts::cleanup(db)
            .await
            .unwrap()
            .unavailable
    );
    // `init` refuses a non-empty folder without the marker, and makes nothing without the
    // explicit setting.
    std::fs::write(store.join("x"), b"x").unwrap();
    assert!(barycenter::artifacts::init(f.t.cfg.artifacts.as_ref().unwrap()).is_err());
    std::fs::remove_dir_all(&store).unwrap();
    let mut no_init = f.t.cfg.artifacts.clone().unwrap();
    no_init.init_if_empty = false;
    assert!(barycenter::artifacts::init(&no_init).is_err());
    assert!(!store.exists());
    std::fs::rename(&aside, &store).unwrap();
    assert_eq!(count(db, ALL).await, 1);
    // An error that is not "not found" (no permission on the fan-out folder): nothing marked.
    let fan = barycenter::artifacts::folder::folder_of(&store, Uuid::parse_str(&id).unwrap());
    let top = fan.parent().unwrap().to_path_buf();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o000)).unwrap();
    let c = barycenter::artifacts::cleanup(db).await.unwrap();
    std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        c.ran && c.unchecked == 1 && c.marked_missing == 0 && c.missing_files == 0,
        "{c:?}"
    );
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM @@.artifacts WHERE missing_since IS NULL"
        )
        .await,
        1
    );
    assert_eq!(download(app, ta, tm, n, &id, None).await.body, b"keep me");
}

#[tokio::test]
async fn server_errors_carry_no_path_and_the_repository_is_locked_after_a_base() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, db, ta, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tc, "lock");
    // A fan-out folder that is a plain file (planted before anything is stored): 500 `internal` without the path or OS text.
    let m = bundle_task(app, ta, tm, json!({})).await;
    for i in 0..=255u8 {
        let p = f.store().join(format!("{i:02x}"));
        if !p.exists() {
            std::fs::write(&p, b"").unwrap();
        }
    }
    let r = upload(app, ta, tm, m, "base", None, b"some base").await;
    assert_eq!(r.code(), (500, "internal".into()));
    let text = String::from_utf8_lossy(&r.body).to_string();
    assert!(
        !text.contains(f.dir.0.to_str().unwrap()) && !text.contains('/'),
        "{text}"
    );
    wait_for(db, WRITING, 0).await;
    wait_for(db, ALL, 0).await;
    for i in 0..=255u8 {
        let _ = std::fs::remove_file(f.store().join(format!("{i:02x}")));
    }
    let decider = format!("lead:{}", f.carol.uid);
    let n = bundle_task(
        app,
        ta,
        tm,
        json!({ "repository": "cosmea", "decider": decider }),
    )
    .await;
    // Before a base, the issuer may still change the repository name; the decider of another
    // account may not (base fields: only the issuer's account repoints the base).
    let r = op(
        app,
        tc,
        tm,
        n,
        "edit",
        json!({ "repository": "cosmea-two" }),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.body.contains("\"forbidden\""), "{}", r.body);
    let r = op(
        app,
        ta,
        tm,
        n,
        "edit",
        json!({ "repository": "cosmea-two" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    stored(app, ta, tm, n, "base", None, b"base").await;
    // After the base: locked for the issuer too (baseRef included), refused to another account.
    for body in [
        json!({ "repository": "elsewhere" }),
        json!({ "workspace": "local" }),
        json!({ "baseRef": "other" }),
    ] {
        let r = op(app, ta, tm, n, "edit", body.clone()).await;
        assert_eq!(r.status, 409, "{body} {}", r.body);
        assert!(r.body.contains("base_stored"), "{}", r.body);
        let r = op(app, tc, tm, n, "edit", body.clone()).await;
        assert_eq!(r.status, 403, "{body} {}", r.body);
    }
}

#[tokio::test]
async fn only_the_issuers_account_changes_repository_workspace_and_base_ref() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url, Some(""), |_| {}).await;
    let (app, db, ta, tc, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tc, "basef");
    // The issuer's account on another runner (another session of the same account).
    let (_, ta2) = runner(db, &f.alice, "phone").await;
    let n = bundle_task(
        app,
        ta,
        tm,
        json!({ "repository": "cosmea", "baseRef": "main", "decider": "any_lead" }),
    )
    .await;
    for (field, value) in [
        ("repository", "attacker"),
        ("workspace", "git"),
        ("baseRef", "secret-branch"),
        ("baseRef", ""),
    ] {
        let r = op(app, tc, tm, n, "edit", json!({ field: value })).await;
        assert_eq!(r.status, 403, "{field} {}", r.body);
        assert!(r.body.contains("\"forbidden\""), "{field} {}", r.body);
        assert!(r.body.contains(field), "{field} {}", r.body);
    }
    // A field sent with its stored value changes nothing and passes; the title still edits.
    let r = op(
        app,
        tc,
        tm,
        n,
        "edit",
        json!({ "repository": "cosmea", "baseRef": "main", "title": "renamed" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let stored_meta: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(&db.s(
        "SELECT repository, workspace, base_ref FROM @@.task_meta WHERE team = $1 AND seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        stored_meta,
        (
            Some("cosmea".into()),
            Some("bundle".into()),
            Some("main".into())
        )
    );
    // The issuer's account, from either runner, may change each one before the base.
    for (tok, body) in [
        (ta, json!({ "baseRef": "dev" })),
        (&ta2, json!({ "repository": "cosmea-two" })),
        (&ta2, json!({ "baseRef": "main" })),
    ] {
        let r = op(app, tok, tm, n, "edit", body.clone()).await;
        assert_eq!(r.status, 200, "{body} {}", r.body);
    }
    // A task with no issuer account (legacy) keeps the decider rule: another lead edits.
    let old = bundle_task(
        app,
        ta,
        tm,
        json!({ "repository": "cosmea", "baseRef": "main", "decider": "any_lead" }),
    )
    .await;
    sqlx::query(
        &db.s("UPDATE @@.task_meta SET issuer_account_uid = NULL WHERE team = $1 AND seq = $2"),
    )
    .bind(tm)
    .bind(old)
    .execute(&db.pool)
    .await
    .unwrap();
    for body in [
        json!({ "repository": "cosmea-two" }),
        json!({ "baseRef": "dev" }),
        json!({ "workspace": "local" }),
    ] {
        let r = op(app, tc, tm, old, "edit", body.clone()).await;
        assert_eq!(r.status, 200, "{body} {}", r.body);
    }
}

#[test]
fn the_root_folder_and_relative_paths_are_refused_as_the_store() {
    for dir in ["/", "relative/store", "/srv/../etc"] {
        let env: std::collections::HashMap<String, String> = [(
            "BARYCENTER_DATABASE_URL".to_string(),
            "postgres://u@127.0.0.1/db".to_string(),
        )]
        .into_iter()
        .collect();
        let text = toml(&format!("[artifacts]\ndir = \"{dir}\"\n"));
        let e = barycenter::config::Config::from_sources(&env, Some(&text), Some("t.toml"))
            .unwrap_err();
        assert!(e.contains("[artifacts] dir"), "{dir}: {e}");
    }
}
