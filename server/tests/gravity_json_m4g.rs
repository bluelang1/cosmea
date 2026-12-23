//! Stage M4g follow-up against a real PostgreSQL: `GET /v1/gravity/scores[/{subject}]` follow
//! the score pages' listing rules. The list holds only listed, shown subjects (at least
//! `min_events` scored events, account neither suspended nor revoked, runner not revoked);
//! one subject that the profile page would not show answers the same 404 as an unknown one,
//! except to its own account; no event names its task. `[gravity] min_events` is 3 here.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::db::Db;
use serde_json::Value;
use support::*;
use uuid::Uuid;

/// Every task uid written below starts with this, so a body that names a task is caught.
const SECRET: &str = "secret-task";

async fn get(app: &Router, tok: &str, path: &str) -> Res {
    let h = vec![("authorization", format!("Bearer {tok}"))];
    send(app, "GET", path, &h, None).await
}

async fn scores(app: &Router, tok: &str, query: &str) -> Value {
    let r = get(app, tok, &format!("/v1/gravity/scores{query}")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains('@'), "no email anywhere: {}", r.body);
    assert!(!r.body.contains(SECRET), "no task uid: {}", r.body);
    r.json()
}

fn subjects(v: &Value) -> Vec<String> {
    v["scores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["subject"].as_str().unwrap().to_string())
        .collect()
}

/// `n` approvals from `by` an hour ago (another account's: each one is scored).
async fn approvals(db: &Db, worker: Uuid, runner: Option<Uuid>, by: Uuid, n: usize) {
    for i in 0..n {
        sqlx::query(&db.s(
            "INSERT INTO @@.gravity_events (at, account_uid, runner_uid, kind, team, task_uid,
               task_seq, task_type, actor_account_uid, detail, product, model, is_foreign,
               first_submission)
             VALUES (clock_timestamp() - interval '1 hour', $1, $2, 'work_approved', 'inserted',
               $3, 1, 'implement', $4, '{}', 'claude', 'opus', true, true)",
        ))
        .bind(worker)
        .bind(runner)
        .bind(format!("{SECRET}-{worker}-{i}"))
        .bind(by)
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn the_gravity_json_lists_and_shows_only_what_the_pages_show() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4g_json", "", |c| {
        c.gravity.min_events = 3;
        c.pause.failures = 0;
    })
    .await;
    let (app, db) = (&t.app, &t.db);
    let ann = account(db, "annview", false).await;
    let bob = account(db, "bobwork", false).await;
    let carol = account(db, "carolfew", false).await;
    let dave = account(db, "davesusp", false).await;
    let eve = account(db, "evegone", false).await;
    let (_, ta) = runner(db, &ann, "laptop").await;
    let (bob_r, _) = runner(db, &bob, "desktop").await;
    let (_, tc) = runner(db, &carol, "studio").await;
    let (eve_r, _) = runner(db, &eve, "old-box").await;
    let (_, te) = runner(db, &eve, "new-box").await;
    // bob: listed on his runner; carol: below the minimum; dave: listed, to be suspended;
    // eve: listed, her runner to be revoked.
    approvals(db, bob.uid, Some(bob_r), ann.uid, 3).await;
    approvals(db, carol.uid, None, ann.uid, 2).await;
    approvals(db, dave.uid, None, ann.uid, 3).await;
    approvals(db, eve.uid, Some(eve_r), ann.uid, 3).await;
    let acc = |u: Uuid| format!("account:{u}");
    let profile = |u: Uuid| format!("profile:{u}:claude:implement:opus");

    // Before any suspension: every subject at the minimum, nobody below it.
    let all = scores(app, &ta, "").await;
    let got = subjects(&all);
    assert_eq!(all["total"], 8, "{all}");
    assert!(got.contains(&acc(dave.uid)) && got.contains(&format!("runner:{eve_r}")));
    assert!(
        !got.iter().any(|s| s.contains(&carol.uid.to_string())),
        "{all}"
    );

    // Suspend dave, revoke eve's old runner: hidden at the next read (no cache).
    sqlx::query(
        &db.s("UPDATE @@.accounts SET suspended_until = now() + interval '1 hour' WHERE uid = $1"),
    )
    .bind(dave.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(&db.s("UPDATE @@.runners SET revoked_at = now() WHERE uid = $1"))
        .bind(eve_r)
        .execute(&db.pool)
        .await
        .unwrap();
    let all = scores(app, &ta, "").await;
    let mut got = subjects(&all);
    got.sort();
    let mut want = vec![
        acc(bob.uid),
        format!("runner:{bob_r}"),
        profile(bob.uid),
        acc(eve.uid),
        profile(eve.uid),
    ];
    want.sort();
    assert_eq!(got, want, "{all}");
    assert_eq!(all["total"], 5);
    assert!(all["next"].is_null());
    for (i, s) in all["scores"].as_array().unwrap().iter().enumerate() {
        assert_eq!(s["listed"], true, "{s}");
        assert_eq!(s["rank"], i as i64 + 1, "{s}");
    }

    // Filters and paging count only shown subjects.
    let p = scores(app, &ta, "?limit=2").await;
    assert_eq!(
        (p["total"].clone(), p["next"].clone()),
        (5.into(), 2.into())
    );
    let p = scores(app, &ta, "?limit=2&offset=4").await;
    assert_eq!(p["scores"].as_array().unwrap().len(), 1, "{p}");
    assert_eq!(p["scores"][0]["rank"], 5);
    assert!(p["next"].is_null());
    assert_eq!(scores(app, &ta, "?kind=runner").await["total"], 1);
    assert_eq!(scores(app, &ta, "?kind=account").await["total"], 2);
    assert_eq!(scores(app, &ta, "?product=claude").await["total"], 2);
    assert_eq!(scores(app, &ta, "?type=implement").await["total"], 5);

    // One subject: below the minimum, suspended, revoked runner and unknown answer the same
    // 404 to another member (only the subject id in the message differs).
    let unknown = acc(Uuid::now_v7());
    let base = get(app, &ta, &format!("/v1/gravity/scores/{unknown}")).await;
    assert_eq!(base.status, 404, "{}", base.body);
    let norm = |body: &str, id: &str| body.replace(id, "<subject>");
    for id in [
        acc(carol.uid),
        profile(carol.uid),
        acc(dave.uid),
        profile(dave.uid),
        format!("runner:{eve_r}"),
    ] {
        let r = get(app, &ta, &format!("/v1/gravity/scores/{id}")).await;
        assert_eq!(r.status, base.status, "{id}: {}", r.body);
        assert_eq!(norm(&r.body, &id), norm(&base.body, &unknown), "{id}");
    }

    // The subject's own account sees it: carol below the minimum (listed: false), eve her
    // revoked runner (its owner).
    let r = get(app, &tc, &format!("/v1/gravity/scores/{}", acc(carol.uid))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["listed"], false);
    assert_eq!(r.json()["scoredEvents"], 2);
    let r = get(app, &te, &format!("/v1/gravity/scores/runner:{eve_r}")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["listed"], true);

    // A listed subject to another member: its events by task type only, no task uid, no id.
    let r = get(app, &ta, &format!("/v1/gravity/scores/{}", acc(bob.uid))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(SECRET), "a task uid leaked: {}", r.body);
    assert!(!r.body.contains("taskUid"), "{}", r.body);
    let v = r.json();
    assert_eq!(v["listed"], true);
    let ev = v["events"].as_array().unwrap();
    assert_eq!(ev.len(), 3, "{v}");
    for e in ev {
        assert_eq!(e["taskType"], "implement");
        assert!(e.get("id").is_none(), "{e}");
        assert!(e.get("taskUid").is_none(), "{e}");
    }
}

/// `GET /v1/gravity/events?account=`: another account's events only when the score pages show
/// it (else the same 404 as an unknown account), and then without task or attempt identifiers;
/// the account itself gets every field.
#[tokio::test]
async fn another_accounts_gravity_events_follow_the_listing_rules() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4g_events", "", |c| {
        c.gravity.min_events = 3;
        c.pause.failures = 0;
    })
    .await;
    let (app, db) = (&t.app, &t.db);
    let ann = account(db, "annview", false).await;
    let bob = account(db, "bobwork", false).await;
    let carol = account(db, "carolfew", false).await;
    let dave = account(db, "davesusp", false).await;
    let zed = account(db, "zednone", false).await;
    let (_, ta) = runner(db, &ann, "laptop").await;
    let (bob_r, _) = runner(db, &bob, "desktop").await;
    let (_, tc) = runner(db, &carol, "studio").await;
    // bob: listed; carol: below the minimum; dave: listed, then suspended; zed: no events.
    approvals(db, bob.uid, Some(bob_r), ann.uid, 3).await;
    approvals(db, carol.uid, None, ann.uid, 2).await;
    approvals(db, dave.uid, None, ann.uid, 3).await;
    // One event of bob's whose detail names its task (detail is never shown to another member).
    sqlx::query(&db.s(
        "INSERT INTO @@.gravity_events (at, account_uid, kind, team, task_uid, task_seq,
           task_type, actor_account_uid, detail)
         VALUES (clock_timestamp(), $1, 'task_cancelled', 'inserted', $2, 7, 'implement', $3,
           jsonb_build_object('reason', 'cancelled', 'note', $2::text))",
    ))
    .bind(bob.uid)
    .bind(format!("{SECRET}-detail"))
    .bind(ann.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        &db.s("UPDATE @@.accounts SET suspended_until = now() + interval '1 hour' WHERE uid = $1"),
    )
    .bind(dave.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    let events = |u: Uuid| format!("/v1/gravity/events?account={u}");

    // Hidden to another member: the same status and body as an unknown account (only the uid
    // in the message differs).
    let unknown = Uuid::now_v7();
    let base = get(app, &ta, &events(unknown)).await;
    assert_eq!(base.status, 404, "{}", base.body);
    let norm = |body: &str, id: Uuid| body.replace(&id.to_string(), "<account>");
    for u in [carol.uid, dave.uid, zed.uid] {
        let r = get(app, &ta, &events(u)).await;
        assert_eq!(r.status, base.status, "{u}: {}", r.body);
        assert_eq!(norm(&r.body, u), norm(&base.body, unknown), "{u}");
        let r = get(app, &ta, &format!("{}&limit=1", events(u))).await;
        assert_eq!(norm(&r.body, u), norm(&base.body, unknown), "{u}");
    }

    // The account itself: every field, below the minimum too (also on /v1/me/gravity/events).
    for path in [events(carol.uid), "/v1/me/gravity/events".to_string()] {
        let r = get(app, &tc, &path).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        assert!(r.body.contains(SECRET), "{}", r.body);
        let v = r.json();
        let ev = v["events"].as_array().unwrap();
        assert_eq!(ev.len(), 2, "{v}");
        for k in [
            "id",
            "team",
            "taskUid",
            "task",
            "attemptId",
            "detail",
            "taskType",
        ] {
            assert!(ev[0].get(k).is_some(), "{path}: {k} missing in {}", ev[0]);
        }
    }

    // A listed account to another member: no task or attempt identifiers anywhere, paged by id.
    let r = get(app, &ta, &format!("{}&limit=2", events(bob.uid))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(SECRET), "a task uid leaked: {}", r.body);
    let v = r.json();
    assert_eq!(v["account"]["uid"], bob.uid.to_string());
    assert_eq!(v["account"]["nickname"], "bobwork");
    let ev = v["events"].as_array().unwrap();
    assert_eq!(ev.len(), 2, "{v}");
    assert_eq!(ev[0]["kind"], "task_cancelled");
    for e in ev {
        for k in ["team", "taskUid", "task", "attemptId", "detail"] {
            assert!(e.get(k).is_none(), "{k} in {e}");
        }
        for k in [
            "id",
            "at",
            "kind",
            "taskType",
            "actor",
            "points",
            "pointsBasis",
        ] {
            assert!(e.get(k).is_some(), "{k} missing in {e}");
        }
        assert_eq!(e["taskType"], "implement");
        assert_eq!(e["actor"]["nickname"], "annview");
    }
    let next = v["next"].as_i64().unwrap();
    assert_eq!(next, ev[1]["id"].as_i64().unwrap());
    let r = get(app, &ta, &format!("{}&before={next}", events(bob.uid))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(SECRET), "a task uid leaked: {}", r.body);
    assert_eq!(
        r.json()["events"].as_array().unwrap().len(),
        2,
        "{}",
        r.body
    );
    assert!(r.json()["next"].is_null());

    // A suspended approver (dave) is not named to another member, on either route.
    approvals(db, bob.uid, None, dave.uid, 1).await;
    let r = get(app, &ta, &events(bob.uid)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(&dave.uid.to_string()), "{}", r.body);
    assert!(!r.body.contains("davesusp"), "{}", r.body);
    let v = r.json();
    let ev = v["events"].as_array().unwrap();
    assert_eq!(ev.iter().filter(|e| e["actor"].is_null()).count(), 1, "{v}");
    let r = get(app, &ta, &format!("/v1/gravity/scores/account:{}", bob.uid)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains(&dave.uid.to_string()), "{}", r.body);
    assert!(!r.body.contains("davesusp"), "{}", r.body);
    let v = r.json();
    let ev = v["events"].as_array().unwrap();
    assert!(ev.iter().any(|e| e["counterpart"].is_null()), "{v}");
    assert!(
        ev.iter().any(|e| e["counterpart"]["nickname"] == "annview"),
        "{v}"
    );
}
