//! The settings in force and the config file's own facts, for
//! `GET /v1/settings` and the reply of a settings edit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tug_config::{
    Config, ControlConfig, DisplayConfig, ProxyConfig, ResolvedUpstreamProxy, ValueSource,
    WarmupSchedule,
};
use tug_domain::Settings;

use crate::core::Core;
use crate::event::EventId;
use crate::sx::SxStatus;

/// Settings keys whose [`ValueSource`] (`default` vs `file`) is reported by
/// [`SettingsView::sources`] for `tug config show` and the TUI settings screen.
const SOURCE_KEYS: &[&str] = &[
    "testing",
    "pool.switch_threshold",
    "pool.hold_seconds",
    "pool.prefer_soonest_weekly_reset",
    "pool.switch_on_session_reset",
    "pool.advisor_eligibility",
    "pool.distribute_sessions",
    "pool.persist_session_affinity",
    "pool.expiry_routing.enabled",
    "pool.quota_probe_seconds",
    "pool.probe_disabled_accounts",
    "pool.warmup_seconds",
    "pool.warmup_schedule.mode",
    "pool.warmup_schedule.reset_time",
    "pool.warmup_schedule.timezone",
    "pool.warmup_schedule.anchor_reset_at",
    "pool.auto_redeem_resets",
    "pool.auto_redeem_min_days_to_reset",
    "pool.auto_redeem_max_share",
    "pool.auto_redeem_max_per_day",
    "pool.session_advice",
    "pool.session_advice.enabled",
    "pool.session_advice.max_context_tokens",
    "pool.session_advice.cooldown_minutes",
    "pool.session_advice.ask",
    "pool.compact_before_switch",
    "pool.max_held",
    "pool.reservation_idle_seconds",
    "pool.rule_idle_days",
    "pool.decision_retention_days",
    "pool.usage_retention_days",
    "proxy.port",
    "proxy.host",
    "proxy.default_client_mode",
    "proxy.terminal_only",
    "proxy.http1_only",
    "proxy.max_body_bytes",
    "proxy.event_logging",
    "proxy.forward_cookies",
    "proxy.strip_overage_headers",
    "proxy.strip_org_header",
    "proxy.pool_quota_headers",
    "proxy.upstream_headers_timeout_ms",
    "proxy.upstream_body_timeout_ms",
    "proxy.upstream_max_sockets",
    "proxy.upstream_max_queue",
    "proxy.upstream_queue_timeout_ms",
    "proxy.session_titles.enabled",
    "proxy.session_titles.width",
    "proxy.session_titles.projects_dir",
    "proxy.drain_timeout_seconds",
    "proxy.api_key",
    "proxy.trust_loopback",
    "proxy.log_dir",
    "proxy.log_level",
    "proxy.log_max_body_bytes",
    "proxy.log_retention_hours",
    "proxy.cliproxy_api",
    "proxy.upstream_proxy",
    "proxy.no_proxy",
    "proxy.upstream",
    "proxy.message_threads",
    "proxy.synthesize_quota_headers",
    "sx.api_key",
    "sx.mode",
    "control.enabled",
    "control.host",
    "control.port",
    "display.quota_bar_percent",
    "display.quota_bar_stretch",
    "display.account_sort",
];

/// The pool, proxy, and display settings in force, the limit on held requests
/// the server started with, per-key [`ValueSource`] annotations, and the
/// config file's own facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsView {
    path: PathBuf,
    exists: bool,
    fault: Option<String>,
    restart_needed: Vec<&'static str>,
    pool: Settings,
    quota_probe_seconds: u32,
    probe_disabled_accounts: bool,
    warmup_seconds: u32,
    warmup_schedule: Option<WarmupSchedule>,
    max_held: u32,
    proxy: ProxyConfig,
    control: ControlConfig,
    display: DisplayConfig,
    upstream_proxy: ResolvedUpstreamProxy,
    sx: SxStatus,
    sources: BTreeMap<&'static str, ValueSource>,
}

impl SettingsView {
    /// The config file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether there was a file when the settings in force were read. With
    /// none, they are the defaults.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// Why the file on disk is not in force, when it fails its check. It
    /// names a key and what the key may hold, and never repeats a string
    /// value from the file.
    #[must_use]
    pub fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
    }

    /// The keys whose value in the file waits for a restart, such as
    /// `pool.hold_seconds`.
    #[must_use]
    pub fn restart_needed(&self) -> &[&'static str] {
        &self.restart_needed
    }

    /// The pool's settings in force: its thresholds, its advisor rule and
    /// its two switches as the file says, and the hold the server started
    /// with, which a reload does not change.
    #[must_use]
    pub fn pool(&self) -> &Settings {
        &self.pool
    }

    /// Background quota probe interval in seconds (`0` when disabled).
    #[must_use]
    pub fn quota_probe_seconds(&self) -> u32 {
        self.quota_probe_seconds
    }

    /// Whether disabled accounts are included in background quota probes.
    #[must_use]
    pub fn probe_disabled_accounts(&self) -> bool {
        self.probe_disabled_accounts
    }

    /// Background keep-warm interval in seconds (`0` when disabled or scheduled).
    #[must_use]
    pub fn warmup_seconds(&self) -> u32 {
        self.warmup_seconds
    }

    /// Configured keep-warm reset/rolling schedule, if any.
    #[must_use]
    pub fn warmup_schedule(&self) -> Option<&WarmupSchedule> {
        self.warmup_schedule.as_ref()
    }

    /// The most requests held at once, as the server started with it.
    #[must_use]
    pub fn max_held(&self) -> u32 {
        self.max_held
    }

    /// Proxy settings in force (client mode, terminal-only, event logging,
    /// session titles, listener address, and upstream limits).
    #[must_use]
    pub fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }

    /// TCP control listener settings in force (`enabled`, `host`, `port`).
    #[must_use]
    pub fn control(&self) -> ControlConfig {
        self.control
    }

    /// Display settings in force (`quota_bar_percent`, `quota_bar_stretch`,
    /// `account_sort`).
    #[must_use]
    pub fn display(&self) -> &DisplayConfig {
        &self.display
    }

    /// Resolved effective fleet upstream proxy (combining config + env +
    /// self-proxy guard).
    #[must_use]
    pub fn upstream_proxy(&self) -> &ResolvedUpstreamProxy {
        &self.upstream_proxy
    }

    /// Live `sx.org` residential proxy status (never exposes API key).
    #[must_use]
    pub fn sx(&self) -> &SxStatus {
        &self.sx
    }

    /// Per-key source (`Default` or `File`) for every documented scalar
    /// setting.
    #[must_use]
    pub fn sources(&self) -> &BTreeMap<&'static str, ValueSource> {
        &self.sources
    }

    /// Source for a single key, defaulting to [`ValueSource::Default`].
    #[must_use]
    pub fn source(&self, key: &str) -> ValueSource {
        self.sources
            .get(key)
            .copied()
            .unwrap_or(ValueSource::Default)
    }
}

fn collect_sources(config: &Config) -> BTreeMap<&'static str, ValueSource> {
    SOURCE_KEYS
        .iter()
        .map(|&key| (key, config.source(key)))
        .collect()
}

impl Core {
    /// The pool, proxy, and display settings in force and the config file's
    /// facts, and the ID of the last event they reflect.
    #[must_use]
    pub fn settings(&self) -> (SettingsView, EventId) {
        let max_held = u32::try_from(self.inner().max_held).unwrap_or(u32::MAX);
        let upstream_proxy = self.inner().net.upstream_proxy();
        let sx = self.inner().net.sx().status();
        self.read(|state, _| {
            let config = state.file.config();
            SettingsView {
                path: state.file.path().to_owned(),
                exists: state.file.exists(),
                fault: state.config_fault.clone(),
                restart_needed: state.restart_needed.clone(),
                pool: *state.pool.settings(),
                quota_probe_seconds: config.quota_probe_seconds(),
                probe_disabled_accounts: config.probe_disabled_accounts(),
                warmup_seconds: config.warmup_seconds(),
                warmup_schedule: config.warmup_schedule().cloned(),
                max_held,
                proxy: config.proxy().clone(),
                control: *config.control(),
                display: *config.display(),
                upstream_proxy,
                sx,
                sources: collect_sources(config),
            }
        })
    }
}
