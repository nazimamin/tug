//! Codex Responses API WebSocket wire framing: client `response.create` /
//! `response.interrupt` inspection, in-band `codex.rate_limits` and
//! `codex.response.metadata` quota extraction, wrapped `error` classification,
//! and synthetic error frame encoding.

use std::borrow::Cow;

use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Map as JsonMap, Value, json};
use tug_domain::{
    CodexBucketReading, CodexReadings, Head, Model, Readings, Reply, SessionId, Stated, Text, Time,
    Used,
};

use crate::codex::quota::{CodexWindow, read_codex_quota, window_bucket};
use crate::codex::reply::classify_codex_reply;
use crate::own_reply::render;
use crate::reply::ReplyTo;
use crate::request::{RequestFacts, read_caller, read_role};
use crate::stream::{StreamFailure, Usage};

/// Codex sticky turn-routing header name (also carried inside `client_metadata`
/// and `codex.response.metadata`).
pub const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
/// RFC 6455 client handshake key header.
pub const SEC_WEBSOCKET_KEY_HEADER: &str = "sec-websocket-key";
/// RFC 6455 server handshake accept header.
pub const SEC_WEBSOCKET_ACCEPT_HEADER: &str = "sec-websocket-accept";

const CODEX_SESSION_UNDERSCORE: HeaderName = HeaderName::from_static("session_id");
const CODEX_SESSION_HYPHEN: HeaderName = HeaderName::from_static("session-id");
const CLAUDE_SESSION_HEADER: HeaderName = HeaderName::from_static("x-claude-code-session-id");
const CONTENT_TYPE_JSON: &str = "application/json";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const WEBSOCKET_CONNECTION_LIMIT_CODE: &str = "websocket_connection_limit_reached";

/// Retryable Codex WebSocket error codes handled explicitly by the switchboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodexWsErrorCode {
    /// Upstream does not have the referenced `previous_response_id`.
    PreviousResponseNotFound,
    /// Upstream WebSocket reached its 60-minute lifetime limit.
    ConnectionLimitReached,
}

/// Classification of one client-to-server Codex WebSocket text frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexWsClientFrame {
    /// A `response.create` turn request (or `generate: false` prewarm).
    ResponseCreate {
        /// Request facts extracted for routing and session attribution.
        facts: RequestFacts,
        /// Referenced previous response ID when incremental, or `None` when full.
        previous_response_id: Option<String>,
        /// True when `generate == Some(false)` (connection prewarm, not generation).
        is_warmup: bool,
    },
    /// A `response.interrupt` cancellation or steering frame.
    ResponseInterrupt {
        /// Response ID being interrupted, if present.
        response_id: Option<String>,
    },
    /// Any other client text frame.
    Other,
}

/// Classification of one server-to-client Codex WebSocket text event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexWsServerEvent {
    /// In-band `codex.rate_limits` quota snapshot.
    RateLimits(Box<Readings>),
    /// In-band `codex.response.metadata` carrying `x-codex-*` quota headers.
    Metadata(Box<Readings>),
    /// `response.created` event registering a server response ID.
    Created {
        /// Server-assigned response ID (e.g. `resp_...`).
        response_id: Option<String>,
    },
    /// Output delta or item frame committing the response stream to the client.
    Output,
    /// Terminal `response.completed` or `response.incomplete` event.
    Completed {
        /// Token usage reported on the terminal response, if any.
        usage: Option<Usage>,
    },
    /// Terminal `response.failed` event.
    Failed {
        /// Classified stream failure (distinguishes retryable vs terminal codes).
        failure: StreamFailure,
        /// Partial token usage reported on the failed response, if any.
        usage: Option<Usage>,
    },
    /// Wrapped `{"type":"error", ...}` WebSocket error event.
    Error {
        /// HTTP status carried in the error envelope (defaults to 500 if absent).
        status: u16,
        /// Domain classification of the error for pool learning and failover.
        head: Box<Head>,
        /// Recognized retryable WebSocket-specific code, if any.
        code: Option<CodexWsErrorCode>,
    },
    /// Uncommitted lifecycle or diagnostic event (`response.queued`,
    /// `response.in_progress`, timing telemetry, etc.).
    Other,
}

/// Extracts [`RequestFacts`] from a Codex WebSocket HTTP upgrade handshake
/// before any `response.create` frame arrives.
#[must_use]
pub fn read_codex_ws_handshake_facts(headers: &HeaderMap) -> RequestFacts {
    RequestFacts::codex_ws(
        handshake_session(headers),
        read_caller(headers),
        read_role(headers),
        None,
        None,
    )
}

/// Classifies one client-to-server Codex WebSocket text frame.
#[must_use]
pub fn read_codex_ws_client_frame(text: &str, handshake_headers: &HeaderMap) -> CodexWsClientFrame {
    let Ok(parsed) = serde_json::from_str::<ClientFrame>(text) else {
        return CodexWsClientFrame::Other;
    };
    match parsed.kind.as_deref() {
        Some("response.create") => build_response_create(parsed, handshake_headers),
        Some("response.interrupt") => CodexWsClientFrame::ResponseInterrupt {
            response_id: parsed.response_id.filter(|id| !id.is_empty()),
        },
        _ => CodexWsClientFrame::Other,
    }
}

/// Removes `client_metadata["x-codex-turn-state"]` from a `response.create`
/// JSON frame when failing over to a different account's upstream socket.
///
/// Returns `Cow::Borrowed(text)` unchanged whenever the frame carries no
/// turn-state metadata key.
#[must_use]
pub fn strip_codex_ws_turn_state(text: &str) -> Cow<'_, str> {
    if !text.contains(X_CODEX_TURN_STATE_HEADER) {
        return Cow::Borrowed(text);
    }
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return Cow::Borrowed(text);
    };
    let removed = value
        .as_object_mut()
        .and_then(|obj| obj.get_mut("client_metadata"))
        .and_then(Value::as_object_mut)
        .and_then(|meta| meta.remove(X_CODEX_TURN_STATE_HEADER))
        .is_some();
    if !removed {
        return Cow::Borrowed(text);
    }
    match serde_json::to_string(&value) {
        Ok(rewritten) => Cow::Owned(rewritten),
        Err(_) => Cow::Borrowed(text),
    }
}

/// Classifies one server-to-client Codex WebSocket text event for quota
/// updates, turn commit, usage extraction, and pre-commit failover.
#[must_use]
pub fn inspect_codex_ws_server_frame(
    text: &str,
    request_model: Option<&Model>,
    to: ReplyTo,
) -> CodexWsServerEvent {
    let Ok(raw) = serde_json::from_str::<Value>(text) else {
        return CodexWsServerEvent::Other;
    };
    let Some(kind) = raw.get("type").and_then(Value::as_str) else {
        return CodexWsServerEvent::Other;
    };
    match kind {
        "codex.rate_limits" => parse_rate_limits_event(&raw)
            .map(|r| CodexWsServerEvent::RateLimits(Box::new(r)))
            .unwrap_or(CodexWsServerEvent::Other),
        "codex.response.metadata" | "response.metadata" => parse_metadata_event(&raw),
        "response.created" => CodexWsServerEvent::Created {
            response_id: extract_response_id(&raw),
        },
        "response.completed" | "response.incomplete" => CodexWsServerEvent::Completed {
            usage: extract_response_usage(&raw),
        },
        "response.failed" => CodexWsServerEvent::Failed {
            failure: extract_failed_stream_failure(&raw),
            usage: extract_response_usage(&raw),
        },
        "error" => parse_wrapped_error_event(text, &raw, request_model, to),
        "response.queued"
        | "response.in_progress"
        | "responsesapi.websocket_timing"
        | "response.interrupt.accepted"
        | "response.interrupt.failed" => CodexWsServerEvent::Other,
        _ => CodexWsServerEvent::Output,
    }
}

/// Builds OpenAI's retryable `previous_response_not_found` WebSocket error
/// frame with `retry-after: 0` so Codex CLI immediately resends the full
/// lossless request over WebSocket without falling back to HTTP.
#[must_use]
pub fn codex_ws_previous_response_not_found_frame() -> String {
    json!({
        "type": "error",
        "status": 400,
        "error": {
            "type": "invalid_request_error",
            "code": PREVIOUS_RESPONSE_NOT_FOUND_CODE,
            "message": "Previous response was not found. Retrying the full request.",
        },
        "headers": {
            "retry-after": "0",
        },
    })
    .to_string()
}

/// Renders a pool-level [`Reply`] as a wrapped Codex WebSocket `error` frame.
#[must_use]
pub fn codex_ws_error_frame(reply: &Reply) -> String {
    let Some(own) = render(reply) else {
        return codex_ws_refusal_frame(
            StatusCode::BAD_GATEWAY,
            "proxy_error",
            &reply.to_string(),
            None,
        );
    };
    let mut headers = JsonMap::new();
    for (name, value) in own.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
        }
    }
    let error = serde_json::from_slice::<Value>(own.body())
        .ok()
        .and_then(|v| v.get("error").cloned())
        .unwrap_or_else(|| {
            json!({
                "type": "server_error",
                "message": "Tug could not route this request.",
            })
        });
    let mut envelope = JsonMap::new();
    envelope.insert("type".to_owned(), Value::String("error".to_owned()));
    envelope.insert("status".to_owned(), Value::from(own.status().as_u16()));
    envelope.insert("error".to_owned(), error);
    if !headers.is_empty() {
        envelope.insert("headers".to_owned(), Value::Object(headers));
    }
    Value::Object(envelope).to_string()
}

/// Builds a synthetic wrapped Codex WebSocket `error` frame for proxy-local
/// refusals (such as held-queue full or client weekly spend limit).
#[must_use]
pub fn codex_ws_refusal_frame(
    status: StatusCode,
    code: &str,
    message: &str,
    retry_after_secs: Option<u64>,
) -> String {
    let mut envelope = JsonMap::new();
    envelope.insert("type".to_owned(), Value::String("error".to_owned()));
    envelope.insert("status".to_owned(), Value::from(status.as_u16()));
    envelope.insert(
        "error".to_owned(),
        json!({
            "type": code,
            "code": code,
            "message": message,
        }),
    );
    if let Some(secs) = retry_after_secs {
        envelope.insert(
            "headers".to_owned(),
            json!({ "retry-after": secs.to_string() }),
        );
    }
    Value::Object(envelope).to_string()
}

#[derive(Deserialize)]
struct ClientFrame {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    previous_response_id: Option<String>,
    response_id: Option<String>,
    generate: Option<bool>,
    reasoning: Option<ClientReasoning>,
    client_metadata: Option<JsonMap<String, Value>>,
}

#[derive(Deserialize)]
struct ClientReasoning {
    effort: Option<String>,
}

fn build_response_create(parsed: ClientFrame, handshake_headers: &HeaderMap) -> CodexWsClientFrame {
    let model = parsed.model.as_deref().and_then(crate::model::model);
    let effort = parsed
        .reasoning
        .and_then(|r| r.effort)
        .and_then(|raw| normalize_effort(&raw));
    let session = metadata_session(parsed.client_metadata.as_ref())
        .or_else(|| handshake_session(handshake_headers));
    let facts = RequestFacts::codex_ws(
        session,
        read_caller(handshake_headers),
        read_role(handshake_headers),
        model,
        effort,
    );
    CodexWsClientFrame::ResponseCreate {
        facts,
        previous_response_id: parsed.previous_response_id.filter(|id| !id.is_empty()),
        is_warmup: parsed.generate == Some(false),
    }
}

fn normalize_effort(raw: &str) -> Option<Text> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    Text::new(&trimmed.to_ascii_lowercase())
}

fn metadata_session(meta: Option<&JsonMap<String, Value>>) -> Option<SessionId> {
    let meta = meta?;
    for key in ["session_id", "thread_id"] {
        if let Some(id) = meta
            .get(key)
            .and_then(Value::as_str)
            .and_then(|raw| SessionId::try_from(raw.trim()).ok())
        {
            return Some(id);
        }
    }
    None
}

fn handshake_session(headers: &HeaderMap) -> Option<SessionId> {
    for name in [
        &CLAUDE_SESSION_HEADER,
        &CODEX_SESSION_UNDERSCORE,
        &CODEX_SESSION_HYPHEN,
    ] {
        let mut all = headers.get_all(name).iter();
        let Some(first) = all.next() else {
            continue;
        };
        if all.next().is_some() {
            continue;
        }
        if let Ok(raw) = first.to_str()
            && let Ok(id) = SessionId::try_from(raw.trim())
        {
            return Some(id);
        }
    }
    None
}

#[derive(Deserialize)]
struct RateLimitEvent {
    plan_type: Option<String>,
    rate_limits: Option<RateLimitEventDetails>,
    metered_limit_name: Option<String>,
    limit_name: Option<String>,
}

#[derive(Deserialize)]
struct RateLimitEventDetails {
    primary: Option<RateLimitEventWindow>,
    secondary: Option<RateLimitEventWindow>,
}

#[derive(Deserialize)]
struct RateLimitEventWindow {
    used_percent: f64,
    #[serde(alias = "limit_window_minutes")]
    window_minutes: Option<f64>,
    #[serde(alias = "resets_at")]
    reset_at: Option<f64>,
}

fn parse_rate_limits_event(raw: &Value) -> Option<Readings> {
    let event: RateLimitEvent = serde_json::from_value(raw.clone()).ok()?;
    let mut readings = Readings::default();
    let slug = normalize_limit_slug(
        event
            .metered_limit_name
            .as_deref()
            .or(event.limit_name.as_deref()),
    );
    let mut buckets = Vec::new();
    if let Some(details) = event.rate_limits {
        apply_event_window(
            details.primary.as_ref(),
            CodexWindow::FiveHour,
            slug.as_deref(),
            event.limit_name.as_deref(),
            &mut readings,
            &mut buckets,
        );
        apply_event_window(
            details.secondary.as_ref(),
            CodexWindow::Weekly,
            slug.as_deref(),
            event.limit_name.as_deref(),
            &mut readings,
            &mut buckets,
        );
    }
    let plan_type = event
        .plan_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(Text::new);
    if plan_type.is_some() || !buckets.is_empty() {
        readings.codex = Some(Box::new(CodexReadings {
            buckets,
            plan_type,
            active_limit: None,
            family_rejected: false,
        }));
    }
    has_any_reading(&readings).then_some(readings)
}

fn apply_event_window(
    window: Option<&RateLimitEventWindow>,
    default_bucket: CodexWindow,
    slug: Option<&str>,
    limit_name: Option<&str>,
    readings: &mut Readings,
    buckets: &mut Vec<CodexBucketReading>,
) {
    let Some(w) = window else {
        return;
    };
    let Some(used) = parse_percent(w.used_percent) else {
        return;
    };
    let resets_at = w.reset_at.and_then(unix_seconds_to_time);
    let bucket = w
        .window_minutes
        .and_then(window_bucket)
        .unwrap_or(default_bucket);
    match (slug, bucket) {
        (None, CodexWindow::FiveHour) => {
            readings.five_hour = Stated {
                used: Some(used),
                resets_at,
                rejected: None,
            };
        }
        (None, CodexWindow::Weekly) => {
            readings.weekly = Stated {
                used: Some(used),
                resets_at,
                rejected: None,
            };
        }
        (Some(_), CodexWindow::FiveHour) => {
            if readings.five_hour.used.is_none() {
                readings.five_hour = Stated {
                    used: Some(used),
                    resets_at,
                    rejected: None,
                };
            }
        }
        (Some(slug_str), CodexWindow::Weekly) => {
            if let Some(slug_text) = Text::new(slug_str) {
                let name = limit_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(Text::new)
                    .unwrap_or_else(|| slug_text.clone());
                buckets.push(CodexBucketReading {
                    slug: slug_text,
                    name,
                    used,
                    resets_at,
                });
            }
        }
    }
}

fn normalize_limit_slug(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().to_ascii_lowercase().replace('-', "_");
    if trimmed.is_empty() || trimmed == "codex" {
        return None;
    }
    Some(
        trimmed
            .strip_prefix("codex_")
            .unwrap_or(&trimmed)
            .to_owned(),
    )
}

fn parse_percent(percent: f64) -> Option<Used> {
    if !percent.is_finite() || percent < 0.0 {
        return None;
    }
    Used::new(percent / 100.0).ok()
}

fn unix_seconds_to_time(seconds: f64) -> Option<Time> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let millis = (seconds * 1000.0).round();
    if !millis.is_finite() || millis <= 0.0 || millis >= i64::MAX as f64 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(Time::from_millis(millis as i64))
}

fn parse_metadata_event(raw: &Value) -> CodexWsServerEvent {
    let readings = raw
        .get("headers")
        .and_then(Value::as_object)
        .map(json_headers_to_http_headers)
        .map(|headers| read_codex_quota(&headers))
        .filter(has_any_reading);
    match readings {
        Some(r) => CodexWsServerEvent::Metadata(Box::new(r)),
        None => CodexWsServerEvent::Other,
    }
}

fn has_any_reading(readings: &Readings) -> bool {
    readings.five_hour.used.is_some()
        || readings.five_hour.resets_at.is_some()
        || readings.weekly.used.is_some()
        || readings.weekly.resets_at.is_some()
        || readings.codex.is_some()
}

fn extract_response_id(raw: &Value) -> Option<String> {
    raw.get("response")
        .and_then(|r| r.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn extract_response_usage(raw: &Value) -> Option<Usage> {
    let usage = raw.get("response")?.get("usage")?.as_object()?;
    let total_input = usage.get("input_tokens").and_then(Value::as_u64);
    let output = usage.get("output_tokens").and_then(Value::as_u64);
    let cached = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage::from_codex_counts(total_input, output, cached)
}

fn extract_failed_stream_failure(raw: &Value) -> StreamFailure {
    let code = raw
        .get("response")
        .and_then(|r| r.get("error"))
        .and_then(|e| e.get("code").or_else(|| e.get("type")))
        .or_else(|| {
            raw.get("error")
                .and_then(|e| e.get("code").or_else(|| e.get("type")))
        })
        .and_then(Value::as_str);
    code.map_or(StreamFailure::Other, |c| StreamFailure::from_code(c, true))
}

fn parse_wrapped_error_event(
    text: &str,
    raw: &Value,
    request_model: Option<&Model>,
    to: ReplyTo,
) -> CodexWsServerEvent {
    let error_code = raw
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .or_else(|| raw.get("code").and_then(Value::as_str));
    let ws_code = match error_code {
        Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE) => Some(CodexWsErrorCode::PreviousResponseNotFound),
        Some(WEBSOCKET_CONNECTION_LIMIT_CODE) => Some(CodexWsErrorCode::ConnectionLimitReached),
        _ => None,
    };
    let explicit_status = raw
        .get("status")
        .or_else(|| raw.get("status_code"))
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok());
    let status = explicit_status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut headers = merge_error_headers(raw);
    if !headers.contains_key(http::header::CONTENT_TYPE) {
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        );
    }
    let head = if ws_code.is_some() {
        Head::Answered {
            status: status.as_u16(),
            readings: read_codex_quota(&headers),
        }
    } else if explicit_status.is_none_or(|s| s.is_success()) && is_retryable_error_code(error_code)
    {
        Head::StreamFailed {
            readings: read_codex_quota(&headers),
        }
    } else {
        classify_codex_reply(status, &headers, Some(text.as_bytes()), request_model, to)
    };
    CodexWsServerEvent::Error {
        status: status.as_u16(),
        head: Box::new(head),
        code: ws_code,
    }
}

fn is_retryable_error_code(code: Option<&str>) -> bool {
    code.is_some_and(|c| StreamFailure::from_code(c, true).hops())
}

fn merge_error_headers(raw: &Value) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for map in [
        raw.get("headers").and_then(Value::as_object),
        raw.get("error")
            .and_then(|e| e.get("headers"))
            .and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        for (k, v) in json_headers_to_http_headers(map) {
            if let Some(name) = k {
                headers.insert(name, v);
            }
        }
    }
    headers
}

fn json_headers_to_http_headers(map: &JsonMap<String, Value>) -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(map.len());
    for (name, value) in map {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Some(text) = json_header_value_text(value) else {
            continue;
        };
        if let Ok(header_value) = HeaderValue::from_str(&text) {
            headers.insert(header_name, header_value);
        }
    }
    headers
}

fn json_header_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use http::Method;
    use tug_domain::{RateLimit, Role as DomainRole};

    use super::*;

    fn oauth_reply_to() -> ReplyTo {
        ReplyTo::new(&Method::POST, &HeaderMap::new(), true)
    }

    #[test]
    fn client_frame_parses_response_create_metadata_warmup_and_interrupt() {
        let mut hs = HeaderMap::new();
        hs.insert("session_id", HeaderValue::from_static("hs-sess-1"));
        let create = r#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_1","generate":false,"reasoning":{"effort":"HIGH"},"client_metadata":{"thread_id":"meta-sess-2"}}"#;
        let CodexWsClientFrame::ResponseCreate {
            facts,
            previous_response_id,
            is_warmup,
        } = read_codex_ws_client_frame(create, &hs)
        else {
            panic!("expected ResponseCreate");
        };
        assert_eq!(facts.session().map(SessionId::as_str), Some("meta-sess-2"));
        assert_eq!(facts.model().map(|m| m.id().as_str()), Some("gpt-5.4"));
        assert_eq!(facts.effort().map(Text::as_str), Some("high"));
        assert_eq!(previous_response_id.as_deref(), Some("resp_1"));
        assert!(is_warmup);
        assert_eq!(facts.role().to_domain(), DomainRole::Main);

        let interrupt = r#"{"type":"response.interrupt","response_id":"resp_9"}"#;
        assert_eq!(
            read_codex_ws_client_frame(interrupt, &hs),
            CodexWsClientFrame::ResponseInterrupt {
                response_id: Some("resp_9".to_owned()),
            }
        );
    }

    #[test]
    fn strip_turn_state_removes_only_sticky_header_from_client_metadata() {
        let raw = r#"{"type":"response.create","model":"gpt-5.4","client_metadata":{"session_id":"s1","x-codex-turn-state":"tok-a"}}"#;
        let stripped = strip_codex_ws_turn_state(raw);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["client_metadata"]["session_id"], "s1");
        assert!(
            parsed["client_metadata"]
                .get("x-codex-turn-state")
                .is_none()
        );

        let clean = r#"{"type":"response.create","model":"gpt-5.4"}"#;
        assert!(matches!(strip_codex_ws_turn_state(clean), Cow::Borrowed(_)));
    }

    #[test]
    fn rate_limits_event_extracts_default_windows() {
        let event = r#"{
            "type": "codex.rate_limits",
            "plan_type": "plus",
            "rate_limits": {
                "primary": {"used_percent": 42.5, "window_minutes": 300, "reset_at": 1796000000},
                "secondary": {"used_percent": 81.0, "window_minutes": 10080, "reset_at": 1796500000}
            }
        }"#;
        let CodexWsServerEvent::RateLimits(readings) =
            inspect_codex_ws_server_frame(event, None, oauth_reply_to())
        else {
            panic!("expected RateLimits");
        };
        assert_eq!(readings.five_hour.used, Used::new(0.425).ok());
        assert_eq!(
            readings.five_hour.resets_at,
            Some(Time::from_millis(1_796_000_000_000))
        );
        assert_eq!(readings.weekly.used, Used::new(0.81).ok());
        assert_eq!(
            readings
                .codex
                .as_deref()
                .and_then(|c| c.plan_type.as_ref())
                .map(Text::as_str),
            Some("plus")
        );
    }

    #[test]
    fn rate_limits_event_extracts_named_model_bucket() {
        let scoped = r#"{
            "type": "codex.rate_limits",
            "metered_limit_name": "codex_spark",
            "limit_name": "GPT-5.3-Codex-Spark",
            "rate_limits": {
                "secondary": {"used_percent": 65.0, "limit_window_minutes": 10080, "resets_at": 1796500000}
            }
        }"#;
        let CodexWsServerEvent::RateLimits(readings) =
            inspect_codex_ws_server_frame(scoped, None, oauth_reply_to())
        else {
            panic!("expected named RateLimits");
        };
        let buckets = &readings.codex.as_deref().unwrap().buckets;
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].slug.as_str(), "spark");
        assert_eq!(buckets[0].name.as_str(), "GPT-5.3-Codex-Spark");
        assert_eq!(buckets[0].used, Used::new(0.65).unwrap());
        assert_eq!(
            buckets[0].resets_at,
            Some(Time::from_millis(1_796_500_000_000))
        );
    }

    #[test]
    fn server_frame_inspects_metadata_created_and_completed() {
        let meta = r#"{"type":"codex.response.metadata","headers":{"x-codex-turn-state":"ts-1","x-codex-primary-used-percent":"25","x-codex-primary-window-minutes":"300"}}"#;
        let CodexWsServerEvent::Metadata(readings) =
            inspect_codex_ws_server_frame(meta, None, oauth_reply_to())
        else {
            panic!("expected Metadata");
        };
        assert_eq!(readings.five_hour.used, Used::new(0.25).ok());

        let created = r#"{"type":"response.created","response":{"id":"resp_abc"}}"#;
        assert_eq!(
            inspect_codex_ws_server_frame(created, None, oauth_reply_to()),
            CodexWsServerEvent::Created {
                response_id: Some("resp_abc".to_owned()),
            }
        );

        let completed = r#"{"type":"response.completed","response":{"id":"resp_abc","usage":{"input_tokens":120,"output_tokens":35,"input_tokens_details":{"cached_tokens":40}}}}"#;
        let CodexWsServerEvent::Completed { usage: Some(u) } =
            inspect_codex_ws_server_frame(completed, None, oauth_reply_to())
        else {
            panic!("expected Completed with usage");
        };
        assert_eq!((u.input(), u.cache_read(), u.output()), (80, 40, 35));
    }

    #[test]
    fn server_frame_inspects_wrapped_errors_and_synthetic_frames() {
        let err_429 = r#"{"type":"error","status":429,"headers":{"x-codex-primary-used-percent":"100","x-codex-primary-window-minutes":"300","retry-after":"60"},"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"limit reached"}}"#;
        let CodexWsServerEvent::Error { status, head, code } =
            inspect_codex_ws_server_frame(err_429, None, oauth_reply_to())
        else {
            panic!("expected Error 429");
        };
        assert_eq!(status, 429);
        assert_eq!(code, None);
        assert!(matches!(
            *head,
            Head::RateLimited(RateLimit::Limited { .. })
        ));

        let prev = codex_ws_previous_response_not_found_frame();
        let CodexWsServerEvent::Error { status, code, .. } =
            inspect_codex_ws_server_frame(&prev, None, oauth_reply_to())
        else {
            panic!("expected PreviousResponseNotFound");
        };
        assert_eq!(status, 400);
        assert_eq!(code, Some(CodexWsErrorCode::PreviousResponseNotFound));

        let reply = Reply::UpstreamFailed;
        let encoded = codex_ws_error_frame(&reply);
        let parsed: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["status"], 502);
    }
}
