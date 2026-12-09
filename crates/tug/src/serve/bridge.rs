//! Persistence bridge forwarding `tug-core` saves and acknowledgments to
//! `tug-store`.
//!
//! Store methods enqueue onto the writer thread without blocking the async
//! executor. Only dropping `Store` blocks to flush pending batches and join
//! the writer thread, so teardown runs on Tokio's blocking pool.
//!
//! Batched writes have no per-call acknowledgment, so the store tracks counts
//! of dropped and failed batched records. The bridge polls those counters
//! periodically and once more at shutdown, logs a warning whenever either
//! counter increases, and reports them to `Core` via [`report_losses_to`] for
//! `GET /v1/server`.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::mpsc::Receiver;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{
    Ack, Core, Credential, DecisionSave, LaunchToken, NotSaved, PassedOverSave, PruneSave, Save,
    SaveGate, SessionSave, UsageSave,
};
use tug_store::{
    Body, DecisionEntry, LaunchId, PassedOverRow, PruneCutoff, Secret, SessionEntry, Status, Store,
    TokenHash, UsageEntry,
};

/// How often the bridge reads what the store has lost. The store writes a
/// batch about once a second, so a full disk is heard of within a few
/// batches and fills the log with no more than a line for this long.
const LOSSES_EVERY: Duration = Duration::from_secs(5);

/// Spawns the persistence bridge task onto `tasks`.
///
/// Takes ownership of `store`, drains `saves` from [`tug_core::Running`], and
/// invokes `losses` with the store's dropped and failed batched-record counts
/// on each poll and at shutdown.
///
/// The task terminates when either:
///
/// - Every `Core` handle is dropped and `saves` closes.
/// - `stop` is cancelled (after `Core::shutdown` completes so in-flight token
///   refreshes can finish saving).
///
/// In both cases, all remaining saves in `saves` are forwarded before dropping
/// `store` on the blocking pool. Wait on `tasks` to ensure the store has
/// closed and released the state directory lock.
pub(crate) fn spawn(
    store: Store,
    saves: Receiver<Save>,
    tasks: &TaskTracker,
    stop: CancellationToken,
    losses: impl Fn(u64, u64) + Send + 'static,
) {
    tasks.spawn(drain(store, saves, stop, LOSSES_EVERY, losses));
}

/// Builds a weak callback forwarding store-loss counts to `core`.
///
/// Holds a [`Weak`] reference so the bridge itself never keeps `Core` (and its
/// save channel) alive past shutdown.
pub(crate) fn report_losses_to(core: &Arc<Core>) -> impl Fn(u64, u64) + Send + 'static {
    let core: Weak<Core> = Arc::downgrade(core);
    move |dropped, failed| {
        if let Some(core) = core.upgrade() {
            core.store_losses(dropped, failed);
        }
    }
}

/// The bridge's task, which reads the store's losses every `pace` and
/// hands each reading to `report`.
async fn drain(
    store: Store,
    mut saves: Receiver<Save>,
    stop: CancellationToken,
    pace: Duration,
    report: impl Fn(u64, u64) + Send,
) {
    let mut losses = Losses::new(report);
    let mut look = tokio::time::interval_at(Instant::now() + pace, pace);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut closed = false;
    loop {
        // Every branch is safe to drop: `tick` and `cancelled` hold nothing,
        // and `recv` loses no message. A look at the losses comes first, so
        // that a steady stream of saves cannot keep it waiting. The saves
        // come before the stop, so those already sent are written before a
        // stop is seen.
        tokio::select! {
            biased;
            _ = look.tick() => losses.read(&store.status()),
            save = saves.recv() => match save {
                Some(save) => forward(&store, save),
                None => break,
            },
            () = stop.cancelled(), if !closed => {
                // Reject new saves while continuing to drain buffered saves
                // until `recv` returns `None`.
                saves.close();
                closed = true;
            }
        }
    }
    losses.read(&store.status());
    // The drop writes what the store has queued and joins its writer thread,
    // which can take as long as one write.
    if let Err(error) = tokio::task::spawn_blocking(move || drop(store)).await {
        tracing::warn!(%error, "the store did not close cleanly");
    }
}

/// What the store had lost when the bridge last looked, and where each
/// reading goes.
struct Losses<R> {
    dropped: u64,
    failed: u64,
    report: R,
}

impl<R: Fn(u64, u64)> Losses<R> {
    fn new(report: R) -> Losses<R> {
        Losses {
            dropped: 0,
            failed: 0,
            report,
        }
    }

    /// Hands the store's two counts to `report`, and logs one line when the
    /// store has dropped or failed batched records since the last look: how
    /// many of each, and the store's error text, which names no account and
    /// holds no secret, or `none` when a later batch has cleared it. The
    /// text is written quoted, so a control character in a path prints as
    /// an escape.
    fn read(&mut self, status: &Status) {
        let (dropped, failed) = (status.dropped(), status.failed());
        (self.report)(dropped, failed);
        if dropped > self.dropped || failed > self.failed {
            let reason = status.error().map(ToString::to_string);
            tracing::warn!(
                dropped = dropped.saturating_sub(self.dropped),
                failed = failed.saturating_sub(self.failed),
                reason = ?reason.as_deref().unwrap_or("none"),
                "batched records were not saved"
            );
        }
        self.dropped = dropped;
        self.failed = failed;
    }
}

/// Dispatches one `Save` to the matching `tug-store` method.
///
/// The `match` is exhaustive so adding a new `Save` variant produces a compile
/// error until handled here.
fn forward(store: &Store, save: Save) {
    match save {
        Save::Batched(record) => store.send(record),
        Save::Records {
            records,
            gate: Some(gate),
            done,
        } => {
            let finish = gate.clone();
            store.save_if(
                records,
                move || gate.try_start(),
                ack_callback(done, "records", Some(finish)),
            );
        }
        Save::Records {
            records,
            gate: None,
            done,
        } => store.save(records, ack_callback(done, "records", None)),
        Save::Credential {
            account,
            credential,
            done,
        } => store.replace_credential(
            account,
            stored(&credential),
            ack_callback(done, "credential", None),
        ),
        Save::RemoveCredential { account, done } => {
            store.remove_credential(account, ack_callback(done, "removed credential", None));
        }
        Save::Launch {
            launch,
            token,
            records,
            gate: Some(gate),
            done,
        } => {
            let finish = gate.clone();
            if records.is_empty() {
                store.register_launch_if(
                    registered(launch, &token),
                    move || gate.try_start(),
                    ack_callback(done, "launch", Some(finish)),
                );
            } else {
                store.register_launch_with_rules_if(
                    registered(launch, &token),
                    records,
                    move || gate.try_start(),
                    ack_callback(done, "launch", Some(finish)),
                );
            }
        }
        Save::Launch {
            launch,
            token,
            records,
            gate: None,
            done,
        } => {
            if records.is_empty() {
                store.register_launch(
                    registered(launch, &token),
                    ack_callback(done, "launch", None),
                );
            } else {
                store.register_launch_with_rules(
                    registered(launch, &token),
                    records,
                    ack_callback(done, "launch", None),
                );
            }
        }
        Save::LaunchEnded {
            launch,
            at,
            records,
            gate: Some(gate),
            done,
        } => {
            let launch = LaunchId::from(u64::from(launch));
            let finish = gate.clone();
            if records.is_empty() {
                store.end_launch_if(
                    launch,
                    at,
                    move || gate.try_start(),
                    ack_callback(done, "launch ended", Some(finish)),
                );
            } else {
                store.end_launch_with_rules_if(
                    launch,
                    at,
                    records,
                    move || gate.try_start(),
                    ack_callback(done, "launch ended", Some(finish)),
                );
            }
        }
        Save::LaunchEnded {
            launch,
            at,
            records,
            gate: None,
            done,
        } => {
            let launch = LaunchId::from(u64::from(launch));
            if records.is_empty() {
                store.end_launch(launch, at, ack_callback(done, "launch ended", None));
            } else {
                store.end_launch_with_rules(
                    launch,
                    at,
                    records,
                    ack_callback(done, "launch ended", None),
                );
            }
        }
        Save::Session(entry) => store.send_session(session_entry(entry)),
        Save::Decision(entry) => store.send_decision(decision_entry(entry)),
        Save::Usage(entry) => store.send_usage(usage_entry(entry)),
        Save::Prune(cutoff) => store.send_prune(prune_cutoff(cutoff)),
        Save::BurnRate {
            account,
            bucket,
            slot,
        } => store.send_burn_rate(account, bucket, slot),
        Save::OutsideSpend {
            account,
            bucket,
            slot,
        } => store.send_outside_spend(account, bucket, slot),
        Save::QuotaSample { account, sample } => store.send_quota_sample(account, sample),
        Save::PruneSeries { min_at, max_at } => store.send_prune_series(min_at, max_at),
        Save::ConcCap { account, cap } => store.send_concurrency_cap(account, cap),
        Save::SessionAffinity(snapshot) => store.send_session_affinity(snapshot),
        Save::AdviceNotice {
            session,
            state,
            now,
            done,
        } => store.save_advice_notice(
            session,
            state,
            now,
            ack_callback(done, "advice notice", None),
        ),
        Save::CallbackToken { token, done } => {
            store.save_callback_token(
                token.map(stored_callback_token),
                ack_callback(done, "callback token", None),
            );
        }
        Save::ClientUsage(body) => {
            store.send_client_usage(body.map(|(v, val)| Body::new(v, val)));
        }
        Save::CreditLedger { account, body } => {
            store.send_credit_ledger(account, body.map(|(v, val)| Body::new(v, val)));
        }
    }
}

fn stored_callback_token(tok: tug_core::CallbackToken) -> tug_store::CallbackToken {
    tug_store::CallbackToken {
        access_token: Secret::from(tok.access_token),
        refresh_token: tok.refresh_token.map(Secret::from),
        token_type: tok.token_type,
        expires_in: tok.expires_in,
        client_id: tok.client_id,
        obtained_at: tok.obtained_at,
        signed_in_at: tok.signed_in_at,
    }
}

fn session_entry(save: SessionSave) -> SessionEntry {
    SessionEntry {
        id: save.id,
        client: save.client,
        launch_id: save.launch_id,
        folder: save.folder,
        pid: save.pid,
        pid_started_at: save.pid_started_at,
        title: save.title,
        first_seen_at: save.first_seen_at,
        last_seen_at: save.last_seen_at,
    }
}

fn decision_entry(save: DecisionSave) -> DecisionEntry {
    DecisionEntry {
        ts: save.ts,
        request_id: save.request_id,
        session_id: save.session_id,
        launch_id: save.launch_id,
        provider: save.provider,
        model: save.model,
        advisor_model: save.advisor_model,
        role: save.role,
        account_id: save.account_id,
        outcome_kind: save.outcome_kind,
        how: save.how,
        reason: save.reason,
        moved: save.moved,
        from_account_id: save.from_account_id,
        passed_over: save
            .passed_over
            .into_iter()
            .map(|PassedOverSave { account_id, reason }| PassedOverRow { account_id, reason })
            .collect(),
        rule_ids: save.rule_ids,
    }
}

fn usage_entry(save: UsageSave) -> UsageEntry {
    UsageEntry {
        ts: save.ts,
        request_id: save.request_id,
        session_id: save.session_id,
        account_id: save.account_id,
        provider: save.provider,
        client: save.client,
        model: save.model,
        effort: save.effort,
        status: save.status,
        input_tokens: save.input_tokens,
        output_tokens: save.output_tokens,
        cache_read_tokens: save.cache_read_tokens,
        cache_write_tokens: save.cache_write_tokens,
        tokens: save.tokens,
        cost_micro: save.cost_micro,
        client_key: save.client_key,
        capped: save.capped,
    }
}

fn prune_cutoff(save: PruneSave) -> PruneCutoff {
    PruneCutoff {
        decisions_before: save.decisions_before,
        usage_before: save.usage_before,
        ended_rules_before: save.ended_rules_before,
        sessions_before: save.sessions_before,
    }
}

/// Builds the writer-thread completion callback for an acknowledged save.
///
/// Real write failures are logged once at `warn` even if the caller dropped
/// its receiver. Intentional pre-start cancellations are not logged. Error
/// strings are formatted with `Debug` quoting so paths containing control
/// characters are escaped.
fn ack_callback(
    done: Ack,
    kind: &'static str,
    gate: Option<SaveGate>,
) -> impl FnOnce(Result<(), tug_store::Error>) + Send + 'static {
    move |result| {
        let cancelled = matches!(result, Err(tug_store::Error::Cancelled));
        if !cancelled && let Some(gate) = gate {
            gate.finish();
        }
        let answer = result.map_err(|error| match error {
            // The core mints another ID and tries again.
            tug_store::Error::LaunchExists(_) => NotSaved::id_taken(),
            tug_store::Error::File { .. }
            | tug_store::Error::Spawn(_)
            | tug_store::Error::Database { .. }
            | tug_store::Error::Locked { .. }
            | tug_store::Error::NewerDatabase { .. }
            | tug_store::Error::Corrupt { .. }
            | tug_store::Error::CredentialsUnreadable { .. }
            | tug_store::Error::NewerCredentials { .. }
            | tug_store::Error::UnknownLaunch(_)
            | tug_store::Error::Busy
            | tug_store::Error::Cancelled
            | tug_store::Error::Stopped => NotSaved {
                reason: error.to_string(),
            },
        });
        if !cancelled && let Err(not_saved) = &answer {
            tracing::warn!(save = kind, reason = ?not_saved.reason, "a save failed");
        }
        // A caller that stopped waiting has nobody to tell.
        let _ = done.send(answer);
    }
}

/// The core's `credential` as the credentials file keeps it: the two tokens,
/// when the access token expires, and the core's body with its version.
pub(crate) fn stored(credential: &Credential) -> tug_store::Credential {
    let (version, value) = credential.body();
    tug_store::Credential::new(
        Secret::from(credential.access().expose()),
        credential
            .refresh()
            .map(|refresh| Secret::from(refresh.expose())),
        credential.expires_at(),
        Body::new(version, value),
    )
}

/// A launch just registered, as the store keeps it. The store's hash is made
/// from the token, and from nothing else, so the core's own hash is not
/// passed on.
fn registered(launch: tug_core::Launch, token: &LaunchToken) -> tug_store::Launch {
    let tug_core::Launch {
        id,
        token_hash: _,
        started_at,
        body: (version, value),
    } = launch;
    tug_store::Launch::new(
        LaunchId::from(u64::from(id)),
        TokenHash::of(token.as_str()),
        started_at,
        Body::new(version, value),
    )
}

#[cfg(test)]
mod tests;
