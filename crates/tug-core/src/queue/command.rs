//! An operator's change to the pool, the job of [`Core::command`]: switch,
//! enable, disable, rename or remove. A rename edits the config file, and
//! its steps are in [`edit`](super::edit) with the file's other edits.

use tug_config::Edit;
use tug_domain::{AccountId, Command, Eligibility, Time, apply, eligibility, prepare_at};

use super::Job;
use crate::core::{Core, State};
use crate::error::Error;
use crate::save::Save;
use crate::view::{self, AccountView};

/// What an operator's command answers.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The account as it stands after the change, read in the hold of the
    /// lock that applied it. `None` after a removal and for a reload.
    pub account: Option<AccountView>,
    /// For a switch, whether a request with no model would go to the account,
    /// read in the same hold, so that the answer is about the pool the switch
    /// left. A switch's choice holds against both rankings, so it is eligible
    /// or names the first reason the account cannot serve. `None` for every
    /// other command.
    pub eligibility: Option<Eligibility>,
    /// For a removal, whether the account's table stayed in the config file,
    /// because the file's lock was held, the file failed its check or the disk
    /// refused. The removal stands. The table changes nothing until an account
    /// takes that name, and then gives it its priority and thresholds. `false`
    /// for every other command.
    pub table_left: bool,
}

impl Core {
    /// Runs an operator command against the pool: switch, enable, disable,
    /// rename, or remove.
    ///
    /// Returns the account's updated view (when still present) and, for a
    /// switch, whether traffic will follow it.
    ///
    /// - **Remove** persists the removal record, drops the account from memory,
    ///   then removes its credential and config table as best-effort cleanups.
    ///   If either cleanup fails, the removal still stands and the failure is
    ///   logged.
    /// - **Rename** moves the account's table in `config.toml` first so it
    ///   keeps its priority and thresholds, then saves the record and settles
    ///   the updated config under the same lock hold.
    /// - **Enable** also clears a prior refresh-token refusal so renewal can
    ///   be tried again.
    ///
    /// # Errors
    ///
    /// - [`Error::Domain`] when the domain rejects the change.
    /// - [`Error::NoCredential`] for `Command::Add` or
    ///   `Command::CredentialReplaced`, which go through [`Core::add_account`]
    ///   and [`Core::replace_credential`].
    /// - [`Error::TableLeft`] when a rename target already has a table in
    ///   `config.toml`.
    /// - [`Error::Config`] when renaming `config.toml` fails for another
    ///   reason.
    /// - [`Error::NotSaved`] when persisting the record fails (leaving state
    ///   unchanged).
    /// - [`Error::Stopping`] when the core is stopping.
    pub async fn command(&self, command: Command) -> Result<Outcome, Error> {
        self.queued(|answer| Job::Command { command, answer }).await
    }

    /// An operator's change. Renames and removals also edit the config file
    /// in [`edit`](super::edit). Every other command is saved and applied on
    /// its own.
    pub(super) async fn change(&self, command: Command) -> Result<Outcome, Error> {
        match command {
            Command::Add(_) | Command::CredentialReplaced { .. } => Err(Error::NoCredential),
            Command::Rename { account, name } => self.rename(account, name).await,
            Command::Remove { account } => self.remove(account).await,
            Command::Switch { .. }
            | Command::Enable { .. }
            | Command::Disable { .. }
            | Command::Cordon { .. }
            | Command::Uncordon { .. }
            | Command::Release { .. }
            | Command::AddRule(_)
            | Command::RemoveRule { .. }
            | Command::Unpin { .. }
            | Command::Unreserve { .. }
            | Command::ClearModelHold { .. }
            | Command::LaunchStarted { .. }
            | Command::LaunchEnded { .. }
            | Command::SessionEnded { .. }
            | Command::Reload(_)
            | Command::SignedIn { .. } => self.plain(command).await,
        }
    }

    /// A command that edits no file: its records saved, then applied, and
    /// the outcome read in the same hold.
    async fn plain(&self, command: Command) -> Result<Outcome, Error> {
        let records = self.with(|state, _, now| prepare_at(&state.pool, &command, now))?;
        if !records.is_empty() {
            self.save_interactive(|done, gate| Save::Records {
                records,
                done,
                gate: Some(gate),
            })
            .await?;
        }
        let result = self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            if let Command::Enable { account } = &command
                && let Some(login) = state.logins.get_mut(account)
            {
                login.retry();
            }
            Ok::<_, Error>(outcome(state, &command, now))
        })?;
        if let Command::Disable { account } = command {
            self.inner().net.evict_lane(account);
        }
        Ok(result)
    }

    /// Removes an account: writes its record first, drops the account and its
    /// login from memory once acknowledged, then removes its credential and
    /// config table.
    ///
    /// The record on disk is the point of no return: after a restart the
    /// account is gone, so the running pool drops it even if removing the
    /// credential file entry fails. Dropping the login before sending
    /// `Save::RemoveCredential` guarantees that any concurrent token write from
    /// a refresh or upkeep finds no login when it completes and removes its own
    /// credential write (`login/renew.rs`).
    async fn remove(&self, account: AccountId) -> Result<Outcome, Error> {
        let command = Command::Remove { account };
        let sync_snapshot = self.snapshot_sync_account(account);
        let (records, name) = self.with(|state, _, now| {
            let records = prepare_at(&state.pool, &command, now)?;
            let name = state
                .pool
                .account(account)
                .map(|found| found.name().clone());
            Ok::<_, Error>((records, name))
        })?;
        self.save_interactive(|done, gate| Save::Records {
            records,
            done,
            gate: Some(gate),
        })
        .await?;
        self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            state.logins.remove(&account);
            state.sessions.forget_account(account);
            Ok::<_, Error>(())
        })?;
        if let Some(snapshot) = sync_snapshot {
            self.on_account_removed_for_sync(account, snapshot);
        }
        self.inner().net.set_account_routing(account, None);
        self.inner().net.evict_lane(account);
        let removed = self
            .save(|done| Save::RemoveCredential { account, done })
            .await;
        if let Err(not) = removed {
            tracing::error!(%account, %not, "a removed account's credential is still in the credentials file");
        }
        let table_left = match name {
            Some(name) => self.forget_table(account, Edit::RemoveAccount(name)).await,
            None => false,
        };
        Ok(Outcome {
            account: None,
            eligibility: None,
            table_left,
        })
    }
}

/// What `command`, just applied, answers: the account it named as it stands
/// now, and for a switch whether traffic will follow.
pub(super) fn outcome(state: &State, command: &Command, now: Time) -> Outcome {
    let named = match command {
        Command::Switch { account }
        | Command::Enable { account }
        | Command::Disable { account }
        | Command::Cordon { account, .. }
        | Command::Uncordon { account }
        | Command::Release { account }
        | Command::Rename { account, .. }
        | Command::SignedIn { account, .. }
        | Command::CredentialReplaced { account } => Some(*account),
        Command::Remove { .. }
        | Command::Reload(_)
        | Command::Add(_)
        | Command::AddRule(_)
        | Command::RemoveRule { .. }
        | Command::Unpin { .. }
        | Command::Unreserve { .. }
        | Command::ClearModelHold { .. }
        | Command::LaunchStarted { .. }
        | Command::LaunchEnded { .. }
        | Command::SessionEnded { .. } => None,
    };
    let switched = if let Command::Switch { account } = command {
        state.pool.account(*account)
    } else {
        None
    };
    Outcome {
        account: named.and_then(|account| view::account(state, account, now)),
        eligibility: switched.map(|found| eligibility(&state.pool, found, now)),
        table_left: false,
    }
}
