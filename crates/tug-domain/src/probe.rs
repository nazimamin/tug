//! Applying zero-spend quota probes and periodic OAuth profile rechecks to
//! the pool.

use crate::account::{Account, Plan, SubscriptionLost};
use crate::advance::advance;
use crate::apply::drain_credits;
use crate::changes::{Changes, Event, Record};
use crate::id::{AccountId, Text};
use crate::model::{Bucket, Model, Provider};
use crate::pool::Pool;
use crate::quota::{
    CodexBucketReading, CodexModelBucket, Quota, Readings, ResetCredits, ScopedWeekly, Seen, Spend,
    Used, Verdict, Window, bound_text, quota_unblocked, threshold,
};
use crate::settings::{MAX_CODEX_MODEL_BUCKETS, MAX_SCOPED_WEEKLY, Thresholds};
use crate::time::Time;

/// One quota bucket reported by a zero-spend usage probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProbedBucket {
    /// Utilization share (`0.0..=1.0+`), or `None` when absent.
    pub used: Option<Used>,
    /// Reset timestamp, or `None` when absent/unstarted.
    pub resets_at: Option<Time>,
}

/// Banked usage-limit reset counts parsed from a probe payload (without the
/// timestamp, which [`note_probed_quota`] stamps from `now`). Grant IDs never
/// enter this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProbedResetCredits {
    /// Total live resets held (`0..=99`).
    pub available: u8,
    /// Subset spendable right now (`0..=99`), or `None` if unstated.
    pub applicable: Option<u8>,
    /// Soonest expiry among general grants, if any.
    pub expires_at: Option<Time>,
    /// Part of `available` that clears only the Fable weekly bucket (`0..=99`).
    pub fable: u8,
    /// Soonest expiry among Fable-only grants, if any.
    pub fable_expires_at: Option<Time>,
}

impl ProbedResetCredits {
    fn stamp(self, seen_at: Time) -> ResetCredits {
        ResetCredits {
            available: self.available,
            applicable: self.applicable,
            expires_at: self.expires_at,
            fable: self.fable,
            fable_expires_at: self.fable_expires_at,
            seen_at,
        }
    }
}

/// One dynamic model-scoped weekly limit entry from the Anthropic usage
/// endpoint `limits[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedScopedWeekly {
    /// Lowercased family name reported upstream.
    pub family: Text,
    /// Utilization and reset reading.
    pub bucket: ProbedBucket,
}

/// Normalized Anthropic usage probe payload ready to apply to an account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnthropicProbe {
    /// Shared 5-hour bucket, if present in the payload.
    pub five_hour: Option<ProbedBucket>,
    /// Shared 7-day bucket, if present in the payload.
    pub seven_day: Option<ProbedBucket>,
    /// Dedicated Sonnet 7-day bucket (from `seven_day_sonnet` or `limits[]`).
    pub seven_day_sonnet: Option<ProbedBucket>,
    /// Dedicated Fable 7-day bucket (from `limits[]`).
    pub seven_day_fable: Option<ProbedBucket>,
    /// Every model-scoped weekly limit enumerated in `limits[]`.
    pub scoped_weekly: Vec<ProbedScopedWeekly>,
    /// True when the payload included a `limits` array, making omitted families
    /// authoritative absences.
    pub scoped_weekly_listed: bool,
    /// True when `limits[]` carried a `kind == "session"` entry.
    pub session_listed: bool,
    /// Paid-overage (`extra_usage` / `spend`) block, when present.
    pub spend: Option<Spend>,
    /// Banked reset credit counts, when reported.
    pub reset_credits: Option<ProbedResetCredits>,
}

/// Normalized Codex usage probe payload ready to apply to an account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexProbe {
    /// 5-hour window (shared, or tightest extra-limit fallback).
    pub five_hour: Option<ProbedBucket>,
    /// Shared 7-day window.
    pub seven_day: Option<ProbedBucket>,
    /// Named model-scoped weekly buckets (`additional_rate_limits`).
    pub model_buckets: Vec<CodexBucketReading>,
    /// ChatGPT plan tier (`plus`, `pro`, `team`, etc.), if reported.
    pub plan_type: Option<Text>,
    /// Free reset credit counts (`rate_limit_reset_credits`), if reported.
    pub reset_credits: Option<ProbedResetCredits>,
}

/// A zero-spend usage probe reading for either provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbedQuota {
    /// Anthropic usage probe payload.
    Anthropic(AnthropicProbe),
    /// Codex usage probe payload.
    Codex(CodexProbe),
}

/// One freshly observed weekly window reading produced by either a live
/// response header or a zero-spend usage probe, for feeding the burn-rate
/// learner and outside-spend tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklyObservation {
    /// Canonical bucket name (`"unified7d"`, `"unified7dFable"`,
    /// `"unified7dSonnet"`, or `"scoped:<family>"`).
    pub bucket: String,
    /// Fresh utilization reading.
    pub used: Used,
    /// Reset timestamp, or `None` when unknown / untrusted.
    pub resets_at: Option<Time>,
    /// Whether this observation should feed [`BurnRateLearner`](crate::BurnRateLearner).
    ///
    /// True for Anthropic headers, Codex headers, and Anthropic probes. False
    /// for Codex probes.
    pub for_burn_rate: bool,
}

/// Result of applying a zero-spend quota probe with [`note_probed_quota`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProbeOutcome {
    /// Fresh weekly observations to feed into burn-rate and outside-spend
    /// trackers.
    pub observations: Vec<WeeklyObservation>,
    /// Records, events, and unblocked scopes for the core.
    pub changes: Changes,
}

/// Extracts freshly observed weekly buckets from a live reply's [`Readings`].
///
/// For Anthropic headers, family reset timestamps are omitted because the
/// header path copies the shared weekly reset onto family buckets.
#[must_use]
pub fn fresh_weekly_observations(
    provider: Provider,
    readings: &Readings,
    quota: &Quota,
) -> Vec<WeeklyObservation> {
    let mut out = Vec::new();
    if let Some(used) = readings.weekly.used {
        out.push(WeeklyObservation {
            bucket: "unified7d".to_owned(),
            used,
            resets_at: quota.weekly().resets_at(),
            for_burn_rate: true,
        });
    }
    if provider == Provider::Anthropic
        && let Some(used) = readings.fable.used
    {
        out.push(WeeklyObservation {
            bucket: "unified7dFable".to_owned(),
            used,
            resets_at: None,
            for_burn_rate: true,
        });
    }
    out
}

/// Applies incremental live quota [`Readings`] (such as in-band WebSocket
/// rate-limit events) to `account` at `now` without touching traffic counters.
#[must_use = "the changes must be saved and the observations recorded"]
pub fn note_readings(
    pool: &mut Pool,
    account: AccountId,
    readings: &Readings,
    model: Option<&Model>,
    now: Time,
) -> ProbeOutcome {
    let thresholds = *pool.settings.thresholds();
    let mut outcome = ProbeOutcome::default();
    if let Some(found) = pool.account_mut(account) {
        let before = found.quota.clone();
        let effect = crate::quota::store(found, readings, 200, model, now);
        if effect.quota_changed {
            outcome.changes.records.push(Record::quota_of(found));
            outcome
                .changes
                .unblocked
                .merge(quota_unblocked(&thresholds, found, &before));
        }
        if effect.plan_changed {
            outcome.changes.records.push(Record::Plan {
                account,
                plan: found.plan.clone(),
            });
        }
        if effect.denials_cleared {
            outcome
                .changes
                .events
                .push(Event::ModelDenialsCleared { account });
            outcome.changes.records.push(Record::rests_of(found));
            if effect.denials_unblocked {
                outcome.changes.unblocked.mark_shared();
            }
        }
        outcome.observations = fresh_weekly_observations(found.provider, readings, &found.quota);
    }
    outcome.changes.append(advance(pool, now));
    outcome
}

/// Applies a zero-spend quota probe reading to `account` at `now`. Does not
/// touch traffic counters or move the current account.
#[must_use = "the changes must be saved and the observations recorded"]
pub fn note_probed_quota(
    pool: &mut Pool,
    account: AccountId,
    probe: &ProbedQuota,
    now: Time,
) -> ProbeOutcome {
    let thresholds = *pool.settings.thresholds();
    let mut outcome = ProbeOutcome::default();
    if let Some(found) = pool.account_mut(account) {
        match probe {
            ProbedQuota::Anthropic(reading) if found.provider == Provider::Anthropic => {
                apply_anthropic_probe(found, reading, &thresholds, now, &mut outcome);
            }
            ProbedQuota::Codex(reading) if found.provider == Provider::Codex => {
                apply_codex_probe(found, reading, &thresholds, now, &mut outcome);
            }
            ProbedQuota::Anthropic(_) | ProbedQuota::Codex(_) => {}
        }
    }
    outcome.changes.append(advance(pool, now));
    outcome
}

fn apply_anthropic_probe(
    account: &mut Account,
    usage: &AnthropicProbe,
    thresholds: &Thresholds,
    now: Time,
    outcome: &mut ProbeOutcome,
) {
    let before = account.quota.clone();
    apply_anthropic_shared_windows(&mut account.quota, usage, now, &mut outcome.observations);
    apply_anthropic_family_windows(account, usage, thresholds, now, outcome);
    apply_anthropic_scoped_weekly(&mut account.quota, usage, now, &mut outcome.observations);
    apply_anthropic_session_window(account, usage, thresholds);
    if let Some(credits) = usage.reset_credits {
        account.quota.reset_credits = Some(Box::new(credits.stamp(now)));
    }
    apply_anthropic_spend(account, usage.spend.as_ref(), &mut outcome.changes.events);
    if account.awaiting_weekly && account.quota.weekly.resets_at.is_some() {
        account.awaiting_weekly = false;
        account.rerank_due = true;
    }
    if account.quota != before {
        outcome.changes.records.push(Record::quota_of(account));
        outcome
            .changes
            .unblocked
            .merge(quota_unblocked(thresholds, account, &before));
    }
}

fn apply_anthropic_shared_windows(
    quota: &mut Quota,
    usage: &AnthropicProbe,
    now: Time,
    observations: &mut Vec<WeeklyObservation>,
) {
    if let Some(fh) = usage.five_hour {
        if let Some(used) = fh.used {
            quota.five_hour.reading = Some(Seen::new(used, now));
        }
        if let Some(reset) = fh.resets_at {
            quota.five_hour.resets_at = Some(reset);
        }
    }
    if let Some(sd) = usage.seven_day {
        if let Some(used) = sd.used {
            quota.weekly.reading = Some(Seen::new(used, now));
            observations.push(WeeklyObservation {
                bucket: "unified7d".to_owned(),
                used,
                resets_at: sd.resets_at.or(quota.weekly.resets_at),
                for_burn_rate: true,
            });
        }
        if let Some(reset) = sd.resets_at {
            quota.weekly.resets_at = Some(reset);
        }
    }
    if usage.seven_day.and_then(|b| b.used).is_some() {
        quota.weekly_stated = Some(true);
    } else if usage.five_hour.and_then(|b| b.used).is_some() {
        quota.weekly_stated = Some(false);
    }
}

fn apply_anthropic_family_windows(
    account: &mut Account,
    usage: &AnthropicProbe,
    thresholds: &Thresholds,
    now: Time,
    outcome: &mut ProbeOutcome,
) {
    apply_one_family(
        account,
        Bucket::Sonnet,
        "unified7dSonnet",
        usage.seven_day_sonnet,
        usage.scoped_weekly_listed,
        thresholds,
        now,
        outcome,
    );
    apply_one_family(
        account,
        Bucket::Fable,
        "unified7dFable",
        usage.seven_day_fable,
        usage.scoped_weekly_listed,
        thresholds,
        now,
        outcome,
    );
}

#[allow(clippy::too_many_arguments)]
fn apply_one_family(
    account: &mut Account,
    bucket: Bucket,
    obs_name: &str,
    probed: Option<ProbedBucket>,
    scoped_weekly_listed: bool,
    thresholds: &Thresholds,
    now: Time,
    outcome: &mut ProbeOutcome,
) {
    let limit = threshold(thresholds, account, bucket);
    let slot = match bucket {
        Bucket::Sonnet => &mut account.quota.sonnet,
        Bucket::Fable => &mut account.quota.fable,
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => return,
    };
    let was_spent = slot.used().is_some_and(|u| u.at_or_over(limit));
    match probed {
        Some(ProbedBucket {
            used: Some(used),
            resets_at,
        }) => {
            *slot = Window::new(Some(Seen::new(used, now)), resets_at);
            outcome.observations.push(WeeklyObservation {
                bucket: obs_name.to_owned(),
                used,
                resets_at,
                for_burn_rate: true,
            });
        }
        None if scoped_weekly_listed => {
            *slot = Window::default();
        }
        _ => return,
    }
    let now_spent = slot.used().is_some_and(|u| u.at_or_over(limit));
    if was_spent && !now_spent {
        outcome.changes.events.push(Event::FamilyQuotaConfirmed {
            account: account.id,
            bucket,
        });
    }
}

fn apply_anthropic_scoped_weekly(
    quota: &mut Quota,
    usage: &AnthropicProbe,
    now: Time,
    observations: &mut Vec<WeeklyObservation>,
) {
    if !usage.scoped_weekly_listed && usage.scoped_weekly.is_empty() {
        return;
    }
    let mut next = Vec::new();
    for entry in &usage.scoped_weekly {
        if next.len() >= MAX_SCOPED_WEEKLY {
            break;
        }
        let Some(family) = bound_text(entry.family.as_str(), 64) else {
            continue;
        };
        let reading = entry.bucket.used.map(|u| Seen::new(u, now));
        let window = Window::new(reading, entry.bucket.resets_at);
        if let Some(used) = entry.bucket.used {
            observations.push(WeeklyObservation {
                bucket: format!("scoped:{}", family.as_str()),
                used,
                resets_at: entry.bucket.resets_at,
                for_burn_rate: true,
            });
        }
        next.push(ScopedWeekly::new(family, window));
    }
    quota.scoped_weekly = next;
}

fn apply_anthropic_session_window(
    account: &mut Account,
    usage: &AnthropicProbe,
    thresholds: &Thresholds,
) {
    let names_session = usage.five_hour.and_then(|b| b.resets_at).is_some() || usage.session_listed;
    let session = usage.five_hour.and_then(|b| b.used).is_some();
    let weekly = usage.seven_day.and_then(|b| b.used).is_some() && !names_session;
    let gating = session_reading_gates(account, thresholds);
    let explained = weekly_explains_rejection(account, thresholds);
    note_session_window(&mut account.quota, session, weekly, true, explained);
    if gating && account.quota.five_hour.used().is_none() {
        account.five_hour_reset_seen = true;
    }
}

fn apply_anthropic_spend(account: &mut Account, spend: Option<&Spend>, events: &mut Vec<Event>) {
    let Some(next) = spend else {
        return;
    };
    let was_enabled = account.quota.spend.as_ref().is_some_and(|s| s.enabled);
    let was_spent = account
        .quota
        .spend
        .as_ref()
        .and_then(|s| s.used_minor)
        .is_some_and(|m| m > 0);
    account.quota.spend = Some(Box::new(next.clone()));
    if next.enabled && !was_enabled {
        events.push(Event::SpendEnabled {
            account: account.id,
        });
    }
    if next.used_minor.is_some_and(|m| m > 0) && !was_spent {
        events.push(Event::SpendStarted {
            account: account.id,
        });
    }
}

fn apply_codex_probe(
    account: &mut Account,
    usage: &CodexProbe,
    thresholds: &Thresholds,
    now: Time,
    outcome: &mut ProbeOutcome,
) {
    let before = account.quota.clone();
    if let Some(fh) = usage.five_hour {
        account.quota.five_hour = Window::new(fh.used.map(|u| Seen::new(u, now)), fh.resets_at);
    }
    if let Some(sd) = usage.seven_day {
        account.quota.weekly = Window::new(sd.used.map(|u| Seen::new(u, now)), sd.resets_at);
        if let Some(used) = sd.used {
            outcome.observations.push(WeeklyObservation {
                bucket: "unified7d".to_owned(),
                used,
                resets_at: sd.resets_at,
                for_burn_rate: false,
            });
        }
    }
    note_session_window(
        &mut account.quota,
        usage.five_hour.is_some(),
        usage.seven_day.is_some(),
        true,
        false,
    );
    apply_codex_plan_and_credits(account, usage, now, &mut outcome.changes);
    replace_codex_buckets(&mut account.quota.codex_buckets, &usage.model_buckets, now);
    if account.awaiting_weekly && account.quota.weekly.resets_at.is_some() {
        account.awaiting_weekly = false;
        account.rerank_due = true;
    }
    if account.quota != before {
        outcome.changes.records.push(Record::quota_of(account));
        outcome
            .changes
            .unblocked
            .merge(quota_unblocked(thresholds, account, &before));
    }
}

fn apply_codex_plan_and_credits(
    account: &mut Account,
    usage: &CodexProbe,
    now: Time,
    changes: &mut Changes,
) {
    if let Some(plan) = &usage.plan_type {
        let (changed, cleared, unblocked) = account.set_codex_plan_type(plan);
        if changed {
            changes.records.push(Record::Plan {
                account: account.id,
                plan: account.plan.clone(),
            });
        }
        if cleared {
            changes.events.push(Event::ModelDenialsCleared {
                account: account.id,
            });
            changes.records.push(Record::rests_of(account));
            if unblocked {
                changes.unblocked.mark_shared();
            }
        }
    }
    if let Some(credits) = usage.reset_credits {
        account.quota.reset_credits = Some(Box::new(credits.stamp(now)));
    }
}

fn replace_codex_buckets(
    dest: &mut Vec<CodexModelBucket>,
    readings: &[CodexBucketReading],
    now: Time,
) {
    dest.clear();
    for reading in readings.iter().take(MAX_CODEX_MODEL_BUCKETS) {
        let Some(slug) = bound_text(reading.slug.as_str(), 64) else {
            continue;
        };
        let name = bound_text(reading.name.as_str(), 64).unwrap_or_else(|| slug.clone());
        dest.push(CodexModelBucket::new(
            slug,
            name,
            reading.used,
            reading.resets_at,
            now,
        ));
    }
}

/// Records whether the account's plan states a 5-hour session window, clearing
/// stale 5-hour readings and unexplained rejections when a weekly-only probe
/// confirms the window is absent.
fn note_session_window(
    quota: &mut Quota,
    session: bool,
    weekly: bool,
    clear: bool,
    rejection_explained: bool,
) {
    if session {
        quota.five_hour_stated = Some(true);
    } else if weekly {
        quota.five_hour_stated = Some(false);
        if clear {
            let had_reading =
                quota.five_hour.reading.is_some() || quota.five_hour.resets_at.is_some();
            quota.five_hour = Window::default();
            let rejected = quota
                .verdict
                .is_some_and(|seen| seen.value == Verdict::Rejected);
            if had_reading && rejected && !rejection_explained {
                quota.verdict = None;
            }
        }
    }
}

fn weekly_explains_rejection(account: &Account, thresholds: &Thresholds) -> bool {
    let over = |window: &Window, bucket| {
        window
            .used()
            .is_some_and(|u| u.at_or_over(threshold(thresholds, account, bucket)))
    };
    over(&account.quota.weekly, Bucket::Weekly)
        || over(&account.quota.sonnet, Bucket::Sonnet)
        || over(&account.quota.fable, Bucket::Fable)
}

fn session_reading_gates(account: &Account, thresholds: &Thresholds) -> bool {
    let limit = threshold(thresholds, account, Bucket::FiveHour);
    account
        .quota
        .five_hour
        .used()
        .is_some_and(|u| u.at_or_over(limit))
}

/// Applies an Anthropic OAuth profile recheck to `account` at `now`.
///
/// Sets `subscription_lost` when a previously known Max or Pro plan disappears
/// (`has_claude_max == Some(false) && has_claude_pro == Some(false)`) without
/// removing the account from rotation, and clears it on recovery while
/// dropping stale usage-credits holds.
#[must_use = "the changes must be saved"]
pub fn note_profile(pool: &mut Pool, account: AccountId, plan: &Plan, now: Time) -> Changes {
    let mut changes = Changes::default();
    let Some(found) = pool.account_mut(account) else {
        return changes;
    };
    let old_plan = found.plan.named();
    let (merged, clears_credits, clears_denials) = found.plan.merged(plan);
    if merged != found.plan {
        found.plan = merged;
        changes.records.push(Record::Plan {
            account,
            plan: found.plan.clone(),
        });
    }
    let mut rests = false;
    if clears_credits {
        rests |= drain_credits(found, &mut changes);
    }
    if clears_denials {
        rests |= found.clear_all_model_denials(&mut changes.events, &mut changes.unblocked);
    }
    rests |= update_subscription_lost(found, old_plan, plan, now, &mut changes);
    if rests {
        changes.records.push(Record::rests_of(found));
    }
    changes
}

fn update_subscription_lost(
    found: &mut Account,
    old_plan: Option<&'static str>,
    incoming: &Plan,
    now: Time,
    changes: &mut Changes,
) -> bool {
    let lapsed = incoming.max() == Some(false) && incoming.pro() == Some(false);
    let restored = incoming.max() == Some(true) || incoming.pro() == Some(true);
    if let Some(prev) = old_plan
        && lapsed
    {
        if found.subscription_lost.is_none()
            && let Some(plan_text) = Text::new(prev)
        {
            let lost = SubscriptionLost::new(plan_text.clone(), now);
            found.subscription_lost = Some(lost.clone());
            changes.records.push(Record::SubscriptionLost {
                account: found.id,
                lost: Some(lost),
            });
            changes.events.push(Event::SubscriptionLost {
                account: found.id,
                plan: plan_text,
            });
        }
        return false;
    }
    if found.subscription_lost.is_some() && restored {
        found.subscription_lost = None;
        changes.records.push(Record::SubscriptionLost {
            account: found.id,
            lost: None,
        });
        if let Some(plan_text) = found.plan.named().and_then(Text::new) {
            changes.events.push(Event::SubscriptionRestored {
                account: found.id,
                plan: plan_text,
            });
        }
        return drain_credits(found, changes);
    }
    false
}
