//! The settings that take effect at a restart, and which of them a file
//! read again changes, for a reload and an edit of the file to report.

use tug_config::{Applies, Config};

/// Every restart-only setting key in `tug-config`'s table order.
///
/// A reload reports every key whose value differs from startup. The domain
/// reports hold, storm-ramp, and adaptive-distribution keys itself.
pub(super) const RESTART_KEYS: [&str; 54] = [
    "testing",
    "pool.hold_seconds",
    "pool.storm_ramp.enabled",
    "pool.storm_ramp.start",
    "pool.storm_ramp.step",
    "pool.storm_ramp.step_ms",
    "pool.storm_ramp.window_ms",
    "pool.max_held",
    "pool.adaptive_distribution.max_sample_age_ms",
    "pool.adaptive_distribution.lookahead_ms",
    "pool.adaptive_distribution.burn_window_ms",
    "pool.adaptive_distribution.burn_alpha",
    "pool.adaptive_distribution.min_reserve",
    "pool.adaptive_distribution.max_reserve",
    "pool.adaptive_distribution.initial_burn_rate",
    "pool.adaptive_distribution.initial_conc_cap",
    "pool.adaptive_distribution.min_conc_cap",
    "pool.adaptive_distribution.max_conc_cap",
    "pool.adaptive_distribution.conc_backoff",
    "pool.adaptive_distribution.conc_backoff_to",
    "pool.adaptive_distribution.conc_growth",
    "pool.adaptive_distribution.max_burn_boost",
    "pool.adaptive_distribution.scoring",
    "pool.adaptive_distribution.pressure_five_hour",
    "pool.adaptive_distribution.five_hour_soft_margin",
    "proxy.port",
    "proxy.host",
    "proxy.http1_only",
    "proxy.max_body_bytes",
    "proxy.upstream_headers_timeout_ms",
    "proxy.upstream_body_timeout_ms",
    "proxy.upstream_max_sockets",
    "proxy.upstream_max_queue",
    "proxy.upstream_queue_timeout_ms",
    "proxy.drain_timeout_seconds",
    "proxy.trust_loopback",
    "proxy.log_dir",
    "proxy.log_level",
    "proxy.log_max_body_bytes",
    "proxy.log_retention_hours",
    "proxy.upstream",
    "control.enabled",
    "control.host",
    "control.port",
    "test.upstream",
    "test.codex_upstream",
    "test.callback_upstream",
    "test.sx_api_base",
    "test.cost_report_upstream",
    "test.allow_loopback",
    "test.token_endpoint",
    "test.codex_token_endpoint",
    "test.seed",
    "test.keychain_binary",
];

/// Restart-only keys whose `RestartNeeded` events are already emitted by
/// `tug-domain` during pool reload.
pub(super) const DOMAIN_REPORTS: [&str; 23] = [
    "pool.hold_seconds",
    "pool.storm_ramp.enabled",
    "pool.storm_ramp.start",
    "pool.storm_ramp.step",
    "pool.storm_ramp.step_ms",
    "pool.storm_ramp.window_ms",
    "pool.adaptive_distribution.max_sample_age_ms",
    "pool.adaptive_distribution.lookahead_ms",
    "pool.adaptive_distribution.burn_window_ms",
    "pool.adaptive_distribution.burn_alpha",
    "pool.adaptive_distribution.min_reserve",
    "pool.adaptive_distribution.max_reserve",
    "pool.adaptive_distribution.initial_burn_rate",
    "pool.adaptive_distribution.initial_conc_cap",
    "pool.adaptive_distribution.min_conc_cap",
    "pool.adaptive_distribution.max_conc_cap",
    "pool.adaptive_distribution.conc_backoff",
    "pool.adaptive_distribution.conc_backoff_to",
    "pool.adaptive_distribution.conc_growth",
    "pool.adaptive_distribution.max_burn_boost",
    "pool.adaptive_distribution.scoring",
    "pool.adaptive_distribution.pressure_five_hour",
    "pool.adaptive_distribution.five_hour_soft_margin",
];

/// The keys that take effect at a restart and whose value in `newer`
/// differs from the one in `started`, the settings the server started with.
/// Comparing with those, and not with the settings in force, reports a
/// change once for each reload while it waits, and none for a value set
/// back, as the domain does for the hold and the ramp.
pub(super) fn restart_keys(started: &Config, newer: &Config) -> Vec<&'static str> {
    started
        .diff(newer)
        .iter()
        .filter(|change| change.applies() == Applies::Restart)
        .filter_map(|change| {
            let key = RESTART_KEYS.iter().find(|key| **key == change.key());
            if key.is_none() {
                tracing::warn!(
                    key = change.key(),
                    "a setting that takes effect at a restart is not known to the core"
                );
            }
            key.copied()
        })
        .collect()
}
