//! Stage M1e against a real PostgreSQL: task type and decider (decision rights), attempts
//! with the lease epoch, lifecycle times, the gravity ledger, board text rules and origin.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::sync::Arc;

use axum::Router;
use barycenter::accounts::{self, Account, Actor};
use barycenter::db::Db;
use serde_json::{json, Value};
use sqlx::Connection;
use support::*;
use tokio::sync::Barrier;

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

/// One MCP tool call (a lead agent's channel) with `tok`; returns the call's result.
async fn tool(app: &Router, tok: &str, name: &str, args: Value) -> Value {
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

/// Add a task; returns its number.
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

/// Claim; returns the lease epoch.
async fn claim(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["attemptId"].is_number(), "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

/// Claim and submit (the task needs review).
async fn work(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let e = claim(app, tok, team, seq).await;
    let r = op(
        app,
        tok,
        team,
        seq,
        "submit",
        json!({ "result": { "summary": "did it" }, "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    e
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

fn st(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
}

async fn gravity_kinds(db: &Db) -> Vec<(String, String)> {
    sqlx::query_as(&db.s(
        "SELECT g.kind, a.nickname FROM @@.gravity_events g JOIN @@.accounts a ON a.uid = g.account_uid ORDER BY g.id",
    ))
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

struct Four {
    alice: (Account, String),
    bob: (Account, String),
    carol: (Account, String),
    dave: (Account, String),
}

async fn four(t: &T) -> Four {
    let mut out = Vec::new();
    for (n, r) in [
        ("alice", "laptop"),
        ("bob", "desktop"),
        ("carol", "studio"),
        ("dave", "server"),
    ] {
        let a = account(&t.db, n, false).await;
        let (_, tok) = runner(&t.db, &a, r).await;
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

/// Every row of the rights table in notes-m1e.md.
#[tokio::test]
async fn the_decider_table_row_by_row() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let (ta, tb, tc, td) = (&f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let app = &t.app;
    let tm = "rights";
    let review = |extra: Value| {
        let mut b = json!({ "title": "x", "review": true, "type": "implement" });
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };

    // approve, decider issuer (the default): another member is refused (M1d allowed it),
    // the worker is refused, the issuer approves.
    let n1 = add(app, ta, tm, review(json!({}))).await;
    assert_eq!(show(app, ta, tm, n1).await["decider"], "issuer");
    work(app, tb, tm, n1).await;
    assert_eq!(
        st(&op(app, tc, tm, n1, "approve", json!({})).await),
        (403, "forbidden".into())
    );
    assert_eq!(op(app, tb, tm, n1, "approve", json!({})).await.status, 403);
    assert_eq!(op(app, ta, tm, n1, "approve", json!({})).await.status, 200);

    // reject, decider issuer.
    let n2 = add(app, ta, tm, review(json!({}))).await;
    work(app, tb, tm, n2).await;
    let r = op(app, tc, tm, n2, "reject", json!({ "reason": "no" })).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.json()["message"].as_str().unwrap().contains("decider"));
    let r = op(app, ta, tm, n2, "reject", json!({ "reason": "redo" })).await;
    assert_eq!(r.status, 200, "{}", r.body);

    // decider any_lead: any account but the worker.
    let n3 = add(app, ta, tm, review(json!({ "decider": "any_lead" }))).await;
    work(app, tb, tm, n3).await;
    assert_eq!(op(app, tb, tm, n3, "approve", json!({})).await.status, 403);
    assert_eq!(op(app, tc, tm, n3, "approve", json!({})).await.status, 200);

    // decider lead:<dave>: the issuer is not the decider.
    let dave = f.dave.0.uid;
    let n4 = add(
        app,
        ta,
        tm,
        review(json!({ "decider": format!("lead:{dave}") })),
    )
    .await;
    work(app, tb, tm, n4).await;
    assert_eq!(op(app, ta, tm, n4, "approve", json!({})).await.status, 403);
    assert_eq!(op(app, td, tm, n4, "approve", json!({})).await.status, 200);

    // reopen a done task: decider only, never the worker; the store is told root for it.
    assert_eq!(op(app, tb, tm, n3, "reopen", json!({})).await.status, 403);
    assert_eq!(op(app, tc, tm, n1, "reopen", json!({})).await.status, 403);
    assert_eq!(op(app, td, tm, n3, "reopen", json!({})).await.status, 200);
    assert_eq!(op(app, ta, tm, n1, "reopen", json!({})).await.status, 200);

    // edit of a finished task (#4 done, decider dave): the creator is refused, dave edits.
    assert_eq!(
        op(app, ta, tm, n4, "edit", json!({ "title": "y" }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, tb, tm, n4, "edit", json!({ "title": "y" }))
            .await
            .status,
        403
    );
    let r = op(app, td, tm, n4, "edit", json!({ "title": "renamed" })).await;
    assert_eq!(r.status, 200, "{}", r.body);

    // retry within the limit: any member (M1d); past the limit: the decider only. Since M3b
    // the limit is reached by failed attempts (maxAttempts 2: the second failure discards the
    // task, and a discarded task is retried by its decider only).
    let n5 = add(app, ta, tm, json!({ "title": "flaky", "maxAttempts": 2 })).await;
    let e = claim(app, tb, tm, n5).await;
    let fail = json!({ "error": "boom", "leaseEpoch": e });
    assert_eq!(op(app, tb, tm, n5, "fail", fail).await.status, 200);
    assert_eq!(op(app, tc, tm, n5, "retry", json!({})).await.status, 200);
    let e = claim(app, tb, tm, n5).await;
    let fail = json!({ "error": "boom", "leaseEpoch": e });
    assert_eq!(op(app, tb, tm, n5, "fail", fail).await.status, 200);
    assert_eq!(op(app, tc, tm, n5, "retry", json!({})).await.status, 403);
    assert_eq!(op(app, tb, tm, n5, "retry", json!({})).await.status, 403);
    assert_eq!(op(app, ta, tm, n5, "retry", json!({})).await.status, 200);

    // cancel: the creator may (M1d); someone else's task only by its decider, not its worker.
    let n6 = add(app, ta, tm, json!({ "title": "spare" })).await;
    assert_eq!(op(app, tc, tm, n6, "cancel", json!({})).await.status, 403);
    assert_eq!(op(app, ta, tm, n6, "cancel", json!({})).await.status, 200);
    let n7 = add(
        app,
        ta,
        tm,
        json!({ "title": "big", "decider": format!("lead:{dave}") }),
    )
    .await;
    claim(app, tb, tm, n7).await;
    assert_eq!(op(app, tc, tm, n7, "cancel", json!({})).await.status, 403);
    assert_eq!(op(app, tb, tm, n7, "cancel", json!({})).await.status, 403);
    let r = op(app, td, tm, n7, "cancel", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);

    // change of the review setting and of the decider: the decider only.
    let n8 = add(app, ta, tm, json!({ "title": "settings" })).await;
    assert_eq!(
        op(app, tc, tm, n8, "edit", json!({ "review": true }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, ta, tm, n8, "edit", json!({ "review": true }))
            .await
            .status,
        200
    );
    assert_eq!(
        op(app, tc, tm, n8, "edit", json!({ "decider": "any_lead" }))
            .await
            .status,
        403
    );
    let before = show(app, ta, tm, n8).await["version"].clone();
    let r = op(
        app,
        ta,
        tm,
        n8,
        "edit",
        json!({ "decider": "any_lead", "type": "test" }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["decider"], "any_lead");
    assert_eq!(r.json()["task"]["type"], "test");
    assert_eq!(
        r.json()["task"]["version"],
        before,
        "the store's row is untouched"
    );
    // Now any lead may change the review setting.
    assert_eq!(
        op(app, tc, tm, n8, "edit", json!({ "review": false }))
            .await
            .status,
        200
    );

    // Refused shapes of the fields themselves.
    for (body, want) in [
        (
            json!({ "title": "g", "decider": "group:core" }),
            "not available yet",
        ),
        (
            json!({ "title": "g", "decider": format!("lead:{}", uuid::Uuid::new_v4()) }),
            "not an account",
        ),
        (json!({ "title": "g", "type": "chore" }), "invalid type"),
    ] {
        let r = call(
            app,
            ta,
            "POST",
            &format!("/v1/teams/{tm}/tasks"),
            Some(body),
        )
        .await;
        assert_eq!(r.status, 422, "{}", r.body);
        assert!(
            r.json()["message"].as_str().unwrap().contains(want),
            "{}",
            r.body
        );
    }
    let r = op(app, ta, tm, n8, "approve", json!({ "decider": "any_lead" })).await;
    assert_eq!(r.status, 422, "{}", r.body);
}

#[tokio::test]
async fn self_approval_is_refused_in_every_shape() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (alice, ta) = (&f.alice.0, &f.alice.1);
    let (bob, tb) = (&f.bob.0, &f.bob.1);
    let tm = "selfie";

    // The issuer did the work itself (decider issuer): the issuer may decide on it (see
    // `the_issuer_decides_on_its_own_accounts_work`); here another account takes the fallback.
    let n = add(app, ta, tm, json!({ "title": "mine", "review": true })).await;
    work(app, ta, tm, n).await;
    let sa = session(&t.db, alice, "browser").await;
    let n_self = n;
    // Others may not edit, cancel or change the decider of it (only approve/reject widen).
    for (o, body) in [
        ("edit", json!({ "title": "taken over" })),
        ("edit", json!({ "decider": "any_lead" })),
        ("edit", json!({ "type": "test" })),
        ("cancel", json!({})),
    ] {
        let r = op(app, tb, tm, n_self, o, body.clone()).await;
        assert_eq!(r.status, 403, "{o} {body}: {}", r.body);
    }

    // any_lead, worked by bob: bob's own runner, second runner and session are refused.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "theirs", "review": true, "decider": "any_lead" }),
    )
    .await;
    work(app, tb, tm, n).await;
    let (_, tb2) = runner(&t.db, bob, "spare").await;
    let sb = session(&t.db, bob, "browser").await;
    assert_eq!(op(app, tb, tm, n, "approve", json!({})).await.status, 403);
    assert_eq!(
        op(app, &tb2, tm, n, "reject", json!({ "reason": "x" }))
            .await
            .status,
        403
    );
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/approve"),
        &session_headers(&sb),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    // The issuer's session approves (a person: origin of the decision does not matter).
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/approve"),
        &session_headers(&sa),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Gravity: one approval about bob, one review about alice; refusals wrote none.
    assert_eq!(
        gravity_kinds(&t.db).await,
        vec![
            ("work_approved".to_string(), "bob".to_string()),
            ("review_done".to_string(), "alice".to_string())
        ]
    );
    let detail: Value = sqlx::query_scalar(
        &t.db
            .s("SELECT detail FROM @@.gravity_events WHERE kind = 'work_approved'"),
    )
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(detail["approverIsIssuer"], true, "{detail}");
    assert!(detail["durationMs"].is_number(), "{detail}");
    assert!(detail["tokens"]["total"].is_number(), "{detail}");
    // A suspended decider is refused before anything (auth).
    let admin = account(&t.db, "root-admin", true).await;
    let until = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    let carol = f.carol.0.uid;
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "late", "review": true, "decider": "any_lead" }),
    )
    .await;
    work(app, tb, tm, n).await;
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::suspend(
                db,
                c,
                ctx,
                Actor {
                    account: Some(admin.uid),
                    runner: None,
                },
                carol,
                until,
                "testing",
            )
            .await
        })
    })
    .await;
    assert_eq!(
        op(app, &f.carol.1, tm, n, "approve", json!({}))
            .await
            .status,
        403
    );
    assert_eq!(show(app, ta, tm, n).await["state"], "review");

    // The issuer-is-worker submission: any other active account approves it, recorded as a
    // fallback; afterwards reopening stays refused for the others and for the worker.
    let r = op(app, &f.dave.1, tm, n_self, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (detail, audit): (Value, Value) = sqlx::query_as(&t.db.s(
        "SELECT g.detail, (SELECT a.detail FROM @@.audit_log a WHERE a.action = 'board.task.approve'
                           ORDER BY a.id DESC LIMIT 1)
         FROM @@.gravity_events g WHERE g.kind = 'work_approved' ORDER BY g.id DESC LIMIT 1",
    ))
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(detail["deciderFallback"], "decider_is_worker", "{detail}");
    assert_eq!(audit["deciderFallback"], "decider_is_worker", "{audit}");
    assert_eq!(
        op(app, &f.dave.1, tm, n_self, "reopen", json!({}))
            .await
            .status,
        403
    );
    // The issuer (its own decider) reopens what its own account did, marked as such: from its
    // browser session, not with its runner's token on the plain API.
    let r = op(app, ta, tm, n_self, "reopen", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n_self}/reopen"),
        &session_headers(&sa),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["selfDecided"], true, "{}", r.body);
}

#[tokio::test]
async fn the_issuer_decides_on_its_own_accounts_work() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (alice, ta) = (&f.alice.0, &f.alice.1);
    let tb = &f.bob.1;
    let tm = "solo";
    let sa = session(&t.db, alice, "browser").await;
    let marks = |db: &barycenter::db::Db, kind: &'static str| {
        let q =
            db.s(&format!(
            "SELECT g.detail, (SELECT a.detail FROM @@.audit_log a WHERE a.action = 'board.task.{}'
                               ORDER BY a.id DESC LIMIT 1)
             FROM @@.gravity_events g WHERE g.kind = '{kind}' ORDER BY g.id DESC LIMIT 1",
            if kind == "work_approved" { "approve" } else { "reject" }
        ));
        let pool = db.pool.clone();
        async move {
            sqlx::query_as::<_, (Value, Value)>(&q)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    for decider in ["issuer", "any_lead", &format!("lead:{}", alice.uid)] {
        // One account: it issued the task and its runner did the work.
        let n = add(
            app,
            ta,
            tm,
            json!({ "title": "mine", "review": true, "decider": decider }),
        )
        .await;
        work(app, ta, tm, n).await;
        // The runner's token on the plain API: the old refusal, for every decision verb.
        for (verb, body) in [
            ("approve", json!({})),
            ("reject", json!({ "reason": "x" })),
            ("supervise", json!({ "action": "take" })),
        ] {
            let r = op(app, ta, tm, n, verb, body).await;
            assert_eq!(r.status, 403, "{decider} {verb}: {}", r.body);
            assert!(
                r.json()["message"]
                    .as_str()
                    .unwrap()
                    .contains("your own work"),
                "{}",
                r.body
            );
        }
        // The same token through the MCP endpoint (a lead agent's call) rejects.
        let r = tool(
            app,
            ta,
            "task_reject",
            json!({ "team": tm, "seq": n, "reason": "redo" }),
        )
        .await;
        assert_eq!(r["isError"], false, "{decider}: {r}");
        assert_eq!(show(app, ta, tm, n).await["state"], "open");
        let (detail, audit) = marks(&t.db, "work_rejected").await;
        assert_eq!(detail["selfDecided"], true, "{detail}");
        assert_eq!(audit["selfDecided"], true, "{audit}");
        // Done again, then approved from the issuer's browser session.
        work(app, ta, tm, n).await;
        let r = send(
            app,
            "POST",
            &format!("/v1/teams/{tm}/tasks/{n}/approve"),
            &session_headers(&sa),
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{decider}: {}", r.body);
        assert_eq!(r.json()["selfDecided"], true, "{}", r.body);
        assert_eq!(show(app, ta, tm, n).await["state"], "done");
        let (detail, audit) = marks(&t.db, "work_approved").await;
        assert_eq!(detail["selfDecided"], true, "{detail}");
        assert_eq!(audit["selfDecided"], true, "{audit}");
        // The store's event names the account, never its "person": the flag that passes the
        // store's own-work check is not stored (a store change that stores it fails here).
        let (id, name): (String, Option<String>) = sqlx::query_as(&t.db.s(
            "SELECT e.actor_id, e.actor_name FROM @@.task_events e JOIN @@.task_meta m ON m.task_uid = e.task_id
             WHERE m.team = $1 AND m.seq = $2 AND e.action = 'approve' ORDER BY e.ts DESC LIMIT 1",
        ))
        .bind(tm)
        .bind(n)
        .fetch_one(&t.db.pool)
        .await
        .unwrap();
        assert_eq!(id, alice.uid.to_string());
        assert_eq!(name.as_deref(), Some("alice"));
    }
    // Supervision on the lead channel is marked too.
    let n = add(app, ta, tm, json!({ "title": "watched", "review": true })).await;
    work(app, ta, tm, n).await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/supervise"),
        &session_headers(&sa),
        Some(json!({ "action": "take" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let audit: Value = sqlx::query_scalar(&t.db.s(
        "SELECT detail FROM @@.audit_log WHERE action = 'board.task.supervise' ORDER BY id DESC LIMIT 1",
    ))
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(audit["selfDecided"], true, "{audit}");
    // A foreign worker never decides on what it did for the issuer: the old refusal.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "theirs", "review": true, "decider": "any_lead" }),
    )
    .await;
    work(app, tb, tm, n).await;
    let r = op(app, tb, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("your own work"));
    // A named lead that is not the issuer decides; the issuer that did the work may not.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "led", "review": true, "decider": format!("lead:{}", f.bob.0.uid) }),
    )
    .await;
    work(app, ta, tm, n).await;
    let r = op(app, ta, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("your own work"));
    let r = op(app, tb, tm, n, "approve", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json().get("selfDecided").is_none(), "{}", r.body);
}

#[tokio::test]
async fn the_issuer_retries_its_own_work_on_the_lead_channel_within_the_other_rules() {
    let Some(url) = pg_url() else { return };
    let t = setup_open_with(&url, "bc_m1e", "", |cfg| {
        cfg.supervise_lease_secs = 600;
        cfg.supervise_hold_max_secs = 1200;
    })
    .await;
    let f = four(&t).await;
    let app = &t.app;
    let (alice, ta) = (&f.alice.0, &f.alice.1);
    let tm = "solo2";
    let sa = session(&t.db, alice, "browser").await;
    let as_session = |verb: &'static str, n: i64, body: Value| {
        let (app, h) = (app.clone(), session_headers(&sa));
        async move {
            let path = format!("/v1/teams/{tm}/tasks/{n}/{verb}");
            send(&app, "POST", &path, &h, Some(body.to_string())).await
        }
    };
    let fail = |n: i64, e: i64| {
        let app = app.clone();
        let ta = ta.clone();
        async move {
            let r = op(
                &app,
                &ta,
                tm,
                n,
                "fail",
                json!({ "error": "broke", "leaseEpoch": e }),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.body);
        }
    };

    // Retry past maxAttempts over HTTP: two rejections use the attempts, then a failure.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "twice", "review": true, "maxAttempts": 2 }),
    )
    .await;
    for _ in 0..2 {
        work(app, ta, tm, n).await;
        let r = as_session("reject", n, json!({ "reason": "redo" })).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let e = claim(app, ta, tm, n).await;
    fail(n, e).await;
    let s = show(app, ta, tm, n).await;
    assert_eq!(
        (s["state"].as_str(), s["discarded"].is_null()),
        (Some("failed"), true),
        "{s}"
    );
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.body.contains("your own work"), "{}", r.body);
    let r = as_session("retry", n, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["selfDecided"], true, "{}", r.body);

    // A discarded task its own runner failed, decider any_lead: the store keeps the owner on
    // a failed task, so only the issuer exception lets the single account retry it.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "once", "maxAttempts": 1, "decider": "any_lead" }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    fail(n, e).await;
    let s = show(app, ta, tm, n).await;
    assert_eq!(s["state"], "discarded", "{s}");
    assert!(!s["discarded"].is_null(), "{s}");
    assert_eq!(s["owner"]["id"], alice.uid.to_string(), "{s}");
    let r = op(app, ta, tm, n, "retry", json!({})).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = as_session("retry", n, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["selfDecided"], true, "{}", r.body);

    // The issuer's own supervision lease is bounded by the hold limit like any other.
    let n = add(app, ta, tm, json!({ "title": "held", "review": true })).await;
    work(app, ta, tm, n).await;
    let r = as_session("supervise", n, json!({ "action": "take" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = r.json()["supervisorEpoch"].as_i64().unwrap();
    sqlx::query(&t.db.s(
        "UPDATE @@.task_meta SET supervisor_taken_at = clock_timestamp() - make_interval(secs => 1300)
         WHERE team = $1 AND seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = as_session(
        "supervise",
        n,
        json!({ "action": "renew", "supervisorEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(r.body.contains("limit"), "{}", r.body);

    // A suspended account decides nothing, its own work included (auth refuses it first).
    let n = add(app, ta, tm, json!({ "title": "late", "review": true })).await;
    work(app, ta, tm, n).await;
    let admin = account(&t.db, "root-admin", true).await;
    let until = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    let who = alice.uid;
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::suspend(
                db,
                c,
                ctx,
                Actor {
                    account: Some(admin.uid),
                    runner: None,
                },
                who,
                until,
                "testing",
            )
            .await
        })
    })
    .await;
    let r = as_session("approve", n, json!({})).await;
    assert!(r.status.is_client_error(), "{}", r.body);
    assert_eq!(r.json()["selfDecided"], Value::Null, "{}", r.body);
    let state: String = sqlx::query_scalar(&t.db.s(
        "SELECT t.state FROM @@.tasks t JOIN @@.task_meta m ON m.task_uid = t.id WHERE m.team = $1 AND m.seq = $2",
    ))
    .bind(tm)
    .bind(n)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(state, "review");
}

#[tokio::test]
async fn a_stale_epoch_is_lease_lost_and_writes_nothing() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "fence";
    let n = add(app, ta, tm, json!({ "title": "contested", "review": true })).await;

    // Missing epoch: lease_lost before the store runs.
    let e1 = claim(app, tb, tm, n).await;
    assert_eq!(e1, 1);
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "result": { "summary": "x" } }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    // leaseEpoch on an operation that takes none: 422.
    assert_eq!(
        op(
            app,
            ta,
            tm,
            n,
            "edit",
            json!({ "title": "t", "leaseEpoch": 1 })
        )
        .await
        .status,
        422
    );

    // B's lease runs out; C claims (the expiry is revealed by C's claim).
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $1"))
        .bind(n)
        .execute(&t.db.pool)
        .await
        .unwrap();
    let r = op(app, tc, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["leaseEpoch"], 2);
    assert_eq!(r.json()["expired"].as_array().unwrap().len(), 1);

    let snapshot = || async {
        let a: Vec<(i32, Option<String>, i64)> = sqlx::query_as(
            &t.db
                .s("SELECT n, outcome, tokens_input FROM @@.task_attempts ORDER BY n"),
        )
        .fetch_all(&t.db.pool)
        .await
        .unwrap();
        let g = count(&t.db, "SELECT count(*) FROM @@.gravity_events").await;
        let audit = count(&t.db, "SELECT count(*) FROM @@.audit_log").await;
        (a, g, audit)
    };
    let before = snapshot().await;
    assert_eq!(
        before.0,
        vec![(1, Some("expired".into()), 0), (2, None, 0)],
        "B's attempt expired, C's is open"
    );
    assert_eq!(
        gravity_kinds(&t.db).await,
        vec![("lease_expired".to_string(), "bob".to_string())]
    );

    // B's late writes: submit, heartbeat/usage report, tick with its epoch.
    let r = op(
        app,
        tb,
        tm,
        n,
        "submit",
        json!({ "result": { "summary": "late" }, "leaseEpoch": e1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    for body in [
        json!({ "leaseEpoch": e1 }),
        json!({ "leaseEpoch": e1, "tokens": { "input": 999 } }),
    ] {
        let r = call(
            app,
            tb,
            "POST",
            &format!("/v1/teams/{tm}/tasks/{n}/attempt"),
            Some(body),
        )
        .await;
        assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    }
    let r = call(
        app,
        tb,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [f.bob.0.uid.to_string()], "tasks": [{ "team": tm, "seq": n, "leaseEpoch": e1 }] })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["lost"][0]["seq"], n, "{}", r.body);
    assert_eq!(r.json()["renewed"], 0, "{}", r.body);
    // C's tick with its own epoch is fine and gives a heartbeat.
    let r = call(
        app,
        tc,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [f.carol.0.uid.to_string()], "tasks": [{ "team": tm, "seq": n, "leaseEpoch": 2 }] })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let after = snapshot().await;
    assert_eq!(after.0, before.0, "nothing of B's late writes");
    assert_eq!(after.1, before.1);
    assert_eq!(after.2, before.2 + 1, "only C's tick audit row");
    assert_eq!(show(app, ta, tm, n).await["owner"]["name"], "carol");

    // Two runners race for one open task: one attempt, the epoch bumped once.
    let m = add(app, ta, tm, json!({ "title": "race" })).await;
    let gate = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for tok in [tb.clone(), tc.clone()] {
        let (app, gate) = (t.app.clone(), gate.clone());
        handles.push(tokio::spawn(async move {
            gate.wait().await;
            op(&app, &tok, "fence", m, "claim", json!({})).await
        }));
    }
    let mut codes = Vec::new();
    for h in handles {
        codes.push(h.await.unwrap().status.as_u16());
    }
    codes.sort();
    assert_eq!(codes, vec![200, 409]);
    let (open, epoch): (i64, i64) = sqlx::query_as(&t.db.s(
        "SELECT (SELECT count(*) FROM @@.task_attempts x WHERE x.task_uid = m.task_uid), m.lease_epoch
         FROM @@.task_meta m WHERE m.seq = $1 AND m.team = 'fence'",
    ))
    .bind(m)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!((open, epoch), (1, 1));
}

#[tokio::test]
async fn attempts_outcomes_usage_and_times() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "tries";
    let report = |seq: i64, body: Value| {
        let app = app.clone();
        let tb = tb.clone();
        async move {
            call(
                &app,
                &tb,
                "POST",
                &format!("/v1/teams/tries/tasks/{seq}/attempt"),
                Some(body),
            )
            .await
        }
    };

    // done (no review), with usage and result location.
    let n = add(app, ta, tm, json!({ "title": "plain" })).await;
    let e = claim(app, tb, tm, n).await;
    let r = report(
        n,
        json!({ "leaseEpoch": e, "workerName": "w1", "product": "claude", "model": "a-model",
                "started": true, "checkpoint": true, "usageSource": "cli_json",
                "tokens": { "input": 100, "output": 20 }, "costUsdEstimate": 0.25 }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["attempt"]["tokens"]["input"], 100);
    // Monotonic, bounded, validated.
    for (body, code) in [
        (json!({ "leaseEpoch": e, "tokens": { "input": 50 } }), 422),
        (json!({ "leaseEpoch": e, "tokens": { "output": -1 } }), 422),
        (
            json!({ "leaseEpoch": e, "tokens": { "output": 1_000_000_000_001i64 } }),
            422,
        ),
        (json!({ "leaseEpoch": e, "usageSource": "guess" }), 422),
        (
            json!({ "leaseEpoch": e, "result": { "remote": "https://user:pass@git.example.org/r.git" } }),
            422,
        ),
        (
            json!({ "leaseEpoch": e, "result": { "remote": "https://git.example.org/r.git?access_token=abc" } }),
            422,
        ),
        (
            json!({ "leaseEpoch": e, "result": { "branch": "has space" } }),
            422,
        ),
        (json!({ "leaseEpoch": e, "model": "m\u{202E}x" }), 422),
        (json!({ "leaseEpoch": e, "bogus": 1 }), 422),
    ] {
        let r = report(n, body.clone()).await;
        assert_eq!(r.status.as_u16(), code, "{body}: {}", r.body);
    }
    // Another account cannot report on bob's attempt, even with the right epoch (stage M3a:
    // only the runner holding the attempt reports, 409 lease_lost).
    let r = call(
        app,
        tc,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/attempt"),
        Some(json!({ "leaseEpoch": e })),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = report(
        n,
        json!({ "leaseEpoch": e, "tokens": { "input": 150, "cacheRead": 7 },
                "result": { "remote": "git@git.example.org:team/repo.git", "branch": "agent/x", "commit": "abc1234" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        n,
        "done",
        json!({ "result": { "summary": "ok" }, "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // After done: usage still accepted, started/checkpoint are not.
    assert_eq!(
        report(n, json!({ "leaseEpoch": e, "tokens": { "output": 40 } }))
            .await
            .status,
        200
    );
    assert_eq!(
        report(n, json!({ "leaseEpoch": e, "checkpoint": true }))
            .await
            .status,
        409
    );
    let task = show(app, ta, tm, n).await;
    let times = &task["times"];
    for k in [
        "firstClaimedAt",
        "startedAt",
        "lastCheckpointAt",
        "finalizedAt",
    ] {
        assert!(times[k].is_string(), "{k}: {task}");
    }
    assert!(
        times["submittedAt"].is_null() && times["approvedAt"].is_null(),
        "{times}"
    );
    assert_eq!(task["leaseEpoch"], 1);
    assert_eq!(task["type"], "other");

    // submitted → approve (done); submitted → reject (rejected); then failed, released,
    // cancelled. Times are set once: a second claim keeps firstClaimedAt.
    let n2 = add(
        app,
        ta,
        tm,
        json!({ "title": "reviewed", "review": true, "maxAttempts": 5 }),
    )
    .await;
    work(app, tb, tm, n2).await;
    let first = show(app, ta, tm, n2).await["times"]["firstClaimedAt"].clone();
    assert_eq!(
        op(app, ta, tm, n2, "reject", json!({ "reason": "again" }))
            .await
            .status,
        200
    );
    let e = claim(app, tb, tm, n2).await;
    assert_eq!(e, 2);
    let r = op(app, tb, tm, n2, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = claim(app, tb, tm, n2).await;
    let r = op(
        app,
        tb,
        tm,
        n2,
        "block",
        json!({ "reason": "waiting", "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        n2,
        "fail",
        json!({ "error": "broke", "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(op(app, tc, tm, n2, "retry", json!({})).await.status, 200);
    work(app, tb, tm, n2).await;
    assert_eq!(op(app, ta, tm, n2, "approve", json!({})).await.status, 200);
    let task = show(app, ta, tm, n2).await;
    assert_eq!(task["times"]["firstClaimedAt"], first, "set once");
    for k in [
        "submittedAt",
        "rejectedAt",
        "failedAt",
        "approvedAt",
        "finalizedAt",
    ] {
        assert!(task["times"][k].is_string(), "{k}: {task}");
    }
    let n3 = add(app, ta, tm, json!({ "title": "dropped" })).await;
    claim(app, tb, tm, n3).await;
    assert_eq!(op(app, ta, tm, n3, "cancel", json!({})).await.status, 200);

    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n2}/attempts"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let outcomes: Vec<String> = r.json()["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["outcome"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(outcomes, ["rejected", "released", "failed", "done"]);
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n}/attempts"),
        None,
    )
    .await;
    let a = &r.json()["attempts"][0];
    assert_eq!(a["outcome"], "done");
    assert_eq!(
        a["tokens"],
        json!({ "input": 150, "output": 40, "cacheRead": 7, "cacheWrite": 0 })
    );
    assert_eq!(a["product"], "claude");
    assert_eq!(a["result"]["branch"], "agent/x");
    assert_eq!(a["runner"]["name"], "desktop");
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{n3}/attempts"),
        None,
    )
    .await;
    assert_eq!(r.json()["attempts"][0]["outcome"], "cancelled");
    assert_eq!(
        call(
            app,
            tc,
            "GET",
            &format!("/v1/teams/{tm}/tasks/99/attempts"),
            None
        )
        .await
        .status,
        404
    );
    // A session cannot report on an attempt, not even the worker's own.
    let sb = session(&t.db, &f.bob.0, "browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/attempt"),
        &session_headers(&sb),
        Some(json!({ "leaseEpoch": 1 }).to_string()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("needs a computer token"));
}

#[tokio::test]
async fn gravity_events_are_a_server_written_ledger() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "ledger";

    let n1 = add(app, ta, tm, json!({ "title": "a", "review": true })).await;
    work(app, tb, tm, n1).await;
    assert_eq!(
        op(app, ta, tm, n1, "reject", json!({ "reason": "redo" }))
            .await
            .status,
        200
    );
    let e = claim(app, tb, tm, n1).await;
    assert_eq!(
        op(
            app,
            tb,
            tm,
            n1,
            "fail",
            json!({ "error": "x", "leaseEpoch": e })
        )
        .await
        .status,
        200
    );
    let n2 = add(app, ta, tm, json!({ "title": "b" })).await;
    claim(app, tb, tm, n2).await;
    assert_eq!(op(app, ta, tm, n2, "cancel", json!({})).await.status, 200);
    // Refusals write none.
    assert_eq!(
        op(app, tc, tm, n1, "retry", json!({ "bogus": 1 }))
            .await
            .status,
        422
    );
    assert_eq!(
        gravity_kinds(&t.db).await,
        vec![
            ("work_rejected".to_string(), "bob".to_string()),
            ("review_done".to_string(), "alice".to_string()),
            ("attempt_failed".to_string(), "bob".to_string()),
            ("task_cancelled".to_string(), "bob".to_string()),
        ]
    );

    // A failure after the store call (the audit insert) rolls everything back.
    let n3 = add(app, ta, tm, json!({ "title": "c", "review": true })).await;
    work(app, tb, tm, n3).await;
    let n6 = add(app, ta, tm, json!({ "title": "d" })).await;
    let mut su = sqlx::PgConnection::connect(&url).await.unwrap();
    sqlx::query(&t.db.s(
        "ALTER TABLE @@.audit_log ADD CONSTRAINT no_approve CHECK (action NOT IN ('board.task.approve', 'board.task.claim', 'board.task.add')) NOT VALID",
    ))
    .execute(&mut su)
    .await
    .unwrap();
    let before = (
        count(&t.db, "SELECT count(*) FROM @@.gravity_events").await,
        count(&t.db, "SELECT count(*) FROM @@.task_meta").await,
        count(&t.db, "SELECT count(*) FROM @@.task_attempts").await,
        count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
    );
    assert_eq!(op(app, ta, tm, n3, "approve", json!({})).await.status, 500);
    let n4 = add_raw(app, ta, tm).await;
    assert_eq!(n4, 500);
    assert_eq!(add_raw(app, tc, "ledger-2").await, 500);
    let r = op(app, tb, tm, n6, "claim", json!({})).await;
    assert_eq!(r.status, 500, "{}", r.body);
    assert_eq!(
        (
            count(&t.db, "SELECT count(*) FROM @@.gravity_events").await,
            count(&t.db, "SELECT count(*) FROM @@.task_meta").await,
            count(&t.db, "SELECT count(*) FROM @@.task_attempts").await,
            count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
        ),
        before
    );
    let outcome: String = sqlx::query_scalar(&t.db.s(
        "SELECT x.outcome FROM @@.task_attempts x JOIN @@.task_meta m ON m.task_uid = x.task_uid
         WHERE m.seq = $1 AND m.team = 'ledger'",
    ))
    .bind(n3)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "submitted");
    assert_eq!(
        show(app, ta, tm, n3).await["times"]["approvedAt"],
        Value::Null
    );
    sqlx::query(
        &t.db
            .s("ALTER TABLE @@.audit_log DROP CONSTRAINT no_approve"),
    )
    .execute(&mut su)
    .await
    .unwrap();

    // No API writes or deletes them; the table refuses UPDATE and DELETE.
    for method in ["POST", "PUT", "DELETE"] {
        let r = call(app, ta, method, "/v1/gravity/events", Some(json!({}))).await;
        assert_eq!(r.status, 405, "{method}: {}", r.body);
    }
    for sql in [
        "UPDATE @@.gravity_events SET kind = 'work_approved'",
        "DELETE FROM @@.gravity_events",
    ] {
        let e = sqlx::query(&t.db.s(sql))
            .execute(&t.db.pool)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("append-only"), "{e}");
    }

    // Reads: newest first, paged; and the caller's own. bob is below `min_events`, so only bob
    // reads his by account (stage M4g); another member gets the 404 of an unknown account.
    let bob = f.bob.0.uid;
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/gravity/events?account={bob}"),
        None,
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);
    let r = call(
        app,
        tb,
        "GET",
        &format!("/v1/gravity/events?account={bob}&limit=2"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let page = r.json();
    let kinds: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["task_cancelled", "attempt_failed"]);
    assert_eq!(page["account"]["nickname"], "bob");
    let next = page["next"].as_i64().unwrap();
    let r = call(
        app,
        tb,
        "GET",
        &format!("/v1/gravity/events?account={bob}&before={next}"),
        None,
    )
    .await;
    let body = r.json();
    let kinds: Vec<&str> = body["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["work_rejected"]);
    assert!(r.json()["next"].is_null());
    let r = call(app, tb, "GET", "/v1/me/gravity/events", None).await;
    assert_eq!(
        r.json()["events"].as_array().unwrap().len(),
        3,
        "{}",
        r.body
    );
    assert_eq!(r.json()["events"][0]["actor"]["nickname"], "alice");
    for bad in [
        "/v1/gravity/events",
        "/v1/gravity/events?account=nobody",
        "/v1/gravity/events?account=00000000-0000-0000-0000-000000000000&limit=0",
    ] {
        assert_eq!(call(app, tc, "GET", bad, None).await.status, 422, "{bad}");
    }
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/gravity/events?account={}", uuid::Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);
}

/// A task add while the audit table refuses `board.task.add`: the status code only.
async fn add_raw(app: &Router, tok: &str, team: &str) -> u16 {
    call(
        app,
        tok,
        "POST",
        &format!("/v1/teams/{team}/tasks"),
        Some(json!({ "title": "z" })),
    )
    .await
    .status
    .as_u16()
}

#[tokio::test]
async fn board_text_rules_and_origin() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (alice, ta) = (&f.alice.0, &f.alice.1);
    let tm = "words";
    let posts = || count(&t.db, "SELECT count(*) FROM @@.posts");
    let tasks = || count(&t.db, "SELECT count(*) FROM @@.tasks");

    for bad in [
        "a\u{7}b",
        "a\rb",
        "a\u{85}b",
        "a\u{E0041}b",
        "a\u{202E}b",
        "a\u{2066}b",
        "a\u{200F}b",
        "a\u{061C}b",
    ] {
        let r = call(
            app,
            ta,
            "POST",
            &format!("/v1/teams/{tm}/posts"),
            Some(json!({ "kind": "note", "text": bad })),
        )
        .await;
        assert_eq!(r.status, 422, "{bad:?}: {}", r.body);
        assert!(
            r.json()["message"]
                .as_str()
                .unwrap()
                .starts_with("text contains"),
            "{}",
            r.body
        );
        for body in [
            json!({ "title": bad }),
            json!({ "title": "ok", "body": bad }),
            json!({ "title": "ok", "labels": [bad] }),
            json!({ "title": "ok", "teamName": bad }),
        ] {
            let r = call(
                app,
                ta,
                "POST",
                &format!("/v1/teams/{tm}/tasks"),
                Some(body.clone()),
            )
            .await;
            assert_eq!(r.status, 422, "{body}: {}", r.body);
        }
    }
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        Some(json!({ "kind": "note\u{202E}", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 422);
    assert_eq!((posts().await, tasks().await), (0, 0));

    // Emoji built with the zero-width joiner and a variation selector pass.
    let family = "team \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \u{2764}\u{FE0F}";
    let r = call(
        app,
        ta,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        Some(json!({ "kind": "note", "text": family })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let p = r.json();
    // Accepted by the server's rules; the store's own text cleaning then drops format
    // characters (the ZWJ), which is the store's behaviour (store/ unchanged in M1e).
    let text = p["text"].as_str().unwrap();
    assert!(
        text.contains("\u{1F468}") && text.contains("\u{2764}\u{FE0F}"),
        "{text:?}"
    );
    assert_eq!(p["origin"]["writtenBy"], "agent");
    assert_eq!(p["origin"]["nickname"], "alice");
    assert_eq!(p["origin"]["accountUid"], alice.uid.to_string());
    assert_eq!(p["origin"]["runner"]["name"], "laptop");

    // A block reason is checked too.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "origin", "type": "research" }),
    )
    .await;
    let e = claim(app, &f.bob.1, tm, n).await;
    let r = op(
        app,
        &f.bob.1,
        tm,
        n,
        "block",
        json!({ "reason": "wait\u{202E}", "leaseEpoch": e }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);

    // A person (browser session) writes: origin person, runner "session".
    let sa = session(&t.db, alice, "browser").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/posts"),
        &session_headers(&sa),
        Some(json!({ "kind": "note", "text": "from a browser" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["origin"]["writtenBy"], "person");
    assert_eq!(r.json()["origin"]["runner"], "session");
    let r = send(
        app,
        "POST",
        &format!("/v1/teams/{tm}/tasks"),
        &session_headers(&sa),
        Some(json!({ "title": "by hand" }).to_string()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["task"]["origin"]["writtenBy"], "person");

    let r = call(
        app,
        &f.carol.1,
        "GET",
        &format!("/v1/teams/{tm}/posts"),
        None,
    )
    .await;
    let body = r.json();
    let origins: Vec<&str> = body["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["origin"]["writtenBy"].as_str().unwrap())
        .collect();
    assert_eq!(origins, ["agent", "person"], "{}", r.body);
    let r = call(
        app,
        &f.carol.1,
        "GET",
        &format!("/v1/teams/{tm}/tasks"),
        None,
    )
    .await;
    let tasks: Vec<(String, String)> = r.json()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["origin"]["writtenBy"].as_str().unwrap().into(),
                t["type"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(tasks.len(), 2, "{}", r.body);
    assert!(tasks.contains(&("agent".into(), "research".into())));
    assert!(tasks.contains(&("person".into(), "other".into())));
}

#[tokio::test]
async fn type_filters_list_and_claim_next() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb) = (&f.alice.1, &f.bob.1);
    let tm = "kinds";
    add(
        app,
        ta,
        tm,
        json!({ "title": "spec", "type": "requirements", "priority": 3 }),
    )
    .await;
    let t1 = add(
        app,
        ta,
        tm,
        json!({ "title": "unit", "type": "test", "labels": ["rust"] }),
    )
    .await;
    let t2 = add(
        app,
        ta,
        tm,
        json!({ "title": "e2e", "type": "test", "labels": ["web"], "priority": 2 }),
    )
    .await;
    let r = call(
        app,
        tb,
        "GET",
        &format!("/v1/teams/{tm}/tasks?type=test"),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["matched"], 2);
    let r = call(
        app,
        tb,
        "GET",
        &format!("/v1/teams/{tm}/tasks?type=test&limit=1"),
        None,
    )
    .await;
    assert_eq!(r.json()["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(r.json()["more"], 1);
    assert_eq!(
        call(
            app,
            tb,
            "GET",
            &format!("/v1/teams/{tm}/tasks?type=chore"),
            None
        )
        .await
        .status,
        422
    );

    // claim-next with type and labels: the rust test, not the higher-priority web one.
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks/claim-next"),
        Some(json!({ "type": "test", "labels": ["rust"] })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["seq"], t1);
    assert_eq!(r.json()["leaseEpoch"], 1);
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks/claim-next"),
        Some(json!({ "type": "test" })),
    )
    .await;
    assert_eq!(r.json()["task"]["seq"], t2, "{}", r.body);
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks/claim-next"),
        Some(json!({ "type": "test" })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"].is_null());
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'board.task.claim-next'"
        )
        .await,
        2
    );
    // type on an operation that takes none.
    assert_eq!(
        op(app, ta, tm, t1, "approve", json!({ "type": "test" }))
            .await
            .status,
        422
    );
}

/// A database a v5 binary left, with tasks and a running claim: v6 applies once (also as a
/// role that owns only its schema: tests/pg.rs), and the old tasks behave as decider
/// any_lead, type other, issuer = the store's creator.
#[tokio::test]
async fn a_version_5_database_with_tasks_upgrades_to_6() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "bc_m1e_v5");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 5).await.unwrap();
    let db = Arc::new(Db::connect_lazy(&cfg, barycenter::db::Mode::Serve));
    let alice = account(&db, "alice", false).await;
    let bob = account(&db, "bob", false).await;
    let (bob_runner, tb_old) = runner(&db, &bob, "desktop").await;

    // Written as the v5 server wrote them: the store's rows only.
    let store_write = |op: board_store::TaskOpInput, actor_id: String, instance: String| {
        let db = db.clone();
        async move {
            let mut c = db.pool.acquire().await.unwrap();
            let mut tx = c.begin().await.unwrap();
            let now = barycenter::clock::Ctx::read(&mut tx, "t")
                .await
                .unwrap()
                .now_ms();
            let actor = board_store::Actor {
                id: actor_id,
                name: None,
                cli: None,
                host: None,
                root: false,
                human: false,
            };
            let ctx = board_store::Ctx {
                now,
                host: Some("barycenter".into()),
                instance,
            };
            let v = db
                .board
                .task_write(&mut tx, "old", &op, &actor, &ctx)
                .await
                .unwrap();
            let p = board_store::PostInput {
                team_name: None,
                author_id: actor.id.clone(),
                author_name: None,
                author_cli: None,
                kind: "note".into(),
                text: "an old post".into(),
                task: None,
                root: false,
            };
            db.board.post(&mut tx, "old", &p, &ctx).await.unwrap();
            tx.commit().await.unwrap();
            v
        }
    };
    let add_op = |title: &str| board_store::TaskOpInput {
        op: "add".into(),
        title: Some(title.into()),
        review: Some(true),
        ..Default::default()
    };
    store_write(add_op("old one"), alice.uid.to_string(), "x".into()).await;
    store_write(add_op("old two"), alice.uid.to_string(), "x".into()).await;
    // Added by a desktop tab id, not an account here: any lead decides.
    store_write(add_op("old three"), "tab-7".into(), "x".into()).await;
    let claim_op = board_store::TaskOpInput {
        op: "claim".into(),
        task: Some(2),
        ..Default::default()
    };
    store_write(claim_op, bob.uid.to_string(), bob_runner.to_string()).await;

    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26]
    );
    assert_eq!(
        barycenter::migrate::apply(&mdb).await.unwrap().steps.len(),
        21
    );
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    assert_eq!(
        barycenter::migrate::check(&db).await,
        barycenter::migrate::Check::Ready
    );
    // Stage M4a: bob works on other accounts' tasks below; his runners opt in (test-only).
    support::open_trust(&db).await;

    let app = app_for(&db, &cfg);
    // Tokens issued after the upgrade (runner() makes a new runner each time).
    let (_, tb) = runner(&db, &bob, "desktop2").await;
    let carol = account(&db, "carol", false).await;
    let (_, tc) = runner(&db, &carol, "studio").await;
    let task = show(&app, &tc, "old", 1).await;
    assert_eq!(
        (task["type"].clone(), task["decider"].clone()),
        (json!("other"), json!("issuer"))
    );
    assert_eq!(task["origin"]["writtenBy"], "unknown");
    let r = call(&app, &tc, "GET", "/v1/teams/old/posts", None).await;
    assert_eq!(
        r.json()["posts"][0]["origin"]["writtenBy"],
        "unknown",
        "{}",
        r.body
    );

    // The claim made before v6 has no attempt: epoch 0 is its epoch, any other is stale.
    let r = op(
        &app,
        &tb_old,
        "old",
        2,
        "release",
        json!({ "leaseEpoch": 1 }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(
        &app,
        &tb_old,
        "old",
        2,
        "release",
        json!({ "leaseEpoch": 0 }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // An old task whose creator is an account here: decided by that issuer.
    let (_, ta) = runner(&db, &alice, "laptop").await;
    assert_eq!(task["decider"], "issuer");
    assert_eq!(show(&app, &tc, "old", 3).await["decider"], "any_lead");
    // Stage M4a: an old task is `own`; its issuer (task 1) lets other accounts' runners take
    // it. Task 3 has no issuer account: a token may not widen it, a person's session may.
    let body = json!({ "scope": "any", "capability": "read" });
    assert_eq!(
        op(&app, &ta, "old", 1, "edit", body.clone()).await.status,
        200
    );
    assert_eq!(
        op(&app, &tc, "old", 3, "edit", body.clone()).await.status,
        403
    );
    let cookie = session(&db, &carol, "m4a").await;
    let r = send(
        &app,
        "POST",
        "/v1/teams/old/tasks/3/edit",
        &session_headers(&cookie),
        Some(body.to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    work(&app, &tb, "old", 1).await;
    assert_eq!(
        op(&app, &tb, "old", 1, "approve", json!({})).await.status,
        403
    );
    assert_eq!(
        op(&app, &tc, "old", 1, "approve", json!({})).await.status,
        403
    );
    assert_eq!(
        op(&app, &ta, "old", 1, "approve", json!({})).await.status,
        200
    );
    work(&app, &tb, "old", 3).await;
    assert_eq!(
        op(&app, &tc, "old", 3, "approve", json!({})).await.status,
        200
    );
    let legacy: (bool, Option<uuid::Uuid>, String) = sqlx::query_as(
        &db.s("SELECT legacy, issuer_account_uid, decider FROM @@.task_meta WHERE seq = 1"),
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(legacy, (true, Some(alice.uid), "issuer".into()));
    let detail: Value = sqlx::query_scalar(
        &db.s("SELECT detail FROM @@.gravity_events WHERE kind = 'work_approved'"),
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(detail["approverIsIssuer"], true);
}

async fn lease_of(db: &Db, team: &str, seq: i64) -> Option<i64> {
    sqlx::query_scalar(&db.s(
        "SELECT t.lease_until FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = $1 AND t.seq = $2",
    ))
    .bind(team)
    .bind(seq)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn expire(db: &Db, team: &str, seq: i64) {
    sqlx::query(&db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = $2
           AND team_uid = (SELECT uid FROM @@.teams WHERE team = $1)"))
    .bind(team)
    .bind(seq)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn tick(app: &Router, tok: &str, a: &Account, tasks: Value) -> Res {
    call(
        app,
        tok,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [a.uid.to_string()], "leaseMs": 600000, "tasks": tasks })),
    )
    .await
}

#[tokio::test]
async fn the_tick_drops_stale_entries_and_stays_with_the_runner_that_holds_the_lease() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb) = (&f.alice.1, &f.bob.1);
    let bob = &f.bob.0;
    let tm = "ticks";
    let n1 = add(app, ta, tm, json!({ "title": "one" })).await;
    let n2 = add(app, ta, tm, json!({ "title": "two" })).await;
    let e1 = claim(app, tb, tm, n1).await;
    let e2 = claim(app, tb, tm, n2).await;
    let before = lease_of(&t.db, tm, n2).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    // One stale entry, one valid: 200, the stale one in `lost`, the leases renewed.
    let r = tick(
        app,
        tb,
        bob,
        json!([{ "team": tm, "seq": n1, "leaseEpoch": e1 + 5 }, { "team": tm, "seq": n2, "leaseEpoch": e2 }]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["lost"],
        json!([{ "team": tm, "seq": n1, "leaseEpoch": e1 + 5 }])
    );
    assert!(lease_of(&t.db, tm, n2).await.unwrap() > before);

    // Another runner of bob's account cannot block or unblock #2 with its current epoch
    // (stage M3a: worker writes are bound to the runner of the open attempt), so the lease
    // never moves to it.
    let (_, tb2) = runner(&t.db, bob, "spare").await;
    let r = op(
        app,
        &tb2,
        tm,
        n2,
        "block",
        json!({ "reason": "wait", "leaseEpoch": e2 }),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        n2,
        "block",
        json!({ "reason": "wait", "leaseEpoch": e2 }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(app, &tb2, tm, n2, "unblock", json!({ "leaseEpoch": e2 })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(app, tb, tm, n2, "unblock", json!({ "leaseEpoch": e2 })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let holder: Option<uuid::Uuid> = sqlx::query_scalar(&t.db.s(
        "SELECT runner_uid FROM @@.task_attempts WHERE ended_at IS NULL AND lease_epoch = $1 AND n = 1
           AND task_uid = (SELECT task_uid FROM @@.task_meta WHERE team = 'ticks' AND seq = $2)",
    ))
    .bind(e2)
    .bind(n2)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    // Still bob's first runner (`desktop`), which claimed it, and the store's lease with it.
    let desktop: uuid::Uuid = sqlx::query_scalar(
        &t.db
            .s("SELECT uid FROM @@.runners WHERE name = 'desktop' AND account_uid = $1"),
    )
    .bind(bob.uid)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(holder, Some(desktop));
    let instance: Option<String> = sqlx::query_scalar(&t.db.s(
        "SELECT t.owner_instance FROM @@.tasks t JOIN @@.teams tm ON tm.uid = t.team_uid
         WHERE tm.team = 'ticks' AND t.seq = $1",
    ))
    .bind(n2)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(instance, Some(desktop.to_string()));
    let entry = json!([{ "team": tm, "seq": n2, "leaseEpoch": e2 }]);
    let r = tick(app, &tb2, bob, entry.clone()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["lost"][0]["seq"], n2, "{}", r.body);
    assert_eq!(r.json()["renewed"], 0, "{}", r.body);
    let r = tick(app, tb, bob, entry).await;
    assert_eq!(r.json()["lost"], json!([]), "{}", r.body);
    assert_eq!(r.json()["renewed"], 1, "{}", r.body);
    // A team id the store refuses is a 422.
    let r = tick(
        app,
        tb,
        bob,
        json!([{ "team": "a\u{0}b", "seq": 1, "leaseEpoch": 1 }]),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
}

#[tokio::test]
async fn late_writers_epoch_zero_and_expired_reports_are_lease_lost() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc) = (&f.alice.1, &f.bob.1, &f.carol.1);
    let tm = "late";
    for (o, body) in [
        ("block", json!({ "reason": "wait" })),
        ("unblock", json!({})),
        ("release", json!({})),
        ("done", json!({ "result": { "summary": "late" } })),
        ("fail", json!({ "error": "late" })),
    ] {
        let n = add(app, ta, tm, json!({ "title": o })).await;
        let e1 = claim(app, tb, tm, n).await;
        expire(&t.db, tm, n).await;
        let e2 = claim(app, tc, tm, n).await;
        assert_eq!((e1, e2), (1, 2));
        let audits = count(&t.db, "SELECT count(*) FROM @@.audit_log").await;
        let mut body = body.clone();
        body["leaseEpoch"] = json!(e1);
        let r = op(app, tb, tm, n, o, body).await;
        assert_eq!(st(&r), (409, "lease_lost".into()), "{o}: {}", r.body);
        assert_eq!(
            count(&t.db, "SELECT count(*) FROM @@.audit_log").await,
            audits,
            "{o}"
        );
        let task = show(app, ta, tm, n).await;
        assert_eq!(
            (task["state"].clone(), task["owner"]["name"].clone()),
            (json!("claimed"), json!("carol")),
            "{o}"
        );
    }
    // Epoch 0 on a task claimed under v6.
    let n = add(app, ta, tm, json!({ "title": "zero" })).await;
    claim(app, tb, tm, n).await;
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": 0 })).await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
    // A report on an open attempt whose store lease ran out: lease_lost (reports do not renew).
    expire(&t.db, tm, n).await;
    let r = call(
        app,
        tb,
        "POST",
        &format!("/v1/teams/{tm}/tasks/{n}/attempt"),
        Some(json!({ "leaseEpoch": 1, "tokens": { "input": 5 } })),
    )
    .await;
    assert_eq!(st(&r), (409, "lease_lost".into()), "{}", r.body);
}

#[tokio::test]
async fn rights_for_dependencies_live_edits_type_and_decider_changes() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc, td) = (&f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "rows";
    let a = add(app, ta, tm, json!({ "title": "issuer's" })).await;
    let b = add(app, ta, tm, json!({ "title": "dep" })).await;
    let c = add(
        app,
        ta,
        tm,
        json!({ "title": "anyone's", "decider": "any_lead" }),
    )
    .await;

    // dep-add / dep-remove by neither creator nor owner: decider only.
    assert_eq!(
        op(app, tc, tm, a, "dep-add", json!({ "on": b }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, ta, tm, a, "dep-add", json!({ "on": b }))
            .await
            .status,
        200
    );
    assert_eq!(
        op(app, tc, tm, a, "dep-remove", json!({ "on": b }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, tc, tm, c, "dep-add", json!({ "on": b }))
            .await
            .status,
        200
    );
    assert_eq!(
        op(app, tc, tm, c, "dep-remove", json!({ "on": b }))
            .await
            .status,
        200
    );
    // Edit of someone else's live task: decider only.
    assert_eq!(
        op(app, tc, tm, a, "edit", json!({ "title": "mine now" }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, tc, tm, c, "edit", json!({ "title": "tidied" }))
            .await
            .status,
        200
    );

    // Type: the issuer or the decider, never the owner while it holds the task.
    assert_eq!(
        op(app, tc, tm, a, "edit", json!({ "type": "test" }))
            .await
            .status,
        403
    );
    claim(app, tb, tm, c).await;
    assert_eq!(
        op(app, tb, tm, c, "edit", json!({ "type": "ops" }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, td, tm, c, "edit", json!({ "type": "design" }))
            .await
            .status,
        200
    );
    assert_eq!(
        op(app, ta, tm, c, "edit", json!({ "type": "research" }))
            .await
            .status,
        200
    );

    // Decider: only the issuer or the lead it names.
    assert_eq!(
        op(app, td, tm, c, "edit", json!({ "decider": "issuer" }))
            .await
            .status,
        403
    );
    let dave = f.dave.0.uid;
    let r = op(
        app,
        ta,
        tm,
        c,
        "edit",
        json!({ "decider": format!("lead:{dave}") }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let detail: Value = sqlx::query_scalar(&t.db.s(
        "SELECT detail FROM @@.audit_log WHERE action = 'board.task.edit' ORDER BY id DESC LIMIT 1",
    ))
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(detail["deciderFrom"], "any_lead");
    assert_eq!(detail["deciderTo"], format!("lead:{dave}"));
    assert_eq!(
        op(app, tc, tm, c, "edit", json!({ "decider": "any_lead" }))
            .await
            .status,
        403
    );
    assert_eq!(
        op(app, td, tm, c, "edit", json!({ "decider": "any_lead" }))
            .await
            .status,
        200
    );

    // Gravity takes the task type the attempt was claimed under.
    let r = add(
        app,
        ta,
        tm,
        json!({ "title": "typed", "review": true, "type": "implement", "decider": "any_lead" }),
    )
    .await;
    work(app, tb, tm, r).await;
    assert_eq!(
        op(app, ta, tm, r, "edit", json!({ "type": "test" }))
            .await
            .status,
        200
    );
    assert_eq!(op(app, tc, tm, r, "approve", json!({})).await.status, 200);
    let kind: String = sqlx::query_scalar(&t.db.s(
        "SELECT task_type FROM @@.gravity_events WHERE kind = 'work_approved' AND task_seq = $1",
    ))
    .bind(r)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(kind, "implement");

    // A named lead must be able to decide now: not suspended, not revoked.
    let admin = account(&t.db, "root-admin", true).await;
    let eve = account(&t.db, "eve", false).await;
    let until = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    let carol = f.carol.0.uid;
    let (au, eu) = (admin.uid, eve.uid);
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            let actor = Actor {
                account: Some(au),
                runner: None,
            };
            accounts::suspend(db, c, ctx, actor, carol, until, "testing").await?;
            accounts::revoke_account(db, c, ctx, actor, eu, None).await
        })
    })
    .await;
    for (who, want) in [(carol, "suspended"), (eu, "revoked")] {
        let r = call(
            app,
            ta,
            "POST",
            &format!("/v1/teams/{tm}/tasks"),
            Some(json!({ "title": "x", "decider": format!("lead:{who}") })),
        )
        .await;
        assert_eq!(r.status, 422, "{}", r.body);
        assert!(
            r.json()["message"].as_str().unwrap().contains(want),
            "{}",
            r.body
        );
        let r = op(
            app,
            ta,
            tm,
            a,
            "edit",
            json!({ "decider": format!("lead:{who}") }),
        )
        .await;
        assert_eq!(r.status, 422, "{}", r.body);
    }
}

#[tokio::test]
async fn reopen_times_cancel_in_review_cost_and_result_keys() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_m1e", "").await;
    let f = four(&t).await;
    let app = &t.app;
    let (ta, tb, tc, td) = (&f.alice.1, &f.bob.1, &f.carol.1, &f.dave.1);
    let tm = "cycles";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "twice", "review": true, "decider": "any_lead" }),
    )
    .await;
    work(app, tb, tm, n).await;
    let first = show(app, ta, tm, n).await["times"].clone();
    assert_eq!(op(app, tc, tm, n, "approve", json!({})).await.status, 200);
    let done = show(app, ta, tm, n).await["times"].clone();
    assert!(
        done["finalizedAt"].is_string() && done["firstFinalizedAt"] == done["finalizedAt"],
        "{done}"
    );
    assert_eq!(op(app, td, tm, n, "reopen", json!({})).await.status, 200);
    let reopened = show(app, ta, tm, n).await["times"].clone();
    assert!(reopened["finalizedAt"].is_null(), "{reopened}");
    assert_eq!(reopened["firstFinalizedAt"], done["firstFinalizedAt"]);
    work(app, tb, tm, n).await;
    assert_eq!(op(app, tc, tm, n, "approve", json!({})).await.status, 200);
    let again = show(app, ta, tm, n).await["times"].clone();
    assert!(
        again["submittedAt"].as_str() > first["submittedAt"].as_str(),
        "latest cycle: {again}"
    );
    assert!(
        again["approvedAt"].as_str() > done["approvedAt"].as_str(),
        "{again}"
    );
    assert_eq!(again["firstClaimedAt"], first["firstClaimedAt"]);
    assert_eq!(again["firstFinalizedAt"], done["firstFinalizedAt"]);
    let rows: Vec<(String, Value)> = sqlx::query_as(&t.db.s(
        "SELECT kind, detail FROM @@.gravity_events WHERE kind IN ('task_reopened', 'work_approved') ORDER BY id",
    ))
    .fetch_all(&t.db.pool)
    .await
    .unwrap();
    let kinds: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(kinds, ["work_approved", "task_reopened", "work_approved"]);
    assert_eq!(rows[2].1["reopens"], 1, "{}", rows[2].1);
    assert!(rows[2].1["storeAttempt"].is_number(), "{}", rows[2].1);

    // Cancel of a task in review: its submitted attempt ends as cancelled.
    let m = add(app, ta, tm, json!({ "title": "dropped", "review": true })).await;
    work(app, tb, tm, m).await;
    assert_eq!(op(app, ta, tm, m, "cancel", json!({})).await.status, 200);
    let r = call(
        app,
        tc,
        "GET",
        &format!("/v1/teams/{tm}/tasks/{m}/attempts"),
        None,
    )
    .await;
    assert_eq!(
        r.json()["attempts"][0]["outcome"],
        "cancelled",
        "{}",
        r.body
    );

    // costUsdEstimate never goes down; unknown keys inside `result` are refused.
    let k = add(app, ta, tm, json!({ "title": "costly", "review": true })).await;
    let e = claim(app, tb, tm, k).await;
    let report = |body: Value| {
        call(
            app,
            tb,
            "POST",
            "/v1/teams/cycles/tasks/3/attempt",
            Some(body),
        )
    };
    assert_eq!(
        report(json!({ "leaseEpoch": e, "costUsdEstimate": 1.0 }))
            .await
            .status,
        200
    );
    assert_eq!(
        report(json!({ "leaseEpoch": e, "costUsdEstimate": 0.5 }))
            .await
            .status,
        422
    );
    let r = op(
        app,
        tb,
        tm,
        k,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "x", "bogus": 1 } }),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(show(app, ta, tm, k).await["state"], "claimed");

    // The ledger refuses TRUNCATE too.
    let e = sqlx::query(&t.db.s("TRUNCATE @@.gravity_events"))
        .execute(&t.db.pool)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("append-only"), "{e}");
}
