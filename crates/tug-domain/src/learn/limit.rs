//! HTTP 429 rate-limit handling for [`Head::RateLimited`](crate::Head::RateLimited).
//!
//! Refused 5-hour or shared weekly windows rest the account and fail over.
//! Other 429s pause the account, detour once, and then wait inline or return
//! 429 to the client.

use std::time::Duration;

use crate::account::{Account, Health};
use crate::changes::Event;
use crate::decision::{Next, Reply};
use crate::id::Text;
use crate::learn::Learning;
use crate::outcome::RateLimit;
use crate::quota::{Readings, Stated};
use crate::request::{Directed, DirectedHow, TriedWhy};
use crate::settings::{
    ABSORB_MAX, BARE_RETRY_DELAY, LIMIT_SECONDS, REST_SECONDS, RETRY_AFTER_DEFAULT,
};
use crate::time::Time;

/// Which window a 429 refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spent {
    /// None: a per-minute limit.
    No,
    /// The 5-hour or the shared weekly window: the whole account is spent.
    Shared,
    /// Fable's dedicated weekly window alone (the account still serves other
    /// models).
    Fable,
    /// A named Codex model-family weekly bucket alone: rotates this request
    /// without resting the whole account.
    CodexFamily,
}

impl Spent {
    /// What `readings` say was refused.
    fn of(readings: &Readings) -> Spent {
        let rejected = |stated: Stated| stated.rejected == Some(true);
        if rejected(readings.five_hour) || rejected(readings.weekly) {
            Spent::Shared
        } else if rejected(readings.fable) {
            Spent::Fable
        } else if readings.codex.as_deref().is_some_and(|c| c.family_rejected) {
            Spent::CodexFamily
        } else {
            Spent::No
        }
    }
}

/// Handles an HTTP 429 response.
///
/// Non-retryable 429s that refused no quota window are relayed untouched.
/// Account-limited and bare 429s run through quota rest, pause, detour,
/// fresh-egress retry, and inline wait or refusal handling.
pub(super) fn rate_limited(learning: &mut Learning<'_>, limit: &RateLimit) -> Next {
    match limit {
        RateLimit::NotRetryable => learning.relay(),
        RateLimit::Limited {
            readings,
            retry_after,
        } => limited(learning, readings, *retry_after),
        RateLimit::Bare { message } => limited_flow(learning, None)
            .or_else(|| fresh_egress_retry(learning))
            .unwrap_or_else(|| bare(learning, message.as_ref())),
    }
}

/// Handles a rate-limited 429 carrying quota or retry headers.
fn limited(learning: &mut Learning<'_>, readings: &Readings, retry_after: Option<i64>) -> Next {
    let retry = retry_after.unwrap_or(RETRY_AFTER_DEFAULT);
    if let Some(next) = refused_window(learning, Spent::of(readings), retry) {
        return next;
    }
    let retry = retry.clamp(LIMIT_SECONDS.0, LIMIT_SECONDS.1);
    if let Some(next) = limited_flow(learning, Some(retry)) {
        return next;
    }
    if let Some(next) = fresh_egress_retry(learning) {
        return next;
    }
    // Absorb short per-minute waits inline on the same account without marking
    // it tried, so admission holds the request until the pause clears.
    if retry <= ABSORB_MAX && learning.resend_left() {
        learning.attempt.spend();
        return Next::Choose {
            after: Some(seconds(retry)),
        };
    }
    Next::Answer(Reply::RateLimited {
        retry_after: u32::try_from(retry).unwrap_or(u32::MAX),
    })
}

/// Shared per-minute 429 flow: optional account pause, recheck bailout, and
/// single-request sibling detour.
///
/// Bare 429s pass `pause = None` because the account itself is healthy. A
/// usage-credits recheck records the pause but does not wait or retry again.
fn limited_flow(learning: &mut Learning<'_>, pause: Option<i64>) -> Option<Next> {
    if let Some(retry) = pause {
        self::pause(learning, retry);
    }
    if learning.attempt.rechecks_credits() {
        return Some(learning.again());
    }
    hop(learning)
}

/// Handles a 429 that rejected a quota window while retries remain (or during a
/// usage-credits recheck).
///
/// A shared window rests the account for `retry` clamped to 1..=3600 seconds.
/// Dedicated family refusals do not rest the whole account because stored
/// readings keep only that family off it. Falls through to per-minute handling
/// if no retries remain.
fn refused_window(learning: &mut Learning<'_>, spent: Spent, retry: i64) -> Option<Next> {
    let why = match spent {
        Spent::No => return None,
        Spent::Shared => TriedWhy::Quota,
        Spent::Fable => TriedWhy::FableQuota,
        Spent::CodexFamily => TriedWhy::CodexFamilyQuota,
    };
    if !learning.resend_left() && !learning.attempt.rechecks_credits() {
        return None;
    }
    if spent == Spent::Shared {
        let hold = retry.clamp(REST_SECONDS.0, REST_SECONDS.1);
        learning.write(|account, now, events| rest(account, hold, now, events));
    }
    Some(learning.move_on(why))
}

/// Rests `account` for `hold` seconds from `now`, preserving [`Health::Error`]
/// so an in-flight 429 cannot downgrade a permanent error into a temporary
/// rest.
fn rest(account: &mut Account, hold: i64, now: Time, events: &mut Vec<Event>) -> bool {
    if let Health::Error(_) = account.health {
        return false;
    }
    let until = now + seconds(hold);
    account.health = Health::Resting { until, since: now };
    events.push(Event::Resting {
        account: account.id,
        until,
    });
    true
}

/// Pauses `account` for up to one minute so admission holds new bursts off it,
/// scheduling a storm ramp when the pause ends.
///
/// Only extends an existing pause and leaves account health unchanged so
/// routing continues offering the account.
fn pause(learning: &mut Learning<'_>, retry: i64) {
    let ramp = learning.pool.settings.ramp().enabled();
    let now = learning.now;
    let account_id = learning.receipt.account;
    let throttled_load = f64::from(learning.receipt.admitted_load);
    if learning.pool.account(account_id).is_none() {
        return;
    }
    // Upstream refused this account at `admitted_load`.
    learning
        .pool
        .concurrency
        .note_throttled(account_id, throttled_load);
    let Some(account) = learning.pool.account_mut(account_id) else {
        return;
    };
    let ends = now + seconds(retry.min(ABSORB_MAX));
    let until = account.pace.paused_until.map_or(ends, |old| old.max(ends));
    let extended = account.pace.paused_until != Some(until);
    account.pace.paused_until = Some(until);
    if ramp {
        account.pace.ramp_from = Some(until);
    }
    if extended {
        learning.changes.events.push(Event::Paused {
            account: account.id,
            until,
        });
    }
}

/// Takes at most one per-minute detour to an untried, unpaused sibling account
/// without moving the pool's current cursor.
///
/// Limits detours to one because a second rate limit likely reflects an
/// egress-IP limit rather than an account-specific limit.
fn hop(learning: &mut Learning<'_>) -> Option<Next> {
    if learning.attempt.rate_hop_used || !learning.resend_left() {
        return None;
    }
    let to = learning.detour()?;
    learning.attempt.rate_hop_used = true;
    Some(learning.go_around(to, TriedWhy::RateLimited))
}

/// Handles a bare 429 with no rate-limit headers by retrying once after a short
/// delay, then returning [`Reply::BareRateLimit`] with no `retry-after`.
///
/// After a prior detour, directs the retry to the detoured account to avoid
/// shifting the pool cursor.
fn bare(learning: &mut Learning<'_>, message: Option<&Text>) -> Next {
    if learning.attempt.bare_retry_used || !learning.resend_left() {
        return Next::Answer(Reply::BareRateLimit {
            message: message.cloned(),
        });
    }
    learning.attempt.bare_retry_used = true;
    if learning.attempt.rate_hop_used {
        learning.attempt.directed = Some(Directed {
            account: learning.receipt.account,
            how: DirectedHow::SameAccount,
        });
    }
    learning.attempt.spend();
    Next::Choose {
        after: Some(BARE_RETRY_DELAY),
    }
}

/// Immediate fresh-egress retry on the same account: takes precedence over
/// inline wait and bare-429 delay after the single sibling detour has been
/// tried or could not run.
fn fresh_egress_retry(learning: &mut Learning<'_>) -> Option<Next> {
    if !learning.attempt.fresh_egress_available || !learning.resend_left() {
        return None;
    }
    learning.attempt.fresh_egress_available = false;
    learning.attempt.switched_to_fresh_egress = true;
    if learning.attempt.rate_hop_used {
        learning.attempt.directed = Some(Directed {
            account: learning.receipt.account,
            how: DirectedHow::SameAccount,
        });
    }
    learning.attempt.spend();
    Some(Next::Choose { after: None })
}

/// `seconds` seconds, which the rules have already made positive.
fn seconds(seconds: i64) -> Duration {
    Duration::from_secs(u64::try_from(seconds).unwrap_or(0))
}
