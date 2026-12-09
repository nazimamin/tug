//! Codex upstream reply classification: `x-codex-*` quota readings,
//! spent-window `429`s, `400` model-unsupported refusals, `401` refresh
//! triggers, and `403` refusals.

use http::{HeaderMap, StatusCode};
use tug_domain::{Denial, Head, Model, ModelId, RateLimit, Text};

use crate::codex::quota::{has_spent_window, mark_spent_windows, read_codex_quota};
use crate::reply::body::ErrorBody;
use crate::reply::{ReplyTo, first, is_bare, is_json, joined, js};

const RETRY_AFTER: &str = "retry-after";
const SHOULD_RETRY: &str = "x-should-retry";

/// Exact anchored prefix and suffix of the Codex model-unsupported 400
/// sentence.
const UNSUPPORTED_PREFIX: &str = "The '";
const UNSUPPORTED_SUFFIX: &str = "' model is not supported when using Codex with a ChatGPT account";
const MODEL_MAX_LEN: usize = 64;

/// Whether the proxy should hold the error body of a Codex reply before
/// calling [`classify_codex_reply`].
#[must_use]
pub fn wants_codex_body(status: StatusCode, headers: &HeaderMap) -> bool {
    match status.as_u16() {
        400 | 402 => is_json(headers),
        403 => true,
        429 => {
            let readings = read_codex_quota(headers);
            !has_spent_window(&readings) && (is_json(headers) || is_bare(headers))
        }
        _ => false,
    }
}

/// Extracts the model name from a Codex 400 model-unsupported error body.
///
/// Matches `^The '([A-Za-z0-9._:-]{1,64})' model is not supported when using
/// Codex with a ChatGPT account\.?$` against `error.message` or top-level
/// `detail`.
#[must_use]
pub fn codex_unsupported_model(body: &[u8]) -> Option<ModelId> {
    let parsed = ErrorBody::parse(body)?;
    extract_unsupported_model(&parsed)
}

fn extract_unsupported_model(parsed: &ErrorBody<'_>) -> Option<ModelId> {
    let raw = parsed.raw_message()?;
    let trimmed = js::trim(&raw);
    let rest = trimmed.strip_prefix(UNSUPPORTED_PREFIX)?;
    let without_period = rest.strip_suffix('.').unwrap_or(rest);
    let model = without_period.strip_suffix(UNSUPPORTED_SUFFIX)?;
    if model.is_empty()
        || model.len() > MODEL_MAX_LEN
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    ModelId::new(model)
}

/// Classifies a Codex upstream reply head into a domain [`Head`].
///
/// `request_model` is the model sent in the request body. A `400` triggers
/// [`Head::ModelUnsupported`] only when the refusal names `request_model`
/// verbatim.
#[must_use]
pub fn classify_codex_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    request_model: Option<&Model>,
    to: ReplyTo,
) -> Head {
    let code = status.as_u16();
    let parsed = body.and_then(ErrorBody::parse);
    let json = parsed.as_ref().filter(|_| is_json(headers));
    if let Some(head) = inspected_billing_or_credits(code, headers, json) {
        return head;
    }
    match code {
        429 => rate_limited(headers, parsed.as_ref()),
        401 => Head::Unauthorized {
            readings: read_codex_quota(headers),
            renewable: to.renewable(),
        },
        403 => forbidden(headers, parsed.as_ref()),
        400 => bad_request(headers, json, request_model),
        _ => Head::Answered {
            status: code,
            readings: read_codex_quota(headers),
        },
    }
}

/// Classifies a Codex reply whose error body failed to read.
#[must_use]
pub fn classify_codex_failed_body(
    status: StatusCode,
    headers: &HeaderMap,
    cause: crate::Cause,
    request_model: Option<&Model>,
    to: ReplyTo,
) -> Head {
    if is_json(headers) {
        return cause.head();
    }
    classify_codex_reply(status, headers, None, request_model, to)
}

fn inspected_billing_or_credits(
    code: u16,
    headers: &HeaderMap,
    json: Option<&ErrorBody<'_>>,
) -> Option<Head> {
    let body = json?;
    if let Some(scope) = body.credits(code) {
        let quota_path = code == 429 && has_spent_window(&read_codex_quota(headers));
        let forbidden_option = code == 403 && scope == tug_domain::CreditsScope::Request;
        if !quota_path && !forbidden_option {
            return Some(Head::CreditsRequired {
                forbidden: code == 403,
                scope,
            });
        }
    }
    (matches!(code, 400 | 402) && body.is_billing()).then_some(Head::BillingRefused)
}

fn rate_limited(headers: &HeaderMap, body: Option<&ErrorBody<'_>>) -> Head {
    let mut readings = read_codex_quota(headers);
    let spent = has_spent_window(&readings);
    let no_retry = joined(headers, SHOULD_RETRY)
        .is_some_and(|value| js::trim(&value).eq_ignore_ascii_case("false"));
    let limit = if !spent && no_retry {
        RateLimit::NotRetryable
    } else if is_bare(headers) {
        RateLimit::Bare {
            message: body.and_then(ErrorBody::bare_message),
        }
    } else {
        mark_spent_windows(&mut readings);
        let retry_after = first(headers, RETRY_AFTER)
            .and_then(|value| js::parse_int(&value))
            .map(|seconds| seconds as i64);
        RateLimit::Limited {
            readings,
            retry_after,
        }
    };
    Head::RateLimited(limit)
}

fn forbidden(headers: &HeaderMap, body: Option<&ErrorBody<'_>>) -> Head {
    // Scope-insufficient client-credential retry is Anthropic-only.
    Head::Forbidden {
        readings: read_codex_quota(headers),
        denial: body.map_or(Denial::Plain, |body| body.denial(false)),
    }
}

fn bad_request(
    headers: &HeaderMap,
    json: Option<&ErrorBody<'_>>,
    request_model: Option<&Model>,
) -> Head {
    let readings = read_codex_quota(headers);
    if let Some(body) = json {
        if let Some(refusal) = body.refusal(400, None) {
            return Head::AccountRefused { readings, refusal };
        }
        if let Some(req_model) = request_model
            && let Some(unsupported) = extract_unsupported_model(body)
            && unsupported == *req_model.id()
        {
            let detail: Option<Text> = body.message();
            return Head::ModelUnsupported {
                readings,
                model: unsupported,
                detail,
            };
        }
    }
    Head::Answered {
        status: 400,
        readings,
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue, Method};

    use super::*;

    fn json_headers(extra: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("application/json"));
        for &(k, v) in extra {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn post() -> ReplyTo {
        ReplyTo::new(&Method::POST, &HeaderMap::new(), true)
    }

    #[test]
    fn codex_unsupported_model_matches_detail_and_error_message_anchored_only() {
        let detail = br#"{"detail":"The 'gpt-5.4' model is not supported when using Codex with a ChatGPT account."}"#;
        assert_eq!(
            codex_unsupported_model(detail)
                .as_ref()
                .map(ModelId::as_str),
            Some("gpt-5.4")
        );
        let err_msg = br#"{"error":{"message":"The 'o3-pro:2026' model is not supported when using Codex with a ChatGPT account"}}"#;
        assert_eq!(
            codex_unsupported_model(err_msg)
                .as_ref()
                .map(ModelId::as_str),
            Some("o3-pro:2026")
        );
        // Unanchored echo inside another error must not match.
        let echoed = br#"{"error":{"message":"prompt said: The 'gpt-5.4' model is not supported when using Codex with a ChatGPT account."}}"#;
        assert_eq!(codex_unsupported_model(echoed), None);
        // Model longer than 64 chars or invalid chars must not match.
        let too_long = format!(
            r#"{{"detail":"The '{}' model is not supported when using Codex with a ChatGPT account."}}"#,
            "a".repeat(65)
        );
        assert_eq!(codex_unsupported_model(too_long.as_bytes()), None);
    }

    #[test]
    fn model_unsupported_400_requires_exact_match_with_request_model() {
        let body = br#"{"detail":"The 'gpt-5.4' model is not supported when using Codex with a ChatGPT account."}"#;
        let matching = crate::model("gpt-5.4");
        let other = crate::model("gpt-5.3-codex");
        let headers = json_headers(&[]);

        let head = classify_codex_reply(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(body),
            matching.as_ref(),
            post(),
        );
        assert!(matches!(
            head,
            Head::ModelUnsupported { ref model, .. } if model.as_str() == "gpt-5.4"
        ));

        let mismatched = classify_codex_reply(
            StatusCode::BAD_REQUEST,
            &headers,
            Some(body),
            other.as_ref(),
            post(),
        );
        assert!(matches!(mismatched, Head::Answered { status: 400, .. }));
    }

    #[test]
    fn codex_429_with_spent_window_ignores_x_should_retry_false() {
        let headers = json_headers(&[
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-should-retry", "false"),
            ("retry-after", "120"),
        ]);
        assert!(!wants_codex_body(StatusCode::TOO_MANY_REQUESTS, &headers));
        let head =
            classify_codex_reply(StatusCode::TOO_MANY_REQUESTS, &headers, None, None, post());
        let Head::RateLimited(RateLimit::Limited {
            readings,
            retry_after,
        }) = head
        else {
            panic!("expected RateLimit::Limited, got {head:?}");
        };
        assert_eq!(readings.weekly.rejected, Some(true));
        assert_eq!(retry_after, Some(120));
    }
}
