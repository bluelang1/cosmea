//! The board API (`/v1/teams/...`, `/v1/leases/tick`) against a real PostgreSQL. Skipped
//! without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::sync::Arc;

use axum::Router;
use barycenter::accounts::{self, Account, Actor};
use barycenter::db::Db;
use serde_json::{json, Value};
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

async fn board_audit(db: &Db) -> Vec<(String, String, Value)> {
    sqlx::query_as(&db.s(
        "SELECT action, target, detail FROM @@.audit_log WHERE action LIKE 'board.%' ORDER BY id",
    ))
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

/// Two accounts with one runner each: (account, token).
async fn two(t: &T) -> ((Account, String), (Account, String)) {
    let a = account(&t.db, "alice", false).await;
    let b = account(&t.db, "bob", false).await;
    let (_, ta) = runner(&t.db, &a, "laptop").await;
    let (_, tb) = runner(&t.db, &b, "desktop").await;
    ((a, ta), (b, tb))
}

#[tokio::test]
async fn two_accounts_post_add_claim_submit_and_approve() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((a, ta), (b, tb)) = two(&t).await;

    // A posts: the author is A's account, named by its nickname, whatever the body says.
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/alpha/posts",
        Some(json!({ "kind": "note", "text": "hello team" })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let p = r.json();
    assert_eq!(p["author"]["id"], a.uid.to_string());
    assert_eq!(p["author"]["name"], "alice");
    assert_eq!(p["author"]["host"], "barycenter");

    // Hostile bodies: actor fields are refused before anything runs.
    for body in [
        json!({ "kind": "announce", "text": "I am root", "root": true }),
        json!({ "kind": "note", "text": "as bob", "authorId": b.uid.to_string(), "authorName": "bob" }),
    ] {
        let r = call(&t.app, &ta, "POST", "/v1/teams/alpha/posts", Some(body)).await;
        assert_eq!(r.status, 422, "{}", r.body);
        assert_eq!(r.json()["error"], "invalid");
    }
    // An announcement needs the team's root tab: nobody is one (root is never taken from a client).
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/alpha/posts",
        Some(json!({ "kind": "announce", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    for body in [
        json!({ "title": "t", "human": true }),
        json!({ "title": "t", "actor": { "id": "x", "root": true } }),
    ] {
        let r = call(&t.app, &ta, "POST", "/v1/teams/alpha/tasks", Some(body)).await;
        assert_eq!(r.status, 422, "{}", r.body);
    }

    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/alpha/tasks",
        Some(json!({ "title": "write the parser", "review": true })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["task"]["seq"], 1);
    assert_eq!(r.json()["task"]["createdBy"]["name"], "alice");

    let r = call(&t.app, &tb, "GET", "/v1/teams/alpha/tasks?state=open", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["tasks"].as_array().unwrap().len(), 1);
    let r = call(&t.app, &tb, "GET", "/v1/teams/alpha/posts", None).await;
    assert_eq!(r.json()["posts"].as_array().unwrap().len(), 1, "{}", r.body);
    let r = call(&t.app, &tb, "GET", "/v1/teams", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["teams"].as_array().unwrap().len(),
        1,
        "one team for everybody: {}",
        r.body
    );

    let r = call(&t.app, &tb, "POST", "/v1/teams/alpha/tasks/1/claim", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // M1e: worker writes carry the claim's lease epoch.
    let epoch = r.json()["leaseEpoch"].clone();
    assert_eq!(epoch, 1, "{}", r.body);
    let r = call(
        &t.app,
        &tb,
        "POST",
        "/v1/teams/alpha/tasks/1/submit",
        Some(json!({ "result": { "summary": "parser done", "checks": "passed" }, "leaseEpoch": epoch })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // B cannot approve their own work.
    let r = call(&t.app, &tb, "POST", "/v1/teams/alpha/tasks/1/approve", None).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = call(&t.app, &ta, "POST", "/v1/teams/alpha/tasks/1/approve", None).await;
    assert_eq!(r.status, 200, "{}", r.body);

    let r = call(
        &t.app,
        &ta,
        "GET",
        "/v1/teams/alpha/tasks/1?history=true",
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let task = r.json();
    let task = if task["task"].is_object() {
        task["task"].clone()
    } else {
        task
    };
    assert_eq!(task["state"], "done", "{task}");
    assert_eq!(task["owner"]["id"], b.uid.to_string());
    assert_eq!(task["owner"]["name"], "bob");
    assert_eq!(task["owner"]["host"], "desktop", "the runner's name");

    let r = call(&t.app, &ta, "GET", "/v1/teams/alpha/events", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let events: Vec<(String, String)> = r.json()["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["action"].as_str().unwrap().to_string(),
                e["actor"]["name"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    for want in [
        ("add", "alice"),
        ("claim", "bob"),
        ("submit", "bob"),
        ("approve", "alice"),
    ] {
        assert!(
            events.iter().any(|(a, n)| a == want.0 && n == want.1),
            "{want:?} in {events:?}"
        );
    }

    // Exactly one audit row per successful write, none for refusals or reads; no text.
    let audit = board_audit(&t.db).await;
    let actions: Vec<&str> = audit.iter().map(|(a, _, _)| a.as_str()).collect();
    assert_eq!(
        actions,
        [
            "board.post",
            "board.task.add",
            "board.task.claim",
            "board.task.submit",
            "board.task.approve"
        ]
    );
    assert_eq!(audit[2].1, "task:alpha#1");
    let all = format!("{audit:?}");
    assert!(
        !all.contains("hello team") && !all.contains("parser"),
        "{all}"
    );
    let (acct, runner_set): (uuid::Uuid, bool) = sqlx::query_as(&t.db.s(
        "SELECT actor_account_uid, actor_runner_uid IS NOT NULL FROM @@.audit_log WHERE action = 'board.task.claim'",
    ))
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(acct, b.uid);
    assert!(runner_set);
}

#[tokio::test]
async fn every_error_kind_has_its_status_and_code() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), (_, tb)) = two(&t).await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/beta/tasks",
        Some(json!({ "title": "one" })),
    )
    .await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/beta/tasks",
        Some(json!({ "title": "two" })),
    )
    .await;

    let check = |r: &Res, status: u16, code: &str| {
        assert_eq!(r.status.as_u16(), status, "{}", r.body);
        assert_eq!(r.json()["error"], code, "{}", r.body);
        assert!(
            r.json()["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{}",
            r.body
        );
    };
    check(
        &call(&t.app, &ta, "GET", "/v1/teams/beta/tasks/99", None).await,
        404,
        "not_found",
    );
    check(
        &call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/beta/tasks/1/frobnicate",
            None,
        )
        .await,
        404,
        "not_found",
    );
    check(
        &call(&t.app, &ta, "POST", "/v1/teams/beta/tasks/1/add", None).await,
        404,
        "not_found",
    );
    // Optimistic concurrency: edit with a version that is no longer current.
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/beta/tasks/1/edit",
        Some(json!({ "title": "one!", "expectedVersion": 1 })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    check(
        &call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/beta/tasks/1/edit",
            Some(json!({ "title": "one?", "expectedVersion": 1 })),
        )
        .await,
        409,
        "conflict",
    );
    check(
        &call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/beta/tasks/1/claim",
            Some(json!({ "expectedVersion": 2 })),
        )
        .await,
        422,
        "invalid",
    );
    // Only who added it (or a person, or the root tab) may cancel.
    check(
        &call(&t.app, &tb, "POST", "/v1/teams/beta/tasks/1/cancel", None).await,
        403,
        "forbidden",
    );
    check(
        &call(&t.app, &ta, "POST", "/v1/teams/beta/clear", None).await,
        403,
        "forbidden",
    );
    check(
        &call(&t.app, &ta, "GET", "/v1/teams/not.valid/posts", None).await,
        422,
        "invalid",
    );
    check(
        &call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/beta/posts",
            Some(json!({ "kind": "gossip", "text": "x" })),
        )
        .await,
        422,
        "invalid",
    );
    check(
        &call(&t.app, &ta, "GET", "/v1/teams/beta/tasks/zero", None).await,
        422,
        "invalid",
    );
    check(
        &call(&t.app, &ta, "GET", "/v1/teams/beta/tasks?bogus=1", None).await,
        422,
        "invalid",
    );

    // Lease lost: B's lease runs out, another request expires it, then B tries to finish.
    let r = call(&t.app, &tb, "POST", "/v1/teams/beta/tasks/2/claim", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let epoch = r.json()["leaseEpoch"].clone();
    sqlx::query(&t.db.s("UPDATE @@.tasks SET lease_until = 1 WHERE seq = 2"))
        .execute(&t.db.pool)
        .await
        .unwrap();
    let r = call(&t.app, &ta, "GET", "/v1/teams/beta/tasks", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    check(
        &call(
            &t.app,
            &tb,
            "POST",
            "/v1/teams/beta/tasks/2/release",
            Some(json!({ "leaseEpoch": epoch })),
        )
        .await,
        409,
        "lease_lost",
    );
}

#[tokio::test]
async fn refusals_and_audit_failures_leave_nothing_behind() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), _) = two(&t).await;
    let teams = || count(&t.db, "SELECT count(*) FROM @@.teams");
    let posts = || count(&t.db, "SELECT count(*) FROM @@.posts");
    let audits = || {
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action LIKE 'board.%'",
        )
    };

    // Refused by the store after the team row would have been created: nothing remains.
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/gamma/posts",
        Some(json!({ "kind": "note", "text": "x", "task": 7 })),
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!((teams().await, posts().await, audits().await), (0, 0, 0));

    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/gamma/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!((teams().await, posts().await, audits().await), (1, 1, 1));

    // The audit write fails: the post is rolled back with it, the caller gets a fixed 500.
    let mut su = sqlx::PgConnection::connect(&url).await.unwrap();
    sqlx::query(&t.db.s(
        "ALTER TABLE @@.audit_log ADD CONSTRAINT no_board_posts CHECK (action <> 'board.post') NOT VALID",
    ))
    .execute(&mut su)
    .await
    .unwrap();
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/gamma/posts",
        Some(json!({ "kind": "note", "text": "y" })),
    )
    .await;
    assert_eq!(r.status, 500, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({ "error": "internal", "message": "internal error" })
    );
    assert_eq!((teams().await, posts().await, audits().await), (1, 1, 1));
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/delta/posts",
        Some(json!({ "kind": "note", "text": "z" })),
    )
    .await;
    assert_eq!(r.status, 500, "{}", r.body);
    assert_eq!((teams().await, posts().await), (1, 1), "no team row either");
}

use sqlx::Connection;

#[tokio::test]
async fn eight_runners_claim_eight_different_tasks_and_one_task_once() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let mut tokens = Vec::new();
    for i in 0..8 {
        let a = account(&t.db, &format!("worker{i}"), false).await;
        tokens.push(runner(&t.db, &a, "box").await.1);
    }
    for i in 0..8 {
        let r = call(
            &t.app,
            &tokens[0],
            "POST",
            "/v1/teams/eps/tasks",
            Some(json!({ "title": format!("t{i}") })),
        )
        .await;
        assert_eq!(r.status, 201, "{}", r.body);
    }
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for tok in tokens.clone() {
        let (app, barrier) = (t.app.clone(), barrier.clone());
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            call(&app, &tok, "POST", "/v1/teams/eps/tasks/claim-next", None).await
        }));
    }
    let mut seqs = Vec::new();
    for h in handles {
        let r = h.await.unwrap();
        assert_eq!(r.status, 200, "{}", r.body);
        seqs.push(
            r.json()["task"]["seq"]
                .as_i64()
                .unwrap_or_else(|| panic!("{}", r.body)),
        );
    }
    seqs.sort();
    assert_eq!(seqs, (1..=8).collect::<Vec<_>>());

    let r = call(
        &t.app,
        &tokens[0],
        "POST",
        "/v1/teams/eps/tasks",
        Some(json!({ "title": "contested" })),
    )
    .await;
    assert_eq!(r.json()["task"]["seq"], 9);
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for tok in [tokens[1].clone(), tokens[2].clone()] {
        let (app, barrier) = (t.app.clone(), barrier.clone());
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            call(&app, &tok, "POST", "/v1/teams/eps/tasks/9/claim", None).await
        }));
    }
    let mut statuses = Vec::new();
    for h in handles {
        let r = h.await.unwrap();
        statuses.push((r.status.as_u16(), r.json()["error"].clone()));
    }
    statuses.sort_by_key(|s| s.0);
    assert_eq!(statuses, vec![(200, Value::Null), (409, json!("conflict"))]);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'board.task.claim-next'"
        )
        .await,
        8
    );
}

#[tokio::test]
async fn limits_suspension_revocation_and_sessions() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(
        &url,
        "bc_board",
        "board_rate_per_minute = 60\nboard_rate_burst = 3",
    )
    .await;
    let ((_, ta), (_, tb)) = two(&t).await;

    // Per token: A's bucket empties, B's does not.
    for _ in 0..3 {
        assert_eq!(
            call(&t.app, &ta, "GET", "/v1/teams", None).await.status,
            200
        );
    }
    let r = call(&t.app, &ta, "GET", "/v1/teams", None).await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.json()["error"], "rate_limited");
    assert!(r.headers.contains_key("retry-after"));
    assert_eq!(
        call(&t.app, &tb, "GET", "/v1/teams", None).await.status,
        200
    );

    // The rest with the default limit.
    let t = setup_open(&url, "bc_board", "").await;
    let ((a, ta), (b, tb)) = two(&t).await;

    // A browser session: writes need the CSRF token; a person manages tasks but never claims.
    let c = account(&t.db, "carol", false).await;
    let (_, tc) = runner(&t.db, &c, "pc").await;
    call(
        &t.app,
        &tc,
        "POST",
        "/v1/teams/zeta/tasks",
        Some(json!({ "title": "x" })),
    )
    .await;
    let cookie = session(&t.db, &c, "test-browser").await;
    let body = json!({ "kind": "note", "text": "from the browser" }).to_string();
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/zeta/posts",
        &[
            ("cookie", cookie.clone()),
            ("content-type", "application/json".into()),
        ],
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let with_csrf = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/zeta/posts",
        &with_csrf,
        Some(body),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["author"]["name"], "carol");
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/zeta/tasks/1/claim",
        &with_csrf,
        None,
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (403, json!("forbidden")),
        "{}",
        r.body
    );
    let r = send(&t.app, "POST", "/v1/leases/tick", &with_csrf, None).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = send(
        &t.app,
        "GET",
        "/v1/teams/zeta/tasks",
        &[("cookie", cookie.clone())],
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "private, no-store");

    // Suspended: 403; revoked: 401.
    let admin = account(&t.db, "root-admin", true).await;
    let until = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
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
                b.uid,
                until,
                "testing",
            )
            .await
        })
    })
    .await;
    let r = call(&t.app, &tb, "GET", "/v1/teams/zeta/tasks", None).await;
    assert_eq!(r.status, 403, "{}", r.body);
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::revoke_account(
                db,
                c,
                ctx,
                Actor {
                    account: Some(admin.uid),
                    runner: None,
                },
                a.uid,
                None,
            )
            .await
        })
    })
    .await;
    let r = call(&t.app, &ta, "GET", "/v1/teams/zeta/tasks", None).await;
    assert_eq!(r.status, 401, "{}", r.body);
}

#[tokio::test]
async fn a_lease_tick_renews_only_the_callers_runner() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((a, ta), (b, tb)) = two(&t).await;
    for title in ["for a", "for b"] {
        call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/eta/tasks",
            Some(json!({ "title": title })),
        )
        .await;
    }
    assert_eq!(
        call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/eta/tasks/1/claim",
            Some(json!({ "leaseMs": 60000 }))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        call(
            &t.app,
            &tb,
            "POST",
            "/v1/teams/eta/tasks/2/claim",
            Some(json!({ "leaseMs": 60000 }))
        )
        .await
        .status,
        200
    );
    let lease = |seq: i64| {
        let db = t.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&db.s("SELECT lease_until FROM @@.tasks WHERE seq = $1"))
                .bind(seq)
                .fetch_one(&db.pool)
                .await
                .unwrap()
        }
    };
    let (a0, b0) = (lease(1).await, lease(2).await);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [a.uid.to_string()], "leaseMs": 600000 })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["renewed"], 1);
    assert!(lease(1).await > a0);
    assert_eq!(lease(2).await, b0, "B's lease is untouched");

    // A runner cannot name another account's owner.
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [b.uid.to_string()] })),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(lease(2).await, b0);
    // A second runner of A's account does not renew the first runner's lease either.
    let (_, ta2) = runner(&t.db, &a, "tablet").await;
    let before = lease(1).await;
    let r = call(
        &t.app,
        &ta2,
        "POST",
        "/v1/leases/tick",
        Some(json!({ "alive": [a.uid.to_string()] })),
    )
    .await;
    assert_eq!(r.json()["renewed"], 0, "{}", r.body);
    assert_eq!(lease(1).await, before);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'board.lease.tick'"
        )
        .await,
        1
    );
}

fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

#[tokio::test]
async fn a_session_or_another_runner_of_the_submitter_cannot_approve() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((a, ta), _) = two(&t).await;
    let c = account(&t.db, "carol", false).await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/theta/tasks",
        // A both adds and works it. Decider carol: A is not the decider, so it may not decide
        // on its own work (as the issuer and decider it could: `issuer` or `any_lead`).
        Some(json!({ "title": "x", "review": true, "decider": format!("lead:{}", c.uid) })),
    )
    .await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/theta/tasks",
        Some(json!({ "title": "y" })),
    )
    .await;
    let r = call(&t.app, &ta, "POST", "/v1/teams/theta/tasks/1/claim", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let epoch = r.json()["leaseEpoch"].clone();
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/theta/tasks/1/submit",
        Some(json!({ "result": { "summary": "done" }, "leaseEpoch": epoch })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // A's own session is A: no self-review, and a session is not the store's "person".
    let sa = session(&t.db, &a, "browser").await;
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/theta/tasks/1/approve",
        &session_headers(&sa),
        None,
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (403, json!("forbidden")),
        "{}",
        r.body
    );
    // Nor another computer of A's.
    let (_, ta2) = runner(&t.db, &a, "tablet").await;
    let r = call(
        &t.app,
        &ta2,
        "POST",
        "/v1/teams/theta/tasks/1/approve",
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    // A session never does a worker's operation, refused before the store runs.
    for path in [
        "/v1/teams/theta/tasks/2/claim",
        "/v1/teams/theta/tasks/claim-next",
        "/v1/teams/theta/tasks/1/release",
    ] {
        let r = send(&t.app, "POST", path, &session_headers(&sa), None).await;
        assert_eq!(r.status, 403, "{path}: {}", r.body);
        assert!(
            r.json()["message"]
                .as_str()
                .unwrap()
                .contains("needs a computer token"),
            "{}",
            r.body
        );
    }
    // Another account's session approves.
    let sc = session(&t.db, &c, "browser").await;
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/theta/tasks/1/approve",
        &session_headers(&sc),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // M1e: reopening a done task is the decider's (carol here), never the worker's own.
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/theta/tasks/1/reopen",
        &session_headers(&sa),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = send(
        &t.app,
        "POST",
        "/v1/teams/theta/tasks/1/reopen",
        &session_headers(&sc),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn claim_next_that_finds_nothing_writes_no_audit_row() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), _) = two(&t).await;
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/nobody-here/tasks/claim-next",
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"].is_null(), "{}", r.body);
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/iota/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    let r = call(&t.app, &ta, "POST", "/v1/teams/iota/tasks/claim-next", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["task"].is_null(), "{}", r.body);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action LIKE 'board.task.%'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_team_homed_on_another_computer_is_never_served() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), _) = two(&t).await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/ours/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(
        barycenter::migrate::check(&t.db).await,
        barycenter::migrate::Check::Ready
    );
    sqlx::query(&t.db.s(
        "INSERT INTO @@.teams (uid, team, home_host, created_at, updated_at) VALUES ('foreign-1', 'theirs', 'someones-laptop', 1, 1)",
    ))
    .execute(&t.db.pool)
    .await
    .unwrap();
    for (m, path) in [
        ("GET", "/v1/teams/theirs/tasks"),
        ("GET", "/v1/teams/theirs/posts"),
        ("POST", "/v1/teams/theirs/tasks/claim-next"),
    ] {
        let r = call(&t.app, &ta, m, path, None).await;
        assert_eq!(
            (r.status.as_u16(), r.json()["error"].clone()),
            (409, json!("conflict")),
            "{path}: {}",
            r.body
        );
    }
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/theirs/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    let r = call(&t.app, &ta, "GET", "/v1/teams", None).await;
    let names: Vec<String> = r.json()["teams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["team"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["ours"], "{}", r.body);
    assert_eq!(
        barycenter::migrate::check(&t.db).await,
        barycenter::migrate::Check::NotReady {
            reason: barycenter::migrate::FOREIGN_TEAMS.into()
        }
    );
    let e = barycenter::migrate::plan(&t.db).await.unwrap_err();
    assert!(
        e.contains("homed on another computer") && e.contains("theirs"),
        "{e}"
    );
}

#[tokio::test]
async fn team_quota_and_the_account_write_bucket() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "max_teams_created_per_account = 2").await;
    let ((a, ta), (_, tb)) = two(&t).await;
    for team in ["q1", "q2"] {
        let r = call(
            &t.app,
            &ta,
            "POST",
            &format!("/v1/teams/{team}/posts"),
            Some(json!({ "kind": "note", "text": "x" })),
        )
        .await;
        assert_eq!(r.status, 201, "{}", r.body);
    }
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/q3/tasks",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (409, json!("conflict")),
        "{}",
        r.body
    );
    assert!(
        r.json()["message"]
            .as_str()
            .unwrap()
            .contains("most allowed (2)"),
        "{}",
        r.body
    );
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.teams WHERE team = 'q3'").await,
        0
    );
    // Writing to an existing team (even one B created) is not a creation.
    assert_eq!(
        call(
            &t.app,
            &tb,
            "POST",
            "/v1/teams/q3/posts",
            Some(json!({ "kind": "note", "text": "x" }))
        )
        .await
        .status,
        201
    );
    assert_eq!(
        call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/q3/posts",
            Some(json!({ "kind": "note", "text": "y" }))
        )
        .await
        .status,
        201
    );
    assert_eq!(
        call(
            &t.app,
            &ta,
            "POST",
            "/v1/teams/q1/tasks",
            Some(json!({ "title": "x" }))
        )
        .await
        .status,
        201
    );
    let made: i64 = sqlx::query_scalar(
        &t.db
            .s("SELECT count(*) FROM @@.board_team_creators WHERE account_uid = $1"),
    )
    .bind(a.uid)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(made, 2);

    // Writes per account over all its runners: two runners do not double the limit.
    let t = setup_open(&url, "bc_board", "board_account_writes_per_minute = 3").await;
    let a = account(&t.db, "alice", false).await;
    let (_, t1) = runner(&t.db, &a, "one").await;
    let (_, t2) = runner(&t.db, &a, "two").await;
    for tok in [&t1, &t2, &t1] {
        assert_eq!(
            call(
                &t.app,
                tok,
                "POST",
                "/v1/teams/w/posts",
                Some(json!({ "kind": "note", "text": "x" }))
            )
            .await
            .status,
            201
        );
    }
    let r = call(
        &t.app,
        &t2,
        "POST",
        "/v1/teams/w/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"].clone()),
        (429, json!("rate_limited")),
        "{}",
        r.body
    );
    assert_eq!(
        call(&t.app, &t2, "GET", "/v1/teams/w/posts", None)
            .await
            .status,
        200,
        "reads are not counted"
    );
}

#[tokio::test]
async fn hostile_team_ids_are_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), _) = two(&t).await;
    let long = "a".repeat(129);
    for team in [
        "a%2Fb",
        "..",
        "a%00b",
        "a%20b",
        "%C3%A9t%C3%A9",
        "a.b",
        "%E2%80%8Bx",
        long.as_str(),
    ] {
        for (m, path) in [
            ("GET", format!("/v1/teams/{team}/tasks")),
            ("POST", format!("/v1/teams/{team}/posts")),
        ] {
            let r = call(
                &t.app,
                &ta,
                m,
                &path,
                Some(json!({ "kind": "note", "text": "x" })),
            )
            .await;
            assert_eq!(r.status, 422, "{path}: {}", r.body);
            assert_eq!(r.json()["error"], "invalid", "{path}");
        }
    }
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.teams").await, 0);
}

#[tokio::test]
async fn a_failed_commit_is_outcome_unknown_without_retry_after() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((_, ta), _) = two(&t).await;
    let mut su = sqlx::PgConnection::connect(&url).await.unwrap();
    let fname = t.db.s("@@.fail_at_commit");
    sqlx::query(&format!(
        "CREATE FUNCTION {fname}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$"
    ))
    .execute(&mut su)
    .await
    .unwrap();
    sqlx::query(&t.db.s(&format!(
        "CREATE CONSTRAINT TRIGGER fail_at_commit AFTER INSERT ON @@.audit_log DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {fname}()"
    )))
    .execute(&mut su)
    .await
    .unwrap();
    let r = call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/kappa/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 500, "{}", r.body);
    assert_eq!(r.json()["error"], "outcome_unknown", "{}", r.body);
    assert!(!r.headers.contains_key("retry-after"));
}

/// A real deadlock: the request holds the team row and waits for the account row (the audit
/// row's foreign key) while another session holds the account row and waits for the team row.
/// PostgreSQL aborts the request's transaction (it waited first, so its deadlock check runs
/// first); the request runs again and succeeds once the other session ends.
#[tokio::test]
async fn a_deadlock_runs_the_whole_transaction_again() {
    let Some(url) = pg_url() else { return };
    let t = setup_open(&url, "bc_board", "").await;
    let ((a, ta), _) = two(&t).await;
    call(
        &t.app,
        &ta,
        "POST",
        "/v1/teams/lambda/posts",
        Some(json!({ "kind": "note", "text": "first" })),
    )
    .await;

    let mut other = sqlx::PgConnection::connect(&url).await.unwrap();
    sqlx::query("SET deadlock_timeout = '10s'")
        .execute(&mut other)
        .await
        .unwrap();
    sqlx::query("BEGIN").execute(&mut other).await.unwrap();
    sqlx::query(
        &t.db
            .s("SELECT 1 FROM @@.accounts WHERE uid = $1 FOR UPDATE"),
    )
    .bind(a.uid)
    .execute(&mut other)
    .await
    .unwrap();
    let (app, tok) = (t.app.clone(), ta.clone());
    let req = tokio::spawn(async move {
        call(
            &app,
            &tok,
            "POST",
            "/v1/teams/lambda/posts",
            Some(json!({ "kind": "note", "text": "second" })),
        )
        .await
    });
    // Let the request lock the team row and block on the account row.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    sqlx::query(
        &t.db
            .s("UPDATE @@.teams SET name = name WHERE team = 'lambda'"),
    )
    .execute(&mut other)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut other).await.unwrap();
    let r = req.await.unwrap();
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.posts").await, 2);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'board.post'"
        )
        .await,
        2
    );
}

/// Schema v5 (the team quota table) on a database a v4 binary left, and on a schema owner
/// role is covered by tests/pg.rs; here: v4 → v5 (and v6, M1e) once, the quota works after
/// it, idempotent.
#[tokio::test]
async fn a_version_4_database_upgrades_to_5_once() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "bc_board_v4");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 4).await.unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26]
    );
    assert!(plan.board_steps.is_empty());
    assert_eq!(
        barycenter::migrate::apply(&mdb).await.unwrap().steps.len(),
        22
    );
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let db = Arc::new(Db::connect_lazy(&cfg, barycenter::db::Mode::Serve));
    assert_eq!(
        barycenter::migrate::check(&db).await,
        barycenter::migrate::Check::Ready
    );
    let app = app_for(&db, &cfg);
    let a = account(&db, "alice", false).await;
    let (_, ta) = runner(&db, &a, "laptop").await;
    let r = call(
        &app,
        &ta,
        "POST",
        "/v1/teams/upgraded/posts",
        Some(json!({ "kind": "note", "text": "x" })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        count(&db, "SELECT count(*) FROM @@.board_team_creators").await,
        1
    );
}
