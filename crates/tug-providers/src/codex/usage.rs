//! Read-only zero-spend Codex subscription usage probe (`/backend-api/wham/usage`).
//!
//! Kept isolated from the Anthropic usage probe so credentials never cross
//! between providers.

use std::time::Duration;

use http::header::{ACCEPT, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use tug_domain::{
    CodexBucketReading, CodexProbe, ProbedBucket, ProbedResetCredits, Text, Time, Used,
};

use crate::codex::quota::{CodexWindow, window_bucket};
use crate::text::safe_line;
use crate::token::{AccessToken, AuthRequest, get_with, json_f64, retry_after_header, url_at};
use crate::usage::credit_count;

/// Zero-spend Codex usage endpoint.
pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Path of [`CODEX_USAGE_URL`].
const CODEX_USAGE_PATH: &str = "/backend-api/wham/usage";

/// ChatGPT workspace header required by `/backend-api/wham/usage`.
const CHATGPT_ACCOUNT_ID: HeaderName = HeaderName::from_static("chatgpt-account-id");

/// Derives the Codex usage probe URL for `origin` (for `test.codex_upstream`),
/// or [`CODEX_USAGE_URL`] for [`crate::CODEX_ORIGIN`].
#[must_use]
pub fn codex_usage_url(origin: &Uri) -> Uri {
    url_at(origin, CODEX_USAGE_PATH)
}

/// Builds the zero-spend `GET /backend-api/wham/usage` probe request. Returns
/// `None` if `account_id` is empty or contains invalid header bytes.
#[must_use]
pub fn codex_usage_request(
    token: &AccessToken,
    account_id: &str,
    url: &Uri,
) -> Option<AuthRequest> {
    if account_id.trim().is_empty() {
        return None;
    }
    let header_val = HeaderValue::from_str(account_id.trim()).ok()?;
    let mut req = get_with(token, url);
    req.insert_header(CHATGPT_ACCOUNT_ID, header_val);
    req.insert_header(ACCEPT, HeaderValue::from_static("application/json"));
    Some(req)
}

/// Outcome of reading a Codex `/backend-api/wham/usage` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexUsageReply {
    /// Parsed shared windows, model-scoped buckets, plan type, and reset credits.
    Ok(CodexProbe),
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

/// Parses a Codex `/backend-api/wham/usage` reply at `now`.
#[must_use]
pub fn read_codex_usage_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now: Time,
) -> CodexUsageReply {
    if !status.is_success() {
        return CodexUsageReply::Refused {
            status,
            detail: safe_line(&format!("HTTP {}", status.as_u16()), 200),
            retry_after: retry_after_header(headers, now),
        };
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(data) => CodexUsageReply::Ok(normalize_codex_usage_payload(&data)),
        Err(_) => CodexUsageReply::Refused {
            status,
            detail: Text::new("the Codex usage reply is not JSON"),
            retry_after: None,
        },
    }
}

#[derive(Debug, Clone, Copy)]
struct ParsedWindow {
    used: Used,
    resets_at: Option<Time>,
    seconds: f64,
}

#[derive(Debug, Default)]
struct Classified {
    five_hour: Option<ParsedWindow>,
    seven_day: Option<ParsedWindow>,
}

/// Normalizes a decoded `/backend-api/wham/usage` JSON object.
#[must_use]
pub fn normalize_codex_usage_payload(data: &Value) -> CodexProbe {
    let rate_limit = data.get("rate_limit").or_else(|| data.get("rate_limits"));
    let shared = classify(rate_limit);
    let mut model_buckets = Vec::new();
    let mut extra_five_hour: Option<ParsedWindow> = None;

    for (slug, name, extra) in additional_limits(data.get("additional_rate_limits")) {
        let reading = classify(Some(extra));
        if let Some(fh) = reading.five_hour
            && extra_five_hour.is_none_or(|prev| fh.used.value() > prev.used.value())
        {
            extra_five_hour = Some(fh);
        }
        if let Some(sd) = reading.seven_day
            && let Some(slug_text) = Text::new(&slug)
        {
            let name_text = Text::new(&name).unwrap_or_else(|| slug_text.clone());
            model_buckets.push(CodexBucketReading {
                slug: slug_text,
                name: name_text,
                used: sd.used,
                resets_at: sd.resets_at,
            });
        }
    }

    let five_hour = shared.five_hour.or(extra_five_hour).map(to_probed);
    let seven_day = shared.seven_day.map(to_probed);
    let plan_type = data
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(Text::new);
    let reset_credits = parse_reset_credits(data.get("rate_limit_reset_credits"));

    CodexProbe {
        five_hour,
        seven_day,
        model_buckets,
        plan_type,
        reset_credits,
    }
}

fn to_probed(w: ParsedWindow) -> ProbedBucket {
    ProbedBucket {
        used: Some(w.used),
        resets_at: w.resets_at,
    }
}

fn classify(rate_limit: Option<&Value>) -> Classified {
    let Some(obj) = rate_limit.and_then(Value::as_object) else {
        return Classified::default();
    };
    let mut out = Classified::default();
    for val in obj.values() {
        let Some(w) = parse_window(val) else {
            continue;
        };
        match window_bucket(w.seconds / 60.0) {
            Some(CodexWindow::FiveHour) if out.five_hour.is_none() => out.five_hour = Some(w),
            Some(CodexWindow::Weekly) if out.seven_day.is_none() => out.seven_day = Some(w),
            _ => {}
        }
    }
    out
}

fn parse_window(raw: &Value) -> Option<ParsedWindow> {
    let obj = raw.as_object()?;
    let used_pct = json_f64(
        obj.get("used_percent")
            .or_else(|| obj.get("usedPercentage"))
            .or_else(|| obj.get("utilization")),
    )?;
    let seconds = json_f64(
        obj.get("limit_window_seconds")
            .or_else(|| obj.get("window_seconds")),
    )?;
    if seconds <= 0.0 {
        return None;
    }
    let used = Used::new(used_pct / 100.0).ok()?;
    let resets_at = json_f64(obj.get("reset_at").or_else(|| obj.get("resetAt")))
        .filter(|&r| r > 0.0)
        .and_then(seconds_to_time);
    Some(ParsedWindow {
        used,
        resets_at,
        seconds,
    })
}

fn seconds_to_time(secs: f64) -> Option<Time> {
    let ms = secs * 1000.0;
    if !ms.is_finite() || ms < (i64::MIN as f64) || ms > (i64::MAX as f64) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(Time::from_millis(ms as i64))
}

fn additional_limits(raw: Option<&Value>) -> Vec<(String, String, &Value)> {
    let Some(val) = raw else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        let mut out = Vec::new();
        for entry in arr {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let feature = obj
                .get("metered_feature")
                .and_then(Value::as_str)
                .map(|s| s.strip_prefix("codex_").unwrap_or(s))
                .unwrap_or("");
            let label = obj.get("limit_name").and_then(Value::as_str).unwrap_or("");
            let slug = if !feature.is_empty() { feature } else { label };
            if slug.is_empty() {
                continue;
            }
            let name = if !label.is_empty() { label } else { slug };
            let rl = obj.get("rate_limit").unwrap_or(entry);
            out.push((slug.to_owned(), name.to_owned(), rl));
        }
        return out;
    }
    if let Some(map) = val.as_object() {
        return map
            .iter()
            .map(|(k, v)| {
                let rl = v.get("rate_limit").unwrap_or(v);
                (k.clone(), k.clone(), rl)
            })
            .collect();
    }
    Vec::new()
}

fn parse_reset_credits(raw: Option<&Value>) -> Option<ProbedResetCredits> {
    let obj = raw?.as_object()?;
    let available = credit_count(obj.get("available_count"))?;
    let applicable = credit_count(obj.get("applicable_available_count"));
    Some(ProbedResetCredits {
        available,
        applicable,
        expires_at: None,
        fable: 0,
        fable_expires_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_usage_parses_list_and_extra_five_hour_fallback() {
        let body = br#"{
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {"used_percent": 7, "limit_window_seconds": 604800, "reset_at": 1700604800},
                "secondary_window": null
            },
            "additional_rate_limits": [
                {
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "metered_feature": "codex_bengalfox",
                    "rate_limit": {
                        "primary_window": {"used_percent": 40, "limit_window_seconds": 18000, "reset_at": 1700018000},
                        "secondary_window": {"used_percent": 3, "limit_window_seconds": 604800, "reset_at": 1700604800}
                    }
                }
            ],
            "rate_limit_reset_credits": {
                "available_count": 2,
                "applicable_available_count": 1
            }
        }"#;
        let CodexUsageReply::Ok(probe) = read_codex_usage_reply(
            StatusCode::OK,
            &HeaderMap::new(),
            body,
            Time::from_millis(1_700_000_000_000),
        ) else {
            panic!("expected Ok");
        };
        assert_eq!(probe.five_hour.unwrap().used.unwrap().value(), 0.40);
        assert_eq!(probe.seven_day.unwrap().used.unwrap().value(), 0.07);
        assert_eq!(probe.model_buckets.len(), 1);
        assert_eq!(probe.model_buckets[0].slug.as_str(), "bengalfox");
        assert_eq!(probe.model_buckets[0].name.as_str(), "GPT-5.3-Codex-Spark");
        assert_eq!(probe.plan_type.unwrap().as_str(), "pro");
        let credits = probe.reset_credits.unwrap();
        assert_eq!((credits.available, credits.applicable), (2, Some(1)));
    }

    #[test]
    fn codex_usage_429_parses_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, HeaderValue::from_static("480"));
        let CodexUsageReply::Refused {
            status,
            retry_after,
            ..
        } = read_codex_usage_reply(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            b"",
            Time::from_millis(1_700_000_000_000),
        )
        else {
            panic!("expected Refused");
        };
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry_after, Some(Duration::from_secs(480)));
    }
}
