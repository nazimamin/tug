//! Which settings differ between the settings in force and a newer reading
//! of the file, and when each change takes effect.

use tug_domain::{AccountName, Settings};

use crate::config::{Config, ControlConfig, DisplayConfig, ProxyConfig, SxConfig, TestConfig};
use crate::keys::{self, Applies, Key};

/// One setting whose value differs. A threshold counts as one setting,
/// whichever of its entries changed, and is compared by what it does, so
/// `0.9` and `{ default = 0.9 }` are the same setting.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Change {
    key: String,
    applies: Applies,
}

impl Change {
    /// The setting's full path, such as `pool.hold_seconds` or
    /// `accounts.work.priority`.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Whether the new value applies on reload or waits for a restart.
    #[must_use]
    pub fn applies(&self) -> Applies {
        self.applies
    }
}

impl Config {
    /// Every setting whose value in `newer` differs from its value here, in
    /// the order of the crate's list of keys. A setting the file leaves out
    /// counts with its default, so a key that is added with its default
    /// value is no change.
    #[must_use]
    pub fn diff(&self, newer: &Config) -> Vec<Change> {
        let mut changes = Changes(Vec::new());
        changes.testing_flag(self.testing.as_ref(), newer.testing.as_ref());
        changes.pool(&self.pool, &newer.pool);
        changes.note(&keys::MAX_HELD, None, self.max_held != newer.max_held);
        changes.note(
            &keys::RESERVATION_IDLE_SECONDS,
            None,
            self.pool.reservation_idle() != newer.pool.reservation_idle(),
        );
        changes.note(
            &keys::RULE_IDLE_DAYS,
            None,
            self.pool.rule_idle() != newer.pool.rule_idle(),
        );
        changes.note(
            &keys::DECISION_RETENTION_DAYS,
            None,
            self.decision_retention_days != newer.decision_retention_days,
        );
        changes.note(
            &keys::USAGE_RETENTION_DAYS,
            None,
            self.usage_retention_days != newer.usage_retention_days,
        );
        changes.note(
            &keys::QUOTA_PROBE_SECONDS,
            None,
            self.quota_probe_seconds != newer.quota_probe_seconds,
        );
        changes.note(
            &keys::PROBE_DISABLED_ACCOUNTS,
            None,
            self.probe_disabled_accounts != newer.probe_disabled_accounts,
        );
        changes.note(
            &keys::POOL_COMPACT_BEFORE_SWITCH,
            None,
            self.pool.compact_before_switch() != newer.pool.compact_before_switch(),
        );
        changes.pool_distribution_and_expiry(&self.pool, &newer.pool);
        changes.pool_warmup_and_resets(self, newer);
        changes.proxy(&self.proxy, &newer.proxy);
        changes.sx(&self.sx, &newer.sx);
        changes.control(&self.control, &newer.control);
        changes.display(&self.display, &newer.display);
        changes.accounts(self, newer);
        changes.profiles(self, newer);
        if self.rules != newer.rules {
            changes.0.push(Change {
                key: "rules".to_owned(),
                applies: Applies::Reload,
            });
        }
        changes.tests(self.testing.as_ref(), newer.testing.as_ref());
        changes.0
    }
}

struct Changes(Vec<Change>);

impl Changes {
    fn note(&mut self, key: &Key, account: Option<&str>, changed: bool) {
        if changed {
            self.0.push(Change {
                key: keys::shown(key.path, account),
                applies: key.applies,
            });
        }
    }

    fn testing_flag(&mut self, old: Option<&TestConfig>, new: Option<&TestConfig>) {
        self.note(&keys::TESTING, None, old.is_some() != new.is_some());
    }

    fn pool(&mut self, old: &Settings, new: &Settings) {
        self.note(
            &keys::POOL_THRESHOLD,
            None,
            old.thresholds() != new.thresholds(),
        );
        self.note(&keys::HOLD_SECONDS, None, old.hold() != new.hold());
        self.note(
            &keys::PREFER_SOONEST,
            None,
            old.prefer_soonest_weekly_reset() != new.prefer_soonest_weekly_reset(),
        );
        self.note(
            &keys::SWITCH_ON_RESET,
            None,
            old.switch_on_session_reset() != new.switch_on_session_reset(),
        );
        self.note(&keys::ADVISOR, None, old.advisor() != new.advisor());
        let (old, new) = (old.ramp(), new.ramp());
        self.note(&keys::RAMP_ENABLED, None, old.enabled() != new.enabled());
        self.note(&keys::RAMP_START, None, old.start() != new.start());
        self.note(&keys::RAMP_STEP, None, old.step() != new.step());
        self.note(&keys::RAMP_STEP_MS, None, old.every() != new.every());
        self.note(&keys::RAMP_WINDOW_MS, None, old.window() != new.window());
    }

    fn pool_distribution_and_expiry(&mut self, old: &Settings, new: &Settings) {
        self.note(
            &keys::DISTRIBUTE_SESSIONS,
            None,
            old.distribute() != new.distribute(),
        );
        self.note(
            &keys::PERSIST_SESSION_AFFINITY,
            None,
            old.persist_session_affinity() != new.persist_session_affinity(),
        );
        self.adaptive(old.adaptive(), new.adaptive());
        self.expiry(old.expiry(), new.expiry());
    }

    fn adaptive(&mut self, old: &tug_domain::AdaptiveConfig, new: &tug_domain::AdaptiveConfig) {
        self.note(
            &keys::ADAPTIVE_MAX_SAMPLE_AGE_MS,
            None,
            old.max_sample_age_ms != new.max_sample_age_ms,
        );
        self.note(
            &keys::ADAPTIVE_LOOKAHEAD_MS,
            None,
            old.lookahead_ms != new.lookahead_ms,
        );
        self.note(
            &keys::ADAPTIVE_BURN_WINDOW_MS,
            None,
            old.burn_window_ms != new.burn_window_ms,
        );
        self.note(
            &keys::ADAPTIVE_BURN_ALPHA,
            None,
            old.burn_alpha.to_bits() != new.burn_alpha.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_MIN_RESERVE,
            None,
            old.min_reserve.to_bits() != new.min_reserve.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_MAX_RESERVE,
            None,
            old.max_reserve.to_bits() != new.max_reserve.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_INITIAL_BURN_RATE,
            None,
            old.initial_burn_rate.to_bits() != new.initial_burn_rate.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_INITIAL_CONC_CAP,
            None,
            old.initial_conc_cap.to_bits() != new.initial_conc_cap.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_MIN_CONC_CAP,
            None,
            old.min_conc_cap.to_bits() != new.min_conc_cap.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_MAX_CONC_CAP,
            None,
            old.max_conc_cap.to_bits() != new.max_conc_cap.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_CONC_BACKOFF,
            None,
            old.conc_backoff.to_bits() != new.conc_backoff.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_CONC_BACKOFF_TO,
            None,
            old.conc_backoff_to.to_bits() != new.conc_backoff_to.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_CONC_GROWTH,
            None,
            old.conc_growth.to_bits() != new.conc_growth.to_bits(),
        );
        self.note(
            &keys::ADAPTIVE_MAX_BURN_BOOST,
            None,
            old.max_burn_boost.to_bits() != new.max_burn_boost.to_bits(),
        );
        self.note(&keys::ADAPTIVE_SCORING, None, old.scoring != new.scoring);
        self.note(
            &keys::ADAPTIVE_PRESSURE_FIVE_HOUR,
            None,
            old.pressure_five_hour != new.pressure_five_hour,
        );
        self.note(
            &keys::ADAPTIVE_FIVE_HOUR_SOFT_MARGIN,
            None,
            old.five_hour_soft_margin.to_bits() != new.five_hour_soft_margin.to_bits(),
        );
    }

    fn expiry(
        &mut self,
        old: tug_domain::ExpiryRoutingSettings,
        new: tug_domain::ExpiryRoutingSettings,
    ) {
        self.note(&keys::EXPIRY_ENABLED, None, old.enabled != new.enabled);
        self.note(
            &keys::EXPIRY_TOLERANCE,
            None,
            old.tolerance.to_bits() != new.tolerance.to_bits(),
        );
        self.note(&keys::EXPIRY_PREEMPT, None, old.preempt != new.preempt);
        self.note(
            &keys::EXPIRY_RECLAIM_HOURS,
            None,
            old.reclaim_hours.to_bits() != new.reclaim_hours.to_bits(),
        );
        self.note(
            &keys::EXPIRY_RECLAIM_ACROSS_ORGS,
            None,
            old.reclaim_across_organizations != new.reclaim_across_organizations,
        );
    }

    fn pool_warmup_and_resets(&mut self, old: &Config, new: &Config) {
        self.note(
            &keys::WARMUP_SECONDS,
            None,
            old.warmup_seconds != new.warmup_seconds,
        );
        if old.warmup_schedule != new.warmup_schedule {
            self.0.push(Change {
                key: "pool.warmup_schedule".to_owned(),
                applies: Applies::Reload,
            });
        }
        self.pool_resets_and_advice(&old.pool, &new.pool);
    }

    fn pool_resets_and_advice(&mut self, old: &Settings, new: &Settings) {
        self.note(
            &keys::AUTO_REDEEM_RESETS,
            None,
            old.auto_redeem_resets() != new.auto_redeem_resets(),
        );
        let (op, np) = (old.codex_redeem_policy(), new.codex_redeem_policy());
        self.note(
            &keys::AUTO_REDEEM_MIN_DAYS_TO_RESET,
            None,
            op.min_days_to_reset.to_bits() != np.min_days_to_reset.to_bits(),
        );
        self.note(
            &keys::AUTO_REDEEM_MAX_SHARE,
            None,
            op.max_share.to_bits() != np.max_share.to_bits(),
        );
        self.note(
            &keys::AUTO_REDEEM_MAX_PER_DAY,
            None,
            op.max_per_day != np.max_per_day,
        );
        let (oa, na) = (old.session_advice(), new.session_advice());
        self.note(
            &keys::SESSION_ADVICE_ENABLED,
            None,
            oa.enabled != na.enabled,
        );
        self.note(
            &keys::SESSION_ADVICE_MAX_CONTEXT_TOKENS,
            None,
            oa.max_context_tokens != na.max_context_tokens,
        );
        self.note(
            &keys::SESSION_ADVICE_COOLDOWN_MINUTES,
            None,
            oa.cooldown_minutes != na.cooldown_minutes,
        );
        self.note(&keys::SESSION_ADVICE_ASK, None, oa.ask != na.ask);
    }

    fn proxy(&mut self, old: &ProxyConfig, new: &ProxyConfig) {
        self.note(&keys::PORT, None, old.listen.port() != new.listen.port());
        self.note(&keys::HOST, None, old.listen.ip() != new.listen.ip());
        self.note(&keys::CLIENT_MODE, None, old.client_mode != new.client_mode);
        self.note(
            &keys::TERMINAL_ONLY,
            None,
            old.terminal_only != new.terminal_only,
        );
        self.note(&keys::HTTP1_ONLY, None, old.http1_only != new.http1_only);
        self.note(
            &keys::MAX_BODY,
            None,
            old.max_body_bytes != new.max_body_bytes,
        );
        self.note(
            &keys::EVENT_LOGGING,
            None,
            old.event_logging != new.event_logging,
        );
        self.note(
            &keys::FORWARD_COOKIES,
            None,
            old.forward_cookies != new.forward_cookies,
        );
        self.note(
            &keys::STRIP_OVERAGE_HEADERS,
            None,
            old.strip_overage_headers != new.strip_overage_headers,
        );
        self.note(
            &keys::STRIP_ORG_HEADER,
            None,
            old.strip_org_header != new.strip_org_header,
        );
        self.note(
            &keys::POOL_QUOTA_HEADERS,
            None,
            old.pool_quota_headers != new.pool_quota_headers,
        );
        self.note(
            &keys::HEADERS_TIMEOUT,
            None,
            old.headers_timeout != new.headers_timeout,
        );
        self.note(
            &keys::BODY_TIMEOUT,
            None,
            old.body_timeout != new.body_timeout,
        );
        self.note(&keys::MAX_SOCKETS, None, old.max_sockets != new.max_sockets);
        self.note(&keys::MAX_QUEUE, None, old.max_queue != new.max_queue);
        self.note(
            &keys::QUEUE_TIMEOUT,
            None,
            old.queue_timeout != new.queue_timeout,
        );
        self.note(
            &keys::SESSION_TITLES,
            None,
            old.session_titles != new.session_titles,
        );
        self.note(
            &keys::SESSION_TITLES_WIDTH,
            None,
            old.session_titles_width != new.session_titles_width,
        );
        self.note(
            &keys::SESSION_TITLES_PROJECTS_DIR,
            None,
            old.session_titles_projects_dir != new.session_titles_projects_dir,
        );
        self.proxy_runtime(old, new);
    }

    fn proxy_runtime(&mut self, old: &ProxyConfig, new: &ProxyConfig) {
        self.note(
            &keys::DRAIN_TIMEOUT_SECONDS,
            None,
            old.drain_timeout != new.drain_timeout,
        );
        self.note(&keys::PROXY_API_KEY, None, old.api_key != new.api_key);
        self.note(
            &keys::PROXY_TRUST_LOOPBACK,
            None,
            old.trust_loopback != new.trust_loopback,
        );
        if old.client_keys != new.client_keys {
            self.0.push(Change {
                key: "proxy.client_keys".to_owned(),
                applies: Applies::Reload,
            });
        }
        if old.usage_dimensions != new.usage_dimensions {
            self.0.push(Change {
                key: "proxy.usage_dimensions".to_owned(),
                applies: Applies::Reload,
            });
        }
        self.note(&keys::PROXY_LOG_DIR, None, old.log_dir != new.log_dir);
        self.note(&keys::PROXY_LOG_LEVEL, None, old.log_level != new.log_level);
        self.note(
            &keys::PROXY_LOG_MAX_BODY_BYTES,
            None,
            old.log_max_body_bytes != new.log_max_body_bytes,
        );
        self.note(
            &keys::PROXY_LOG_RETENTION_HOURS,
            None,
            old.log_retention_hours != new.log_retention_hours,
        );
        self.note(
            &keys::PROXY_CLIPROXY_API,
            None,
            old.cliproxy_api != new.cliproxy_api,
        );
        self.note(
            &keys::PROXY_UPSTREAM_PROXY,
            None,
            old.upstream_proxy != new.upstream_proxy,
        );
        self.note(&keys::PROXY_NO_PROXY, None, old.no_proxy != new.no_proxy);
        self.note(&keys::PROXY_UPSTREAM, None, old.upstream != new.upstream);
        self.note(
            &keys::PROXY_MESSAGE_THREADS,
            None,
            old.message_threads != new.message_threads,
        );
        self.note(
            &keys::PROXY_SYNTHESIZE_QUOTA_HEADERS,
            None,
            old.synthesize_quota_headers != new.synthesize_quota_headers,
        );
    }

    fn sx(&mut self, old: &SxConfig, new: &SxConfig) {
        self.note(&keys::SX_API_KEY, None, old.api_key != new.api_key);
        self.note(&keys::SX_MODE, None, old.mode != new.mode);
    }

    fn control(&mut self, old: &ControlConfig, new: &ControlConfig) {
        self.note(&keys::CONTROL_ENABLED, None, old.enabled != new.enabled);
        self.note(
            &keys::CONTROL_HOST,
            None,
            old.listen.ip() != new.listen.ip(),
        );
        self.note(
            &keys::CONTROL_PORT,
            None,
            old.listen.port() != new.listen.port(),
        );
    }

    fn display(&mut self, old: &DisplayConfig, new: &DisplayConfig) {
        self.note(
            &keys::QUOTA_BAR_PERCENT,
            None,
            old.quota_bar_percent != new.quota_bar_percent,
        );
        self.note(
            &keys::QUOTA_BAR_STRETCH,
            None,
            old.quota_bar_stretch != new.quota_bar_stretch,
        );
        self.note(
            &keys::ACCOUNT_SORT,
            None,
            old.account_sort != new.account_sort,
        );
    }

    /// Each account that either file has a table for, the older file's
    /// first.
    fn accounts(&mut self, old: &Config, new: &Config) {
        let mut names: Vec<&AccountName> =
            old.accounts.iter().map(|account| &account.name).collect();
        for account in &new.accounts {
            if !names.contains(&&account.name) {
                names.push(&account.name);
            }
        }
        for name in names {
            let (before, after) = (old.account(name), new.account(name));
            let shown = Some(name.as_str());
            self.note(&keys::PRIORITY, shown, before.priority != after.priority);
            self.note(
                &keys::DISPLAY_ORDER,
                shown,
                before.display_order != after.display_order,
            );
            self.note(
                &keys::ACCOUNT_THRESHOLD,
                shown,
                before.thresholds != after.thresholds,
            );
            self.note(&keys::ACCOUNT_MODELS, shown, before.models != after.models);
            self.note(
                &keys::ACCOUNT_ALLOWED_MODELS,
                shown,
                before.allowed_models != after.allowed_models,
            );
            self.note(
                &keys::ACCOUNT_ENDS_AT,
                shown,
                before.ends_at != after.ends_at,
            );
            self.note(
                &keys::ACCOUNT_MAX_USAGE,
                shown,
                before.max_usage != after.max_usage,
            );
            self.note(
                &keys::ACCOUNT_MAX_SPEND,
                shown,
                before.max_spend != after.max_spend,
            );
            self.note(
                &keys::ACCOUNT_ALLOW_EXTRA_USAGE,
                shown,
                before.allow_extra_usage != after.allow_extra_usage,
            );
            self.note(
                &keys::ACCOUNT_PREFER_EXTRA_USAGE,
                shown,
                before.prefer_extra_usage != after.prefer_extra_usage,
            );
            self.note(
                &keys::ACCOUNT_AUTO_REDEEM_RESET,
                shown,
                before.auto_redeem_reset != after.auto_redeem_reset,
            );
            self.note(
                &keys::ACCOUNT_ROUTING,
                shown,
                before.routing != after.routing,
            );
            self.note(
                &keys::ACCOUNT_UPSTREAM,
                shown,
                before.upstream != after.upstream,
            );
            self.note(
                &keys::ACCOUNT_MODEL_MAP,
                shown,
                before.model_map != after.model_map,
            );
            self.note(
                &keys::ACCOUNT_STRIP_REQUEST_FIELDS,
                shown,
                before.strip_request_fields != after.strip_request_fields,
            );
            self.note(
                &keys::ACCOUNT_MESSAGE_THREADS,
                shown,
                before.message_threads != after.message_threads,
            );
            self.note(&keys::ACCOUNT_CREDIT, shown, before.credit != after.credit);
            self.note(
                &keys::ACCOUNT_IMPORT_FROM,
                shown,
                before.import_from != after.import_from,
            );
        }
    }

    fn profiles(&mut self, old: &Config, new: &Config) {
        let mut names: Vec<&tug_domain::ProfileName> =
            old.profiles.iter().map(|p| &p.name).collect();
        for profile in &new.profiles {
            if !names.contains(&&profile.name) {
                names.push(&profile.name);
            }
        }
        for name in names {
            if old.profile(name) != new.profile(name) {
                self.0.push(Change {
                    key: keys::shown("profiles.*", Some(name.as_str())),
                    applies: Applies::Reload,
                });
            }
        }
    }

    fn tests(&mut self, old: Option<&TestConfig>, new: Option<&TestConfig>) {
        let none = TestConfig::default();
        let (old, new) = (old.unwrap_or(&none), new.unwrap_or(&none));
        self.note(&keys::TEST_UPSTREAM, None, old.upstream != new.upstream);
        self.note(
            &keys::TEST_CODEX_UPSTREAM,
            None,
            old.codex_upstream != new.codex_upstream,
        );
        self.note(
            &keys::TEST_CALLBACK_UPSTREAM,
            None,
            old.callback_upstream != new.callback_upstream,
        );
        self.note(
            &keys::TEST_SX_API_BASE,
            None,
            old.sx_api_base != new.sx_api_base,
        );
        self.note(
            &keys::TEST_COST_REPORT_UPSTREAM,
            None,
            old.cost_report_upstream != new.cost_report_upstream,
        );
        self.note(
            &keys::TEST_LOOPBACK,
            None,
            old.allow_loopback != new.allow_loopback,
        );
        self.note(
            &keys::TEST_TOKEN_ENDPOINT,
            None,
            old.token_endpoint != new.token_endpoint,
        );
        self.note(
            &keys::TEST_CODEX_TOKEN_ENDPOINT,
            None,
            old.codex_token_endpoint != new.codex_token_endpoint,
        );
        self.note(&keys::TEST_SEED, None, old.seed != new.seed);
        self.note(
            &keys::TEST_KEYCHAIN_BINARY,
            None,
            old.keychain_binary != new.keychain_binary,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(old: &str, new: &str) -> Vec<(String, Applies)> {
        let old: Config = old.parse().unwrap();
        old.diff(&new.parse().unwrap())
            .into_iter()
            .map(|change| (change.key, change.applies))
            .collect()
    }

    fn keys(old: &str, new: &str) -> Vec<String> {
        changes(old, new).into_iter().map(|(key, _)| key).collect()
    }

    #[test]
    fn the_same_settings_written_another_way_are_no_change() {
        assert_eq!(keys("", "[pool]\nswitch_threshold = 0.98\n"), [""; 0]);
        assert_eq!(
            keys(
                "[pool]\nswitch_threshold = 0.9\n",
                "[pool.switch_threshold]\ndefault = 0.9\n"
            ),
            [""; 0]
        );
        assert_eq!(keys("", "[accounts.work]\npriority = 0\n"), [""; 0]);
        assert_eq!(keys("", "[pool]\nmax_held = 256\n"), [""; 0]);
        assert_eq!(
            keys("[proxy]\nmax_body_bytes = 67108864\n", "# no proxy table\n"),
            [""; 0]
        );
    }

    #[test]
    fn a_reload_applies_the_pool_s_rules_and_a_restart_the_hold_the_ramp_and_the_listener() {
        let old = "[pool]\nswitch_threshold = 0.99\nhold_seconds = 0\n";
        let new = "\
[pool]
switch_threshold = { default = 0.99, unified7d_fable = 0.9 }
hold_seconds = 3600
storm_ramp.window_ms = 10000
max_held = 32

[proxy]
port = 4000
event_logging = \"block\"
";
        assert_eq!(
            changes(old, new),
            [
                ("pool.switch_threshold".to_owned(), Applies::Reload),
                ("pool.hold_seconds".to_owned(), Applies::Restart),
                ("pool.storm_ramp.window_ms".to_owned(), Applies::Restart),
                ("pool.max_held".to_owned(), Applies::Restart),
                ("proxy.port".to_owned(), Applies::Restart),
                ("proxy.event_logging".to_owned(), Applies::Reload),
            ]
        );
    }

    #[test]
    fn an_accounts_table_that_comes_goes_or_is_renamed_counts_by_its_settings() {
        let old = "[accounts.work]\npriority = 1\n\n[accounts.alt]\nswitch_threshold = 0.9\n";
        let new = "[accounts.main]\npriority = 1\n\n[accounts.\"my spare\"]\npriority = 2\n";
        assert_eq!(
            changes(old, new),
            [
                ("accounts.work.priority".to_owned(), Applies::Reload),
                ("accounts.alt.switch_threshold".to_owned(), Applies::Reload),
                ("accounts.main.priority".to_owned(), Applies::Reload),
                ("accounts.\"my spare\".priority".to_owned(), Applies::Reload),
            ]
        );
    }

    #[test]
    fn turning_testing_on_needs_a_restart_with_each_test_setting_it_brings() {
        let new =
            "testing = true\n[test]\nallow_loopback = true\nkeychain_binary = \"/var/tmp/sec\"\n";
        assert_eq!(
            changes("", new),
            [
                ("testing".to_owned(), Applies::Restart),
                ("test.allow_loopback".to_owned(), Applies::Restart),
                ("test.keychain_binary".to_owned(), Applies::Restart),
            ]
        );
        assert_eq!(
            keys(new, ""),
            ["testing", "test.allow_loopback", "test.keychain_binary"]
        );
    }

    #[test]
    fn proxy_privacy_and_session_titles_projects_dir_apply_on_reload() {
        let defaults = "\
[proxy]
forward_cookies = false
strip_overage_headers = true
strip_org_header = true
";
        assert_eq!(keys("", defaults), [""; 0]);

        let changed = "\
[proxy]
forward_cookies = true
strip_overage_headers = false
strip_org_header = false
session_titles.projects_dir = \"/var/tmp/projects\"
";
        assert_eq!(
            changes("", changed),
            [
                ("proxy.forward_cookies".to_owned(), Applies::Reload),
                ("proxy.strip_overage_headers".to_owned(), Applies::Reload),
                ("proxy.strip_org_header".to_owned(), Applies::Reload),
                (
                    "proxy.session_titles.projects_dir".to_owned(),
                    Applies::Reload
                ),
            ]
        );
    }
}
