//! Scheduled keep-warm rules (`pool.warmup_schedule`), DST-safe via `jiff`.
//! - `reset` mode: daily target reset wall time `HH:MM` in an IANA timezone,
//!   warming 5 hours earlier (`reset_at - 5h`). Skips nonexistent DST spring-
//!   forward wall times and chooses the earlier instant on fall-back folds.
//! - `rolling` mode: fixed 5-hour cadence anchored to `anchor_reset_at`, whose
//!   local wall time in `timezone` must equal `reset_time:00` (exact minute).

use jiff::civil::{Date, DateTime, Time as CivilTime};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{Timestamp, Zoned};
use tug_domain::Time;

/// Five-hour Anthropic session window in milliseconds.
pub const WARMUP_WINDOW_MS: i64 = 5 * 60 * 60 * 1_000;
/// Near-reset deferral tolerance in milliseconds.
pub const ROLLING_NEAR_RESET_TOLERANCE_MS: i64 = 2 * 60 * 1_000;
/// Post-reset buffer in milliseconds.
pub const ROLLING_POST_RESET_BUFFER_MS: i64 = 10 * 1_000;
/// Minimum non-zero interval for `pool.warmup_seconds`.
pub const WARMUP_MIN_SECONDS: u32 = 60;
/// Maximum interval for `pool.warmup_seconds` (7 days).
pub const WARMUP_MAX_SECONDS: u32 = 7 * 24 * 60 * 60;

/// Keep-warm schedule mode (`pool.warmup_schedule.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WarmupScheduleMode {
    /// Daily target reset wall time (`reset_time` in `timezone`).
    Reset,
    /// Fixed 5-hour cadence anchored to `anchor_reset_at`.
    Rolling,
}

impl WarmupScheduleMode {
    /// Canonical TOML / JSON word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            WarmupScheduleMode::Reset => "reset",
            WarmupScheduleMode::Rolling => "rolling",
        }
    }
}

/// Persisted `pool.warmup_schedule` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WarmupSchedule {
    /// Daily `reset` or 5-hour `rolling`.
    pub mode: WarmupScheduleMode,
    /// Target reset wall time formatted as `HH:MM` (`00:00`..=`23:59`).
    pub reset_time: String,
    /// Canonical IANA timezone name (e.g. `"America/New_York"` or `"UTC"`).
    pub timezone: String,
    /// Required for `Rolling`, forbidden for `Reset`: ISO-8601 UTC instant of
    /// the anchor reset matching `reset_time` in `timezone`.
    pub anchor_reset_at: Option<String>,
}

/// Resolved next occurrence of a [`WarmupSchedule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWarmupSchedule {
    /// Daily `reset` or 5-hour `rolling`.
    pub mode: WarmupScheduleMode,
    /// IANA timezone name.
    pub timezone: String,
    /// Target reset wall time (`HH:MM`).
    pub reset_time: String,
    /// Local wall time of the warm-up (`HH:MM`), set in `Reset` mode.
    pub warmup_time: Option<String>,
    /// Anchor reset timestamp (ISO-8601 UTC), set in `Rolling` mode.
    pub anchor_reset_at: Option<String>,
    /// Anchor reset epoch time, set in `Rolling` mode.
    pub anchor_reset_time: Option<Time>,
    /// Fixed cadence in seconds (`18_000`), set in `Rolling` mode.
    pub cadence_seconds: Option<u32>,
    /// Anthropic quota window length in seconds (`18_000`).
    pub window_seconds: u32,
    /// Near-reset deferral window in seconds (`120`), set in `Rolling` mode.
    pub near_reset_tolerance_seconds: Option<u32>,
    /// Post-reset delay in seconds (`10`), set in `Rolling` mode.
    pub post_reset_buffer_seconds: Option<u32>,
    /// Next scheduled warm-up instant.
    pub next_warmup_at: Time,
    /// Expected 5-hour reset instant after that warm-up.
    pub next_target_reset_at: Time,
}

/// Validates a `HH:MM` wall time in `00:00..=23:59`.
#[must_use]
pub fn parse_hh_mm(raw: &str) -> Option<(i8, i8, String)> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return None;
    }
    let hour: u8 = raw.get(0..2)?.parse().ok()?;
    let minute: u8 = raw.get(3..5)?.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((
        i8::try_from(hour).ok()?,
        i8::try_from(minute).ok()?,
        format!("{hour:02}:{minute:02}"),
    ))
}

/// Validates an IANA timezone name using `jiff` and returns its canonical name
/// alongside the [`TimeZone`].
fn parse_timezone(raw: &str) -> Result<(String, TimeZone), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("timezone is required".to_owned());
    }
    let tz = TimeZone::get(trimmed).map_err(|_| format!("invalid IANA timezone: {trimmed}"))?;
    let name = tz.iana_name().unwrap_or(trimmed).to_owned();
    Ok((name, tz))
}

/// Resolves a local wall date and time in `tz` to an exact UTC instant.
///
/// Nonexistent spring-forward DST gap times return `None`. Ambiguous fall-back
/// fold times pick the earlier instant.
fn local_instant(date: Date, hour: i8, minute: i8, tz: &TimeZone) -> Option<Time> {
    let dt = DateTime::new(date.year(), date.month(), date.day(), hour, minute, 0, 0).ok()?;
    let amb = tz.to_ambiguous_timestamp(dt);
    let ts = match amb.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset.to_timestamp(dt).ok()?,
        AmbiguousOffset::Fold { before, .. } => before.to_timestamp(dt).ok()?,
        AmbiguousOffset::Gap { .. } => return None,
    };
    Some(Time::from_millis(ts.as_millisecond()))
}

fn format_utc_iso(time: Time) -> String {
    match Timestamp::from_millisecond(time.as_millis()) {
        Ok(ts) => {
            let dt = ts.to_zoned(TimeZone::UTC).datetime();
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second(),
                dt.subsec_nanosecond() / 1_000_000,
            )
        }
        Err(_) => "1970-01-01T00:00:00.000Z".to_owned(),
    }
}

fn local_zoned(time: Time, tz: &TimeZone) -> Option<Zoned> {
    Timestamp::from_millisecond(time.as_millis())
        .ok()
        .map(|ts| ts.to_zoned(tz.clone()))
}

fn format_hh_mm(time: Time, tz: &TimeZone) -> String {
    local_zoned(time, tz).map_or_else(
        || "00:00".to_owned(),
        |z| format!("{:02}:{:02}", z.hour(), z.minute()),
    )
}

fn format_offset_label(offset: Offset) -> String {
    let total = offset.seconds();
    if total == 0 {
        return "UTC".to_owned();
    }
    let sign = if total >= 0 { '+' } else { '-' };
    let abs = total.unsigned_abs();
    let hours = abs / 3600;
    let mins = (abs % 3600) / 60;
    format!("UTC{sign}{hours:02}:{mins:02}")
}

fn format_local_datetime(time: Time, tz: &TimeZone) -> String {
    local_zoned(time, tz).map_or_else(
        || "1970-01-01 00:00".to_owned(),
        |z| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                z.year(),
                z.month(),
                z.day(),
                z.hour(),
                z.minute()
            )
        },
    )
}

fn format_zoned_instant(time: Time, tz: &TimeZone, tz_name: &str) -> String {
    let label = local_zoned(time, tz)
        .map(|z| format_offset_label(z.offset()))
        .unwrap_or_else(|| "UTC".to_owned());
    format!(
        "{} {} ({}; {})",
        format_local_datetime(time, tz),
        tz_name,
        label,
        format_utc_iso(time)
    )
}

/// Creates a persisted rolling schedule anchored to the next attainable reset
/// whose warm-up (`reset_at - 5h`) is strictly in the future.
///
/// # Errors
///
/// Returns a human-readable validation error if `reset_time` or `timezone` is
/// invalid, or if no valid occurrence exists within 370 days.
pub fn create_rolling_warmup_schedule(
    reset_time: &str,
    timezone: &str,
    now: Time,
) -> Result<WarmupSchedule, String> {
    let (hour, minute, normalized_time) = parse_hh_mm(reset_time)
        .ok_or_else(|| "reset time must use HH:MM in the 00:00-23:59 range".to_owned())?;
    let (tz_name, tz) = parse_timezone(timezone)?;
    let today = local_zoned(now, &tz)
        .ok_or_else(|| "invalid clock timestamp".to_owned())?
        .date();
    for offset in 0..370_i64 {
        let Ok(date) = today.checked_add(jiff::Span::new().days(offset)) else {
            break;
        };
        let Some(reset_at) = local_instant(date, hour, minute, &tz) else {
            continue;
        };
        if reset_at.as_millis() - WARMUP_WINDOW_MS <= now.as_millis() {
            continue;
        }
        return Ok(WarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            reset_time: normalized_time,
            timezone: tz_name,
            anchor_reset_at: Some(format_utc_iso(reset_at)),
        });
    }
    Err("could not resolve the rolling reset anchor".to_owned())
}

/// Validates a [`WarmupSchedule`] and checks that its fields are mutually
/// consistent.
///
/// `reset` mode forbids `anchor_reset_at`. `rolling` mode requires an
/// `anchor_reset_at` matching `reset_time:00` in `timezone`.
///
/// # Errors
///
/// Returns a human-readable error string on invalid fields.
pub fn validate_warmup_schedule(schedule: &WarmupSchedule) -> Result<WarmupSchedule, String> {
    let (hour, minute, normalized_time) = parse_hh_mm(&schedule.reset_time)
        .ok_or_else(|| "reset time must use HH:MM in the 00:00-23:59 range".to_owned())?;
    let (tz_name, tz) = parse_timezone(&schedule.timezone)?;
    match schedule.mode {
        WarmupScheduleMode::Reset => {
            if schedule.anchor_reset_at.is_some() {
                return Err("reset schedule must not set anchor_reset_at".to_owned());
            }
            Ok(WarmupSchedule {
                mode: WarmupScheduleMode::Reset,
                reset_time: normalized_time,
                timezone: tz_name,
                anchor_reset_at: None,
            })
        }
        WarmupScheduleMode::Rolling => {
            let anchor_raw = schedule
                .anchor_reset_at
                .as_deref()
                .ok_or_else(|| "rolling schedule requires anchor_reset_at".to_owned())?;
            let ts: Timestamp = anchor_raw.parse().map_err(|_| {
                "rolling schedule requires a valid ISO-8601 anchor_reset_at".to_owned()
            })?;
            let ms = ts.as_millisecond();
            let local = ts.to_zoned(tz);
            let target = CivilTime::new(hour, minute, 0, 0).map_err(|e| e.to_string())?;
            if local.time() != target || ms.rem_euclid(60_000) != 0 {
                return Err(format!(
                    "anchor_reset_at must match {normalized_time} {tz_name}"
                ));
            }
            Ok(WarmupSchedule {
                mode: WarmupScheduleMode::Rolling,
                reset_time: normalized_time,
                timezone: tz_name,
                anchor_reset_at: Some(format_utc_iso(Time::from_millis(ms))),
            })
        }
    }
}

/// Resolves a [`WarmupSchedule`] into its next future warm-up occurrence at
/// `now`.
///
/// # Errors
///
/// Returns a human-readable validation error if the schedule is malformed or
/// cannot be resolved within 370 days.
pub fn resolve_warmup_schedule(
    schedule: &WarmupSchedule,
    now: Time,
) -> Result<ResolvedWarmupSchedule, String> {
    let valid = validate_warmup_schedule(schedule)?;
    let (hour, minute, _) = parse_hh_mm(&valid.reset_time)
        .ok_or_else(|| "reset time must use HH:MM in the 00:00-23:59 range".to_owned())?;
    let (_, tz) = parse_timezone(&valid.timezone)?;

    if valid.mode == WarmupScheduleMode::Rolling {
        let anchor_str = valid
            .anchor_reset_at
            .as_deref()
            .ok_or_else(|| "rolling schedule requires anchor_reset_at".to_owned())?;
        let anchor_ts: Timestamp = anchor_str
            .parse()
            .map_err(|_| "rolling schedule requires a valid anchor_reset_at".to_owned())?;
        let anchor_ms = anchor_ts.as_millisecond();
        let anchor_warmup_ms = anchor_ms - WARMUP_WINDOW_MS;
        let elapsed = now.as_millis() - anchor_warmup_ms;
        let steps = if elapsed < 0 {
            0
        } else {
            elapsed.div_euclid(WARMUP_WINDOW_MS) + 1
        };
        let next_warmup_ms = anchor_warmup_ms + steps * WARMUP_WINDOW_MS;
        let window_secs = u32::try_from(WARMUP_WINDOW_MS / 1_000).unwrap_or(18_000);
        return Ok(ResolvedWarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            timezone: valid.timezone,
            reset_time: valid.reset_time,
            warmup_time: None,
            anchor_reset_at: valid.anchor_reset_at,
            anchor_reset_time: Some(Time::from_millis(anchor_ms)),
            cadence_seconds: Some(window_secs),
            window_seconds: window_secs,
            near_reset_tolerance_seconds: Some(
                u32::try_from(ROLLING_NEAR_RESET_TOLERANCE_MS / 1_000).unwrap_or(120),
            ),
            post_reset_buffer_seconds: Some(
                u32::try_from(ROLLING_POST_RESET_BUFFER_MS / 1_000).unwrap_or(10),
            ),
            next_warmup_at: Time::from_millis(next_warmup_ms),
            next_target_reset_at: Time::from_millis(next_warmup_ms + WARMUP_WINDOW_MS),
        });
    }

    let today = local_zoned(now, &tz)
        .ok_or_else(|| "invalid clock timestamp".to_owned())?
        .date();
    for offset in 0..370_i64 {
        let Ok(date) = today.checked_add(jiff::Span::new().days(offset)) else {
            break;
        };
        let Some(reset_at) = local_instant(date, hour, minute, &tz) else {
            continue;
        };
        let warmup_ms = reset_at.as_millis() - WARMUP_WINDOW_MS;
        if warmup_ms <= now.as_millis() {
            continue;
        }
        let warmup_at = Time::from_millis(warmup_ms);
        let window_secs = u32::try_from(WARMUP_WINDOW_MS / 1_000).unwrap_or(18_000);
        return Ok(ResolvedWarmupSchedule {
            mode: WarmupScheduleMode::Reset,
            timezone: valid.timezone.clone(),
            reset_time: valid.reset_time,
            warmup_time: Some(format_hh_mm(warmup_at, &tz)),
            anchor_reset_at: None,
            anchor_reset_time: None,
            cadence_seconds: None,
            window_seconds: window_secs,
            near_reset_tolerance_seconds: None,
            post_reset_buffer_seconds: None,
            next_warmup_at: warmup_at,
            next_target_reset_at: reset_at,
        });
    }
    Err("could not resolve the next warm-up occurrence".to_owned())
}

/// Formats a human confirmation block for a saved schedule.
///
/// # Errors
///
/// Returns an error if the schedule is invalid.
pub fn format_warmup_schedule_confirmation(
    schedule: &WarmupSchedule,
    now: Time,
) -> Result<String, String> {
    let resolved = resolve_warmup_schedule(schedule, now)?;
    let (_, tz) = parse_timezone(&resolved.timezone)?;
    if resolved.mode == WarmupScheduleMode::Rolling {
        let anchor = resolved.anchor_reset_time.unwrap_or(now);
        let tol_mins = resolved.near_reset_tolerance_seconds.unwrap_or(120) / 60;
        let buf_secs = resolved.post_reset_buffer_seconds.unwrap_or(10);
        return Ok([
            "Rolling warm-up schedule saved".to_owned(),
            format!(
                "Reset anchor:   {}",
                format_zoned_instant(anchor, &tz, &resolved.timezone)
            ),
            "Cadence:        every 5 hours (Anthropic-defined)".to_owned(),
            format!("Near reset:     wait up to {tol_mins} minutes; warm {buf_secs}s after reset"),
            format!(
                "Next warm-up:   {}",
                format_zoned_instant(resolved.next_warmup_at, &tz, &resolved.timezone)
            ),
            format!(
                "Expected reset: {}",
                format_zoned_instant(resolved.next_target_reset_at, &tz, &resolved.timezone)
            ),
            "Missed runs:    skipped".to_owned(),
        ]
        .join("\n"));
    }
    let reset_offset = local_zoned(resolved.next_target_reset_at, &tz)
        .map(|z| format_offset_label(z.offset()))
        .unwrap_or_else(|| "UTC".to_owned());
    let warmup_utc = format_hh_mm(resolved.next_warmup_at, &TimeZone::UTC);
    let warmup_local = resolved
        .warmup_time
        .clone()
        .unwrap_or_else(|| format_hh_mm(resolved.next_warmup_at, &tz));
    Ok([
        "Warm-up schedule saved".to_owned(),
        format!(
            "Target reset:   daily at {} {} ({})",
            resolved.reset_time, resolved.timezone, reset_offset
        ),
        format!(
            "Warm-up:        daily at {} {} ({} UTC)",
            warmup_local, resolved.timezone, warmup_utc
        ),
        "Quota window:   5 hours (Anthropic-defined)".to_owned(),
        format!(
            "Next warm-up:   {} {}",
            format_local_datetime(resolved.next_warmup_at, &tz),
            resolved.timezone
        ),
        format!(
            "Expected reset: {} {}",
            format_local_datetime(resolved.next_target_reset_at, &tz),
            resolved.timezone
        ),
        "Missed runs:    skipped".to_owned(),
    ]
    .join("\n"))
}

/// Returns the system's local IANA timezone name (or `"UTC"` if unavailable).
#[must_use]
pub fn local_timezone_name() -> String {
    TimeZone::system().iana_name().unwrap_or("UTC").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(iso: &str) -> Time {
        let ts: Timestamp = iso.parse().unwrap();
        Time::from_millis(ts.as_millisecond())
    }

    #[test]
    fn daily_reset_resolves_five_hours_earlier_and_skips_dst_gap() {
        // 2026-03-08 is US spring-forward day in America/New_York (02:00 -> 03:00).
        // 02:30 does not exist on 2026-03-08, so resolving just before it skips to 2026-03-09.
        let sched = WarmupSchedule {
            mode: WarmupScheduleMode::Reset,
            reset_time: "02:30".to_owned(),
            timezone: "America/New_York".to_owned(),
            anchor_reset_at: None,
        };
        let now = ms("2026-03-07T23:00:00Z"); // 18:00 EST on Mar 7
        let resolved = resolve_warmup_schedule(&sched, now).unwrap();
        assert_eq!(resolved.next_target_reset_at, ms("2026-03-09T06:30:00Z"));
        assert_eq!(resolved.next_warmup_at, ms("2026-03-09T01:30:00Z"));
    }

    #[test]
    fn daily_reset_picks_earlier_instant_on_dst_fallback_fold() {
        // 2026-11-01 is US fall-back day in America/New_York (01:30 happens twice: EDT UTC-4 and EST UTC-5).
        let sched = WarmupSchedule {
            mode: WarmupScheduleMode::Reset,
            reset_time: "01:30".to_owned(),
            timezone: "America/New_York".to_owned(),
            anchor_reset_at: None,
        };
        let now = ms("2026-10-31T23:00:00Z");
        let resolved = resolve_warmup_schedule(&sched, now).unwrap();
        // Earlier 01:30 EDT = 05:30Z, warm-up 5h earlier = 00:30Z.
        assert_eq!(resolved.next_target_reset_at, ms("2026-11-01T05:30:00Z"));
        assert_eq!(resolved.next_warmup_at, ms("2026-11-01T00:30:00Z"));
    }

    #[test]
    fn rolling_schedule_anchors_and_advances_in_five_hour_steps() {
        let now = ms("2026-12-02T12:00:00Z");
        let sched = create_rolling_warmup_schedule("18:00", "UTC", now).unwrap();
        assert_eq!(
            sched.anchor_reset_at.as_deref(),
            Some("2026-12-02T18:00:00.000Z")
        );
        let r1 = resolve_warmup_schedule(&sched, now).unwrap();
        assert_eq!(r1.next_warmup_at, ms("2026-12-02T13:00:00Z"));
        // After 13:00Z passes, next occurrence is 18:00Z (5h later).
        let r2 = resolve_warmup_schedule(&sched, ms("2026-12-02T13:00:00Z")).unwrap();
        assert_eq!(r2.next_warmup_at, ms("2026-12-02T18:00:00Z"));
        let conf = format_warmup_schedule_confirmation(&sched, now).unwrap();
        assert!(conf.contains("Rolling warm-up schedule saved"));
    }

    #[test]
    fn rejects_mismatched_anchor_and_reset_with_anchor() {
        let bad_rolling = WarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            reset_time: "18:00".to_owned(),
            timezone: "UTC".to_owned(),
            anchor_reset_at: Some("2026-12-02T17:00:00Z".to_owned()),
        };
        assert!(validate_warmup_schedule(&bad_rolling).is_err());

        let bad_reset = WarmupSchedule {
            mode: WarmupScheduleMode::Reset,
            reset_time: "18:00".to_owned(),
            timezone: "UTC".to_owned(),
            anchor_reset_at: Some("2026-12-02T18:00:00Z".to_owned()),
        };
        assert!(validate_warmup_schedule(&bad_reset).is_err());
    }
}
