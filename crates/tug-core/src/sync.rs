//! Cross-machine OAuth token sync through `callback.net`.
//!
//! Organizes OAuth2 poll-token authentication (`auth`, `login`), version-1
//! credential blob encoding and tombstone rules (`blob`), distributed
//! 30-second refresh-lock coordination (`refresh`), pending removal retry
//! loops (`removal`), and periodic reconciliation here.
//!
//! `tug-core` owns `<state_dir>/callback.json` (mode `0600`, persisted via
//! [`Save::CallbackToken`]), poll-token sign-in tasks, sync passes, and
//! removal tombstones. CLI callers interact through `tug-client` alone.

pub(crate) mod auth;
pub(crate) mod blob;
pub(crate) mod login;
pub(crate) mod refresh;
pub(crate) mod removal;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::Method;
use serde_json::{Value, json};
use tokio::sync::watch;
use tug_domain::{AccountId, AccountName, AuthKind, Command, Text, Time, apply, prepare_at};
use tug_providers::{AccessToken, RefreshToken};

use crate::core::Core;
use crate::error::Error;
use crate::login::Credential;
use crate::net::Origin;
use crate::queue::AddAccount;
use crate::save::Save;
use crate::sync::auth::{
    CallbackApiError, CallbackConfig, POLL_PAUSE, RENEW_AHEAD_MS, parse_token_response,
    parse_whoami, rest_call, sanitize_line, token_request,
};
use crate::sync::blob::{
    Blob, KEY_PREFIX, Row, SyncAccount, SyncTokens, TokenPair, encode_blob, holds_rejected_token,
    is_ahead, over_row, placeholder_blob, revives, same_identity, supersedes,
};
use crate::sync::login::CallbackLogins;
use crate::sync::removal::PendingRemoval;

pub use auth::{
    CALLBACK_CLIENT_ID, CALLBACK_DEFAULT_BASE, CALLBACK_SCOPE, CallbackToken, CallbackUser,
};
pub use login::{CallbackLoginState, CallbackLoginView};

/// Advisory lock lease duration sent on every `:lock`.
pub const LOCK_TIMEOUT_S: i64 = 30;
/// Lease clock safety margin.
pub const LEASE_SAFETY_MS: i64 = 2_000;
/// Time reserved to `PATCH` a renewed token before lease expiry.
pub const STORE_RESERVE_MS: i64 = 8_000;
/// Minimum remaining lease time required to dispatch a provider refresh.
pub const MIN_REFRESH_BUDGET_MS: i64 = 5_000;
/// Recheck cadence when another install holds the lock.
pub const LOCKED_RECHECK_MS: u64 = 5_000;
/// Wait window per lock round.
pub const LOCKED_WAIT_MS: u64 = 30_000;
/// Wait window when recording a removal tombstone.
pub const REMOVAL_LOCK_WAIT_MS: u64 = 35_000;
/// Maximum age of a pending removal before abandonment.
pub const REMOVAL_PENDING_MAX_MS: i64 = 3_600_000;
/// Rounds of lock-or-wait before standing down.
pub const MAX_LOCK_ROUNDS: u32 = 3;
/// Daily periodic sync cadence.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 50;
/// Tombstone retention window before deletion.
pub const TOMBSTONE_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

/// Tunable wait intervals for `callback.net` polling, locks, and sync passes.
#[derive(Debug, Clone, Copy)]
pub struct SyncTimings {
    /// Pause between `token_poll` retries.
    pub poll_pause: Duration,
    /// Recheck interval while waiting on a held refresh lock.
    pub locked_recheck: Duration,
    /// Total wait per round while waiting on a held refresh lock.
    pub locked_wait: Duration,
    /// Lock wait while writing a removal tombstone.
    pub removal_lock_wait: Duration,
    /// Retry schedule for pending removals (`[1m, 5m, 15m, 30m]`).
    pub removal_retries: [Duration; 4],
    /// Periodic sync interval (24h).
    pub sync_interval: Duration,
}

impl Default for SyncTimings {
    fn default() -> SyncTimings {
        SyncTimings {
            poll_pause: POLL_PAUSE,
            locked_recheck: Duration::from_millis(LOCKED_RECHECK_MS),
            locked_wait: Duration::from_millis(LOCKED_WAIT_MS),
            removal_lock_wait: Duration::from_millis(REMOVAL_LOCK_WAIT_MS),
            removal_retries: [
                Duration::from_secs(60),
                Duration::from_secs(5 * 60),
                Duration::from_secs(15 * 60),
                Duration::from_secs(30 * 60),
            ],
            sync_interval: SYNC_INTERVAL,
        }
    }
}

/// Summary reported by `GET /v1/server` (`callback_sync`) and `GET /v1/callback`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallbackSyncSummary {
    /// Whether this server currently holds a `callback.net` session token.
    pub signed_in: bool,
    /// Timestamp of the last completed sync pass, if any.
    pub last_sync_at: Option<Time>,
    /// Safe summary of the last failed sync pass, if any.
    pub last_error: Option<Text>,
    /// Active (non-tombstone) `teamrouter.*` rows seen in the store.
    pub rows: u32,
    /// Tombstone rows seen in the store.
    pub tombstones: u32,
    /// Active rows carrying the `refreshToken: ""` needs-sign-in marker.
    pub sign_in_needed: u32,
    /// Local removals waiting to be written as tombstones.
    pub pending_removals: u32,
}

/// Status returned by `GET /v1/callback`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackStatusView {
    /// Whether a `callback.net` session is valid and active.
    pub signed_in: bool,
    /// Whether a stored token exists locally but was rejected as expired.
    pub expired: bool,
    /// Signed-in user profile when reachable and valid.
    pub user: Option<CallbackUser>,
    /// Safe error summary if checking the session failed.
    pub error: Option<Text>,
    /// Last reconciliation summary.
    pub sync: CallbackSyncSummary,
}

/// Counts returned by `POST /v1/callback/sync`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallbackSyncReport {
    /// Whether the server was signed in to `callback.net`.
    pub signed_in: bool,
    /// Local accounts updated with newer remote tokens.
    pub adopted: u32,
    /// Remote rows updated with newer minted local tokens.
    pub pushed: u32,
    /// Remote rows newly created from minted local accounts.
    pub created: u32,
    /// Local accounts newly added from remote rows.
    pub added: u32,
    /// Local accounts evicted because of remote tombstones.
    pub evicted: u32,
    /// Remote tombstones older than 7 days deleted.
    pub expired: u32,
    /// Remote rows emptied (`refreshToken: ""`) after local rejection.
    pub emptied: u32,
    /// Active + tombstone rows in the store after cleanup.
    pub rows: u32,
    /// Timestamp of the last completed pass.
    pub last_sync_at: Option<Time>,
    /// Safe error summary, if any.
    pub last_error: Option<Text>,
}

/// Result of `POST /v1/callback/logout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackLogoutView {
    /// Whether a local session existed before logout.
    pub was_signed_in: bool,
    /// Whether upstream `POST OAuth2:revoke` succeeded.
    pub revoked: bool,
}

pub(crate) struct SyncHub {
    pub(crate) config: CallbackConfig,
    pub(crate) by: String,
    pub(crate) timings: SyncTimings,
    state: Mutex<SyncState>,
}

type RenewWaiter = watch::Receiver<Option<Result<CallbackToken, CallbackApiError>>>;
type SyncWaiter = watch::Receiver<Option<Result<CallbackSyncReport, String>>>;

#[derive(Default)]
pub(crate) struct SyncState {
    pub(crate) token: Option<CallbackToken>,
    pub(crate) renewing: HashMap<String, RenewWaiter>,
    pub(crate) rows: HashMap<String, Row>,
    pub(crate) pending_removals: HashMap<String, PendingRemoval>,
    pub(crate) next_removal_seq: u64,
    pub(crate) last_session: Option<Option<String>>,
    pub(crate) evicting: HashSet<AccountId>,
    pub(crate) renewed_from: HashMap<AccountId, TokenPair>,
    pub(crate) last_sync_at: Option<Time>,
    pub(crate) last_error: Option<Text>,
    pub(crate) sync_wait: Option<SyncWaiter>,
    pub(crate) logins: CallbackLogins,
}

impl SyncState {
    pub(crate) fn find_cached_row(&self, account: &SyncAccount) -> Option<Row> {
        if let Some(key) = account.sync_key()
            && let Some(row) = self.rows.get(&key)
        {
            return Some(row.clone());
        }
        self.rows
            .values()
            .find(|row| {
                row.blob.as_ref().is_some_and(|blob| {
                    same_identity(
                        blob.provider,
                        &blob.identity,
                        &blob.name,
                        account.provider,
                        &account.identity,
                        &account.name,
                    )
                })
            })
            .cloned()
    }

    pub(crate) fn row_holding_refresh(&self, refresh_token: &str) -> Option<Row> {
        if refresh_token.is_empty() {
            return None;
        }
        self.rows
            .values()
            .find(|row| {
                row.blob
                    .as_ref()
                    .is_some_and(|blob| blob.refresh_token == refresh_token)
            })
            .cloned()
    }

    pub(crate) fn is_pending_removal(&self, row: &Row) -> bool {
        if self.pending_removals.contains_key(&row.key) {
            return true;
        }
        let Some(blob) = &row.blob else {
            return false;
        };
        self.pending_removals.values().any(|p| {
            same_identity(
                p.account.provider,
                &p.account.identity,
                &p.account.name,
                blob.provider,
                &blob.identity,
                &blob.name,
            )
        })
    }

    pub(crate) fn summary(&self) -> CallbackSyncSummary {
        let mut rows = 0_u32;
        let mut tombstones = 0_u32;
        let mut sign_in_needed = 0_u32;
        for row in self.rows.values() {
            if row.deleted_at.is_some() {
                tombstones = tombstones.saturating_add(1);
            } else {
                rows = rows.saturating_add(1);
            }
            if row.blob.as_ref().is_some_and(Blob::needs_sign_in) {
                sign_in_needed = sign_in_needed.saturating_add(1);
            }
        }
        CallbackSyncSummary {
            signed_in: self.token.is_some(),
            last_sync_at: self.last_sync_at,
            last_error: self.last_error.clone(),
            rows,
            tombstones,
            sign_in_needed,
            pending_removals: u32::try_from(self.pending_removals.len()).unwrap_or(u32::MAX),
        }
    }
}

impl SyncHub {
    pub(crate) fn new(
        config: CallbackConfig,
        initial_token: Option<CallbackToken>,
        by: Option<String>,
        timings: SyncTimings,
    ) -> SyncHub {
        let by = by.unwrap_or_else(default_hostname);
        let state = SyncState {
            token: initial_token,
            ..SyncState::default()
        };
        SyncHub {
            config,
            by,
            timings,
            state: Mutex::new(state),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, SyncState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn default_hostname() -> String {
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.trim().is_empty()
    {
        return sanitize_line(&name, 48);
    }
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname")
        && !raw.trim().is_empty()
    {
        return sanitize_line(&raw, 48);
    }
    "tug".to_owned()
}

/// Runs the initial startup sync and the 24-hour periodic sync loop.
pub(crate) async fn run_background(core: Core) {
    let interval = core.inner().sync.timings.sync_interval;
    if core.callback_has_token() {
        let _ = core.callback_sync("start").await;
    }
    loop {
        tokio::select! {
            biased;
            () = core.inner().cancel.cancelled() => {
                let now = (core.inner().now)();
                core.inner().sync.lock().logins.cancel_all(now);
                return;
            }
            () = tokio::time::sleep(interval) => {
                if core.callback_has_token() {
                    let _ = core.callback_sync("daily").await;
                }
            }
        }
    }
}

impl Core {
    /// Summary of `callback.net` sync state for `GET /v1/server`.
    #[must_use]
    pub fn callback_sync_summary(&self) -> CallbackSyncSummary {
        self.inner().sync.lock().summary()
    }

    /// Reads `callback.net` sign-in and sync status (`GET /v1/callback`).
    pub async fn callback_status(&self) -> CallbackStatusView {
        let has_token = self.callback_has_token();
        if !has_token {
            let sync = self.callback_sync_summary();
            return CallbackStatusView {
                signed_in: false,
                expired: false,
                user: None,
                error: None,
                sync,
            };
        }
        match self.callback_whoami().await {
            Ok(user) => CallbackStatusView {
                signed_in: true,
                expired: false,
                user: Some(user),
                error: None,
                sync: self.callback_sync_summary(),
            },
            Err(err) if err.login_required => CallbackStatusView {
                signed_in: false,
                expired: true,
                user: None,
                error: Text::new(&err.message),
                sync: self.callback_sync_summary(),
            },
            Err(err) => CallbackStatusView {
                signed_in: true,
                expired: false,
                user: None,
                error: Text::new(&err.message),
                sync: self.callback_sync_summary(),
            },
        }
    }

    /// Signs out of `callback.net`: best-effort upstream revoke, clears
    /// `<state_dir>/callback.json`, clears cached rows, and abandons any
    /// pending removals (`POST /v1/callback/logout`).
    ///
    /// # Errors
    ///
    /// [`Error::NotSaved`] or [`Error::Stopping`] if clearing `callback.json`
    /// fails.
    pub async fn callback_logout(&self) -> Result<CallbackLogoutView, Error> {
        let prior = self.inner().sync.lock().token.clone();
        let Some(token) = prior else {
            let _ = self.persist_callback_token(None).await;
            return Ok(CallbackLogoutView {
                was_signed_in: false,
                revoked: false,
            });
        };

        let mut revoked = false;
        if let Ok((_, origin, _)) = self.callback_endpoint() {
            let target = token
                .refresh_token
                .as_deref()
                .unwrap_or(&token.access_token);
            if rest_call(
                &self.inner().net,
                &origin,
                Method::POST,
                "OAuth2:revoke",
                Some(&json!({ "token": target })),
                Some(&token.access_token),
                false,
                &self.inner().cancel,
            )
            .await
            .is_ok()
            {
                revoked = true;
            }
        }

        self.persist_callback_token(None).await?;
        let abandoned: Vec<(String, u64)> = {
            let mut sync = self.inner().sync.lock();
            sync.rows.clear();
            sync.last_session = Some(None);
            sync.last_error = None;
            sync.pending_removals
                .values()
                .map(|p| (p.key.clone(), p.seq))
                .collect()
        };
        for (key, seq) in abandoned {
            self.abandon_removal(&key, seq, "this install is signed out of callback.net");
        }
        Ok(CallbackLogoutView {
            was_signed_in: true,
            revoked,
        })
    }

    /// Runs one reconciliation pass with `callback.net` (`POST /v1/callback/sync`,
    /// startup, reload, and 24-hour timer). Concurrent passes coalesce.
    ///
    /// # Errors
    ///
    /// [`Error::Callback`] if `callback.net` rejects or cannot be reached.
    pub async fn callback_sync(&self, reason: &str) -> Result<CallbackSyncReport, Error> {
        enum SyncSlot {
            Wait(SyncWaiter),
            Run(watch::Sender<Option<Result<CallbackSyncReport, String>>>),
        }
        let slot = {
            let mut sync = self.inner().sync.lock();
            if let Some(waiter) = sync.sync_wait.clone() {
                SyncSlot::Wait(waiter)
            } else {
                let (tx, rx) = watch::channel(None);
                sync.sync_wait = Some(rx);
                SyncSlot::Run(tx)
            }
        };
        match slot {
            SyncSlot::Run(tx) => {
                let result = self.run_sync_pass(reason).await;
                let mapped = result.clone().map_err(|e| e.message);
                {
                    let mut s = self.inner().sync.lock();
                    s.sync_wait = None;
                }
                let _ = tx.send(Some(mapped));
                result.map_err(|e| Error::Callback(e.message))
            }
            SyncSlot::Wait(mut rx) => {
                let _ = rx.wait_for(Option::is_some).await;
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome.map_err(Error::Callback);
                }
                Ok(CallbackSyncReport::default())
            }
        }
    }

    async fn run_sync_pass(&self, reason: &str) -> Result<CallbackSyncReport, CallbackApiError> {
        let mut report = CallbackSyncReport::default();
        if !self.callback_has_token() {
            let abandoned: Vec<(String, u64)> = {
                let mut sync = self.inner().sync.lock();
                sync.rows.clear();
                sync.last_session = Some(None);
                sync.pending_removals
                    .values()
                    .map(|p| (p.key.clone(), p.seq))
                    .collect()
            };
            for (key, seq) in abandoned {
                self.abandon_removal(&key, seq, "this install is signed out of callback.net");
            }
            return Ok(report);
        }
        report.signed_in = true;
        let session = self.read_callback_session();
        let pending_list: Vec<(String, u64)> = {
            let sync = self.inner().sync.lock();
            sync.pending_removals
                .values()
                .map(|p| (p.key.clone(), p.seq))
                .collect()
        };
        for (key, seq) in pending_list {
            if !self.drop_removal_if_session_changed(&key, seq, session.as_deref()) {
                let _ = self.drop_removal_if_lapsed(&key, seq);
            }
        }

        let pass = self.reconcile_rows(reason, &mut report).await;
        match pass {
            Ok(()) => {
                let now = (self.inner().now)();
                let mut sync = self.inner().sync.lock();
                sync.last_sync_at = Some(now);
                sync.last_error = None;
                report.last_sync_at = Some(now);
                Ok(report)
            }
            Err(err) => {
                let text = Text::new(&sanitize_line(&err.message, 200));
                let mut sync = self.inner().sync.lock();
                sync.last_error = text;
                tracing::warn!(reason, error = %err.message, "callback.net sync failed");
                Err(err)
            }
        }
    }

    async fn reconcile_rows(
        &self,
        reason: &str,
        report: &mut CallbackSyncReport,
    ) -> Result<(), CallbackApiError> {
        self.refresh_sync_rows().await?;
        self.expire_old_tombstones(report).await?;
        let local_ids: Vec<AccountId> =
            self.with(|state, _, _| state.pool.accounts().iter().map(|a| a.id()).collect());
        let mut matched = HashSet::new();
        for id in local_ids {
            self.reconcile_one_local(id, reason, &mut matched, report)
                .await?;
        }
        self.admit_unmatched_remote_rows(&matched, report).await;
        let remaining_removals: Vec<(String, u64)> = {
            let sync = self.inner().sync.lock();
            sync.pending_removals
                .values()
                .map(|p| (p.key.clone(), p.seq))
                .collect()
        };
        for (key, seq) in remaining_removals {
            let _ = self.record_removal(&key, seq, Duration::ZERO).await;
        }
        report.rows = u32::try_from(self.inner().sync.lock().rows.len()).unwrap_or(u32::MAX);
        Ok(())
    }

    async fn expire_old_tombstones(
        &self,
        report: &mut CallbackSyncReport,
    ) -> Result<(), CallbackApiError> {
        let now = (self.inner().now)();
        let expired: Vec<Row> = {
            let sync = self.inner().sync.lock();
            sync.rows
                .values()
                .filter(|r| {
                    r.deleted_at.is_some_and(|at| {
                        now - at
                            >= Duration::from_millis(u64::try_from(TOMBSTONE_TTL_MS).unwrap_or(0))
                    })
                })
                .cloned()
                .collect()
        };
        for row in expired {
            self.callback_call(
                Method::DELETE,
                &format!("User/Credential/{}", row.id),
                None,
                false,
            )
            .await?;
            self.inner().sync.lock().rows.remove(&row.key);
            report.expired = report.expired.saturating_add(1);
        }
        Ok(())
    }

    async fn reconcile_one_local(
        &self,
        account_id: AccountId,
        reason: &str,
        matched: &mut HashSet<String>,
        report: &mut CallbackSyncReport,
    ) -> Result<(), CallbackApiError> {
        let Some(account) = self.snapshot_sync_account(account_id) else {
            return Ok(());
        };
        if account.sync_key().is_none() {
            return Ok(());
        }
        let row = self.inner().sync.lock().find_cached_row(&account);
        let Some(row) = row else {
            if !account.in_error
                && account.minted
                && let Some(tokens) = account.tokens()
            {
                let _ = self.create_sync_row(&account, Some(&tokens)).await?;
                report.created = report.created.saturating_add(1);
            }
            return Ok(());
        };
        matched.insert(row.key.clone());
        if row.deleted_at.is_some() {
            self.evict_local_account(account_id).await;
            report.evicted = report.evicted.saturating_add(1);
            return Ok(());
        }
        if account.in_error {
            if revives(row.blob.as_ref(), &account)
                && let Some(blob) = row.blob.as_ref()
            {
                self.adopt_sync_tokens(account_id, blob, &format!("sync ({reason}), revival"))
                    .await;
                report.adopted = report.adopted.saturating_add(1);
            } else if holds_rejected_token(row.blob.as_ref(), &account)
                && self
                    .mark_row_needs_sign_in(account_id, &account, &row)
                    .await
            {
                report.emptied = report.emptied.saturating_add(1);
            }
            return Ok(());
        }
        if supersedes(row.blob.as_ref(), &account)
            && let Some(blob) = row.blob.as_ref()
        {
            self.adopt_sync_tokens(account_id, blob, &format!("sync ({reason})"))
                .await;
            report.adopted = report.adopted.saturating_add(1);
        } else if account.minted
            && is_ahead(&row, &account)
            && let Some(tokens) = account.tokens()
        {
            let _ = self.patch_sync_row(&row, &account, &tokens, false).await?;
            report.pushed = report.pushed.saturating_add(1);
        }
        Ok(())
    }

    async fn admit_unmatched_remote_rows(
        &self,
        matched: &HashSet<String>,
        report: &mut CallbackSyncReport,
    ) {
        let candidates: Vec<Blob> = {
            let sync = self.inner().sync.lock();
            sync.rows
                .values()
                .filter(|r| !matched.contains(&r.key) && !sync.is_pending_removal(r))
                .filter_map(|r| r.blob.clone())
                .filter(|b| !b.needs_sign_in())
                .collect()
        };
        for blob in candidates {
            if self.has_matching_identity(&blob) {
                continue;
            }
            if self.add_account_from_sync(&blob).await {
                report.added = report.added.saturating_add(1);
            }
        }
    }

    fn has_matching_identity(&self, blob: &Blob) -> bool {
        self.with(|state, _, _| {
            state.pool.accounts().iter().any(|acct| {
                state.logins.get(&acct.id()).is_some_and(|login| {
                    same_identity(
                        acct.provider(),
                        login.credential().identity(),
                        acct.name().as_str(),
                        blob.provider,
                        &blob.identity,
                        &blob.name,
                    )
                })
            })
        })
    }

    async fn add_account_from_sync(&self, blob: &Blob) -> bool {
        let Ok(access) = AccessToken::new(&blob.access_token) else {
            return false;
        };
        let Ok(refresh) = RefreshToken::new(&blob.refresh_token) else {
            return false;
        };
        let Some(name) = self.unique_account_name(&blob.name) else {
            return false;
        };
        let credential = Credential::from_sync(
            access,
            Some(refresh),
            blob.expires_at,
            blob.refresh_expires_at,
            blob.identity.clone(),
        );
        let added = self
            .add_account_internal(
                AddAccount {
                    name,
                    provider: blob.provider,
                    auth_kind: AuthKind::OAuth,
                    credential,
                    plan: blob.plan.clone(),
                    priority: None,
                    upstream: None,
                },
                false,
            )
            .await;
        match added {
            Ok(view) => {
                tracing::info!(
                    account = %view.account().id(),
                    by = %blob.by,
                    "added account from callback.net"
                );
                true
            }
            Err(err) => {
                tracing::warn!(%err, "callback.net: could not admit remote account");
                false
            }
        }
    }

    fn unique_account_name(&self, raw: &str) -> Option<AccountName> {
        let base = AccountName::new(raw)
            .ok()
            .map_or_else(|| "synced".to_owned(), |n| n.as_str().to_owned());
        let existing: HashSet<String> = self.with(|state, _, _| {
            state
                .pool
                .accounts()
                .iter()
                .map(|a| a.name().as_str().to_owned())
                .collect()
        });
        if !existing.contains(&base)
            && let Ok(name) = AccountName::new(&base)
        {
            return Some(name);
        }
        for n in 2..1000 {
            let candidate = format!("{base}-{n}");
            if !existing.contains(&candidate)
                && let Ok(name) = AccountName::new(&candidate)
            {
                return Some(name);
            }
        }
        None
    }

    async fn evict_local_account(&self, account_id: AccountId) {
        self.inner().sync.lock().evicting.insert(account_id);
        let res = self
            .command(Command::Remove {
                account: account_id,
            })
            .await;
        self.inner().sync.lock().evicting.remove(&account_id);
        if let Err(err) = res {
            tracing::warn!(%account_id, %err, "callback.net: failed to evict tombstoned account");
        } else {
            tracing::info!(%account_id, "evicted account removed on another install");
        }
    }

    /// Adopts tokens from a remote `callback.net` blob onto an existing local
    /// account: persists to `credentials.json`, installs in memory with
    /// `minted = false`, and recovers `Health::Error` if needed.
    pub(crate) async fn adopt_sync_tokens(&self, account_id: AccountId, blob: &Blob, why: &str) {
        let Ok(access) = AccessToken::new(&blob.access_token) else {
            return;
        };
        let Ok(refresh) = RefreshToken::new(&blob.refresh_token) else {
            return;
        };
        let built = self.with(|state, _, _| {
            let existing = state.logins.get(&account_id)?.credential();
            Some(existing.adopted_from_sync(
                access.clone(),
                refresh.clone(),
                blob.expires_at,
                blob.refresh_expires_at,
                &blob.identity,
            ))
        });
        let Some(credential) = built else {
            return;
        };
        let saved = self
            .save_within(crate::login::renew::WRITE_LIMIT, |done| Save::Credential {
                account: account_id,
                credential: credential.clone(),
                done,
            })
            .await;
        let need_enable = self.with(|state, changed, now| {
            let Some(login) = state.logins.get_mut(&account_id) else {
                return false;
            };
            login.adopt(credential, now, saved.is_err());
            state.sync_account_metadata(account_id);
            changed.event(crate::event::Event::LoginRenewed {
                account: account_id,
            });
            state
                .pool
                .account(account_id)
                .is_some_and(|a| matches!(a.health(), tug_domain::Health::Error(_)))
        });
        if need_enable {
            let cmd = Command::Enable {
                account: account_id,
            };
            let records = self.with(|state, _, now| prepare_at(&state.pool, &cmd, now));
            if let Ok(records) = records {
                if !records.is_empty() {
                    let _ = self
                        .save(|done| Save::Records {
                            records,
                            done,
                            gate: None,
                        })
                        .await;
                }
                self.with(|state, changed, now| {
                    if let Ok(changes) = apply(&mut state.pool, &cmd, now) {
                        changed.absorb(changes);
                    }
                });
            }
        }
        tracing::info!(%account_id, by = %blob.by, why, "adopted synced tokens from callback.net");
    }

    /// Explicitly stores a fresh sign-in (`login` / `import` / `add_account`),
    /// clearing any pending removal for its key or identity and overwriting
    /// tombstones.
    pub(crate) fn notify_sign_in_for_sync(&self, account_id: AccountId) {
        let Some(account) = self.snapshot_sync_account(account_id) else {
            return;
        };
        let Some(key) = account.sync_key() else {
            return;
        };
        {
            let mut sync = self.inner().sync.lock();
            sync.pending_removals.retain(|k, p| {
                k != &key
                    && !same_identity(
                        p.account.provider,
                        &p.account.identity,
                        &p.account.name,
                        account.provider,
                        &account.identity,
                        &account.name,
                    )
            });
            if sync.token.is_none() {
                return;
            }
        }
        let core = self.clone();
        self.inner().tasks.spawn(async move {
            let _ = core.store_sign_in_row(&account).await;
        });
    }

    pub(crate) async fn store_sign_in_row(&self, account: &SyncAccount) -> bool {
        if !self.callback_has_token() {
            return false;
        }
        let Some(tokens) = account.tokens() else {
            return false;
        };
        if self.refresh_sync_rows().await.is_err() {
            return false;
        }
        let existing = self.inner().sync.lock().find_cached_row(account);
        match existing {
            Some(row) => self
                .patch_sync_row(&row, account, &tokens, true)
                .await
                .is_ok(),
            None => self.create_sync_row(account, Some(&tokens)).await.is_ok(),
        }
    }

    pub(crate) fn snapshot_sync_account(&self, account_id: AccountId) -> Option<SyncAccount> {
        self.with(|state, _, _| {
            let account = state.pool.account(account_id)?;
            let login = state.logins.get(&account_id)?;
            Some(SyncAccount::from_account(
                account,
                login.credential(),
                login.dead_refresh().map(str::to_owned),
                login.is_minted(),
                state.is_long_lived(account_id),
            ))
        })
    }

    pub(crate) fn renewed_from_for(&self, account_id: AccountId) -> Option<TokenPair> {
        self.inner()
            .sync
            .lock()
            .renewed_from
            .get(&account_id)
            .cloned()
    }

    pub(crate) fn callback_has_token(&self) -> bool {
        self.inner().sync.lock().token.is_some()
    }

    pub(crate) fn read_callback_session(&self) -> Option<String> {
        let mut sync = self.inner().sync.lock();
        let session = sync.token.as_ref().map(CallbackToken::session_key);
        sync.last_session = Some(session.clone());
        session
    }

    pub(crate) fn callback_endpoint(&self) -> Result<(String, Origin, String), Error> {
        match &self.inner().sync.config.base {
            Ok((url, origin)) => Ok((
                url.clone(),
                origin.clone(),
                self.inner().sync.config.client_id.clone(),
            )),
            Err(msg) => Err(Error::Callback(msg.clone())),
        }
    }

    pub(crate) async fn persist_callback_token(
        &self,
        token: Option<CallbackToken>,
    ) -> Result<(), Error> {
        self.save(|done| Save::CallbackToken {
            token: token.clone(),
            done,
        })
        .await?;
        let mut sync = self.inner().sync.lock();
        sync.token = token;
        Ok(())
    }

    pub(crate) async fn callback_whoami(&self) -> Result<CallbackUser, CallbackApiError> {
        let val = self
            .callback_call(Method::GET, "OAuth2:me", None, false)
            .await?;
        Ok(parse_whoami(&val))
    }

    /// Authenticated `callback.net` REST call with proactive 2m coalesced
    /// renewal and 1-shot reactive retry on `token_expired` / lapsed `401/403`.
    pub(crate) async fn callback_call(
        &self,
        method: Method,
        path: &str,
        params: Option<&Value>,
        envelope: bool,
    ) -> Result<Value, CallbackApiError> {
        let (_, origin, _) = self
            .callback_endpoint()
            .map_err(|err| CallbackApiError::transport(err.to_string()))?;
        let mut token = self
            .inner()
            .sync
            .lock()
            .token
            .clone()
            .ok_or_else(CallbackApiError::not_signed_in)?;
        let now = (self.inner().now)();
        let mut renewed = false;
        if token.refresh_token.is_some() && token.is_lapsed(now, RENEW_AHEAD_MS) {
            match self.renew_callback_token(&origin, &token).await {
                Ok(fresh) => {
                    token = fresh;
                    renewed = true;
                }
                Err(err) if err.login_required => return Err(err),
                Err(_) => {
                    // Network failure: attempt call with remaining token life.
                }
            }
        }
        match rest_call(
            &self.inner().net,
            &origin,
            method.clone(),
            path,
            params,
            Some(&token.access_token),
            envelope,
            &self.inner().cancel,
        )
        .await
        {
            Ok(val) => Ok(val),
            Err(err) => {
                let refused = matches!(err.code, Some(401 | 403));
                let should_retry = !renewed
                    && (err.token_expired || (refused && token.is_lapsed((self.inner().now)(), 0)));
                if !should_retry {
                    return Err(err);
                }
                let fresh = self.renew_callback_token(&origin, &token).await?;
                rest_call(
                    &self.inner().net,
                    &origin,
                    method,
                    path,
                    params,
                    Some(&fresh.access_token),
                    envelope,
                    &self.inner().cancel,
                )
                .await
            }
        }
    }

    async fn renew_callback_token(
        &self,
        origin: &Origin,
        token: &CallbackToken,
    ) -> Result<CallbackToken, CallbackApiError> {
        let Some(ref_tok) = token.refresh_token.clone() else {
            return Err(CallbackApiError {
                message:
                    "the callback.net session has expired and cannot be renewed; sign in again"
                        .to_owned(),
                token: None,
                code: Some(401),
                token_expired: false,
                login_required: true,
            });
        };
        enum RenewSlot {
            Wait(RenewWaiter),
            Run(watch::Sender<Option<Result<CallbackToken, CallbackApiError>>>),
        }
        let slot = {
            let mut sync = self.inner().sync.lock();
            if let Some(rx) = sync.renewing.get(&ref_tok).cloned() {
                RenewSlot::Wait(rx)
            } else {
                let (tx, rx) = watch::channel(None);
                sync.renewing.insert(ref_tok.clone(), rx);
                RenewSlot::Run(tx)
            }
        };
        match slot {
            RenewSlot::Run(tx) => {
                let result = self.do_renew_callback_token(origin, token, &ref_tok).await;
                {
                    let mut s = self.inner().sync.lock();
                    s.renewing.remove(&ref_tok);
                }
                let _ = tx.send(Some(result.clone()));
                result
            }
            RenewSlot::Wait(mut rx) => {
                let _ = rx.wait_for(Option::is_some).await;
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                Err(CallbackApiError::transport(
                    "callback.net token renewal cancelled",
                ))
            }
        }
    }

    async fn do_renew_callback_token(
        &self,
        origin: &Origin,
        token: &CallbackToken,
        refresh_token: &str,
    ) -> Result<CallbackToken, CallbackApiError> {
        let client_id = if token.client_id.is_empty() {
            self.inner().sync.config.client_id.as_str()
        } else {
            token.client_id.as_str()
        };
        let raw = match token_request(
            &self.inner().net,
            origin,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh_token),
            ],
            &self.inner().cancel,
        )
        .await
        {
            Ok(v) => v,
            Err(mut err) => {
                if err.code.is_some_and(|c| (400..500).contains(&c)) {
                    err.login_required = true;
                }
                return Err(err);
            }
        };
        let now = (self.inner().now)();
        let fresh = parse_token_response(&raw, Some(token), client_id, now).ok_or_else(|| {
            CallbackApiError::transport("callback.net answered the refresh without an access token")
        })?;
        self.persist_callback_token(Some(fresh.clone()))
            .await
            .map_err(|err| {
                CallbackApiError::transport(format!("could not save callback token: {err}"))
            })?;
        Ok(fresh)
    }

    pub(crate) async fn refresh_sync_rows(&self) -> Result<(), CallbackApiError> {
        let mut rows = HashMap::new();
        for page in 1..=MAX_PAGES {
            let env = self
                .callback_call(
                    Method::GET,
                    "User/Credential",
                    Some(&json!({ "results_per_page": PAGE_SIZE, "page_no": page })),
                    true,
                )
                .await?;
            let items = env
                .get("data")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            for item in items {
                let Some(key) = item.get("Key").and_then(Value::as_str) else {
                    continue;
                };
                if !key.starts_with(KEY_PREFIX) {
                    continue;
                }
                if let Some(row) = Row::from_wire(item, None) {
                    rows.insert(row.key.clone(), row);
                }
            }
            let page_max = env
                .get("paging")
                .and_then(|p| p.get("page_max"))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(1);
            if page >= page_max || items.len() < PAGE_SIZE {
                break;
            }
        }
        self.inner().sync.lock().rows = rows;
        Ok(())
    }

    pub(crate) async fn find_sync_row(
        &self,
        account: &SyncAccount,
    ) -> Result<Option<Row>, CallbackApiError> {
        if let Some(row) = self.inner().sync.lock().find_cached_row(account) {
            return Ok(Some(row));
        }
        self.refresh_sync_rows().await?;
        Ok(self.inner().sync.lock().find_cached_row(account))
    }

    /// Exact-key `callback.net` row lookup with no fuzzy identity fallback
    /// (used when tombstoning a removed long-lived account that holds both
    /// `account` and `org` UUIDs).
    pub(crate) async fn find_sync_row_by_key(
        &self,
        key: &str,
    ) -> Result<Option<Row>, CallbackApiError> {
        if let Some(row) = self.inner().sync.lock().rows.get(key).cloned() {
            return Ok(Some(row));
        }
        self.refresh_sync_rows().await?;
        Ok(self.inner().sync.lock().rows.get(key).cloned())
    }

    pub(crate) async fn create_sync_row(
        &self,
        account: &SyncAccount,
        tokens: Option<&SyncTokens>,
    ) -> Result<Option<Row>, CallbackApiError> {
        let Some(key) = account.sync_key() else {
            return Ok(None);
        };
        let now = (self.inner().now)();
        let by = self.inner().sync.by.as_str();
        let data = match tokens {
            Some(tok) => encode_blob(account, tok, now, by),
            None => placeholder_blob(account, now, by),
        };
        match self
            .callback_call(
                Method::POST,
                "User/Credential",
                Some(&json!({ "Key": key, "Data": data })),
                false,
            )
            .await
        {
            Ok(created) => {
                let Some(row) = Row::from_wire(&created, Some(&data)) else {
                    return Ok(None);
                };
                self.inner()
                    .sync
                    .lock()
                    .rows
                    .insert(row.key.clone(), row.clone());
                Ok(Some(row))
            }
            Err(err) if err.token.as_deref() == Some("error_key_exists") => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn patch_sync_row(
        &self,
        row: &Row,
        account: &SyncAccount,
        tokens: &SyncTokens,
        sign_in: bool,
    ) -> Result<Option<Row>, CallbackApiError> {
        let target = if sign_in {
            account.clone()
        } else {
            over_row(row.blob.as_ref(), account)
        };
        let now = (self.inner().now)();
        let by = self.inner().sync.by.as_str();
        let data = encode_blob(&target, tokens, now, by);
        let updated = self
            .callback_call(
                Method::PATCH,
                &format!("User/Credential/{}", row.id),
                Some(&json!({ "Data": data })),
                false,
            )
            .await?;
        let fresh = Row::from_wire(&updated, Some(&data));
        if let Some(ref f) = fresh {
            self.inner()
                .sync
                .lock()
                .rows
                .insert(f.key.clone(), f.clone());
        }
        Ok(fresh)
    }
}
