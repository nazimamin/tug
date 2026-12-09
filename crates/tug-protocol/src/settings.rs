//! Active server settings, config file metadata, and atomic config patch edits
//! (`GET /v1/settings`, `PATCH /v1/settings`, `POST /v1/server/reload`, and
//! `GET /v1/sx/balance`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::Account;
use crate::advice::SessionAdviceSettings;
use crate::common::{ClientMode, Provider};
use crate::open::open_enum;
use crate::resets::CodexRedeemPolicy;
use crate::rules::{
    OnUnavailable, ReserveOthers, RuleAccountsSpec, RuleColor, RuleModelSpec, RuleWhenSpec,
};
use crate::text::{Secret, Text};
use crate::warmup::{WarmupSchedule, WarmupScheduleSpec};

/// Response body of `GET /v1/settings` and `POST /v1/server/reload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Settings {
    /// Config file status and restart-required keys.
    pub file: SettingsFile,
    /// Active `[pool]` settings.
    pub pool: PoolSettings,
    /// Active `[proxy]` settings (present from revision 7).
    #[serde(default)]
    pub proxy: Option<ProxySettings>,
    /// Active `[control]` settings (present from revision 10).
    #[serde(default)]
    pub control: Option<ControlSettings>,
    /// Active `[display]` settings (present from revision 7).
    #[serde(default)]
    pub display: Option<DisplaySettings>,
    /// Live `sx.org` residential proxy status (never carries API keys or proxy
    /// passwords, present from revision 12).
    #[serde(default)]
    pub sx: Option<SxStatus>,
    /// Per-key value provenance (`default` or `file`, present from revision 7).
    #[serde(default)]
    pub sources: BTreeMap<String, ValueSource>,
    /// ID of the last event reflected in this snapshot.
    pub last_event: Text,
}

/// On-disk `config.toml` status metadata.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SettingsFile {
    /// Path to `config.toml`.
    pub path: Text,
    /// Whether `config.toml` exists on disk. Defaults apply when `false`.
    pub exists: bool,
    /// Validation error explaining why the on-disk file is not active, if any.
    pub fault: Option<Text>,
    /// Config keys modified on disk that require a server restart to take
    /// effect (such as `pool.hold_seconds`).
    pub restart_needed: Vec<Text>,
}

/// Active `[pool]` configuration table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolSettings {
    /// Pool-wide switch thresholds.
    pub switch_threshold: Thresholds,
    /// Maximum seconds a request may wait for an available account. Takes
    /// effect on server restart.
    pub hold_seconds: u64,
    /// Whether an equal-priority account whose weekly window resets sooner
    /// takes traffic.
    pub prefer_soonest_weekly_reset: bool,
    /// Whether a 5-hour window reset may move the pool to an account whose
    /// weekly window ends sooner.
    pub switch_on_session_reset: bool,
    /// How advisor models filter eligible accounts.
    pub advisor_eligibility: AdvisorEligibility,
    /// Maximum requests held simultaneously waiting for an account. Takes
    /// effect on server restart.
    pub max_held: u32,
    /// Background zero-spend quota probe interval in seconds (`0` disables
    /// periodic probing).
    #[serde(default)]
    pub quota_probe_seconds: u32,
    /// Whether disabled accounts are included in background quota probes.
    #[serde(default)]
    pub probe_disabled_accounts: bool,
    /// Active `pool.compact_before_switch` settings.
    #[serde(default)]
    pub compact_before_switch: Option<CompactSettings>,
    /// Active session distribution mode (`off`, `even`, `adaptive`, or `load`).
    #[serde(default)]
    pub distribute_sessions: DistributionMode,
    /// Whether conversation affinity pins persist across restarts.
    #[serde(default)]
    pub persist_session_affinity: bool,
    /// Active adaptive distribution tuning parameters (applied at startup).
    #[serde(default)]
    pub adaptive_distribution: Option<AdaptiveSettings>,
    /// Active expiry-aware pressure routing settings.
    #[serde(default)]
    pub expiry_routing: Option<ExpiryRoutingSettings>,
    /// Periodic keep-warm interval in seconds (`0` when off or scheduled).
    #[serde(default)]
    pub warmup_seconds: u32,
    /// Configured keep-warm schedule (`pool.warmup_schedule`), if active.
    #[serde(default)]
    pub warmup_schedule: Option<WarmupSchedule>,
    /// Whether automatic dry-pool reset redemption is enabled.
    #[serde(default)]
    pub auto_redeem_resets: bool,
    /// Active Codex automatic reset redemption strategy policy.
    #[serde(default)]
    pub codex_redeem_policy: Option<CodexRedeemPolicy>,
    /// Active `pool.session_advice` settings.
    #[serde(default)]
    pub session_advice: Option<SessionAdviceSettings>,
}

/// Active `pool.compact_before_switch` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CompactSettings {
    /// Whether pre-switch compaction prompts are enabled.
    pub enabled: bool,
    /// Margin below switch threshold in `(0, 1)`.
    pub margin: f64,
    /// Minimum request body length in bytes required to trigger compaction.
    pub min_body_bytes: u64,
    /// Per-conversation cooldown in seconds.
    pub cooldown_seconds: u64,
}

open_enum! {
    /// Session distribution strategy (`pool.distribute_sessions`).
    pub enum DistributionMode {
        /// Route all unpinned sessions to the single current account.
        Off = "off",
        /// Spread new sessions evenly by active session count.
        Even = "even",
        /// Score candidates by headroom, burn rate, or expiry pressure and
        /// adaptive concurrency.
        Adaptive = "adaptive",
        /// Spread new sessions by 10-minute routed request count.
        Load = "load",
    }
    /// An unrecognized distribution mode sent by a newer server.
    Unknown
}

#[allow(clippy::derivable_impls)]
impl Default for DistributionMode {
    fn default() -> DistributionMode {
        DistributionMode::Off
    }
}

open_enum! {
    /// Candidate scoring strategy for adaptive session distribution
    /// (`pool.adaptive_distribution.scoring`).
    pub enum AdaptiveScoring {
        /// Headroom weighted by plan capacity, burn boost, taper, and load.
        Burndown = "burndown",
        /// Expiry placement pressure weighted by optional 5-hour headroom and
        /// load.
        Pressure = "pressure",
    }
    /// An unrecognized scoring strategy sent by a newer server.
    Unknown
}

/// Active `pool.adaptive_distribution` tuning parameters (applied at startup).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdaptiveSettings {
    /// Maximum age of a quota reading before burn-rate updates ignore it, in ms.
    pub max_sample_age_ms: u64,
    /// Reserve-sizing lookahead horizon, in ms.
    pub lookahead_ms: u64,
    /// Minimum interval between burn-rate anchor samples, in ms.
    pub burn_window_ms: u64,
    /// Exponential smoothing factor (alpha) for weekly burn rate.
    pub burn_alpha: f64,
    /// Minimum adaptive headroom reserve fraction.
    pub min_reserve: f64,
    /// Maximum adaptive headroom reserve fraction.
    pub max_reserve: f64,
    /// Cold-start fallback burn rate per millisecond.
    pub initial_burn_rate: f64,
    /// Initial adaptive (AIMD) concurrency cap before throttling feedback.
    pub initial_conc_cap: f64,
    /// Lower bound for the learned adaptive concurrency cap.
    pub min_conc_cap: f64,
    /// Upper bound for the learned adaptive concurrency cap.
    pub max_conc_cap: f64,
    /// Smoothing weight applied on throttle backoff.
    pub conc_backoff: f64,
    /// Target load multiplier on throttle backoff.
    pub conc_backoff_to: f64,
    /// Smoothing weight applied on clean-completion concurrency growth.
    pub conc_growth: f64,
    /// Maximum burn-down boost multiplier.
    pub max_burn_boost: f64,
    /// Active adaptive scoring strategy (`burndown` or `pressure`).
    pub scoring: AdaptiveScoring,
    /// Whether `pressure` scoring scales by a 5-hour headroom factor.
    pub pressure_five_hour: bool,
    /// Soft 5-hour headroom margin separating cold and warm candidates.
    pub five_hour_soft_margin: f64,
}

/// Active `pool.expiry_routing` pressure-routing settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ExpiryRoutingSettings {
    /// Whether expiry-aware pressure routing is enabled.
    pub enabled: bool,
    /// Pressure band tolerance ratio (values below `1.0` clamp to `1.0`).
    pub tolerance: f64,
    /// Whether live rollover preemption is enabled.
    pub preempt: bool,
    /// Hours before a weekly reset at which reclaim activates (`0` disables
    /// reclaim).
    pub reclaim_hours: f64,
    /// Whether reclaim may move sessions across distinct organizations.
    pub reclaim_across_organizations: bool,
}

open_enum! {
    /// Policy controlling how declared advisor models filter eligible accounts.
    pub enum AdvisorEligibility {
        /// Account must be eligible for both the request model and advisor model.
        Strict = "strict",
        /// Relax the advisor filter when enforcing it would exclude accounts
        /// that can serve the main request model.
        Prefer = "prefer",
    }
    /// An unrecognized advisor policy sent by a newer server.
    Unknown
}

open_enum! {
    /// How the proxy handles client telemetry event-logging traffic.
    pub enum EventLogging {
        /// Forward upstream quietly without displaying in the Activity pane.
        Hide = "hide",
        /// Short-circuit locally with an empty HTTP 200 response.
        Block = "block",
        /// Forward upstream and show in the Activity pane.
        Show = "show",
    }
    /// An unrecognized event-logging policy sent by a newer server.
    Unknown
}

open_enum! {
    /// Ordering applied to accounts within each provider pane in dashboards.
    pub enum AccountSort {
        /// Manual `display_order`, then pool order.
        Arranged = "arranged",
        /// Soonest 5-hour session window reset first.
        SessionReset = "session-reset",
        /// Soonest shared weekly window reset first.
        WeeklyReset = "weekly-reset",
        /// Soonest Sonnet weekly window reset first (falls back to shared weekly).
        SonnetReset = "sonnet-reset",
        /// Soonest Fable weekly window reset first (falls back to shared weekly).
        FableReset = "fable-reset",
    }
    /// An unrecognized sort order sent by a newer server.
    Unknown
}

open_enum! {
    /// Provenance indicating whether a setting comes from defaults or `config.toml`.
    pub enum ValueSource {
        /// Built-in default value.
        Default = "default",
        /// Explicitly configured in `config.toml`.
        File = "file",
    }
    /// An unrecognized provenance value sent by a newer server.
    Unknown
}

/// Active `[proxy.session_titles]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionTitleSettings {
    /// Whether reading session titles from client transcripts is enabled.
    pub enabled: bool,
    /// Maximum column width for session tags in the Activity pane (`6..=64`).
    pub width: u16,
    /// Optional explicit projects folder path override.
    pub projects_dir: Option<Text>,
}

open_enum! {
    /// Access scope granted to a named client key (`[[proxy.client_keys]]`).
    pub enum ClientKeyScope {
        /// Inference plus non-admin control actions (`switch`, `reload`,
        /// `probe`, and CLIProxyAPI).
        Full = "full",
        /// Inference plus read-only control routes and CLIProxyAPI.
        Read = "read",
        /// Inference proxy traffic only (HTTP 403 on control routes and
        /// CLIProxyAPI).
        Inference = "inference",
    }
    /// An unrecognized client key scope sent by a newer server.
    Unknown
}

open_enum! {
    /// Per-request file logging verbosity (`proxy.log_level`).
    pub enum LogLevel {
        /// Request file logging disabled.
        Off = "off",
        /// Log redacted request and response headers only.
        Headers = "headers",
        /// Log redacted headers plus size-capped request and response bodies.
        Body = "body",
    }
    /// An unrecognized log level sent by a newer server.
    Unknown
}

#[allow(clippy::derivable_impls)]
impl Default for LogLevel {
    fn default() -> LogLevel {
        LogLevel::Off
    }
}

open_enum! {
    /// CLIProxyAPI compatibility endpoint mode (`proxy.cliproxy_api`).
    pub enum CliProxyApiMode {
        /// Disabled (`/v0/management/*` returns HTTP 404).
        Off = "off",
        /// Read-only usage synthesis (`/v0/management/auth-files` and `api-call`).
        Read = "read",
    }
    /// An unrecognized CLIProxyAPI mode sent by a newer server.
    Unknown
}

#[allow(clippy::derivable_impls)]
impl Default for CliProxyApiMode {
    fn default() -> CliProxyApiMode {
        CliProxyApiMode::Off
    }
}

/// Non-secret summary of a configured `[[proxy.client_keys]]` entry.
///
/// The raw key material is never returned on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientKeySummary {
    /// Client key name.
    pub name: Text,
    /// Permission scope (`full`, `read`, or `inference`).
    pub scope: ClientKeyScope,
    /// Optional weekly USD spending limit.
    pub weekly_usd: Option<f64>,
}

/// Configured custom request-header usage dimension (`[[proxy.usage_dimensions]]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageDimensionView {
    /// Dimension display name.
    pub name: Text,
    /// Lowercased HTTP request header name.
    pub header: Text,
}

/// Active `[control]` settings for the opt-in TCP control API listener.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ControlSettings {
    /// Whether the TCP control listener is enabled.
    pub enabled: bool,
    /// Bind host address.
    pub host: Text,
    /// Bind port (`0` lets the OS choose an ephemeral port).
    pub port: u16,
}

/// Active `[proxy]` configuration table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ProxySettings {
    /// Listener bind host IP.
    pub host: Text,
    /// Listener bind port (`0` lets the OS choose an ephemeral port).
    pub port: u16,
    /// Default launch client mode (`mitm` or `base-url`).
    pub default_client_mode: ClientMode,
    /// Whether MITM leaves Codex desktop traffic tunnelled untouched.
    pub terminal_only: bool,
    /// Whether MITM advertises HTTP/1.1 only.
    pub http1_only: bool,
    /// Maximum buffered request body size in bytes (`0` for unlimited).
    pub max_body_bytes: u64,
    /// Telemetry event-logging policy (`hide`, `block`, or `show`).
    pub event_logging: EventLogging,
    /// Whether client `Cookie` headers are forwarded upstream.
    pub forward_cookies: bool,
    /// Whether overage headers are stripped from upstream replies.
    pub strip_overage_headers: bool,
    /// Whether client organization headers are stripped.
    pub strip_org_header: bool,
    /// Whether unpinned `< 400` replies rewrite unified rate-limit headers to
    /// reflect pool-wide headroom.
    #[serde(default)]
    pub pool_quota_headers: bool,
    /// Default upstream response-headers timeout in milliseconds.
    pub upstream_headers_timeout_ms: u64,
    /// Default upstream body timeout in milliseconds.
    pub upstream_body_timeout_ms: u64,
    /// Maximum concurrent upstream connections.
    pub upstream_max_sockets: u32,
    /// Maximum queued upstream requests (`0` disables queueing).
    pub upstream_max_queue: u32,
    /// Maximum time a request waits in the upstream queue, in milliseconds.
    pub upstream_queue_timeout_ms: u64,
    /// Session-title reader settings.
    pub session_titles: SessionTitleSettings,
    /// Graceful signal drain timeout in seconds, or `None` when disabled.
    #[serde(default)]
    pub drain_timeout_seconds: Option<f64>,
    /// Whether an operator `proxy.api_key` is configured (the key itself is
    /// never returned).
    #[serde(default)]
    pub api_key_configured: bool,
    /// Whether loopback requests without forwarding headers bypass proxy key auth.
    #[serde(default)]
    pub trust_loopback: bool,
    /// Configured named client keys (names, scopes, and weekly caps only).
    #[serde(default)]
    pub client_keys: Vec<ClientKeySummary>,
    /// Configured custom header usage dimensions.
    #[serde(default)]
    pub usage_dimensions: Vec<UsageDimensionView>,
    /// Configured per-request log directory, if set.
    #[serde(default)]
    pub log_dir: Option<Text>,
    /// Per-request log detail level (`off`, `headers`, or `body`).
    #[serde(default)]
    pub log_level: LogLevel,
    /// Per-direction byte cap for logged bodies (`0` means unlimited).
    #[serde(default)]
    pub log_max_body_bytes: u64,
    /// Retention window in hours for `.log` files (`0` keeps files forever).
    #[serde(default)]
    pub log_retention_hours: u64,
    /// CLIProxyAPI compatibility mode (`off` or `read`).
    #[serde(default)]
    pub cliproxy_api: CliProxyApiMode,
    /// Masked configured `proxy.upstream_proxy` URL, or `None` when unset or
    /// disabled.
    #[serde(default)]
    pub upstream_proxy: Option<Text>,
    /// Whether `proxy.upstream_proxy = false` explicitly disables environment
    /// variable fallback.
    #[serde(default)]
    pub upstream_proxy_disabled: bool,
    /// Configured `proxy.no_proxy` bypass list, if set in `config.toml`.
    #[serde(default)]
    pub no_proxy: Option<Text>,
    /// Effective resolved fleet upstream proxy (combining config, environment,
    /// and self-proxy guard).
    #[serde(default)]
    pub active_upstream_proxy: Option<UpstreamProxyStatus>,
    /// Global custom Anthropic upstream base URL (`proxy.upstream`), if set.
    #[serde(default)]
    pub upstream: Option<Text>,
    /// Fleet-wide opt-in allowing Anthropic message-thread continuations on
    /// `proxy.upstream` (`proxy.message_threads`).
    #[serde(default)]
    pub message_threads: bool,
    /// Whether `< 400` replies from probed third-party backends synthesize
    /// unified rate-limit headers (`proxy.synthesize_quota_headers`).
    #[serde(default)]
    pub synthesize_quota_headers: bool,
}

/// Effective resolved fleet upstream proxy status returned by `GET /v1/server`
/// and `GET /v1/settings`.
///
/// Proxy passwords are always masked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpstreamProxyStatus {
    /// Active masked HTTP proxy URL, or `None` for direct egress.
    pub proxy: Option<Text>,
    /// Resolution source (`config`, `disabled`, `env:<VAR>`, `self_proxy`, or
    /// `none`).
    pub source: Text,
    /// Active `no_proxy` bypass list from config or `NO_PROXY`/`no_proxy`.
    pub no_proxy: Option<Text>,
}

open_enum! {
    /// `sx.org` residential proxy routing mode (`sx.mode`).
    pub enum SxMode {
        /// Disabled (no port provisioning or tunneling).
        Off = "off",
        /// Route unrouted pooled requests via `sx.org` on non-quota HTTP 429
        /// retries.
        On429 = "429",
        /// Route every unrouted pooled request via `sx.org`.
        Always = "always",
    }
    /// An unrecognized `sx.org` mode sent by a newer server.
    Unknown
}

#[allow(clippy::derivable_impls)]
impl Default for SxMode {
    fn default() -> SxMode {
        SxMode::Off
    }
}

/// Live `sx.org` residential proxy status returned by `GET /v1/server` and
/// `GET /v1/settings`.
///
/// Never carries the API key or proxy credentials.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SxStatus {
    /// Whether an `sx.org` API key is configured.
    pub configured: bool,
    /// Effective routing mode (`off`, `429`, or `always`).
    pub mode: SxMode,
    /// Whether a residential proxy port is currently provisioned and ready.
    pub provisioned: bool,
    /// Masked `host:port` of the provisioned proxy, when ready.
    pub proxy: Option<Text>,
    /// Safe message from the last provisioning failure, if any (never carries
    /// the API key).
    #[serde(default)]
    pub last_error: Option<Text>,
}

/// Account balance and traffic readout returned by `GET /v1/sx/balance`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SxBalance {
    /// Available `sx.org` account balance in USD, when reported.
    pub balance: Option<f64>,
    /// Available residential traffic in GB, when reported.
    pub traffic_gb: Option<f64>,
}

/// Active `[display]` configuration table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DisplaySettings {
    /// Whether quota bars display `pct · reset` when terminal width permits.
    pub quota_bar_percent: bool,
    /// Whether a single-window account stretches its quota bar across both columns.
    pub quota_bar_stretch: bool,
    /// Account sort order inside each provider pane.
    pub account_sort: AccountSort,
}

/// Request body of `PATCH /v1/settings` applying one to eight config edits in
/// a single atomic write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SettingsPatch {
    /// Ordered list of edits applied to `config.toml`.
    pub edits: Vec<SettingsEdit>,
}

/// Single configuration edit inside [`SettingsPatch`], tagged by `edit`.
///
/// Example:
/// `{"edit":"priority","account":1795858200001,"place":"at","priority":3}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "edit", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SettingsEdit {
    /// Sets one scalar threshold for every bucket, replacing any per-bucket
    /// threshold table.
    SwitchThreshold {
        /// Utilization ratio in `(0.0, 1.0]`.
        ratio: f64,
    },
    /// Sets one entry in the per-bucket switch threshold table.
    SwitchThresholdEntry {
        /// Threshold bucket key.
        key: ThresholdKey,
        /// Utilization ratio in `(0.0, 1.0]`.
        ratio: f64,
    },
    /// Removes one bucket entry from the threshold table. The server rejects
    /// dropping `default`.
    SwitchThresholdDrop {
        /// Threshold bucket key to remove.
        key: ThresholdKey,
    },
    /// Updates an account's routing priority.
    Priority {
        /// Account ID.
        account: u64,
        /// Target priority placement, flattened alongside `account`.
        #[serde(flatten)]
        place: Place,
    },
    /// Adds or replaces a named standing `[[rules]]` entry in `config.toml`.
    UpsertStandingRule {
        /// Standing rule name.
        name: String,
        /// Optional provider and model filter.
        #[serde(default)]
        when: RuleWhenSpec,
        /// Optional account choice (`prefer` or `only`).
        #[serde(default)]
        accounts: Option<RuleAccountsSpec>,
        /// Optional model hold (`only`) or block (`never`).
        #[serde(default)]
        model: Option<RuleModelSpec>,
        /// Optional weekly bucket override (`unified7d`, `unified7d_fable`, or
        /// `unified7d_sonnet`).
        #[serde(default)]
        bucket: Option<ThresholdKey>,
        /// Optional unavailable policy.
        #[serde(default)]
        on_unavailable: Option<OnUnavailable>,
        /// Optional provider tag when `when.provider` is omitted.
        #[serde(default)]
        provider: Option<Provider>,
        /// Optional TUI marker color for this standing route.
        #[serde(default)]
        color: Option<RuleColor>,
    },
    /// Removes a named standing `[[rules]]` entry from `config.toml`.
    RemoveStandingRule {
        /// Standing rule name.
        name: String,
    },
    /// Sets or replaces the reservation on `[profiles.<profile>]` in
    /// `config.toml`.
    UpsertProfileReservation {
        /// Profile name.
        profile: String,
        /// Account ID to reserve.
        account: u64,
        /// Reserved model patterns. An empty list reserves the whole account.
        #[serde(default)]
        models: Vec<String>,
        /// Exclusive (`never`) or `overflow`.
        others: ReserveOthers,
        /// Whether the reservation is permanent.
        #[serde(default)]
        permanent: bool,
    },
    /// Removes the reservation from `[profiles.<profile>]` in `config.toml`.
    /// When `models` is non-empty, removes only if the reservation covers those
    /// models.
    RemoveProfileReservation {
        /// Profile name.
        profile: String,
        /// Optional model patterns narrowing removal. An empty list clears any
        /// reservation on the profile.
        #[serde(default)]
        models: Vec<String>,
    },
    /// Sets `pool.prefer_soonest_weekly_reset`.
    PreferSoonestWeeklyReset {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `pool.switch_on_session_reset`.
    SwitchOnSessionReset {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `pool.advisor_eligibility`.
    AdvisorEligibility {
        /// New advisor eligibility mode (`strict` or `prefer`).
        mode: AdvisorEligibility,
    },
    /// Sets `pool.distribute_sessions`.
    DistributeSessions {
        /// New distribution mode (`off`, `even`, `adaptive`, or `load`).
        mode: DistributionMode,
    },
    /// Sets `pool.persist_session_affinity`.
    PersistSessionAffinity {
        /// Whether session affinity pins persist across restarts.
        enabled: bool,
    },
    /// Sets `pool.quota_probe_seconds` (`0` disables periodic probing, or
    /// `30..=604_800`).
    QuotaProbeSeconds {
        /// Probe interval in seconds (`0` disables periodic probing).
        seconds: u32,
    },
    /// Sets `pool.probe_disabled_accounts`.
    ProbeDisabledAccounts {
        /// Whether disabled accounts are probed.
        enabled: bool,
    },
    /// Sets `pool.warmup_seconds` (`0` disables keep-warm, or `60..=604_800`)
    /// and clears `pool.warmup_schedule`.
    WarmupSeconds {
        /// Periodic interval in seconds (`0` disables keep-warm).
        seconds: u32,
    },
    /// Sets or clears `pool.warmup_schedule`. Passing `Some` clears
    /// `pool.warmup_seconds`.
    WarmupSchedule {
        /// New reset or rolling schedule, or `None` to clear.
        #[serde(default)]
        schedule: Option<WarmupScheduleSpec>,
    },
    /// Sets `pool.auto_redeem_resets`.
    AutoRedeemResets {
        /// Whether automatic dry-pool reset redemption is enabled.
        enabled: bool,
    },
    /// Sets `pool.session_advice`.
    SessionAdvice {
        /// Whether session move advice is enabled.
        enabled: bool,
        /// Maximum context tokens eligible for move advice.
        max_context_tokens: u64,
        /// Cooldown duration in minutes after a pin or decline.
        cooldown_minutes: u32,
        /// When `true`, the Claude Code Stop hook blocks once on `out_of_band`.
        ask: bool,
    },
    /// Sets `accounts.<name>.auto_redeem_reset`.
    AccountAutoRedeemReset {
        /// Account ID.
        account: u64,
        /// Whether automatic dry-pool reset redemption may spend on this account.
        enabled: bool,
    },
    /// Sets `proxy.default_client_mode`.
    ClientMode {
        /// New default client mode (`mitm` or `base-url`).
        mode: ClientMode,
    },
    /// Sets `proxy.terminal_only`.
    TerminalOnly {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `proxy.event_logging`.
    EventLogging {
        /// New event-logging policy (`hide`, `block`, or `show`).
        mode: EventLogging,
    },
    /// Sets `proxy.session_titles.enabled`.
    SessionTitlesEnabled {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `proxy.session_titles.width` (`6..=64`).
    SessionTitlesWidth {
        /// New session tag column width.
        width: u16,
    },
    /// Sets `display.quota_bar_percent`.
    QuotaBarPercent {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `display.quota_bar_stretch`.
    QuotaBarStretch {
        /// New flag value.
        enabled: bool,
    },
    /// Sets `display.account_sort`.
    AccountSort {
        /// New account sort mode.
        sort: AccountSort,
    },
    /// Sets or clears `accounts.<name>.display_order`.
    DisplayOrder {
        /// Account ID.
        account: u64,
        /// Explicit display order, or `None` to clear the key.
        #[serde(default)]
        order: Option<i32>,
    },
    /// Sets or clears `accounts.<name>.ends_at`.
    EndsAt {
        /// Account ID.
        account: u64,
        /// Raw ISO 8601 date/date-time or epoch milliseconds string, or `None`
        /// to clear the key.
        #[serde(default)]
        ends_at: Option<String>,
    },
    /// Sets or clears `accounts.<name>.allowed_models`. An empty list clears
    /// the key so the account may serve every model.
    AllowedModels {
        /// Account ID.
        account: u64,
        /// Model glob patterns this account may serve (empty clears the key).
        #[serde(default)]
        models: Vec<String>,
    },
    /// Sets or clears `accounts.<name>.routing`.
    AccountRouting {
        /// Account ID.
        account: u64,
        /// Proxy URL, or `None` / clear keyword (`none`, `off`, or `-`) to clear.
        #[serde(default)]
        routing: Option<Secret>,
    },
    /// Sets, disables, or clears `proxy.upstream_proxy`.
    UpstreamProxy {
        /// HTTP proxy URL when enabling. Passing `None` clears the setting, or
        /// disables environment fallback when `disabled` is `true`.
        #[serde(default)]
        proxy: Option<Secret>,
        /// When `true`, writes `proxy.upstream_proxy = false` to disable
        /// environment proxy fallback.
        #[serde(default)]
        disabled: bool,
    },
    /// Sets or clears `proxy.no_proxy`.
    NoProxy {
        /// Comma-separated host bypass list, or `None` / empty string to clear.
        #[serde(default)]
        no_proxy: Option<String>,
    },
    /// Sets `sx.mode` (`off`, `429`, or `always`).
    SxMode {
        /// New `sx.org` routing mode.
        mode: SxMode,
    },
    /// Sets `sx.api_key` (write-only, never returned by the API).
    SxApiKey {
        /// New `sx.org` API key.
        api_key: Secret,
    },
    /// Removes `sx.api_key`.
    ClearSxApiKey,
}

open_enum! {
    /// Entry key inside a [`Thresholds`] table matching the key names in
    /// `config.toml`.
    pub enum ThresholdKey {
        /// Default threshold applied to any bucket not listed explicitly.
        Default = "default",
        /// Shared 5-hour session bucket.
        Unified5h = "unified5h",
        /// Shared 7-day weekly bucket.
        Unified7d = "unified7d",
        /// Sonnet weekly bucket.
        Unified7dSonnet = "unified7d_sonnet",
        /// Fable weekly bucket.
        Unified7dFable = "unified7d_fable",
        /// API-key per-minute token bucket.
        Tokens = "tokens",
        /// API-key per-minute request bucket.
        Requests = "requests",
    }
    /// An unrecognized bucket key sent by a newer server. Rejected if
    /// submitted in a settings edit.
    Unknown
}

/// Switch threshold map keying utilization ratios in `(0.0, 1.0]` by
/// [`ThresholdKey`].
///
/// Serializes as a JSON object such as `{"default":0.98,"unified7d":0.95}`.
/// Each ratio is the utilization share at which the pool rotates off an
/// account. Any unlisted bucket inherits `default`. Unrecognized keys from
/// newer servers deserialize under [`ThresholdKey::Unknown`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Thresholds(BTreeMap<ThresholdKey, f64>);

impl Thresholds {
    /// Returns the threshold ratio for `key`, if present.
    #[must_use]
    pub fn get(&self, key: ThresholdKey) -> Option<f64> {
        self.0.get(&key).copied()
    }

    /// Iterates over entries in canonical [`ThresholdKey`] order (`default`
    /// first, followed by bucket keys).
    pub fn iter(&self) -> impl Iterator<Item = (ThresholdKey, f64)> + '_ {
        self.0.iter().map(|(key, ratio)| (*key, *ratio))
    }

    /// Returns `true` if the table contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(ThresholdKey, f64)> for Thresholds {
    fn from_iter<I: IntoIterator<Item = (ThresholdKey, f64)>>(entries: I) -> Thresholds {
        Thresholds(entries.into_iter().collect())
    }
}

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for Thresholds {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{AdditionalProperties, ObjectBuilder, Type};
        let ratio = ObjectBuilder::new()
            .schema_type(Type::Number)
            .format(Some(utoipa::openapi::SchemaFormat::KnownFormat(
                utoipa::openapi::KnownFormat::Double,
            )))
            .description(Some("Utilization ratio in (0.0, 1.0]."));
        ObjectBuilder::new()
            .schema_type(Type::Object)
            .description(Some(
                "Switch threshold table mapping `ThresholdKey` entries to utilization ratios, \
                 such as `{\"default\":0.98,\"unified7d\":0.95}`. Any unlisted bucket falls back \
                 to `default`. The pool table always contains `default`, while an account table \
                 contains only per-account overrides. Newer servers may add additional keys.",
            ))
            .additional_properties(Some(AdditionalProperties::RefOr(ratio.into())))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for Thresholds {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Thresholds")
    }
}

/// Target priority placement for [`SettingsEdit::Priority`], tagged by `place`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "place", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Place {
    /// Explicit numeric priority (lower numbers are preferred).
    At {
        /// Target priority number.
        priority: i32,
    },
    /// One below the lowest existing priority so this account is preferred
    /// ahead of all others.
    First,
    /// One above the highest existing priority so all other accounts are
    /// preferred ahead of this one.
    Last,
}

/// Response body of `PATCH /v1/settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SettingsChanged {
    /// Active settings after applying all edits.
    pub settings: Settings,
    /// Per-bucket threshold entries removed by a scalar `switch_threshold` edit.
    pub dropped: Vec<ThresholdKey>,
    /// Updated account views for each account modified by a `priority` edit.
    pub accounts: Vec<Account>,
}
