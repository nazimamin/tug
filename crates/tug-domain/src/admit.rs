//! Admission control: storm-control slot allocation and post-wait eligibility
//! re-checks before dispatching a request upstream.

use std::time::Duration;

use crate::account::{Account, Health, Pace};
use crate::advance::advance;
use crate::cap::cap_bars;
use crate::changes::Changes;
use crate::id::AccountId;
use crate::outcome::{Receipt, Sent};
use crate::pool::Pool;
use crate::reason::reason_for_recheck;
use crate::request::{Attempt, CreditsRecheck, Request, TriedWhy};
use crate::rules::{Constraints, resolve};
use crate::settings::Ramp;
use crate::time::Time;

/// What [`admit`] answered.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum Admit {
    /// A slot is taken: send the request, and give the slot back with
    /// exactly one [`Outcome::Head`](crate::Outcome::Head), or with
    /// [`release`] when the request has nothing to report. See [`Sent`] for
    /// the ways a request ends.
    Go(Sent),
    /// Ask again at `until`, or sooner when the pool changes, such as when
    /// another request on the account gets its head and frees a slot.
    Wait {
        /// When to ask again at the latest.
        until: Time,
    },
    /// The account can no longer take this request: call
    /// [`decide`](fn@crate::decide) again.
    Choose,
}

/// Acquires a dispatch slot on `account` for `request` at `now`, or returns
/// when to retry or re-select.
///
/// First runs [`advance`] at `now`. If `account` was removed or became
/// ineligible while waiting (such as an entitlement cooldown, error, credits
/// hold, model denial, rule change, cap, or billing cooldown), marks it tried
/// and returns [`Admit::Choose`]. Only an active entitlement cooldown spends a
/// retry budget slot because nothing was sent upstream for the other checks.
/// Newly armed quota rests are not re-checked here.
///
/// Next checks pacing: waits through any active per-minute pause (even when
/// storm control is disabled) and enforces the storm-control concurrency ramp
/// after an account starts taking traffic. With default ramp settings,
/// admission allows 1 concurrent request initially, adds 1 every 250 ms, and
/// removes the cap after 30 seconds.
#[must_use = "the answer says whether the request may go out, and the changes must be saved"]
pub fn admit(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    account: AccountId,
    now: Time,
) -> (Admit, Changes) {
    let changes = advance(pool, now);
    let refused = match pool.account(account) {
        None => Some((TriedWhy::Removed, false)),
        Some(found) => {
            changed(pool, request, attempt, found, now).map(|spend| (TriedWhy::Changed, spend))
        }
    };
    if let Some((why, spend)) = refused {
        attempt.mark(account, why);
        if spend {
            attempt.spend();
        }
        // A usage-credits recheck bounced before going upstream was never sent,
        // so restore `No` instead of burning the request's single recheck.
        if attempt.credits == CreditsRecheck::Out {
            attempt.credits = CreditsRecheck::No;
        }
        return (Admit::Choose, changes);
    }
    let ramp = *pool.settings.ramp();
    let active_sessions = pool.conversations.active_count_for(account, now);
    let answer = pool.account_mut(account).map_or(Admit::Choose, |found| {
        slot(found, &ramp, active_sessions, now)
    });
    (answer, changes)
}

/// Gives back the slot of a request that has nothing to report: it was never
/// sent, because the core's own queue for the upstream was full, or it ended
/// before its head with no head to learn from, because its client left. It
/// frees the slot and changes nothing else where no reply was read.
///
/// A request that was sent reports its head to [`learn`](fn@crate::learn)
/// instead, which frees the slot the same way and stores what the head
/// taught. Each slot is given back once, by one or the other.
pub fn release(pool: &mut Pool, sent: Sent) {
    free(pool, sent.receipt.account);
}

/// Frees one slot on `account`, never below zero, unless the account has left
/// the pool.
pub(crate) fn free(pool: &mut Pool, account: AccountId) {
    if let Some(found) = pool.account_mut(account) {
        found.pace.waiting = found.pace.waiting.saturating_sub(1);
    }
}

/// Checks whether `account` became ineligible for `request` before dispatch.
///
/// Returns `Some(true)` if bouncing back to `decide` should spend a retry
/// (active entitlement cooldown while retries remain), `Some(false)` if it
/// should re-choose without spending a retry (credits hold, model denial, cap,
/// error, rule exclusion, ineligible recheck, or billing cooldown), or `None`
/// if admission may proceed.
fn changed(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    account: &Account,
    now: Time,
) -> Option<bool> {
    let ahead = |until: Option<Time>| until.is_some_and(|until| until > now);
    let (model, advisor) = (request.model.as_ref(), request.advisor.as_ref());
    let Constraints::Active(constraints) = resolve(pool, request, now) else {
        return Some(false);
    };
    let hard_pinned = constraints.is_hard_pinned_account(account.id);
    let cooling = !hard_pinned && ahead(account.entitlement.as_ref().and_then(|e| e.until));
    if cooling && attempt.resend_left(pool.accounts.len()) {
        return Some(true);
    }
    let recheck = attempt.rechecks_credits();
    let disallowed = !account.allows_model(model);
    let errored = matches!(account.health, Health::Error(_));
    let cannot_recheck = recheck
        && reason_for_recheck(pool, account, model, advisor, Some(&constraints), now).is_some();
    let excluded_by_rule = !constraints.survives_rule_filters(account.id);
    let bucket_override = constraints.bucket_override.or_else(|| {
        crate::rules::resolve::standing_bucket_override(pool, account.provider, model, now)
    });
    let capped = cap_bars(
        pool,
        account,
        model,
        advisor,
        bucket_override,
        hard_pinned,
        recheck,
        now,
    );
    if disallowed
        || capped
        || errored
        || cannot_recheck
        || excluded_by_rule
        || ahead(account.billing_until)
    {
        return Some(false);
    }
    None
}

/// Acquires a pacing slot on `account` or returns the next wakeup time.
///
/// Always holds requests off an account during a per-minute pause, even when
/// storm-control ramping is disabled.
fn slot(account: &mut Account, ramp: &Ramp, active_sessions: u32, now: Time) -> Admit {
    if let Some(until) = account.pace.paused_until.filter(|until| *until > now) {
        return Admit::Wait { until };
    }
    let open =
        cap(&account.pace, ramp, now).is_none_or(|cap| f64::from(account.pace.waiting) < cap);
    if !open {
        let until = next_step(&account.pace, ramp, now);
        return Admit::Wait { until };
    }
    account.pace.waiting = account.pace.waiting.saturating_add(1);
    // Load at admission in the same unit adaptive scoring compares against the
    // learned concurrency cap: active sessions plus requests in flight.
    let admitted_load = active_sessions.saturating_add(account.pace.waiting);
    // The epochs as they are when the request goes out.
    Admit::Go(Sent {
        receipt: Receipt {
            account: account.id,
            entitlement_epoch: account.entitlement_epoch,
            credits_epoch: account.credits_epoch,
            model_denial_epoch: account.model_denial_epoch,
            admitted_load,
        },
    })
}

/// Returns the current storm-control concurrency cap at `now`, or `None` when
/// uncapped.
///
/// A ramp scheduled to begin after a pause starts in the future, which keeps
/// elapsed time at zero and holds the cap at `ramp.start()`.
fn cap(pace: &Pace, ramp: &Ramp, now: Time) -> Option<f64> {
    if !ramp.enabled() {
        return None;
    }
    let elapsed = now - pace.ramp_from?;
    if elapsed >= ramp.window() {
        return None;
    }
    Some(ramp.start() + steps(elapsed, ramp.every()) * ramp.step())
}

/// Returns the next timestamp when the ramp cap rises above `pace.waiting`,
/// clamped to the end of the ramp window and strictly after `now`.
fn next_step(pace: &Pace, ramp: &Ramp, now: Time) -> Time {
    let from = pace.ramp_from.unwrap_or(now);
    let taken = steps(now - from, ramp.every());
    // The cap after `k` steps is `start + k * step`, so the first `k` whose
    // cap is above `waiting` is `floor((waiting - start) / step) + 1`. It is
    // at least the next step, whatever rounding gives.
    let needed = ((f64::from(pace.waiting) - ramp.start()) / ramp.step()).floor() + 1.0;
    let k = needed.max(taken + 1.0);
    let offset = ramp.every().as_secs_f64() * k;
    let window = ramp.window();
    let offset = Duration::try_from_secs_f64(offset).map_or(window, |offset| offset.min(window));
    (from + offset).max(now + Duration::from_millis(1))
}

/// How many whole steps of length `every` fit in `elapsed`.
fn steps(elapsed: Duration, every: Duration) -> f64 {
    let whole = elapsed
        .as_nanos()
        .checked_div(every.as_nanos())
        .unwrap_or(0);
    // At most a window over a step, which no float rounds.
    whole as f64
}
