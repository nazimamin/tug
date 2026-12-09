//! Anthropic banked usage-limit reset (`cedar_ember`) wire requests and
//! response parsers.
//! - Status read: `GET /api/oauth/usage?cedar_ember=1&skip_spend=1`
//! - Claim: `POST /api/organizations/<orgUuid>/reset_rate_limits`
//! - Body: `{ program: "cedar_ember", grant_id, request_id }`.
//!
//! Never sends a credential to any other provider, and always clears `spend` on
//! `skip_spend=1` status reads so partial payloads never overwrite the full
//! quota probe's extra-usage figures.

use std::time::Duration;

use http::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue, USER_AGENT};
use http::uri::PathAndQuery;
use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use tug_domain::{
    AnthropicProbe, ClaudeGrantType, ClaudeResetGrant, ClaudeResetStatus, Text, Time,
};

use crate::identity::OrgUuid;
use crate::text::safe_line;
use crate::token::{
    AccessToken, AuthRequest, get_with, iso8601_millis, json_string, post_json_accept,
    retry_after_header, url_at,
};
use crate::usage::{OAUTH_USAGE_BETA, USAGE_USER_AGENT, normalize_usage_payload};

/// Anthropic reset program identifier.
pub const CLAUDE_RESET_PROGRAM: &str = "cedar_ember";

/// Default Anthropic status-only reset endpoint.
pub const CLAUDE_RESET_STATUS_URL: &str =
    "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1";

/// Path and query of [`CLAUDE_RESET_STATUS_URL`].
const CLAUDE_RESET_STATUS_PATH_AND_QUERY: &str = "/api/oauth/usage?cedar_ember=1&skip_spend=1";

/// Timeout for an irreversible Claude reset claim.
pub const CLAUDE_RESET_CLAIM_TIMEOUT: Duration = Duration::from_secs(20);

/// `anthropic-beta` header name.
const ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");

/// Validates a Claude grant ID.
#[must_use]
pub fn is_valid_claude_grant_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 40
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Validates a Claude claim idempotency request ID.
#[must_use]
pub fn is_valid_claude_request_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Derives the Anthropic reset status URL (`?cedar_ember=1&skip_spend=1`) for
/// `origin`.
#[must_use]
pub fn claude_reset_status_url(origin: &Uri) -> Uri {
    url_at(origin, CLAUDE_RESET_STATUS_PATH_AND_QUERY)
}

/// Derives the Anthropic reset claim URL
/// (`/api/organizations/<org_uuid>/reset_rate_limits`) for `origin`.
#[must_use]
pub fn claude_reset_claim_url(origin: &Uri, org_uuid: &OrgUuid) -> Option<Uri> {
    let path = format!("/api/organizations/{}/reset_rate_limits", org_uuid.as_str());
    let mut parts = origin.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::try_from(path).ok()?);
    Uri::from_parts(parts).ok()
}

/// Builds `GET /api/oauth/usage?cedar_ember=1&skip_spend=1`.
#[must_use]
pub fn claude_reset_status_request(token: &AccessToken, url: &Uri) -> AuthRequest {
    let mut req = get_with(token, url);
    req.insert_header(ANTHROPIC_BETA, HeaderValue::from_static(OAUTH_USAGE_BETA));
    req.insert_header(ACCEPT, HeaderValue::from_static("application/json"));
    req.insert_header(USER_AGENT, HeaderValue::from_static(USAGE_USER_AGENT));
    req
}

/// Builds `POST /api/organizations/<org_uuid>/reset_rate_limits`.
///
/// Returns `None` when `grant_id` or `request_id` fails strict validation.
#[must_use]
pub fn claude_reset_claim_request(
    token: &AccessToken,
    grant_id: &str,
    request_id: &str,
    url: &Uri,
) -> Option<AuthRequest> {
    if !is_valid_claude_grant_id(grant_id) || !is_valid_claude_request_id(request_id) {
        return None;
    }
    let body = format!(
        r#"{{"program":{},"grant_id":{},"request_id":{}}}"#,
        json_string(CLAUDE_RESET_PROGRAM),
        json_string(grant_id),
        json_string(request_id),
    );
    let mut req = post_json_accept(url, body);
    req.insert_header(AUTHORIZATION, token.bearer().clone());
    req.insert_header(ANTHROPIC_BETA, HeaderValue::from_static(OAUTH_USAGE_BETA));
    req.insert_header(USER_AGENT, HeaderValue::from_static(USAGE_USER_AGENT));
    Some(req)
}

/// Outcome of reading a Claude reset status response (`skip_spend=1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeResetStatusReply {
    /// Parsed `cedar_ember` reset block (if present) and usage readings (always
    /// with `spend = None`).
    Ok {
        /// Parsed reset status, or `None` when upstream omitted or returned an
        /// unusable `cedar_ember` block.
        status: Option<ClaudeResetStatus>,
        /// Normalized usage readings with `spend` stripped (`skip_spend=1`).
        usage: Box<AnthropicProbe>,
    },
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

/// Parses a `GET /api/oauth/usage?cedar_ember=1&skip_spend=1` reply.
#[must_use]
pub fn read_claude_reset_status_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now: Time,
) -> ClaudeResetStatusReply {
    if !status.is_success() {
        return ClaudeResetStatusReply::Refused {
            status,
            detail: safe_line(&format!("HTTP {}", status.as_u16()), 200),
            retry_after: retry_after_header(headers, now),
        };
    }
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return ClaudeResetStatusReply::Refused {
            status,
            detail: Text::new("the reset status reply is not JSON"),
            retry_after: None,
        };
    };
    let mut usage = normalize_usage_payload(&data, now);
    // `skip_spend=1` may omit or partially report extra usage; never overwrite
    // spend from this response.
    usage.spend = None;
    let reset = data.get("cedar_ember").and_then(parse_claude_reset_status);
    ClaudeResetStatusReply::Ok {
        status: reset,
        usage: Box::new(usage),
    }
}

/// Parses the `cedar_ember` block into a [`ClaudeResetStatus`].
#[must_use]
pub fn parse_claude_reset_status(block: &Value) -> Option<ClaudeResetStatus> {
    let obj = block.as_object()?;
    let eligible = obj.get("eligible").and_then(Value::as_bool)?;
    let grants: Vec<ClaudeResetGrant> = obj
        .get("grants")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_grant).collect())
        .unwrap_or_default();
    let next_grant_id = obj
        .get("next_grant_id")
        .and_then(Value::as_str)
        .filter(|id| grants.iter().any(|g| g.id == *id))
        .map(str::to_owned);
    Some(ClaudeResetStatus {
        eligible,
        ineligible_reason: obj
            .get("ineligible_reason")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 32)),
        at_limit: obj.get("at_limit").and_then(Value::as_bool) == Some(true),
        exhausted: short_names(obj.get("exhausted")),
        next_grant_id,
        cooldown_until: parse_iso_time(obj.get("cooldown_until")),
        weekly_resets_at: parse_iso_time(obj.get("weekly_resets_at")),
        grants,
    })
}

fn parse_grant(raw: &Value) -> Option<ClaudeResetGrant> {
    let obj = raw.as_object()?;
    let id = obj.get("id").and_then(Value::as_str)?;
    if !is_valid_claude_grant_id(id) {
        return None;
    }
    let resets_left = obj
        .get("resets_left")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let resets_total = obj
        .get("resets_total")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let grant_type = match obj.get("type").and_then(Value::as_str) {
        Some("session") => Some(ClaudeGrantType::Session),
        Some("weekly") => Some(ClaudeGrantType::Weekly),
        Some("full") => Some(ClaudeGrantType::Full),
        _ => None,
    };
    Some(ClaudeResetGrant {
        id: id.to_owned(),
        label: obj
            .get("label")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 64)),
        resets_left,
        resets_total,
        clears: short_names(obj.get("clears")),
        usable_now: obj.get("usable_now").and_then(Value::as_bool) == Some(true),
        paused: obj.get("paused").and_then(Value::as_bool) == Some(true),
        starts_at: parse_iso_time(obj.get("starts_at")),
        ends_at: parse_iso_time(obj.get("ends_at")),
        grant_type,
        gives_back_weekly: obj.get("gives_back_weekly").and_then(Value::as_bool) == Some(true),
        use_requires_limit: obj.get("use_requires_limit").and_then(Value::as_bool),
        unavailable_reason: obj
            .get("unavailable_reason")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 32)),
    })
}

/// Decoded verdict body of `POST
/// /api/organizations/<org_uuid>/reset_rate_limits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeResetClaim {
    /// Upstream verdict (`"reset"`, `"already_used"`, `"not_limited"`,
    /// `"cooldown"`, `"ineligible"`, `"unavailable"`).
    pub result: Option<Text>,
    /// Optional cleaned decline reason.
    pub reason: Option<Text>,
    /// Remaining resets on the claimed grant, if stated.
    pub resets_left: Option<u32>,
    /// Upstream limit names cleared by the claim.
    pub cleared: Vec<String>,
    /// Optional cooldown deadline returned on `"cooldown"`.
    pub cooldown_until: Option<Time>,
    /// Optional updated weekly reset timestamp.
    pub weekly_resets_at: Option<Time>,
}

/// Outcome of reading a Claude reset claim response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeResetClaimReply {
    /// Decoded JSON verdict from a 2xx response.
    Ok(ClaudeResetClaim),
    /// Non-2xx response or unreadable JSON body (claim outcome is unknown).
    Refused {
        /// HTTP status code.
        status: StatusCode,
        /// Cleaned error detail, if present.
        detail: Option<Text>,
    },
}

/// Parses a `POST /api/organizations/<org_uuid>/reset_rate_limits` reply.
#[must_use]
pub fn read_claude_reset_claim_reply(status: StatusCode, body: &[u8]) -> ClaudeResetClaimReply {
    if !status.is_success() {
        return ClaudeResetClaimReply::Refused {
            status,
            detail: safe_line(&format!("HTTP {}", status.as_u16()), 200),
        };
    }
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return ClaudeResetClaimReply::Refused {
            status,
            detail: Text::new("the reset claim reply is not JSON"),
        };
    };
    ClaudeResetClaimReply::Ok(ClaudeResetClaim {
        result: data
            .get("result")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 32)),
        reason: data
            .get("reason")
            .and_then(Value::as_str)
            .and_then(|s| safe_line(s, 32)),
        resets_left: data
            .get("resets_left")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        cleared: short_names(data.get("cleared")),
        cooldown_until: parse_iso_time(data.get("cooldown_until")),
        weekly_resets_at: parse_iso_time(data.get("weekly_resets_at")),
    })
}

fn short_names(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| s.len() <= 64)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_iso_time(raw: Option<&Value>) -> Option<Time> {
    raw.and_then(Value::as_str)
        .and_then(iso8601_millis)
        .map(Time::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_domain::ClaudeGrantKind;

    #[test]
    fn validates_grant_and_request_ids_strictly() {
        assert!(is_valid_claude_grant_id("grant_abc-123"));
        assert!(!is_valid_claude_grant_id(""));
        assert!(!is_valid_claude_grant_id("UPPER"));
        assert!(!is_valid_claude_grant_id(&"a".repeat(41)));
        assert!(is_valid_claude_request_id("req_UUID-1234"));
        assert!(!is_valid_claude_request_id("has space"));
        assert!(!is_valid_claude_request_id(&"a".repeat(65)));
    }

    #[test]
    fn parses_status_and_strips_spend_on_skip_spend_read() {
        let body = br#"{
            "five_hour": {"utilization": 42, "resets_at": "2026-12-02T12:00:00Z"},
            "extra_usage": {"is_enabled": true, "used_credits": 500, "monthly_limit": 2000},
            "cedar_ember": {
                "eligible": true,
                "at_limit": true,
                "exhausted": ["seven_day"],
                "next_grant_id": "g-1",
                "grants": [
                    {
                        "id": "g-1",
                        "label": "Bonus reset",
                        "resets_left": 2,
                        "resets_total": 3,
                        "clears": ["seven_day_overage_included"],
                        "usable_now": true,
                        "paused": false,
                        "type": "weekly",
                        "gives_back_weekly": true,
                        "ends_at": "2026-12-20T00:00:00Z"
                    },
                    {
                        "id": "INVALID UPPER",
                        "resets_left": 5,
                        "usable_now": true
                    }
                ]
            }
        }"#;
        let now = Time::from_millis(1_796_200_000_000);
        let ClaudeResetStatusReply::Ok { status, usage } =
            read_claude_reset_status_reply(StatusCode::OK, &HeaderMap::new(), body, now)
        else {
            panic!("expected Ok");
        };
        assert_eq!(usage.spend, None);
        let st = status.expect("status");
        assert!(st.eligible && st.at_limit);
        assert_eq!(st.grants.len(), 1);
        assert_eq!(st.grants[0].kind(), ClaudeGrantKind::Fable);
        assert_eq!(st.next_grant_id.as_deref(), Some("g-1"));
    }

    #[test]
    fn builds_and_parses_claim_request_and_reply() {
        let token = AccessToken::new("tok-1").unwrap();
        let origin = Uri::from_static("https://api.anthropic.com");
        let org = OrgUuid::try_from("11111111-2222-3333-4444-555555555555").unwrap();
        let url = claude_reset_claim_url(&origin, &org).unwrap();
        assert_eq!(
            url.path(),
            "/api/organizations/11111111-2222-3333-4444-555555555555/reset_rate_limits"
        );
        let req = claude_reset_claim_request(&token, "g-1", "req-1", &url)
            .unwrap()
            .into_http();
        assert_eq!(req.headers()["anthropic-beta"], OAUTH_USAGE_BETA);
        assert_eq!(req.headers()["user-agent"], USAGE_USER_AGENT);
        let payload: Value = serde_json::from_slice(req.body()).unwrap();
        assert_eq!(payload["program"], "cedar_ember");
        assert_eq!(payload["grant_id"], "g-1");
        assert_eq!(payload["request_id"], "req-1");

        let reply = read_claude_reset_claim_reply(
            StatusCode::OK,
            br#"{"result":"reset","resets_left":0,"cleared":["five_hour","seven_day"]}"#,
        );
        let ClaudeResetClaimReply::Ok(claim) = reply else {
            panic!("expected Ok");
        };
        assert_eq!(claim.result.as_ref().map(Text::as_str), Some("reset"));
        assert_eq!(claim.resets_left, Some(0));
        assert_eq!(claim.cleared, vec!["five_hour", "seven_day"]);
    }
}
