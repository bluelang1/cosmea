//! Stage M4g against a real PostgreSQL: the read-only score dashboard (`/scores`) and profiles
//! (`/scores/{subject}`). Ledger rows are written straight into `gravity_events` (standing for
//! what the server wrote; the API never takes them from a client), as in `gravity_m4e.rs`.
//! `[gravity] min_events` is 3 here so a listed subject needs only a few rows. Skipped without
//! `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use barycenter::dashboard::path_segment;
use barycenter::db::Db;
use serde_json::json;
use support::*;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

async fn db_now(db: &Db) -> OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// What one ledger row says (the worker, its computer and profile, the task's type).
struct Ev<'a> {
    at: OffsetDateTime,
    worker: Uuid,
    kind: &'a str,
    task: String,
    actor: Option<Uuid>,
    runner: Option<Uuid>,
    product: &'a str,
    model: &'a str,
    task_type: &'a str,
}

async fn event(db: &Db, e: Ev<'_>) {
    sqlx::query(&db.s(
        "INSERT INTO @@.gravity_events (at, account_uid, kind, team, task_uid, task_seq, task_type,
           actor_account_uid, detail, runner_uid, product, model, is_foreign, first_submission)
         VALUES ($1, $2, $3, 'inserted', $4, 1, $5, $6, $7, $8, $9, $10, true, true)",
    ))
    .bind(e.at)
    .bind(e.worker)
    .bind(e.kind)
    .bind(&e.task)
    .bind(e.task_type)
    .bind(e.actor)
    .bind(json!({}))
    .bind(e.runner)
    .bind(e.product)
    .bind(e.model)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// `n` approvals of `worker` by `approver` at `at` (one task each).
#[allow(clippy::too_many_arguments)]
async fn approvals(
    db: &Db,
    at: OffsetDateTime,
    worker: Uuid,
    approver: Uuid,
    runner: Option<Uuid>,
    n: usize,
    tag: &str,
    profile: (&str, &str, &str),
) {
    for i in 0..n {
        event(
            db,
            Ev {
                at: at - Duration::seconds(i as i64),
                worker,
                kind: "work_approved",
                task: format!("{tag}-{i}"),
                actor: Some(approver),
                runner,
                product: profile.0,
                model: profile.1,
                task_type: profile.2,
            },
        )
        .await;
    }
}

fn section<'a>(body: &'a str, from: &str, to: &str) -> &'a str {
    let a = body.find(&format!("id=\"{from}\"")).expect(from);
    let b = body[a..].find(&format!("id=\"{to}\"")).expect(to) + a;
    &body[a..b]
}

fn no_private_data(body: &str, emails: &[String]) {
    assert!(!body.contains('@'), "an @ on the page:\n{body}");
    for e in emails {
        assert!(!body.contains(e.as_str()), "{e} on the page");
    }
}

const HOSTILE_TYPE: &str = "<script>alert(1)</script>";
const HOSTILE_PRODUCT: &str = "p\"><img src=x onerror=alert(2)>";
const HOSTILE_MODEL: &str = "m&'\u{202e}x";

#[tokio::test]
async fn the_dashboard_lists_only_members_above_the_minimum_and_never_emails() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4g", "", |c| {
        c.gravity.min_events = 3;
        c.pause.failures = 0;
    })
    .await;
    let ann = account(&t.db, "annview", false).await;
    let bob = account(&t.db, "bobwork", false).await;
    let carol = account(&t.db, "carolfew", false).await;
    let dave = account(&t.db, "davesusp", false).await;
    let eve = account(&t.db, "evehostile", false).await;
    let fred = account(&t.db, "fredold", false).await;
    let gina = account(&t.db, "ginaboth", false).await;
    let hank = account(&t.db, "hanklow", false).await;
    let (bob_runner, _) = runner(&t.db, &bob, "desktop").await;
    let (dave_runner, _) = runner(&t.db, &dave, "attic").await;
    let emails: Vec<String> = [&ann, &bob, &carol, &dave, &eve, &fred, &gina, &hank]
        .iter()
        .map(|a| a.email.clone())
        .collect();
    let now = db_now(&t.db).await;
    let claude = ("claude", "opus", "implement");
    // bob: 4 approvals by ann this week and one failure on his computer (5 scored events).
    approvals(
        &t.db,
        now,
        bob.uid,
        ann.uid,
        Some(bob_runner),
        4,
        "bob",
        claude,
    )
    .await;
    event(
        &t.db,
        Ev {
            at: now,
            worker: bob.uid,
            kind: "attempt_failed",
            task: "bob-fail".into(),
            actor: Some(bob.uid),
            runner: Some(bob_runner),
            product: "claude",
            model: "opus",
            task_type: "implement",
        },
    )
    .await;
    // carol: 2 scored events, below the minimum of 3.
    approvals(&t.db, now, carol.uid, ann.uid, None, 2, "carol", claude).await;
    // dave: listed by count, but suspended.
    approvals(
        &t.db,
        now,
        dave.uid,
        ann.uid,
        Some(dave_runner),
        4,
        "dave",
        claude,
    )
    .await;
    sqlx::query(
        &t.db
            .s("UPDATE @@.accounts SET suspended_until = now() + interval '1 hour' WHERE uid = $1"),
    )
    .bind(dave.uid)
    .execute(&t.db.pool)
    .await
    .unwrap();
    // eve: a profile with a hostile type, product and model.
    approvals(
        &t.db,
        now,
        eve.uid,
        ann.uid,
        None,
        3,
        "eve",
        (HOSTILE_PRODUCT, HOSTILE_MODEL, HOSTILE_TYPE),
    )
    .await;
    // fred: listed, but every event is 20 days old (not this week, not rising).
    approvals(
        &t.db,
        now - Duration::days(20),
        fred.uid,
        ann.uid,
        None,
        3,
        "fred",
        ("claude", "sonnet", "research"),
    )
    .await;
    // bob: listed overall, but one research event only (below the minimum for that type).
    approvals(
        &t.db,
        now,
        bob.uid,
        carol.uid,
        None,
        1,
        "bobres",
        ("claude", "opus", "research"),
    )
    .await;
    // gina: 3 old and 2 new events (rising); an empty product and a model with outer spaces.
    let gina_profile = ("", " spaced ", "implement");
    approvals(
        &t.db,
        now - Duration::days(20),
        gina.uid,
        ann.uid,
        None,
        3,
        "ginaold",
        gina_profile,
    )
    .await;
    approvals(
        &t.db,
        now,
        gina.uid,
        carol.uid,
        None,
        2,
        "ginanew",
        gina_profile,
    )
    .await;
    // hank: listed with a negative score under a made-up product: forms no product group.
    for i in 0..3 {
        event(
            &t.db,
            Ev {
                at: now,
                worker: hank.uid,
                kind: "work_rejected",
                task: format!("hank-{i}"),
                actor: Some(ann.uid),
                runner: None,
                product: "spamprod",
                model: "spammodel",
                task_type: "implement",
            },
        )
        .await;
    }

    let cookie = session(&t.db, &ann, "test").await;

    // Signed out: the same redirect to sign in as the other pages.
    let r = get(&t.app, "/scores", None).await;
    assert!(r.status.is_redirection(), "{}", r.status);
    assert!(r.location().starts_with("/?return_to="), "{}", r.location());

    let r = get(&t.app, "/scores", Some(&cookie)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    security_headers_ok(&r.headers);
    let body = &r.body;
    no_private_data(body, &emails);
    assert!(body.contains("early formula"), "the caveat");
    assert!(!body.contains("id=\"truncated\""));
    // Listed: bob, eve, fred. Not listed: carol (below the minimum), dave (suspended), nor
    // their computers.
    for listed in ["bobwork", "evehostile", "fredold"] {
        assert!(body.contains(listed), "{listed} missing");
    }
    for hidden in ["carolfew", "davesusp"] {
        assert!(!body.contains(hidden), "{hidden} listed");
    }
    assert!(!body.contains(&carol.uid.to_string()));
    assert!(!body.contains(&dave.uid.to_string()));
    assert!(!body.contains(&dave_runner.to_string()));
    // No task data, no forms but the sign-out button of the navigation.
    assert!(!body.contains("bob-0") && !body.contains("bob-fail"));
    assert_eq!(body.matches("<form").count(), 1, "only the sign-out form");
    assert!(body.contains("<form method=\"post\" action=\"/auth/logout\">"));
    // Hostile ledger text is escaped.
    assert!(!body.contains("<script>") && !body.contains("<img"));
    assert!(body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(body.contains("p&quot;&gt;&lt;img src=x onerror=alert(2)&gt;"));
    assert!(body.contains("m&amp;&#39;"));
    assert!(
        body.contains("[U+202E]"),
        "the bidi control is shown as a code"
    );
    // This week: bob, not fred. Rising: bob, not fred.
    let week = section(body, "top-week", "rising");
    assert!(
        week.contains("bobwork") && !week.contains("fredold"),
        "{week}"
    );
    let rising = section(body, "rising", "by-type");
    assert!(
        rising.contains("bobwork") && !rising.contains("fredold"),
        "{rising}"
    );
    // Per type and per product and model.
    let types = section(body, "by-type", "by-product");
    assert!(
        types.contains("implement") && types.contains("research"),
        "{types}"
    );
    let products = section(body, "by-product", "reliability");
    assert!(
        products.contains("claude") && products.contains("sonnet"),
        "{products}"
    );
    // Reliability: bob's computer, 4 approved against 1 failure.
    let rel = section(body, "reliability", "full");
    assert!(rel.contains(&bob_runner.to_string()), "{rel}");
    assert!(rel.contains("80.0%"), "{rel}");

    // Filters.
    let r = get(&t.app, "/scores?kind=runner", Some(&cookie)).await;
    assert_eq!(r.status, 200);
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert!(full.contains(&bob_runner.to_string()), "{full}");
    let r = get(&t.app, "/scores?type=research", Some(&cookie)).await;
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert!(
        full.contains("fredold") && !full.contains("bobwork"),
        "{full}"
    );
    let r = get(&t.app, "/scores?period=week", Some(&cookie)).await;
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert!(
        full.contains("bobwork") && !full.contains("fredold"),
        "{full}"
    );
    let r = get(&t.app, "/scores?product=claude&model=opus", Some(&cookie)).await;
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert!(
        full.contains("bobwork") && !full.contains("fredold"),
        "{full}"
    );
    let r = get(
        &t.app,
        &format!("/scores?type={}", "x".repeat(129)),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, 400);
    for bad in [
        "kind=team",
        "period=month",
        "page=0",
        "kind=account&model=opus",
    ] {
        let r = get(&t.app, &format!("/scores?{bad}"), Some(&cookie)).await;
        assert_eq!(r.status, 400, "{bad}");
        no_private_data(&r.body, &emails);
    }

    // Profiles: the events behind the score, tasks by type only.
    let p = format!("/scores/{}", path_segment(&format!("account:{}", bob.uid)));
    let r = get(&t.app, &p, Some(&cookie)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    security_headers_ok(&r.headers);
    no_private_data(&r.body, &emails);
    assert!(r
        .body
        .contains("another account approved the first submission"));
    assert!(r.body.contains("annview"), "the decider by nickname");
    assert!(
        !r.body.contains("bob-0") && !r.body.contains("bob-fail"),
        "no task uid"
    );
    let r = get(
        &t.app,
        &format!("/scores/{}", path_segment(&format!("runner:{bob_runner}"))),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, 200);
    no_private_data(&r.body, &emails);
    let hostile = format!(
        "profile:{}:{HOSTILE_PRODUCT}:{HOSTILE_TYPE}:{HOSTILE_MODEL}",
        eve.uid
    );
    let r = get(
        &t.app,
        &format!("/scores/{}", path_segment(&hostile)),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains("<script>") && !r.body.contains("<img"));
    no_private_data(&r.body, &emails);
    // The dashboard links to that profile with the same encoding.
    let r2 = get(&t.app, "/scores", Some(&cookie)).await;
    assert!(r2.body.contains(&path_segment(&hostile)));

    // Below the minimum, suspended, unknown, malformed: the same 404 to others.
    let not_found = |r: &Res| {
        assert_eq!(r.status, 404, "{}", r.body);
        no_private_data(&r.body, &emails);
    };
    for id in [
        format!("account:{}", carol.uid),
        format!("account:{}", dave.uid),
        format!("runner:{dave_runner}"),
        format!("account:{}", Uuid::new_v4()),
        "nonsense".to_string(),
    ] {
        let r = get(
            &t.app,
            &format!("/scores/{}", path_segment(&id)),
            Some(&cookie),
        )
        .await;
        not_found(&r);
    }
    // carol sees her own unlisted profile.
    let carol_cookie = session(&t.db, &carol, "test").await;
    let r = get(
        &t.app,
        &format!(
            "/scores/{}",
            path_segment(&format!("account:{}", carol.uid))
        ),
        Some(&carol_cookie),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("not listed yet"));
    no_private_data(&r.body, &emails);

    // A suspended member is refused the pages (403), as the board pages refuse it.
    let dave_cookie = session(&t.db, &dave, "test").await;
    for path in ["/scores".to_string(), p.clone()] {
        let r = get(&t.app, &path, Some(&dave_cookie)).await;
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }

    // Read-only: no other method on either path (405, as notes-m4g says).
    for path in ["/scores".to_string(), p.clone()] {
        for m in ["POST", "PUT", "DELETE", "PATCH"] {
            let r = send(&t.app, m, &path, &[("cookie", cookie.clone())], None).await;
            assert_eq!(r.status, 405, "{m} {path}");
        }
    }

    // Per type: bob is listed overall but has 1 research event, below the minimum of 3.
    let r = get(&t.app, "/scores", Some(&cookie)).await;
    let types = section(&r.body, "by-type", "by-product");
    let research = &types[types.find("research").unwrap()..];
    assert!(
        research.contains("fredold") && !research.contains("bobwork"),
        "{research}"
    );
    // Rising: gina, with old and new events.
    let rising = section(&r.body, "rising", "by-type");
    assert!(rising.contains("ginaboth"), "{rising}");
    // Product groups: hank's negative profile forms none; gina's empty product stays a filter.
    let products = section(&r.body, "by-product", "reliability");
    assert!(
        !products.contains("spamprod") && !products.contains("hanklow"),
        "{products}"
    );
    let link = "/scores?kind=profile&amp;product=&amp;model=+spaced+";
    assert!(products.contains(link), "{products}");
    let r = get(&t.app, &link.replace("&amp;", "&"), Some(&cookie)).await;
    assert_eq!(r.status, 200);
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert!(
        full.contains("ginaboth") && !full.contains("bobwork"),
        "{full}"
    );
    // A model with outer spaces is part of the profile id (not trimmed).
    let id = format!("profile:{}::implement: spaced ", gina.uid);
    let r = get(
        &t.app,
        &format!("/scores/{}", path_segment(&id)),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // Within the cache window: a suspension and a revoked computer hide at once.
    sqlx::query(
        &t.db
            .s("UPDATE @@.accounts SET suspended_until = now() + interval '1 hour' WHERE uid = $1"),
    )
    .bind(fred.uid)
    .execute(&t.db.pool)
    .await
    .unwrap();
    sqlx::query(
        &t.db
            .s("UPDATE @@.runners SET revoked_at = now() WHERE uid = $1"),
    )
    .bind(bob_runner)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = get(&t.app, "/scores", Some(&cookie)).await;
    assert!(!r.body.contains("fredold"), "suspended fred still listed");
    assert!(
        !r.body.contains(&bob_runner.to_string()),
        "revoked runner listed"
    );
    assert!(r.body.contains("bobwork"), "bob's account stays");
    for id in [
        format!("account:{}", fred.uid),
        format!("runner:{bob_runner}"),
    ] {
        let r = get(
            &t.app,
            &format!("/scores/{}", path_segment(&id)),
            Some(&cookie),
        )
        .await;
        not_found(&r);
    }
}

#[tokio::test]
async fn the_full_list_pages_by_fifty_and_a_truncated_read_says_so() {
    let Some(url) = pg_url() else { return };
    let t = setup_with(&url, "bc_m4g_page", "", |c| {
        c.gravity.min_events = 1;
        c.gravity.max_events = 60;
    })
    .await;
    let ann = account(&t.db, "annpager", false).await;
    let now = db_now(&t.db).await;
    // 61 workers with one approval each; the read keeps the newest 60 events, so 60 subjects
    // are listed (50 on page 1, 10 on page 2) and the read is truncated.
    for i in 0..61 {
        let w = account(&t.db, &format!("worker{i:02}"), false).await;
        approvals(
            &t.db,
            now - Duration::seconds(i),
            w.uid,
            ann.uid,
            None,
            1,
            &format!("w{i}"),
            ("claude", "opus", "implement"),
        )
        .await;
    }
    let cookie = session(&t.db, &ann, "test").await;
    let r = get(&t.app, "/scores", Some(&cookie)).await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("id=\"truncated\""), "the truncated notice");
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert_eq!(full.matches("<tr><td class=\"num\">").count(), 50, "{full}");
    assert!(full.contains("<td class=\"num\">50</td>"));
    assert!(!full.contains("<td class=\"num\">51</td>"));
    assert!(
        full.contains("href=\"/scores?page=2\" rel=\"next\""),
        "{full}"
    );
    assert!(!full.contains("rel=\"prev\""));
    let r = get(&t.app, "/scores?page=2", Some(&cookie)).await;
    assert_eq!(r.status, 200);
    let full = &r.body[r.body.find("id=\"full\"").unwrap()..];
    assert_eq!(full.matches("<tr><td class=\"num\">").count(), 10, "{full}");
    assert!(
        full.contains("<td class=\"num\">51</td>") && full.contains("<td class=\"num\">60</td>")
    );
    assert!(full.contains("href=\"/scores\" rel=\"prev\""), "{full}");
    assert!(!full.contains("rel=\"next\""));
    // The oldest worker fell out of the bounded read: not listed.
    assert!(!r.body.contains("worker60"));
    let r = get(&t.app, "/scores?page=3", Some(&cookie)).await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("No one has enough scored events yet."));
}
