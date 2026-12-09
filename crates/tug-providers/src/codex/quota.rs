//! What a Codex reply's `x-codex-*` headers state about its account.

use http::HeaderMap;
use tug_domain::{CodexBucketReading, CodexReadings, Readings, Stated, Text, Time, Used};

use crate::reply::joined;

/// Five-hour window duration in minutes.
const FIVE_HOUR_MINUTES: f64 = 300.0;
/// Weekly window duration in minutes.
const SEVEN_DAY_MINUTES: f64 = 10_080.0;
/// Rounding tolerance.
const WINDOW_TOLERANCE: f64 = 0.1;

/// Header prefixes and suffixes.
const CODEX_PREFIX: &str = "x-codex-";
const PLAN_TYPE_HEADER: &str = "x-codex-plan-type";
const ACTIVE_LIMIT_HEADER: &str = "x-codex-active-limit";

/// Which quota window a Codex `window-minutes` value maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodexWindow {
    /// 5-hour session window (`300 ± 10%` minutes).
    FiveHour,
    /// 7-day weekly window (`10080 ± 10%` minutes).
    Weekly,
}

/// The bucket a window of `minutes` belongs to, or `None` for any other
/// duration.
#[must_use]
pub fn window_bucket(minutes: f64) -> Option<CodexWindow> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return None;
    }
    if near(minutes, FIVE_HOUR_MINUTES) {
        Some(CodexWindow::FiveHour)
    } else if near(minutes, SEVEN_DAY_MINUTES) {
        Some(CodexWindow::Weekly)
    } else {
        None
    }
}

fn near(value: f64, target: f64) -> bool {
    (value - target).abs() <= target * WINDOW_TOLERANCE
}

#[derive(Debug, Default)]
struct RawWindow {
    used_percent: Option<f64>,
    window_minutes: Option<f64>,
    reset_at: Option<f64>,
}

#[derive(Debug, Default)]
struct FamilyDraft {
    slug: String,
    name: Option<String>,
    primary: Option<RawWindow>,
    secondary: Option<RawWindow>,
}

#[derive(Debug, Clone, Copy)]
struct ClassifiedWindow {
    used: Used,
    resets_at: Option<Time>,
}

#[derive(Debug, Default)]
struct ClassifiedFamily {
    five_hour: Option<ClassifiedWindow>,
    weekly: Option<ClassifiedWindow>,
}

enum Field {
    UsedPercent,
    WindowMinutes,
    ResetAt,
}

enum Position {
    Primary,
    Secondary,
}

/// Parses `x-codex-*` quota, plan-type, and active-limit headers into domain
/// [`Readings`].
///
/// Leaves `five_hour.rejected`, `weekly.rejected`, and `codex_family_rejected`
/// unset for normal responses. [`classify_codex_reply`](super::classify_codex_reply)
/// stamps spent-window rejections on `429` responses.
#[must_use]
pub fn read_codex_quota(headers: &HeaderMap) -> Readings {
    let families = collect_families(headers);
    let mut readings = Readings::default();

    if let Some(account) = families.iter().find(|f| f.slug.is_empty()) {
        let classified = classify_family(account);
        if let Some(w) = classified.five_hour {
            readings.five_hour = stated_of(w);
        }
        if let Some(w) = classified.weekly {
            readings.weekly = stated_of(w);
        }
    }

    let mut scoped_five_hour: Option<ClassifiedWindow> = None;
    let mut buckets = Vec::new();
    for fam in families.iter().filter(|f| !f.slug.is_empty()) {
        let classified = classify_family(fam);
        if let Some(fh) = classified.five_hour
            && scoped_five_hour.is_none_or(|prev| fh.used.value() > prev.used.value())
        {
            scoped_five_hour = Some(fh);
        }
        if let Some(wk) = classified.weekly
            && let Some(slug) = Text::new(&fam.slug)
        {
            let name = fam
                .name
                .as_deref()
                .and_then(Text::new)
                .unwrap_or_else(|| slug.clone());
            buckets.push(CodexBucketReading {
                slug,
                name,
                used: wk.used,
                resets_at: wk.resets_at,
            });
        }
    }

    // Fill shared 5h from tightest named family when the account-wide family
    // omitted 5h.
    if readings.five_hour.used.is_none()
        && let Some(fh) = scoped_five_hour
    {
        readings.five_hour = stated_of(fh);
    }

    readings.names_five_hour = readings.five_hour.used.is_some();
    let plan_type = parse_plan_type(headers);
    let active_limit = parse_active_limit(headers);
    if !buckets.is_empty() || plan_type.is_some() || active_limit.is_some() {
        readings.codex = Some(Box::new(CodexReadings {
            buckets,
            plan_type,
            active_limit,
            family_rejected: false,
        }));
    }
    readings
}

/// Whether `readings` reports any spent Codex window.
pub(crate) fn has_spent_window(readings: &Readings) -> bool {
    is_spent(readings.five_hour.used)
        || is_spent(readings.weekly.used)
        || readings
            .codex
            .as_deref()
            .is_some_and(|c| c.buckets.iter().any(|b| b.used.value() >= 1.0))
}

/// Marks spent Codex windows (`used >= 1.0`) as rejected on a `429` reading.
pub(crate) fn mark_spent_windows(readings: &mut Readings) {
    let five_spent = is_spent(readings.five_hour.used);
    let week_spent = is_spent(readings.weekly.used);
    let family_spent = readings
        .codex
        .as_deref()
        .is_some_and(|c| c.buckets.iter().any(|b| b.used.value() >= 1.0));
    if five_spent {
        readings.five_hour.rejected = Some(true);
    }
    if week_spent {
        readings.weekly.rejected = Some(true);
    }
    if family_spent && !five_spent && !week_spent {
        readings
            .codex
            .get_or_insert_with(|| Box::new(CodexReadings::default()))
            .family_rejected = true;
    }
}

fn is_spent(used: Option<Used>) -> bool {
    used.is_some_and(|u| u.value() >= 1.0)
}

fn stated_of(window: ClassifiedWindow) -> Stated {
    Stated {
        used: Some(window.used),
        resets_at: window.resets_at,
        rejected: None,
    }
}

fn parse_plan_type(headers: &HeaderMap) -> Option<Text> {
    let raw = joined(headers, PLAN_TYPE_HEADER)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Text::new(trimmed)
}

fn parse_active_limit(headers: &HeaderMap) -> Option<Text> {
    let raw = joined(headers, ACTIVE_LIMIT_HEADER)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Text::new(&trimmed.to_ascii_lowercase())
}

fn collect_families(headers: &HeaderMap) -> Vec<FamilyDraft> {
    let mut families: Vec<FamilyDraft> = Vec::new();
    let mut seen_names: Vec<&str> = Vec::new();
    for name in headers.keys() {
        let key = name.as_str();
        if !key.starts_with(CODEX_PREFIX) || seen_names.contains(&key) {
            continue;
        }
        seen_names.push(key);
        let Some(raw) = joined(headers, key) else {
            continue;
        };
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        apply_header(&mut families, key, value);
    }
    families
}

fn apply_header(families: &mut Vec<FamilyDraft>, key: &str, value: &str) {
    let Some(rest) = key.strip_prefix(CODEX_PREFIX) else {
        return;
    };
    if let Some(slug) = rest.strip_suffix("-limit-name")
        && !slug.is_empty()
    {
        family_mut(families, slug).name = Some(value.to_owned());
        return;
    }
    let Some((slug, pos, field)) = parse_window_header(rest) else {
        return;
    };
    let parsed = value.parse::<f64>().ok().filter(|n| n.is_finite());
    let fam = family_mut(families, slug);
    let slot = match pos {
        Position::Primary => fam.primary.get_or_insert_with(RawWindow::default),
        Position::Secondary => fam.secondary.get_or_insert_with(RawWindow::default),
    };
    match field {
        Field::UsedPercent => slot.used_percent = parsed,
        Field::WindowMinutes => slot.window_minutes = parsed,
        Field::ResetAt => slot.reset_at = parsed,
    }
}

fn parse_window_header(rest: &str) -> Option<(&str, Position, Field)> {
    let (before_field, field) = if let Some(s) = rest.strip_suffix("-used-percent") {
        (s, Field::UsedPercent)
    } else if let Some(s) = rest.strip_suffix("-window-minutes") {
        (s, Field::WindowMinutes)
    } else {
        let s = rest.strip_suffix("-reset-at")?;
        (s, Field::ResetAt)
    };
    let (slug, pos) = if before_field == "primary" {
        ("", Position::Primary)
    } else if before_field == "secondary" {
        ("", Position::Secondary)
    } else if let Some(s) = before_field.strip_suffix("-primary")
        && !s.is_empty()
    {
        (s, Position::Primary)
    } else if let Some(s) = before_field.strip_suffix("-secondary")
        && !s.is_empty()
    {
        (s, Position::Secondary)
    } else {
        return None;
    };
    Some((slug, pos, field))
}

fn family_mut<'a>(families: &'a mut Vec<FamilyDraft>, slug: &str) -> &'a mut FamilyDraft {
    if let Some(pos) = families.iter().position(|f| f.slug == slug) {
        return &mut families[pos];
    }
    families.push(FamilyDraft {
        slug: slug.to_owned(),
        ..FamilyDraft::default()
    });
    let last = families.len() - 1;
    &mut families[last]
}

fn classify_family(family: &FamilyDraft) -> ClassifiedFamily {
    let mut out = ClassifiedFamily::default();
    for raw in [&family.primary, &family.secondary].into_iter().flatten() {
        let Some(minutes) = raw.window_minutes else {
            continue;
        };
        let Some(percent) = raw.used_percent else {
            continue;
        };
        let Some(bucket) = window_bucket(minutes) else {
            continue;
        };
        let Ok(used) = Used::new((percent / 100.0).clamp(f64::MIN, f64::MAX)) else {
            continue;
        };
        let resets_at = raw
            .reset_at
            .filter(|&s| s.is_finite() && s > 0.0)
            .map(|s| Time::from_millis((s * 1000.0) as i64));
        let entry = ClassifiedWindow { used, resets_at };
        match bucket {
            CodexWindow::FiveHour => out.five_hour = Some(entry),
            CodexWindow::Weekly => out.weekly = Some(entry),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue};

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn window_bucket_matches_within_ten_percent_tolerance_only() {
        let cases = [
            (300.0, Some(CodexWindow::FiveHour)),
            (270.0, Some(CodexWindow::FiveHour)),
            (330.0, Some(CodexWindow::FiveHour)),
            (269.0, None),
            (10_080.0, Some(CodexWindow::Weekly)),
            (9_072.0, Some(CodexWindow::Weekly)),
            (11_088.0, Some(CodexWindow::Weekly)),
            (60.0, None),
            (0.0, None),
            (-300.0, None),
        ];
        for (minutes, want) in cases {
            assert_eq!(window_bucket(minutes), want, "{minutes}");
        }
    }

    #[test]
    fn parses_live_shape_with_weekly_in_primary_zeroed_secondary_and_named_5h_fallback() {
        // Matches live observation shape.
        let headers = map(&[
            ("x-codex-primary-used-percent", "42"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1800000000"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-secondary-window-minutes", "0"),
            ("x-codex-spark-primary-used-percent", "15"),
            ("x-codex-spark-primary-window-minutes", "300"),
            ("x-codex-spark-primary-reset-at", "1799000000"),
            ("x-codex-spark-secondary-used-percent", "65"),
            ("x-codex-spark-secondary-window-minutes", "10080"),
            ("x-codex-spark-secondary-reset-at", "1800100000"),
            ("x-codex-spark-limit-name", "GPT-5.3-Codex-Spark"),
            ("x-codex-fast-primary-used-percent", "80"),
            ("x-codex-fast-primary-window-minutes", "300"),
            ("x-codex-fast-primary-reset-at", "1799500000"),
            ("x-codex-plan-type", "pro"),
            ("x-codex-active-limit", "Base_Model_Inference"),
        ]);
        let r = read_codex_quota(&headers);
        let codex = r.codex.as_deref().unwrap();
        assert_eq!(
            (
                r.weekly.used.map(Used::value),
                r.weekly.resets_at,
                r.five_hour.used.map(Used::value),
                r.five_hour.resets_at,
                r.names_five_hour,
            ),
            (
                Some(0.42),
                Some(Time::from_millis(1_800_000_000_000)),
                Some(0.80),
                Some(Time::from_millis(1_799_500_000_000)),
                true,
            )
        );
        assert_eq!(
            (
                codex.plan_type.as_ref().map(Text::as_str),
                codex.active_limit.as_ref().map(Text::as_str),
                codex.buckets.len(),
                codex.buckets[0].slug.as_str(),
                codex.buckets[0].name.as_str(),
                codex.buckets[0].used.value(),
            ),
            (
                Some("pro"),
                Some("base_model_inference"),
                1,
                "spark",
                "GPT-5.3-Codex-Spark",
                0.65,
            )
        );
    }

    #[test]
    fn account_wide_5h_is_never_overwritten_by_named_family() {
        let headers = map(&[
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-spark-primary-used-percent", "95"),
            ("x-codex-spark-primary-window-minutes", "300"),
        ]);
        let r = read_codex_quota(&headers);
        assert_eq!(r.five_hour.used.map(Used::value), Some(0.10));
    }

    #[test]
    fn mark_spent_windows_distinguishes_account_wide_and_family_only() {
        let family_only = map(&[
            ("x-codex-primary-used-percent", "40"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-spark-secondary-used-percent", "104"),
            ("x-codex-spark-secondary-window-minutes", "10080"),
        ]);
        let mut r = read_codex_quota(&family_only);
        assert!(has_spent_window(&r));
        mark_spent_windows(&mut r);
        assert_eq!(r.five_hour.rejected, None);
        assert_eq!(r.weekly.rejected, None);
        assert!(r.codex.as_deref().unwrap().family_rejected);

        let weekly_spent = map(&[
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-spark-secondary-used-percent", "100"),
            ("x-codex-spark-secondary-window-minutes", "10080"),
        ]);
        let mut r2 = read_codex_quota(&weekly_spent);
        mark_spent_windows(&mut r2);
        assert_eq!(r2.weekly.rejected, Some(true));
        assert!(!r2.codex.as_deref().unwrap().family_rejected);
    }
}
