//! The operator's commands: what each one changes, and the two steps that
//! put an acknowledged change on disk before it takes effect.

use crate::account::{Account, Health, NewAccount, Plan, Saved};
use crate::advance::advance;
use crate::changes::{Changes, Event, MoveWhy, Record, RestartSetting};
use crate::error::Error;
use crate::id::{AccountId, AccountName, LaunchId, ProfileName, RuleId, SessionId};
use crate::pool::{Current, Pool};
use crate::rules::{
    ConfigRules, ModelPattern, Rule, RuleEnd, RuleEndReason, RuleHolder, RuleScope,
    overlap::{
        check_new_rule, check_profile_activation, preempted_by_profiles,
        preempted_by_reload_profiles,
    },
    same_config_rule, same_patterns,
};
use crate::settings::{AccountSettings, Settings};
use crate::time::Time;

/// A change to the pool that the operator asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Make an account the current one of its provider, against the
    /// automatic rankings (`tug switch`).
    Switch {
        /// The account.
        account: AccountId,
    },
    /// Put an account back into rotation, and out of any error.
    Enable {
        /// The account.
        account: AccountId,
    },
    /// Take an account out of rotation.
    Disable {
        /// The account.
        account: AccountId,
    },
    /// Cordon an account against new conversations and new pins.
    Cordon {
        /// The account.
        account: AccountId,
        /// When the cordon takes effect (used to keep pre-cordon pins valid
        /// across restarts).
        at: Time,
    },
    /// Lift a cordon on an account (`tug accounts uncordon`).
    Uncordon {
        /// The account.
        account: AccountId,
    },
    /// Release existing conversation placements on an account. Leaves pins and
    /// reservations alone.
    Release {
        /// The account.
        account: AccountId,
    },
    /// Give an account a new name.
    Rename {
        /// The account.
        account: AccountId,
        /// Its new name.
        name: AccountName,
    },
    /// Take an account out of the pool.
    Remove {
        /// The account.
        account: AccountId,
    },
    /// Take the pool's settings, account settings, standing rules, and
    /// profiles from the config file again.
    Reload(Reload),
    /// Add an account to the end of the pool.
    Add(NewAccount),
    /// An account the pool has was signed in again, and its profile reported
    /// this plan.
    SignedIn {
        /// The account.
        account: AccountId,
        /// What the profile reported. A field it did not report is `None`
        /// and leaves the stored one.
        plan: Plan,
    },
    /// An API-key account's credential was replaced (`PUT
    /// /v1/accounts/{id}/credential`, `tug accounts set-key`). Ends any error,
    /// 401 cooldown, and billing cooldown immediately.
    CredentialReplaced {
        /// The account.
        account: AccountId,
    },
    /// Add (or replace an identical session slot for) a saved session or
    /// launch rule (`tug pin`, `tug reserve`, `tug hold-model`).
    AddRule(Rule),
    /// Remove a saved rule by ID (`tug rules rm`).
    RemoveRule {
        /// The rule ID.
        id: RuleId,
        /// When it ended.
        at: Time,
        /// Why it ended.
        reason: RuleEndReason,
    },
    /// Clear session pins. Also clears the launch's account choice when
    /// `launch` is named.
    Unpin {
        /// The session.
        session: SessionId,
        /// Optional launch associated with this session whose account choice
        /// should also be cleared.
        launch: Option<LaunchId>,
        /// Specific model patterns to unpin, or empty to clear every pin.
        models: Vec<ModelPattern>,
        /// Timestamp for removed records.
        at: Time,
    },
    /// Clear matching saved reservations on `account`, leaving pins in the same
    /// rule intact.
    Unreserve {
        /// The account.
        account: AccountId,
        /// Optional holder filter.
        holder: Option<RuleHolder>,
        /// Optional model pattern filter (empty matches all models on the
        /// account).
        models: Vec<ModelPattern>,
        /// Timestamp for removed records.
        at: Time,
    },
    /// Clear session model holds (`tug hold-model S --clear`), leaving pins,
    /// reservations, and standing `never` rules intact.
    ClearModelHold {
        /// The session.
        session: SessionId,
        /// Timestamp for removed records.
        at: Time,
    },
    /// Record that a `tug claude` or `tug env` launch started, activating its
    /// profile and optional launch rule.
    LaunchStarted {
        /// Launch identity.
        launch: LaunchId,
        /// Named profile, if any.
        profile: Option<ProfileName>,
        /// Launch-scoped rule, if any.
        rule: Option<Rule>,
        /// Launch start time.
        at: Time,
    },
    /// Record that a launch's client exited, ending its non-permanent launch
    /// rule and updating profile launch counts.
    LaunchEnded {
        /// Launch identity.
        launch: LaunchId,
        /// Exit timestamp.
        at: Time,
    },
    /// Record that a session's client exited, ending its `RuleEnd::SessionEnd`
    /// rules (while keeping permanent reservations and `RuleEnd::Cleared` pins).
    SessionEnded {
        /// The session.
        session: SessionId,
        /// Exit timestamp.
        at: Time,
    },
}

/// What a reload of the config file gives the pool: its settings, every
/// account's own settings, and standing rules plus profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reload {
    settings: Settings,
    accounts: Vec<(AccountId, AccountSettings)>,
    rules: Option<ConfigRules>,
}

impl Reload {
    /// The reload of `settings`, and of the settings `of` gives each account
    /// of `pool` by its name, in config order.
    #[must_use]
    pub fn new(
        pool: &Pool,
        settings: Settings,
        mut of: impl FnMut(&AccountName) -> AccountSettings,
    ) -> Reload {
        let accounts = pool
            .accounts
            .iter()
            .map(|account| (account.id, of(&account.name)))
            .collect();
        Reload {
            settings,
            accounts,
            rules: None,
        }
    }

    /// Attaches the config file's standing rules and profiles to this reload.
    #[must_use]
    pub fn with_rules(mut self, rules: ConfigRules) -> Reload {
        self.rules = Some(rules);
        self
    }

    /// Refuses this reload unless it gives settings for every account of
    /// `pool` and for no other.
    fn check(&self, pool: &Pool) -> Result<(), Error> {
        if let Some(missing) = pool
            .accounts
            .iter()
            .find(|account| self.of(account.id).is_none())
        {
            return Err(Error::MissingSettings(missing.id));
        }
        match self
            .accounts
            .iter()
            .find(|(id, _)| pool.account(*id).is_none())
        {
            Some((unknown, _)) => Err(Error::UnknownAccount(*unknown)),
            None => Ok(()),
        }
    }

    /// The settings this reload gives `account`.
    fn of(&self, account: AccountId) -> Option<&AccountSettings> {
        self.accounts
            .iter()
            .find(|(id, _)| *id == account)
            .map(|(_, settings)| settings)
    }
}

/// Validates `command` against `pool` and returns the acknowledged records to
/// persist before calling [`apply`]. Does not mutate `pool`.
///
/// Every operator-visible mutation is persisted before taking effect:
/// - `Add`, `Remove`, `Rename`, and `Disable` emit [`Record::Added`],
///   [`Record::Removed`], [`Record::Renamed`], or [`Record::Disabled`].
/// - `Enable` emits [`Record::Disabled`] when re-enabling and [`Record::Rests`]
///   when clearing an error or billing cooldown.
/// - `SignedIn` emits [`Record::Plan`] for updated plan fields and
///   [`Record::Rests`] when clearing errors or usage-credits holds.
/// - `Switch` emits [`Record::Current`] for the new manual selection.
///
/// Records are computed against a cloned account when needed, matching what
/// [`apply`] will apply. Commands that change no persisted state return an
/// empty vector. Commands execute serially, while concurrent request updates
/// learned between `prepare` and `apply` are returned by `apply` as batched
/// records.
///
/// # Errors
///
/// Returns [`Error::UnknownAccount`] if the command names a missing account,
/// [`Error::DuplicateAccount`] if `Add` reuses an existing ID,
/// [`Error::NameTaken`] if a name collides with another account,
/// [`Error::MissingSettings`] if `Reload` omits a pool account, or rule errors
/// when adding, removing, or activating invalid rules.
pub fn prepare(pool: &Pool, command: &Command) -> Result<Vec<Record>, Error> {
    let now = match command {
        Command::Cordon { at, .. }
        | Command::RemoveRule { at, .. }
        | Command::Unpin { at, .. }
        | Command::Unreserve { at, .. }
        | Command::ClearModelHold { at, .. }
        | Command::LaunchStarted { at, .. }
        | Command::LaunchEnded { at, .. }
        | Command::SessionEnded { at, .. } => *at,
        Command::AddRule(rule) => rule.created_at,
        Command::Reload(reload) => reload
            .rules
            .as_ref()
            .and_then(|r| {
                r.profiles
                    .first()
                    .or_else(|| r.standing.first())
                    .map(|rule| rule.created_at)
            })
            .unwrap_or_else(|| Time::from_millis(0)),
        Command::Switch { .. }
        | Command::Enable { .. }
        | Command::Disable { .. }
        | Command::Uncordon { .. }
        | Command::Release { .. }
        | Command::Rename { .. }
        | Command::Remove { .. }
        | Command::Add(_)
        | Command::SignedIn { .. }
        | Command::CredentialReplaced { .. } => Time::from_millis(0),
    };
    prepare_at(pool, command, now)
}

/// [`prepare`], carrying the caller's current clock `now` so acknowledged rule
/// removals emitted by `Command::Remove` and `Command::Reload` carry exact
/// `ended_at` timestamps and check profile reservation expiry accurately.
///
/// # Errors
///
/// As [`prepare`].
pub fn prepare_at(pool: &Pool, command: &Command, now: Time) -> Result<Vec<Record>, Error> {
    let found = check(pool, command)?;
    Ok(match command {
        Command::Add(_)
        | Command::Remove { .. }
        | Command::Rename { .. }
        | Command::Disable { .. }
        | Command::Enable { .. }
        | Command::SignedIn { .. }
        | Command::CredentialReplaced { .. }
        | Command::Switch { .. }
        | Command::Reload(_)
        | Command::Release { .. }
        | Command::Cordon { .. }
        | Command::Uncordon { .. } => prepare_account(pool, found, command, now),
        Command::AddRule(rule) => prepare_add_rule(pool, rule),
        Command::RemoveRule { id, at, reason } => vec![Record::RuleRemoved {
            id: id.clone(),
            ended_at: *at,
            reason: *reason,
        }],
        Command::Unpin {
            session,
            launch,
            models,
            at,
        } => prepare_strip_rules(
            unpin_targets(pool, session, *launch, models),
            clear_pin,
            |_| *at,
            RuleEndReason::Removed,
        ),
        Command::Unreserve {
            account,
            holder,
            models,
            at,
        } => prepare_strip_rules(
            unreserve_targets(pool, *account, holder.as_ref(), models),
            |rule| rule.reserve = None,
            |_| *at,
            RuleEndReason::Removed,
        ),
        Command::ClearModelHold { session, at } => prepare_strip_rules(
            clear_model_targets(pool, session),
            |rule| rule.model = None,
            |_| *at,
            RuleEndReason::Removed,
        ),
        Command::LaunchStarted { rule, .. } => rule
            .as_ref()
            .map(|r| prepare_add_rule(pool, r))
            .unwrap_or_default(),
        Command::LaunchEnded { launch, at } => prepare_launch_ended(pool, *launch, *at),
        Command::SessionEnded { session, at } => prepare_session_ended(pool, session, *at),
    })
}

fn prepare_account(
    pool: &Pool,
    found: Option<&Account>,
    command: &Command,
    now: Time,
) -> Vec<Record> {
    let unchanged = Vec::new();
    match command {
        Command::Add(new) => vec![Record::Added(new.clone())],
        Command::Remove { account } => {
            let mut records = vec![Record::Removed(*account)];
            let ended_at = |rule: &Rule| {
                if now > Time::from_millis(0) {
                    now
                } else {
                    rule.last_seen_at
                }
            };
            records.extend(prepare_strip_rules(
                unreserve_targets(pool, *account, None, &[]),
                |rule| rule.reserve = None,
                ended_at,
                RuleEndReason::AccountRemoved,
            ));
            records
        }
        Command::Rename { account, name } => match found {
            Some(found) if found.name == *name => unchanged,
            Some(_) | None => vec![Record::Renamed {
                account: *account,
                name: name.clone(),
            }],
        },
        Command::Disable { account } | Command::Enable { account } => {
            prepare_toggle(found, *account, matches!(command, Command::Disable { .. }))
        }
        Command::SignedIn { plan, .. } => found
            .map(|found| {
                made(found, |copy, changes| {
                    signed_in_account(copy, plan, changes)
                })
            })
            .unwrap_or_default(),
        Command::CredentialReplaced { .. } => found
            .map(|found| made(found, credential_replaced_account))
            .unwrap_or_default(),
        Command::Switch { account } => switched(pool, *account).into_iter().collect(),
        Command::Cordon { account, at } => match found {
            Some(found) if found.cordoned_at.is_some() => unchanged,
            Some(_) | None => vec![Record::Cordoned {
                account: *account,
                since: Some(*at),
            }],
        },
        Command::Uncordon { account } => match found {
            Some(found) if found.cordoned_at.is_none() => unchanged,
            Some(_) | None => vec![Record::Cordoned {
                account: *account,
                since: None,
            }],
        },
        Command::Reload(reload) => {
            let Some(config_rules) = &reload.rules else {
                return unchanged;
            };
            preempted_by_reload_profiles(pool, &config_rules.profiles, now)
                .into_iter()
                .map(|(id, reason)| Record::RuleRemoved {
                    id,
                    ended_at: now,
                    reason,
                })
                .collect()
        }
        Command::Release { .. }
        | Command::AddRule(_)
        | Command::RemoveRule { .. }
        | Command::Unpin { .. }
        | Command::Unreserve { .. }
        | Command::ClearModelHold { .. }
        | Command::LaunchStarted { .. }
        | Command::LaunchEnded { .. }
        | Command::SessionEnded { .. } => unchanged,
    }
}

fn prepare_toggle(found: Option<&Account>, account: AccountId, disabled: bool) -> Vec<Record> {
    let mut records = match found {
        Some(found) if found.disabled == disabled => Vec::new(),
        Some(_) | None => vec![Record::Disabled { account, disabled }],
    };
    if let (false, Some(found)) = (disabled, found) {
        records.extend(made(found, enable_account));
    }
    records
}

/// The records `change` makes of `found`, made on a copy of it, so that
/// [`prepare`] names them before [`apply`] makes them on the pool.
fn made(found: &Account, change: impl FnOnce(&mut Account, &mut Changes)) -> Vec<Record> {
    let mut copy = found.clone();
    let mut changes = Changes::default();
    change(&mut copy, &mut changes);
    changes.records
}

/// The record of a switch to `account`, when the choice is not already the
/// current one.
fn switched(pool: &Pool, account: AccountId) -> Option<Record> {
    let provider = pool.account(account)?.provider;
    let current = Current::Chosen(account);
    (pool.standings[provider.index()].current != current)
        .then_some(Record::Current { provider, current })
}

/// Re-validates `command`, advances `pool` to `now` with [`advance`], and
/// applies the change.
///
/// Returns the batched records and events (acknowledged records come from
/// [`prepare`]). For [`Command::Remove`], removal happens before [`advance`]
/// so no subsequent record references the removed account.
///
/// - `Switch` makes the account current as the operator's choice, whatever its
///   state, and starts no ramp. [`eligibility`](fn@crate::eligibility) reports
///   whether traffic will follow.
/// - `Disable` takes the account out of rotation and nothing else: the next
///   request rotates away.
/// - `Enable` puts it back, and also ends an error and a billing cooldown. It
///   leaves a quota rest, an entitlement record, a usage-credits hold, the
///   pacing and every reading.
/// - `Rename` gives the account its new name.
/// - `Remove` takes the account out, and forgets every place the pool
///   remembers it: as the current account, in the diversion memory, and in
///   the conversations' placements.
/// - `Reload` takes the new settings and every account's priority and
///   thresholds. The hold and the ramp keep the values the pool started with,
///   with one `RestartNeeded` event for each that differs, and each priority
///   that changes says so.
/// - `Add` puts the account at the end of the pool with nothing known about
///   it, awaiting its first weekly reading. The current account stays.
/// - `SignedIn` ends an error, takes each plan field the profile reported, and
///   drops every usage-credits hold when the plan changed.
///
/// # Errors
///
/// As [`prepare`], and then nothing has changed.
pub fn apply(pool: &mut Pool, command: &Command, now: Time) -> Result<Changes, Error> {
    check(pool, command)?;
    let mut changes = Changes::default();
    if let Command::Remove { account } = command {
        remove(pool, *account, now, &mut changes);
    }
    let mut lapsed = advance(pool, now);
    lapsed.append(changes);
    let out = &mut lapsed;
    match command {
        Command::Switch { account } => switch(pool, *account, out),
        Command::Enable { account } => enable(pool, *account, out),
        Command::Disable { account } => disable(pool, *account, out),
        Command::Cordon { account, at } => cordon(pool, *account, *at, out),
        Command::Uncordon { account } => uncordon(pool, *account, out),
        Command::Release { account } => release_account(pool, *account, now, out),
        Command::Rename { account, name } => rename(pool, *account, name, out),
        Command::Remove { .. } => {}
        Command::Reload(reload) => self::reload(pool, reload, now, out),
        Command::Add(new) => {
            let account = Account::restore(new.clone(), false, Saved::default());
            out.events.push(Event::Added {
                account: account.id,
            });
            out.unblocked.mark_shared();
            pool.accounts.push(account);
        }
        Command::SignedIn { account, plan } => signed_in(pool, *account, plan, out),
        Command::CredentialReplaced { account } => credential_replaced(pool, *account, out),
        Command::AddRule(rule) => add_rule(pool, rule, out),
        Command::RemoveRule { id, at, reason } => remove_rule(pool, id, *at, *reason, out),
        Command::Unpin {
            session,
            launch,
            models,
            ..
        } => strip_and_unblock(
            pool,
            unpin_targets(pool, session, *launch, models),
            clear_pin,
            None,
            out,
        ),
        Command::Unreserve {
            account,
            holder,
            models,
            ..
        } => strip_and_unblock(
            pool,
            unreserve_targets(pool, *account, holder.as_ref(), models),
            |rule| rule.reserve = None,
            Some(*account),
            out,
        ),
        Command::ClearModelHold { session, .. } => strip_and_unblock(
            pool,
            clear_model_targets(pool, session),
            |rule| rule.model = None,
            None,
            out,
        ),
        Command::LaunchStarted {
            launch,
            profile,
            rule,
            at,
        } => launch_started(pool, *launch, profile.as_ref(), rule.as_ref(), *at, out),
        Command::LaunchEnded { launch, at } => launch_ended(pool, *launch, *at, out),
        Command::SessionEnded { session, at } => session_ended(pool, session, *at, out),
    }
    Ok(lapsed)
}

/// The checks of a command, and the account it names when it names one.
fn check<'a>(pool: &'a Pool, command: &Command) -> Result<Option<&'a Account>, Error> {
    let named = match command {
        Command::Switch { account }
        | Command::Enable { account }
        | Command::Disable { account }
        | Command::Cordon { account, .. }
        | Command::Uncordon { account }
        | Command::Release { account }
        | Command::Rename { account, .. }
        | Command::Remove { account }
        | Command::SignedIn { account, .. }
        | Command::CredentialReplaced { account }
        | Command::Unreserve { account, .. } => Some(*account),
        Command::Reload(_)
        | Command::Add(_)
        | Command::AddRule(_)
        | Command::RemoveRule { .. }
        | Command::Unpin { .. }
        | Command::ClearModelHold { .. }
        | Command::LaunchStarted { .. }
        | Command::LaunchEnded { .. }
        | Command::SessionEnded { .. } => None,
    };
    let found = match named {
        Some(id) => Some(pool.account(id).ok_or(Error::UnknownAccount(id))?),
        None => None,
    };
    match command {
        Command::Rename { account, name } => taken(pool, Some(*account), name)?,
        Command::Add(new) => {
            if pool.account(new.id()).is_some() {
                return Err(Error::DuplicateAccount(new.id()));
            }
            taken(pool, None, new.name())?;
        }
        Command::Reload(reload) => reload.check(pool)?,
        Command::AddRule(rule) => check_add_rule(pool, rule)?,
        Command::RemoveRule { id, .. } => {
            let saved = pool
                .rules
                .get(id)
                .is_some_and(|r| matches!(r.scope, RuleScope::Session(_) | RuleScope::Launch(_)));
            if !saved {
                return Err(Error::UnknownRule(id.clone()));
            }
        }
        Command::LaunchStarted {
            profile, rule, at, ..
        } => {
            if let Some(name) = profile {
                check_profile_activation(pool, name, *at)?;
            }
            if let Some(rule) = rule {
                check_launch_profile_reserve(pool, profile.as_ref(), rule)?;
                check_add_rule(pool, rule)?;
            }
        }
        Command::Switch { .. }
        | Command::Enable { .. }
        | Command::Disable { .. }
        | Command::Cordon { .. }
        | Command::Uncordon { .. }
        | Command::Release { .. }
        | Command::Remove { .. }
        | Command::SignedIn { .. }
        | Command::CredentialReplaced { .. }
        | Command::Unpin { .. }
        | Command::Unreserve { .. }
        | Command::ClearModelHold { .. }
        | Command::LaunchEnded { .. }
        | Command::SessionEnded { .. } => {}
    }
    Ok(found)
}

fn check_add_rule(pool: &Pool, rule: &Rule) -> Result<(), Error> {
    if !matches!(rule.scope, RuleScope::Session(_) | RuleScope::Launch(_)) {
        return Err(Error::IncompatibleRule(
            "only session and launch rules can be added to the store",
        ));
    }
    if let Some(existing) = pool.rules.get(&rule.id)
        && !rule.replaces_session_rule(existing)
    {
        return Err(Error::DuplicateRule(rule.id.clone()));
    }
    check_new_rule(pool, rule, rule.created_at)
}

/// Refuses a launch reservation flag on a profile that already reserves.
fn check_launch_profile_reserve(
    pool: &Pool,
    profile: Option<&ProfileName>,
    rule: &Rule,
) -> Result<(), Error> {
    if rule.reserve.is_none() {
        return Ok(());
    }
    if let Some(name) = profile
        && pool
            .rules
            .profile(name)
            .is_some_and(|p| p.reserve.is_some())
    {
        return Err(Error::IncompatibleRule(
            "cannot add a launch reservation to a profile that already reserves",
        ));
    }
    Ok(())
}

/// Refuses `name` when an account other than `except` has it.
fn taken(pool: &Pool, except: Option<AccountId>, name: &AccountName) -> Result<(), Error> {
    let other = pool
        .accounts
        .iter()
        .any(|account| Some(account.id) != except && account.name == *name);
    if other { Err(Error::NameTaken) } else { Ok(()) }
}

/// `Switch`. A choice made on another account ends with this one.
fn switch(pool: &mut Pool, account: AccountId, changes: &mut Changes) {
    let Some(provider) = pool.account(account).map(|found| found.provider) else {
        return;
    };
    let standing = &mut pool.standings[provider.index()];
    let old = standing.current;
    let current = Current::Chosen(account);
    standing.current = current;
    if old != current {
        changes.records.push(Record::Current { provider, current });
    }
    changes.events.push(Event::Switched { account });
    let from = old.account();
    if from != Some(account) {
        changes.events.push(Event::Moved {
            provider,
            from,
            to: account,
            why: MoveWhy::Switch,
        });
    }
    if let Current::Chosen(released) = old
        && released != account
    {
        changes
            .events
            .push(Event::ChoiceReleased { account: released });
    }
    pool.first_sight_current(provider, account);
    changes.unblocked.mark_shared();
}

/// Enables the account and clears any stuck error state, 401 cooldown, routing
/// cooldown, or billing cooldown even if the account was not disabled.
fn enable(pool: &mut Pool, account: AccountId, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account) {
        enable_account(found, changes);
    }
}

fn enable_account(found: &mut Account, changes: &mut Changes) {
    if found.disabled {
        found.disabled = false;
        changes.events.push(Event::Enabled { account: found.id });
        changes.unblocked.mark_shared();
    }
    credential_replaced_account(found, changes);
}

/// Disables the account without overwriting any existing error state.
fn disable(pool: &mut Pool, account: AccountId, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account)
        && !found.disabled
    {
        found.disabled = true;
        changes.events.push(Event::Disabled { account });
    }
}

/// `Rename`.
fn rename(pool: &mut Pool, account: AccountId, name: &AccountName, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account)
        && found.name != *name
    {
        found.name = name.clone();
        changes.events.push(Event::Renamed { account });
    }
}

/// Removes the account and clears its provider's current selection if it was
/// current so the next request chooses by rank without a startup ramp.
fn remove(pool: &mut Pool, account: AccountId, now: Time, changes: &mut Changes) {
    let Some(index) = pool.accounts.iter().position(|found| found.id == account) else {
        return;
    };
    let provider = pool.accounts.remove(index).provider;
    let standing = &mut pool.standings[provider.index()];
    if standing.current.account() == Some(account) {
        standing.current = Current::None;
        changes.records.push(Record::Current {
            provider,
            current: Current::None,
        });
    }
    for served in &mut standing.served {
        if *served == Some(account) {
            *served = None;
        }
    }
    pool.conversations.forget_account(account);
    pool.burn_rates.forget(account);
    pool.concurrency.forget(account);
    if let Some(obs) = pool.current_obs[provider.index()].as_mut() {
        crate::rollover::forget_account_in_obs(obs, account);
    }
    pool.prune_draining(now);
    let targets = unreserve_targets(pool, account, None, &[]);
    apply_strip_rules(
        pool,
        targets,
        |rule| rule.reserve = None,
        Some(account),
        RuleEndReason::AccountRemoved,
        changes,
    );
    changes.events.push(Event::Removed { account });
}

/// Applies reloaded pool settings, account settings, and standing/profile rules.
///
/// Clears diversion cursors when standing rules change and preempts saved hard
/// pins or reservations that overlap an active profile reservation (config
/// profiles take precedence over saved rules).
fn reload(pool: &mut Pool, reload: &Reload, now: Time, changes: &mut Changes) {
    let old = pool.settings;
    let settings = &reload.settings;
    pool.settings = old.reloaded(settings);
    let mut changed = pool.settings != old;
    if settings.hold() != old.hold() {
        let setting = RestartSetting::Hold;
        changes.events.push(Event::RestartNeeded { setting });
    }
    if settings.ramp() != old.ramp() {
        let setting = RestartSetting::Ramp;
        changes.events.push(Event::RestartNeeded { setting });
    }
    if settings.adaptive() != old.adaptive() {
        let setting = RestartSetting::Adaptive;
        changes.events.push(Event::RestartNeeded { setting });
    }
    // Session-distribution on -> off drains existing pinned conversations;
    // turning it on cancels any drain in progress.
    let old_dist = old.distribute();
    let new_dist = pool.settings.distribute();
    if new_dist.is_on() {
        pool.draining.clear();
    } else if old_dist.is_on() {
        pool.draining = pool.conversations.pinned_keys(now).into_iter().collect();
    }
    let was_watching = old.expiry().enabled && old.expiry().preempt;
    pool.sync_expiry_observations(was_watching, now);
    for (id, own) in &reload.accounts {
        if let Some(found) = pool.account_mut(*id) {
            changed |= reload_account(found, own, changes);
        }
    }
    if let Some(config_rules) = &reload.rules {
        changed |= reload_rules(pool, config_rules.clone(), now, changes);
    }
    if changed {
        crate::fallback::sweep_fallback(pool, now, changes);
        changes.unblocked.mark_shared();
    }
}

fn reload_rules(pool: &mut Pool, config: ConfigRules, now: Time, changes: &mut Changes) -> bool {
    let standing_changed = pool.rules.standing.len() != config.standing.len()
        || pool
            .rules
            .standing
            .iter()
            .zip(&config.standing)
            .any(|(a, b)| !same_config_rule(a, b));
    let profiles_changed = pool.rules.profiles.len() != config.profiles.len()
        || config.profiles.iter().any(|r| {
            let RuleScope::Profile(name) = &r.scope else {
                return true;
            };
            pool.rules
                .profile(name)
                .is_none_or(|prev| !same_config_rule(prev, r))
        });
    if !standing_changed && !profiles_changed {
        return false;
    }
    pool.rules.replace_config(config);
    if standing_changed {
        // Reload clears per-route diversion cursors.
        for standing in &mut pool.standings {
            standing.served = [None; crate::model::CursorKey::COUNT];
        }
    }
    for (id, reason) in preempted_by_profiles(pool, now) {
        if let Some(removed) = pool.rules.remove_saved(&id) {
            if let Some(res) = removed.reserve {
                changes.events.push(Event::ReservationReleased {
                    id: id.clone(),
                    account: res.account,
                    reason,
                });
            }
            changes.events.push(Event::RuleEnded { id, reason });
        }
    }
    true
}

fn cordon(pool: &mut Pool, account: AccountId, at: Time, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account)
        && found.cordoned_at.is_none()
    {
        found.cordoned_at = Some(at);
        changes.events.push(Event::Cordoned { account });
    }
}

fn uncordon(pool: &mut Pool, account: AccountId, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account)
        && found.cordoned_at.take().is_some()
    {
        changes.events.push(Event::Uncordoned { account });
        changes.unblocked.mark_shared();
    }
}

fn release_account(pool: &mut Pool, account: AccountId, now: Time, changes: &mut Changes) {
    let conversations = pool.conversations.release_account(account, now);
    pool.prune_draining(now);
    changes.events.push(Event::Released {
        account,
        conversations,
    });
}

fn prepare_add_rule(pool: &Pool, rule: &Rule) -> Vec<Record> {
    let mut records = Vec::new();
    if let RuleScope::Session(session) = &rule.scope
        && let Some(old) = pool
            .rules
            .session(session)
            .iter()
            .find(|old| rule.replaces_session_rule(old))
        && old.id != rule.id
    {
        records.push(Record::RuleRemoved {
            id: old.id.clone(),
            ended_at: rule.created_at,
            reason: RuleEndReason::Removed,
        });
    }
    records.push(Record::RuleSaved(rule.clone()));
    records
}

fn add_rule(pool: &mut Pool, rule: &Rule, changes: &mut Changes) {
    let replaced = pool.rules.insert_saved(rule.clone());
    if let RuleScope::Session(session) = &rule.scope
        && rule.accounts.is_some()
    {
        // Pinning a session arms its move-advice cooldown.
        pool.note_advice_cooldown(session, rule.created_at);
    }
    if let Some(old) = replaced {
        if old.id != rule.id {
            changes.events.push(Event::RuleEnded {
                id: old.id,
                reason: RuleEndReason::Removed,
            });
            changes.events.push(Event::RuleAdded {
                id: rule.id.clone(),
            });
        } else {
            changes.events.push(Event::RuleUpdated {
                id: rule.id.clone(),
            });
        }
    } else {
        changes.events.push(Event::RuleAdded {
            id: rule.id.clone(),
        });
    }
    changes.unblocked.mark_shared();
}

fn remove_rule(
    pool: &mut Pool,
    id: &RuleId,
    _at: Time,
    reason: RuleEndReason,
    changes: &mut Changes,
) {
    if let Some(removed) = pool.rules.remove_saved(id) {
        if let Some(res) = removed.reserve {
            changes.events.push(Event::ReservationReleased {
                id: id.clone(),
                account: res.account,
                reason,
            });
        }
        changes.events.push(Event::RuleEnded {
            id: id.clone(),
            reason,
        });
        changes.unblocked.mark_shared();
    }
}

fn clear_pin(rule: &mut Rule) {
    rule.accounts = None;
    rule.on_unavailable = None;
}

fn prepare_strip_rules(
    targets: Vec<Rule>,
    mut strip: impl FnMut(&mut Rule),
    ended_at: impl Fn(&Rule) -> Time,
    reason: RuleEndReason,
) -> Vec<Record> {
    targets
        .into_iter()
        .map(|mut rule| {
            strip(&mut rule);
            if rule.has_effect() {
                Record::RuleSaved(rule)
            } else {
                let ended_at = ended_at(&rule);
                Record::RuleRemoved {
                    id: rule.id,
                    ended_at,
                    reason,
                }
            }
        })
        .collect()
}

fn apply_strip_rules(
    pool: &mut Pool,
    targets: Vec<Rule>,
    mut strip: impl FnMut(&mut Rule),
    released_account: Option<AccountId>,
    reason: RuleEndReason,
    changes: &mut Changes,
) -> bool {
    if targets.is_empty() {
        return false;
    }
    for mut rule in targets {
        let id = rule.id.clone();
        let _ = pool.rules.remove_saved(&id);
        strip(&mut rule);
        if let Some(account) = released_account {
            changes.events.push(Event::ReservationReleased {
                id: id.clone(),
                account,
                reason,
            });
        }
        if rule.has_effect() {
            pool.rules.update_saved_in_place(rule);
            changes.events.push(Event::RuleUpdated { id });
        } else {
            changes.events.push(Event::RuleEnded { id, reason });
        }
    }
    true
}

fn strip_and_unblock(
    pool: &mut Pool,
    targets: Vec<Rule>,
    strip: impl FnMut(&mut Rule),
    released_account: Option<AccountId>,
    changes: &mut Changes,
) {
    if apply_strip_rules(
        pool,
        targets,
        strip,
        released_account,
        RuleEndReason::Removed,
        changes,
    ) {
        changes.unblocked.mark_shared();
    }
}

fn unpin_targets(
    pool: &Pool,
    session: &SessionId,
    launch: Option<LaunchId>,
    models: &[ModelPattern],
) -> Vec<Rule> {
    let mut out = Vec::new();
    for rule in pool.rules.session(session) {
        if rule.accounts.is_some()
            && (models.is_empty() || same_patterns(&rule.when.models, models))
        {
            out.push(rule.clone());
        }
    }
    if models.is_empty()
        && let Some(id) = launch
        && let Some(rule) = pool.rules.launch(id)
        && rule.accounts.is_some()
    {
        out.push(rule.clone());
    }
    out
}

fn unreserve_targets(
    pool: &Pool,
    account: AccountId,
    holder: Option<&RuleHolder>,
    models: &[ModelPattern],
) -> Vec<Rule> {
    pool.rules
        .all()
        .filter(|r| matches!(r.scope, RuleScope::Session(_) | RuleScope::Launch(_)))
        .filter(|r| r.reserve.as_ref().is_some_and(|res| res.account == account))
        .filter(|r| holder.is_none_or(|h| r.holder().as_ref() == Some(h)))
        .filter(|r| models.is_empty() || same_patterns(r.reservation_models(), models))
        .cloned()
        .collect()
}

fn clear_model_targets(pool: &Pool, session: &SessionId) -> Vec<Rule> {
    pool.rules
        .session(session)
        .iter()
        .filter(|r| r.model.is_some())
        .cloned()
        .collect()
}

fn launch_started(
    pool: &mut Pool,
    launch: LaunchId,
    profile: Option<&ProfileName>,
    rule: Option<&Rule>,
    at: Time,
    changes: &mut Changes,
) {
    if let Some(name) = profile {
        pool.rules.note_launch_started(launch, name, at);
    }
    if let Some(rule) = rule {
        add_rule(pool, rule, changes);
    }
}

fn prepare_launch_ended(pool: &Pool, launch: LaunchId, at: Time) -> Vec<Record> {
    match pool.rules.launch(launch) {
        Some(rule) if !rule.is_permanent_reservation() => vec![Record::RuleRemoved {
            id: rule.id.clone(),
            ended_at: at,
            reason: RuleEndReason::SessionEnded,
        }],
        Some(_) | None => Vec::new(),
    }
}

fn launch_ended(pool: &mut Pool, launch: LaunchId, _at: Time, changes: &mut Changes) {
    let keep_permanent = pool
        .rules
        .launch(launch)
        .is_some_and(Rule::is_permanent_reservation);
    let (removed, released_profiles) = if keep_permanent {
        (None, pool.rules.detach_profile_launch(launch))
    } else {
        pool.rules.note_launch_ended(launch)
    };
    let mut unblocked = false;
    if let Some(removed) = removed {
        if let Some(res) = removed.reserve {
            changes.events.push(Event::ReservationReleased {
                id: removed.id.clone(),
                account: res.account,
                reason: RuleEndReason::SessionEnded,
            });
        }
        changes.events.push(Event::RuleEnded {
            id: removed.id,
            reason: RuleEndReason::SessionEnded,
        });
        unblocked = true;
    }
    for (id, account) in released_profiles {
        changes.events.push(Event::ReservationReleased {
            id,
            account,
            reason: RuleEndReason::SessionEnded,
        });
        unblocked = true;
    }
    if unblocked {
        changes.unblocked.mark_shared();
    }
}

fn prepare_session_ended(pool: &Pool, session: &SessionId, at: Time) -> Vec<Record> {
    pool.rules
        .session(session)
        .iter()
        .filter(|r| r.ends == RuleEnd::SessionEnd && !r.is_permanent_reservation())
        .map(|r| Record::RuleRemoved {
            id: r.id.clone(),
            ended_at: at,
            reason: RuleEndReason::SessionEnded,
        })
        .collect()
}

fn session_ended(pool: &mut Pool, session: &SessionId, _at: Time, changes: &mut Changes) {
    let ids: Vec<RuleId> = pool
        .rules
        .session(session)
        .iter()
        .filter(|r| r.ends == RuleEnd::SessionEnd && !r.is_permanent_reservation())
        .map(|r| r.id.clone())
        .collect();
    if ids.is_empty() {
        return;
    }
    for id in ids {
        if let Some(removed) = pool.rules.remove_saved(&id) {
            if let Some(res) = removed.reserve {
                changes.events.push(Event::ReservationReleased {
                    id: id.clone(),
                    account: res.account,
                    reason: RuleEndReason::SessionEnded,
                });
            }
            changes.events.push(Event::RuleEnded {
                id,
                reason: RuleEndReason::SessionEnded,
            });
        }
    }
    changes.unblocked.mark_shared();
}

/// Applies `own` to `found` and says whether any account setting changed.
fn reload_account(found: &mut Account, own: &AccountSettings, changes: &mut Changes) -> bool {
    let mut changed = reload_account_caps(found, own, changes);
    let next_upstream = own.upstream().cloned();
    if found.upstream != next_upstream {
        found.upstream = next_upstream;
        if found.has_custom_upstream() {
            found.awaiting_weekly = false;
        }
        changed = true;
    }
    let allow = own.allow_extra_usage()
        && found.provider == crate::model::Provider::Anthropic
        && found.is_subscription()
        && !found.has_custom_upstream();
    let prefer = allow && own.prefer_extra_usage();
    if found.allow_extra_usage != allow {
        found.allow_extra_usage = allow;
        changed = true;
    }
    if found.prefer_extra_usage != prefer {
        found.prefer_extra_usage = prefer;
        changed = true;
    }
    if found.auto_redeem_reset != own.auto_redeem_reset() {
        found.auto_redeem_reset = own.auto_redeem_reset();
        changed = true;
    }
    if found.allowed_models.as_slice() != own.allowed_models() {
        found.allowed_models = own.allowed_models().to_vec();
        changed = true;
    }
    let next_routing = own.routing().cloned();
    if found.routing != next_routing {
        found.routing = next_routing;
        found.clear_routing_failed(&mut changes.unblocked);
        changed = true;
    }
    changed
}

fn reload_account_caps(found: &mut Account, own: &AccountSettings, changes: &mut Changes) -> bool {
    let mut changed = false;
    if found.priority != own.priority() {
        found.priority = own.priority();
        changes
            .events
            .push(Event::PriorityChanged { account: found.id });
        changed = true;
    }
    if found.thresholds != own.thresholds() {
        found.thresholds = own.thresholds();
        changed = true;
    }
    if found.ends_at != own.ends_at() {
        found.ends_at = own.ends_at();
        changed = true;
    }
    if found.max_usage != own.max_usage() {
        found.max_usage = own.max_usage();
        changed = true;
    }
    if found.max_spend != own.max_spend() {
        found.max_spend = own.max_spend();
        changed = true;
    }
    changed
}

/// Applies a fresh sign-in: clears any error state (including account
/// refusals), merges reported plan fields, and drops usage-credits holds or
/// model denials when the plan changed.
fn signed_in(pool: &mut Pool, account: AccountId, plan: &Plan, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account) {
        signed_in_account(found, plan, changes);
    }
}

fn signed_in_account(found: &mut Account, plan: &Plan, changes: &mut Changes) {
    let account = found.id;
    let mut rests = recover(found, changes);
    found.clear_credential_rejected(&mut changes.unblocked);
    let (merged, clears_credits, clears_denials) = found.plan.merged(plan);
    if merged != found.plan {
        found.plan = merged;
        let plan = found.plan.clone();
        changes.records.push(Record::Plan { account, plan });
    }
    if clears_credits {
        rests |= drain_credits(found, changes);
    }
    if clears_denials {
        rests |= found.clear_all_model_denials(&mut changes.events, &mut changes.unblocked);
    }
    if found.subscription_lost.take().is_some() {
        changes.records.push(Record::SubscriptionLost {
            account,
            lost: None,
        });
    }
    if rests {
        changes.records.push(Record::rests_of(found));
    }
}

/// `CredentialReplaced`: rotating an API key immediately clears any stuck
/// error, 401 credential cooldown, and billing cooldown.
fn credential_replaced(pool: &mut Pool, account: AccountId, changes: &mut Changes) {
    if let Some(found) = pool.account_mut(account) {
        credential_replaced_account(found, changes);
    }
}

fn credential_replaced_account(found: &mut Account, changes: &mut Changes) {
    let recovered = recover(found, changes);
    found.clear_credential_rejected(&mut changes.unblocked);
    found.clear_routing_failed(&mut changes.unblocked);
    let billing = found.billing_until.take().is_some();
    if billing {
        changes.unblocked.mark_shared();
    }
    if recovered || billing {
        changes.records.push(Record::rests_of(found));
    }
}

/// Drops every usage-credits hold on `found` after a plan change, noting
/// whether any hold was dropped.
pub(crate) fn drain_credits(found: &mut Account, changes: &mut Changes) -> bool {
    let account = found.id;
    let mut drained = false;
    for hold in found.credits.drain(..) {
        if hold.until.is_some() {
            changes.unblocked.mark_credits(&hold.key);
        }
        changes.events.push(Event::CreditsHoldEnded {
            account,
            key: hold.key,
            removed: true,
        });
        drained = true;
    }
    drained
}

/// Ends `found`'s error, and says whether it was in one. A quota rest is not
/// an error and stays.
fn recover(found: &mut Account, changes: &mut Changes) -> bool {
    let Health::Error(_) = found.health else {
        return false;
    };
    found.health = Health::Ok;
    changes.events.push(Event::Recovered { account: found.id });
    changes.unblocked.mark_shared();
    true
}
