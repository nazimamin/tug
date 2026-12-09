//! Parsing and formatting of per-account end times (`accounts.<name>.ends_at`).
//!
//! Shared `ends_at` parser used by the config loader, config edits, and `tug
//! accounts ends` so the same text always resolves to the same instant.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time as CivilTime};
use jiff::tz::{Offset, TimeZone};
use tug_domain::Time;

/// Largest instant representable by ECMAScript `Date` (`8.64e15` ms).
const MAX_EPOCH_MS: i64 = 8_640_000_000_000_000;

const MINUTE_MS: i64 = 60 * 1_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Parses a numeric epoch-millisecond `ends_at` value. Returns `None` outside
/// `1..=8_640_000_000_000_000`.
#[must_use]
pub fn parse_ends_at_millis(ms: i64) -> Option<Time> {
    (1..=MAX_EPOCH_MS)
        .contains(&ms)
        .then_some(Time::from_millis(ms))
}

/// Parses an `ends_at` string in the host's local timezone.
///
/// Accepts:
/// - Positive epoch milliseconds (`1..=16` ASCII digits, up to `8.64e15`).
/// - ISO 8601 date (`YYYY-MM-DD`), interpreted as `00:00:00` in local time.
/// - ISO 8601 date-time (`YYYY-MM-DD[T ]HH:MM(:SS(.f{1,9}))?(Z|[+-]HH:MM)?`),
///   in local time when no offset is given or at the stated UTC offset.
#[must_use]
pub fn parse_ends_at_str(raw: &str) -> Option<Time> {
    parse_ends_at_str_in(raw, &TimeZone::system())
}

/// Parses an `ends_at` string using an explicit timezone for local dates and
/// offset-less date-times.
pub(crate) fn parse_ends_at_str_in(raw: &str, tz: &TimeZone) -> Option<Time> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= 16 && text.bytes().all(|b| b.is_ascii_digit()) {
        let ms = text.parse::<i64>().ok()?;
        return parse_ends_at_millis(ms);
    }
    if text.len() == 10 {
        let date = parse_iso_date(text)?;
        let dt = date.at(0, 0, 0, 0);
        let zoned = tz.to_ambiguous_zoned(dt).compatible().ok()?;
        return parse_ends_at_millis(zoned.timestamp().as_millisecond());
    }
    parse_iso_datetime(text, tz)
}

/// Formats `ends_at` for status rows and `tug accounts ends` in the host's
/// local timezone.
#[must_use]
pub fn describe_ends_at(ends_at: Time, now: Time) -> String {
    describe_ends_at_in(ends_at, now, &TimeZone::system())
}

/// Formats `ends_at` in UTC, for deterministic rendering independent of the
/// host timezone.
#[must_use]
pub fn describe_ends_at_utc(ends_at: Time, now: Time) -> String {
    describe_ends_at_in(ends_at, now, &TimeZone::UTC)
}

pub(crate) fn describe_ends_at_in(ends_at: Time, now: Time, tz: &TimeZone) -> String {
    let ms = ends_at.as_millis();
    let ts = Timestamp::from_millisecond(ms).unwrap_or(Timestamp::UNIX_EPOCH);
    let zoned = ts.to_zoned(tz.clone());
    let day = format!(
        "{:04}-{:02}-{:02}",
        zoned.year(),
        zoned.month(),
        zoned.day()
    );
    let at_midnight = zoned.hour() == 0 && zoned.minute() == 0;
    let when = if at_midnight {
        day
    } else {
        format!("{day} {:02}:{:02}", zoned.hour(), zoned.minute())
    };
    if ends_at <= now {
        return format!("{when} (ended)");
    }
    let left = ends_at.as_millis().saturating_sub(now.as_millis());
    let span = if left >= DAY_MS {
        count(left / DAY_MS, "day")
    } else if left >= HOUR_MS {
        count(left / HOUR_MS, "hour")
    } else if left >= MINUTE_MS {
        count(left / MINUTE_MS, "minute")
    } else {
        "under a minute".to_owned()
    };
    format!("{when} (in {span})")
}

fn count(n: i64, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

fn parse_digits_u32(slice: &str) -> Option<u32> {
    if slice.is_empty() || !slice.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    slice.parse::<u32>().ok()
}

fn parse_iso_date(text: &str) -> Option<Date> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = i16::try_from(parse_digits_u32(&text[0..4])?).ok()?;
    let month = i8::try_from(parse_digits_u32(&text[5..7])?).ok()?;
    let day = i8::try_from(parse_digits_u32(&text[8..10])?).ok()?;
    Date::new(year, month, day).ok()
}

fn parse_iso_datetime(text: &str, tz: &TimeZone) -> Option<Time> {
    let bytes = text.as_bytes();
    if bytes.len() < 16 || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let date = parse_iso_date(&text[0..10])?;
    let (time, tail) = parse_iso_time(&text[11..])?;
    let dt = DateTime::from_parts(date, time);
    let ts = match tail {
        "" => tz.to_ambiguous_zoned(dt).compatible().ok()?.timestamp(),
        "Z" | "z" => Offset::UTC.to_timestamp(dt).ok()?,
        offset_str => parse_iso_offset(offset_str)?.to_timestamp(dt).ok()?,
    };
    parse_ends_at_millis(ts.as_millisecond())
}

fn parse_iso_time(rest: &str) -> Option<(CivilTime, &str)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 5 || bytes[2] != b':' {
        return None;
    }
    let hour = i8::try_from(parse_digits_u32(&rest[0..2])?).ok()?;
    let minute = i8::try_from(parse_digits_u32(&rest[3..5])?).ok()?;
    let (second, subsec_nanos, tail) = parse_iso_seconds(&rest[5..])?;
    let time = CivilTime::new(hour, minute, second, subsec_nanos).ok()?;
    Some((time, tail))
}

fn parse_iso_seconds(rest: &str) -> Option<(i8, i32, &str)> {
    let Some(after_colon) = rest.strip_prefix(':') else {
        return Some((0, 0, rest));
    };
    if after_colon.len() < 2 {
        return None;
    }
    let second = i8::try_from(parse_digits_u32(&after_colon[0..2])?).ok()?;
    let (nanos, tail) = parse_iso_fraction(&after_colon[2..])?;
    Some((second, nanos, tail))
}

fn parse_iso_fraction(rest: &str) -> Option<(i32, &str)> {
    let Some(after_dot) = rest.strip_prefix('.') else {
        return Some((0, rest));
    };
    let len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=9).contains(&len) {
        return None;
    }
    let frac = parse_digits_u32(&after_dot[..len])?;
    let scale = 10_u32.pow((9 - len) as u32);
    let nanos = i32::try_from(frac.checked_mul(scale)?).ok()?;
    Some((nanos, &after_dot[len..]))
}

fn parse_iso_offset(text: &str) -> Option<Offset> {
    let bytes = text.as_bytes();
    if bytes.len() != 6 || !matches!(bytes[0], b'+' | b'-') || bytes[3] != b':' {
        return None;
    }
    let sign = if bytes[0] == b'-' { -1_i32 } else { 1_i32 };
    let hours = i32::try_from(parse_digits_u32(&text[1..3])?).ok()?;
    let minutes = i32::try_from(parse_digits_u32(&text[4..6])?).ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Offset::from_seconds(sign * (hours * 3600 + minutes * 60)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_epoch_and_date_ends_at() {
        let utc = TimeZone::UTC;
        let plus_two = TimeZone::fixed(Offset::constant(2));

        assert_eq!(
            (
                parse_ends_at_millis(0),
                parse_ends_at_millis(-100),
                parse_ends_at_millis(MAX_EPOCH_MS + 1),
                parse_ends_at_millis(1_796_188_800_000),
                parse_ends_at_str_in(" 1796188800000 ", &utc),
                parse_ends_at_str_in("0", &utc),
            ),
            (
                None,
                None,
                None,
                Some(Time::from_millis(1_796_188_800_000)),
                Some(Time::from_millis(1_796_188_800_000)),
                None,
            )
        );

        let dec1_utc = parse_ends_at_str_in("2026-12-01", &utc).unwrap();
        let dec1_plus2 = parse_ends_at_str_in("2026-12-01", &plus_two).unwrap();
        assert_eq!(
            (
                dec1_utc.as_millis() - dec1_plus2.as_millis(),
                parse_ends_at_str_in("2026-02-31", &utc),
                parse_ends_at_str_in("2026-02-29", &utc),
                parse_ends_at_str_in("2024-02-29", &utc).is_some(),
            ),
            (2 * 3_600 * 1_000, None, None, true)
        );
    }

    #[test]
    fn parses_datetime_and_rejects_loose_ends_at() {
        let utc = TimeZone::UTC;
        let plus_two = TimeZone::fixed(Offset::constant(2));

        let z = parse_ends_at_str_in("2026-12-01T09:00:00Z", &plus_two).unwrap();
        let off = parse_ends_at_str_in("2026-12-01 11:00:00+02:00", &utc).unwrap();
        assert_eq!(z, off);
        let frac = parse_ends_at_str_in("2026-12-01T09:00:00.250z", &utc).unwrap();
        assert_eq!(frac.as_millis(), z.as_millis() + 250);
        let local_dt = parse_ends_at_str_in("2026-12-01 11:00", &plus_two).unwrap();
        assert_eq!(local_dt, z);

        for bad in [
            "",
            "tomorrow",
            "Dec 1, 2026",
            "2026-12-1",
            "2026-12-01T25:00Z",
            "2026-12-01T09:00:00+25:00",
            "2026-12-01T09:00:00.1234567890Z",
            "2026-12-01T09:00UTC",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_ends_at_str_in(bad, &utc), None, "accepted {bad:?}");
        }
    }

    #[test]
    fn describes_ends_at_with_midnight_and_relative_units() {
        let utc = TimeZone::UTC;
        let target = parse_ends_at_str_in("2026-12-01", &utc).unwrap();
        assert_eq!(
            describe_ends_at_in(
                target,
                Time::from_millis(target.as_millis() - 6 * DAY_MS),
                &utc
            ),
            "2026-12-01 (in 6 days)"
        );
        assert_eq!(
            describe_ends_at_in(target, Time::from_millis(target.as_millis() - DAY_MS), &utc),
            "2026-12-01 (in 1 day)"
        );
        assert_eq!(
            describe_ends_at_in(
                target,
                Time::from_millis(target.as_millis() - 3 * HOUR_MS),
                &utc
            ),
            "2026-12-01 (in 3 hours)"
        );
        assert_eq!(
            describe_ends_at_in(
                target,
                Time::from_millis(target.as_millis() - MINUTE_MS),
                &utc
            ),
            "2026-12-01 (in 1 minute)"
        );
        assert_eq!(
            describe_ends_at_in(target, Time::from_millis(target.as_millis() - 30_000), &utc),
            "2026-12-01 (in under a minute)"
        );
        assert_eq!(
            describe_ends_at_in(target, target, &utc),
            "2026-12-01 (ended)"
        );

        let non_midnight = parse_ends_at_str_in("2026-12-01T09:30:00Z", &utc).unwrap();
        assert_eq!(
            describe_ends_at_in(
                non_midnight,
                Time::from_millis(non_midnight.as_millis() - 2 * HOUR_MS),
                &utc
            ),
            "2026-12-01 09:30 (in 2 hours)"
        );
    }
}
