//! Account filtering, eligibility scoping, and candidate ranking for routing
//! walks and single-request detours.

use crate::account::Account;
use crate::band::{ranked_pressures, ranking_reset_for, top_pressure_band};
use crate::cap::family_cap_exceeded;
use crate::fallback::{FallbackPick, pick_fallback, preferred_fallback_pick};
use crate::id::AccountId;
use crate::model::{Bucket, Model};
use crate::pool::Pool;
use crate::quota::{credits_held, ranking_deadline_for};
use crate::reason::{Reason, reason_with_constraints};
use crate::request::{Attempt, Request};
use crate::rules::ActiveConstraints;
use crate::rules::resolve::standing_bucket_override;
use crate::settings::{AdvisorEligibility, SOONER_MARGIN};
use crate::time::Time;

/// Outcome of [`Scope::alternate_with_fallback`]: either a normal candidate or
/// a single-request fallback hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlternatePick {
    /// Normal candidate under its threshold.
    Normal(AccountId),
    /// Extra-usage fallback hop (`hop_only: true`, no cursor move, no ramp).
    Fallback(FallbackPick),
}

impl AlternatePick {
    pub(crate) fn account(self) -> AccountId {
        match self {
            AlternatePick::Normal(id) => id,
            AlternatePick::Fallback(pick) => pick.account,
        }
    }
}

/// One request at one moment: what every rule of the walk reads besides the
/// model and the advisor of its pass.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) pool: &'a Pool,
    pub(crate) request: &'a Request,
    pub(crate) attempt: &'a Attempt,
    pub(crate) constraints: &'a ActiveConstraints,
    pub(crate) now: Time,
}

impl<'a> Scope<'a> {
    /// The accounts of the request's provider, in config order. Every walk
    /// starts from them, so another provider's account is never a candidate.
    pub(crate) fn accounts(&self) -> impl Iterator<Item = &'a Account> + use<'a> {
        let provider = self.request.provider;
        self.pool
            .accounts
            .iter()
            .filter(move |account| account.provider == provider)
    }

    /// Returns whether the routing walk excludes `account` from every pass.
    pub(crate) fn excluded(&self, account: &Account) -> bool {
        self.base_excluded(account) || self.advisor_capped_excluded(account)
    }

    /// Exclusions independent of the advisor-cap preference check.
    fn base_excluded(&self, account: &Account) -> bool {
        account.provider != self.request.provider
            || self.attempt.tried(account.id).is_some()
            || (!self.constraints.is_hard_pinned() && self.advisor_held(account))
            || !self.constraints.survives_rule_filters(account.id)
    }

    /// Whether `account` holds a usage-credits hold for the request's advisor.
    pub(crate) fn advisor_held(&self, account: &Account) -> bool {
        credits_held(account, self.request.advisor.as_ref(), self.now)
    }

    /// Excludes an account whose advisor family bucket is capped (`max_usage`
    /// or `max_spend`) in both `Strict` and `Prefer` advisor modes whenever
    /// another non-excluded account can serve the executor model without
    /// hitting an advisor cap.
    fn advisor_capped_excluded(&self, account: &Account) -> bool {
        let Some(advisor) = self.request.advisor.as_ref() else {
            return false;
        };
        if self.constraints.is_hard_pinned() {
            return false;
        }
        let adv_bucket =
            standing_bucket_override(self.pool, account.provider, Some(advisor), self.now);
        if family_cap_exceeded(account, Some(advisor), adv_bucket).is_none() {
            return false;
        }
        let model = self.request.model.as_ref();
        self.accounts().any(|other| {
            !self.base_excluded(other)
                && family_cap_exceeded(other, Some(advisor), adv_bucket).is_none()
                && self.reason(other, model, None).is_none()
        })
    }

    /// The first reason `account` cannot serve `model` with `advisor` under
    /// the request's settled constraints.
    pub(crate) fn reason(
        &self,
        account: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Reason> {
        reason_with_constraints(
            self.pool,
            account,
            model,
            advisor,
            self.constraints,
            self.now,
        )
    }

    /// `avail`: `account` is not left out and can serve `model` with `advisor`.
    pub(crate) fn avail(
        &self,
        account: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> bool {
        !self.excluded(account) && self.reason(account, model, advisor).is_none()
    }

    /// `avail` restricted to accounts not marked last-resort by another
    /// holder's overflow reservation.
    pub(crate) fn avail_primary(
        &self,
        account: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> bool {
        self.avail(account, model, advisor) && !self.constraints.is_last_resort(account.id)
    }

    /// Whether some non-last-resort account that `avail`s has a lower priority
    /// number than `account`.
    pub(crate) fn outranked(
        &self,
        account: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> bool {
        self.outranked_by(account, model, advisor).is_some()
    }

    /// The first non-last-resort account in config order that outranks
    /// `account` by priority.
    pub(crate) fn outranked_by(
        &self,
        account: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        self.accounts().find(|other| {
            other.priority < account.priority && self.avail_primary(other, model, advisor)
        })
    }

    /// How far `advisor` reaches among the accounts `open` lets in: `of` counts
    /// those that can serve `model`, and `eligible` those of them that can
    /// serve `advisor` too. Returned as `(eligible, of)`.
    pub(crate) fn reach(
        &self,
        model: Option<&Model>,
        advisor: &Model,
        open: impl Fn(&Account) -> bool,
    ) -> (u32, u32) {
        self.accounts()
            .filter(|account| open(account) && self.reason(account, model, None).is_none())
            .fold((0, 0), |(eligible, of), account| {
                let serves = self.reason(account, model, Some(advisor)).is_none();
                (
                    eligible.saturating_add(u32::from(serves)),
                    of.saturating_add(1),
                )
            })
    }

    /// Returns the soonest-resetting same-priority primary account whose
    /// ranking deadline is more than [`SOONER_MARGIN`] earlier than `cur`'s,
    /// when `prefer_soonest_weekly_reset` is enabled.
    pub(crate) fn sooner_reset(
        &self,
        cur: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        if !self.pool.settings.prefer_soonest_weekly_reset() {
            return None;
        }
        let bucket = self.constraints.bucket_override;
        let mine = ranking_reset_for(self.pool, cur, model, bucket, self.now)?;
        self.accounts()
            .filter(|account| account.id != cur.id && account.priority == cur.priority)
            .filter(|account| self.avail_primary(account, model, advisor))
            .filter_map(|account| {
                Some((
                    account,
                    ranking_reset_for(self.pool, account, model, bucket, self.now)?,
                ))
            })
            .filter(|(_, reset)| *reset > self.now)
            .fold(
                (None, mine - SOONER_MARGIN),
                |(best, bar), (account, reset)| {
                    if reset < bar {
                        (Some(account), reset)
                    } else {
                        (best, bar)
                    }
                },
            )
            .0
    }

    /// Picks a single-request detour account outside `extra`, moving no cursor
    /// and starting no ramp.
    ///
    /// Honors settled rule constraints, prefers primary candidates ahead of
    /// overflow-reserved accounts, and falls back to extra-usage tiers when no
    /// normal account can serve.
    pub(crate) fn alternate(&self, extra: &[AccountId]) -> Option<&'a Account> {
        self.alternate_with_fallback(extra)
            .and_then(|pick| self.pool.account(pick.account()))
    }

    /// Like [`Self::alternate`], distinguishing normal detours from fallback
    /// hops so callers can note a fallback episode with `hop_only = true`.
    /// Excludes accounts rolled off during this request so availability hops
    /// never reverse a rollover preemption.
    pub(crate) fn alternate_with_fallback(&self, extra: &[AccountId]) -> Option<AlternatePick> {
        let model = self.request.model.as_ref();
        let bucket = self.constraints.bucket_override;
        let open = |account: &Account| {
            !self.excluded(account)
                && !self.attempt.is_rolled_off(account.id)
                && !extra.contains(&account.id)
        };
        let advisor =
            self.request
                .advisor
                .as_ref()
                .filter(|advisor| match self.pool.settings.advisor() {
                    AdvisorEligibility::Strict => {
                        let (eligible, _) =
                            self.reach(model, advisor, |account| !self.excluded(account));
                        eligible > 0
                    }
                    AdvisorEligibility::Prefer => {
                        let (eligible, of) = self.reach(model, advisor, open);
                        eligible >= of
                    }
                });
        let mut fallback_excl = extra.to_vec();
        fallback_excl.extend_from_slice(&self.attempt.rolled_off);
        // When a `prefer_extra_usage` subscription outranks available API-key
        // accounts, detour onto it before normal API capacity.
        if let Some(pick) = preferred_fallback_pick(self, &fallback_excl, model, advisor) {
            return Some(AlternatePick::Fallback(pick));
        }
        let primary = self.accounts().filter(|account| {
            open(account)
                && !self.constraints.is_last_resort(account.id)
                && self.reason(account, model, advisor).is_none()
        });
        if let Some(best) = pick_best(self.pool, primary, model, bucket, self.now) {
            return Some(AlternatePick::Normal(best.id));
        }
        let overflow = self.accounts().filter(|account| {
            open(account)
                && self.constraints.is_last_resort(account.id)
                && self.reason(account, model, advisor).is_none()
        });
        if let Some(best) = pick_best(self.pool, overflow, model, bucket, self.now) {
            return Some(AlternatePick::Normal(best.id));
        }
        pick_fallback(self, &fallback_excl, model, advisor).map(AlternatePick::Fallback)
    }
}

/// Picks the best candidate in `candidates` for `model` (with optional
/// standing-rule `bucket_override`).
///
/// Ranks by lower priority number, then pressure band and expiry pressure (when
/// `expiry_routing.enabled`) and ranking deadline. Unknown deadlines sort
/// before known ones so unprobed accounts get discovered first. Strict
/// comparisons break ties by config order.
pub(crate) fn pick_best<'a>(
    pool: &Pool,
    candidates: impl Iterator<Item = &'a Account>,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Option<&'a Account> {
    if !pool.settings.expiry().enabled {
        return candidates.fold(None, |best, account| match best {
            Some(best) if !ranks_before(account, best, model, bucket_override, now) => Some(best),
            Some(_) | None => Some(account),
        });
    }
    let collected: Vec<&'a Account> = candidates.collect();
    let banded = top_pressure_band(pool, collected, model, bucket_override, now);
    let pressures = ranked_pressures(pool, &banded, model, bucket_override, now);
    let prefer_sooner = pool.settings.prefer_soonest_weekly_reset();
    let mut best: Option<(&'a Account, f64, Option<Time>)> = None;
    for (account, pressure) in banded.into_iter().zip(pressures) {
        let reset = ranking_reset_for(pool, account, model, bucket_override, now);
        let wins = match best {
            None => true,
            Some((kept, best_pressure, best_reset)) => expiry_ranks_before(
                prefer_sooner,
                (account.priority, pressure, reset),
                (kept.priority, best_pressure, best_reset),
            ),
        };
        if wins {
            best = Some((account, pressure, reset));
        }
    }
    best.map(|(account, _, _)| account)
}

fn expiry_ranks_before(
    prefer_sooner: bool,
    lhs: (i32, f64, Option<Time>),
    rhs: (i32, f64, Option<Time>),
) -> bool {
    if lhs.0 != rhs.0 {
        return lhs.0 < rhs.0;
    }
    if prefer_sooner {
        lhs.2 < rhs.2 || (lhs.2 == rhs.2 && lhs.1 < rhs.1)
    } else {
        lhs.1 < rhs.1 || (lhs.1 == rhs.1 && lhs.2 < rhs.2)
    }
}

/// Whether `account` ranks strictly before `best`. `None < Some(_)`, so an
/// unknown deadline sorts before every known one.
pub(crate) fn ranks_before(
    account: &Account,
    best: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> bool {
    (
        account.priority,
        ranking_deadline_for(account, model, bucket_override, now),
    ) < (
        best.priority,
        ranking_deadline_for(best, model, bucket_override, now),
    )
}
