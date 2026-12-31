//! Against a real PostgreSQL: budgets and prices on the server. The server prices
//! reported tokens itself (the runner's own cost number is kept, never used for a limit), keeps
//! a daily ledger per issuer account and per runner's foreign work (deltas of cumulative
//! reports), refuses claims past an issuer's daily limit or a runner's declared foreign cap
//! (409 `budget_exhausted`, temporary), ends the lease when a report crosses the task's own
//! budget, and counts a foreign account's failures on one task once toward `maxAttempts`.
//! Plain `setup` (the server's real defaults); scope and accepts go through the real API.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::accounts::Account;
use barycenter::db::Db;
use serde_json::{json, Value};
use support::*;

/// One priced model: $1 / M input, $5 / M output, $0.1 / M cache read, $1.25 / M cache write.
const PRICES: &str = r#"
[prices."m-1"]
input = 1.0
output = 5.0
cache_read = 0.1
cache_write = 1.25
"#;

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

async fn op(app: &Router, tok: &str, team: &str, seq: i64, op: &str, body: Value) -> Res {
    let path = format!("/v1/teams/{team}/tasks/{seq}/{op}");
    call(app, tok, "POST", &path, Some(body)).await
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

async fn claim(app: &Router, tok: &str, team: &str, seq: i64) -> i64 {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["leaseEpoch"].as_i64().unwrap()
}

async fn claim_next(app: &Router, tok: &str, team: &str) -> Value {
    let path = format!("/v1/teams/{team}/tasks/claim-next");
    let r = call(app, tok, "POST", &path, Some(json!({}))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// An attempt report: `tokens` input / output, the model and the runner's own cost number.
#[allow(clippy::too_many_arguments)]
async fn report(
    app: &Router,
    tok: &str,
    team: &str,
    seq: i64,
    epoch: i64,
    model: &str,
    tokens: (i64, i64),
    cost: f64,
) -> Res {
    op(
        app,
        tok,
        team,
        seq,
        "attempt",
        json!({ "leaseEpoch": epoch, "model": model, "costUsdEstimate": cost,
                "tokens": { "input": tokens.0, "output": tokens.1, "cacheRead": 0, "cacheWrite": 0 } }),
    )
    .await
}

fn code(r: &Res) -> (u16, String) {
    (
        r.status.as_u16(),
        r.json()["error"].as_str().unwrap_or("").to_string(),
    )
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

/// (tokens, cost micros) of today's ledger row, (0, 0) when none.
async fn ledger(db: &Db, kind: &str, subject: uuid::Uuid) -> (i64, i64) {
    sqlx::query_as(&db.s("SELECT tokens, cost_micros FROM @@.usage_daily
         WHERE kind = $1 AND subject = $2 AND day = (clock_timestamp() AT TIME ZONE 'UTC')::date"))
    .bind(kind)
    .bind(subject)
    .fetch_optional(&db.pool)
    .await
    .unwrap()
    .unwrap_or((0, 0))
}

/// The day moves on: every ledger row becomes yesterday's (the time is not waited for).
async fn next_day(db: &Db) {
    sqlx::query(&db.s("UPDATE @@.usage_daily SET day = day - 1"))
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn present(app: &Router, tok: &str, accepts: Value) {
    let body = json!({
        "products": ["claude"], "types": ["implement", "research"], "poolMin": 0, "poolMax": 8,
        "clientVersion": "0.1.0", "accepts": accepts,
    });
    let r = call(app, tok, "PUT", "/v1/runner/presence", Some(body)).await;
    assert!(r.status.is_success(), "{}", r.body);
}

/// alice issues; bob's runner may take other accounts' read tasks; carol is another issuer.
struct Team {
    t: T,
    alice: (Account, uuid::Uuid, String),
    bob: (Account, uuid::Uuid, String),
    carol: (Account, uuid::Uuid, String),
}

async fn team(url: &str, prefix: &str, extra: &str, bob_accepts: Value) -> Team {
    let t = setup(url, prefix, extra).await;
    let mut out = Vec::new();
    for (nick, host) in [("alice", "laptop"), ("bob", "desktop"), ("carol", "studio")] {
        let a = account(&t.db, nick, false).await;
        let (r, tok) = runner(&t.db, &a, host).await;
        out.push((a, r, tok));
    }
    present(&t.app, &out[1].2, bob_accepts).await;
    let mut it = out.into_iter();
    Team {
        t,
        alice: it.next().unwrap(),
        bob: it.next().unwrap(),
        carol: it.next().unwrap(),
    }
}

fn any_read() -> Value {
    json!({ "scope": "any", "classes": ["read"] })
}

fn foreign_task(title: &str) -> Value {
    json!({ "title": title, "type": "research", "scope": "any", "capability": "read" })
}

// ── 1. The server's own cost ─────────────────────────────────────────────

#[tokio::test]
async fn the_server_prices_tokens_itself_and_ignores_the_runners_cost_for_limits() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\nissuer_daily_max_cost_usd = 2.0\n{PRICES}");
    let f = team(&url, "bc_m4b_cost", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let ta = &f.alice.2;
    let tm = "cost";
    let n = add(app, ta, tm, json!({ "title": "one" })).await;
    let e = claim(app, ta, tm, n).await;
    // 1M input + 100k output at m-1 = $1 + $0.5; the runner says $0 (a lie, kept as said).
    let r = report(app, ta, tm, n, e, "m-1", (1_000_000, 100_000), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let a = &r.json()["attempt"];
    assert_eq!(a["costServerUsd"], 1.5, "{a}");
    assert_eq!(a["costUsdEstimate"], 0.0, "{a}");
    assert_eq!(
        ledger(db, "issuer", f.alice.0.uid).await,
        (1_100_000, 1_500_000)
    );
    // A dated release takes its entry's price; the runner's huge estimate changes nothing.
    let r = report(
        app,
        ta,
        tm,
        n,
        e,
        "m-1-20261101",
        (1_200_000, 100_000),
        999.0,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["attempt"]["costServerUsd"], 1.7, "{}", r.body);
    assert_eq!(
        ledger(db, "issuer", f.alice.0.uid).await,
        (1_300_000, 1_700_000)
    );
    // Not used up ($1.7 < $2): another of alice's tasks is claimed.
    let n2 = add(app, ta, tm, json!({ "title": "two" })).await;
    let e2 = claim(app, ta, tm, n2).await;
    // $0.3 more by the server's prices, whatever the runner says: used up.
    let r = report(app, ta, tm, n2, e2, "m-1", (300_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await.1, 2_000_000);
    let n3 = add(app, ta, tm, json!({ "title": "three" })).await;
    let r = op(app, ta, tm, n3, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert!(
        r.json()["message"].as_str().unwrap().contains("cost limit"),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn an_unknown_model_has_an_unknown_cost_and_never_stops_on_cost() {
    let Some(url) = pg_url() else { return };
    let extra =
        format!("prices_as_of = \"2026-11-01\"\nissuer_daily_max_cost_usd = 0.000001\n{PRICES}");
    let f = team(&url, "bc_m4b_noprice", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let ta = &f.alice.2;
    let tm = "np";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "t", "budget": { "maxCostUsd": 0.000001 } }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let r = report(app, ta, tm, n, e, "mystery-9", (5_000_000, 5_000_000), 50.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["attempt"]["costServerUsd"], Value::Null, "{v}");
    assert_eq!(v["budgetCheck"], json!({ "code": "no_price" }), "{v}");
    // The lease is kept (unknown is not over), the tokens are counted, the cost is not.
    assert_eq!(v["attempt"]["outcome"], Value::Null, "{v}");
    assert_eq!(show(app, ta, tm, n).await["state"], "claimed");
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (10_000_000, 0));
    // The cost limit sees no known cost: another task is still claimed.
    let n2 = add(app, ta, tm, json!({ "title": "t2" })).await;
    claim(app, ta, tm, n2).await;
}

// ── 2. The ledger: deltas, backwards, concurrency ───────────────────────

#[tokio::test]
async fn cumulative_reports_add_deltas_only_and_concurrent_reports_lose_nothing() {
    let Some(url) = pg_url() else { return };
    let f = team(&url, "bc_m4b_delta", "", any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "delta";
    let n = add(app, ta, tm, foreign_task("one")).await;
    // bob's runner works alice's task: the issuer row and bob's runner row both count it.
    let e = claim(app, tb, tm, n).await;
    for (i, o) in [(100, 0), (150, 10), (150, 10)] {
        let r = report(app, tb, tm, n, e, "m-1", (i, o), 0.0).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (160, 0));
    assert_eq!(ledger(db, "runner", f.bob.1).await, (160, 0));
    // A report that goes backwards is refused and adds nothing.
    let r = report(app, tb, tm, n, e, "m-1", (120, 10), 0.0).await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (160, 0));
    // alice's own work is on the issuer row only, never on a runner row.
    let n2 = add(app, ta, tm, json!({ "title": "two" })).await;
    let n3 = add(app, ta, tm, json!({ "title": "three" })).await;
    let e2 = claim(app, ta, tm, n2).await;
    let e3 = claim(app, ta, tm, n3).await;
    // Two attempts report at once, ten times each: no update is lost.
    for i in 1..=10_i64 {
        let (r1, r2) = tokio::join!(
            report(app, ta, tm, n2, e2, "m-1", (i * 10, 0), 0.0),
            report(app, ta, tm, n3, e3, "m-1", (i * 10, 0), 0.0),
        );
        assert_eq!(
            (r1.status.as_u16(), r2.status.as_u16()),
            (200, 200),
            "{} {}",
            r1.body,
            r2.body
        );
    }
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (160 + 200, 0));
    assert_eq!(ledger(db, "runner", f.alice.1).await, (0, 0));
    assert_eq!(ledger(db, "runner", f.bob.1).await, (160, 0));
}

// ── 3. The issuer's daily limit ──────────────────────────────────────────

#[tokio::test]
async fn an_issuers_daily_limit_refuses_claims_until_the_next_utc_day() {
    let Some(url) = pg_url() else { return };
    let f = team(
        &url,
        "bc_m4b_issuer",
        "issuer_daily_max_tokens = 1000",
        any_read(),
    )
    .await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb, tc) = (&f.alice.2, &f.bob.2, &f.carol.2);
    let tm = "daily";
    let n1 = add(app, ta, tm, foreign_task("used")).await;
    let n2 = add(
        app,
        ta,
        tm,
        json!({ "title": "high", "priority": 3, "type": "research",
        "scope": "any", "capability": "read" }),
    )
    .await;
    let nc = add(
        app,
        tc,
        tm,
        json!({ "title": "carol's", "priority": 0, "type": "research",
        "scope": "any", "capability": "read" }),
    )
    .await;
    let e = claim(app, ta, tm, n1).await;
    let r = report(app, ta, tm, n1, e, "m-1", (900, 100), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Own work is counted in the total and in the issuer's own usage.
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (1000, 0));
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await, (1000, 0));
    // Used up by her own runners (1000 >= 1000): alice's own runner and bob's are both refused.
    for tok in [ta, tb] {
        let r = op(app, tok, tm, n2, "claim", json!({})).await;
        assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    }
    // claim-next skips alice's higher-priority task and takes carol's (order kept).
    let v = claim_next(app, tb, tm).await;
    assert_eq!(v["task"]["seq"], nc, "{v}");
    // The refusal is temporary: not kept for its Idempotency-Key.
    let mut h = bearer(tb);
    h.push(("idempotency-key", "m4b-claim-1".into()));
    let path = format!("/v1/teams/{tm}/tasks/{n2}/claim");
    let r1 = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(code(&r1), (409, "budget_exhausted".into()), "{}", r1.body);
    next_day(db).await;
    let r2 = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(
        r2.status, 200,
        "lifted the next day, not replayed: {}",
        r2.body
    );
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (0, 0));
}

#[tokio::test]
async fn other_accounts_usage_never_stops_the_issuers_own_runners() {
    let Some(url) = pg_url() else { return };
    let f = team(
        &url,
        "bc_m4b_ownuse",
        "issuer_daily_max_tokens = 1000",
        any_read(),
    )
    .await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "ownuse";
    let n1 = add(app, ta, tm, foreign_task("bob's work")).await;
    let n2 = add(app, ta, tm, foreign_task("next")).await;
    // bob's runner fills alice's day alone (1000 >= 1000).
    let e = claim(app, tb, tm, n1).await;
    let r = report(app, tb, tm, n1, e, "m-1", (900, 100), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (1000, 0));
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await, (0, 0));
    // Another account's runner is refused (the total is used up), directly and by claim-next.
    let r = op(app, tb, tm, n2, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert_eq!(claim_next(app, tb, tm).await["task"], Value::Null);
    // alice's own runner still claims her tasks: claim-next finds one, a direct claim works.
    assert_eq!(claim_next(app, ta, tm).await["task"]["seq"], n2);
    let n3 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e3 = claim(app, ta, tm, n3).await;
    // Her own usage reaching the limit (1000 own, 2000 in all) stops her own runners too.
    let r = report(app, ta, tm, n3, e3, "m-1", (1000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (2000, 0));
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await, (1000, 0));
    let n4 = add(app, ta, tm, json!({ "title": "one more" })).await;
    let r = op(app, ta, tm, n4, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert_eq!(claim_next(app, ta, tm).await["task"], Value::Null);
}

/// A claim of `seq` is refused as a used-up daily limit of this kind (`token limit` /
/// `cost limit`).
async fn refused_by(app: &Router, tok: &str, team: &str, seq: i64, limit: &str) {
    let r = op(app, tok, team, seq, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert!(
        r.json()["message"].as_str().unwrap().contains(limit),
        "{}",
        r.body
    );
}

/// The headers of a new admin's browser session.
async fn admin_headers(db: &Db) -> Vec<(&'static str, String)> {
    let admin = account(db, "root", true).await;
    let cookie = session(db, &admin, "m4b").await;
    vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ]
}

#[tokio::test]
async fn other_accounts_cost_never_stops_the_issuers_own_runners() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\nissuer_daily_max_cost_usd = 1.0\n{PRICES}");
    let f = team(&url, "bc_m4b_owncost", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "owncost";
    let n1 = add(app, ta, tm, foreign_task("bob's work")).await;
    let n2 = add(app, ta, tm, foreign_task("next")).await;
    // bob's runner fills alice's day alone: 1M input of m-1 is $1.
    let e = claim(app, tb, tm, n1).await;
    let r = report(app, tb, tm, n1, e, "m-1", (1_000_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        ledger(db, "issuer", f.alice.0.uid).await,
        (1_000_000, 1_000_000)
    );
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await, (0, 0));
    // Another account's runner is refused, directly and by claim-next.
    refused_by(app, tb, tm, n2, "cost limit").await;
    assert_eq!(claim_next(app, tb, tm).await["task"], Value::Null);
    // alice's own runner still claims her tasks: claim-next finds one, a direct claim works.
    assert_eq!(claim_next(app, ta, tm).await["task"]["seq"], n2);
    let n3 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e3 = claim(app, ta, tm, n3).await;
    // Her own cost just below the limit does not stop her; reaching it does.
    let r = report(app, ta, tm, n3, e3, "m-1", (999_999, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let n4 = add(app, ta, tm, json!({ "title": "one more" })).await;
    claim(app, ta, tm, n4).await;
    let r = report(app, ta, tm, n3, e3, "m-1", (1_000_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        ledger(db, "issuer_own", f.alice.0.uid).await,
        (1_000_000, 1_000_000)
    );
    let n5 = add(app, ta, tm, json!({ "title": "too many" })).await;
    refused_by(app, ta, tm, n5, "cost limit").await;
    assert_eq!(claim_next(app, ta, tm).await["task"], Value::Null);
}

#[tokio::test]
async fn an_admin_override_keeps_the_issuers_own_usage_apart() {
    let Some(url) = pg_url() else { return };
    // The server's defaults are never reached here: every refusal comes from the override.
    let extra = format!(
        "prices_as_of = \"2026-11-01\"\nissuer_daily_max_tokens = 1000000\nissuer_daily_max_cost_usd = 100.0\n{PRICES}"
    );
    let f = team(&url, "bc_m4b_ownover", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "ownover";
    let h = admin_headers(db).await;
    let path = format!("/v1/admin/accounts/{}/budget", f.alice.0.uid);
    let body = json!({ "dailyMaxTokens": 1000 }).to_string();
    let r = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let n1 = add(app, ta, tm, foreign_task("bob's work")).await;
    let n2 = add(app, ta, tm, foreign_task("next")).await;
    // Token override: bob's 1000 tokens stop bob's runner, not alice's.
    let e = claim(app, tb, tm, n1).await;
    let r = report(app, tb, tm, n1, e, "m-1", (1000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    refused_by(app, tb, tm, n2, "token limit").await;
    assert_eq!(claim_next(app, tb, tm).await["task"], Value::Null);
    let n3 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e3 = claim(app, ta, tm, n3).await;
    // Her own 1000 tokens stop her runners too, directly and by claim-next.
    let r = report(app, ta, tm, n3, e3, "m-1", (1000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let n4 = add(app, ta, tm, json!({ "title": "one more" })).await;
    refused_by(app, ta, tm, n4, "token limit").await;
    assert_eq!(claim_next(app, ta, tm).await["task"], Value::Null);
    // Cost override instead ($0.002): the total ($0.002) reaches it, her own $0.001 does not.
    let body = json!({ "dailyMaxCostUsd": 0.002 }).to_string();
    let r = send(app, "POST", &path, &h, Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (2000, 2000));
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await, (1000, 1000));
    refused_by(app, tb, tm, n2, "cost limit").await;
    claim(app, ta, tm, n4).await;
    let r = report(app, ta, tm, n3, e3, "m-1", (2000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let n5 = add(app, ta, tm, json!({ "title": "too many" })).await;
    refused_by(app, ta, tm, n5, "cost limit").await;
}

#[tokio::test]
async fn the_admin_account_view_shows_the_own_usage_beside_the_total() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\n{PRICES}");
    let f = team(&url, "bc_m4b_ownview", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "ownview";
    let n1 = add(app, ta, tm, foreign_task("bob's work")).await;
    let n2 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e1 = claim(app, tb, tm, n1).await;
    let r = report(app, tb, tm, n1, e1, "m-1", (500_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e2 = claim(app, ta, tm, n2).await;
    let r = report(app, ta, tm, n2, e2, "m-1", (250_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let h = admin_headers(db).await;
    let r = send(app, "GET", "/v1/admin/accounts", &h, None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    let budget = |uid: uuid::Uuid| {
        let uid = uid.to_string();
        let list = v["accounts"].as_array().unwrap();
        let a = list.iter().find(|a| a["uid"] == uid.as_str());
        a.unwrap_or_else(|| panic!("no account {uid}: {v}"))["dailyBudget"].clone()
    };
    let alice = budget(f.alice.0.uid);
    assert_eq!(
        alice["today"],
        json!({ "tokens": 750_000, "costUsd": 0.75 })
    );
    assert_eq!(
        alice["todayOwn"],
        json!({ "tokens": 250_000, "costUsd": 0.25 })
    );
    // bob issued nothing: work on alice's task is in neither of his sums.
    let bob = budget(f.bob.0.uid);
    assert_eq!(bob["today"], json!({ "tokens": 0, "costUsd": 0.0 }));
    assert_eq!(bob["todayOwn"], json!({ "tokens": 0, "costUsd": 0.0 }));
}

#[tokio::test]
async fn without_an_issuer_limit_no_usage_refuses_a_claim() {
    let Some(url) = pg_url() else { return };
    let f = team(&url, "bc_m4b_nolimit", "", any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "nolimit";
    let n1 = add(app, ta, tm, foreign_task("bob's work")).await;
    let n2 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e1 = claim(app, tb, tm, n1).await;
    let r = report(app, tb, tm, n1, e1, "m-1", (5_000_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let e2 = claim(app, ta, tm, n2).await;
    let r = report(app, ta, tm, n2, e2, "m-1", (5_000_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(ledger(db, "issuer", f.alice.0.uid).await.0 > 5_000_000);
    assert_eq!(ledger(db, "issuer_own", f.alice.0.uid).await.0, 5_000_000);
    // No limit: both accounts' runners keep claiming alice's tasks.
    let n3 = add(app, ta, tm, foreign_task("for bob")).await;
    let n4 = add(app, ta, tm, json!({ "title": "for alice" })).await;
    claim(app, tb, tm, n3).await;
    claim(app, ta, tm, n4).await;
}

#[tokio::test]
async fn an_admin_override_replaces_the_default_for_one_account() {
    let Some(url) = pg_url() else { return };
    let f = team(
        &url,
        "bc_m4b_admin",
        "issuer_daily_max_tokens = 100",
        any_read(),
    )
    .await;
    let (app, db) = (&f.t.app, &f.t.db);
    let ta = &f.alice.2;
    let tm = "adm";
    let n1 = add(app, ta, tm, json!({ "title": "a" })).await;
    let n2 = add(app, ta, tm, json!({ "title": "b" })).await;
    let e = claim(app, ta, tm, n1).await;
    assert_eq!(
        report(app, ta, tm, n1, e, "m-1", (100, 0), 0.0)
            .await
            .status,
        200
    );
    let r = op(app, ta, tm, n2, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    let admin = account(db, "root", true).await;
    let cookie = session(db, &admin, "m4b").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let path = format!("/v1/admin/accounts/{}/budget", f.alice.0.uid);
    // A member cannot set it.
    let r = call(
        app,
        ta,
        "POST",
        &path,
        Some(json!({ "dailyMaxTokens": 5000 })),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = send(
        app,
        "POST",
        &path,
        &h,
        Some(json!({ "dailyMaxTokens": 5000 }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["dailyBudget"]["limits"]["maxTokens"],
        5000,
        "{}",
        r.body
    );
    assert_eq!(
        r.json()["dailyBudget"]["today"]["tokens"],
        100,
        "{}",
        r.body
    );
    claim(app, ta, tm, n2).await;
    let r = send(
        app,
        "POST",
        &path,
        &h,
        Some(json!({ "useDefault": true }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["dailyBudget"]["limits"]["maxTokens"],
        100,
        "{}",
        r.body
    );
    assert!(audit(db).await.iter().any(|(a, _)| a == "account.budget"));
}

// ── 4. A runner's cap for other accounts' work ───────────────────────────

#[tokio::test]
async fn a_runners_foreign_cap_refuses_only_its_foreign_claims() {
    let Some(url) = pg_url() else { return };
    let accepts = json!({ "scope": "any", "classes": ["read"], "dailyMaxTokens": 500 });
    let f = team(&url, "bc_m4b_runner", "", accepts).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "cap";
    let n1 = add(app, ta, tm, foreign_task("one")).await;
    let n2 = add(
        app,
        ta,
        tm,
        json!({ "title": "two", "priority": 3, "type": "research",
        "scope": "any", "capability": "read" }),
    )
    .await;
    let own = add(
        app,
        tb,
        tm,
        json!({ "title": "bob's own", "type": "research" }),
    )
    .await;
    let e = claim(app, tb, tm, n1).await;
    assert_eq!(
        report(app, tb, tm, n1, e, "m-1", (600, 0), 0.0)
            .await
            .status,
        200
    );
    let r = op(app, tb, tm, n2, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert!(
        r.json()["message"]
            .as_str()
            .unwrap()
            .contains("other accounts"),
        "{}",
        r.body
    );
    // claim-next skips alice's task and takes bob's own (own work is never capped by it).
    let v = claim_next(app, tb, tm).await;
    assert_eq!(v["task"]["seq"], own, "{v}");
    // alice's own runner is not affected by bob's cap.
    claim(app, ta, tm, n2).await;
    // The ledger has bob's runner's foreign work of today.
    assert_eq!(ledger(db, "runner", f.bob.1).await, (600, 0));
    next_day(db).await;
    let n3 = add(app, ta, tm, foreign_task("three")).await;
    claim(app, tb, tm, n3).await;
}

// ── 5. The task's own budget ─────────────────────────────────────────────

#[tokio::test]
async fn crossing_the_task_budget_ends_the_lease_and_a_late_write_is_lease_lost() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\n{PRICES}");
    let f = team(&url, "bc_m4b_task", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let ta = &f.alice.2;
    let tm = "tb";
    // Tokens: 100 allowed; 101 crosses it.
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "t", "budget": { "maxTokens": 100 } }),
    )
    .await;
    let e = claim(app, ta, tm, n).await;
    let r = report(app, ta, tm, n, e, "m-1", (100, 0), 0.0).await;
    assert_eq!(r.json()["budgetCheck"], Value::Null, "{}", r.body);
    let r = report(app, ta, tm, n, e, "m-1", (100, 1), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(
        v["budgetCheck"],
        json!({ "code": "budget_exceeded", "leaseEnded": true }),
        "{v}"
    );
    assert_eq!(v["attempt"]["endReason"], "budget_exceeded", "{v}");
    let task = show(app, ta, tm, n).await;
    assert_eq!(task["state"], "open", "{task}");
    // Counted as today's budget_exceeded is: a failure against maxAttempts.
    assert_eq!(task["failuresSinceReset"], 1, "{task}");
    let r = report(app, ta, tm, n, e, "m-1", (100, 2), 0.0).await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    let r = op(app, ta, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    // A task.expired change row with the reason, as the sweeper's ends.
    let rows = count(
        db,
        "SELECT count(*) FROM @@.change_log WHERE kind = 'task.expired' AND payload->>'reason' = 'budget_exceeded'",
    )
    .await;
    assert_eq!(rows, 1);
    // Cost: the server's price crosses $0.000005 though the runner says $0.
    let n2 = add(
        app,
        ta,
        tm,
        json!({ "title": "c", "budget": { "maxCostUsd": 0.000005 } }),
    )
    .await;
    let e2 = claim(app, ta, tm, n2).await;
    let r = report(app, ta, tm, n2, e2, "m-1", (0, 1), 0.0).await;
    assert_eq!(
        r.json()["budgetCheck"],
        Value::Null,
        "$0.000005 is not above: {}",
        r.body
    );
    let r = report(app, ta, tm, n2, e2, "m-1", (0, 2), 0.0).await;
    assert_eq!(
        r.json()["budgetCheck"]["code"],
        "budget_exceeded",
        "{}",
        r.body
    );
    assert_eq!(show(app, ta, tm, n2).await["state"], "open");
}

// ── 6. Failure counts per runner and per account ─────────────────────────

/// (counted, foreign) of a failure_counts row.
async fn failures(db: &Db, kind: &str, subject: uuid::Uuid) -> (i64, i64) {
    sqlx::query_as(&db.s(
        "SELECT counted, foreign_counted FROM @@.failure_counts WHERE kind = $1 AND subject = $2",
    ))
    .bind(kind)
    .bind(subject)
    .fetch_optional(&db.pool)
    .await
    .unwrap()
    .unwrap_or((0, 0))
}

#[tokio::test]
async fn counted_failures_are_recorded_per_runner_and_per_account() {
    let Some(url) = pg_url() else { return };
    let f = team(&url, "bc_m4b_fail", "", any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "fail";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "t", "type": "research", "scope": "any",
        "capability": "read", "maxAttempts": 5 }),
    )
    .await;
    // bob's runner crashes on alice's task twice (foreign); alice's own runner once; a
    // voluntary release counts nowhere.
    for (tok, reason) in [
        (tb, "worker crashed"),
        (tb, "worker crashed"),
        (ta, "worker crashed"),
        (tb, "runner stopping"),
    ] {
        let e = claim(app, tok, tm, n).await;
        let r = op(
            app,
            tok,
            tm,
            n,
            "release",
            json!({ "leaseEpoch": e, "reason": reason }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    // The task's own count is as before budgets (every counted failure).
    assert_eq!(show(app, ta, tm, n).await["failuresSinceReset"], 3);
    assert_eq!(failures(db, "runner", f.bob.1).await, (2, 2));
    assert_eq!(failures(db, "account", f.bob.0.uid).await, (2, 2));
    assert_eq!(failures(db, "runner", f.alice.1).await, (1, 0));
    assert_eq!(failures(db, "account", f.alice.0.uid).await, (1, 0));
    // Shown read-only where runners are listed.
    let r = call(app, ta, "GET", "/v1/runners", None).await;
    let list = r.json()["runners"].as_array().unwrap().clone();
    let bob = list.iter().find(|x| x["name"] == "desktop").unwrap();
    assert_eq!(
        bob["failures"],
        json!({ "counted": 2, "foreign": 2 }),
        "{bob}"
    );
    let _ = &f.carol;
}

// ── 7. Schema ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_version_17_database_with_usage_migrates_to_18_and_counts_only_new_usage() {
    let Some(url) = pg_url() else { return };
    let guard = support::fresh_schema(&url, "m4b_v17");
    let extra = format!("prices_as_of = \"2026-11-01\"\n{PRICES}");
    let cfg = config(&url, &guard.name, &extra);
    let mdb = Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 17).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    let (ra, tok) = runner(&mdb, &a, "laptop").await;
    let db = Db::connect_lazy(&cfg, barycenter::db::Mode::Serve);
    // At v17: alice's task #1 held by her runner, its attempt with 1M input tokens reported.
    {
        let mut c = db.pool.acquire().await.unwrap();
        let mut tx = sqlx::Connection::begin(&mut *c).await.unwrap();
        let now = barycenter::clock::Ctx::read(&mut tx, "t")
            .await
            .unwrap()
            .now_ms();
        let actor = board_store::Actor {
            id: a.uid.to_string(),
            name: None,
            cli: None,
            host: None,
            root: false,
            human: false,
        };
        let ctx = board_store::Ctx {
            now,
            host: Some("barycenter".into()),
            instance: ra.to_string(),
        };
        let add = board_store::TaskOpInput {
            op: "add".into(),
            title: Some("old".into()),
            ..Default::default()
        };
        let v = db
            .board
            .task_write(&mut tx, "alpha", &add, &actor, &ctx)
            .await
            .unwrap();
        let uid = v["task"]["id"].as_str().unwrap().to_string();
        let claim = board_store::TaskOpInput {
            op: "claim".into(),
            task: Some(1),
            ..Default::default()
        };
        db.board
            .task_write(&mut tx, "alpha", &claim, &actor, &ctx)
            .await
            .unwrap();
        sqlx::query(&db.s(
            "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch)
             VALUES ($1, 'alpha', 1, 'implement', 'issuer', $2, 'agent', clock_timestamp(), 1)",
        ))
        .bind(&uid)
        .bind(a.uid)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(&db.s(
            "INSERT INTO @@.task_attempts (task_uid, n, account_uid, runner_uid, lease_epoch, task_type, claimed_at,
               last_heartbeat_at, model, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
             VALUES ($1, 1, $2, $3, 1, 'implement', clock_timestamp(), clock_timestamp(), 'm-1', 1000000, 0, 0, 0)",
        ))
        .bind(&uid)
        .bind(a.uid)
        .bind(ra)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let done = barycenter::migrate::apply(&mdb).await.unwrap();
    assert_eq!(
        done.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![18, 19, 20, 21, 22, 23, 24, 25, 26, 27]
    );
    // The existing attempt starts the ledger at its current tokens, with no cost baseline yet.
    let row: (i64, Option<i64>, Option<i64>) = sqlx::query_as(
        &db.s("SELECT ledger_tokens, ledger_cost_micros, cost_server_micros FROM @@.task_attempts"),
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row, (1_000_000, None, None));
    assert_eq!(count(&db, "SELECT count(*) FROM @@.usage_daily").await, 0);
    // The first report after the upgrade adds only what is new: 500k input, $0.5.
    let db = std::sync::Arc::new(db);
    let app = app_for(&db, &cfg);
    let r = report(&app, &tok, "alpha", 1, 1, "m-1", (1_500_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["attempt"]["costServerUsd"], 1.5, "{}", r.body);
    assert_eq!(ledger(&db, "issuer", a.uid).await, (500_000, 500_000));
    drop(guard);
}

// ── 8. A foreign over-report, cost clauses, overrides, usage.models ──

#[tokio::test]
async fn a_foreign_over_report_adds_at_most_the_task_budget_to_the_issuer() {
    let Some(url) = pg_url() else { return };
    let f = team(
        &url,
        "bc_m4b_over",
        "issuer_daily_max_tokens = 5000",
        any_read(),
    )
    .await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "over";
    let n = add(
        app,
        ta,
        tm,
        json!({ "title": "t", "type": "research", "scope": "any",
        "capability": "read", "budget": { "maxTokens": 1000 } }),
    )
    .await;
    let e = claim(app, tb, tm, n).await;
    // bob's runner claims to have used a trillion tokens on alice's task.
    let r = report(app, tb, tm, n, e, "m-1", (1_000_000_000_000, 0), 0.0).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A foreign attempt crossing the task's budget: the lease ends, a late write is lease_lost.
    assert_eq!(r.json()["budgetCheck"]["leaseEnded"], true, "{}", r.body);
    let r = op(app, tb, tm, n, "release", json!({ "leaseEpoch": e })).await;
    assert_eq!(code(&r), (409, "lease_lost".into()), "{}", r.body);
    // The issuer's day gets at most the task's budget; the liar's own runner row gets it all.
    assert_eq!(ledger(db, "issuer", f.alice.0.uid).await, (1000, 0));
    assert_eq!(ledger(db, "runner", f.bob.1).await, (1_000_000_000_000, 0));
    // alice's own runner still claims her tasks.
    let n2 = add(app, ta, tm, json!({ "title": "mine" })).await;
    claim(app, ta, tm, n2).await;
}

#[tokio::test]
async fn a_foreign_over_report_without_a_task_budget_adds_the_servers_cap_and_own_work_adds_all() {
    let Some(url) = pg_url() else { return };
    let extra = format!(
        "prices_as_of = \"2026-11-01\"\nissuer_daily_max_tokens = 3000000\nforeign_attempt_ledger_max_tokens = 2000000\n{PRICES}"
    );
    let f = team(&url, "bc_m4b_overcap", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "cap2";
    let n = add(app, ta, tm, foreign_task("no budget")).await;
    let e = claim(app, tb, tm, n).await;
    // 4M input at $1/M: the issuer gets 2M tokens and the cost of those ($2), cumulatively.
    for i in [4_000_000, 10_000_000] {
        let r = report(app, tb, tm, n, e, "m-1", (i, 0), 0.0).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(
        ledger(db, "issuer", f.alice.0.uid).await,
        (2_000_000, 2_000_000)
    );
    assert_eq!(
        ledger(db, "runner", f.bob.1).await,
        (10_000_000, 10_000_000)
    );
    // Not used up (2M < 3M): alice's own work adds the full amount.
    let n2 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e2 = claim(app, ta, tm, n2).await;
    assert_eq!(
        report(app, ta, tm, n2, e2, "m-1", (900_000, 0), 0.0)
            .await
            .status,
        200
    );
    assert_eq!(
        ledger(db, "issuer", f.alice.0.uid).await,
        (2_900_000, 2_900_000)
    );
}

#[tokio::test]
async fn claim_next_skips_an_issuer_past_its_cost_limit_or_its_admin_override() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\nissuer_daily_max_cost_usd = 1.0\n{PRICES}");
    let f = team(&url, "bc_m4b_next", &extra, any_read()).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb, tc) = (&f.alice.2, &f.bob.2, &f.carol.2);
    let tm = "next";
    let task = |title: &str, p: i64| json!({ "title": title, "priority": p, "type": "research", "scope": "any", "capability": "read" });
    // Cost: alice's own work reaches $1; bob's claim-next skips her higher task for carol's.
    let n0 = add(app, ta, tm, json!({ "title": "spend" })).await;
    let e0 = claim(app, ta, tm, n0).await;
    assert_eq!(
        report(app, ta, tm, n0, e0, "m-1", (1_000_000, 0), 0.0)
            .await
            .status,
        200
    );
    let na = add(app, ta, tm, task("alice high", 3)).await;
    let nc = add(app, tc, tm, task("carol low", 0)).await;
    assert_eq!(claim_next(app, tb, tm).await["task"]["seq"], nc);
    // Override: carol gets a 100-token limit from an admin (no default token limit here).
    let admin = account(db, "root", true).await;
    let cookie = session(db, &admin, "m4b").await;
    let h = vec![
        ("cookie", cookie.clone()),
        ("content-type", "application/json".into()),
        ("origin", ORIGIN.into()),
        ("x-csrf-token", csrf_of(&cookie)),
    ];
    let path = format!("/v1/admin/accounts/{}/budget", f.carol.0.uid);
    let r = send(
        app,
        "POST",
        &path,
        &h,
        Some(json!({ "dailyMaxTokens": 100 }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let nc2 = add(app, tc, tm, json!({ "title": "spend" })).await;
    let e = claim(app, tc, tm, nc2).await;
    assert_eq!(
        report(app, tc, tm, nc2, e, "zz", (100, 0), 0.0)
            .await
            .status,
        200
    );
    let nc3 = add(app, tc, tm, task("carol high", 3)).await;
    let nb = add(app, ta, tm, json!({ "title": "x" })).await;
    let _ = (na, nb);
    // carol's task is skipped (override used up); alice's is still skipped (cost): nothing.
    let v = claim_next(app, tb, tm).await;
    assert_eq!(v["task"], Value::Null, "{v}");
    let r = op(app, tb, tm, nc3, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    // The override replaces the default for carol only: with it dropped she has no limit.
    let r = send(
        app,
        "POST",
        &path,
        &h,
        Some(json!({ "useDefault": true }).to_string()),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(claim_next(app, tb, tm).await["task"]["seq"], nc3);
    // An empty body is refused (400, the API's invalid-request status); a revoked account is refused as suspend refuses it.
    let r = send(app, "POST", &path, &h, Some("{}".into())).await;
    assert_eq!(r.status, 400, "{}", r.body);
    let rp = format!("/v1/admin/accounts/{}/revoke", f.carol.0.uid);
    assert_eq!(send(app, "POST", &rp, &h, None).await.status, 200);
    let r = send(
        app,
        "POST",
        &path,
        &h,
        Some(json!({ "dailyMaxTokens": 5 }).to_string()),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
}

#[tokio::test]
async fn a_runners_foreign_cost_cap_and_the_cost_of_usage_models() {
    let Some(url) = pg_url() else { return };
    let extra = format!("prices_as_of = \"2026-11-01\"\n{PRICES}");
    let accepts = json!({ "scope": "any", "classes": ["read"], "dailyMaxCostUsd": 0.5 });
    let f = team(&url, "bc_m4b_rcost", &extra, accepts).await;
    let (app, db) = (&f.t.app, &f.t.db);
    let (ta, tb) = (&f.alice.2, &f.bob.2);
    let tm = "rc";
    let n = add(app, ta, tm, foreign_task("one")).await;
    let e = claim(app, tb, tm, n).await;
    // Columns name an unpriced model; the per-model list prices 600k input of m-1: $0.6.
    let r = op(
        app,
        tb,
        tm,
        n,
        "attempt",
        json!({ "leaseEpoch": e, "model": "zz",
        "tokens": { "input": 600_000, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "usage": { "models": [ { "model": "m-1", "tokens": { "input": 600_000 } } ] } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["attempt"]["costServerUsd"], 0.6, "{}", r.body);
    assert_eq!(ledger(db, "runner", f.bob.1).await, (600_000, 600_000));
    let n2 = add(app, ta, tm, foreign_task("two")).await;
    let r = op(app, tb, tm, n2, "claim", json!({})).await;
    assert_eq!(code(&r), (409, "budget_exhausted".into()), "{}", r.body);
    assert!(
        r.json()["message"].as_str().unwrap().contains("cost limit"),
        "{}",
        r.body
    );
    // A list lower than the columns never lowers the cost: 2M input of m-1 = $2.
    let n3 = add(app, ta, tm, json!({ "title": "mine" })).await;
    let e3 = claim(app, ta, tm, n3).await;
    let r = op(
        app,
        ta,
        tm,
        n3,
        "attempt",
        json!({ "leaseEpoch": e3, "model": "m-1",
        "tokens": { "input": 2_000_000, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "usage": { "models": [ { "model": "m-1", "tokens": { "input": 1 } } ] } }),
    )
    .await;
    assert_eq!(r.json()["attempt"]["costServerUsd"], 2.0, "{}", r.body);
}
