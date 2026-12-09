//! A stand-in for the store: a task that takes every save from the core,
//! keeps it, and answers each that waits, with success unless the test says
//! writes fail.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tug_domain::{AccountId, Record, Time};

use crate::launch::{Launch, LaunchId, LaunchToken};
use crate::login::Credential;
use crate::save::{DecisionSave, NotSaved, PruneSave, Save, SessionSave, UsageSave};

/// What reached the stand-in, in order, without its acknowledgment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kept {
    Batched(Record),
    Records(Vec<Record>),
    Credential(AccountId, Credential),
    RemoveCredential(AccountId),
    Launch(Launch, LaunchToken),
    LaunchEnded(LaunchId, Time),
}

#[derive(Debug, Default)]
struct History {
    sessions: Vec<SessionSave>,
    decisions: Vec<DecisionSave>,
    usages: Vec<UsageSave>,
    prunes: Vec<PruneSave>,
}

/// The stand-in.
pub(crate) struct Disk {
    kept: Arc<Mutex<Vec<(Kept, bool)>>>,
    history: Arc<Mutex<History>>,
    failing: Arc<AtomicBool>,
}

impl Disk {
    pub(crate) fn start(mut saves: mpsc::Receiver<Save>) -> Disk {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let history = Arc::new(Mutex::new(History::default()));
        let failing = Arc::new(AtomicBool::new(false));
        let (record, hist, fail) = (
            Arc::clone(&kept),
            Arc::clone(&history),
            Arc::clone(&failing),
        );
        tokio::spawn(async move {
            while let Some(save) = saves.recv().await {
                let failed = fail.load(Ordering::SeqCst);
                let answer = if failed {
                    Err(NotSaved {
                        reason: "the disk is full".to_owned(),
                    })
                } else {
                    Ok(())
                };
                let (what, done, gate) = match save {
                    Save::Session(entry) => {
                        hist.lock().unwrap().sessions.push(entry);
                        continue;
                    }
                    Save::Decision(entry) => {
                        hist.lock().unwrap().decisions.push(entry);
                        continue;
                    }
                    Save::Usage(entry) => {
                        hist.lock().unwrap().usages.push(entry);
                        continue;
                    }
                    Save::Prune(entry) => {
                        hist.lock().unwrap().prunes.push(entry);
                        continue;
                    }
                    Save::BurnRate { .. }
                    | Save::OutsideSpend { .. }
                    | Save::QuotaSample { .. }
                    | Save::PruneSeries { .. }
                    | Save::ConcCap { .. }
                    | Save::SessionAffinity(_)
                    | Save::ClientUsage(_)
                    | Save::CreditLedger { .. } => continue,
                    Save::AdviceNotice { done, .. } | Save::CallbackToken { done, .. } => {
                        let _ = done.send(answer);
                        continue;
                    }
                    Save::Batched(one) => (Kept::Batched(one), None, None),
                    Save::Records {
                        records,
                        done,
                        gate,
                    } => (Kept::Records(records), Some(done), gate),
                    Save::Credential {
                        account,
                        credential,
                        done,
                    } => (Kept::Credential(account, credential), Some(done), None),
                    Save::RemoveCredential { account, done } => {
                        (Kept::RemoveCredential(account), Some(done), None)
                    }
                    Save::Launch {
                        launch,
                        token,
                        records,
                        done,
                        gate,
                    } => {
                        let _ = records;
                        (Kept::Launch(launch, token), Some(done), gate)
                    }
                    Save::LaunchEnded {
                        launch,
                        at,
                        records,
                        done,
                        gate,
                    } => {
                        let _ = records;
                        (Kept::LaunchEnded(launch, at), Some(done), gate)
                    }
                };
                if let Some(gate) = &gate
                    && !gate.try_start()
                {
                    if let Some(done) = done {
                        let _ = done.send(Err(NotSaved {
                            reason: "the save was cancelled".to_owned(),
                        }));
                    }
                    continue;
                }
                record
                    .lock()
                    .unwrap()
                    .push((what, done.is_some() && !failed));
                if let Some(gate) = &gate {
                    gate.finish();
                }
                if let Some(done) = done {
                    let _ = done.send(answer);
                }
            }
        });
        Disk {
            kept,
            history,
            failing,
        }
    }

    pub(crate) fn history_sessions(&self) -> Vec<SessionSave> {
        self.history.lock().unwrap().sessions.clone()
    }

    pub(crate) fn history_decisions(&self) -> Vec<DecisionSave> {
        self.history.lock().unwrap().decisions.clone()
    }

    pub(crate) fn history_usages(&self) -> Vec<UsageSave> {
        self.history.lock().unwrap().usages.clone()
    }

    pub(crate) fn history_prunes(&self) -> Vec<PruneSave> {
        self.history.lock().unwrap().prunes.clone()
    }

    /// From now on every write fails, or every write succeeds.
    pub(crate) fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// Everything that reached it, batched records left out, with whether
    /// it was written.
    pub(crate) fn kept(&self) -> Vec<(Kept, bool)> {
        self.kept
            .lock()
            .unwrap()
            .iter()
            .filter(|(kept, _)| !matches!(kept, Kept::Batched(_)))
            .cloned()
            .collect()
    }

    /// The credentials written for `account`, in order.
    pub(crate) fn credentials(&self, account: AccountId) -> Vec<Credential> {
        self.kept()
            .into_iter()
            .filter_map(|(kept, written)| match kept {
                Kept::Credential(of, credential) if of == account && written => Some(credential),
                Kept::Credential(..)
                | Kept::Batched(_)
                | Kept::Records(_)
                | Kept::RemoveCredential(_)
                | Kept::Launch(..)
                | Kept::LaunchEnded(..) => None,
            })
            .collect()
    }
}
