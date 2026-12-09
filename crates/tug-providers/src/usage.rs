//! Read-only zero-spend Anthropic OAuth usage probe (`/api/oauth/usage`).
//!
//! Builds probe requests and parses usage buckets, scoped weekly model limits,
//! extra-usage spend, and banked reset credits into domain types.

use std::time::Duration;

use http::header::{ACCEPT, HeaderName, HeaderValue, USER_AGENT};
use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use tug_domain::{
    AnthropicProbe, ProbedBucket, ProbedResetCredits, ProbedScopedWeekly, Spend, Text, Time, Used,
};

use crate::text::safe_line;
use crate::token::{
    AccessToken, AuthRequest, get_with, iso8601_millis, json_f64, retry_after_header, url_at,
};

/// Zero-spend Anthropic OAuth usage endpoint with banked-reset counts.
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1";

/// Path and query of [`USAGE_URL`].
const USAGE_PATH_AND_QUERY: &str = "/api/oauth/usage?cedar_ember=1";

/// Beta header required by `/api/oauth/usage`.
pub const OAUTH_USAGE_BETA: &str = "oauth-2025-04-20";

/// User-Agent required for `cedar_ember` banked-reset eligibility.
pub const USAGE_USER_AGENT: &str = "claude-cli/2.1.288 (external, cli)";

/// Per-account probe timeout.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum reset credit count reported by any display surface.
pub(crate) const RESET_CREDIT_COUNT_MAX: u8 = 99;

/// `anthropic-beta` header name.
const ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");

/// Derives the Anthropic usage probe URL for `origin` (for `test.upstream`),
/// or [`USAGE_URL`] for [`crate::API_ORIGIN`].
#[must_use]
pub fn usage_url(origin: &Uri) -> Uri {
    url_at(origin, USAGE_PATH_AND_QUERY)
}

/// Builds the zero-spend `GET /api/oauth/usage?cedar_ember=1` probe request.
#[must_use]
pub fn usage_request(token: &AccessToken, url: &Uri) -> AuthRequest {
    let mut req = get_with(token, url);
    req.insert_header(ANTHROPIC_BETA, HeaderValue::from_static(OAUTH_USAGE_BETA));
    req.insert_header(ACCEPT, HeaderValue::from_static("application/json"));
    req.insert_header(USER_AGENT, HeaderValue::from_static(USAGE_USER_AGENT));
    req
}

/// Outcome of reading an Anthropic `/api/oauth/usage` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageReply {
    /// Parsed usage buckets, spend, and banked reset counts.
    Ok(Box<AnthropicProbe>),
    /// Non-2xx response or invalid JSON.
    Refused {
        /// HTTP status code.
        status: StatusCode,
        /// Cleaned error detail, if present.
        detail: Option<Text>,
        /// Parsed `Retry-After` wait, if present.
        retry_after: Option<Duration>,
    },
}

/// Parses an Anthropic `/api/oauth/usage` reply at `now`.
#[must_use]
pub fn read_usage_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now: Time,
) -> UsageReply {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    if status.is_success() {
        return match parsed {
            Some(data) => UsageReply::Ok(Box::new(normalize_usage_payload(&data, now))),
            None => UsageReply::Refused {
                status,
                detail: Text::new("the usage reply is not JSON"),
                retry_after: None,
            },
        };
    }
    UsageReply::Refused {
        status,
        detail: refused_detail(parsed.as_ref(), body),
        retry_after: retry_after_header(headers, now),
    }
}

fn refused_detail(parsed: Option<&Value>, body: &[u8]) -> Option<Text> {
    if let Some(msg) = parsed
        .and_then(|v| v.pointer("/error/message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return safe_line(msg, 200);
    }
    if let Some(v) = parsed {
        let serialized = v.to_string();
        return safe_line(&serialized, 200);
    }
    safe_line(&String::from_utf8_lossy(body), 200)
}

/// Normalizes a decoded `/api/oauth/usage` JSON object.
#[must_use]
pub fn normalize_usage_payload(data: &Value, now: Time) -> AnthropicProbe {
    let scoped = scoped_weekly_limits(data);
    let scoped_sonnet = find_scoped(&scoped, "sonnet");
    let scoped_fable = find_scoped(&scoped, "fable");
    let limits = data.get("limits").and_then(Value::as_array);
    let session_listed = limits.is_some_and(|list| {
        list.iter()
            .any(|item| item.get("kind").and_then(Value::as_str) == Some("session"))
    });
    AnthropicProbe {
        five_hour: normalize_usage_bucket(data.get("five_hour")),
        seven_day: normalize_usage_bucket(data.get("seven_day")),
        seven_day_sonnet: normalize_usage_bucket(data.get("seven_day_sonnet")).or(scoped_sonnet),
        seven_day_fable: scoped_fable,
        scoped_weekly: scoped,
        scoped_weekly_listed: limits.is_some(),
        session_listed,
        spend: normalize_spend(data),
        reset_credits: banked_resets(data.get("cedar_ember"), now),
    }
}

fn find_scoped(scoped: &[ProbedScopedWeekly], family: &str) -> Option<ProbedBucket> {
    scoped
        .iter()
        .find(|entry| entry.family.as_str() == family)
        .map(|entry| entry.bucket)
}

/// Extracts per-model weekly limits from the payload's `limits` array.
fn scoped_weekly_limits(data: &Value) -> Vec<ProbedScopedWeekly> {
    let Some(limits) = data.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<ProbedScopedWeekly> = Vec::new();
    for item in limits {
        if item.get("group").and_then(Value::as_str) != Some("weekly") {
            continue;
        }
        let Some(raw_name) = item
            .pointer("/scope/model/display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(family) = Text::new(&raw_name.to_ascii_lowercase()) else {
            continue;
        };
        let Some(bucket) = normalize_scoped_entry(item) else {
            continue;
        };
        if let Some(existing) = out.iter_mut().find(|e| e.family == family) {
            existing.bucket = bucket;
        } else {
            out.push(ProbedScopedWeekly { family, bucket });
        }
    }
    out
}

fn normalize_scoped_entry(item: &Value) -> Option<ProbedBucket> {
    let used = parse_percent(item.get("percent"));
    let resets_at = parse_reset_time(item.get("resets_at"));
    Some(ProbedBucket { used, resets_at })
}

/// Normalizes one utilization/reset bucket object from `/api/oauth/usage`.
fn normalize_usage_bucket(raw: Option<&Value>) -> Option<ProbedBucket> {
    let obj = raw?.as_object()?;
    let pct = obj
        .get("used_percentage")
        .or_else(|| obj.get("utilization"))
        .or_else(|| obj.get("usedPercentage"));
    let reset = obj
        .get("resets_at")
        .or_else(|| obj.get("resetsAt"))
        .or_else(|| obj.get("reset_at"))
        .or_else(|| obj.get("resetAt"));
    Some(ProbedBucket {
        used: parse_percent(pct),
        resets_at: parse_reset_time(reset),
    })
}

fn parse_percent(raw: Option<&Value>) -> Option<Used> {
    let v = json_f64(raw)?;
    Used::new(v / 100.0).ok()
}

fn parse_reset_time(raw: Option<&Value>) -> Option<Time> {
    let val = raw?;
    match val {
        Value::Number(n) => epoch_to_time(n.as_f64()?),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(num) = trimmed.parse::<f64>()
                && num.is_finite()
            {
                return epoch_to_time(num);
            }
            iso8601_millis(trimmed).map(Time::from_millis)
        }
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

fn epoch_to_time(raw: f64) -> Option<Time> {
    if !raw.is_finite() {
        return None;
    }
    let ms = if raw < 1e12 { raw * 1000.0 } else { raw };
    if !ms.is_finite() || ms < (i64::MIN as f64) || ms > (i64::MAX as f64) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(Time::from_millis(ms as i64))
}

/// Normalizes extra-usage and spend fields into a domain [`Spend`] record.
fn normalize_spend(data: &Value) -> Option<Spend> {
    let extra = data.get("extra_usage").and_then(Value::as_object);
    let spend = data.get("spend").and_then(Value::as_object);
    if extra.is_none() && spend.is_none() {
        return None;
    }
    let used_obj = spend.and_then(|s| s.get("used")).and_then(Value::as_object);
    let limit_obj = spend
        .and_then(|s| s.get("limit"))
        .and_then(Value::as_object);
    let used_minor = used_obj.and_then(|m| parse_minor(m.get("amount_minor")));
    let limit_minor = limit_obj.and_then(|m| parse_minor(m.get("amount_minor")));
    let currency = used_obj
        .and_then(|m| non_empty_str(m.get("currency")))
        .or_else(|| limit_obj.and_then(|m| non_empty_str(m.get("currency"))))
        .or_else(|| extra.and_then(|e| non_empty_str(e.get("currency"))))
        .and_then(Text::new);
    let raw_exp = used_obj
        .and_then(|m| m.get("exponent"))
        .or_else(|| limit_obj.and_then(|m| m.get("exponent")))
        .or_else(|| extra.and_then(|e| e.get("decimal_places")));
    let exponent = parse_exponent(raw_exp);
    let enabled = extra
        .and_then(|e| e.get("is_enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let user_disabled = extra
        .and_then(|e| e.get("user_disabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let disabled_reason = extra
        .and_then(|e| e.get("disabled_reason"))
        .and_then(Value::as_str)
        .and_then(Text::new);
    Some(Spend {
        enabled,
        used_minor,
        limit_minor,
        currency,
        exponent,
        user_disabled,
        disabled_reason,
    })
}

fn non_empty_str(raw: Option<&Value>) -> Option<&str> {
    raw.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn parse_minor(raw: Option<&Value>) -> Option<i64> {
    let val = raw?;
    if let Some(i) = val.as_i64() {
        return Some(i);
    }
    let f = json_f64(Some(val))?;
    if f < (i64::MIN as f64) || f > (i64::MAX as f64) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(f.round() as i64)
}

fn parse_exponent(raw: Option<&Value>) -> Option<i32> {
    let Some(val) = raw else {
        return Some(2);
    };
    if val.is_null() {
        return Some(2);
    }
    if let Some(i) = val.as_i64() {
        return i32::try_from(i).ok();
    }
    let f = val.as_f64()?;
    if !f.is_finite() {
        return Some(2);
    }
    if f.fract() != 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    i32::try_from(f as i64).ok()
}

/// Truncates and caps a reset credit count to `0..=99`.
pub(crate) fn credit_count(raw: Option<&Value>) -> Option<u8> {
    let n = json_f64(raw).filter(|&n| n >= 0.0)?;
    let clamped = n.trunc().min(f64::from(RESET_CREDIT_COUNT_MAX));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(clamped as u8)
}

/// Summarizes banked reset credits from the `cedar_ember` block. Grant IDs
/// and `next_grant_id` are deliberately never retained here.
fn banked_resets(raw: Option<&Value>, now: Time) -> Option<ProbedResetCredits> {
    let block = raw?.as_object()?;
    if block.get("eligible").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let grants = block.get("grants").and_then(Value::as_array)?;
    let mut available: u16 = 0;
    let mut applicable: u16 = 0;
    let mut fable: u16 = 0;
    let mut expires_at: Option<Time> = None;
    let mut fable_expires_at: Option<Time> = None;
    for grant in grants {
        let Some(obj) = grant.as_object() else {
            continue;
        };
        let Some(left) = credit_count(obj.get("resets_left")).filter(|&n| n > 0) else {
            continue;
        };
        let ends = obj
            .get("ends_at")
            .and_then(Value::as_str)
            .and_then(iso8601_millis)
            .map(Time::from_millis);
        if ends.is_some_and(|e| e <= now) {
            continue;
        }
        available = available.saturating_add(u16::from(left));
        if obj.get("usable_now").and_then(Value::as_bool) == Some(true)
            && obj.get("paused").and_then(Value::as_bool) != Some(true)
        {
            applicable = applicable.saturating_add(u16::from(left));
        }
        if is_fable_reset(obj.get("clears")) {
            fable = fable.saturating_add(u16::from(left));
            update_soonest(&mut fable_expires_at, ends);
        } else {
            update_soonest(&mut expires_at, ends);
        }
    }
    let cap = |v: u16| {
        u8::try_from(v.min(u16::from(RESET_CREDIT_COUNT_MAX))).unwrap_or(RESET_CREDIT_COUNT_MAX)
    };
    Some(ProbedResetCredits {
        available: cap(available),
        applicable: Some(cap(applicable)),
        expires_at,
        fable: cap(fable),
        fable_expires_at,
    })
}

fn update_soonest(slot: &mut Option<Time>, candidate: Option<Time>) {
    if let Some(t) = candidate
        && slot.is_none_or(|prev| t < prev)
    {
        *slot = Some(t);
    }
}

/// Returns `true` when a grant clears only the Fable overage bucket and not
/// the shared seven-day bucket.
fn is_fable_reset(clears: Option<&Value>) -> bool {
    let Some(list) = clears.and_then(Value::as_array) else {
        return false;
    };
    let mut has_fable = false;
    let mut has_shared = false;
    for item in list {
        match item.as_str() {
            Some("seven_day_overage_included") => has_fable = true,
            Some("seven_day") => has_shared = true,
            _ => {}
        }
    }
    has_fable && !has_shared
}

/// Formats a normalized [`Spend`] record as `"$12.34 of $10,000.00"` or
/// `"unknown"`.
#[must_use]
pub fn format_money(spend: &Spend) -> String {
    let Some(exp) = spend.valid_exponent() else {
        return "unknown".to_owned();
    };
    let currency = spend.currency.as_ref().map(Text::as_str);
    let used = spend.used_minor.map(|m| format_minor(m, exp, currency));
    let limit = spend.limit_minor.map(|m| format_minor(m, exp, currency));
    match (used, limit) {
        (Some(u), Some(l)) => format!("{u} of {l}"),
        (Some(u), None) => u,
        (None, Some(l)) => format!("cap {l}"),
        (None, None) => "unknown".to_owned(),
    }
}

fn format_minor(minor: i64, exp: u32, currency: Option<&str>) -> String {
    let negative = minor < 0;
    let abs = minor.unsigned_abs();
    let scale = 10_u64.pow(exp);
    let whole = abs / scale;
    let frac = abs % scale;
    let grouped = format_grouped(whole);
    let number = if exp == 0 {
        grouped
    } else {
        format!("{grouped}.{frac:0width$}", width = exp as usize)
    };
    let sign = if negative { "-" } else { "" };
    let symbol = match currency {
        Some("USD") => Some("$"),
        Some("EUR") => Some("\u{20ac}"),
        Some("GBP") => Some("\u{00a3}"),
        Some("JPY") => Some("\u{00a5}"),
        _ => None,
    };
    match (symbol, currency) {
        (Some(sym), _) => format!("{sign}{sym}{number}"),
        (None, Some(code)) if !code.is_empty() => format!("{sign}{number} {code}"),
        (None, _) => format!("{sign}{number}"),
    }
}

fn format_grouped(mut value: u64) -> String {
    let mut parts = Vec::new();
    loop {
        if value < 1000 {
            parts.push(value.to_string());
            break;
        }
        parts.push(format!("{:03}", value % 1000));
        value /= 1000;
    }
    parts.reverse();
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_request_carries_required_beta_and_user_agent_headers() {
        let token = AccessToken::new("fake-token").unwrap();
        let url = usage_url(&Uri::from_static(crate::API_ORIGIN));
        assert_eq!(url, Uri::from_static(USAGE_URL));
        let req = usage_request(&token, &url).into_http();
        assert_eq!(req.method(), http::Method::GET);
        assert_eq!(req.headers()["authorization"], "Bearer fake-token");
        assert_eq!(req.headers()["anthropic-beta"], OAUTH_USAGE_BETA);
        assert_eq!(req.headers()["user-agent"], USAGE_USER_AGENT);
        assert_eq!(req.headers()["accept"], "application/json");
    }

    const SAMPLE_USAGE: &[u8] = br#"{
            "five_hour": {"utilization": 25, "resets_at": "2026-10-10T10:00:00Z"},
            "seven_day": {"utilization": 60, "resets_at": "2026-10-15T00:00:00Z"},
            "limits": [
                {"kind": "session", "group": "five_hour", "percent": 25},
                {"group": "weekly", "scope": {"model": {"display_name": "Fable"}}, "percent": 15, "resets_at": "2026-10-14T00:00:00Z"},
                {"group": "weekly", "scope": {"model": {"display_name": "Sonnet"}}, "percent": 40, "resets_at": "2026-10-14T00:00:00Z"}
            ],
            "extra_usage": {"is_enabled": true, "user_disabled": false},
            "spend": {
                "used": {"amount_minor": 4237, "currency": "USD", "exponent": 2},
                "limit": {"amount_minor": 1000000, "currency": "USD", "exponent": 2}
            },
            "cedar_ember": {
                "eligible": true,
                "next_grant_id": "secret-grant-id-never-stored",
                "grants": [
                    {"id": "grant-1", "resets_left": 1, "ends_at": "2026-12-01T00:00:00+00:00", "clears": ["five_hour", "seven_day"], "usable_now": true, "paused": false},
                    {"id": "grant-2", "resets_left": 1, "ends_at": "2027-03-01T00:00:00+00:00", "clears": ["seven_day_overage_included"], "usable_now": true, "paused": false}
                ]
            }
        }"#;

    #[test]
    fn read_usage_reply_parses_buckets_and_scoped_limits() {
        let now = Time::from_millis(1_791_000_000_000);
        let UsageReply::Ok(probe) =
            read_usage_reply(StatusCode::OK, &HeaderMap::new(), SAMPLE_USAGE, now)
        else {
            panic!("expected Ok");
        };
        assert_eq!(probe.five_hour.unwrap().used.unwrap().value(), 0.25);
        assert_eq!(probe.seven_day.unwrap().used.unwrap().value(), 0.60);
        assert_eq!(probe.seven_day_fable.unwrap().used.unwrap().value(), 0.15);
        assert_eq!(probe.seven_day_sonnet.unwrap().used.unwrap().value(), 0.40);
        assert!(probe.scoped_weekly_listed && probe.session_listed);
    }

    #[test]
    fn read_usage_reply_parses_spend_and_cedar_ember_without_grant_ids() {
        let now = Time::from_millis(1_791_000_000_000);
        let UsageReply::Ok(probe) =
            read_usage_reply(StatusCode::OK, &HeaderMap::new(), SAMPLE_USAGE, now)
        else {
            panic!("expected Ok");
        };
        let spend = probe.spend.as_ref().unwrap();
        assert!(spend.enabled);
        assert_eq!(format_money(spend), "$42.37 of $10,000.00");
        let resets = probe.reset_credits.unwrap();
        assert_eq!(
            (resets.available, resets.applicable, resets.fable),
            (2, Some(2), 1)
        );
        assert!(resets.expires_at.is_some() && resets.fable_expires_at.is_some());
        assert!(!format!("{probe:?}").contains("secret-grant-id"));
    }

    #[test]
    fn format_money_handles_currencies_and_invalid_exponents() {
        let jpy = Spend {
            enabled: true,
            used_minor: Some(500),
            limit_minor: None,
            currency: Text::new("JPY"),
            exponent: Some(0),
            user_disabled: false,
            disabled_reason: None,
        };
        assert_eq!(format_money(&jpy), "\u{00a5}500");

        let xyz = Spend {
            enabled: true,
            used_minor: Some(42),
            limit_minor: Some(100),
            currency: Text::new("XYZ"),
            exponent: Some(2),
            user_disabled: false,
            disabled_reason: None,
        };
        assert_eq!(format_money(&xyz), "0.42 XYZ of 1.00 XYZ");

        for bad in [Some(-1), Some(7), Some(101), None] {
            let s = Spend {
                exponent: bad,
                ..jpy.clone()
            };
            assert_eq!(format_money(&s), "unknown");
        }
    }
}
