//! Stage M4j step S-W2 against a real PostgreSQL: the same-company mark. A runner that declares
//! `accepts.companyOnly` gets other accounts' tasks only from issuers of its own company: the
//! domain of both accounts' **verified** emails, lower-cased, exactly equal, and not a public
//! mail domain. Bob (example.com, verified) runs company-only; Alice (example.com, verified)
//! issues from the same company, Dave (example.org, verified) from another. Plain `setup` (the
//! server's real defaults) plus an artifact folder and one operator-added public domain.
//! "Verified" is set here the way a provider sign-in sets it (`accounts::set_email_verified`;
//! `tests/signin.rs` proves the sign-in side). Skipped without `BBARIT_TEST_PG_URL` (a failure
//! with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use barycenter::accounts::{self, Account, Actor};
use barycenter::db::Db;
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

struct F {
    t: T,
    _dir: TmpDir,
    alice: Account,
    bob: Account,
    dave: Account,
    rb: Uuid,
    ta: String,
    tb: String,
    td: String,
}

/// Bob's runner: other accounts' read and code tasks, write-only, same company only.
fn company_only() -> Value {
    json!({ "accepts": { "scope": "any", "classes": ["read", "code"], "writeOnly": true, "companyOnly": true },
            "planKind": "consumer" })
}

/// An account made like the operator's CLI makes one (`local-cli`), with any email.
async fn make(db: &Db, nickname: &str, email: &str, provider: &str) -> Account {
    let (nickname, email, provider) = (
        nickname.to_string(),
        email.to_string(),
        provider.to_string(),
    );
    tx(db, move |db, c, ctx| {
        Box::pin(async move {
            accounts::create_account(
                db,
                c,
                ctx,
                Actor::default(),
                &email,
                &nickname,
                &provider,
                &format!("subject-{nickname}"),
                false,
            )
            .await
        })
    })
    .await
}

/// What a provider sign-in records about the stored email.
async fn set_verified(db: &Db, a: &Account, verified: bool) {
    let uid = a.uid;
    tx(db, move |db, c, _| {
        Box::pin(async move { accounts::set_email_verified(db, c, uid, verified).await })
    })
    .await
}

/// The account's stored email replaced (what a sign-in with a new verified address does).
async fn change_email(db: &Db, a: &Account, email: &str) {
    let (a, email) = (a.clone(), email.to_string());
    let changed = tx(db, move |db, c, ctx| {
        Box::pin(async move {
            let actor = Actor {
                account: Some(a.uid),
                runner: None,
            };
            let changed = accounts::change_email(db, c, ctx, actor, &a, &email).await?;
            accounts::set_email_verified(db, c, a.uid, true).await?;
            Ok(changed)
        })
    })
    .await;
    assert!(changed);
}

/// A verified provider account with a runner and its token.
async fn member(db: &Db, nickname: &str, email: &str) -> (Account, Uuid, String) {
    let a = make(db, nickname, email, "github").await;
    set_verified(db, &a, true).await;
    let (r, t) = runner(db, &a, "laptop").await;
    (a, r, t)
}

async fn fx(url: &str) -> F {
    let dir = TmpDir(std::env::temp_dir().join(format!("m4j-co-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let extra = format!(
        "[artifacts]\ndir = \"{}\"\ninit_if_empty = true\n[accounts]\npublic_mail_domains = [\"Free.Example.NET\"]\n",
        dir.0.join("store").display()
    );
    let t = setup_with(url, "m4jco", &extra, |_| {}).await;
    if let Some(a) = &t.cfg.artifacts {
        barycenter::artifacts::init(a).unwrap();
    }
    let (alice, _, ta) = member(&t.db, "alice", "alice@Example.COM").await;
    let (bob, rb, tb) = member(&t.db, "bob", "bob@example.com").await;
    let (dave, _, td) = member(&t.db, "dave", "dave@example.org").await;
    let r = present(&t.app, &tb, company_only()).await;
    assert!(r.status.is_success(), "{}", r.body);
    F {
        t,
        _dir: dir,
        alice,
        bob,
        dave,
        rb,
        ta,
        tb,
        td,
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
        "products": ["claude"], "types": ["research", "implement"], "poolMin": 0, "poolMax": 8,
        "clientVersion": "0.1.0",
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    call(app, tok, "PUT", "/v1/runner/presence", Some(body)).await
}

async fn add(app: &Router, tok: &str, team: &str, body: Value) -> i64 {
    let path = format!("/v1/teams/{team}/tasks");
    let r = call(app, tok, "POST", &path, Some(body)).await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["task"]["seq"].as_i64().unwrap()
}

/// A read task anyone may run.
async fn read_task(app: &Router, tok: &str, team: &str, title: &str) -> i64 {
    add(
        app,
        tok,
        team,
        json!({ "title": title, "type": "research", "scope": "any", "capability": "read" }),
    )
    .await
}

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
}

async fn next(app: &Router, tok: &str, team: &str) -> Res {
    let path = format!("/v1/teams/{team}/tasks/claim-next");
    call(app, tok, "POST", &path, Some(json!({}))).await
}

fn next_seq(r: &Res) -> Option<i64> {
    r.json()["task"]["seq"].as_i64()
}

async fn show_with(app: &Router, h: &[(&'static str, String)], team: &str, seq: i64) -> Value {
    let path = format!("/v1/teams/{team}/tasks/{seq}");
    let r = send(app, "GET", &path, h, None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["task"].clone()
}

async fn list_with(app: &Router, h: &[(&'static str, String)], team: &str) -> Vec<Value> {
    let path = format!("/v1/teams/{team}/tasks");
    let r = send(app, "GET", &path, h, None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["tasks"].as_array().unwrap().clone()
}

fn code(r: &Res) -> (u16, String) {
    let e = r.json()["error"].as_str().unwrap_or("").to_string();
    (r.status.as_u16(), e)
}

/// A direct claim refused for the company: 403 `not_in_scope` with the fixed reason.
fn assert_not_same_company(r: &Res) {
    assert_eq!(code(r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.body.contains("not the same company"), "{}", r.body);
}

async fn mcp_claim(app: &Router, tok: &str, team: &str, seq: i64) -> Value {
    let h = vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
        ("mcp-protocol-version", "2025-11-25".into()),
    ];
    let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": "task_claim", "arguments": { "team": team, "seq": seq } } });
    let r = send(app, "POST", "/mcp", &h, Some(body.to_string())).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["result"].clone()
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Store the issuer's base of a bundle task.
async fn base(app: &Router, tok: &str, team: &str, seq: i64) {
    let data = b"base";
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/teams/{team}/tasks/{seq}/artifacts/base"))
        .header("authorization", format!("Bearer {tok}"))
        .header("x-artifact-sha256", sha(data))
        .header("x-artifact-size", data.len().to_string())
        .body(Body::from(data.to_vec()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
}

async fn bundle_task(app: &Router, tok: &str, team: &str) -> i64 {
    add(
        app,
        tok,
        team,
        json!({ "title": "bundle work", "workspace": "bundle", "scope": "any", "capability": "code", "review": true }),
    )
    .await
}

// ── 1. Offered and claimable only from the same company ─────────────────

#[tokio::test]
async fn a_company_only_runner_takes_same_company_tasks_and_skips_other_companies() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, td, tm) = (&f.t.app, &f.ta, &f.tb, &f.td, "co");
    // Dave's task comes first in claim-next order; Bob is never offered it.
    let other = read_task(app, td, tm, "other company").await;
    let same = read_task(app, ta, tm, "same company").await;
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(same), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    // A direct claim of Dave's task, and through MCP: refused with the fixed reason.
    assert_not_same_company(&op(app, tb, tm, other, "claim", json!({})).await);
    let r = mcp_claim(app, tb, tm, other).await;
    assert_eq!(r["structuredContent"]["error"], "not_in_scope", "{r}");
    // Code tasks too: Alice's write-only bundle goes, Dave's does not.
    let bo = bundle_task(app, td, tm).await;
    base(app, td, tm, bo).await;
    let bs = bundle_task(app, ta, tm).await;
    base(app, ta, tm, bs).await;
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(bs), "{}", r.body);
    assert_eq!(r.json()["writeOnly"], true, "{}", r.body);
    assert_not_same_company(&op(app, tb, tm, bo, "claim", json!({})).await);
    // Bob's own tasks are unaffected, whatever their scope.
    let own = add(app, tb, tm, json!({ "title": "mine" })).await;
    let own_any = read_task(app, tb, tm, "mine, any").await;
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(own), "{}", r.body);
    let r = op(app, tb, tm, own_any, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A runner that does not declare companyOnly takes Dave's tasks as before.
    let (_, _, te) = member(&f.t.db, "erin", "erin@example.net").await;
    let r = present(
        app,
        &te,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } }),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = op(app, &te, tm, other, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let _ = (&f.alice, &f.bob, &f.dave, f.rb);
}

// ── 1b. A task with no issuer account (legacy) is in no company ─────────

#[tokio::test]
async fn a_legacy_task_with_no_issuer_account_never_goes_to_a_company_only_runner() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "legacy");
    let one = add(app, ta, tm, json!({ "title": "legacy one" })).await;
    let two = add(app, ta, tm, json!({ "title": "legacy two" })).await;
    // What a task from before accounts looks like: no issuer account.
    sqlx::query(&db.s("UPDATE @@.task_meta SET issuer_account_uid = NULL WHERE team = $1"))
        .bind(tm)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    let r = op(app, tb, tm, one, "claim", json!({})).await;
    assert_not_same_company(&r);
    // A runner without companyOnly keeps the legacy behaviour: it takes them.
    let r = present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] } }),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(one), "{}", r.body);
    let r = op(app, tb, tm, two, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── 2. Who is in no company ──────────────────────────────────────────────

#[tokio::test]
async fn public_domains_cli_accounts_and_unverified_emails_are_in_no_company() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, tm) = (&f.t.app, &f.t.db, "none");
    let runs = |tok: String| async move {
        let r = present(app, &tok, company_only()).await;
        assert!(r.status.is_success(), "{}", r.body);
        tok
    };
    // Two gmail.com accounts, two naver.com accounts, two of the operator's added domain
    // (configured as "Free.Example.NET"), two GitHub noreply addresses: never a company.
    for d in [
        "gmail.com",
        "naver.com",
        "free.example.net",
        "users.noreply.github.com",
    ] {
        let (_, _, issuer) = member(db, &format!("i{}", &d[..3]), &format!("one@{d}")).await;
        let (_, _, exec) = member(db, &format!("e{}", &d[..3]), &format!("two@{d}")).await;
        let exec = runs(exec).await;
        let n = read_task(app, &issuer, tm, d).await;
        assert_not_same_company(&op(app, &exec, tm, n, "claim", json!({})).await);
        assert!(next(app, &exec, tm).await.json()["task"].is_null(), "{d}");
        let view = show_with(app, &bearer(&exec), tm, n).await;
        assert_eq!(view["sameCompany"], false, "{d}");
    }
    // An account the operator's CLI made: its email was typed, not verified.
    let cli = make(db, "cli", "cli@example.com", accounts::PROVIDER_LOCAL_CLI).await;
    let (_, tc) = runner(db, &cli, "laptop").await;
    let n = read_task(app, &tc, tm, "from the cli").await;
    assert_not_same_company(&op(app, &f.tb, tm, n, "claim", json!({})).await);
    // A provider account whose provider no longer reports the stored address as verified.
    let (gone, _, tg) = member(db, "gone", "gone@example.com").await;
    let m = read_task(app, &tg, tm, "unverified").await;
    let r = op(app, &f.tb, tm, m, "claim", json!({})).await;
    // Still verified: same company.
    assert_eq!(r.status, 200, "{}", r.body);
    let m2 = read_task(app, &tg, tm, "unverified 2").await;
    set_verified(db, &gone, false).await;
    assert_not_same_company(&op(app, &f.tb, tm, m2, "claim", json!({})).await);
    // Bob himself unverified: nothing foreign at all, not even Alice's.
    set_verified(db, &f.bob, false).await;
    let a = read_task(app, &f.ta, tm, "alice").await;
    assert_not_same_company(&op(app, &f.tb, tm, a, "claim", json!({})).await);
    assert!(next(app, &f.tb, tm).await.json()["task"].is_null());
    // A sub-domain is another company.
    let (_, _, tsub) = member(db, "sub", "sub@a.example.com").await;
    let s = read_task(app, &tsub, tm, "sub-domain").await;
    set_verified(db, &f.bob, true).await;
    assert_not_same_company(&op(app, &f.tb, tm, s, "claim", json!({})).await);
    let r = op(app, &f.tb, tm, a, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

// ── 3. The mark: runner callers, other accounts' tasks only ─────────────

#[tokio::test]
async fn the_mark_is_shown_only_to_runner_callers_and_only_on_other_accounts_tasks() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, td, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.td, "mark");
    let a = read_task(app, ta, tm, "alice").await;
    let d = read_task(app, td, tm, "dave").await;
    let b = read_task(app, tb, tm, "bob").await;
    // Bob's runner: true for Alice's, false for Dave's, nothing on its own.
    let hb = bearer(tb);
    assert_eq!(show_with(app, &hb, tm, a).await["sameCompany"], true);
    assert_eq!(show_with(app, &hb, tm, d).await["sameCompany"], false);
    assert!(show_with(app, &hb, tm, b)
        .await
        .get("sameCompany")
        .is_none());
    let list = list_with(app, &hb, tm).await;
    let mark = |seq: i64| {
        list.iter()
            .find(|t| t["seq"] == seq)
            .unwrap()
            .get("sameCompany")
            .cloned()
    };
    assert_eq!(mark(a), Some(json!(true)));
    assert_eq!(mark(d), Some(json!(false)));
    assert_eq!(mark(b), None);
    // Dave's runner reads Alice's and Bob's tasks: another company.
    let hd = bearer(td);
    assert_eq!(show_with(app, &hd, tm, a).await["sameCompany"], false);
    assert!(show_with(app, &hd, tm, d)
        .await
        .get("sameCompany")
        .is_none());
    // Browser sessions (other members, or Bob himself) never see the mark.
    for who in [&f.bob, &f.dave, &f.alice] {
        let cookie = session(db, who, "test").await;
        let hs = vec![
            ("cookie", cookie),
            ("origin", ORIGIN.to_string()),
            ("content-type", "application/json".into()),
        ];
        for seq in [a, d, b] {
            assert!(
                show_with(app, &hs, tm, seq)
                    .await
                    .get("sameCompany")
                    .is_none(),
                "{}",
                who.nickname
            );
        }
        let list = list_with(app, &hs, tm).await;
        assert!(list.iter().all(|t| t.get("sameCompany").is_none()));
    }
}

// ── 4. An email change after the claim ──────────────────────────────────

#[tokio::test]
async fn an_email_change_keeps_the_running_attempt_and_new_claims_use_the_new_domain() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, "move");
    let first = read_task(app, ta, tm, "first").await;
    let second = read_task(app, ta, tm, "second").await;
    let r = op(app, tb, tm, first, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e = r.json()["leaseEpoch"].clone();
    // Alice moves to another company while Bob works on her task.
    change_email(db, &f.alice, "alice@example.org").await;
    // The running attempt keeps going: an attempt report and the finish are accepted.
    let path = format!("/v1/teams/{tm}/tasks/{first}/attempt");
    let body = json!({ "leaseEpoch": e, "tokens": { "input": 10 } });
    let r = call(app, tb, "POST", &path, Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = op(
        app,
        tb,
        tm,
        first,
        "done",
        json!({ "leaseEpoch": e, "result": { "summary": "ok" } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // New claims use the new domain: refused, skipped, and the mark says so.
    assert_not_same_company(&op(app, tb, tm, second, "claim", json!({})).await);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    assert_eq!(
        show_with(app, &bearer(tb), tm, second).await["sameCompany"],
        false
    );
    // Bob moves to the same new domain: they are one company again.
    change_email(db, &f.bob, "bob@example.org").await;
    assert_eq!(
        show_with(app, &bearer(tb), tm, second).await["sameCompany"],
        true
    );
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(second), "{}", r.body);
}

// ── 5. Presence: old clients, planKind, companyOnly ─────────────────────

#[tokio::test]
async fn old_client_presence_is_unchanged_and_plan_kind_is_informational() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, ta, tb, td, tm) = (&f.t.app, &f.ta, &f.tb, &f.td, "old");
    let runner_of = |list: &Value, uid: Uuid| {
        list["runners"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["uid"] == uid.to_string())
            .unwrap()
            .clone()
    };
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    let b = runner_of(&r.json(), f.rb);
    assert_eq!(b["accepts"]["companyOnly"], true, "{b}");
    assert_eq!(b["planKind"], "consumer", "{b}");
    // Unknown plan kinds and companyOnly without scope any are refused; nothing changes
    // (more cases in the unit test; presence reports are rate-limited to a burst of 6).
    for (extra, field) in [
        (json!({ "planKind": "team" }), "planKind"),
        (
            json!({ "accepts": { "scope": "own", "companyOnly": true } }),
            "accepts.companyOnly",
        ),
    ] {
        let r = present(app, tb, extra).await;
        assert_eq!(code(&r), (422, "invalid".into()), "{}", r.body);
        assert!(r.body.contains(field), "{}", r.body);
    }
    let r = present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "planKind": "api_key" } }),
    )
    .await;
    assert_eq!(
        code(&r),
        (422, "invalid".into()),
        "unknown accepts field: {}",
        r.body
    );
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    assert_eq!(runner_of(&r.json(), f.rb)["accepts"]["companyOnly"], true);
    // An old client sends neither: own-only as before, no company rule, no plan kind.
    let r = present(app, tb, json!({})).await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    let b = runner_of(&r.json(), f.rb);
    assert_eq!(b["accepts"]["companyOnly"], false, "{b}");
    assert!(b["planKind"].is_null(), "{b}");
    let n = read_task(app, ta, tm, "alice").await;
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(!r.body.contains("not the same company"), "{}", r.body);
    // scope any without companyOnly: any company, as before; the plan kind decides nothing.
    let r = present(
        app,
        tb,
        json!({ "accepts": { "scope": "any", "classes": ["read"] }, "planKind": "api_key" }),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let d = read_task(app, td, tm, "dave").await;
    let r = op(app, tb, tm, d, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    assert_eq!(runner_of(&r.json(), f.rb)["planKind"], "api_key");
}

// ── 6. Earlier rules still apply together with it ───────────────────────

#[tokio::test]
async fn blocks_pause_and_write_only_rules_still_apply_with_company_only() {
    let Some(url) = pg_url() else { return };
    let f = fx(&url).await;
    let (app, db, ta, tb, td, tm) = (&f.t.app, &f.t.db, &f.ta, &f.tb, &f.td, "rules");
    // S-W1: a same-company code task still needs a bundle workspace and a stored base.
    let git = add(
        app,
        ta,
        tm,
        json!({ "title": "git", "scope": "any", "capability": "code", "workspace": "git", "repository": "https://git.example.com/core.git" }),
    )
    .await;
    let r = op(app, tb, tm, git, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(r.body.contains("workspace bundle"), "{}", r.body);
    let n = bundle_task(app, ta, tm).await;
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "base_missing".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    // Another company's bundle without a base: the company answers first (before the base).
    let o = bundle_task(app, td, tm).await;
    assert_not_same_company(&op(app, tb, tm, o, "claim", json!({})).await);
    base(app, ta, tm, n).await;
    // M4f: the issuer's block still refuses a same-company runner (as "not offered").
    let r = call(
        app,
        ta,
        "POST",
        "/v1/me/blocks",
        Some(json!({ "account": f.bob.uid.to_string() })),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.body);
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (403, "not_in_scope".into()), "{}", r.body);
    assert!(!r.body.contains("not the same company"), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    let path = format!("/v1/me/blocks/{}", f.bob.uid);
    let r = call(app, ta, "DELETE", &path, None).await;
    assert!(r.status.is_success(), "{}", r.body);
    // M4f: a paused runner takes nothing foreign, same company or not.
    sqlx::query(&db.s(
        "INSERT INTO @@.failure_counts (kind, subject, counted, foreign_counted, paused_until, paused_at, pause_reason)
         VALUES ('runner', $1, 0, 0, clock_timestamp() + interval '1 hour', clock_timestamp(), 'test')",
    ))
    .bind(f.rb)
    .execute(&db.pool)
    .await
    .unwrap();
    let r = op(app, tb, tm, n, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "paused".into()), "{}", r.body);
    assert!(next(app, tb, tm).await.json()["task"].is_null());
    sqlx::query(&db.s("UPDATE @@.failure_counts SET paused_until = NULL, paused_at = NULL"))
        .execute(&db.pool)
        .await
        .unwrap();
    // Everything clear: the task goes to Bob in write-only mode.
    let r = next(app, tb, tm).await;
    assert_eq!(next_seq(&r), Some(n), "{}", r.body);
    assert_eq!(r.json()["writeOnly"], true, "{}", r.body);
}

// ── 7. Migration v22 → v23 ───────────────────────────────────────────────

#[tokio::test]
async fn a_version_22_database_upgrades_to_23_with_nobody_verified_or_company_only() {
    let Some(url) = pg_url() else { return };
    let guard = support::schema::fresh_schema(&url, "bc_m4j_co_mig");
    let cfg = config(&url, &guard.name, "");
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 22).await.unwrap();
    // A provider account (its sign-in at v22 recorded nothing about verification).
    let bob = make(&mdb, "bob", "bob@example.com", "github").await;
    let uid = bob.uid;
    let (rb, _) = runner(&mdb, &bob, "desktop").await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.runner_presence (runner_uid, products, types, repositories, pool_min, pool_max,
           workers_idle, workers_busy, limited_until, client_version, first_seen_at, last_seen_at,
           serves_changed_at, accepts_scope, accepts_classes, isolation, accepts_write_only)
         VALUES ($1, '{claude}', '{}', '{}', 0, 2, 0, 0, '{}'::jsonb, '0.1.0', clock_timestamp(),
           clock_timestamp(), clock_timestamp(), 'any', '{code}', 'none', true)",
    ))
    .bind(rb)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![23, 24, 25]
    );
    let verified: bool =
        sqlx::query_scalar(&mdb.s("SELECT email_verified FROM @@.accounts WHERE uid = $1"))
            .bind(uid)
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert!(!verified, "existing accounts wait for their next sign-in");
    let (company_only, plan, write_only): (bool, Option<String>, bool) = sqlx::query_as(&mdb.s(
        "SELECT accepts_company_only, plan_kind, accepts_write_only FROM @@.runner_presence WHERE runner_uid = $1",
    ))
    .bind(rb)
    .fetch_one(&mdb.pool)
    .await
    .unwrap();
    assert_eq!((company_only, plan, write_only), (false, None, true));
    // The column refuses unknown plan kinds.
    let bad = sqlx::query(&mdb.s("UPDATE @@.runner_presence SET plan_kind = 'team'"))
        .execute(&mdb.pool)
        .await;
    assert!(bad.is_err());
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    mdb.pool.close().await;
}
