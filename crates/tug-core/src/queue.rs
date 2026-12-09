//! The queue of acknowledged changes: an operator's change, an account
//! added, a launch registered or ended. Each is saved, and the store has
//! said so, before it takes effect.
//!
//! One task takes the jobs one at a time. For each it does the same four
//! steps: it checks the change under the lock, saves it and waits for the
//! store's answer with no lock held, applies it under the lock, and answers.
//! A save that fails leaves everything as it was. Jobs go one at a time, so
//! nothing a check looked at can change before the apply, except what a
//! request learns meanwhile, which the domain's `apply` checks again. A
//! caller that leaves does not undo a change: the task finishes the job it
//! has, and takes no other once the core stops.
//!
//! A token refresh does not come through here: no model request waits
//! behind an operator's command.
//!
//! A reload of the settings file comes through here too, so that it never
//! runs beside another change, and so does an edit of the file
//! ([`edit`]). Neither saves anything: the file is the record.
//!
//! Each kind of job has its own file: adding an account ([`add`]), an
//! operator's command ([`command`]), a launch's registration and end
//! ([`launch`]), the reload ([`reload`]) with the table of the settings that
//! take effect at a restart ([`restart`]), and the edits of the file. This
//! file holds the queue itself.

mod add;
mod command;
pub(crate) mod edit;
mod launch;
mod reload;
mod restart;
pub(crate) mod rules;

use tokio::sync::{mpsc, oneshot};
use tug_domain::{AccountId, Command, ModelPattern, RuleHolder, RuleId, SessionId};
use tug_providers::AccessToken;

use crate::core::Core;
use crate::error::Error;
use crate::launch::{Exit, LaunchId, NewLaunch, Registered};
use crate::sign_in::{SignInSave, SignedIn};
use crate::view::AccountView;

pub use add::AddAccount;
pub(crate) use add::adding;
pub use command::Outcome;
pub use reload::Reloaded;
pub use rules::{AddedRule, CordonOutcome, NewRule, ReleaseOutcome, RulesChanged};

/// How many changes wait for the queue at most.
pub(crate) const CAPACITY: usize = 32;

/// One change for the queue, with where its answer goes.
#[derive(Debug)]
pub(crate) enum Job {
    Add {
        new: AddAccount,
        minted: bool,
        answer: oneshot::Sender<Result<AccountView, Error>>,
    },
    ReplaceCredential {
        account: AccountId,
        key: AccessToken,
        answer: oneshot::Sender<Result<AccountView, Error>>,
    },
    Command {
        command: Command,
        answer: oneshot::Sender<Result<Outcome, Error>>,
    },
    Register {
        new: NewLaunch,
        answer: oneshot::Sender<Result<Registered, Error>>,
    },
    End {
        launch: LaunchId,
        exit: Exit,
        answer: oneshot::Sender<Result<(), Error>>,
    },
    /// A reload asked for, which always reports.
    Reload {
        answer: oneshot::Sender<Result<Reloaded, Error>>,
    },
    /// A reload the watcher asked for, which does nothing when the file
    /// holds the settings in force.
    Watched {
        answer: oneshot::Sender<Result<(), Error>>,
    },
    /// An edit of the settings file.
    Edit {
        edits: Vec<edit::SettingsEdit>,
        answer: oneshot::Sender<Result<edit::Edited, Error>>,
    },
    /// The account of a sign-in, added, or given the new tokens.
    SignIn {
        save: SignInSave,
        answer: oneshot::Sender<Result<SignedIn, Error>>,
    },
    /// Cordon, release, or rule mutation.
    Rule(RuleJob),
}

/// Rule, cordon, and release jobs serialized on the mutation queue.
#[derive(Debug)]
pub(crate) enum RuleJob {
    Cordon {
        account: AccountId,
        cordon: bool,
        answer: oneshot::Sender<Result<CordonOutcome, Error>>,
    },
    Release {
        account: AccountId,
        answer: oneshot::Sender<Result<ReleaseOutcome, Error>>,
    },
    AddRule {
        new: NewRule,
        answer: oneshot::Sender<Result<AddedRule, Error>>,
    },
    RemoveRule {
        id: RuleId,
        answer: oneshot::Sender<Result<(), Error>>,
    },
    Unpin {
        session: SessionId,
        launch: Option<LaunchId>,
        models: Vec<ModelPattern>,
        answer: oneshot::Sender<Result<RulesChanged, Error>>,
    },
    Unreserve {
        account: AccountId,
        holder: Option<RuleHolder>,
        models: Vec<ModelPattern>,
        answer: oneshot::Sender<Result<RulesChanged, Error>>,
    },
    ClearModelHold {
        session: SessionId,
        answer: oneshot::Sender<Result<RulesChanged, Error>>,
    },
    SessionEnded {
        session: SessionId,
        answer: oneshot::Sender<Result<(), Error>>,
    },
}

/// The queue's task: one job at a time, until the core stops.
pub(crate) async fn run(core: Core, mut jobs: mpsc::Receiver<Job>) {
    let cancel = core.inner().cancel.clone();
    loop {
        let job = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            job = jobs.recv() => job,
        };
        let Some(job) = job else {
            break;
        };
        core.take(job).await;
    }
}

impl Core {
    /// Executes `job` and sends back its result.
    ///
    /// Even if the caller drops its receiver while waiting, the mutation still
    /// runs to completion.
    async fn take(&self, job: Job) {
        match job {
            Job::Add {
                new,
                minted,
                answer,
            } => {
                let _ = answer.send(self.add(new, minted).await);
            }
            Job::ReplaceCredential {
                account,
                key,
                answer,
            } => {
                let _ = answer.send(self.replace_api_key(account, key).await);
            }
            Job::Command { command, answer } => {
                let _ = answer.send(self.change(command).await);
            }
            Job::Register { new, answer } => {
                let _ = answer.send(self.register(new).await);
            }
            Job::End {
                launch,
                exit,
                answer,
            } => {
                let _ = answer.send(self.end(launch, exit).await);
            }
            Job::Reload { .. }
            | Job::Watched { .. }
            | Job::Edit { .. }
            | Job::SignIn { .. }
            | Job::Rule(_) => self.take_other(job).await,
        }
    }

    async fn take_other(&self, job: Job) {
        match job {
            Job::Reload { answer } => {
                let _ = answer.send(self.read_settings(false).await);
            }
            Job::Watched { answer } => {
                let _ = answer.send(self.read_settings(true).await.map(|_| ()));
            }
            Job::Edit { edits, answer } => {
                let _ = answer.send(self.edit_settings(edits).await);
            }
            Job::SignIn { save, answer } => {
                let _ = answer.send(self.save_sign_in(save).await);
            }
            Job::Rule(job) => self.take_rule_job(job).await,
            Job::Add { .. }
            | Job::ReplaceCredential { .. }
            | Job::Command { .. }
            | Job::Register { .. }
            | Job::End { .. } => {}
        }
    }

    async fn take_rule_job(&self, job: RuleJob) {
        match job {
            RuleJob::Cordon {
                account,
                cordon,
                answer,
            } => {
                let _ = answer.send(self.run_cordon(account, cordon).await);
            }
            RuleJob::Release { account, answer } => {
                let _ = answer.send(self.run_release(account).await);
            }
            RuleJob::AddRule { new, answer } => {
                let _ = answer.send(self.run_add_rule(new).await);
            }
            RuleJob::RemoveRule { id, answer } => {
                let _ = answer.send(self.run_remove_rule(id).await);
            }
            RuleJob::Unpin {
                session,
                launch,
                models,
                answer,
            } => {
                let _ = answer.send(self.run_unpin(session, launch, models).await);
            }
            RuleJob::Unreserve {
                account,
                holder,
                models,
                answer,
            } => {
                let _ = answer.send(self.run_unreserve(account, holder, models).await);
            }
            RuleJob::ClearModelHold { session, answer } => {
                let _ = answer.send(self.run_clear_model_hold(session).await);
            }
            RuleJob::SessionEnded { session, answer } => {
                let _ = answer.send(self.run_session_ended(session).await);
            }
        }
    }
}

#[cfg(test)]
mod tests;
