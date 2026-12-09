//! Time-driven expiry pass (`advance`) that clears lapsed windows, cooldowns,
//! holds, and rules.

use crate::account::{Account, Health, Pace};
use crate::cap::CAPPED_FAMILY_HOLD;
use crate::changes::{Changes, Event, Record, RestEndedHow, Unblocked};
use crate::id::{AccountId, ProfileName, RuleId};
use crate::model::Bucket;
use crate::pool::Pool;
use crate::quota::{Verdict, Window, threshold};
use crate::rules::{RuleEndReason, Rules};
use crate::settings::{FAMILY_STALE, Ramp, STATUS_STALE, Settings, Thresholds};
use crate::time::Time;

/// Brings `pool` up to `now` by clearing every lapsed window, stale reading,
/// stale verdict, rest, cooldown, hold, pause, and expired rule.
///
/// Performs all time-based expiry in a single idempotent pass with no
/// preconditions, so calling `advance` twice with the same `now` changes
/// nothing. Never moves a provider's current account directly: a 5-hour reset
/// only sets a flag consumed by the next routing walk so read-only queries
/// cannot swallow the reset.
///
/// Emits a [`Record::Quota`] for each account whose quota changed and a
/// [`Record::Rests`] for each whose rests, cooldowns, or holds changed. Once a
/// minute, also sweeps conversations idle for over an hour with no open
/// requests (without emitting store records).
pub fn advance(pool: &mut Pool, now: Time) -> Changes {
    let mut changes = Changes::default();
    let Pool {
        settings,
        accounts,
        conversations,
        rules,
        ..
    } = pool;
    conversations.sweep_if_due(now);
    sweep_rules(rules, settings, now, &mut changes);
    for account in accounts.iter_mut() {
        let events = &mut changes.events;
        let unblocked = &mut changes.unblocked;
        let mut quota = false;
        quota |= five_hour(account, settings.thresholds(), now, events, unblocked);
        quota |= weekly(account, now, events, unblocked);
        quota |= family_window(&mut account.quota.sonnet, false, now, unblocked);
        quota |= family_window(&mut account.quota.fable, true, now, unblocked);
        quota |= scoped_weekly(account, now, unblocked);
        quota |= stale_family(
            account,
            Bucket::Sonnet,
            settings.thresholds(),
            now,
            events,
            unblocked,
        );
        quota |= stale_family(
            account,
            Bucket::Fable,
            settings.thresholds(),
            now,
            events,
            unblocked,
        );
        quota |= stale_verdict(account, now, events, unblocked);
        quota |= api_quota(account, now, events, unblocked);
        let mut rests = false;
        rests |= rest(account, now, events, unblocked);
        rests |= entitlement(account, now, unblocked);
        rests |= model_denials(account, now, unblocked);
        routing(account, now, unblocked);
        credential(account, now, unblocked);
        rests |= billing(account, now, unblocked);
        rests |= holds(account, now, events, unblocked);
        pace(&mut account.pace, settings.ramp(), now);
        if quota {
            changes.records.push(Record::quota_of(account));
        }
        if rests {
            changes.records.push(Record::rests_of(account));
        }
    }
    changes
}

/// Returns whether `window` holds a reading whose reset timestamp has passed.
fn expired(window: &Window, now: Time) -> bool {
    window.reading.is_some() && window.resets_at.is_some_and(|reset| now >= reset)
}

/// Clears a lapsed 5-hour window and its associated overall verdict.
///
/// Raises `five_hour_reset_seen` unless the plan does not meter a 5-hour
/// window and the reading was below threshold. On plans without a 5-hour
/// window, a reading with no reset timestamp is cleared immediately without
/// touching the verdict.
fn five_hour(
    account: &mut Account,
    thresholds: &Thresholds,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let limit = threshold(thresholds, account, Bucket::FiveHour);
    let quota = &mut account.quota;
    let no_window = quota.five_hour_stated == Some(false);
    let gating = quota
        .five_hour
        .used()
        .is_some_and(|used| used.at_or_over(limit));
    if expired(&quota.five_hour, now) {
        if !no_window || gating {
            account.five_hour_reset_seen = true;
        }
        quota.five_hour = Window::default();
        quota.verdict = None;
        events.push(Event::WindowReset {
            account: account.id,
            bucket: Bucket::FiveHour,
        });
        unblocked.mark_shared();
        return true;
    }
    // Clear an already-passed reset timestamp stated with no reading so a stale
    // clock cannot repeatedly trigger last-resort revival while another window
    // gates the account. Raises no 5-hour reset flag since no reading cleared.
    if clear_stale_reset(&mut quota.five_hour, now) {
        return true;
    }
    if no_window && quota.five_hour.reading.is_some() && quota.five_hour.resets_at.is_none() {
        if gating {
            unblocked.mark_shared();
        }
        quota.five_hour.reading = None;
        return true;
    }
    false
}

/// Clears the shared weekly window and overall verdict when its reset passes.
fn weekly(
    account: &mut Account,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let quota = &mut account.quota;
    if expired(&quota.weekly, now) {
        quota.weekly = Window::default();
        quota.verdict = None;
        events.push(Event::WindowReset {
            account: account.id,
            bucket: Bucket::Weekly,
        });
        unblocked.mark_shared();
        return true;
    }
    clear_stale_reset(&mut quota.weekly, now)
}

/// Marks either the Fable-only or shared unblock flag for a dedicated family
/// bucket (`Bucket::Fable` vs `Bucket::Sonnet`).
fn mark_family_unblocked(fable: bool, unblocked: &mut Unblocked) {
    if fable {
        unblocked.mark_fable();
    } else {
        unblocked.mark_shared();
    }
}

/// Clears a dedicated family weekly window (`Sonnet` or `Fable`) at its reset,
/// leaving the shared verdict intact.
fn family_window(window: &mut Window, fable: bool, now: Time, unblocked: &mut Unblocked) -> bool {
    if expired(window, now) {
        *window = Window::default();
        mark_family_unblocked(fable, unblocked);
        return true;
    }
    clear_stale_reset(window, now)
}

/// Removes dynamic `scoped_weekly` entries whose reset timestamp has passed.
fn scoped_weekly(account: &mut Account, now: Time, unblocked: &mut Unblocked) -> bool {
    let before = account.quota.scoped_weekly.len();
    account
        .quota
        .scoped_weekly
        .retain(|entry| !entry.resets_at().is_some_and(|reset| now >= reset));
    if account.quota.scoped_weekly.len() != before {
        unblocked.mark_shared();
        return true;
    }
    false
}

/// Clears an already-passed `resets_at` timestamp when no reading is present.
fn clear_stale_reset(window: &mut Window, now: Time) -> bool {
    if window.reading.is_none() && window.resets_at.is_some_and(|reset| now >= reset) {
        window.resets_at = None;
        return true;
    }
    false
}

/// Clears a spent dedicated family reading (`Sonnet` or `Fable`) unconfirmed
/// for 30 minutes unless held by an active `max_usage` cap.
///
/// Only family traffic refreshes these buckets, so a stale over-threshold
/// reading would otherwise lock that family out until its cached reset passed.
/// Readings below threshold do not gate and are kept indefinitely.
fn stale_family(
    account: &mut Account,
    bucket: Bucket,
    thresholds: &Thresholds,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let limit = threshold(thresholds, account, bucket);
    let cap = account.max_usage.resolve(bucket);
    let id = account.id;
    let fable = bucket == Bucket::Fable;
    let window = if fable {
        &mut account.quota.fable
    } else {
        &mut account.quota.sonnet
    };
    let Some(reading) = window.reading else {
        return false;
    };
    if !reading.value.at_or_over(limit) || now < reading.at + FAMILY_STALE {
        return false;
    }
    // Capped family readings hold until reset or `CAPPED_FAMILY_HOLD` (7d)
    // rather than revalidating past the operator's cap.
    if let Some(cap) = cap
        && reading.value.value() >= cap.value()
        && (window.resets_at.is_some() || now < reading.at + CAPPED_FAMILY_HOLD)
    {
        return false;
    }
    *window = Window::default();
    events.push(Event::ReadingStale {
        account: id,
        bucket,
    });
    mark_family_unblocked(fable, unblocked);
    true
}

/// Clears the provider's overall verdict 30 minutes after it was observed so
/// an old rejection cannot bar an account whose quota has already reset.
fn stale_verdict(
    account: &mut Account,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let quota = &mut account.quota;
    let Some(verdict) = quota.verdict else {
        return false;
    };
    if now < verdict.at + STATUS_STALE {
        return false;
    }
    quota.verdict = None;
    events.push(Event::VerdictStale {
        account: account.id,
    });
    if verdict.value == Verdict::Rejected {
        unblocked.mark_shared();
    }
    true
}

/// Replenishes per-minute API-key rate-limit dimensions whose reset has passed
/// while preserving observed `*_limit` ceilings for status displays.
fn api_quota(
    account: &mut Account,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let Some(api) = account.quota.api.as_deref_mut() else {
        return false;
    };
    let (tokens_reset, requests_reset) = api.advance(now);
    if !tokens_reset && !requests_reset {
        return false;
    }
    if api.is_empty() {
        account.quota.api = None;
    }
    if tokens_reset {
        events.push(Event::WindowReset {
            account: account.id,
            bucket: Bucket::Tokens,
        });
    }
    if requests_reset {
        events.push(Event::WindowReset {
            account: account.id,
            bucket: Bucket::Requests,
        });
    }
    unblocked.mark_shared();
    true
}

/// Ends an ephemeral per-account routing-proxy cooldown once its deadline passes.
fn routing(account: &mut Account, now: Time, unblocked: &mut Unblocked) {
    if account
        .routing_failed_until
        .is_some_and(|until| now >= until)
    {
        account.routing_failed_until = None;
        unblocked.mark_shared();
    }
}

/// Ends an ephemeral API-key 401 cooldown once its deadline passes, preserving
/// `credential_rejections` so a repeat 401 steps up the backoff ladder.
fn credential(account: &mut Account, now: Time, unblocked: &mut Unblocked) {
    if account.credential_until.is_some_and(|until| now >= until) {
        account.credential_until = None;
        unblocked.mark_shared();
    }
}

/// Ends a quota rest once its deadline passes.
fn rest(
    account: &mut Account,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let Health::Resting { until, .. } = account.health else {
        return false;
    };
    if now < until {
        return false;
    }
    account.health = Health::Ok;
    events.push(Event::RestEnded {
        account: account.id,
        how: RestEndedHow::Expired,
    });
    unblocked.mark_shared();
    true
}

/// Ends an entitlement cooldown once its deadline passes while keeping the
/// record so another denial steps up the cooldown ladder.
fn entitlement(account: &mut Account, now: Time, unblocked: &mut Unblocked) -> bool {
    let Some(record) = &mut account.entitlement else {
        return false;
    };
    if !record.until.is_some_and(|until| now >= until) {
        return false;
    }
    record.until = None;
    unblocked.mark_shared();
    true
}

/// Ends lapsed Codex model-unsupported cooldowns while keeping their records
/// so repeat denials step up the cooldown ladder.
fn model_denials(account: &mut Account, now: Time, unblocked: &mut Unblocked) -> bool {
    let mut changed = false;
    for denial in &mut account.model_denials {
        if !denial.until.is_some_and(|until| now >= until) {
            continue;
        }
        denial.until = None;
        unblocked.mark_shared();
        changed = true;
    }
    changed
}

/// Ends a billing cooldown once its deadline passes.
fn billing(account: &mut Account, now: Time, unblocked: &mut Unblocked) -> bool {
    if !account.billing_until.is_some_and(|until| now >= until) {
        return false;
    }
    account.billing_until = None;
    unblocked.mark_shared();
    true
}

/// Ends lapsed usage-credits holds while keeping their records until a request
/// for the family succeeds.
fn holds(
    account: &mut Account,
    now: Time,
    events: &mut Vec<Event>,
    unblocked: &mut Unblocked,
) -> bool {
    let mut changed = false;
    for hold in &mut account.credits {
        if !hold.until.is_some_and(|until| now >= until) {
            continue;
        }
        hold.until = None;
        unblocked.mark_credits(&hold.key);
        events.push(Event::CreditsHoldEnded {
            account: account.id,
            key: hold.key.clone(),
            removed: false,
        });
        changed = true;
    }
    changed
}

/// Ends a per-minute pause once its deadline passes and lifts a storm ramp
/// after its full window elapses.
///
/// A ramp armed for the end of a pause starts in the future (`from > now`) and
/// accumulates zero elapsed time until then.
fn pace(pace: &mut Pace, ramp: &Ramp, now: Time) {
    if pace.paused_until.is_some_and(|until| until <= now) {
        pace.paused_until = None;
    }
    if pace
        .ramp_from
        .is_some_and(|from| now - from >= ramp.window())
    {
        pace.ramp_from = None;
    }
}

/// Expires timed rules, releases idle non-permanent reservations, and prunes
/// idle non-permanent session rules.
///
/// Permanent reservations are never expired or pruned here.
fn sweep_rules(rules: &mut Rules, settings: &Settings, now: Time, changes: &mut Changes) {
    if rules.is_empty() {
        return;
    }
    let res_idle = settings.reservation_idle();
    let rule_idle = settings.rule_idle();
    let mut changed = false;

    changed |= sweep_saved_rules(rules, res_idle, rule_idle, now, changes);
    changed |= sweep_profile_reservations(rules, res_idle, now, changes);

    if changed {
        rules.rebuild_reservation_index();
        changes.unblocked.mark_shared();
    }
}

fn sweep_saved_rules(
    rules: &mut Rules,
    res_idle: std::time::Duration,
    rule_idle: std::time::Duration,
    now: Time,
    changes: &mut Changes,
) -> bool {
    let mut to_remove: Vec<(RuleId, RuleEndReason)> = Vec::new();
    let mut released_res: Vec<(RuleId, AccountId, RuleEndReason)> = Vec::new();

    for rule in rules
        .sessions
        .values_mut()
        .flat_map(|list| list.iter_mut())
        .chain(rules.launches.values_mut())
    {
        sweep_one_saved_rule(
            rule,
            res_idle,
            rule_idle,
            now,
            &mut to_remove,
            &mut released_res,
            changes,
        );
    }

    for (id, account, reason) in &released_res {
        changes.events.push(Event::ReservationReleased {
            id: id.clone(),
            account: *account,
            reason: *reason,
        });
    }
    let any = !to_remove.is_empty() || !released_res.is_empty();
    for (id, reason) in to_remove {
        if rules.remove_saved(&id).is_some() {
            changes.records.push(Record::RuleRemoved {
                id: id.clone(),
                ended_at: now,
                reason,
            });
            changes.events.push(Event::RuleEnded { id, reason });
        }
    }
    any
}

fn sweep_one_saved_rule(
    rule: &mut crate::rules::Rule,
    res_idle: std::time::Duration,
    rule_idle: std::time::Duration,
    now: Time,
    to_remove: &mut Vec<(RuleId, RuleEndReason)>,
    released_res: &mut Vec<(RuleId, AccountId, RuleEndReason)>,
    changes: &mut Changes,
) {
    if rule.is_expired(now) {
        if let Some(res) = &rule.reserve {
            released_res.push((rule.id.clone(), res.account, RuleEndReason::Expired));
        }
        to_remove.push((rule.id.clone(), RuleEndReason::Expired));
        return;
    }
    let session_idle = matches!(rule.scope, crate::rules::RuleScope::Session(_))
        && !rule.is_permanent_reservation()
        && now - rule.last_seen_at >= rule_idle;
    if let Some(res) = &rule.reserve
        && !res.permanent
        && now - rule.last_seen_at >= res_idle
    {
        let account = res.account;
        rule.reserve = None;
        released_res.push((rule.id.clone(), account, RuleEndReason::Idle));
        if !rule.has_effect() || session_idle {
            to_remove.push((rule.id.clone(), RuleEndReason::Idle));
            return;
        }
        changes.records.push(Record::RuleSaved(rule.clone()));
        changes.events.push(Event::RuleUpdated {
            id: rule.id.clone(),
        });
        return;
    }
    if session_idle {
        to_remove.push((rule.id.clone(), RuleEndReason::Idle));
    }
}

fn sweep_profile_reservations(
    rules: &mut Rules,
    res_idle: std::time::Duration,
    now: Time,
    changes: &mut Changes,
) -> bool {
    let mut released: Vec<(ProfileName, RuleId, AccountId)> = Vec::new();
    for (name, rule) in &rules.profiles {
        let Some(res) = &rule.reserve else {
            continue;
        };
        if res.permanent || !rules.is_profile_reservation_active(name, rule) {
            continue;
        }
        let last_seen = rules
            .profile_last_seen
            .get(name)
            .copied()
            .unwrap_or(rule.last_seen_at);
        if now - last_seen >= res_idle {
            released.push((name.clone(), rule.id.clone(), res.account));
        }
    }
    let any = !released.is_empty();
    for (name, id, account) in released {
        rules.profile_idle_released.insert(name);
        changes.events.push(Event::ReservationReleased {
            id,
            account,
            reason: RuleEndReason::Idle,
        });
    }
    any
}
