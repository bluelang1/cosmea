//! Device login (RFC 8628) against a real PostgreSQL (stage M1c part 3). Gated like the other
//! Barycenter PostgreSQL tests (`BBARIT_TEST_PG_URL`, `BBARIT_TEST_PG_REQUIRED=1`); every test
//! migrates a fresh schema of its own.

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use barycenter::accounts::{self, Actor};
use barycenter::clock::Ctx;
use barycenter::db::Db;
use barycenter::device::{self, Decided, Poll};
use serde_json::{json, Value};
use support::*;

/// `POST /auth/device/code` as `cosmea login` sends it; returns the answer's JSON.
async fn request(t: &T, name: &str) -> Value {
    let r = post_json(
        &t.app,
        "/auth/device/code",
        json!({ "runner_name": name, "client_name": "cosmea", "client_version": "0.1.0" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    r.json()
}

/// Forget when the request was last polled, so the next poll is not "too soon" (instead of
/// sleeping the interval in every test; `slow_down` is tested on its own).
async fn rewind(t: &T) {
    sqlx::query(&t.db.s("UPDATE @@.device_requests SET last_poll_at = NULL"))
        .execute(&t.db.pool)
        .await
        .unwrap();
}

async fn poll(t: &T, device_code: &str) -> support::Res {
    rewind(t).await;
    post_json(
        &t.app,
        "/auth/device/token",
        json!({ "device_code": device_code, "grant_type": device::GRANT_TYPE }),
    )
    .await
}

/// Type the code on the page and press `decision` ("approve" or "deny").
async fn decide_on_page(t: &T, cookie: &str, user_code: &str, decision: &str) -> support::Res {
    let confirm = post_form(
        &t.app,
        "/auth/device",
        cookie,
        &[("code", user_code), ("csrf", &csrf_of(cookie))],
    )
    .await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.body);
    post_form(
        &t.app,
        "/auth/device/decision",
        cookie,
        &[
            ("code", &hidden(&confirm.body, "code")),
            ("decision", decision),
            ("csrf", &csrf_of(cookie)),
        ],
    )
    .await
}

async fn me_with(t: &T, token: &str) -> support::Res {
    send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await
}

#[tokio::test]
async fn the_whole_device_flow_issues_one_token_that_works() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "Firefox test").await;

    let d = request(&t, "build-box").await;
    let user_code = d["user_code"].as_str().unwrap().to_string();
    let device_code = d["device_code"].as_str().unwrap().to_string();
    assert_eq!(user_code.len(), 9);
    assert!(device::normalize_user_code(&user_code).is_some());
    assert_eq!(device_code.len(), 52);
    assert_eq!(d["verification_uri"], format!("{ORIGIN}/auth/device"));
    assert_eq!(
        d["verification_uri_complete"],
        format!("{ORIGIN}/auth/device?code={user_code}")
    );
    assert_eq!(d["expires_in"], 600);
    assert_eq!(d["interval"], 5);
    // Only hashes are stored.
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.device_requests WHERE octet_length(device_code_hash) = 32 AND octet_length(user_code_hash) = 32"
        )
        .await,
        1
    );

    let r = poll(&t, &device_code).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], "authorization_pending");

    // The link only fills the code in: signed out it goes to sign-in and comes back here.
    let link = format!("/auth/device?code={user_code}");
    let r = get(&t.app, &link, None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location(),
        format!("/?return_to=%2Fauth%2Fdevice%3Fcode%3D{user_code}")
    );
    let signin = get(&t.app, &r.location(), None).await;
    assert!(
        signin.body.contains(&format!(
            "/auth/github/start?return_to=%2Fauth%2Fdevice%3Fcode%3D{user_code}"
        )),
        "{}",
        signin.body
    );
    let r = get(&t.app, &link, Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(hidden(&r.body, "code"), user_code);
    assert!(!r.body.contains("/auth/device/decision"));
    assert_eq!(
        poll(&t, &device_code).await.json()["error"],
        "authorization_pending"
    );

    // Typing the code (any case, no dash) shows what asks, with the warning.
    let typed = user_code.replace('-', "").to_lowercase();
    let confirm = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[("code", &typed), ("csrf", &csrf_of(&cookie))],
    )
    .await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.body);
    security_headers_ok(&confirm.headers);
    for want in [
        "build-box",
        "cosmea 0.1.0",
        "Only approve if you started this login yourself.",
        "unknown",
        "owner",
        "Expires at",
        "Your address",
    ] {
        assert!(confirm.body.contains(want), "{want}: {}", confirm.body);
    }
    let r = post_form(
        &t.app,
        "/auth/device/decision",
        &cookie,
        &[
            ("code", &user_code),
            ("decision", "approve"),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/auth/device/done?r=approved");
    assert!(get(&t.app, &r.location(), Some(&cookie))
        .await
        .body
        .contains("Approved"));

    let r = poll(&t, &device_code).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(r.headers["pragma"], "no-cache");
    let ok = r.json();
    assert_eq!(ok["token_type"], "Bearer");
    assert_eq!(ok["runner"]["name"], "build-box");
    assert_eq!(ok["account"]["nickname"], "owner");
    let token = ok["access_token"].as_str().unwrap().to_string();
    let me = me_with(&t, &token).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.json()["runner"]["name"], "build-box");
    assert_eq!(me.json()["account"]["nickname"], "owner");

    // Single use: the request is gone; the next poll is refused.
    let again = poll(&t, &device_code).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert_eq!(again.json()["error"], "invalid_grant");
    assert!(!again.body.contains("cosmea_"));
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.device_requests").await,
        0
    );
    // The audit log has the four steps and never a code or the token.
    let rows = audit(&t.db).await;
    let actions: Vec<&str> = rows.iter().map(|(a, _)| a.as_str()).collect();
    for want in [
        "device.request",
        "device.approve",
        "runner.create",
        "device.token",
    ] {
        assert!(actions.contains(&want), "{want}: {actions:?}");
    }
    for (action, detail) in &rows {
        if action.starts_with("device.") {
            assert_eq!(detail["requester"], "unknown", "{action}: {detail}");
        }
    }
    let all = format!("{rows:?}");
    let secret_part = &token[16..];
    assert!(!all.contains(secret_part) && !all.contains(&device_code));
    assert!(!all.contains(&user_code) && !all.contains(&user_code.replace('-', "")));
}

#[tokio::test]
async fn polling_too_fast_slows_the_client_down() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let d = request(&t, "box").await;
    let code = d["device_code"].as_str().unwrap();
    let body = json!({ "device_code": code, "grant_type": device::GRANT_TYPE });
    let first = post_json(&t.app, "/auth/device/token", body.clone()).await;
    assert_eq!(first.json()["error"], "authorization_pending");
    let second = post_json(&t.app, "/auth/device/token", body.clone()).await;
    assert_eq!(second.json()["error"], "slow_down");
    assert_eq!(second.json()["interval"], 10);
    let third = post_json(&t.app, "/auth/device/token", body.clone()).await;
    assert_eq!(third.json()["interval"], 15);
    // A form body (RFC 8628's encoding) works the same.
    let form = send(
        &t.app,
        "POST",
        "/auth/device/token",
        &[("content-type", "application/x-www-form-urlencoded".into())],
        Some(format!(
            "device_code={code}&grant_type={}",
            url::form_urlencoded::byte_serialize(device::GRANT_TYPE.as_bytes()).collect::<String>()
        )),
    )
    .await;
    assert_eq!(form.json()["error"], "slow_down");
    assert_eq!(form.json()["interval"], 20);
}

#[tokio::test]
async fn a_denied_or_expired_request_gives_no_token() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let d = request(&t, "box").await;
    let r = decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "deny").await;
    assert_eq!(r.location(), "/auth/device/done?r=denied");
    let code = d["device_code"].as_str().unwrap();
    assert_eq!(poll(&t, code).await.json()["error"], "access_denied");
    assert_eq!(poll(&t, code).await.json()["error"], "invalid_grant");
    // Approving it afterwards is not possible either.
    let r = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[
            ("code", d["user_code"].as_str().unwrap()),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(audit(&t.db).await.iter().any(|(a, _)| a == "device.deny"));

    // Expired: the poll says so, the page does not find it.
    let d = request(&t, "box2").await;
    sqlx::query(
        &t.db.s(
            "UPDATE @@.device_requests SET expires_at = clock_timestamp() - interval '1 second'",
        ),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[
            ("code", d["user_code"].as_str().unwrap()),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("No computer is waiting with this code"));
    let code = d["device_code"].as_str().unwrap();
    assert_eq!(poll(&t, code).await.json()["error"], "expired_token");
    assert_eq!(poll(&t, code).await.json()["error"], "invalid_grant");
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.runners").await, 0);
}

#[tokio::test]
async fn wrong_codes_are_limited_per_account_and_per_address_and_audited() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let d = request(&t, "box").await;
    let real = d["user_code"].as_str().unwrap().to_string();
    let a = account(&t.db, "guesser", false).await;
    let cookie = session(&t.db, &a, "").await;
    let csrf = csrf_of(&cookie);
    // A wrong code that is not even code-shaped is refused without counting.
    let r = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[("code", "nope"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("A code has 8 letters and digits"));
    let wrong = if real.starts_with('B') {
        "CCCC-CCCC"
    } else {
        "BBBB-BBBB"
    };
    for _ in 0..device::MAX_WRONG_PER_ACCOUNT {
        let r = post_form(
            &t.app,
            "/auth/device",
            &cookie,
            &[("code", wrong), ("csrf", &csrf)],
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    // Now even the right code is not looked up for this account.
    let r = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[("code", &real), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert!(!r.body.contains("/auth/device/decision"));
    // Deciding directly with a code counts and is limited too.
    let r = post_form(
        &t.app,
        "/auth/device/decision",
        &cookie,
        &[("code", &real), ("decision", "approve"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'device.code_wrong'"
        )
        .await,
        device::MAX_WRONG_PER_ACCOUNT
    );
    let details: Vec<String> = sqlx::query_scalar(
        &t.db
            .s("SELECT detail::text FROM @@.audit_log WHERE action = 'device.code_wrong'"),
    )
    .fetch_all(&t.db.pool)
    .await
    .unwrap();
    assert!(details.iter().all(|d| d == "{}"), "{details:?}");
    // Per address: other accounts from the same address (here: no peer, one bucket) add up.
    for n in 0..2 {
        let b = account(&t.db, &format!("other{n}"), false).await;
        let c = session(&t.db, &b, "").await;
        for _ in 0..device::MAX_WRONG_PER_ACCOUNT {
            post_form(
                &t.app,
                "/auth/device",
                &c,
                &[("code", wrong), ("csrf", &csrf_of(&c))],
            )
            .await;
        }
    }
    let fresh = account(&t.db, "fresh", false).await;
    let c = session(&t.db, &fresh, "").await;
    let r = post_form(
        &t.app,
        "/auth/device",
        &c,
        &[("code", &real), ("csrf", &csrf_of(&c))],
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    const { assert!(device::MAX_WRONG_PER_ADDRESS <= 3 * device::MAX_WRONG_PER_ACCOUNT) };
    // Old attempts leave the window and are cleaned up.
    sqlx::query(
        &t.db
            .s("UPDATE @@.device_attempts SET at = at - interval '11 minutes'"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = post_form(
        &t.app,
        "/auth/device",
        &c,
        &[("code", &real), ("csrf", &csrf_of(&c))],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let (_, gone) = tx(&t.db, |db, c, ctx| {
        Box::pin(async move { Ok(device::cleanup(db, c, ctx.now).await?) })
    })
    .await;
    assert_eq!(gone, 3 * device::MAX_WRONG_PER_ACCOUNT as u64);
}

#[tokio::test]
async fn approving_needs_a_session_and_the_csrf_token() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let d = request(&t, "box").await;
    let code = d["user_code"].as_str().unwrap();
    let form = format!("code={code}&decision=approve&csrf={}", csrf_of(&cookie));
    // No session.
    let r = send(
        &t.app,
        "POST",
        "/auth/device/decision",
        &[("origin", ORIGIN.into())],
        Some(form.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // No CSRF token.
    let r = post_form(
        &t.app,
        "/auth/device/decision",
        &cookie,
        &[("code", code), ("decision", "approve")],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Another origin with the right token.
    let r = send(
        &t.app,
        "POST",
        "/auth/device/decision",
        &[
            ("cookie", cookie.clone()),
            ("origin", "https://evil.example".into()),
        ],
        Some(form.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Another session's token.
    let other = session(&t.db, &a, "").await;
    let r = post_form(
        &t.app,
        "/auth/device/decision",
        &cookie,
        &[
            ("code", code),
            ("decision", "approve"),
            ("csrf", &csrf_of(&other)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.device_requests WHERE state = 'pending'"
        )
        .await,
        1
    );
    // A real same-origin Origin header (no fetch metadata) is fine.
    let r = send(
        &t.app,
        "POST",
        "/auth/device/decision",
        &[
            ("cookie", cookie.clone()),
            ("origin", ORIGIN.into()),
            ("content-type", "application/x-www-form-urlencoded".into()),
        ],
        Some(form),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

#[tokio::test]
async fn a_suspended_or_revoked_account_cannot_approve_or_collect() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let uid = a.uid;
    let suspend = |db: Arc<Db>| async move {
        tx(&db, move |db, c, ctx| {
            Box::pin(async move {
                accounts::suspend(
                    db,
                    c,
                    ctx,
                    Actor::default(),
                    uid,
                    ctx.now + chrono::Duration::hours(1),
                    "test",
                )
                .await
            })
        })
        .await
    };
    // Approved first, suspended before the computer collects: refused at the poll.
    let d = request(&t, "box").await;
    let r = decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "approve").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    suspend(t.db.clone()).await;
    let r = poll(&t, d["device_code"].as_str().unwrap()).await;
    assert_eq!(r.json()["error"], "access_denied", "{}", r.body);
    assert!(r.json()["error_description"]
        .as_str()
        .unwrap()
        .contains("suspended"));
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.runners").await, 0);
    // Suspended: the page refuses to approve at all.
    let d = request(&t, "box").await;
    let r = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[
            ("code", d["user_code"].as_str().unwrap()),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // And the server function refuses too (not only the page).
    let norm = device::normalize_user_code(d["user_code"].as_str().unwrap()).unwrap();
    let out = tx(&t.db, move |db, c, ctx| {
        Box::pin(async move { device::decide(db, c, ctx, uid, &norm, true).await })
    })
    .await;
    assert!(matches!(out, Decided::AccountInactive), "{out:?}");
    // Revoked: the session is gone, so the page sends the person to sign in.
    tx(&t.db, move |db, c, ctx| {
        Box::pin(
            async move { accounts::revoke_account(db, c, ctx, Actor::default(), uid, None).await },
        )
    })
    .await;
    let r = get(&t.app, "/auth/device", Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn the_runner_cap_applies_and_names_are_made_unique() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "max_runners_per_account = 3").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    runner(&t.db, &a, "Laptop").await;
    let mut names = vec![];
    for _ in 0..2 {
        let d = request(&t, "laptop").await;
        decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "approve").await;
        let r = poll(&t, d["device_code"].as_str().unwrap()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        names.push(r.json()["runner"]["name"].as_str().unwrap().to_string());
    }
    assert_eq!(names, vec!["laptop-2", "laptop-3"]);
    // At the cap: the page refuses to approve.
    let d = request(&t, "laptop").await;
    let r = decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "approve").await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(r.body.contains("already has 3 computers"), "{}", r.body);
    // Approved below the cap, then the cap is reached before the poll: access_denied.
    let mut c = t.db.pool.acquire().await.unwrap();
    let laptop3: uuid::Uuid =
        sqlx::query_scalar(&t.db.s("SELECT uid FROM @@.runners WHERE name = 'laptop-3'"))
            .fetch_one(&mut *c)
            .await
            .unwrap();
    drop(c);
    let uid = a.uid;
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::revoke_runner(db, c, ctx, Actor::default(), uid, laptop3).await
        })
    })
    .await;
    let d = request(&t, "late").await;
    let r = decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "approve").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    runner(&t.db, &a, "sneaky").await;
    let r = poll(&t, d["device_code"].as_str().unwrap()).await;
    assert_eq!(r.json()["error"], "access_denied");
    assert!(r.json()["error_description"]
        .as_str()
        .unwrap()
        .contains("at most 3"));
    assert!(audit(&t.db)
        .await
        .iter()
        .any(|(a, d)| a == "device.refuse" && d["reason"] == "runner cap"));
}

#[tokio::test]
async fn bad_requests_get_oauth_errors_and_the_live_requests_are_capped() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "max_device_requests = 2").await;
    for (body, want) in [
        (
            json!({ "runner_name": "my box", "client_name": "cosmea", "client_version": "1" }),
            "invalid_request",
        ),
        (
            json!({ "runner_name": "box", "client_name": "", "client_version": "1" }),
            "invalid_request",
        ),
        (
            json!({ "runner_name": "box", "client_name": "cos\tmea", "client_version": "1" }),
            "invalid_request",
        ),
        (json!({ "runner_name": 5 }), "invalid_request"),
    ] {
        let r = post_json(&t.app, "/auth/device/code", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.json()["error"], want);
    }
    request(&t, "one").await;
    request(&t, "two").await;
    let r = post_json(
        &t.app,
        "/auth/device/code",
        json!({ "runner_name": "three", "client_name": "cosmea", "client_version": "1" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["error"], "temporarily_unavailable");
    let r = post_json(
        &t.app,
        "/auth/device/token",
        json!({ "device_code": "x", "grant_type": "password" }),
    )
    .await;
    assert_eq!(r.json()["error"], "unsupported_grant_type");
    let r = post_json(
        &t.app,
        "/auth/device/token",
        json!({ "device_code": "short", "grant_type": device::GRANT_TYPE }),
    )
    .await;
    assert_eq!(r.json()["error"], "invalid_grant");
    // grant_type is required (RFC 8628 section 3.4).
    let r = post_json(
        &t.app,
        "/auth/device/token",
        json!({ "device_code": "short" }),
    )
    .await;
    assert_eq!(r.json()["error"], "invalid_request");
    assert!(r.json()["error_description"]
        .as_str()
        .unwrap()
        .contains("grant_type"));
    let r = post_json(&t.app, "/auth/device/token", json!({})).await;
    assert_eq!(r.json()["error"], "invalid_request");
    // Expired requests stop counting against the cap and are cleaned up.
    sqlx::query(
        &t.db.s(
            "UPDATE @@.device_requests SET expires_at = clock_timestamp() - interval '1 second'",
        ),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    request(&t, "three").await;
    let (gone, _) = tx(&t.db, |db, c, ctx| {
        Box::pin(async move { Ok(device::cleanup(db, c, ctx.now).await?) })
    })
    .await;
    assert_eq!(gone, 2);
}

/// Begin a transaction and read the clock (as a request does).
async fn begin(db: &Db) -> (sqlx::pool::PoolConnection<sqlx::Postgres>, Ctx) {
    let mut c = db.pool.acquire().await.unwrap();
    sqlx::query("BEGIN").execute(&mut *c).await.unwrap();
    let ctx = Ctx::read(&mut c, "race").await.unwrap();
    (c, ctx)
}

#[tokio::test]
async fn two_decisions_at_once_leave_exactly_one_outcome() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let b = account(&t.db, "other", false).await;
    for (first, second) in [(true, true), (true, false), (false, true)] {
        for _ in 0..3 {
            let d = request(&t, "box").await;
            let norm = device::normalize_user_code(d["user_code"].as_str().unwrap()).unwrap();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let mut tasks = vec![];
            for (who, approve) in [(a.uid, first), (b.uid, second)] {
                let (db, barrier, norm) = (t.db.clone(), barrier.clone(), norm.clone());
                tasks.push(tokio::spawn(async move {
                    let (mut c, ctx) = begin(&db).await;
                    barrier.wait().await;
                    let out = device::decide(&db, &mut c, &ctx, who, &norm, approve)
                        .await
                        .unwrap();
                    sqlx::query("COMMIT").execute(&mut *c).await.unwrap();
                    out
                }));
            }
            let mut decided = 0;
            let mut lost = 0;
            for task in tasks {
                match task.await.unwrap() {
                    Decided::Approved(_) | Decided::Denied(_) => decided += 1,
                    Decided::AlreadyDecided(_) => lost += 1,
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!((decided, lost), (1, 1));
        }
    }
    let decisions = count(
        &t.db,
        "SELECT count(*) FROM @@.audit_log WHERE action IN ('device.approve', 'device.deny')",
    )
    .await;
    assert_eq!(decisions, 9);
}

#[tokio::test]
async fn two_polls_racing_after_approval_issue_exactly_one_token() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    for round in 0..5 {
        let d = request(&t, "racer").await;
        decide_on_page(&t, &cookie, d["user_code"].as_str().unwrap(), "approve").await;
        let code = d["device_code"].as_str().unwrap().to_string();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = vec![];
        for _ in 0..2 {
            let (db, barrier, code) = (t.db.clone(), barrier.clone(), code.clone());
            tasks.push(tokio::spawn(async move {
                let (mut c, ctx) = begin(&db).await;
                barrier.wait().await;
                let out = device::poll(&db, &mut c, &ctx, &code).await.unwrap();
                sqlx::query("COMMIT").execute(&mut *c).await.unwrap();
                out
            }));
        }
        let mut issued = 0;
        for task in tasks {
            match task.await.unwrap() {
                Poll::Issued { .. } => issued += 1,
                Poll::Unknown => {}
                other => panic!("round {round}: {other:?}"),
            }
        }
        assert_eq!(issued, 1, "round {round}");
    }
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.runners").await, 5);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'device.token'"
        )
        .await,
        5
    );
}

#[tokio::test]
async fn odd_client_texts_and_too_many_requests_from_one_address_are_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "max_device_requests_per_address = 2").await;
    for (name, version) in [
        ("x".repeat(65), "1".to_string()),
        ("cosmea".to_string(), "1".repeat(33)),
        ("cosmé".to_string(), "1".to_string()),
        ("cosmea".to_string(), String::new()),
        ("cos\u{7f}mea".to_string(), "1".to_string()),
        ("cosmea".to_string(), "1\u{1b}[2J".to_string()),
    ] {
        let r = post_json(
            &t.app,
            "/auth/device/code",
            json!({ "runner_name": "box", "client_name": name, "client_version": version }),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name:?} {version:?}");
        assert_eq!(r.json()["error"], "invalid_request");
    }
    // At the longest lengths both are fine.
    let r = post_json(
        &t.app,
        "/auth/device/code",
        json!({ "runner_name": "box", "client_name": "x".repeat(64), "client_version": "1".repeat(32) }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    request(&t, "two").await;
    // A third from the same address (here: no peer, one address) is refused …
    let r = post_json(
        &t.app,
        "/auth/device/code",
        json!({ "runner_name": "three", "client_name": "cosmea", "client_version": "1" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.json()["error_description"]
        .as_str()
        .unwrap()
        .contains("your address"));
    // … until one expires.
    sqlx::query(&t.db.s(
        "UPDATE @@.device_requests SET expires_at = clock_timestamp() - interval '1 second' WHERE runner_name = 'two'",
    ))
    .execute(&t.db.pool)
    .await
    .unwrap();
    request(&t, "three").await;
}

#[tokio::test]
async fn deny_still_works_past_the_wrong_code_limit_without_telling_which_codes_exist() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_dev", "").await;
    let d = request(&t, "box").await;
    let real = d["user_code"].as_str().unwrap().to_string();
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let csrf = csrf_of(&cookie);
    let wrong = if real.starts_with('B') {
        "CCCC-CCCC"
    } else {
        "BBBB-BBBB"
    };
    for _ in 0..device::MAX_WRONG_PER_ACCOUNT {
        post_form(
            &t.app,
            "/auth/device",
            &cookie,
            &[("code", wrong), ("csrf", &csrf)],
        )
        .await;
    }
    let approve = post_form(
        &t.app,
        "/auth/device/decision",
        &cookie,
        &[("code", &real), ("decision", "approve"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(approve.status, StatusCode::TOO_MANY_REQUESTS);
    // Deny with a wrong code and with the real one: the same answer.
    let mut places = vec![];
    for code in [wrong, real.as_str()] {
        let r = post_form(
            &t.app,
            "/auth/device/decision",
            &cookie,
            &[("code", code), ("decision", "deny"), ("csrf", &csrf)],
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        places.push(r.location());
    }
    assert_eq!(places[0], places[1]);
    assert_eq!(
        poll(&t, d["device_code"].as_str().unwrap()).await.json()["error"],
        "access_denied"
    );
}
