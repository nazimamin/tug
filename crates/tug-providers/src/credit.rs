//! Anthropic prepaid API credit cycle math and Admin Cost Report wire format.

use http::header::{ACCEPT, HeaderName, HeaderValue};
use http::{HeaderMap, Uri};
use serde_json::Value;

use crate::host::API_ORIGIN;
use crate::text::safe_line;
use crate::token::json_f64;

fn safe_str(raw: &str, max: usize) -> String {
    safe_line(raw, max)
        .map(|t| t.as_str().to_owned())
        .unwrap_or_default()
}

/// Path of Anthropic's legacy Usage and Cost API report.
pub const COST_REPORT_PATH: &str = "/v1/organizations/cost_report";
/// `anthropic-version` header expected by the cost report API.
pub const ADMIN_API_VERSION: &str = "2026-10-21";
/// Maximum one-day buckets requested per page.
pub const COST_REPORT_PAGE_LIMIT: usize = 31;
/// Maximum pagination steps per cost report read.
pub const COST_REPORT_MAX_PAGES: usize = 8;
/// Maximum response bytes buffered per cost report page (1 MiB).
pub const COST_REPORT_RESPONSE_LIMIT: usize = 1024 * 1024;

/// Default refresh interval for Admin API credit reads, in minutes.
pub const DEFAULT_CREDIT_REFRESH_MINUTES: u32 = 15;
/// Shortest allowed refresh interval, in minutes.
pub const MIN_CREDIT_REFRESH_MINUTES: u32 = 1;
/// Longest allowed refresh interval, in minutes (24 hours).
pub const MAX_CREDIT_REFRESH_MINUTES: u32 = 24 * 60;
/// Maximum exponential backoff wait on consecutive cost-report failures (6h).
pub const MAX_CREDIT_BACKOFF_MS: i64 = 6 * 60 * 60 * 1000;
/// Maximum distinct unpriced model names retained before folding into
/// [`OTHER_UNPRICED_MODELS`].
pub const MAX_UNPRICED_MODELS: usize = 16;
/// Overflow bucket name when more than [`MAX_UNPRICED_MODELS`] models go
/// unpriced.
pub const OTHER_UNPRICED_MODELS: &str = "(other models)";

const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");
const ANTHROPIC_VERSION: HeaderName = HeaderName::from_static("anthropic-version");
const MS_PER_DAY: i64 = 86_400_000;

/// Replaces every occurrence of `secret` (length >= 8) in `text` with `"[admin
/// key]"`.
#[must_use]
pub fn scrub_admin_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(key) if key.len() >= 8 => text.replace(key, "[admin key]"),
        Some(_) | None => text.to_owned(),
    }
}

/// Number of days in UTC calendar `month` (`1..=12`) of `year`.
#[must_use]
pub fn days_in_month(year: i32, month: u32) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Parses a `YYYY-MM-DD` date string and checks that it is a real calendar
/// date.
#[must_use]
pub fn parse_cycle_start_date(raw: &str) -> Option<(i32, u32, u8)> {
    let (year, month, day) = parse_iso_date(raw.trim(), 0)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((year as i32, month as u32, day as u8))
}

/// Days from 1970-01-01 to a proleptic Gregorian civil date (Howard Hinnant's
/// `days_from_civil`).
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Proleptic Gregorian civil date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Converts a UTC `(year, month 1..=12, day 1..=31)` to epoch milliseconds at
/// `00:00:00.000Z` using Howard Hinnant's civil-date formula.
#[must_use]
pub fn utc_date_ms(year: i32, month: u32, day: u8) -> i64 {
    days_from_civil(i64::from(year), i64::from(month), i64::from(day)) * MS_PER_DAY
}

/// Converts epoch milliseconds to UTC `(year, month 1..=12, day 1..=31)`.
#[must_use]
pub fn utc_ymd(ms: i64) -> (i32, u32, u8) {
    let (year, month, day) = civil_from_days(ms.div_euclid(MS_PER_DAY));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (year as i32, month as u32, day as u8)
}

/// Formats UTC epoch milliseconds as an RFC 3339 timestamp
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`), using a signed six-digit year outside
/// `0000..=9999`.
#[must_use]
pub fn format_iso_utc(ms: i64) -> String {
    let (days, day_ms) = (ms.div_euclid(MS_PER_DAY), ms.rem_euclid(MS_PER_DAY));
    let (year, month, day) = civil_from_days(days);
    let year_text = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        let sign = if year < 0 { '-' } else { '+' };
        format!("{sign}{:06}", year.unsigned_abs())
    };
    let hours = day_ms / 3_600_000;
    let mins = (day_ms % 3_600_000) / 60_000;
    let secs = (day_ms % 60_000) / 1000;
    let millis = day_ms % 1000;
    format!("{year_text}-{month:02}-{day:02}T{hours:02}:{mins:02}:{secs:02}.{millis:03}Z")
}

/// Validation options for internal ISO-8601 / RFC 3339 timestamp parsing.
#[derive(Clone, Copy)]
pub(crate) struct IsoOptions {
    pub(crate) allow_space: bool,
    pub(crate) allow_leap_second: bool,
    pub(crate) min_year: i64,
    pub(crate) require_non_negative: bool,
}

/// Parses an RFC 3339 UTC timestamp string (such as `2026-11-02T00:00:00Z` or
/// with fractional seconds / `±HH:MM` offset) to epoch milliseconds.
#[must_use]
pub fn parse_iso_ms(raw: &str) -> Option<i64> {
    parse_iso_with(
        raw,
        IsoOptions {
            allow_space: true,
            allow_leap_second: false,
            min_year: 0,
            require_non_negative: false,
        },
    )
}

/// Shared RFC 3339 / ISO-8601 parser honoring caller-specific validation
/// options.
pub(crate) fn parse_iso_with(raw: &str, opts: IsoOptions) -> Option<i64> {
    let (date, rest) = split_date_time(raw.trim(), opts.allow_space)?;
    let (year, month, day) = parse_iso_date(date, opts.min_year)?;
    let (time_part, offset_minutes) = split_tz_offset(rest)?;
    let max_second = if opts.allow_leap_second { 60 } else { 59 };
    let (hour, minute, second, millis) = parse_iso_time(time_part, max_second)?;
    let total = checked_epoch_ms(
        days_from_civil(year, month, day),
        hour,
        minute,
        offset_minutes,
        second,
        millis,
    )?;
    (!opts.require_non_negative || total >= 0).then_some(total)
}

fn split_date_time(trimmed: &str, allow_space: bool) -> Option<(&str, &str)> {
    let sep = trimmed.as_bytes().get(10).copied()?;
    let valid = matches!(sep, b'T' | b't') || (allow_space && sep == b' ');
    valid
        .then(|| (trimmed.get(..10), trimmed.get(11..)))
        .and_then(|(d, r)| Some((d?, r?)))
}

fn checked_epoch_ms(
    days: i64,
    hour: i64,
    minute: i64,
    offset_minutes: i64,
    second: i64,
    millis: i64,
) -> Option<i64> {
    days.checked_mul(24)?
        .checked_add(hour)?
        .checked_mul(60)?
        .checked_add(minute)?
        .checked_sub(offset_minutes)?
        .checked_mul(60_000)?
        .checked_add(second.checked_mul(1000)?)?
        .checked_add(millis)
}

fn parse_iso_date(date: &str, min_year: i64) -> Option<(i64, i64, i64)> {
    if date.len() != 10
        || date.as_bytes().get(4) != Some(&b'-')
        || date.as_bytes().get(7) != Some(&b'-')
    {
        return None;
    }
    let year = fixed_digits(date.get(0..4)?, 4, min_year..=9999)?;
    let month = fixed_digits(date.get(5..7)?, 2, 1..=12)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max_day = i64::from(days_in_month(year as i32, month as u32));
    let day = fixed_digits(date.get(8..10)?, 2, 1..=max_day)?;
    Some((year, month, day))
}

fn split_tz_offset(rest: &str) -> Option<(&str, i64)> {
    if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        return Some((time, 0));
    }
    let split = rest.len().checked_sub(6)?;
    let (time, tz) = (rest.get(..split)?, rest.get(split..)?);
    let sign = match tz.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    if tz.as_bytes().get(3) != Some(&b':') {
        return None;
    }
    let hours = fixed_digits(tz.get(1..3)?, 2, 0..=23)?;
    let minutes = fixed_digits(tz.get(4..6)?, 2, 0..=59)?;
    Some((time, sign * (hours * 60 + minutes)))
}

fn parse_iso_time(time: &str, max_second: i64) -> Option<(i64, i64, i64, i64)> {
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    if hms.len() != 8
        || hms.as_bytes().get(2) != Some(&b':')
        || hms.as_bytes().get(5) != Some(&b':')
    {
        return None;
    }
    let hour = fixed_digits(hms.get(0..2)?, 2, 0..=23)?;
    let minute = fixed_digits(hms.get(3..5)?, 2, 0..=59)?;
    let second = fixed_digits(hms.get(6..8)?, 2, 0..=max_second)?;
    let millis = match frac {
        Some(frac) => parse_frac_millis(frac)?,
        None => 0,
    };
    Some((hour, minute, second, millis))
}

fn parse_frac_millis(frac: &str) -> Option<i64> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut millis = 0_i64;
    let mut scale = 100_i64;
    for byte in frac.bytes().take(3) {
        millis += i64::from(byte - b'0') * scale;
        scale /= 10;
    }
    Some(millis)
}

fn fixed_digits(text: &str, len: usize, range: std::ops::RangeInclusive<i64>) -> Option<i64> {
    if text.len() != len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| range.contains(value))
}

fn cycle_start_in(year: i32, month: u32, anchor_day: u8) -> i64 {
    let clamped = anchor_day.min(days_in_month(year, month));
    utc_date_ms(year, month, clamped)
}

/// The monthly billing cycle `[start, end)` that `now_ms` falls in for
/// `anchor_day` (`1..=31`), both at `00:00.000Z`.
#[must_use]
pub fn cycle_bounds(anchor_day: u8, now_ms: i64) -> (i64, i64) {
    let (mut y, mut m, _) = utc_ymd(now_ms);
    let mut start = cycle_start_in(y, m, anchor_day);
    if start > now_ms {
        if m == 1 {
            y -= 1;
            m = 12;
        } else {
            m -= 1;
        }
        start = cycle_start_in(y, m, anchor_day);
    }
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (start, cycle_start_in(ny, nm, anchor_day))
}

/// Filter selecting which workspace rows of a workspace-grouped Admin API
/// cost report count toward one account's spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostReportWorkspace<'a> {
    /// Match rows belonging to the organization's Default Workspace
    /// (`"workspace_id": null`).
    DefaultWorkspace,
    /// Match rows whose `"workspace_id"` equals this exact ID.
    Id(&'a str),
}

/// Builds the full request URI for one page of Anthropic's cost report,
/// optionally grouping buckets by `workspace_id` (`group_by[]=workspace_id`).
/// Pass `base_origin = None` to use [`API_ORIGIN`].
#[must_use]
pub fn cost_report_uri(
    base_origin: Option<&str>,
    start_ms: i64,
    page: Option<&str>,
    group_by_workspace: bool,
) -> Option<Uri> {
    let base = base_origin.unwrap_or(API_ORIGIN).trim_end_matches('/');
    let starting_at = percent_encode_query(&format_iso_utc(start_ms));
    let mut url = format!(
        "{base}{COST_REPORT_PATH}?starting_at={starting_at}&bucket_width=1d&limit={COST_REPORT_PAGE_LIMIT}"
    );
    if group_by_workspace {
        url.push_str("&group_by%5B%5D=workspace_id");
    }
    if let Some(p) = page {
        url.push_str("&page=");
        url.push_str(&percent_encode_query(p));
    }
    url.parse::<Uri>().ok()
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Builds the HTTP headers for Anthropic's cost report (`x-api-key`,
/// `anthropic-version: 2026-10-21`, `accept: application/json`).
#[must_use]
pub fn cost_report_headers(admin_key: &str) -> Option<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(X_API_KEY, HeaderValue::from_str(admin_key).ok()?);
    headers.insert(
        ANTHROPIC_VERSION,
        HeaderValue::from_static(ADMIN_API_VERSION),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    Some(headers)
}

/// Category of an Admin API cost-report failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostReportErrorKind {
    /// HTTP 401 or 403: the Admin API key was rejected.
    Credential,
    /// Non-2xx HTTP status other than 401/403.
    Http,
    /// Transport / timeout error before a complete reply arrived.
    Network,
    /// Oversized, unreadable, or structurally invalid JSON reply.
    Parse,
}

impl CostReportErrorKind {
    /// Wire word (`credential`, `http`, `network`, `parse`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            CostReportErrorKind::Credential => "credential",
            CostReportErrorKind::Http => "http",
            CostReportErrorKind::Network => "network",
            CostReportErrorKind::Parse => "parse",
        }
    }
}

/// A parsed Admin API cost-report failure with any admin-key occurrences
/// scrubbed and sanitized for logs and status payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CostReportError {
    /// Failure category.
    pub kind: CostReportErrorKind,
    /// HTTP status code when one was received.
    pub status: Option<u16>,
    /// Safe single-line error text (`<= 200` chars), never containing `admin_key`.
    pub message: String,
}

impl CostReportError {
    /// Builds a scrubbed, single-line error message.
    #[must_use]
    pub fn new(
        kind: CostReportErrorKind,
        status: Option<u16>,
        message: &str,
        admin_key: Option<&str>,
    ) -> CostReportError {
        let scrubbed = scrub_admin_secret(message, admin_key);
        CostReportError {
            kind,
            status,
            message: safe_str(&scrubbed, 200),
        }
    }
}

/// One parsed page of Anthropic's cost report.
#[derive(Debug, Clone, PartialEq)]
pub struct CostReportPage {
    /// Sum of USD cents (unrounded) across buckets in `[start_ms, end_ms)`.
    pub spent_minor: f64,
    /// Count of in-range buckets inspected on this page.
    pub buckets: usize,
    /// Next page cursor when `has_more == true`.
    pub next_page: Option<String>,
}

/// Parses one HTTP reply page from `GET /v1/organizations/cost_report`,
/// optionally summing only rows belonging to `workspace`.
///
/// # Errors
///
/// Returns [`CostReportError`] with the scrubbed reason on non-2xx replies,
/// malformed buckets, non-USD rows, unreadable amounts, or missing `next_page`.
pub fn parse_cost_report_page(
    status: u16,
    body: &[u8],
    start_ms: i64,
    end_ms: Option<i64>,
    admin_key: &str,
    workspace: Option<CostReportWorkspace<'_>>,
) -> Result<CostReportPage, CostReportError> {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    if !(200..300).contains(&status) {
        return Err(http_error(status, parsed.as_ref(), admin_key));
    }
    let Some(root) = parsed else {
        return Err(CostReportError::new(
            CostReportErrorKind::Parse,
            Some(status),
            "cost report reply has no data list",
            Some(admin_key),
        ));
    };
    let Some(data) = root.get("data").and_then(Value::as_array) else {
        return Err(CostReportError::new(
            CostReportErrorKind::Parse,
            Some(status),
            "cost report reply has no data list",
            Some(admin_key),
        ));
    };
    let (spent_minor, buckets) = sum_buckets(data, status, start_ms, end_ms, admin_key, workspace)?;
    let next_page = read_next_page(&root, status, admin_key)?;
    Ok(CostReportPage {
        spent_minor,
        buckets,
        next_page,
    })
}

fn http_error(status: u16, body: Option<&Value>, admin_key: &str) -> CostReportError {
    let detail = body
        .and_then(|v| v.get("error")?.get("message")?.as_str())
        .map_or_else(String::new, |msg| format!(": {msg}"));
    if status == 401 || status == 403 {
        CostReportError::new(
            CostReportErrorKind::Credential,
            Some(status),
            &format!("Admin API key rejected (HTTP {status}){detail}"),
            Some(admin_key),
        )
    } else {
        CostReportError::new(
            CostReportErrorKind::Http,
            Some(status),
            &format!("cost report answered HTTP {status}{detail}"),
            Some(admin_key),
        )
    }
}

fn sum_buckets(
    data: &[Value],
    status: u16,
    start_ms: i64,
    end_ms: Option<i64>,
    admin_key: &str,
    workspace: Option<CostReportWorkspace<'_>>,
) -> Result<(f64, usize), CostReportError> {
    let mut spent_minor = 0.0_f64;
    let mut buckets = 0_usize;
    for bucket in data {
        if bucket_outside_range(bucket, start_ms, end_ms) {
            continue;
        }
        buckets += 1;
        let Some(results) = bucket.get("results").and_then(Value::as_array) else {
            return Err(CostReportError::new(
                CostReportErrorKind::Parse,
                Some(status),
                "cost report bucket without a results list",
                Some(admin_key),
            ));
        };
        for row in results {
            if let Some(filter) = workspace
                && !matches_workspace(row, filter)
            {
                continue;
            }
            spent_minor += parse_cost_row(row, status, admin_key)?;
        }
    }
    Ok((spent_minor, buckets))
}

fn matches_workspace(row: &Value, filter: CostReportWorkspace<'_>) -> bool {
    match filter {
        CostReportWorkspace::DefaultWorkspace => {
            matches!(row.get("workspace_id"), None | Some(Value::Null))
        }
        CostReportWorkspace::Id(want) => {
            row.get("workspace_id").and_then(Value::as_str) == Some(want)
        }
    }
}

fn bucket_outside_range(bucket: &Value, start_ms: i64, end_ms: Option<i64>) -> bool {
    let Some(at) = bucket
        .get("starting_at")
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
    else {
        return false;
    };
    at < start_ms || end_ms.is_some_and(|end| at >= end)
}

fn parse_cost_row(row: &Value, status: u16, admin_key: &str) -> Result<f64, CostReportError> {
    if let Some(currency) = row.get("currency")
        && !currency.is_null()
        && currency.as_str() != Some("USD")
    {
        let label = currency
            .as_str()
            .map_or_else(|| currency.to_string(), str::to_owned);
        return Err(CostReportError::new(
            CostReportErrorKind::Parse,
            Some(status),
            &format!("cost report row in {}, not USD", safe_str(&label, 8)),
            Some(admin_key),
        ));
    }
    json_f64(row.get("amount")).ok_or_else(|| {
        CostReportError::new(
            CostReportErrorKind::Parse,
            Some(status),
            "cost report row with an unreadable amount",
            Some(admin_key),
        )
    })
}

fn read_next_page(
    root: &Value,
    status: u16,
    admin_key: &str,
) -> Result<Option<String>, CostReportError> {
    if root.get("has_more").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    match root.get("next_page").and_then(Value::as_str) {
        Some(next) if !next.is_empty() => Ok(Some(next.to_owned())),
        _ => Err(CostReportError::new(
            CostReportErrorKind::Parse,
            Some(status),
            "cost report says has_more without a new next_page",
            Some(admin_key),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cycle_bounds_clamps_month_end_without_drifting() {
        let feb = utc_date_ms(2026, 2, 15);
        let (s, e) = cycle_bounds(31, feb);
        assert_eq!(utc_ymd(s), (2026, 1, 31));
        assert_eq!(utc_ymd(e), (2026, 2, 28));

        let mar = utc_date_ms(2026, 3, 15);
        let (s2, e2) = cycle_bounds(31, mar);
        assert_eq!(utc_ymd(s2), (2026, 2, 28));
        assert_eq!(utc_ymd(e2), (2026, 3, 31));

        let leap_feb = utc_date_ms(2028, 2, 29);
        let (s3, e3) = cycle_bounds(31, leap_feb);
        assert_eq!(utc_ymd(s3), (2028, 2, 29));
        assert_eq!(utc_ymd(e3), (2028, 3, 31));
    }

    #[test]
    fn parse_cost_report_sums_in_range_and_scrubs_admin_key() {
        let start = utc_date_ms(2026, 11, 2);
        let end = utc_date_ms(2026, 12, 2);
        let body = json!({
            "data": [
                { "starting_at": "2026-11-01T00:00:00Z", "results": [{ "amount": "999.0", "currency": "USD" }] },
                { "starting_at": "2026-11-02T00:00:00Z", "results": [{ "amount": "123.5", "currency": "USD" }, { "amount": 26.5, "currency": "USD" }] },
                { "starting_at": "2026-12-02T00:00:00Z", "results": [{ "amount": "500.0", "currency": "USD" }] }
            ],
            "has_more": false
        })
        .to_string();
        let page = parse_cost_report_page(
            200,
            body.as_bytes(),
            start,
            Some(end),
            "sk-ant-admin-secret123",
            None,
        )
        .unwrap();
        assert_eq!(page.buckets, 1);
        assert!((page.spent_minor - 150.0).abs() < 1e-9);
        assert_eq!(page.next_page, None);

        let err_body = json!({
            "error": { "message": "bad key sk-ant-admin-secret123 rejected" }
        })
        .to_string();
        let err = parse_cost_report_page(
            401,
            err_body.as_bytes(),
            start,
            Some(end),
            "sk-ant-admin-secret123",
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind, CostReportErrorKind::Credential);
        assert!(!err.message.contains("sk-ant-admin-secret123"));
        assert!(err.message.contains("[admin key]"));
    }

    #[test]
    fn workspace_cost_report_uri_and_row_filtering() {
        let start = utc_date_ms(2026, 12, 1);
        let end = utc_date_ms(2027, 1, 1);
        let uri = cost_report_uri(None, start, None, true).unwrap();
        assert!(
            uri.to_string().contains("group_by%5B%5D=workspace_id"),
            "{uri}"
        );
        let plain = cost_report_uri(None, start, None, false).unwrap();
        assert!(!plain.to_string().contains("group_by"));

        let body = json!({
            "data": [{
                "starting_at": "2026-12-01T00:00:00Z",
                "results": [
                    { "workspace_id": "wrkspc_fable", "amount": "420.5", "currency": "USD" },
                    { "workspace_id": "wrkspc_other", "amount": "900.0", "currency": "USD" },
                    { "workspace_id": null, "amount": "75.0", "currency": "USD" }
                ]
            }],
            "has_more": false
        })
        .to_string();

        let fable = parse_cost_report_page(
            200,
            body.as_bytes(),
            start,
            Some(end),
            "sk-ant-admin-secret123",
            Some(CostReportWorkspace::Id("wrkspc_fable")),
        )
        .unwrap();
        assert!((fable.spent_minor - 420.5).abs() < 1e-9);

        let default_ws = parse_cost_report_page(
            200,
            body.as_bytes(),
            start,
            Some(end),
            "sk-ant-admin-secret123",
            Some(CostReportWorkspace::DefaultWorkspace),
        )
        .unwrap();
        assert!((default_ws.spent_minor - 75.0).abs() < 1e-9);

        let org_wide = parse_cost_report_page(
            200,
            body.as_bytes(),
            start,
            Some(end),
            "sk-ant-admin-secret123",
            None,
        )
        .unwrap();
        assert!((org_wide.spent_minor - 1395.5).abs() < 1e-9);
    }
}
