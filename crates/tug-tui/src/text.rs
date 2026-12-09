//! Terminal-safe text sanitization, Unicode column width, time formatting, and
//! prompt-cache usage labels.

use std::fmt::Write as _;

use tug_protocol::Text;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// First 6 characters of a session ID when no transcript title is known.
pub const SESSION_ID_LEN: usize = 6;
/// Number of session tag colors: blue and magenta, normal and bright. Tug keeps
/// four so that no tag shares a color with a state.
pub const SESSION_COLOR_COUNT: usize = 4;
/// Prompt-cache share below which the cache missed.
const MISS_SHARE: f64 = 0.5;

/// Strips ANSI escape sequences (CSI, OSC, lone ESC) and C0/C1 control
/// characters while preserving intentional ASCII spaces so layout padding and
/// table columns remain exact.
#[must_use]
pub fn strip_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_escape_sequence(&mut chars);
        } else if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

/// Strips control characters and terminal escape sequences and bounds length.
#[must_use]
pub fn sanitize_line(raw: &str, max_chars: usize) -> String {
    let clean = Text::new(raw);
    clean.as_str().chars().take(max_chars).collect()
}

/// Computes the terminal column width of `text` after stripping control and
/// escape sequences.
///
/// Intentional ASCII spaces are preserved. East Asian wide characters count as
/// 2 columns and combining marks count as 0.
#[must_use]
pub fn display_width(text: &str) -> usize {
    let clean = strip_controls(text);
    UnicodeWidthStr::width(clean.as_str())
}

/// Truncates `text` to fit within `max_cols` terminal columns.
///
/// Control and escape sequences are stripped while preserving layout spaces.
/// Appends `…` when truncated without splitting wide characters.
#[must_use]
pub fn truncate_cols(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = strip_controls(text);
    let s = clean.as_str();
    if UnicodeWidthStr::width(s) <= max_cols {
        return clean;
    }
    if max_cols == 1 {
        return "…".to_owned();
    }
    let limit = max_cols - 1;
    let mut out = String::new();
    let mut cols = 0_usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > limit {
            break;
        }
        out.push(ch);
        cols += w;
    }
    out.push('…');
    out
}

/// Truncates and right-pads `text` with spaces to exactly `width` display
/// columns.
///
/// Keeps table columns aligned across ASCII, combining marks, and wide CJK
/// glyphs.
#[must_use]
pub fn pad_right_cols(text: &str, width: usize) -> String {
    let mut out = truncate_cols(text, width);
    let cols = UnicodeWidthStr::width(out.as_str());
    if cols < width {
        out.extend(std::iter::repeat_n(' ', width - cols));
    }
    out
}

/// Formats a future reset timestamp relative to `now_ms`. Returns `None` once
/// the window has already reset.
#[must_use]
pub fn format_reset(resets_at_ms: i64, now_ms: i64) -> Option<String> {
    let diff = resets_at_ms.saturating_sub(now_ms);
    if diff <= 0 {
        return None;
    }
    let total_mins = ((diff + 59_999) / 60_000).max(1);
    let days = total_mins / (24 * 60);
    let hours = (total_mins % (24 * 60)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        if hours > 0 {
            Some(format!("{days}d{hours}h"))
        } else {
            Some(format!("{days}d"))
        }
    } else if hours > 0 {
        if mins > 0 {
            Some(format!("{hours}h{mins:02}m"))
        } else {
            Some(format!("{hours}h"))
        }
    } else {
        Some(format!("{total_mins}m"))
    }
}

/// Right-justifies `text` in exactly `width` display columns, cutting it
/// with `…` when it is wider.
#[must_use]
pub fn align_right_cols(text: &str, width: usize) -> String {
    let cut = truncate_cols(text, width);
    let cols = UnicodeWidthStr::width(cut.as_str());
    let mut out = String::with_capacity(cut.len() + width.saturating_sub(cols));
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(cols)));
    out.push_str(&cut);
    out
}

/// Formats a UTC clock time relative to `now_ms`.
///
/// Returns `HH:MM` when within 24 hours of `now_ms`, or `Ddd HH:MM` otherwise.
#[must_use]
pub fn format_clock(unix_ms: i64, now_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1_000);
    let seconds_of_day = secs.rem_euclid(86_400);
    let clock = format!(
        "{:02}:{:02}",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60
    );
    if unix_ms.saturating_sub(now_ms).abs() < 86_400_000 {
        return clock;
    }
    // 1970-01-01 was a Thursday.
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let day = DAYS[usize::try_from(secs.div_euclid(86_400).rem_euclid(7)).unwrap_or(0)];
    format!("{day} {clock}")
}

/// [`format_clock`] with the zone after it, for a sentence: `02:58 UTC`.
/// Every time on the clock is UTC, and an unlabelled one reads as local.
#[must_use]
pub fn format_clock_utc(unix_ms: i64, now_ms: i64) -> String {
    format!("{} UTC", format_clock(unix_ms, now_ms))
}

/// Formats the UTC date of a timestamp as a month and a day: `Dec 1`.
#[must_use]
pub fn format_month_day(unix_ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // Days since 1970-01-01 to a civil date, counted from 0000-03-01 so a
    // leap day ends its year (Howard Hinnant's `civil_from_days`).
    let z = unix_ms.div_euclid(86_400_000) + 719_468;
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 2
    } else {
        shifted_month - 10
    };
    let name = MONTHS[usize::try_from(month).unwrap_or(0).min(11)];
    format!("{name} {day}")
}

/// Formats how long ago `then_ms` was: `12s`, `4m`, `3h`, `2d`.
#[must_use]
pub fn format_ago(then_ms: i64, now_ms: i64) -> String {
    let secs = now_ms.saturating_sub(then_ms).max(0) / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Share of a request's prompt read from the provider's cache, `0.0..=1.0`,
/// or `None` when the reply counted no prompt tokens.
#[must_use]
pub fn cache_share(read: u64, write: u64, input: u64) -> Option<f64> {
    let total = read.saturating_add(write).saturating_add(input);
    (total > 0).then(|| read as f64 / total as f64)
}

/// Returns `true` when `share` is below the 50% prompt-cache miss threshold.
#[must_use]
pub fn cache_mostly_missed(share: f64) -> bool {
    share < MISS_SHARE
}

/// Formats UTC `HH:MM:SS` from a Unix millisecond timestamp.
#[must_use]
pub fn format_hhmmss(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1_000).rem_euclid(86_400);
    let hours = secs / 3_600;
    let minutes = (secs % 3_600) / 60;
    let seconds = secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Computes a stable color slot in `0..SESSION_COLOR_COUNT` for a session ID.
#[must_use]
pub fn session_color_index(sid: &str) -> usize {
    let mut hash: u32 = 0;
    for unit in sid.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(unit));
    }
    (hash as usize) % SESSION_COLOR_COUNT
}

/// Short display ID for a session.
#[must_use]
pub fn short_session_id(sid: &str) -> String {
    let clean = Text::new(sid);
    let s = clean.as_str();
    let base = if s.is_empty() { "?" } else { s };
    base.chars().take(SESSION_ID_LEN).collect()
}

/// Formats ` (model)` or ` (model·effort)` for an activity line.
#[must_use]
pub fn format_model_paren(model: Option<&str>, effort: Option<&str>) -> String {
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return String::new();
    };
    let clean_model = sanitize_line(model, 64);
    let mut out = String::new();
    let _ = write!(out, " ({clean_model}");
    if let Some(effort) = effort.filter(|e| !e.is_empty()) {
        let clean_effort = sanitize_line(effort, 16);
        let _ = write!(out, "·{clean_effort}");
    }
    out.push(')');
    out
}

/// Formats `cache r180k w3k in1k` (plus trailing ` MISS` on a miss) when the
/// response carried cache or input token counts.
#[must_use]
pub fn cache_usage_label(read: u64, write: u64, input: u64) -> Option<String> {
    let share = cache_share(read, write, input)?;
    let base = format!(
        "cache r{} w{} in{}",
        format_thousands(read),
        format_thousands(write),
        format_thousands(input)
    );
    if (read > 0 || write > 0) && cache_mostly_missed(share) {
        Some(format!("{base} MISS"))
    } else {
        Some(base)
    }
}

fn format_thousands(count: u64) -> String {
    if count >= 1_000 {
        let thousands = (count + 500) / 1_000;
        format!("{thousands}k")
    } else {
        count.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_and_day_follow_the_utc_calendar_through_leap_years() {
        const DAY: i64 = 86_400_000;
        assert_eq!(format_month_day(0), "Jan 1");
        assert_eq!(format_month_day(DAY - 1), "Jan 1");
        // 2024-02-29 and the days around it: 19_782 days after the epoch.
        assert_eq!(format_month_day(19_781 * DAY), "Feb 28");
        assert_eq!(format_month_day(19_782 * DAY), "Feb 29");
        assert_eq!(format_month_day(19_783 * DAY), "Mar 1");
        // 2026-12-31 and 2027-01-01.
        assert_eq!(format_month_day(20_818 * DAY), "Dec 31");
        assert_eq!(format_month_day(20_819 * DAY), "Jan 1");
        // A year that is not a leap year: 2025-03-01 follows 2025-02-28.
        assert_eq!(format_month_day(20_147 * DAY), "Feb 28");
        assert_eq!(format_month_day(20_148 * DAY), "Mar 1");
    }

    #[test]
    fn unicode_display_width_truncation_and_padding_handle_cjk_and_escapes() {
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width("東京"), 4);
        // Combining accent has 0 display width.
        assert_eq!(display_width("e\u{0301}"), 1);
        // Hostile ANSI escapes are stripped before measuring.
        assert_eq!(display_width("\x1b[31mwork\x1b[0m"), 4);

        assert_eq!(truncate_cols("東京abc", 5), "東京…");
        assert_eq!(pad_right_cols("東京", 6), "東京  ");
        assert_eq!(display_width(&pad_right_cols("東京abc", 5)), 5);
    }

    #[test]
    fn cache_usage_thresholds_and_labels_format_correctly() {
        assert_eq!(cache_usage_label(0, 0, 0), None);
        assert_eq!(
            cache_usage_label(0, 0, 500).as_deref(),
            Some("cache r0 w0 in500")
        );
        assert_eq!(
            cache_usage_label(180_000, 3_000, 1_000).as_deref(),
            Some("cache r180k w3k in1k")
        );
        assert_eq!(
            cache_usage_label(6_000, 2_000, 2_000).as_deref(),
            Some("cache r6k w2k in2k")
        );
        assert_eq!(
            cache_usage_label(1_000, 8_000, 1_000).as_deref(),
            Some("cache r1k w8k in1k MISS")
        );
    }

    #[test]
    fn clock_times_name_the_day_only_when_it_is_not_today() {
        // 2026-11-28T02:58:00Z was a Saturday.
        let at = 1_795_834_680_000;
        assert_eq!(format_clock(at, at - 3_600_000), "02:58");
        assert_eq!(format_clock(at, at - 3 * 86_400_000), "Sat 02:58");
        assert_eq!(format_ago(at - 12_000, at), "12s");
        assert_eq!(format_ago(at - 3 * 3_600_000, at), "3h");
        assert_eq!(align_right_cols("42%", 4), " 42%");
        assert_eq!(cache_share(0, 0, 0), None);
        assert_eq!(cache_share(90, 5, 5), Some(0.9));
    }

    #[test]
    fn format_reset_formats_minutes_hours_and_days() {
        let now = 1_000_000_000;
        assert_eq!(format_reset(now - 1, now), None);
        assert_eq!(format_reset(now + 45_000, now).as_deref(), Some("1m"));
        assert_eq!(
            format_reset(now + 150 * 60_000, now).as_deref(),
            Some("2h30m")
        );
        assert_eq!(
            format_reset(now + (2 * 24 + 5) * 3_600_000, now).as_deref(),
            Some("2d5h")
        );
    }
}
