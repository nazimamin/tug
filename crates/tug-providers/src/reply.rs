//! Upstream reply classification and quota-header parsing for Anthropic.
//!
//! Turns an upstream HTTP response head (and optional bounded error body) into
//! a domain [`Head`] for `learn`. JSON error bodies on `400`, `402`, `403`,
//! and `429` are checked for usage-credits refusals first, then `400`/`402`
//! for billing refusals, and finally by status code (`429` rate limit, `401`
//! unauthorized, `403` denial, `400` account refusal, or passthrough).
//!
//! Callers follow a three-step sequence:
//! 1. Call [`wants_body`] on the status and headers to see whether the error
//!    body needs to be buffered.
//! 2. If so, buffer up to [`ERROR_BODY_LIMIT`] bytes. Pass the body (or `None`
//!    if oversized) to [`classify_reply`], or call [`classify_failed_body`] if
//!    reading the body fails with a [`Cause`](crate::Cause).
//! 3. Relay buffered bytes ahead of any remaining body when `learn` decides to
//!    forward the reply. For `200` SSE streams, inspect the stream head with
//!    [`StreamScanner`](crate::StreamScanner) and report early hopping
//!    failures alongside [`read_quota`] of the response headers.

pub(crate) mod body;
pub(crate) mod js;
mod quota;

#[cfg(test)]
mod tests;

use std::borrow::Cow;

use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use tug_domain::{CreditsScope, Denial, Head, RateLimit, Text};

use self::body::ErrorBody;
use self::quota::window_rejected;

pub use self::quota::{read_quota, read_response_identity};

/// The most of an error body the proxy holds to classify it. A longer body is
/// not classified and is relayed as it comes: "bound the diagnostic read so a
/// hostile chunked 403 cannot make the proxy buffer an arbitrary response".
pub const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// How many seconds to wait, on a 429.
const RETRY_AFTER: &str = "retry-after";
/// `false` on a 429 says it is about the request.
const SHOULD_RETRY: &str = "x-should-retry";
/// The body's type. Only a JSON body is read for credits, billing and a refusal
/// of the account on a 400.
const CONTENT_TYPE: &str = "content-type";
/// The media type of a JSON body, parameters left out.
const JSON: &str = "application/json";
/// Header prefixes that report account rate limits.
///
/// A `429` carrying none of these prefixes and no `retry-after` is treated as
/// request-scoped rather than account-scoped. Includes both Anthropic and
/// Codex prefixes.
const RATE_LIMIT_PREFIXES: [&str; 2] = ["anthropic-ratelimit-", "x-codex-"];
/// The scheme of a client's own bearer token, in any case and followed by a
/// character that is not white space.
const BEARER: &[u8] = b"Bearer ";

/// What a reply's classification needs to know beyond the reply itself:
/// whether the account holds a refresh token, and whether the request could
/// go once more on the client's own credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ReplyTo {
    renewable: bool,
    client_credential: bool,
}

impl ReplyTo {
    /// Builds reply context from the request `method`, `client_headers`, and
    /// whether the serving account has a refresh token (`renewable`).
    ///
    /// Client-credential fallback is enabled only for `GET` requests carrying
    /// a client bearer token, so inference (`POST`) requests never fall back to
    /// the client's own login.
    #[must_use]
    pub fn new(method: &Method, client_headers: &HeaderMap, renewable: bool) -> ReplyTo {
        ReplyTo {
            renewable,
            client_credential: method == Method::GET && sends_bearer(client_headers),
        }
    }

    pub(crate) fn renewable(self) -> bool {
        self.renewable
    }
}

/// Extracts the sanitized upstream error type identifier from an error body for
/// activity logging: prefers `error.details.error_code`, then `error.type`,
/// keeping only `[A-Za-z0-9_.-]+` truncated to 32 characters.
#[must_use]
pub fn error_type(body: &[u8]) -> Option<Text> {
    if body.is_empty() {
        return None;
    }
    ErrorBody::parse(body)?.error_type()
}

/// Whether the proxy should hold the error body of a reply with `status` and
/// `headers` before it calls [`classify_reply`]: a JSON 400 or 402 for
/// credits, billing and a refusal of the account, any 403 for its denials,
/// and a 429 that refuses no window, when its body is JSON (for credits) or
/// it carries no rate-limit header (for its message). Every other reply is
/// classified on its headers alone.
#[must_use]
pub fn wants_body(status: StatusCode, headers: &HeaderMap) -> bool {
    match status.as_u16() {
        400 | 402 => is_json(headers),
        403 => true,
        429 => !window_rejected(headers) && (is_json(headers) || is_bare(headers)),
        _ => false,
    }
}

/// Classifies an upstream reply into a domain [`Head`].
///
/// `body` should be the complete error body when [`wants_body`] returned
/// `true` and its length did not exceed [`ERROR_BODY_LIMIT`], or `None`
/// otherwise. Bodies supplied when not wanted are ignored.
///
/// Usage-credits and billing refusals return immediately without reading quota
/// headers. Every other classification includes [`read_quota`] of `headers`,
/// including non-retryable `429` responses whose readings `learn` ignores.
#[must_use]
pub fn classify_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    to: ReplyTo,
) -> Head {
    let code = status.as_u16();
    let parsed = body.and_then(ErrorBody::parse);
    let json = parsed.as_ref().filter(|_| is_json(headers));
    if let Some(head) = inspected(code, headers, json) {
        return head;
    }
    match code {
        429 => rate_limited(headers, parsed.as_ref()),
        401 => unauthorized(headers, to),
        403 => forbidden(headers, parsed.as_ref(), to),
        400 => bad_request(headers, json),
        _ => answered(code, headers),
    }
}

/// Classifies a reply whose error body read failed with `cause` before
/// completing.
///
/// For JSON replies, a failed body read maps to `cause.head()` as a transport
/// failure. For non-JSON replies, the body is omitted and the reply is
/// classified from its status and headers alone.
#[must_use]
pub fn classify_failed_body(
    status: StatusCode,
    headers: &HeaderMap,
    cause: crate::Cause,
    to: ReplyTo,
) -> Head {
    if is_json(headers) {
        return cause.head();
    }
    classify_reply(status, headers, None, to)
}

/// The inspection of a JSON error body: a usage-credits refusal first, so that
/// "a 402 with credits_required beats billing", then a billing refusal of a 400
/// or 402.
///
/// A credits refusal is set aside in two cases. "A 429 that reports a spent
/// quota window is the account's verdict, and keeps the quota path below
/// whatever its body says about credits." And a refusal of an option of the
/// request on a 403 takes the 403's path, because "a 403 is not one to hand a
/// client raw: Claude Code reads it as a dead login".
fn inspected(code: u16, headers: &HeaderMap, json: Option<&ErrorBody<'_>>) -> Option<Head> {
    let body = json?;
    if let Some(scope) = body.credits(code) {
        let quota_path = code == 429 && window_rejected(headers);
        let forbidden_option = code == 403 && scope == CreditsScope::Request;
        if !quota_path && !forbidden_option {
            return Some(Head::CreditsRequired {
                forbidden: code == 403,
                scope,
            });
        }
    }
    (matches!(code, 400 | 402) && body.is_billing()).then_some(Head::BillingRefused)
}

/// Classifies `2xx`, `5xx`, and other passthrough statuses with their quota
/// readings. A `5xx` may detour once while other statuses relay verbatim.
fn answered(code: u16, headers: &HeaderMap) -> Head {
    Head::Answered {
        status: code,
        readings: read_quota(headers),
    }
}

/// Classifies a `429` response in precedence order.
///
/// 1. Any window status of `rejected` keeps the reply on the account quota
///    path regardless of other headers.
/// 2. `x-should-retry: false` marks the reply as request-scoped
///    (`RateLimit::NotRetryable`) and relays it untouched.
/// 3. Absence of both `retry-after` and rate-limit headers marks it as a bare
///    request-scoped `429` (`RateLimit::Bare`), reading any message from the
///    body regardless of content type.
/// 4. Otherwise it is an account rate limit (`RateLimit::Limited`) carrying
///    quota readings and the unclamped first `retry-after` integer value.
///    `learn` applies clamping and defaults.
fn rate_limited(headers: &HeaderMap, body: Option<&ErrorBody<'_>>) -> Head {
    // `.trim().toLowerCase() === 'false'`: no other character lower-cases to
    // an ASCII letter of `false`, so ASCII case is the whole test.
    let no_retry = joined(headers, SHOULD_RETRY)
        .is_some_and(|value| js::trim(&value).eq_ignore_ascii_case("false"));
    let limit = if !window_rejected(headers) && no_retry {
        RateLimit::NotRetryable
    } else if is_bare(headers) {
        RateLimit::Bare {
            message: body.and_then(ErrorBody::bare_message),
        }
    } else {
        // A float-to-integer cast saturates; every use of the number clamps
        // it.
        let retry_after = first(headers, RETRY_AFTER)
            .and_then(|value| js::parse_int(&value))
            .map(|seconds| seconds as i64);
        RateLimit::Limited {
            readings: read_quota(headers),
            retry_after,
        }
    };
    Head::RateLimited(limit)
}

/// A 401: "the credential we injected was rejected".
fn unauthorized(headers: &HeaderMap, to: ReplyTo) -> Head {
    Head::Unauthorized {
        readings: read_quota(headers),
        renewable: to.renewable,
    }
}

/// A 403. Its body is read whatever its type, and one that was not held, or is
/// not JSON, is a plain 403: "message text and generic permission errors are
/// deliberately not enough".
fn forbidden(headers: &HeaderMap, body: Option<&ErrorBody<'_>>, to: ReplyTo) -> Head {
    Head::Forbidden {
        readings: read_quota(headers),
        denial: body.map_or(Denial::Plain, |body| body.denial(to.client_credential)),
    }
}

/// A 400, which is about the request and goes to the client as it came, unless
/// its JSON body refuses the account itself.
fn bad_request(headers: &HeaderMap, json: Option<&ErrorBody<'_>>) -> Head {
    let readings = read_quota(headers);
    match json.and_then(|body| body.refusal(400, None)) {
        Some(refusal) => Head::AccountRefused { readings, refusal },
        None => Head::Answered {
            status: 400,
            readings,
        },
    }
}

/// Whether a 429 carries no `retry-after` and no rate-limit header of any kind:
/// "a 429 that says nothing about the account... is about the REQUEST". An
/// empty `retry-after` is still one.
pub(crate) fn is_bare(headers: &HeaderMap) -> bool {
    !headers.contains_key(RETRY_AFTER)
        && !headers.keys().any(|name| {
            RATE_LIMIT_PREFIXES
                .iter()
                .any(|prefix| name.as_str().starts_with(prefix))
        })
}

/// Returns `true` when the first `content-type` header's media type (ignoring
/// parameters) is `application/json`.
pub(crate) fn is_json(headers: &HeaderMap) -> bool {
    first(headers, CONTENT_TYPE).is_some_and(|value| {
        let media = value.split(';').next().unwrap_or_default();
        js::trim(media).eq_ignore_ascii_case(JSON)
    })
}

/// Whether the client sent its own bearer token.
fn sends_bearer(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(AUTHORIZATION) else {
        return false;
    };
    let value = value.as_bytes().trim_ascii_start();
    let (Some(scheme), Some(&next)) = (value.get(..BEARER.len()), value.get(BEARER.len())) else {
        return false;
    };
    scheme.eq_ignore_ascii_case(BEARER) && !js::is_space(char::from(next))
}

/// Joins all values of header `name` with `, `, trimming ASCII whitespace at
/// the ends and decoding non-ASCII bytes as Latin-1.
///
/// Returns `None` when absent. Single-value ASCII headers borrow without
/// allocating.
pub(crate) fn joined<'h>(headers: &'h HeaderMap, name: &str) -> Option<Cow<'h, str>> {
    let mut values = headers.get_all(name).iter();
    let first = latin1(values.next()?);
    let Some(second) = values.next() else {
        return Some(first);
    };
    let mut all = first.into_owned();
    for value in std::iter::once(second).chain(values) {
        all.push_str(", ");
        all.push_str(&latin1(value));
    }
    Some(Cow::Owned(all))
}

/// Returns the first value of a singleton header such as `retry-after` or
/// `content-type`, trimmed and decoded as Latin-1.
pub(crate) fn first<'h>(headers: &'h HeaderMap, name: &str) -> Option<Cow<'h, str>> {
    headers.get(name).map(latin1)
}

fn latin1(value: &HeaderValue) -> Cow<'_, str> {
    let bytes = value.as_bytes().trim_ascii();
    match std::str::from_utf8(bytes) {
        Ok(text) if text.is_ascii() => Cow::Borrowed(text),
        Ok(_) | Err(_) => Cow::Owned(bytes.iter().copied().map(char::from).collect()),
    }
}
