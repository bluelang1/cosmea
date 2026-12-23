//! Piece O (M4g follow-up) against a real PostgreSQL: the board names a suspended or revoked
//! worker only to that account, the task's issuer account and an active admin; `/v1/runners`
//! lists a suspended account's runners only to that account and an active admin.
//!
//! ann issues, wade works (another account), olga is a member with no part in it, zed is an
//! admin, bea is a second worker who stays active. Skipped without `BBARIT_TEST_PG_URL` (a
//! failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::path::PathBuf;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use barycenter::accounts::Account;
use barycenter::board::{run, Job, Who};
use barycenter::changes::{self, NewChange};
use barycenter::db::Db;
use board_store::model::Actor;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;
use tower::ServiceExt;
use uuid::Uuid;

struct TmpDir(PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    let h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ];
    send(app, method, path, &h, body.map(|b| b.to_string())).await
}

/// A request that must succeed; its JSON.
async fn ok(app: &Router, tok: &str, method: &str, path: &str, body: Value) -> Value {
    let body = (method != "GET").then_some(body);
    let r = call(app, tok, method, path, body).await;
    assert!(r.status.is_success(), "{method} {path}: {}", r.body);
    r.json()
}

async fn read(app: &Router, tok: &str, path: &str) -> Value {
    ok(app, tok, "GET", path, Value::Null).await
}

async fn upload(app: &Router, tok: &str, path: &str, data: &[u8]) -> String {
    let sum: String = Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let req = Request::post(path)
        .header("authorization", format!("Bearer {tok}"))
        .header("x-artifact-sha256", sum)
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

async fn set(db: &Db, account: Uuid, assignment: &str) {
    sqlx::query(&db.s(&format!(
        "UPDATE @@.accounts SET {assignment} WHERE uid = $1"
    )))
    .bind(account)
    .execute(&db.pool)
    .await
    .unwrap();
}

const SUSPEND: &str = "suspended_until = now() + interval '1 hour'";
const LIFT: &str = "suspended_until = NULL";
const REVOKE: &str = "revoked_at = now()";

const TEAM: &str = "nebula";

struct F {
    t: T,
    _dir: TmpDir,
    wade: Account,
    wade_r: Uuid,
    bea: Account,
    ta: String,
    tw: String,
    to: String,
    tz: String,
    tb: String,
}

async fn fx(url: &str) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4g-o-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "bc_m4g_views", &extra, |c| c.pause.failures = 0).await;
    barycenter::artifacts::init(t.cfg.artifacts.as_ref().unwrap()).unwrap();
    let ann = account(&t.db, "annissuer", false).await;
    let wade = account(&t.db, "wadeworks", false).await;
    let olga = account(&t.db, "olgaother", false).await;
    let zed = account(&t.db, "zedadmin", true).await;
    let bea = account(&t.db, "beaworks", false).await;
    let (_, ta) = runner(&t.db, &ann, "ann-laptop").await;
    let (wade_r, tw) = runner(&t.db, &wade, "wade-desktop").await;
    let (_, to) = runner(&t.db, &olga, "olga-tablet").await;
    let (_, tz) = runner(&t.db, &zed, "zed-console").await;
    let (_, tb) = runner(&t.db, &bea, "bea-studio").await;
    for tok in [&tw, &tb] {
        let body = json!({ "products": ["claude"], "types": ["implement"], "poolMin": 0, "poolMax": 4,
            "clientVersion": "0.1.0",
            "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true } });
        ok(&t.app, tok, "PUT", "/v1/runner/presence", body).await;
    }
    F {
        t,
        _dir: dir,
        wade,
        wade_r,
        bea,
        ta,
        tw,
        to,
        tz,
        tb,
    }
}

fn task(n: i64, rest: &str) -> String {
    format!("/v1/teams/{TEAM}/tasks/{n}{rest}")
}

/// ann's bundle task claimed by `tok`, with a reported attempt; (number, lease epoch).
async fn worked(f: &F, tok: &str, worker: &str) -> (i64, i64) {
    let app = &f.t.app;
    let body = json!({ "title": "bundle work", "workspace": "bundle", "scope": "any",
        "capability": "code", "review": true });
    let v = ok(app, &f.ta, "POST", &format!("/v1/teams/{TEAM}/tasks"), body).await;
    let n = v["task"]["seq"].as_i64().unwrap();
    upload(app, &f.ta, &task(n, "/artifacts/base"), b"base").await;
    let v = ok(app, tok, "POST", &task(n, "/claim"), json!({})).await;
    let e = v["leaseEpoch"].as_i64().unwrap();
    let body = json!({ "leaseEpoch": e, "workerName": worker, "product": "prod-x", "model": "model-y",
        "started": true, "tokens": { "input": 11, "output": 7 },
        "usage": { "models": [{ "model": "model-y", "tokens": { "input": 11, "output": 7 } }] } });
    ok(app, tok, "POST", &task(n, "/attempt"), body).await;
    (n, e)
}

/// What must not appear in a body that hides wade.
fn traces(f: &F) -> Vec<String> {
    vec![
        f.wade.uid.to_string(),
        f.wade_r.to_string(),
        "wadeworks".into(),
        "wade-desktop".into(),
        "wade-worker".into(),
    ]
}

fn assert_no_trace(f: &F, what: &str, body: &str) {
    for s in traces(f) {
        assert!(!body.contains(&s), "{what} names the worker ({s}): {body}");
    }
}

/// wade's task with every trace a worker leaves on the board; every read that shows one.
async fn everything(f: &F) -> (i64, i64, Vec<String>) {
    let app = &f.t.app;
    let (n, e) = worked(f, &f.tw, "wade-worker").await;
    let cp = upload(
        app,
        &f.tw,
        &task(n, &format!("/artifacts/checkpoint?leaseEpoch={e}")),
        b"checkpoint",
    )
    .await;
    let body = json!({ "leaseEpoch": e, "checkpoint": cp });
    ok(app, &f.tw, "POST", &task(n, "/checks"), body).await;
    let body = json!({ "kind": "note", "text": "a note on the task", "task": n });
    let posts = format!("/v1/teams/{TEAM}/posts");
    ok(app, &f.tw, "POST", &posts, body).await;
    let body = json!({ "leaseEpoch": e, "text": "which way?" });
    ok(app, &f.tw, "POST", &task(n, "/questions"), body).await;
    let reads = vec![
        task(n, ""),
        task(n, "?history=true"),
        task(n, "/attempts"),
        task(n, "/artifacts"),
        task(n, "/checks"),
        task(n, "/questions"),
        format!("/v1/teams/{TEAM}/tasks"),
        format!("/v1/teams/{TEAM}/events"),
        posts,
        "/v1/changes?cursor=0&limit=500".to_string(),
    ];
    (n, e, reads)
}

#[tokio::test]
async fn a_suspended_or_revoked_worker_is_named_only_to_the_issuer_and_an_admin() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (n, _, reads) = everything(&f).await;
    let (m, _) = worked(&f, &f.tb, "bea-worker").await;

    // An active worker: every read names it to a member with no part in the task.
    let mut before = Vec::new();
    for p in &reads {
        let r = call(app, &f.to, "GET", p, None).await;
        assert_eq!(r.status, 200, "{p}: {}", r.body);
        assert!(r.body.contains(&f.wade.uid.to_string()), "{p}: {}", r.body);
        before.push(r.json());
    }
    let full = read(app, &f.to, &task(n, "/attempts")).await;
    let a = &full["attempts"][0];
    assert_eq!(a["account"]["nickname"], "wadeworks");
    assert_eq!(a["runner"]["uid"], f.wade_r.to_string());
    assert_eq!(a["product"], "prod-x");
    let active = read(app, &f.to, &task(m, "/attempts")).await;
    assert_eq!(active["attempts"][0]["account"]["nickname"], "beaworks");

    for (hide, lifted) in [(SUSPEND, true), (REVOKE, false)] {
        set(db, f.wade.uid, hide).await;
        for p in &reads {
            let r = call(app, &f.to, "GET", p, None).await;
            assert_eq!(r.status, 200, "{p}: {}", r.body);
            assert_no_trace(&f, p, &r.body);
            // The issuer and an admin read the same as before.
            for (who, tok) in [("issuer", &f.ta), ("admin", &f.tz)] {
                let r = call(app, tok, "GET", p, None).await;
                assert_eq!(r.status, 200, "{who} {p}: {}", r.body);
                assert!(
                    r.body.contains(&f.wade.uid.to_string()),
                    "{who} {p}: {}",
                    r.body
                );
            }
        }
        for tok in [&f.ta, &f.tz] {
            assert_eq!(read(app, tok, &task(n, "/attempts")).await, full);
        }

        // The other member: null with the key present; everything else unchanged.
        let got = read(app, &f.to, &task(n, "/attempts")).await;
        let mut want = full.clone();
        for k in ["account", "runner", "workerName", "product", "model"] {
            assert!(got["attempts"][0].get(k).is_some(), "{k} stays: {got}");
            want["attempts"][0][k] = Value::Null;
        }
        want["attempts"][0]["usage"]["models"][0]["model"] = Value::Null;
        assert_eq!(got, want);
        assert_eq!(got["attempts"][0]["tokens"]["input"], 11);

        // The task still shows that somebody holds it, and who issued it.
        let v = read(app, &f.to, &task(n, "")).await;
        assert_eq!(
            v["task"]["owner"],
            json!({ "id": null, "name": null, "host": null, "instance": null })
        );
        assert!(v["task"]["issuer"].is_string(), "{v}");

        // An active worker's task is unchanged for everyone, in the same lists too.
        assert_eq!(read(app, &f.to, &task(m, "/attempts")).await, active);
        for p in [
            format!("/v1/teams/{TEAM}/tasks"),
            format!("/v1/teams/{TEAM}/events"),
            "/v1/changes?cursor=0&limit=500".to_string(),
        ] {
            let r = call(app, &f.to, "GET", &p, None).await;
            assert!(r.body.contains(&f.bea.uid.to_string()), "{p}: {}", r.body);
        }

        // MCP answers come from the same reads.
        for (tool, args) in [
            (
                "task_show",
                json!({ "team": TEAM, "seq": n, "history": true }),
            ),
            ("task_list", json!({ "team": TEAM })),
            ("board_read", json!({ "team": TEAM })),
            ("changes_since", json!({ "cursor": 0 })),
        ] {
            let h = vec![
                ("authorization", format!("Bearer {}", f.to)),
                ("content-type", "application/json".into()),
                ("accept", "application/json, text/event-stream".into()),
                ("mcp-protocol-version", "2025-11-25".into()),
            ];
            let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": tool, "arguments": args } });
            let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
            assert_eq!(r.status, 200, "{tool}: {}", r.body);
            assert_ne!(
                r.json()["result"]["isError"],
                json!(true),
                "{tool}: {}",
                r.body
            );
            assert_no_trace(&f, tool, &r.body);
        }

        // The worker account itself: refused by the sign-in; the rule itself hides nothing
        // from it.
        let r = call(app, &f.tw, "GET", &task(n, "/attempts"), None).await;
        assert!(
            r.status == 403 || r.status == 401,
            "{} {}",
            r.status,
            r.body
        );
        let me = Who {
            account: f.wade.uid,
            runner: None,
            actor: Actor {
                id: f.wade.uid.to_string(),
                name: None,
                cli: None,
                host: None,
                root: false,
                human: false,
            },
            instance: format!("session:{}", f.wade.uid),
            admin: false,
            lead_channel: true,
        };
        let job = Job::Attempts {
            team: TEAM.into(),
            seq: n,
        };
        assert_eq!(run(db, &me, "test-self", &job).await.unwrap(), full);

        if lifted {
            // Lifted: every read is as before the suspension.
            set(db, f.wade.uid, LIFT).await;
            for (p, was) in reads.iter().zip(&before) {
                let r = call(app, &f.to, "GET", p, None).await;
                assert!(r.body.contains(&f.wade.uid.to_string()), "{p}: {}", r.body);
                if p.ends_with("/attempts") || p.ends_with("/questions") {
                    assert_eq!(&r.json(), was, "{p}");
                }
            }
            let r = call(app, &f.tw, "GET", &task(n, "/attempts"), None).await;
            assert_eq!(r.json(), full, "the worker itself");
        }
    }
}

/// A lease that ran out names its former holder in the answer's `expired` and in the task's
/// history (`data.ownerId`).
#[tokio::test]
async fn an_expired_lease_does_not_name_a_suspended_holder() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (n, _) = worked(&f, &f.tw, "wade-worker").await;
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(n)
        .execute(&db.pool)
        .await
        .unwrap();
    set(db, f.wade.uid, SUSPEND).await;
    let r = call(app, &f.to, "GET", &format!("/v1/teams/{TEAM}/tasks"), None).await;
    assert_no_trace(&f, "the list that expired it", &r.body);
    let v = r.json();
    assert_eq!(v["expired"][0]["seq"], n, "{v}");
    assert_eq!(v["expired"][0].get("ownerId"), Some(&Value::Null), "{v}");
    let r = call(app, &f.to, "GET", &task(n, "?history=true"), None).await;
    assert_no_trace(&f, "history", &r.body);
    let find = |v: &Value| {
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["action"] == "lease_expired")
            .unwrap()["data"]
            .clone()
    };
    let data = find(&r.json());
    assert_eq!(data["ownerId"], Value::Null);
    assert!(data["leaseUntil"].is_i64(), "the time stays: {data}");
    let v = read(app, &f.ta, &task(n, "?history=true")).await;
    assert_eq!(find(&v)["ownerId"], f.wade.uid.to_string());
}

/// Approval requests come from the issuer account's own runners: the asker is that account.
#[tokio::test]
async fn an_approval_request_does_not_name_a_suspended_asker() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let v = ok(
        app,
        &f.tw,
        "POST",
        &format!("/v1/teams/{TEAM}/tasks"),
        json!({ "title": "own work" }),
    )
    .await;
    let n = v["task"]["seq"].as_i64().unwrap();
    let v = ok(app, &f.tw, "POST", &task(n, "/claim"), json!({})).await;
    let body = json!({ "leaseEpoch": v["leaseEpoch"], "tool": "Bash", "rule": "profile.command_not_allowed",
        "summary": "push the branch", "actionHash": "a".repeat(64) });
    ok(app, &f.tw, "POST", &task(n, "/approvals"), body).await;
    let asker = |v: &Value| v["approvals"][0]["requestedBy"].clone();
    let p = task(n, "/approvals");
    let full = asker(&read(app, &f.to, &p).await);
    assert_eq!(full["account"], f.wade.uid.to_string());
    set(db, f.wade.uid, SUSPEND).await;
    let r = call(app, &f.to, "GET", &p, None).await;
    assert_no_trace(&f, "approvals", &r.body);
    assert_eq!(
        asker(&r.json()),
        json!({ "account": null, "name": null, "runner": null, "runnerName": null })
    );
    assert_eq!(asker(&read(app, &f.tz, &p).await), full, "an admin");
    set(db, f.wade.uid, LIFT).await;
    assert_eq!(asker(&read(app, &f.to, &p).await), full, "lifted");
}

/// The text of an open stream until it holds `id: {last}`.
async fn until(body: &mut Body, text: &mut String, last: i64) {
    let end = format!("id: {last}\n");
    while !text.contains(&end) {
        let frame = tokio::time::timeout(Duration::from_secs(10), body.frame())
            .await
            .expect("a frame within 10 s")
            .expect("the stream goes on")
            .unwrap();
        if let Ok(d) = frame.into_data() {
            text.push_str(&String::from_utf8_lossy(&d));
        }
    }
}

#[tokio::test]
async fn the_stream_reads_the_state_for_every_change_it_sends() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (n, _) = worked(&f, &f.tw, "wade-worker").await;
    let open = |tok: &str| {
        let req = Request::get("/v1/stream?cursor=0")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        async move {
            let res = app.oneshot(req).await.unwrap();
            assert_eq!(res.status(), 200);
            res.into_body()
        }
    };
    let head = || async { changes::head(db, &db.pool).await.unwrap().0 };
    let (mut other, mut issuer) = (open(&f.to).await, open(&f.ta).await);
    let (mut a, mut b) = (String::new(), String::new());
    let h = head().await;
    until(&mut other, &mut a, h).await;
    until(&mut issuer, &mut b, h).await;
    assert!(a.contains(&f.wade.uid.to_string()), "active: {a}");

    // Suspended while the streams are open: the next change by wade is sent without him to
    // olga, with him to ann.
    set(db, f.wade.uid, SUSPEND).await;
    let wade = f.wade.uid;
    tx(db, move |db, c, ctx| {
        Box::pin(async move {
            let one = [NewChange {
                team: TEAM.into(),
                kind: "attempt".into(),
                task: Some(n),
                detail: json!({ "attempt": 1 }),
                ..Default::default()
            }];
            changes::record(db, c, ctx, Some(wade), &one).await.unwrap();
            Ok(())
        })
    })
    .await;
    a.clear();
    b.clear();
    let h = head().await;
    until(&mut other, &mut a, h).await;
    until(&mut issuer, &mut b, h).await;
    assert_no_trace(&f, "the live stream", &a);
    assert!(a.contains("\"actor\":null"), "{a}");
    assert!(b.contains(&wade.to_string()), "the issuer: {b}");

    // A new stream from the start (the table, not the hub).
    let mut again = open(&f.to).await;
    a.clear();
    until(&mut again, &mut a, h).await;
    assert_no_trace(&f, "the resumed stream", &a);
}

/// ann's task that any account's runner may take (`read`, no artifacts); its number.
async fn light(f: &F, more: Value) -> i64 {
    let mut body = json!({ "title": "light work", "scope": "any", "capability": "read" });
    for (k, v) in more.as_object().unwrap() {
        body[k] = v.clone();
    }
    let path = format!("/v1/teams/{TEAM}/tasks");
    let v = ok(&f.t.app, &f.ta, "POST", &path, body).await;
    v["task"]["seq"].as_i64().unwrap()
}

/// `tok` claims #n; the lease epoch.
async fn claim(f: &F, tok: &str, n: i64) -> i64 {
    let v = ok(&f.t.app, tok, "POST", &task(n, "/claim"), json!({})).await;
    v["leaseEpoch"].as_i64().unwrap()
}

async fn release(f: &F, tok: &str, n: i64, epoch: i64) {
    let body = json!({ "leaseEpoch": epoch });
    ok(&f.t.app, tok, "POST", &task(n, "/release"), body).await;
}

/// The store filters posts on the real author: a filter that names a hidden account must not
/// tell which of the masked posts are its.
#[tokio::test]
async fn an_author_filter_does_not_find_a_hidden_accounts_posts() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let n = light(&f, json!({})).await;
    let e = claim(&f, &f.tw, n).await;
    let posts = format!("/v1/teams/{TEAM}/posts");
    for tok in [&f.tw, &f.tb] {
        let body = json!({ "kind": "note", "text": "a note", "task": n });
        ok(app, tok, "POST", &posts, body).await;
    }
    release(&f, &f.tw, n, e).await;
    let wade = f.wade.uid.to_string();
    let values = [
        wade.clone(),
        "wadeworks".into(),
        "WadeWorks".into(),
        "%20wadeworks%20".into(),
    ];
    let author = |v: &str| format!("{posts}?author={v}");
    let without = |v: &str| format!("{posts}?excludeAuthor={v}");
    let found = |v: &Value| v["matched"].as_i64().unwrap();
    for v in &values {
        assert_eq!(found(&read(app, &f.to, &author(v)).await), 1, "active: {v}");
    }
    assert_eq!(found(&read(app, &f.to, &without(&wade)).await), 1);

    set(db, f.wade.uid, SUSPEND).await;
    let nobody = read(app, &f.to, &author("nobody-at-all")).await;
    let everybody = read(app, &f.to, &posts).await;
    assert_eq!((found(&nobody), found(&everybody)), (0, 2));
    // The issuer sees wade on this task, but a filter spans the team: it is not exempt.
    for (who, tok) in [("other", &f.to), ("issuer", &f.ta)] {
        let everybody = read(app, tok, &posts).await;
        for v in &values {
            assert_eq!(read(app, tok, &author(v)).await, nobody, "{who} {v}");
            assert_eq!(read(app, tok, &without(v)).await, everybody, "{who} {v}");
        }
    }
    // The other reader's own filters and an active author's still work; so do an admin's.
    let bea = f.bea.uid.to_string();
    assert_eq!(found(&read(app, &f.to, &author(&bea)).await), 1);
    assert_eq!(found(&read(app, &f.to, &without(&bea)).await), 1);
    assert_eq!(found(&read(app, &f.tz, &author(&wade)).await), 1, "admin");
    assert_eq!(found(&read(app, &f.tz, &without(&wade)).await), 1, "admin");
    let h = vec![
        ("authorization", format!("Bearer {}", f.to)),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", "2025-11-25".into()),
    ];
    let mcp = |author: String| {
        let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
            "name": "board_read", "arguments": { "team": TEAM, "author": author } } });
        let h = h.clone();
        async move {
            let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
            assert_ne!(r.json()["result"]["isError"], json!(true), "{}", r.body);
            r.body
        }
    };
    assert_eq!(mcp(wade.clone()).await, mcp("nobody-at-all".into()).await);
    assert_ne!(mcp(bea).await, mcp("nobody-at-all".into()).await);

    set(db, f.wade.uid, LIFT).await;
    assert_eq!(found(&read(app, &f.to, &author(&wade)).await), 1, "lifted");
}

/// Everything wade can leave in the change log on tasks he worked on: claims, a question he
/// answered, an approval he decided, a supervision that ended because he claimed the task.
#[tokio::test]
async fn no_change_row_names_a_suspended_worker_in_its_detail() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let lead = json!({ "decider": "any_lead" });

    // wade had the task before; bea asks, wade answers.
    let n = light(&f, lead.clone()).await;
    let e = claim(&f, &f.tw, n).await;
    release(&f, &f.tw, n, e).await;
    let e = claim(&f, &f.tb, n).await;
    let body = json!({ "leaseEpoch": e, "text": "which way?" });
    let v = ok(app, &f.tb, "POST", &task(n, "/questions"), body).await;
    let answer = task(n, &format!("/questions/{}/answer", v["question"]["id"]));
    ok(app, &f.tw, "POST", &answer, json!({ "text": "left" })).await;

    // The same with ann's own attempt and an approval request.
    let n = light(&f, lead.clone()).await;
    let e = claim(&f, &f.tw, n).await;
    release(&f, &f.tw, n, e).await;
    let e = claim(&f, &f.ta, n).await;
    let body = json!({ "leaseEpoch": e, "tool": "Bash", "rule": "profile.command_not_allowed",
        "summary": "make", "actionHash": "a".repeat(64) });
    let v = ok(app, &f.ta, "POST", &task(n, "/approvals"), body).await;
    let decide = format!("/v1/approvals/{}/decide", v["approval"]["id"]);
    let body = json!({ "decision": "approve" });
    ok(app, &f.tw, "POST", &decide, body).await;

    // wade supervises a task, then claims it himself; on another he supervises after his work.
    let n = light(&f, lead.clone()).await;
    let take = json!({ "action": "take" });
    ok(app, &f.tw, "POST", &task(n, "/supervise"), take.clone()).await;
    claim(&f, &f.tw, n).await;
    let m = light(&f, lead).await;
    let e = claim(&f, &f.tw, m).await;
    release(&f, &f.tw, m, e).await;
    ok(app, &f.tw, "POST", &task(m, "/supervise"), take.clone()).await;

    let p = "/v1/changes?cursor=0&limit=500";
    let details = |v: &Value| -> Vec<Value> {
        let keys = ["supervisor", "answeredBy", "decidedBy"];
        let list = v["changes"].as_array().unwrap();
        list.iter()
            .map(|c| c["detail"].clone())
            .filter(|d| keys.iter().any(|k| d.get(k).is_some()))
            .collect()
    };
    let before = read(app, &f.to, p).await;
    let named = details(&before);
    assert_eq!(named.len(), 5, "{named:?}");
    for d in &named {
        assert!(d.to_string().contains(&f.wade.uid.to_string()), "{d}");
    }
    assert!(named.iter().any(|d| d["reason"] == "holder_claimed"));
    // A refusal names the supervisor by nickname only.
    let r = call(
        app,
        &f.to,
        "POST",
        &task(m, "/supervise"),
        Some(take.clone()),
    )
    .await;
    assert_eq!(r.json()["error"], "supervised_by_other", "{}", r.body);
    assert!(r.body.contains("wadeworks"), "{}", r.body);

    set(db, f.wade.uid, SUSPEND).await;
    let r = call(app, &f.to, "GET", p, None).await;
    assert_no_trace(&f, "the change log", &r.body);
    let now = details(&r.json());
    assert_eq!(now.len(), named.len());
    for (d, was) in now.iter().zip(&named) {
        // The same keys and the same facts; only the account is null.
        let mut want = was.clone();
        for k in ["supervisor", "name", "answeredBy", "decidedBy"] {
            if let Some(x) = want.get_mut(k) {
                *x = Value::Null;
            }
        }
        assert_eq!(d, &want);
    }
    assert_eq!(details(&read(app, &f.tz, p).await), named, "an admin");
    assert_eq!(details(&read(app, &f.ta, p).await), named, "the issuer");
    // The live lease on the task itself, and the refusal.
    let r = call(app, &f.to, "GET", &task(m, ""), None).await;
    assert_no_trace(&f, "the supervised task", &r.body);
    let r = call(app, &f.to, "POST", &task(m, "/supervise"), Some(take)).await;
    assert_no_trace(&f, "the supervision refusal", &r.body);
}

/// The store's refusals name the task's holder; a refusal is an answer like any other.
#[tokio::test]
async fn a_refusal_does_not_name_a_suspended_holder() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let held = light(&f, json!({ "review": true })).await;
    claim(&f, &f.tw, held).await;
    let review = light(&f, json!({ "review": true })).await;
    let e = claim(&f, &f.tw, review).await;
    let body = json!({ "leaseEpoch": e, "result": { "summary": "done" } });
    ok(app, &f.tw, "POST", &task(review, "/submit"), body).await;
    let wade = f.wade.uid.to_string();
    let path = task(review, "/claim");
    let was = call(app, &f.tb, "POST", &path, Some(json!({}))).await;
    assert_eq!(was.status, 409, "{}", was.body);
    assert!(was.body.contains(&wade), "an active holder: {}", was.body);

    set(db, f.wade.uid, SUSPEND).await;
    for (n, text) in [
        (held, "is already claimed by another account"),
        (
            review,
            "is already in review (submitted by another account)",
        ),
    ] {
        let r = call(app, &f.tb, "POST", &task(n, "/claim"), Some(json!({}))).await;
        assert_eq!(
            (r.status, &r.json()["error"]),
            (was.status, &was.json()["error"])
        );
        assert_eq!(r.json()["message"], format!("#{n} {text}"));
    }
    // Every other task write by a member with no part in the task.
    let body = json!({ "leaseEpoch": 1, "reason": "r", "title": "t", "action": "take",
        "result": { "summary": "s" }, "text": "t" });
    let mut refused = 0;
    for n in [held, review] {
        for op in [
            "claim",
            "block",
            "unblock",
            "release",
            "submit",
            "done",
            "fail",
            "approve",
            "reject",
            "retry",
            "reopen",
            "cancel",
            "edit",
            "force-release",
            "supervise",
            "questions",
            "attempt",
        ] {
            // Each operation takes only its own fields: with and without them.
            for body in [json!({}), json!({ "leaseEpoch": 1 }), body.clone()] {
                for tok in [&f.to, &f.tb] {
                    let p = task(n, &format!("/{op}"));
                    let r = call(app, tok, "POST", &p, Some(body.clone())).await;
                    assert!(!r.status.is_success(), "{op}: {}", r.body);
                    assert_no_trace(&f, op, &r.body);
                    refused += i32::from(r.body.contains("another account"));
                }
            }
        }
    }
    assert!(refused > 4, "the store's texts were reached: {refused}");

    // The text kept with an idempotency key is the one that was sent.
    let h = vec![
        ("authorization", format!("Bearer {}", f.tb)),
        ("content-type", "application/json".into()),
        ("idempotency-key", "refused-claim-1".into()),
    ];
    let first = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(first.status, 409, "{}", first.body);
    assert_no_trace(&f, "the keyed refusal", &first.body);
    let again = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(again.body, first.body);
    let kept: Vec<String> = sqlx::query_scalar(
        &db.s("SELECT convert_from(response, 'UTF8') FROM @@.idempotency_keys WHERE status = 409"),
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(kept, vec![first.body.clone()]);

    // The issuer and an admin read the whole text; so does everybody once it is lifted.
    let r = call(app, &f.ta, "POST", &path, Some(json!({}))).await;
    assert_eq!(r.json()["message"], was.json()["message"], "the issuer");
    set(db, f.wade.uid, LIFT).await;
    let r = call(app, &f.tb, "POST", &path, Some(json!({}))).await;
    assert_eq!(r.json()["message"], was.json()["message"], "lifted");
}

/// One change wakes every stream; together they take at most `STREAM_MASK_SLOTS` pool
/// connections to read account states, so requests still get one.
#[tokio::test]
async fn streams_share_a_few_connections_to_read_account_states() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let n = light(&f, json!({})).await;
    let e = claim(&f, &f.tw, n).await;
    release(&f, &f.tw, n, e).await;
    set(db, f.wade.uid, SUSPEND).await;
    let start = changes::head(db, &db.pool).await.unwrap().0;
    let mut streams = Vec::new();
    for tok in [&f.to, &f.ta, &f.tb] {
        for _ in 0..4 {
            let req = Request::get(format!("/v1/stream?cursor={start}"))
                .header("authorization", format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), 200);
            streams.push(res.into_body());
        }
    }
    // The first frame ("ready") of each: all are open and caught up or about to be.
    for s in &mut streams {
        s.frame().await.unwrap().unwrap();
    }
    // Every masking read of a suspended actor looks at the attempts: hold it there.
    let mut lock = db.pool.begin().await.unwrap();
    sqlx::query(&db.s("LOCK TABLE @@.task_attempts IN ACCESS EXCLUSIVE MODE"))
        .execute(&mut *lock)
        .await
        .unwrap();
    let wade = f.wade.uid;
    tx(db, move |db, c, ctx| {
        Box::pin(async move {
            let one = [NewChange {
                team: TEAM.into(),
                kind: "attempt".into(),
                task: Some(n),
                ..Default::default()
            }];
            changes::record(db, c, ctx, Some(wade), &one).await.unwrap();
            Ok(())
        })
    })
    .await;
    let waiting = || async {
        // Outside the pool's sight: the sessions that wait for the lock.
        count(
            db,
            "SELECT count(*) FROM pg_locks l WHERE NOT l.granted
               AND l.relation = '@@.task_attempts'::regclass",
        )
        .await
    };
    let mut most = 0;
    for _ in 0..20 {
        most = most.max(waiting().await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(most, changes::STREAM_MASK_SLOTS as i64, "of 12 streams");
    // A request that does not need the locked table is served meanwhile.
    read(app, &f.to, "/v1/runners").await;
    lock.rollback().await.unwrap();
    let h = changes::head(db, &db.pool).await.unwrap().0;
    for s in &mut streams {
        let mut text = String::new();
        until(s, &mut text, h).await;
    }
}

/// Decisions of this piece, pinned:a post on no task keeps its author, and an account that
/// only issued a task is still shown as its issuer.
#[tokio::test]
async fn a_suspended_account_is_still_named_where_it_is_not_a_tasks_worker() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let v = ok(
        app,
        &f.tw,
        "POST",
        &format!("/v1/teams/{TEAM}/tasks"),
        json!({ "title": "issued only" }),
    )
    .await;
    let n = v["task"]["seq"].as_i64().unwrap();
    let posts = format!("/v1/teams/{TEAM}/posts");
    ok(
        app,
        &f.tw,
        "POST",
        &posts,
        json!({ "kind": "note", "text": "hello all" }),
    )
    .await;
    let was = (
        read(app, &f.to, &task(n, "?history=true")).await,
        read(app, &f.to, &posts).await,
    );
    set(db, f.wade.uid, SUSPEND).await;
    assert_eq!(read(app, &f.to, &task(n, "?history=true")).await, was.0);
    assert_eq!(read(app, &f.to, &posts).await, was.1);
}

#[tokio::test]
async fn runners_of_a_suspended_account_are_listed_to_an_admin_only() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let listed = |tok: &str| {
        let (app, tok) = (app.clone(), tok.to_string());
        async move {
            let r = call(&app, &tok, "GET", "/v1/runners", None).await;
            assert_eq!(r.status, 200, "{}", r.body);
            r.body
        }
    };
    let (wade_r, bea) = (f.wade_r.to_string(), f.bea.uid.to_string());
    let body = listed(&f.to).await;
    assert!(body.contains(&wade_r) && body.contains(&bea), "{body}");

    set(db, f.wade.uid, SUSPEND).await;
    for tok in [&f.to, &f.ta] {
        let body = listed(tok).await;
        assert_no_trace(&f, "/v1/runners", &body);
        assert!(body.contains(&bea), "an active account's stays: {body}");
    }
    let body = listed(&f.tz).await;
    assert!(body.contains(&wade_r) && body.contains(&bea), "{body}");
    // A suspended admin is refused, as everywhere.
    set(db, f.wade.uid, LIFT).await;
    let body = listed(&f.to).await;
    assert!(body.contains(&wade_r), "listed again: {body}");

    // Revoked: hidden from everyone, the admin included (as before this piece).
    set(db, f.wade.uid, REVOKE).await;
    for tok in [&f.to, &f.tz] {
        assert_no_trace(&f, "/v1/runners", &listed(tok).await);
    }
}
