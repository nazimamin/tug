//! Proxy-generated error replies in Anthropic's JSON error envelope format.
//!
//! Renders both pool-level decisions from `tug_domain::Reply` (via [`render`])
//! and pre-routing request refusals (via [`ProxyRefusal`]).
//!
//! JSON error bodies have the shape
//! `{"type":"error","error":{"type":...,"message":...}}` with an optional
//! `details` object for exhausted or draining responses, `content-type:
//! application/json`, and `retry-after` when a wait applies. Pool answer
//! messages come from `tug_domain::Reply`'s `Display` implementation. The only
//! reply without a body is [`ProxyRefusal::Upgrade`].

use std::fmt;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, HeaderName, RETRY_AFTER};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde::Serialize;
use tug_domain::{Exhausted, ExhaustedCode, Reply, Text, Time};

use crate::error::Error;
use crate::request::RoutedKey;

/// The type of a JSON body.
const JSON: &str = "application/json";
/// The top-level `type` of every error body.
const ERROR: &str = "error";

/// The values of `error.type` the proxy writes.
const RATE_LIMIT_ERROR: &str = "rate_limit_error";
const OVERLOADED_ERROR: &str = "overloaded_error";
const PROXY_ERROR: &str = "proxy_error";
const BILLING_ERROR: &str = "billing_error";
const INVALID_REQUEST_ERROR: &str = "invalid_request_error";
const NOT_FOUND_ERROR: &str = "not_found_error";
const PERMISSION_ERROR: &str = "permission_error";
const AUTHENTICATION_ERROR: &str = "authentication_error";

/// Default `Retry-After` advertised on `503` draining refusals.
pub const DRAIN_RETRY_AFTER_SECONDS: u32 = 5;

/// The values of `error.details.error_code` of the pool's 429, which tell it
/// apart from an upstream rate limit "without parsing the sentence", plus the
/// draining refusal code.
const POOL_EXHAUSTED: &str = "pool_exhausted";
const NO_ELIGIBLE_ACCOUNT: &str = "no_eligible_account";
const DRAINING: &str = "draining";

/// A reply the proxy writes itself. Its `Debug` shows the status, the
/// headers' names and the body's length: the body can carry a provider's
/// message or an account's name.
#[derive(Clone, PartialEq, Eq)]
pub struct OwnReply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl fmt::Debug for OwnReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&HeaderName> = self.headers.keys().collect();
        f.debug_struct("OwnReply")
            .field("status", &self.status)
            .field("headers", &names)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

impl OwnReply {
    pub(crate) fn from_parts(status: StatusCode, headers: HeaderMap, body: Bytes) -> OwnReply {
        OwnReply {
            status,
            headers,
            body,
        }
    }

    /// The status.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The headers: `content-type`, and `retry-after` where the reply names
    /// a wait. The refusal of an upgrade has `connection: close` alone.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The JSON body, empty for the refusal of an upgrade.
    #[must_use]
    pub fn body(&self) -> &Bytes {
        &self.body
    }

    /// The status, the headers and the body, to build the response from.
    #[must_use]
    pub fn into_parts(self) -> (StatusCode, HeaderMap, Bytes) {
        (self.status, self.headers, self.body)
    }
}

/// Renders a pool-level [`Reply`] into an [`OwnReply`], or returns `None` for
/// `Reply::KeptCreditsRefusal`.
///
/// For `KeptCreditsRefusal`, the core relays the provider's original refusal
/// status, headers, and body verbatim instead of synthesizing a proxy reply.
/// Status codes match proxy policy: `429` with `retry-after` for pool
/// exhaustion and per-minute rate limits, bare `429` without `retry-after`
/// when no reset time is known, `402` for billing errors, `503` for unrenewed
/// tokens, and `502` for upstream refusals or transport failures (never `401`
/// or `403`, since the client's own credential is not at fault).
#[must_use]
pub fn render(reply: &Reply) -> Option<OwnReply> {
    let message = reply.to_string();
    let (status, retry_after, kind, no_retry) = match reply {
        Reply::Exhausted(exhausted) => return Some(exhausted_reply(exhausted, &message)),
        Reply::KeptCreditsRefusal => return None,
        Reply::Billing => (StatusCode::PAYMENT_REQUIRED, None, BILLING_ERROR, false),
        Reply::Refused { .. } | Reply::UpstreamFailed => {
            (StatusCode::BAD_GATEWAY, None, PROXY_ERROR, false)
        }
        Reply::Unrenewed { retry_after, .. } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(*retry_after),
            OVERLOADED_ERROR,
            false,
        ),
        Reply::RateLimited { retry_after } => (
            StatusCode::TOO_MANY_REQUESTS,
            Some(*retry_after),
            RATE_LIMIT_ERROR,
            false,
        ),
        Reply::BareRateLimit { .. } => {
            (StatusCode::TOO_MANY_REQUESTS, None, RATE_LIMIT_ERROR, false)
        }
        Reply::Reserved { .. } | Reply::RuleUnavailable { .. } => {
            (StatusCode::TOO_MANY_REQUESTS, None, RATE_LIMIT_ERROR, true)
        }
        Reply::ModelBlocked { .. }
        | Reply::ModelHeld { .. }
        | Reply::ModelUnsupported { .. }
        | Reply::PinnedWrongProvider { .. } => {
            (StatusCode::BAD_REQUEST, None, INVALID_REQUEST_ERROR, false)
        }
        Reply::PinnedAccountGone { .. } => (StatusCode::NOT_FOUND, None, NOT_FOUND_ERROR, false),
        Reply::PinnedAccountError { .. } => (StatusCode::BAD_GATEWAY, None, PROXY_ERROR, false),
    };
    let mut built = own(status, retry_after, kind, &message, None);
    if no_retry {
        // Tell the Anthropic Stainless SDK (Claude Code) not to burn minutes
        // retrying a local policy 429 that waiting cannot clear.
        built.headers.insert(
            HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("false"),
        );
    }
    Some(built)
}

/// Synthetic `400 invalid_request_error` asking Claude Code to compact a long
/// conversation before rotation. Zero upstream traffic.
#[must_use]
pub fn prompt_too_long_reply(body_bytes: usize) -> OwnReply {
    let (tokens, maximum) = tug_domain::prompt_too_long_counts(body_bytes);
    let message = format!("prompt is too long: {tokens} tokens > {maximum} maximum");
    let mut built = own(
        StatusCode::BAD_REQUEST,
        None,
        INVALID_REQUEST_ERROR,
        &message,
        None,
    );
    built.headers.insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    built
}

/// The proxy's own refusals, which no account takes part in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProxyRefusal {
    /// A request target that is not an origin-form path ([`Error::NotAPath`]).
    NotAPath,
    /// A path containing a `.` or `..` segment, refused before path routing.
    DotSegment,
    /// A request body that names a routed key twice ([`Error::RepeatedKey`]).
    RepeatedKey(RoutedKey),
    /// A request from a web page, which the browser marks with `Origin` or
    /// `Sec-Fetch-Site`, made with no key.
    CrossOrigin,
    /// A request made with no key whose `Host` names another machine, as a page
    /// behind a rebound name sends.
    ForeignHost,
    /// A request body over the limit.
    BodyTooLarge,
    /// The proxy's own queue of upstream connections is full: "local saturation
    /// is not an account error", so nothing moves and the client backs off a
    /// second.
    QueueFull,
    /// A relay on the client's own credential could not reach the provider.
    Unreachable,
    /// The request path failed in a way it does not expect.
    Internal,
    /// Too many requests are already held waiting for an account. Tells the
    /// client to retry after `retry_after` whole seconds (at least `1`).
    HeldFull {
        /// The seconds the client is told to wait.
        retry_after: u32,
    },
    /// A request that asks to switch protocols, with `Upgrade`, or that is a
    /// `CONNECT` inside a tunnel. It is never sent up, where it would go with a
    /// pooled token. The proxy answers a WebSocket it cannot pool so, and the
    /// client falls back to plain HTTPS.
    Upgrade,
    /// A forward-proxy request whose absolute URL has no host.
    MalformedForward,
    /// A base-URL target whose first segment is the launch prefix with no
    /// launch token cut off it. It is answered by the proxy and never sent up,
    /// where the token would reach the provider. The proxy answers an unknown
    /// account pin in the same place with a 404. The reply names no token.
    LaunchPrefix,
    /// A forward-proxy request to a destination the proxy's policy refuses:
    /// this machine's loopback, the unspecified address or link-local. Built
    /// with [`ProxyRefusal::forward_refused`], which holds the sentence made
    /// safe.
    ForwardRefused(Text),
    /// The proxy is draining for shutdown or maintenance: HTTP `503`,
    /// `Retry-After: 5`, `Connection: close` on HTTP/1.x only (omitted on
    /// HTTP/2 per RFC 9113), `error_code: "draining"`.
    Draining {
        /// Whether the client connection speaks HTTP/1.x (adds `connection: close`).
        http1: bool,
    },
    /// Missing or invalid proxy API key.
    InvalidProxyKey,
    /// Client key reached its weekly USD limit or has an invalid `weekly_usd`.
    WeeklyLimit(Text),
}

impl ProxyRefusal {
    /// The refusal of a forwarded request whose destination the proxy's policy
    /// refuses: "Forward to `target` refused: `why`", where `target` is the
    /// URL's host, with its port when the URL names one, and `why` is the
    /// policy's reason. Both come from the client or the resolver, so the
    /// sentence loses its control characters and is cut to 200 characters, as
    /// every text from outside is.
    #[must_use]
    pub fn forward_refused(target: &str, why: &str) -> ProxyRefusal {
        // The sentence holds words of its own, so cleaning never leaves it
        // empty, and the 502 below is never written.
        Text::new(&format!("Forward to {target} refused: {why}"))
            .map_or(ProxyRefusal::Internal, ProxyRefusal::ForwardRefused)
    }

    /// The reply.
    #[must_use]
    pub fn reply(&self) -> OwnReply {
        let (status, kind, message) = match self {
            ProxyRefusal::NotAPath => (
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST_ERROR,
                "Request target must be a path that starts with /",
            ),
            ProxyRefusal::RepeatedKey(key) => {
                let message = format!("Request body names \"{key}\" more than once; send it once");
                return own(
                    StatusCode::BAD_REQUEST,
                    None,
                    INVALID_REQUEST_ERROR,
                    &message,
                    None,
                );
            }
            ProxyRefusal::DotSegment => (
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST_ERROR,
                "Request path must not contain dot-segments",
            ),
            ProxyRefusal::CrossOrigin => (
                StatusCode::FORBIDDEN,
                PERMISSION_ERROR,
                "cross-origin request refused: a web page cannot use the proxy without a key",
            ),
            ProxyRefusal::ForeignHost => (
                StatusCode::FORBIDDEN,
                PERMISSION_ERROR,
                "request refused: the Host header does not name this proxy",
            ),
            ProxyRefusal::BodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                INVALID_REQUEST_ERROR,
                "Request body too large",
            ),
            ProxyRefusal::QueueFull => (
                StatusCode::SERVICE_UNAVAILABLE,
                OVERLOADED_ERROR,
                "Proxy upstream queue is full; retry shortly.",
            ),
            ProxyRefusal::Unreachable => {
                (StatusCode::BAD_GATEWAY, PROXY_ERROR, "Upstream unreachable")
            }
            ProxyRefusal::Internal => {
                (StatusCode::BAD_GATEWAY, PROXY_ERROR, "Internal proxy error")
            }
            ProxyRefusal::HeldFull { retry_after } => {
                let message = format!(
                    "Too many requests are held waiting for an account; retry in {retry_after}s."
                );
                return own(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(*retry_after),
                    OVERLOADED_ERROR,
                    &message,
                    None,
                );
            }
            ProxyRefusal::Upgrade => return upgrade_refused(),
            ProxyRefusal::MalformedForward => (
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST_ERROR,
                "Malformed forward-proxy URL",
            ),
            ProxyRefusal::LaunchPrefix => (
                StatusCode::NOT_FOUND,
                NOT_FOUND_ERROR,
                "Not found: a launch prefix must be followed by the request's path",
            ),
            ProxyRefusal::ForwardRefused(sentence) => {
                (StatusCode::FORBIDDEN, PERMISSION_ERROR, sentence.as_str())
            }
            ProxyRefusal::Draining { http1 } => {
                let mut reply = own(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(DRAIN_RETRY_AFTER_SECONDS),
                    OVERLOADED_ERROR,
                    "The proxy is draining (shutting down or in maintenance). Retry shortly.",
                    Some(Details::Code {
                        error_code: DRAINING,
                    }),
                );
                if *http1 {
                    reply
                        .headers
                        .insert(CONNECTION, HeaderValue::from_static("close"));
                }
                return reply;
            }
            ProxyRefusal::InvalidProxyKey => (
                StatusCode::UNAUTHORIZED,
                AUTHENTICATION_ERROR,
                "Invalid proxy API key",
            ),
            ProxyRefusal::WeeklyLimit(reason) => {
                (StatusCode::FORBIDDEN, PERMISSION_ERROR, reason.as_str())
            }
        };
        let retry_after = matches!(self, ProxyRefusal::QueueFull).then_some(1);
        own(status, retry_after, kind, message, None)
    }
}

impl From<ProxyRefusal> for OwnReply {
    fn from(refusal: ProxyRefusal) -> OwnReply {
        refusal.reply()
    }
}

/// The refusal for an error of the request path: a target or a body the
/// client sent wrong is a 400, and an error no request can cause is the
/// proxy's own.
impl From<Error> for ProxyRefusal {
    fn from(error: Error) -> ProxyRefusal {
        match error {
            Error::NotAPath => ProxyRefusal::NotAPath,
            Error::DotSegment => ProxyRefusal::DotSegment,
            Error::RepeatedKey(key) => ProxyRefusal::RepeatedKey(key),
            Error::InvalidToken | Error::InvalidId | Error::NotJson | Error::InvalidExpiry => {
                ProxyRefusal::Internal
            }
        }
    }
}

/// `{"type":"error","error":{…}}`.
#[derive(Debug, Serialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    error: ErrorObject<'a>,
}

#[derive(Debug, Serialize)]
struct ErrorObject<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Details>,
}

/// Structured `error.details` payload for exhausted-pool and draining replies.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Details {
    Exhausted {
        error_code: &'static str,
        retry_after_seconds: u32,
        resets_at: Option<String>,
    },
    Code {
        error_code: &'static str,
    },
}

/// A reply with `status`, `retry_after` seconds when given, and an error body
/// of `kind` with `message` and `details`.
fn own(
    status: StatusCode,
    retry_after: Option<u32>,
    kind: &'static str,
    message: &str,
    details: Option<Details>,
) -> OwnReply {
    let envelope = Envelope {
        kind: ERROR,
        error: ErrorObject {
            kind,
            message,
            details,
        },
    };
    // Writing strings and numbers to a vector cannot fail.
    let body = serde_json::to_vec(&envelope).unwrap_or_default();
    let mut headers = HeaderMap::with_capacity(2);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
    if let Some(seconds) = retry_after {
        headers.insert(RETRY_AFTER, HeaderValue::from(seconds));
    }
    OwnReply {
        status,
        headers,
        body: Bytes::from(body),
    }
}

/// The refusal of an upgrade: `501` with `connection: close` and no body, the
/// bare status line the proxy writes to the socket.
fn upgrade_refused() -> OwnReply {
    let mut headers = HeaderMap::with_capacity(1);
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    OwnReply {
        status: StatusCode::NOT_IMPLEMENTED,
        headers,
        body: Bytes::new(),
    }
}

/// The pool's 429 when no account can serve the request: `retry-after` and
/// `retry_after_seconds` name the same wait, and `resets_at` is the real reset
/// behind it, or null when the wait is the untimed fallback or no account is
/// eligible at all: "naming the fallback would send a reader to a reset that
/// does not exist".
fn exhausted_reply(exhausted: &Exhausted, message: &str) -> OwnReply {
    let (error_code, resets_at) = match exhausted.code {
        ExhaustedCode::PoolExhausted => (POOL_EXHAUSTED, exhausted.resets_at.map(iso_date)),
        ExhaustedCode::NoEligibleAccount => (NO_ELIGIBLE_ACCOUNT, None),
    };
    let details = Details::Exhausted {
        error_code,
        retry_after_seconds: exhausted.retry_after,
        resets_at,
    };
    own(
        StatusCode::TOO_MANY_REQUESTS,
        Some(exhausted.retry_after),
        RATE_LIMIT_ERROR,
        message,
        Some(details),
    )
}

/// Formats `at` as an RFC 3339 UTC timestamp (`2027-01-15T09:00:00.000Z`),
/// using a signed six-digit year outside `0000..=9999`.
pub(crate) fn iso_date(at: Time) -> String {
    crate::credit::format_iso_utc(at.as_millis())
}

#[cfg(test)]
mod tests;
