//! Barycenter against a real PostgreSQL. Gated like the store's tests: they run only when
//! `BBARIT_TEST_PG_URL` points at a throwaway server, and `BBARIT_TEST_PG_REQUIRED=1` turns a
//! missing URL into a failure. Every test works in a fresh schema (and, where needed, a fresh
//! role) of its own; the schema is removed when the test ends (see `support::schema`).

mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use barycenter::clock::{db_now, epoch_us, rfc3339_us, Ctx};
use barycenter::config::Config;
use barycenter::db::{Db, Mode};
use barycenter::http::{router, AppState, Limits, Readiness};
use barycenter::migrate::{self, SCHEMA_VERSION};
use http_body_util::BodyExt;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};
use time::OffsetDateTime;
use tower::ServiceExt;

fn pg_url() -> Option<String> {
    let url = std::env::var("BBARIT_TEST_PG_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if url.is_none() {
        let required = std::env::var("BBARIT_TEST_PG_REQUIRED").is_ok_and(|v| v.trim() == "1");
        assert!(
            !required,
            "BBARIT_TEST_PG_REQUIRED=1 but BBARIT_TEST_PG_URL is not set"
        );
        eprintln!("skipped: set BBARIT_TEST_PG_URL to run the Barycenter PostgreSQL tests");
    }
    url
}

fn fresh_name(prefix: &str) -> String {
    support::schema::fresh_schema_name(prefix)
}

fn db_on(url: &str, schema: &str, mode: Mode, extra: &[(&str, &str)]) -> Db {
    let mut env: HashMap<String, String> = [
        ("BARYCENTER_DATABASE_URL", url.to_string()),
        ("BARYCENTER_SCHEMA", schema.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    for (k, v) in extra {
        env.insert(k.to_string(), v.to_string());
    }
    Db::connect_lazy(&Config::from_sources(&env, None, None).unwrap(), mode)
}

/// A migrate handle on a schema nobody has used yet, and the guard that removes the schema
/// when the test ends.
fn fresh_db(url: &str) -> (Db, support::SchemaGuard) {
    let guard = support::fresh_schema(url, "bc_test");
    (db_on(url, &guard.name, Mode::Migrate, &[]), guard)
}

/// The serving handle on the same schema as `db`.
fn serving(url: &str, db: &Db) -> Arc<Db> {
    Arc::new(db_on(url, &db.schema, Mode::Serve, &[]))
}

/// The desktop's `PgStore` on Barycenter's pool (Barycenter itself uses only `PgOps`).
fn store_on(db: &Db) -> board_store::pg::PgStore {
    board_store::pg::PgStore::from_pool(
        db.pool.clone(),
        &db.schema,
        board_store::Limits::default(),
        "test",
    )
    .unwrap()
}

async fn superuser(url: &str) -> PgConnection {
    PgConnection::connect(url).await.unwrap()
}

async fn exists(db: &Db, relation: &str) -> bool {
    let reg: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(db.s(relation))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    reg.is_some()
}

async fn schema_exists(db: &Db) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(&db.schema)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn get_ready(st: &AppState) -> (StatusCode, serde_json::Value) {
    let app = router(
        st.clone(),
        Limits {
            request_timeout: Duration::from_secs(10),
            body_limit: 1024,
        },
    );
    let res = app
        .oneshot(Request::get("/ready").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn migrate_on_an_empty_schema_creates_the_tables() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let done = migrate::apply(&db).await.unwrap();
    assert_eq!(done.from, None);
    assert_eq!(done.steps.len(), SCHEMA_VERSION as usize);
    assert_eq!(done.board_steps.len(), 3);
    for rel in [
        "@@.barycenter_meta",
        "@@.barycenter_migrations",
        "@@.board_meta",
        "@@.tasks",
        "@@.posts",
        "@@.outbox",
    ] {
        assert!(exists(&db, rel).await, "{rel} missing");
    }
    let (version, created_at, server_uid): (i64, OffsetDateTime, uuid::Uuid) = sqlx::query_as(
        &db.s("SELECT schema_version, created_at, server_uid FROM @@.barycenter_meta"),
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    assert!(!server_uid.is_nil());
    let mut c = db.pool.acquire().await.unwrap();
    let now = db_now(&mut c).await.unwrap();
    assert!(created_at <= now && now - created_at < time::Duration::seconds(60));
    let types: Vec<String> = sqlx::query_scalar(
        "SELECT data_type FROM information_schema.columns
         WHERE table_schema = $1 AND table_name LIKE 'barycenter%' AND column_name IN ('created_at', 'updated_at', 'applied_at')",
    )
    .bind(&db.schema)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(types.len(), 3);
    assert!(
        types.iter().all(|t| t == "timestamp with time zone"),
        "{types:?}"
    );
    let ledger: Vec<(i64, String)> =
        sqlx::query_as(&db.s("SELECT version, applied_by_version FROM @@.barycenter_migrations"))
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        ledger,
        (1..=SCHEMA_VERSION)
            .map(|v| (v, env!("CARGO_PKG_VERSION").to_string()))
            .collect::<Vec<_>>()
    );
    let board_meta: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(&db.s("SELECT key, value FROM @@.board_meta"))
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(board_meta["schema_version"], "4");
    for key in ["server_uid", "created_at", "created_by_app_version"] {
        assert!(board_meta.contains_key(key), "board_meta.{key} missing");
    }
    // The store itself accepts the board tables Barycenter created.
    assert_eq!(
        store_on(&db).stored_schema_version().await.unwrap(),
        Some(4)
    );
}

#[tokio::test]
async fn migrate_twice_is_a_no_op() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    migrate::apply(&db).await.unwrap();
    let read = |db: &Db| {
        let sql = db.s("SELECT created_at, updated_at, server_uid FROM @@.barycenter_meta");
        let pool = db.pool.clone();
        async move {
            sqlx::query_as::<_, (OffsetDateTime, OffsetDateTime, uuid::Uuid)>(&sql)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let before = read(&db).await;
    let plan = migrate::plan(&db).await.unwrap();
    assert!(plan.up_to_date(), "{}", plan.render());
    let again = migrate::apply(&db).await.unwrap();
    assert!(again.up_to_date());
    assert_eq!(before, read(&db).await);
    let ledger: i64 = sqlx::query_scalar(&db.s("SELECT count(*) FROM @@.barycenter_migrations"))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(ledger, SCHEMA_VERSION);
}

#[tokio::test]
async fn two_migrates_at_once_both_succeed() {
    let Some(url) = pg_url() else { return };
    let (a, _schema) = fresh_db(&url);
    let b = db_on(&url, &a.schema, Mode::Migrate, &[]);
    let (ra, rb) = tokio::join!(migrate::apply(&a), migrate::apply(&b));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    // One applied everything; the other waited for the lock and found nothing left.
    assert_eq!(
        [ra.up_to_date(), rb.up_to_date()]
            .iter()
            .filter(|u| **u)
            .count(),
        1,
        "a: {}\nb: {}",
        ra.render(),
        rb.render()
    );
    assert!(migrate::plan(&a).await.unwrap().up_to_date());
    let ledger: i64 = sqlx::query_scalar(&a.s("SELECT count(*) FROM @@.barycenter_migrations"))
        .fetch_one(&a.pool)
        .await
        .unwrap();
    assert_eq!(ledger, SCHEMA_VERSION);
}

#[tokio::test]
async fn a_migrate_that_cannot_get_the_lock_says_another_is_running() {
    let Some(url) = pg_url() else { return };
    let _schema = support::fresh_schema(&url, "bc_test");
    let db = db_on(
        &url,
        &_schema.name,
        Mode::Migrate,
        &[("BARYCENTER_MIGRATE_LOCK_TIMEOUT_SECS", "1")],
    );
    // Someone else holds the schema's migration lock.
    let mut holder = superuser(&url).await;
    sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
        .bind(format!("bbarit-board:{}", db.schema))
        .execute(&mut holder)
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let e = migrate::apply(&db).await.unwrap_err();
    assert!(e.contains("another migrate is running"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(!schema_exists(&db).await);
    holder.close().await.unwrap();
}

#[tokio::test]
async fn migrate_runs_without_the_serving_statement_timeout() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let mut c = db.pool.acquire().await.unwrap();
    let (st, lt): (String, String) = sqlx::query_as(
        "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
    )
    .fetch_one(&mut *c)
    .await
    .unwrap();
    assert_eq!((st.as_str(), lt.as_str()), ("0", "1min"));
    let serve = serving(&url, &db);
    let st: String = sqlx::query_scalar("SELECT current_setting('statement_timeout')")
        .fetch_one(&serve.pool)
        .await
        .unwrap();
    assert_eq!(st, "15s");
}

#[tokio::test]
async fn plan_changes_nothing() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let plan = migrate::plan(&db).await.unwrap();
    assert!(!plan.up_to_date());
    assert!(!plan.schema_exists);
    let text = plan.render();
    assert!(
        text.contains("CREATE SCHEMA IF NOT EXISTS")
            && text.contains("CREATE TABLE")
            && text.contains("barycenter_meta"),
        "{text}"
    );
    assert!(!schema_exists(&db).await, "--plan created the schema");
    let plan2 = migrate::plan(&db).await.unwrap();
    assert_eq!(plan2.steps, plan.steps);
    assert!(!schema_exists(&db).await);
}

#[tokio::test]
async fn ready_is_503_before_migrate_and_200_after() {
    let Some(url) = pg_url() else { return };
    let (mdb, _schema) = fresh_db(&url);
    let db = serving(&url, &mdb);
    assert!(
        !migrate::startup_check(&db).await.unwrap(),
        "an unmigrated schema only warns"
    );
    let st = AppState {
        db: db.clone(),
        ready: Arc::new(Readiness::new(false)),
    };
    let (status, body) = get_ready(&st).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body["reason"],
        "database schema not set up: run `barycenter migrate`"
    );
    migrate::apply(&mdb).await.unwrap();
    // The cached 503 may last up to a second (the cache itself is tested in http.rs); wait
    // for the answer to turn, however slow this machine is, instead of timing it.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let (status, body) = loop {
        let (status, body) = get_ready(&st).await;
        if status == StatusCode::OK || std::time::Instant::now() > deadline {
            break (status, body);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ready");
    assert!(migrate::startup_check(&db).await.unwrap());
    st.ready.start_draining();
    let (status, body) = get_ready(&st).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["reason"], "shutting down");
}

#[tokio::test]
async fn a_newer_schema_is_refused_with_a_clear_message() {
    let Some(url) = pg_url() else { return };
    let (mdb, _schema) = fresh_db(&url);
    migrate::apply(&mdb).await.unwrap();
    // A later binary has migrated this database.
    sqlx::query(&mdb.s("UPDATE @@.barycenter_meta SET schema_version = $1"))
        .bind(SCHEMA_VERSION + 1)
        .execute(&mdb.pool)
        .await
        .unwrap();
    let want = migrate::newer_message(SCHEMA_VERSION + 1, SCHEMA_VERSION);
    assert_eq!(migrate::plan(&mdb).await.unwrap_err(), want);
    assert_eq!(migrate::apply(&mdb).await.unwrap_err(), want);
    let db = serving(&url, &mdb);
    assert_eq!(migrate::startup_check(&db).await.unwrap_err(), want);
    let st = AppState {
        db,
        ready: Arc::new(Readiness::new(false)),
    };
    let (status, body) = get_ready(&st).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let reason = body["reason"].as_str().unwrap();
    assert!(
        reason.contains("newer") && reason.contains("update barycenter"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_table_barycenter_did_not_create_is_refused() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let mut su = superuser(&url).await;
    for sql in [
        format!("CREATE SCHEMA \"{}\"", db.schema),
        db.s("CREATE TABLE @@.barycenter_migrations (note TEXT)"),
    ] {
        sqlx::query(&sql).execute(&mut su).await.unwrap();
    }
    for e in [
        migrate::plan(&db).await.unwrap_err(),
        migrate::apply(&db).await.unwrap_err(),
    ] {
        assert!(
            e.contains("barycenter_migrations that barycenter did not create")
                && e.contains("choose an empty schema"),
            "{e}"
        );
    }
    assert!(
        !exists(&db, "@@.board_meta").await,
        "nothing else was created"
    );
}

#[tokio::test]
async fn a_meta_table_without_its_row_is_refused() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    migrate::apply(&db).await.unwrap();
    // Damage it: remove the row (DELETE, not DROP).
    sqlx::query(&db.s("DELETE FROM @@.barycenter_meta"))
        .execute(&db.pool)
        .await
        .unwrap();
    let e = migrate::apply(&db).await.unwrap_err();
    assert!(e.contains("barycenter_meta table without its row"), "{e}");
    let st = AppState {
        db: serving(&url, &db),
        ready: Arc::new(Readiness::new(false)),
    };
    let (status, body) = get_ready(&st).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["reason"], migrate::UNUSABLE);
}

#[tokio::test]
async fn a_role_that_owns_only_its_schema_can_migrate() {
    let Some(url) = pg_url() else { return };
    let role = fresh_name("bc_owner");
    let _schema = support::fresh_schema(&url, "bc_owned");
    let schema = _schema.name.clone();
    let password = "owner-pass-word";
    let mut su = superuser(&url).await;
    for sql in [
        format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"),
        format!("CREATE SCHEMA {schema} AUTHORIZATION {role}"),
    ] {
        sqlx::query(&sql).execute(&mut su).await.unwrap();
    }
    let opts: PgConnectOptions = url.parse().unwrap();
    let role_url = format!(
        "postgres://{role}:{password}@{}:{}/{}",
        opts.get_host(),
        opts.get_port(),
        opts.get_database().unwrap_or("postgres")
    );
    let can_create: bool =
        sqlx::query_scalar("SELECT has_database_privilege($1, current_database(), 'CREATE')")
            .bind(&role)
            .fetch_one(&mut su)
            .await
            .unwrap();
    assert!(!can_create, "the role must not have CREATE on the database");

    // The store's own migration needs CREATE on the database even though the schema exists.
    let store_err = store_on(&db_on(&role_url, &schema, Mode::Migrate, &[]))
        .migrate(true)
        .await
        .unwrap_err();
    assert!(
        store_err.contains("permission denied for database"),
        "{store_err}"
    );

    // Barycenter leaves CREATE SCHEMA out when the schema exists.
    let db = db_on(&role_url, &schema, Mode::Migrate, &[]);
    let plan = migrate::plan(&db).await.unwrap();
    assert!(plan.schema_exists);
    assert!(
        !plan.render().contains("CREATE SCHEMA"),
        "{}",
        plan.render()
    );
    migrate::apply(&db).await.unwrap();
    assert!(migrate::plan(&db).await.unwrap().up_to_date());
    let st = AppState {
        db: Arc::new(db_on(&role_url, &schema, Mode::Serve, &[])),
        ready: Arc::new(Readiness::new(false)),
    };
    assert_eq!(get_ready(&st).await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_clock_is_read_inside_the_request_transaction() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let mut c = db.pool.acquire().await.unwrap();
    let mut tx = c.begin().await.unwrap();
    let ctx = Ctx::read(&mut tx, "req-clock").await.unwrap();
    // The same transaction: now() is its start, so our first-statement reading is not earlier.
    let (tx_start, second): (OffsetDateTime, OffsetDateTime) =
        sqlx::query_as("SELECT now(), clock_timestamp()")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(ctx.now >= tx_start && second >= ctx.now);
    tx.commit().await.unwrap();
    let store_ms: i64 = sqlx::query_scalar(&format!("SELECT {}", board_store::pg::SERVER_NOW_MS))
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(ctx.now_ms() <= store_ms + 1 && store_ms - ctx.now_ms() < 5_000);
    assert_eq!(ctx.now_us(), epoch_us(&ctx.now));
    let shown = rfc3339_us(&ctx.now);
    assert_eq!(shown.len(), "2026-11-22T09:15:00.123456Z".len(), "{shown}");
    // A timestamptz keeps every microsecond on a round trip.
    let t = barycenter::clock::from_epoch_us(1_763_800_000_123_457).unwrap();
    let back: OffsetDateTime = sqlx::query_scalar("SELECT $1::timestamptz")
        .bind(t)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(epoch_us(&back), 1_763_800_000_123_457);
}

#[tokio::test]
async fn the_database_server_version_is_accepted() {
    let Some(url) = pg_url() else { return };
    let (db, _schema) = fresh_db(&url);
    let num: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(migrate::server_version_check(num).is_ok(), "{num}");
}

#[tokio::test]
async fn a_test_schema_goes_away_when_its_guard_is_dropped_even_after_a_panic() {
    let Some(url) = pg_url() else { return };
    let exists = |name: String| {
        let url = url.clone();
        async move {
            let mut su = superuser(&url).await;
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            )
            .bind(name)
            .fetch_one(&mut su)
            .await
            .unwrap()
        }
    };
    // A migrated schema with a transaction left open on it (what a test can leave behind).
    let guard = support::fresh_schema(&url, "bc_guard");
    let name = guard.name.clone();
    let db = db_on(&url, &name, Mode::Migrate, &[]);
    migrate::apply(&db).await.unwrap();
    let mut open = db.pool.begin().await.unwrap();
    sqlx::query(&db.s("SELECT count(*) FROM @@.barycenter_meta"))
        .execute(&mut *open)
        .await
        .unwrap();
    assert!(exists(name.clone()).await);
    drop(guard);
    assert!(!exists(name).await);
    drop(open);

    // A panicking test (BBARIT_TEST_PG_KEEP_ON_PANIC not set here) loses its schema too.
    let (url2, name2) = (url.clone(), support::schema::fresh_schema_name("bc_guard"));
    let n = name2.clone();
    let r = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _g = support::SchemaGuard::new(&url2, &n);
        rt.block_on(async {
            let mut su = superuser(&url2).await;
            sqlx::query(&format!("CREATE SCHEMA {n}"))
                .execute(&mut su)
                .await
                .unwrap();
        });
        panic!("a failing test");
    })
    .join();
    assert!(r.is_err());
    if std::env::var(support::schema::KEEP_ON_PANIC_ENV).is_err() {
        assert!(!exists(name2).await);
    }
}
