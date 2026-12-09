//! Read-only account selection walk (`choose`) covering hard pins, soft
//! preferences, cordon keeps, session distribution, cursor rotation, rechecks,
//! and extra-usage fallback.
//!
//! The walk never mutates [`Pool`] directly. All resulting pool mutations are
//! accumulated in [`Effects`] and committed by [`decide`](fn@crate::decide).

use crate::account::{Account, Health};
use crate::adaptive::{AdaptivePurpose, AdaptiveScoring, DistributionMode};
use crate::band::{ranked_pressures, ranking_reset_for, top_pressure_band};
use crate::cap::cap_bars;
use crate::changes::MoveWhy;
use crate::decide::rank::{Scope, pick_best, ranks_before};
use crate::decide::recheck;
use crate::decision::{How, Serve};
use crate::fallback::{FallbackPick, pick_fallback, preferred_fallback_pick};
use crate::id::{AccountId, ConversationKey};
use crate::model::{AuthKind, CursorKey, Model};
use crate::pool::{Current, Pool, Standing};
use crate::quota::{ranking_deadline_for, weekly_bucket_for};
use crate::reason::{Reason, reason, reason_with_constraints};
use crate::request::{Attempt, Request};
use crate::rules::{ActiveConstraints, OnUnavailable, OnlyConstraint};
use crate::settings::AdvisorEligibility;
use crate::time::Time;

/// What a choice changes in the pool, collected while the walk runs and
/// committed by `decide`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Effects {
    /// Clear the 5-hour reset flag of every account of the provider (when
    /// `expiry_routing` is off).
    pub(crate) flags_spent: bool,
    /// Specific accounts whose 5-hour reset flag was consumed (when
    /// `expiry_routing` is on).
    pub(crate) flags_spent_ids: Vec<AccountId>,
    /// The account the pool moves to, and why.
    pub(crate) moved: Option<(AccountId, MoveWhy)>,
    /// The accounts a ramp starts on: a move at a 5-hour reset, then the
    /// account the passes chose.
    pub(crate) ramps: [Option<AccountId>; 2],
    /// The account whose re-rank is spent.
    pub(crate) rerank_cleared: Option<AccountId>,
    /// The account picked by rank, and whether its weekly reset is unknown.
    pub(crate) awaiting: Option<(AccountId, bool)>,
    /// The account the recheck request went to, and whether it is resting.
    pub(crate) recheck: Option<(AccountId, bool)>,
    /// The account that served requests of this key.
    pub(crate) served: Option<(CursorKey, AccountId)>,
    /// A diversion to a new account: the key, and the current account it
    /// goes around.
    pub(crate) diverted: Option<(CursorKey, AccountId)>,
    /// Set when a pass with the advisor ran and found nobody: whether the
    /// pass on the model alone found an account.
    pub(crate) without_advisor: Option<bool>,
    /// What the pool remembers of the advisor's reach, when a first attempt
    /// settles it: `Some((eligible, of))` when the advisor narrows the
    /// accounts, `None` when it narrows nothing.
    pub(crate) narrowing: Option<Option<(u32, u32)>>,
    /// Extra-usage fallback pick to commit into the provider's episode map.
    pub(crate) fallback: Option<FallbackPick>,
    /// Account that rollover preemption deliberately routed this request off.
    pub(crate) rolled_off: Option<AccountId>,
    /// Remove the request's conversation from `pool.draining`.
    pub(crate) drop_draining: bool,
    /// Advance `pool.untagged_cursor` by one.
    pub(crate) advance_untagged: bool,
    /// Choice came from a session-distribution, draining, or untagged walk
    /// rather than the cursor walk, so it does not update `Standing::served`.
    pub(crate) session_walk: bool,
}

impl Effects {
    /// Starts a ramp on `account`, once.
    fn ramp(&mut self, account: AccountId) {
        if self.ramps.contains(&Some(account)) {
            return;
        }
        if let Some(slot) = self.ramps.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(account);
        }
    }
}

/// The walk's answer for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chosen {
    /// The account that serves, when one does.
    pub(crate) serve: Option<Serve>,
    /// Whether the pass with the advisor chose it, rather than the pass on
    /// the model alone.
    pub(crate) with_advisor: bool,
    /// What the choice changes in the pool.
    pub(crate) effects: Effects,
}

/// Runs the read-only selection walk for `request` at `now` and returns the
/// chosen account alongside accumulated [`Effects`].
///
/// Pass `recheck = false` for read-only previews so periodic recheck probes are
/// excluded.
pub(crate) fn choose(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    constraints: &ActiveConstraints,
    now: Time,
    recheck: bool,
) -> Chosen {
    let mut walk = Walk {
        scope: Scope {
            pool,
            request,
            attempt,
            constraints,
            now,
        },
        effects: Effects::default(),
        may_recheck: recheck,
    };
    if let Some(only) = &constraints.only
        && only.is_hard_pin
    {
        return walk.choose_hard_pinned(only);
    }
    let model = request.model.as_ref();
    let routed = walk.reach(model);
    walk.spend_resets(model, routed);
    let (serve, with_advisor) = walk.passes(model, routed);
    // Keep the routed advisor in the cursor key even when the model-only pass
    // served. Skip cursor updates for per-session pins, reservations, overflow,
    // cordon keeps, and session distribution walks.
    if let Some(serve) = serve
        && !walk.effects.session_walk
        && !matches!(
            serve.how,
            How::Pinned
                | How::Reserved
                | How::Overflow
                | How::CordonedKeep
                | How::Distributed
                | How::Draining
                | How::Untagged
                | How::Reclaimed
        )
    {
        walk.effects.served = Some((CursorKey::of(model, routed), serve.account));
    }
    Chosen {
        serve,
        with_advisor,
        effects: walk.effects,
    }
}

/// One walk in progress.
struct Walk<'a> {
    scope: Scope<'a>,
    effects: Effects,
    /// Whether the pass on the model alone may hand out the recheck.
    may_recheck: bool,
}

impl<'a> Walk<'a> {
    /// What the pool remembers for the request's provider.
    fn standing(&self) -> &'a Standing {
        self.scope.pool.standing(self.scope.request.provider)
    }

    /// The current account, as the walk has left it so far.
    fn cur(&self) -> Option<&'a Account> {
        let id = match self.effects.moved {
            Some((id, _)) => id,
            None => match self.standing().current {
                Current::None => return None,
                Current::Auto(id) | Current::Chosen(id) => id,
            },
        };
        self.scope.pool.account(id)
    }

    /// Whether the current account is the operator's `switch` choice. A move
    /// releases the choice.
    fn chosen(&self) -> bool {
        self.effects.moved.is_none() && matches!(self.standing().current, Current::Chosen(_))
    }

    /// Hard-pin path: picks inside `only.accounts` without moving
    /// `Standing::current`.
    ///
    /// Skips accounts over threshold, resting, in entitlement cooldown, or
    /// holding usage credits while another `only` account is healthy. Falls
    /// back to the last non-error, non-billing pinned account unless
    /// `on_unavailable` is `Wait`.
    fn choose_hard_pinned(&self, only: &OnlyConstraint) -> Chosen {
        let model = self.scope.request.model.as_ref();
        let advisor = self.scope.request.advisor.as_ref();
        let placed = self.conversation_placed(model);

        // Multi-account pin list containing an API-key account
        // - Preserves explicit list order (`only.accounts` index), not priority.
        // - If the head account is an OAuth subscription (`plan,a`), never moves
        //   off it onto an API key; treat it as a single-account pin to `[plan]`.
        // - If the head account is an API key (`a,b,c` or `a,plan,b`), serves `a`
        //   until billing-refused, then advances in list order across API-key
        //   accounts of the same provider that are reachable (even if disabled),
        //   skipping any OAuth subscription or capped/errored/billing account.
        if only.accounts.len() > 1
            && only.accounts.iter().any(|id| {
                self.scope
                    .pool
                    .account(*id)
                    .is_some_and(|a| a.auth_kind == AuthKind::ApiKey)
            })
        {
            return self.choose_api_pin_list(only, model);
        }

        // Pass 1: normally available (excluding Disabled, and excluding
        // Cordoned for pre-cordon pins), preferring non-last-resort, then
        // explicit prefer/own-reservation order, then conversation placement,
        // then priority and deadline.
        if let Some(best) = self.pick_hard_pin_candidate(only, model, advisor, placed, false) {
            return Chosen {
                serve: Some(Serve {
                    account: best.id,
                    how: self.pin_how(best.id),
                }),
                with_advisor: advisor.is_some(),
                effects: Effects::default(),
            };
        }
        // Pass 2: if advisor narrowed it out, try executor model alone.
        if advisor.is_some()
            && let Some(best) = self.pick_hard_pin_candidate(only, model, None, placed, false)
        {
            return Chosen {
                serve: Some(Serve {
                    account: best.id,
                    how: self.pin_how(best.id),
                }),
                with_advisor: false,
                effects: Effects::default(),
            };
        }
        // Pass 3: when `on_unavailable` is not `Wait`, hard-pinned requests
        // still reach an account that is over threshold, resting, in
        // entitlement cooldown, or holding usage credits so the provider's own
        // answer reaches the client. Accounts in `Error` or `Billing` are never
        // sent to here.
        if only.on_unavailable != Some(OnUnavailable::Wait)
            && let Some(best) = self.pick_hard_pin_candidate(only, model, None, placed, true)
        {
            return Chosen {
                serve: Some(Serve {
                    account: best.id,
                    how: self.pin_how(best.id),
                }),
                with_advisor: false,
                effects: Effects::default(),
            };
        }
        Chosen {
            serve: None,
            with_advisor: false,
            effects: Effects::default(),
        }
    }

    fn pick_hard_pin_candidate(
        &self,
        only: &OnlyConstraint,
        model: Option<&Model>,
        advisor: Option<&Model>,
        placed: Option<AccountId>,
        bypass_soft_blocks: bool,
    ) -> Option<&'a Account> {
        let bucket = self.scope.constraints.bucket_override;
        let candidates = self.scope.accounts().filter(|account| {
            !self.scope.excluded(account)
                && if bypass_soft_blocks {
                    only.accounts.contains(&account.id) && self.hard_pin_reachable(account, model)
                } else {
                    self.scope.constraints.allows_account(account.id)
                        && self.scope.reason(account, model, advisor).is_none()
                }
        });
        candidates.fold(None, |best, account| match best {
            Some(best) if !self.hard_pin_before(account, best, placed, model, bucket) => Some(best),
            Some(_) | None => Some(account),
        })
    }

    fn choose_api_pin_list(&self, only: &OnlyConstraint, model: Option<&Model>) -> Chosen {
        let serve = self.pick_api_pin_account(only, model).map(|account| Serve {
            account,
            how: self.pin_how(account),
        });
        Chosen {
            serve,
            with_advisor: false,
            effects: Effects::default(),
        }
    }

    fn pick_api_pin_account(
        &self,
        only: &OnlyConstraint,
        model: Option<&Model>,
    ) -> Option<AccountId> {
        let now = self.scope.now;
        let provider = self.scope.request.provider;
        let head = self.scope.pool.account(*only.accounts.first()?)?;
        if head.provider != provider {
            return None;
        }
        let reachable = |a: &Account| !self.scope.excluded(a) && self.hard_pin_reachable(a, model);
        // Subscription head (`plan,a`) never moves onto an API key; an API-key
        // head stays on head unless billing-refused, then advances in list
        // order across same-provider API-key entries.
        let advance_on_billing =
            head.auth_kind == AuthKind::ApiKey && head.billing_until.is_some_and(|u| u > now);
        if !advance_on_billing {
            return reachable(head).then_some(head.id);
        }
        only.accounts[1..].iter().find_map(|&id| {
            let next = self.scope.pool.account(id)?;
            (next.provider == provider && next.auth_kind == AuthKind::ApiKey && reachable(next))
                .then_some(next.id)
        })
    }

    fn hard_pin_reachable(&self, account: &Account, model: Option<&Model>) -> bool {
        let now = self.scope.now;
        let errored = matches!(account.health, Health::Error(_));
        let credential = account.credential_until.is_some_and(|u| u > now);
        let billing = account.billing_until.is_some_and(|u| u > now);
        let post_cordon = account
            .cordoned_at
            .is_some_and(|at| !self.scope.constraints.pre_cordon_pin(account.id, at));
        // Hard pins never bypass `max_usage` or `max_spend` caps.
        let capped = cap_bars(
            self.scope.pool,
            account,
            model,
            self.scope.request.advisor.as_ref(),
            self.scope.constraints.bucket_override,
            true,
            false,
            now,
        );
        !errored
            && !credential
            && !billing
            && account.allows_model(model)
            && !post_cordon
            && !capped
    }

    fn hard_pin_before(
        &self,
        a: &Account,
        b: &Account,
        placed: Option<AccountId>,
        model: Option<&Model>,
        bucket: Option<crate::model::Bucket>,
    ) -> bool {
        let key = |acc: &Account| {
            let last_resort = self.scope.constraints.is_last_resort(acc.id);
            let pref = self
                .scope
                .constraints
                .prefer_rank(acc.id)
                .unwrap_or(usize::MAX);
            (last_resort, pref)
        };
        let (ka, kb) = (key(a), key(b));
        if ka != kb {
            return ka < kb;
        }
        // Priority tier and soonest weekly reset take precedence over
        // conversation placement, which breaks ties within the same tier.
        if ranks_before(a, b, model, bucket, self.scope.now) {
            return true;
        }
        if ranks_before(b, a, model, bucket, self.scope.now) {
            return false;
        }
        placed == Some(a.id) && placed != Some(b.id)
    }

    fn conversation_placed(&self, model: Option<&Model>) -> Option<AccountId> {
        let key = self.scope.request.conversation.as_ref()?;
        let bucket = weekly_bucket_for(model, self.scope.constraints.bucket_override);
        self.scope
            .pool
            .conversations
            .live_placement(key, bucket, self.scope.now)
    }

    /// Distinguishes `How::Reserved` (holder's own active reservation) from
    /// `How::Pinned`.
    fn pin_how(&self, account: AccountId) -> How {
        if self.scope.constraints.is_last_resort(account) {
            return How::Overflow;
        }
        if self.is_own_reservation(account) {
            return How::Reserved;
        }
        How::Pinned
    }

    fn is_own_reservation(&self, account: AccountId) -> bool {
        let pool = self.scope.pool;
        let req = self.scope.request;
        let now = self.scope.now;
        let strict_advisor = pool.settings.advisor() == AdvisorEligibility::Strict;
        pool.rules.reservations.iter().any(|id| {
            pool.rules.get(id).is_some_and(|rule| {
                pool.rules.is_reservation_active(rule, now)
                    && rule.reserve.as_ref().is_some_and(|r| r.account == account)
                    && crate::rules::resolve::reservation_covers(
                        rule,
                        req.model.as_ref(),
                        req.advisor.as_ref(),
                        strict_advisor,
                    )
                    && match &rule.scope {
                        crate::rules::RuleScope::Session(s) => req.session() == Some(s),
                        crate::rules::RuleScope::Launch(l) => req.launch == Some(*l),
                        crate::rules::RuleScope::Profile(p) => req.profile.as_ref() == Some(p),
                        crate::rules::RuleScope::Standing(_) => false,
                    }
            })
        })
    }

    /// Determines which advisor constrains the walk and records advisor
    /// narrowing on a first attempt.
    fn reach(&mut self, model: Option<&Model>) -> Option<&'a Model> {
        let advisor = self.scope.request.advisor.as_ref()?;
        let (eligible, of) = self
            .scope
            .reach(model, advisor, |account| !self.scope.excluded(account));
        let narrows = eligible > 0 && eligible < of;
        if self.scope.attempt.is_first() {
            if narrows {
                self.effects.narrowing = Some(Some((eligible, of)));
            } else if eligible > 0 {
                self.effects.narrowing = Some(None);
            }
        }
        match self.scope.pool.settings.advisor() {
            AdvisorEligibility::Prefer if narrows => None,
            AdvisorEligibility::Strict | AdvisorEligibility::Prefer => Some(advisor),
        }
    }

    /// Consumes pending 5-hour reset flags and moves the current account when
    /// `switch_on_session_reset` is enabled.
    fn spend_resets(&mut self, model: Option<&Model>, routed: Option<&Model>) {
        if self.scope.pool.settings.expiry().enabled {
            self.spend_resets_expiry(model, routed);
            return;
        }
        let mut seen = self
            .scope
            .accounts()
            .filter(|account| account.five_hour_reset_seen)
            .peekable();
        if seen.peek().is_none() {
            return;
        }
        self.effects.flags_spent = true;
        if !self.scope.pool.settings.switch_on_session_reset() {
            return;
        }
        if let Some(best) = self.reset_move(seen) {
            self.effects.moved = Some((best, MoveWhy::FiveHourReset));
            self.effects.ramp(best);
        }
    }

    /// Expiry-routing-aware 5-hour reset consumption: spends flags only when
    /// both the current account and the resetting account can serve this
    /// request. Otherwise leaves flags pending for a request that can act on
    /// them.
    fn spend_resets_expiry(&mut self, model: Option<&Model>, routed: Option<&Model>) {
        let Some(cur) = self.cur() else {
            return;
        };
        if !self.scope.avail_primary(cur, model, routed) {
            return;
        }
        let seen: Vec<&'a Account> = self
            .scope
            .accounts()
            .filter(|a| a.five_hour_reset_seen && self.scope.avail_primary(a, model, routed))
            .collect();
        if seen.is_empty() {
            return;
        }
        self.effects.flags_spent_ids = seen.iter().map(|a| a.id).collect();
        if !self.scope.pool.settings.switch_on_session_reset() || self.chosen() {
            return;
        }
        if let Some(best) = self.reset_move_expiry(cur, &seen, model, routed) {
            self.effects.moved = Some((best, MoveWhy::FiveHourReset));
            self.effects.ramp(best);
        }
    }

    fn reset_move_expiry(
        &self,
        cur: &'a Account,
        seen: &[&'a Account],
        model: Option<&Model>,
        routed: Option<&Model>,
    ) -> Option<AccountId> {
        let bucket = self.scope.constraints.bucket_override;
        let mine = ranking_reset_for(self.scope.pool, cur, model, bucket, self.scope.now)?;
        let eligible: Vec<&'a Account> = seen
            .iter()
            .copied()
            .filter(|a| a.id != cur.id && a.priority <= cur.priority)
            .filter(|a| {
                ranking_reset_for(self.scope.pool, a, model, bucket, self.scope.now)
                    .is_some_and(|d| d < mine)
            })
            .collect();
        if eligible.is_empty() {
            return None;
        }
        let mut field = eligible.clone();
        field.push(cur);
        let ranks = ranked_pressures(self.scope.pool, &field, model, bucket, self.scope.now);
        let cur_rank = *ranks.last()?;
        let (best, best_rank) = self.best_reset_candidate(&eligible, &ranks, model, bucket)?;
        // Guard 2: never leave a higher-pressure incumbent.
        if best_rank > cur_rank {
            return None;
        }
        // Guard 1: destination must belong to the fleet's top pressure band
        // (ignoring per-attempt exclusions).
        let fleet: Vec<&'a Account> = self
            .scope
            .accounts()
            .filter(|a| {
                self.scope.constraints.survives_rule_filters(a.id)
                    && !self.scope.constraints.is_last_resort(a.id)
                    && reason_with_constraints(
                        self.scope.pool,
                        a,
                        model,
                        routed,
                        self.scope.constraints,
                        self.scope.now,
                    )
                    .is_none()
            })
            .collect();
        let band = top_pressure_band(self.scope.pool, fleet, model, bucket, self.scope.now);
        band.iter().any(|a| a.id == best.id).then_some(best.id)
    }

    fn best_reset_candidate(
        &self,
        eligible: &[&'a Account],
        ranks: &[f64],
        model: Option<&Model>,
        bucket: Option<crate::model::Bucket>,
    ) -> Option<(&'a Account, f64)> {
        let mut best: Option<(&'a Account, f64, Option<Time>)> = None;
        for (&acc, &rank) in eligible.iter().zip(ranks.iter()) {
            let reset = ranking_reset_for(self.scope.pool, acc, model, bucket, self.scope.now);
            let wins = match best {
                None => true,
                Some((_, br, bd)) => rank < br || (rank == br && reset < bd),
            };
            if wins {
                best = Some((acc, rank, reset));
            }
        }
        best.map(|(acc, rank, _)| (acc, rank))
    }

    /// Among accounts whose 5-hour window reset, picks the one whose weekly
    /// window resets soonest, skipping cordoned and last-resort accounts.
    fn reset_move(&self, seen: impl Iterator<Item = &'a Account>) -> Option<AccountId> {
        let cur = self.cur()?;
        if self.chosen() {
            return None;
        }
        let mine = ranking_deadline_for(cur, None, None, self.scope.now)?;
        seen.filter(|account| account.id != cur.id && account.priority <= cur.priority)
            .filter(|account| {
                self.scope.constraints.survives_rule_filters(account.id)
                    && !self.scope.constraints.is_last_resort(account.id)
            })
            .filter(|account| {
                reason(self.scope.pool, account, None, None, self.scope.now).is_none()
            })
            .filter_map(|account| {
                Some((
                    account.id,
                    ranking_deadline_for(account, None, None, self.scope.now)?,
                ))
            })
            .filter(|(_, reset)| *reset < mine)
            .fold(
                None,
                |best: Option<(AccountId, Time)>, (id, reset)| match best {
                    Some((_, soonest)) if soonest <= reset => best,
                    Some(_) | None => Some((id, reset)),
                },
            )
            .map(|(id, _)| id)
    }

    /// Runs session distribution, draining, or untagged walks when active and
    /// unpinned, then runs the advisor pass and falls back to the model-only
    /// pass.
    fn passes(&mut self, model: Option<&Model>, routed: Option<&Model>) -> (Option<Serve>, bool) {
        if self.scope.constraints.preferred.is_empty() {
            if let Some(serve) = self.cordon_keep(model, routed) {
                return (Some(serve), routed.is_some());
            }
            // Existing conversation affinity / draining pins run ahead of
            // `prefer_extra_usage`, while new conversation placement and
            // untagged round-robin run AFTER `prefer_extra_usage`.
            if let Some(serve) = self.existing_session_pin(model, routed) {
                return (Some(serve), routed.is_some());
            }
            if let Some(pick) = preferred_fallback_pick(&self.scope, &[], model, routed) {
                return (
                    Some(self.activate_fallback(pick, model, routed)),
                    routed.is_some(),
                );
            }
            if let Some(serve) = self.new_session_or_untagged(model, routed) {
                return (Some(serve), routed.is_some());
            }
        }
        let recheck = self.may_recheck;
        let Some(advisor) = routed else {
            return (self.pass(model, None, recheck, true), false);
        };
        if let Some(serve) = self.pass(model, Some(advisor), false, false) {
            return (Some(serve), true);
        }
        let serve = self.pass(model, None, recheck, true);
        self.effects.without_advisor = Some(serve.is_some());
        (serve, false)
    }

    /// Existing conversation pin under session distribution or draining.
    fn existing_session_pin(
        &mut self,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Serve> {
        let key = self.scope.request.conversation.as_ref()?;
        if self.scope.pool.settings.distribute().is_on() {
            return self.select_for_session(key, model, advisor);
        }
        if self
            .scope
            .pool
            .is_draining_conversation(key, self.scope.now)
        {
            return self.select_draining_session(key, model, advisor);
        }
        None
    }

    /// Placement for a new conversation or an untagged request when session
    /// distribution is active.
    fn new_session_or_untagged(
        &mut self,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Serve> {
        if !self.scope.pool.settings.distribute().is_on() {
            return None;
        }
        if self.scope.request.conversation.is_some() {
            let placed =
                self.scope
                    .pick_least_loaded(&[], model, advisor, AdaptivePurpose::Placement)?;
            self.effects.session_walk = true;
            return Some(Serve {
                account: placed.id,
                how: How::Distributed,
            });
        }
        let picked = self.scope.select_untagged(model, advisor)?;
        self.effects.advance_untagged = true;
        self.effects.session_walk = true;
        Some(Serve {
            account: picked.id,
            how: How::Untagged,
        })
    }

    /// Conversation's existing pinned accounts, executor bucket first then
    /// other live placements.
    fn session_pin_candidates(
        &self,
        key: &ConversationKey,
        model: Option<&Model>,
    ) -> Vec<AccountId> {
        let bucket = weekly_bucket_for(model, self.scope.constraints.bucket_override);
        let convs = &self.scope.pool.conversations;
        let mut out = Vec::with_capacity(3);
        if let Some(id) = convs.live_placement(key, bucket, self.scope.now) {
            out.push(id);
        }
        for id in convs
            .live_placements(key, self.scope.now)
            .into_iter()
            .flatten()
        {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    /// Keeps an existing distributed conversation on its pinned account, or
    /// preempts it on weekly rollover / reclaim window.
    fn select_for_session(
        &mut self,
        key: &ConversationKey,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Serve> {
        let expiry = self.scope.pool.settings.expiry();
        let bucket_override = self.scope.constraints.bucket_override;
        for id in self.session_pin_candidates(key, model) {
            let Some(pinned) = self.scope.pool.account(id) else {
                continue;
            };
            if !self.scope.avail_primary(pinned, model, advisor) {
                continue;
            }
            if expiry.enabled
                && expiry.preempt
                && self.scope.pool.pin_rolled_over(
                    key,
                    pinned,
                    model,
                    bucket_override,
                    self.scope.now,
                )
            {
                return Some(self.rollover_session_pin(pinned, model, advisor));
            }
            if !self.scope.outranked(pinned, model, advisor) {
                return Some(self.keep_or_reclaim_pin(pinned, model, advisor));
            }
        }
        None
    }

    fn rollover_session_pin(
        &mut self,
        pinned: &'a Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Serve {
        self.effects.session_walk = true;
        let next = self
            .scope
            .pick_least_loaded(&[], model, advisor, AdaptivePurpose::Decision);
        let Some(next) = next.filter(|n| n.id != pinned.id) else {
            return Serve {
                account: pinned.id,
                how: How::Distributed,
            };
        };
        let mut dest = next;
        if self.scope.pool.settings.distribute() == DistributionMode::Adaptive
            && self.scope.pool.settings.adaptive().scoring == AdaptiveScoring::Pressure
            && let Some(placed) = self.scope.pick_least_loaded(
                &[pinned.id],
                model,
                advisor,
                AdaptivePurpose::Placement,
            )
        {
            dest = placed;
        }
        self.effects.ramp(dest.id);
        self.effects.rolled_off = Some(pinned.id);
        Serve {
            account: dest.id,
            how: How::Rollover,
        }
    }

    fn keep_or_reclaim_pin(
        &mut self,
        pinned: &'a Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Serve {
        self.effects.session_walk = true;
        if let Some(reclaim) = self.scope.reclaim_destination(pinned, model, advisor) {
            self.effects.ramp(reclaim.id);
            return Serve {
                account: reclaim.id,
                how: How::Reclaimed,
            };
        }
        Serve {
            account: pinned.id,
            how: How::Distributed,
        }
    }

    /// Honors a draining conversation's existing pin while distribution winds
    /// down.
    fn select_draining_session(
        &mut self,
        key: &ConversationKey,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Serve> {
        let expiry = self.scope.pool.settings.expiry();
        let bucket_override = self.scope.constraints.bucket_override;
        for id in self.session_pin_candidates(key, model) {
            let Some(pinned) = self.scope.pool.account(id) else {
                continue;
            };
            if !self.scope.avail_primary(pinned, model, advisor) {
                continue;
            }
            if expiry.enabled
                && expiry.preempt
                && self.scope.pool.pin_rolled_over(
                    key,
                    pinned,
                    model,
                    bucket_override,
                    self.scope.now,
                )
            {
                break;
            }
            if !self.scope.outranked(pinned, model, advisor) {
                self.effects.session_walk = true;
                return Some(Serve {
                    account: pinned.id,
                    how: How::Draining,
                });
            }
        }
        self.effects.drop_draining = true;
        None
    }

    /// Runs one full selection pass: soft preferences and own reservations,
    /// cordoned conversation keeps, first-weekly re-rank, incumbent retention
    /// and preemption, remembered diversions, ranked rotation, rechecks, and
    /// extra-usage fallback.
    fn pass(
        &mut self,
        model: Option<&Model>,
        advisor: Option<&Model>,
        recheck: bool,
        allow_fallback: bool,
    ) -> Option<Serve> {
        if let Some(result) = self.preferred_pick(model, advisor) {
            return result;
        }
        if let Some(serve) = self.cordon_keep(model, advisor) {
            return Some(serve);
        }
        if let Some(serve) = self.rerank(model, advisor, recheck) {
            return Some(serve);
        }
        // Keep the current account if it is primary-available and neither
        // rolled over nor outranked.
        if let Some(cur) = self
            .cur()
            .filter(|cur| self.scope.avail_primary(cur, model, advisor))
        {
            if let Some(serve) = self.rollover_current(cur, model, advisor) {
                return Some(serve);
            }
            return match self.preempted(cur, model, advisor) {
                Some(why) => self.next(model, advisor, why),
                None => Some(Serve {
                    account: cur.id,
                    how: How::Current,
                }),
            };
        }
        if let Some(serve) = self.remembered(model, advisor) {
            return Some(serve);
        }
        if let Some(serve) = self.next(model, advisor, MoveWhy::Rotation) {
            return Some(serve);
        }
        // Skip recheck and fallback when an active `Only` rule sets
        // `on_unavailable = Fail | Wait`.
        let only_blocks_recheck = self.scope.constraints.only.as_ref().is_some_and(|only| {
            matches!(
                only.on_unavailable,
                Some(OnUnavailable::Fail | OnUnavailable::Wait)
            )
        });
        if only_blocks_recheck {
            return None;
        }
        if recheck && let Some(serve) = self.recheck(model) {
            return Some(serve);
        }
        if allow_fallback {
            return self.fallback(model, advisor);
        }
        None
    }

    /// Tries `constraints.preferred` in explicit order (primary accounts first,
    /// then overflow-reserved accounts if no primary account is available).
    ///
    /// Returns `Some(Some(serve))` when served, `Some(None)` when
    /// `on_unavailable` stops pool fallback (`Fail` or `Wait`), and `None` to
    /// continue into normal pool selection.
    fn preferred_pick(
        &self,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Option<Serve>> {
        if self.scope.constraints.preferred.is_empty() {
            return None;
        }
        // Primary preferred accounts first.
        for &(id, _, _) in &self.scope.constraints.preferred {
            if let Some(account) = self.scope.pool.account(id)
                && self.scope.avail_primary(account, model, advisor)
            {
                return Some(Some(Serve {
                    account: id,
                    how: self.pin_how(id),
                }));
            }
        }
        // If `on_unavailable` forbids falling back to the pool, still allow an
        // overflow-reserved preferred account when no non-overflow account is
        // available anywhere in the pool.
        if matches!(
            self.scope.constraints.prefer_on_unavailable,
            Some((OnUnavailable::Fail | OnUnavailable::Wait, _))
        ) {
            let any_primary = self
                .scope
                .accounts()
                .any(|a| self.scope.avail_primary(a, model, advisor));
            if !any_primary {
                for &(id, _, _) in &self.scope.constraints.preferred {
                    if let Some(account) = self.scope.pool.account(id)
                        && self.scope.avail(account, model, advisor)
                    {
                        return Some(Some(Serve {
                            account: id,
                            how: self.pin_how(id),
                        }));
                    }
                }
            }
            return Some(None);
        }
        None
    }

    /// Keeps an existing conversation on a cordoned account when `Cordoned` is
    /// its only unavailability reason, its governing weekly window has not
    /// rolled over, and no better-priority primary account is available.
    fn cordon_keep(&self, model: Option<&Model>, advisor: Option<&Model>) -> Option<Serve> {
        let key = self.scope.request.conversation.as_ref()?;
        let bucket_override = self.scope.constraints.bucket_override;
        let bucket = weekly_bucket_for(model, bucket_override);
        let candidate = self.cordoned_candidate(key, bucket, model, advisor)?;
        let expiry = self.scope.pool.settings.expiry();
        if expiry.enabled
            && expiry.preempt
            && self.scope.pool.pin_rolled_over(
                key,
                candidate,
                model,
                bucket_override,
                self.scope.now,
            )
        {
            return None;
        }
        if self.scope.outranked(candidate, model, advisor) {
            return None;
        }
        Some(Serve {
            account: candidate.id,
            how: How::CordonedKeep,
        })
    }

    /// Rollover preemption on the global current account.
    fn rollover_current(
        &mut self,
        cur: &'a Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<Serve> {
        let expiry = self.scope.pool.settings.expiry();
        if !expiry.enabled || !expiry.preempt {
            return None;
        }
        if !self
            .scope
            .pool
            .current_rolled_over(cur, model, self.scope.constraints.bucket_override)
        {
            return None;
        }
        let mut serve = self.next(model, advisor, MoveWhy::Rotation)?;
        if serve.account != cur.id {
            self.effects.rolled_off = Some(cur.id);
            serve.how = How::Rollover;
        }
        Some(serve)
    }

    fn cordoned_candidate(
        &self,
        key: &crate::id::ConversationKey,
        bucket: crate::model::Bucket,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        let convs = &self.scope.pool.conversations;
        if let Some(id) = convs.live_placement(key, bucket, self.scope.now) {
            return self.check_cordoned_keep(id, model, advisor);
        }
        // Cross-bucket check: keep a cordoned account from another bucket ONLY
        // when none of the conversation's other placed accounts is healthy.
        let placements = convs.live_placements(key, self.scope.now);
        let mut kept: Option<&Account> = None;
        for id in placements.into_iter().flatten() {
            let Some(account) = self.scope.pool.account(id) else {
                continue;
            };
            if self.scope.avail_primary(account, model, advisor) {
                return None;
            }
            if kept.is_none() {
                kept = self.check_cordoned_keep(id, model, advisor);
            }
        }
        kept
    }

    fn check_cordoned_keep(
        &self,
        id: AccountId,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        let account = self.scope.pool.account(id)?;
        let keep = account.cordoned_at.is_some()
            && !self.scope.excluded(account)
            && !self.scope.constraints.is_last_resort(account.id)
            && self.scope.reason(account, model, advisor) == Some(Reason::Cordoned);
        keep.then_some(account)
    }

    /// Re-ranks the pool once the current account's first weekly reset is
    /// discovered, unless it is a manual `tug switch` choice.
    fn rerank(
        &mut self,
        model: Option<&Model>,
        advisor: Option<&Model>,
        recheck: bool,
    ) -> Option<Serve> {
        let cur = self.cur().filter(|cur| cur.rerank_due && !self.chosen())?;
        if recheck {
            self.effects.rerank_cleared = Some(cur.id);
        }
        let serve = self.next(model, advisor, MoveWhy::Rotation)?;
        self.effects.rerank_cleared = Some(cur.id);
        Some(serve)
    }

    /// Returns why a healthy current account should be preempted (priority or
    /// sooner weekly reset), or `None` if it should stay.
    fn preempted(
        &self,
        cur: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<MoveWhy> {
        if self.chosen() {
            return None;
        }
        if self.scope.outranked(cur, model, advisor) {
            return Some(MoveWhy::Priority);
        }
        self.scope
            .sooner_reset(cur, model, advisor)
            .map(|_| MoveWhy::SoonerReset)
    }

    /// Returns whether the current account can serve requests in general, was
    /// not tried on this request, and is barred only for this request's model,
    /// advisor, standing route, or another holder's reservation.
    ///
    /// A Fable 429 on this attempt marks `cur` tried so `barred_only` returns
    /// false and the pool rotates instead of merely diverting.
    fn barred_only(&self, model: Option<&Model>, advisor: Option<&Model>) -> bool {
        model.is_some()
            && self.cur().is_some_and(|cur| {
                self.scope.attempt.tried(cur.id).is_none()
                    && !self.scope.advisor_held(cur)
                    && reason(self.scope.pool, cur, None, None, self.scope.now).is_none()
                    && (self.scope.excluded(cur)
                        || self.scope.constraints.is_last_resort(cur.id)
                        || self.scope.reason(cur, model, advisor).is_some())
            })
    }

    /// Reuses the last diversion target for this `(model, advisor)` cursor key
    /// when the current account is barred only for this scope.
    fn remembered(&self, model: Option<&Model>, advisor: Option<&Model>) -> Option<Serve> {
        if !self.barred_only(model, advisor) {
            return None;
        }
        let cur = self.cur()?;
        let id = self.standing().served(CursorKey::of(model, advisor))?;
        let account = self.scope.pool.account(id).filter(|account| {
            account.id != cur.id
                && self.scope.avail_primary(account, model, advisor)
                && !self.scope.outranked(account, model, advisor)
        })?;
        Some(Serve {
            account: account.id,
            how: How::Diverted,
        })
    }

    /// Picks the best primary candidate first, then overflow-reserved
    /// candidates (without moving `Standing::current`), then last-resort clock
    /// revival.
    fn next(
        &mut self,
        model: Option<&Model>,
        advisor: Option<&Model>,
        why: MoveWhy,
    ) -> Option<Serve> {
        let bucket = self.scope.constraints.bucket_override;
        let primary = self
            .scope
            .accounts()
            .filter(|account| self.scope.avail_primary(account, model, advisor));
        if let Some(best) = pick_best(self.scope.pool, primary, model, bucket, self.scope.now) {
            return Some(self.take(best, model, advisor, why));
        }
        // Reach overflow-reserved accounts only when no primary account is
        // available.
        let overflow = self.scope.accounts().filter(|account| {
            self.scope.avail(account, model, advisor)
                && self.scope.constraints.is_last_resort(account.id)
        });
        if let Some(best) = self.pick_overflow(overflow, model, bucket) {
            return Some(Serve {
                account: best.id,
                how: How::Overflow,
            });
        }
        self.last_resort(model, advisor)
    }

    /// Picks among overflow-reserved accounts, honoring `prefer_rank` first
    /// (so a soft pin onto an overflow-reserved account still prefers it over
    /// another overflow account), then priority and deadline.
    fn pick_overflow(
        &self,
        candidates: impl Iterator<Item = &'a Account>,
        model: Option<&Model>,
        bucket: Option<crate::model::Bucket>,
    ) -> Option<&'a Account> {
        candidates.fold(None, |best, account| match best {
            Some(best) => {
                let pa = self
                    .scope
                    .constraints
                    .prefer_rank(account.id)
                    .unwrap_or(usize::MAX);
                let pb = self
                    .scope
                    .constraints
                    .prefer_rank(best.id)
                    .unwrap_or(usize::MAX);
                if pa < pb
                    || (pa == pb && ranks_before(account, best, model, bucket, self.scope.now))
                {
                    Some(account)
                } else {
                    Some(best)
                }
            }
            None => Some(account),
        })
    }

    /// Records a move or diversion onto `best` and arms a storm ramp when
    /// switching away from the previous account for this cursor key.
    fn take(
        &mut self,
        best: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
        why: MoveWhy,
    ) -> Serve {
        let cur = self.cur().map(|cur| cur.id);
        let key = CursorKey::of(model, advisor);
        let previous = self.standing().served(key).or(cur);
        let scoped = self.barred_only(model, advisor);
        let on_cur = cur == Some(best.id);
        if !scoped && !on_cur {
            self.effects.moved = Some((best.id, why));
        }
        self.effects.awaiting = Some((
            best.id,
            best.is_subscription() && best.quota.weekly.resets_at.is_none(),
        ));
        if previous.is_some_and(|previous| previous != best.id) {
            self.effects.ramp(best.id);
            if scoped {
                self.effects.diverted = cur.map(|around| (key, around));
            }
        }
        let how = match (scoped, on_cur) {
            (true, _) => How::Diverted,
            (false, true) => How::Current,
            (false, false) => How::Moved,
        };
        Serve {
            account: best.id,
            how,
        }
    }

    /// Last-resort clock revival: selects the revivable account whose elapsed
    /// rest or reading-backed window reset passed earliest.
    ///
    /// Ignores readingless reset timestamps so a stale clock never revives an
    /// account still gated by another window.
    fn last_resort(&mut self, model: Option<&Model>, advisor: Option<&Model>) -> Option<Serve> {
        let (account, at) = self
            .scope
            .accounts()
            .filter(|account| self.revivable(account, model, advisor))
            .filter_map(|account| Some((account, revival_clock(account)?)))
            .fold(
                None,
                |best: Option<(&Account, Time)>, (account, at)| match best {
                    Some((_, soonest)) if soonest <= at => best,
                    Some(_) | None => Some((account, at)),
                },
            )?;
        if at > self.scope.now {
            return None;
        }
        if self.cur().map(|cur| cur.id) != Some(account.id) {
            self.effects.moved = Some((account.id, MoveWhy::Revived));
        }
        self.effects.ramp(account.id);
        Some(Serve {
            account: account.id,
            how: How::Moved,
        })
    }

    /// Whether the last-resort pass may take `account`.
    fn revivable(&self, account: &Account, model: Option<&Model>, advisor: Option<&Model>) -> bool {
        let now = self.scope.now;
        let ahead = |until: Option<Time>| until.is_some_and(|until| until > now);
        !self.scope.excluded(account)
            && !self.scope.constraints.is_last_resort(account.id)
            && !account.disabled
            && account.cordoned_at.is_none()
            && !matches!(account.health, Health::Error(_))
            && !ahead(account.routing_failed_until)
            && !ahead(account.credential_until)
            && !ahead(account.billing_until)
            && !ahead(account.entitlement.as_ref().and_then(|e| e.until))
            && account.allows_model(model)
            && !cap_bars(
                self.scope.pool,
                account,
                model,
                advisor,
                self.scope.constraints.bucket_override,
                false,
                false,
                now,
            )
    }

    /// Sends a periodic recheck probe to the account picked by `recheck::pick`,
    /// moving the pool cursor unless the account is overflow-reserved.
    fn recheck(&mut self, model: Option<&Model>) -> Option<Serve> {
        let pick = recheck::pick(&self.scope, model)?;
        let resting = matches!(pick.health, Health::Resting { .. });
        self.effects.recheck = Some((pick.id, resting));
        if !self.scope.constraints.is_last_resort(pick.id)
            && self.cur().map(|cur| cur.id) != Some(pick.id)
        {
            self.effects.moved = Some((pick.id, MoveWhy::Recheck));
        }
        self.effects.ramp(pick.id);
        Some(Serve {
            account: pick.id,
            how: How::Recheck,
        })
    }

    /// Two-tier extra-usage fallback past normal switch thresholds.
    fn fallback(&mut self, model: Option<&Model>, advisor: Option<&Model>) -> Option<Serve> {
        let pick = pick_fallback(&self.scope, &[], model, advisor)?;
        Some(self.activate_fallback(pick, model, advisor))
    }

    fn activate_fallback(
        &mut self,
        pick: FallbackPick,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Serve {
        let scoped = self.barred_only(model, advisor);
        if !scoped && self.cur().map(|cur| cur.id) != Some(pick.account) {
            self.effects.moved = Some((pick.account, MoveWhy::Rotation));
        }
        self.effects.fallback = Some(pick);
        Serve {
            account: pick.account,
            how: How::ExtraUsage,
        }
    }
}

/// Returns the earliest rest deadline or reading-backed 5-hour/weekly reset
/// clock used for last-resort revival.
fn revival_clock(account: &Account) -> Option<Time> {
    let rest = match account.health {
        Health::Resting { until, .. } => Some(until),
        Health::Ok | Health::Error(_) => None,
    };
    let five_hour = account
        .quota
        .five_hour
        .reading
        .and(account.quota.five_hour.resets_at);
    let weekly = account
        .quota
        .weekly
        .reading
        .and(account.quota.weekly.resets_at);
    rest.or(five_hour).or(weekly)
}
