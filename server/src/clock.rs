//! The database clock. Every time Barycenter records comes from PostgreSQL, never from a
//! client or from this process: computers disagree about time, the database is one clock.
//!
//! Barycenter's own time columns are `timestamptz` (microsecond resolution) with
//! `clock_timestamp()` defaults. At the API a time is RFC 3339 with exactly six fractional
//! digits in UTC ([`rfc3339_us`]), plus epoch microseconds ([`epoch_us`]) where a number is
//! wanted. The imported board store still works in epoch milliseconds; a [`Ctx`] hands it
//! [`Ctx::now_ms`], rounded down.
//!
//! **`clock_timestamp()` is wall-clock time.** It can step backwards (NTP correction, a failover
//! to another database host) and it is not commit order: a transaction that read an earlier
//! time can commit after one that read a later time. Use these times for display, metrics and
//! deadlines only; never as a cursor or to order rows (the store's `server_seq` does that).

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::PgConnection;

/// The SQL for "now" (column defaults and the clock read).
pub const DB_NOW: &str = "clock_timestamp()";

/// Microseconds to the store's milliseconds, rounding down (towards earlier time, also for
/// times before 1970), so a converted time is never later than the instant it came from.
pub fn us_to_ms(us: i64) -> i64 {
    us.div_euclid(1000)
}

/// A time as the API shows it: `2026-11-22T09:15:00.123456Z` (always six fractional digits).
pub fn rfc3339_us(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// A time as epoch microseconds, where the API wants a number.
pub fn epoch_us(t: &DateTime<Utc>) -> i64 {
    t.timestamp_micros()
}

/// Read "now" from the database on `conn`. Call it as the first statement inside the
/// request's transaction, so every row the request writes can use this one reading.
pub async fn db_now(conn: &mut PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar::<_, DateTime<Utc>>(&format!("SELECT {DB_NOW}"))
        .fetch_one(conn)
        .await
}

/// What the API layer passes to the store for one request: the database's "now" and the
/// request id. Clients never supply a time (stage M1d builds requests on this).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ctx {
    /// Database clock (wall clock; see the module notes).
    pub now: DateTime<Utc>,
    pub request_id: String,
}

impl Ctx {
    /// Read the database clock on the request's connection, as the first statement of its
    /// transaction (`&mut *tx` for a `Transaction`).
    pub async fn read(
        conn: &mut PgConnection,
        request_id: impl Into<String>,
    ) -> Result<Ctx, sqlx::Error> {
        Ok(Ctx {
            now: db_now(conn).await?,
            request_id: request_id.into(),
        })
    }

    pub fn now_us(&self) -> i64 {
        epoch_us(&self.now)
    }

    /// The same instant in the store's milliseconds.
    pub fn now_ms(&self) -> i64 {
        us_to_ms(self.now_us())
    }

    /// The store's context for this request. `host` and `instance` describe the caller as the
    /// server sees it (from its token, from M1c), never as the caller claims.
    pub fn store_ctx(&self, host: Option<String>, instance: impl Into<String>) -> board_store::Ctx {
        board_store::Ctx {
            now: self.now_ms(),
            host,
            instance: instance.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(us: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_micros(us).unwrap()
    }

    #[test]
    fn microseconds_round_down_to_milliseconds() {
        assert_eq!(us_to_ms(1_763_800_000_123_456), 1_763_800_000_123);
        assert_eq!(us_to_ms(1_763_800_000_123_999), 1_763_800_000_123);
        assert_eq!(us_to_ms(1_763_800_000_124_000), 1_763_800_000_124);
        assert_eq!(us_to_ms(0), 0);
        assert_eq!(us_to_ms(999), 0);
        // Before 1970 still rounds towards the earlier time.
        assert_eq!(us_to_ms(-1), -1);
        assert_eq!(us_to_ms(-1000), -1);
        assert_eq!(us_to_ms(-1001), -2);
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        assert_eq!(us_to_ms(i64::MAX), i64::MAX / 1000);
        assert_eq!(us_to_ms(i64::MIN), i64::MIN / 1000 - 1);
    }

    #[test]
    fn api_times_have_six_fractional_digits_in_utc() {
        assert_eq!(
            rfc3339_us(&at(1_763_800_000_123_456)),
            "2025-11-22T08:26:40.123456Z"
        );
        assert_eq!(
            rfc3339_us(&at(1_763_800_000_000_000)),
            "2025-11-22T08:26:40.000000Z"
        );
        assert_eq!(rfc3339_us(&at(1)), "1970-01-01T00:00:00.000001Z");
        assert_eq!(rfc3339_us(&at(-1)), "1969-12-31T23:59:59.999999Z");
        assert_eq!(epoch_us(&at(1_763_800_000_123_456)), 1_763_800_000_123_456);
    }

    #[test]
    fn the_store_context_carries_milliseconds_of_the_same_instant() {
        let ctx = Ctx {
            now: at(1_763_800_000_123_456),
            request_id: "req-one".into(),
        };
        assert_eq!(ctx.now_us(), 1_763_800_000_123_456);
        assert_eq!(ctx.now_ms(), 1_763_800_000_123);
        let s = ctx.store_ctx(Some("builder".into()), "instance-a");
        assert_eq!(s.now, 1_763_800_000_123);
        assert_eq!(s.host.as_deref(), Some("builder"));
        assert_eq!(s.instance, "instance-a");
    }
}
