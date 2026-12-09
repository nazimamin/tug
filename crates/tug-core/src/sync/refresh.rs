//! Distributed 30-second refresh-lock coordination and error revival /
//! row-emptying.

use std::time::Duration;

use http::Method;
use serde_json::json;
use tug_domain::{AccountId, Provider, Time};
use tug_providers::{Profile, RefreshToken, Tokens};

use crate::core::Core;
use crate::login::renew::{Answer, lapse};
use crate::net::Lane;
use crate::sync::auth::sanitize_line;
use crate::sync::blob::{
    Blob, Row, SyncAccount, SyncTokens, TokenPair, held_elsewhere, holds_rejected_token, revives,
};
use crate::sync::{
    LEASE_SAFETY_MS, LOCK_TIMEOUT_S, MAX_LOCK_ROUNDS, MIN_REFRESH_BUDGET_MS, STORE_RESERVE_MS,
};

/// Result of coordinating one token refresh through `callback.net`.
pub(crate) enum RefreshCoord {
    /// Not signed in (or no row in store for a non-syncable/errored account):
    /// run the provider refresh directly without locking.
    Direct,
    /// Another install holds the lock (or store unreachable) and our access
    /// token is not yet expired and refresh was not forced: keep current token.
    KeepCurrent,
    /// Adopted newer tokens written by another install (do not call provider).
    Adopted(Blob),
    /// Provider refresh succeeded under lock (and was patched to `callback.net`
    /// unless a tombstone appeared).
    Renewed {
        tokens: Tokens,
        profile: Option<Box<Profile>>,
    },
    /// Lock could not be acquired for an expired or forced token. Fails
    /// transiently without marking the account in `Health::Error`.
    LockUnavailable,
    /// Provider refresh ran under lock and failed (lock already released).
    Failed(Answer),
}

enum LockRoundOutcome {
    Continue,
    Done(Box<RefreshCoord>),
}

impl Core {
    /// Coordinates one OAuth token refresh through `callback.net`'s 30-second
    /// advisory lock.
    pub(crate) async fn coordinate_refresh(
        &self,
        account_id: AccountId,
        provider: Provider,
        sent: &RefreshToken,
        held_lapse: Option<Time>,
        force: bool,
    ) -> RefreshCoord {
        if !self.callback_has_token() {
            return RefreshCoord::Direct;
        }
        let Some(account) = self.snapshot_sync_account(account_id) else {
            return RefreshCoord::Direct;
        };
        let mut row = match self.row_to_lock(&account).await {
            Ok(Some(row)) => row,
            Ok(None) => return RefreshCoord::Direct,
            Err(err) => {
                return self.stand_down(
                    account_id,
                    &account,
                    force,
                    &format!(
                        "callback.net could not be read ({})",
                        sanitize_line(&err.message, 120)
                    ),
                );
            }
        };

        let from_pair = TokenPair {
            access_token: account.access_token.clone(),
            refresh_token: sent.expose().to_owned(),
        };

        for _round in 1..=MAX_LOCK_ROUNDS {
            match self
                .run_lock_round(
                    account_id, provider, sent, held_lapse, force, &account, &from_pair, &mut row,
                )
                .await
            {
                LockRoundOutcome::Continue => continue,
                LockRoundOutcome::Done(coord) => return *coord,
            }
        }

        self.stand_down(
            account_id,
            &account,
            force,
            &format!("the callback.net lock was not to be had in {MAX_LOCK_ROUNDS} rounds"),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_lock_round(
        &self,
        account_id: AccountId,
        provider: Provider,
        sent: &RefreshToken,
        held_lapse: Option<Time>,
        force: bool,
        account: &SyncAccount,
        from_pair: &TokenPair,
        row: &mut Row,
    ) -> LockRoundOutcome {
        let lease_start = (self.inner().now)();
        let locked = match self
            .callback_call(
                Method::POST,
                &format!("User/Credential/{}:lock", row.id),
                Some(&json!({ "timeout": LOCK_TIMEOUT_S })),
                false,
            )
            .await
        {
            Ok(val) => val,
            Err(err) => {
                return self
                    .handle_lock_error(account_id, account, force, row, err)
                    .await;
            }
        };

        let lease_end =
            Time::from_millis(lease_start.as_millis() + LOCK_TIMEOUT_S * 1000 - LEASE_SAFETY_MS);
        let current = Row::from_wire(&locked, None).unwrap_or_else(|| row.clone());
        self.cache_row(&current);
        if let Some(blob) = self.adopted_from_locked(account_id, account, &current) {
            self.unlock_row(row, lease_end).await;
            tracing::info!(%account_id, by = %blob.by, "taking token already renewed on another install");
            return LockRoundOutcome::Done(Box::new(RefreshCoord::Adopted(blob)));
        }

        let Some(budget) = self.lease_refresh_budget(lease_end) else {
            self.unlock_row(row, lease_end).await;
            tracing::info!(%account_id, "callback.net lock took too long; retrying lock");
            return LockRoundOutcome::Continue;
        };
        let outcome = self
            .refresh_within_lease(
                account_id, provider, sent, held_lapse, account, from_pair, row, current,
                lease_end, budget,
            )
            .await;
        self.unlock_row(row, lease_end).await;
        LockRoundOutcome::Done(Box::new(outcome))
    }

    fn lease_refresh_budget(&self, lease_end: Time) -> Option<Duration> {
        let budget_ms = lease_end.as_millis() - STORE_RESERVE_MS - (self.inner().now)().as_millis();
        (budget_ms >= MIN_REFRESH_BUDGET_MS)
            .then(|| Duration::from_millis(u64::try_from(budget_ms).unwrap_or(0)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn refresh_within_lease(
        &self,
        account_id: AccountId,
        provider: Provider,
        sent: &RefreshToken,
        held_lapse: Option<Time>,
        account: &SyncAccount,
        from_pair: &TokenPair,
        row: &Row,
        current: Row,
        lease_end: Time,
        budget: Duration,
    ) -> RefreshCoord {
        match self
            .ask_with_budget(provider, Lane::Account(account_id), sent, Some(budget))
            .await
        {
            Answer::Granted { tokens, profile } => {
                self.finish_granted_under_lock(
                    account_id, sent, held_lapse, account, from_pair, row, current, lease_end,
                    tokens, profile,
                )
                .await
            }
            other @ (Answer::Refused { .. }
            | Answer::Failed(_)
            | Answer::Ambiguous(_)
            | Answer::Stopped) => RefreshCoord::Failed(other),
        }
    }

    fn cache_row(&self, row: &Row) {
        let mut sync = self.inner().sync.lock();
        sync.rows.insert(row.key.clone(), row.clone());
    }

    fn adopted_from_locked(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        current: &Row,
    ) -> Option<Blob> {
        if current.deleted_at.is_some() {
            return None;
        }
        let renewed_from = self.renewed_from_for(account_id);
        let by = self.inner().sync.by.as_str();
        held_elsewhere(current.blob.as_ref(), account, by, renewed_from.as_ref())
            .then(|| current.blob.clone())
            .flatten()
    }

    async fn handle_lock_error(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        force: bool,
        row: &mut Row,
        err: crate::sync::auth::CallbackApiError,
    ) -> LockRoundOutcome {
        if err.token.as_deref() == Some("error_not_found") {
            {
                let mut sync = self.inner().sync.lock();
                sync.rows.remove(&row.key);
            }
            match self.row_to_lock(account).await {
                Ok(Some(fresh)) => {
                    *row = fresh;
                    return LockRoundOutcome::Continue;
                }
                Ok(None) | Err(_) => {
                    return LockRoundOutcome::Done(Box::new(self.stand_down(
                        account_id,
                        account,
                        force,
                        "its callback.net row went away",
                    )));
                }
            }
        }
        if err.token.as_deref() != Some("error_credential_locked") {
            return LockRoundOutcome::Done(Box::new(self.stand_down(
                account_id,
                account,
                force,
                &format!(
                    "the callback.net lock could not be taken ({})",
                    sanitize_line(&err.message, 120)
                ),
            )));
        }

        if !force && !self.is_expired(account) {
            tracing::info!(
                %account_id,
                "another install is renewing this account's token; keeping current token until then"
            );
            return LockRoundOutcome::Done(Box::new(RefreshCoord::KeepCurrent));
        }

        if let Some(blob) = self.wait_for_holder_renewal(account_id, account, row).await {
            return LockRoundOutcome::Done(Box::new(RefreshCoord::Adopted(blob)));
        }
        LockRoundOutcome::Continue
    }

    async fn wait_for_holder_renewal(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        row: &Row,
    ) -> Option<Blob> {
        let timings = self.inner().sync.timings;
        let until = (self.inner().now)() + timings.locked_wait;
        while (self.inner().now)() < until {
            tokio::select! {
                biased;
                () = self.inner().cancel.cancelled() => return None,
                () = tokio::time::sleep(timings.locked_recheck) => {}
            }
            let Ok(val) = self
                .callback_call(
                    Method::GET,
                    &format!("User/Credential/{}", row.id),
                    None,
                    false,
                )
                .await
            else {
                continue;
            };
            let Some(fresh) = Row::from_wire(&val, None) else {
                continue;
            };
            {
                let mut sync = self.inner().sync.lock();
                sync.rows.insert(fresh.key.clone(), fresh.clone());
            }
            let renewed_from = self.renewed_from_for(account_id);
            let by = self.inner().sync.by.as_str();
            if fresh.deleted_at.is_none()
                && held_elsewhere(fresh.blob.as_ref(), account, by, renewed_from.as_ref())
                && let Some(blob) = fresh.blob
            {
                tracing::info!(%account_id, by = %blob.by, "adopted token renewed while waiting for lock");
                return Some(blob);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_granted_under_lock(
        &self,
        account_id: AccountId,
        sent: &RefreshToken,
        held_lapse: Option<Time>,
        account: &SyncAccount,
        from_pair: &TokenPair,
        row: &Row,
        mut stored: Row,
        lease_end: Time,
        tokens: Tokens,
        profile: Option<Box<Profile>>,
    ) -> RefreshCoord {
        {
            let mut sync = self.inner().sync.lock();
            sync.renewed_from.insert(account_id, from_pair.clone());
        }
        let now = (self.inner().now)();
        if now > lease_end {
            tracing::warn!(%account_id, "renewal outlasted the callback.net lock");
            if let Ok(val) = self
                .callback_call(
                    Method::GET,
                    &format!("User/Credential/{}", row.id),
                    None,
                    false,
                )
                .await
                && let Some(fresh) = Row::from_wire(&val, None)
            {
                let mut sync = self.inner().sync.lock();
                sync.rows.insert(fresh.key.clone(), fresh.clone());
                stored = fresh;
            }
        }
        if stored.deleted_at.is_some() {
            tracing::info!(%account_id, "account was removed on another install; not overwriting tombstone");
            let bg = self.clone();
            self.inner().tasks.spawn(async move {
                let _ = bg.callback_sync("tombstone").await;
            });
            return RefreshCoord::Renewed { tokens, profile };
        }

        let rotated = tokens.refresh().is_some_and(|r| r != sent);
        let refresh_expires_at = lapse(held_lapse, tokens.refresh_expires_at(), rotated, now);
        let refresh_str = tokens
            .refresh()
            .map(|r| r.expose().to_owned())
            .unwrap_or_else(|| sent.expose().to_owned());
        let sync_tokens = SyncTokens {
            access_token: tokens.access().expose().to_owned(),
            refresh_token: refresh_str,
            expires_at: tokens.expires_at(),
            refresh_expires_at,
        };
        if let Err(err) = self
            .patch_sync_row(&stored, account, &sync_tokens, false)
            .await
        {
            tracing::warn!(
                %account_id,
                reason = %sanitize_line(&err.message, 120),
                "callback.net: could not store renewed token"
            );
        }
        RefreshCoord::Renewed { tokens, profile }
    }

    async fn row_to_lock(
        &self,
        account: &SyncAccount,
    ) -> Result<Option<Row>, crate::sync::auth::CallbackApiError> {
        let keyed = account.sync_key().is_some();
        let find_cached = || -> Option<Row> {
            let sync = self.inner().sync.lock();
            if keyed && let Some(row) = sync.find_cached_row(account) {
                return Some(row);
            }
            account
                .refresh_token
                .as_deref()
                .and_then(|rt| sync.row_holding_refresh(rt))
        };
        if let Some(row) = find_cached() {
            return Ok(Some(row));
        }
        self.refresh_sync_rows().await?;
        if let Some(row) = find_cached() {
            return Ok(Some(row));
        }
        if !keyed || account.in_error {
            return Ok(None);
        }
        // First machine to touch this account: store minted tokens directly, or
        // create a placeholder row `{ pending: true }` to lock and prevent
        // copied-config races.
        let payload = if account.minted {
            account.tokens()
        } else {
            None
        };
        match self.create_sync_row(account, payload.as_ref()).await {
            Ok(Some(row)) => Ok(Some(row)),
            Ok(None) => {
                self.refresh_sync_rows().await?;
                Ok(find_cached())
            }
            Err(err) => {
                let _ = self.refresh_sync_rows().await;
                if let Some(row) = find_cached() {
                    return Ok(Some(row));
                }
                Err(err)
            }
        }
    }

    fn stand_down(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        force: bool,
        why: &str,
    ) -> RefreshCoord {
        if !force && !self.is_expired(account) {
            tracing::info!(%account_id, why, "not renewing without callback.net lock; keeping current token");
            return RefreshCoord::KeepCurrent;
        }
        tracing::warn!(%account_id, why, "not renewing without callback.net lock; waiting for lock");
        RefreshCoord::LockUnavailable
    }

    fn is_expired(&self, account: &SyncAccount) -> bool {
        (self.inner().now)() >= account.expires_at
    }

    /// Checks `callback.net` after a local account enters `Health::Error`:
    /// adopts a newer working token if another machine wrote one, else locks
    /// and empties the row (`refreshToken: ""`) if it holds the exact rejected
    /// refresh token.
    pub(crate) async fn sync_on_account_error(&self, account_id: AccountId) {
        if !self.callback_has_token() {
            return;
        }
        let Some(account) = self.snapshot_sync_account(account_id) else {
            return;
        };
        if account.sync_key().is_none() {
            return;
        }
        let row = match self.find_sync_row(&account).await {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(
                    %account_id,
                    reason = %sanitize_line(&err.message, 160),
                    "callback.net: could not check for revival token after error"
                );
                return;
            }
        };
        let Ok(raw) = self
            .callback_call(
                Method::GET,
                &format!("User/Credential/{}", row.id),
                None,
                false,
            )
            .await
        else {
            return;
        };
        let Some(fresh) = Row::from_wire(&raw, None) else {
            return;
        };
        {
            let mut sync = self.inner().sync.lock();
            sync.rows.insert(fresh.key.clone(), fresh.clone());
        }
        let Some(latest) = self.snapshot_sync_account(account_id) else {
            return;
        };
        if fresh.deleted_at.is_some() || !latest.in_error {
            return;
        }
        if revives(fresh.blob.as_ref(), &latest)
            && let Some(blob) = fresh.blob
        {
            self.adopt_sync_tokens(account_id, &blob, "revival after local rejection")
                .await;
            return;
        }
        if holds_rejected_token(fresh.blob.as_ref(), &latest) {
            let _ = self
                .mark_row_needs_sign_in(account_id, &latest, &fresh)
                .await;
        }
    }

    /// Empties a row still holding this install's rejected refresh token under
    /// its advisory lock.
    pub(crate) async fn mark_row_needs_sign_in(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        row: &Row,
    ) -> bool {
        let lease_start = (self.inner().now)();
        let locked = match self
            .callback_call(
                Method::POST,
                &format!("User/Credential/{}:lock", row.id),
                Some(&json!({ "timeout": LOCK_TIMEOUT_S })),
                false,
            )
            .await
        {
            Ok(val) => val,
            Err(err) => {
                if err.token.as_deref() != Some("error_credential_locked") {
                    tracing::warn!(
                        %account_id,
                        reason = %sanitize_line(&err.message, 120),
                        "callback.net: could not lock row to mark needs sign-in"
                    );
                }
                return false;
            }
        };
        let lease_end =
            Time::from_millis(lease_start.as_millis() + LOCK_TIMEOUT_S * 1000 - LEASE_SAFETY_MS);
        let emptied = self.empty_under_lock(account_id, account, &locked).await;
        self.unlock_row(row, lease_end).await;
        emptied
    }

    async fn empty_under_lock(
        &self,
        account_id: AccountId,
        account: &SyncAccount,
        locked: &serde_json::Value,
    ) -> bool {
        let Some(current) = Row::from_wire(locked, None) else {
            return false;
        };
        {
            let mut sync = self.inner().sync.lock();
            sync.rows.insert(current.key.clone(), current.clone());
        }
        if current.deleted_at.is_some() || !holds_rejected_token(current.blob.as_ref(), account) {
            if current.deleted_at.is_none()
                && revives(current.blob.as_ref(), account)
                && let Some(blob) = current.blob
            {
                self.adopt_sync_tokens(account_id, &blob, "revival while marking needs sign-in")
                    .await;
            }
            return false;
        }
        let Some(blob) = current.blob.as_ref() else {
            return false;
        };
        let marker = SyncTokens {
            access_token: blob.access_token.clone(),
            refresh_token: String::new(),
            expires_at: blob.expires_at,
            refresh_expires_at: None,
        };
        match self.patch_sync_row(&current, account, &marker, false).await {
            Ok(_) => {
                tracing::info!(
                    %account_id,
                    "callback.net: emptied rejected token row so it waits for sign-in"
                );
                true
            }
            Err(err) => {
                tracing::warn!(
                    %account_id,
                    reason = %sanitize_line(&err.message, 120),
                    "callback.net: could not patch needs-sign-in marker"
                );
                false
            }
        }
    }

    pub(crate) async fn unlock_row(&self, row: &Row, lease_end: Time) {
        if (self.inner().now)() >= lease_end {
            return;
        }
        let _ = self
            .callback_call(
                Method::POST,
                &format!("User/Credential/{}:unlock", row.id),
                Some(&json!({})),
                false,
            )
            .await;
    }
}
