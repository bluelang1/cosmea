//! Stage M3e: the `Idempotency-Key` header on board writes. Decisions:
//! stage M3e design notes (the specification is the stage M1d design notes,
//! "Idempotency-Key"; neither is in this repository).
//!
//! - A key is 1–128 visible ASCII characters, per account. The first request with it runs and
//!   its answer (status and the exact body bytes) is kept **in the same transaction as the
//!   write**; a later request from the same account with the same key and the same
//!   fingerprint within 24 h (database clock) gets that answer again with
//!   `Idempotency-Replayed: true` and writes nothing. The same key with another fingerprint is
//!   refused (422 `idempotency_key_reused`).
//! - The fingerprint is SHA-256 of the method, the path, the caller's instance (the runner, or
//!   the browser session's account) and the **raw body bytes** (no canonical JSON: a client
//!   retries with the bytes it sent).
//! - Concurrency: a transaction-scoped advisory lock on (schema, account, key), taken as the
//!   transaction's first lock, before any row lock. A second identical request waits for the
//!   first to commit and then replays its answer; past `lock_timeout` it gets 409
//!   `in_progress` (nothing kept).
//! - Kept: 2xx answers and the board's refusals (4xx from the board logic). Never kept: 5xx,
//!   429, `in_progress`, the key-reuse refusal, refusals of the request's form made before the
//!   transaction (bad JSON, a session on a worker route: no write, same answer every time),
//!   and answers larger than `Db::idempotency_answer_max` (the retry then runs again).

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use board_store::pg::PgConnection;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::board::{db_err, BoardError};
use crate::db::Db;

/// The request header.
pub const HEADER: &str = "idempotency-key";
/// The header on a replayed answer (value `true`).
pub const REPLAYED: &str = "idempotency-replayed";
/// Longest key.
pub const KEY_MAX: usize = 128;
/// Largest answer body kept (bytes; the default of `Db::idempotency_answer_max`).
pub const ANSWER_MAX_BYTES: usize = 64 * 1024;
/// How long a key answers (hours, database clock).
pub const TTL_HOURS: i64 = 24;
/// Most rows one cleanup statement removes (the sweeper runs one per pass).
pub const CLEANUP_BATCH: i64 = 5000;

/// The `Idempotency-Key` of a request: None without the header; an error text for a bad one
/// (empty, longer than [`KEY_MAX`], anything but visible ASCII, or the header twice).
pub fn key_of(headers: &HeaderMap) -> Result<Option<String>, String> {
    let mut all = headers.get_all(HEADER).iter();
    let Some(v) = all.next() else {
        return Ok(None);
    };
    if all.next().is_some() {
        return Err("send one Idempotency-Key header, not several".into());
    }
    valid_key(v.as_bytes()).map(Some)
}

fn valid_key(b: &[u8]) -> Result<String, String> {
    if b.is_empty() || b.len() > KEY_MAX || !b.iter().all(|c| (0x21..=0x7e).contains(c)) {
        return Err(format!(
            "Idempotency-Key must be 1-{KEY_MAX} visible ASCII characters (no spaces)"
        ));
    }
    Ok(String::from_utf8_lossy(b).into_owned())
}

/// The advisory lock's id for (schema, account, key): the first 8 bytes of a SHA-256 over
/// them (length-prefixed), so nobody can choose a key whose lock collides with another
/// account's (`hashtextextended` is not collision-resistant).
pub fn lock_id(schema: &str, account: Uuid, key: &str) -> i64 {
    let mut h = Sha256::new();
    h.update(b"barycenter-idempotency-lock-v1");
    for part in [schema.as_bytes(), account.as_bytes(), key.as_bytes()] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    let d: [u8; 32] = h.finalize().into();
    i64::from_be_bytes(d[..8].try_into().expect("8 bytes"))
}

/// A keyed write: the key, the request's fingerprint and the status of its success.
#[derive(Debug, Clone)]
pub struct Keyed {
    pub key: String,
    pub fingerprint: [u8; 32],
    pub ok: StatusCode,
}

impl Keyed {
    /// `key` (from [`key_of`]) with the fingerprint of `method path`, the caller's instance and
    /// the raw body.
    pub fn of(
        key: Option<String>,
        method: &str,
        path: &str,
        instance: &str,
        body: &[u8],
        ok: StatusCode,
    ) -> Option<Keyed> {
        key.map(|key| Keyed {
            key,
            fingerprint: fingerprint(method, path, instance, body),
            ok,
        })
    }
}

/// SHA-256 over the method, path, instance and body, each length-prefixed (no two different
/// requests share an encoding).
pub fn fingerprint(method: &str, path: &str, instance: &str, body: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"barycenter-idempotency-v1");
    for part in [
        method.as_bytes(),
        path.as_bytes(),
        instance.as_bytes(),
        body,
    ] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.finalize().into()
}

/// A kept answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub status: u16,
    pub body: Vec<u8>,
}

impl IntoResponse for Stored {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::OK);
        let mut r = (status, self.body).into_response();
        let h = r.headers_mut();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        h.insert(REPLAYED, HeaderValue::from_static("true"));
        r
    }
}

/// What the key holds now.
pub(crate) enum Found {
    /// No live row: run the request.
    New,
    /// The same request answered before.
    Replay(Stored),
    /// The key answered another request.
    Reused,
}

/// Take the key's advisory lock (the transaction's first lock) and read its live row.
pub(crate) async fn lock_and_find(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    account: Uuid,
    k: &Keyed,
) -> Result<Found, BoardError> {
    let locked = sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock_id(&db.schema, account, &k.key))
        .execute(&mut *c)
        .await;
    if let Err(e) = locked {
        let timed_out =
            matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("55P03"));
        if timed_out {
            return Err(BoardError::InProgress);
        }
        return Err(BoardError::Store(db_err(db, e)));
    }
    let row: Option<(Vec<u8>, i16, Vec<u8>)> = sqlx::query_as(&db.s(
        "SELECT fingerprint, status, response FROM @@.idempotency_keys
         WHERE account_uid = $1 AND key = $2 AND created_at > $3 - make_interval(hours => $4::int)",
    ))
    .bind(account)
    .bind(&k.key)
    .bind(now)
    .bind(TTL_HOURS as i32)
    .fetch_optional(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    Ok(match row {
        None => Found::New,
        Some((fp, status, body)) if fp == k.fingerprint => Found::Replay(Stored {
            status: status as u16,
            body,
        }),
        Some(_) => Found::Reused,
    })
}

/// Whether a failure's answer is kept: only the board's refusals (never 5xx, 429 or the
/// key's own errors), and not a refusal that came from a race ([`from_a_race`]).
pub fn keeps(e: &BoardError) -> bool {
    e.is_refusal() && !from_a_race(e) && !temporary(e)
}

/// Stage M4a: refusals that end by themselves (the runner's pool frees up, the hold-limit
/// cooldown passes): a retry with the same key should run again, not replay them.
pub fn temporary(e: &BoardError) -> bool {
    matches!(
        e,
        BoardError::PoolFull(_)
            | BoardError::HoldCooldown(_)
            | BoardError::BudgetExhausted(_)
            | BoardError::Paused(_)
            | BoardError::BaseMissing(_)
            | BoardError::Priority("priority_window", _)
            | BoardError::Check(
                "check_queue_full" | "check_open" | "check_pair_open" | "check_pair_daily",
                _
            )
    )
}

/// A `conflict` the store raised from a unique or exclusion violation (23505 / 23P01: two
/// writes met), not from the board's state: a retry with the same key should run again. The
/// store wraps every database error's text with `model::unavailable`; its own state conflicts
/// never carry that prefix.
pub fn from_a_race(e: &BoardError) -> bool {
    matches!(e, BoardError::Store(board_store::StoreError::Conflict(m))
        if m.starts_with(&board_store::model::unavailable("")))
}

/// A savepoint before the request's work, so a refusal can be undone and its answer kept in
/// the same transaction (under the same advisory lock).
pub(crate) async fn savepoint(db: &Db, c: &mut PgConnection) -> Result<(), BoardError> {
    sqlx::query("SAVEPOINT barycenter_idempotency")
        .execute(&mut *c)
        .await
        .map(|_| ())
        .map_err(|e| BoardError::Store(db_err(db, e)))
}

pub(crate) async fn rollback_to_savepoint(db: &Db, c: &mut PgConnection) -> Result<(), BoardError> {
    sqlx::query("ROLLBACK TO SAVEPOINT barycenter_idempotency")
        .execute(&mut *c)
        .await
        .map(|_| ())
        .map_err(|e| BoardError::Store(db_err(db, e)))
}

/// Keep the answer (a row older than [`TTL_HOURS`] is replaced). An answer larger than
/// `db.idempotency_answer_max` is not kept (false).
pub(crate) async fn save(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    account: Uuid,
    k: &Keyed,
    status: u16,
    body: &[u8],
) -> Result<bool, BoardError> {
    if body.len() > db.idempotency_answer_max {
        tracing::info!(
            bytes = body.len(),
            "board: answer too large to keep for its Idempotency-Key"
        );
        return Ok(false);
    }
    sqlx::query(&db.s(
        "INSERT INTO @@.idempotency_keys (account_uid, key, fingerprint, status, response, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (account_uid, key) DO UPDATE
           SET fingerprint = EXCLUDED.fingerprint, status = EXCLUDED.status,
               response = EXCLUDED.response, created_at = EXCLUDED.created_at
           WHERE @@.idempotency_keys.created_at <= EXCLUDED.created_at - make_interval(hours => $7::int)",
    ))
    .bind(account)
    .bind(&k.key)
    .bind(&k.fingerprint[..])
    .bind(status as i16)
    .bind(body)
    .bind(now)
    .bind(TTL_HOURS as i32)
    .execute(&mut *c)
    .await
    .map_err(|e| BoardError::Store(db_err(db, e)))?;
    Ok(true)
}

/// Remove at most `batch` keys older than [`TTL_HOURS`]; returns how many.
pub async fn cleanup_step(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
    batch: i64,
) -> Result<u64, sqlx::Error> {
    let r = sqlx::query(&db.s(
        "DELETE FROM @@.idempotency_keys WHERE (account_uid, key) IN (
           SELECT account_uid, key FROM @@.idempotency_keys
           WHERE created_at <= $1 - make_interval(hours => $2::int)
           ORDER BY created_at LIMIT $3)",
    ))
    .bind(now)
    .bind(TTL_HOURS as i32)
    .bind(batch)
    .execute(&mut *c)
    .await?;
    Ok(r.rows_affected())
}

/// Every expired key, in bounded statements in the caller's transaction (`barycenter cleanup`).
pub async fn cleanup(
    db: &Db,
    c: &mut PgConnection,
    now: OffsetDateTime,
) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let n = cleanup_step(db, c, now, CLEANUP_BATCH).await?;
        total += n;
        if n < CLEANUP_BATCH as u64 {
            return Ok(total);
        }
    }
}

/// The sweeper's pass: one bounded batch in its own transaction.
pub async fn sweep(db: &Db) -> Result<u64, String> {
    let mut tx = db.pool.begin().await.map_err(|e| db.err(e))?;
    let ctx = crate::clock::Ctx::read(&mut tx, "sweeper")
        .await
        .map_err(|e| db.err(e))?;
    let n = cleanup_step(db, &mut tx, ctx.now, CLEANUP_BATCH)
        .await
        .map_err(|e| db.err(e))?;
    tx.commit().await.map_err(|e| db.err(e))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(values: &[&[u8]]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for v in values {
            m.append(HEADER, HeaderValue::from_bytes(v).unwrap());
        }
        m
    }

    #[test]
    fn keys_are_one_to_128_visible_ascii_characters_once() {
        assert_eq!(key_of(&HeaderMap::new()), Ok(None));
        assert_eq!(key_of(&h(&[b"a-1"])), Ok(Some("a-1".into())));
        let max = "~".repeat(KEY_MAX);
        assert_eq!(key_of(&h(&[max.as_bytes()])), Ok(Some(max.clone())));
        let long = "a".repeat(KEY_MAX + 1);
        for bad in [
            &b""[..],
            b"a b",
            b"a\tb",
            long.as_bytes(),
            "ключ".as_bytes(),
        ] {
            assert!(key_of(&h(&[bad])).is_err(), "{bad:?}");
        }
        assert!(key_of(&h(&[b"a", b"a"])).is_err());
    }

    #[test]
    fn the_fingerprint_covers_method_path_instance_and_body() {
        let base = fingerprint("POST", "/v1/teams/a/tasks", "r1", b"{}");
        assert_eq!(base, fingerprint("POST", "/v1/teams/a/tasks", "r1", b"{}"));
        for other in [
            fingerprint("PUT", "/v1/teams/a/tasks", "r1", b"{}"),
            fingerprint("POST", "/v1/teams/b/tasks", "r1", b"{}"),
            fingerprint("POST", "/v1/teams/a/tasks", "r2", b"{}"),
            fingerprint("POST", "/v1/teams/a/tasks", "r1", b"{} "),
            // Moving bytes between parts changes it (length prefixes).
            fingerprint("POST", "/v1/teams/a/tasksr", "1", b"{}"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn only_the_boards_refusals_are_kept() {
        use board_store::StoreError;
        for e in [
            BoardError::Store(StoreError::NotFound("x".into())),
            BoardError::Store(StoreError::Conflict("x".into())),
            BoardError::Store(StoreError::LeaseLost("x".into())),
            BoardError::Store(StoreError::Forbidden("x".into())),
            BoardError::Store(StoreError::Invalid("x".into())),
            BoardError::Discarded("x".into()),
        ] {
            assert!(keeps(&e), "{e:?}");
        }
        for e in [
            BoardError::Store(StoreError::Busy("x".into())),
            BoardError::Store(StoreError::Unavailable("x".into())),
            BoardError::Store(StoreError::Internal("x".into())),
            // A conflict from a unique violation, as the store words it.
            BoardError::Store(StoreError::Conflict(board_store::model::unavailable(
                "error returned from database: duplicate key value violates unique constraint",
            ))),
            BoardError::RateLimited(1),
            BoardError::OutcomeUnknown,
            BoardError::InProgress,
            BoardError::IdempotencyKeyReused,
            BoardError::InvalidIdempotencyKey("x".into()),
        ] {
            assert!(!keeps(&e), "{e:?}");
        }
    }

    #[test]
    fn lock_ids_differ_by_schema_account_and_key() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let base = lock_id("s", a, "k");
        assert_eq!(base, lock_id("s", a, "k"));
        for other in [
            lock_id("t", a, "k"),
            lock_id("s", b, "k"),
            lock_id("s", a, "k2"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn a_replay_carries_its_status_body_and_header() {
        let r = Stored {
            status: 404,
            body: br#"{"error":"not_found"}"#.to_vec(),
        }
        .into_response();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.headers()[REPLAYED], "true");
        assert_eq!(r.headers()["content-type"], "application/json");
    }
}
