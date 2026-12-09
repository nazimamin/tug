//! Startup snapshot loaded once when opening a state directory.

use std::collections::BTreeMap;

use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AffinitySnapshot, AuthKind, BurnRateSlot,
    NewAccount, NoticeState, OutsideSpendSlot, Plan, Provider, QuotaSample, Restored, Rule, Saved,
    SessionId, Time,
};

use crate::body::Body;
use crate::callback::CallbackToken;
use crate::credentials::Credential;
use crate::history::SessionEntry;
use crate::launch::Launch;

/// Full snapshot of persisted state loaded once by [`Store::open`](crate::Store::open).
///
/// The core reconstructs its live pool from `accounts`, `standings`, and
/// `rules`, attaches credentials, and restores active launches and session
/// metadata.
///
/// Mismatches between `state.db` and `credentials.json` do not block startup:
/// a crash between adding or removing an account and updating its credentials
/// is surfaced in `without_credential` and `without_account` so the caller can
/// report or repair it.
#[derive(Debug)]
pub struct Snapshot {
    /// Persisted accounts in pool order.
    pub accounts: Vec<StoredAccount>,
    /// Per-provider current-account state, ordered to match [`Provider::ALL`]
    /// for [`Pool::new`](tug_domain::Pool::new).
    pub standings: [Restored; Provider::COUNT],
    /// Active launches (`ended_at IS NULL`), oldest first.
    pub launches: Vec<Launch>,
    /// Active routing rules (`ended_at IS NULL`), oldest first.
    pub rules: Vec<Rule>,
    /// Persisted session metadata rows, newest first.
    pub sessions: Vec<SessionEntry>,
    /// Credentials loaded from `credentials.json`, keyed by account ID.
    pub credentials: BTreeMap<AccountId, Credential>,
    /// Account IDs in `state.db` with no matching credential, in pool order.
    pub without_credential: Vec<AccountId>,
    /// Account IDs in `credentials.json` with no matching account row in `state.db`.
    pub without_account: Vec<AccountId>,
    /// Persisted burn-rate learner slots (exponentially weighted moving average).
    pub burn_rates: Vec<(AccountId, String, BurnRateSlot)>,
    /// Persisted outside-proxy spend estimates by account and bucket.
    pub outside_spend: Vec<(AccountId, String, OutsideSpendSlot)>,
    /// Persisted 15-minute quota series samples, oldest first per account.
    pub quota_series: Vec<(AccountId, QuotaSample)>,
    /// Persisted concurrency caps by account (additive-increase, multiplicative-decrease).
    pub concurrency_caps: Vec<(AccountId, f64)>,
    /// Persisted session-affinity snapshot, if stored.
    pub session_affinity: Option<AffinitySnapshot>,
    /// Persisted Stop-hook once-only advice notice state per session.
    pub advice_notices: Vec<(SessionId, NoticeState)>,
    /// Persisted `callback.net` cross-machine sync session token, if signed in.
    pub callback_token: Option<CallbackToken>,
    /// Persisted sliding client-key and usage-dimension state, if stored.
    pub client_usage: Option<Body>,
    /// Persisted local prepaid API credit ledgers by account (never secrets).
    pub credit_ledgers: Vec<(AccountId, Body)>,
}

impl Snapshot {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        accounts: Vec<StoredAccount>,
        standings: [Restored; Provider::COUNT],
        launches: Vec<Launch>,
        rules: Vec<Rule>,
        sessions: Vec<SessionEntry>,
        credentials: BTreeMap<AccountId, Credential>,
        burn_rates: Vec<(AccountId, String, BurnRateSlot)>,
        outside_spend: Vec<(AccountId, String, OutsideSpendSlot)>,
        quota_series: Vec<(AccountId, QuotaSample)>,
        concurrency_caps: Vec<(AccountId, f64)>,
        session_affinity: Option<AffinitySnapshot>,
        advice_notices: Vec<(SessionId, NoticeState)>,
        callback_token: Option<CallbackToken>,
        client_usage: Option<Body>,
        credit_ledgers: Vec<(AccountId, Body)>,
    ) -> Snapshot {
        let without_credential = accounts
            .iter()
            .map(StoredAccount::id)
            .filter(|id| !credentials.contains_key(id))
            .collect();
        let without_account = credentials
            .keys()
            .filter(|id| !accounts.iter().any(|account| account.id == **id))
            .copied()
            .collect();
        Snapshot {
            accounts,
            standings,
            launches,
            rules,
            sessions,
            credentials,
            without_credential,
            without_account,
            burn_rates,
            outside_spend,
            quota_series,
            concurrency_caps,
            session_affinity,
            advice_notices,
            callback_token,
            client_usage,
            credit_ledgers,
        }
    }
}

/// Persisted state for one account loaded from `state.db`.
///
/// Includes identity, plan metadata, disabled/cordoned flags, and saved quota
/// and rest state. Priority and routing thresholds live in `config.toml` and
/// are supplied via [`StoredAccount::restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAccount {
    pub(crate) id: AccountId,
    pub(crate) provider: Provider,
    pub(crate) auth_kind: AuthKind,
    pub(crate) name: AccountName,
    pub(crate) disabled: bool,
    pub(crate) plan: Plan,
    pub(crate) saved: Saved,
}

impl StoredAccount {
    /// Returns the account's numeric ID.
    #[must_use]
    pub fn id(&self) -> AccountId {
        self.id
    }

    /// Returns the account's name, matching its `[accounts.<name>]` config key.
    #[must_use]
    pub fn name(&self) -> &AccountName {
        &self.name
    }

    /// Returns the provider serving this account.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// Returns whether the account authenticates with OAuth or an API key.
    #[must_use]
    pub fn auth_kind(&self) -> AuthKind {
        self.auth_kind
    }

    /// Returns `true` if the operator has disabled this account.
    #[must_use]
    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// Returns when the account was cordoned, if currently cordoned.
    #[must_use]
    pub fn cordoned_at(&self) -> Option<Time> {
        self.saved.cordoned_at()
    }

    /// Returns the account's persisted plan metadata.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Rebuilds the domain [`Account`] for [`Pool::new`](tug_domain::Pool::new)
    /// using `settings` loaded from `config.toml`.
    #[must_use]
    pub fn restore(self, settings: AccountSettings) -> Account {
        let new = NewAccount::new(self.id, self.provider, self.name, settings, self.plan)
            .with_auth_kind(self.auth_kind);
        Account::restore(new, self.disabled, self.saved)
    }
}
