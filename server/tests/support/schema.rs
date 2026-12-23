//! Test schemas that go away when the test ends.
//!
//! Every PostgreSQL test works in a fresh schema of its own. A [`SchemaGuard`] owns that
//! schema and removes it (with everything in it) when it is dropped, on a short-lived thread
//! with its own small runtime (`Drop` cannot await, and a runtime cannot be started on a
//! thread that is already running one). Removal is best effort: a failure is printed, never
//! turned into a test failure, and a schema still locked by a stray task is left for the
//! startup sweep (`lock_timeout` keeps the removal from waiting on it).
//!
//! `BBARIT_TEST_PG_KEEP_ON_PANIC=1` keeps the schema of a test that panics (for debugging; the
//! name is printed). Schemas of passing tests are removed either way.
//!
//! Names are `<prefix>_<UUIDv7 as 32 hex digits>`: the UUIDv7 carries its creation time, so the
//! startup sweep ([`sweep_once`], run by the first guard of each test process) can remove
//! leftovers of killed runs that are older than [`SWEEP_AFTER`] and nothing else. A schema in
//! use by a test running right now is minutes old at most, and names of any other shape (a
//! real deployment's, or random UUIDv4 names whose age is unknown) never match.

use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::{Connection, PgConnection};
use uuid::Uuid;

/// Set to `1` to keep the schema of a test that panics.
pub const KEEP_ON_PANIC_ENV: &str = "BBARIT_TEST_PG_KEEP_ON_PANIC";

/// How old a leftover test schema must be before the startup sweep removes it.
pub const SWEEP_AFTER: Duration = Duration::from_secs(3 * 3600);

/// How long one removal waits for a lock before giving up (the schema is then left).
const LOCK_TIMEOUT: &str = "5s";

/// The whole cleanup (connect + remove) of one guard or of the sweep gives up after this.
const CLEANUP_LIMIT: Duration = Duration::from_secs(60);

/// A fresh test schema name: `<prefix>_<UUIDv7 simple>`.
pub fn fresh_schema_name(prefix: &str) -> String {
    let name = format!("{prefix}_{}", Uuid::now_v7().simple());
    assert!(name.len() <= 63, "schema name too long: {name}");
    name
}

/// A fresh schema name owned by a guard (the schema itself is made by whoever migrates it).
pub fn fresh_schema(url: &str, prefix: &str) -> SchemaGuard {
    SchemaGuard::new(url, &fresh_schema_name(prefix))
}

/// Removes the schema `name` when dropped (see the module documentation).
pub struct SchemaGuard {
    url: String,
    pub name: String,
}

impl SchemaGuard {
    /// Guard an existing or future schema; the first guard of the process also runs the sweep.
    pub fn new(url: &str, name: &str) -> Self {
        sweep_once(url);
        SchemaGuard {
            url: url.to_string(),
            name: name.to_string(),
        }
    }
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        if std::thread::panicking() && keep_on_panic() {
            eprintln!(
                "{KEEP_ON_PANIC_ENV}=1: kept test schema {} after the panic",
                self.name
            );
            return;
        }
        let name = self.name.clone();
        let res = on_own_runtime(self.url.clone(), move |mut c| async move {
            remove_schema(&mut c, &name).await
        });
        if let Err(e) = res {
            eprintln!("test schema {} not removed: {e}", self.name);
        }
    }
}

fn keep_on_panic() -> bool {
    std::env::var(KEEP_ON_PANIC_ENV).is_ok_and(|v| v.trim() == "1")
}

/// Runs `f` on a new connection to `url` on a thread of its own with a current-thread runtime.
fn on_own_runtime<F, Fut>(url: String, f: F) -> Result<(), String>
where
    F: FnOnce(PgConnection) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async move {
            tokio::time::timeout(CLEANUP_LIMIT, async move {
                let mut c = PgConnection::connect(&url)
                    .await
                    .map_err(|e| e.to_string())?;
                sqlx::query(&format!("SET lock_timeout = '{LOCK_TIMEOUT}'"))
                    .execute(&mut c)
                    .await
                    .map_err(|e| e.to_string())?;
                f(c).await
            })
            .await
            .map_err(|_| format!("gave up after {CLEANUP_LIMIT:?}"))?
        })
    })
    .join()
    .map_err(|_| "cleanup thread panicked".to_string())?
}

async fn remove_schema(c: &mut PgConnection, name: &str) -> Result<(), String> {
    // Test schema names are lower-case letters, digits and `_` (the configuration refuses
    // anything else), so quoting is enough.
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("refusing an unexpected schema name {name:?}"));
    }
    // The test is over, but its pool may still hold a connection in a transaction: a dropped
    // `sqlx` transaction is rolled back by a task on the test's runtime, which is blocked in
    // this `Drop`. End the sessions holding locks on this schema's objects (only this schema's)
    // so the removal does not wait for them. Best effort: a non-superuser may not be allowed.
    let _ = sqlx::query(
        "SELECT pg_terminate_backend(l.pid) FROM (
             SELECT l.pid FROM pg_locks l
               JOIN pg_class k ON k.oid = l.relation
               JOIN pg_namespace n ON n.oid = k.relnamespace
              WHERE n.nspname = $1
             UNION
             SELECT l.pid FROM pg_locks l
               JOIN pg_namespace n ON n.oid = l.objid
              WHERE l.locktype = 'object' AND l.classid = 'pg_namespace'::regclass
                AND n.nspname = $1
         ) l WHERE l.pid <> pg_backend_pid()",
    )
    .bind(name)
    .execute(&mut *c)
    .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"))
        .execute(c)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The creation time of a schema named by [`fresh_schema_name`], or `None` for any other name.
pub fn created_at(name: &str) -> Option<SystemTime> {
    let (prefix, hex) = name.rsplit_once('_')?;
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || hex.len() != 32
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let uuid = Uuid::parse_str(hex).ok()?;
    if uuid.get_version_num() != 7 || uuid.get_variant() != uuid::Variant::RFC4122 {
        return None;
    }
    let ms = u64::from_str_radix(&hex[..12], 16).ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(ms))
}

/// Whether the startup sweep removes `name` at time `now`.
pub fn sweepable(name: &str, now: SystemTime) -> bool {
    created_at(name)
        .and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age >= SWEEP_AFTER)
}

/// Once per test process: remove test schemas (by [`sweepable`]) left by killed runs.
pub fn sweep_once(url: &str) {
    static SWEEP: Once = Once::new();
    SWEEP.call_once(|| {
        let res = on_own_runtime(url.to_string(), |mut c| async move {
            // A coarse first filter in SQL (the name's shape and the UUID version digit);
            // `sweepable` decides.
            let names: Vec<String> = sqlx::query_scalar(
                "SELECT nspname::text FROM pg_namespace \
                 WHERE nspname ~ '^[a-z0-9_]+_[0-9a-f]{12}7[0-9a-f]{19}$'",
            )
            .fetch_all(&mut c)
            .await
            .map_err(|e| e.to_string())?;
            let now = SystemTime::now();
            let (mut removed, mut failed) = (0, 0);
            for name in names.iter().filter(|n| sweepable(n, now)) {
                match remove_schema(&mut c, name).await {
                    Ok(()) => removed += 1,
                    Err(_) => failed += 1,
                }
            }
            if removed + failed > 0 {
                eprintln!("test schema sweep: removed {removed}, could not remove {failed}");
            }
            Ok(())
        });
        if let Err(e) = res {
            eprintln!("test schema sweep skipped: {e}");
        }
    });
}

#[test]
fn only_old_uuidv7_test_schema_names_are_swept() {
    let now = SystemTime::now();
    let fresh = fresh_schema_name("bc_test");
    assert!(created_at(&fresh).is_some());
    assert!(!sweepable(&fresh, now));
    assert!(sweepable(
        &fresh,
        now + SWEEP_AFTER + Duration::from_secs(1)
    ));
    // A UUIDv4 name (unknown age), other shapes and upper case never match.
    let v4 = format!("bc_test_{}", Uuid::new_v4().simple());
    assert!(!sweepable(&v4, now + Duration::from_secs(10 * 365 * 86400)));
    let upper = fresh.to_uppercase();
    for other in ["public", "cosmea", "board_2024", upper.as_str()] {
        assert!(
            !sweepable(other, now + Duration::from_secs(10 * 365 * 86400)),
            "{other}"
        );
    }
    let no_prefix = fresh.rsplit_once('_').unwrap().1.to_string();
    assert!(!sweepable(
        &no_prefix,
        now + Duration::from_secs(10 * 365 * 86400)
    ));
}
