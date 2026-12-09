//! Read-only pool views for status output and request pre-checks.
//!
//! Each function inspects the pool as-is without mutating state. Callers should
//! run [`advance`](fn@crate::advance) first so expired windows and cooldowns
//! are already cleared.

use crate::account::Account;
use crate::decide::rank::Scope;
use crate::decide::walk::choose;
use crate::id::AccountId;
use crate::learn::stream_detour;
use crate::pool::{Current, Pool};
use crate::reason::{Reason, reason_with_constraints};
use crate::request::{Attempt, Request};
use crate::rules::{ActiveConstraints, ActiveReservation, Constraints, resolve};
use crate::time::Time;

/// Whether a request with no model would go to an account, and why not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Eligibility {
    /// A request would go to it, or stay on it.
    Eligible,
    /// It cannot serve, for the first reason of the fixed list.
    Cannot(Reason),
    /// It can serve, and this account, of a lower priority number, would take
    /// the request instead.
    OutrankedByPriority(AccountId),
    /// It can serve, and this account of its priority, whose weekly window
    /// resets more than a minute sooner, would take the request instead
    /// (`prefer_soonest_weekly_reset`).
    OutrankedByReset(AccountId),
}

/// Returns the account that a fresh attempt of `request` would use at `now`,
/// or `None` if no account is available without a recheck probe.
///
/// Runs the same selection walk as [`decide`](fn@crate::decide) with an empty
/// [`Attempt`], excludes recheck probes, and discards mutations. Status views
/// query this once per model family to preview routing.
#[must_use]
pub fn next_for(pool: &Pool, request: &Request, now: Time) -> Option<AccountId> {
    let Constraints::Active(constraints) = resolve(pool, request, now) else {
        return None;
    };
    let fresh = Attempt::new(pool.settings());
    choose(pool, request, &fresh, &constraints, now, false)
        .serve
        .map(|serve| serve.account)
}

/// Reports whether an unmodeled request would route to `account` at `now`.
///
/// Checks availability first and returns the exact blocking [`Reason`]. When
/// `account` is available, checks whether another available account outranks it
/// by lower priority number or (when `prefer_soonest_weekly_reset` is enabled)
/// by a weekly reset more than one minute sooner. A manual `tug switch` choice
/// holds against automatic rankings when session distribution is off.
#[must_use]
pub fn eligibility(pool: &Pool, account: &Account, now: Time) -> Eligibility {
    let request = Request::new(account.provider);
    let constraints = match resolve(pool, &request, now) {
        Constraints::Active(active) => active,
        Constraints::ModelBlocked { .. } | Constraints::ModelHeld { .. } => {
            ActiveConstraints::empty()
        }
    };
    if let Some(reason) = reason_with_constraints(pool, account, None, None, &constraints, now) {
        return Eligibility::Cannot(reason);
    }
    if pool.current(account.provider) == Current::Chosen(account.id)
        && !pool.settings().distribute().is_on()
    {
        return Eligibility::Eligible;
    }
    let fresh = Attempt::new(pool.settings());
    let scope = Scope {
        pool,
        request: &request,
        attempt: &fresh,
        constraints: &constraints,
        now,
    };
    if let Some(better) = scope.outranked_by(account, None, None) {
        return Eligibility::OutrankedByPriority(better.id);
    }
    if pool.current(account.provider) == Current::Chosen(account.id) {
        return Eligibility::Eligible;
    }
    match scope.sooner_reset(account, None, None) {
        Some(sooner) => Eligibility::OutrankedByReset(sooner.id),
        None => Eligibility::Eligible,
    }
}

/// Returns whether an early stream failure on `account` would fail over to
/// another account instead of relaying the error to the client.
///
/// True when the attempt's stream detour is unspent, the attempt is not a
/// usage-credits recheck, retries remain, and another unpaused account can
/// serve the request. Matches the exact condition checked by
/// [`learn`](fn@crate::learn) for [`Head::StreamFailed`](crate::Head::StreamFailed)
/// so callers buffer a stream's opening events only when failover is possible.
#[must_use]
pub fn has_detour(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    account: AccountId,
    now: Time,
) -> bool {
    stream_detour(pool, request, attempt, account, now).is_some()
}

/// Remaining conversations or in-flight work draining off `account`: the
/// maximum of live conversation placements, slots awaiting a reply head, and
/// caller-tracked open requests (`activity_open`). Zero means the account is
/// safe to disable or remove.
#[must_use]
pub fn cordon_remaining(pool: &Pool, account: AccountId, activity_open: u32, now: Time) -> u32 {
    let placed = pool.conversations().placed_on(account, now);
    let waiting = pool.account(account).map_or(0, |a| a.pace().waiting());
    placed.max(waiting).max(activity_open)
}

/// Active reservations across the pool at `now`, oldest first.
#[must_use]
pub fn active_reservations(pool: &Pool, now: Time) -> Vec<ActiveReservation> {
    pool.rules().active_reservations(now)
}
