//! Rule, cordon, and release mutations serialized through the single-writer
//! queue, each saving its acknowledged records via
//! [`SaveGate`](crate::save::SaveGate) before mutating in-memory pool state.

use tug_domain::{
    AccountChoice, AccountId, Command, Event as PoolEvent, Health, ModelChoice, ModelPattern,
    OnUnavailable, Reservation, Rule, RuleEnd, RuleEndReason, RuleHolder, RuleId, RuleScope,
    SessionId, When, apply, cordon_remaining, prepare,
};

use super::{Job, RuleJob};
use crate::core::{Core, State};
use crate::error::Error;
use crate::launch::{LaunchId, LaunchRuleEnd};
use crate::save::Save;
use crate::view::{self, AccountView};

/// Result of [`Core::cordon`] or [`Core::uncordon`].
#[derive(Debug, Clone, PartialEq)]
pub struct CordonOutcome {
    /// Updated account view.
    pub account: AccountView,
    /// Whether the account is now cordoned.
    pub cordoned: bool,
    /// Remaining live conversations or in-flight work draining off this
    /// account (`0` when safe to disable or remove).
    pub remaining: u32,
    /// Number of enabled, uncordoned, non-errored accounts still in service
    /// for the account's provider (`0` triggers a CLI warning).
    pub in_service: usize,
}

/// Result of [`Core::release`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseOutcome {
    /// Updated account view.
    pub account: AccountView,
    /// Unique conversation placements released from the account.
    pub released: u32,
    /// Whether the account is still the provider's current account (so new
    /// unpinned traffic will continue landing on it unless switched).
    pub still_current: bool,
}

/// Specification for creating a saved session or launch rule via
/// [`Core::add_rule`]. The core mints a fresh [`RuleId`] under the lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRule {
    /// Scope (`Session` or `Launch`). Standing and profile rules live in
    /// `config.toml`.
    pub scope: RuleScope,
    /// Optional provider and model filter.
    pub when: When,
    /// Optional account choice (`Prefer` or `Only`).
    pub accounts: Option<AccountChoice>,
    /// Optional model hold (`Only`) or block (`Never`).
    pub model: Option<ModelChoice>,
    /// Optional exclusive or overflow reservation.
    pub reserve: Option<Reservation>,
    /// Optional unavailable policy.
    pub on_unavailable: Option<OnUnavailable>,
    /// When the rule ends.
    pub ends: LaunchRuleEnd,
}

/// Result of [`Core::add_rule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedRule {
    /// The newly saved rule, with its minted ID and timestamps.
    pub rule: Rule,
    /// For session-scoped rules: whether the core had seen this session
    /// recently (`Some(false)` allows callers such as `tug pin` to warn on
    /// stderr without refusing the pin).
    pub session_seen: Option<bool>,
}

/// Summary of how many saved rules were removed or modified by an unpin,
/// unreserve, or clear-model-hold operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RulesChanged {
    /// Number of rules removed or updated.
    pub changed: usize,
}

impl Core {
    /// Cordons `account`: keeps existing conversations and pre-cordon pins,
    /// blocks new work and new pins.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`), [`Error::NotSaved`], or
    /// [`Error::Stopping`].
    pub async fn cordon(&self, account: AccountId) -> Result<CordonOutcome, Error> {
        self.queued(|answer| {
            Job::Rule(RuleJob::Cordon {
                account,
                cordon: true,
                answer,
            })
        })
        .await
    }

    /// Removes the cordon on `account`, returning it to normal rotation.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`), [`Error::NotSaved`], or
    /// [`Error::Stopping`].
    pub async fn uncordon(&self, account: AccountId) -> Result<CordonOutcome, Error> {
        self.queued(|answer| {
            Job::Rule(RuleJob::Cordon {
                account,
                cordon: false,
                answer,
            })
        })
        .await
    }

    /// Releases existing conversation placements on `account` without editing
    /// config or removing manual pins.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`) or [`Error::Stopping`].
    pub async fn release(&self, account: AccountId) -> Result<ReleaseOutcome, Error> {
        self.queued(|answer| Job::Rule(RuleJob::Release { account, answer }))
            .await
    }

    /// Adds a saved session or launch rule, persisting it via
    /// [`SaveGate`](crate::save::SaveGate) before mutating memory.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`, `AccountCordoned`, `RuleOverlap`,
    /// `IncompatibleRule`), [`Error::NotSaved`], or [`Error::Stopping`].
    pub async fn add_rule(&self, new: NewRule) -> Result<AddedRule, Error> {
        self.queued(|answer| Job::Rule(RuleJob::AddRule { new, answer }))
            .await
    }

    /// Removes one saved session or launch rule by ID.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownRule`), [`Error::NotSaved`], or
    /// [`Error::Stopping`].
    pub async fn remove_rule(&self, id: RuleId) -> Result<(), Error> {
        self.queued(|answer| Job::Rule(RuleJob::RemoveRule { id, answer }))
            .await
    }

    /// Removes pins for `session` (and optional `launch`), narrowed to
    /// `models` when non-empty.
    ///
    /// # Errors
    ///
    /// [`Error::NotSaved`] or [`Error::Stopping`].
    pub async fn unpin(
        &self,
        session: SessionId,
        launch: Option<LaunchId>,
        models: Vec<ModelPattern>,
    ) -> Result<RulesChanged, Error> {
        self.queued(|answer| {
            Job::Rule(RuleJob::Unpin {
                session,
                launch,
                models,
                answer,
            })
        })
        .await
    }

    /// Releases saved reservations on `account`, optionally narrowed to one
    /// `holder` and/or `models`.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`), [`Error::NotSaved`], or
    /// [`Error::Stopping`].
    pub async fn unreserve(
        &self,
        account: AccountId,
        holder: Option<RuleHolder>,
        models: Vec<ModelPattern>,
    ) -> Result<RulesChanged, Error> {
        self.queued(|answer| {
            Job::Rule(RuleJob::Unreserve {
                account,
                holder,
                models,
                answer,
            })
        })
        .await
    }

    /// Clears all session-scoped model holds (`only` and `never`) for
    /// `session`, leaving standing `model.never` rules intact.
    ///
    /// # Errors
    ///
    /// [`Error::NotSaved`] or [`Error::Stopping`].
    pub async fn clear_model_hold(&self, session: SessionId) -> Result<RulesChanged, Error> {
        self.queued(|answer| Job::Rule(RuleJob::ClearModelHold { session, answer }))
            .await
    }

    /// Ends `RuleEnd::SessionEnd` rules for a non-`tug claude` session whose
    /// process exited (`jobs/upkeep.rs`).
    pub(crate) async fn session_ended(&self, session: SessionId) -> Result<(), Error> {
        self.queued(|answer| Job::Rule(RuleJob::SessionEnded { session, answer }))
            .await
    }

    pub(super) async fn run_cordon(
        &self,
        account: AccountId,
        cordon: bool,
    ) -> Result<CordonOutcome, Error> {
        let (command, records) = self.with(|state, _, now| {
            let command = if cordon {
                Command::Cordon { account, at: now }
            } else {
                Command::Uncordon { account }
            };
            let records = prepare(&state.pool, &command)?;
            Ok::<_, Error>((command, records))
        })?;
        self.save_records_gated(records).await?;
        self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            let view = view::account(state, account, now)
                .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))?;
            let activity = state.open_on(account);
            let remaining = cordon_remaining(&state.pool, account, activity, now);
            let in_service = count_in_service(state, view.provider());
            Ok(CordonOutcome {
                account: view,
                cordoned: cordon,
                remaining,
                in_service,
            })
        })
    }

    pub(super) async fn run_release(&self, account: AccountId) -> Result<ReleaseOutcome, Error> {
        let command = Command::Release { account };
        self.with(|state, changed, now| {
            let changes = apply(&mut state.pool, &command, now)?;
            let released = changes
                .events
                .iter()
                .find_map(|event| {
                    if let PoolEvent::Released { conversations, .. } = event {
                        Some(*conversations)
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            changed.absorb(changes);
            let view = view::account(state, account, now)
                .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))?;
            let still_current = matches!(
                state.pool.current(view.provider()),
                tug_domain::Current::Auto(cur) | tug_domain::Current::Chosen(cur) if cur == account
            );
            Ok(ReleaseOutcome {
                account: view,
                released,
                still_current,
            })
        })
    }

    pub(super) async fn run_add_rule(&self, new: NewRule) -> Result<AddedRule, Error> {
        let (rule, records, session_seen) = self.with(|state, _, now| {
            let minted = state.mint(now);
            let id = RuleId::try_from(format!("r-{minted}").as_str())?;
            let ends = if new.reserve.as_ref().is_some_and(|r| r.permanent) {
                RuleEnd::Cleared
            } else {
                new.ends.resolve(now)
            };
            let session_seen = match &new.scope {
                RuleScope::Session(session) => Some(state.sessions.knows(session, now)),
                RuleScope::Launch(_) | RuleScope::Profile(_) | RuleScope::Standing(_) => None,
            };
            let rule = Rule {
                id,
                scope: new.scope,
                when: new.when,
                accounts: new.accounts,
                model: new.model,
                reserve: new.reserve,
                bucket: None,
                on_unavailable: new.on_unavailable,
                color: None,
                ends,
                created_at: now,
                last_seen_at: now,
                order: 0,
            };
            let cmd = Command::AddRule(rule.clone());
            let records = prepare(&state.pool, &cmd)?;
            Ok::<_, Error>((rule, records, session_seen))
        })?;
        self.save_records_gated(records).await?;
        let applied = self.with(|state, changed, now| {
            let cmd = Command::AddRule(rule.clone());
            match apply(&mut state.pool, &cmd, now) {
                Ok(changes) => {
                    changed.absorb(changes);
                    let stored = state
                        .pool
                        .rules()
                        .get(&rule.id)
                        .cloned()
                        .unwrap_or(rule.clone());
                    Ok(AddedRule {
                        rule: stored,
                        session_seen,
                    })
                }
                Err(err) => Err((err, now)),
            }
        });
        match applied {
            Ok(added) => Ok(added),
            Err((err, now)) => {
                // Compensate on disk if concurrent traffic observed a new model
                // between `prepare` and `apply` so disk never keeps a rejected rule.
                let _ = self
                    .save_records_gated(vec![tug_domain::Record::RuleRemoved {
                        id: rule.id,
                        ended_at: now,
                        reason: RuleEndReason::Removed,
                    }])
                    .await;
                Err(Error::Domain(err))
            }
        }
    }

    pub(super) async fn run_remove_rule(&self, id: RuleId) -> Result<(), Error> {
        let (command, records) = self.with(|state, _, now| {
            let command = Command::RemoveRule {
                id,
                at: now,
                reason: RuleEndReason::Removed,
            };
            let records = prepare(&state.pool, &command)?;
            Ok::<_, Error>((command, records))
        })?;
        self.save_records_gated(records).await?;
        self.with(|state, changed, now| {
            match apply(&mut state.pool, &command, now) {
                Ok(changes) => changed.absorb(changes),
                // If the rule expired via `advance()` while the delete was in
                // flight, the delete already committed on disk.
                Err(tug_domain::Error::UnknownRule(_)) => {}
                Err(err) => return Err(Error::Domain(err)),
            }
            Ok(())
        })
    }

    pub(super) async fn run_unpin(
        &self,
        session: SessionId,
        launch: Option<LaunchId>,
        models: Vec<ModelPattern>,
    ) -> Result<RulesChanged, Error> {
        self.run_rule_cleanup(|now| Command::Unpin {
            session,
            launch,
            models,
            at: now,
        })
        .await
    }

    pub(super) async fn run_unreserve(
        &self,
        account: AccountId,
        holder: Option<RuleHolder>,
        models: Vec<ModelPattern>,
    ) -> Result<RulesChanged, Error> {
        self.run_rule_cleanup(|now| Command::Unreserve {
            account,
            holder,
            models,
            at: now,
        })
        .await
    }

    pub(super) async fn run_clear_model_hold(
        &self,
        session: SessionId,
    ) -> Result<RulesChanged, Error> {
        self.run_rule_cleanup(|now| Command::ClearModelHold { session, at: now })
            .await
    }

    pub(super) async fn run_session_ended(&self, session: SessionId) -> Result<(), Error> {
        let _ = self
            .run_rule_cleanup(|now| Command::SessionEnded { session, at: now })
            .await?;
        Ok(())
    }

    async fn run_rule_cleanup(
        &self,
        make: impl FnOnce(tug_domain::Time) -> Command,
    ) -> Result<RulesChanged, Error> {
        let (command, records) = self.with(|state, _, now| {
            let command = make(now);
            let records = prepare(&state.pool, &command)?;
            Ok::<_, Error>((command, records))
        })?;
        let changed_count = records.len();
        self.save_records_gated(records).await?;
        self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            Ok(RulesChanged {
                changed: changed_count,
            })
        })
    }

    pub(super) async fn save_records_gated(
        &self,
        records: Vec<tug_domain::Record>,
    ) -> Result<(), Error> {
        if records.is_empty() {
            return Ok(());
        }
        self.save_interactive(|done, gate| Save::Records {
            records,
            done,
            gate: Some(gate),
        })
        .await?;
        Ok(())
    }
}

/// Counts accounts on `provider` that are neither disabled, cordoned, nor in
/// terminal error.
fn count_in_service(state: &State, provider: tug_domain::Provider) -> usize {
    state
        .pool
        .accounts()
        .iter()
        .filter(|a| a.provider() == provider)
        .filter(|a| !a.disabled() && !a.cordoned())
        .filter(|a| !matches!(a.health(), Health::Error(_)))
        .count()
}
