//! What the API server reads of the core: the server's state, each
//! account's, the sessions, the quota summary and the settings. A read takes
//! the lock once, brings the pool up to now so that a window whose reset has
//! passed reads as reset, and hands back its view with the ID of the last
//! event, so that a consumer of the event stream skips what the view already
//! reflects. Bringing the pool up to now never moves the current account, so
//! a read never moves traffic.

pub(crate) mod forecast;
pub(crate) mod quota;
pub(crate) mod rules;
pub(crate) mod session;
pub(crate) mod settings;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use tug_config::{ClientMode, ResolvedUpstreamProxy};
use tug_domain::{
    Account, AccountId, AccountName, AccountThresholds, AdaptiveStatRow, Current, DistributionMode,
    ExpiryRoutingSettings, FallbackTier, Family, FleetForecast, Model, Narrowing, OutsideSpendView,
    Pool, Provider, Reason, RecentModel, Request, Text, Thresholds, Time, WindowForecast,
    adaptive_stats, cordon_remaining, next_for, why_not,
};
use tug_providers::{BackendQuota, Identity};

use crate::client_usage::ClientLimitView;
use crate::core::{Core, State};
use crate::credit::{CreditView, credit_eligible};
use crate::drain::DrainStatus;
use crate::event::{EventId, RunId};
use crate::jobs::prober::ProbeStatusView;
use crate::jobs::warmer::WarmupStatusView;
use crate::login::{Login, Source};
use crate::net::PoolStatus;
use crate::sx::SxStatus;
use crate::sync::CallbackSyncSummary;
use crate::view::forecast::{FleetTimelineView, account_forecasts, fleet_forecasts};

/// Live `pool.compact_before_switch` settings and ask counter for
/// `GET /v1/server`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactStatusView {
    /// Whether `compact_before_switch` is currently enabled.
    pub enabled: bool,
    /// Margin below switch threshold in `(0, 1)`.
    pub margin: f64,
    /// Minimum request body size in bytes.
    pub min_body_bytes: usize,
    /// Per-conversation cooldown in seconds.
    pub cooldown_seconds: u64,
    /// Total compaction 400 replies issued since start.
    pub asked: u64,
}

/// The server's state, for `GET /v1/server`.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerView {
    version: &'static str,
    started_at: Time,
    pid: u32,
    run: RunId,
    current: Vec<CurrentView>,
    accounts: usize,
    in_flight: u32,
    held: usize,
    upstream: PoolStatus,
    dropped_records: u64,
    store_dropped: u64,
    store_failed: u64,
    unsaved_credentials: usize,
    config_fault: Option<String>,
    testing: bool,
    hold: Duration,
    client_mode: ClientMode,
    thresholds: Thresholds,
    next: Vec<NextView>,
    narrowing: Vec<(Provider, Narrowing)>,
    sessions: (usize, usize),
    restart_needed: Vec<&'static str>,
    config_path: PathBuf,
    stall_count: u64,
    max_lag_ms: u64,
    probe: ProbeStatusView,
    warmup: WarmupStatusView,
    fleet_forecast: Option<FleetForecast>,
    fleet_timeline: Option<FleetTimelineView>,
    compact_before_switch: CompactStatusView,
    distribute_mode: DistributionMode,
    draining_count: usize,
    adaptive: Vec<AdaptiveStatRow>,
    expiry_routing: ExpiryRoutingSettings,
    callback_sync: CallbackSyncSummary,
    drain: DrainStatus,
    drain_timeout_seconds: Option<f64>,
    client_limits: Vec<ClientLimitView>,
    starved_max: u32,
    upstream_proxy: ResolvedUpstreamProxy,
    sx: SxStatus,
}

impl ServerView {
    /// The version of the program.
    #[must_use]
    pub fn version(&self) -> &'static str {
        self.version
    }

    /// When the core started.
    #[must_use]
    pub fn started_at(&self) -> Time {
        self.started_at
    }

    /// The process ID of the server.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// This run, the first half of every event ID.
    #[must_use]
    pub fn run(&self) -> RunId {
        self.run
    }

    /// The current account of each provider, in the order of
    /// [`Provider::ALL`].
    #[must_use]
    pub fn current(&self) -> &[CurrentView] {
        &self.current
    }

    /// How many accounts the pool has.
    #[must_use]
    pub fn accounts(&self) -> usize {
        self.accounts
    }

    /// The pooled requests open now.
    #[must_use]
    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// The requests held now, waiting for an account.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held
    }

    /// The upstream connector's requests holding a connection and waiting
    /// for one.
    #[must_use]
    pub fn upstream(&self) -> PoolStatus {
        self.upstream
    }

    /// Batched records the core's own channel to the store refused because
    /// it was full. The store's own losses are [`ServerView::store_dropped`]
    /// and [`ServerView::store_failed`].
    #[must_use]
    pub fn dropped_records(&self) -> u64 {
        self.dropped_records
    }

    /// Batched records the store dropped because its own queue was full,
    /// as the wiring last reported it ([`Core::store_losses`]).
    #[must_use]
    pub fn store_dropped(&self) -> u64 {
        self.store_dropped
    }

    /// Batched records the store lost because their batch failed, or
    /// because its writer had stopped, as the wiring last reported it
    /// ([`Core::store_losses`]).
    #[must_use]
    pub fn store_failed(&self) -> u64 {
        self.store_failed
    }

    /// The accounts whose renewed tokens the credentials file does not have
    /// yet.
    #[must_use]
    pub fn unsaved_credentials(&self) -> usize {
        self.unsaved_credentials
    }

    /// Why the settings file on disk is not in force, when it fails its
    /// check.
    #[must_use]
    pub fn config_fault(&self) -> Option<&str> {
        self.config_fault.as_deref()
    }

    /// Whether the settings the server started with set `testing`.
    #[must_use]
    pub fn testing(&self) -> bool {
        self.testing
    }

    /// The longest a request is held, waiting for an account, as the pool
    /// started with it.
    #[must_use]
    pub fn hold(&self) -> Duration {
        self.hold
    }

    /// The mode `tug claude` uses when it names none, as the settings in force
    /// say.
    #[must_use]
    pub fn client_mode(&self) -> ClientMode {
        self.client_mode
    }

    /// The pool's thresholds in force: its default, and each bucket's own
    /// entry where the config file gives one.
    #[must_use]
    pub fn thresholds(&self) -> &Thresholds {
        &self.thresholds
    }

    /// Where the next request of each shown family would go: Opus for each
    /// provider, plus Fable once an account of that provider reports a Fable
    /// quota reading.
    #[must_use]
    pub fn next(&self) -> &[NextView] {
        &self.next
    }

    /// The last time an advisor's model left out accounts that could serve
    /// its request, for each provider where one is kept.
    #[must_use]
    pub fn narrowing(&self) -> &[(Provider, Narrowing)] {
        &self.narrowing
    }

    /// The sessions the core remembers, and how many of them are active: a
    /// request open now, or one seen in the last two minutes.
    #[must_use]
    pub fn sessions(&self) -> (usize, usize) {
        self.sessions
    }

    /// The settings whose value in the config file waits for a restart, as
    /// the last reload or edit found them.
    #[must_use]
    pub fn restart_needed(&self) -> &[&'static str] {
        &self.restart_needed
    }

    /// The config file's path.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Number of Tokio runtime stall watchdog ticks whose lag exceeded 500 ms.
    #[must_use]
    pub fn stall_count(&self) -> u64 {
        self.stall_count
    }

    /// Worst Tokio runtime stall lag observed in milliseconds.
    #[must_use]
    pub fn max_lag_ms(&self) -> u64 {
        self.max_lag_ms
    }

    /// Background and on-demand quota prober status.
    #[must_use]
    pub fn probe(&self) -> &ProbeStatusView {
        &self.probe
    }

    /// Background and on-demand keep-warm scheduler status.
    #[must_use]
    pub fn warmup(&self) -> &WarmupStatusView {
        &self.warmup
    }

    /// Fleet-wide outage forecast from stored 15-minute quota history, or
    /// `None` until 48 hours of history exist or when nothing runs out within
    /// 14 days.
    #[must_use]
    pub fn fleet_forecast(&self) -> Option<FleetForecast> {
        self.fleet_forecast
    }

    /// Week-ahead fleet simulation timeline (1.0x and 1.25x load), or `None`
    /// until 48 hours of history exist.
    #[must_use]
    pub fn fleet_timeline(&self) -> Option<&FleetTimelineView> {
        self.fleet_timeline.as_ref()
    }

    /// Live `pool.compact_before_switch` settings and ask counter.
    #[must_use]
    pub fn compact_before_switch(&self) -> CompactStatusView {
        self.compact_before_switch
    }

    /// Active session distribution mode (`off`, `even`, `adaptive`, `load`).
    #[must_use]
    pub fn distribute_mode(&self) -> DistributionMode {
        self.distribute_mode
    }

    /// Conversations currently draining pre-flip affinity after
    /// `pool.distribute_sessions` was turned off.
    #[must_use]
    pub fn draining_count(&self) -> usize {
        self.draining_count
    }

    /// Adaptive scoring rows per account when `distribute_mode == Adaptive`
    /// (cached for 1 second, empty in other modes).
    #[must_use]
    pub fn adaptive(&self) -> &[AdaptiveStatRow] {
        &self.adaptive
    }

    /// Active expiry-aware pressure routing settings.
    #[must_use]
    pub fn expiry_routing(&self) -> ExpiryRoutingSettings {
        self.expiry_routing
    }

    /// Summary of cross-machine `callback.net` token sync status.
    #[must_use]
    pub fn callback_sync(&self) -> &CallbackSyncSummary {
        &self.callback_sync
    }

    /// Graceful proxy drain state (`draining`, `since`, `in_flight`).
    #[must_use]
    pub fn drain(&self) -> DrainStatus {
        self.drain
    }

    /// Configured startup `proxy.drain_timeout_seconds`, if enabled.
    #[must_use]
    pub fn drain_timeout_seconds(&self) -> Option<f64> {
        self.drain_timeout_seconds
    }

    /// Weekly USD spending status for each limited client key.
    #[must_use]
    pub fn client_limits(&self) -> &[ClientLimitView] {
        &self.client_limits
    }

    /// Maximum consecutive starvation count across active sessions only.
    #[must_use]
    pub fn starved_max(&self) -> u32 {
        self.starved_max
    }

    /// Resolved effective fleet upstream proxy (combining config, env, and
    /// self-proxy guard).
    #[must_use]
    pub fn upstream_proxy(&self) -> &ResolvedUpstreamProxy {
        &self.upstream_proxy
    }

    /// Live `sx.org` residential proxy status.
    #[must_use]
    pub fn sx(&self) -> &SxStatus {
        &self.sx
    }
}

/// Where the next request of one family would go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextView {
    provider: Provider,
    family: Family,
    account: Option<(AccountId, AccountName)>,
}

impl NextView {
    /// The provider.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// The family.
    #[must_use]
    pub fn family(&self) -> Family {
        self.family
    }

    /// The account a first attempt of such a request would be served on,
    /// with its name, or `None` when it would get no account or only the
    /// recheck.
    #[must_use]
    pub fn account(&self) -> Option<(AccountId, &AccountName)> {
        self.account.as_ref().map(|(id, name)| (*id, name))
    }
}

/// One provider's current account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentView {
    provider: Provider,
    account: Option<(AccountId, AccountName)>,
    chosen: bool,
}

impl CurrentView {
    /// The provider.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// Its current account with its name, when it has one.
    #[must_use]
    pub fn account(&self) -> Option<(AccountId, &AccountName)> {
        self.account.as_ref().map(|(id, name)| (*id, name))
    }

    /// Whether an operator's switch chose it, against the rankings.
    #[must_use]
    pub fn chosen(&self) -> bool {
        self.chosen
    }
}

/// One account as the pool holds it, for `GET /v1/accounts`. Its `Debug`
/// prints no token and no email address.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountView {
    account: Account,
    current: bool,
    cannot_serve: Option<Reason>,
    cordon_remaining: u32,
    login: Option<LoginView>,
    identity: Option<(Identity, Option<Email>)>,
    source: Option<Source>,
    serves: Vec<(Family, Option<Reason>)>,
    recent_models: Vec<RecentModel>,
    display_order: Option<i32>,
    outside_spend: BTreeMap<String, OutsideSpendView>,
    forecast: BTreeMap<String, WindowForecast>,
    on_extra_usage: bool,
    fallback_tier: Option<FallbackTier>,
    model_map: BTreeMap<String, String>,
    strip_request_fields: Vec<String>,
    message_threads: bool,
    credit: Option<CreditView>,
    backend_quota: Option<BackendQuota>,
    import_from: Option<String>,
}

/// An account's email address, which a view carries for the API and never
/// prints.
#[derive(Clone, PartialEq, Eq)]
struct Email(Text);

impl std::fmt::Debug for Email {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl AccountView {
    /// The account: its ID, name, provider, priority, whether it is
    /// disabled, its health and its quota.
    #[must_use]
    pub fn account(&self) -> &Account {
        &self.account
    }

    /// Whether it is its provider's current account.
    #[must_use]
    pub fn current(&self) -> bool {
        self.current
    }

    /// The first reason a request with no model could not go to it, from
    /// the domain's fixed list, or `None` when one could.
    #[must_use]
    pub fn cannot_serve(&self) -> Option<Reason> {
        self.cannot_serve
    }

    /// When this account was cordoned, or `None` when uncordoned.
    #[must_use]
    pub fn cordoned_at(&self) -> Option<Time> {
        self.account.cordoned_at()
    }

    /// Remaining live conversations or in-flight requests draining off this
    /// account (`0` means safe to disable or remove).
    #[must_use]
    pub fn cordon_remaining(&self) -> u32 {
        self.cordon_remaining
    }

    /// Provider of this account.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.account.provider()
    }

    /// Its login's times, when it has a login. Never a token.
    #[must_use]
    pub fn login(&self) -> Option<&LoginView> {
        self.login.as_ref()
    }

    /// Its own thresholds, as the config file gives them.
    #[must_use]
    pub fn thresholds(&self) -> AccountThresholds {
        self.account.thresholds()
    }

    /// Who it is, and its email address, as its credential on file states
    /// them, or `None` when it has no credential on file.
    #[must_use]
    pub fn identity(&self) -> Option<(&Identity, Option<&Text>)> {
        self.identity
            .as_ref()
            .map(|(identity, email)| (identity, email.as_ref().map(|email| &email.0)))
    }

    /// How its tokens came to the server, when that is known.
    #[must_use]
    pub fn source(&self) -> Option<Source> {
        self.source
    }

    /// Per-family eligibility for this account: `None` when eligible, or the
    /// first blocking [`Reason`]. Covers Opus, plus Fable when this account
    /// meters a Fable bucket or configures `allowed_models`.
    #[must_use]
    pub fn serves(&self) -> &[(Family, Option<Reason>)] {
        &self.serves
    }

    /// Most recent models served by this account, newest first (capped at 8).
    #[must_use]
    pub fn recent_models(&self) -> &[RecentModel] {
        &self.recent_models
    }

    /// Optional explicit display order from `accounts.<name>.display_order`.
    #[must_use]
    pub fn display_order(&self) -> Option<i32> {
        self.display_order
    }

    /// Tracked outside-proxy weekly spend floors keyed by canonical bucket.
    #[must_use]
    pub fn outside_spend(&self) -> &BTreeMap<String, OutsideSpendView> {
        &self.outside_spend
    }

    /// Per-window EWMA burn-rate forecasts keyed by canonical weekly bucket.
    #[must_use]
    pub fn forecast(&self) -> &BTreeMap<String, WindowForecast> {
        &self.forecast
    }

    /// Whether this account is currently billing on paid extra-usage fallback.
    #[must_use]
    pub fn on_extra_usage(&self) -> bool {
        self.on_extra_usage
    }

    /// Extra-usage fallback tier (`Free` or `Paid`) when this account is
    /// eligible for fallback, or `None`.
    #[must_use]
    pub fn fallback_tier(&self) -> Option<FallbackTier> {
        self.fallback_tier
    }

    /// Masked per-account egress routing proxy URL (`accounts.<name>.routing`),
    /// if configured. Never contains a proxy password.
    #[must_use]
    pub fn routing(&self) -> Option<&Text> {
        self.account.routing()
    }

    /// Ephemeral cooldown end when this account's routing proxy could not be
    /// reached, or `None`.
    #[must_use]
    pub fn routing_failed_until(&self) -> Option<Time> {
        self.account.routing_failed_until()
    }

    /// Per-account custom upstream URL (`accounts.<name>.upstream`), if configured.
    #[must_use]
    pub fn upstream(&self) -> Option<&Text> {
        self.account.upstream().map(tug_domain::UpstreamTag::url)
    }

    /// Whether `accounts.<name>.upstream` points at a loopback / local address.
    #[must_use]
    pub fn is_local_upstream(&self) -> bool {
        self.account.is_local_upstream()
    }

    /// Exact requested-to-upstream model rewrites (`accounts.<name>.model_map`).
    #[must_use]
    pub fn model_map(&self) -> &BTreeMap<String, String> {
        &self.model_map
    }

    /// Request body fields stripped for this account (`accounts.<name>.strip_request_fields`).
    #[must_use]
    pub fn strip_request_fields(&self) -> &[String] {
        &self.strip_request_fields
    }

    /// Whether message-thread continues are allowed on this account's upstream.
    #[must_use]
    pub fn message_threads(&self) -> bool {
        self.message_threads
    }

    /// Prepaid API credit snapshot (`accounts.<name>.credit`), when configured
    /// on a direct Anthropic API-key account. Never carries `admin_key`.
    #[must_use]
    pub fn credit(&self) -> Option<&CreditView> {
        self.credit.as_ref()
    }

    /// Latest probed third-party backend quota or balance snapshot, if any.
    #[must_use]
    pub fn backend_quota(&self) -> Option<&BackendQuota> {
        self.backend_quota.as_ref()
    }

    /// External credential file watched for automatic sync
    /// (`accounts.<name>.import_from`), if configured.
    #[must_use]
    pub fn import_from(&self) -> Option<&str> {
        self.import_from.as_deref()
    }
}

/// An account's login, by its times and never its tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginView {
    expires_at: Time,
    refresh_expires_at: Option<Time>,
    renewed_at: Option<Time>,
    renewable: bool,
    long_lived: bool,
    held_until: Option<Time>,
    unsaved: bool,
}

impl LoginView {
    /// When the access token expires.
    #[must_use]
    pub fn expires_at(&self) -> Time {
        self.expires_at
    }

    /// When the refresh token lapses, when known.
    #[must_use]
    pub fn refresh_expires_at(&self) -> Option<Time> {
        self.refresh_expires_at
    }

    /// When the tokens were last renewed by this server.
    #[must_use]
    pub fn renewed_at(&self) -> Option<Time> {
        self.renewed_at
    }

    /// Whether the login holds a refresh token.
    #[must_use]
    pub fn renewable(&self) -> bool {
        self.renewable
    }

    /// Whether this login is effectively a 1-year `user:inference` long-lived
    /// token.
    #[must_use]
    pub fn long_lived(&self) -> bool {
        self.long_lived
    }

    /// Until when refreshes wait after a failure, when they still do.
    #[must_use]
    pub fn held_until(&self) -> Option<Time> {
        self.held_until
    }

    /// Whether the credentials file lacks the tokens in use.
    #[must_use]
    pub fn unsaved(&self) -> bool {
        self.unsaved
    }
}

impl Core {
    /// The server's state now, and the ID of the last event it reflects.
    #[must_use]
    pub fn server(&self) -> (ServerView, EventId) {
        let inner = self.inner();
        let held = inner
            .max_held
            .saturating_sub(inner.held.available_permits());
        let upstream = inner.net.status();
        let started_at = inner.started_at;
        // `testing` takes effect at a restart: a reload that turns it on or
        // off changes nothing until then.
        let testing = inner.started.testing().is_some();
        let store_dropped = inner.store_dropped.load(Ordering::Relaxed);
        let store_failed = inner.store_failed.load(Ordering::Relaxed);
        let stall_count = inner.stall_count.load(Ordering::Relaxed);
        let max_lag_ms = inner.max_lag_ms.load(Ordering::Relaxed);
        let callback_sync = self.callback_sync_summary();
        let drain = inner.drain.status();
        let drain_timeout_seconds = inner
            .started
            .proxy()
            .drain_timeout()
            .map(|d| d.as_secs_f64());
        let ring = self.auth_ring();
        let upstream_proxy = inner.net.upstream_proxy();
        let sx = inner.net.sx().status();
        self.read_mut(|state, now| {
            let (fleet_forecast, fleet_timeline) = fleet_forecasts(state, now);
            let adaptive = adaptive_stats_cached(state, now);
            let probe = state.probe.view(state);
            let warmup = state.warmer.view(state, now);
            let client_limits = state.weekly_limiter.limits_view(ring.client_keys(), now);
            let config = state.file.config();
            let pool = &state.pool;
            let distribute_mode = pool.distribution_mode();
            let draining_count = pool.draining_count(now);
            let expiry_routing = pool.settings().expiry();
            let compact = pool.settings().compact_before_switch();
            let compact_before_switch = CompactStatusView {
                enabled: compact.enabled(),
                margin: compact.margin(),
                min_body_bytes: compact.min_body_bytes(),
                cooldown_seconds: compact.cooldown_seconds(),
                asked: state.compact_asks.asked(),
            };
            ServerView {
                version: env!("CARGO_PKG_VERSION"),
                started_at,
                pid: std::process::id(),
                run: state.log.last().run,
                current: active_providers(pool)
                    .into_iter()
                    .map(|provider| current(state, provider))
                    .collect(),
                accounts: pool.accounts().len(),
                in_flight: state.in_flight,
                held,
                upstream,
                dropped_records: state.dropped_records,
                store_dropped,
                store_failed,
                unsaved_credentials: state
                    .logins
                    .values()
                    .filter(|login| login.unsaved())
                    .count(),
                config_fault: state.config_fault.clone(),
                testing,
                hold: pool.settings().hold(),
                client_mode: config.proxy().client_mode(),
                thresholds: *pool.settings().thresholds(),
                next: next(pool, now),
                narrowing: Provider::ALL
                    .iter()
                    .filter_map(|provider| {
                        let kept = pool.standing(*provider).narrowing()?;
                        Some((*provider, kept.clone()))
                    })
                    .collect(),
                sessions: state.sessions.counts(now),
                restart_needed: state.restart_needed.clone(),
                config_path: state.file.path().to_owned(),
                stall_count,
                max_lag_ms,
                probe,
                warmup,
                fleet_forecast,
                fleet_timeline,
                compact_before_switch,
                distribute_mode,
                draining_count,
                adaptive,
                expiry_routing,
                callback_sync,
                drain,
                drain_timeout_seconds,
                client_limits,
                starved_max: state.sessions.starved_max(now),
                upstream_proxy,
                sx,
            }
        })
    }

    /// The account `account` as it stands, and the ID of the last event the
    /// view reflects, or `None` when the pool does not have it.
    #[must_use]
    pub fn account(&self, account: AccountId) -> Option<(AccountView, EventId)> {
        let (view, last) = self.read(|state, now| self::account(state, account, now));
        view.map(|view| (view, last))
    }

    /// Every account in the pool's order, and the ID of the last event the
    /// list reflects.
    #[must_use]
    pub fn accounts(&self) -> (Vec<AccountView>, EventId) {
        self.read(|state, now| {
            state
                .pool
                .accounts()
                .iter()
                .filter_map(|found| account(state, found.id(), now))
                .collect()
        })
    }
}

/// Returns cached adaptive distribution stats, returning an empty vec outside
/// `Adaptive` mode.
fn adaptive_stats_cached(state: &mut State, now: Time) -> Vec<AdaptiveStatRow> {
    if state.pool.distribution_mode() != DistributionMode::Adaptive {
        state.adaptive_cache = None;
        return Vec::new();
    }
    if let Some((cached_at, rows)) = &state.adaptive_cache
        && now - *cached_at < Duration::from_secs(1)
    {
        return rows.clone();
    }
    let rows = adaptive_stats(&state.pool, None, None, now);
    state.adaptive_cache = Some((now, rows.clone()));
    rows
}

/// `provider`'s current account, by its ID and name.
fn current(state: &State, provider: Provider) -> CurrentView {
    let (account, chosen) = match state.pool.current(provider) {
        Current::None => (None, false),
        Current::Auto(account) => (Some(account), false),
        Current::Chosen(account) => (Some(account), true),
    };
    let account = account.and_then(|id| {
        let found = state.pool.account(id)?;
        Some((id, found.name().clone()))
    });
    CurrentView {
        provider,
        account,
        chosen,
    }
}

/// `account` as it reads at `now`, or `None` when the pool does not have it.
pub(crate) fn account(state: &State, account: AccountId, now: Time) -> Option<AccountView> {
    let pool = &state.pool;
    let found = pool.account(account)?;
    let current = match pool.current(found.provider()) {
        Current::Auto(id) | Current::Chosen(id) => id == account,
        Current::None => false,
    };
    let login = state.logins.get(&account);
    let credential = login.map(Login::credential);
    let long_lived = state.is_long_lived(account);
    let remaining = cordon_remaining(pool, account, state.open_on(account), now);
    Some(AccountView {
        account: found.clone(),
        current,
        cannot_serve: why_not(pool, found, None, None, now),
        cordon_remaining: remaining,
        login: login.map(|login| login_view(login, long_lived, now)),
        identity: credential.map(|credential| {
            let email = credential.email().cloned().map(Email);
            (credential.identity().clone(), email)
        }),
        source: credential.and_then(|credential| credential.source()),
        serves: match found.provider() {
            Provider::Anthropic => {
                let show_fable =
                    found.quota().fable().reading().is_some() || !found.allowed_models().is_empty();
                shown(show_fable)
                    .map(|model| {
                        let reason = why_not(pool, found, Some(&model), None, now);
                        (model.family(), reason)
                    })
                    .collect()
            }
            Provider::Codex => Vec::new(),
        },
        recent_models: state
            .recent_models
            .get(&account)
            .cloned()
            .unwrap_or_default(),
        display_order: state.file.config().account(found.name()).display_order(),
        outside_spend: state.outside_spend.view_all(account, now),
        forecast: account_forecasts(state, found, now),
        on_extra_usage: pool.on_extra_usage(account),
        fallback_tier: pool.fallback_tier(account, now),
        model_map: state
            .file
            .config()
            .account(found.name())
            .model_map()
            .clone(),
        strip_request_fields: state
            .file
            .config()
            .account(found.name())
            .strip_request_fields()
            .to_vec(),
        message_threads: state.file.config().account(found.name()).message_threads(),
        credit: credit_eligible(found)
            .then(|| {
                let identity = state
                    .logins
                    .get(&account)
                    .map(|l| l.credential().identity());
                state
                    .file
                    .config()
                    .account(found.name())
                    .credit()
                    .map(|cfg| state.credits.view(account, cfg, identity, now.as_millis()))
            })
            .flatten(),
        backend_quota: state.backend_quotas.get(&account).cloned(),
        import_from: state
            .file
            .config()
            .account(found.name())
            .import_from()
            .map(str::to_owned),
    })
}

/// Providers shown in server summaries: Anthropic alone when the pool is
/// empty, otherwise every provider that has at least one account in the pool.
fn active_providers(pool: &Pool) -> Vec<Provider> {
    if pool.accounts().is_empty() {
        return vec![Provider::Anthropic];
    }
    Provider::ALL
        .into_iter()
        .filter(|provider| {
            pool.accounts()
                .iter()
                .any(|account| account.provider() == *provider)
        })
        .collect()
}

/// The sample models of the families a view shows, the providers crate's:
/// Opus, and Fable when `fable` says it is shown. A model's ID decides
/// nothing the view asks: a usage-credits hold on a known family holds the
/// whole family.
fn shown(fable: bool) -> impl Iterator<Item = Model> {
    tug_providers::sample_models()
        .into_iter()
        .filter(move |model| model.family() != Family::Fable || fable)
}

/// Where the next request of each family shown would go, for each active provider.
fn next(pool: &Pool, now: Time) -> Vec<NextView> {
    let mut found = Vec::new();
    for provider in active_providers(pool) {
        match provider {
            Provider::Anthropic => {
                let mut accounts = pool
                    .accounts()
                    .iter()
                    .filter(|account| account.provider() == provider);
                let fable = accounts.any(|account| account.quota().fable().reading().is_some());
                for model in shown(fable) {
                    found.push(next_view(pool, provider, Some(model), now));
                }
            }
            Provider::Codex => {
                found.push(next_view(pool, provider, None, now));
            }
        }
    }
    found
}

fn next_view(pool: &Pool, provider: Provider, model: Option<Model>, now: Time) -> NextView {
    let family = model.as_ref().map_or(Family::Other, Model::family);
    let request = Request {
        provider,
        model,
        advisor: None,
        conversation: None,
        completion: true,
        launch: None,
        profile: None,
        role: tug_domain::Role::Main,
    };
    let account = next_for(pool, &request, now).and_then(|id| {
        let named = pool.account(id)?;
        Some((id, named.name().clone()))
    });
    NextView {
        provider,
        family,
        account,
    }
}

/// A login's times at `now`.
fn login_view(login: &Login, long_lived: bool, now: Time) -> LoginView {
    let credential = login.credential();
    LoginView {
        expires_at: credential.expires_at(),
        refresh_expires_at: credential.refresh_expires_at(),
        renewed_at: login.renewed_at(),
        renewable: credential.refresh().is_some(),
        long_lived,
        held_until: login.held(now),
        unsaved: login.unsaved(),
    }
}

#[cfg(test)]
mod tests;
