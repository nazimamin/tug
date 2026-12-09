//! Two-tier extra-usage fallback (`allow_extra_usage` and `prefer_extra_usage`),
//! episode tracking, sweep, and cursor unstranding.

use crate::account::Account;
use crate::cap::cap_bars;
use crate::changes::{Changes, Event, MoveWhy, Record};
use crate::decide::rank::{Scope, pick_best};
use crate::id::AccountId;
use crate::model::{Bucket, CursorKey, Model, Provider};
use crate::pool::{Current, Pool};
use crate::quota::{Verdict, max_use_for};
use crate::reason::{Reason, reason, reason_with_constraints};
use crate::rules::ActiveConstraints;
use crate::rules::resolve::{standing_bucket_override, standing_route_allows};
use crate::settings::AdvisorEligibility;
use crate::time::Time;

/// Which tier of fallback capacity an account past its switch threshold holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackTier {
    /// Included subscription quota remaining between switch threshold and `1.0`.
    Free,
    /// Paid overage (`allow_extra_usage = true` and `spend.enabled != false`).
    Paid,
}

/// Active fallback episode on one account inside one model-level scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FallbackEpisode {
    pub(crate) account: AccountId,
    pub(crate) tier: FallbackTier,
    pub(crate) hop_only: bool,
    pub(crate) model: Option<Model>,
    pub(crate) preferred: bool,
    pub(crate) used_minor_at: i64,
    pub(crate) advisors: Vec<(CursorKey, Option<Model>)>,
}

/// Pure fallback pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FallbackPick {
    pub(crate) account: AccountId,
    pub(crate) tier: FallbackTier,
    pub(crate) preferred: bool,
}

/// Whether any account in `pool` opts into extra-usage fallback.
#[must_use]
pub(crate) fn any_allows_extra_usage(pool: &Pool) -> bool {
    pool.accounts.iter().any(|a| a.allow_extra_usage)
}

/// Whether any account in `pool` prefers extra-usage over metered capacity.
#[must_use]
pub(crate) fn any_prefers_extra_usage(pool: &Pool) -> bool {
    pool.accounts.iter().any(|a| a.prefer_extra_usage)
}

/// Whether `account` can serve past its normal switch threshold, and whether
/// that headroom is free included quota or paid overage.
#[must_use]
pub fn fallback_tier(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> Option<FallbackTier> {
    fallback_tier_with_constraints(pool, account, model, advisor, None, now)
}

/// Like [`fallback_tier`], evaluated under settled request constraints.
pub(crate) fn fallback_tier_with_constraints(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    constraints: Option<&ActiveConstraints>,
    now: Time,
) -> Option<FallbackTier> {
    if !account.is_subscription() || account.cordoned_at.is_some() || !any_allows_extra_usage(pool)
    {
        return None;
    }
    if let Some(c) = constraints
        && (!c.survives_rule_filters(account.id) || c.is_last_resort(account.id))
    {
        return None;
    }
    let why = match constraints {
        Some(c) => reason_with_constraints(pool, account, model, None, c, now),
        None => reason(pool, account, model, None, now),
    };
    if !matches!(why, Some(Reason::Quota | Reason::UpstreamRejected)) {
        return None;
    }
    if !route_allows_fallback(pool, account, model, advisor, constraints, now) {
        return None;
    }
    let bucket_override = constraints
        .and_then(|c| c.bucket_override)
        .or_else(|| standing_bucket_override(pool, account.provider, model, now));
    if cap_bars(
        pool,
        account,
        model,
        advisor,
        bucket_override,
        false,
        false,
        now,
    ) {
        return None;
    }
    let rejected = account
        .quota
        .verdict
        .is_some_and(|v| v.value == Verdict::Rejected);
    if max_use_for(&account.quota, model, bucket_override) < 1.0 && !rejected {
        return Some(FallbackTier::Free);
    }
    if !account.allow_extra_usage
        || account
            .quota
            .spend
            .as_ref()
            .is_some_and(|spend| !spend.enabled)
    {
        return None;
    }
    Some(FallbackTier::Paid)
}

fn route_allows_fallback(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    constraints: Option<&ActiveConstraints>,
    now: Time,
) -> bool {
    if !account.allows_model(model) {
        return false;
    }
    let model_ok = match constraints {
        Some(c) => c.allows_account(account.id),
        None => standing_route_allows(pool, account.id, account.provider, model, now),
    };
    if !model_ok {
        return false;
    }
    if advisor.is_some()
        && pool.settings.advisor() != AdvisorEligibility::Prefer
        && (!account.allows_model(advisor)
            || !standing_route_allows(pool, account.id, account.provider, advisor, now))
    {
        return false;
    }
    true
}

/// Returns whether `account_id` is currently billing on paid extra usage.
///
/// This check is read-only. Call [`sweep_fallback`] first when freshness
/// matters, such as before building status snapshots.
#[must_use]
pub fn on_extra_usage(pool: &Pool, account_id: AccountId) -> bool {
    let Some(account) = pool.account(account_id) else {
        return false;
    };
    let standing = pool.standing(account.provider);
    let current_spend = account
        .quota
        .spend
        .as_ref()
        .and_then(|s| s.used_minor)
        .unwrap_or(0);
    standing.episodes.iter().any(|(_, episodes)| {
        episodes.iter().any(|e| {
            if e.account != account_id || e.tier != FallbackTier::Paid {
                return false;
            }
            max_use_for(&account.quota, e.model.as_ref(), None) >= 1.0
                || current_spend > e.used_minor_at
        })
    })
}

/// Picks the best fallback candidate for `scope`: `Free` tier strictly before
/// `Paid` tier, ranked within each tier by `(priority, max_use_for)`, config
/// order breaking ties.
///
/// Gated on the provider's fleet: returns `None` if ANY account of the
/// provider can still serve `model` normally (ignoring `extra` exclusions so a
/// per-minute 429 hop does not jump onto fallback).
pub(crate) fn pick_fallback(
    scope: &Scope<'_>,
    extra_excluded: &[AccountId],
    model: Option<&Model>,
    advisor: Option<&Model>,
) -> Option<FallbackPick> {
    if !any_allows_extra_usage(scope.pool) {
        return None;
    }
    let any_normal = scope.accounts().any(|a| {
        scope.constraints.survives_rule_filters(a.id)
            && !scope.constraints.is_last_resort(a.id)
            && scope.reason(a, model, None).is_none()
    });
    if any_normal {
        return None;
    }
    let bucket_override = scope.constraints.bucket_override;
    let candidates = scope.accounts().filter_map(|account| {
        if scope.excluded(account) || extra_excluded.contains(&account.id) {
            return None;
        }
        fallback_tier_with_constraints(
            scope.pool,
            account,
            model,
            advisor,
            Some(scope.constraints),
            scope.now,
        )
        .map(|tier| (account, tier))
    });
    let (account, tier) = best_by_tier(candidates, model, bucket_override)?;
    let preferred = preferred_fallback_candidates(
        scope.pool,
        scope.request.provider,
        model,
        advisor,
        scope.now,
    );
    Some(FallbackPick {
        account: account.id,
        tier,
        preferred: preferred.contains(&account.id),
    })
}

/// Selects the best fallback candidate: `Free` tier strictly before `Paid`,
/// ranked within each tier by `(priority, max_use_for)`, config order breaking
/// ties.
fn best_by_tier<'a>(
    candidates: impl IntoIterator<Item = (&'a Account, FallbackTier)>,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<(&'a Account, FallbackTier)> {
    let mut best: Option<(&Account, FallbackTier, (u8, i32, f64))> = None;
    for (account, tier) in candidates {
        let key = (
            u8::from(tier == FallbackTier::Paid),
            account.priority,
            max_use_for(&account.quota, model, bucket_override),
        );
        if best.is_none_or(|(_, _, best_key)| key < best_key) {
            best = Some((account, tier, key));
        }
    }
    best.map(|(account, tier, _)| (account, tier))
}

fn filter_preferred_fallback<'a>(
    reachable: &[&'a Account],
    is_normal: impl Fn(&Account) -> bool,
    tier_of: impl Fn(&Account) -> Option<FallbackTier>,
) -> Vec<(&'a Account, FallbackTier)> {
    let normal: Vec<&Account> = reachable.iter().copied().filter(|a| is_normal(a)).collect();
    if normal.is_empty() || normal.iter().any(|a| a.is_subscription()) {
        return Vec::new();
    }
    let permitted: Vec<(&Account, FallbackTier)> = reachable
        .iter()
        .copied()
        .filter_map(|a| {
            (a.allow_extra_usage && a.prefer_extra_usage)
                .then(|| tier_of(a).map(|t| (a, t)))
                .flatten()
        })
        .collect();
    if permitted.is_empty() {
        return Vec::new();
    }
    let free: Vec<(&Account, FallbackTier)> = reachable
        .iter()
        .copied()
        .filter_map(|a| {
            (a.is_subscription() && tier_of(a) == Some(FallbackTier::Free))
                .then_some((a, FallbackTier::Free))
        })
        .collect();
    let pool_candidates = if !free.is_empty() {
        free.into_iter()
            .filter(|(a, _)| a.prefer_extra_usage)
            .collect()
    } else {
        permitted
    };
    let best_priority = normal.iter().map(|a| a.priority).min().unwrap_or(i32::MAX);
    pool_candidates
        .into_iter()
        .filter(|(a, _)| a.priority <= best_priority)
        .collect()
}

/// Subscriptions `prefer_extra_usage` may spend on for `(provider, model,
/// advisor)`.
pub(crate) fn preferred_fallback_candidates(
    pool: &Pool,
    provider: Provider,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> Vec<AccountId> {
    if !any_prefers_extra_usage(pool) {
        return Vec::new();
    }
    let reachable: Vec<&Account> = pool
        .accounts
        .iter()
        .filter(|a| a.provider == provider)
        .collect();
    filter_preferred_fallback(
        &reachable,
        |a| reason(pool, a, model, advisor, now).is_none(),
        |a| fallback_tier(pool, a, model, advisor, now),
    )
    .into_iter()
    .map(|(a, _)| a.id)
    .collect()
}

fn manual_chosen_account<'a>(scope: &Scope<'a>, reachable: &[&'a Account]) -> Option<&'a Account> {
    match scope.pool.standing(scope.request.provider).current {
        Current::Chosen(id) => reachable.iter().copied().find(|a| a.id == id),
        Current::None | Current::Auto(_) => None,
    }
}

fn manual_chosen_serves_normally(
    scope: &Scope<'_>,
    chosen: Option<&Account>,
    model: Option<&Model>,
    advisor: Option<&Model>,
) -> bool {
    chosen.is_some_and(|c| {
        scope.reason(c, model, advisor).is_none()
            && !(scope.pool.settings.distribute().is_on() && scope.outranked(c, model, advisor))
    })
}

/// Picks a `prefer_extra_usage` subscription ahead of available API-key
/// accounts.
///
/// Returns `None` when a subscription can serve normally, when nothing can
/// serve normally (regular `pick_fallback` handles fleet exhaustion), when a
/// manual choice overrides, or when an available API key has a strictly lower
/// priority number.
pub(crate) fn preferred_fallback_pick(
    scope: &Scope<'_>,
    extra_excluded: &[AccountId],
    model: Option<&Model>,
    advisor: Option<&Model>,
) -> Option<FallbackPick> {
    if !any_prefers_extra_usage(scope.pool) {
        return None;
    }
    let reachable: Vec<&Account> = scope
        .accounts()
        .filter(|a| {
            !scope.excluded(a)
                && !extra_excluded.contains(&a.id)
                && !scope.constraints.is_last_resort(a.id)
        })
        .collect();
    // Manual switch selection check.
    let manual_chosen = manual_chosen_account(scope, &reachable);
    if manual_chosen_serves_normally(scope, manual_chosen, model, advisor) {
        return None;
    }
    let eligible = filter_preferred_fallback(
        &reachable,
        |a| scope.reason(a, model, advisor).is_none(),
        |a| {
            fallback_tier_with_constraints(
                scope.pool,
                a,
                model,
                advisor,
                Some(scope.constraints),
                scope.now,
            )
        },
    );
    if eligible.is_empty() {
        return None;
    }
    // Manual switch onto an eligible preferred fallback account keeps traffic
    // on it.
    if let Some(chosen) = manual_chosen
        && let Some(&(_, tier)) = eligible.iter().find(|(a, _)| a.id == chosen.id)
    {
        return Some(FallbackPick {
            account: chosen.id,
            tier,
            preferred: true,
        });
    }
    let (account, tier) = best_by_tier(eligible, model, scope.constraints.bucket_override)?;
    Some(FallbackPick {
        account: account.id,
        tier,
        preferred: true,
    })
}

/// Records an active fallback episode. Returns `true` when a selection should
/// start a storm ramp on `pick.account`.
pub(crate) fn note_fallback(
    pool: &mut Pool,
    provider: Provider,
    pick: FallbackPick,
    model: Option<&Model>,
    advisor: Option<&Model>,
    hop_only: bool,
    changes: &mut Changes,
) -> bool {
    let scope = CursorKey::of(model, None);
    let advisor_key = CursorKey::of(model, advisor.filter(|_| pick.preferred));
    let used_minor = pool
        .account(pick.account)
        .and_then(|a| a.quota.spend.as_ref())
        .and_then(|s| s.used_minor)
        .unwrap_or(0);
    let preferred_accounts: Vec<AccountId> = pool
        .accounts
        .iter()
        .filter(|a| a.allow_extra_usage && a.prefer_extra_usage)
        .map(|a| a.id)
        .collect();

    let standing = &mut pool.standings[provider.index()];
    let list = match standing.episodes.iter().position(|(k, _)| *k == scope) {
        Some(pos) => &mut standing.episodes[pos].1,
        None => {
            standing.episodes.push((scope, Vec::new()));
            let Some((_, list)) = standing.episodes.last_mut() else {
                return false;
            };
            list
        }
    };
    list.retain(|e| {
        e.account == pick.account || (e.preferred && preferred_accounts.contains(&e.account))
    });
    let prev = list.iter_mut().find(|e| e.account == pick.account);
    let (moved, start_ramp) = match prev {
        Some(existing) => {
            existing.preferred = pick.preferred;
            if !existing.advisors.iter().any(|(k, _)| *k == advisor_key) {
                existing
                    .advisors
                    .push((advisor_key, advisor.filter(|_| pick.preferred).cloned()));
            }
            let tier_changed = existing.tier != pick.tier;
            if !tier_changed && (hop_only || !existing.hop_only) {
                return false;
            }
            existing.tier = pick.tier;
            existing.hop_only = hop_only;
            if tier_changed {
                existing.used_minor_at = used_minor;
            }
            (tier_changed, !hop_only)
        }
        None => {
            list.push(FallbackEpisode {
                account: pick.account,
                tier: pick.tier,
                hop_only,
                model: model.cloned(),
                preferred: pick.preferred,
                used_minor_at: used_minor,
                advisors: vec![(advisor_key, advisor.filter(|_| pick.preferred).cloned())],
            });
            (true, !hop_only)
        }
    };
    if moved {
        changes.events.push(Event::ExtraUsageEntered {
            account: pick.account,
            tier: pick.tier,
            hop: hop_only,
            model: model.map(|m| m.id().clone()),
        });
    }
    start_ramp
}

/// Ends episodes in `scope` when normal capacity serves `scope` again, or
/// quietly when nothing can serve with no exclusions.
pub(crate) fn end_scope_if_recovered(
    pool: &mut Pool,
    provider: Provider,
    model: Option<&Model>,
    served: Option<AccountId>,
    had_exclusions: bool,
    now: Time,
    changes: &mut Changes,
) {
    if !any_allows_extra_usage(pool) && pool.standings[provider.index()].episodes.is_empty() {
        return;
    }
    let scope = CursorKey::of(model, None);
    let served_normal = served.is_some_and(|id| {
        pool.account(id)
            .is_some_and(|a| reason(pool, a, model, None, now).is_none())
    });
    let should_end = (served.is_none() && !had_exclusions) || served_normal;
    if should_end {
        let accounts: Vec<AccountId> = pool.standings[provider.index()]
            .episodes
            .iter()
            .find(|(k, _)| *k == scope)
            .map(|(_, eps)| {
                eps.iter()
                    .filter(|e| {
                        !(served_normal
                            && e.preferred
                            && pool
                                .account(e.account)
                                .is_some_and(|a| reason(pool, a, model, None, now).is_some()))
                    })
                    .map(|e| e.account)
                    .collect()
            })
            .unwrap_or_default();
        for account in accounts {
            end_episode(pool, provider, scope, account, served_normal, now, changes);
        }
    }
    sweep_fallback(pool, now, changes);
    unstrand_cursor(pool, provider, now, changes);
}

/// Sweeps every provider's active fallback episodes, ending any whose scope has
/// normal capacity again or whose account left the pool.
pub fn sweep_fallback(pool: &mut Pool, now: Time, changes: &mut Changes) {
    for provider in Provider::ALL {
        let to_check: Vec<(CursorKey, AccountId, Option<Model>, bool, FallbackTier)> = pool
            .standings[provider.index()]
        .episodes
        .iter()
        .flat_map(|(scope, eps)| {
            eps.iter()
                .map(move |e| (*scope, e.account, e.model.clone(), e.preferred, e.tier))
        })
        .collect();
        for (scope, account, model, preferred, tier) in to_check {
            if pool.account(account).is_none() {
                remove_episode(pool, provider, scope, account);
                continue;
            }
            if preferred
                && preferred_fallback_candidates(pool, provider, model.as_ref(), None, now)
                    .contains(&account)
            {
                continue;
            }
            let free_sub_exists = preferred
                && tier == FallbackTier::Paid
                && pool.accounts.iter().any(|a| {
                    a.provider == provider
                        && a.is_subscription()
                        && fallback_tier(pool, a, model.as_ref(), None, now)
                            == Some(FallbackTier::Free)
                });
            let any_normal = pool.accounts.iter().any(|a| {
                a.provider == provider && reason(pool, a, model.as_ref(), None, now).is_none()
            });
            if free_sub_exists || any_normal {
                end_episode(pool, provider, scope, account, true, now, changes);
            }
        }
    }
}

fn end_episode(
    pool: &mut Pool,
    provider: Provider,
    scope: CursorKey,
    account: AccountId,
    announce: bool,
    now: Time,
    changes: &mut Changes,
) {
    if pool.account(account).is_some() {
        unstrand_cursor(pool, provider, now, changes);
    }
    let Some(removed) = remove_episode(pool, provider, scope, account) else {
        return;
    };
    if announce {
        changes.events.push(Event::ExtraUsageLeft {
            account,
            tier: removed.tier,
            model: removed.model.map(|m| m.id().clone()),
        });
    }
}

fn remove_episode(
    pool: &mut Pool,
    provider: Provider,
    scope: CursorKey,
    account: AccountId,
) -> Option<FallbackEpisode> {
    let standing = &mut pool.standings[provider.index()];
    let idx = standing.episodes.iter().position(|(k, _)| *k == scope)?;
    let list = &mut standing.episodes[idx].1;
    let pos = list.iter().position(|e| e.account == account)?;
    let removed = list.remove(pos);
    if list.is_empty() {
        let _ = standing.episodes.remove(idx);
    }
    Some(removed)
}

/// Moves `provider`'s cursor off a fallback account that can no longer serve
/// normally once another account can.
pub(crate) fn unstrand_cursor(
    pool: &mut Pool,
    provider: Provider,
    now: Time,
    changes: &mut Changes,
) {
    let current = pool.standings[provider.index()].current;
    let Some(parked_id) = current.account() else {
        return;
    };
    let Some(parked) = pool.account(parked_id) else {
        return;
    };
    if reason(pool, parked, None, None, now).is_none() {
        return;
    }
    let has_episode = pool.standings[provider.index()]
        .episodes
        .iter()
        .any(|(_, eps)| eps.iter().any(|e| e.account == parked_id));
    if !parked.allow_extra_usage && !has_episode {
        return;
    }
    let candidates = pool
        .accounts
        .iter()
        .filter(|a| a.provider == provider && reason(pool, a, None, None, now).is_none());
    let Some(best_id) = pick_best(pool, candidates, None, None, now).map(|a| a.id) else {
        return;
    };
    let next_current = Current::Auto(best_id);
    pool.standings[provider.index()].current = next_current;
    changes.records.push(Record::Current {
        provider,
        current: next_current,
    });
    changes.events.push(Event::Moved {
        provider,
        from: Some(parked_id),
        to: best_id,
        why: MoveWhy::Rotation,
    });
    if matches!(current, Current::Chosen(_)) {
        changes
            .events
            .push(Event::ChoiceReleased { account: parked_id });
    }
}
