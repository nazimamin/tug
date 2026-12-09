//! Column encoders and decoders for domain values stored in `state.db`.
//!
//! Each enum maps to explicit lowercase text without wildcard arms on encoding,
//! so adding a domain variant causes a compile error here until its storage
//! representation is defined.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tug_domain::{
    AccountId, AffinityConversation, AffinityPin, AffinityReading, AffinityRoutedBucket,
    AffinitySnapshot, AuthKind, Bucket, ConversationDigest, CreditsReason, ErrorCode, Family,
    MessageId, Provider, RefusalCode, ResetCredits, RuleColor, SessionId, Spend, Text, Time,
    Verdict,
};

use crate::error::Error;

/// The text of each kind of [`Health`](tug_domain::Health) in `rests.health`.
pub(crate) const HEALTH_OK: &str = "ok";
pub(crate) const HEALTH_RESTING: &str = "resting";
pub(crate) const HEALTH_ERROR: &str = "error";

/// Encodes an account ID as SQLite's 64-bit signed integer.
///
/// Every `u64` bit pattern round-trips losslessly through `i64`. No SQL query
/// sorts by numeric account ID.
pub(crate) fn account_id(id: AccountId) -> i64 {
    u64::from(id).cast_signed()
}

pub(crate) fn account_id_from(raw: i64) -> AccountId {
    AccountId::from(raw.cast_unsigned())
}

pub(crate) fn require_known<T>(
    value: Option<T>,
    table: &'static str,
    column: &'static str,
) -> Result<T, Error> {
    value.ok_or(Error::Corrupt { table, column })
}

pub(crate) fn provider(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::Codex => "codex",
    }
}

pub(crate) fn rule_color(color: RuleColor) -> &'static str {
    color.as_str()
}

pub(crate) fn rule_color_from(code: &str) -> Option<RuleColor> {
    RuleColor::parse(code)
}

pub(crate) fn provider_from(code: &str) -> Option<Provider> {
    Provider::ALL
        .into_iter()
        .find(|known| provider(*known) == code)
}

pub(crate) fn auth_kind(kind: AuthKind) -> &'static str {
    match kind {
        AuthKind::OAuth => "oauth",
        AuthKind::ApiKey => "api_key",
    }
}

pub(crate) fn auth_kind_from(code: &str) -> Option<AuthKind> {
    match code {
        "oauth" => Some(AuthKind::OAuth),
        "api_key" => Some(AuthKind::ApiKey),
        _ => None,
    }
}

pub(crate) fn verdict(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Allowed => "allowed",
        Verdict::AllowedWarning => "allowed_warning",
        Verdict::Rejected => "rejected",
        Verdict::Unknown => "unknown",
    }
}

pub(crate) fn verdict_from(code: &str) -> Option<Verdict> {
    match code {
        "allowed" => Some(Verdict::Allowed),
        "allowed_warning" => Some(Verdict::AllowedWarning),
        "rejected" => Some(Verdict::Rejected),
        "unknown" => Some(Verdict::Unknown),
        _ => None,
    }
}

pub(crate) fn bucket(bucket: Bucket) -> &'static str {
    match bucket {
        Bucket::FiveHour => "five_hour",
        Bucket::Weekly => "weekly",
        Bucket::Fable => "fable",
        Bucket::Sonnet => "sonnet",
        Bucket::Tokens => "tokens",
        Bucket::Requests => "requests",
    }
}

pub(crate) fn bucket_from(code: &str) -> Option<Bucket> {
    match code {
        "five_hour" => Some(Bucket::FiveHour),
        "weekly" => Some(Bucket::Weekly),
        "fable" => Some(Bucket::Fable),
        "sonnet" => Some(Bucket::Sonnet),
        "tokens" => Some(Bucket::Tokens),
        "requests" => Some(Bucket::Requests),
        _ => None,
    }
}

pub(crate) fn family(family: Family) -> &'static str {
    match family {
        Family::Fable => "fable",
        Family::Sonnet => "sonnet",
        Family::Opus => "opus",
        Family::Haiku => "haiku",
        Family::Other => "other",
    }
}

pub(crate) fn family_from(code: &str) -> Option<Family> {
    match code {
        "fable" => Some(Family::Fable),
        "sonnet" => Some(Family::Sonnet),
        "opus" => Some(Family::Opus),
        "haiku" => Some(Family::Haiku),
        "other" => Some(Family::Other),
        _ => None,
    }
}

pub(crate) fn credits_reason(reason: CreditsReason) -> &'static str {
    match reason {
        CreditsReason::NotInPlan => "not_in_plan",
        CreditsReason::AllowanceSpent => "allowance_spent",
    }
}

pub(crate) fn credits_reason_from(code: &str) -> Option<CreditsReason> {
    match code {
        "not_in_plan" => Some(CreditsReason::NotInPlan),
        "allowance_spent" => Some(CreditsReason::AllowanceSpent),
        _ => None,
    }
}

/// An error code. A refusal of the account is written as its refusal's
/// own text, which no other code uses.
pub(crate) fn error_code(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::RefreshRejected => "refresh_rejected",
        ErrorCode::CredentialRejected => "credential_rejected",
        ErrorCode::Refused(refusal) => match refusal {
            RefusalCode::VerificationRequired => "verification_required",
            RefusalCode::AccountOnHold => "account_on_hold",
            RefusalCode::OrganizationOnHold => "organization_on_hold",
            RefusalCode::OrganizationDisabled => "organization_disabled",
            RefusalCode::RestrictedRegimeEndpoint => "restricted_regime_endpoint",
            RefusalCode::IpNotInAllowedRange => "ip_not_in_allowed_range",
        },
    }
}

pub(crate) fn error_code_from(code: &str) -> Option<ErrorCode> {
    let refused = |refusal| Some(ErrorCode::Refused(refusal));
    match code {
        "refresh_rejected" => Some(ErrorCode::RefreshRejected),
        "credential_rejected" => Some(ErrorCode::CredentialRejected),
        "verification_required" => refused(RefusalCode::VerificationRequired),
        "account_on_hold" => refused(RefusalCode::AccountOnHold),
        "organization_on_hold" => refused(RefusalCode::OrganizationOnHold),
        "organization_disabled" => refused(RefusalCode::OrganizationDisabled),
        "restricted_regime_endpoint" => refused(RefusalCode::RestrictedRegimeEndpoint),
        "ip_not_in_allowed_range" => refused(RefusalCode::IpNotInAllowedRange),
        _ => None,
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SpendRow {
    enabled: bool,
    used_minor: Option<i64>,
    limit_minor: Option<i64>,
    currency: Option<String>,
    exponent: Option<i32>,
    user_disabled: bool,
    disabled_reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResetCreditsRow {
    available: u8,
    applicable: Option<u8>,
    expires_at: Option<i64>,
    fable: u8,
    fable_expires_at: Option<i64>,
    seen_at: i64,
}

pub(crate) fn encode_spend(spend: &Spend) -> rusqlite::Result<String> {
    let row = SpendRow {
        enabled: spend.enabled,
        used_minor: spend.used_minor,
        limit_minor: spend.limit_minor,
        currency: spend.currency.as_ref().map(|t| t.as_str().to_owned()),
        exponent: spend.exponent,
        user_disabled: spend.user_disabled,
        disabled_reason: spend
            .disabled_reason
            .as_ref()
            .map(|t| t.as_str().to_owned()),
    };
    serde_json::to_string(&row).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

pub(crate) fn decode_spend(raw: &str) -> Option<Spend> {
    let row: SpendRow = serde_json::from_str(raw).ok()?;
    let currency = match row.currency {
        Some(c) => Some(Text::new(&c)?),
        None => None,
    };
    let disabled_reason = match row.disabled_reason {
        Some(r) => Some(Text::new(&r)?),
        None => None,
    };
    Some(Spend {
        enabled: row.enabled,
        used_minor: row.used_minor,
        limit_minor: row.limit_minor,
        currency,
        exponent: row.exponent,
        user_disabled: row.user_disabled,
        disabled_reason,
    })
}

pub(crate) fn encode_reset_credits(credits: ResetCredits) -> rusqlite::Result<String> {
    let row = ResetCreditsRow {
        available: credits.available,
        applicable: credits.applicable,
        expires_at: credits.expires_at.map(Time::as_millis),
        fable: credits.fable,
        fable_expires_at: credits.fable_expires_at.map(Time::as_millis),
        seen_at: credits.seen_at.as_millis(),
    };
    serde_json::to_string(&row).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

pub(crate) fn decode_reset_credits(raw: &str) -> Option<ResetCredits> {
    let row: ResetCreditsRow = serde_json::from_str(raw).ok()?;
    Some(ResetCredits {
        available: row.available.min(99),
        applicable: row.applicable.map(|n| n.min(99)),
        expires_at: row.expires_at.map(Time::from_millis),
        fable: row.fable.min(99),
        fable_expires_at: row.fable_expires_at.map(Time::from_millis),
        seen_at: Time::from_millis(row.seen_at),
    })
}

/// Current JSON schema version for the `session_affinity.body` row.
pub(crate) const AFFINITY_BODY_VERSION: i64 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct AffinityReadingRow {
    windows: BTreeMap<String, i64>,
    handed_back: Option<BTreeMap<String, i64>>,
    provider: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AffinityPinRow {
    bucket: String,
    account: u64,
    provider: String,
    at: i64,
    reading: Option<AffinityReadingRow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AffinityConversationRow {
    session: String,
    digest: Option<String>,
    last_seen: i64,
    pins: Vec<AffinityPinRow>,
    threads: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AffinityRoutedRow {
    account: u64,
    provider: String,
    minute: i64,
    count: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct AffinitySnapshotRow {
    version: u32,
    conversations: Vec<AffinityConversationRow>,
    routed: Vec<AffinityRoutedRow>,
}

pub(crate) fn encode_affinity(snapshot: &AffinitySnapshot) -> rusqlite::Result<String> {
    let row = AffinitySnapshotRow {
        version: snapshot.version,
        conversations: snapshot
            .conversations
            .iter()
            .map(encode_affinity_conversation)
            .collect(),
        routed: snapshot
            .routed
            .iter()
            .map(|r| AffinityRoutedRow {
                account: u64::from(r.account),
                provider: provider(r.provider).to_owned(),
                minute: r.minute,
                count: r.count,
            })
            .collect(),
    };
    serde_json::to_string(&row).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

fn encode_affinity_conversation(conv: &AffinityConversation) -> AffinityConversationRow {
    AffinityConversationRow {
        session: conv.session.as_str().to_owned(),
        digest: conv.digest.map(|d| d.to_string()),
        last_seen: conv.last_seen.as_millis(),
        pins: conv.pins.iter().map(encode_affinity_pin).collect(),
        threads: conv.threads.iter().map(|m| m.as_str().to_owned()).collect(),
    }
}

fn encode_affinity_pin(pin: &AffinityPin) -> AffinityPinRow {
    AffinityPinRow {
        bucket: bucket(pin.bucket).to_owned(),
        account: u64::from(pin.account),
        provider: provider(pin.provider).to_owned(),
        at: pin.at.as_millis(),
        reading: pin.reading.as_ref().map(encode_affinity_reading),
    }
}

fn encode_affinity_reading(reading: &AffinityReading) -> AffinityReadingRow {
    AffinityReadingRow {
        windows: reading
            .windows
            .iter()
            .map(|(k, v)| (k.clone(), v.as_millis()))
            .collect(),
        handed_back: reading.handed_back.as_ref().map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), v.as_millis()))
                .collect()
        }),
        provider: reading.provider.map(|p| provider(p).to_owned()),
    }
}

pub(crate) fn decode_affinity(body_version: i64, raw: &str) -> Option<AffinitySnapshot> {
    if body_version != AFFINITY_BODY_VERSION {
        return None;
    }
    let row: AffinitySnapshotRow = serde_json::from_str(raw).ok()?;
    let conversations = row
        .conversations
        .into_iter()
        .map(decode_affinity_conversation)
        .collect::<Option<Vec<_>>>()?;
    let routed = row
        .routed
        .into_iter()
        .map(decode_affinity_routed)
        .collect::<Option<Vec<_>>>()?;
    Some(AffinitySnapshot {
        version: row.version,
        conversations,
        routed,
    })
}

fn decode_affinity_conversation(row: AffinityConversationRow) -> Option<AffinityConversation> {
    let session = SessionId::try_from(row.session.as_str()).ok()?;
    let digest = row
        .digest
        .as_deref()
        .map(ConversationDigest::try_from)
        .transpose()
        .ok()?;
    let pins = row
        .pins
        .into_iter()
        .map(decode_affinity_pin)
        .collect::<Option<Vec<_>>>()?;
    let threads = row
        .threads
        .iter()
        .map(|s| MessageId::try_from(s.as_str()).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(AffinityConversation {
        session,
        digest,
        last_seen: Time::from_millis(row.last_seen),
        pins,
        threads,
    })
}

fn decode_affinity_pin(row: AffinityPinRow) -> Option<AffinityPin> {
    let bucket = bucket_from(&row.bucket)?;
    let provider = provider_from(&row.provider)?;
    let reading = match row.reading {
        Some(r) => Some(decode_affinity_reading(r)?),
        None => None,
    };
    Some(AffinityPin {
        bucket,
        account: AccountId::from(row.account),
        provider,
        at: Time::from_millis(row.at),
        reading,
    })
}

fn decode_affinity_reading(row: AffinityReadingRow) -> Option<AffinityReading> {
    let windows = row
        .windows
        .into_iter()
        .map(|(k, ms)| (k, Time::from_millis(ms)))
        .collect();
    let handed_back = row.handed_back.map(|map| {
        map.into_iter()
            .map(|(k, ms)| (k, Time::from_millis(ms)))
            .collect()
    });
    let provider = match row.provider.as_deref() {
        Some(p) => Some(provider_from(p)?),
        None => None,
    };
    Some(AffinityReading {
        windows,
        handed_back,
        provider,
    })
}

fn decode_affinity_routed(row: AffinityRoutedRow) -> Option<AffinityRoutedBucket> {
    Some(AffinityRoutedBucket {
        account: AccountId::from(row.account),
        provider: provider_from(&row.provider)?,
        minute: row.minute,
        count: row.count,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// Each value reads back as itself, and no two values share a text.
    fn round_trips<T: Copy + PartialEq + std::fmt::Debug>(
        values: &[T],
        encode: fn(T) -> &'static str,
        decode: fn(&str) -> Option<T>,
    ) {
        let mut texts = HashSet::new();
        for value in values {
            assert_eq!(decode(encode(*value)), Some(*value));
            assert!(texts.insert(encode(*value)), "{value:?} shares its text");
        }
        assert_eq!(decode("no such value"), None);
    }

    #[test]
    fn every_value_of_every_enum_reads_back_as_itself() {
        round_trips(&Provider::ALL, provider, provider_from);
        round_trips(
            &[AuthKind::OAuth, AuthKind::ApiKey],
            auth_kind,
            auth_kind_from,
        );
        let verdicts = [
            Verdict::Allowed,
            Verdict::AllowedWarning,
            Verdict::Rejected,
            Verdict::Unknown,
        ];
        round_trips(&verdicts, verdict, verdict_from);
        let families = [
            Family::Fable,
            Family::Sonnet,
            Family::Opus,
            Family::Haiku,
            Family::Other,
        ];
        round_trips(&families, family, family_from);
        let buckets = [
            Bucket::FiveHour,
            Bucket::Weekly,
            Bucket::Fable,
            Bucket::Sonnet,
            Bucket::Tokens,
            Bucket::Requests,
        ];
        round_trips(&buckets, bucket, bucket_from);
        let reasons = [CreditsReason::NotInPlan, CreditsReason::AllowanceSpent];
        round_trips(&reasons, credits_reason, credits_reason_from);
        let codes = [
            ErrorCode::RefreshRejected,
            ErrorCode::CredentialRejected,
            ErrorCode::Refused(RefusalCode::VerificationRequired),
            ErrorCode::Refused(RefusalCode::AccountOnHold),
            ErrorCode::Refused(RefusalCode::OrganizationOnHold),
            ErrorCode::Refused(RefusalCode::OrganizationDisabled),
            ErrorCode::Refused(RefusalCode::RestrictedRegimeEndpoint),
            ErrorCode::Refused(RefusalCode::IpNotInAllowedRange),
        ];
        round_trips(&codes, error_code, error_code_from);
    }

    #[test]
    fn every_account_id_keeps_its_value() {
        for raw in [0, 1, u64::MAX / 2, u64::MAX / 2 + 1, u64::MAX] {
            let id = AccountId::from(raw);
            assert_eq!(account_id_from(account_id(id)), id);
        }
    }
}
