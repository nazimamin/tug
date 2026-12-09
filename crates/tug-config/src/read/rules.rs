//! Parsing and validation of `[profiles.*]`, `[[rules]]`, and
//! `accounts.*.models`.

use std::time::Duration;

use toml_edit::{Item, TableLike};
use tug_domain::{
    AccountName, ModelChoice, ModelPattern, OnUnavailable, ProfileName, ReserveOthers, RuleName,
};

use crate::error::{Error, KeyPath};
use crate::keys::{self, Key};
use crate::rules::{
    AccountChoiceConfig, BUCKET_WORDS, COLOR_WORDS, ON_UNAVAILABLE_WORDS, PROVIDER_WORDS,
    ProfileConfig, RESERVE_OTHERS_WORDS, ReservationConfig, StandingRuleConfig, UNTIL_WORDS,
    WhenConfig, parse_duration, static_reservation_overlap,
};

use super::{At, as_table, describe, known, tables_from_array};

fn string_list<T>(
    table: &dyn TableLike,
    at: At,
    parse: impl Fn(&str) -> Result<T, Error>,
) -> Result<Option<Vec<T>>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let arr = item.as_array().ok_or_else(|| at.wrong(item))?;
    let mut out = Vec::with_capacity(arr.len());
    for value in arr {
        let raw = value.as_str().ok_or_else(|| Error::Invalid {
            key: at.shown(),
            allowed: at.key.allowed,
            found: Some(describe(&Item::Value(value.clone()))),
        })?;
        out.push(parse(raw)?);
    }
    Ok(Some(out))
}

/// Parses a TOML string array into `Vec<ModelPattern>`, rejecting non-arrays,
/// non-string items, and invalid patterns via `ModelPattern::new`.
pub(super) fn pattern_list(
    table: &dyn TableLike,
    at: At,
) -> Result<Option<Vec<ModelPattern>>, Error> {
    string_list(table, at, |raw| {
        ModelPattern::new(raw).map_err(|rule| at.refused(rule))
    })
}

fn account_list(table: &dyn TableLike, at: At) -> Result<Option<Vec<AccountName>>, Error> {
    string_list(table, at, |raw| {
        let name = AccountName::on_file(raw).map_err(|rule| at.refused(rule))?;
        if name.as_str() != raw {
            return Err(Error::SpacedName { key: at.shown() });
        }
        Ok(name)
    })
}

/// Parses `[profiles]` table and enforces cross-profile reservation overlap
/// checks.
pub(super) fn profiles(table: Option<&dyn TableLike>) -> Result<Vec<ProfileConfig>, Error> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (raw_name, item) in table.iter() {
        let profile = read_profile(raw_name, item)?;
        check_profile_overlap(&out, &profile)?;
        out.push(profile);
    }
    Ok(out)
}

fn read_profile(raw_name: &str, item: &Item) -> Result<ProfileConfig, Error> {
    let shown = KeyPath::of("profiles.*", Some(raw_name));
    let name = ProfileName::new(raw_name).map_err(|rule| Error::Refused {
        key: shown.clone(),
        rule,
    })?;
    if name.as_str() != raw_name {
        return Err(Error::Invalid {
            key: shown,
            allowed: "a profile name with no leading or trailing whitespace",
            found: None,
        });
    }
    let table = as_table(item, &shown)?;
    known(table, "profiles.*", Some(raw_name))?;

    let when = read_when(
        table,
        "profiles.*.when",
        Some(raw_name),
        &keys::PROFILE_WHEN_PROVIDER,
        &keys::PROFILE_WHEN_MODELS,
    )?;
    let accounts = read_account_choice(
        table,
        "profiles.*.accounts",
        Some(raw_name),
        &keys::PROFILE_ACCOUNTS_PREFER,
        &keys::PROFILE_ACCOUNTS_ONLY,
    )?;
    let model = read_model_choice(
        table,
        "profiles.*.model",
        Some(raw_name),
        &keys::PROFILE_MODEL_ONLY,
        &keys::PROFILE_MODEL_NEVER,
    )?;
    let reserve = read_reservation(table, raw_name)?;
    let on_unavailable = At {
        key: &keys::PROFILE_ON_UNAVAILABLE,
        account: Some(raw_name),
    }
    .word(table, &ON_UNAVAILABLE_WORDS)?;
    if accounts.as_ref().is_some_and(AccountChoiceConfig::is_only)
        && on_unavailable == Some(OnUnavailable::Pool)
    {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::PROFILE_ON_UNAVAILABLE.path, Some(raw_name)),
            detail: "`on_unavailable = \"pool\"` is not allowed with `accounts.only`",
        });
    }
    let duration = read_for(table, raw_name)?;
    let until = At {
        key: &keys::PROFILE_UNTIL,
        account: Some(raw_name),
    }
    .word(table, &UNTIL_WORDS)?;
    if duration.is_some() && until.is_some() {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::PROFILE_FOR.path, Some(raw_name)),
            detail: "a profile cannot set both `for` and `until`",
        });
    }
    if duration.is_some() && reserve.as_ref().is_some_and(|r| r.permanent) {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::PROFILE_FOR.path, Some(raw_name)),
            detail: "a profile with `reserve.permanent = true` cannot set `for`",
        });
    }

    Ok(ProfileConfig {
        name,
        when,
        accounts,
        model,
        reserve,
        on_unavailable,
        duration,
        until,
    })
}

fn read_for(table: &dyn TableLike, raw_name: &str) -> Result<Option<Duration>, Error> {
    At {
        key: &keys::PROFILE_FOR,
        account: Some(raw_name),
    }
    .parsed(table, parse_duration)
}

fn read_reservation(
    table: &dyn TableLike,
    raw_name: &str,
) -> Result<Option<ReservationConfig>, Error> {
    let Some(item) = table.get("reserve") else {
        return Ok(None);
    };
    let shown = KeyPath::of("profiles.*.reserve", Some(raw_name));
    let sub = as_table(item, &shown)?;
    known(sub, "profiles.*.reserve", Some(raw_name))?;

    let acc_at = At {
        key: &keys::PROFILE_RESERVE_ACCOUNT,
        account: Some(raw_name),
    };
    let Some(acc_item) = acc_at.item(sub) else {
        return Err(Error::RuleInvalid {
            key: shown,
            detail: "`reserve` must name an `account`",
        });
    };
    let raw_acc = acc_item.as_str().ok_or_else(|| acc_at.wrong(acc_item))?;
    let account = AccountName::on_file(raw_acc).map_err(|rule| acc_at.refused(rule))?;
    if account.as_str() != raw_acc {
        return Err(Error::SpacedName {
            key: acc_at.shown(),
        });
    }
    let models = pattern_list(
        sub,
        At {
            key: &keys::PROFILE_RESERVE_MODELS,
            account: Some(raw_name),
        },
    )?
    .unwrap_or_default();
    let others = At {
        key: &keys::PROFILE_RESERVE_OTHERS,
        account: Some(raw_name),
    }
    .word(sub, &RESERVE_OTHERS_WORDS)?
    .unwrap_or(ReserveOthers::Never);
    let permanent = At {
        key: &keys::PROFILE_RESERVE_PERMANENT,
        account: Some(raw_name),
    }
    .flag(sub)?
    .unwrap_or(false);

    Ok(Some(ReservationConfig {
        account,
        models,
        others,
        permanent,
    }))
}

fn check_profile_overlap(
    existing: &[ProfileConfig],
    candidate: &ProfileConfig,
) -> Result<(), Error> {
    for prev in existing {
        // Two profile reservations on the same account with overlapping models.
        if let (Some(prev_res), Some(cand_res)) = (&prev.reserve, &candidate.reserve)
            && prev_res.account == cand_res.account
            && static_reservation_overlap(prev.reservation_models(), candidate.reservation_models())
        {
            return Err(Error::RuleInvalid {
                key: KeyPath::of("profiles.*.reserve", Some(candidate.name.as_str())),
                detail: "overlapping reservation with another profile on the same account",
            });
        }
        // Candidate hard-pin overlapping an earlier profile's reservation.
        if let (Some(prev_res), Some(AccountChoiceConfig::Only(accounts))) =
            (&prev.reserve, &candidate.accounts)
            && accounts.contains(&prev_res.account)
            && static_reservation_overlap(prev.reservation_models(), &candidate.when.models)
        {
            return Err(Error::RuleInvalid {
                key: KeyPath::of("profiles.*.accounts.only", Some(candidate.name.as_str())),
                detail: "hard pin overlaps another profile's reservation on the same account",
            });
        }
        // Candidate reservation overlapping an earlier profile's hard-pin.
        if let (Some(AccountChoiceConfig::Only(accounts)), Some(cand_res)) =
            (&prev.accounts, &candidate.reserve)
            && accounts.contains(&cand_res.account)
            && static_reservation_overlap(&prev.when.models, candidate.reservation_models())
        {
            return Err(Error::RuleInvalid {
                key: KeyPath::of("profiles.*.reserve", Some(candidate.name.as_str())),
                detail: "reservation overlaps another profile's hard pin on the same account",
            });
        }
    }
    Ok(())
}

/// Parses `[[rules]]` array of standing rule tables.
pub(super) fn standing_rules(item: Option<&Item>) -> Result<Vec<StandingRuleConfig>, Error> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    let tables = tables_from_array(item, "rules", "an array of tables (`[[rules]]`)")?;
    let mut out = Vec::with_capacity(tables.len());
    for (index, table) in tables.into_iter().enumerate() {
        let rule = read_standing_rule(table, index)?;
        check_unique_name(&out, &rule.name)?;
        out.push(rule);
    }
    Ok(out)
}

fn check_unique_name(existing: &[StandingRuleConfig], name: &RuleName) -> Result<(), Error> {
    if existing.iter().any(|r| r.name == *name) {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::RULE_NAME.path, None),
            detail: "duplicate standing rule name",
        });
    }
    Ok(())
}

fn read_standing_rule(table: &dyn TableLike, index: usize) -> Result<StandingRuleConfig, Error> {
    // Give a dedicated clear error when a standing rule tries to reserve.
    if table.contains_key("reserve") {
        return Err(Error::RuleInvalid {
            key: KeyPath::of("rules.reserve", None),
            detail: "standing rules cannot hold reservations; move `reserve` into `[profiles.<name>]`",
        });
    }
    known(table, "rules", None)?;

    let name = read_rule_name(table, index)?;
    let when = read_when(
        table,
        "rules.when",
        None,
        &keys::RULE_WHEN_PROVIDER,
        &keys::RULE_WHEN_MODELS,
    )?;
    let accounts = read_account_choice(
        table,
        "rules.accounts",
        None,
        &keys::RULE_ACCOUNTS_PREFER,
        &keys::RULE_ACCOUNTS_ONLY,
    )?;
    let model = read_model_choice(
        table,
        "rules.model",
        None,
        &keys::RULE_MODEL_ONLY,
        &keys::RULE_MODEL_NEVER,
    )?;
    let bucket = At::key(&keys::RULE_BUCKET).word(table, &BUCKET_WORDS)?;
    let on_unavailable = At::key(&keys::RULE_ON_UNAVAILABLE).word(table, &ON_UNAVAILABLE_WORDS)?;
    let color = At::key(&keys::RULE_COLOR).word(table, &COLOR_WORDS)?;

    validate_standing_rule(
        &when,
        accounts.as_ref(),
        model.as_ref(),
        bucket,
        on_unavailable,
    )?;

    Ok(StandingRuleConfig {
        name,
        when,
        accounts,
        model,
        bucket,
        on_unavailable,
        color,
    })
}

fn read_rule_name(table: &dyn TableLike, index: usize) -> Result<RuleName, Error> {
    let at = At::key(&keys::RULE_NAME);
    if let Some(item) = at.item(table) {
        let raw = item.as_str().ok_or_else(|| at.wrong(item))?;
        return RuleName::new(raw).map_err(|rule| at.refused(rule));
    }
    let fallback = format!("route-{}", index + 1);
    RuleName::new(&fallback).map_err(|rule| at.refused(rule))
}

fn validate_standing_rule(
    when: &WhenConfig,
    accounts: Option<&AccountChoiceConfig>,
    model: Option<&ModelChoice>,
    bucket: Option<tug_domain::Bucket>,
    on_unavailable: Option<OnUnavailable>,
) -> Result<(), Error> {
    if accounts.is_none() && model.is_none() && bucket.is_none() {
        return Err(Error::RuleInvalid {
            key: KeyPath::of("rules", None),
            detail: "a standing rule must set `accounts`, `model`, or `bucket`",
        });
    }
    if matches!(model, Some(ModelChoice::Only(_))) && when.provider.is_none() {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::RULE_MODEL_ONLY.path, None),
            detail: "a standing rule with `model.only` must set `when.provider`",
        });
    }
    if accounts.is_some_and(AccountChoiceConfig::is_only)
        && on_unavailable == Some(OnUnavailable::Pool)
    {
        return Err(Error::RuleInvalid {
            key: KeyPath::of(keys::RULE_ON_UNAVAILABLE.path, None),
            detail: "`on_unavailable = \"pool\"` is not allowed with `accounts.only`",
        });
    }
    Ok(())
}

fn read_when(
    parent: &dyn TableLike,
    section: &str,
    name: Option<&str>,
    provider_key: &'static Key,
    models_key: &'static Key,
) -> Result<WhenConfig, Error> {
    let Some(item) = parent.get("when") else {
        return Ok(WhenConfig::default());
    };
    let table = as_table(item, &KeyPath::of(section, name))?;
    known(table, section, name)?;
    let provider = At {
        key: provider_key,
        account: name,
    }
    .word(table, &PROVIDER_WORDS)?;
    let models = pattern_list(
        table,
        At {
            key: models_key,
            account: name,
        },
    )?
    .unwrap_or_default();
    Ok(WhenConfig { provider, models })
}

struct ChoicePairSpec {
    field: &'static str,
    section: &'static str,
    first_key: &'static Key,
    second_key: &'static Key,
    both_err: &'static str,
    first_empty_err: &'static str,
    second_empty_err: &'static str,
}

enum ExclusivePair<T> {
    First(Vec<T>),
    Second(Vec<T>),
}

fn read_exclusive_pair<T>(
    parent: &dyn TableLike,
    name: Option<&str>,
    spec: ChoicePairSpec,
    read_list: impl Fn(&dyn TableLike, At) -> Result<Option<Vec<T>>, Error>,
) -> Result<Option<ExclusivePair<T>>, Error> {
    let Some(item) = parent.get(spec.field) else {
        return Ok(None);
    };
    let shown = KeyPath::of(spec.section, name);
    let table = as_table(item, &shown)?;
    known(table, spec.section, name)?;
    let first = read_list(
        table,
        At {
            key: spec.first_key,
            account: name,
        },
    )?;
    let second = read_list(
        table,
        At {
            key: spec.second_key,
            account: name,
        },
    )?;
    match (first, second) {
        (Some(_), Some(_)) => Err(Error::RuleInvalid {
            key: shown,
            detail: spec.both_err,
        }),
        (Some(list), None) if list.is_empty() => Err(Error::RuleInvalid {
            key: KeyPath::of(spec.first_key.path, name),
            detail: spec.first_empty_err,
        }),
        (None, Some(list)) if list.is_empty() => Err(Error::RuleInvalid {
            key: KeyPath::of(spec.second_key.path, name),
            detail: spec.second_empty_err,
        }),
        (Some(list), None) => Ok(Some(ExclusivePair::First(list))),
        (None, Some(list)) => Ok(Some(ExclusivePair::Second(list))),
        (None, None) => Ok(None),
    }
}

fn read_account_choice(
    parent: &dyn TableLike,
    section: &'static str,
    name: Option<&str>,
    prefer_key: &'static Key,
    only_key: &'static Key,
) -> Result<Option<AccountChoiceConfig>, Error> {
    let spec = ChoicePairSpec {
        field: "accounts",
        section,
        first_key: prefer_key,
        second_key: only_key,
        both_err: "`accounts` may set `prefer` or `only`, not both",
        first_empty_err: "`accounts.prefer` must name at least one account",
        second_empty_err: "`accounts.only` must name at least one account",
    };
    Ok(
        read_exclusive_pair(parent, name, spec, account_list)?.map(|pair| match pair {
            ExclusivePair::First(list) => AccountChoiceConfig::Prefer(list),
            ExclusivePair::Second(list) => AccountChoiceConfig::Only(list),
        }),
    )
}

fn read_model_choice(
    parent: &dyn TableLike,
    section: &'static str,
    name: Option<&str>,
    only_key: &'static Key,
    never_key: &'static Key,
) -> Result<Option<ModelChoice>, Error> {
    let spec = ChoicePairSpec {
        field: "model",
        section,
        first_key: only_key,
        second_key: never_key,
        both_err: "`model` may set `only` or `never`, not both",
        first_empty_err: "`model.only` must name at least one pattern",
        second_empty_err: "`model.never` must name at least one pattern",
    };
    Ok(
        read_exclusive_pair(parent, name, spec, pattern_list)?.map(|pair| match pair {
            ExclusivePair::First(list) => ModelChoice::Only(list),
            ExclusivePair::Second(list) => ModelChoice::Never(list),
        }),
    )
}

#[cfg(test)]
mod tests {
    use tug_domain::{
        Bucket, ModelChoice, ModelPattern, OnUnavailable, ProfileName, ReserveOthers,
    };

    use crate::{AccountChoiceConfig, Config, Error, RouteColor};

    const SKETCH: &str = r#"
[pool]
switch_threshold = 0.99
hold_seconds = 3600
prefer_soonest_weekly_reset = true
reservation_idle_seconds = 3600
rule_idle_days = 14
decision_retention_days = 30
usage_retention_days = 120

[accounts.work]
priority = 1
models = ["claude-fable-5"]

[profiles.main]
accounts = { prefer = ["work"] }
reserve = { account = "work", models = ["*fable*"], permanent = true, others = "never" }

[profiles.bulk]
accounts = { only = ["spare", "alt"] }
model = { never = ["*fable*"] }
on_unavailable = "wait"
for = "2h"

[[rules]]
name = "Fable runs on two accounts only"
when = { models = ["*fable*"] }
accounts = { only = ["work", "alt"] }
bucket = "unified7d_fable"
color = "cyan"
"#;

    #[test]
    fn plan_sketch_parses_retention_standing_rules_and_deprecations() {
        let cfg: Config = SKETCH.parse().unwrap();
        assert_eq!(
            (
                cfg.pool().reservation_idle().as_secs(),
                cfg.pool().rule_idle().as_secs(),
                cfg.decision_retention_days(),
                cfg.usage_retention_days(),
            ),
            (3600, 14 * 86_400, 30, 120)
        );
        assert_eq!(
            (
                cfg.rules().len(),
                cfg.rules()[0].bucket,
                cfg.rules()[0].color
            ),
            (1, Some(Bucket::Fable), Some(RouteColor::Cyan))
        );
        let notices = cfg.deprecations();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("accounts.work.models") && notices[0].contains("[[rules]]"));
    }

    #[test]
    fn plan_sketch_parses_profiles_and_reservations() {
        let cfg: Config = SKETCH.parse().unwrap();
        assert_eq!(cfg.profiles().len(), 2);
        let main = cfg.profile(&ProfileName::new("main").unwrap()).unwrap();
        let res = main.reserve.as_ref().unwrap();
        assert_eq!(
            (res.permanent, res.others, main.duration),
            (true, ReserveOthers::Never, None)
        );

        let bulk = cfg.profile(&ProfileName::new("bulk").unwrap()).unwrap();
        assert!(matches!(bulk.accounts, Some(AccountChoiceConfig::Only(_))));
        assert!(matches!(bulk.model, Some(ModelChoice::Never(_))));
        assert_eq!(
            (bulk.on_unavailable, bulk.duration.map(|d| d.as_secs())),
            (Some(OnUnavailable::Wait), Some(7200))
        );
    }

    #[test]
    fn validation_refuses_illegal_rule_and_profile_combinations() {
        let cases = [
            // Reserve in standing rule.
            "[[rules]]\nname = \"bad\"\nreserve = { account = \"work\" }\n",
            // Standing model.only without when.provider.
            "[[rules]]\nname = \"bad\"\nmodel = { only = [\"*opus*\"] }\n",
            // on_unavailable = pool with accounts.only (standing and profile).
            "[[rules]]\nname = \"bad\"\naccounts = { only = [\"work\"] }\non_unavailable = \"pool\"\n",
            "[profiles.p]\naccounts = { only = [\"work\"] }\non_unavailable = \"pool\"\n",
            // Both prefer and only.
            "[profiles.p]\naccounts = { prefer = [\"a\"], only = [\"b\"] }\n",
            // Both model.only and model.never.
            "[profiles.p]\nmodel = { only = [\"*a*\"], never = [\"*b*\"] }\n",
            // Overlapping profile reservations on same account.
            "[profiles.a]\nreserve = { account = \"work\", models = [\"*fable*\"] }\n[profiles.b]\nreserve = { account = \"work\" }\n",
            // Duplicate standing rule names.
            "[[rules]]\nname = \"dup\"\naccounts = { only = [\"work\"] }\n[[rules]]\nname = \"dup\"\naccounts = { only = [\"alt\"] }\n",
            // Effect-less standing rule.
            "[[rules]]\nname = \"empty\"\nwhen = { models = [\"*fable*\"] }\n",
            // Empty account/model lists.
            "[[rules]]\nname = \"empty-only\"\naccounts = { only = [] }\n",
            "[[rules]]\nname = \"empty-pref\"\naccounts = { prefer = [] }\n",
            "[[rules]]\nname = \"empty-never\"\nmodel = { never = [] }\n",
            "[profiles.p]\nmodel = { only = [] }\n",
            // `for` combined with `until` or `permanent = true`.
            "[profiles.p]\naccounts = { only = [\"work\"] }\nfor = \"2h\"\nuntil = \"exit\"\n",
            "[profiles.p]\nreserve = { account = \"work\", permanent = true }\nfor = \"2h\"\n",
            // Cross-profile hard-pin vs exclusive reservation conflict.
            "[profiles.a]\nreserve = { account = \"work\", models = [\"*fable*\"], others = \"never\" }\n[profiles.b]\naccounts = { only = [\"work\"] }\n",
            // Literal-vs-glob overlapping reservations on same account.
            "[profiles.a]\nreserve = { account = \"work\", models = [\"*fable*\"] }\n[profiles.b]\nreserve = { account = \"work\", models = [\"claude-fable-4-5\"] }\n",
        ];
        for text in cases {
            let err = text.parse::<Config>().unwrap_err();
            assert!(
                matches!(err, Error::RuleInvalid { .. }),
                "{text}: expected RuleInvalid, got {err:?}"
            );
        }

        // Disjoint model reservations across two profiles on the same account ARE allowed.
        let disjoint = "\
[profiles.a]
reserve = { account = \"work\", models = [\"*fable*\"] }
[profiles.b]
reserve = { account = \"work\", models = [\"*opus*\"] }
";
        let cfg: Config = disjoint.parse().unwrap();
        assert_eq!(
            cfg.profiles()[0].reservation_models(),
            &[ModelPattern::new("*fable*").unwrap()]
        );
        assert_eq!(
            cfg.profiles()[1].reservation_models(),
            &[ModelPattern::new("*opus*").unwrap()]
        );
    }
}
