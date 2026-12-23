//! Stage M2a against a real PostgreSQL: runner presence (`PUT /v1/runner/presence`,
//! `GET /v1/runners`) and the product and repository a task names.
//! Skipped without `BBARIT_TEST_PG_URL` (a failure with `BBARIT_TEST_PG_REQUIRED=1`).

mod support;

use axum::Router;
use barycenter::runners::{PRESENCE_BURST, PRESENCE_STALE_SECS};
use serde_json::{json, Value};
use support::*;

fn bearer(tok: &str) -> Vec<(&'static str, String)> {
    vec![
        ("authorization", format!("Bearer {tok}")),
        ("content-type", "application/json".into()),
    ]
}

async fn call(app: &Router, tok: &str, method: &str, path: &str, body: Option<Value>) -> Res {
    send(app, method, path, &bearer(tok), body.map(|b| b.to_string())).await
}

fn presence() -> Value {
    json!({
        "products": ["claude"],
        "types": ["implement", "test"],
        "repositories": ["https://git.example.com/org/repo.git", "cosmea"],
        "poolMin": 0,
        "poolMax": 2,
        "workersIdle": 0,
        "workersBusy": 0,
        "memoryTotal": 17179869184_i64,
        "memoryFree": 8589934592_i64,
        "limited": [],
        "clientVersion": "0.1.0",
    })
}

async fn put(app: &Router, tok: &str, body: Value) -> Res {
    call(app, tok, "PUT", "/v1/runner/presence", Some(body)).await
}

async fn presence_audits(db: &barycenter::db::Db) -> Vec<Value> {
    audit(db)
        .await
        .into_iter()
        .filter(|(a, _)| a == "runner.presence")
        .map(|(_, d)| d)
        .collect()
}

#[tokio::test]
async fn only_a_runner_token_reports_and_only_for_itself() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_own", "").await;
    let a = account(&t.db, "alice", false).await;
    let b = account(&t.db, "bob", false).await;
    let (ra, tok_a) = runner(&t.db, &a, "laptop").await;
    let (rb, _tok_b) = runner(&t.db, &b, "box").await;

    // No credentials: 401. A browser session: 403 (not a runner), nothing written.
    let r = send(
        &t.app,
        "PUT",
        "/v1/runner/presence",
        &[("content-type", "application/json".into())],
        Some(presence().to_string()),
    )
    .await;
    assert_eq!(r.status, 401, "{}", r.body);
    let cookie = session(&t.db, &a, "test-browser").await;
    let r = send(
        &t.app,
        "PUT",
        "/v1/runner/presence",
        &[
            ("cookie", cookie.clone()),
            ("content-type", "application/json".into()),
            ("origin", ORIGIN.into()),
            ("x-csrf-token", csrf_of(&cookie)),
        ],
        Some(presence().to_string()),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(r.json()["error"], "forbidden", "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.runner_presence").await,
        0
    );

    // There is no field to name another runner: an unknown field is refused.
    let mut other = presence();
    other["runner"] = json!(rb.to_string());
    let r = put(&t.app, &tok_a, other).await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.runner_presence").await,
        0
    );

    // The token's own runner gets the row.
    let r = put(&t.app, &tok_a, presence()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["runner"], ra.to_string());
    assert_eq!(r.json()["servesChanged"], true);
    let owners: Vec<uuid::Uuid> =
        sqlx::query_scalar(&t.db.s("SELECT runner_uid FROM @@.runner_presence"))
            .fetch_all(&t.db.pool)
            .await
            .unwrap();
    assert_eq!(owners, vec![ra]);
}

#[tokio::test]
async fn reports_are_validated_and_a_refusal_writes_nothing() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_val", "").await;
    let a = account(&t.db, "alice", false).await;
    let cases: Vec<(&str, Value)> = vec![
        ("products", json!(["Claude Code"])),
        ("products", json!(vec!["p"; 9])),
        ("types", json!(["dance"])),
        ("types", json!(vec!["test"; 11])),
        (
            "repositories",
            json!(["https://user:hunter2@git.example.com/org/repo.git"]),
        ),
        (
            "repositories",
            json!(["https://git.example.com/org/repo.git?access_token=abc"]),
        ),
        ("repositories", json!(["two words"])),
        ("repositories", json!(["bidi\u{202e}name"])),
        ("repositories", json!(["r".repeat(513)])),
        ("repositories", json!(vec!["r"; 65])),
        ("poolMax", json!(65)),
        ("poolMin", json!(3)),
        ("workersBusy", json!(-1)),
        ("memoryFree", json!(17179869185_i64)),
        ("clientVersion", json!("1.0\nbeta")),
        ("clientVersion", json!("v".repeat(33))),
        ("limited", json!([{ "product": "claude", "forSecs": 0 }])),
        (
            "limited",
            json!([{ "product": "claude", "forSecs": 9999999 }]),
        ),
        (
            "limited",
            json!([{ "product": "claude", "until": "2030-01-01T00:00:00Z" }]),
        ),
    ];
    // A refused report still takes from the runner's bucket: a fresh runner every few cases.
    let mut tok = String::new();
    for (i, (field, value)) in cases.into_iter().enumerate() {
        if i % PRESENCE_BURST as usize == 0 {
            tok = runner(&t.db, &a, &format!("laptop-{i}")).await.1;
        }
        let mut b = presence();
        b[field] = value;
        let r = put(&t.app, &tok, b).await;
        assert_eq!(r.status, 422, "{field}: {}", r.body);
        assert_eq!(r.json()["error"], "invalid", "{field}: {}", r.body);
    }
    // Not JSON, an array, a missing required field.
    let tok = runner(&t.db, &a, "laptop-raw").await.1;
    for raw in ["nope", "[]", r#"{"products": []}"#] {
        let r = send(
            &t.app,
            "PUT",
            "/v1/runner/presence",
            &bearer(&tok),
            Some(raw.into()),
        )
        .await;
        assert_eq!(r.status, 422, "{raw}: {}", r.body);
    }
    assert_eq!(
        count(&t.db, "SELECT count(*) FROM @@.runner_presence").await,
        0
    );
    assert!(presence_audits(&t.db).await.is_empty());
}

#[tokio::test]
async fn presence_is_rate_limited_per_runner() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_rate", "").await;
    let a = account(&t.db, "alice", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    let (_, tok2) = runner(&t.db, &a, "desktop").await;
    for i in 0..PRESENCE_BURST {
        let r = put(&t.app, &tok, presence()).await;
        assert_eq!(r.status, 200, "report {i}: {}", r.body);
    }
    let r = put(&t.app, &tok, presence()).await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.json()["error"], "rate_limited");
    let m = r.json()["message"].as_str().unwrap().to_string();
    assert!(m.starts_with("too many presence reports"), "{m}");
    assert!(r.headers.contains_key("retry-after"));
    // Another runner of the same account has its own bucket; the board bucket is untouched.
    assert_eq!(put(&t.app, &tok2, presence()).await.status, 200);
    let r = call(&t.app, &tok, "GET", "/v1/teams", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn runners_are_listed_with_online_from_the_database_clock_and_no_token_material() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_list", "").await;
    let a = account(&t.db, "alice", false).await;
    let b = account(&t.db, "bob", false).await;
    let (ra, tok_a) = runner(&t.db, &a, "laptop").await;
    let (rb, tok_b) = runner(&t.db, &b, "box").await;
    let (_, tok_quiet) = runner(&t.db, &b, "never-reported").await;
    let mut limited = presence();
    limited["limited"] = json!([{ "product": "claude", "forSecs": 600 }]);
    assert_eq!(put(&t.app, &tok_a, limited).await.status, 200);
    assert_eq!(put(&t.app, &tok_b, presence()).await.status, 200);
    // bob's report is old now (as if the runner went quiet 91 s ago).
    sqlx::query(&t.db.s(&format!(
        "UPDATE @@.runner_presence SET last_seen_at = clock_timestamp() - interval '{} seconds' WHERE runner_uid = $1",
        PRESENCE_STALE_SECS + 1
    )))
    .bind(rb)
    .execute(&t.db.pool)
    .await
    .unwrap();

    // Any signed-in member sees them: another account's token, and a browser session.
    let cookie = session(&t.db, &b, "test-browser").await;
    for r in [
        call(&t.app, &tok_quiet, "GET", "/v1/runners", None).await,
        get(&t.app, "/v1/runners", Some(&cookie)).await,
    ] {
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        assert_eq!(v["staleAfterSecs"], PRESENCE_STALE_SECS);
        let list = v["runners"].as_array().unwrap();
        // The runner that never reported is not a runner yet.
        assert_eq!(list.len(), 2, "{}", r.body);
        let alice = &list[0];
        assert_eq!(alice["uid"], ra.to_string());
        assert_eq!(alice["name"], "laptop");
        assert_eq!(alice["owner"]["nickname"], "alice");
        assert_eq!(alice["online"], true);
        assert_eq!(alice["serves"]["products"], json!(["claude"]));
        assert_eq!(alice["serves"]["types"], json!(["implement", "test"]));
        assert_eq!(
            alice["serves"]["repositories"],
            json!(["cosmea", "https://git.example.com/org/repo.git"])
        );
        assert_eq!(
            alice["pool"],
            json!({ "min": 0, "max": 2, "idle": 0, "busy": 0 })
        );
        assert!(alice["limitedUntil"]["claude"].is_string(), "{}", r.body);
        let bob = &list[1];
        assert_eq!(bob["name"], "box");
        assert_eq!(bob["online"], false);
        // No token, token prefix, hash or email anywhere.
        for secret in [tok_a.as_str(), tok_b.as_str(), &tok_a[..15], "@example.com"] {
            assert!(!r.body.contains(secret), "{secret} in {}", r.body);
        }
        assert!(!r.body.to_lowercase().contains("token"), "{}", r.body);
    }
    // A revoked runner is not listed.
    sqlx::query(
        &t.db
            .s("UPDATE @@.runners SET revoked_at = clock_timestamp() WHERE uid = $1"),
    )
    .bind(rb)
    .execute(&t.db.pool)
    .await
    .unwrap();
    let r = call(&t.app, &tok_a, "GET", "/v1/runners", None).await;
    assert_eq!(r.json()["runners"].as_array().unwrap().len(), 1);
    // Without credentials: 401.
    assert_eq!(get(&t.app, "/v1/runners", None).await.status, 401);
}

#[tokio::test]
async fn heartbeats_write_no_audit_row_only_a_change_of_what_is_served_does() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_audit", "").await;
    let a = account(&t.db, "alice", false).await;
    let (_, tok) = runner(&t.db, &a, "laptop").await;
    for _ in 0..3 {
        assert_eq!(put(&t.app, &tok, presence()).await.status, 200);
    }
    let rows = presence_audits(&t.db).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["first"], true);
    assert_eq!(rows[0]["products"], json!(["claude"]));
    // Pool numbers, memory, limits and the same lists in another order: still a heartbeat.
    let mut b = presence();
    b["workersBusy"] = json!(2);
    b["memoryFree"] = json!(1);
    b["types"] = json!(["test", "implement"]);
    b["limited"] = json!([{ "product": "claude", "forSecs": 60 }]);
    let r = put(&t.app, &tok, b).await;
    assert_eq!(r.json()["servesChanged"], false, "{}", r.body);
    assert_eq!(presence_audits(&t.db).await.len(), 1);
    // A new product: one more row, and serves_changed_at moves.
    let mut b = presence();
    b["products"] = json!(["claude", "codex"]);
    let r = put(&t.app, &tok, b).await;
    assert_eq!(r.json()["servesChanged"], true, "{}", r.body);
    let rows = presence_audits(&t.db).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["first"], false);
    assert_eq!(rows[1]["products"], json!(["claude", "codex"]));
    // The audit row holds no repository text (only how many).
    assert_eq!(rows[1]["repositories"], 2);
}

#[tokio::test]
async fn a_task_names_its_product_and_repository_and_only_its_issuer_or_decider_changes_them() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_task", "").await;
    let a = account(&t.db, "alice", false).await;
    let b = account(&t.db, "bob", false).await;
    let (_, tok_a) = runner(&t.db, &a, "laptop").await;
    let (_, tok_b) = runner(&t.db, &b, "box").await;
    let r = call(
        &t.app,
        &tok_a,
        "POST",
        "/v1/teams/alpha/tasks",
        Some(json!({
            "title": "fix the parser",
            "type": "implement",
            "product": "claude",
            "repository": "https://git.example.com/org/repo.git",
        })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["task"]["product"], "claude");
    assert_eq!(
        r.json()["task"]["repository"],
        "https://git.example.com/org/repo.git"
    );
    let seq = r.json()["task"]["seq"].as_i64().unwrap();
    // A task without them shows nulls; list and show carry them.
    let r = call(
        &t.app,
        &tok_a,
        "POST",
        "/v1/teams/alpha/tasks",
        Some(json!({ "title": "plain" })),
    )
    .await;
    assert_eq!(r.json()["task"]["product"], Value::Null);
    assert_eq!(r.json()["task"]["repository"], Value::Null);
    let r = call(&t.app, &tok_b, "GET", "/v1/teams/alpha/tasks", None).await;
    let tasks = r.json()["tasks"].as_array().unwrap().clone();
    let first = tasks.iter().find(|x| x["seq"] == seq).unwrap();
    assert_eq!(first["product"], "claude");
    let r = call(
        &t.app,
        &tok_b,
        "GET",
        &format!("/v1/teams/alpha/tasks/{seq}"),
        None,
    )
    .await;
    assert_eq!(
        r.json()["task"]["repository"],
        "https://git.example.com/org/repo.git"
    );

    // Validation on add.
    for (field, value) in [
        ("product", json!("Claude Code")),
        ("product", json!("")),
        ("repository", json!("https://u:pw@git.example.com/r.git")),
        ("repository", json!("git.example.com/r?private_token=abc")),
        ("repository", json!("two words")),
        ("repository", json!("x\u{2066}y")),
        ("repository", json!("r".repeat(513))),
    ] {
        let mut body = json!({ "title": "bad" });
        body[field] = value;
        let r = call(&t.app, &tok_a, "POST", "/v1/teams/alpha/tasks", Some(body)).await;
        assert_eq!(r.status, 422, "{field}: {}", r.body);
    }
    // Only with add and edit.
    let r = call(
        &t.app,
        &tok_b,
        "POST",
        &format!("/v1/teams/alpha/tasks/{seq}/claim"),
        Some(json!({ "product": "claude" })),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.body);

    // Another account (not the decider) cannot change them; the issuer can, "" clears.
    let path = format!("/v1/teams/alpha/tasks/{seq}/edit");
    let r = call(
        &t.app,
        &tok_b,
        "POST",
        &path,
        Some(json!({ "product": "codex" })),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = call(
        &t.app,
        &tok_a,
        "POST",
        &path,
        Some(json!({ "product": "codex", "repository": "" })),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["task"]["product"], "codex");
    assert_eq!(r.json()["task"]["repository"], Value::Null);
    let stored: (Option<String>, Option<String>) = sqlx::query_as(
        &t.db
            .s("SELECT product, repository FROM @@.task_meta WHERE seq = $1"),
    )
    .bind(seq)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some("codex".into()), None));
}

#[tokio::test]
async fn the_holder_of_a_task_cannot_change_its_product_or_repository() {
    let Some(url) = pg_url() else { return };
    let t = setup(&url, "m2a_hold", "").await;
    let a = account(&t.db, "alice", false).await;
    let (_, tok_a) = runner(&t.db, &a, "laptop").await;
    // alice adds and claims her own task with decider any_lead: she is issuer and holder.
    let r = call(
        &t.app,
        &tok_a,
        "POST",
        "/v1/teams/alpha/tasks",
        Some(json!({ "title": "t", "product": "claude", "repository": "cosmea", "decider": "any_lead" })),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let seq = r.json()["task"]["seq"].as_i64().unwrap();
    let r = call(
        &t.app,
        &tok_a,
        "POST",
        &format!("/v1/teams/alpha/tasks/{seq}/claim"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    for body in [json!({ "product": "codex" }), json!({ "repository": "" })] {
        let r = call(
            &t.app,
            &tok_a,
            "POST",
            &format!("/v1/teams/alpha/tasks/{seq}/edit"),
            Some(body.clone()),
        )
        .await;
        assert_eq!(r.status, 403, "{body}: {}", r.body);
        assert!(
            r.body
                .contains("owner cannot change its product or repository"),
            "{}",
            r.body
        );
    }
    let stored: (Option<String>, Option<String>) = sqlx::query_as(
        &t.db
            .s("SELECT product, repository FROM @@.task_meta WHERE seq = $1"),
    )
    .bind(seq)
    .fetch_one(&t.db.pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some("claude".into()), Some("cosmea".into())));
}

#[tokio::test]
async fn a_version_7_database_with_task_meta_rows_migrates_to_8() {
    let Some(url) = pg_url() else { return };
    let schema_guard = support::fresh_schema(&url, "m2a_v7");
    let schema = schema_guard.name.clone();
    let cfg = config(&url, &schema, "");
    let mdb = barycenter::db::Db::connect_lazy(&cfg, barycenter::db::Mode::Migrate);
    barycenter::migrate::apply_to(&mdb, 7).await.unwrap();
    let a = account(&mdb, "alice", false).await;
    sqlx::query(&mdb.s(
        "INSERT INTO @@.task_meta (task_uid, team, seq, type, decider, issuer_account_uid, written_by, created_at, lease_epoch)
         VALUES ('t-1', 'alpha', 1, 'implement', 'issuer', $1, 'agent', clock_timestamp(), 0)",
    ))
    .bind(a.uid)
    .execute(&mdb.pool)
    .await
    .unwrap();
    let plan = barycenter::migrate::plan(&mdb).await.unwrap();
    assert_eq!(
        plan.steps.iter().map(|s| s.version).collect::<Vec<_>>(),
        vec![8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]
    );
    assert_eq!(
        barycenter::migrate::apply(&mdb).await.unwrap().steps.len(),
        18
    );
    assert!(barycenter::migrate::apply(&mdb).await.unwrap().up_to_date());
    let row: (String, String, Option<String>, Option<String>) =
        sqlx::query_as(&mdb.s("SELECT task_uid, type, product, repository FROM @@.task_meta"))
            .fetch_one(&mdb.pool)
            .await
            .unwrap();
    assert_eq!(row, ("t-1".into(), "implement".into(), None, None));
    assert_eq!(
        count(&mdb, "SELECT count(*) FROM @@.runner_presence").await,
        0
    );
}
