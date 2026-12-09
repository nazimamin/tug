//! Periodic recheck probe selection when every account appears unavailable.
//!
//! Allows at most one probe per minute to reach a gated or resting account so
//! stale readings or transient rests cannot permanently wedge the pool.

use crate::account::{Account, Health};
use crate::cap::cap_bars;
use crate::decide::rank::Scope;
use crate::model::{Bucket, Model};
use crate::quota::{family_spent_for, max_use_for};
use crate::settings::RECHECK_FLOOR;
use crate::time::Time;

/// Picks the best account to receive a recheck probe, or `None` if a probe is
/// not due yet or no account qualifies.
///
/// Enforces a single provider-wide `recheck_after` cadence across all models.
/// Non-last-resort accounts outrank overflow-reserved accounts, followed by
/// lower priority number, lowest utilization, and config order.
pub(crate) fn pick<'a>(scope: &Scope<'a>, model: Option<&Model>) -> Option<&'a Account> {
    if scope.now < scope.pool.standing(scope.request.provider).recheck_after {
        return None;
    }
    let bucket = scope.constraints.bucket_override;
    scope
        .accounts()
        .filter(|account| candidate(scope, account, model, bucket))
        .fold(None, |best, account| match best {
            Some(best) if !before(scope, account, best, model, bucket) => Some(best),
            Some(_) | None => Some(account),
        })
}

/// Whether `account` ranks strictly before `best` for the recheck.
fn before(
    scope: &Scope<'_>,
    account: &Account,
    best: &Account,
    model: Option<&Model>,
    bucket: Option<Bucket>,
) -> bool {
    let a_last = scope.constraints.is_last_resort(account.id);
    let b_last = scope.constraints.is_last_resort(best.id);
    if a_last != b_last {
        return !a_last;
    }
    account.priority < best.priority
        || (account.priority == best.priority
            && max_use_for(&account.quota, model, bucket) < max_use_for(&best.quota, model, bucket))
}

/// Returns whether `account` is eligible to take a recheck probe, skipping
/// hard blocks, cordoned accounts, and rule-excluded accounts.
fn candidate(
    scope: &Scope<'_>,
    account: &Account,
    model: Option<&Model>,
    bucket: Option<Bucket>,
) -> bool {
    let now = scope.now;
    let ahead = |until: Option<Time>| until.is_some_and(|until| until > now);
    let thresholds = scope.pool.settings.thresholds();
    !scope.excluded(account)
        && !account.disabled
        && account.cordoned_at.is_none()
        && past_floor(&account.health, now)
        && !ahead(account.entitlement.as_ref().and_then(|e| e.until))
        && account.allows_model(model)
        && !ahead(account.routing_failed_until)
        && !ahead(account.credential_until)
        && !ahead(account.billing_until)
        && !family_spent_for(thresholds, account, model, bucket)
        && !cap_bars(
            scope.pool,
            account,
            model,
            scope.request.advisor.as_ref(),
            bucket,
            false,
            false,
            now,
        )
}

/// Returns whether `health` permits a recheck probe.
///
/// Active rests are honored for at least [`RECHECK_FLOOR`] before a probe may
/// verify whether the upstream 429 was transient. Permanent errors are never
/// probed.
fn past_floor(health: &Health, now: Time) -> bool {
    match health {
        Health::Ok => true,
        Health::Resting { until, since } => *until <= now || now >= *since + RECHECK_FLOOR,
        Health::Error(_) => false,
    }
}
