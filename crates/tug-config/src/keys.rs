//! Canonical table of every `config.toml` key, its allowed values, and its
//! reload behavior.
//!
//! The reader uses this table for unknown-key validation and error messages,
//! `Config::diff` uses it for reload vs. restart classification, and a unit
//! test checks that the crate-level key table in `lib.rs` matches every entry.

use std::fmt::Write as _;

/// Longest key segment fed to edit-distance search or shown in an error,
/// in bytes. A multi-megabyte unknown key would otherwise spend seconds in
/// [`distance`] and repeat megabytes into error text.
pub(crate) const MAX_KEY_BYTES: usize = 128;

/// The characters of Unicode's classes Cf (format) and Co (private use), as
/// inclusive ranges of code points, from Unicode 16.0. Mirrors
/// `tug-domain`'s table so key quoting escapes the same unsafe characters.
const FORMAT_AND_PRIVATE_USE: [(u32, u32); 24] = [
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
    (0xE000, 0xF8FF),
    (0xF0000, 0xFFFFD),
    (0x100000, 0x10FFFD),
];

/// When a changed setting takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Applies {
    /// When the server reads the file again, by a reload or on its own.
    Reload,
    /// At the server's next start. Until then the old value stays in force.
    Restart,
}

/// One key of the file.
#[derive(Debug)]
pub(crate) struct Key {
    /// The full path, with `*` where an account's name goes.
    pub(crate) path: &'static str,
    /// What the key may hold, in words that finish "must be".
    pub(crate) allowed: &'static str,
    pub(crate) applies: Applies,
}

const BOOLEAN: &str = "true or false";
const RATIO: &str = "a number above 0 and at most 1";
const THRESHOLD: &str = "a number above 0 and at most 1, or a table of them by bucket";
const CAP: &str = "a number of 0 or more";
const CAP_OR_TABLE: &str = "a number of 0 or more, or a table of them by bucket";
const MILLISECONDS: &str = "a whole number of milliseconds from 1 to 2147483647";
const ADDRESS: &str =
    "an http:// or https:// address with no user name, such as \"http://127.0.0.1:8080\"";
/// An address that is an origin alone. Every request goes to it with its own
/// path, so a path or a query written here would be dropped in silence.
const ORIGIN: &str = "an http:// or https:// origin with no user name, path or query, such as \
                      \"http://127.0.0.1:8080\"";

/// What a table that has no row of its own must be.
pub(crate) const TABLE: &str = "a table";
/// What a loopback address must be when no authentication key is configured.
pub(crate) const LOOPBACK: &str = "a loopback address such as \"127.0.0.1\" or \"::1\"";
/// What any bind IP address may be.
pub(crate) const IP_ADDRESS: &str = "an IP address such as \"127.0.0.1\", \"::1\" or \"0.0.0.0\"";

pub(crate) const TESTING: Key = Key {
    path: "testing",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const POOL_THRESHOLD: Key = Key {
    path: "pool.switch_threshold",
    allowed: THRESHOLD,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_DEFAULT: Key = Key {
    path: "pool.switch_threshold.default",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_FIVE_HOUR: Key = Key {
    path: "pool.switch_threshold.unified5h",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_WEEKLY: Key = Key {
    path: "pool.switch_threshold.unified7d",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_SONNET: Key = Key {
    path: "pool.switch_threshold.unified7d_sonnet",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_FABLE: Key = Key {
    path: "pool.switch_threshold.unified7d_fable",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_TOKENS: Key = Key {
    path: "pool.switch_threshold.tokens",
    allowed: RATIO,
    applies: Applies::Reload,
};
const POOL_THRESHOLD_REQUESTS: Key = Key {
    path: "pool.switch_threshold.requests",
    allowed: RATIO,
    applies: Applies::Reload,
};
pub(crate) const HOLD_SECONDS: Key = Key {
    path: "pool.hold_seconds",
    allowed: "a whole number of seconds from 0 to 2147423",
    applies: Applies::Restart,
};
/// The longest hold: `tug claude` gives Claude Code the hold and 60 seconds more
/// as `API_TIMEOUT_MS`, a count of milliseconds that a timer of 31 bits holds.
pub(crate) const HOLD_MAX: u32 = (i32::MAX as u32) / 1000 - 60;
pub(crate) const PREFER_SOONEST: Key = Key {
    path: "pool.prefer_soonest_weekly_reset",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const SWITCH_ON_RESET: Key = Key {
    path: "pool.switch_on_session_reset",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ADVISOR: Key = Key {
    path: "pool.advisor_eligibility",
    allowed: "\"strict\" or \"prefer\"",
    applies: Applies::Reload,
};
pub(crate) const RAMP_ENABLED: Key = Key {
    path: "pool.storm_ramp.enabled",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const RAMP_START: Key = Key {
    path: "pool.storm_ramp.start",
    allowed: "a number above 0",
    applies: Applies::Restart,
};
pub(crate) const RAMP_STEP: Key = Key {
    path: "pool.storm_ramp.step",
    allowed: "a number above 0",
    applies: Applies::Restart,
};
pub(crate) const RAMP_STEP_MS: Key = Key {
    path: "pool.storm_ramp.step_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const RAMP_WINDOW_MS: Key = Key {
    path: "pool.storm_ramp.window_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const MAX_HELD: Key = Key {
    path: "pool.max_held",
    allowed: "a whole number from 1 to 4294967295",
    applies: Applies::Restart,
};
pub(crate) const RESERVATION_IDLE_SECONDS: Key = Key {
    path: "pool.reservation_idle_seconds",
    allowed: "a whole number of seconds from 1 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const RULE_IDLE_DAYS: Key = Key {
    path: "pool.rule_idle_days",
    allowed: "a whole number of days from 1 to 3650",
    applies: Applies::Reload,
};
pub(crate) const DECISION_RETENTION_DAYS: Key = Key {
    path: "pool.decision_retention_days",
    allowed: "a whole number of days from 1 to 3650",
    applies: Applies::Reload,
};
/// Default periodic zero-spend quota probe interval in seconds (5 minutes).
///
/// Periodic probing keeps family buckets such as Fable fresh without spending
/// inference quota. Set `0` (or run `tug probe off`) to disable it.
pub const DEFAULT_QUOTA_PROBE_SECONDS: u32 = 300;
/// Minimum non-zero quota probe interval in seconds.
pub const PROBE_MIN_SECONDS: u32 = 30;
/// Maximum quota probe interval in seconds.
pub const PROBE_MAX_SECONDS: u32 = 7 * 24 * 60 * 60;

pub(crate) const USAGE_RETENTION_DAYS: Key = Key {
    path: "pool.usage_retention_days",
    allowed: "a whole number of days from 1 to 3650",
    applies: Applies::Reload,
};
pub(crate) const QUOTA_PROBE_SECONDS: Key = Key {
    path: "pool.quota_probe_seconds",
    allowed: "0 (off), or a whole number of seconds from 30 to 604800",
    applies: Applies::Reload,
};
pub(crate) const PROBE_DISABLED_ACCOUNTS: Key = Key {
    path: "pool.probe_disabled_accounts",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const POOL_COMPACT_BEFORE_SWITCH: Key = Key {
    path: "pool.compact_before_switch",
    allowed: "true, false, or a table with enabled, margin, min_body_bytes and cooldown_seconds",
    applies: Applies::Reload,
};
pub(crate) const POOL_COMPACT_ENABLED: Key = Key {
    path: "pool.compact_before_switch.enabled",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const POOL_COMPACT_MARGIN: Key = Key {
    path: "pool.compact_before_switch.margin",
    allowed: "a number above 0 and below 1",
    applies: Applies::Reload,
};
pub(crate) const POOL_COMPACT_MIN_BODY_BYTES: Key = Key {
    path: "pool.compact_before_switch.min_body_bytes",
    allowed: "a whole number of bytes from 1 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const POOL_COMPACT_COOLDOWN_SECONDS: Key = Key {
    path: "pool.compact_before_switch.cooldown_seconds",
    allowed: "a whole number of seconds from 1 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const DISTRIBUTE_SESSIONS: Key = Key {
    path: "pool.distribute_sessions",
    allowed: "\"off\", \"even\", \"adaptive\", \"load\", true or false",
    applies: Applies::Reload,
};
pub(crate) const PERSIST_SESSION_AFFINITY: Key = Key {
    path: "pool.persist_session_affinity",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ADAPTIVE_MAX_SAMPLE_AGE_MS: Key = Key {
    path: "pool.adaptive_distribution.max_sample_age_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_LOOKAHEAD_MS: Key = Key {
    path: "pool.adaptive_distribution.lookahead_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_BURN_WINDOW_MS: Key = Key {
    path: "pool.adaptive_distribution.burn_window_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_BURN_ALPHA: Key = Key {
    path: "pool.adaptive_distribution.burn_alpha",
    allowed: RATIO,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_MIN_RESERVE: Key = Key {
    path: "pool.adaptive_distribution.min_reserve",
    allowed: "a number from 0 to 1",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_MAX_RESERVE: Key = Key {
    path: "pool.adaptive_distribution.max_reserve",
    allowed: "a number from 0 to 1",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_INITIAL_BURN_RATE: Key = Key {
    path: "pool.adaptive_distribution.initial_burn_rate",
    allowed: "a number of 0 or more",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_INITIAL_CONC_CAP: Key = Key {
    path: "pool.adaptive_distribution.initial_conc_cap",
    allowed: "a number above 0",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_MIN_CONC_CAP: Key = Key {
    path: "pool.adaptive_distribution.min_conc_cap",
    allowed: "a number above 0",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_MAX_CONC_CAP: Key = Key {
    path: "pool.adaptive_distribution.max_conc_cap",
    allowed: "a number above 0",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_CONC_BACKOFF: Key = Key {
    path: "pool.adaptive_distribution.conc_backoff",
    allowed: RATIO,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_CONC_BACKOFF_TO: Key = Key {
    path: "pool.adaptive_distribution.conc_backoff_to",
    allowed: RATIO,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_CONC_GROWTH: Key = Key {
    path: "pool.adaptive_distribution.conc_growth",
    allowed: RATIO,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_MAX_BURN_BOOST: Key = Key {
    path: "pool.adaptive_distribution.max_burn_boost",
    allowed: "a number of 1 or more",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_SCORING: Key = Key {
    path: "pool.adaptive_distribution.scoring",
    allowed: "\"burndown\" or \"pressure\"",
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_PRESSURE_FIVE_HOUR: Key = Key {
    path: "pool.adaptive_distribution.pressure_five_hour",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const ADAPTIVE_FIVE_HOUR_SOFT_MARGIN: Key = Key {
    path: "pool.adaptive_distribution.five_hour_soft_margin",
    allowed: "a number from 0 to 1",
    applies: Applies::Restart,
};
pub(crate) const EXPIRY_ENABLED: Key = Key {
    path: "pool.expiry_routing.enabled",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const EXPIRY_TOLERANCE: Key = Key {
    path: "pool.expiry_routing.tolerance",
    allowed: "a number of 0 or more (values below 1 clamp to 1)",
    applies: Applies::Reload,
};
pub(crate) const EXPIRY_PREEMPT: Key = Key {
    path: "pool.expiry_routing.preempt",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const EXPIRY_RECLAIM_HOURS: Key = Key {
    path: "pool.expiry_routing.reclaim_hours",
    allowed: "a number of 0 or more",
    applies: Applies::Reload,
};
pub(crate) const EXPIRY_RECLAIM_ACROSS_ORGS: Key = Key {
    path: "pool.expiry_routing.reclaim_across_organizations",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const WARMUP_SECONDS: Key = Key {
    path: "pool.warmup_seconds",
    allowed: "0 (off), or a whole number of seconds from 60 to 604800",
    applies: Applies::Reload,
};
pub(crate) const WARMUP_SCHEDULE_MODE: Key = Key {
    path: "pool.warmup_schedule.mode",
    allowed: "\"reset\" or \"rolling\"",
    applies: Applies::Reload,
};
pub(crate) const WARMUP_SCHEDULE_RESET_TIME: Key = Key {
    path: "pool.warmup_schedule.reset_time",
    allowed: "an HH:MM wall time in 00:00..=23:59",
    applies: Applies::Reload,
};
pub(crate) const WARMUP_SCHEDULE_TIMEZONE: Key = Key {
    path: "pool.warmup_schedule.timezone",
    allowed: "a valid IANA timezone name",
    applies: Applies::Reload,
};
pub(crate) const WARMUP_SCHEDULE_ANCHOR_RESET_AT: Key = Key {
    path: "pool.warmup_schedule.anchor_reset_at",
    allowed: "an ISO 8601 UTC timestamp matching reset_time in timezone (rolling mode only)",
    applies: Applies::Reload,
};
pub(crate) const AUTO_REDEEM_RESETS: Key = Key {
    path: "pool.auto_redeem_resets",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const AUTO_REDEEM_MIN_DAYS_TO_RESET: Key = Key {
    path: "pool.auto_redeem_min_days_to_reset",
    allowed: CAP,
    applies: Applies::Reload,
};
pub(crate) const AUTO_REDEEM_MAX_SHARE: Key = Key {
    path: "pool.auto_redeem_max_share",
    allowed: RATIO,
    applies: Applies::Reload,
};
pub(crate) const AUTO_REDEEM_MAX_PER_DAY: Key = Key {
    path: "pool.auto_redeem_max_per_day",
    allowed: "a whole number of 0 or more",
    applies: Applies::Reload,
};
pub(crate) const SESSION_ADVICE_ENABLED: Key = Key {
    path: "pool.session_advice.enabled",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const SESSION_ADVICE_MAX_CONTEXT_TOKENS: Key = Key {
    path: "pool.session_advice.max_context_tokens",
    allowed: "a whole number from 1 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const SESSION_ADVICE_COOLDOWN_MINUTES: Key = Key {
    path: "pool.session_advice.cooldown_minutes",
    allowed: "a whole number from 1 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const SESSION_ADVICE_ASK: Key = Key {
    path: "pool.session_advice.ask",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const PORT: Key = Key {
    path: "proxy.port",
    allowed: "a whole number from 0 to 65535, where 0 lets the system choose",
    applies: Applies::Restart,
};
pub(crate) const HOST: Key = Key {
    path: "proxy.host",
    allowed: IP_ADDRESS,
    applies: Applies::Restart,
};
pub(crate) const CLIENT_MODE: Key = Key {
    path: "proxy.default_client_mode",
    allowed: "\"mitm\" or \"base-url\"",
    applies: Applies::Reload,
};
pub(crate) const TERMINAL_ONLY: Key = Key {
    path: "proxy.terminal_only",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const HTTP1_ONLY: Key = Key {
    path: "proxy.http1_only",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const MAX_BODY: Key = Key {
    path: "proxy.max_body_bytes",
    allowed: "a whole number of bytes, 0 for no limit",
    applies: Applies::Restart,
};
pub(crate) const EVENT_LOGGING: Key = Key {
    path: "proxy.event_logging",
    allowed: "\"hide\", \"block\" or \"show\"",
    applies: Applies::Reload,
};
pub(crate) const FORWARD_COOKIES: Key = Key {
    path: "proxy.forward_cookies",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const STRIP_OVERAGE_HEADERS: Key = Key {
    path: "proxy.strip_overage_headers",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const STRIP_ORG_HEADER: Key = Key {
    path: "proxy.strip_org_header",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const POOL_QUOTA_HEADERS: Key = Key {
    path: "proxy.pool_quota_headers",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const HEADERS_TIMEOUT: Key = Key {
    path: "proxy.upstream_headers_timeout_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const BODY_TIMEOUT: Key = Key {
    path: "proxy.upstream_body_timeout_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const MAX_SOCKETS: Key = Key {
    path: "proxy.upstream_max_sockets",
    allowed: "a whole number from 1 to 4294967295",
    applies: Applies::Restart,
};
pub(crate) const MAX_QUEUE: Key = Key {
    path: "proxy.upstream_max_queue",
    allowed: "a whole number from 0 to 4294967295, 0 for no queue",
    applies: Applies::Restart,
};
pub(crate) const QUEUE_TIMEOUT: Key = Key {
    path: "proxy.upstream_queue_timeout_ms",
    allowed: MILLISECONDS,
    applies: Applies::Restart,
};
pub(crate) const SESSION_TITLES: Key = Key {
    path: "proxy.session_titles.enabled",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const SESSION_TITLES_WIDTH: Key = Key {
    path: "proxy.session_titles.width",
    allowed: "a whole number of columns from 6 to 64",
    applies: Applies::Reload,
};
pub(crate) const SESSION_TITLES_PROJECTS_DIR: Key = Key {
    path: "proxy.session_titles.projects_dir",
    allowed: "an absolute path to Claude Code's projects folder",
    applies: Applies::Reload,
};
pub(crate) const DRAIN_TIMEOUT_SECONDS: Key = Key {
    path: "proxy.drain_timeout_seconds",
    allowed: "0 (off), or a positive number of seconds up to 86400",
    applies: Applies::Restart,
};
pub(crate) const PROXY_API_KEY: Key = Key {
    path: "proxy.api_key",
    allowed: "a non-empty string",
    applies: Applies::Reload,
};
pub(crate) const PROXY_TRUST_LOOPBACK: Key = Key {
    path: "proxy.trust_loopback",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const CLIENT_KEY_NAME: Key = Key {
    path: "proxy.client_keys.name",
    allowed: "a non-empty client name of at most 64 characters",
    applies: Applies::Reload,
};
pub(crate) const CLIENT_KEY_SECRET: Key = Key {
    path: "proxy.client_keys.key",
    allowed: "a non-empty string",
    applies: Applies::Reload,
};
pub(crate) const CLIENT_KEY_SCOPE: Key = Key {
    path: "proxy.client_keys.scope",
    allowed: "\"full\", \"read\" or \"inference\"",
    applies: Applies::Reload,
};
pub(crate) const CLIENT_KEY_WEEKLY_USD: Key = Key {
    path: "proxy.client_keys.weekly_usd",
    allowed: "a finite number of at least 0.01",
    applies: Applies::Reload,
};
pub(crate) const USAGE_DIMENSION_NAME: Key = Key {
    path: "proxy.usage_dimensions.name",
    allowed: "a dimension name starting with a letter and up to 64 letters, digits, _ or -",
    applies: Applies::Reload,
};
pub(crate) const USAGE_DIMENSION_HEADER: Key = Key {
    path: "proxy.usage_dimensions.header",
    allowed: "a non-reserved HTTP header name",
    applies: Applies::Reload,
};
pub(crate) const PROXY_LOG_DIR: Key = Key {
    path: "proxy.log_dir",
    allowed: "a path to a folder for per-request logs",
    applies: Applies::Restart,
};
pub(crate) const PROXY_LOG_LEVEL: Key = Key {
    path: "proxy.log_level",
    allowed: "\"off\", \"headers\" or \"body\"",
    applies: Applies::Restart,
};
pub(crate) const PROXY_LOG_MAX_BODY_BYTES: Key = Key {
    path: "proxy.log_max_body_bytes",
    allowed: "a whole number of bytes, 0 for no limit",
    applies: Applies::Restart,
};
pub(crate) const PROXY_LOG_RETENTION_HOURS: Key = Key {
    path: "proxy.log_retention_hours",
    allowed: "a whole number of hours, 0 to keep forever",
    applies: Applies::Restart,
};
pub(crate) const PROXY_CLIPROXY_API: Key = Key {
    path: "proxy.cliproxy_api",
    allowed: "\"off\" or \"read\"",
    applies: Applies::Reload,
};
pub(crate) const PROXY_UPSTREAM_PROXY: Key = Key {
    path: "proxy.upstream_proxy",
    allowed: "an http:// proxy URL, or false to disable",
    applies: Applies::Reload,
};
pub(crate) const PROXY_NO_PROXY: Key = Key {
    path: "proxy.no_proxy",
    allowed: "a comma-separated list of hostnames or suffixes",
    applies: Applies::Reload,
};
pub(crate) const PROXY_UPSTREAM: Key = Key {
    path: "proxy.upstream",
    allowed: "an http:// or https:// base URL with no user name, query or fragment",
    applies: Applies::Restart,
};
pub(crate) const PROXY_MESSAGE_THREADS: Key = Key {
    path: "proxy.message_threads",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const PROXY_SYNTHESIZE_QUOTA_HEADERS: Key = Key {
    path: "proxy.synthesize_quota_headers",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const SX_API_KEY: Key = Key {
    path: "sx.api_key",
    allowed: "a non-empty string",
    applies: Applies::Reload,
};
pub(crate) const SX_MODE: Key = Key {
    path: "sx.mode",
    allowed: "\"off\", \"429\" or \"always\"",
    applies: Applies::Reload,
};
pub(crate) const CONTROL_ENABLED: Key = Key {
    path: "control.enabled",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const CONTROL_HOST: Key = Key {
    path: "control.host",
    allowed: IP_ADDRESS,
    applies: Applies::Restart,
};
pub(crate) const CONTROL_PORT: Key = Key {
    path: "control.port",
    allowed: "a whole number from 0 to 65535, where 0 lets the system choose",
    applies: Applies::Restart,
};
pub(crate) const QUOTA_BAR_PERCENT: Key = Key {
    path: "display.quota_bar_percent",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const QUOTA_BAR_STRETCH: Key = Key {
    path: "display.quota_bar_stretch",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_SORT: Key = Key {
    path: "display.account_sort",
    allowed: "\"arranged\", \"session-reset\", \"weekly-reset\", \"sonnet-reset\" or \"fable-reset\"",
    applies: Applies::Reload,
};
pub(crate) const PRIORITY: Key = Key {
    path: "accounts.*.priority",
    allowed: "a whole number from -2147483648 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const DISPLAY_ORDER: Key = Key {
    path: "accounts.*.display_order",
    allowed: "a whole number from -2147483648 to 2147483647",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_THRESHOLD: Key = Key {
    path: "accounts.*.switch_threshold",
    allowed: THRESHOLD,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_DEFAULT: Key = Key {
    path: "accounts.*.switch_threshold.default",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_FIVE_HOUR: Key = Key {
    path: "accounts.*.switch_threshold.unified5h",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_WEEKLY: Key = Key {
    path: "accounts.*.switch_threshold.unified7d",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_SONNET: Key = Key {
    path: "accounts.*.switch_threshold.unified7d_sonnet",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_FABLE: Key = Key {
    path: "accounts.*.switch_threshold.unified7d_fable",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_TOKENS: Key = Key {
    path: "accounts.*.switch_threshold.tokens",
    allowed: RATIO,
    applies: Applies::Reload,
};
const ACCOUNT_THRESHOLD_REQUESTS: Key = Key {
    path: "accounts.*.switch_threshold.requests",
    allowed: RATIO,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_MODELS: Key = Key {
    path: "accounts.*.models",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_ALLOWED_MODELS: Key = Key {
    path: "accounts.*.allowed_models",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_ENDS_AT: Key = Key {
    path: "accounts.*.ends_at",
    allowed: "an ISO 8601 date or date-time, or positive epoch milliseconds",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_MAX_USAGE: Key = Key {
    path: "accounts.*.max_usage",
    allowed: CAP_OR_TABLE,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_DEFAULT: Key = Key {
    path: "accounts.*.max_usage.default",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_FIVE_HOUR: Key = Key {
    path: "accounts.*.max_usage.unified5h",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_WEEKLY: Key = Key {
    path: "accounts.*.max_usage.unified7d",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_SONNET: Key = Key {
    path: "accounts.*.max_usage.unified7d_sonnet",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_FABLE: Key = Key {
    path: "accounts.*.max_usage.unified7d_fable",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_TOKENS: Key = Key {
    path: "accounts.*.max_usage.tokens",
    allowed: CAP,
    applies: Applies::Reload,
};
const ACCOUNT_MAX_USAGE_REQUESTS: Key = Key {
    path: "accounts.*.max_usage.requests",
    allowed: CAP,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_MAX_SPEND: Key = Key {
    path: "accounts.*.max_spend",
    allowed: CAP,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_ALLOW_EXTRA_USAGE: Key = Key {
    path: "accounts.*.allow_extra_usage",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_PREFER_EXTRA_USAGE: Key = Key {
    path: "accounts.*.prefer_extra_usage",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_AUTO_REDEEM_RESET: Key = Key {
    path: "accounts.*.auto_redeem_reset",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_ROUTING: Key = Key {
    path: "accounts.*.routing",
    allowed: "an http://, socks4://, socks4a://, socks5:// or socks5h:// proxy URL",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_UPSTREAM: Key = Key {
    path: "accounts.*.upstream",
    allowed: "an http:// or https:// base URL with no user name, query or fragment",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_MODEL_MAP: Key = Key {
    path: "accounts.*.model_map",
    allowed: "a table mapping requested model names to upstream model names",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_STRIP_REQUEST_FIELDS: Key = Key {
    path: "accounts.*.strip_request_fields",
    allowed: "a list of field names, `cache_control.<subfield>`, or `content.<type>` entries",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_MESSAGE_THREADS: Key = Key {
    path: "accounts.*.message_threads",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT: Key = Key {
    path: "accounts.*.credit",
    allowed: "a table with optional amount, cycle_start, currency, admin_key, refresh_minutes, workspace_id",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_AMOUNT: Key = Key {
    path: "accounts.*.credit.amount",
    allowed: "a positive USD credit amount (omit for pay-as-you-go spend tracking)",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_CURRENCY: Key = Key {
    path: "accounts.*.credit.currency",
    allowed: "\"USD\"",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_CYCLE_START: Key = Key {
    path: "accounts.*.credit.cycle_start",
    allowed: "a calendar date such as \"2026-11-02\" (defaults to the 1st of each UTC month)",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_ADMIN_KEY: Key = Key {
    path: "accounts.*.credit.admin_key",
    allowed: "a non-empty string",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_REFRESH_MINUTES: Key = Key {
    path: "accounts.*.credit.refresh_minutes",
    allowed: "a whole number of minutes from 1 to 1440",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_CREDIT_WORKSPACE_ID: Key = Key {
    path: "accounts.*.credit.workspace_id",
    allowed: "\"auto\", \"default\", or a workspace ID such as \"wrkspc_01AbCd\"",
    applies: Applies::Reload,
};
pub(crate) const ACCOUNT_IMPORT_FROM: Key = Key {
    path: "accounts.*.import_from",
    allowed: "a non-empty path to a Claude Code or Codex credentials file (leading ~ expands)",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_WHEN_PROVIDER: Key = Key {
    path: "profiles.*.when.provider",
    allowed: "\"anthropic\" or \"codex\"",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_WHEN_MODELS: Key = Key {
    path: "profiles.*.when.models",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_ACCOUNTS_PREFER: Key = Key {
    path: "profiles.*.accounts.prefer",
    allowed: "a list of account names",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_ACCOUNTS_ONLY: Key = Key {
    path: "profiles.*.accounts.only",
    allowed: "a list of account names",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_MODEL_ONLY: Key = Key {
    path: "profiles.*.model.only",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_MODEL_NEVER: Key = Key {
    path: "profiles.*.model.never",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_RESERVE_ACCOUNT: Key = Key {
    path: "profiles.*.reserve.account",
    allowed: "an account name",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_RESERVE_MODELS: Key = Key {
    path: "profiles.*.reserve.models",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_RESERVE_OTHERS: Key = Key {
    path: "profiles.*.reserve.others",
    allowed: "\"never\" or \"overflow\"",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_RESERVE_PERMANENT: Key = Key {
    path: "profiles.*.reserve.permanent",
    allowed: BOOLEAN,
    applies: Applies::Reload,
};
pub(crate) const PROFILE_ON_UNAVAILABLE: Key = Key {
    path: "profiles.*.on_unavailable",
    allowed: "\"fail\", \"pool\" or \"wait\"",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_FOR: Key = Key {
    path: "profiles.*.for",
    allowed: "a duration such as \"2h\", \"30m\" or \"7d\"",
    applies: Applies::Reload,
};
pub(crate) const PROFILE_UNTIL: Key = Key {
    path: "profiles.*.until",
    allowed: "\"exit\" or \"cleared\"",
    applies: Applies::Reload,
};
pub(crate) const RULE_NAME: Key = Key {
    path: "rules.name",
    allowed: "a rule name",
    applies: Applies::Reload,
};
pub(crate) const RULE_WHEN_PROVIDER: Key = Key {
    path: "rules.when.provider",
    allowed: "\"anthropic\" or \"codex\"",
    applies: Applies::Reload,
};
pub(crate) const RULE_WHEN_MODELS: Key = Key {
    path: "rules.when.models",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const RULE_ACCOUNTS_PREFER: Key = Key {
    path: "rules.accounts.prefer",
    allowed: "a list of account names",
    applies: Applies::Reload,
};
pub(crate) const RULE_ACCOUNTS_ONLY: Key = Key {
    path: "rules.accounts.only",
    allowed: "a list of account names",
    applies: Applies::Reload,
};
pub(crate) const RULE_MODEL_ONLY: Key = Key {
    path: "rules.model.only",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const RULE_MODEL_NEVER: Key = Key {
    path: "rules.model.never",
    allowed: "a list of model patterns",
    applies: Applies::Reload,
};
pub(crate) const RULE_BUCKET: Key = Key {
    path: "rules.bucket",
    allowed: "\"unified7d_fable\", \"unified7d_sonnet\" or \"unified7d\"",
    applies: Applies::Reload,
};
pub(crate) const RULE_ON_UNAVAILABLE: Key = Key {
    path: "rules.on_unavailable",
    allowed: "\"fail\", \"pool\" or \"wait\"",
    applies: Applies::Reload,
};
pub(crate) const RULE_COLOR: Key = Key {
    path: "rules.color",
    allowed: "\"red\", \"green\", \"yellow\", \"blue\", \"magenta\" or \"cyan\"",
    applies: Applies::Reload,
};
pub(crate) const TEST_UPSTREAM: Key = Key {
    path: "test.upstream",
    allowed: ORIGIN,
    applies: Applies::Restart,
};
pub(crate) const TEST_CODEX_UPSTREAM: Key = Key {
    path: "test.codex_upstream",
    allowed: ORIGIN,
    applies: Applies::Restart,
};
pub(crate) const TEST_CALLBACK_UPSTREAM: Key = Key {
    path: "test.callback_upstream",
    allowed: ORIGIN,
    applies: Applies::Restart,
};
pub(crate) const TEST_SX_API_BASE: Key = Key {
    path: "test.sx_api_base",
    allowed: ORIGIN,
    applies: Applies::Restart,
};
pub(crate) const TEST_COST_REPORT_UPSTREAM: Key = Key {
    path: "test.cost_report_upstream",
    allowed: ORIGIN,
    applies: Applies::Restart,
};
pub(crate) const TEST_LOOPBACK: Key = Key {
    path: "test.allow_loopback",
    allowed: BOOLEAN,
    applies: Applies::Restart,
};
pub(crate) const TEST_TOKEN_ENDPOINT: Key = Key {
    path: "test.token_endpoint",
    allowed: ADDRESS,
    applies: Applies::Restart,
};
pub(crate) const TEST_CODEX_TOKEN_ENDPOINT: Key = Key {
    path: "test.codex_token_endpoint",
    allowed: ADDRESS,
    applies: Applies::Restart,
};
pub(crate) const TEST_SEED: Key = Key {
    path: "test.seed",
    allowed: "an absolute path to a seed file",
    applies: Applies::Restart,
};
pub(crate) const TEST_KEYCHAIN_BINARY: Key = Key {
    path: "test.keychain_binary",
    allowed: "an absolute path to a keychain binary",
    applies: Applies::Restart,
};

/// A threshold table's entries, in the order `default`, the 5-hour bucket,
/// the shared weekly bucket, Sonnet's, Fable's, API-key `tokens`, and API-key
/// `requests`.
pub(crate) const POOL_ENTRIES: [&Key; 7] = [
    &POOL_THRESHOLD_DEFAULT,
    &POOL_THRESHOLD_FIVE_HOUR,
    &POOL_THRESHOLD_WEEKLY,
    &POOL_THRESHOLD_SONNET,
    &POOL_THRESHOLD_FABLE,
    &POOL_THRESHOLD_TOKENS,
    &POOL_THRESHOLD_REQUESTS,
];
/// An account's threshold table, in the order of [`POOL_ENTRIES`].
pub(crate) const ACCOUNT_ENTRIES: [&Key; 7] = [
    &ACCOUNT_THRESHOLD_DEFAULT,
    &ACCOUNT_THRESHOLD_FIVE_HOUR,
    &ACCOUNT_THRESHOLD_WEEKLY,
    &ACCOUNT_THRESHOLD_SONNET,
    &ACCOUNT_THRESHOLD_FABLE,
    &ACCOUNT_THRESHOLD_TOKENS,
    &ACCOUNT_THRESHOLD_REQUESTS,
];
/// An account's `max_usage` table: `default`, 5h, weekly, Sonnet, Fable,
/// API-key `tokens`, and API-key `requests`.
pub(crate) const ACCOUNT_MAX_USAGE_ENTRIES: [&Key; 7] = [
    &ACCOUNT_MAX_USAGE_DEFAULT,
    &ACCOUNT_MAX_USAGE_FIVE_HOUR,
    &ACCOUNT_MAX_USAGE_WEEKLY,
    &ACCOUNT_MAX_USAGE_SONNET,
    &ACCOUNT_MAX_USAGE_FABLE,
    &ACCOUNT_MAX_USAGE_TOKENS,
    &ACCOUNT_MAX_USAGE_REQUESTS,
];

/// Every key, in the order the crate's documentation lists them.
pub(crate) const KEYS: [&Key; 183] = [
    &TESTING,
    &POOL_THRESHOLD,
    &POOL_THRESHOLD_DEFAULT,
    &POOL_THRESHOLD_FIVE_HOUR,
    &POOL_THRESHOLD_WEEKLY,
    &POOL_THRESHOLD_SONNET,
    &POOL_THRESHOLD_FABLE,
    &POOL_THRESHOLD_TOKENS,
    &POOL_THRESHOLD_REQUESTS,
    &HOLD_SECONDS,
    &PREFER_SOONEST,
    &SWITCH_ON_RESET,
    &ADVISOR,
    &RAMP_ENABLED,
    &RAMP_START,
    &RAMP_STEP,
    &RAMP_STEP_MS,
    &RAMP_WINDOW_MS,
    &MAX_HELD,
    &RESERVATION_IDLE_SECONDS,
    &RULE_IDLE_DAYS,
    &DECISION_RETENTION_DAYS,
    &USAGE_RETENTION_DAYS,
    &QUOTA_PROBE_SECONDS,
    &PROBE_DISABLED_ACCOUNTS,
    &POOL_COMPACT_BEFORE_SWITCH,
    &POOL_COMPACT_ENABLED,
    &POOL_COMPACT_MARGIN,
    &POOL_COMPACT_MIN_BODY_BYTES,
    &POOL_COMPACT_COOLDOWN_SECONDS,
    &DISTRIBUTE_SESSIONS,
    &PERSIST_SESSION_AFFINITY,
    &ADAPTIVE_MAX_SAMPLE_AGE_MS,
    &ADAPTIVE_LOOKAHEAD_MS,
    &ADAPTIVE_BURN_WINDOW_MS,
    &ADAPTIVE_BURN_ALPHA,
    &ADAPTIVE_MIN_RESERVE,
    &ADAPTIVE_MAX_RESERVE,
    &ADAPTIVE_INITIAL_BURN_RATE,
    &ADAPTIVE_INITIAL_CONC_CAP,
    &ADAPTIVE_MIN_CONC_CAP,
    &ADAPTIVE_MAX_CONC_CAP,
    &ADAPTIVE_CONC_BACKOFF,
    &ADAPTIVE_CONC_BACKOFF_TO,
    &ADAPTIVE_CONC_GROWTH,
    &ADAPTIVE_MAX_BURN_BOOST,
    &ADAPTIVE_SCORING,
    &ADAPTIVE_PRESSURE_FIVE_HOUR,
    &ADAPTIVE_FIVE_HOUR_SOFT_MARGIN,
    &EXPIRY_ENABLED,
    &EXPIRY_TOLERANCE,
    &EXPIRY_PREEMPT,
    &EXPIRY_RECLAIM_HOURS,
    &EXPIRY_RECLAIM_ACROSS_ORGS,
    &WARMUP_SECONDS,
    &WARMUP_SCHEDULE_MODE,
    &WARMUP_SCHEDULE_RESET_TIME,
    &WARMUP_SCHEDULE_TIMEZONE,
    &WARMUP_SCHEDULE_ANCHOR_RESET_AT,
    &AUTO_REDEEM_RESETS,
    &AUTO_REDEEM_MIN_DAYS_TO_RESET,
    &AUTO_REDEEM_MAX_SHARE,
    &AUTO_REDEEM_MAX_PER_DAY,
    &SESSION_ADVICE_ENABLED,
    &SESSION_ADVICE_MAX_CONTEXT_TOKENS,
    &SESSION_ADVICE_COOLDOWN_MINUTES,
    &SESSION_ADVICE_ASK,
    &PORT,
    &HOST,
    &CLIENT_MODE,
    &TERMINAL_ONLY,
    &HTTP1_ONLY,
    &MAX_BODY,
    &EVENT_LOGGING,
    &FORWARD_COOKIES,
    &STRIP_OVERAGE_HEADERS,
    &STRIP_ORG_HEADER,
    &POOL_QUOTA_HEADERS,
    &HEADERS_TIMEOUT,
    &BODY_TIMEOUT,
    &MAX_SOCKETS,
    &MAX_QUEUE,
    &QUEUE_TIMEOUT,
    &SESSION_TITLES,
    &SESSION_TITLES_WIDTH,
    &SESSION_TITLES_PROJECTS_DIR,
    &DRAIN_TIMEOUT_SECONDS,
    &PROXY_API_KEY,
    &PROXY_TRUST_LOOPBACK,
    &CLIENT_KEY_NAME,
    &CLIENT_KEY_SECRET,
    &CLIENT_KEY_SCOPE,
    &CLIENT_KEY_WEEKLY_USD,
    &USAGE_DIMENSION_NAME,
    &USAGE_DIMENSION_HEADER,
    &PROXY_LOG_DIR,
    &PROXY_LOG_LEVEL,
    &PROXY_LOG_MAX_BODY_BYTES,
    &PROXY_LOG_RETENTION_HOURS,
    &PROXY_CLIPROXY_API,
    &PROXY_UPSTREAM_PROXY,
    &PROXY_NO_PROXY,
    &PROXY_UPSTREAM,
    &PROXY_MESSAGE_THREADS,
    &PROXY_SYNTHESIZE_QUOTA_HEADERS,
    &SX_API_KEY,
    &SX_MODE,
    &CONTROL_ENABLED,
    &CONTROL_HOST,
    &CONTROL_PORT,
    &QUOTA_BAR_PERCENT,
    &QUOTA_BAR_STRETCH,
    &ACCOUNT_SORT,
    &PRIORITY,
    &DISPLAY_ORDER,
    &ACCOUNT_THRESHOLD,
    &ACCOUNT_THRESHOLD_DEFAULT,
    &ACCOUNT_THRESHOLD_FIVE_HOUR,
    &ACCOUNT_THRESHOLD_WEEKLY,
    &ACCOUNT_THRESHOLD_SONNET,
    &ACCOUNT_THRESHOLD_FABLE,
    &ACCOUNT_THRESHOLD_TOKENS,
    &ACCOUNT_THRESHOLD_REQUESTS,
    &ACCOUNT_MODELS,
    &ACCOUNT_ALLOWED_MODELS,
    &ACCOUNT_ENDS_AT,
    &ACCOUNT_MAX_USAGE,
    &ACCOUNT_MAX_USAGE_DEFAULT,
    &ACCOUNT_MAX_USAGE_FIVE_HOUR,
    &ACCOUNT_MAX_USAGE_WEEKLY,
    &ACCOUNT_MAX_USAGE_SONNET,
    &ACCOUNT_MAX_USAGE_FABLE,
    &ACCOUNT_MAX_USAGE_TOKENS,
    &ACCOUNT_MAX_USAGE_REQUESTS,
    &ACCOUNT_MAX_SPEND,
    &ACCOUNT_ALLOW_EXTRA_USAGE,
    &ACCOUNT_PREFER_EXTRA_USAGE,
    &ACCOUNT_AUTO_REDEEM_RESET,
    &ACCOUNT_ROUTING,
    &ACCOUNT_UPSTREAM,
    &ACCOUNT_MODEL_MAP,
    &ACCOUNT_STRIP_REQUEST_FIELDS,
    &ACCOUNT_MESSAGE_THREADS,
    &ACCOUNT_CREDIT_AMOUNT,
    &ACCOUNT_CREDIT_CURRENCY,
    &ACCOUNT_CREDIT_CYCLE_START,
    &ACCOUNT_CREDIT_ADMIN_KEY,
    &ACCOUNT_CREDIT_REFRESH_MINUTES,
    &ACCOUNT_CREDIT_WORKSPACE_ID,
    &ACCOUNT_IMPORT_FROM,
    &PROFILE_WHEN_PROVIDER,
    &PROFILE_WHEN_MODELS,
    &PROFILE_ACCOUNTS_PREFER,
    &PROFILE_ACCOUNTS_ONLY,
    &PROFILE_MODEL_ONLY,
    &PROFILE_MODEL_NEVER,
    &PROFILE_RESERVE_ACCOUNT,
    &PROFILE_RESERVE_MODELS,
    &PROFILE_RESERVE_OTHERS,
    &PROFILE_RESERVE_PERMANENT,
    &PROFILE_ON_UNAVAILABLE,
    &PROFILE_FOR,
    &PROFILE_UNTIL,
    &RULE_NAME,
    &RULE_WHEN_PROVIDER,
    &RULE_WHEN_MODELS,
    &RULE_ACCOUNTS_PREFER,
    &RULE_ACCOUNTS_ONLY,
    &RULE_MODEL_ONLY,
    &RULE_MODEL_NEVER,
    &RULE_BUCKET,
    &RULE_ON_UNAVAILABLE,
    &RULE_COLOR,
    &TEST_UPSTREAM,
    &TEST_CODEX_UPSTREAM,
    &TEST_CALLBACK_UPSTREAM,
    &TEST_SX_API_BASE,
    &TEST_COST_REPORT_UPSTREAM,
    &TEST_LOOPBACK,
    &TEST_TOKEN_ENDPOINT,
    &TEST_CODEX_TOKEN_ENDPOINT,
    &TEST_SEED,
    &TEST_KEYCHAIN_BINARY,
];

/// `pattern` as a person reads it, with `account`'s name in place of `*`.
/// A name is written as TOML writes a key, quoted and escaped when it is not
/// bare, so a name with a control character prints as an escape.
pub(crate) fn shown(pattern: &str, account: Option<&str>) -> String {
    match account {
        Some(name) => pattern.replacen('*', &quoted(name), 1),
        None => pattern.to_owned(),
    }
}

/// Returns whether `c` is a C0/C1 control, Unicode format (`Cf`), private-use
/// (`Co`), or noncharacter scalar that must be escaped in rendered TOML keys.
fn is_unsafe_key_char(c: char) -> bool {
    let code = u32::from(c);
    let noncharacter = (0xFDD0..=0xFDEF).contains(&code) || code & 0xFFFE == 0xFFFE;
    c.is_control()
        || noncharacter
        || FORMAT_AND_PRIVATE_USE
            .iter()
            .any(|&(low, high)| (low..=high).contains(&code))
}

/// `text` cut to at most `max` bytes on a UTF-8 character boundary.
fn truncate_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        text
    } else {
        text.get(..text.floor_char_boundary(max)).unwrap_or(text)
    }
}

/// `key` as TOML writes it, with C0/C1 controls, format (`Cf`), private-use
/// (`Co`) characters and noncharacters escaped as `\uXXXX` / `\UXXXXXXXX`.
pub(crate) fn quoted(key: &str) -> String {
    if !key.chars().any(is_unsafe_key_char) {
        return toml_edit::Key::new(key).display_repr().into_owned();
    }
    let mut out = String::with_capacity(key.len() + 2);
    out.push('"');
    for c in key.chars() {
        write_escaped(&mut out, c);
    }
    out.push('"');
    out
}

/// `key` as TOML writes it, cut to [`MAX_KEY_BYTES`] bytes with `...` when
/// longer so error output stays bounded.
pub(crate) fn quoted_bounded(key: &str) -> String {
    if key.len() <= MAX_KEY_BYTES {
        return quoted(key);
    }
    quoted_truncated(key)
}

/// `key` cut to at most [`MAX_KEY_BYTES`] bytes, followed by `...`, and
/// quoted as TOML writes a key.
pub(crate) fn quoted_truncated(key: &str) -> String {
    let prefix = truncate_bytes(key, MAX_KEY_BYTES);
    let mut capped = String::with_capacity(prefix.len() + 3);
    capped.push_str(prefix);
    capped.push_str("...");
    quoted(&capped)
}

fn write_escaped(out: &mut String, c: char) {
    match c {
        '"' => out.push_str("\\\""),
        '\\' => out.push_str("\\\\"),
        '\u{08}' => out.push_str("\\b"),
        '\t' => out.push_str("\\t"),
        '\n' => out.push_str("\\n"),
        '\u{0C}' => out.push_str("\\f"),
        '\r' => out.push_str("\\r"),
        c if is_unsafe_key_char(c) => write_unicode_escape(out, c),
        c => out.push(c),
    }
}

fn write_unicode_escape(out: &mut String, c: char) {
    let code = u32::from(c);
    if code <= 0xFFFF {
        let _ = write!(out, "\\u{code:04X}");
    } else {
        let _ = write!(out, "\\U{code:08X}");
    }
}

/// `section` with `key` after it, as a person reads it.
pub(crate) fn below(section: &str, key: &str) -> String {
    if section.is_empty() {
        quoted_bounded(key)
    } else {
        format!("{section}.{}", quoted_bounded(key))
    }
}

/// The names the table at `section` may hold, in the order of [`KEYS`]. The
/// root is `""`, and the accounts table holds `*`, any name.
pub(crate) fn children(section: &str) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for key in KEYS {
        let rest = if section.is_empty() {
            Some(key.path)
        } else {
            key.path
                .strip_prefix(section)
                .and_then(|rest| rest.strip_prefix('.'))
        };
        let name = rest.and_then(|rest| rest.split('.').next());
        if let Some(name) = name.filter(|name| !names.contains(name)) {
            names.push(name);
        }
    }
    names
}

/// The name in `known` nearest to `name` by edit distance, the first of those
/// as near. `name` is capped to [`MAX_KEY_BYTES`] bytes and compared in snake
/// case.
pub(crate) fn nearest(name: &str, known: &[&'static str]) -> Option<&'static str> {
    let name = snake_case(truncate_bytes(name, MAX_KEY_BYTES));
    known
        .iter()
        .copied()
        .min_by_key(|candidate| distance(&name, candidate))
}

/// `name` in lower case, with an underscore where a capital follows a lower
/// case letter or a digit, and in place of a space or a hyphen.
fn snake_case(name: &str) -> String {
    let mut snake = String::with_capacity(name.len() + 4);
    let mut after_word = false;
    for c in name.chars() {
        if c.is_uppercase() && after_word {
            snake.push('_');
        }
        after_word = c.is_lowercase() || c.is_ascii_digit();
        match c {
            ' ' | '-' => snake.push('_'),
            _ => snake.extend(c.to_lowercase()),
        }
    }
    snake
}

/// Levenshtein's distance between `a` and `b`, counted in characters.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current: Vec<usize> = Vec::with_capacity(b.len() + 1);
    for (i, left) in a.chars().enumerate() {
        current.clear();
        current.push(i + 1);
        for (j, right) in b.iter().enumerate() {
            let replace = previous[j] + usize::from(left != *right);
            let delete = previous[j + 1] + 1;
            let insert = current[j] + 1;
            current.push(replace.min(delete).min(insert));
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Error};

    /// A value other than the default for each key, as TOML.
    const SAMPLES: [(&str, &str); 183] = [
        ("testing", "true"),
        ("pool.switch_threshold", "0.9"),
        ("pool.switch_threshold.default", "0.9"),
        ("pool.switch_threshold.unified5h", "0.9"),
        ("pool.switch_threshold.unified7d", "0.9"),
        ("pool.switch_threshold.unified7d_sonnet", "0.9"),
        ("pool.switch_threshold.unified7d_fable", "0.9"),
        ("pool.switch_threshold.tokens", "0.9"),
        ("pool.switch_threshold.requests", "0.9"),
        ("pool.hold_seconds", "3600"),
        ("pool.prefer_soonest_weekly_reset", "true"),
        ("pool.switch_on_session_reset", "false"),
        ("pool.advisor_eligibility", "\"prefer\""),
        ("pool.storm_ramp.enabled", "false"),
        ("pool.storm_ramp.start", "2.5"),
        ("pool.storm_ramp.step", "2"),
        ("pool.storm_ramp.step_ms", "100"),
        ("pool.storm_ramp.window_ms", "60000"),
        ("pool.max_held", "64"),
        ("pool.reservation_idle_seconds", "3600"),
        ("pool.rule_idle_days", "14"),
        ("pool.decision_retention_days", "30"),
        ("pool.usage_retention_days", "180"),
        ("pool.quota_probe_seconds", "600"),
        ("pool.probe_disabled_accounts", "true"),
        ("pool.compact_before_switch", "true"),
        ("pool.compact_before_switch.enabled", "true"),
        ("pool.compact_before_switch.margin", "0.06"),
        ("pool.compact_before_switch.min_body_bytes", "200000"),
        ("pool.compact_before_switch.cooldown_seconds", "600"),
        ("pool.distribute_sessions", "\"adaptive\""),
        ("pool.persist_session_affinity", "true"),
        ("pool.adaptive_distribution.max_sample_age_ms", "600000"),
        ("pool.adaptive_distribution.lookahead_ms", "1200000"),
        ("pool.adaptive_distribution.burn_window_ms", "240000"),
        ("pool.adaptive_distribution.burn_alpha", "0.4"),
        ("pool.adaptive_distribution.min_reserve", "0.02"),
        ("pool.adaptive_distribution.max_reserve", "0.25"),
        ("pool.adaptive_distribution.initial_burn_rate", "0.00002"),
        ("pool.adaptive_distribution.initial_conc_cap", "8"),
        ("pool.adaptive_distribution.min_conc_cap", "2"),
        ("pool.adaptive_distribution.max_conc_cap", "32"),
        ("pool.adaptive_distribution.conc_backoff", "0.6"),
        ("pool.adaptive_distribution.conc_backoff_to", "0.8"),
        ("pool.adaptive_distribution.conc_growth", "0.1"),
        ("pool.adaptive_distribution.max_burn_boost", "5"),
        ("pool.adaptive_distribution.scoring", "\"pressure\""),
        ("pool.adaptive_distribution.pressure_five_hour", "true"),
        ("pool.adaptive_distribution.five_hour_soft_margin", "0.1"),
        ("pool.expiry_routing.enabled", "true"),
        ("pool.expiry_routing.tolerance", "2.0"),
        ("pool.expiry_routing.preempt", "false"),
        ("pool.expiry_routing.reclaim_hours", "12"),
        ("pool.expiry_routing.reclaim_across_organizations", "true"),
        ("pool.warmup_seconds", "300"),
        ("pool.warmup_schedule.mode", "\"rolling\""),
        ("pool.warmup_schedule.reset_time", "\"14:00\""),
        ("pool.warmup_schedule.timezone", "\"UTC\""),
        (
            "pool.warmup_schedule.anchor_reset_at",
            "\"2026-12-02T14:00:00.000Z\"",
        ),
        ("pool.auto_redeem_resets", "true"),
        ("pool.auto_redeem_min_days_to_reset", "2.5"),
        ("pool.auto_redeem_max_share", "0.5"),
        ("pool.auto_redeem_max_per_day", "2"),
        ("pool.session_advice.enabled", "true"),
        ("pool.session_advice.max_context_tokens", "200000"),
        ("pool.session_advice.cooldown_minutes", "30"),
        ("pool.session_advice.ask", "true"),
        ("proxy.port", "0"),
        ("proxy.host", "\"::1\""),
        ("proxy.default_client_mode", "\"base-url\""),
        ("proxy.terminal_only", "true"),
        ("proxy.http1_only", "true"),
        ("proxy.max_body_bytes", "0"),
        ("proxy.event_logging", "\"block\""),
        ("proxy.forward_cookies", "true"),
        ("proxy.strip_overage_headers", "false"),
        ("proxy.strip_org_header", "false"),
        ("proxy.pool_quota_headers", "true"),
        ("proxy.upstream_headers_timeout_ms", "1000"),
        ("proxy.upstream_body_timeout_ms", "1000"),
        ("proxy.upstream_max_sockets", "4"),
        ("proxy.upstream_max_queue", "0"),
        ("proxy.upstream_queue_timeout_ms", "100"),
        ("proxy.session_titles.enabled", "false"),
        ("proxy.session_titles.width", "24"),
        ("proxy.session_titles.projects_dir", "\"/var/tmp/projects\""),
        ("proxy.drain_timeout_seconds", "30"),
        ("proxy.api_key", "\"tug-operator-key\""),
        ("proxy.trust_loopback", "false"),
        ("proxy.client_keys.name", "\"laptop\""),
        ("proxy.client_keys.key", "\"tug-client-key\""),
        ("proxy.client_keys.scope", "\"inference\""),
        ("proxy.client_keys.weekly_usd", "25.5"),
        ("proxy.usage_dimensions.name", "\"project\""),
        ("proxy.usage_dimensions.header", "\"x-project\""),
        ("proxy.log_dir", "\"/var/tmp/tug-logs\""),
        ("proxy.log_level", "\"headers\""),
        ("proxy.log_max_body_bytes", "0"),
        ("proxy.log_retention_hours", "24"),
        ("proxy.cliproxy_api", "\"read\""),
        ("proxy.upstream_proxy", "\"http://127.0.0.1:8080\""),
        ("proxy.no_proxy", "\"localhost,.internal\""),
        ("proxy.upstream", "\"https://gateway.example/anthropic\""),
        ("proxy.message_threads", "true"),
        ("proxy.synthesize_quota_headers", "true"),
        ("sx.api_key", "\"sx-test-key\""),
        ("sx.mode", "\"429\""),
        ("control.enabled", "true"),
        ("control.host", "\"::1\""),
        ("control.port", "0"),
        ("display.quota_bar_percent", "true"),
        ("display.quota_bar_stretch", "false"),
        ("display.account_sort", "\"weekly-reset\""),
        ("accounts.*.priority", "-1"),
        ("accounts.*.display_order", "3"),
        ("accounts.*.switch_threshold", "0.5"),
        ("accounts.*.switch_threshold.default", "0.5"),
        ("accounts.*.switch_threshold.unified5h", "0.5"),
        ("accounts.*.switch_threshold.unified7d", "0.5"),
        ("accounts.*.switch_threshold.unified7d_sonnet", "0.5"),
        ("accounts.*.switch_threshold.unified7d_fable", "0.5"),
        ("accounts.*.switch_threshold.tokens", "0.5"),
        ("accounts.*.switch_threshold.requests", "0.5"),
        ("accounts.*.models", "[\"*fable*\"]"),
        ("accounts.*.allowed_models", "[\"*fable*\"]"),
        ("accounts.*.ends_at", "\"2026-12-31\""),
        ("accounts.*.max_usage", "0.8"),
        ("accounts.*.max_usage.default", "0.8"),
        ("accounts.*.max_usage.unified5h", "0.8"),
        ("accounts.*.max_usage.unified7d", "0.8"),
        ("accounts.*.max_usage.unified7d_sonnet", "0.8"),
        ("accounts.*.max_usage.unified7d_fable", "0.8"),
        ("accounts.*.max_usage.tokens", "0.8"),
        ("accounts.*.max_usage.requests", "0.8"),
        ("accounts.*.max_spend", "25"),
        ("accounts.*.allow_extra_usage", "true"),
        ("accounts.*.prefer_extra_usage", "true"),
        ("accounts.*.auto_redeem_reset", "false"),
        ("accounts.*.routing", "\"socks5://127.0.0.1:1080\""),
        (
            "accounts.*.upstream",
            "\"https://gateway.example/anthropic\"",
        ),
        ("accounts.*.model_map", "{ \"model-a\" = \"model-b\" }"),
        (
            "accounts.*.strip_request_fields",
            "[\"context_management\"]",
        ),
        ("accounts.*.message_threads", "true"),
        ("accounts.*.credit.amount", "200"),
        ("accounts.*.credit.currency", "\"USD\""),
        ("accounts.*.credit.cycle_start", "\"2026-11-02\""),
        ("accounts.*.credit.admin_key", "\"sk-ant-admin-test\""),
        ("accounts.*.credit.refresh_minutes", "30"),
        ("accounts.*.credit.workspace_id", "\"auto\""),
        ("accounts.*.import_from", "\"~/.claude/.credentials.json\""),
        ("profiles.*.when.provider", "\"codex\""),
        ("profiles.*.when.models", "[\"*fable*\"]"),
        ("profiles.*.accounts.prefer", "[\"work\"]"),
        ("profiles.*.accounts.only", "[\"work\"]"),
        ("profiles.*.model.only", "[\"*opus*\"]"),
        ("profiles.*.model.never", "[\"*fable*\"]"),
        ("profiles.*.reserve.account", "\"work\""),
        ("profiles.*.reserve.models", "[\"*fable*\"]"),
        ("profiles.*.reserve.others", "\"overflow\""),
        ("profiles.*.reserve.permanent", "true"),
        ("profiles.*.on_unavailable", "\"wait\""),
        ("profiles.*.for", "\"2h\""),
        ("profiles.*.until", "\"cleared\""),
        ("rules.name", "\"fable-only\""),
        ("rules.when.provider", "\"codex\""),
        ("rules.when.models", "[\"*fable*\"]"),
        ("rules.accounts.prefer", "[\"work\"]"),
        ("rules.accounts.only", "[\"work\"]"),
        ("rules.model.only", "[\"*opus*\"]"),
        ("rules.model.never", "[\"*fable*\"]"),
        ("rules.bucket", "\"unified7d_fable\""),
        ("rules.on_unavailable", "\"fail\""),
        ("rules.color", "\"cyan\""),
        ("test.upstream", "\"http://127.0.0.1:8080\""),
        ("test.codex_upstream", "\"http://127.0.0.1:8081\""),
        ("test.callback_upstream", "\"http://127.0.0.1:8082\""),
        ("test.sx_api_base", "\"http://127.0.0.1:8083\""),
        ("test.cost_report_upstream", "\"http://127.0.0.1:8084\""),
        ("test.allow_loopback", "true"),
        ("test.token_endpoint", "\"https://localhost:9/token\""),
        (
            "test.codex_token_endpoint",
            "\"https://localhost:9/codex-token\"",
        ),
        ("test.seed", "\"/var/tmp/seed.json\""),
        ("test.keychain_binary", "\"/var/tmp/security\""),
    ];

    fn credit_file_setting(sub: &str, value: &str) -> String {
        match sub {
            "amount" => {
                format!("[accounts.work.credit]\namount = {value}\ncycle_start = \"2026-11-02\"\n")
            }
            "cycle_start" => {
                format!("[accounts.work.credit]\namount = 200\ncycle_start = {value}\n")
            }
            _ => format!(
                "[accounts.work.credit]\namount = 200\ncycle_start = \"2026-11-02\"\n{sub} = {value}\n"
            ),
        }
    }

    /// The file that sets `path` to `value` and nothing else, with
    /// `testing = true` for a setting that needs it. An account's or profile's
    /// key is set for `work`.
    fn file_setting(path: &str, value: &str) -> String {
        if let Some(rest) = path.strip_prefix("rules.") {
            let body = match rest {
                "model.only" => format!("when.provider = \"anthropic\"\nmodel.only = {value}\n"),
                "accounts.only" | "accounts.prefer" | "model.never" | "bucket" => {
                    format!("{rest} = {value}\n")
                }
                other => format!("accounts.only = [\"work\"]\n{other} = {value}\n"),
            };
            return format!("[[rules]]\n{body}");
        }
        if let Some(rest) = path.strip_prefix("proxy.client_keys.") {
            return match rest {
                "name" => format!("[[proxy.client_keys]]\nname = {value}\nkey = \"k\"\n"),
                "key" => format!("[[proxy.client_keys]]\nname = \"laptop\"\nkey = {value}\n"),
                other => format!(
                    "[[proxy.client_keys]]\nname = \"laptop\"\nkey = \"k\"\n{other} = {value}\n"
                ),
            };
        }
        if let Some(rest) = path.strip_prefix("proxy.usage_dimensions.") {
            return match rest {
                "name" => {
                    format!("[[proxy.usage_dimensions]]\nname = {value}\nheader = \"x-project\"\n")
                }
                "header" => {
                    format!("[[proxy.usage_dimensions]]\nname = \"project\"\nheader = {value}\n")
                }
                other => format!(
                    "[[proxy.usage_dimensions]]\nname = \"project\"\nheader = \"x-project\"\n{other} = {value}\n"
                ),
            };
        }
        let path = path.replace('*', "work");
        if let Some(sub) = path.strip_prefix("pool.warmup_schedule.") {
            return match sub {
                "mode" | "anchor_reset_at" => {
                    "[pool.warmup_schedule]\nmode = \"rolling\"\nreset_time = \"14:00\"\ntimezone = \"UTC\"\nanchor_reset_at = \"2026-12-02T14:00:00.000Z\"\n".to_owned()
                }
                "reset_time" => format!(
                    "[pool.warmup_schedule]\nreset_time = {value}\ntimezone = \"UTC\"\n"
                ),
                "timezone" => format!(
                    "[pool.warmup_schedule]\nreset_time = \"14:00\"\ntimezone = {value}\n"
                ),
                _ => format!("[pool.warmup_schedule]\n{sub} = {value}\n"),
            };
        }
        if let Some(sub) = path.strip_prefix("accounts.work.credit.") {
            return credit_file_setting(sub, value);
        }
        if let Some(sub) = path.strip_prefix("profiles.work.reserve.")
            && sub != "account"
        {
            return format!("[profiles.work.reserve]\naccount = \"work\"\n{sub} = {value}\n");
        }
        let file = match path.rsplit_once('.') {
            Some((table, key)) => format!("[{table}]\n{key} = {value}\n"),
            None => format!("{path} = {value}\n"),
        };
        if path.starts_with("test.") {
            format!("testing = true\n{file}")
        } else {
            file
        }
    }

    /// The file `path`'s setting is compared against: one with the defaults,
    /// apart from `testing = true` for a setting that needs it.
    fn base(path: &str) -> Config {
        let text = if path.starts_with("test.") {
            "testing = true\n"
        } else {
            ""
        };
        text.parse().unwrap()
    }

    /// The setting a change of `path` is reported as: a threshold's entry is
    /// reported as the threshold, a profile's fields as the profile, and a
    /// standing rule's fields as `rules`.
    fn reported(path: &str) -> String {
        if path.starts_with("rules.") {
            return "rules".to_owned();
        }
        if path.starts_with("proxy.client_keys.") {
            return "proxy.client_keys".to_owned();
        }
        if path.starts_with("proxy.usage_dimensions.") {
            return "proxy.usage_dimensions".to_owned();
        }
        let path = path.replace('*', "work");
        if path.starts_with("profiles.work.") {
            return "profiles.work".to_owned();
        }
        match path.rsplit_once('.') {
            Some((parent, _))
                if parent.ends_with("switch_threshold")
                    || parent.ends_with("compact_before_switch")
                    || parent.ends_with("warmup_schedule")
                    || parent.ends_with("max_usage")
                    || parent.ends_with(".credit") =>
            {
                parent.to_owned()
            }
            Some(_) | None => path,
        }
    }

    fn word(applies: Applies) -> &'static str {
        match applies {
            Applies::Reload => "reload",
            Applies::Restart => "restart",
        }
    }

    #[test]
    fn the_crates_documentation_lists_every_key_as_the_table_does() {
        // The columns of the key, what it may hold and when it takes
        // effect. The default column is prose alone.
        let documented: Vec<[String; 3]> = include_str!("lib.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("//! "))
            .filter(|line| line.starts_with("| `"))
            .map(|row| {
                let cells: Vec<&str> = row.split('|').map(str::trim).collect();
                [cells[1], cells[2], cells[4]].map(str::to_owned)
            })
            .collect();
        let table: Vec<[String; 3]> = KEYS
            .iter()
            .map(|key| {
                [
                    format!("`{}`", key.path),
                    key.allowed.to_owned(),
                    word(key.applies).to_owned(),
                ]
            })
            .collect();
        assert_eq!(documented, table);
    }

    #[test]
    fn every_key_in_the_list_parses_and_is_reported_as_its_own_change() {
        let sampled: Vec<&str> = SAMPLES.iter().map(|(path, _)| *path).collect();
        let listed: Vec<&str> = KEYS.iter().map(|key| key.path).collect();
        assert_eq!(sampled, listed);
        for (key, (path, value)) in KEYS.iter().zip(SAMPLES) {
            let text = file_setting(path, value);
            let config: Config = text
                .parse()
                .unwrap_or_else(|error| panic!("{text}: {error}"));
            let changes = base(path).diff(&config);
            let keys: Vec<(&str, Applies)> = changes
                .iter()
                .map(|change| (change.key(), change.applies()))
                .collect();
            assert_eq!(keys, [(reported(path).as_str(), key.applies)], "{text}");
        }
    }

    fn nonsense_doc_for(table: &str) -> String {
        match table {
            "" => "nonsense = 1\n".to_owned(),
            "test" => "testing = true\n[test]\nnonsense = 1\n".to_owned(),
            "rules" => "[[rules]]\nnonsense = 1\n".to_owned(),
            "proxy.client_keys" => "[[proxy.client_keys]]\nnonsense = 1\n".to_owned(),
            "proxy.usage_dimensions" => "[[proxy.usage_dimensions]]\nnonsense = 1\n".to_owned(),
            other if other.starts_with("rules.") => {
                let sub = &other["rules.".len()..];
                format!("[[rules]]\n{sub} = {{ nonsense = 1 }}\n")
            }
            _ => format!("[{table}]\nnonsense = 1\n"),
        }
    }

    #[test]
    fn the_parser_knows_no_key_outside_the_list() {
        let mut sections = vec![String::new()];
        for key in KEYS {
            let parts: Vec<&str> = key.path.split('.').collect();
            for end in 1..parts.len() {
                let section = parts[..end].join(".");
                if !sections.contains(&section) {
                    sections.push(section);
                }
            }
        }
        // Every key of `accounts` and `profiles` is a user-chosen name.
        sections.retain(|section| section != "accounts" && section != "profiles");
        assert_eq!(sections.len(), 30);
        for section in sections {
            let table = section.replace('*', "work");
            let text = nonsense_doc_for(&table);
            let key = if table.is_empty() {
                "nonsense".to_owned()
            } else {
                format!("{table}.nonsense")
            };
            match text.parse::<Config>() {
                Err(Error::UnknownKey { key: unknown, .. }) => assert_eq!(unknown.to_string(), key),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_nearest_known_key_is_the_one_fewest_edits_away() {
        assert_eq!(distance("kitten", "sitting"), 3);
        assert_eq!(distance("", "pool"), 4);
        let pool = children("pool");
        assert_eq!(nearest("hold_second", &pool), Some("hold_seconds"));
        assert_eq!(nearest("storm", &pool), Some("storm_ramp"));
        assert_eq!(nearest("switchThreshold", &pool), Some("switch_threshold"));
        assert_eq!(nearest("anything", &[]), None);
        assert_eq!(snake_case("unified7dFable"), "unified7d_fable");
        assert_eq!(snake_case("Max-Body bytes"), "max_body_bytes");
    }

    #[test]
    fn a_name_in_a_path_is_written_as_toml_writes_a_key() {
        assert_eq!(
            shown("accounts.*.priority", Some("work")),
            "accounts.work.priority"
        );
        assert_eq!(shown("accounts.*", Some("my work")), "accounts.\"my work\"");
        assert_eq!(shown("accounts.*", Some("a.b")), "accounts.\"a.b\"");
        assert_eq!(
            shown("accounts.*", Some("red\u{1b}[31m")),
            "accounts.\"red\\u001B[31m\""
        );
    }

    #[test]
    fn c1_controls_format_private_use_and_noncharacters_are_toml_escaped() {
        let cases = [
            // C1 controls (U+0080..=U+009F)
            ("a\u{0085}b", "\"a\\u0085b\""),
            ("a\u{009B}31m", "\"a\\u009B31m\""),
            // Bidi / Unicode Cf format characters (BMP and supplementary)
            ("a\u{202E}b", "\"a\\u202Eb\""),
            ("a\u{2066}b\u{2069}", "\"a\\u2066b\\u2069\""),
            ("a\u{200B}\u{FEFF}", "\"a\\u200B\\uFEFF\""),
            ("a\u{E0020}b", "\"a\\U000E0020b\""),
            // Private-use (Co, BMP and planes 15-16)
            ("a\u{E000}b", "\"a\\uE000b\""),
            ("a\u{F0000}b", "\"a\\U000F0000b\""),
            ("a\u{100000}b", "\"a\\U00100000b\""),
            // Noncharacters (U+FDD0..=U+FDEF, xxFFFE/xxFFFF)
            ("a\u{FDD0}\u{FDEF}", "\"a\\uFDD0\\uFDEF\""),
            ("a\u{FFFE}\u{FFFF}", "\"a\\uFFFE\\uFFFF\""),
            ("a\u{1FFFE}\u{10FFFF}", "\"a\\U0001FFFE\\U0010FFFF\""),
            // Quotes and backslashes beside bidi still produce a valid basic string
            ("a\"b\\c\u{202E}", "\"a\\\"b\\\\c\\u202E\""),
        ];
        for (raw, expected) in cases {
            let rendered = quoted(raw);
            assert_eq!(rendered, expected, "{raw:?}");
            let parsed: toml_edit::Key = rendered
                .parse()
                .unwrap_or_else(|error| panic!("{rendered} failed to parse as TOML key: {error}"));
            assert_eq!(parsed.get(), raw, "{rendered}");
        }
    }

    #[test]
    fn all_c0_and_c1_control_code_points_are_escaped_in_quoted_keys() {
        for code in (0x0000_u32..=0x001F).chain(0x007F_u32..=0x009F) {
            let c = char::from_u32(code).unwrap();
            let raw = format!("k{c}z");
            let rendered = quoted(&raw);
            assert!(
                !rendered.chars().any(char::is_control),
                "U+{code:04X} was not escaped: {rendered:?}"
            );
            let parsed: toml_edit::Key = rendered.parse().unwrap();
            assert_eq!(parsed.get(), raw, "U+{code:04X}");
        }
    }

    #[test]
    fn c1_controls_and_bidi_overrides_are_escaped_in_key_errors() {
        for (input, escaped) in [
            ("[proxy]\n\"bad\\u0085key\" = 1\n", "\\u0085"),
            ("[proxy]\n\"bad\\u009B31m\" = 1\n", "\\u009B"),
            ("[proxy]\n\"bad\\u202Ekey\" = 1\n", "\\u202E"),
        ] {
            let error = input.parse::<Config>().unwrap_err();
            for rendered in [error.safe().to_string(), error.full().to_string()] {
                assert!(rendered.contains(escaped), "{rendered}");
                assert!(
                    !rendered
                        .chars()
                        .any(|c| matches!(c, '\u{0085}' | '\u{009B}' | '\u{202E}')),
                    "raw control or bidi character leaked: {rendered:?}"
                );
            }
        }
    }

    #[test]
    fn format_and_private_use_ranges_are_valid_scalar_ranges() {
        for &(low, high) in &FORMAT_AND_PRIVATE_USE {
            assert!(low <= high, "inverted range: {low:#X}..={high:#X}");
            assert!(char::from_u32(low).is_some(), "invalid low: {low:#X}");
            assert!(char::from_u32(high).is_some(), "invalid high: {high:#X}");
        }
    }

    #[test]
    fn a_two_megabyte_unknown_key_fails_fast_with_a_bounded_error_message() {
        let huge = "a".repeat(2 * 1024 * 1024);
        let text = format!("[proxy]\n{huge} = 1\n");
        let proxy_keys = children("proxy");

        let started = std::time::Instant::now();
        let near = nearest(&huge, &proxy_keys);
        assert!(near.is_some());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "nearest on 2 MB key took {:?}",
            started.elapsed()
        );

        let doc = crate::read::document(&text).unwrap();
        let started = std::time::Instant::now();
        let error = crate::read::config(&doc).unwrap_err().located(&text);
        let safe = error.safe().to_string();
        let full = error.full().to_string();
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_millis(50),
            "2 MB unknown key check took {took:?}"
        );
        assert_eq!(safe, full);
        assert!(safe.len() < 512, "unbounded error: {} bytes", safe.len());
        assert!(safe.contains("..."), "expected truncation ellipsis: {safe}");
        assert_eq!(text.parse::<Config>().unwrap_err().to_string(), safe);
    }

    #[test]
    fn key_truncation_respects_the_128_byte_limit_and_utf8_boundaries() {
        let exact = "k".repeat(MAX_KEY_BYTES);
        assert_eq!(quoted_bounded(&exact), exact);
        let over = "k".repeat(MAX_KEY_BYTES + 1);
        assert_eq!(quoted_bounded(&over), format!("\"{exact}...\""));

        let boundary = format!("{}é{}", "x".repeat(127), "y".repeat(20));
        let text = format!("[proxy]\n\"{boundary}\" = 1\n");
        let rendered = text.parse::<Config>().unwrap_err().to_string();
        assert!(rendered.contains("..."), "{rendered}");
        assert!(rendered.len() < 512, "{rendered}");
    }
}
