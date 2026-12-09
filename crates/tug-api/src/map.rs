//! Conversions between `tug-core` / `tug-domain` types and `tug-protocol` wire
//! types.
//!
//! Each API resource has a matching submodule under `map/`, and core command
//! errors are mapped to RFC 9457 problems in `map/problem.rs`. This root module
//! provides shared helpers for timestamps, bounded counts, providers, and model
//! families.
//!
//! # Security guarantees
//!
//! - Credential tokens are never copied into replies. Account replies use
//!   `AccountView`, which carries only expiry timestamps and metadata.
//! - One-time secrets (launch tokens and OAuth sign-in URLs) are emitted only
//!   in the response that creates them.
//! - Problem details identify accounts by numeric ID and never by account name.

pub(crate) mod account;
pub(crate) mod advice;
pub(crate) mod clients;
pub(crate) mod event;
pub(crate) mod launch;
pub(crate) mod probe;
pub(crate) mod problem;
pub(crate) mod quota;
pub(crate) mod resets;
pub(crate) mod rules;
pub(crate) mod server;
pub(crate) mod session;
pub(crate) mod settings;
pub(crate) mod sign_in;
pub(crate) mod usage;
pub(crate) mod warmup;

use std::time::{SystemTime, UNIX_EPOCH};

use tug_core::Time;
use tug_domain::Family as DomainFamily;
use tug_protocol::{ErrorCode, Family, Provider, Text, Timestamp};

use crate::reply::Refused;

pub(crate) fn provider(provider: tug_core::Provider) -> Provider {
    match provider {
        tug_core::Provider::Anthropic => Provider::Anthropic,
        tug_core::Provider::Codex => Provider::Codex,
    }
}

pub(crate) fn family(family: DomainFamily) -> Family {
    match family {
        DomainFamily::Fable => Family::Fable,
        DomainFamily::Sonnet => Family::Sonnet,
        DomainFamily::Opus => Family::Opus,
        DomainFamily::Haiku => Family::Haiku,
        DomainFamily::Other => Family::Other,
    }
}

/// A count on the wire, which no count of this server comes near the end
/// of.
pub(crate) fn count(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// `time` on the wire. A moment past either end of the years RFC 3339
/// writes, which only a provider's absurd `retry-after` could make, is
/// written as that end, so that one such time does not make a whole list
/// unreadable.
pub(crate) fn timestamp(time: Time) -> Timestamp {
    Timestamp::from_unix_millis_clamped(time.as_millis())
}

/// Converts an optional [`Time`] into an optional RFC 3339 [`Timestamp`].
pub(crate) fn optional_timestamp(time: Option<Time>) -> Option<Timestamp> {
    time.map(timestamp)
}

/// Converts a [`SystemTime`] to millisecond-precision [`Time`], saturating at
/// `i64` bounds.
pub(crate) fn system_time(at: SystemTime) -> Time {
    let millis = match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |m| -m),
    };
    Time::from_millis(millis)
}

/// Builds a `400 bad_request` refusal for an enum value this server version
/// does not recognize.
pub(crate) fn unsupported(what: &str) -> Refused {
    Refused::new(ErrorCode::BadRequest, Some(Text::new(what)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_past_the_years_rfc_3339_writes_is_written_as_their_end() {
        let at = |millis| timestamp(Time::from_millis(millis)).to_string();
        assert_eq!(at(i64::MAX), "9999-12-31T23:59:59.999Z");
        assert_eq!(at(i64::MIN), "0000-01-01T00:00:00.000Z");
        assert_eq!(at(1_795_858_200_000), "2026-11-28T09:30:00.000Z");
    }

    #[test]
    fn the_systems_time_is_read_to_the_millisecond() {
        let at = UNIX_EPOCH + std::time::Duration::from_micros(1_795_858_200_000_999);
        assert_eq!(system_time(at), Time::from_millis(1_795_858_200_000));
        let before = UNIX_EPOCH - std::time::Duration::from_millis(5);
        assert_eq!(system_time(before), Time::from_millis(-5));
    }
}
