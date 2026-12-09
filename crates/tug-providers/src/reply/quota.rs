//! Anthropic quota and API rate-limit header parsing.
//!
//! Reads `anthropic-ratelimit-*` headers into domain [`Readings`] without
//! applying pool state transitions (which live in `tug_domain`). Multi-valued
//! headers are joined with `, ` and trimmed. Utilization uses lenient float
//! parsing, resets use integer epoch seconds, and statuses match verbatim.
//! Absent or unparsable headers produce `None` so stale readings are never
//! overwritten with zero.

use std::borrow::Cow;

use http::HeaderMap;
use tug_domain::{ApiDimensionReading, ApiReadings, Readings, Stated, Text, Time, Used, Verdict};

use crate::identity::{OrgUuid, parse_workspace_id};

use super::{joined, js};
use crate::token::iso8601_millis;

/// The three headers of one quota window.
#[derive(Debug)]
struct WindowHeaders {
    utilization: &'static str,
    reset: &'static str,
    status: &'static str,
}

/// The shared 5-hour window.
const FIVE_HOUR: WindowHeaders = WindowHeaders {
    utilization: "anthropic-ratelimit-unified-5h-utilization",
    reset: "anthropic-ratelimit-unified-5h-reset",
    status: "anthropic-ratelimit-unified-5h-status",
};

/// The shared weekly window.
const WEEKLY: WindowHeaders = WindowHeaders {
    utilization: "anthropic-ratelimit-unified-7d-utilization",
    reset: "anthropic-ratelimit-unified-7d-reset",
    status: "anthropic-ratelimit-unified-7d-status",
};

/// `7d_oi` ("7-day, overage included"): the Fable weekly limit on current
/// subscription plans. Rides on Fable replies and is always recorded in the
/// Fable window regardless of the requested model.
const FABLE: WindowHeaders = WindowHeaders {
    utilization: "anthropic-ratelimit-unified-7d_oi-utilization",
    reset: "anthropic-ratelimit-unified-7d_oi-reset",
    status: "anthropic-ratelimit-unified-7d_oi-status",
};

/// The overall status, upstream's verdict on this reply.
const OVERALL_STATUS: &str = "anthropic-ratelimit-unified-status";

/// A header whose name starts with this names the 5-hour window, whatever its
/// value: "a status or a reset without its utilization is a partial set, not an
/// absence".
const FIVE_HOUR_PREFIX: &str = "anthropic-ratelimit-unified-5h-";

/// Standard per-minute API-key rate-limit headers (extended with split
/// input/output token headers).
const TOKENS_LIMIT: &str = "anthropic-ratelimit-tokens-limit";
const TOKENS_REMAINING: &str = "anthropic-ratelimit-tokens-remaining";
const TOKENS_RESET: &str = "anthropic-ratelimit-tokens-reset";
const REQUESTS_LIMIT: &str = "anthropic-ratelimit-requests-limit";
const REQUESTS_REMAINING: &str = "anthropic-ratelimit-requests-remaining";
const REQUESTS_RESET: &str = "anthropic-ratelimit-requests-reset";
const INPUT_TOKENS_LIMIT: &str = "anthropic-ratelimit-input-tokens-limit";
const INPUT_TOKENS_REMAINING: &str = "anthropic-ratelimit-input-tokens-remaining";
const INPUT_TOKENS_RESET: &str = "anthropic-ratelimit-input-tokens-reset";
const OUTPUT_TOKENS_LIMIT: &str = "anthropic-ratelimit-output-tokens-limit";
const OUTPUT_TOKENS_REMAINING: &str = "anthropic-ratelimit-output-tokens-remaining";
const OUTPUT_TOKENS_RESET: &str = "anthropic-ratelimit-output-tokens-reset";
const ORG_ID_HEADER: &str = "anthropic-organization-id";
const WORKSPACE_ID_HEADER: &str = "anthropic-workspace-id";
const MAX_RESET_HEADER_LEN: usize = 64;

/// The status of a spent window, the only value the rules compare with.
pub(super) const REJECTED: &str = "rejected";

/// Known overall verdict strings. Unrecognized values map to
/// [`Verdict::Unknown`], and only `rejected` blocks an account.
const VERDICTS: [(&str, Verdict); 3] = [
    ("allowed", Verdict::Allowed),
    ("allowed_warning", Verdict::AllowedWarning),
    (REJECTED, Verdict::Rejected),
];

/// Every window's status header, which a 429 names `rejected` when it refused
/// that window.
pub(super) const WINDOW_STATUSES: [&str; 3] = [FIVE_HOUR.status, WEEKLY.status, FABLE.status];

/// Parses Anthropic unified and API-key rate-limit headers into domain
/// [`Readings`].
///
/// Captures each window's utilization, reset timestamp, and rejection flag,
/// the overall verdict, whether any `5h` header was present, and standard
/// per-minute API-key rate-limit headers.
///
/// Additional unified headers (`7d-surpassed-threshold`,
/// `fallback-percentage`, `overage-disabled-reason`, `overage-status`,
/// `representative-claim`, and overall `reset`) are ignored.
#[must_use]
pub fn read_quota(headers: &HeaderMap) -> Readings {
    let api = read_api_quota(headers);
    Readings {
        five_hour: stated(headers, &FIVE_HOUR),
        weekly: stated(headers, &WEEKLY),
        fable: stated(headers, &FABLE),
        verdict: present(headers, OVERALL_STATUS).map(|status| verdict(&status)),
        names_five_hour: headers
            .keys()
            .any(|name| name.as_str().starts_with(FIVE_HOUR_PREFIX)),
        api,
        ..Readings::default()
    }
}

/// Extracts validated `(org_uuid, workspace_id)` from direct Anthropic API
/// response headers, returning `None` when neither valid header is present.
#[must_use]
pub fn read_response_identity(headers: &HeaderMap) -> Option<(Option<OrgUuid>, Option<Text>)> {
    let org = present(headers, ORG_ID_HEADER).and_then(|v| OrgUuid::try_from(v.as_ref()).ok());
    let workspace = present(headers, WORKSPACE_ID_HEADER).and_then(|v| parse_workspace_id(&v));
    if org.is_none() && workspace.is_none() {
        return None;
    }
    Some((org, workspace))
}

/// Parses Anthropic's standard per-minute API-key rate-limit headers, ignoring
/// any dimension whose limit is not a positive integer. Returns `None` when no
/// valid standard rate-limit header is present so subscription replies
/// allocate nothing.
fn read_api_quota(headers: &HeaderMap) -> Option<Box<ApiReadings>> {
    let tokens = read_api_dimension(headers, TOKENS_LIMIT, TOKENS_REMAINING, TOKENS_RESET);
    let requests = read_api_dimension(headers, REQUESTS_LIMIT, REQUESTS_REMAINING, REQUESTS_RESET);
    let input_tokens = read_api_dimension(
        headers,
        INPUT_TOKENS_LIMIT,
        INPUT_TOKENS_REMAINING,
        INPUT_TOKENS_RESET,
    );
    let output_tokens = read_api_dimension(
        headers,
        OUTPUT_TOKENS_LIMIT,
        OUTPUT_TOKENS_REMAINING,
        OUTPUT_TOKENS_RESET,
    );
    if [tokens, requests, input_tokens, output_tokens]
        .iter()
        .all(ApiDimensionReading::is_empty)
    {
        return None;
    }
    Some(Box::new(ApiReadings {
        tokens,
        requests,
        input_tokens,
        output_tokens,
    }))
}

fn read_api_dimension(
    headers: &HeaderMap,
    limit_hdr: &str,
    remaining_hdr: &str,
    reset_hdr: &str,
) -> ApiDimensionReading {
    let mut limit = None;
    if let Some(raw_limit) = joined(headers, limit_hdr) {
        // Hardening: if `*-limit` is present and NOT a finite positive integer,
        // ignore the ENTIRE dimension (limit, remaining, AND its reset) so a
        // poisoned header cannot divide by 0 or corrupt stored state.
        let Some(parsed) = js::parse_int(&raw_limit)
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= u64::MAX as f64)
            .map(|v| v as u64)
        else {
            return ApiDimensionReading::default();
        };
        limit = Some(parsed);
    }
    let remaining = joined(headers, remaining_hdr).and_then(|raw| {
        js::parse_int(&raw)
            .filter(|v| v.is_finite() && *v >= i64::MIN as f64 && *v <= i64::MAX as f64)
            .map(|v| v as i64)
    });
    let resets_at = joined(headers, reset_hdr).and_then(|raw| api_reset(&raw));
    ApiDimensionReading {
        limit,
        remaining,
        resets_at,
    }
}

/// Parses an RFC 3339 reset timestamp from `anthropic-ratelimit-*-reset` (most
/// 64 bytes, valid epoch millis).
fn api_reset(raw: &str) -> Option<Time> {
    if raw.len() > MAX_RESET_HEADER_LEN {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    iso8601_millis(trimmed).map(Time::from_millis)
}

/// Whether a window's status says `rejected` on any of the three windows, which
/// keeps a 429 on the quota path whatever else it says. The overall status is
/// not one of them, and neither is the overage status: "an overage status of
/// `rejected` is the normal state of a subscription without extra usage and
/// says nothing about this request".
pub(super) fn window_rejected(headers: &HeaderMap) -> bool {
    WINDOW_STATUSES
        .iter()
        .any(|name| joined(headers, name).as_deref() == Some(REJECTED))
}

/// One window as `headers` state it.
fn stated(headers: &HeaderMap, window: &WindowHeaders) -> Stated {
    Stated {
        used: joined(headers, window.utilization).and_then(|value| used(&value)),
        resets_at: joined(headers, window.reset).and_then(|value| reset(&value)),
        rejected: present(headers, window.status).map(|status| status == REJECTED),
    }
}

/// Returns the header's trimmed value when present and non-empty. Empty status
/// values are treated as absent.
fn present<'h>(headers: &'h HeaderMap, name: &str) -> Option<Cow<'h, str>> {
    joined(headers, name).filter(|value| !value.is_empty())
}

/// Parses a `0.0..=1.0` (or overage `> 1.0`) utilization ratio. Infinite
/// values clamp to the largest finite `f64` of the same sign.
fn used(value: &str) -> Option<Used> {
    let reading = js::parse_float(value)?;
    Used::new(reading.clamp(f64::MIN, f64::MAX)).ok()
}

/// A reset in epoch seconds as a moment, or `None` unless it is a positive
/// whole number of seconds: "a NaN reset would leave the bucket unclearable and
/// park the account until the next valid response".
fn reset(value: &str) -> Option<Time> {
    let seconds = js::parse_int(value).filter(|seconds| seconds.is_finite() && *seconds > 0.0)?;
    // A float-to-integer cast saturates, as a reset past the year 292 million
    // is simply never reached.
    Some(Time::from_millis((seconds * 1000.0) as i64))
}

/// The verdict `status` names.
fn verdict(status: &str) -> Verdict {
    VERDICTS
        .iter()
        .find(|(name, _)| *name == status)
        .map_or(Verdict::Unknown, |&(_, verdict)| verdict)
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use serde_json::Value;

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.append(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    fn fixture(file: &str) -> Value {
        let path = format!(
            "{}/../../fixtures/anthropic/{file}",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn pairs(headers: &Value) -> HeaderMap {
        let mut map = HeaderMap::new();
        for pair in headers.as_array().unwrap() {
            map.append(
                http::HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap(),
                HeaderValue::from_str(pair[1].as_str().unwrap()).unwrap(),
            );
        }
        map
    }

    fn used_of(stated: &Stated) -> Option<f64> {
        stated.used.map(Used::value)
    }

    const SECOND: i64 = 1000;

    #[test]
    fn the_header_names_match_provider_headers() {
        // Three windows of three headers, and the overall status.
        let names = [&FIVE_HOUR, &WEEKLY, &FABLE]
            .iter()
            .flat_map(|window| [window.utilization, window.reset, window.status])
            .chain([OVERALL_STATUS])
            .collect::<Vec<_>>();
        for window in ["5h", "7d", "7d_oi"] {
            for part in ["utilization", "reset", "status"] {
                let name = format!("anthropic-ratelimit-unified-{window}-{part}");
                assert!(names.contains(&name.as_str()), "{name}");
            }
        }
        assert_eq!(names.len(), 10);
        assert!(FIVE_HOUR.status.starts_with(FIVE_HOUR_PREFIX));
        assert_eq!(VERDICTS.len(), 3);
    }

    /// What a window states: `used`, its reset in epoch seconds, and its
    /// status.
    fn window(used: f64, reset: i64, status: &str) -> Stated {
        Stated {
            used: Used::new(used).ok(),
            resets_at: Some(Time::from_millis(reset * SECOND)),
            rejected: Some(status == REJECTED),
        }
    }

    #[test]
    fn a_fable_cap_429_states_every_window_and_the_rejection_as_it_came() {
        // fixtures/anthropic/quota-headers.json: the reader preserves the
        // overall `rejected` verdict, and `tug_domain` corrects a Fable-only
        // rejection to allowed when both shared windows say allowed.
        let fixture = fixture("quota-headers.json");
        let reset = 1_800_000_000;
        assert_eq!(
            read_quota(&pairs(&fixture["headers"])),
            Readings {
                five_hour: window(0.01, reset, "allowed"),
                weekly: window(0.52, reset, "allowed"),
                fable: window(1.01, reset, "rejected"),
                verdict: Some(Verdict::Rejected),
                names_five_hour: true,
                ..Readings::default()
            }
        );
    }

    #[test]
    fn the_extra_headers_of_a_live_reply_do_no_harm() {
        // fixtures/anthropic/live-subscription-turn.json: a real reply to
        // Claude Code 2.1.332. Its six headers the proxy does not read change
        // nothing when they are taken away.
        let fixture = fixture("live-subscription-turn.json");
        let mut headers = HeaderMap::new();
        for (name, value) in fixture["messages_reply"]["headers"].as_object().unwrap() {
            headers.append(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value.as_str().unwrap()).unwrap(),
            );
        }
        let readings = read_quota(&headers);
        assert_eq!(
            readings,
            Readings {
                five_hour: window(0.0, 1_795_824_600, "allowed"),
                weekly: window(0.75, 1_796_241_600, "allowed_warning"),
                fable: Stated::default(),
                verdict: Some(Verdict::AllowedWarning),
                names_five_hour: true,
                ..Readings::default()
            }
        );
        let mut read_only = headers.clone();
        let unread: Vec<&str> = [
            "anthropic-ratelimit-unified-7d-surpassed-threshold",
            "anthropic-ratelimit-unified-fallback-percentage",
            "anthropic-ratelimit-unified-overage-disabled-reason",
            "anthropic-ratelimit-unified-overage-status",
            "anthropic-ratelimit-unified-representative-claim",
            "anthropic-ratelimit-unified-reset",
        ]
        .into_iter()
        .filter(|name| read_only.remove(*name).is_none())
        .collect();
        assert!(unread.is_empty(), "not in the reply: {unread:?}");
        assert_eq!(read_quota(&read_only), readings);
        // The overage status says `rejected` and refuses no window.
        assert!(!window_rejected(&headers));
    }

    #[test]
    fn an_absent_or_broken_reading_states_nothing_and_zero_is_a_reading() {
        // Only stated windows are populated, and `0` is a valid reading.
        let readings = read_quota(&map(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0"),
            ("anthropic-ratelimit-unified-7d-utilization", "not a number"),
            ("anthropic-ratelimit-unified-7d-reset", "soon"),
            ("anthropic-ratelimit-unified-7d_oi-reset", "1800000000"),
        ]));
        assert_eq!(used_of(&readings.five_hour), Some(0.0));
        assert_eq!(readings.five_hour.resets_at, None);
        assert_eq!(readings.weekly, Stated::default());
        assert_eq!(readings.fable.used, None);
        assert_eq!(
            readings.fable.resets_at,
            Some(Time::from_millis(1_800_000_000 * SECOND))
        );
        assert_eq!(readings.verdict, None);
        assert_eq!(read_quota(&HeaderMap::new()), Readings::default());
    }

    #[test]
    fn a_reset_is_whole_positive_seconds_on_the_wire() {
        // `reset` parses leading integer epoch seconds, positive or `None`.
        let at = |value: &str| {
            read_quota(&map(&[("anthropic-ratelimit-unified-5h-reset", value)]))
                .five_hour
                .resets_at
        };
        assert_eq!(at("1800000000"), Some(Time::from_millis(1_800_000_000_000)));
        assert_eq!(
            at("1800000000.9"),
            Some(Time::from_millis(1_800_000_000_000))
        );
        assert_eq!(at("1"), Some(Time::from_millis(1000)));
        // Leading-integer parsing reads an ISO date as its year (2,026 seconds
        // after the epoch).
        assert_eq!(
            at("2026-11-27T00:00:00Z"),
            Some(Time::from_millis(2_026_000))
        );
        for broken in ["0", "-5", "", "NaN"] {
            assert_eq!(at(broken), None, "{broken:?}");
        }
        assert_eq!(at(&"9".repeat(400)), None, "an infinite reset is no reset");
    }

    #[test]
    fn a_reading_is_parse_float_and_an_infinity_still_gates() {
        let used = |value: &str| {
            read_quota(&map(&[(
                "anthropic-ratelimit-unified-7d-utilization",
                value,
            )]))
            .weekly
            .used
            .map(Used::value)
        };
        assert_eq!(used("1.01"), Some(1.01));
        assert_eq!(used("0.5x"), Some(0.5));
        assert_eq!(used("-0.1"), Some(-0.1));
        assert_eq!(used("1e400"), Some(f64::MAX));
        assert_eq!(used("-Infinity"), Some(f64::MIN));
        assert_eq!(used("x"), None);
    }

    #[test]
    fn a_status_is_compared_whole_and_an_empty_one_is_absent() {
        let status = |value: &str| {
            read_quota(&map(&[
                ("anthropic-ratelimit-unified-5h-status", value),
                ("anthropic-ratelimit-unified-status", value),
            ]))
        };
        let rejected = status("rejected");
        assert_eq!(rejected.five_hour.rejected, Some(true));
        assert_eq!(rejected.verdict, Some(Verdict::Rejected));
        for other in ["allowed", "Rejected", "rejected_soon"] {
            assert_eq!(status(other).five_hour.rejected, Some(false), "{other}");
        }
        assert_eq!(status("Rejected").verdict, Some(Verdict::Unknown));
        assert_eq!(status("allowed").verdict, Some(Verdict::Allowed));
        let empty = status("");
        assert_eq!((empty.five_hour.rejected, empty.verdict), (None, None));
    }

    #[test]
    fn a_header_sent_twice_is_read_as_node_joins_it() {
        // Node joins the values with `, `: a second status hides the first's
        // `rejected`, and `parseFloat` reads the first figure.
        let readings = read_quota(&map(&[
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.4"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.9"),
        ]));
        assert_eq!(readings.five_hour.rejected, Some(false));
        assert_eq!(used_of(&readings.five_hour), Some(0.4));
    }

    #[test]
    fn any_five_hour_header_names_the_window() {
        // "a response that names the five-hour window at all is no evidence it
        // is gone".
        for name in [
            "anthropic-ratelimit-unified-5h-status",
            "anthropic-ratelimit-unified-5h-reset",
            "anthropic-ratelimit-unified-5h-anything",
        ] {
            let readings = read_quota(&map(&[
                (name, ""),
                ("anthropic-ratelimit-unified-7d-utilization", "0.3"),
            ]));
            assert!(readings.names_five_hour, "{name}");
        }
        let weekly_only = read_quota(&map(&[(
            "anthropic-ratelimit-unified-7d-utilization",
            "0.3",
        )]));
        assert!(!weekly_only.names_five_hour);
        let other = read_quota(&map(&[("anthropic-ratelimit-unified-5hx", "1")]));
        assert!(!other.names_five_hour);
    }

    #[test]
    fn only_a_windows_own_status_refuses_it() {
        for (name, refused) in [
            ("anthropic-ratelimit-unified-5h-status", true),
            ("anthropic-ratelimit-unified-7d-status", true),
            ("anthropic-ratelimit-unified-7d_oi-status", true),
            ("anthropic-ratelimit-unified-status", false),
            ("anthropic-ratelimit-unified-overage-status", false),
        ] {
            assert_eq!(
                window_rejected(&map(&[(name, "rejected")])),
                refused,
                "{name}"
            );
        }
    }

    #[test]
    fn api_key_rate_limit_headers_parse_and_harden_non_positive_limits() {
        // Valid tokens and requests headers populate `Readings.api`.
        let valid = read_quota(&map(&[
            ("anthropic-ratelimit-tokens-limit", "100000"),
            ("anthropic-ratelimit-tokens-remaining", "25000"),
            ("anthropic-ratelimit-tokens-reset", "2026-12-02T12:00:00Z"),
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "10"),
            ("anthropic-ratelimit-requests-reset", "2026-12-02T12:01:00Z"),
        ]));
        let api = valid.api.as_deref().unwrap();
        assert_eq!(api.tokens.limit, Some(100_000));
        assert_eq!(api.tokens.remaining, Some(25_000));
        assert!(api.tokens.resets_at.is_some());
        assert_eq!(api.requests.limit, Some(50));
        assert_eq!(api.requests.remaining, Some(10));
        assert!(api.requests.resets_at.is_some());
    }

    #[test]
    fn api_key_rate_limit_headers_harden_non_positive_limits_and_long_resets() {
        // Poisoned `tokens-limit` (`0`, `-10`, `NaN`, empty) drops the ENTIRE
        // `tokens` dimension (limit, remaining, and reset) while preserving
        // valid `requests` headers in the same reply.
        for bad in ["0", "-10", "NaN", ""] {
            let hardened = read_quota(&map(&[
                ("anthropic-ratelimit-tokens-limit", bad),
                ("anthropic-ratelimit-tokens-remaining", "0"),
                ("anthropic-ratelimit-tokens-reset", "2026-12-02T12:00:00Z"),
                ("anthropic-ratelimit-requests-limit", "100"),
                ("anthropic-ratelimit-requests-remaining", "40"),
            ]));
            let api = hardened.api.as_deref().unwrap();
            assert_eq!(api.tokens, ApiDimensionReading::default(), "bad={bad:?}");
            assert_eq!(api.requests.limit, Some(100), "bad={bad:?}");
            assert_eq!(api.requests.remaining, Some(40), "bad={bad:?}");
        }

        // Reset header exceeding 64 bytes is ignored.
        let long_reset = format!("2026-12-02T12:00:00.{}Z", "0".repeat(50));
        let partial = read_quota(&map(&[
            ("anthropic-ratelimit-tokens-remaining", "500"),
            ("anthropic-ratelimit-tokens-reset", &long_reset),
        ]));
        let api = partial.api.as_deref().unwrap();
        assert_eq!(api.tokens.limit, None);
        assert_eq!(api.tokens.remaining, Some(500));
        assert_eq!(api.tokens.resets_at, None);
    }
}
