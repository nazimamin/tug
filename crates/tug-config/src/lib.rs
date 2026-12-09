//! Tug's configuration file (`~/.config/tug/config.toml`): typed settings,
//! validation, diffing, JSON Schema generation, and comment-preserving edits.
//!
//! Settings live in this file and nowhere else. Account state lives in the
//! store database and tokens live in the credentials file, so the server never
//! writes `config.toml` on its own. Commands modify the file through [`Edit`]
//! via [`ConfigFile::edit`] or [`ConfigFile::edit_within`]. Edits preserve
//! comments, blank lines, line endings, and any UTF-8 byte-order mark, write
//! the file atomically, and fail with [`Error::Changed`] if the file changed
//! on disk after it was read. Concurrent writers serialize on a sibling
//! `.lock` file and abort without writing if the lock wait expires.
//!
//! This crate never starts a server, watches files, opens the store, or holds
//! provider tokens. It depends on `tug-domain` and no other workspace crate.
//! `[pool]` and `[accounts.<name>]` values are validated through `tug-domain`
//! constructors so domain invariants stay in one place.
//!
//! # Example
//!
//! ```
//! use tug_config::{Applies, Config, Edit};
//! use tug_domain::Bucket;
//!
//! let text = "# Rotate a little early.\n[pool]\nswitch_threshold = 0.95  # was 0.98\n";
//! let config: Config = text.parse()?;
//! assert_eq!(config.pool().thresholds().for_bucket(Bucket::Weekly).value(), 0.95);
//!
//! let edited = Edit::HoldSeconds(3600).apply(text)?;
//! assert_eq!(
//!     edited,
//!     "# Rotate a little early.\n[pool]\nswitch_threshold = 0.95  # was 0.98\nhold_seconds = 3600\n",
//! );
//! let changes = config.diff(&edited.parse()?);
//! assert_eq!(changes.len(), 1);
//! assert_eq!(changes[0].key(), "pool.hold_seconds");
//! assert_eq!(changes[0].applies(), Applies::Restart);
//! # Ok::<(), tug_config::Error>(())
//! ```
//!
//! # File rules
//!
//! - Validation runs across the whole file on read. Unknown keys fail with the
//!   nearest known key in the same table, and mistyped or out-of-range values
//!   fail with the expected range. Nothing is silently ignored or defaulted on
//!   a typo.
//! - A missing file is valid and yields [`Config::default`]. [`config_path`]
//!   resolves `TUG_CONFIG`, then `$XDG_CONFIG_HOME/tug/config.toml`, then
//!   `~/.config/tug/config.toml`. [`state_dir`] resolves `TUG_STATE_DIR`, then
//!   `$XDG_STATE_HOME/tug`, then `~/.local/state/tug`.
//! - The proxy defaults to `127.0.0.1` and accepts any IP address in
//!   `proxy.host` (`proxy.api_key` and `proxy.client_keys` authenticate remote
//!   clients). The optional `[control]` TCP listener defaults to
//!   `enabled = false` and refuses a non-loopback `control.host` unless
//!   `proxy.api_key` or `proxy.client_keys` is configured.
//! - The settings under `[test]` exist for tests alone. Any key under `[test]`
//!   is refused unless `testing = true`, which enables [`TestConfig`].
//! - Some settings take effect only after a server restart, while the rest
//!   apply on reload. [`Config::diff`] reports which settings changed and
//!   whether each requires [`Applies::Reload`] or [`Applies::Restart`].
//!
//! # The keys
//!
//! `*` stands for an account's name. A threshold is one number for every
//! bucket, or a table whose `default` covers the buckets it does not name.
//!
//! | Key | What it may hold | Default | Takes effect  |
//! | --- | --- | --- | ---  |
//! | `testing` | true or false | `false` | restart  |
//! | `pool.switch_threshold` | a number above 0 and at most 1, or a table of them by bucket | `0.98` | reload  |
//! | `pool.switch_threshold.default` | a number above 0 and at most 1 | `0.98` | reload  |
//! | `pool.switch_threshold.unified5h` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.switch_threshold.unified7d` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.switch_threshold.unified7d_sonnet` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.switch_threshold.unified7d_fable` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.switch_threshold.tokens` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.switch_threshold.requests` | a number above 0 and at most 1 | the table's default | reload  |
//! | `pool.hold_seconds` | a whole number of seconds from 0 to 2147423 | `0` | restart  |
//! | `pool.prefer_soonest_weekly_reset` | true or false | `false` | reload  |
//! | `pool.switch_on_session_reset` | true or false | `true` | reload  |
//! | `pool.advisor_eligibility` | "strict" or "prefer" | `"strict"` | reload  |
//! | `pool.storm_ramp.enabled` | true or false | `true` | restart  |
//! | `pool.storm_ramp.start` | a number above 0 | `1` | restart  |
//! | `pool.storm_ramp.step` | a number above 0 | `1` | restart  |
//! | `pool.storm_ramp.step_ms` | a whole number of milliseconds from 1 to 2147483647 | `250` | restart  |
//! | `pool.storm_ramp.window_ms` | a whole number of milliseconds from 1 to 2147483647 | `30000` | restart  |
//! | `pool.max_held` | a whole number from 1 to 4294967295 | `256` | restart  |
//! | `pool.reservation_idle_seconds` | a whole number of seconds from 1 to 2147483647 | `7200` | reload  |
//! | `pool.rule_idle_days` | a whole number of days from 1 to 3650 | `7` | reload  |
//! | `pool.decision_retention_days` | a whole number of days from 1 to 3650 | `14` | reload  |
//! | `pool.usage_retention_days` | a whole number of days from 1 to 3650 | `90` | reload  |
//! | `pool.quota_probe_seconds` | 0 (off), or a whole number of seconds from 30 to 604800 | `300` | reload  |
//! | `pool.probe_disabled_accounts` | true or false | `false` | reload  |
//! | `pool.compact_before_switch` | true, false, or a table with enabled, margin, min_body_bytes and cooldown_seconds | `false` | reload  |
//! | `pool.compact_before_switch.enabled` | true or false | `true` when table is written, else `false` | reload  |
//! | `pool.compact_before_switch.margin` | a number above 0 and below 1 | `0.04` | reload  |
//! | `pool.compact_before_switch.min_body_bytes` | a whole number of bytes from 1 to 2147483647 | `400000` | reload  |
//! | `pool.compact_before_switch.cooldown_seconds` | a whole number of seconds from 1 to 2147483647 | `1800` | reload  |
//! | `pool.distribute_sessions` | "off", "even", "adaptive", "load", true or false | `"off"` | reload  |
//! | `pool.persist_session_affinity` | true or false | `false` | reload  |
//! | `pool.adaptive_distribution.max_sample_age_ms` | a whole number of milliseconds from 1 to 2147483647 | `900000` | restart  |
//! | `pool.adaptive_distribution.lookahead_ms` | a whole number of milliseconds from 1 to 2147483647 | `1800000` | restart  |
//! | `pool.adaptive_distribution.burn_window_ms` | a whole number of milliseconds from 1 to 2147483647 | `300000` | restart  |
//! | `pool.adaptive_distribution.burn_alpha` | a number above 0 and at most 1 | `0.3` | restart  |
//! | `pool.adaptive_distribution.min_reserve` | a number from 0 to 1 | `0.01` | restart  |
//! | `pool.adaptive_distribution.max_reserve` | a number from 0 to 1 | `0.2` | restart  |
//! | `pool.adaptive_distribution.initial_burn_rate` | a number of 0 or more | `0.05 / 3600000` | restart  |
//! | `pool.adaptive_distribution.initial_conc_cap` | a number above 0 | `6` | restart  |
//! | `pool.adaptive_distribution.min_conc_cap` | a number above 0 | `1` | restart  |
//! | `pool.adaptive_distribution.max_conc_cap` | a number above 0 | `64` | restart  |
//! | `pool.adaptive_distribution.conc_backoff` | a number above 0 and at most 1 | `0.5` | restart  |
//! | `pool.adaptive_distribution.conc_backoff_to` | a number above 0 and at most 1 | `0.75` | restart  |
//! | `pool.adaptive_distribution.conc_growth` | a number above 0 and at most 1 | `0.05` | restart  |
//! | `pool.adaptive_distribution.max_burn_boost` | a number of 1 or more | `4` | restart  |
//! | `pool.adaptive_distribution.scoring` | "burndown" or "pressure" | `"burndown"` | restart  |
//! | `pool.adaptive_distribution.pressure_five_hour` | true or false | `false` | restart  |
//! | `pool.adaptive_distribution.five_hour_soft_margin` | a number from 0 to 1 | `0` | restart  |
//! | `pool.expiry_routing.enabled` | true or false | `false` | reload  |
//! | `pool.expiry_routing.tolerance` | a number of 0 or more (values below 1 clamp to 1) | `1.5` | reload  |
//! | `pool.expiry_routing.preempt` | true or false | `true` | reload  |
//! | `pool.expiry_routing.reclaim_hours` | a number of 0 or more | `0` | reload  |
//! | `pool.expiry_routing.reclaim_across_organizations` | true or false | `false` | reload  |
//! | `pool.warmup_seconds` | 0 (off), or a whole number of seconds from 60 to 604800 | `0` | reload  |
//! | `pool.warmup_schedule.mode` | "reset" or "rolling" | `"reset"` | reload  |
//! | `pool.warmup_schedule.reset_time` | an HH:MM wall time in 00:00..=23:59 | none | reload  |
//! | `pool.warmup_schedule.timezone` | a valid IANA timezone name | none | reload  |
//! | `pool.warmup_schedule.anchor_reset_at` | an ISO 8601 UTC timestamp matching reset_time in timezone (rolling mode only) | none | reload  |
//! | `pool.auto_redeem_resets` | true or false | `false` | reload  |
//! | `pool.auto_redeem_min_days_to_reset` | a number of 0 or more | `0` | reload  |
//! | `pool.auto_redeem_max_share` | a number above 0 and at most 1 | `1` | reload  |
//! | `pool.auto_redeem_max_per_day` | a whole number of 0 or more | `0` | reload  |
//! | `pool.session_advice.enabled` | true or false | `false` | reload  |
//! | `pool.session_advice.max_context_tokens` | a whole number from 1 to 2147483647 | `150000` | reload  |
//! | `pool.session_advice.cooldown_minutes` | a whole number from 1 to 2147483647 | `60` | reload  |
//! | `pool.session_advice.ask` | true or false | `false` | reload  |
//! | `proxy.port` | a whole number from 0 to 65535, where 0 lets the system choose | `3457` | restart  |
//! | `proxy.host` | an IP address such as "127.0.0.1", "::1" or "0.0.0.0" | `"127.0.0.1"` | restart  |
//! | `proxy.default_client_mode` | "mitm" or "base-url" | `"mitm"` | reload  |
//! | `proxy.terminal_only` | true or false | `false` | reload  |
//! | `proxy.http1_only` | true or false | `false` | restart  |
//! | `proxy.max_body_bytes` | a whole number of bytes, 0 for no limit | `67108864` | restart  |
//! | `proxy.event_logging` | "hide", "block" or "show" | `"hide"` | reload  |
//! | `proxy.forward_cookies` | true or false | `false` | reload  |
//! | `proxy.strip_overage_headers` | true or false | `true` | reload  |
//! | `proxy.strip_org_header` | true or false | `true` | reload  |
//! | `proxy.pool_quota_headers` | true or false | `false` | reload  |
//! | `proxy.upstream_headers_timeout_ms` | a whole number of milliseconds from 1 to 2147483647 | `120000` | restart  |
//! | `proxy.upstream_body_timeout_ms` | a whole number of milliseconds from 1 to 2147483647 | `120000` | restart  |
//! | `proxy.upstream_max_sockets` | a whole number from 1 to 4294967295 | `256` | restart  |
//! | `proxy.upstream_max_queue` | a whole number from 0 to 4294967295, 0 for no queue | `64` | restart  |
//! | `proxy.upstream_queue_timeout_ms` | a whole number of milliseconds from 1 to 2147483647 | `5000` | restart  |
//! | `proxy.session_titles.enabled` | true or false | `true` | reload  |
//! | `proxy.session_titles.width` | a whole number of columns from 6 to 64 | `18` | reload  |
//! | `proxy.session_titles.projects_dir` | an absolute path to Claude Code's projects folder | none | reload  |
//! | `proxy.drain_timeout_seconds` | 0 (off), or a positive number of seconds up to 86400 | `0` | restart  |
//! | `proxy.api_key` | a non-empty string | none | reload  |
//! | `proxy.trust_loopback` | true or false | `true` | restart  |
//! | `proxy.client_keys.name` | a non-empty client name of at most 64 characters | none | reload  |
//! | `proxy.client_keys.key` | a non-empty string | none | reload  |
//! | `proxy.client_keys.scope` | "full", "read" or "inference" | `"full"` | reload  |
//! | `proxy.client_keys.weekly_usd` | a finite number of at least 0.01 | none | reload  |
//! | `proxy.usage_dimensions.name` | a dimension name starting with a letter and up to 64 letters, digits, _ or - | none | reload  |
//! | `proxy.usage_dimensions.header` | a non-reserved HTTP header name | none | reload  |
//! | `proxy.log_dir` | a path to a folder for per-request logs | none | restart  |
//! | `proxy.log_level` | "off", "headers" or "body" | `"body"` | restart  |
//! | `proxy.log_max_body_bytes` | a whole number of bytes, 0 for no limit | `262144` | restart  |
//! | `proxy.log_retention_hours` | a whole number of hours, 0 to keep forever | `72` | restart  |
//! | `proxy.cliproxy_api` | "off" or "read" | `"off"` | reload  |
//! | `proxy.upstream_proxy` | an http:// proxy URL, or false to disable | environment fallback | reload  |
//! | `proxy.no_proxy` | a comma-separated list of hostnames or suffixes | `NO_PROXY` | reload  |
//! | `proxy.upstream` | an http:// or https:// base URL with no user name, query or fragment | Anthropic default | restart  |
//! | `proxy.message_threads` | true or false | `false` | reload  |
//! | `proxy.synthesize_quota_headers` | true or false | `false` | reload  |
//! | `sx.api_key` | a non-empty string | none | reload  |
//! | `sx.mode` | "off", "429" or "always" | `"always"` when `api_key` is set, else `"off"` | reload  |
//! | `control.enabled` | true or false | `false` | restart  |
//! | `control.host` | an IP address such as "127.0.0.1", "::1" or "0.0.0.0" | `"127.0.0.1"` | restart  |
//! | `control.port` | a whole number from 0 to 65535, where 0 lets the system choose | `3458` | restart  |
//! | `display.quota_bar_percent` | true or false | `false` | reload  |
//! | `display.quota_bar_stretch` | true or false | `true` | reload  |
//! | `display.account_sort` | "arranged", "session-reset", "weekly-reset", "sonnet-reset" or "fable-reset" | `"arranged"` | reload  |
//! | `accounts.*.priority` | a whole number from -2147483648 to 2147483647 | `0` | reload  |
//! | `accounts.*.display_order` | a whole number from -2147483648 to 2147483647 | none | reload  |
//! | `accounts.*.switch_threshold` | a number above 0 and at most 1, or a table of them by bucket | the pool's | reload  |
//! | `accounts.*.switch_threshold.default` | a number above 0 and at most 1 | the pool's | reload  |
//! | `accounts.*.switch_threshold.unified5h` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.switch_threshold.unified7d` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.switch_threshold.unified7d_sonnet` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.switch_threshold.unified7d_fable` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.switch_threshold.tokens` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.switch_threshold.requests` | a number above 0 and at most 1 | the table's default, then the pool's | reload  |
//! | `accounts.*.models` | a list of model patterns | none (deprecated) | reload  |
//! | `accounts.*.allowed_models` | a list of model patterns | every model | reload  |
//! | `accounts.*.ends_at` | an ISO 8601 date or date-time, or positive epoch milliseconds | none | reload  |
//! | `accounts.*.max_usage` | a number of 0 or more, or a table of them by bucket | none | reload  |
//! | `accounts.*.max_usage.default` | a number of 0 or more | none | reload  |
//! | `accounts.*.max_usage.unified5h` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_usage.unified7d` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_usage.unified7d_sonnet` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_usage.unified7d_fable` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_usage.tokens` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_usage.requests` | a number of 0 or more | the table's default | reload  |
//! | `accounts.*.max_spend` | a number of 0 or more | none | reload  |
//! | `accounts.*.allow_extra_usage` | true or false | `false` | reload  |
//! | `accounts.*.prefer_extra_usage` | true or false | `false` | reload  |
//! | `accounts.*.auto_redeem_reset` | true or false | `true` | reload  |
//! | `accounts.*.routing` | an http://, socks4://, socks4a://, socks5:// or socks5h:// proxy URL | none | reload  |
//! | `accounts.*.upstream` | an http:// or https:// base URL with no user name, query or fragment | provider default | reload  |
//! | `accounts.*.model_map` | a table mapping requested model names to upstream model names | none | reload  |
//! | `accounts.*.strip_request_fields` | a list of field names, `cache_control.<subfield>`, or `content.<type>` entries | none | reload  |
//! | `accounts.*.message_threads` | true or false | `false` | reload  |
//! | `accounts.*.credit.amount` | a positive USD credit amount (omit for pay-as-you-go spend tracking) | none | reload  |
//! | `accounts.*.credit.currency` | "USD" | `"USD"` | reload  |
//! | `accounts.*.credit.cycle_start` | a calendar date such as "2026-11-02" (defaults to the 1st of each UTC month) | day 1 UTC | reload  |
//! | `accounts.*.credit.admin_key` | a non-empty string | none | reload  |
//! | `accounts.*.credit.refresh_minutes` | a whole number of minutes from 1 to 1440 | `15` | reload  |
//! | `accounts.*.credit.workspace_id` | "auto", "default", or a workspace ID such as "wrkspc_01AbCd" | org-wide | reload  |
//! | `accounts.*.import_from` | a non-empty path to a Claude Code or Codex credentials file (leading ~ expands) | none | reload  |
//! | `profiles.*.when.provider` | "anthropic" or "codex" | any provider | reload  |
//! | `profiles.*.when.models` | a list of model patterns | every model | reload  |
//! | `profiles.*.accounts.prefer` | a list of account names | none | reload  |
//! | `profiles.*.accounts.only` | a list of account names | none | reload  |
//! | `profiles.*.model.only` | a list of model patterns | none | reload  |
//! | `profiles.*.model.never` | a list of model patterns | none | reload  |
//! | `profiles.*.reserve.account` | an account name | none | reload  |
//! | `profiles.*.reserve.models` | a list of model patterns | `when.models` or whole account | reload  |
//! | `profiles.*.reserve.others` | "never" or "overflow" | `"never"` | reload  |
//! | `profiles.*.reserve.permanent` | true or false | `false` | reload  |
//! | `profiles.*.on_unavailable` | "fail", "pool" or "wait" | `"fail"` on `only`, else `"pool"` | reload  |
//! | `profiles.*.for` | a duration such as "2h", "30m" or "7d" | none | reload  |
//! | `profiles.*.until` | "exit" or "cleared" | `"exit"` | reload  |
//! | `rules.name` | a rule name | `route-<n>` | reload  |
//! | `rules.when.provider` | "anthropic" or "codex" | any provider | reload  |
//! | `rules.when.models` | a list of model patterns | every model | reload  |
//! | `rules.accounts.prefer` | a list of account names | none | reload  |
//! | `rules.accounts.only` | a list of account names | none | reload  |
//! | `rules.model.only` | a list of model patterns | none | reload  |
//! | `rules.model.never` | a list of model patterns | none | reload  |
//! | `rules.bucket` | "unified7d_fable", "unified7d_sonnet" or "unified7d" | model family default | reload  |
//! | `rules.on_unavailable` | "fail", "pool" or "wait" | pool default | reload  |
//! | `rules.color` | "red", "green", "yellow", "blue", "magenta" or "cyan" | none | reload  |
//! | `test.upstream` | an http:// or https:// origin with no user name, path or query, such as "http://127.0.0.1:8080" | the provider's own | restart  |
//! | `test.codex_upstream` | an http:// or https:// origin with no user name, path or query, such as "http://127.0.0.1:8080" | the provider's own | restart  |
//! | `test.callback_upstream` | an http:// or https:// origin with no user name, path or query, such as "http://127.0.0.1:8080" | `https://www.callback.net` | restart  |
//! | `test.sx_api_base` | an http:// or https:// origin with no user name, path or query, such as "http://127.0.0.1:8080" | `https://api.sx.org` | restart  |
//! | `test.cost_report_upstream` | an http:// or https:// origin with no user name, path or query, such as "http://127.0.0.1:8080" | provider default | restart  |
//! | `test.allow_loopback` | true or false | `false` | restart  |
//! | `test.token_endpoint` | an http:// or https:// address with no user name, such as "http://127.0.0.1:8080" | the provider's own | restart  |
//! | `test.codex_token_endpoint` | an http:// or https:// address with no user name, such as "http://127.0.0.1:8080" | the provider's own | restart  |
//! | `test.seed` | an absolute path to a seed file | none | restart  |
//! | `test.keychain_binary` | an absolute path to a keychain binary | none | restart  |

mod config;
mod diff;
mod edit;
mod ends_at;
mod error;
mod file;
mod keys;
mod path;
mod read;
mod routing;
mod rules;
mod schema;
mod upstream;
mod warmup;

pub use config::{
    AccountConfig, AccountSort, CONTROL_PORT, CliProxyApiMode, ClientKeyConfig, ClientKeyScope,
    ClientMode, Config, ConfigSecret, ControlConfig, DEFAULT_LOG_MAX_BODY_BYTES,
    DEFAULT_LOG_RETENTION_HOURS, DEFAULT_SESSION_TITLES_WIDTH, DisplayConfig, EventLogging,
    LogLevel, MAX_DRAIN_TIMEOUT_SECONDS, MAX_SESSION_TITLES_WIDTH, MAX_WEEKLY_USD,
    MIN_SESSION_TITLES_WIDTH, MIN_WEEKLY_USD, ProxyConfig, SxConfig, TestConfig,
    UsageDimensionConfig, ValueSource,
};
pub use diff::Change;
pub use edit::{Edit, Place, ThresholdEdit, ThresholdKey};
pub use ends_at::{
    describe_ends_at, describe_ends_at_utc, parse_ends_at_millis, parse_ends_at_str,
};
pub use error::Error;
pub use file::{ConfigFile, LOCK_WAIT};
pub use keys::{Applies, DEFAULT_QUOTA_PROBE_SECONDS, PROBE_MAX_SECONDS, PROBE_MIN_SECONDS};
pub use path::{absolute, config_path, config_path_from_env, state_dir, state_dir_from_env};
pub use routing::{
    ResolvedUpstreamProxy, RoutingScheme, RoutingUrl, SxMode, UpstreamProxySetting,
    UpstreamProxySource, bypasses_proxy, is_clear_word, is_loopback_host, is_self_proxy,
    mask_routing_url, resolve_upstream_proxy,
};
pub use rules::{
    AccountChoiceConfig, DEFAULT_DECISION_RETENTION_DAYS, DEFAULT_USAGE_RETENTION_DAYS,
    ProfileConfig, ProfileUntil, ReservationConfig, RouteColor, StandingRuleConfig, WhenConfig,
    format_duration, parse_duration,
};
pub use schema::json_schema;
pub use upstream::{
    CreditConfig, CreditWorkspace, DEFAULT_CREDIT_REFRESH_MINUTES, MAX_CREDIT_REFRESH_MINUTES,
    MIN_CREDIT_REFRESH_MINUTES, UpstreamUrl,
};
pub use warmup::{
    ROLLING_NEAR_RESET_TOLERANCE_MS, ROLLING_POST_RESET_BUFFER_MS, ResolvedWarmupSchedule,
    WARMUP_MAX_SECONDS, WARMUP_MIN_SECONDS, WARMUP_WINDOW_MS, WarmupSchedule, WarmupScheduleMode,
    create_rolling_warmup_schedule, format_warmup_schedule_confirmation, local_timezone_name,
    parse_hh_mm, resolve_warmup_schedule, validate_warmup_schedule,
};

/// Expands a leading `~` or `~/` in `raw` against `home`.
///
/// Returns `raw` unchanged when `home` is `None` or when `raw` does not start
/// with `~` or `~/`.
#[must_use]
pub fn expand_tilde(raw: &str, home: Option<&std::path::Path>) -> std::path::PathBuf {
    let Some(home) = home else {
        return std::path::PathBuf::from(raw);
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    std::path::PathBuf::from(raw)
}
