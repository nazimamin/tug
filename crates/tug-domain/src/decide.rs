//! Request routing (`decide`): selects an account for a request, waits when
//! capacity is temporarily unavailable, or produces a pool refusal reply.

mod distribute;
pub(crate) mod no_account;
pub(crate) mod rank;
mod recheck;
pub(crate) mod walk;

use crate::account::Account;
use crate::advance::advance;
use crate::changes::{Changes, Event, MoveWhy, Record};
use crate::decision::{Answer, Decision, How, PassedOver, Reply, Serve, Why};
use crate::fallback::{end_scope_if_recovered, note_fallback};
use crate::id::{AccountId, RuleId};
use crate::model::{Model, Provider};
use crate::pool::{Current, Narrowing, Pool, Standing};
use crate::quota::paused;
use crate::request::{Attempt, CreditsRecheck, Directed, DirectedHow, Request, WaitKind};
use crate::rules::{ActiveConstraints, Constraints, resolve};
use crate::settings::RECHECK_EVERY;
use crate::time::Time;

use rank::Scope;
use walk::Effects;

/// Chooses the account that serves `request` at `now`, waits when capacity may
/// open, or returns a refusal reply, committing all pool updates.
///
/// Advances the pool to `now` first, settles active rule constraints (blocking
/// refused models before inspecting accounts), filters out accounts excluded by
/// rules or other holders' exclusive reservations, then ranks remaining
/// candidates, commits pool effects, and updates conversation placement and
/// holder activity timestamps.
#[must_use = "the decision says where the request goes, and the changes must be saved"]
pub fn decide(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    now: Time,
) -> (Decision, Changes) {
    let mut changes = advance(pool, now);
    wake(attempt, now);
    observe_request(pool, request, now, &mut changes);
    // A usage-credits recheck that went upstream (`Admit::Go`) and returned
    // through `learn` is now spent. A recheck bounced in `admit` before going
    // upstream was already reset to `No`.
    if attempt.credits == CreditsRecheck::Out {
        attempt.credits = CreditsRecheck::Spent;
    }

    let constraints = match resolve(pool, request, now) {
        Constraints::ModelBlocked {
            model,
            pattern,
            rule,
        } => {
            return (
                early_refusal(
                    Reply::ModelBlocked {
                        model,
                        pattern,
                        rule: rule.clone(),
                    },
                    vec![rule],
                ),
                changes,
            );
        }
        Constraints::ModelHeld {
            model,
            allowed,
            rule,
        } => {
            return (
                early_refusal(
                    Reply::ModelHeld {
                        model,
                        allowed,
                        rule: rule.clone(),
                    },
                    vec![rule],
                ),
                changes,
            );
        }
        Constraints::Active(active) => active,
    };

    if let Some(reply) = no_account::rule_exclusion_refusal(pool, request, &constraints) {
        let scope = Scope {
            pool,
            request,
            attempt,
            constraints: &constraints,
            now,
        };
        let passed_over = passed_over(&scope, None, None);
        return (
            Decision {
                answer: Answer::Refuse(reply),
                passed_over,
                applied_rules: constraints.rule_ids,
            },
            changes,
        );
    }

    observe_rollover(pool, request, attempt, &constraints, now);

    let (serve, advisor) = match attempt.directed.take() {
        Some(directed) => {
            let serve = take_directed(pool, request, attempt, &constraints, directed, now);
            (serve, serve.and(request.advisor.as_ref()))
        }
        None if attempt.credits == CreditsRecheck::Spent => (None, None),
        None => {
            let chosen = walk::choose(pool, request, attempt, &constraints, now, true);
            commit(pool, request, attempt, &chosen.effects, now, &mut changes);
            let advisor = request.advisor.as_ref().filter(|_| chosen.with_advisor);
            (chosen.serve, advisor)
        }
    };
    let answer = match serve {
        Some(serve) => Answer::Serve(serve),
        None => no_account::answer(pool, request, attempt, &constraints, now),
    };
    let served = match &answer {
        Answer::Serve(serve) => Some(serve.account),
        Answer::Wait { .. } | Answer::Refuse(_) => None,
    };
    if let (Some(account), Some(key)) = (served, &request.conversation) {
        let model = request.model.as_ref();
        pool.conversations
            .record(key, account, model, constraints.bucket_override, now);
        let bucket = crate::quota::weekly_bucket_for(model, constraints.bucket_override);
        pool.first_sight_pin(request.provider, key, bucket, account, now);
    }
    end_scope_if_recovered(
        pool,
        request.provider,
        request.model.as_ref(),
        served,
        !attempt.tried.is_empty(),
        now,
        &mut changes,
    );
    let scope = Scope {
        pool,
        request,
        attempt,
        constraints: &constraints,
        now,
    };
    let passed_over = passed_over(&scope, served, advisor);
    (
        Decision {
            answer,
            passed_over,
            applied_rules: constraints.rule_ids,
        },
        changes,
    )
}

fn early_refusal(reply: Reply, applied_rules: Vec<RuleId>) -> Decision {
    Decision {
        answer: Answer::Refuse(reply),
        passed_over: Vec::new(),
        applied_rules,
    }
}

/// Charges elapsed wait time and clears transient failures when a waiting
/// request wakes to choose again.
fn wake(attempt: &mut Attempt, now: Time) {
    let Some(waiting) = attempt.waiting.take() else {
        return;
    };
    attempt.held = attempt.held.saturating_add(now - waiting.since);
    attempt.forget_recoverable();
    match waiting.kind {
        WaitKind::Hold => attempt.resends = 0,
        WaitKind::Inline => {}
    }
}

/// Serves a pre-directed detour or same-account retry when that account is
/// still present and passes rule filters.
fn take_directed(
    pool: &Pool,
    request: &Request,
    attempt: &Attempt,
    constraints: &ActiveConstraints,
    directed: Directed,
    now: Time,
) -> Option<Serve> {
    if pool.account(directed.account).is_some()
        && constraints.survives_rule_filters(directed.account)
    {
        let how = match directed.how {
            DirectedHow::Detour => How::Detour,
            DirectedHow::SameAccount => How::SameAccount,
        };
        return Some(Serve {
            account: directed.account,
            how,
        });
    }
    let scope = Scope {
        pool,
        request,
        attempt,
        constraints,
        now,
    };
    scope
        .alternate(&[])
        .filter(|alt| !paused(alt, now))
        .map(|alt| Serve {
            account: alt.id,
            how: How::Detour,
        })
}

/// Captures observation generation stamps before the walk and records resting
/// rollover observations on the global cursor and conversation bucket pin.
fn observe_rollover(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    constraints: &ActiveConstraints,
    now: Time,
) {
    if attempt.directed.is_some()
        || attempt.credits == CreditsRecheck::Spent
        || constraints.is_hard_pinned()
    {
        attempt.carried_gen = None;
        return;
    }
    let model = request.model.as_ref();
    let bucket_override = constraints.bucket_override;
    attempt.carried_gen = pool.observed_generation(
        request.provider,
        request.conversation.as_ref(),
        model,
        bucket_override,
        now,
    );
    pool.rest_on_current(request.provider, model, bucket_override, attempt);
    if let Some(key) = &request.conversation {
        pool.rest_on_pin(request.provider, key, model, bucket_override, attempt, now);
    }
}

/// Commits accumulated walk `effects` to `pool`, `attempt`, and `changes`.
fn commit(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    effects: &Effects,
    now: Time,
    changes: &mut Changes,
) {
    commit_session_effects(pool, request, attempt, effects);
    let provider = request.provider;
    let ramp = pool.settings.ramp().enabled();
    for account in pool
        .accounts
        .iter_mut()
        .filter(|account| account.provider == provider)
    {
        commit_account(account, effects, ramp, now);
    }
    let advisor = request.advisor.as_ref();
    let moved_to = commit_standing(pool, provider, advisor, effects, now, changes);
    if let Some(to) = moved_to {
        pool.first_sight_current(provider, to);
    }
    if let Some(pick) = effects.fallback {
        let should_ramp = note_fallback(
            pool,
            provider,
            pick,
            request.model.as_ref(),
            advisor,
            false,
            changes,
        );
        if should_ramp
            && ramp
            && let Some(account) = pool.account_mut(pick.account)
        {
            account.pace.ramp_from = Some(now);
        }
    }
}

fn commit_session_effects(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    effects: &Effects,
) {
    if let Some(id) = effects.rolled_off {
        attempt.mark_rolled_off(id);
    }
    if effects.drop_draining
        && let Some(key) = &request.conversation
    {
        pool.draining.remove(key);
    }
    if effects.advance_untagged {
        pool.untagged_cursor = pool.untagged_cursor.wrapping_add(1);
    }
}

fn commit_standing(
    pool: &mut Pool,
    provider: Provider,
    advisor: Option<&Model>,
    effects: &Effects,
    now: Time,
    changes: &mut Changes,
) -> Option<AccountId> {
    let standing = &mut pool.standings[provider.index()];
    commit_narrowing(standing, provider, advisor, effects.narrowing, now, changes);
    let moved_to = commit_move(standing, provider, effects.moved, changes);
    if let Some((key, account)) = effects.served {
        standing.served[key.index()] = Some(account);
    }
    if let (Some((key, around)), Some((_, to))) = (effects.diverted, effects.served) {
        changes.events.push(Event::Diverted { key, to, around });
    }
    if let Some((account, resting)) = effects.recheck {
        standing.recheck_after = now + RECHECK_EVERY;
        changes.events.push(Event::RecheckSent { account, resting });
    }
    if let (Some(served), Some(advisor)) = (effects.without_advisor, advisor) {
        let model = advisor.id().clone();
        changes
            .events
            .push(Event::RoutedWithoutAdvisor { model, served });
    }
    moved_to
}

fn commit_account(account: &mut Account, effects: &Effects, ramp: bool, now: Time) {
    if effects.flags_spent || effects.flags_spent_ids.contains(&account.id) {
        account.five_hour_reset_seen = false;
    }
    if ramp && effects.ramps.contains(&Some(account.id)) {
        account.pace.ramp_from = Some(now);
    }
    if effects.rerank_cleared == Some(account.id) {
        account.rerank_due = false;
    }
    if let Some((id, awaiting)) = effects.awaiting
        && id == account.id
    {
        account.awaiting_weekly = awaiting;
    }
}

fn commit_move(
    standing: &mut Standing,
    provider: Provider,
    moved: Option<(AccountId, MoveWhy)>,
    changes: &mut Changes,
) -> Option<AccountId> {
    let (to, why) = moved?;
    let from = standing.current.account();
    if from == Some(to) {
        return None;
    }
    let current = Current::Auto(to);
    let released = match standing.current {
        Current::Chosen(account) => Some(account),
        Current::None | Current::Auto(_) => None,
    };
    standing.current = current;
    changes.records.push(Record::Current { provider, current });
    changes.events.push(Event::Moved {
        provider,
        from,
        to,
        why,
    });
    if let Some(account) = released {
        changes.events.push(Event::ChoiceReleased { account });
    }
    Some(to)
}

fn commit_narrowing(
    standing: &mut Standing,
    provider: Provider,
    advisor: Option<&Model>,
    found: Option<Option<(u32, u32)>>,
    now: Time,
    changes: &mut Changes,
) {
    let Some(found) = found else {
        return;
    };
    let old = standing.narrowing.take();
    let (new, changed) = match found.zip(advisor) {
        Some(((eligible, of), advisor)) => {
            let (narrowing, changed) = narrowed(old, advisor, (eligible, of), now);
            (Some(narrowing), changed)
        }
        None => (None, old.is_some()),
    };
    standing.narrowing = new;
    if changed {
        changes.events.push(Event::NarrowingChanged { provider });
    }
}

fn narrowed(
    old: Option<Narrowing>,
    advisor: &Model,
    (eligible, of): (u32, u32),
    now: Time,
) -> (Narrowing, bool) {
    match old {
        Some(kept) if kept.model == *advisor.id() => {
            let changed = (kept.eligible, kept.of) != (eligible, of);
            let narrowing = Narrowing {
                eligible,
                of,
                at: now,
                ..kept
            };
            (narrowing, changed)
        }
        Some(_) | None => {
            let narrowing = Narrowing {
                model: advisor.id().clone(),
                eligible,
                of,
                at: now,
            };
            (narrowing, true)
        }
    }
}

fn passed_over(
    scope: &Scope<'_>,
    served: Option<AccountId>,
    advisor: Option<&Model>,
) -> Vec<PassedOver> {
    let model = scope.request.model.as_ref();
    let mut list = Vec::with_capacity(scope.pool.accounts.len());
    list.extend(
        scope
            .accounts()
            .filter(|account| Some(account.id) != served)
            .map(|account| {
                let why = match scope.attempt.tried(account.id) {
                    Some(tried) => Why::Tried(tried.clone()),
                    None => {
                        let held = scope.advisor_held(account);
                        let advisor = if held {
                            scope.request.advisor.as_ref()
                        } else {
                            advisor
                        };
                        scope
                            .reason(account, model, advisor)
                            .map_or(Why::Ranked, Why::Cannot)
                    }
                };
                PassedOver {
                    account: account.id,
                    why,
                }
            }),
    );
    list
}

fn observe_request(pool: &mut Pool, request: &Request, now: Time, changes: &mut Changes) {
    if let Some(model) = &request.model {
        pool.rules.observe_model(model.id());
    }
    if let Some(advisor) = &request.advisor {
        pool.rules.observe_model(advisor.id());
    }
    for rule in pool.rules.touch_holder(
        request.session(),
        request.launch,
        request.profile.as_ref(),
        now,
    ) {
        changes.records.push(Record::RuleSaved(rule));
    }
}
