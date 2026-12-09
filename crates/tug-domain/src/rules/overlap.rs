//! Overlap and invariant validation for rules and reservations.

use crate::error::Error;
use crate::id::{AccountId, ModelId, ProfileName, RuleId};
use crate::model::Provider;
use crate::pool::Pool;
use crate::rules::{
    AccountChoice, ModelChoice, ModelPattern, OnUnavailable, Rule, RuleEnd, RuleEndReason,
    RuleHolder, RuleScope, same_config_rule,
};
use crate::time::Time;

/// Validates a new or updated `rule` against `pool` at `now` before it is saved
/// or applied.
///
/// # Errors
///
/// - [`Error::UnknownAccount`] when any referenced account is missing.
/// - [`Error::AccountCordoned`] when a new pin or reservation names a cordoned
///   account.
/// - [`Error::IncompatibleRule`] for forbidden setting combinations (standing
///   reservation, `on_unavailable = pool` with `accounts = only`, empty account
///   list, cross-provider account, standing `model.only` without provider).
/// - [`Error::RuleOverlap`] when a reservation or hard pin overlaps an existing
///   reservation held by another holder on the same account.
pub(crate) fn check_new_rule(pool: &Pool, rule: &Rule, now: Time) -> Result<(), Error> {
    check_rule_shape(pool, rule)?;
    check_accounts_exist_and_uncordoned(pool, rule)?;
    check_reservation_overlaps(pool, rule, now)?;
    Ok(())
}

/// Validates rule shape and cross-field invariants independent of live claims.
pub(crate) fn check_rule_shape(pool: &Pool, rule: &Rule) -> Result<(), Error> {
    if !rule.has_effect() {
        return Err(Error::IncompatibleRule(
            "a rule must set accounts, model, reserve, or bucket",
        ));
    }
    if matches!(rule.scope, RuleScope::Standing(_)) && rule.reserve.is_some() {
        return Err(Error::IncompatibleRule("a standing rule cannot reserve"));
    }
    if rule.bucket.is_some() && !matches!(rule.scope, RuleScope::Standing(_)) {
        return Err(Error::IncompatibleRule(
            "a bucket override is valid on standing rules only",
        ));
    }
    if matches!(rule.scope, RuleScope::Standing(_))
        && matches!(rule.model, Some(ModelChoice::Only(_)))
        && rule.when.provider.is_none()
    {
        return Err(Error::IncompatibleRule(
            "a standing rule with model.only must name its provider in when",
        ));
    }
    if let Some(ModelChoice::Only(patterns) | ModelChoice::Never(patterns)) = &rule.model
        && patterns.is_empty()
    {
        return Err(Error::IncompatibleRule(
            "a model choice must name at least one pattern",
        ));
    }
    if rule.reserve.as_ref().is_some_and(|r| r.permanent) && matches!(rule.ends, RuleEnd::At(_)) {
        return Err(Error::IncompatibleRule(
            "a permanent reservation cannot carry a time limit",
        ));
    }
    if let Some(choice) = &rule.accounts {
        if choice.accounts().is_empty() {
            return Err(Error::IncompatibleRule(
                "an account choice must name at least one account",
            ));
        }
        if matches!(choice, AccountChoice::Only(_))
            && rule.on_unavailable == Some(OnUnavailable::Pool)
        {
            return Err(Error::IncompatibleRule(
                "on_unavailable = pool is allowed only with prefer or a reservation",
            ));
        }
    }
    check_provider_consistency(pool, rule)
}

/// Validates activating a dormant non-permanent profile reservation when a
/// launch starts on `profile`.
pub(crate) fn check_profile_activation(
    pool: &Pool,
    profile: &ProfileName,
    now: Time,
) -> Result<(), Error> {
    let Some(rule) = pool.rules.profile(profile) else {
        return Ok(());
    };
    if rule.reserve.is_none() || pool.rules.is_reservation_active(rule, now) {
        return Ok(());
    }
    check_accounts_exist_and_uncordoned(pool, rule)?;
    check_reservation_overlaps(pool, rule, now)
}

/// Ensures every account named by a rule belongs to `when.provider` (if set)
/// and to one single provider across the rule.
fn check_provider_consistency(pool: &Pool, rule: &Rule) -> Result<(), Error> {
    let mut expected: Option<Provider> = rule.when.provider;
    for id in referenced_accounts(rule) {
        let Some(account) = pool.account(id) else {
            return Err(Error::UnknownAccount(id));
        };
        match expected {
            Some(provider) if provider != account.provider => {
                return Err(Error::IncompatibleRule(
                    "a rule cannot mix accounts of different providers",
                ));
            }
            Some(_) => {}
            None => expected = Some(account.provider),
        }
    }
    Ok(())
}

/// Ensures every account referenced by a session or launch pin/reservation
/// exists and is not currently cordoned.
fn check_accounts_exist_and_uncordoned(pool: &Pool, rule: &Rule) -> Result<(), Error> {
    if matches!(rule.scope, RuleScope::Standing(_)) {
        return Ok(());
    }
    for id in referenced_accounts(rule) {
        let account = pool.account(id).ok_or(Error::UnknownAccount(id))?;
        if account.cordoned_at.is_some() {
            return Err(Error::AccountCordoned(id));
        }
    }
    Ok(())
}

/// Checks reservation and hard-pin overlaps against active reservations held by
/// other holders.
///
/// - Two reservations on one account cannot overlap (whatever their strength).
/// - A session or launch hard pin (`Only`) cannot overlap another holder's
///   reservation on the same account and models. A pin covering more models
///   than are free on that account is refused whole, naming the reserved models.
/// - A soft pin (`Prefer`) onto a reserved account is accepted.
/// - Standing rules never claim and never overlap.
fn check_reservation_overlaps(pool: &Pool, rule: &Rule, now: Time) -> Result<(), Error> {
    if matches!(rule.scope, RuleScope::Standing(_)) {
        return Ok(());
    }
    let my_holder = rule.holder();
    let known = pool.rules.known_models();

    // 1. If `rule` reserves an account, check against every other active
    //    reservation and every other holder's saved hard pin on that account.
    if let Some(res) = &rule.reserve {
        let my_models = rule.reservation_models();
        check_against_active_reservations(
            pool,
            res.account,
            my_models,
            my_holder.as_ref(),
            known,
            now,
        )?;
        check_against_hard_pins(pool, res.account, my_models, my_holder.as_ref(), known, now)?;
    }

    // 2. If `rule` carries a hard pin (`Only`), check each pinned account
    //    against every other holder's active reservation.
    if let Some(AccountChoice::Only(accounts)) = &rule.accounts {
        for &account in accounts {
            check_against_active_reservations(
                pool,
                account,
                &rule.when.models,
                my_holder.as_ref(),
                known,
                now,
            )?;
        }
    }
    Ok(())
}

fn check_against_active_reservations(
    pool: &Pool,
    account: AccountId,
    models: &[ModelPattern],
    my_holder: Option<&RuleHolder>,
    known: &[ModelId],
    now: Time,
) -> Result<(), Error> {
    for id in &pool.rules.reservations {
        let Some(existing) = pool.rules.get(id) else {
            continue;
        };
        if !pool.rules.is_reservation_active(existing, now) {
            continue;
        }
        let Some(res) = &existing.reserve else {
            continue;
        };
        if res.account != account {
            continue;
        }
        let existing_holder = existing.holder();
        if existing_holder.as_ref() == my_holder {
            continue;
        }
        let existing_models = existing.reservation_models();
        if model_lists_overlap(models, existing_models, known)
            && let Some(holder) = existing_holder
        {
            return Err(Error::RuleOverlap {
                account,
                holder,
                models: existing_models.to_vec(),
            });
        }
    }
    Ok(())
}

fn check_against_hard_pins(
    pool: &Pool,
    account: AccountId,
    models: &[ModelPattern],
    my_holder: Option<&RuleHolder>,
    known: &[ModelId],
    now: Time,
) -> Result<(), Error> {
    let saved = pool
        .rules
        .sessions
        .values()
        .flat_map(|list| list.iter())
        .chain(pool.rules.launches.values());
    for existing in saved {
        if existing.is_expired(now) {
            continue;
        }
        let Some(AccountChoice::Only(accounts)) = &existing.accounts else {
            continue;
        };
        if !accounts.contains(&account) {
            continue;
        }
        let existing_holder = existing.holder();
        if existing_holder.as_ref() == my_holder {
            continue;
        }
        if model_lists_overlap(models, &existing.when.models, known)
            && let Some(holder) = existing_holder
        {
            return Err(Error::RuleOverlap {
                account,
                holder,
                models: existing.when.models.clone(),
            });
        }
    }
    Ok(())
}

/// Finds saved session or launch hard pins and reservations preempted by active
/// profile reservations (config profiles take precedence over saved rules).
pub(crate) fn preempted_by_profiles(pool: &Pool, now: Time) -> Vec<(RuleId, RuleEndReason)> {
    let profile_res: Vec<(&Rule, AccountId)> = pool
        .rules
        .profiles()
        .filter(|rule| pool.rules.is_reservation_active(rule, now))
        .filter_map(|rule| rule.reserve.as_ref().map(|r| (rule, r.account)))
        .collect();
    preempted_against(pool, &profile_res, now)
}

/// Predicts which saved session or launch hard pins and reservations would be
/// preempted by `config_profiles` on a config reload, before mutating `pool`.
pub(crate) fn preempted_by_reload_profiles(
    pool: &Pool,
    config_profiles: &[Rule],
    now: Time,
) -> Vec<(RuleId, RuleEndReason)> {
    let profile_res: Vec<(&Rule, AccountId)> = config_profiles
        .iter()
        .filter(|rule| profile_reservation_active_after_reload(pool, rule, now))
        .filter_map(|rule| rule.reserve.as_ref().map(|r| (rule, r.account)))
        .collect();
    preempted_against(pool, &profile_res, now)
}

fn profile_reservation_active_after_reload(pool: &Pool, rule: &Rule, now: Time) -> bool {
    let Some(res) = &rule.reserve else {
        return false;
    };
    if rule.is_expired(now) {
        return false;
    }
    if res.permanent {
        return true;
    }
    let RuleScope::Profile(name) = &rule.scope else {
        return false;
    };
    let has_launch = pool
        .rules
        .profile_launches
        .get(name)
        .is_some_and(|launches| !launches.is_empty());
    if !has_launch {
        return false;
    }
    let unchanged = pool
        .rules
        .profile(name)
        .is_some_and(|prev| same_config_rule(prev, rule));
    !(unchanged && pool.rules.profile_idle_released.contains(name))
}

fn preempted_against(
    pool: &Pool,
    profile_res: &[(&Rule, AccountId)],
    now: Time,
) -> Vec<(RuleId, RuleEndReason)> {
    let known = pool.rules.known_models();
    let mut preempted = Vec::new();
    if profile_res.is_empty() {
        return preempted;
    }
    let saved = pool
        .rules
        .sessions
        .values()
        .flat_map(|list| list.iter())
        .chain(pool.rules.launches.values());
    for rule in saved {
        if rule.is_expired(now) {
            continue;
        }
        let pin_clashes = matches!(&rule.accounts, Some(AccountChoice::Only(_)))
            && rule.accounts.as_ref().is_some_and(|choice| {
                profile_res.iter().any(|(prof, account)| {
                    choice.accounts().contains(account)
                        && model_lists_overlap(&rule.when.models, prof.reservation_models(), known)
                })
            });
        let res_clashes = rule.reserve.as_ref().is_some_and(|res| {
            profile_res.iter().any(|(prof, account)| {
                res.account == *account
                    && model_lists_overlap(
                        rule.reservation_models(),
                        prof.reservation_models(),
                        known,
                    )
            })
        });
        if pin_clashes || res_clashes {
            preempted.push((rule.id.clone(), RuleEndReason::PreemptedByConfig));
        }
    }
    preempted
}

/// Returns whether two model-pattern lists overlap:
/// - An empty list (or a `*`-only wildcard) covers every model and overlaps all.
/// - Two lists overlap if they share an identical pattern (ASCII ci), if a
///   literal pattern in one list matches a glob in the other, or if any model
///   in `known` matches a pattern in both lists.
pub(crate) fn model_lists_overlap(
    a: &[ModelPattern],
    b: &[ModelPattern],
    known: &[ModelId],
) -> bool {
    if covers_all(a) || covers_all(b) {
        return true;
    }
    for pa in a {
        for pb in b {
            if pa.as_str().eq_ignore_ascii_case(pb.as_str()) {
                return true;
            }
            if (!pa.as_str().contains('*') && pb.matches(pa.as_str()))
                || (!pb.as_str().contains('*') && pa.matches(pb.as_str()))
            {
                return true;
            }
        }
    }
    known.iter().any(|model| {
        let s = model.as_str();
        a.iter().any(|pa| pa.matches(s)) && b.iter().any(|pb| pb.matches(s))
    })
}

fn covers_all(list: &[ModelPattern]) -> bool {
    list.is_empty() || list.iter().any(ModelPattern::matches_all)
}

fn referenced_accounts(rule: &Rule) -> Vec<AccountId> {
    let mut ids = Vec::new();
    if let Some(choice) = &rule.accounts {
        ids.extend_from_slice(choice.accounts());
    }
    if let Some(res) = &rule.reserve
        && !ids.contains(&res.account)
    {
        ids.push(res.account);
    }
    ids
}
