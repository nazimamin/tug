//! Versioned JSON encoding and decoding for persisted [`Rule`] rows in the
//! `rules` table.
//!
//! `scope_kind`, `scope_key`, `created_at`, `last_seen_at`, and `ends_at` live
//! in indexed columns. The remaining fields are stored in `body` under
//! `body_version = 1` so additive rule fields need no schema migration.

use serde::{Deserialize, Serialize};
use tug_domain::{
    AccountChoice, AccountId, Bucket, LaunchId, ModelChoice, ModelPattern, OnUnavailable,
    ProfileName, Provider, Reservation, ReserveOthers, Rule, RuleEnd, RuleEndReason, RuleId,
    RuleName, RuleScope, SessionId, Time, When,
};

use crate::codec;
use crate::error::Error;

/// Current JSON body version for `rules.body`.
pub(crate) const RULE_BODY_VERSION: i64 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct RuleBodyV1 {
    #[serde(default)]
    when_provider: Option<String>,
    #[serde(default)]
    when_models: Vec<String>,
    #[serde(default)]
    accounts: Option<AccountsV1>,
    #[serde(default)]
    model: Option<ModelV1>,
    #[serde(default)]
    reserve: Option<ReserveV1>,
    #[serde(default)]
    bucket: Option<String>,
    #[serde(default)]
    on_unavailable: Option<String>,
    #[serde(default)]
    color: Option<String>,
    ends_kind: String,
    #[serde(default)]
    ends_at: Option<i64>,
    #[serde(default)]
    order: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "accounts", rename_all = "snake_case")]
enum AccountsV1 {
    Prefer(Vec<u64>),
    Only(Vec<u64>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "models", rename_all = "snake_case")]
enum ModelV1 {
    Only(Vec<String>),
    Never(Vec<String>),
}

#[derive(Debug, Serialize, Deserialize)]
struct ReserveV1 {
    account: u64,
    #[serde(default)]
    models: Vec<String>,
    others: String,
    #[serde(default)]
    permanent: bool,
}

/// Encoded columns for `UPSERT_RULE`.
pub(crate) struct EncodedRule {
    pub(crate) scope_kind: &'static str,
    pub(crate) scope_key: String,
    pub(crate) body_version: i64,
    pub(crate) body: String,
    pub(crate) ends_at: Option<i64>,
}

pub(crate) fn encode_rule(rule: &Rule) -> rusqlite::Result<EncodedRule> {
    let (scope_kind, scope_key) = encode_scope(&rule.scope);
    let (ends_kind, ends_at) = match rule.ends {
        RuleEnd::Cleared => ("cleared", None),
        RuleEnd::At(at) => ("at", Some(at.as_millis())),
        RuleEnd::SessionEnd => ("session_end", None),
    };
    let body = RuleBodyV1 {
        when_provider: rule.when.provider.map(|p| codec::provider(p).to_owned()),
        when_models: rule
            .when
            .models
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect(),
        accounts: rule.accounts.as_ref().map(|choice| match choice {
            AccountChoice::Prefer(list) => {
                AccountsV1::Prefer(list.iter().map(|&id| u64::from(id)).collect())
            }
            AccountChoice::Only(list) => {
                AccountsV1::Only(list.iter().map(|&id| u64::from(id)).collect())
            }
        }),
        model: rule.model.as_ref().map(|choice| match choice {
            ModelChoice::Only(list) => {
                ModelV1::Only(list.iter().map(|p| p.as_str().to_owned()).collect())
            }
            ModelChoice::Never(list) => {
                ModelV1::Never(list.iter().map(|p| p.as_str().to_owned()).collect())
            }
        }),
        reserve: rule.reserve.as_ref().map(|res| ReserveV1 {
            account: u64::from(res.account),
            models: res.models.iter().map(|p| p.as_str().to_owned()).collect(),
            others: encode_others(res.others).to_owned(),
            permanent: res.permanent,
        }),
        bucket: rule.bucket.map(|b| encode_bucket(b).to_owned()),
        on_unavailable: rule
            .on_unavailable
            .map(|p| encode_on_unavailable(p).to_owned()),
        color: rule.color.map(|c| codec::rule_color(c).to_owned()),
        ends_kind: ends_kind.to_owned(),
        ends_at,
        order: rule.order,
    };
    let json = serde_json::to_string(&body)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    Ok(EncodedRule {
        scope_kind,
        scope_key,
        body_version: RULE_BODY_VERSION,
        body: json,
        ends_at,
    })
}

pub(crate) struct RawRuleRow<'a> {
    pub(crate) id: &'a str,
    pub(crate) scope_kind: &'a str,
    pub(crate) scope_key: &'a str,
    pub(crate) body_version: i64,
    pub(crate) body: &'a str,
    pub(crate) created_at: Time,
    pub(crate) last_seen_at: Time,
    pub(crate) ends_at: Option<Time>,
}

pub(crate) fn decode_rule(row: RawRuleRow<'_>) -> Result<Rule, Error> {
    let corrupt = |column: &'static str| Error::Corrupt {
        table: "rules",
        column,
    };
    if row.body_version != RULE_BODY_VERSION {
        return Err(corrupt("body_version"));
    }
    let id = RuleId::try_from(row.id).map_err(|_| corrupt("id"))?;
    let scope = decode_scope(row.scope_kind, row.scope_key)?;
    let parsed: RuleBodyV1 = serde_json::from_str(row.body).map_err(|_| corrupt("body"))?;

    let when = When {
        provider: parsed
            .when_provider
            .as_deref()
            .map(|p| codec::provider_from(p).ok_or_else(|| corrupt("body")))
            .transpose()?,
        models: decode_patterns(&parsed.when_models)?,
    };
    let accounts = parsed.accounts.map(|choice| match choice {
        AccountsV1::Prefer(list) => {
            AccountChoice::Prefer(list.into_iter().map(AccountId::from).collect())
        }
        AccountsV1::Only(list) => {
            AccountChoice::Only(list.into_iter().map(AccountId::from).collect())
        }
    });
    let model = match parsed.model {
        Some(ModelV1::Only(list)) => Some(ModelChoice::Only(decode_patterns(&list)?)),
        Some(ModelV1::Never(list)) => Some(ModelChoice::Never(decode_patterns(&list)?)),
        None => None,
    };
    let reserve = match parsed.reserve {
        Some(res) => Some(Reservation {
            account: AccountId::from(res.account),
            models: decode_patterns(&res.models)?,
            others: decode_others(&res.others).ok_or_else(|| corrupt("body"))?,
            permanent: res.permanent,
        }),
        None => None,
    };
    let bucket = parsed
        .bucket
        .as_deref()
        .map(|b| decode_bucket(b).ok_or_else(|| corrupt("body")))
        .transpose()?;
    let on_unavailable = parsed
        .on_unavailable
        .as_deref()
        .map(|p| decode_on_unavailable(p).ok_or_else(|| corrupt("body")))
        .transpose()?;
    let color = parsed
        .color
        .as_deref()
        .map(|c| codec::rule_color_from(c).ok_or_else(|| corrupt("body")))
        .transpose()?;
    let ends = match parsed.ends_kind.as_str() {
        "cleared" => RuleEnd::Cleared,
        "session_end" => RuleEnd::SessionEnd,
        "at" => {
            let at = row
                .ends_at
                .or_else(|| parsed.ends_at.map(Time::from_millis))
                .ok_or_else(|| corrupt("ends_at"))?;
            RuleEnd::At(at)
        }
        _ => return Err(corrupt("body")),
    };

    Ok(Rule {
        id,
        scope,
        when,
        accounts,
        model,
        reserve,
        bucket,
        on_unavailable,
        color,
        ends,
        created_at: row.created_at,
        last_seen_at: row.last_seen_at,
        order: parsed.order,
    })
}

fn decode_patterns(raw: &[String]) -> Result<Vec<ModelPattern>, Error> {
    raw.iter()
        .map(|p| {
            ModelPattern::new(p).map_err(|_| Error::Corrupt {
                table: "rules",
                column: "body",
            })
        })
        .collect()
}

fn encode_scope(scope: &RuleScope) -> (&'static str, String) {
    match scope {
        RuleScope::Session(id) => ("session", id.as_str().to_owned()),
        RuleScope::Launch(id) => ("launch", u64::from(*id).to_string()),
        RuleScope::Profile(name) => ("profile", name.as_str().to_owned()),
        RuleScope::Standing(name) => ("standing", name.as_str().to_owned()),
    }
}

fn decode_scope(kind: &str, key: &str) -> Result<RuleScope, Error> {
    let corrupt_key = || Error::Corrupt {
        table: "rules",
        column: "scope_key",
    };
    match kind {
        "session" => Ok(RuleScope::Session(
            SessionId::try_from(key).map_err(|_| corrupt_key())?,
        )),
        "launch" => Ok(RuleScope::Launch(LaunchId::from(
            key.parse::<u64>().map_err(|_| corrupt_key())?,
        ))),
        "profile" => Ok(RuleScope::Profile(
            ProfileName::new(key).map_err(|_| corrupt_key())?,
        )),
        "standing" => Ok(RuleScope::Standing(
            RuleName::new(key).map_err(|_| corrupt_key())?,
        )),
        _ => Err(Error::Corrupt {
            table: "rules",
            column: "scope_kind",
        }),
    }
}

fn encode_others(others: ReserveOthers) -> &'static str {
    match others {
        ReserveOthers::Never => "never",
        ReserveOthers::Overflow => "overflow",
    }
}

fn decode_others(raw: &str) -> Option<ReserveOthers> {
    match raw {
        "never" => Some(ReserveOthers::Never),
        "overflow" => Some(ReserveOthers::Overflow),
        _ => None,
    }
}

fn encode_bucket(bucket: Bucket) -> &'static str {
    match bucket {
        Bucket::FiveHour => "unified5h",
        Bucket::Weekly => "unified7d",
        Bucket::Sonnet => "unified7d_sonnet",
        Bucket::Fable => "unified7d_fable",
        Bucket::Tokens => "tokens",
        Bucket::Requests => "requests",
    }
}

fn decode_bucket(raw: &str) -> Option<Bucket> {
    match raw {
        "unified5h" => Some(Bucket::FiveHour),
        "unified7d" => Some(Bucket::Weekly),
        "unified7d_sonnet" => Some(Bucket::Sonnet),
        "unified7d_fable" => Some(Bucket::Fable),
        "tokens" => Some(Bucket::Tokens),
        "requests" => Some(Bucket::Requests),
        _ => None,
    }
}

fn encode_on_unavailable(policy: OnUnavailable) -> &'static str {
    match policy {
        OnUnavailable::Fail => "fail",
        OnUnavailable::Pool => "pool",
        OnUnavailable::Wait => "wait",
    }
}

fn decode_on_unavailable(raw: &str) -> Option<OnUnavailable> {
    match raw {
        "fail" => Some(OnUnavailable::Fail),
        "pool" => Some(OnUnavailable::Pool),
        "wait" => Some(OnUnavailable::Wait),
        _ => None,
    }
}

pub(crate) fn end_reason(reason: RuleEndReason) -> &'static str {
    match reason {
        RuleEndReason::Removed => "removed",
        RuleEndReason::Expired => "expired",
        RuleEndReason::Idle => "idle",
        RuleEndReason::SessionEnded => "session_ended",
        RuleEndReason::PreemptedByConfig => "preempted_by_config",
        RuleEndReason::AccountRemoved => "account_removed",
    }
}

pub(crate) fn role(role: tug_domain::Role) -> &'static str {
    match role {
        tug_domain::Role::Main => "main",
        tug_domain::Role::Subagent => "subagent",
    }
}

pub(crate) fn role_from(raw: &str) -> Option<tug_domain::Role> {
    match raw {
        "main" => Some(tug_domain::Role::Main),
        "subagent" => Some(tug_domain::Role::Subagent),
        _ => None,
    }
}

pub(crate) fn provider_from_str(raw: &str) -> Option<Provider> {
    codec::provider_from(raw)
}
