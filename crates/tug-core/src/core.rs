//! Running account pool state, lock discipline, startup wiring, and graceful shutdown.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use http::Uri;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_config::{
    CliProxyApiMode, Config, ConfigFile, EventLogging, ProxyConfig, ResolvedUpstreamProxy,
    RoutingUrl, SxMode, UpstreamProxySource, ValueSource, is_self_proxy, resolve_upstream_proxy,
};
use tug_domain::{
    Account, AccountId, AdaptiveStatRow, AffinitySnapshot, BurnRateSlot, Changes, Command,
    CompactAsks, MAX_RECENT_MODELS, Model, NoticeState, OutsideSpendSlot, OutsideSpendTracker,
    Pool, Provider, QuotaSample, QuotaSeries, RecentModel, Restored, Rule, SessionId, Text, Time,
    Unblocked, WeeklyObservation, advance, apply, login_lost,
};
use tug_providers::{BackendQuota, PathClass, RequestFacts, WirePolicy};

use crate::advice::AdviceState;
use crate::auth::KeyRing;
use crate::client_usage::{AttributionStore, ClientsUsageView, WeeklyLimiter};
use crate::credit::CreditBook;
use crate::drain::{DrainState, DrainStatus};
use crate::error::Error;
use crate::event::{self, Event, EventId, EventLog, RunId, Stamped};
use crate::jobs;
use crate::jobs::prober::ProberState;
use crate::jobs::warmer::{WarmerState, WarmupRunner, default_warmup_runner};
use crate::launch::{Launch, Launches};
use crate::login::{Credential, Login, no_credential};
use crate::net::{Connector, Limits, Origin};
use crate::queue::{self, Job};
use crate::resets::{ResetsHub, origin_of_uri};
use crate::rules_config;
use crate::save::{Ack, DecisionSave, NotSaved, PruneSave, Save, SaveGate, SessionSave, UsageSave};
use crate::session::Sessions;
use crate::sign_in::SignIns;
use crate::sync::auth::CallbackConfig;
use crate::sync::{CallbackToken, SyncHub, SyncTimings};
use crate::time::Now;
use crate::view::forecast::FleetCache;

/// Maximum number of queued saves waiting for the store writer.
///
/// Batched records that find the channel full are dropped and counted rather than blocking the
/// request path.
const SAVE_CHANNEL_CAPACITY: usize = 1024;
/// Maximum number of broadcast events a live subscriber may lag before receiving a lag error.
const EVENT_BROADCAST_CAPACITY: usize = 256;
/// Maximum time an interactive mutation waits for the store before attempting cancellation via
/// [`SaveGate`].
const INTERACTIVE_SAVE_TIMEOUT: Duration = Duration::from_secs(4);

/// Bit flags for packing [`WirePolicy`] and MITM routing flags into an
/// [`AtomicU8`] so the proxy reads them lock-free across reloads and account
/// additions/removals.
const FORWARD_COOKIES: u8 = 1 << 0;
const STRIP_OVERAGE_HEADERS: u8 = 1 << 1;
const STRIP_ORG_HEADER: u8 = 1 << 2;
const TERMINAL_ONLY: u8 = 1 << 3;
const HAS_CODEX_ACCOUNTS: u8 = 1 << 4;
const POOL_QUOTA_HEADERS: u8 = 1 << 5;
const COMPACT_BEFORE_SWITCH: u8 = 1 << 6;
const SYNTHESIZE_QUOTA_HEADERS: u8 = 1 << 7;

fn pack_proxy_flags(proxy: &ProxyConfig, pool: &Pool) -> u8 {
    let mut bits = 0_u8;
    if proxy.forward_cookies() {
        bits |= FORWARD_COOKIES;
    }
    if proxy.strip_overage_headers() {
        bits |= STRIP_OVERAGE_HEADERS;
    }
    if proxy.strip_org_header() {
        bits |= STRIP_ORG_HEADER;
    }
    if proxy.terminal_only() {
        bits |= TERMINAL_ONLY;
    }
    if pool
        .accounts()
        .iter()
        .any(|account| account.provider() == Provider::Codex)
    {
        bits |= HAS_CODEX_ACCOUNTS;
    }
    if proxy.pool_quota_headers() {
        bits |= POOL_QUOTA_HEADERS;
    }
    if pool.settings().compact_before_switch().enabled() {
        bits |= COMPACT_BEFORE_SWITCH;
    }
    if proxy.synthesize_quota_headers() {
        bits |= SYNTHESIZE_QUOTA_HEADERS;
    }
    bits
}

fn unpack_wire_policy(bits: u8) -> WirePolicy {
    WirePolicy::pooled(
        bits & FORWARD_COOKIES != 0,
        bits & STRIP_OVERAGE_HEADERS != 0,
        bits & STRIP_ORG_HEADER != 0,
    )
}

/// The running pool. Clones share it. The proxy opens a [`Flight`] for each
/// client request through [`Core::open`].
///
/// [`Flight`]: crate::Flight
#[derive(Clone)]
pub struct Core {
    inner: Arc<Inner>,
}

impl fmt::Debug for Core {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Core").finish_non_exhaustive()
    }
}

/// What every clone of the core shares.
pub(crate) struct Inner {
    state: Mutex<State>,
    pub(crate) outlets: Outlets,
    /// One permit for each request held: as many as `pool.max_held` said
    /// at start.
    pub(crate) held: Arc<Semaphore>,
    /// How many permits `held` started with.
    pub(crate) max_held: usize,
    pub(crate) now: Now,
    /// When the core started.
    pub(crate) started_at: Time,
    /// The settings the core started with. A setting that takes effect at
    /// a restart keeps this value until then, whatever a reload reads.
    pub(crate) started: Config,
    /// The upstream connector. It keeps its own small lock for its idle
    /// connections, outside the pool's.
    pub(crate) net: Connector,
    /// The changes that are saved before they take effect, one at a time.
    queue: mpsc::Sender<Job>,
    pub(crate) tasks: TaskTracker,
    pub(crate) cancel: CancellationToken,
    /// Where Anthropic tokens are refreshed.
    pub(crate) token_endpoint: Uri,
    /// Where Codex tokens are exchanged and refreshed (strictly isolated from
    /// Anthropic's token endpoint).
    pub(crate) codex_token_endpoint: Uri,
    /// Where an Anthropic sign-in reads the profile of the account its tokens
    /// belong to.
    pub(crate) profile_url: Uri,
    /// Where the zero-spend Anthropic usage probe reads quota, spend, and
    /// banked reset counts.
    pub(crate) usage_url: Uri,
    /// Where the zero-spend Codex usage probe reads subscription usage.
    pub(crate) codex_usage_url: Uri,
    /// Scheme and authority for Anthropic banked-reset reads and claims.
    pub(crate) claude_reset_base: Uri,
    /// Scheme and authority for Codex reset-credit reads and consumes.
    pub(crate) codex_reset_base: Uri,
    /// Wakes the background quota prober when `pool.quota_probe_seconds`
    /// changes on reload or an immediate startup/reload probe is requested.
    pub(crate) probe_reschedule: Notify,
    /// Whether the background quota prober should run one immediate cycle on
    /// its next wake, even when `pool.quota_probe_seconds` is 0.
    pub(crate) probe_due: AtomicBool,
    /// Wakes the background keep-warm scheduler when `pool.warmup_seconds` or
    /// `pool.warmup_schedule` changes on reload.
    pub(crate) warmup_reschedule: Notify,
    /// Runner invoked by keep-warm for each eligible account.
    pub(crate) warmup_runner: WarmupRunner,
    /// Actual bound local proxy address (`tug serve` updates this once bound so
    /// keep-warm targets the real port even when configured with port 0).
    proxy_addr: Mutex<Option<SocketAddr>>,
    /// In-memory banked reset and Codex reset-credit coordinator.
    pub(crate) resets: ResetsHub,
    /// Cross-machine `callback.net` OAuth token sync hub.
    pub(crate) sync: SyncHub,
    /// Claude Code's config folder, where session titles are read when a
    /// session's launch names none of its own.
    pub(crate) claude_config_dir: PathBuf,
    /// Wakes the title job when a session sends its first request.
    pub(crate) titles: Notify,
    /// The store's own losses of batched records, as the wiring last
    /// reported them: refused by its full queue, and lost with a batch that
    /// failed. Outside the lock: the view reads them, and nothing decides on
    /// them.
    pub(crate) store_dropped: AtomicU64,
    pub(crate) store_failed: AtomicU64,
    /// Packed [`WirePolicy`] bits, updated atomically on config reload so the
    /// proxy request path reads it without taking the pool lock.
    pub(crate) wire_policy: AtomicU8,
    /// Tokio runtime stall watchdog metrics: number of ticks lagging > 500 ms
    /// and the worst lag observed in milliseconds.
    pub(crate) stall_count: AtomicU64,
    pub(crate) max_lag_ms: AtomicU64,
    /// Server-assigned monotonic request flight ID for pairing
    /// `RequestStarted` and `RequestFinished` events without exposing client
    /// header values (`x-request-id`) in logs or SSE frames.
    pub(crate) next_flight_id: AtomicU64,
    /// Graceful proxy draining state shared with the proxy listeners without
    /// acquiring the pool lock.
    pub(crate) drain: Arc<DrainState>,
    /// Compiled API-key / client-key / usage-dimension ring rebuilt on start
    /// and hot-reloaded on `Event::Reloaded`.
    pub(crate) key_ring: RwLock<Arc<KeyRing>>,
    /// Wakes the background Admin API cost-report monitor on reload or edit.
    pub(crate) credit_wake: Arc<Notify>,
    /// Wakes the automatic `accounts.<name>.import_from` credential watcher
    /// immediately on config reload or edit.
    pub(crate) import_sync_wake: Arc<Notify>,
    /// Serializes `import_from` sync passes across startup, watcher, and reload.
    pub(crate) import_sync_lock: tokio::sync::Mutex<()>,
}

/// Which pool availability channel a held request watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WakeScope {
    /// Requests gated only by shared 5-hour / weekly capacity and account health.
    Shared,
    /// Requests whose model or advisor is Fable (woken by both shared and Fable-only
    /// unblocking transitions).
    Fable,
}

impl WakeScope {
    fn index(self) -> usize {
        match self {
            WakeScope::Shared => 0,
            WakeScope::Fable => 1,
        }
    }
}

fn provider_index(provider: Provider) -> usize {
    match provider {
        Provider::Anthropic => 0,
        Provider::Codex => 1,
    }
}

/// Where a change goes once the state has taken it. Each send never blocks,
/// so all three happen inside the lock, in the order the state changed.
pub(crate) struct Outlets {
    /// Scoped pool availability change counters per provider:
    /// index 0 = [`WakeScope::Shared`], index 1 = [`WakeScope::Fable`].
    pub(crate) pool_wakes: [[watch::Sender<u64>; 2]; Provider::COUNT],
    /// Whether any pooled request is currently in flight, updated only on
    /// `0 -> 1` and `1 -> 0` transitions so idle memory reclaim wakes only
    /// when a burst finishes.
    busy: watch::Sender<bool>,
    pub(crate) events: broadcast::Sender<Arc<Stamped>>,
    saves: mpsc::Sender<Save>,
}

/// Everything behind the lock.
pub(crate) struct State {
    pub(crate) pool: Pool,
    /// Tokens in memory, by account.
    pub(crate) logins: HashMap<AccountId, Login>,
    /// Per-account slot wakeup channels for storm-ramp admission waits.
    pub(crate) slot_wakes: HashMap<AccountId, watch::Sender<u64>>,
    pub(crate) sessions: Sessions,
    pub(crate) launches: Launches,
    /// The sign-ins under way, and those that ended in the last ten
    /// minutes.
    pub(crate) sign_ins: SignIns,
    /// The settings file, with the settings in force.
    pub(crate) file: ConfigFile,
    pub(crate) log: EventLog,
    /// Batched records dropped because the store fell behind.
    pub(crate) dropped_records: u64,
    /// The last ID minted, for an account, a launch or a sign-in.
    pub(crate) minted: u64,
    /// The pooled requests open now.
    pub(crate) in_flight: u32,
    /// Open requests currently attributed to each account (for `cordon_remaining`).
    pub(crate) open_requests: HashMap<AccountId, u32>,
    /// Most recent models served by each account (capped at [`MAX_RECENT_MODELS`]).
    pub(crate) recent_models: HashMap<AccountId, Vec<RecentModel>>,
    /// Why the settings file on disk is not in force, when it fails its
    /// check, in the error's full form, for the owner's own screens. A
    /// reload, the file's watcher and an edit set it.
    pub(crate) config_fault: Option<String>,
    /// The settings whose value in the file in force waits for a restart,
    /// as the last reload or edit that put a file in force found them.
    pub(crate) restart_needed: Vec<&'static str>,
    /// When the daily retention prune was last scheduled.
    pub(crate) last_pruned_at: Option<Time>,
    /// Outside-proxy weekly spend floor tracker.
    pub(crate) outside_spend: OutsideSpendTracker,
    /// 15-minute stored quota history backing fleet forecasts and timelines.
    pub(crate) quota_series: QuotaSeries,
    /// When upkeep last checked quota series sampling.
    pub(crate) last_series_sampled_at: Option<Time>,
    /// 60-second-cached fleet forecast and week-ahead timeline.
    pub(crate) fleet_cache: Option<FleetCache>,
    /// 1-second-cached adaptive distribution stats.
    pub(crate) adaptive_cache: Option<(Time, Vec<AdaptiveStatRow>)>,
    /// In-memory background/on-demand quota prober state.
    pub(crate) probe: ProberState,
    /// In-memory keep-warm scheduler state.
    pub(crate) warmer: WarmerState,
    /// In-memory cache of persisted Stop-hook advice notice state.
    pub(crate) advice: AdviceState,
    /// In-memory cooldown tracker for `pool.compact_before_switch`, shared
    /// across base-URL and MITM listeners.
    pub(crate) compact_asks: CompactAsks,
    /// Per-client-key and custom usage-dimension sliding trackers.
    pub(crate) attribution: AttributionStore,
    /// Monday-UTC weekly USD spending limiter for named client keys.
    pub(crate) weekly_limiter: WeeklyLimiter,
    /// Prepaid API credit ledgers and Admin API cost-report state.
    pub(crate) credits: CreditBook,
    /// Accounts whose Admin API cost report is currently in flight.
    pub(crate) credit_in_flight: HashSet<AccountId>,
    /// Latest probed quota/balance snapshot for third-party custom upstreams.
    pub(crate) backend_quotas: HashMap<AccountId, BackendQuota>,
    /// Accounts whose message-thread refusal warning has already been logged
    /// since the last reload.
    pub(crate) thread_refusal_logged: HashSet<AccountId>,
}

impl State {
    /// Mints a monotonic ID for a new account, launch, or sign-in.
    ///
    /// Takes the maximum of the current Unix timestamp in milliseconds and one past the last
    /// minted ID so IDs are never reused across restarts or removals without a disk counter.
    pub(crate) fn mint(&mut self, now: Time) -> u64 {
        let millis = u64::try_from(now.as_millis()).unwrap_or(0);
        let id = millis.max(self.minted.saturating_add(1));
        self.minted = id;
        id
    }

    /// Open requests currently attributed to `account` (from admission until
    /// flight drop), for [`tug_domain::cordon_remaining`].
    pub(crate) fn open_on(&self, account: AccountId) -> u32 {
        self.open_requests.get(&account).copied().unwrap_or(0)
    }

    pub(crate) fn end_open(&mut self, account: AccountId, now: Time) {
        if let Some(entry) = self.open_requests.get_mut(&account) {
            *entry = entry.saturating_sub(1);
            if *entry == 0 {
                self.open_requests.remove(&account);
            }
        }
        self.outside_spend.end_activity(account, now);
    }

    /// Feeds freshly observed weekly window readings from a live reply or a
    /// zero-spend probe into the pool's burn-rate learner and
    /// [`OutsideSpendTracker`], queueing batched persistence for updated slots.
    pub(crate) fn observe_weekly(
        &mut self,
        changed: &mut Changed,
        account: AccountId,
        observations: &[WeeklyObservation],
        now: Time,
    ) {
        if observations.is_empty() {
            return;
        }
        for obs in observations {
            if obs.for_burn_rate
                && let Some(slot) =
                    self.pool
                        .burn_rates_mut()
                        .observe(account, &obs.bucket, obs.used.value(), now)
            {
                changed.save_burn_rate(account, obs.bucket.clone(), slot);
            }
        }
        let batch: Vec<(&str, f64, Option<Time>)> = observations
            .iter()
            .map(|obs| (obs.bucket.as_str(), obs.used.value(), obs.resets_at))
            .collect();
        for (bucket, slot) in self.outside_spend.observe_batch(account, &batch, now) {
            changed.save_outside_spend(account, bucket, slot);
        }
    }

    /// Synchronizes `account`'s plan capacity weight and organization identity
    /// from its current plan and credential onto `self.pool` so adaptive
    /// scoring and same-org session reclaim see current values.
    pub(crate) fn sync_account_metadata(&mut self, account: AccountId) {
        let weight = self
            .pool
            .account(account)
            .and_then(|found| tug_providers::plan_weight(found.plan()));
        self.pool.set_account_plan_weight(account, weight);
        let (org_uuid, org_name) = match self.logins.get(&account) {
            Some(login) => {
                let id = login.credential().identity();
                (
                    id.org().and_then(|u| Text::new(u.as_str())),
                    id.org_name().cloned(),
                )
            }
            None => (None, None),
        };
        self.pool.set_account_org(account, org_uuid, org_name);
    }

    /// Synchronizes plan capacity weight and organization identity for every
    /// account in the pool.
    pub(crate) fn sync_all_account_metadata(&mut self) {
        let all_ids: Vec<AccountId> = self.pool.accounts().iter().map(Account::id).collect();
        for id in all_ids {
            self.sync_account_metadata(id);
        }
    }

    /// Records `model` as recently served on `account` at `at`, keeping at most
    /// [`MAX_RECENT_MODELS`] unique models newest-first.
    pub(crate) fn record_recent_model(&mut self, account: AccountId, model: &Model, at: Time) {
        let list = self.recent_models.entry(account).or_default();
        list.retain(|entry| entry.model != *model.id());
        list.insert(
            0,
            RecentModel {
                model: model.id().clone(),
                at,
            },
        );
        list.truncate(MAX_RECENT_MODELS);
    }

    /// Whether `account` is effectively running on a long-lived inference-only
    /// token: true when the stored credential is long-lived and the account is
    /// not synced from an external `import_from` credential file.
    pub(crate) fn is_long_lived(&self, account: AccountId) -> bool {
        let Some(found) = self.pool.account(account) else {
            return false;
        };
        if self
            .file
            .config()
            .account(found.name())
            .import_from()
            .is_some()
        {
            return false;
        }
        self.logins
            .get(&account)
            .is_some_and(|login| login.credential().is_long_lived())
    }

    /// Subscribes to `account`'s slot wakeup channel inside the state lock,
    /// marked unchanged so no subsequent slot release can be missed.
    pub(crate) fn slot_receiver(&mut self, account: AccountId) -> watch::Receiver<u64> {
        let mut rx = self
            .slot_wakes
            .entry(account)
            .or_insert_with(|| watch::channel(0).0)
            .subscribe();
        rx.mark_unchanged();
        rx
    }
}

/// What one hold of the lock changed, handed out after the hold's work: the
/// records for the store, the events, which pool scopes unblocked, and which
/// accounts freed an admission slot.
#[derive(Debug, Default)]
pub(crate) struct Changed {
    batched: Vec<Save>,
    events: Vec<Event>,
    unblocked: Unblocked,
    slots: Vec<AccountId>,
}

impl Changed {
    /// Takes what a domain function changed.
    pub(crate) fn absorb(&mut self, changes: Changes) {
        let Changes {
            records,
            events,
            unblocked,
        } = changes;
        self.batched.extend(records.into_iter().map(Save::Batched));
        self.events.extend(events.into_iter().map(Event::Pool));
        self.unblocked.merge(unblocked);
    }

    /// Queues a batched session metadata upsert.
    pub(crate) fn save_session(&mut self, entry: SessionSave) {
        self.batched.push(Save::Session(entry));
    }

    /// Queues a batched routing decision row.
    pub(crate) fn save_decision(&mut self, entry: DecisionSave) {
        self.batched.push(Save::Decision(entry));
    }

    /// Queues a batched usage ledger row.
    pub(crate) fn save_usage(&mut self, entry: UsageSave) {
        self.batched.push(Save::Usage(entry));
    }

    /// Queues a batched retention prune.
    pub(crate) fn save_prune(&mut self, cutoff: PruneSave) {
        self.batched.push(Save::Prune(cutoff));
    }

    /// Queues a batched burn-rate learner slot upsert.
    pub(crate) fn save_burn_rate(
        &mut self,
        account: AccountId,
        bucket: String,
        slot: BurnRateSlot,
    ) {
        self.batched.push(Save::BurnRate {
            account,
            bucket,
            slot,
        });
    }

    /// Queues a batched outside-spend slot upsert.
    pub(crate) fn save_outside_spend(
        &mut self,
        account: AccountId,
        bucket: String,
        slot: OutsideSpendSlot,
    ) {
        self.batched.push(Save::OutsideSpend {
            account,
            bucket,
            slot,
        });
    }

    /// Queues a batched 15-minute quota series sample.
    pub(crate) fn save_quota_sample(&mut self, account: AccountId, sample: QuotaSample) {
        self.batched.push(Save::QuotaSample { account, sample });
    }

    /// Queues a batched quota series age and cap prune.
    pub(crate) fn save_prune_series(&mut self, min_at: Time, max_at: Time) {
        self.batched.push(Save::PruneSeries { min_at, max_at });
    }

    /// Queues a batched AIMD concurrency cap upsert.
    pub(crate) fn save_conc_cap(&mut self, account: AccountId, cap: f64) {
        self.batched.push(Save::ConcCap { account, cap });
    }

    /// Queues a batched session-affinity snapshot upsert (or deletion when `None`).
    pub(crate) fn save_session_affinity(&mut self, snapshot: Option<AffinitySnapshot>) {
        self.batched.push(Save::SessionAffinity(snapshot));
    }

    /// Queues a batched client/dimension sliding-usage state upsert (or clear).
    pub(crate) fn save_client_usage(&mut self, body: Option<(u32, serde_json::Value)>) {
        self.batched.push(Save::ClientUsage(body));
    }

    /// Queues a batched prepaid API credit ledger upsert (or deletion).
    pub(crate) fn save_credit_ledger(
        &mut self,
        account: AccountId,
        body: Option<(u32, serde_json::Value)>,
    ) {
        self.batched.push(Save::CreditLedger { account, body });
    }

    /// Adds one of the core's own events.
    pub(crate) fn event(&mut self, event: Event) {
        self.events.push(event);
    }

    /// Wakes requests waiting for an admission slot on `account`.
    pub(crate) fn slot(&mut self, account: AccountId) {
        if !self.slots.contains(&account) {
            self.slots.push(account);
        }
    }

    /// Wakes shared (and Fable) pool waiters for a core-level change.
    #[cfg(test)]
    pub(crate) fn wake_shared(&mut self) {
        self.unblocked.mark_shared();
    }
}

/// What the wiring gives the core at start.
pub struct Start {
    /// The settings file as the wiring read it.
    pub config: ConfigFile,
    /// Every account, rebuilt from the store in the pool's order.
    pub accounts: Vec<Account>,
    /// What the store kept for each provider.
    pub standings: [Restored; Provider::COUNT],
    /// The tokens of each account, from the credentials file.
    pub logins: Vec<(AccountId, Credential)>,
    /// The launches that have not ended.
    pub launches: Vec<Launch>,
    /// Active saved session and launch rules restored from the store.
    pub rules: Vec<Rule>,
    /// Recent session metadata restored from the store.
    pub sessions: Vec<SessionSave>,
    /// Persisted EWMA burn-rate learner slots restored from the store.
    pub burn_rates: Vec<(AccountId, String, BurnRateSlot)>,
    /// Persisted outside-proxy spend slots restored from the store.
    pub outside_spend: Vec<(AccountId, String, OutsideSpendSlot)>,
    /// Persisted 15-minute quota series samples restored from the store.
    pub quota_series: Vec<(AccountId, QuotaSample)>,
    /// Persisted AIMD concurrency caps restored from the store.
    pub conc_caps: Vec<(AccountId, f64)>,
    /// Persisted session-affinity snapshot restored from the store.
    pub session_affinity: Option<AffinitySnapshot>,
    /// Persisted Stop-hook once-only advice notices restored from the store.
    pub advice_notices: Vec<(SessionId, NoticeState)>,
    /// Persisted client-key and usage-dimension sliding state `(version, json)`.
    pub client_usage: Option<(u32, serde_json::Value)>,
    /// Persisted prepaid API credit ledgers `(account, version, json)`.
    pub credit_ledgers: Vec<(AccountId, u32, serde_json::Value)>,
    /// Current Monday-UTC week spend in microdollars per named client key,
    /// read from `usage_ledger` on startup to seed the weekly spend limiter.
    pub weekly_client_spend: Vec<(String, u64)>,
    /// Optional custom keep-warm runner (defaults to spawning `claude -p --bare --no-session-persistence`).
    pub warmup_runner: Option<WarmupRunner>,
    /// Where pooled Anthropic requests go: the provider's API, or the fake's
    /// under `test.upstream`.
    pub upstream: Origin,
    /// Where pooled Codex requests go: the provider's API, or the fake's under
    /// `test.codex_upstream`.
    pub codex_upstream: Origin,
    /// Where Anthropic tokens are refreshed.
    pub token_endpoint: Uri,
    /// Where Codex tokens are exchanged and refreshed.
    pub codex_token_endpoint: Uri,
    /// Where a sign-in reads the profile of the account its new tokens
    /// belong to: the provider's own address, or the one
    /// `tug_providers::profile_url` builds from `test.upstream`.
    pub profile_url: Uri,
    /// Where the zero-spend Anthropic usage probe reads quota and spend.
    pub usage_url: Uri,
    /// Where the zero-spend Codex usage probe reads subscription usage.
    pub codex_usage_url: Uri,
    /// Claude Code's config folder, where session titles are read when a
    /// launch names none of its own.
    pub claude_config_dir: PathBuf,
    /// Persisted `callback.net` sync session token restored from
    /// `<state_dir>/callback.json`, if signed in.
    pub callback_token: Option<CallbackToken>,
    /// Optional hostname tag stamped as `by` in `callback.net` blobs (defaults
    /// to machine hostname).
    pub callback_by: Option<String>,
    /// Wait intervals for `callback.net` login polling, lock waiting, and
    /// background sync (`SyncTimings::default()` in production).
    pub sync_timings: SyncTimings,
    /// Whether the background quota prober runs one immediate zero-spend
    /// cycle at startup even when `pool.quota_probe_seconds` is `0`.
    pub probe_on_start: bool,
    /// The clock.
    pub now: Now,
}

impl fmt::Debug for Start {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Start")
            .field("upstream", &self.upstream)
            .field("accounts", &self.accounts.len())
            .field("logins", &self.logins.len())
            .field("launches", &self.launches.len())
            .finish_non_exhaustive()
    }
}

/// A started core, and the receiving end of its saves, which the wiring
/// drains into the store.
#[derive(Debug)]
pub struct Running {
    /// The core.
    pub core: Core,
    /// Every save, in the order the state changed.
    pub saves: mpsc::Receiver<Save>,
}

impl Core {
    /// Builds the pool and upstream connector and starts all background tasks.
    ///
    /// Must be called inside a Tokio runtime so the connector and background tasks can spawn.
    ///
    /// # Startup behavior
    ///
    /// - Reconstructs the pool from restored accounts, standings, rules, and learners, using the
    ///   limits configured under `[proxy]`.
    /// - Attaches restored logins to their accounts. An account missing a credential enters an
    ///   error state (`no credential on file`) to recover cleanly from a crash between writing the
    ///   account row and its credential. Orphaned credentials with no matching account are logged
    ///   and ignored.
    /// - Caps concurrently held requests at `pool.max_held` from the startup configuration.
    /// - Spawns the serialized mutation queue and background jobs (upkeep, session title loading,
    ///   config watcher, quota prober, keep-warm, credit monitor, external credential sync,
    ///   `callback.net` sync, and the runtime stall watchdog), all stopped by [`Core::shutdown`].
    ///
    /// # Errors
    ///
    /// - [`Error::Domain`] if the restored accounts violate pool invariants (for example, duplicate
    ///   IDs or names).
    /// - [`Error::Net`] if the upstream connector cannot start (such as outside a Tokio runtime or
    ///   when TLS initialization fails).
    /// - [`Error::Random`] if the system random generator fails to create a [`RunId`].
    pub fn start(start: Start) -> Result<Running, Error> {
        let Start {
            config,
            accounts,
            standings,
            logins,
            launches,
            rules,
            sessions,
            burn_rates,
            outside_spend,
            quota_series,
            conc_caps,
            session_affinity,
            advice_notices,
            client_usage,
            credit_ledgers,
            weekly_client_spend,
            warmup_runner,
            upstream,
            codex_upstream,
            token_endpoint,
            codex_token_endpoint,
            profile_url,
            usage_url,
            codex_usage_url,
            claude_config_dir,
            callback_token,
            callback_by,
            sync_timings,
            probe_on_start,
            now,
        } = start;
        let limits = Limits::from(config.config().proxy());
        let started = config.config().clone();
        rules_config::log_deprecations(&started);
        // `pool.max_held` takes effect at a restart. A semaphore takes no
        // more than its own maximum of permits, far above any pool's need.
        let max_held = usize::try_from(started.max_held().get())
            .unwrap_or(usize::MAX)
            .min(Semaphore::MAX_PERMITS);
        let at = now();
        let settings = *config.config().pool();
        let config_rules = rules_config::from_config(config.config(), &accounts, at);
        let known_models = tug_providers::known_model_ids();
        let (mut pool, changes) = Pool::new_with_rules(
            settings,
            accounts,
            standings,
            rules,
            config_rules,
            known_models,
            at,
        )?;
        let mut changed = Changed::default();
        changed.absorb(changes);
        let launches = Launches::new(launches);
        // Reconcile any orphaned non-permanent launch rules left behind if a
        // prior process crashed between ending a launch and removing its rule.
        let orphan_launch_rules: Vec<tug_domain::RuleId> = pool
            .rules()
            .all()
            .filter_map(|rule| {
                let tug_domain::RuleScope::Launch(lid) = rule.scope else {
                    return None;
                };
                if !rule.is_permanent_reservation() && !launches.has(lid) {
                    Some(rule.id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in orphan_launch_rules {
            let cmd = Command::RemoveRule {
                id: id.clone(),
                at,
                reason: tug_domain::RuleEndReason::SessionEnded,
            };
            if let Ok(records) = tug_domain::prepare(&pool, &cmd) {
                for rec in records {
                    changed.batched.push(Save::Batched(rec));
                }
            }
            if let Ok(restored) = apply(&mut pool, &cmd, at) {
                changed.absorb(restored);
            }
        }
        // Re-attach open profile launches using `at` (startup time) as the
        // profile's fresh activity timestamp so a continuously active >2h
        // launch is not immediately expired as idle on restart; dead launches
        // are reaped by `upkeep::end_gone_launches`.
        for (launch_id, profile, _started_at) in launches.profile_launches() {
            let cmd = Command::LaunchStarted {
                launch: launch_id,
                profile: Some(profile),
                rule: None,
                at,
            };
            if let Ok(restored) = apply(&mut pool, &cmd, at) {
                changed.absorb(restored);
            }
        }
        // An ID minted before a restart is never minted again, even with the
        // clock set back.
        let minted = highest_persisted_id(&pool, &launches);
        let mut session_store = Sessions::default();
        let protected_sessions: std::collections::HashSet<tug_domain::SessionId> = pool
            .rules()
            .all()
            .filter_map(|r| {
                if let tug_domain::RuleScope::Session(s) = &r.scope
                    && r.ends == tug_domain::RuleEnd::SessionEnd
                    && !r.is_permanent_reservation()
                {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .collect();
        session_store.restore(sessions, at, |s| protected_sessions.contains(s));
        let (outside_spend, quota_series) = restore_learners(
            &mut pool,
            burn_rates,
            outside_spend,
            quota_series,
            conc_caps,
            session_affinity,
            &mut changed,
            at,
        );
        let mut weekly_limiter = WeeklyLimiter::default();
        weekly_limiter.seed(weekly_client_spend, at);
        let attribution = AttributionStore::restore(client_usage, at);
        let mut credits = CreditBook::default();
        let live_ids: HashSet<AccountId> = pool.accounts().iter().map(Account::id).collect();
        credits.restore(
            credit_ledgers
                .into_iter()
                .filter(|(id, _, _)| live_ids.contains(id))
                .collect(),
        );
        let mut state = State {
            pool,
            logins: HashMap::new(),
            slot_wakes: HashMap::new(),
            sessions: session_store,
            launches,
            sign_ins: SignIns::default(),
            file: config,
            log: EventLog::new(RunId::new()?),
            dropped_records: 0,
            minted,
            in_flight: 0,
            open_requests: HashMap::new(),
            recent_models: HashMap::new(),
            config_fault: None,
            restart_needed: Vec::new(),
            last_pruned_at: None,
            outside_spend,
            quota_series,
            last_series_sampled_at: None,
            fleet_cache: None,
            adaptive_cache: None,
            probe: ProberState::default(),
            warmer: WarmerState::default(),
            advice: AdviceState::restore(advice_notices),
            compact_asks: CompactAsks::default(),
            attribution,
            weekly_limiter,
            credits,
            credit_in_flight: HashSet::new(),
            backend_quotas: HashMap::new(),
            thread_refusal_logged: HashSet::new(),
        };
        if started.quota_probe_seconds() == 0 {
            let capped_count = state
                .pool
                .accounts()
                .iter()
                .filter(|account| account.max_spend().is_some())
                .count();
            if capped_count > 0 {
                // Max_spend relies on probed extra-usage spend readings.
                tracing::warn!(
                    accounts = capped_count,
                    "accounts have max_spend set while pool.quota_probe_seconds is 0; \
                     enable periodic quota probing so monthly spend caps are enforced"
                );
            }
        }
        attach_logins(&mut state, logins, at, &mut changed);
        state.sync_all_account_metadata();
        // Last of the steps that can fail, since it starts a task: a start
        // that fails leaves nothing running.
        let tasks = TaskTracker::new();
        let cancel = CancellationToken::new();
        let net = Connector::new_multi(
            [upstream, codex_upstream],
            limits,
            tasks.clone(),
            cancel.clone(),
        )?;
        let (saves, saved) = mpsc::channel(SAVE_CHANNEL_CAPACITY);
        let (queue, jobs) = mpsc::channel(queue::CAPACITY);
        let outlets = Outlets {
            pool_wakes: std::array::from_fn(|_| [watch::channel(0).0, watch::channel(0).0]),
            busy: watch::channel(false).0,
            events: broadcast::channel(EVENT_BROADCAST_CAPACITY).0,
            saves,
        };
        let wire_policy = AtomicU8::new(pack_proxy_flags(state.file.config().proxy(), &state.pool));
        let trust_loopback = started.proxy().trust_loopback();
        let key_ring = RwLock::new(Arc::new(KeyRing::from_proxy(
            state.file.config().proxy(),
            trust_loopback,
        )));
        let logged = outlets.publish(
            &mut state,
            changed,
            at,
            &wire_policy,
            &key_ring,
            trust_loopback,
        );
        let claude_reset_base = origin_of_uri(&usage_url);
        let codex_reset_base = origin_of_uri(&codex_usage_url);
        let warmup_runner = warmup_runner.unwrap_or_else(default_warmup_runner);
        let callback_config = CallbackConfig::resolve(
            started
                .testing()
                .and_then(tug_config::TestConfig::callback_upstream),
        );
        let sync = SyncHub::new(callback_config, callback_token, callback_by, sync_timings);
        let inner = Inner {
            state: Mutex::new(state),
            outlets,
            held: Arc::new(Semaphore::new(max_held)),
            max_held,
            now,
            started_at: at,
            started,
            net,
            queue,
            tasks,
            cancel,
            token_endpoint,
            codex_token_endpoint,
            profile_url,
            usage_url,
            codex_usage_url,
            claude_reset_base,
            codex_reset_base,
            probe_reschedule: Notify::new(),
            probe_due: AtomicBool::new(probe_on_start),
            warmup_reschedule: Notify::new(),
            warmup_runner,
            proxy_addr: Mutex::new(None),
            resets: ResetsHub::default(),
            sync,
            claude_config_dir,
            titles: Notify::new(),
            store_dropped: AtomicU64::new(0),
            store_failed: AtomicU64::new(0),
            wire_policy,
            stall_count: AtomicU64::new(0),
            max_lag_ms: AtomicU64::new(0),
            next_flight_id: AtomicU64::new(1),
            drain: Arc::new(DrainState::new()),
            key_ring,
            credit_wake: Arc::new(Notify::new()),
            import_sync_wake: Arc::new(Notify::new()),
            import_sync_lock: tokio::sync::Mutex::new(()),
        };
        logged.iter().for_each(|stamped| event::log(stamped));
        let core = Core {
            inner: Arc::new(inner),
        };
        let sx_base = core
            .inner
            .started
            .testing()
            .and_then(tug_config::TestConfig::sx_api_base)
            .map(ToString::to_string);
        core.inner.net.sx().set_api_base_override(sx_base);
        core.sync_egress_from_config(true);
        core.spawn_apply_sx_from_config();
        core.inner.tasks.spawn(queue::run(core.clone(), jobs));
        jobs::start(&core);
        Ok(Running { core, saves: saved })
    }

    /// Cancels all background tasks and flushes unsaved state within `limit`.
    ///
    /// Waits for tracked tasks to finish up to `limit`, then retries writing any in-memory
    /// credentials whose earlier persistence failed so a restart does not fall back to a retired
    /// refresh token. Finally queues session affinity and dirty client-usage snapshots for the
    /// store writer.
    pub async fn shutdown(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        self.inner.cancel.cancel();
        self.inner.tasks.close();
        if tokio::time::timeout_at(deadline, self.inner.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(?limit, "the core's tasks did not end in time");
        }
        if tokio::time::timeout_at(deadline, self.save_unsaved())
            .await
            .is_err()
        {
            tracing::warn!(
                ?limit,
                "tokens in use that are not on file were not all written before the stop"
            );
        }
        self.with(|state, changed, now| {
            if state.pool.settings().persist_session_affinity() {
                changed.save_session_affinity(Some(state.pool.export_affinity(now)));
            }
            if let Some(body) = state.attribution.take_dirty_state(now) {
                changed.save_client_usage(Some(body));
            }
        });
    }

    /// Shared drain state handle used by proxy listeners to reject new
    /// requests while draining and track in-flight request guards.
    #[must_use]
    pub fn drain_state(&self) -> Arc<DrainState> {
        Arc::clone(&self.inner.drain)
    }

    /// Current drain status snapshot (`draining`, `since`, `in_flight`).
    #[must_use]
    pub fn drain_status(&self) -> DrainStatus {
        self.inner.drain.status()
    }

    /// Startup-configured graceful drain timeout (`proxy.drain_timeout_seconds`),
    /// or `None` when disabled.
    #[must_use]
    pub fn drain_timeout(&self) -> Option<Duration> {
        self.inner.started.proxy().drain_timeout()
    }

    /// Places the proxy into drain mode (idempotent, preserves original
    /// `since` timestamp) and emits [`Event::ServerDraining`] on transition.
    #[must_use]
    pub fn start_drain(&self) -> (DrainStatus, EventId) {
        let drain = Arc::clone(&self.inner.drain);
        let status = self.with(|_, changed, now| {
            let (status, started) = drain.start(now);
            if started {
                changed.event(Event::ServerDraining {
                    in_flight: status.in_flight,
                });
            }
            status
        });
        let last = self.with(|state, _, _| state.log.last());
        (status, last)
    }

    /// Lifts drain mode (idempotent) and emits [`Event::ServerDrainLifted`]
    /// when clearing an active drain.
    #[must_use]
    pub fn stop_drain(&self) -> (DrainStatus, EventId) {
        let drain = Arc::clone(&self.inner.drain);
        let status = self.with(|_, changed, _| {
            let (status, stopped) = drain.stop();
            if stopped {
                changed.event(Event::ServerDrainLifted);
            }
            status
        });
        let last = self.with(|state, _, _| state.log.last());
        (status, last)
    }

    /// Snapshot of the live authentication and usage-dimension [`KeyRing`].
    #[must_use]
    pub fn auth_ring(&self) -> Arc<KeyRing> {
        Arc::clone(
            &self
                .inner
                .key_ring
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Live `proxy.cliproxy_api` mode (`Off` or `Read`), updated on reload.
    #[must_use]
    pub fn cliproxy_api_mode(&self) -> CliProxyApiMode {
        self.with(|state, _, _| state.file.config().proxy().cliproxy_api())
    }

    /// Checks whether named client `client_key` has reached its configured
    /// `weekly_usd` spending cap.
    ///
    /// Returns `Some(refusal_message)` when the client is capped.
    #[must_use]
    pub fn check_weekly_limit(&self, client_key: &str) -> Option<String> {
        let ring = self.auth_ring();
        let limit_micro = ring.weekly_limit_micro(client_key)?;
        self.with(|state, _, now| {
            state
                .weekly_limiter
                .check_refusal(client_key, limit_micro, now)
        })
    }

    /// Records a `403` weekly-cap refusal in `usage_ledger` (`capped = 1`) and
    /// emits [`Event::RequestFinished`] unless hidden telemetry.
    #[allow(clippy::too_many_arguments)]
    pub fn record_capped_request(
        &self,
        provider: Provider,
        facts: &RequestFacts,
        class: PathClass,
        request_id: Option<Text>,
        method: Option<Text>,
        path: Option<Text>,
        client_key: String,
    ) {
        let flight_id = self.inner.next_flight_id.fetch_add(1, Ordering::Relaxed);
        self.with(|state, changed, now| {
            let hide = state.file.config().proxy().event_logging() == EventLogging::Hide;
            if class == PathClass::Telemetry && hide {
                return;
            }
            let model_str = facts
                .model()
                .map_or("(unknown)", |m| m.id().as_str())
                .to_owned();
            let client = match provider {
                Provider::Anthropic => "claude-code",
                Provider::Codex => "codex",
            };
            changed.save_usage(UsageSave {
                ts: now,
                request_id: request_id.as_ref().map(|t| t.as_str().to_owned()),
                session_id: facts.session().cloned(),
                account_id: None,
                provider,
                client: client.to_owned(),
                model: model_str,
                effort: facts.effort().map(|e| e.as_str().to_owned()),
                status: 403,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                tokens: 0,
                cost_micro: None,
                client_key: Some(client_key),
                capped: true,
            });
            changed.event(Event::RequestFinished {
                flight_id,
                provider,
                account: None,
                session: facts
                    .session()
                    .map(|s| crate::event::SharedStr::new(s.as_str())),
                model: facts
                    .model()
                    .map(|m| crate::event::SharedStr::new(m.id().as_str())),
                effort: facts
                    .effort()
                    .map(|e| crate::event::SharedStr::new(e.as_str())),
                method: method.map(|m| crate::event::SharedStr::new(m.as_str())),
                path: path.map(|p| crate::event::SharedStr::new(p.as_str())),
                pinned: false,
                status: 403,
                error_type: Some(crate::event::SharedStr::new("permission_error")),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                duration_ms: 0,
            });
        });
    }

    /// Records one established WebSocket connection (`101`) against named
    /// `client_key`.
    pub fn record_client_connection(&self, client_key: &str) {
        self.with(|state, _, now| {
            state.attribution.record_connection(client_key, now);
        });
    }

    /// Returns per-client-key usage, custom usage dimensions, and weekly USD
    /// limit status (`GET /v1/clients`).
    #[must_use]
    pub fn clients_usage(&self) -> (ClientsUsageView, EventId) {
        let ring = self.auth_ring();
        self.read_mut(|state, now| {
            let (clients, dimensions) = state.attribution.export_view(now);
            let limits = state.weekly_limiter.limits_view(ring.client_keys(), now);
            ClientsUsageView {
                clients,
                dimensions,
                limits,
            }
        })
    }

    /// Returns the current clock timestamp of this core.
    #[must_use]
    pub fn now(&self) -> Time {
        (self.inner.now)()
    }

    /// Records the actual bound local proxy address once `Proxy::bind`
    /// succeeds, so keep-warm targets the real port even when configured with
    /// port 0 and the self-proxy guard knows the real listener port.
    pub fn set_proxy_addr(&self, addr: SocketAddr) {
        *self
            .inner
            .proxy_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(addr);
        self.sync_egress_from_config(true);
    }

    pub(crate) fn proxy_addr(&self) -> Option<SocketAddr> {
        *self
            .inner
            .proxy_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `url` points at Tug's own proxy listener.
    #[must_use]
    pub fn is_self_proxy(&self, url: &RoutingUrl) -> bool {
        let listen = self
            .proxy_addr()
            .unwrap_or_else(|| self.inner.started.proxy().listen());
        is_self_proxy(url.host(), url.port(), listen)
    }

    /// Pre-save routing probe through `proxy` to `provider`'s upstream origin.
    pub async fn check_account_routing(
        &self,
        proxy: &RoutingUrl,
        provider: Provider,
        timeout: Option<Duration>,
    ) -> crate::net::RoutingCheck {
        let target = self.inner.net.origin_for(provider);
        self.inner.net.check_routing(proxy, target, timeout).await
    }

    /// Probes the unmasked routing proxy stored for existing account `id`
    /// without exposing its credentials to callers.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Domain`] wrapping [`tug_domain::Error::UnknownAccount`] when `id` is not
    /// in the pool, or [`Error::InvalidRouting`] when the account has no routing configured or
    /// its stored routing points at Tug's own proxy listener.
    pub async fn check_stored_account_routing(
        &self,
        id: AccountId,
        provider_override: Option<Provider>,
        timeout: Option<Duration>,
    ) -> Result<crate::net::RoutingCheck, Error> {
        let (routing, provider) = self.with(|state, _, _| {
            let Some(account) = state.pool.account(id) else {
                return Err(Error::Domain(tug_domain::Error::UnknownAccount(id)));
            };
            let routing = state
                .file
                .config()
                .account(account.name())
                .routing()
                .cloned();
            Ok((routing, provider_override.unwrap_or(account.provider())))
        })?;
        let Some(proxy) = routing else {
            return Err(Error::InvalidRouting(
                "account has no routing proxy configured".to_owned(),
            ));
        };
        if self.is_self_proxy(&proxy) {
            return Err(Error::InvalidRouting(format!(
                "routing URL {} points at Tug's own proxy listener and would loop",
                proxy.masked()
            )));
        }
        Ok(self.check_account_routing(&proxy, provider, timeout).await)
    }

    /// Queries the live `sx.org` account balance when configured.
    pub async fn sx_balance(&self) -> Option<crate::SxBalance> {
        self.inner
            .net
            .sx()
            .balance(&self.inner.net, &self.inner.cancel)
            .await
    }

    /// Rebuilds the live account-routing map and fleet upstream proxy snapshot
    /// from the config in force and syncs them into [`Connector`].
    pub(crate) fn sync_egress_from_config(&self, log_fleet: bool) {
        let listener = self
            .proxy_addr()
            .unwrap_or_else(|| self.inner.started.proxy().listen());
        let (account_routes, proxy_setting, no_proxy) = self.with(|state, _, _| {
            let cfg = state.file.config();
            let mut routes = HashMap::new();
            for account in state.pool.accounts() {
                if let Some(url) = cfg.account(account.name()).routing() {
                    if !is_self_proxy(url.host(), url.port(), listener) {
                        routes.insert(account.id(), url.clone());
                    } else {
                        tracing::warn!(
                            account = %account.id(),
                            routing = %url.masked(),
                            "ignoring account routing URL pointing at Tug's own listener"
                        );
                    }
                }
            }
            (
                routes,
                cfg.proxy().upstream_proxy().clone(),
                cfg.proxy().no_proxy().map(str::to_owned),
            )
        });
        let resolved = match resolve_upstream_proxy(
            &proxy_setting,
            no_proxy.as_deref(),
            Some(listener),
            |k| std::env::var(k).ok(),
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                tracing::warn!(error = %err, "ignoring invalid upstream proxy environment variable; going direct");
                ResolvedUpstreamProxy {
                    proxy: None,
                    source: UpstreamProxySource::None,
                    no_proxy,
                }
            }
        };
        log_fleet_egress(&resolved, log_fleet);
        self.inner.net.sync_egress(account_routes, resolved);
    }

    /// Stages `[sx]` config synchronously and spawns background port
    /// provisioning when enabled and unprovisioned.
    pub(crate) fn spawn_apply_sx_from_config(&self) {
        let sx_cfg = self.with(|state, _, _| state.file.config().sx().clone());
        let needs_provision = sx_cfg.api_key().is_some() && sx_cfg.effective_mode() != SxMode::Off;
        if !needs_provision {
            let _ = self.inner.net.sx().stage_config(&sx_cfg);
            return;
        }
        let core = self.clone();
        self.inner.tasks.spawn(async move {
            let cancel = core.inner.cancel.clone();
            core.inner
                .net
                .sx()
                .apply_config(&core.inner.net, &sx_cfg, &cancel)
                .await;
        });
    }

    /// The upstream connector, through which the proxy sends every pooled
    /// request. The core's own request loop never touches a socket.
    #[must_use]
    pub fn net(&self) -> &Connector {
        &self.inner.net
    }

    /// Watches whether any pooled request is currently in flight (`true` when
    /// `in_flight > 0`, `false` when idle). Notifies only on `0 -> 1` and
    /// `1 -> 0` transitions.
    #[must_use]
    pub fn busy(&self) -> watch::Receiver<bool> {
        self.inner.outlets.busy.subscribe()
    }

    /// Updates the store's reported counts of lost batched records.
    ///
    /// `dropped` counts records refused when the store's internal queue filled, and `failed`
    /// counts records lost when a batch write failed or the writer had stopped. The core tracks
    /// drops on its own outbound save channel separately. Each call replaces the previous counts,
    /// which are surfaced in [`Core::server`].
    pub fn store_losses(&self, dropped: u64, failed: u64) {
        self.inner.store_dropped.store(dropped, Ordering::Relaxed);
        self.inner.store_failed.store(failed, Ordering::Relaxed);
    }

    /// What to do with a telemetry batch, as the settings in force say.
    #[must_use]
    pub fn event_logging(&self) -> EventLogging {
        self.with(|state, _, _| state.file.config().proxy().event_logging())
    }

    /// The pooled wire header policy currently in force, read lock-free and
    /// kept live across config reloads.
    #[must_use]
    pub fn wire_policy(&self) -> WirePolicy {
        unpack_wire_policy(self.inner.wire_policy.load(Ordering::Acquire))
    }

    /// Whether `proxy.terminal_only` is currently enabled, read lock-free.
    #[must_use]
    pub fn terminal_only(&self) -> bool {
        self.inner.wire_policy.load(Ordering::Acquire) & TERMINAL_ONLY != 0
    }

    /// Whether the pool currently holds at least one Codex account, read
    /// lock-free so MITM `CONNECT` routing decides without taking the pool lock.
    #[must_use]
    pub fn has_codex_accounts(&self) -> bool {
        self.inner.wire_policy.load(Ordering::Acquire) & HAS_CODEX_ACCOUNTS != 0
    }

    /// Whether `proxy.pool_quota_headers` is currently enabled, read lock-free.
    #[must_use]
    pub fn pool_quota_headers(&self) -> bool {
        self.inner.wire_policy.load(Ordering::Acquire) & POOL_QUOTA_HEADERS != 0
    }

    /// Whether `pool.compact_before_switch` is currently enabled, read lock-free.
    #[must_use]
    pub fn compact_before_switch_enabled(&self) -> bool {
        self.inner.wire_policy.load(Ordering::Acquire) & COMPACT_BEFORE_SWITCH != 0
    }

    /// Whether `proxy.synthesize_quota_headers` is currently enabled, read lock-free.
    #[must_use]
    pub fn synthesize_quota_headers(&self) -> bool {
        self.inner.wire_policy.load(Ordering::Acquire) & SYNTHESIZE_QUOTA_HEADERS != 0
    }

    /// Fleet-wide `proxy.message_threads` setting in force.
    #[must_use]
    pub fn fleet_message_threads(&self) -> bool {
        self.with(|state, _, _| state.file.config().proxy().message_threads())
    }

    /// Returns `true` the first time a message-thread refusal is reported for
    /// `account` since the last reload.
    #[must_use]
    pub fn note_thread_refusal_logged(&self, account: AccountId) -> bool {
        self.with(|state, _, _| state.thread_refusal_logged.insert(account))
    }

    /// Global Anthropic custom upstream (`proxy.upstream`) in force at startup.
    #[must_use]
    pub fn global_anthropic_upstream(&self) -> Option<&tug_config::UpstreamUrl> {
        self.inner.started.proxy().upstream()
    }

    /// Lowercase hostname of `proxy.upstream` when configured at startup.
    #[must_use]
    pub fn global_anthropic_upstream_host(&self) -> Option<&str> {
        self.inner
            .started
            .proxy()
            .upstream()
            .map(tug_config::UpstreamUrl::host)
    }

    /// Optional base path prefix of `proxy.upstream` (`""` when unset or root).
    #[must_use]
    pub fn global_anthropic_base_path(&self) -> &str {
        self.inner
            .started
            .proxy()
            .upstream()
            .map_or("", tug_config::UpstreamUrl::base_path)
    }

    /// Whether `launch` has a launch rule naming an account of `host_provider`
    /// or an API-key account with its own custom `upstream`, so an unnamed-leaf
    /// `CONNECT` must refuse with `503` rather than tunneling outside the pool.
    #[must_use]
    pub fn launch_pin_wants_pool(
        &self,
        launch: crate::LaunchId,
        host_provider: Option<Provider>,
    ) -> bool {
        self.with(|state, _, _| {
            let Some(rule) = state.pool.rules().launch(launch) else {
                return false;
            };
            let matches_account = |id: AccountId| {
                state.pool.account(id).is_some_and(|acct| {
                    Some(acct.provider()) == host_provider
                        || (!acct.is_subscription() && acct.has_custom_upstream())
                })
            };
            if rule
                .accounts
                .as_ref()
                .is_some_and(|choice| choice.accounts().iter().copied().any(matches_account))
            {
                return true;
            }
            rule.reserve
                .as_ref()
                .is_some_and(|res| matches_account(res.account))
        })
    }

    /// Polls every due Admin API cost-report account immediately (used by tests
    /// and reload hooks).
    pub async fn poll_credit_now(&self) {
        crate::credit::poll_due_accounts(self).await;
    }

    /// Upstream response-headers timeout for `provider`: uses the operator's
    /// explicit `proxy.upstream_headers_timeout_ms` when set in the config
    /// file, otherwise the provider's own default (5 minutes for Codex) falling
    /// back to the connector's default (2 minutes).
    #[must_use]
    pub fn headers_timeout_for(&self, provider: Provider) -> Duration {
        let configured = self.inner.net.limits().headers_timeout;
        if self
            .inner
            .started
            .source("proxy.upstream_headers_timeout_ms")
            == ValueSource::File
        {
            return configured;
        }
        tug_providers::provider(provider)
            .headers_timeout()
            .unwrap_or(configured)
    }

    /// Upstream body-idle timeout for `provider`: uses the operator's explicit
    /// `proxy.upstream_body_timeout_ms` when set, otherwise allows Codex's
    /// 5-minute silence window on non-streaming replies.
    #[must_use]
    pub fn body_timeout_for(&self, provider: Provider, streams: bool) -> Duration {
        let configured = self.inner.net.limits().body_timeout;
        if streams
            || self.inner.started.source("proxy.upstream_body_timeout_ms") == ValueSource::File
        {
            return configured;
        }
        tug_providers::provider(provider)
            .headers_timeout()
            .unwrap_or(configured)
    }

    /// Records live in-band quota readings observed on a pooled Codex
    /// WebSocket frame without clearing sibling buckets, updating burn-rate
    /// learners and outside-spend tracking.
    pub fn note_codex_readings(
        &self,
        account: AccountId,
        readings: &tug_domain::Readings,
        model: Option<&tug_domain::Model>,
    ) {
        self.with(|state, changed, now| {
            let outcome = tug_domain::note_readings(&mut state.pool, account, readings, model, now);
            changed.absorb(outcome.changes);
            state.observe_weekly(changed, account, &outcome.observations, now);
        });
    }

    pub(crate) fn inner(&self) -> &Inner {
        &self.inner
    }

    /// Hands a job to the queue and waits for its answer. A caller that
    /// leaves does not undo the job: the queue finishes it.
    pub(crate) async fn queued<T>(
        &self,
        job: impl FnOnce(oneshot::Sender<Result<T, Error>>) -> Job,
    ) -> Result<T, Error> {
        let (answer, answered) = oneshot::channel();
        self.inner
            .queue
            .send(job(answer))
            .await
            .map_err(|_| Error::Stopping)?;
        answered.await.unwrap_or(Err(Error::Stopping))
    }

    /// Sends the save `make` builds with its acknowledgment, and waits until
    /// the store has answered it. A store that has stopped answers that the
    /// change is not saved.
    pub(crate) async fn save(&self, make: impl FnOnce(Ack) -> Save) -> Result<(), NotSaved> {
        let (done, answer) = oneshot::channel();
        let stopped = || NotSaved {
            reason: "the store has stopped".to_owned(),
        };
        if self.inner.outlets.saves.send(make(done)).await.is_err() {
            return Err(stopped());
        }
        answer.await.unwrap_or_else(|_| Err(stopped()))
    }

    /// Runs `work` on Tokio's blocking pool under the core's task tracker.
    ///
    /// Shutdown waits for tracked blocking tasks to finish. Returns `None` if the task could not
    /// complete (for example, during runtime shutdown).
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        self.inner.tasks.spawn_blocking(work).await.ok()
    }

    /// Calls [`Core::save`] with a timeout of `limit`.
    ///
    /// If the store does not reply before `limit`, returns [`NotSaved`], though the queued write
    /// may still commit later.
    pub(crate) async fn save_within(
        &self,
        limit: Duration,
        make: impl FnOnce(Ack) -> Save,
    ) -> Result<(), NotSaved> {
        tokio::time::timeout(limit, self.save(make))
            .await
            .unwrap_or_else(|_| {
                Err(NotSaved {
                    reason: format!("the store did not answer within {} s", limit.as_secs()),
                })
            })
    }

    /// Sends a gated interactive save with a 4-second timeout.
    ///
    /// If the timeout elapses before the store's writer starts the transaction, the gate is
    /// cancelled and the write is skipped. If the writer has already started, this awaits the
    /// bounded transaction to completion so memory and disk never diverge.
    pub(crate) async fn save_interactive(
        &self,
        make: impl FnOnce(Ack, SaveGate) -> Save,
    ) -> Result<(), NotSaved> {
        let (done, mut answer) = oneshot::channel();
        let gate = SaveGate::new();
        let stopped = || NotSaved {
            reason: "the store has stopped".to_owned(),
        };
        let timed_out = || NotSaved {
            reason: format!(
                "the store did not answer within {} s",
                INTERACTIVE_SAVE_TIMEOUT.as_secs()
            ),
        };
        let deadline = tokio::time::Instant::now() + INTERACTIVE_SAVE_TIMEOUT;
        let sent = tokio::time::timeout_at(
            deadline,
            self.inner.outlets.saves.send(make(done, gate.clone())),
        )
        .await;
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(stopped()),
            Err(_) => {
                let _ = gate.try_cancel();
                return Err(timed_out());
            }
        }
        match tokio::time::timeout_at(deadline, &mut answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(stopped()),
            Err(_) if gate.try_cancel() => Err(timed_out()),
            Err(_) => answer.await.unwrap_or_else(|_| Err(stopped())),
        }
    }

    /// A receiver of `provider`'s scoped pool change counter, which sees every
    /// raise for `scope` from now on.
    pub(crate) fn changes(&self, provider: Provider, scope: WakeScope) -> watch::Receiver<u64> {
        self.inner.outlets.pool_wakes[provider_index(provider)][scope.index()].subscribe()
    }

    /// Takes the lock, reads the time, runs `work`, and hands on what it
    /// changed while still holding the lock: each record to the store's
    /// channel, each event into the log and to the subscribers, and a raise
    /// of the change counter when a waiting request could now get further.
    /// Sending inside the lock keeps the records of one account in the order
    /// the pool changed. The log lines are written after the lock is let go.
    /// Nothing awaits inside it.
    pub(crate) fn with<T>(&self, work: impl FnOnce(&mut State, &mut Changed, Time) -> T) -> T {
        self.hold(None, work)
    }

    /// [`Core::with`] for a request that is about to wait on `seen`: its
    /// receiver is marked as having seen the counter after this hold's own
    /// raise, so a change the request made itself never wakes it, and every
    /// change after the lock is let go does. Every raise happens inside the
    /// lock, so none is missed.
    pub(crate) fn with_seen<T>(
        &self,
        seen: &mut watch::Receiver<u64>,
        work: impl FnOnce(&mut State, &mut Changed, Time) -> T,
    ) -> T {
        self.hold(Some(seen), work)
    }

    /// A read for the API: one hold of the lock that brings the pool up to
    /// now, hands on what that changed, and then reads `view` and the ID of
    /// the last event, so the ID covers every change the view reflects.
    pub(crate) fn read<T>(&self, view: impl FnOnce(&State, Time) -> T) -> (T, EventId) {
        self.read_mut(|state, now| view(state, now))
    }

    /// [`Core::read`] with mutable access to derived caches (such as the
    /// 60-second fleet forecast cache) while keeping the pool read-only.
    pub(crate) fn read_mut<T>(&self, view: impl FnOnce(&mut State, Time) -> T) -> (T, EventId) {
        let mut state = self.lock();
        let now = (self.inner.now)();
        let mut changed = Changed::default();
        changed.absorb(advance(&mut state.pool, now));
        changed.absorb(state.pool.sweep_fallback(now));
        let logged = self.inner.outlets.publish(
            &mut state,
            changed,
            now,
            &self.inner.wire_policy,
            &self.inner.key_ring,
            self.inner.started.proxy().trust_loopback(),
        );
        let read = (view(&mut state, now), state.log.last());
        drop(state);
        logged.iter().for_each(|stamped| event::log(stamped));
        read
    }

    /// Whether the lock is held now, by this thread or another.
    #[cfg(test)]
    pub(crate) fn lock_is_held(&self) -> bool {
        matches!(
            self.inner.state.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// The lock. No code panics while holding it, so a poisoned one means a
    /// bug the panic hook has logged, and the state is plain values.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn hold<T>(
        &self,
        seen: Option<&mut watch::Receiver<u64>>,
        work: impl FnOnce(&mut State, &mut Changed, Time) -> T,
    ) -> T {
        let mut state = self.lock();
        let now = (self.inner.now)();
        let mut changed = Changed::default();
        let value = work(&mut state, &mut changed, now);
        let logged = self.inner.outlets.publish(
            &mut state,
            changed,
            now,
            &self.inner.wire_policy,
            &self.inner.key_ring,
            self.inner.started.proxy().trust_loopback(),
        );
        if let Some(seen) = seen {
            seen.mark_unchanged();
        }
        drop(state);
        for stamped in &logged {
            if let Event::Pool(tug_domain::Event::Removed { account }) = stamped.event {
                self.inner.resets.forget(account);
            }
            event::log(stamped);
        }
        value
    }
}

/// Restores persisted burn-rate, outside-spend, quota-series, concurrency-cap,
/// and session-affinity state for live accounts at startup.
#[allow(clippy::too_many_arguments)]
fn restore_learners(
    pool: &mut Pool,
    burn_rates: Vec<(AccountId, String, BurnRateSlot)>,
    outside_spend: Vec<(AccountId, String, OutsideSpendSlot)>,
    quota_series: Vec<(AccountId, QuotaSample)>,
    conc_caps: Vec<(AccountId, f64)>,
    session_affinity: Option<AffinitySnapshot>,
    changed: &mut Changed,
    at: Time,
) -> (OutsideSpendTracker, QuotaSeries) {
    let live: std::collections::HashSet<AccountId> =
        pool.accounts().iter().map(Account::id).collect();
    for (account, bucket, slot) in burn_rates {
        if live.contains(&account) {
            pool.burn_rates_mut()
                .restore_slot(account, bucket, slot, at);
        }
    }
    for (account, cap) in conc_caps {
        if live.contains(&account) {
            pool.concurrency_mut().restore(account, cap);
        }
    }
    if pool.settings().persist_session_affinity() {
        if let Some(snapshot) = session_affinity {
            pool.restore_affinity(&snapshot, at);
        }
    } else if session_affinity.is_some() {
        changed.save_session_affinity(None);
    }
    let mut outside = OutsideSpendTracker::new();
    for (account, bucket, slot) in outside_spend {
        if live.contains(&account) {
            outside.restore_slot(account, bucket, slot, at);
        }
    }
    let mut series = QuotaSeries::from_rows(quota_series);
    let live_ids: Vec<AccountId> = pool.accounts().iter().map(Account::id).collect();
    series.prune(live_ids, at);
    (outside, series)
}

/// Returns the highest numeric ID among persisted accounts, launches, and saved rules.
fn highest_persisted_id(pool: &Pool, launches: &Launches) -> u64 {
    let accounts = pool
        .accounts()
        .iter()
        .map(|account| u64::from(account.id()));
    let launch_ids = launches.ids().map(u64::from);
    let rule_ids = pool
        .rules()
        .all()
        .filter_map(|rule| rule.id.as_str().strip_prefix("r-")?.parse::<u64>().ok());
    accounts
        .chain(launch_ids)
        .chain(rule_ids)
        .max()
        .unwrap_or(0)
}

/// Attaches restored credentials to matching accounts and marks accounts without credentials as
/// errored.
fn attach_logins(
    state: &mut State,
    logins: Vec<(AccountId, Credential)>,
    now: Time,
    changed: &mut Changed,
) {
    for (account, credential) in logins {
        if state.pool.account(account).is_none() {
            tracing::warn!(%account, "a credential on file has no account, and is not used");
            continue;
        }
        state.logins.insert(account, Login::new(credential));
    }
    let missing: Vec<AccountId> = state
        .pool
        .accounts()
        .iter()
        .map(Account::id)
        .filter(|account| !state.logins.contains_key(account))
        .collect();
    for account in missing {
        tracing::warn!(%account, "an account has no credential on file, and is in error");
        changed.absorb(login_lost(&mut state.pool, account, &no_credential(), now));
    }
}

impl Outlets {
    /// Hands on what one hold of the lock changed, inside the lock, and
    /// returns the events whose log line is due.
    fn publish(
        &self,
        state: &mut State,
        changed: Changed,
        now: Time,
        wire_policy: &AtomicU8,
        key_ring: &RwLock<Arc<KeyRing>>,
        trust_loopback: bool,
    ) -> Vec<Arc<Stamped>> {
        let Changed {
            batched,
            events,
            mut unblocked,
            slots,
        } = changed;
        for save in batched {
            self.try_save(state, save);
        }
        let mut logged = Vec::new();
        for event in events {
            wake_for_event(
                &event,
                state,
                &mut unblocked,
                wire_policy,
                key_ring,
                trust_loopback,
            );
            let (stamped, due) = state.log.push(now, event);
            if due {
                logged.push(Arc::clone(&stamped));
            }
            // No subscriber is no error.
            let _ = self.events.send(stamped);
        }
        for account in slots {
            if let Some(sender) = state.slot_wakes.get(&account) {
                bump(sender);
            }
        }
        self.wake_pools(unblocked);
        let busy = state.in_flight > 0;
        if *self.busy.borrow() != busy {
            let _ = self.busy.send_replace(busy);
        }
        logged
    }

    fn try_save(&self, state: &mut State, save: Save) {
        // A full channel drops the batched save: a decision never waits on a
        // disk. A closed one means the store has stopped.
        if self.saves.try_send(save).is_err() {
            state.dropped_records = state.dropped_records.saturating_add(1);
        }
    }

    fn wake_pools(&self, unblocked: Unblocked) {
        if unblocked.shared() {
            for wakes in &self.pool_wakes {
                bump(&wakes[WakeScope::Shared.index()]);
                bump(&wakes[WakeScope::Fable.index()]);
            }
        } else if unblocked.fable() {
            for wakes in &self.pool_wakes {
                bump(&wakes[WakeScope::Fable.index()]);
            }
        }
    }
}

fn bump(sender: &watch::Sender<u64>) {
    sender.send_modify(|count| *count = count.wrapping_add(1));
}

/// Applies event-driven wakes for core-level login/reload changes and terminal
/// account transitions (`Disabled`, `Removed`, `Errored`). Routine quota and
/// diversion events do NOT wake pool waiters unless the domain explicitly set
/// `changes.unblocked`.
fn wake_for_event(
    event: &Event,
    state: &mut State,
    unblocked: &mut Unblocked,
    wire_policy: &AtomicU8,
    key_ring: &RwLock<Arc<KeyRing>>,
    trust_loopback: bool,
) {
    use tug_domain::Event as Pool;
    match event {
        Event::Pool(Pool::Added { .. }) => {
            wire_policy.store(
                pack_proxy_flags(state.file.config().proxy(), &state.pool),
                Ordering::Release,
            );
            state.adaptive_cache = None;
        }
        Event::Pool(Pool::Removed { account }) => {
            wire_policy.store(
                pack_proxy_flags(state.file.config().proxy(), &state.pool),
                Ordering::Release,
            );
            state.recent_models.remove(account);
            state.outside_spend.forget(*account);
            state.probe.forget(*account);
            state.warmer.forget(*account);
            state.credits.forget(*account);
            state.credit_in_flight.remove(account);
            state.backend_quotas.remove(account);
            state.thread_refusal_logged.remove(account);
            state.fleet_cache = None;
            state.adaptive_cache = None;
            unblocked.mark_shared();
            if let Some(sender) = state.slot_wakes.remove(account) {
                bump(&sender);
            }
        }
        Event::Pool(Pool::Disabled { account } | Pool::Errored { account, .. }) => {
            state.adaptive_cache = None;
            unblocked.mark_shared();
            if let Some(sender) = state.slot_wakes.get(account) {
                bump(sender);
            }
        }
        Event::Reloaded => {
            wire_policy.store(
                pack_proxy_flags(state.file.config().proxy(), &state.pool),
                Ordering::Release,
            );
            let next_ring = Arc::new(KeyRing::from_proxy(
                state.file.config().proxy(),
                trust_loopback,
            ));
            *key_ring.write().unwrap_or_else(PoisonError::into_inner) = next_ring;
            state.adaptive_cache = None;
            unblocked.mark_shared();
            for sender in state.slot_wakes.values() {
                bump(sender);
            }
        }
        Event::LoginRenewed { .. }
        | Event::LoginReplaced { .. }
        | Event::ResetRedeemed { .. }
        | Event::Pool(
            Pool::Uncordoned { .. }
            | Pool::Released { .. }
            | Pool::RuleEnded { .. }
            | Pool::ReservationReleased { .. },
        ) => {
            unblocked.mark_shared();
        }
        Event::Pool(
            Pool::WindowReset { .. }
            | Pool::ReadingStale { .. }
            | Pool::VerdictStale { .. }
            | Pool::Resting { .. }
            | Pool::RestEnded { .. }
            | Pool::Paused { .. }
            | Pool::EntitlementDenied { .. }
            | Pool::EntitlementCleared { .. }
            | Pool::CredentialRejected { .. }
            | Pool::BillingRefused { .. }
            | Pool::CreditsHeld { .. }
            | Pool::CreditsHoldEnded { .. }
            | Pool::ModelDenied { .. }
            | Pool::ModelDenialCleared { .. }
            | Pool::ModelDenialsCleared { .. }
            | Pool::Moved { .. }
            | Pool::ChoiceReleased { .. }
            | Pool::Diverted { .. }
            | Pool::RecheckSent { .. }
            | Pool::RoutedWithoutAdvisor { .. }
            | Pool::NarrowingChanged { .. }
            | Pool::Recovered { .. }
            | Pool::Renamed { .. }
            | Pool::Enabled { .. }
            | Pool::PriorityChanged { .. }
            | Pool::Switched { .. }
            | Pool::Cordoned { .. }
            | Pool::RuleAdded { .. }
            | Pool::RuleUpdated { .. }
            | Pool::RestartNeeded { .. }
            | Pool::SubscriptionLost { .. }
            | Pool::SubscriptionRestored { .. }
            | Pool::SpendEnabled { .. }
            | Pool::SpendStarted { .. }
            | Pool::FamilyQuotaConfirmed { .. }
            | Pool::ExtraUsageEntered { .. }
            | Pool::ExtraUsageLeft { .. }
            | Pool::RoutingFailed { .. },
        )
        | Event::SessionSeen { .. }
        | Event::SessionTitled { .. }
        | Event::LaunchRegistered { .. }
        | Event::LaunchEnded { .. }
        | Event::UnknownLaunchToken
        | Event::RenewalHeld { .. }
        | Event::CredentialNotSaved { .. }
        | Event::LoginLapsing { .. }
        | Event::ReloadRefused
        | Event::RestartNeeded { .. }
        | Event::SignInStarted { .. }
        | Event::SignInEnded { .. }
        | Event::RequestStarted { .. }
        | Event::RequestFinished { .. }
        | Event::UsageRecorded { .. }
        | Event::ProbeFinished { .. }
        | Event::WarmupFinished { .. }
        | Event::ServerDraining { .. }
        | Event::ServerDrainLifted => {}
    }
}

fn log_fleet_egress(resolved: &ResolvedUpstreamProxy, log_fleet: bool) {
    if let UpstreamProxySource::SelfProxy { ignored, from } = &resolved.source {
        tracing::warn!(
            proxy = %ignored,
            source = %from,
            "ignoring upstream proxy pointing at Tug's own listener; going direct"
        );
        return;
    }
    if !log_fleet {
        return;
    }
    let Some(proxy) = &resolved.proxy else {
        return;
    };
    let source = match &resolved.source {
        UpstreamProxySource::Config => "config".to_owned(),
        UpstreamProxySource::Env(var) => format!("env:{var}"),
        UpstreamProxySource::Disabled
        | UpstreamProxySource::SelfProxy { .. }
        | UpstreamProxySource::None => return,
    };
    tracing::info!(
        proxy = %proxy.masked(),
        %source,
        no_proxy = ?resolved.no_proxy,
        "fleet outbound upstream proxy active"
    );
}

#[cfg(test)]
pub(crate) mod tests;
