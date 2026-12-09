//! Codex rate-limit reset credits wire requests and response parsers
//! (`/backend-api/wham/rate-limit-reset-credits` and `.../consume`).
//!
//! Kept strictly isolated from Anthropic endpoints so credentials never cross
//! between providers.

use std::time::Duration;

use http::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use tug_domain::{CodexResetCredit, Text, Time};

use crate::text::safe_line;
use crate::token::{
    AccessToken, AuthRequest, get_with, iso8601_millis, json_string, post_json_accept,
    retry_after_header, url_at,
};

/// Default Codex reset credit detail endpoint.
pub const CODEX_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

/// Default Codex reset credit consume endpoint.
pub const CODEX_RESET_CREDITS_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

/// Timeout for an irreversible Codex reset credit consume call.
pub const CODEX_RESET_CLAIM_TIMEOUT: Duration = Duration::from_secs(20);

const CODEX_RESET_CREDITS_PATH: &str = "/backend-api/wham/rate-limit-reset-credits";
const CODEX_RESET_CONSUME_PATH: &str = "/backend-api/wham/rate-limit-reset-credits/consume";
const CHATGPT_ACCOUNT_ID: HeaderName = HeaderName::from_static("chatgpt-account-id");

/// Derives the Codex reset credit details URL for `origin`.
#[must_use]
pub fn codex_reset_credits_url(origin: &Uri) -> Uri {
    url_at(origin, CODEX_RESET_CREDITS_PATH)
}

/// Derives the Codex reset credit consume URL for `origin`.
#[must_use]
pub fn codex_reset_consume_url(origin: &Uri) -> Uri {
    url_at(origin, CODEX_RESET_CONSUME_PATH)
}

/// Builds `GET /backend-api/wham/rate-limit-reset-credits`.
#[must_use]
pub fn codex_reset_credits_request(
    token: &AccessToken,
    account_id: &str,
    url: &Uri,
) -> Option<AuthRequest> {
    let acct = HeaderValue::from_str(account_id.trim()).ok()?;
    if account_id.trim().is_empty() {
        return None;
    }
    let mut req = get_with(token, url);
    req.insert_header(CHATGPT_ACCOUNT_ID, acct);
    req.insert_header(ACCEPT, HeaderValue::from_static("application/json"));
    Some(req)
}

/// Builds `POST /backend-api/wham/rate-limit-reset-credits/consume`.
///
/// Only includes `credit_id` when `Some` and non-empty.
#[must_use]
pub fn codex_reset_consume_request(
    token: &AccessToken,
    account_id: &str,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    url: &Uri,
) -> Option<AuthRequest> {
    if account_id.trim().is_empty() || redeem_request_id.trim().is_empty() {
        return None;
    }
    let acct = HeaderValue::from_str(account_id.trim()).ok()?;
    let body = match credit_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cid) => format!(
            r#"{{"redeem_request_id":{},"credit_id":{}}}"#,
            json_string(redeem_request_id),
            json_string(cid),
        ),
        None => format!(
            r#"{{"redeem_request_id":{}}}"#,
            json_string(redeem_request_id)
        ),
    };
    let mut req = post_json_accept(url, body);
    req.insert_header(AUTHORIZATION, token.bearer().clone());
    req.insert_header(CHATGPT_ACCOUNT_ID, acct);
    Some(req)
}

/// Decoded payload of `GET /backend-api/wham/rate-limit-reset-credits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexResetDetails {
    /// Detail rows with ISO-8601 expiry timestamps and plan-support flags.
    pub credits: Vec<CodexResetCredit>,
    /// Upstream `available_count`, else the number of `"available"` rows.
    pub available_count: u32,
}

/// Outcome of reading a Codex reset credit detail response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexResetDetailsReply {
    /// Parsed credit rows and holdings count.
    Ok(CodexResetDetails),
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

/// Parses a `GET /backend-api/wham/rate-limit-reset-credits` reply.
#[must_use]
pub fn read_codex_reset_details_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now: Time,
) -> CodexResetDetailsReply {
    if !status.is_success() {
        return CodexResetDetailsReply::Refused {
            status,
            detail: safe_line(&format!("HTTP {}", status.as_u16()), 200),
            retry_after: retry_after_header(headers, now),
        };
    }
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return CodexResetDetailsReply::Refused {
            status,
            detail: Text::new("the Codex reset credits reply is not JSON"),
            retry_after: None,
        };
    };
    let credits: Vec<CodexResetCredit> = data
        .get("credits")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_credit_row).collect())
        .unwrap_or_default();
    let fallback = u32::try_from(
        credits
            .iter()
            .filter(|c| c.status.as_deref() == Some("available"))
            .count(),
    )
    .unwrap_or(u32::MAX);
    let available_count = data
        .get("available_count")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(fallback);
    CodexResetDetailsReply::Ok(CodexResetDetails {
        credits,
        available_count,
    })
}

/// Decoded JSON verdict body of `POST.../rate-limit-reset-credits/consume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexResetConsume {
    /// Upstream verdict code (`"reset"`, `"already_redeemed"`, `"no_credit"`,
    /// `"nothing_to_reset"`). Always read from the body, never inferred from
    /// HTTP 200.
    pub code: Option<Text>,
    /// Number of windows cleared, if stated.
    pub windows_reset: u32,
    /// Updated credit row returned by upstream, if any.
    pub credit: Option<CodexResetCredit>,
}

/// Outcome of reading a Codex reset credit consume response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexResetConsumeReply {
    /// Decoded JSON verdict from a 2xx response.
    Ok(CodexResetConsume),
    /// Non-2xx response or unreadable JSON body (claim outcome is unknown).
    Refused {
        /// HTTP status code.
        status: StatusCode,
        /// Cleaned error detail, if present.
        detail: Option<Text>,
    },
}

/// Parses a `POST.../rate-limit-reset-credits/consume` reply.
#[must_use]
pub fn read_codex_reset_consume_reply(status: StatusCode, body: &[u8]) -> CodexResetConsumeReply {
    if !status.is_success() {
        return CodexResetConsumeReply::Refused {
            status,
            detail: safe_line(&format!("HTTP {}", status.as_u16()), 200),
        };
    }
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return CodexResetConsumeReply::Refused {
            status,
            detail: Text::new("the Codex reset consume reply is not JSON"),
        };
    };
    let windows_reset = data
        .get("windows_reset")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    CodexResetConsumeReply::Ok(CodexResetConsume {
        code: data
            .get("code")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 64)),
        windows_reset,
        credit: data.get("credit").and_then(parse_credit_row),
    })
}

fn parse_credit_row(raw: &Value) -> Option<CodexResetCredit> {
    let obj = raw.as_object()?;
    let id_raw = obj.get("id").and_then(Value::as_str)?.trim();
    if id_raw.is_empty() {
        return None;
    }
    let id = safe_line(id_raw, 128)?.to_string();
    let status = obj.get("status").and_then(Value::as_str).map(str::to_owned);
    // Treat omitted or null `is_supported_by_plan` as supported.
    let supported_by_plan = obj.get("is_supported_by_plan").and_then(Value::as_bool) != Some(false);
    let expires_at = obj
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(iso8601_millis)
        .map(Time::from_millis);
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .and_then(|s| safe_line(s, 64));
    Some(CodexResetCredit {
        id,
        status,
        supported_by_plan,
        expires_at,
        title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_details_and_degrades_missing_plan_support_to_true() {
        let body = br#"{
            "available_count": 2,
            "credits": [
                {
                    "id": "cred-1",
                    "status": "available",
                    "expires_at": "2026-12-10T00:00:00Z",
                    "title": "Monthly credit"
                },
                {
                    "id": "cred-2",
                    "status": "available",
                    "is_supported_by_plan": false,
                    "expires_at": null
                }
            ]
        }"#;
        let now = Time::from_millis(1_796_200_000_000);
        let CodexResetDetailsReply::Ok(details) =
            read_codex_reset_details_reply(StatusCode::OK, &HeaderMap::new(), body, now)
        else {
            panic!("expected Ok");
        };
        assert_eq!(details.available_count, 2);
        assert_eq!(details.credits.len(), 2);
        assert!(details.credits[0].supported_by_plan);
        assert!(details.credits[0].expires_at.is_some());
        assert!(!details.credits[1].supported_by_plan);
        assert_eq!(details.credits[1].expires_at, None);
    }

    #[test]
    fn builds_consume_with_optional_credit_id_and_reads_json_verdict() {
        let token = AccessToken::new("tok-codex").unwrap();
        let url = Uri::from_static(CODEX_RESET_CREDITS_CONSUME_URL);
        let req_auto = codex_reset_consume_request(&token, "acct-1", None, "req-1", &url)
            .unwrap()
            .into_http();
        let v1: Value = serde_json::from_slice(req_auto.body()).unwrap();
        assert_eq!(v1["redeem_request_id"], "req-1");
        assert!(v1.get("credit_id").is_none());

        let req_named =
            codex_reset_consume_request(&token, "acct-1", Some("cred-1"), "req-2", &url)
                .unwrap()
                .into_http();
        let v2: Value = serde_json::from_slice(req_named.body()).unwrap();
        assert_eq!(v2["credit_id"], "cred-1");

        // HTTP 200 with code = "no_credit" is read from the body, never as success.
        let CodexResetConsumeReply::Ok(c) = read_codex_reset_consume_reply(
            StatusCode::OK,
            br#"{"code":"no_credit","windows_reset":0}"#,
        ) else {
            panic!("expected Ok");
        };
        assert_eq!(c.code.as_ref().map(Text::as_str), Some("no_credit"));
        assert_eq!(c.windows_reset, 0);
    }
}
