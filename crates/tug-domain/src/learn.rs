//! Learning from upstream outcomes (`learn`) and deciding the next step for a
//! request.

mod limit;
mod refusal;

#[cfg(test)]
mod tests;

use std::time::Duration;

use crate::account::{Account, ErrorCode, Health, RefusalCode};
use crate::admit::free;
use crate::advance::advance;
use crate::changes::{Changes, Event, Record, RestEndedHow};
use crate::decide::rank::{AlternatePick, Scope};
use crate::decision::{Next, RenewalFailed, Reply, UnrenewedAccount};
use crate::fallback::note_fallback;
use crate::id::{AccountId, Link, Text};
use crate::outcome::{CreditsScope, Head, NotRenewed, Outcome, RateLimit, Receipt};
use crate::pool::Pool;
use crate::quota::{Readings, paused, quota_unblocked, store};
use crate::request::{Attempt, Directed, DirectedHow, Request, TriedWhy};
use crate::settings::{Thresholds, UNRENEWED_RETRY};
use crate::time::Time;

/// Records what `outcome` taught at `now` and returns what `request` should do
/// next.
///
/// Quota headers from a reply are stored before running [`advance`] so a new
/// window reading overwrites an expired one without falsely triggering a reset
/// transition. Any non-429 reply ends an active quota rest on its account.
///
/// Outcome handling then applies the specific failure or completion rule:
/// - A refused shared quota window rests the account and fails over.
/// - A per-minute limit pauses the account, detours once, and then waits or
///   answers with 429.
/// - A 5xx response or early stream failure detours once to another account.
/// - Account, credential, entitlement, model, billing, or usage-credits
///   refusals update account error or cooldown state and fail over.
/// - A completed 2xx request clears only refusals armed at or before its
///   admission epoch.
///
/// `attempt` tracks tried accounts, retry budget (bounded by pool account
/// count), one-shot detours, and token renewal failures. `learn` never moves a
/// provider's current account cursor, and replies from removed accounts write
/// nothing to the pool while still driving the request's next step.
///
/// [`Outcome::Head`] consumes the [`Sent`](crate::Sent) slot returned by
/// [`admit`](fn@crate::admit) by value so each slot is released exactly once.
/// Callers with no head to report (never sent or client disconnected early)
/// return the slot with [`release`](fn@crate::release) instead.
#[must_use = "the next step says what the request does, and the changes must be saved"]
pub fn learn(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    outcome: Outcome,
    now: Time,
) -> (Next, Changes) {
    match outcome {
        Outcome::NotRenewed { account, cause } => not_renewed(pool, attempt, account, &cause, now),
        Outcome::Head { sent, head } => {
            let mut learning = Learning {
                pool,
                request,
                attempt,
                receipt: sent.receipt,
                now,
                changes: Changes::default(),
            };
            let next = learning.head(&head);
            (next, learning.changes)
        }
        Outcome::Completed { receipt } => completed(pool, request, receipt),
    }
}

/// Shared context while processing a single [`Outcome::Head`].
struct Learning<'a> {
    pool: &'a mut Pool,
    request: &'a Request,
    attempt: &'a mut Attempt,
    /// Admission receipt whose dispatch slot is being returned.
    receipt: Receipt,
    now: Time,
    changes: Changes,
}

impl Learning<'_> {
    fn head(&mut self, head: &Head) -> Next {
        // Free the dispatch slot and teach the concurrency learner on `< 400`.
        if head_is_success(head) {
            self.pool
                .concurrency
                .note_success(self.receipt.account, f64::from(self.receipt.admitted_load));
        }
        free(self.pool, self.receipt.account);
        self.prepare(head);
        match head {
            Head::Answered { status, .. } => self.answered(*status),
            Head::RateLimited(limit) => limit::rate_limited(self, limit),
            Head::Unauthorized { renewable, .. } => refusal::unauthorized(self, *renewable),
            Head::Forbidden { denial, .. } => refusal::forbidden(self, denial),
            Head::AccountRefused { refusal, .. } => refusal::account_refused(self, refusal),
            Head::ModelUnsupported { model, detail, .. } => {
                refusal::model_unsupported(self, model, detail.as_ref())
            }
            Head::CreditsRequired { forbidden, scope } => {
                refusal::credits_required(self, *forbidden, scope)
            }
            Head::BillingRefused => refusal::billing_refused(self),
            Head::StreamFailed { .. } => self.stream_failed(),
            Head::TransportFailed { transient } => self.transport_failed(*transient),
            Head::RoutingFailed => self.routing_failed(),
        }
    }

    /// Applies head-level quota readings, clears resolved rests and cooldowns,
    /// defers failed credits rechecks, and runs [`advance`].
    fn prepare(&mut self, head: &Head) {
        let deferred = self.defer_order(head);
        let request = self.request;
        let models = [request.model.as_ref(), request.advisor.as_ref()];
        let now = self.now;
        let thresholds = *self.pool.settings.thresholds();
        // Accounts removed while the request was in flight take no write.
        if let Some(account) = self.pool.account_mut(self.receipt.account) {
            store_head_quota(
                account,
                head,
                request.model.as_ref(),
                &thresholds,
                now,
                &mut self.changes,
            );
            let success = head_is_success(head);
            let billing_cleared =
                request.completion && success && account.billing_until.take().is_some();
            // Any HTTP reply proves this account's routing proxy is reachable.
            if !matches!(head, Head::TransportFailed { .. } | Head::RoutingFailed) {
                account.clear_routing_failed(&mut self.changes.unblocked);
            }
            // Any `< 400` reply clears an API-key 401 cooldown and resets its
            // escalation counter.
            if success {
                account.clear_credential_rejected(&mut self.changes.unblocked);
            }
            let rest_ended = ends_rest(head) && end_rest(account, &mut self.changes.events);
            let deferred_moved =
                deferred.is_some_and(|order| account.defer_credits(models, order, now));
            if billing_cleared || rest_ended {
                self.changes.unblocked.mark_shared();
            }
            if billing_cleared || rest_ended || deferred_moved {
                self.changes.records.push(Record::rests_of(account));
            }
        }
        // Run `advance` after storing readings so a fresh window overwrites an
        // expired one without falsely raising the 5-hour reset flag.
        self.changes.append(advance(self.pool, now));
    }

    /// Allocates a new recheck order when a usage-credits recheck did not serve
    /// so the holds it checked move to the back of the queue.
    fn defer_order(&mut self, head: &Head) -> Option<u64> {
        if !self.attempt.rechecks_credits() || !defers(head) {
            return None;
        }
        let models = [self.request.model.as_ref(), self.request.advisor.as_ref()];
        let account = self.pool.account(self.receipt.account)?;
        account
            .defers_credits(models, self.now)
            .then(|| self.pool.next_order())
    }

    /// Handles [`Head::Answered`].
    ///
    /// Detours once around a 5xx response using a dedicated server-error hop
    /// flag. Relays `< 500` responses and any second 5xx directly to the client.
    fn answered(&mut self, status: u16) -> Next {
        if status < 400 {
            self.confirm_stay();
            return self.relay();
        }
        if status < 500 {
            return self.relay();
        }
        if self.attempt.rechecks_credits() {
            return self.again();
        }
        if !self.attempt.server_hop_used
            && self.resend_left()
            && let Some(to) = self.detour()
        {
            self.attempt.server_hop_used = true;
            return self.go_around(to, TriedWhy::ServerError);
        }
        self.relay()
    }

    /// Handles [`Head::StreamFailed`], taking one stream-failure detour when
    /// another unpaused account is available, or relaying the failure head.
    fn stream_failed(&mut self) -> Next {
        let Some(pick) = stream_detour_pick(
            self.pool,
            self.request,
            self.attempt,
            self.receipt.account,
            self.now,
        ) else {
            self.confirm_stay();
            return self.relay();
        };
        let to = self.commit_detour(pick);
        self.attempt.stream_hop_used = true;
        self.go_around(to, TriedWhy::StreamFailed)
    }

    /// Handles [`Head::TransportFailed`].
    ///
    /// Cuts the client connection on transient network failures that would
    /// affect other accounts too. Otherwise skips this account for the current
    /// request without marking its credentials bad.
    fn transport_failed(&mut self, transient: bool) -> Next {
        if self.attempt.rechecks_credits() {
            return self.again();
        }
        if transient {
            return Next::Cut;
        }
        if self.resend_left() {
            return self.move_on(TriedWhy::Transport);
        }
        Next::Answer(Reply::UpstreamFailed)
    }

    /// Handles [`Head::RoutingFailed`]: arms a 30-second routing cooldown
    /// without marking the account in [`Health::Error`] and fails over.
    fn routing_failed(&mut self) -> Next {
        if let Some(account) = self.pool.account_mut(self.receipt.account) {
            account.mark_routing_failed(self.now, &mut self.changes.events);
        }
        if self.attempt.rechecks_credits() {
            return self.again();
        }
        if self.resend_left() {
            return self.move_on(TriedWhy::Transport);
        }
        Next::Answer(Reply::UpstreamFailed)
    }

    fn relay(&self) -> Next {
        Next::Relay(self.receipt)
    }

    /// Confirms a `< 400` stay on the serving account, settling any held
    /// rollover escape.
    fn confirm_stay(&mut self) {
        if let Some(carried) = self.attempt.carried_gen {
            self.pool.confirm_stay(
                self.receipt.account,
                carried,
                self.request.conversation.as_ref(),
                self.request.provider,
                self.now,
            );
        }
    }

    fn resend_left(&self) -> bool {
        self.attempt.resend_left(self.pool.accounts.len())
    }

    /// Picks an unpaused alternate account to detour around the current one.
    fn detour(&mut self) -> Option<AccountId> {
        let pick = detour_pick(
            self.pool,
            self.request,
            self.attempt,
            self.receipt.account,
            self.now,
        )?;
        Some(self.commit_detour(pick))
    }

    /// Records a fallback episode (`hop_only = true`, no cursor move, no ramp)
    /// when a detour hops onto extra-usage fallback.
    fn commit_detour(&mut self, pick: AlternatePick) -> AccountId {
        if let AlternatePick::Fallback(fb) = pick {
            let _ = note_fallback(
                self.pool,
                self.request.provider,
                fb,
                self.request.model.as_ref(),
                self.request.advisor.as_ref(),
                true,
                &mut self.changes,
            );
        }
        pick.account()
    }

    /// Directs the next `decide` call onto `to` as a detour around the current
    /// account.
    fn go_around(&mut self, to: AccountId, why: TriedWhy) -> Next {
        self.attempt.directed = Some(Directed {
            account: to,
            how: DirectedHow::Detour,
        });
        self.move_on(why)
    }

    /// Marks the current account tried, spends a retry, and chooses again.
    fn move_on(&mut self, why: TriedWhy) -> Next {
        self.attempt.mark(self.receipt.account, why);
        self.again()
    }

    /// Spends a retry and chooses again without marking the current account
    /// tried.
    fn again(&mut self) -> Next {
        self.attempt.spend();
        Next::Choose { after: None }
    }

    /// Applies an account rest/error mutation if the account is still in the
    /// pool, emitting a [`Record::Rests`] when `write` reports a change.
    fn write(&mut self, write: impl FnOnce(&mut Account, Time, &mut Vec<Event>) -> bool) {
        let Some(account) = self.pool.account_mut(self.receipt.account) else {
            return;
        };
        if write(account, self.now, &mut self.changes.events) {
            self.changes.records.push(Record::rests_of(account));
        }
    }
}

/// Stores quota readings from a reply head on `account` and records resulting
/// quota, plan, model-denial, and unblock updates.
fn store_head_quota(
    account: &mut Account,
    head: &Head,
    model: Option<&crate::model::Model>,
    thresholds: &Thresholds,
    now: Time,
    changes: &mut Changes,
) {
    let Some((readings, status)) = stated(head) else {
        return;
    };
    let before = account.quota.clone();
    let effect = store(account, readings, status, model, now);
    if effect.quota_changed {
        changes.records.push(Record::quota_of(account));
        changes
            .unblocked
            .merge(quota_unblocked(thresholds, account, &before));
    }
    if effect.plan_changed {
        changes.records.push(Record::Plan {
            account: account.id,
            plan: account.plan.clone(),
        });
    }
    if effect.denials_cleared {
        changes.events.push(Event::ModelDenialsCleared {
            account: account.id,
        });
        changes.records.push(Record::rests_of(account));
        if effect.denials_unblocked {
            changes.unblocked.mark_shared();
        }
    }
}

/// Returns whether `head` arrived with an HTTP status below 400.
fn head_is_success(head: &Head) -> bool {
    match head {
        Head::Answered { status, .. } => *status < 400,
        Head::StreamFailed { .. } => true,
        Head::RateLimited(_)
        | Head::Unauthorized { .. }
        | Head::Forbidden { .. }
        | Head::AccountRefused { .. }
        | Head::ModelUnsupported { .. }
        | Head::CreditsRequired { .. }
        | Head::BillingRefused
        | Head::TransportFailed { .. }
        | Head::RoutingFailed => false,
    }
}

/// Extracts storable quota readings and HTTP status from `head`.
///
/// Request-scoped 429s (`NotRetryable` and `Bare`), usage-credits refusals,
/// billing refusals, and transport/routing failures carry no storable readings.
fn stated(head: &Head) -> Option<(&Readings, u16)> {
    match head {
        Head::Answered { status, readings } => Some((readings, *status)),
        Head::RateLimited(limit) => match limit {
            RateLimit::Limited { readings, .. } => Some((readings, 429)),
            RateLimit::NotRetryable | RateLimit::Bare { .. } => None,
        },
        Head::Unauthorized { readings, .. } => Some((readings, 401)),
        Head::Forbidden { readings, .. } => Some((readings, 403)),
        Head::AccountRefused { readings, .. } | Head::ModelUnsupported { readings, .. } => {
            Some((readings, 400))
        }
        Head::StreamFailed { readings } => Some((readings, 200)),
        Head::CreditsRequired { .. }
        | Head::BillingRefused
        | Head::TransportFailed { .. }
        | Head::RoutingFailed => None,
    }
}

/// Returns whether a non-429 reply head proves an active quota rest no longer
/// binds.
fn ends_rest(head: &Head) -> bool {
    match head {
        Head::Answered { .. }
        | Head::Unauthorized { .. }
        | Head::Forbidden { .. }
        | Head::AccountRefused { .. }
        | Head::ModelUnsupported { .. }
        | Head::StreamFailed { .. } => true,
        Head::RateLimited(_)
        | Head::CreditsRequired { .. }
        | Head::BillingRefused
        | Head::TransportFailed { .. }
        | Head::RoutingFailed => false,
    }
}

/// Returns whether a reply head leaves a usage-credits recheck unserved so its
/// holds rotate to the back of the recheck queue.
fn defers(head: &Head) -> bool {
    match head {
        Head::Answered { status, .. } => *status != 200,
        Head::CreditsRequired { scope, .. } => match scope {
            CreditsScope::Request => true,
            CreditsScope::Family { .. } => false,
        },
        Head::StreamFailed { .. } => false,
        Head::RateLimited(_)
        | Head::Unauthorized { .. }
        | Head::Forbidden { .. }
        | Head::AccountRefused { .. }
        | Head::ModelUnsupported { .. }
        | Head::BillingRefused
        | Head::TransportFailed { .. }
        | Head::RoutingFailed => true,
    }
}

/// Clears a quota rest on `account`, leaving [`Health::Error`] untouched.
fn end_rest(account: &mut Account, events: &mut Vec<Event>) -> bool {
    let Health::Resting { .. } = account.health else {
        return false;
    };
    account.health = Health::Ok;
    events.push(Event::RestEnded {
        account: account.id,
        how: RestEndedHow::Replied,
    });
    true
}

/// Handles [`Outcome::NotRenewed`].
///
/// An expired token that could not be renewed is never dispatched upstream.
/// Refused grants put the account into [`Health::Error`] and fail over while
/// retries remain. Otherwise returns an HTTP 503 [`Reply::Unrenewed`]. Every
/// failure is recorded on `attempt` for error reporting.
///
/// When a 401 forced the first renewal on an account, that 401 already spent a
/// retry: a refused grant moves on without spending another retry, while a
/// temporarily held renewal leaves the account selectable once more before a
/// second 401 skips it.
fn not_renewed(
    pool: &mut Pool,
    attempt: &mut Attempt,
    account: AccountId,
    cause: &NotRenewed,
    now: Time,
) -> (Next, Changes) {
    let forced = attempt.reauthed.contains(&account) && attempt.renewal(account).is_none();
    attempt.note_renewal(account, cause);
    let mut changes = Changes::default();
    if matches!(cause, NotRenewed::RoutingFailed) {
        let until = pool
            .account_mut(account)
            .map(|found| found.mark_routing_failed(now, &mut changes.events));
        if forced {
            attempt.mark(account, TriedWhy::Transport);
            return (Next::Choose { after: None }, changes);
        }
        if attempt.resend_left(pool.accounts.len()) {
            attempt.mark(account, TriedWhy::Transport);
            attempt.spend();
            return (Next::Choose { after: None }, changes);
        }
        return unrenewed_on(pool, attempt, account, until, now, changes);
    }
    let refused_grant = fail_grant(pool, account, cause, now, &mut changes);
    match (refused_grant, forced) {
        (true, true) => {
            attempt.mark(account, TriedWhy::Errored);
            (Next::Choose { after: None }, changes)
        }
        (false, true) => (Next::Choose { after: None }, changes),
        (true, false) if attempt.resend_left(pool.accounts.len()) => {
            attempt.mark(account, TriedWhy::Errored);
            attempt.spend();
            (Next::Choose { after: None }, changes)
        }
        (true, false) => unrenewed_on(pool, attempt, account, None, now, changes),
        (false, false) => {
            let until = match cause {
                NotRenewed::Held { until, .. } => *until,
                NotRenewed::GrantRefused { .. }
                | NotRenewed::OnHold { .. }
                | NotRenewed::RoutingFailed => None,
            };
            unrenewed_on(pool, attempt, account, until, now, changes)
        }
    }
}

/// Arms the 30-second routing cooldown on `account` outside a request head (for
/// example, when a proactive token refresh or probe fails to reach its
/// per-account routing proxy). Never marks the account in error.
#[must_use = "the changes must be sent"]
pub fn mark_routing_failed(pool: &mut Pool, account: AccountId, now: Time) -> Changes {
    let mut changes = Changes::default();
    if let Some(found) = pool.account_mut(account) {
        found.mark_routing_failed(now, &mut changes.events);
    }
    changes
}

/// Marks `account` as in [`Health::Error`] at `now` when a background refresh
/// or startup credential load fails outside any client request.
///
/// Applies the same error transition as [`Outcome::NotRenewed`] without
/// touching any request [`Attempt`]. [`NotRenewed::GrantRefused`] records
/// [`ErrorCode::RefreshRejected`], and [`NotRenewed::OnHold`] records
/// [`RefusalCode::AccountOnHold`]. Temporary holds ([`NotRenewed::Held`]) and
/// routing failures change nothing here, and repeated reports of the same error
/// are idempotent. Accounts no longer in the pool are ignored.
#[must_use = "the changes must be saved and sent"]
pub fn login_lost(pool: &mut Pool, account: AccountId, cause: &NotRenewed, now: Time) -> Changes {
    let mut changes = Changes::default();
    fail_grant(pool, account, cause, now, &mut changes);
    changes
}

/// Transitions `account` into [`Health::Error`] on a refused OAuth grant and
/// returns whether the grant was permanently refused.
fn fail_grant(
    pool: &mut Pool,
    account: AccountId,
    cause: &NotRenewed,
    now: Time,
    changes: &mut Changes,
) -> bool {
    let (code, detail, link) = match cause {
        NotRenewed::GrantRefused { detail } => (ErrorCode::RefreshRejected, detail.clone(), None),
        NotRenewed::OnHold { appeal } => {
            let code = ErrorCode::Refused(RefusalCode::AccountOnHold);
            (code, on_hold(appeal), Some(appeal.clone()))
        }
        NotRenewed::Held { .. } | NotRenewed::RoutingFailed => return false,
    };
    if let Some(found) = pool.account_mut(account)
        && found.fail(code, detail, link, now, &mut changes.events)
    {
        changes.records.push(Record::rests_of(found));
    }
    true
}

/// Marks `account` as unrenewed until `retry_at` and either chooses another
/// account or returns the pool's 503 [`Reply::Unrenewed`].
fn unrenewed_on(
    pool: &Pool,
    attempt: &mut Attempt,
    account: AccountId,
    retry_at: Option<Time>,
    now: Time,
    changes: Changes,
) -> (Next, Changes) {
    attempt.mark(account, TriedWhy::Unrenewed { retry_at });
    if attempt.resend_left(pool.accounts.len()) {
        attempt.spend();
        return (Next::Choose { after: None }, changes);
    }
    (Next::Answer(unrenewed(pool, attempt, now)), changes)
}

/// Builds the truncated error detail for an account-on-hold grant refusal.
fn on_hold(appeal: &Link) -> Text {
    let sentence = format!("{ON_HOLD} {appeal}");
    Text::new(&sentence).unwrap_or_else(|| Text::ours(ON_HOLD))
}

/// The start of [`on_hold`]'s sentence.
const ON_HOLD: &str = "Your account is on hold and can't use Claude Code. View details or appeal:";

/// The pool's 503 for the accounts whose token could not be renewed: the
/// longest wait among them until a renewal may be tried, rounded up to whole
/// seconds, or 30 seconds when none has a time, and why each renewal failed. An
/// account that left the pool meanwhile has no name to give and is left out.
pub(crate) fn unrenewed(pool: &Pool, attempt: &Attempt, now: Time) -> Reply {
    let mut longest = Duration::ZERO;
    let mut accounts = Vec::new();
    for tried in &attempt.tried {
        let TriedWhy::Unrenewed { retry_at } = tried.why else {
            continue;
        };
        if let Some(at) = retry_at {
            longest = longest.max(at - now);
        }
        let Some(account) = pool.account(tried.account) else {
            continue;
        };
        // An account is marked unrenewed only after its failure is noted, so
        // the fallback is never taken.
        let failed = attempt
            .renewal(account.id)
            .map_or(RenewalFailed::Held { status: None }, |cause| {
                renewal_failed(account, cause)
            });
        accounts.push(UnrenewedAccount {
            name: account.name.clone(),
            failed,
        });
    }
    let wait = if longest.is_zero() {
        UNRENEWED_RETRY
    } else {
        longest
    };
    let seconds = wait.as_millis().div_ceil(1000);
    Reply::Unrenewed {
        retry_after: u32::try_from(seconds).unwrap_or(u32::MAX),
        accounts,
    }
}

/// Formats a renewal failure for pool replies.
///
/// A refused grant instructs the operator to sign in again unless the provider
/// explicitly refused the account itself. An account-on-hold grant includes its
/// appeal link.
pub(crate) fn renewal_failed(account: &Account, cause: &NotRenewed) -> RenewalFailed {
    match cause {
        NotRenewed::GrantRefused { detail } => {
            let refused = matches!(
                &account.health,
                Health::Error(reason) if matches!(reason.code(), ErrorCode::Refused(_))
            );
            let detail = detail.clone();
            if refused {
                RenewalFailed::Refused { detail }
            } else {
                RenewalFailed::SignIn { detail }
            }
        }
        NotRenewed::OnHold { appeal } => RenewalFailed::Refused {
            detail: on_hold(appeal),
        },
        NotRenewed::Held { status, .. } => RenewalFailed::Held { status: *status },
        NotRenewed::RoutingFailed => RenewalFailed::Held { status: None },
    }
}

/// Picks an unpaused alternate account around `account`.
fn detour_pick(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    account: AccountId,
    now: Time,
) -> Option<AlternatePick> {
    let crate::rules::Constraints::Active(constraints) = crate::rules::resolve(pool, request, now)
    else {
        return None;
    };
    let scope = Scope {
        pool,
        request,
        attempt,
        constraints: &constraints,
        now,
    };
    let pick = scope.alternate_with_fallback(&[account])?;
    let alt = pool.account(pick.account())?;
    (!paused(alt, now)).then_some(pick)
}

fn stream_detour_pick(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    account: AccountId,
    now: Time,
) -> Option<AlternatePick> {
    let open = !attempt.stream_hop_used
        && !attempt.rechecks_credits()
        && attempt.resend_left(pool.accounts.len());
    if !open {
        return None;
    }
    detour_pick(pool, request, attempt, account, now)
}

/// Returns the alternate account an early stream failure on `account` would
/// detour to, or `None` if the failure would be relayed to the client.
///
/// Shared between [`Head::StreamFailed`] and [`has_detour`](fn@crate::has_detour).
pub(crate) fn stream_detour(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    account: AccountId,
    now: Time,
) -> Option<AccountId> {
    stream_detour_pick(pool, request, attempt, account, now).map(AlternatePick::account)
}

/// Handles [`Outcome::Completed`], clearing entitlement records, model denials,
/// and usage-credits holds armed at or before the request's admission epoch.
fn completed(pool: &mut Pool, request: &Request, receipt: Receipt) -> (Next, Changes) {
    let mut changes = Changes::default();
    if let Some(account) = pool.account_mut(receipt.account) {
        let events = &mut changes.events;
        let unblocked = &mut changes.unblocked;
        let mut rests = account.clear_entitlement(receipt.entitlement_epoch, events, unblocked);
        rests |= account.clear_model_denied(
            request.model.as_ref().map(crate::model::Model::id),
            receipt.model_denial_epoch,
            events,
            unblocked,
        );
        rests |= account.clear_credits(
            request.model.as_ref(),
            receipt.credits_epoch,
            events,
            unblocked,
        );
        rests |= account.clear_credits(
            request.advisor.as_ref(),
            receipt.credits_epoch,
            events,
            unblocked,
        );
        if rests {
            changes.records.push(Record::rests_of(account));
        }
    }
    (Next::Done, changes)
}
