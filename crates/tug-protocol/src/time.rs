//! UTC RFC 3339 timestamps with millisecond precision.
//!
//! Implemented directly without an external calendar crate so `tug-protocol`
//! keeps a minimal dependency footprint.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;

const MILLIS_PER_DAY: i64 = 86_400_000;
/// `0000-01-01T00:00:00.000Z`, the earliest instant representable in RFC 3339.
const MIN_UNIX_MILLIS: i64 = -62_167_219_200_000;
/// `9999-12-31T23:59:59.999Z`, the latest instant representable in RFC 3339.
const MAX_UNIX_MILLIS: i64 = 253_402_300_799_999;

/// UTC instant with millisecond precision.
///
/// Serializes as RFC 3339 UTC with exactly three fractional second digits (for
/// example `2026-11-28T09:30:00.000Z`) so lexical order matches chronological
/// order. Parses any RFC 3339 date-time with a UTC offset, truncating
/// sub-millisecond digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    /// Milliseconds since `1970-01-01T00:00:00Z`.
    millis: i64,
}

impl Timestamp {
    /// Builds a timestamp from Unix epoch milliseconds (negative values
    /// represent instants before `1970-01-01T00:00:00Z`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::TimestampOutOfRange`] if `millis` falls outside the UTC
    /// year range `0000..=9999`.
    pub fn from_unix_millis(millis: i64) -> Result<Timestamp, Error> {
        if (MIN_UNIX_MILLIS..=MAX_UNIX_MILLIS).contains(&millis) {
            Ok(Timestamp { millis })
        } else {
            Err(Error::TimestampOutOfRange)
        }
    }

    /// Builds a timestamp from Unix epoch milliseconds, clamping values outside
    /// the UTC year range `0000..=9999` to the nearest RFC 3339 bound.
    #[must_use]
    pub fn from_unix_millis_clamped(millis: i64) -> Timestamp {
        Timestamp {
            millis: millis.clamp(MIN_UNIX_MILLIS, MAX_UNIX_MILLIS),
        }
    }

    /// Returns milliseconds since `1970-01-01T00:00:00Z` (negative before the
    /// Unix epoch).
    #[must_use]
    pub fn unix_millis(self) -> i64 {
        self.millis
    }
}

/// Converts a [`SystemTime`] to a [`Timestamp`], truncating sub-millisecond
/// precision.
impl TryFrom<SystemTime> for Timestamp {
    type Error = Error;

    /// # Errors
    ///
    /// Returns [`Error::TimestampOutOfRange`] if `time` falls outside the UTC
    /// year range `0000..=9999`.
    fn try_from(time: SystemTime) -> Result<Timestamp, Error> {
        let millis = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_millis()).ok(),
            Err(before) => i64::try_from(before.duration().as_millis())
                .ok()
                .map(|millis| -millis),
        };
        millis.map_or(Err(Error::TimestampOutOfRange), Timestamp::from_unix_millis)
    }
}

impl From<Timestamp> for SystemTime {
    fn from(timestamp: Timestamp) -> SystemTime {
        let span = Duration::from_millis(timestamp.millis.unsigned_abs());
        if timestamp.millis >= 0 {
            UNIX_EPOCH + span
        } else {
            UNIX_EPOCH - span
        }
    }
}

/// Formats as canonical UTC RFC 3339 (`2026-11-28T09:30:00.000Z`).
impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = civil_from_days(self.millis.div_euclid(MILLIS_PER_DAY));
        let clock = self.millis.rem_euclid(MILLIS_PER_DAY);
        let (hour, minute) = (clock / 3_600_000, clock / 60_000 % 60);
        let (second, milli) = (clock / 1_000 % 60, clock % 1_000);
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
        )
    }
}

/// Parses an RFC 3339 date-time (`YYYY-MM-DDTHH:MM:SS`, optional fractional
/// seconds, and `Z`, `+HH:MM`, or `-HH:MM`). Lowercase `t` and `z` are
/// accepted per RFC 3339 section 5.6.
impl FromStr for Timestamp {
    type Err = Error;

    /// # Errors
    ///
    /// Returns [`Error::NotATimestamp`] if `text` is malformed or names a
    /// nonexistent date or time (including leap seconds), or
    /// [`Error::TimestampOutOfRange`] if the UTC instant falls outside
    /// `0000..=9999`.
    fn from_str(text: &str) -> Result<Timestamp, Error> {
        let local = text.as_bytes();
        let days = parse_date_days(local).ok_or(Error::NotATimestamp)?;
        let (clock, rest) =
            parse_time_millis(local.get(11..).unwrap_or_default()).ok_or(Error::NotATimestamp)?;
        let offset = parse_utc_offset_millis(rest).ok_or(Error::NotATimestamp)?;
        if !matches!(local.get(10), Some(b'T' | b't')) {
            return Err(Error::NotATimestamp);
        }
        Timestamp::from_unix_millis(days * MILLIS_PER_DAY + clock - offset)
    }
}

fn parse_date_days(text: &[u8]) -> Option<i64> {
    let year = parse_fixed_digits(text, 0, 4)?;
    let month = parse_fixed_digits(text, 5, 2)?;
    let day = parse_fixed_digits(text, 8, 2)?;
    let dashes = text.get(4) == Some(&b'-') && text.get(7) == Some(&b'-');
    let real = (1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day);
    (dashes && real).then(|| days_from_civil(year, month, day))
}

fn parse_time_millis(text: &[u8]) -> Option<(i64, &[u8])> {
    let (hour, minute, second) = (
        parse_fixed_digits(text, 0, 2)?,
        parse_fixed_digits(text, 3, 2)?,
        parse_fixed_digits(text, 6, 2)?,
    );
    let colons = text.get(2) == Some(&b':') && text.get(5) == Some(&b':');
    if !colons || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut rest = text.get(8..)?;
    let mut milli = 0;
    if let Some(fraction) = rest.strip_prefix(b".") {
        let digits = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
        // Keep up to three fractional digits as milliseconds and truncate the rest.
        let kept = fraction.get(..digits.min(3))?;
        let value = kept
            .iter()
            .fold(0, |value, c| value * 10 + i64::from(c - b'0'));
        milli = match kept.len() {
            0 => return None,
            1 => value * 100,
            2 => value * 10,
            _ => value,
        };
        rest = fraction.get(digits..)?;
    }
    Some((((hour * 60 + minute) * 60 + second) * 1_000 + milli, rest))
}

fn parse_utc_offset_millis(text: &[u8]) -> Option<i64> {
    match text {
        [b'Z' | b'z'] => Some(0),
        [sign @ (b'+' | b'-'), ..] if text.len() == 6 && text.get(3) == Some(&b':') => {
            let (hour, minute) = (
                parse_fixed_digits(text, 1, 2)?,
                parse_fixed_digits(text, 4, 2)?,
            );
            let minutes = (hour <= 23 && minute <= 59).then_some(hour * 60 + minute)?;
            Some(if *sign == b'-' { -minutes } else { minutes } * 60_000)
        }
        _ => None,
    }
}

fn parse_fixed_digits(text: &[u8], at: usize, len: usize) -> Option<i64> {
    let digits = text.get(at..at + len)?;
    digits.iter().try_fold(0_i64, |number, c| {
        c.is_ascii_digit()
            .then(|| number * 10 + i64::from(c - b'0'))
    })
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since `1970-01-01` in the proleptic Gregorian calendar using Howard
/// Hinnant's `days_from_civil` algorithm
/// (<https://howardhinnant.github.io/date_algorithms.html>).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Proleptic Gregorian `(year, month, day)` for `days` since `1970-01-01`
/// using Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        deserializer.deserialize_str(TimestampVisitor)
    }
}

/// Hand-written OpenAPI schema so [`Timestamp`] documents as an RFC 3339
/// string rather than its internal `millis` field.
#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for Timestamp {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, SchemaFormat, Type};
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::DateTime)))
            .description(Some("UTC RFC 3339 timestamp with millisecond precision."))
            .examples(["2026-11-28T09:30:00.000Z"])
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for Timestamp {}

struct TimestampVisitor;

impl Visitor<'_> for TimestampVisitor {
    type Value = Timestamp;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an RFC 3339 time")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Timestamp, E> {
        text.parse().map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().unix_millis()
    }

    fn shown(millis: i64) -> String {
        Timestamp::from_unix_millis(millis).unwrap().to_string()
    }

    /// Canonical UTC RFC 3339 output with millisecond precision.
    const WRITTEN: [(i64, &str); 7] = [
        (0, "1970-01-01T00:00:00.000Z"),
        (1_795_858_200_000, "2026-11-28T09:30:00.000Z"),
        (1_709_251_199_999, "2024-02-29T23:59:59.999Z"),
        (-1, "1969-12-31T23:59:59.999Z"),
        (-14_182_940_000, "1969-07-20T20:17:40.000Z"),
        (MIN_UNIX_MILLIS, "0000-01-01T00:00:00.000Z"),
        (MAX_UNIX_MILLIS, "9999-12-31T23:59:59.999Z"),
    ];

    /// Accepted RFC 3339 inputs with varied offsets, casing, and fractional
    /// second precision.
    const READ: [(&str, i64); 8] = [
        ("2026-11-28T09:30:00Z", 1_795_858_200_000),
        ("2026-11-28t10:30:00+01:00", 1_795_858_200_000),
        ("2026-11-28T04:00:00-05:30", 1_795_858_200_000),
        ("2026-11-28T09:30:00.5z", 1_795_858_200_500),
        ("2026-11-28T09:30:00.05Z", 1_795_858_200_050),
        ("2026-11-28T09:30:00.123999Z", 1_795_858_200_123),
        ("2000-03-01T00:00:00Z", 951_868_800_000),
        // 2000 is divisible by 400 (leap year). 1900 is not.
        ("2000-02-29T00:00:00Z", 951_782_400_000),
    ];

    /// Malformed RFC 3339 strings and invalid calendar dates or times.
    const WRONG: [&str; 19] = [
        "",
        "2026-11-28",
        "2026-11-28T09:30:00",
        "2026-11-28 09:30:00Z",
        "2026-11-28T09:30Z",
        "2026-11-28T09:30:00.Z",
        "2026-11-28T09:30:00ZZ",
        "2026-11-28T09:30:00+0100",
        "2026-11-28T24:00:00Z",
        "2026-11-28T09:60:00Z",
        "2026-12-31T23:59:60Z",
        "2026-02-29T00:00:00Z",
        "1900-02-29T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-00-01T00:00:00Z",
        "2026-11-00T00:00:00Z",
        "+2026-11-28T09:30:00Z",
        "2026-1a-28T09:30:00Z",
        "2026-11-28T09:30:00+24:00",
    ];

    /// Syntactically valid RFC 3339 strings whose UTC instant falls outside
    /// `0000..=9999`.
    const OUT_OF_RANGE: [&str; 2] = ["9999-12-31T23:59:59-01:00", "0000-01-01T00:00:00+00:01"];

    #[test]
    fn a_timestamp_is_rfc_3339_in_utc() {
        for (millis, text) in WRITTEN {
            assert_eq!(shown(millis), text);
            assert_eq!(at(text), millis);
        }
        for (text, millis) in READ {
            assert_eq!(at(text), millis, "{text}");
        }
        for (wrong, error) in WRONG
            .map(|text| (text, Error::NotATimestamp))
            .into_iter()
            .chain(OUT_OF_RANGE.map(|text| (text, Error::TimestampOutOfRange)))
        {
            assert_eq!(wrong.parse::<Timestamp>(), Err(error), "{wrong}");
        }
        assert_eq!(
            Timestamp::from_unix_millis(MAX_UNIX_MILLIS + 1),
            Err(Error::TimestampOutOfRange)
        );
    }

    #[test]
    fn from_unix_millis_clamped_bounds_to_rfc_3339_range() {
        assert_eq!(
            Timestamp::from_unix_millis_clamped(i64::MIN).to_string(),
            "0000-01-01T00:00:00.000Z"
        );
        assert_eq!(
            Timestamp::from_unix_millis_clamped(i64::MAX).to_string(),
            "9999-12-31T23:59:59.999Z"
        );
        assert_eq!(
            Timestamp::from_unix_millis_clamped(1_795_858_200_000).to_string(),
            "2026-11-28T09:30:00.000Z"
        );
    }

    #[test]
    fn on_the_wire_a_timestamp_is_a_json_string() {
        let moment = Timestamp::from_unix_millis(1_795_858_200_000).unwrap();
        let json = serde_json::to_string(&moment).unwrap();
        assert_eq!(json, "\"2026-11-28T09:30:00.000Z\"");
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), moment);
        assert!(serde_json::from_str::<Timestamp>("1795858200000").is_err());
    }

    #[test]
    fn every_moment_reads_back_as_itself_across_the_whole_range() {
        let mut millis = MIN_UNIX_MILLIS;
        while millis <= MAX_UNIX_MILLIS {
            assert_eq!(at(&shown(millis)), millis);
            millis += 9_876_543_210_987;
        }
    }

    #[test]
    fn the_systems_time_converts_both_ways_on_either_side_of_1970() {
        for millis in [
            0,
            1_795_858_200_123,
            -14_182_940_000,
            MIN_UNIX_MILLIS,
            MAX_UNIX_MILLIS,
        ] {
            let moment = Timestamp::from_unix_millis(millis).unwrap();
            assert_eq!(Timestamp::try_from(SystemTime::from(moment)), Ok(moment));
        }
        let sub_milli = UNIX_EPOCH + Duration::from_micros(1_500);
        assert_eq!(
            Timestamp::try_from(sub_milli).map(Timestamp::unix_millis),
            Ok(1)
        );
    }
}
