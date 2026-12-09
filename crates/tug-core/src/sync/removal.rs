//! Pending removal tombstones and session-change abandonment guards.

use std::time::Duration;

use http::Method;
use serde_json::{Value, json};
use tug_domain::Time;

use crate::core::Core;
use crate::sync::auth::sanitize_line;
use crate::sync::blob::{Row, SyncAccount, same_identity, sync_key_for, tombstone_json};
use crate::sync::{LEASE_SAFETY_MS, LOCK_TIMEOUT_S, REMOVAL_PENDING_MAX_MS};

/// One local account removal awaiting a tombstone write on `callback.net`.
#[derive(Debug, Clone)]
pub(crate) struct PendingRemoval {
    pub(crate) seq: u64,
    pub(crate) key: String,
    pub(crate) account: SyncAccount,
    pub(crate) removed_at: Time,
    /// Callback session seen when the removal was recorded, or `None` if no
    /// check had run yet (bound on first check).
    pub(crate) removed_under: Option<Option<String>>,
}

impl Core {
    /// Marks a local account removal as pending BEFORE any async call and
    /// spawns the background tombstone write + retry loop.
    ///
    /// Skipped when `account` is non-syncable (e.g. API key or unidentified)
    /// or was evicted by a remote tombstone (`sync.evicting`).
    pub(crate) fn on_account_removed_for_sync(
        &self,
        account_id: tug_domain::AccountId,
        snapshot: SyncAccount,
    ) {
        let Some(key) = snapshot.removal_key() else {
            return;
        };
        let now = (self.inner().now)();
        let seq = {
            let mut sync = self.inner().sync.lock();
            if sync.evicting.remove(&account_id) {
                return;
            }
            if sync.token.is_none() {
                return;
            }
            sync.next_removal_seq += 1;
            let seq = sync.next_removal_seq;
            let removed_under = sync.last_session.clone();
            sync.pending_removals.insert(
                key.clone(),
                PendingRemoval {
                    seq,
                    key: key.clone(),
                    account: snapshot,
                    removed_at: now,
                    removed_under,
                },
            );
            seq
        };

        let core = self.clone();
        self.inner().tasks.spawn(async move {
            core.drive_pending_removal(key, seq).await;
        });
    }

    async fn drive_pending_removal(self, key: String, seq: u64) {
        let timings = self.inner().sync.timings;
        for pause_opt in timings
            .removal_retries
            .iter()
            .copied()
            .map(Some)
            .chain(std::iter::once(None))
        {
            if self
                .record_removal(&key, seq, timings.removal_lock_wait)
                .await
            {
                return;
            }
            let still_same = {
                let sync = self.inner().sync.lock();
                sync.pending_removals
                    .get(&key)
                    .is_some_and(|p| p.seq == seq)
            };
            let Some(pause) = pause_opt.filter(|_| still_same) else {
                return;
            };
            tokio::select! {
                biased;
                () = self.inner().cancel.cancelled() => return,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// Attempts to write one pending removal's tombstone under the row's lock.
    pub(crate) async fn record_removal(&self, key: &str, seq: u64, wait: Duration) -> bool {
        let Some(pending) = self.eligible_pending_removal(key, seq) else {
            return false;
        };
        let Some(row) = self.locate_removal_row(key, seq, &pending.account).await else {
            return false;
        };
        let Some(lease) = self.acquire_removal_lock(key, seq, &row, wait).await else {
            return false;
        };
        let outcome = self
            .write_tombstone_under_lock(key, seq, &pending.account, &row, &lease.locked)
            .await;
        self.unlock_row(&row, lease.lease_end).await;
        outcome
    }

    fn eligible_pending_removal(&self, key: &str, seq: u64) -> Option<PendingRemoval> {
        let pending = self.pending_snapshot(key, seq)?;
        if self.drop_removal_if_lapsed(key, seq) {
            return None;
        }
        if !self.callback_has_token() {
            self.abandon_removal(key, seq, "this install is signed out of callback.net");
            return None;
        }
        let session = self.read_callback_session();
        if self.drop_removal_if_session_changed(key, seq, session.as_deref()) {
            return None;
        }
        Some(pending)
    }

    async fn locate_removal_row(&self, key: &str, seq: u64, account: &SyncAccount) -> Option<Row> {
        // Long-lived removals match strictly by exact `(account_uuid,
        // org_uuid)` key and never fall back to fuzzy name/identity lookup.
        let lookup = if account.long_lived {
            self.find_sync_row_by_key(key).await
        } else {
            self.find_sync_row(account).await
        };
        match lookup {
            Ok(Some(row)) => Some(row),
            Ok(None) => {
                self.settle_removal(key, seq);
                None
            }
            Err(err) => {
                if err.token.as_deref() == Some("error_not_found") {
                    self.settle_removal(key, seq);
                } else {
                    tracing::warn!(
                        reason = %sanitize_line(&err.message, 160),
                        "callback.net: could not read row to record removal yet; will retry"
                    );
                }
                None
            }
        }
    }

    async fn acquire_removal_lock(
        &self,
        key: &str,
        seq: u64,
        row: &Row,
        wait: Duration,
    ) -> Option<LockLease> {
        match self
            .lock_waiting(row, wait, || self.is_removal_still_pending(key, seq))
            .await
        {
            Ok(Some(lease)) => Some(lease),
            Ok(None) => {
                if self.is_removal_still_pending(key, seq) {
                    tracing::info!(
                        "callback.net: could not record removal yet because its lock is held; will retry"
                    );
                }
                None
            }
            Err(err) => {
                if err.token.as_deref() == Some("error_not_found") {
                    self.settle_removal(key, seq);
                } else {
                    tracing::warn!(
                        reason = %sanitize_line(&err.message, 160),
                        "callback.net: could not lock row for removal yet; will retry"
                    );
                }
                None
            }
        }
    }

    async fn write_tombstone_under_lock(
        &self,
        key: &str,
        seq: u64,
        removed_account: &SyncAccount,
        row: &Row,
        locked: &Value,
    ) -> bool {
        let session = self.read_callback_session();
        if let Some(current) = Row::from_wire(locked, None) {
            let mut sync = self.inner().sync.lock();
            sync.rows.insert(current.key.clone(), current.clone());
            if current.deleted_at.is_some() {
                drop(sync);
                self.settle_removal(key, seq);
                return false;
            }
        }
        if !self.is_removal_still_pending(key, seq) || self.account_back_here(key, removed_account)
        {
            self.settle_removal(key, seq);
            return false;
        }
        if self.drop_removal_if_lapsed(key, seq) {
            return false;
        }
        if self.drop_removal_if_session_changed(key, seq, session.as_deref()) {
            return false;
        }

        let stone = tombstone_json((self.inner().now)());
        match self
            .callback_call(
                Method::PATCH,
                &format!("User/Credential/{}", row.id),
                Some(&json!({ "Data": stone })),
                false,
            )
            .await
        {
            Ok(updated) => {
                if let Some(fresh) = Row::from_wire(&updated, Some(&stone)) {
                    let mut sync = self.inner().sync.lock();
                    sync.rows.insert(fresh.key.clone(), fresh);
                }
                self.settle_removal(key, seq);
                true
            }
            Err(err) => {
                if err.token.as_deref() == Some("error_not_found") {
                    self.settle_removal(key, seq);
                } else {
                    tracing::warn!(
                        reason = %sanitize_line(&err.message, 160),
                        "callback.net: could not patch removal tombstone; will retry"
                    );
                }
                false
            }
        }
    }

    pub(crate) fn pending_snapshot(&self, key: &str, seq: u64) -> Option<PendingRemoval> {
        let sync = self.inner().sync.lock();
        sync.pending_removals
            .get(key)
            .filter(|p| p.seq == seq)
            .cloned()
    }

    pub(crate) fn is_removal_still_pending(&self, key: &str, seq: u64) -> bool {
        let sync = self.inner().sync.lock();
        sync.pending_removals.get(key).is_some_and(|p| p.seq == seq)
    }

    pub(crate) fn settle_removal(&self, key: &str, seq: u64) {
        let mut sync = self.inner().sync.lock();
        if sync.pending_removals.get(key).is_some_and(|p| p.seq == seq) {
            sync.pending_removals.remove(key);
        }
    }

    pub(crate) fn abandon_removal(&self, key: &str, seq: u64, why: &str) {
        let removed = {
            let mut sync = self.inner().sync.lock();
            if sync.pending_removals.get(key).is_some_and(|p| p.seq == seq) {
                sync.pending_removals.remove(key)
            } else {
                None
            }
        };
        if removed.is_some() {
            tracing::warn!(
                key,
                why,
                "callback.net: pending account removal abandoned; account may return at next sync"
            );
        }
    }

    pub(crate) fn drop_removal_if_lapsed(&self, key: &str, seq: u64) -> bool {
        let now = (self.inner().now)();
        let lapsed = {
            let sync = self.inner().sync.lock();
            sync.pending_removals
                .get(key)
                .filter(|p| p.seq == seq)
                .is_some_and(|p| {
                    now - p.removed_at
                        > Duration::from_millis(u64::try_from(REMOVAL_PENDING_MAX_MS).unwrap_or(0))
                })
        };
        if lapsed {
            self.abandon_removal(key, seq, "callback.net did not take it within an hour");
            return true;
        }
        false
    }

    pub(crate) fn drop_removal_if_session_changed(
        &self,
        key: &str,
        seq: u64,
        session: Option<&str>,
    ) -> bool {
        let changed = {
            let mut sync = self.inner().sync.lock();
            let Some(pending) = sync.pending_removals.get_mut(key).filter(|p| p.seq == seq) else {
                return false;
            };
            match &pending.removed_under {
                None => {
                    pending.removed_under = Some(session.map(str::to_owned));
                    false
                }
                Some(bound) => bound.as_deref() != session,
            }
        };
        if changed {
            let why = if session.is_none() {
                "this install is signed out of callback.net"
            } else {
                "this install was signed in to callback.net again since"
            };
            self.abandon_removal(key, seq, why);
            return true;
        }
        false
    }

    fn account_back_here(&self, key: &str, removed: &SyncAccount) -> bool {
        self.with(|state, _, _| {
            state.pool.accounts().iter().any(|acct| {
                let Some(login) = state.logins.get(&acct.id()) else {
                    return false;
                };
                let id = login.credential().identity();
                if acct.has_custom_upstream() {
                    return false;
                }
                let Some(acct_key) = sync_key_for(acct.provider(), acct.auth_kind(), id) else {
                    return false;
                };
                if removed.long_lived {
                    return acct_key == key;
                }
                acct_key == key
                    || same_identity(
                        acct.provider(),
                        id,
                        acct.name().as_str(),
                        removed.provider,
                        &removed.identity,
                        &removed.name,
                    )
            })
        })
    }

    pub(crate) async fn lock_waiting<F>(
        &self,
        row: &Row,
        wait: Duration,
        mut wanted: F,
    ) -> Result<Option<LockLease>, crate::sync::auth::CallbackApiError>
    where
        F: FnMut() -> bool,
    {
        let until = (self.inner().now)() + wait;
        let recheck = self.inner().sync.timings.locked_recheck;
        loop {
            if !wanted() {
                return Ok(None);
            }
            let lease_start = (self.inner().now)();
            match self
                .callback_call(
                    Method::POST,
                    &format!("User/Credential/{}:lock", row.id),
                    Some(&json!({ "timeout": LOCK_TIMEOUT_S })),
                    false,
                )
                .await
            {
                Ok(locked) => {
                    let lease_end = Time::from_millis(
                        lease_start.as_millis() + LOCK_TIMEOUT_S * 1000 - LEASE_SAFETY_MS,
                    );
                    return Ok(Some(LockLease { locked, lease_end }));
                }
                Err(err) if err.token.as_deref() == Some("error_credential_locked") => {
                    if (self.inner().now)() >= until {
                        return Ok(None);
                    }
                    tokio::select! {
                        biased;
                        () = self.inner().cancel.cancelled() => return Ok(None),
                        () = tokio::time::sleep(recheck) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

pub(crate) struct LockLease {
    pub(crate) locked: Value,
    pub(crate) lease_end: Time,
}
