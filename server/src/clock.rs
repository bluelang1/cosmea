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

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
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

/// A time as the change feed shows it: `2026-12-25T16:21:44.260Z` (always three fractional
/// digits, the rest cut off, in UTC).
pub fn rfc3339_ms(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A time as artifact records show it: `2025-11-22T08:26:40.123456+00:00`. No fraction for a
/// whole second, otherwise three, six or nine digits (the fewest that keep the value); the
/// offset is always written `+00:00`.
pub fn rfc3339_auto(t: &DateTime<Utc>) -> String {
    t.to_rfc3339()
}

/// A time as pages show it next to the exact value: `2025-11-22 08:26 UTC` (minutes cut off).
pub fn minute_utc(t: &DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// An RFC 3339 time with any offset, as the same instant; None when `s` is not one.
pub fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// A calendar date as the configuration writes it (`YYYY-MM-DD`); None when `s` is not one.
pub fn parse_ymd(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// A calendar date as it is shown: `2026-12-01`.
pub fn ymd(d: &NaiveDate) -> String {
    d.to_string()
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

    fn us_text(s: &str) -> Option<String> {
        parse_rfc3339(s).map(|t| rfc3339_us(&t))
    }

    #[test]
    fn change_feed_times_have_three_fractional_digits_in_utc() {
        assert_eq!(
            rfc3339_ms(&at(1_763_800_000_123_456)),
            "2025-11-22T08:26:40.123Z"
        );
        assert_eq!(
            rfc3339_ms(&at(1_763_800_000_999_999)),
            "2025-11-22T08:26:40.999Z"
        );
        assert_eq!(rfc3339_ms(&at(0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(&at(-1)), "1969-12-31T23:59:59.999Z");
        let t = parse_rfc3339("2026-12-25T16:21:44.260Z").unwrap();
        assert_eq!(rfc3339_ms(&t), "2026-12-25T16:21:44.260Z");
    }

    #[test]
    fn artifact_times_keep_the_fewest_digits_and_a_written_offset() {
        assert_eq!(rfc3339_auto(&at(0)), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            rfc3339_auto(&at(1_763_800_000_000_000)),
            "2025-11-22T08:26:40+00:00"
        );
        assert_eq!(
            rfc3339_auto(&at(1_763_800_000_120_000)),
            "2025-11-22T08:26:40.120+00:00"
        );
        assert_eq!(
            rfc3339_auto(&at(1_763_800_000_123_456)),
            "2025-11-22T08:26:40.123456+00:00"
        );
        assert_eq!(rfc3339_auto(&at(1)), "1970-01-01T00:00:00.000001+00:00");
        assert_eq!(rfc3339_auto(&at(-1)), "1969-12-31T23:59:59.999999+00:00");
        let t = parse_rfc3339("2026-12-25T16:21:44.123456789Z").unwrap();
        assert_eq!(rfc3339_auto(&t), "2026-12-25T16:21:44.123456789+00:00");
    }

    #[test]
    fn years_outside_four_digits_are_written_with_a_sign() {
        // 10000-01-01T00:00:00Z and one microsecond before 0000-01-01T00:00:00Z.
        let late = at(253_402_300_800_000_000);
        let early = at(-62_167_219_200_000_001);
        assert_eq!(rfc3339_us(&late), "+10000-01-01T00:00:00.000000Z");
        assert_eq!(rfc3339_us(&early), "-0001-12-31T23:59:59.999999Z");
        assert_eq!(rfc3339_ms(&late), "+10000-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_auto(&late), "+10000-01-01T00:00:00+00:00");
        assert_eq!(minute_utc(&late), "+10000-01-01 00:00 UTC");
        assert_eq!(minute_utc(&early), "-0001-12-31 23:59 UTC");
        // The latest four-digit local time west of UTC is a five-digit UTC year.
        assert_eq!(
            us_text("9999-12-31T23:59:59-05:00").as_deref(),
            Some("+10000-01-01T04:59:59.000000Z")
        );
        assert_eq!(
            us_text("0000-01-01T00:00:00+01:00").as_deref(),
            Some("-0001-12-31T23:00:00.000000Z")
        );
        assert_eq!(epoch_us(&late), 253_402_300_800_000_000);
    }

    #[test]
    fn page_times_show_utc_minutes() {
        assert_eq!(
            minute_utc(&at(1_763_800_000_123_456)),
            "2025-11-22 08:26 UTC"
        );
        assert_eq!(minute_utc(&at(-1)), "1969-12-31 23:59 UTC");
        assert_eq!(minute_utc(&at(0)), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn rfc3339_input_in_every_accepted_form_parses_to_the_same_instant() {
        let utc = Some("2026-12-25T16:21:44.000000Z".to_string());
        assert_eq!(us_text("2026-12-25T16:21:44Z"), utc);
        assert_eq!(us_text("2026-12-25t16:21:44z"), utc);
        assert_eq!(us_text("2026-12-25 16:21:44Z"), utc);
        assert_eq!(us_text("2026-12-25T16:21:44+00:00"), utc);
        assert_eq!(us_text("2026-12-25T16:21:44-00:00"), utc);
        assert_eq!(us_text("2026-12-26T01:21:44+09:00"), utc);
        assert_eq!(us_text("2026-12-25T11:21:44-05:00"), utc);
        assert_eq!(us_text("2026-12-26T16:20:44+23:59"), utc);
        assert_eq!(
            us_text("2026-12-25T16:21:44.260Z").as_deref(),
            Some("2026-12-25T16:21:44.260000Z")
        );
        assert_eq!(
            us_text("2026-12-25T16:21:44.5Z").as_deref(),
            Some("2026-12-25T16:21:44.500000Z")
        );
        assert_eq!(
            us_text("2026-12-25T16:21:44.123456789Z").as_deref(),
            Some("2026-12-25T16:21:44.123456Z")
        );
        assert_eq!(
            us_text("2026-12-25T16:21:44.1234567891Z").as_deref(),
            Some("2026-12-25T16:21:44.123456Z")
        );
        assert_eq!(
            us_text("1969-12-31T23:59:59.999999Z").as_deref(),
            Some("1969-12-31T23:59:59.999999Z")
        );
        // A leap second is accepted (as an instant within a second of 23:59:59).
        assert!(parse_rfc3339("2016-12-31T23:59:60Z").is_some());
        // Its epoch value is the next second's, at the end of a month or anywhere else.
        let epoch = |s: &str| parse_rfc3339(s).map(|t| epoch_us(&t));
        assert_eq!(epoch("2016-12-31T23:59:60Z"), epoch("2017-01-01T00:00:00Z"));
        assert_eq!(
            epoch("2026-12-25T16:21:60.5Z"),
            epoch("2026-12-25T16:22:00.5Z")
        );
    }

    #[test]
    fn text_that_is_not_an_rfc3339_time_is_refused() {
        for s in [
            "",
            "2026-12-25",
            "2026-12-25T16:21Z",
            "2026-12-25T16:21:44",
            "2026-12-25T16:21:44+0900",
            "2026-12-25T16:21:44.Z",
            " 2026-12-25T16:21:44Z",
            "2026-12-25T16:21:44Z ",
            "2026-02-30T00:00:00Z",
            "2026-12-25T24:00:00Z",
            "+2026-12-25T16:21:44Z",
            "26-12-25T16:21:44Z",
            "1766679704",
            "2026-12-25X16:21:44Z",
            "2026-12-25T16:21:44+24:00",
            "2026-12-25T16:21:44+09:60",
            "2026-12-25T16:21:61Z",
        ] {
            assert_eq!(parse_rfc3339(s), None, "{s:?}");
        }
    }

    #[test]
    fn configuration_dates_parse_and_show_as_year_month_day() {
        let d = parse_ymd("2026-12-01").unwrap();
        assert_eq!(ymd(&d), "2026-12-01");
        assert_eq!(
            parse_ymd("2026-1-5").map(|d| ymd(&d)).as_deref(),
            Some("2026-01-05")
        );
        assert_eq!(
            parse_ymd("0999-12-01").map(|d| ymd(&d)).as_deref(),
            Some("0999-12-01")
        );
        assert_eq!(
            parse_ymd("26-12-01").map(|d| ymd(&d)).as_deref(),
            Some("0026-12-01")
        );
        assert_eq!(
            parse_ymd("+2026-12-01").map(|d| ymd(&d)).as_deref(),
            Some("2026-12-01")
        );
        assert_eq!(
            parse_ymd("2026- 12- 1").map(|d| ymd(&d)).as_deref(),
            Some("2026-12-01")
        );
        for s in [
            "",
            "2026-02-30",
            "2026-13-01",
            "2026-12-01x",
            "2026/12/01",
            "20261201",
            "2026-012-01",
            "12026-12-01",
        ] {
            assert_eq!(parse_ymd(s), None, "{s:?}");
        }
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
