//! Step M4l, the landing page, against a real PostgreSQL and a temporary artifact folder: the
//! task page's "Returned work" section for the issuer's session (marks, findings, reason, check
//! output, the Confirm and Reject forms), hostile text rendered inert, the forms going through
//! the API's own job (CSRF, the checkbox, the revision, POST-redirect-GET), and what other
//! viewers see. Alice (A) issues bundle tasks and lands their results on her runners; Bob (B)
//! works on them write-only; Carol (C) is a third member. Skipped without
//! `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use barycenter::db::Db;
use barycenter::strings as s;
use barycenter::ui::esc;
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

#[allow(dead_code)]
struct F {
    t: T,
    _dir: TmpDir,
    alice: barycenter::accounts::Account,
    bob: barycenter::accounts::Account,
    carol: barycenter::accounts::Account,
    ta: String,
    ta2: String,
    tb: String,
    tc: String,
}

async fn fx(url: &str) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4l-page-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "m4lpage", &extra, |c| {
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
    let (_, tb) = runner(&t.db, &bob, "desktop").await;
    let (_, tc) = runner(&t.db, &carol, "tablet").await;
    let wo =
        json!({ "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true } });
    let r = present(&t.app, &tb, wo).await;
    assert!(r.status.is_success(), "{}", r.body);
    F {
        t,
        _dir: dir,
        alice,
        bob,
        carol,
        ta,
        ta2,
        tb,
        tc,
    }
}

/// A browser session's headers for the JSON routes (cookie, origin, CSRF).
fn session_headers(cookie: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(cookie)),
    ]
}

/// A form POST to `/landing/decide` with the given extra headers (origin checks).
async fn post_with(
    app: &Router,
    cookie: &str,
    form: &[(&str, &str)],
    extra: &[(&'static str, &str)],
) -> Res {
    let body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let mut h: Vec<(&str, String)> = vec![
        ("cookie", cookie.to_string()),
        ("content-type", "application/x-www-form-urlencoded".into()),
    ];
    for (k, v) in extra {
        h.push((k, v.to_string()));
    }
    send(app, "POST", "/landing/decide", &h, Some(body)).await
}

async fn revision_of(db: &Db, landing: i64) -> i64 {
    sqlx::query_scalar(&db.s("SELECT revision FROM @@.task_landings WHERE id = $1"))
        .bind(landing)
        .fetch_one(&db.pool)
        .await
        .unwrap()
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

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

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

async fn bundle(f: &F, tm: &str) -> i64 {
    bundle_with(f, tm, json!({})).await
}

/// A bundle task of Alice's with `extra` fields (a named decider).
async fn bundle_with(f: &F, tm: &str, extra: Value) -> i64 {
    let mut body = json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let n = add(&f.t.app, &f.ta, tm, body).await;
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

fn landing_path(tm: &str, n: i64) -> String {
    format!("/v1/teams/{tm}/tasks/{n}/landing")
}

fn page_path(tm: &str, n: i64) -> String {
    format!("/teams/{tm}/tasks/{n}")
}

/// A held record on a new bundle task: Bob works it (with a failed check when `check`), Alice's
/// runner posts `held` with a `ci` and a `dependencies` mark, a finding and a reason. Returns
/// (task, landing id, revision, check id).
async fn held(f: &F, tm: &str, check: bool) -> (i64, i64, i64, Option<i64>) {
    held_with(f, tm, check, json!({})).await
}

async fn held_with(f: &F, tm: &str, check: bool, extra: Value) -> (i64, i64, i64, Option<i64>) {
    let app = &f.t.app;
    let n = bundle_with(f, tm, extra).await;
    let r = op(app, &f.tb, tm, n, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = r.json()["leaseEpoch"].as_i64().unwrap();
    let mut k = None;
    if check {
        let cp = stored(app, &f.tb, tm, n, "checkpoint", Some(e), b"cp").await;
        let checks = format!("/v1/teams/{tm}/tasks/{n}/checks");
        let r = call(
            app,
            &f.tb,
            "POST",
            &checks,
            Some(json!({ "checkpoint": cp, "leaseEpoch": e })),
        )
        .await;
        assert_eq!(r.status, 201, "{}", r.body);
        let id = r.json()["check"]["id"].as_i64().unwrap();
        let r = call(
            app,
            &f.ta,
            "POST",
            &format!("{checks}/{id}/claim"),
            Some(json!({})),
        )
        .await;
        assert!(r.status.is_success(), "{}", r.body);
        let out = json!({ "state": "failed", "exitCode": 1, "output": "test output", "truncated": false, "durationMs": 4200 });
        let r = call(
            app,
            &f.ta,
            "POST",
            &format!("{checks}/{id}/result"),
            Some(out),
        )
        .await;
        assert!(r.status.is_success(), "{}", r.body);
        k = Some(id);
    }
    let data = format!("result of {n}");
    let res = stored(app, &f.tb, tm, n, "result", Some(e), data.as_bytes()).await;
    let r = op(
        app,
        &f.tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "work", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let mut body = json!({ "resultArtifact": res, "sha256": sha(data.as_bytes()), "state": "held",
        "marks": [ { "kind": "dependencies", "path": "Cargo.lock" },
                   { "kind": "ci", "path": ".github/workflows/x.yml" } ],
        "outsideAllowed": ["secret/x"],
        "review": { "verdict": "doubt", "findings": ["touches CI"] },
        "reason": "flagged by marks", "branch": "agent/x-1-ab", "commit": "abcdef1" });
    if let Some(id) = k {
        body["checks"] = json!({ "state": "failed", "checkId": id });
    }
    let r = call(app, &f.ta, "POST", &landing_path(tm, n), Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let l = &r.json()["landing"];
    (
        n,
        l["id"].as_i64().unwrap(),
        l["revision"].as_i64().unwrap(),
        k,
    )
}

async fn state_of(db: &Db, landing: i64) -> String {
    sqlx::query_scalar(&db.s("SELECT state FROM @@.task_landings WHERE id = $1"))
        .bind(landing)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// The "Returned work" section of a page ("" when there is none).
fn section(html: &str) -> String {
    match html.find("<section class=\"card\" id=\"returned-work\">") {
        Some(i) => {
            let j = html[i..].find("</section>").unwrap();
            html[i..i + j + "</section>".len()].to_string()
        }
        None => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn decide(
    app: &Router,
    cookie: &str,
    csrf: &str,
    tm: &str,
    n: i64,
    k: i64,
    rev: i64,
    decision: &str,
    looked: bool,
) -> Res {
    let (n, k, rev) = (n.to_string(), k.to_string(), rev.to_string());
    let mut form = vec![
        ("csrf", csrf),
        ("team", tm),
        ("seq", n.as_str()),
        ("landing", k.as_str()),
        ("revision", rev.as_str()),
        ("decision", decision),
    ];
    if looked {
        form.push(("looked", "yes"));
    }
    post_form(app, "/landing/decide", cookie, &form).await
}

#[tokio::test]
async fn the_issuer_sees_marks_findings_check_output_and_both_forms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpissuer");
    let (n, k, rev, check) = held(&f, tm, true).await;
    let ac = session(db, &f.alice, "test").await;
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    security_headers_ok(&r.headers);
    let sec = section(&r.body);
    eprintln!("RENDERED SECTION:\n{sec}");
    for want in [
        "<h2>Returned work</h2>",
        "<span class=\"tag bad\">held</span>",
        &esc(s::LP_HELD_NOTE),
        "<code>laptop</code>",
        "<h3>Marks (2)</h3>",
        "“<code class=\"hostile\">.github/workflows/x.yml</code>”",
        "“<code class=\"hostile\">Cargo.lock</code>”",
        "“<code class=\"hostile\">secret/x</code>”",
        "<span class=\"tag bad\">doubt</span>",
        "<pre class=\"hostile\">touches CI</pre>",
        "<pre class=\"hostile\">flagged by marks</pre>",
        "<span class=\"tag bad\">failed</span>",
        "<details><summary>",
        "<pre class=\"hostile\">test output</pre></details>",
        "name=\"looked\" value=\"yes\" required",
        &esc(s::LP_CONFIRM_WARN),
        &esc(s::LP_LOOKED),
        "value=\"confirm\"",
        "value=\"reject\"",
        &format!("<input type=\"hidden\" name=\"revision\" value=\"{rev}\">"),
        &format!("<input type=\"hidden\" name=\"landing\" value=\"{k}\">"),
        &format!(
            "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
            csrf_of(&ac)
        ),
    ] {
        assert!(sec.contains(want), "{want}: {sec}");
    }
    assert!(check.is_some());
    // The CI mark (more severe) comes before the dependencies mark, each with its sentence.
    let ci = sec.find(".github/workflows/x.yml").unwrap();
    let dep = sec.find("Cargo.lock").unwrap();
    assert!(ci < dep);
    assert!(sec.contains(&esc(s::LP_KINDS[1].1)) && sec.contains(&esc(s::LP_KINDS[11].1)));
    // The branch and commit are shown only once landed; no script, no inline style.
    assert!(!sec.contains("agent/x-1-ab"), "{sec}");
    assert!(!r.body.contains("<script") && !r.body.contains("style="));
    // The page title is fixed text.
    assert!(r.body.contains("<title>Task - Cosmea</title>"));
    // A task without a landing record has no section.
    let own = add(
        app,
        &f.ta,
        tm,
        json!({ "title": "plain task", "scope": "any", "capability": "read" }),
    )
    .await;
    let r = get(app, &page_path(tm, own), Some(&ac)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("plain task"));
    assert!(section(&r.body).is_empty() && !r.body.contains("Returned work"));
}

#[tokio::test]
async fn hostile_text_comes_out_escaped_and_inert() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lphostile");
    let (n, k, _, check) = held(&f, tm, true).await;
    // Put what the write rules refuse straight into the rows (as if they were bypassed).
    let long = "A".repeat(5000);
    let marks = json!([
        { "kind": "ci", "path": "<script>alert(1)</script>" },
        { "kind": "agent", "path": "\"><img src=x onerror=alert(1)>" },
        { "kind": "build", "path": "evil\u{202E}gpj.exe" },
        { "kind": "auto-run", "path": "src/ma\u{1BCA0}in.rs" },
        { "kind": "<b>k</b>", "path": "kind is hostile too" },
        { "kind": "binary", "path": long },
        { "kind": "dependencies", "path": "no marks" },
    ]);
    sqlx::query(&db.s(
        "UPDATE @@.task_landings SET marks = $2, findings = $3, reason = $4, outside_allowed = $5 WHERE id = $1",
    ))
    .bind(k)
    .bind(&marks)
    .bind(json!(["<b>bold</b>\u{2066}x\u{2069}", "line1\nline2"]))
    .bind("reason <i>x</i>\u{200B}")
    .bind(json!(["Nothing outside the allowed paths."]))
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(&db.s("UPDATE @@.task_checks SET output = $2 WHERE id = $1"))
        .bind(check.unwrap())
        .bind("ok <script>x()</script>\u{1B}[31mred\u{E0041}")
        .execute(&db.pool)
        .await
        .unwrap();
    let ac = session(db, &f.alice, "test").await;
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let b = &r.body;
    for want in [
        "“<code class=\"hostile\">&lt;script&gt;alert(1)&lt;/script&gt;</code>”",
        "“<code class=\"hostile\">&quot;&gt;&lt;img src=x onerror=alert(1)&gt;</code>”",
        "“<code class=\"hostile\">evil<span class=\"ctl\">[U+202E]</span>gpj.exe</code>”",
        &format!("“<code class=\"hostile\">{long}</code>”"),
        "“<code class=\"hostile\">no marks</code>”",
        "“<code class=\"hostile\">Nothing outside the allowed paths.</code>”",
        "<pre class=\"hostile\">&lt;b&gt;bold&lt;/b&gt;<span class=\"ctl\">[U+2066]</span>x<span class=\"ctl\">[U+2069]</span></pre>",
        "<pre class=\"hostile\">line1\nline2</pre>",
        "<pre class=\"hostile\">reason &lt;i&gt;x&lt;/i&gt;<span class=\"ctl\">[U+200B]</span></pre>",
        "<pre class=\"hostile\">ok &lt;script&gt;x()&lt;/script&gt;<span class=\"ctl\">[U+001B]</span>[31mred<span class=\"ctl\">[U+E0041]</span></pre>",
    ] {
        assert!(b.contains(want), "{}: {}", &want[..want.len().min(120)], b);
    }
    // Nothing hostile survives as markup or as an invisible character.
    for bad in [
        "<script",
        "<img",
        "<b>",
        "<i>",
        "\u{202E}",
        "\u{2066}",
        "\u{200B}",
        "\u{1B}",
        "\u{E0041}",
    ] {
        assert!(!b.contains(bad), "{bad:?} in the page");
    }
    // The five marks are counted; the fixed "No marks." text appears nowhere as interface text.
    assert!(b.contains("<h3>Marks (7)</h3>"));
    // A store format character is a visible code (the name does not read as src/main.rs), and
    // a mark kind is hostile text too.
    assert!(b.contains(
        "“<code class=\"hostile\">src/ma<span class=\"ctl\">[U+1BCA0]</span>in.rs</code>”"
    ));
    assert!(!b.contains('\u{1BCA0}'));
    assert!(
        b.contains("<strong><code>&lt;b&gt;k&lt;/b&gt;</code></strong> (1)"),
        "{b}"
    );
    assert!(!b.contains(&format!("<p class=\"muted\">{}</p>", s::LP_NO_MARKS)));
    // No hostile value reaches a URL attribute: the only form action is the fixed one.
    for (i, _) in b.match_indices("action=\"") {
        assert!(
            b[i..].starts_with("action=\"/landing/decide\"")
                || b[i..].starts_with("action=\"/auth/logout\""),
            "{}",
            &b[i..i + 60]
        );
    }
    // No link is made of the task's or record's text, and no element loads anything.
    assert!(!b.contains("href=\"/teams") && !b.contains(" src=\""));
}

#[tokio::test]
async fn confirm_needs_csrf_the_checkbox_and_the_current_revision() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpconfirm");
    let (n, k, rev, _) = held(&f, tm, false).await;
    let ac = session(db, &f.alice, "test").await;
    let csrf = csrf_of(&ac);
    // Without the CSRF token: refused, nothing confirmed.
    let r = decide(app, &ac, "", tm, n, k, rev, "confirm", true).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(state_of(db, k).await, "held");
    // Without the checkbox: the page again with the message, nothing confirmed.
    let r = decide(app, &ac, &csrf, tm, n, k, rev, "confirm", false).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.body.contains(&esc(s::LP_NEED_LOOKED)), "{}", r.body);
    assert!(section(&r.body).contains("value=\"confirm\""));
    assert_eq!(state_of(db, k).await, "held");
    // A held re-post since the page was rendered: the page again with the new record.
    let again = json!({ "resultArtifact": sqlx::query_scalar::<_, Uuid>(&db.s("SELECT result_id FROM @@.task_landings WHERE id = $1")).bind(k).fetch_one(&db.pool).await.unwrap().to_string(),
        "sha256": sqlx::query_scalar::<_, String>(&db.s("SELECT sha256 FROM @@.task_landings WHERE id = $1")).bind(k).fetch_one(&db.pool).await.unwrap(),
        "state": "held", "marks": [ { "kind": "agent", "path": "CLAUDE.md" } ],
        "review": { "verdict": "fail", "findings": ["now also CLAUDE.md"] } });
    let r = call(app, &f.ta2, "POST", &landing_path(tm, n), Some(again)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let rev2 = r.json()["landing"]["revision"].as_i64().unwrap();
    assert!(rev2 > rev);
    let r = decide(app, &ac, &csrf, tm, n, k, rev, "confirm", true).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains(&esc(&s::lp_changed("held"))), "{}", r.body);
    let sec = section(&r.body);
    assert!(
        sec.contains("now also CLAUDE.md")
            && sec.contains("<code class=\"hostile\">CLAUDE.md</code>"),
        "{sec}"
    );
    assert!(sec.contains(&format!("name=\"revision\" value=\"{rev2}\"")));
    assert_eq!(state_of(db, k).await, "held");
    // The current revision with the checkbox: confirmed, back to the task page.
    let r = decide(app, &ac, &csrf, tm, n, k, rev2, "confirm", true).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location(),
        format!("/teams/{tm}/tasks/{n}?done=confirmed")
    );
    assert_eq!(state_of(db, k).await, "confirmed");
    let r = get(app, &r.location(), Some(&ac)).await;
    assert!(r.body.contains(&esc(s::LP_DONE_CONFIRMED)), "{}", r.body);
    let sec = section(&r.body);
    // Confirmed: no Confirm form any more, only Reject (taking the confirmation back).
    assert!(
        sec.contains("confirmed") && !sec.contains("value=\"confirm\""),
        "{sec}"
    );
    assert!(sec.contains("value=\"reject\""), "{sec}");
    // Through the API's job: its change row is there (ids and states only).
    let kinds: Vec<String> = sqlx::query_scalar(&db.s(
        "SELECT kind FROM @@.change_log WHERE team = $1 AND task_seq = $2 AND kind LIKE 'landing.%' ORDER BY id",
    ))
    .bind(tm)
    .bind(n)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(kinds.last().map(String::as_str), Some("landing.confirmed"));
}

#[tokio::test]
async fn reject_refuses_and_a_runner_token_cannot_use_the_forms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpreject");
    let (n, k, rev, _) = held(&f, tm, false).await;
    // A runner token (no session): refused, nothing changed.
    let (n_s, k_s, rev_s) = (n.to_string(), k.to_string(), rev.to_string());
    let form: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("team", tm),
            ("seq", n_s.as_str()),
            ("landing", k_s.as_str()),
            ("revision", rev_s.as_str()),
            ("decision", "reject"),
        ])
        .finish();
    let r = send(
        app,
        "POST",
        "/landing/decide",
        &[
            ("authorization", format!("Bearer {}", f.ta)),
            ("content-type", "application/x-www-form-urlencoded".into()),
            ("origin", ORIGIN.into()),
        ],
        Some(form),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    assert_eq!(state_of(db, k).await, "held");
    // Reject needs no checkbox.
    let ac = session(db, &f.alice, "test").await;
    let r = decide(app, &ac, &csrf_of(&ac), tm, n, k, rev, "reject", false).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), format!("/teams/{tm}/tasks/{n}?done=rejected"));
    assert_eq!(state_of(db, k).await, "refused");
    let r = get(app, &r.location(), Some(&ac)).await;
    assert!(r.body.contains(&esc(s::LP_DONE_REJECTED)));
    let sec = section(&r.body);
    assert!(
        sec.contains("<span class=\"tag bad\">refused</span>"),
        "{sec}"
    );
    assert!(!sec.contains("<form"), "{sec}");
    // A second decision on the final record is a plain message on the page.
    let r = decide(app, &ac, &csrf_of(&ac), tm, n, k, rev + 1, "reject", false).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("class=\"error\""), "{}", r.body);
}

#[tokio::test]
async fn other_viewers_see_counts_only_and_no_forms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpothers");
    let (n, k, rev, _) = held(&f, tm, true).await;
    for who in [&f.bob, &f.carol] {
        let c = session(db, who, "test").await;
        let r = get(app, &page_path(tm, n), Some(&c)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let sec = section(&r.body);
        assert!(sec.contains(&esc(s::LP_COUNTS_ONLY)), "{sec}");
        assert!(sec.contains("<span class=\"tag bad\">held</span>"), "{sec}");
        assert!(
            sec.contains("2 (<code>ci</code> 1, <code>dependencies</code> 1)"),
            "{sec}"
        );
        for secret in [
            ".github/workflows",
            "Cargo.lock",
            "secret/x",
            "touches CI",
            "flagged by marks",
            "test output",
            "laptop",
            "<form method=\"post\" action=\"/landing/decide\"",
            "<details>",
        ] {
            assert!(!r.body.contains(secret), "{secret}: {}", r.body);
        }
        // Their own POST is refused by the API's rule, and nothing changes.
        let r = decide(app, &c, &csrf_of(&c), tm, n, k, rev, "confirm", true).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
        assert!(!r.body.contains("touches CI"));
        assert_eq!(state_of(db, k).await, "held");
    }
    // Signed out: the sign-in page, and nothing of the task.
    let r = get(app, &page_path(tm, n), None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/?return_to="));
    assert!(!r.body.contains("Returned work"));
}

#[tokio::test]
async fn landed_and_superseded_records_show_no_forms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpfinal");
    let ac = session(db, &f.alice, "test").await;
    // A clean record landed by the runner: branch and commit shown, no forms.
    let n = bundle(&f, tm).await;
    let r = op(app, &f.tb, tm, n, "claim", json!({})).await;
    let e = r.json()["leaseEpoch"].as_i64().unwrap();
    let res = stored(app, &f.tb, tm, n, "result", Some(e), b"clean").await;
    let r = op(
        app,
        &f.tb,
        tm,
        n,
        "submit",
        json!({ "leaseEpoch": e, "result": { "summary": "w", "artifacts": { "result": res } } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let clean = json!({ "resultArtifact": res, "sha256": sha(b"clean"), "state": "landed", "marks": [],
        "outsideAllowed": [], "review": { "verdict": "pass", "findings": [] },
        "branch": "agent/x-1-ab", "commit": "abcdef1" });
    let r = call(app, &f.ta, "POST", &landing_path(tm, n), Some(clean)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    let sec = section(&r.body);
    assert!(sec.contains("<span class=\"tag\">landed</span>"), "{sec}");
    assert!(
        sec.contains("“<code class=\"hostile\">agent/x-1-ab</code>”"),
        "{sec}"
    );
    assert!(sec.contains(&format!("<p class=\"muted\">{}</p>", s::LP_NO_MARKS)));
    assert!(!sec.contains("<form"), "{sec}");
    // A held record whose task was then rejected: superseded, no forms.
    let (n, k, _, _) = held(&f, tm, false).await;
    let r = op(app, &f.ta, tm, n, "reject", json!({ "reason": "unsafe" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    let sec = section(&r.body);
    assert!(
        sec.contains("<span class=\"tag bad\">superseded</span>"),
        "{sec}"
    );
    assert!(!sec.contains("<form"), "{sec}");
    assert_eq!(state_of(db, k).await, "held");
}

#[tokio::test]
async fn double_submits_confirmed_records_crafted_notices_and_superseded_confirms() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpdouble");
    let ac = session(db, &f.alice, "test").await;
    let csrf = csrf_of(&ac);
    // A double click: the second send carries the old revision; the message says what the
    // record is now.
    let (n, k, rev, _) = held(&f, tm, false).await;
    let r = decide(app, &ac, &csrf, tm, n, k, rev, "confirm", true).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = decide(app, &ac, &csrf, tm, n, k, rev, "confirm", true).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(
        r.body.contains(&esc(&s::lp_changed("confirmed"))),
        "{}",
        r.body
    );
    assert_eq!(state_of(db, k).await, "confirmed");
    // A confirmed record not landed yet: only the Reject form, with its own sentence.
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    let sec = section(&r.body);
    assert!(sec.contains("value=\"reject\""), "{sec}");
    assert!(!sec.contains("value=\"confirm\"") && !sec.contains("name=\"looked\""));
    assert!(sec.contains(&esc(s::LP_REJECT_CONFIRMED_NOTE)), "{sec}");
    let rev_now: i64 = hidden(&sec, "revision").parse().unwrap();
    let r = decide(app, &ac, &csrf, tm, n, k, rev_now, "reject", false).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(state_of(db, k).await, "refused");
    // A crafted `?done=` link above a held record shows no notice.
    let (n2, k2, _, _) = held(&f, tm, false).await;
    for (q, text) in [
        ("rejected", s::LP_DONE_REJECTED),
        ("confirmed", s::LP_DONE_CONFIRMED),
    ] {
        let r = get(app, &format!("{}?done={q}", page_path(tm, n2)), Some(&ac)).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(!r.body.contains(&esc(text)), "{q}: {}", r.body);
        assert!(!r.body.contains("class=\"notice\""), "{q}");
    }
    // A superseded record is never confirmed: not by a hand-made form POST, not through the
    // JSON route (409 landing_superseded); rejecting it stays allowed.
    let r = op(app, &f.ta, tm, n2, "reject", json!({ "reason": "unsafe" })).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let rev2 = revision_of(db, k2).await;
    let r = decide(app, &ac, &csrf, tm, n2, k2, rev2, "confirm", true).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("superseded"), "{}", r.body);
    assert_eq!(state_of(db, k2).await, "held");
    let path = format!("{}/{k2}", landing_path(tm, n2));
    let body = Some(json!({ "revision": rev2 }).to_string());
    let r = send(
        app,
        "POST",
        &format!("{path}/confirm"),
        &session_headers(&ac),
        body.clone(),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.json()["error"], "landing_superseded", "{}", r.body);
    assert_eq!(state_of(db, k2).await, "held");
    let r = send(
        app,
        "POST",
        &format!("{path}/reject"),
        &session_headers(&ac),
        body,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(state_of(db, k2).await, "refused");
}

#[tokio::test]
async fn deciders_foreign_ids_forged_posts_and_suspension() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "lpdecider");
    // The task's named decider (not an executor) reads the details, without forms.
    let carol = f.carol.uid;
    let (n, k, rev, _) =
        held_with(&f, tm, false, json!({ "decider": format!("lead:{carol}") })).await;
    let cc = session(db, &f.carol, "test").await;
    let r = get(app, &page_path(tm, n), Some(&cc)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    security_headers_ok(&r.headers);
    let sec = section(&r.body);
    assert!(
        sec.contains("<pre class=\"hostile\">touches CI</pre>")
            && sec.contains(".github/workflows/x.yml"),
        "{sec}"
    );
    assert!(!sec.contains("<form") && !sec.contains("laptop"), "{sec}");
    assert!(!sec.contains(&esc(s::LP_COUNTS_ONLY)));
    // The executor as the named decider: counts only.
    let bob = f.bob.uid;
    let (n2, k2, rev2, _) =
        held_with(&f, tm, false, json!({ "decider": format!("lead:{bob}") })).await;
    let bc = session(db, &f.bob, "test").await;
    let r = get(app, &page_path(tm, n2), Some(&bc)).await;
    let sec = section(&r.body);
    assert!(sec.contains(&esc(s::LP_COUNTS_ONLY)), "{sec}");
    assert!(!r.body.contains("touches CI") && !r.body.contains("flagged by marks"));
    // A landing id of another task changes nothing.
    let ac = session(db, &f.alice, "test").await;
    let csrf = csrf_of(&ac);
    let r = decide(app, &ac, &csrf, tm, n, k2, rev2, "confirm", true).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(state_of(db, k).await, "held");
    assert_eq!(state_of(db, k2).await, "held");
    // Forged sends: the right token from a foreign origin, a cross-site fetch, and another
    // session's token. All refused, nothing changes.
    let (n_s, k_s, rev_s) = (n.to_string(), k.to_string(), rev.to_string());
    let other = session(db, &f.alice, "second browser").await;
    let other_csrf = csrf_of(&other);
    for (token, extra) in [
        (csrf.as_str(), vec![("origin", "http://evil.example")]),
        (
            csrf.as_str(),
            vec![("origin", "null"), ("sec-fetch-site", "cross-site")],
        ),
        (
            other_csrf.as_str(),
            vec![("origin", "null"), ("sec-fetch-site", "same-origin")],
        ),
    ] {
        let form = [
            ("csrf", token),
            ("team", tm),
            ("seq", n_s.as_str()),
            ("landing", k_s.as_str()),
            ("revision", rev_s.as_str()),
            ("decision", "confirm"),
            ("looked", "yes"),
        ];
        let r = post_with(app, &ac, &form, &extra).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{extra:?}: {}", r.body);
        assert_eq!(state_of(db, k).await, "held");
    }
    // A suspended account opens nothing here, as the API refuses its session.
    sqlx::query(&db.s(
        "UPDATE @@.accounts SET suspended_until = clock_timestamp() + interval '1 day' WHERE uid = $1",
    ))
    .bind(f.alice.uid)
    .execute(&db.pool)
    .await
    .unwrap();
    let r = send(
        app,
        "GET",
        &landing_path(tm, n),
        &session_headers(&ac),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = get(app, &page_path(tm, n), Some(&ac)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(!r.body.contains("Returned work") && !r.body.contains("touches CI"));
    let r = decide(app, &ac, &csrf, tm, n, k, rev, "confirm", true).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(state_of(db, k).await, "held");
}
