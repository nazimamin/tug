//! The settings as types: what the reader builds from the file, with every
//! value checked.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use http::Uri;
use tug_domain::{
    AccountCaps, AccountName, AccountSettings, AccountThresholds, AdaptiveScoring,
    AdvisorEligibility, DistributionMode, MaxSpend, ModelPattern, Settings, Time,
};

use crate::error::Error;
use crate::keys::DEFAULT_QUOTA_PROBE_SECONDS;
use crate::read;
use crate::routing::{RoutingUrl, SxMode, UpstreamProxySetting};
use crate::rules::{
    DEFAULT_DECISION_RETENTION_DAYS, DEFAULT_USAGE_RETENTION_DAYS, ProfileConfig,
    StandingRuleConfig,
};
use crate::upstream::{CreditConfig, UpstreamUrl};
use crate::warmup::{WarmupSchedule, WarmupScheduleMode};

/// The port Tug listens on by default.
const PORT: u16 = 3457;
/// The largest request body by default, 64 MiB.
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
/// The longest wait for an upstream reply's head, and the longest silence
/// inside its body.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(120);
/// How many connections may be open to one upstream origin. The compiler
/// evaluates the `match`, and 256 is not zero.
const MAX_SOCKETS: NonZeroU32 = match NonZeroU32::new(256) {
    Some(sockets) => sockets,
    None => NonZeroU32::MAX,
};
/// How many requests may wait for one of them.
const MAX_QUEUE: u32 = 64;
/// How long a request may wait in that queue.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
/// Default priority for an account whose table omits `priority` (lower is preferred).
pub(crate) const PRIORITY: i32 = 0;
/// Default maximum number of concurrently held requests.
///
/// Each held request buffers its body in memory, so the queue size is bounded.
/// The compiler evaluates the `match` at compile time, and 256 is non-zero.
pub(crate) const MAX_HELD: NonZeroU32 = match NonZeroU32::new(256) {
    Some(held) => held,
    None => NonZeroU32::MAX,
};

/// Default port for the optional TCP control listener (`[control]`).
pub const CONTROL_PORT: u16 = 3458;
/// Default per-direction request log body cap in bytes (256 KiB).
pub const DEFAULT_LOG_MAX_BODY_BYTES: u64 = 262_144;
/// Default request log retention in hours.
pub const DEFAULT_LOG_RETENTION_HOURS: u64 = 72;
/// Maximum allowed `proxy.drain_timeout_seconds` (24 hours).
pub const MAX_DRAIN_TIMEOUT_SECONDS: f64 = 86_400.0;
/// Minimum allowed `proxy.client_keys[].weekly_usd` ($0.01).
pub const MIN_WEEKLY_USD: f64 = 0.01;
/// Maximum allowed `proxy.client_keys[].weekly_usd` (safe integer microdollars).
pub const MAX_WEEKLY_USD: f64 = 9_000_000_000.0;

/// Redacting wrapper for configured proxy/client access keys so `Debug` never
/// reveals a key string.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ConfigSecret(String);

impl ConfigSecret {
    /// Wraps a non-empty key string.
    #[must_use]
    pub fn new(raw: impl Into<String>) -> ConfigSecret {
        ConfigSecret(raw.into())
    }

    /// Raw key string, used only to compute SHA-256 digests on load/reload.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ConfigSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Access scope granted to a named entry in `[[proxy.client_keys]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClientKeyScope {
    /// Proxy inference, read control API, CLIProxyAPI, and operational actions
    /// (`switch`, `reload`, `probe`), but refused on admin mutations (default).
    #[default]
    Full,
    /// Proxy inference, read-only control API, and CLIProxyAPI. Refused on all
    /// mutating routes.
    Read,
    /// Proxy inference forwarding only. Refused on all `/v1/*` and
    /// `/v0/management/*` routes.
    Inference,
}

impl ClientKeyScope {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ClientKeyScope::Full => "full",
            ClientKeyScope::Read => "read",
            ClientKeyScope::Inference => "inference",
        }
    }
}

/// One named client key entry from `[[proxy.client_keys]]`.
#[derive(Debug, Clone)]
pub struct ClientKeyConfig {
    pub(crate) name: String,
    pub(crate) key: ConfigSecret,
    pub(crate) scope: ClientKeyScope,
    pub(crate) weekly_usd: Option<f64>,
}

impl PartialEq for ClientKeyConfig {
    fn eq(&self, other: &ClientKeyConfig) -> bool {
        self.name == other.name
            && self.key == other.key
            && self.scope == other.scope
            && self.weekly_usd.map(f64::to_bits) == other.weekly_usd.map(f64::to_bits)
    }
}

impl Eq for ClientKeyConfig {}

impl ClientKeyConfig {
    /// Client display name used for usage attribution and limit tracking.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Configured client secret (redacted in `Debug`).
    #[must_use]
    pub fn key(&self) -> &ConfigSecret {
        &self.key
    }

    /// Scope granted to this key (`full`, `read`, or `inference`).
    #[must_use]
    pub fn scope(&self) -> ClientKeyScope {
        self.scope
    }

    /// Optional weekly USD spending limit (`>= 0.01`, resets Monday 00:00 UTC).
    #[must_use]
    pub fn weekly_usd(&self) -> Option<f64> {
        self.weekly_usd
    }

    /// Optional weekly USD spending limit in integer microdollars (`1e-6` USD).
    #[must_use]
    pub fn weekly_usd_micro(&self) -> Option<u64> {
        let usd = self.weekly_usd?;
        let micro = (usd * 1_000_000.0).round();
        if !micro.is_finite() || micro < 10_000.0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(micro as u64)
    }
}

/// One custom usage attribution dimension from `[[proxy.usage_dimensions]]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsageDimensionConfig {
    pub(crate) name: String,
    pub(crate) header: String,
}

impl UsageDimensionConfig {
    /// Dimension name (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Lowercased HTTP header name to read and strip before forwarding upstream.
    #[must_use]
    pub fn header(&self) -> &str {
        &self.header
    }
}

/// Detail level for opt-in per-request file logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LogLevel {
    /// Disable writing files even when `proxy.log_dir` is configured.
    Off,
    /// Write request/response metadata and redacted headers only.
    Headers,
    /// Write metadata, redacted headers, and capped request/response bodies (default).
    #[default]
    Body,
}

impl LogLevel {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Off => "off",
            LogLevel::Headers => "headers",
            LogLevel::Body => "body",
        }
    }
}

/// Mode for the CLIProxyAPI-compatible usage API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CliProxyApiMode {
    /// Off (default): `/v0/management/*` returns `404`.
    #[default]
    Off,
    /// Read-only synthesis of observed quota on `GET /v0/management/auth-files`
    /// and `POST /v0/management/api-call`.
    Read,
}

impl CliProxyApiMode {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CliProxyApiMode::Off => "off",
            CliProxyApiMode::Read => "read",
        }
    }
}

/// The `[control]` table: optional TCP listener for `/v1/*`, the static web
/// dashboard, and `/v0/management/*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ControlConfig {
    pub(crate) enabled: bool,
    pub(crate) listen: SocketAddr,
}

impl ControlConfig {
    /// Whether the TCP control listener is enabled (default `false`).
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Address the TCP control listener binds when enabled.
    ///
    /// Defaults to `127.0.0.1:3458`. Port `0` lets the OS choose an ephemeral
    /// port.
    #[must_use]
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }
}

impl Default for ControlConfig {
    fn default() -> ControlConfig {
        ControlConfig {
            enabled: false,
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), CONTROL_PORT),
        }
    }
}

/// The words the file uses for each [`ClientKeyScope`].
pub(crate) const CLIENT_KEY_SCOPE_WORDS: [(&str, ClientKeyScope); 3] = [
    ("full", ClientKeyScope::Full),
    ("read", ClientKeyScope::Read),
    ("inference", ClientKeyScope::Inference),
];
/// The words the file uses for each [`LogLevel`].
pub(crate) const LOG_LEVEL_WORDS: [(&str, LogLevel); 3] = [
    ("off", LogLevel::Off),
    ("headers", LogLevel::Headers),
    ("body", LogLevel::Body),
];
/// The words the file uses for each [`CliProxyApiMode`].
pub(crate) const CLIPROXY_API_WORDS: [(&str, CliProxyApiMode); 2] = [
    ("off", CliProxyApiMode::Off),
    ("read", CliProxyApiMode::Read),
];

/// Default width in columns for session title tags in the TUI activity pane.
pub const DEFAULT_SESSION_TITLES_WIDTH: u16 = 18;
/// Minimum allowed `proxy.session_titles.width`.
pub const MIN_SESSION_TITLES_WIDTH: u16 = 6;
/// Maximum allowed `proxy.session_titles.width`.
pub const MAX_SESSION_TITLES_WIDTH: u16 = 64;

/// What `tug claude` and `tug env` do when the command names no mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClientMode {
    /// Every request of the client goes through the proxy, which answers
    /// for the provider's hosts with its own certificate.
    #[default]
    Mitm,
    /// Only the client's base address points at the proxy.
    BaseUrl,
}

impl ClientMode {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ClientMode::Mitm => "mitm",
            ClientMode::BaseUrl => "base-url",
        }
    }
}

/// What the proxy does with Claude Code's telemetry batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EventLogging {
    /// Forward them, and leave them out of activity and usage.
    #[default]
    Hide,
    /// Answer them locally and forward nothing.
    Block,
    /// Forward them and show them like any request.
    Show,
}

impl EventLogging {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EventLogging::Hide => "hide",
            EventLogging::Block => "block",
            EventLogging::Show => "show",
        }
    }
}

/// How the terminal dashboard sorts accounts within each provider pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AccountSort {
    /// User-arranged order (`accounts.<name>.display_order`, then store order).
    #[default]
    Arranged,
    /// Soonest 5-hour session reset first.
    SessionReset,
    /// Soonest shared weekly reset first.
    WeeklyReset,
    /// Soonest Sonnet weekly reset first (falls back to shared weekly).
    SonnetReset,
    /// Soonest Fable weekly reset first (falls back to shared weekly).
    FableReset,
}

impl AccountSort {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AccountSort::Arranged => "arranged",
            AccountSort::SessionReset => "session-reset",
            AccountSort::WeeklyReset => "weekly-reset",
            AccountSort::SonnetReset => "sonnet-reset",
            AccountSort::FableReset => "fable-reset",
        }
    }
}

/// Whether an effective setting came from `config.toml` or its built-in default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueSource {
    /// Built-in default (not present in `config.toml`).
    Default,
    /// Explicitly written in `config.toml`.
    File,
}

/// The `[display]` table: terminal dashboard presentation preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayConfig {
    pub(crate) quota_bar_percent: bool,
    pub(crate) quota_bar_stretch: bool,
    pub(crate) account_sort: AccountSort,
}

impl DisplayConfig {
    /// `display.quota_bar_percent`: show numeric percentage beside reset text
    /// on quota bars when width allows (default `false`).
    #[must_use]
    pub fn quota_bar_percent(&self) -> bool {
        self.quota_bar_percent
    }

    /// `display.quota_bar_stretch`: stretch a single-window quota bar across
    /// both bar columns (default `true`).
    #[must_use]
    pub fn quota_bar_stretch(&self) -> bool {
        self.quota_bar_stretch
    }

    /// `display.account_sort`: how accounts sort inside each provider pane
    /// (default `arranged`).
    #[must_use]
    pub fn account_sort(&self) -> AccountSort {
        self.account_sort
    }
}

impl Default for DisplayConfig {
    fn default() -> DisplayConfig {
        DisplayConfig {
            quota_bar_percent: false,
            quota_bar_stretch: true,
            account_sort: AccountSort::Arranged,
        }
    }
}

/// The `[sx]` table: optional `sx.org` residential proxy integration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SxConfig {
    pub(crate) api_key: Option<ConfigSecret>,
    pub(crate) mode: Option<SxMode>,
}

impl SxConfig {
    /// Configured `sx.org` API key (redacted in `Debug`).
    #[must_use]
    pub fn api_key(&self) -> Option<&ConfigSecret> {
        self.api_key.as_ref()
    }

    /// Explicitly configured `sx.mode`, when present in the file.
    #[must_use]
    pub fn configured_mode(&self) -> Option<SxMode> {
        self.mode
    }

    /// Effective `sx.org` mode: `"off"` when no API key is configured, else the
    /// configured mode or `"always"` when omitted.
    #[must_use]
    pub fn effective_mode(&self) -> SxMode {
        if self.api_key.is_none() {
            return SxMode::Off;
        }
        self.mode.unwrap_or(SxMode::Always)
    }
}

/// The words the file uses for each [`SxMode`].
pub(crate) const SX_MODE_WORDS: [(&str, SxMode); 3] = [
    ("off", SxMode::Off),
    ("429", SxMode::On429),
    ("always", SxMode::Always),
];

/// The words the file uses for each [`AdvisorEligibility`].
pub(crate) const ADVISOR_WORDS: [(&str, AdvisorEligibility); 2] = [
    ("strict", AdvisorEligibility::Strict),
    ("prefer", AdvisorEligibility::Prefer),
];
/// The words the file uses for each [`DistributionMode`].
pub(crate) const DISTRIBUTE_WORDS: [(&str, DistributionMode); 4] = [
    ("off", DistributionMode::Off),
    ("even", DistributionMode::Even),
    ("adaptive", DistributionMode::Adaptive),
    ("load", DistributionMode::Load),
];
/// The words the file uses for each [`AdaptiveScoring`].
pub(crate) const ADAPTIVE_SCORING_WORDS: [(&str, AdaptiveScoring); 2] = [
    ("burndown", AdaptiveScoring::Burndown),
    ("pressure", AdaptiveScoring::Pressure),
];
/// The words the file uses for each [`WarmupScheduleMode`].
pub(crate) const WARMUP_SCHEDULE_MODE_WORDS: [(&str, WarmupScheduleMode); 2] = [
    ("reset", WarmupScheduleMode::Reset),
    ("rolling", WarmupScheduleMode::Rolling),
];
/// The words the file uses for each [`ClientMode`].
pub(crate) const CLIENT_MODE_WORDS: [(&str, ClientMode); 2] = [
    ("mitm", ClientMode::Mitm),
    ("base-url", ClientMode::BaseUrl),
];
/// The words the file uses for each [`EventLogging`].
pub(crate) const EVENT_LOGGING_WORDS: [(&str, EventLogging); 3] = [
    ("hide", EventLogging::Hide),
    ("block", EventLogging::Block),
    ("show", EventLogging::Show),
];
/// The words the file uses for each [`AccountSort`].
pub(crate) const ACCOUNT_SORT_WORDS: [(&str, AccountSort); 5] = [
    ("arranged", AccountSort::Arranged),
    ("session-reset", AccountSort::SessionReset),
    ("weekly-reset", AccountSort::WeeklyReset),
    ("sonnet-reset", AccountSort::SonnetReset),
    ("fable-reset", AccountSort::FableReset),
];

/// The whole file, checked. A key the file does not name has its default,
/// which is [`Config::default`].
///
/// Read it from text with [`str::parse`], or from a file with
/// [`ConfigFile::read`](crate::ConfigFile::read).
#[derive(Debug, Clone)]
pub struct Config {
    pub(crate) pool: Settings,
    pub(crate) max_held: NonZeroU32,
    pub(crate) decision_retention_days: u32,
    pub(crate) usage_retention_days: u32,
    pub(crate) quota_probe_seconds: u32,
    pub(crate) probe_disabled_accounts: bool,
    pub(crate) warmup_seconds: u32,
    pub(crate) warmup_schedule: Option<WarmupSchedule>,
    pub(crate) proxy: ProxyConfig,
    pub(crate) sx: SxConfig,
    pub(crate) control: ControlConfig,
    pub(crate) display: DisplayConfig,
    pub(crate) accounts: Vec<AccountConfig>,
    pub(crate) profiles: Vec<ProfileConfig>,
    pub(crate) rules: Vec<StandingRuleConfig>,
    pub(crate) testing: Option<TestConfig>,
    pub(crate) explicit: BTreeSet<String>,
}

/// Semantic equality ignores [`Config::explicit_keys`], so writing a key with
/// its built-in default compares equal to omitting it.
impl PartialEq for Config {
    fn eq(&self, other: &Config) -> bool {
        self.pool == other.pool
            && self.max_held == other.max_held
            && self.decision_retention_days == other.decision_retention_days
            && self.usage_retention_days == other.usage_retention_days
            && self.quota_probe_seconds == other.quota_probe_seconds
            && self.probe_disabled_accounts == other.probe_disabled_accounts
            && self.warmup_seconds == other.warmup_seconds
            && self.warmup_schedule == other.warmup_schedule
            && self.proxy == other.proxy
            && self.sx == other.sx
            && self.control == other.control
            && self.display == other.display
            && self.accounts == other.accounts
            && self.profiles == other.profiles
            && self.rules == other.rules
            && self.testing == other.testing
    }
}

impl Eq for Config {}

impl Config {
    /// The `[pool]` table, as the domain's settings. A threshold table with
    /// no `default` has the domain's own, 0.98.
    #[must_use]
    pub fn pool(&self) -> &Settings {
        &self.pool
    }

    /// `pool.max_held`: how many requests may be held at once, waiting for
    /// an account. One more is refused with a 503 and `Retry-After`. It is
    /// 256 unless the file sets it, and it takes effect at a restart.
    #[must_use]
    pub fn max_held(&self) -> NonZeroU32 {
        self.max_held
    }

    /// `pool.decision_retention_days`: days of `decisions` rows retained in
    /// `state.db` (default 14).
    #[must_use]
    pub fn decision_retention_days(&self) -> u32 {
        self.decision_retention_days
    }

    /// `pool.usage_retention_days`: days of `usage_ledger` rows retained in
    /// `state.db` (default 90).
    #[must_use]
    pub fn usage_retention_days(&self) -> u32 {
        self.usage_retention_days
    }

    /// `pool.quota_probe_seconds`: periodic zero-spend quota probe interval in
    /// seconds (`0` = off, or `30..=604800`, default `300`).
    #[must_use]
    pub fn quota_probe_seconds(&self) -> u32 {
        self.quota_probe_seconds
    }

    /// `pool.probe_disabled_accounts`: whether the quota probe also polls
    /// disabled accounts (default `false`).
    #[must_use]
    pub fn probe_disabled_accounts(&self) -> bool {
        self.probe_disabled_accounts
    }

    /// `pool.warmup_seconds`: interval keep-warm cadence in seconds (`0` = off,
    /// or `60..=604800`, default `0`).
    #[must_use]
    pub fn warmup_seconds(&self) -> u32 {
        self.warmup_seconds
    }

    /// `pool.warmup_schedule`: daily `reset` or 5-hour `rolling` keep-warm
    /// schedule, if configured.
    #[must_use]
    pub fn warmup_schedule(&self) -> Option<&WarmupSchedule> {
        self.warmup_schedule.as_ref()
    }

    /// The `[proxy]` table.
    #[must_use]
    pub fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }

    /// The `[sx]` table (`sx.org` residential proxy settings).
    #[must_use]
    pub fn sx(&self) -> &SxConfig {
        &self.sx
    }

    /// The `[control]` table (optional TCP control listener).
    #[must_use]
    pub fn control(&self) -> &ControlConfig {
        &self.control
    }

    /// The `[display]` table.
    #[must_use]
    pub fn display(&self) -> &DisplayConfig {
        &self.display
    }

    /// Whether `key` (canonical dotted path such as `"pool.switch_threshold"`)
    /// was explicitly written in `config.toml` or took its built-in default.
    #[must_use]
    pub fn source(&self, key: &str) -> ValueSource {
        if self.explicit.contains(key) {
            ValueSource::File
        } else {
            ValueSource::Default
        }
    }

    /// Canonical key paths explicitly present in the parsed file.
    #[must_use]
    pub fn explicit_keys(&self) -> &BTreeSet<String> {
        &self.explicit
    }

    /// Each `[accounts.<name>]` table, in the file's order.
    #[must_use]
    pub fn accounts(&self) -> &[AccountConfig] {
        &self.accounts
    }

    /// The settings of the account `name`: its table, or the defaults when
    /// the file has none for it.
    #[must_use]
    pub fn account(&self, name: &AccountName) -> AccountConfig {
        self.accounts
            .iter()
            .find(|account| account.name == *name)
            .cloned()
            .unwrap_or_else(|| AccountConfig {
                name: name.clone(),
                priority: PRIORITY,
                display_order: None,
                thresholds: AccountThresholds::Inherit,
                models: Vec::new(),
                allowed_models: Vec::new(),
                ends_at: None,
                max_usage: AccountCaps::None,
                max_spend: None,
                allow_extra_usage: false,
                prefer_extra_usage: false,
                auto_redeem_reset: true,
                routing: None,
                upstream: None,
                model_map: BTreeMap::new(),
                strip_request_fields: Vec::new(),
                message_threads: false,
                credit: None,
                import_from: None,
            })
    }

    /// Each `[profiles.<name>]` table, in the file's order.
    #[must_use]
    pub fn profiles(&self) -> &[ProfileConfig] {
        &self.profiles
    }

    /// Look up one `[profiles.<name>]` table by name.
    #[must_use]
    pub fn profile(&self, name: &tug_domain::ProfileName) -> Option<&ProfileConfig> {
        self.profiles.iter().find(|p| p.name == *name)
    }

    /// Each `[[rules]]` standing rule entry, in the file's order.
    #[must_use]
    pub fn rules(&self) -> &[StandingRuleConfig] {
        &self.rules
    }

    /// Returns startup deprecation notices for legacy configuration keys.
    ///
    /// Currently reports deprecated `accounts.<name>.models` entries and
    /// suggests the equivalent `[[rules]]` replacement.
    #[must_use]
    pub fn deprecations(&self) -> Vec<String> {
        let mut notices = Vec::new();
        for account in &self.accounts {
            if account.models.is_empty() {
                continue;
            }
            let patterns: Vec<String> = account
                .models
                .iter()
                .map(|m| crate::keys::quoted(m.as_str()))
                .collect();
            let quoted_name = crate::keys::quoted(account.name.as_str());
            notices.push(format!(
                "deprecated `accounts.{quoted_name}.models`: replace with `[[rules]]` setting \
                 `when = {{ models = [{}] }}` and `accounts = {{ only = [{quoted_name}] }}`",
                patterns.join(", "),
            ));
        }
        notices
    }

    /// The settings for tests, present only when the file sets
    /// `testing = true`.
    #[must_use]
    pub fn testing(&self) -> Option<&TestConfig> {
        self.testing.as_ref()
    }
}

/// Every setting at its default, which is what an empty file holds.
impl Default for Config {
    fn default() -> Config {
        Config {
            pool: Settings::default(),
            max_held: MAX_HELD,
            decision_retention_days: DEFAULT_DECISION_RETENTION_DAYS,
            usage_retention_days: DEFAULT_USAGE_RETENTION_DAYS,
            quota_probe_seconds: DEFAULT_QUOTA_PROBE_SECONDS,
            probe_disabled_accounts: false,
            warmup_seconds: 0,
            warmup_schedule: None,
            proxy: ProxyConfig::default(),
            sx: SxConfig::default(),
            control: ControlConfig::default(),
            display: DisplayConfig::default(),
            accounts: Vec::new(),
            profiles: Vec::new(),
            rules: Vec::new(),
            testing: None,
            explicit: BTreeSet::new(),
        }
    }
}

/// Checks the whole text and reads it.
impl FromStr for Config {
    type Err = Error;

    /// # Errors
    ///
    /// [`Error::Syntax`] when `text` is not TOML. Otherwise the first fault
    /// the check meets: [`Error::UnknownKey`], [`Error::Invalid`],
    /// [`Error::Refused`], [`Error::SpacedName`] or [`Error::TestingOff`].
    fn from_str(text: &str) -> Result<Config, Error> {
        read::checked(text)
    }
}

/// The `[proxy]` table: the listener, the client mode, remote auth, request
/// logging, and the limits on the request path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub(crate) listen: SocketAddr,
    pub(crate) client_mode: ClientMode,
    pub(crate) terminal_only: bool,
    pub(crate) http1_only: bool,
    pub(crate) max_body_bytes: Option<NonZeroU64>,
    pub(crate) event_logging: EventLogging,
    pub(crate) forward_cookies: bool,
    pub(crate) strip_overage_headers: bool,
    pub(crate) strip_org_header: bool,
    pub(crate) pool_quota_headers: bool,
    pub(crate) headers_timeout: Duration,
    pub(crate) body_timeout: Duration,
    pub(crate) max_sockets: NonZeroU32,
    pub(crate) max_queue: u32,
    pub(crate) queue_timeout: Duration,
    pub(crate) session_titles: bool,
    pub(crate) session_titles_width: u16,
    pub(crate) session_titles_projects_dir: Option<PathBuf>,
    pub(crate) drain_timeout: Option<Duration>,
    pub(crate) api_key: Option<ConfigSecret>,
    pub(crate) trust_loopback: bool,
    pub(crate) client_keys: Vec<ClientKeyConfig>,
    pub(crate) usage_dimensions: Vec<UsageDimensionConfig>,
    pub(crate) log_dir: Option<PathBuf>,
    pub(crate) log_level: LogLevel,
    pub(crate) log_max_body_bytes: u64,
    pub(crate) log_retention_hours: u64,
    pub(crate) cliproxy_api: CliProxyApiMode,
    pub(crate) upstream_proxy: UpstreamProxySetting,
    pub(crate) no_proxy: Option<String>,
    pub(crate) upstream: Option<UpstreamUrl>,
    pub(crate) message_threads: bool,
    pub(crate) synthesize_quota_headers: bool,
}

impl ProxyConfig {
    /// Address the proxy listens on (`proxy.host` and `proxy.port`).
    ///
    /// Defaults to `127.0.0.1:3457`. Port `0` lets the system choose an
    /// ephemeral port.
    #[must_use]
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    /// What `tug claude` and `tug env` do when the command names no mode.
    #[must_use]
    pub fn client_mode(&self) -> ClientMode {
        self.client_mode
    }

    /// `proxy.terminal_only`: when `true`, never MITM-intercept the Codex host
    /// even when Codex accounts exist, so desktop apps pass through untouched.
    #[must_use]
    pub fn terminal_only(&self) -> bool {
        self.terminal_only
    }

    /// Whether the intercepted connection offers HTTP/1.1 alone.
    #[must_use]
    pub fn http1_only(&self) -> bool {
        self.http1_only
    }

    /// The largest request body the proxy takes, or `None` for no limit.
    #[must_use]
    pub fn max_body_bytes(&self) -> Option<NonZeroU64> {
        self.max_body_bytes
    }

    /// What the proxy does with Claude Code's telemetry batches.
    #[must_use]
    pub fn event_logging(&self) -> EventLogging {
        self.event_logging
    }

    /// Whether pooled requests forward `cookie` and pooled replies forward
    /// `set-cookie`. Off by default so cookies issued for one account never
    /// cross to another.
    #[must_use]
    pub fn forward_cookies(&self) -> bool {
        self.forward_cookies
    }

    /// Whether pooled replies strip the provider's overage and upgrade-path
    /// rate-limit headers from the client-bound copy. On by default.
    #[must_use]
    pub fn strip_overage_headers(&self) -> bool {
        self.strip_overage_headers
    }

    /// Whether pooled replies strip the provider's organization identifier
    /// header from the client-bound copy. On by default.
    #[must_use]
    pub fn strip_org_header(&self) -> bool {
        self.strip_org_header
    }

    /// Whether unpinned `< 400` replies rewrite the unified rate-limit headers
    /// to reflect the pool's lowest remaining utilization when another account
    /// is available. Off by default.
    #[must_use]
    pub fn pool_quota_headers(&self) -> bool {
        self.pool_quota_headers
    }

    /// The longest wait for an upstream reply's head.
    #[must_use]
    pub fn headers_timeout(&self) -> Duration {
        self.headers_timeout
    }

    /// The longest silence inside an upstream reply's body.
    #[must_use]
    pub fn body_timeout(&self) -> Duration {
        self.body_timeout
    }

    /// How many connections may be open to one upstream origin.
    #[must_use]
    pub fn max_sockets(&self) -> NonZeroU32 {
        self.max_sockets
    }

    /// Maximum requests queued for an upstream connection.
    ///
    /// `0` disables queueing and refuses immediately when every connection is
    /// busy.
    #[must_use]
    pub fn max_queue(&self) -> u32 {
        self.max_queue
    }

    /// How long a request may wait for an upstream connection.
    #[must_use]
    pub fn queue_timeout(&self) -> Duration {
        self.queue_timeout
    }

    /// Whether the core reads each session's title from its transcript.
    #[must_use]
    pub fn session_titles_enabled(&self) -> bool {
        self.session_titles
    }

    /// Column width of session title tags in the TUI activity pane (6..=64,
    /// default 18).
    #[must_use]
    pub fn session_titles_width(&self) -> u16 {
        self.session_titles_width
    }

    /// Claude Code's projects folder for session titles, or `None` to use
    /// `~/.claude/projects`.
    #[must_use]
    pub fn session_titles_projects_dir(&self) -> Option<&Path> {
        self.session_titles_projects_dir.as_deref()
    }

    /// `proxy.drain_timeout_seconds`: how long `SIGTERM` / `SIGINT` / `SIGHUP`
    /// waits for in-flight requests to finish while returning `503` to new
    /// requests (`None` = disabled, default).
    #[must_use]
    pub fn drain_timeout(&self) -> Option<Duration> {
        self.drain_timeout
    }

    /// `proxy.api_key`: optional operator access key for remote proxy and TCP
    /// control clients.
    #[must_use]
    pub fn api_key(&self) -> Option<&ConfigSecret> {
        self.api_key.as_ref()
    }

    /// `proxy.trust_loopback`: whether unforwarded loopback requests bypass key
    /// authentication (default `true`).
    #[must_use]
    pub fn trust_loopback(&self) -> bool {
        self.trust_loopback
    }

    /// `[[proxy.client_keys]]`: named scoped client keys with optional weekly
    /// USD spend caps.
    #[must_use]
    pub fn client_keys(&self) -> &[ClientKeyConfig] {
        &self.client_keys
    }

    /// `[[proxy.usage_dimensions]]`: custom request headers tracked for usage
    /// attribution and stripped before forwarding upstream.
    #[must_use]
    pub fn usage_dimensions(&self) -> &[UsageDimensionConfig] {
        &self.usage_dimensions
    }

    /// `proxy.log_dir`: optional folder for per-request `.log` files (off by
    /// default).
    #[must_use]
    pub fn log_dir(&self) -> Option<&Path> {
        self.log_dir.as_deref()
    }

    /// `proxy.log_level`: detail written to per-request log files (`off`,
    /// `headers`, or `body`, default `body`).
    #[must_use]
    pub fn log_level(&self) -> LogLevel {
        self.log_level
    }

    /// `proxy.log_max_body_bytes`: per-direction body cap in bytes (`0` =
    /// unlimited, default `262144`).
    #[must_use]
    pub fn log_max_body_bytes(&self) -> u64 {
        self.log_max_body_bytes
    }

    /// `proxy.log_retention_hours`: hours before expired `.log` files are
    /// removed (`0` = keep forever, default `72`).
    #[must_use]
    pub fn log_retention_hours(&self) -> u64 {
        self.log_retention_hours
    }

    /// `proxy.cliproxy_api`: CLIProxyAPI-compatible read-only usage API mode
    /// (`off` or `read`, default `off`).
    #[must_use]
    pub fn cliproxy_api(&self) -> CliProxyApiMode {
        self.cliproxy_api
    }

    /// `proxy.upstream_proxy`: fleet HTTP `CONNECT` proxy, `Disabled` (`false`),
    /// or `InheritEnv` (default).
    #[must_use]
    pub fn upstream_proxy(&self) -> &UpstreamProxySetting {
        &self.upstream_proxy
    }

    /// `proxy.no_proxy`: comma-separated hostname suffixes that bypass the
    /// fleet upstream proxy.
    #[must_use]
    pub fn no_proxy(&self) -> Option<&str> {
        self.no_proxy.as_deref()
    }

    /// `proxy.upstream`: optional global custom Anthropic upstream base URL.
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamUrl> {
        self.upstream.as_ref()
    }

    /// Whether a custom global `proxy.upstream` preserves Anthropic
    /// message-thread state (`proxy.message_threads`, default `false`).
    #[must_use]
    pub fn message_threads(&self) -> bool {
        self.message_threads
    }

    /// Whether `< 400` responses from probed third-party backends synthesize
    /// unified rate-limit headers when absent (`proxy.synthesize_quota_headers`,
    /// default `false`).
    #[must_use]
    pub fn synthesize_quota_headers(&self) -> bool {
        self.synthesize_quota_headers
    }
}

/// Default proxy settings (loopback port 3457, MITM mode, privacy headers
/// stripped, and session titles enabled).
impl Default for ProxyConfig {
    fn default() -> ProxyConfig {
        ProxyConfig {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), PORT),
            client_mode: ClientMode::Mitm,
            terminal_only: false,
            http1_only: false,
            max_body_bytes: NonZeroU64::new(MAX_BODY_BYTES),
            event_logging: EventLogging::Hide,
            forward_cookies: false,
            strip_overage_headers: true,
            strip_org_header: true,
            pool_quota_headers: false,
            headers_timeout: UPSTREAM_TIMEOUT,
            body_timeout: UPSTREAM_TIMEOUT,
            max_sockets: MAX_SOCKETS,
            max_queue: MAX_QUEUE,
            queue_timeout: QUEUE_TIMEOUT,
            session_titles: true,
            session_titles_width: DEFAULT_SESSION_TITLES_WIDTH,
            session_titles_projects_dir: None,
            drain_timeout: None,
            api_key: None,
            trust_loopback: true,
            client_keys: Vec::new(),
            usage_dimensions: Vec::new(),
            log_dir: None,
            log_level: LogLevel::Body,
            log_max_body_bytes: DEFAULT_LOG_MAX_BODY_BYTES,
            log_retention_hours: DEFAULT_LOG_RETENTION_HOURS,
            cliproxy_api: CliProxyApiMode::Off,
            upstream_proxy: UpstreamProxySetting::InheritEnv,
            no_proxy: None,
            upstream: None,
            message_threads: false,
            synthesize_quota_headers: false,
        }
    }
}

/// One `[accounts.<name>]` table, as the domain's priority, optional display
/// order, thresholds, end time, usage/spend caps, extra-usage flags, and
/// optional deprecated `models` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountConfig {
    pub(crate) name: AccountName,
    pub(crate) priority: i32,
    pub(crate) display_order: Option<i32>,
    pub(crate) thresholds: AccountThresholds,
    pub(crate) models: Vec<ModelPattern>,
    pub(crate) allowed_models: Vec<ModelPattern>,
    pub(crate) ends_at: Option<Time>,
    pub(crate) max_usage: AccountCaps,
    pub(crate) max_spend: Option<MaxSpend>,
    pub(crate) allow_extra_usage: bool,
    pub(crate) prefer_extra_usage: bool,
    pub(crate) auto_redeem_reset: bool,
    pub(crate) routing: Option<RoutingUrl>,
    pub(crate) upstream: Option<UpstreamUrl>,
    pub(crate) model_map: BTreeMap<String, String>,
    pub(crate) strip_request_fields: Vec<String>,
    pub(crate) message_threads: bool,
    pub(crate) credit: Option<CreditConfig>,
    pub(crate) import_from: Option<String>,
}

impl AccountConfig {
    /// The account's name, the table's key.
    #[must_use]
    pub fn name(&self) -> &AccountName {
        &self.name
    }

    /// Its priority: lower is preferred, and 0 when the table sets none.
    #[must_use]
    pub fn priority(&self) -> i32 {
        self.priority
    }

    /// Optional TUI display order (`accounts.<name>.display_order`).
    ///
    /// Lower values appear first in `arranged` sort order. Accounts without an
    /// explicit order follow in store order.
    #[must_use]
    pub fn display_order(&self) -> Option<i32> {
        self.display_order
    }

    /// Its own thresholds, which come before the pool's.
    #[must_use]
    pub fn thresholds(&self) -> AccountThresholds {
        self.thresholds
    }

    /// Deprecated `accounts.<name>.models` patterns, synthesized as a standing
    /// rule when present.
    #[must_use]
    pub fn models(&self) -> &[ModelPattern] {
        &self.models
    }

    /// Per-account model allowlist (`accounts.<name>.allowed_models`).
    ///
    /// An empty slice allows every model. A non-empty slice restricts this
    /// account to matching models.
    #[must_use]
    pub fn allowed_models(&self) -> &[ModelPattern] {
        &self.allowed_models
    }

    /// Operator-supplied end time (`accounts.<name>.ends_at`, ranking only).
    #[must_use]
    pub fn ends_at(&self) -> Option<Time> {
        self.ends_at
    }

    /// Hard per-bucket usage caps (`accounts.<name>.max_usage`).
    #[must_use]
    pub fn max_usage(&self) -> AccountCaps {
        self.max_usage
    }

    /// Monthly extra-usage spend cap in major currency units
    /// (`accounts.<name>.max_spend`).
    #[must_use]
    pub fn max_spend(&self) -> Option<MaxSpend> {
        self.max_spend
    }

    /// Whether this Anthropic subscription account may serve paid overage when
    /// the pool has no included quota left (`accounts.<name>.allow_extra_usage`).
    #[must_use]
    pub fn allow_extra_usage(&self) -> bool {
        self.allow_extra_usage
    }

    /// Whether this account's extra usage is preferred over metered API
    /// capacity (`accounts.<name>.prefer_extra_usage`).
    #[must_use]
    pub fn prefer_extra_usage(&self) -> bool {
        self.prefer_extra_usage
    }

    /// Whether automatic reset redemption may spend this account's banked
    /// resets (`accounts.<name>.auto_redeem_reset`, default `true`).
    #[must_use]
    pub fn auto_redeem_reset(&self) -> bool {
        self.auto_redeem_reset
    }

    /// Optional per-account egress proxy (`accounts.<name>.routing`).
    #[must_use]
    pub fn routing(&self) -> Option<&RoutingUrl> {
        self.routing.as_ref()
    }

    /// Optional per-account custom upstream base URL.
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamUrl> {
        self.upstream.as_ref()
    }

    /// Exact requested-to-upstream model ID map.
    #[must_use]
    pub fn model_map(&self) -> &BTreeMap<String, String> {
        &self.model_map
    }

    /// Request body fields to drop.
    #[must_use]
    pub fn strip_request_fields(&self) -> &[String] {
        &self.strip_request_fields
    }

    /// Whether this account's custom upstream preserves Anthropic
    /// message-thread state (`accounts.<name>.message_threads`, default `false`).
    #[must_use]
    pub fn message_threads(&self) -> bool {
        self.message_threads
    }

    /// Optional prepaid API credit configuration. Applies only to direct
    /// Anthropic API-key accounts with no `upstream`.
    #[must_use]
    pub fn credit(&self) -> Option<&CreditConfig> {
        self.credit.as_ref()
    }

    /// Optional external credentials file path. Leading `~` expands against
    /// `$HOME`.
    #[must_use]
    pub fn import_from(&self) -> Option<&str> {
        self.import_from.as_deref()
    }

    /// Projects this account's config table into [`AccountSettings`] for
    /// `tug-domain`.
    #[must_use]
    pub fn to_domain_settings(&self) -> AccountSettings {
        AccountSettings::new(self.priority, self.thresholds)
            .with_ends_at(self.ends_at)
            .with_max_usage(self.max_usage)
            .with_max_spend(self.max_spend)
            .with_allow_extra_usage(self.allow_extra_usage)
            .with_prefer_extra_usage(self.prefer_extra_usage)
            .with_auto_redeem_reset(self.auto_redeem_reset)
            .with_allowed_models(self.allowed_models.clone())
            .with_routing(self.routing.as_ref().and_then(RoutingUrl::tag))
            .with_upstream(self.upstream.as_ref().and_then(UpstreamUrl::tag))
    }
}

/// The settings that exist for tests alone, from the `[test]` table. Only the
/// reader builds one, and only for a file that sets `testing = true`, so a
/// value of this type means the file asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct TestConfig {
    pub(crate) upstream: Option<Uri>,
    pub(crate) codex_upstream: Option<Uri>,
    pub(crate) callback_upstream: Option<Uri>,
    pub(crate) sx_api_base: Option<Uri>,
    pub(crate) cost_report_upstream: Option<Uri>,
    pub(crate) allow_loopback: bool,
    pub(crate) token_endpoint: Option<Uri>,
    pub(crate) codex_token_endpoint: Option<Uri>,
    pub(crate) seed: Option<PathBuf>,
    pub(crate) keychain_binary: Option<PathBuf>,
}

impl TestConfig {
    /// Where Anthropic model requests go in place of the provider's own host.
    /// It may be a plain `http://` address on this machine, such as the fake
    /// provider's. It is an origin and no more: a scheme, a host and a port
    /// when one is written, with a path of `/` at most and no query, because
    /// each request goes to it with its own path.
    #[must_use]
    pub fn upstream(&self) -> Option<&Uri> {
        self.upstream.as_ref()
    }

    /// Where Codex model requests go in place of the provider's own host.
    #[must_use]
    pub fn codex_upstream(&self) -> Option<&Uri> {
        self.codex_upstream.as_ref()
    }

    /// Where cross-machine `callback.net` sync requests go in place of the
    /// default store origin.
    #[must_use]
    pub fn callback_upstream(&self) -> Option<&Uri> {
        self.callback_upstream.as_ref()
    }

    /// Override origin for `sx.org` REST API calls in tests (defaults to
    /// `https://api.sx.org`).
    #[must_use]
    pub fn sx_api_base(&self) -> Option<&Uri> {
        self.sx_api_base.as_ref()
    }

    /// Where Anthropic Admin API cost-report calls go in tests in place of
    /// the default Anthropic API origin.
    #[must_use]
    pub fn cost_report_upstream(&self) -> Option<&Uri> {
        self.cost_report_upstream.as_ref()
    }

    /// Whether the destination policy lets a forwarded request or a
    /// `CONNECT` reach this machine, which it otherwise refuses.
    #[must_use]
    pub fn allow_loopback(&self) -> bool {
        self.allow_loopback
    }

    /// Where Anthropic sign-ins and token refreshes go in place of the
    /// provider's own token endpoint.
    #[must_use]
    pub fn token_endpoint(&self) -> Option<&Uri> {
        self.token_endpoint.as_ref()
    }

    /// Where Codex sign-ins and token refreshes go in place of the provider's
    /// own token endpoint.
    #[must_use]
    pub fn codex_token_endpoint(&self) -> Option<&Uri> {
        self.codex_token_endpoint.as_ref()
    }

    /// The file an empty state folder is seeded from at start.
    #[must_use]
    pub fn seed(&self) -> Option<&Path> {
        self.seed.as_deref()
    }

    /// The binary invoked in place of `/usr/bin/security` when importing
    /// credentials from macOS Keychain during tests.
    #[must_use]
    pub fn keychain_binary(&self) -> Option<&Path> {
        self.keychain_binary.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys;

    fn words<T>(table: &[(&str, T)]) -> String {
        let quoted: Vec<String> = table
            .iter()
            .map(|(word, _)| format!("\"{word}\""))
            .collect();
        match quoted.as_slice() {
            [first, second] => format!("{first} or {second}"),
            [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
            [] => String::new(),
        }
    }

    #[test]
    fn each_word_table_names_every_value_once_and_matches_its_keys_list() {
        let advisor = ADVISOR_WORDS.map(|(_, value)| match value {
            AdvisorEligibility::Strict => 0,
            AdvisorEligibility::Prefer => 1,
        });
        assert_eq!(advisor, [0, 1]);
        let modes = CLIENT_MODE_WORDS.map(|(_, value)| match value {
            ClientMode::Mitm => 0,
            ClientMode::BaseUrl => 1,
        });
        assert_eq!(modes, [0, 1]);
        let logging = EVENT_LOGGING_WORDS.map(|(_, value)| match value {
            EventLogging::Hide => 0,
            EventLogging::Block => 1,
            EventLogging::Show => 2,
        });
        assert_eq!(logging, [0, 1, 2]);
        let sorts = ACCOUNT_SORT_WORDS.map(|(_, value)| match value {
            AccountSort::Arranged => 0,
            AccountSort::SessionReset => 1,
            AccountSort::WeeklyReset => 2,
            AccountSort::SonnetReset => 3,
            AccountSort::FableReset => 4,
        });
        assert_eq!(sorts, [0, 1, 2, 3, 4]);
        assert_eq!(words(&ADVISOR_WORDS), keys::ADVISOR.allowed);
        assert_eq!(
            words(&ADAPTIVE_SCORING_WORDS),
            keys::ADAPTIVE_SCORING.allowed
        );
        assert_eq!(words(&CLIENT_MODE_WORDS), keys::CLIENT_MODE.allowed);
        assert_eq!(words(&EVENT_LOGGING_WORDS), keys::EVENT_LOGGING.allowed);
        assert_eq!(words(&ACCOUNT_SORT_WORDS), keys::ACCOUNT_SORT.allowed);
    }

    #[test]
    fn the_enums_have_expected_defaults() {
        assert_eq!(ClientMode::default(), ClientMode::Mitm);
        assert_eq!(EventLogging::default(), EventLogging::Hide);
        assert_eq!(AccountSort::default(), AccountSort::Arranged);
        let display = DisplayConfig::default();
        assert!(!display.quota_bar_percent());
        assert!(display.quota_bar_stretch());
        assert_eq!(display.account_sort(), AccountSort::Arranged);
    }
}
