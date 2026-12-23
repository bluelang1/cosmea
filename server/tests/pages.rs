//! The account pages (stage M1c part 3) against a real PostgreSQL: who may see what, escaping,
//! tokens shown once, confirmation steps, admin actions with the last-admin guard, the
//! stylesheet and the security headers. Gated like the other PostgreSQL tests.

mod support;

use axum::http::StatusCode;
use barycenter::accounts::{self, Actor};
use support::*;

const PAGES: [&str; 4] = [
    "/account",
    "/account/computers",
    "/account/sessions",
    "/admin/accounts",
];

#[tokio::test]
async fn pages_need_a_session_and_render_for_their_owner() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    // Signed out: `/` is the sign-in page; each account page sends to it and back.
    let home = get(&t.app, "/", None).await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(home.body.contains("Sign in with GitHub"), "{}", home.body);
    security_headers_ok(&home.headers);
    for p in PAGES {
        let r = get(&t.app, p, None).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{p}");
        assert_eq!(
            r.location(),
            format!("/?return_to={}", barycenter::ui::url_encode(p))
        );
    }
    let a = account(&t.db, "member1", false).await;
    let cookie = session(&t.db, &a, "Mozilla/5.0 test").await;
    // Signed in: `/` goes to the account page, or to `return_to` when one was given.
    assert_eq!(get(&t.app, "/", Some(&cookie)).await.location(), "/account");
    assert_eq!(
        get(&t.app, "/?return_to=%2Faccount%2Fsessions", Some(&cookie))
            .await
            .location(),
        "/account/sessions"
    );
    let acc = get(&t.app, "/account", Some(&cookie)).await;
    assert_eq!(acc.status, StatusCode::OK);
    security_headers_ok(&acc.headers);
    for want in [
        "member1",
        "member1@example.com",
        "member",
        "active",
        "local-cli",
        "Gravity",
        "later stage",
        barycenter::ui::css_path(),
    ] {
        assert!(acc.body.contains(want), "{want}: {}", acc.body);
    }
    // No inline script or style anywhere.
    for p in PAGES.iter().take(3) {
        let r = get(&t.app, p, Some(&cookie)).await;
        assert_eq!(r.status, StatusCode::OK, "{p}");
        assert!(
            !r.body.contains("<script") && !r.body.contains("style="),
            "{p}"
        );
        assert!(!r.body.contains("<style"), "{p}");
        // Members get no admin link.
        assert!(!r.body.contains("/admin/accounts"), "{p}");
    }
    // Admin page: 403 for a member.
    let r = get(&t.app, "/admin/accounts", Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("Only an active admin"));
    let r = post_form(
        &t.app,
        &format!("/admin/accounts/{}/suspend", a.uid),
        &cookie,
        &[
            ("hours", "24"),
            ("reason", "x"),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_stylesheet_is_cached_and_the_pages_link_it() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let r = get(&t.app, barycenter::ui::css_path(), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "text/css; charset=utf-8");
    assert_eq!(
        r.headers["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
    assert!(r.body.contains("prefers-color-scheme: dark"));
    // Another path (an old hash) is not served.
    assert_eq!(
        get(&t.app, "/static/cosmea-0000000000000000.css", None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let home = get(&t.app, "/", None).await;
    assert!(home.body.contains(&format!(
        "<link rel=\"stylesheet\" href=\"{}\">",
        barycenter::ui::css_path()
    )));
    assert!(home.headers["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("style-src 'self'"));
}

#[tokio::test]
async fn hostile_names_and_user_agents_are_escaped() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    // Nicknames and runner names cannot hold markup (the rules forbid it), so the hostile
    // values here are the ones the rules allow plus a user agent, which is free text.
    let admin = account(&t.db, "boss", true).await;
    let a = account(&t.db, "x-_y", false).await;
    let hostile_ua = "<script>alert(1)</script>\"'&";
    let cookie = session(&t.db, &a, hostile_ua).await;
    runner(&t.db, &a, "a.b-c_d").await;
    let r = get(&t.app, "/account/sessions", Some(&cookie)).await;
    assert!(!r.body.contains("<script>alert"), "{}", r.body);
    assert!(r
        .body
        .contains("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&#39;&amp;"));
    assert!(r.body.contains("this browser"));
    let r = get(&t.app, "/account/computers", Some(&cookie)).await;
    assert!(r.body.contains("a.b-c_d"));
    // A nickname with markup put straight into the database (as if the rules were bypassed)
    // is still escaped on every page that shows it.
    sqlx::query(
        &t.db
            .s("ALTER TABLE @@.accounts DROP CONSTRAINT accounts_nickname_check"),
    )
    .execute(&t.db.pool)
    .await
    .unwrap();
    sqlx::query(
        &t.db
            .s("UPDATE @@.accounts SET nickname = '<img src=x onerror=alert(1)>' WHERE uid = $1"),
    )
    .bind(a.uid)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = get(&t.app, "/account", Some(&cookie)).await;
    assert!(!r.body.contains("<img"), "{}", r.body);
    assert!(r.body.contains("&lt;img src=x onerror=alert(1)&gt;"));
    let boss = session(&t.db, &admin, "").await;
    let r = get(&t.app, "/admin/accounts", Some(&boss)).await;
    assert!(!r.body.contains("<img"), "{}", r.body);
    let r = get(
        &t.app,
        &format!("/admin/accounts/{}/revoke", a.uid),
        Some(&boss),
    )
    .await;
    assert!(
        !r.body.contains("<img") && r.body.contains("&lt;img"),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn a_new_computers_token_is_shown_once_and_rotation_and_removal_confirm_first() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let csrf = csrf_of(&cookie);
    let list = get(&t.app, "/account/computers", Some(&cookie)).await;
    assert!(list.body.contains("No computers yet."));
    assert_eq!(hidden(&list.body, "csrf"), csrf);
    let made = post_form(
        &t.app,
        "/account/computers",
        &cookie,
        &[("name", "desk"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    security_headers_ok(&made.headers);
    let i = made.body.find("<code class=\"secret\">").unwrap() + 21;
    let token = made.body[i..i + 68].to_string();
    assert!(token.starts_with("cosmea_"), "{token}");
    assert!(made.body.contains("cannot be shown again"));
    let me = send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(me.json()["runner"]["name"], "desk");
    // The list shows the prefix, never the token.
    let list = get(&t.app, "/account/computers", Some(&cookie)).await;
    assert!(list.body.contains(&format!("cosmea_{}_", &token[7..15])));
    assert!(!list.body.contains(&token[16..]), "{}", list.body);
    let runner_uid: uuid::Uuid =
        sqlx::query_scalar(&t.db.s("SELECT uid FROM @@.runners WHERE name = 'desk'"))
            .fetch_one(&t.db.pool)
            .await
            .unwrap();
    // Rotation: a confirmation page, then the new token once.
    let confirm = get(
        &t.app,
        &format!("/account/computers/{runner_uid}/rotate"),
        Some(&cookie),
    )
    .await;
    assert_eq!(confirm.status, StatusCode::OK);
    let prefix = hidden(&confirm.body, "prefix");
    assert_eq!(prefix, &token[7..15]);
    let rotated = post_form(
        &t.app,
        &format!("/account/computers/{runner_uid}/rotate"),
        &cookie,
        &[("prefix", &prefix), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    assert!(rotated.body.contains("<code class=\"secret\">cosmea_"));
    // Sending the same form again (a reload) replaces nothing.
    let again = post_form(
        &t.app,
        &format!("/account/computers/{runner_uid}/rotate"),
        &cookie,
        &[("prefix", &prefix), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert!(!again.body.contains("<code class=\"secret\">"));
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.audit_log WHERE action = 'token.rotate'"
        )
        .await,
        1
    );
    let old = send(
        &t.app,
        "GET",
        "/v1/me",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    // Removal: confirmation, then POST-redirect-GET; a reload of the result page is a GET.
    let confirm = get(
        &t.app,
        &format!("/account/computers/{runner_uid}/revoke"),
        Some(&cookie),
    )
    .await;
    assert!(confirm.body.contains("Remove desk?"));
    let r = post_form(
        &t.app,
        &format!("/account/computers/{runner_uid}/revoke"),
        &cookie,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/account/computers?done=revoked");
    let after = get(&t.app, &r.location(), Some(&cookie)).await;
    assert!(after.body.contains("was removed"));
    assert!(!after.body.contains("<code class=\"secret\">"));
    // Without CSRF nothing happens.
    let r = post_form(&t.app, "/account/computers", &cookie, &[("name", "sneaky")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Another account's computer cannot be touched.
    let b = account(&t.db, "other", false).await;
    let (theirs, _) = runner(&t.db, &b, "theirs").await;
    let r = get(
        &t.app,
        &format!("/account/computers/{theirs}/rotate"),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = post_form(
        &t.app,
        &format!("/account/computers/{theirs}/revoke"),
        &cookie,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        count(
            &t.db,
            "SELECT count(*) FROM @@.runners WHERE name = 'theirs' AND revoked_at IS NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn other_sessions_can_be_signed_out() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let a = account(&t.db, "owner", false).await;
    let here = session(&t.db, &a, "Here/1.0").await;
    let there = session(&t.db, &a, "There/2.0").await;
    let b = account(&t.db, "other", false).await;
    let theirs = session(&t.db, &b, "Theirs/3.0").await;
    let r = get(&t.app, "/account/sessions", Some(&here)).await;
    assert!(r.body.contains("Here/1.0") && r.body.contains("There/2.0"));
    assert!(!r.body.contains("Theirs/3.0"));
    assert_eq!(r.body.matches("this browser").count(), 1);
    let r = post_form(
        &t.app,
        "/account/sessions/others",
        &here,
        &[("csrf", &csrf_of(&here))],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/account/sessions?done=others");
    // The notice never repeats a number from the address bar.
    let r = get(
        &t.app,
        "/account/sessions?done=others&n=999999",
        Some(&here),
    )
    .await;
    assert!(r.body.contains("other browsers were signed out") && !r.body.contains("999999"));
    assert_eq!(
        get(&t.app, "/account", Some(&there)).await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        get(&t.app, "/account", Some(&here)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get(&t.app, "/account", Some(&theirs)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn admins_suspend_lift_and_revoke_through_pages_with_the_last_admin_guard() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let boss = account(&t.db, "boss", true).await;
    let m = account(&t.db, "member2", false).await;
    let bc = session(&t.db, &boss, "").await;
    let mc = session(&t.db, &m, "").await;
    let csrf = csrf_of(&bc);
    let list = get(&t.app, "/admin/accounts", Some(&bc)).await;
    assert_eq!(list.status, StatusCode::OK);
    // Masked emails only.
    assert!(list.body.contains("m***@example.com") && !list.body.contains("member2@example.com"));
    assert!(list
        .body
        .contains(&format!("/admin/accounts/{}/suspend", m.uid)));
    // Suspend: confirmation, a reason is required.
    let confirm = get(
        &t.app,
        &format!("/admin/accounts/{}/suspend", m.uid),
        Some(&bc),
    )
    .await;
    assert!(confirm.body.contains("Suspend member2?"));
    let path = format!("/admin/accounts/{}/suspend", m.uid);
    let r = post_form(&t.app, &path, &bc, &[("hours", "24"), ("csrf", &csrf)]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = post_form(
        &t.app,
        &path,
        &bc,
        &[("hours", "5"), ("reason", "x"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("suspension lengths offered"), "{}", r.body);
    let r = post_form(
        &t.app,
        &path,
        &bc,
        &[("hours", "24"), ("reason", "spam <b>"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/admin/accounts?done=suspended");
    // The member sees the suspension and its reason (escaped).
    let acc = get(&t.app, "/account", Some(&mc)).await;
    assert!(acc.body.contains("suspended until"), "{}", acc.body);
    assert!(acc.body.contains("Reason: spam &lt;b&gt;"), "{}", acc.body);
    // Suspended: no adding or replacing (no form, no link, 403 when tried); removing is allowed.
    let (mine, _) = runner(&t.db, &m, "mine").await;
    let list = get(&t.app, "/account/computers", Some(&mc)).await;
    assert_eq!(list.status, StatusCode::OK);
    assert!(
        !list.body.contains("Add and show its token"),
        "{}",
        list.body
    );
    assert!(!list.body.contains("/rotate") && list.body.contains("/revoke"));
    let mcsrf = csrf_of(&mc);
    let r = post_form(
        &t.app,
        "/account/computers",
        &mc,
        &[("name", "new"), ("csrf", &mcsrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let rot = format!("/account/computers/{mine}/rotate");
    assert_eq!(
        get(&t.app, &rot, Some(&mc)).await.status,
        StatusCode::FORBIDDEN
    );
    let r = post_form(&t.app, &rot, &mc, &[("prefix", ""), ("csrf", &mcsrf)]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = post_form(
        &t.app,
        &format!("/account/computers/{mine}/revoke"),
        &mc,
        &[("csrf", &mcsrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // Lift.
    let r = post_form(
        &t.app,
        &format!("/admin/accounts/{}/lift", m.uid),
        &bc,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.location(), "/admin/accounts?done=lifted");
    assert!(get(&t.app, "/account", Some(&mc))
        .await
        .body
        .contains("active"));
    // The last admin cannot revoke or suspend itself.
    for (action, form) in [
        ("revoke", vec![("csrf", csrf.as_str())]),
        (
            "suspend",
            vec![("hours", "1"), ("reason", "oops"), ("csrf", csrf.as_str())],
        ),
    ] {
        let r = post_form(
            &t.app,
            &format!("/admin/accounts/{}/{action}", boss.uid),
            &bc,
            &form,
        )
        .await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{action}");
        assert!(r.body.contains("last"), "{}", r.body);
    }
    // Revoke the member: its sessions end.
    let r = post_form(
        &t.app,
        &format!("/admin/accounts/{}/revoke", m.uid),
        &bc,
        &[("reason", "gone"), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.location(), "/admin/accounts?done=revoked");
    assert_eq!(
        get(&t.app, "/account", Some(&mc)).await.status,
        StatusCode::SEE_OTHER
    );
    let r = get(
        &t.app,
        &format!("/admin/accounts/{}/lift", m.uid),
        Some(&bc),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // An admin suspended by another admin loses the admin pages at once.
    let boss2 = account(&t.db, "boss2", true).await;
    let b2 = session(&t.db, &boss2, "").await;
    let uid = boss2.uid;
    let actor = Actor {
        account: Some(boss.uid),
        runner: None,
    };
    tx(&t.db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::suspend(
                db,
                c,
                ctx,
                actor,
                uid,
                ctx.now + chrono::Duration::hours(1),
                "t",
            )
            .await
        })
    })
    .await;
    assert_eq!(
        get(&t.app, "/admin/accounts", Some(&b2)).await.status,
        StatusCode::FORBIDDEN
    );
    let actions: Vec<String> = audit(&t.db).await.into_iter().map(|(a, _)| a).collect();
    for want in ["account.suspend", "account.lift", "account.revoke"] {
        assert!(actions.iter().any(|a| a == want), "{want}");
    }
}

#[tokio::test]
async fn the_device_confirmation_page_and_the_computers_list_render() {
    // Prints both pages (trimmed) so the run log shows what a person sees.
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    runner(&t.db, &a, "laptop").await;
    let d = post_json(
        &t.app,
        "/auth/device/code",
        serde_json::json!({ "runner_name": "build-box", "client_name": "cosmea", "client_version": "0.1.0" }),
    )
    .await
    .json();
    let confirm = post_form(
        &t.app,
        "/auth/device",
        &cookie,
        &[
            ("code", d["user_code"].as_str().unwrap()),
            ("csrf", &csrf_of(&cookie)),
        ],
    )
    .await;
    let list = get(&t.app, "/account/computers", Some(&cookie)).await;
    for (name, html) in [
        ("device confirmation", &confirm.body),
        ("computers", &list.body),
    ] {
        let start = html.find("<main>").unwrap();
        let end = html.find("</main>").unwrap();
        println!("--- {name} ---\n{}", &html[start..end + 7]);
    }
    assert!(confirm.body.contains("Approve") && confirm.body.contains("Deny"));
    assert!(list.body.contains("laptop"));
}

#[tokio::test]
async fn cross_site_posts_other_accounts_and_admin_pages_are_refused() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let a = account(&t.db, "owner", false).await;
    let cookie = session(&t.db, &a, "").await;
    let csrf = csrf_of(&cookie);
    // A valid CSRF token, but sent from another site.
    for extra in [
        vec![("origin", "https://evil.example".to_string())],
        vec![
            ("origin", ORIGIN.to_string()),
            ("sec-fetch-site", "cross-site".to_string()),
        ],
        vec![
            ("origin", "null".to_string()),
            ("sec-fetch-site", "same-site".to_string()),
        ],
    ] {
        let mut h: Vec<(&str, String)> = extra;
        h.push(("cookie", cookie.clone()));
        h.push(("content-type", "application/x-www-form-urlencoded".into()));
        let r = send(
            &t.app,
            "POST",
            "/account/computers",
            &h,
            Some(format!("name=evil&csrf={csrf}")),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{h:?}");
    }
    assert_eq!(count(&t.db, "SELECT count(*) FROM @@.runners").await, 0);
    // Replacing another account's computer's token.
    let b = account(&t.db, "other", false).await;
    let (theirs, token) = runner(&t.db, &b, "theirs").await;
    let r = post_form(
        &t.app,
        &format!("/account/computers/{theirs}/rotate"),
        &cookie,
        &[("prefix", &token[7..15]), ("csrf", &csrf)],
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(!r.body.contains("<code class=\"secret\">"));
    // A member opening an admin confirmation page.
    let r = get(
        &t.app,
        &format!("/admin/accounts/{}/revoke", b.uid),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_admin_list_pages_with_after() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let boss = account(&t.db, "boss", true).await;
    for i in 0..barycenter::pages::ADMIN_PAGE {
        account(&t.db, &format!("member{i:02}"), false).await;
    }
    let bc = session(&t.db, &boss, "").await;
    let first = get(&t.app, "/admin/accounts", Some(&bc)).await;
    let items = |html: &str| html.matches("<li><div class=\"item-head\">").count();
    assert_eq!(items(&first.body), 50);
    let i = first
        .body
        .find("/admin/accounts?after=")
        .expect("a next link")
        + 22;
    let after = first.body[i..i + 36].to_string();
    let second = get(&t.app, &format!("/admin/accounts?after={after}"), Some(&bc)).await;
    assert_eq!(items(&second.body), 1);
    assert!(second.body.contains("member49") && !second.body.contains("?after="));
    assert!(second.body.contains("First page"));
}

#[tokio::test]
async fn signed_in_browsers_are_rate_limited_per_session_not_per_address() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "bc_page", "").await;
    let text = toml("session_rate_per_minute = 5")
        .replace("auth_rate_per_minute = 100000", "auth_rate_per_minute = 3");
    let env: std::collections::HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL".to_string(), url.clone()),
        ("BARYCENTER_SCHEMA".to_string(), t.cfg.schema.clone()),
    ]
    .into();
    let cfg = barycenter::config::Config::from_sources(&env, Some(&text), Some("t.toml")).unwrap();
    let app = app_for(&t.db, &cfg);
    let a = account(&t.db, "busy", false).await;
    let b = account(&t.db, "other", false).await;
    let (ca, cb) = (session(&t.db, &a, "").await, session(&t.db, &b, "").await);
    // Two people behind one address (no peer here): 5 each, more than the address's 3.
    for _ in 0..5 {
        assert_eq!(
            get(&app, "/account", Some(&ca)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            get(&app, "/account", Some(&cb)).await.status,
            StatusCode::OK
        );
    }
    let r = get(&app, "/account", Some(&ca)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers.get("retry-after").is_some());
    // Signed out, and a forged session cookie, share the address bucket.
    let forged = format!("{SESSION}={}", "a".repeat(52));
    let mut codes = vec![];
    for c in [None, Some(forged.as_str()), None, Some(forged.as_str())] {
        codes.push(get(&app, "/", c).await.status.as_u16());
    }
    assert_eq!(codes, vec![200, 200, 200, 429]);
}
