//! Refusal, wait, and usage-credits recheck decisions when no account can serve
//! a request immediately.
//!
//! Evaluates rule-scoped policies (hard pins, reservations, cordon, and
//! `on_unavailable`), terminal refusal conditions, hold and inline waits, and
//! final exhausted-pool replies in precedence order.

use std::time::Duration;

use crate::account::{Account, ErrorCode, Health};
use crate::decision::{Answer, Exhausted, ExhaustedCode, How, Named, RefusedAccount, Reply, Serve};
use crate::id::{AccountId, Text};
use crate::learn::{renewal_failed, unrenewed};
use crate::model::{AuthKind, Bucket, Model};
use crate::pool::Pool;
use crate::quota::{Used, Window, governing_weekly_for, paused, weekly_bucket_for};
use crate::reason::{Reason, reason_for_recheck, reason_with_constraints};
use crate::request::{Attempt, CreditsRecheck, Request, TriedWhy, WaitKind, Waiting};
use crate::rules::{ActiveConstraints, OnUnavailable, OnlyConstraint};
use crate::settings::{HOLD_SLEEP_MAX, INLINE_MAX, MAX_NAMES, UNTIMED};
use crate::time::Time;

/// Returns an immediate refusal when no account of `request.provider` passes
/// settled rule filters (`Only` lists and other holders' exclusive
/// reservations).
pub(crate) fn rule_exclusion_refusal(
    pool: &Pool,
    request: &Request,
    constraints: &ActiveConstraints,
) -> Option<Reply> {
    if !constraints.has_rules {
        return None;
    }
    let any_survivor = pool
        .accounts
        .iter()
        .any(|a| a.provider == request.provider && constraints.survives_rule_filters(a.id));
    if any_survivor {
        return None;
    }
    if let Some(only) = &constraints.only
        && only.is_hard_pin
    {
        let any_present = only.accounts.iter().any(|id| {
            pool.account(*id)
                .is_some_and(|a| a.provider == request.provider)
        });
        if !any_present {
            if let Some(wrong) = only
                .accounts
                .iter()
                .filter_map(|id| pool.account(*id))
                .find(|a| a.provider != request.provider)
            {
                return Some(Reply::PinnedWrongProvider {
                    account: wrong.id,
                    account_name: wrong.name.clone(),
                    account_provider: wrong.provider,
                    request_provider: request.provider,
                    rule: only.rule.clone(),
                });
            }
            return Some(Reply::PinnedAccountGone {
                rule: only.rule.clone(),
            });
        }
    }
    // When the governing rule asks to wait (`on_unavailable = wait`) and a
    // blocking exclusive reservation has a known deadline, fall through to
    // `no_account::answer` so the request waits until the reservation ends or
    // is removed.
    if constraints.wants_wait() && constraints.earliest_rule_end.is_some() {
        return None;
    }
    // Check if an exclusive reservation removed an account this request could
    // otherwise have used.
    if let Some(block) = reserved_block(pool, request, constraints) {
        return Some(block);
    }
    if let Some(only) = &constraints.only {
        return Some(rule_unavailable(pool, request, &only.rule, &only.accounts));
    }
    None
}

fn reserved_block(
    pool: &Pool,
    request: &Request,
    constraints: &ActiveConstraints,
) -> Option<Reply> {
    let block = constraints
        .exclusively_reserved
        .iter()
        .find(|b| constraints.allows_account(b.account))?;
    let account = pool.account(block.account)?;
    Some(Reply::Reserved {
        account: block.account,
        account_name: account.name.clone(),
        holder: block.holder.clone(),
        rule: block.rule.clone(),
        until: block.until,
        model: request.model.as_ref().map(|m| m.id().clone()),
    })
}

/// The answer to a request no account can serve: rule-scoped refusals or waits,
/// one of the pool's own replies, a wait, or the recheck of a usage-credits
/// hold, which serves.
pub(crate) fn answer(
    pool: &Pool,
    request: &Request,
    attempt: &mut Attempt,
    constraints: &ActiveConstraints,
    now: Time,
) -> Answer {
    let branch = Branch {
        pool,
        request,
        constraints,
        now,
    };
    if let Some(answer) = branch.rule_answer(attempt) {
        return answer;
    }
    let rechecked = attempt.credits == CreditsRecheck::Spent;
    if !rechecked && let Some(answer) = branch.refusal(attempt) {
        return answer;
    }
    let wait = branch.retry_wait();
    if !rechecked && let Some(answer) = branch.wait(attempt, wait) {
        return answer;
    }
    Answer::Refuse(Reply::Exhausted(branch.exhausted(wait)))
}

/// One request no account can serve, at one moment.
struct Branch<'a> {
    pool: &'a Pool,
    request: &'a Request,
    constraints: &'a ActiveConstraints,
    now: Time,
}

/// How long until the request is worth sending again, and the reset that wait
/// ends at when it has one.
#[derive(Debug, Clone, Copy)]
struct Wait {
    seconds: u32,
    resets_at: Option<Time>,
}

impl<'a> Branch<'a> {
    /// Accounts of the request's provider passing rule filters, in config order.
    fn accounts(&self) -> impl Iterator<Item = &'a Account> + use<'a> {
        let provider = self.request.provider;
        let constraints = self.constraints;
        self.pool.accounts.iter().filter(move |account| {
            account.provider == provider && constraints.survives_rule_filters(account.id)
        })
    }

    /// Accounts a new request could be placed on: those passing rule filters
    /// that are neither disabled nor cordoned.
    fn reachable(&self) -> impl Iterator<Item = &'a Account> + use<'a> {
        self.accounts()
            .filter(|account| !account.disabled && account.cordoned_at.is_none())
    }

    /// Whether there is a reachable account and every one of them passes `test`.
    fn every_reachable(&self, test: impl Fn(&Account) -> bool) -> bool {
        let mut reachable = self.reachable().peekable();
        reachable.peek().is_some() && reachable.all(test)
    }

    /// Handles rule-level unavailable policies
    /// - Hard-pinned accounts in `Health::Error` answer 502 (`PinnedAccountError`).
    /// - Hard pin or `Prefer` with `on_unavailable = Fail` refuses immediately
    ///   (after checking unrenewed / billing / refused on those accounts).
    /// - `on_unavailable = Wait` waits on those accounts' clocks and any
    ///   blocking rule end, up to `hold_seconds`.
    fn rule_answer(&self, attempt: &mut Attempt) -> Option<Answer> {
        if let Some(only) = &self.constraints.only {
            if only.is_hard_pin {
                return Some(self.hard_pin_answer(only, attempt));
            }
            if let Some(policy) = only.on_unavailable {
                return self.policy_answer(policy, &only.rule, &only.accounts, attempt);
            }
        }
        if let Some((policy, rule_id)) = &self.constraints.prefer_on_unavailable {
            let ids: Vec<AccountId> = self
                .constraints
                .preferred
                .iter()
                .map(|(id, _, _)| *id)
                .collect();
            return self.policy_answer(*policy, rule_id, &ids, attempt);
        }
        None
    }

    fn policy_answer(
        &self,
        policy: OnUnavailable,
        rule_id: &crate::id::RuleId,
        ids: &[AccountId],
        attempt: &mut Attempt,
    ) -> Option<Answer> {
        match policy {
            OnUnavailable::Fail => Some(Answer::Refuse(rule_unavailable(
                self.pool,
                self.request,
                rule_id,
                ids,
            ))),
            OnUnavailable::Wait => {
                let wait = self.retry_wait_for(ids);
                if let Some(answer) = self.wait(attempt, wait) {
                    return Some(answer);
                }
                if let Some(reserved) = reserved_block(self.pool, self.request, self.constraints) {
                    return Some(Answer::Refuse(reserved));
                }
                Some(Answer::Refuse(rule_unavailable(
                    self.pool,
                    self.request,
                    rule_id,
                    ids,
                )))
            }
            OnUnavailable::Pool => None,
        }
    }

    fn hard_pin_answer(&self, only: &OnlyConstraint, attempt: &mut Attempt) -> Answer {
        let is_api_pin_list = only.accounts.len() > 1
            && only.accounts.iter().any(|id| {
                self.pool
                    .account(*id)
                    .is_some_and(|a| a.auth_kind == AuthKind::ApiKey)
            });
        let accounts: Vec<&Account> = if is_api_pin_list {
            let head = only
                .accounts
                .first()
                .and_then(|id| self.pool.account(*id))
                .filter(|a| a.provider == self.request.provider);
            match head {
                Some(h) if h.auth_kind != AuthKind::ApiKey => vec![h],
                Some(_) => only
                    .accounts
                    .iter()
                    .filter_map(|id| self.pool.account(*id))
                    .filter(|a| {
                        a.provider == self.request.provider && a.auth_kind == AuthKind::ApiKey
                    })
                    .collect(),
                None => Vec::new(),
            }
        } else {
            self.accounts()
                .filter(|a| only.accounts.contains(&a.id))
                .collect()
        };
        let is_billing = |a: &Account| {
            reason_with_constraints(
                self.pool,
                a,
                self.request.model.as_ref(),
                None,
                self.constraints,
                self.now,
            ) == Some(Reason::Billing)
        };
        let is_unsupported = |a: &Account| {
            reason_with_constraints(
                self.pool,
                a,
                self.request.model.as_ref(),
                None,
                self.constraints,
                self.now,
            ) == Some(Reason::ModelUnsupported)
        };
        let is_refused = |a: &Account| matches!(attempt.tried(a.id), Some(TriedWhy::Refused(_)));
        // In an API-key pin list (`a,b`), if the final account reached on this
        // attempt refused the request (e.g. `a` billing-refused -> moved to `b`
        // -> `b` returned 403, or `a` returned 401 and did not advance), end on
        // that account's refusal.
        if is_api_pin_list
            && attempt.tried.last().is_some_and(|entry| {
                matches!(entry.why, TriedWhy::Refused(_))
                    && accounts.iter().any(|a| a.id == entry.account)
            })
        {
            return Answer::Refuse(self.refused_from_attempt(attempt));
        }
        let all_terminal = !accounts.is_empty()
            && accounts.iter().all(|a| {
                matches!(a.health, Health::Error(_))
                    || is_billing(a)
                    || is_unsupported(a)
                    || is_refused(a)
            });
        // If every hard-pinned account is in a terminal failure state (error,
        // billing, model-unsupported, or refused), answer with that failure
        // rather than 429 (and never 401 or 403).
        if all_terminal {
            if let Some(first_err) = accounts
                .iter()
                .find(|a| matches!(a.health, Health::Error(_)))
                && let Health::Error(err) = &first_err.health
            {
                return Answer::Refuse(Reply::PinnedAccountError {
                    account: first_err.id,
                    account_name: first_err.name.clone(),
                    code: err.code(),
                    detail: err.detail().clone(),
                    link: err.link().cloned(),
                });
            }
            if accounts.iter().all(|a| is_billing(a)) {
                return Answer::Refuse(Reply::Billing);
            }
            if accounts.iter().all(|a| is_unsupported(a)) {
                return Answer::Refuse(Reply::ModelUnsupported {
                    model: self.request.model.as_ref().map(|m| m.id().clone()),
                });
            }
            if let Some(reply) = self.refused_among(&accounts, attempt) {
                return Answer::Refuse(reply);
            }
            if accounts.iter().any(|a| is_billing(a)) {
                return Answer::Refuse(Reply::Billing);
            }
        }
        if let Some(reply) = self.unrenewed_among(&accounts, attempt) {
            return Answer::Refuse(reply);
        }
        if only.on_unavailable == Some(OnUnavailable::Wait) {
            let wait = self.retry_wait_for(&only.accounts);
            if let Some(answer) = self.wait(attempt, wait) {
                return answer;
            }
            if let Some(reserved) = reserved_block(self.pool, self.request, self.constraints) {
                return Answer::Refuse(reserved);
            }
            return Answer::Refuse(Reply::Exhausted(self.exhausted_for(&accounts, wait)));
        }
        Answer::Refuse(rule_unavailable(
            self.pool,
            self.request,
            &only.rule,
            &only.accounts,
        ))
    }

    /// Terminal answers (unrenewed, credits recheck/refusal, billing,
    /// model-unsupported, or all-refused) that waiting would not resolve.
    fn refusal(&self, attempt: &mut Attempt) -> Option<Answer> {
        if let Some(reply) = self.unrenewed(attempt) {
            return Some(Answer::Refuse(reply));
        }
        if let Some(answer) = self.credits_recheck(attempt) {
            return Some(answer);
        }
        let model = self.request.model.as_ref();
        let billing = |account: &Account| {
            reason_with_constraints(self.pool, account, model, None, self.constraints, self.now)
                == Some(Reason::Billing)
        };
        if self.every_reachable(billing) {
            return Some(Answer::Refuse(Reply::Billing));
        }
        // Every reachable account's ChatGPT plan refuses this model, so return
        // a terminal 400.
        let unsupported = |account: &Account| {
            reason_with_constraints(self.pool, account, model, None, self.constraints, self.now)
                == Some(Reason::ModelUnsupported)
        };
        if self.every_reachable(unsupported) {
            return Some(Answer::Refuse(Reply::ModelUnsupported {
                model: model.map(|m| m.id().clone()),
            }));
        }
        self.refused(attempt).map(Answer::Refuse)
    }

    fn unrenewed(&self, attempt: &Attempt) -> Option<Reply> {
        let accounts: Vec<&Account> = self.reachable().collect();
        self.unrenewed_among(&accounts, attempt)
    }

    fn unrenewed_among(&self, accounts: &[&Account], attempt: &Attempt) -> Option<Reply> {
        let tried = &attempt.tried;
        let only_unrenewed = !tried.is_empty()
            && tried
                .iter()
                .all(|entry| matches!(entry.why, TriedWhy::Unrenewed { .. }));
        let reached = !accounts.is_empty()
            && accounts
                .iter()
                .all(|account| attempt.tried(account.id).is_some());
        (only_unrenewed && reached).then(|| unrenewed(self.pool, attempt, self.now))
    }

    /// Picks the oldest usage-credits hold to recheck or relays a kept
    /// credits refusal.
    ///
    /// Ranks non-last-resort accounts ahead of overflow-reserved accounts so an
    /// outsider rechecks an overflow-reserved account only when no unreserved
    /// account can recheck.
    fn credits_recheck(&self, attempt: &mut Attempt) -> Option<Answer> {
        let (model, advisor) = (self.request.model.as_ref(), self.request.advisor.as_ref());
        let mut oldest: Option<((bool, u64), &Account)> = None;
        for account in self.reachable() {
            let Some(order) = oldest_hold(account, [model, advisor], self.now) else {
                if attempt.credits_refused.contains(&account.id) {
                    continue;
                }
                return None;
            };
            let rank = (self.constraints.is_last_resort(account.id), order);
            let better = oldest.is_none_or(|(kept, _)| rank < kept);
            if better
                && attempt.tried(account.id).is_none()
                && !attempt.is_rolled_off(account.id)
                && self.may_recheck(account)
            {
                oldest = Some((rank, account));
            }
        }
        if attempt.kept_credits_refusal {
            return Some(Answer::Refuse(Reply::KeptCreditsRefusal));
        }
        let (_, account) = oldest?;
        attempt.credits = CreditsRecheck::Out;
        Some(Answer::Serve(Serve {
            account: account.id,
            how: How::CreditsRecheck,
        }))
    }

    fn may_recheck(&self, account: &Account) -> bool {
        let (model, advisor) = (self.request.model.as_ref(), self.request.advisor.as_ref());
        !paused(account, self.now)
            && reason_for_recheck(
                self.pool,
                account,
                model,
                advisor,
                Some(self.constraints),
                self.now,
            )
            .is_none()
    }

    fn refused(&self, attempt: &Attempt) -> Option<Reply> {
        let accounts: Vec<&Account> = self.reachable().collect();
        self.refused_among(&accounts, attempt)
    }

    fn refused_among(&self, accounts: &[&Account], attempt: &Attempt) -> Option<Reply> {
        let refused = |why: Option<&TriedWhy>| matches!(why, Some(TriedWhy::Refused(_)));
        let any = attempt.tried.iter().any(|entry| refused(Some(&entry.why)));
        if !any
            || accounts.is_empty()
            || !accounts
                .iter()
                .all(|account| refused(attempt.tried(account.id)))
        {
            return None;
        }
        Some(self.refused_from_attempt(attempt))
    }

    fn refused_from_attempt(&self, attempt: &Attempt) -> Reply {
        let mut out = Vec::new();
        for entry in &attempt.tried {
            let TriedWhy::Refused(how) = &entry.why else {
                continue;
            };
            if let Some(account) = self.pool.account(entry.account) {
                let renewal = attempt.renewal(account.id);
                out.push(RefusedAccount {
                    name: account.name.clone(),
                    how: how.clone(),
                    refused: refusal_detail(account),
                    renewal: renewal.map(|cause| renewal_failed(account, cause)),
                });
            }
        }
        Reply::Refused { accounts: out }
    }

    /// Computes the soonest reset among rule-allowed, non-disabled,
    /// non-cordoned, non-error accounts, or `earliest_rule_end` if sooner.
    fn retry_wait(&self) -> Wait {
        let soonest = self
            .accounts()
            .filter(|account| {
                !account.disabled
                    && account.cordoned_at.is_none()
                    && !matches!(account.health, Health::Error(_))
            })
            .map(|account| match self.blocked_for(account) {
                Some(blocked) => (blocked, true),
                None => (UNTIMED, false),
            })
            .fold(
                None,
                |soonest: Option<(Duration, bool)>, (blocked, timed)| match soonest {
                    Some((kept, _)) if kept <= blocked => soonest,
                    Some(_) | None => Some((blocked, timed)),
                },
            );
        self.finish_wait(soonest)
    }

    fn retry_wait_for(&self, ids: &[AccountId]) -> Wait {
        let soonest = ids
            .iter()
            .filter_map(|id| self.pool.account(*id))
            .filter(|account| {
                self.constraints.survives_rule_filters(account.id)
                    && !matches!(account.health, Health::Error(_))
            })
            .map(|account| match self.blocked_for(account) {
                Some(blocked) => (blocked, true),
                None => (UNTIMED, false),
            })
            .fold(
                None,
                |soonest: Option<(Duration, bool)>, (blocked, timed)| match soonest {
                    Some((kept, _)) if kept <= blocked => soonest,
                    Some(_) | None => Some((blocked, timed)),
                },
            );
        self.finish_wait(soonest)
    }

    fn finish_wait(&self, soonest: Option<(Duration, bool)>) -> Wait {
        let rule_wait = self
            .constraints
            .earliest_rule_end
            .filter(|t| *t > self.now)
            .map(|t| (t - self.now, true));
        let chosen = match (soonest, rule_wait) {
            (Some((a, ta)), Some((b, tb))) => {
                if b < a {
                    Some((b, tb))
                } else {
                    Some((a, ta))
                }
            }
            (a, b) => a.or(b),
        };
        let Some((blocked, timed)) = chosen else {
            return Wait {
                seconds: whole_seconds(UNTIMED),
                resets_at: None,
            };
        };
        Wait {
            seconds: whole_seconds(blocked).max(1),
            resets_at: timed.then(|| self.now + blocked),
        }
    }

    fn blocked_for(&self, account: &Account) -> Option<Duration> {
        let now = self.now;
        blocking(
            self.pool,
            account,
            self.request,
            self.constraints.bucket_override,
        )
        .into_iter()
        .flatten()
        .filter(|at| *at > now)
        .map(|at| at - now)
        .max()
    }

    /// Returns a hold wait while hold budget remains, otherwise the single
    /// inline wait when `wait` is within [`INLINE_MAX`].
    fn wait(&self, attempt: &mut Attempt, wait: Wait) -> Option<Answer> {
        let seconds = Duration::from_secs(u64::from(wait.seconds));
        let now = self.now;
        let kind = if attempt.held < attempt.hold {
            WaitKind::Hold
        } else if !attempt.inline_wait_used && seconds <= INLINE_MAX {
            attempt.inline_wait_used = true;
            WaitKind::Inline
        } else {
            return None;
        };
        let until = match kind {
            WaitKind::Hold => self.hold_until(attempt, seconds),
            WaitKind::Inline => now + seconds,
        };
        attempt.waiting = Some(Waiting { since: now, kind });
        Some(Answer::Wait { until, kind })
    }

    fn hold_until(&self, attempt: &Attempt, seconds: Duration) -> Time {
        let now = self.now;
        let left = attempt.hold.saturating_sub(attempt.held);
        let mut until = (now + seconds).min(now + left).min(now + HOLD_SLEEP_MAX);
        let recheck_after = self.pool.standing(self.request.provider).recheck_after;
        if recheck_after > now {
            until = until.min(recheck_after);
        }
        if let Some(rule_end) = self.constraints.earliest_rule_end.filter(|t| *t > now) {
            until = until.min(rule_end);
        }
        until
    }

    /// Summarizes why the pool is exhausted, separating disabled and cordoned
    /// accounts from eligible capacity.
    fn exhausted(&self, wait: Wait) -> Exhausted {
        let eligible: Vec<&Account> = self.reachable().collect();
        self.exhausted_for(&eligible, wait)
    }

    fn exhausted_for(&self, eligible: &[&Account], wait: Wait) -> Exhausted {
        let in_error = |refused: bool| {
            eligible
                .iter()
                .copied()
                .filter(move |account| errored(account) == Some(refused))
        };
        let eligible_count = u32::try_from(eligible.len()).unwrap_or(u32::MAX);
        let (code, resets_at) = match eligible_count {
            0 => (ExhaustedCode::NoEligibleAccount, None),
            _ => (ExhaustedCode::PoolExhausted, wait.resets_at),
        };
        let now = self.now;
        let routing_down = eligible.iter().copied().filter(|account| {
            !matches!(account.health, Health::Error(_))
                && account
                    .routing_failed_until
                    .is_some_and(|until| until > now)
        });
        Exhausted {
            model: self.request.model.as_ref().map(|model| model.id().clone()),
            code,
            retry_after: wait.seconds,
            resets_at,
            eligible: eligible_count,
            disabled: count(self.accounts().filter(|account| account.disabled)),
            cordoned: count(
                self.accounts()
                    .filter(|account| !account.disabled && account.cordoned_at.is_some()),
            ),
            need_login: named(in_error(false)),
            refused: named(in_error(true)),
            routing_down: named(routing_down),
        }
    }
}

fn rule_unavailable(
    pool: &Pool,
    request: &Request,
    rule: &crate::id::RuleId,
    ids: &[AccountId],
) -> Reply {
    let accounts = ids
        .iter()
        .filter_map(|id| pool.account(*id).map(|a| a.name.clone()))
        .collect();
    Reply::RuleUnavailable {
        rule: rule.clone(),
        accounts,
        model: request.model.as_ref().map(|m| m.id().clone()),
    }
}

/// The blocks with a clock of `account` for `request`.
fn blocking(
    pool: &Pool,
    account: &Account,
    request: &Request,
    bucket_override: Option<Bucket>,
) -> [Option<Time>; 11] {
    let quota = &account.quota;
    let thresholds = pool.settings.thresholds();
    let at_or_over = |used: Option<Used>, bucket| {
        used.is_some_and(|used| used.at_or_over(thresholds.for_bucket(bucket)))
    };
    let rest = match account.health {
        Health::Resting { until, .. } => Some(until),
        Health::Ok | Health::Error(_) => None,
    };
    let held = |model: Option<&Model>| credits_until(account, model);
    let model = request.model.as_ref();
    let five_hour = at_or_over(quota.five_hour.used(), Bucket::FiveHour)
        .then_some(quota.five_hour.resets_at)
        .flatten();
    let bucket = weekly_bucket_for(model, bucket_override);
    let limit = thresholds.for_bucket(bucket);
    let weekly_gates = governing_weekly_for(quota, model, bucket_override)
        .is_some_and(|used| used.at_or_over(limit));
    let over = |used: Option<Used>| used.is_some_and(|used| used.at_or_over(limit));
    let own = match bucket {
        Bucket::Fable => quota.fable,
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => quota.weekly,
        Bucket::Sonnet => Window::default(),
    };
    let own_reset = (weekly_gates && over(own.used()))
        .then_some(own.resets_at)
        .flatten();
    let shared_reset = (weekly_gates && bucket != Bucket::Weekly && over(quota.weekly.used()))
        .then_some(quota.weekly.resets_at)
        .flatten();
    // Standard per-minute API-key `tokens`/`requests`/ITPM/OTPM clocks:
    // contributes a reset only while a dimension gates.
    let api_reset = quota.api.as_deref().and_then(|api| {
        api.blocking_reset(
            thresholds.for_bucket(Bucket::Tokens),
            thresholds.for_bucket(Bucket::Requests),
        )
    });
    [
        rest,
        account.entitlement.as_ref().and_then(|e| e.until),
        account.routing_failed_until,
        account.credential_until,
        account.billing_until,
        held(model),
        held(request.advisor.as_ref()),
        five_hour,
        own_reset,
        shared_reset,
        api_reset,
    ]
}

fn credits_until(account: &Account, model: Option<&Model>) -> Option<Time> {
    let model = model?;
    account
        .credits
        .iter()
        .find(|hold| hold.key.matches(model))
        .and_then(|hold| hold.until)
}

fn oldest_hold(account: &Account, models: [Option<&Model>; 2], now: Time) -> Option<u64> {
    account
        .credits
        .iter()
        .filter(|hold| hold.until.is_some_and(|until| until > now))
        .filter(|hold| models.iter().flatten().any(|model| hold.key.matches(model)))
        .map(|hold| hold.order)
        .min()
}

fn refusal_detail(account: &Account) -> Option<Text> {
    match &account.health {
        Health::Error(reason) => match reason.code() {
            ErrorCode::Refused(_) => Some(reason.detail().clone()),
            ErrorCode::RefreshRejected | ErrorCode::CredentialRejected => None,
        },
        Health::Ok | Health::Resting { .. } => None,
    }
}

fn whole_seconds(length: Duration) -> u32 {
    u32::try_from(length.as_millis().div_ceil(1000)).unwrap_or(u32::MAX)
}

fn count<'a>(accounts: impl Iterator<Item = &'a Account>) -> u32 {
    u32::try_from(accounts.count()).unwrap_or(u32::MAX)
}

fn errored(account: &Account) -> Option<bool> {
    match &account.health {
        Health::Error(reason) => Some(match reason.code() {
            ErrorCode::Refused(_) => true,
            ErrorCode::RefreshRejected | ErrorCode::CredentialRejected => false,
        }),
        Health::Ok | Health::Resting { .. } => None,
    }
}

fn named<'a>(accounts: impl Iterator<Item = &'a Account>) -> Named {
    let mut named = Named::default();
    for account in accounts {
        if named.first.len() < MAX_NAMES {
            named.first.push(account.name.clone());
        } else {
            named.more = named.more.saturating_add(1);
        }
    }
    named
}
