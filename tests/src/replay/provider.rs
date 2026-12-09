//! Minimal provider-boundary stand-ins used during pure-domain replay.
//!
//! Converts recorded [`FakeAnswer`]s into `tug_domain::Head` values and formats
//! pool-generated or relayed error replies without depending on `tug-providers`,
//! keeping replay isolated to `tug-domain`. Full provider-level parsing is
//! verified separately in `crates/tug-providers/tests/runs.rs`.

use std::collections::BTreeMap;

use serde_json::Value;
use tug_domain::{
    Denial, ExhaustedCode, Head, RateLimit, Readings, Reply, Stated, Time, Used, Verdict,
};

use crate::error::{Error, invalid};
use crate::fixture::{FakeAnswer, WindowHeader};
use crate::replay::start::at;
use crate::table::ErrorReply;

/// Converts a recorded upstream answer into a `tug_domain::Head`.
///
/// Fixtures store status, `retry-after`, and quota headers without response
/// bodies, so fixed assumptions match the twelve scenarios: 403 replies are
/// plain denials, 401 replies represent renewable revoked tokens, and 429
/// replies without `retry-after` or quota headers are treated as bare request
/// limits. Closed connections without headers are rejected as unmodeled.
pub(crate) fn head(answer: &FakeAnswer, t0: Time) -> Result<Head, Error> {
    let readings = readings(answer, t0)?;
    let Some(status) = answer.status() else {
        return Err(Error::Script {
            detail: "a call the fake closed with no head, which the replay does not model"
                .to_owned(),
        });
    };
    Ok(match status {
        429 => {
            let retry_after = answer
                .retry_after()
                .map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX));
            let bare =
                retry_after.is_none() && answer.windows().is_empty() && answer.overall().is_none();
            let limit = if bare {
                RateLimit::Bare { message: None }
            } else {
                RateLimit::Limited {
                    readings,
                    retry_after,
                }
            };
            Head::RateLimited(limit)
        }
        401 => Head::Unauthorized {
            readings,
            renewable: true,
        },
        403 => Head::Forbidden {
            readings,
            denial: Denial::Plain,
        },
        status => Head::Answered { status, readings },
    })
}

/// What an answer's quota headers state, resets counted from `t0`.
fn readings(answer: &FakeAnswer, t0: Time) -> Result<Readings, Error> {
    let mut readings = Readings {
        verdict: answer.overall().map(verdict),
        ..Readings::default()
    };
    for window in answer.windows() {
        let stated = stated(window, t0)?;
        match window.window() {
            "5h" => {
                readings.five_hour = stated;
                readings.names_five_hour = true;
            }
            "7d" => readings.weekly = stated,
            "7d_oi" => readings.fable = stated,
            other => {
                return Err(invalid(
                    "a recorded answer",
                    format!("it states a window `{other}` the replay does not know"),
                ));
            }
        }
    }
    Ok(readings)
}

fn stated(window: &WindowHeader, t0: Time) -> Result<Stated, Error> {
    let used = window
        .utilization()
        .map(Used::new)
        .transpose()
        .map_err(|error| invalid("a recorded reading", error.to_string()))?;
    Ok(Stated {
        used,
        resets_at: window.resets_in().map(|seconds| at(t0, seconds)),
        rejected: Some(window.status() == "rejected"),
    })
}

/// The overall status, as the providers crate maps it.
fn verdict(status: &str) -> Verdict {
    match status {
        "allowed" => Verdict::Allowed,
        "allowed_warning" => Verdict::AllowedWarning,
        "rejected" => Verdict::Rejected,
        _ => Verdict::Unknown,
    }
}

/// Formats a pool-generated [`Reply`] into the HTTP status and [`ErrorReply`]
/// shape stored in golden fixtures (`error.type`, `error.details` without
/// `retry_after_seconds`, and `resets_in` in whole seconds from `t0`).
pub(crate) fn pool_reply(reply: &Reply, t0: Time) -> Result<(u16, ErrorReply), Error> {
    let (status, kind) = match reply {
        Reply::Exhausted(exhausted) => {
            let (code, resets_in) = match exhausted.code {
                ExhaustedCode::PoolExhausted => (
                    "pool_exhausted",
                    exhausted.resets_at.map(|at| seconds_after(t0, at)),
                ),
                ExhaustedCode::NoEligibleAccount => ("no_eligible_account", None),
            };
            let details = BTreeMap::from([
                ("error_code".to_owned(), Value::from(code)),
                (
                    "resets_in".to_owned(),
                    resets_in.map_or(Value::Null, Value::from),
                ),
            ]);
            return Ok((429, error("rate_limit_error", details)));
        }
        Reply::RateLimited { .. }
        | Reply::BareRateLimit { .. }
        | Reply::Reserved { .. }
        | Reply::RuleUnavailable { .. } => (429, "rate_limit_error"),
        Reply::ModelBlocked { .. }
        | Reply::ModelHeld { .. }
        | Reply::ModelUnsupported { .. }
        | Reply::PinnedWrongProvider { .. } => (400, "invalid_request_error"),
        Reply::PinnedAccountGone { .. } => (404, "not_found_error"),
        Reply::Billing => (402, "billing_error"),
        Reply::Refused { .. } | Reply::UpstreamFailed | Reply::PinnedAccountError { .. } => {
            (502, "proxy_error")
        }
        Reply::Unrenewed { .. } => (503, "overloaded_error"),
        Reply::KeptCreditsRefusal => {
            return Err(Error::Script {
                detail: "the domain relays a usage-credits refusal, whose body the table \
                         does not record"
                    .to_owned(),
            });
        }
    };
    Ok((status, error(kind, BTreeMap::new())))
}

/// Returns whole seconds elapsed from `t0` to `moment`, truncating milliseconds.
fn seconds_after(t0: Time, moment: Time) -> i64 {
    moment
        .as_millis()
        .saturating_sub(t0.as_millis())
        .div_euclid(1000)
}

fn error(kind: &str, details: BTreeMap<String, Value>) -> ErrorReply {
    ErrorReply::new(Some(kind.to_owned()), details)
}

/// The error bodies the fake sends with the refusals the domain relays to
/// the client as they came: a status, `error.type`, and the `error_code` in
/// its details. A 404 is the fake's answer to a thread `continue` it holds no
/// state for (`crates/tug-testkit/src/wire.rs`, `THREAD_NOT_FOUND`).
const RELAYED: [(u16, &str, &str); 1] = [(404, "not_found_error", "thread_not_found")];

/// The error the client gets when the domain relays upstream's reply with
/// `status`: none for a success, the fake's own body for a refusal.
pub(crate) fn relayed_error(status: u16) -> Result<Option<ErrorReply>, Error> {
    if status < 400 {
        return Ok(None);
    }
    let (_, kind, code) = RELAYED
        .iter()
        .find(|(known, _, _)| *known == status)
        .ok_or_else(|| Error::Script {
            detail: format!(
                "the domain relays upstream's {status}, whose body the replay does not know"
            ),
        })?;
    let details = BTreeMap::from([("error_code".to_owned(), Value::from(*code))]);
    Ok(Some(error(kind, details)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_relayed_bodies_are_the_fakes() {
        let wire = include_str!("../../../crates/tug-testkit/src/wire.rs");
        for (status, kind, code) in RELAYED {
            let body = format!(r#""type":"{kind}""#);
            let named = format!(r#""error_code":"{code}""#);
            assert!(
                wire.lines()
                    .any(|line| line.contains(&body) && line.contains(&named)),
                "{status}"
            );
        }
    }
}
