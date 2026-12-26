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

use sqlx::PgConnection;
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// The SQL for "now" (column defaults and the clock read).
pub const DB_NOW: &str = "clock_timestamp()";

/// Microseconds to the store's milliseconds, rounding down (towards earlier time, also for
/// times before 1970), so a converted time is never later than the instant it came from.
pub fn us_to_ms(us: i64) -> i64 {
    us.div_euclid(1000)
}

/// A year as the API has always written it: four digits for 0..=9999, otherwise signed with at
/// least four.
fn year(y: i32) -> String {
    if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else {
        format!("{y:+05}")
    }
}

fn utc(t: &OffsetDateTime) -> OffsetDateTime {
    t.to_offset(UtcOffset::UTC)
}

fn date_text(t: &OffsetDateTime) -> String {
    format!(
        "{}-{:02}-{:02}",
        year(t.year()),
        u8::from(t.month()),
        t.day()
    )
}

/// A time as the API shows it: `2026-11-22T09:15:00.123456Z` (always six fractional digits).
pub fn rfc3339_us(t: &OffsetDateTime) -> String {
    let t = utc(t);
    format!(
        "{}T{:02}:{:02}:{:02}.{:06}Z",
        date_text(&t),
        t.hour(),
        t.minute(),
        t.second(),
        t.microsecond()
    )
}

/// A time as epoch microseconds, where the API wants a number (rounded down; saturating at
/// the ends of `i64`, which no stored time reaches).
pub fn epoch_us(t: &OffsetDateTime) -> i64 {
    let us = t.unix_timestamp_nanos().div_euclid(1000);
    i64::try_from(us).unwrap_or(if us < 0 { i64::MIN } else { i64::MAX })
}

/// The instant `us` epoch microseconds name; None outside the range a time can hold.
pub fn from_epoch_us(us: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(us) * 1000).ok()
}

/// The UTC calendar day of `t`.
pub fn utc_day(t: &OffsetDateTime) -> Date {
    utc(t).date()
}

/// A time as the change feed shows it: `2026-12-25T16:21:44.260Z` (always three fractional
/// digits, the rest cut off, in UTC).
pub fn rfc3339_ms(t: &OffsetDateTime) -> String {
    let t = utc(t);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        date_text(&t),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}

/// A time as artifact records show it: `2025-11-22T08:26:40.123456+00:00`. No fraction for a
/// whole second, otherwise three, six or nine digits (the fewest that keep the value); the
/// offset is always written `+00:00`.
pub fn rfc3339_auto(t: &OffsetDateTime) -> String {
    let t = utc(t);
    let n = t.nanosecond();
    let frac = if n == 0 {
        String::new()
    } else if n.is_multiple_of(1_000_000) {
        format!(".{:03}", n / 1_000_000)
    } else if n.is_multiple_of(1000) {
        format!(".{:06}", n / 1000)
    } else {
        format!(".{n:09}")
    };
    format!(
        "{}T{:02}:{:02}:{:02}{frac}+00:00",
        date_text(&t),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// A time as pages show it next to the exact value: `2025-11-22 08:26 UTC` (minutes cut off).
pub fn minute_utc(t: &OffsetDateTime) -> String {
    let t = utc(t);
    format!("{} {:02}:{:02} UTC", date_text(&t), t.hour(), t.minute())
}

/// An RFC 3339 time with any offset, as the same instant; None when `s` is not one.
///
/// Accepted: `T`, `t` or a space between date and time; any number of fraction digits (past
/// nine ignored); `Z`, `z` or `+hh:mm`/`-hh:mm` up to 23:59; a leap second `:60`, taken as the
/// next second.
pub fn parse_rfc3339(s: &str) -> Option<OffsetDateTime> {
    let b = s.as_bytes();
    let num = |from: usize, to: usize| -> Option<u32> {
        b.get(from..to)?.iter().try_fold(0u32, |n, c| {
            c.is_ascii_digit().then(|| n * 10 + u32::from(c - b'0'))
        })
    };
    let lit = |i: usize, set: &[u8]| b.get(i).is_some_and(|c| set.contains(c));
    if !(lit(4, b"-") && lit(7, b"-") && lit(10, b"Tt ") && lit(13, b":") && lit(16, b":")) {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let mut i = 19;
    let mut nanos = 0u32;
    if lit(i, b".") {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
        let kept = &b[start..i.min(start + 9)];
        nanos = kept.iter().fold(0, |n, c| n * 10 + u32::from(c - b'0'))
            * 10u32.pow(9 - kept.len() as u32);
    }
    let offset_secs: i64 = match *b.get(i)? {
        b'Z' | b'z' => {
            i += 1;
            0
        }
        sign @ (b'+' | b'-') => {
            if !lit(i + 3, b":") {
                return None;
            }
            let (oh, om) = (num(i + 1, i + 3)?, num(i + 4, i + 6)?);
            if oh > 23 || om > 59 {
                return None;
            }
            i += 6;
            let v = i64::from(oh * 3600 + om * 60);
            if sign == b'-' {
                -v
            } else {
                v
            }
        }
        _ => return None,
    };
    if i != b.len() || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let date = Date::from_calendar_date(
        i32::try_from(y).ok()?,
        Month::try_from(u8::try_from(mo).ok()?).ok()?,
        u8::try_from(d).ok()?,
    )
    .ok()?;
    let time = Time::from_hms_nano(h as u8, mi as u8, sec.min(59) as u8, nanos).ok()?;
    let leap = if sec == 60 {
        Duration::SECOND
    } else {
        Duration::ZERO
    };
    let t = PrimitiveDateTime::new(date, time)
        .checked_sub(Duration::seconds(offset_secs))?
        .checked_add(leap)?;
    Some(t.assume_utc())
}

/// A calendar date as the configuration writes it (`YYYY-MM-DD`); None when `s` is not one.
/// Whitespace before each number is skipped; the year has one to four digits or a sign and
/// any number; month and day have one or two digits.
pub fn parse_ymd(s: &str) -> Option<Date> {
    fn digits(s: &str, max: usize) -> Option<(i64, &str)> {
        let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        Some((s[..n].parse().ok()?, &s[n..]))
    }
    let s = s.trim_start();
    let (y, rest) = match s.as_bytes().first()? {
        b'+' => digits(&s[1..], usize::MAX)?,
        b'-' => digits(&s[1..], usize::MAX).map(|(v, r)| (-v, r))?,
        _ => digits(s, 4)?,
    };
    let rest = rest.strip_prefix('-')?;
    let (m, rest) = digits(rest.trim_start(), 2)?;
    let rest = rest.strip_prefix('-')?;
    let (d, rest) = digits(rest.trim_start(), 2)?;
    if !rest.is_empty() || !(-262_143..=262_142).contains(&y) {
        return None;
    }
    Date::from_calendar_date(
        i32::try_from(y).ok()?,
        Month::try_from(u8::try_from(m).ok()?).ok()?,
        u8::try_from(d).ok()?,
    )
    .ok()
}

/// A calendar date as it is shown: `2026-12-01`.
pub fn ymd(d: &Date) -> String {
    format!(
        "{}-{:02}-{:02}",
        year(d.year()),
        u8::from(d.month()),
        d.day()
    )
}

/// Read "now" from the database on `conn`. Call it as the first statement inside the
/// request's transaction, so every row the request writes can use this one reading.
pub async fn db_now(conn: &mut PgConnection) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar::<_, OffsetDateTime>(&format!("SELECT {DB_NOW}"))
        .fetch_one(conn)
        .await
}

/// What the API layer passes to the store for one request: the database's "now" and the
/// request id. Clients never supply a time (stage M1d builds requests on this).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ctx {
    /// Database clock (wall clock; see the module notes).
    pub now: OffsetDateTime,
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

    fn at(us: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(us) * 1000).unwrap()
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
            "+262143-01-01",
            "-262144-01-01",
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
