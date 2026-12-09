//! Wire serialization for [`FakeAnthropic`](crate::FakeAnthropic): quota headers,
//! error payloads, SSE streams, OAuth token replies, and profile JSON.
//!
//! Fixtures under `fixtures/anthropic/` capture the expected wire formats and
//! the crate's integration tests verify these bytes against them.

use std::time::Duration;

use serde_json::Value;

use crate::account::{Quota, Window};
use crate::profile::{Plan, Profile};
use crate::script::{ErrorType, Refusal, Reply};

/// What the fake does with one request.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Send a reply: the body goes out one frame at a time, and then ends as
    /// `ending` says.
    Send {
        status: u16,
        headers: Vec<(String, String)>,
        frames: Vec<String>,
        ending: Ending,
    },
    /// Close the connection without a reply.
    Disconnect,
}

/// How a reply body finishes once its initial frames are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// Ends normally after the final frame.
    Complete,
    /// Stalls forever without sending further frames or closing.
    Stalls,
    /// Closes the connection mid-stream without a terminating chunk.
    Cut,
    /// Repeats [`endless_delta`] indefinitely.
    Repeats,
    /// Sends `count` [`ping`] events spaced `every` apart, then [`pings_end`].
    Pings { count: usize, every: Duration },
}

impl Outcome {
    fn json(status: u16, mut headers: Vec<(String, String)>, body: String) -> Outcome {
        headers.insert(0, header("content-type", "application/json"));
        Outcome::Send {
            status,
            headers,
            frames: vec![body],
            ending: Ending::Complete,
        }
    }

    /// Builds a 200 SSE stream response matching `fixtures/anthropic/live-subscription-turn.json`.
    fn stream(mut headers: Vec<(String, String)>, frames: Vec<String>, ending: Ending) -> Outcome {
        headers.insert(
            0,
            header("content-type", "text/event-stream; charset=utf-8"),
        );
        headers.insert(1, header("cache-control", "no-cache"));
        Outcome::Send {
            status: 200,
            headers,
            frames,
            ending,
        }
    }

    pub(crate) fn json_ok(body: String) -> Outcome {
        Outcome::json(200, Vec::new(), body)
    }

    pub(crate) fn unauthorized() -> Outcome {
        Outcome::json(401, Vec::new(), UNAUTHORIZED.to_owned())
    }

    pub(crate) fn not_found() -> Outcome {
        Outcome::json(404, Vec::new(), NOT_FOUND.to_owned())
    }

    /// The answer to a token the test revoked, or to a scripted
    /// [`Reply::Unauthorized`].
    pub(crate) fn revoked() -> Outcome {
        Outcome::json(401, Vec::new(), REVOKED.to_owned())
    }

    pub(crate) fn thread_not_found() -> Outcome {
        Outcome::json(404, Vec::new(), THREAD_NOT_FOUND.to_owned())
    }
}

fn header(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

// Standard Anthropic error payloads.

/// Body of a rate-limit or quota-rejection 429.
const RATE_LIMIT: &str = r#"{"type":"error","error":{"type":"rate_limit_error"}}"#;
/// Body of a non-retryable 429 usage-credits refusal.
const NOT_RETRYABLE: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Usage credits are required for fast mode."}}"#;
/// Body of a headerless 429 rate-limit response.
const HEADERLESS: &str =
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#;
/// Body of a 529 overloaded response or matching SSE `error` event.
const OVERLOADED: &str =
    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
/// Body of any 5xx error other than 529.
const API_ERROR: &str = r#"{"type":"error","error":{"type":"api_error"}}"#;
/// Body of a 401 for an unknown token.
const UNAUTHORIZED: &str =
    r#"{"type":"error","error":{"type":"authentication_error","message":"invalid"}}"#;
/// Body of a 404 for an unhandled route.
const NOT_FOUND: &str = r#"{"type":"error","error":{"type":"not_found_error"}}"#;
/// Body of a 401 for a revoked OAuth access token.
const REVOKED: &str = r#"{"type":"error","error":{"type":"authentication_error","message":"OAuth access token has been revoked"}}"#;
/// Body of a 404 when a thread `continue` reaches an account without that thread.
const THREAD_NOT_FOUND: &str = r#"{"type":"error","error":{"type":"not_found_error","message":"No thread state","details":{"error_code":"thread_not_found"}}}"#;
/// Body of a plain 403 permission denial without an error code.
const NOT_ALLOWED: &str =
    r#"{"type":"error","error":{"type":"permission_error","message":"Request not allowed"}}"#;
/// Body of a 403 when an OAuth token lacks `user:profile`.
const SCOPE_INSUFFICIENT: &str = r#"{"type":"error","error":{"type":"permission_error","message":"OAuth token does not meet scope requirement user:profile","details":{"error_code":"oauth_scope_insufficient","required_scopes":["user:profile"],"match":"any"}}}"#;
/// Body of a 403 verification hold carrying a structured `remediation_url`.
const VERIFICATION_HOLD: &str = r#"{"type":"error","error":{"type":"permission_error","message":"Your account can't receive replies from Claude right now.","details":{"error_code":"verification_required","remediation_url":"https://portal.anthropic.com/verify?org=test-org","capability":"avocado"}},"request_id":"req_test"}"#;

const PERMISSION: &str = "permission_error";
const INVALID_REQUEST: &str = "invalid_request_error";

/// Returns the HTTP status and JSON body for an account-level [`Refusal`].
fn refusal(refusal: Refusal) -> (u16, String) {
    let coded = |kind, message, code| error_body(kind, message, Some(code));
    match refusal {
        Refusal::NotAllowed => (403, NOT_ALLOWED.to_owned()),
        Refusal::EntitlementDenied => (
            403,
            coded(
                PERMISSION,
                "OAuth authentication is currently not allowed for this organization.",
                "oauth_not_allowed_for_organization",
            ),
        ),
        Refusal::ScopeInsufficient => (403, SCOPE_INSUFFICIENT.to_owned()),
        Refusal::VerificationHold => (403, VERIFICATION_HOLD.to_owned()),
        Refusal::VerificationRequired => (
            403,
            coded(
                PERMISSION,
                "Identity verification is required to keep using Claude. Verify at https://claude.ai/settings/verify.",
                "verification_required",
            ),
        ),
        Refusal::AccountOnHold => (
            403,
            coded(
                PERMISSION,
                "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted",
                "account_on_hold",
            ),
        ),
        Refusal::OrganizationOnHold => (
            403,
            coded(
                PERMISSION,
                "This organization is on hold.",
                "organization_on_hold",
            ),
        ),
        Refusal::OrganizationDisabled => (
            400,
            coded(
                INVALID_REQUEST,
                "This organization has been disabled.",
                "organization_disabled",
            ),
        ),
        Refusal::RestrictedRegimeEndpoint => (
            403,
            coded(
                PERMISSION,
                "Not available from this endpoint.",
                "restricted_regime_endpoint",
            ),
        ),
        Refusal::IpNotInAllowedRange => (
            403,
            coded(
                PERMISSION,
                "Your IP is not allowed. See https://platform.claude.com/settings/network",
                "ip_not_in_allowed_range",
            ),
        ),
        Refusal::OrganizationDisabledWithoutCode => (
            400,
            error_body(
                INVALID_REQUEST,
                "This organization has been disabled.",
                None,
            ),
        ),
        Refusal::VerificationRequiredWithoutCode => (
            400,
            error_body(
                INVALID_REQUEST,
                "Identity verification is required to continue.",
                None,
            ),
        ),
    }
}

/// Formats an Anthropic error JSON envelope with an optional `details.error_code`.
fn error_body(kind: &str, message: &str, code: Option<&str>) -> String {
    let details = code.map(|code| object(&[("error_code", Some(quoted(code)))]));
    let error = object(&[
        ("type", Some(quoted(kind))),
        ("message", Some(quoted(message))),
        ("details", details),
    ]);
    object(&[
        ("type", Some(quoted("error"))),
        ("error", Some(error)),
        ("request_id", Some(quoted("req_test"))),
    ])
}

/// A JSON object with its fields in the order given, as `JSON.stringify` keeps
/// them. Each value is JSON already, and a field without one is left out.
fn object(fields: &[(&str, Option<String>)]) -> String {
    let fields: Vec<String> = fields
        .iter()
        .filter_map(|(name, value)| Some(format!("{}:{}", quoted(name), value.as_deref()?)))
        .collect();
    format!("{{{}}}", fields.join(","))
}

// Quota headers.

const UNIFIED: &str = "anthropic-ratelimit-unified-";

fn window_key(window: Window) -> &'static str {
    match window {
        Window::FiveHour => "5h",
        Window::Weekly => "7d",
        Window::FableWeekly => "7d_oi",
    }
}

/// Formats unified Anthropic quota headers for a reply.
///
/// Emits `-status`, `-utilization`, and `-reset` per stated window followed by
/// the overall `anthropic-ratelimit-unified-status`. The Fable window (`7d_oi`)
/// is included only for Fable model requests or refusals naming that window.
fn quota_headers(quota: &Quota, fable: bool, rejected: &[Window]) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for window in Window::ALL {
        let refused = rejected.contains(&window);
        let usage = quota.get(window);
        let shown = window != Window::FableWeekly || fable || refused;
        if !shown || (usage.is_none() && !refused) {
            continue;
        }
        let key = window_key(window);
        let status = if refused { "rejected" } else { "allowed" };
        headers.push((format!("{UNIFIED}{key}-status"), status.to_owned()));
        if let Some(usage) = usage {
            let utilization = usage.utilization.to_string();
            headers.push((format!("{UNIFIED}{key}-utilization"), utilization));
            headers.push((format!("{UNIFIED}{key}-reset"), usage.resets_at.to_string()));
        }
    }
    if !headers.is_empty() {
        let status = if rejected.is_empty() {
            "allowed"
        } else {
            "rejected"
        };
        headers.push((format!("{UNIFIED}status"), status.to_owned()));
    }
    headers
}

/// Returns whether `model` belongs to the Fable family (case-insensitive substring match).
pub(crate) fn is_fable(model: Option<&str>) -> bool {
    model.is_some_and(|model| model.to_ascii_lowercase().contains("fable"))
}

/// Request and account context needed to serialize one `POST /v1/messages` reply.
#[derive(Debug)]
pub(crate) struct ReplyContext {
    /// Account quota with any window spent by this reply already updated.
    pub(crate) quota: Quota,
    /// Windows marked `rejected` in quota headers (non-empty for [`Reply::WindowSpent`]).
    pub(crate) rejected: Vec<Window>,
    pub(crate) model: Option<String>,
    pub(crate) stream: bool,
    pub(crate) message_id: String,
    pub(crate) tool_id: String,
}

impl ReplyContext {
    fn model(&self) -> &str {
        // Fallback model name when the incoming request omits `model`.
        self.model.as_deref().unwrap_or("claude-x")
    }

    fn quota(&self) -> Vec<(String, String)> {
        quota_headers(&self.quota, is_fable(self.model.as_deref()), &self.rejected)
    }

    fn message_start(&self) -> String {
        message_start(&self.message_id, self.model())
    }
}

/// Serializes `reply` into an HTTP [`Outcome`] using `context`.
pub(crate) fn reply(reply: &Reply, context: &ReplyContext) -> Outcome {
    match reply {
        Reply::Text(text) => answer(context, &text_block(text), "end_turn"),
        Reply::ToolCall { name, input } => answer(
            context,
            &tool_block(&context.tool_id, name, input),
            "tool_use",
        ),
        Reply::WindowSpent { retry_after, .. } => {
            let mut headers = vec![header("retry-after", &retry_after.to_string())];
            headers.extend(context.quota());
            Outcome::json(429, headers, RATE_LIMIT.to_owned())
        }
        Reply::RateLimited { retry_after } => {
            let mut headers = vec![header("retry-after", &retry_after.to_string())];
            headers.extend(context.quota());
            Outcome::json(429, headers, RATE_LIMIT.to_owned())
        }
        Reply::NotRetryable => {
            // `x-should-retry: false` alongside the account's quota headers.
            let mut headers = vec![header("x-should-retry", "false")];
            headers.extend(context.quota());
            Outcome::json(429, headers, NOT_RETRYABLE.to_owned())
        }
        Reply::HeaderlessRateLimit => {
            // Only `x-should-retry: true`, omitting `retry-after` and quota headers.
            let headers = vec![header("x-should-retry", "true")];
            Outcome::json(429, headers, HEADERLESS.to_owned())
        }
        Reply::ServerError { status } => {
            let body = if *status == 529 {
                OVERLOADED
            } else {
                API_ERROR
            };
            // 5xx responses omit rate-limit headers so clients do not ingest bogus quota.
            Outcome::json(*status, Vec::new(), body.to_owned())
        }
        Reply::StreamError {
            error,
            after_message_start,
        } => {
            let mut frames = Vec::new();
            if *after_message_start {
                frames.push(sse("message_start", &context.message_start()));
            }
            frames.push(sse("error", &stream_error(*error)));
            Outcome::stream(context.quota(), frames, Ending::Complete)
        }
        Reply::StallStream => {
            let frames = vec![sse("message_start", &context.message_start())];
            Outcome::stream(context.quota(), frames, Ending::Stalls)
        }
        Reply::CutStream => {
            let frames = vec![sse("message_start", &context.message_start())];
            Outcome::stream(context.quota(), frames, Ending::Cut)
        }
        Reply::Endless => {
            let frames = vec![sse("message_start", &context.message_start())];
            Outcome::stream(context.quota(), frames, Ending::Repeats)
        }
        Reply::Pings { count, every } => {
            let frames = vec![sse("message_start", &context.message_start())];
            let ending = Ending::Pings {
                count: *count,
                every: *every,
            };
            Outcome::stream(context.quota(), frames, ending)
        }
        Reply::Frames {
            frames,
            content_type,
        } => {
            if *content_type {
                return Outcome::stream(context.quota(), frames.clone(), Ending::Complete);
            }
            Outcome::Send {
                status: 200,
                headers: context.quota(),
                frames: frames.clone(),
                ending: Ending::Complete,
            }
        }
        Reply::Json { status, body } => Outcome::json(*status, Vec::new(), body.clone()),
        Reply::Disconnect => Outcome::Disconnect,
        // 401 and 403 responses carry no rate-limit headers.
        Reply::Unauthorized => Outcome::revoked(),
        Reply::Refused(which) => {
            let (status, body) = refusal(*which);
            Outcome::json(status, Vec::new(), body)
        }
    }
}

/// Builds a successful reply containing one content block, as SSE or JSON.
fn answer(context: &ReplyContext, block: &Block, stop_reason: &str) -> Outcome {
    if context.stream {
        Outcome::stream(
            context.quota(),
            stream_events(context, block, stop_reason),
            Ending::Complete,
        )
    } else {
        let body = message_json(
            &context.message_id,
            context.model(),
            &block.whole,
            stop_reason,
        );
        Outcome::json(200, context.quota(), body)
    }
}

/// Serialized forms of one content block for JSON and SSE replies.
#[derive(Debug)]
struct Block {
    whole: String,
    start: String,
    delta: String,
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

// Streamed replies emit the published Anthropic Messages SSE sequence
// (`message_start`, `content_block_start`, `content_block_delta`,
// `content_block_stop`, `message_delta`, `message_stop`) verified against
// Claude Code in `tests/real_client.rs`. JSON replies follow the same schema.

fn text_block(text: &str) -> Block {
    let text = quoted(text);
    Block {
        whole: format!(r#"{{"type":"text","text":{text}}}"#),
        start: r#"{"type":"text","text":""}"#.to_owned(),
        delta: format!(r#"{{"type":"text_delta","text":{text}}}"#),
    }
}

fn tool_block(id: &str, name: &str, input: &Value) -> Block {
    let (id, name) = (quoted(id), quoted(name));
    let partial = quoted(&input.to_string());
    Block {
        whole: format!(r#"{{"type":"tool_use","id":{id},"name":{name},"input":{input}}}"#),
        start: format!(r#"{{"type":"tool_use","id":{id},"name":{name},"input":{{}}}}"#),
        delta: format!(r#"{{"type":"input_json_delta","partial_json":{partial}}}"#),
    }
}

/// Formats the `message_start` SSE payload for `id` and `model`.
fn message_start(id: &str, model: &str) -> String {
    let (id, model) = (quoted(id), quoted(model));
    format!(
        r#"{{"type":"message_start","message":{{"id":{id},"type":"message","role":"assistant","content":[],"model":{model},"usage":{{"input_tokens":5,"output_tokens":1}}}}}}"#
    )
}

fn stream_events(context: &ReplyContext, block: &Block, stop_reason: &str) -> Vec<String> {
    let (start, delta) = (&block.start, &block.delta);
    vec![
        sse("message_start", &context.message_start()),
        sse(
            "content_block_start",
            &format!(r#"{{"type":"content_block_start","index":0,"content_block":{start}}}"#),
        ),
        sse(
            "content_block_delta",
            &format!(r#"{{"type":"content_block_delta","index":0,"delta":{delta}}}"#),
        ),
        sse(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        sse(
            "message_delta",
            &format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop_reason}"}},"usage":{{"output_tokens":1}}}}"#
            ),
        ),
        sse("message_stop", r#"{"type":"message_stop"}"#),
    ]
}

/// Formats a non-streamed JSON Messages response with one content block.
fn message_json(id: &str, model: &str, block: &str, stop_reason: &str) -> String {
    let (id, model) = (quoted(id), quoted(model));
    format!(
        r#"{{"id":{id},"type":"message","role":"assistant","content":[{block}],"model":{model},"stop_reason":"{stop_reason}","usage":{{"input_tokens":5,"output_tokens":1}}}}"#
    )
}

/// Builds the 16 KiB text delta frame repeated by [`Ending::Repeats`].
pub(crate) fn endless_delta() -> String {
    let text = "x".repeat(16 * 1024);
    sse(
        "content_block_delta",
        &format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}}"#
        ),
    )
}

/// Formats a benchmark `ping` SSE frame stamped with `sent_at` nanoseconds.
///
/// The real API sends `{"type":"ping"}`. Adding `sent_at_ns` lets load tests
/// compute chunk forwarding latency relative to server start.
pub(crate) fn ping(sent_at: Duration) -> String {
    let nanos = u64::try_from(sent_at.as_nanos()).unwrap_or(u64::MAX);
    sse(
        "ping",
        &format!(r#"{{"type":"ping","sent_at_ns":{nanos}}}"#),
    )
}

/// Returns the closing `message_delta` and `message_stop` frames for a ping stream.
pub(crate) fn pings_end() -> [String; 2] {
    [
        sse(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        ),
        sse("message_stop", r#"{"type":"message_stop"}"#),
    ]
}

/// Formats one server-sent event frame.
fn sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Formats the JSON payload for an in-stream SSE `error` event.
fn stream_error(error: ErrorType) -> String {
    let kind = match error {
        ErrorType::Overloaded => return OVERLOADED.to_owned(),
        ErrorType::Api => "api_error",
        ErrorType::RateLimit => "rate_limit_error",
        ErrorType::InvalidRequest => "invalid_request_error",
    };
    format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"{kind}"}}}}"#)
}

// Token endpoint replies.

/// Builds a 200 OAuth token grant with an 8-hour lifetime and optional identity metadata.
///
/// When `issued_to` is present (during OAuth sign-in exchange), includes
/// `account` and `organization` identity objects matching the token response
/// shape Tug parses.
pub(crate) fn token_granted(access: &str, refresh: &str, issued_to: Option<&Profile>) -> Outcome {
    token_granted_with_ttl(access, refresh, issued_to, 28_800)
}

pub(crate) fn token_granted_with_ttl(
    access: &str,
    refresh: &str,
    issued_to: Option<&Profile>,
    expires_in: u64,
) -> Outcome {
    let account = issued_to.map(|profile| {
        object(&[
            ("uuid", Some(quoted(profile.account_uuid()))),
            ("email_address", Some(quoted(profile.email()))),
        ])
    });
    let organization = issued_to.map(|profile| {
        object(&[
            ("uuid", Some(quoted(profile.organization_uuid()))),
            ("name", Some(quoted(profile.organization_name()))),
        ])
    });
    let body = object(&[
        ("access_token", Some(quoted(access))),
        ("refresh_token", Some(quoted(refresh))),
        ("token_type", Some(quoted("Bearer"))),
        ("expires_in", Some(expires_in.to_string())),
        ("account", account),
        ("organization", organization),
    ]);
    Outcome::json(200, Vec::new(), body)
}

/// Builds a 429 rate-limit response from the token endpoint.
pub(crate) fn token_rate_limited(retry_after: Option<u64>) -> Outcome {
    let headers = retry_after
        .map(|seconds| header("retry-after", &seconds.to_string()))
        .into_iter()
        .collect();
    let body = r#"{"error":{"type":"rate_limit_error"}}"#.to_owned();
    Outcome::json(429, headers, body)
}

/// Builds a 5xx response from the token endpoint with an empty JSON object body.
pub(crate) fn token_server_error(status: u16) -> Outcome {
    Outcome::json(status, Vec::new(), "{}".to_owned())
}

/// Builds a 400 `invalid_grant` response describing why a code exchange failed.
pub(crate) fn exchange_refused(why: &str) -> Outcome {
    let body = object(&[
        ("error", Some(quoted("invalid_grant"))),
        ("error_description", Some(quoted(why))),
    ]);
    Outcome::json(400, Vec::new(), body)
}

// Profile endpoint replies.

/// Builds a 200 profile response, omitting any unset optional fields.
pub(crate) fn profile(profile: &Profile) -> Outcome {
    let flag = |on: bool| Some(on.to_string());
    let (max, pro) = match profile.plan() {
        Some(Plan::Max) => (flag(true), flag(false)),
        Some(Plan::Pro) => (flag(false), flag(true)),
        None => (None, None),
    };
    let text = |value: Option<&str>| value.map(quoted);
    let account = object(&[
        ("uuid", Some(quoted(profile.account_uuid()))),
        ("email", Some(quoted(profile.email()))),
        ("display_name", text(profile.display_name())),
        ("has_claude_max", max),
        ("has_claude_pro", pro),
    ]);
    let organization = object(&[
        ("uuid", Some(quoted(profile.organization_uuid()))),
        ("name", Some(quoted(profile.organization_name()))),
        ("organization_type", text(profile.organization_type())),
        ("rate_limit_tier", text(profile.rate_limit_tier())),
        ("seat_tier", text(profile.seat_tier())),
    ]);
    let body = object(&[
        ("account", Some(account)),
        ("organization", Some(organization)),
    ]);
    Outcome::json(200, Vec::new(), body)
}

/// Builds a 403 profile response for a valid token blocked by region or organization policy.
pub(crate) fn profile_forbidden() -> Outcome {
    let body = r#"{"error":{"message":"Request not allowed"}}"#.to_owned();
    Outcome::json(403, Vec::new(), body)
}

/// Builds a 5xx profile response with an empty JSON object body.
pub(crate) fn profile_server_error(status: u16) -> Outcome {
    Outcome::json(status, Vec::new(), "{}".to_owned())
}

/// Builds a 401 profile response for an unknown or revoked bearer token.
pub(crate) fn profile_unauthorized() -> Outcome {
    let body = r#"{"error":{"message":"invalid bearer token"}}"#.to_owned();
    Outcome::json(401, Vec::new(), body)
}

/// Builds a 400 `invalid_grant` response for an unknown or invalidated refresh token.
pub(crate) fn token_refused() -> Outcome {
    Outcome::json(400, Vec::new(), r#"{"error":"invalid_grant"}"#.to_owned())
}

/// Builds a 400 `invalid_request` response for malformed token endpoint requests.
pub(crate) fn token_malformed() -> Outcome {
    Outcome::json(400, Vec::new(), r#"{"error":"invalid_request"}"#.to_owned())
}
