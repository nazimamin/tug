//! Settings view and patch mappings for `GET /v1/settings`,
//! `PATCH /v1/settings`, and `POST /v1/server/reload`.

use std::collections::BTreeMap;

use tug_core::{
    AccountChoiceConfig, AccountSort as ConfigAccountSort, AdaptiveConfig,
    AdaptiveScoring as DomainScoring, CliProxyApiMode as ConfigCliProxyApiMode,
    ClientKeyScope as ConfigClientKeyScope, ClientMode as ConfigClientMode, ConfigSecret,
    ControlConfig, Core, DisplayConfig, DistributionMode as DomainDistribution, Edited, EventId,
    EventLogging as ConfigEventLogging, ExpiryRoutingSettings as DomainExpiry,
    LogLevel as ConfigLogLevel, MAX_SESSION_TITLES_WIDTH, MIN_SESSION_TITLES_WIDTH,
    PROBE_MAX_SECONDS, PROBE_MIN_SECONDS, Place as CorePlace, ProxyConfig, ReservationConfig,
    ResolvedUpstreamProxy, RoutingUrl, SessionAdviceConfig, SettingsView, StandingRuleConfig,
    SxMode as ConfigSxMode, SxStatus as CoreSxStatus, ThresholdEdit, UpstreamProxySetting,
    UpstreamProxySource, ValueSource as ConfigValueSource, WARMUP_MAX_SECONDS, WARMUP_MIN_SECONDS,
    WarmupSchedule as CoreWarmupSchedule, WarmupScheduleMode as CoreWarmupScheduleMode, WhenConfig,
    create_rolling_warmup_schedule, is_clear_word, local_timezone_name, parse_ends_at_str,
    validate_warmup_schedule,
};
use tug_domain::{
    AccountId, AccountName, AdvisorEligibility as DomainAdvisor, Bucket, Ratio, RuleName,
};
use tug_protocol::{
    AccountChoiceKind, AccountSort, AdaptiveScoring, AdaptiveSettings, AdvisorEligibility,
    CliProxyApiMode, ClientKeyScope, ClientKeySummary, ClientMode, CompactSettings,
    ControlSettings, DisplaySettings, DistributionMode, ErrorCode, EventLogging,
    ExpiryRoutingSettings, LogLevel, Place, PoolSettings, ProxySettings, RuleAccountsSpec, Secret,
    SessionTitleSettings, Settings, SettingsChanged, SettingsEdit, SettingsFile, SettingsPatch,
    SxMode, SxStatus, Text, ThresholdKey, Thresholds, UpstreamProxyStatus, UsageDimensionView,
    ValueSource, WarmupScheduleMode, WarmupScheduleSpec,
};

use super::rules::rule_color_in;
use super::unsupported;
use crate::reply::Refused;

/// The most edits one patch makes, in one write of the file.
const MOST_EDITS: usize = 8;

/// Maps the active settings view and config file metadata for wire replies.
pub(crate) fn map_settings(view: &SettingsView, last: EventId) -> Settings {
    let pool = view.pool();
    Settings {
        file: SettingsFile {
            path: Text::new(&view.path().display().to_string()),
            exists: view.exists(),
            // Uses the full check error (including table names) for local
            // status screens, matching `ServerState.config_fault`.
            fault: view.fault().map(Text::new),
            restart_needed: view
                .restart_needed()
                .iter()
                .map(|key| Text::new(key))
                .collect(),
        },
        pool: PoolSettings {
            switch_threshold: thresholds(pool.thresholds()),
            hold_seconds: pool.hold().as_secs(),
            prefer_soonest_weekly_reset: pool.prefer_soonest_weekly_reset(),
            switch_on_session_reset: pool.switch_on_session_reset(),
            advisor_eligibility: match pool.advisor() {
                DomainAdvisor::Strict => AdvisorEligibility::Strict,
                DomainAdvisor::Prefer => AdvisorEligibility::Prefer,
            },
            quota_probe_seconds: view.quota_probe_seconds(),
            probe_disabled_accounts: view.probe_disabled_accounts(),
            max_held: view.max_held(),
            compact_before_switch: Some({
                let compact = pool.compact_before_switch();
                CompactSettings {
                    enabled: compact.enabled(),
                    margin: compact.margin(),
                    min_body_bytes: u64::try_from(compact.min_body_bytes()).unwrap_or(u64::MAX),
                    cooldown_seconds: compact.cooldown_seconds(),
                }
            }),
            distribute_sessions: distribution_mode(pool.distribute()),
            persist_session_affinity: pool.persist_session_affinity(),
            adaptive_distribution: Some(adaptive_settings(pool.adaptive())),
            expiry_routing: Some(expiry_routing(pool.expiry())),
            warmup_seconds: view.warmup_seconds(),
            warmup_schedule: view.warmup_schedule().map(super::warmup::schedule),
            auto_redeem_resets: pool.auto_redeem_resets(),
            codex_redeem_policy: Some(super::resets::policy(pool.codex_redeem_policy())),
            session_advice: Some(super::advice::settings(pool.session_advice())),
        },
        proxy: Some(proxy_out(view.proxy(), view.upstream_proxy())),
        control: Some(control_out(view.control())),
        display: Some(display_out(view.display())),
        sx: Some(sx_status_out(view.sx())),
        sources: sources_out(view.sources()),
        last_event: Text::new(&last.to_string()),
    }
}

pub(crate) fn distribution_mode(mode: DomainDistribution) -> DistributionMode {
    match mode {
        DomainDistribution::Off => DistributionMode::Off,
        DomainDistribution::Even => DistributionMode::Even,
        DomainDistribution::Adaptive => DistributionMode::Adaptive,
        DomainDistribution::Load => DistributionMode::Load,
    }
}

pub(crate) fn adaptive_scoring(scoring: DomainScoring) -> AdaptiveScoring {
    match scoring {
        DomainScoring::Burndown => AdaptiveScoring::Burndown,
        DomainScoring::Pressure => AdaptiveScoring::Pressure,
    }
}

fn adaptive_settings(cfg: &AdaptiveConfig) -> AdaptiveSettings {
    AdaptiveSettings {
        max_sample_age_ms: u64::try_from(cfg.max_sample_age_ms).unwrap_or(0),
        lookahead_ms: u64::try_from(cfg.lookahead_ms).unwrap_or(0),
        burn_window_ms: u64::try_from(cfg.burn_window_ms).unwrap_or(0),
        burn_alpha: cfg.burn_alpha,
        min_reserve: cfg.min_reserve,
        max_reserve: cfg.max_reserve,
        initial_burn_rate: cfg.initial_burn_rate,
        initial_conc_cap: cfg.initial_conc_cap,
        min_conc_cap: cfg.min_conc_cap,
        max_conc_cap: cfg.max_conc_cap,
        conc_backoff: cfg.conc_backoff,
        conc_backoff_to: cfg.conc_backoff_to,
        conc_growth: cfg.conc_growth,
        max_burn_boost: cfg.max_burn_boost,
        scoring: adaptive_scoring(cfg.scoring),
        pressure_five_hour: cfg.pressure_five_hour,
        five_hour_soft_margin: cfg.five_hour_soft_margin,
    }
}

pub(crate) fn expiry_routing(cfg: DomainExpiry) -> ExpiryRoutingSettings {
    ExpiryRoutingSettings {
        enabled: cfg.enabled,
        tolerance: cfg.tolerance,
        preempt: cfg.preempt,
        reclaim_hours: cfg.reclaim_hours,
        reclaim_across_organizations: cfg.reclaim_across_organizations,
    }
}

fn proxy_out(proxy: &ProxyConfig, active_upstream: &ResolvedUpstreamProxy) -> ProxySettings {
    let listen = proxy.listen();
    ProxySettings {
        host: Text::new(&listen.ip().to_string()),
        port: listen.port(),
        default_client_mode: match proxy.client_mode() {
            ConfigClientMode::Mitm => ClientMode::Mitm,
            ConfigClientMode::BaseUrl => ClientMode::BaseUrl,
        },
        terminal_only: proxy.terminal_only(),
        http1_only: proxy.http1_only(),
        max_body_bytes: proxy.max_body_bytes().map_or(0, std::num::NonZeroU64::get),
        event_logging: match proxy.event_logging() {
            ConfigEventLogging::Hide => EventLogging::Hide,
            ConfigEventLogging::Block => EventLogging::Block,
            ConfigEventLogging::Show => EventLogging::Show,
        },
        forward_cookies: proxy.forward_cookies(),
        strip_overage_headers: proxy.strip_overage_headers(),
        strip_org_header: proxy.strip_org_header(),
        pool_quota_headers: proxy.pool_quota_headers(),
        upstream_headers_timeout_ms: u64::try_from(proxy.headers_timeout().as_millis())
            .unwrap_or(u64::MAX),
        upstream_body_timeout_ms: u64::try_from(proxy.body_timeout().as_millis())
            .unwrap_or(u64::MAX),
        upstream_max_sockets: proxy.max_sockets().get(),
        upstream_max_queue: proxy.max_queue(),
        upstream_queue_timeout_ms: u64::try_from(proxy.queue_timeout().as_millis())
            .unwrap_or(u64::MAX),
        session_titles: SessionTitleSettings {
            enabled: proxy.session_titles_enabled(),
            width: proxy.session_titles_width(),
            projects_dir: proxy
                .session_titles_projects_dir()
                .map(|p| Text::new(&p.display().to_string())),
        },
        drain_timeout_seconds: proxy.drain_timeout().map(|d| d.as_secs_f64()),
        api_key_configured: proxy.api_key().is_some(),
        trust_loopback: proxy.trust_loopback(),
        client_keys: proxy
            .client_keys()
            .iter()
            .map(|entry| ClientKeySummary {
                name: Text::new(entry.name()),
                scope: match entry.scope() {
                    ConfigClientKeyScope::Full => ClientKeyScope::Full,
                    ConfigClientKeyScope::Read => ClientKeyScope::Read,
                    ConfigClientKeyScope::Inference => ClientKeyScope::Inference,
                },
                weekly_usd: entry.weekly_usd(),
            })
            .collect(),
        usage_dimensions: proxy
            .usage_dimensions()
            .iter()
            .map(|dim| UsageDimensionView {
                name: Text::new(dim.name()),
                header: Text::new(dim.header()),
            })
            .collect(),
        log_dir: proxy.log_dir().map(|p| Text::new(&p.display().to_string())),
        log_level: match proxy.log_level() {
            ConfigLogLevel::Off => LogLevel::Off,
            ConfigLogLevel::Headers => LogLevel::Headers,
            ConfigLogLevel::Body => LogLevel::Body,
        },
        log_max_body_bytes: proxy.log_max_body_bytes(),
        log_retention_hours: proxy.log_retention_hours(),
        cliproxy_api: match proxy.cliproxy_api() {
            ConfigCliProxyApiMode::Off => CliProxyApiMode::Off,
            ConfigCliProxyApiMode::Read => CliProxyApiMode::Read,
        },
        upstream_proxy: match proxy.upstream_proxy() {
            UpstreamProxySetting::Url(url) => Some(Text::new(&url.masked())),
            UpstreamProxySetting::InheritEnv | UpstreamProxySetting::Disabled => None,
        },
        upstream_proxy_disabled: matches!(proxy.upstream_proxy(), UpstreamProxySetting::Disabled),
        no_proxy: proxy.no_proxy().map(Text::new),
        active_upstream_proxy: Some(upstream_proxy_status(active_upstream)),
        upstream: proxy.upstream().map(|u| Text::new(u.as_str())),
        message_threads: proxy.message_threads(),
        synthesize_quota_headers: proxy.synthesize_quota_headers(),
    }
}

/// Maps the core's resolved fleet upstream proxy into its wire representation
/// (proxy passwords are always masked).
pub(crate) fn upstream_proxy_status(resolved: &ResolvedUpstreamProxy) -> UpstreamProxyStatus {
    let source = match &resolved.source {
        UpstreamProxySource::Config => "config".to_owned(),
        UpstreamProxySource::Disabled => "disabled".to_owned(),
        UpstreamProxySource::Env(var) => format!("env:{var}"),
        UpstreamProxySource::SelfProxy { .. } => "self_proxy".to_owned(),
        UpstreamProxySource::None => "none".to_owned(),
    };
    UpstreamProxyStatus {
        proxy: resolved.proxy.as_ref().map(|u| Text::new(&u.masked())),
        source: Text::new(&source),
        no_proxy: resolved.no_proxy.as_deref().map(Text::new),
    }
}

/// Maps the core's `sx.org` status into its wire representation (never exposes
/// API key or proxy credentials).
pub(crate) fn sx_status_out(status: &CoreSxStatus) -> SxStatus {
    SxStatus {
        configured: status.configured,
        mode: match status.mode {
            ConfigSxMode::Off => SxMode::Off,
            ConfigSxMode::On429 => SxMode::On429,
            ConfigSxMode::Always => SxMode::Always,
        },
        provisioned: status.provisioned,
        proxy: status.proxy.as_deref().map(Text::new),
        last_error: status.last_error.as_deref().map(Text::new),
    }
}

fn control_out(control: ControlConfig) -> ControlSettings {
    ControlSettings {
        enabled: control.enabled(),
        host: Text::new(&control.listen().ip().to_string()),
        port: control.listen().port(),
    }
}

fn display_out(display: &DisplayConfig) -> DisplaySettings {
    DisplaySettings {
        quota_bar_percent: display.quota_bar_percent(),
        quota_bar_stretch: display.quota_bar_stretch(),
        account_sort: match display.account_sort() {
            ConfigAccountSort::Arranged => AccountSort::Arranged,
            ConfigAccountSort::SessionReset => AccountSort::SessionReset,
            ConfigAccountSort::WeeklyReset => AccountSort::WeeklyReset,
            ConfigAccountSort::SonnetReset => AccountSort::SonnetReset,
            ConfigAccountSort::FableReset => AccountSort::FableReset,
        },
    }
}

fn sources_out(
    sources: &BTreeMap<&'static str, ConfigValueSource>,
) -> BTreeMap<String, ValueSource> {
    sources
        .iter()
        .map(|(&key, &src)| {
            let wire = match src {
                ConfigValueSource::Default => ValueSource::Default,
                ConfigValueSource::File => ValueSource::File,
            };
            (key.to_owned(), wire)
        })
        .collect()
}

/// Every metered domain bucket in config-file order.
///
/// `tug_domain::Bucket` does not expose an `ALL` constant, so [`key_of`] is
/// exhaustive and a unit test verifies that this list stays in sync.
const BUCKETS: [Bucket; 6] = [
    Bucket::FiveHour,
    Bucket::Weekly,
    Bucket::Sonnet,
    Bucket::Fable,
    Bucket::Tokens,
    Bucket::Requests,
];

/// The key of a bucket's entry in a threshold table, as the config file
/// keys it.
pub(crate) fn key_of(bucket: Bucket) -> ThresholdKey {
    match bucket {
        Bucket::FiveHour => ThresholdKey::Unified5h,
        Bucket::Weekly => ThresholdKey::Unified7d,
        Bucket::Sonnet => ThresholdKey::Unified7dSonnet,
        Bucket::Fable => ThresholdKey::Unified7dFable,
        Bucket::Tokens => ThresholdKey::Tokens,
        Bucket::Requests => ThresholdKey::Requests,
    }
}

/// The pool's thresholds: its default, and each bucket's own entry where
/// the config file gives one.
pub(crate) fn thresholds(thresholds: &tug_domain::Thresholds) -> Thresholds {
    std::iter::once((ThresholdKey::Default, thresholds.default_ratio().value()))
        .chain(entries(|bucket| thresholds.own(bucket)))
        .collect()
}

/// Each bucket's own entry, where `own` gives one.
pub(crate) fn entries(
    own: impl Fn(Bucket) -> Option<Ratio>,
) -> impl Iterator<Item = (ThresholdKey, f64)> {
    BUCKETS
        .into_iter()
        .filter_map(move |bucket| own(bucket).map(|ratio| (key_of(bucket), ratio.value())))
}

/// The reply of `PATCH /v1/settings`: `settings` as they stand after the
/// edit, and what the edit did.
pub(crate) fn changed(settings: Settings, edited: &Edited) -> SettingsChanged {
    SettingsChanged {
        settings,
        dropped: edited.dropped.iter().map(|key| key_on_wire(*key)).collect(),
        accounts: edited.accounts.iter().map(super::account::one).collect(),
    }
}

fn key_on_wire(key: tug_core::ThresholdKey) -> ThresholdKey {
    match key {
        tug_core::ThresholdKey::Default => ThresholdKey::Default,
        tug_core::ThresholdKey::Bucket(bucket) => key_of(bucket),
    }
}

/// The body of `PATCH /v1/settings` as the core's edits: one to eight, each
/// with a value its setting may hold.
pub(crate) fn edits(
    core: &Core,
    patch: SettingsPatch,
) -> Result<Vec<tug_core::SettingsEdit>, Refused> {
    if patch.edits.is_empty() || patch.edits.len() > MOST_EDITS {
        let detail = format!("a patch makes one to {MOST_EDITS} edits");
        return Err(Refused::new(
            ErrorCode::BadRequest,
            Some(Text::new(&detail)),
        ));
    }
    patch.edits.into_iter().map(|e| edit(core, e)).collect()
}

fn edit(core: &Core, edit: SettingsEdit) -> Result<tug_core::SettingsEdit, Refused> {
    use tug_core::SettingsEdit as CoreEdit;
    Ok(match edit {
        SettingsEdit::SwitchThreshold { ratio } => {
            CoreEdit::PoolThreshold(ThresholdEdit::Whole(self::ratio(ratio)?))
        }
        SettingsEdit::SwitchThresholdEntry { key, ratio } => {
            CoreEdit::PoolThreshold(ThresholdEdit::Entry(self::key(key)?, self::ratio(ratio)?))
        }
        SettingsEdit::SwitchThresholdDrop { key } => edit_threshold_drop(key)?,
        SettingsEdit::Priority { account, place } => CoreEdit::Priority {
            account: AccountId::from(account),
            place: self::place(place)?,
        },
        SettingsEdit::UpsertStandingRule {
            name,
            when,
            accounts,
            model,
            bucket,
            on_unavailable,
            provider,
            color,
        } => edit_upsert_standing_rule(
            core,
            StandingRuleInput {
                name,
                when,
                accounts,
                model,
                bucket,
                on_unavailable,
                provider,
                color,
            },
        )?,
        SettingsEdit::RemoveStandingRule { name } => {
            let name = RuleName::new(&name).map_err(|e| invalid(&e.to_string()))?;
            CoreEdit::RemoveStandingRule(name)
        }
        SettingsEdit::UpsertProfileReservation {
            profile,
            account,
            models,
            others,
            permanent,
        } => CoreEdit::UpsertProfileReservation {
            profile: super::rules::profile_name(&profile)?,
            reservation: ReservationConfig {
                account: account_name(core, account)?,
                models: super::rules::patterns(models)?,
                others: super::rules::others_in(others)?,
                permanent,
            },
        },
        SettingsEdit::RemoveProfileReservation { profile, models } => {
            CoreEdit::RemoveProfileReservation {
                profile: super::rules::profile_name(&profile)?,
                models: super::rules::patterns(models)?,
            }
        }
        SettingsEdit::PreferSoonestWeeklyReset { enabled } => {
            CoreEdit::PreferSoonestWeeklyReset(enabled)
        }
        SettingsEdit::SwitchOnSessionReset { enabled } => CoreEdit::SwitchOnSessionReset(enabled),
        SettingsEdit::AdvisorEligibility { mode } => {
            CoreEdit::AdvisorEligibility(advisor_in(mode)?)
        }
        SettingsEdit::DistributeSessions { mode } => {
            CoreEdit::DistributeSessions(distribution_mode_in(mode)?)
        }
        SettingsEdit::PersistSessionAffinity { enabled } => {
            CoreEdit::PersistSessionAffinity(enabled)
        }
        SettingsEdit::ClientMode { mode } => CoreEdit::ClientMode(client_mode_in(mode)?),
        SettingsEdit::TerminalOnly { enabled } => CoreEdit::TerminalOnly(enabled),
        SettingsEdit::EventLogging { mode } => CoreEdit::EventLogging(event_logging_in(mode)?),
        SettingsEdit::SessionTitlesEnabled { enabled } => CoreEdit::SessionTitlesEnabled(enabled),
        SettingsEdit::SessionTitlesWidth { width } => edit_session_titles_width(width)?,
        SettingsEdit::QuotaBarPercent { enabled } => CoreEdit::QuotaBarPercent(enabled),
        SettingsEdit::QuotaBarStretch { enabled } => CoreEdit::QuotaBarStretch(enabled),
        SettingsEdit::AccountSort { sort } => CoreEdit::AccountSort(account_sort_in(sort)?),
        SettingsEdit::DisplayOrder { account, order } => CoreEdit::DisplayOrder {
            account: AccountId::from(account),
            order,
        },
        SettingsEdit::QuotaProbeSeconds { seconds } => edit_quota_probe_seconds(seconds)?,
        SettingsEdit::ProbeDisabledAccounts { enabled } => CoreEdit::ProbeDisabledAccounts(enabled),
        SettingsEdit::WarmupSeconds { seconds } => edit_warmup_seconds(seconds)?,
        SettingsEdit::WarmupSchedule { schedule } => edit_warmup_schedule(core, schedule)?,
        SettingsEdit::AutoRedeemResets { enabled } => CoreEdit::AutoRedeemResets(enabled),
        SettingsEdit::SessionAdvice {
            enabled,
            max_context_tokens,
            cooldown_minutes,
            ask,
        } => edit_session_advice(enabled, max_context_tokens, cooldown_minutes, ask)?,
        SettingsEdit::AccountAutoRedeemReset { account, enabled } => {
            CoreEdit::AccountAutoRedeemReset {
                account: AccountId::from(account),
                enabled,
            }
        }
        SettingsEdit::EndsAt { account, ends_at } => edit_ends_at(account, ends_at)?,
        SettingsEdit::AllowedModels { account, models } => edit_allowed_models(account, models)?,
        SettingsEdit::AccountRouting { account, routing } => {
            let parsed = super::account::parse_optional_routing(routing.as_ref())?;
            CoreEdit::AccountRouting {
                account: AccountId::from(account),
                routing: parsed,
            }
        }
        SettingsEdit::UpstreamProxy { proxy, disabled } => edit_upstream_proxy(proxy, disabled)?,
        SettingsEdit::NoProxy { no_proxy } => {
            let cleaned = no_proxy
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            CoreEdit::NoProxy(cleaned)
        }
        SettingsEdit::SxMode { mode } => CoreEdit::SxMode(sx_mode_in(mode)?),
        SettingsEdit::SxApiKey { api_key } => {
            let trimmed = api_key.expose().trim();
            if trimmed.is_empty() {
                return Err(invalid("sx.api_key must not be empty"));
            }
            CoreEdit::SxApiKey(ConfigSecret::new(trimmed))
        }
        SettingsEdit::ClearSxApiKey => CoreEdit::ClearSxApiKey,
        _ => return Err(unsupported("this server does not make that edit")),
    })
}

fn edit_warmup_seconds(seconds: u32) -> Result<tug_core::SettingsEdit, Refused> {
    if seconds == 0 || (WARMUP_MIN_SECONDS..=WARMUP_MAX_SECONDS).contains(&seconds) {
        Ok(tug_core::SettingsEdit::WarmupSeconds(seconds))
    } else {
        Err(invalid(
            "pool.warmup_seconds must be 0 or between 60 and 604800",
        ))
    }
}

fn edit_warmup_schedule(
    core: &Core,
    schedule: Option<WarmupScheduleSpec>,
) -> Result<tug_core::SettingsEdit, Refused> {
    let Some(spec) = schedule else {
        return Ok(tug_core::SettingsEdit::WarmupSchedule(None));
    };
    let tz = if spec.timezone.trim().is_empty() || spec.timezone.eq_ignore_ascii_case("local") {
        local_timezone_name()
    } else {
        spec.timezone
    };
    let mode = match spec.mode {
        WarmupScheduleMode::Reset => CoreWarmupScheduleMode::Reset,
        WarmupScheduleMode::Rolling => CoreWarmupScheduleMode::Rolling,
        WarmupScheduleMode::Unknown | _ => {
            return Err(unsupported(
                "this server does not know that warmup schedule mode",
            ));
        }
    };
    let parsed = if mode == CoreWarmupScheduleMode::Rolling && spec.anchor_reset_at.is_none() {
        create_rolling_warmup_schedule(&spec.reset_time, &tz, core.now())
            .map_err(|why| invalid(&why))?
    } else {
        let raw = CoreWarmupSchedule {
            mode,
            reset_time: spec.reset_time,
            timezone: tz,
            anchor_reset_at: spec.anchor_reset_at,
        };
        validate_warmup_schedule(&raw).map_err(|why| invalid(&why))?
    };
    Ok(tug_core::SettingsEdit::WarmupSchedule(Some(parsed)))
}

fn edit_session_advice(
    enabled: bool,
    max_context_tokens: u64,
    cooldown_minutes: u32,
    ask: bool,
) -> Result<tug_core::SettingsEdit, Refused> {
    let cfg = SessionAdviceConfig::new(enabled, max_context_tokens, cooldown_minutes, ask)
        .map_err(|e| invalid(&e.to_string()))?;
    Ok(tug_core::SettingsEdit::SessionAdvice(cfg))
}

fn edit_threshold_drop(key: ThresholdKey) -> Result<tug_core::SettingsEdit, Refused> {
    match self::key(key)? {
        tug_core::ThresholdKey::Bucket(bucket) => Ok(tug_core::SettingsEdit::PoolThreshold(
            ThresholdEdit::Drop(bucket),
        )),
        // The default is the fallback.
        tug_core::ThresholdKey::Default => Err(invalid(
            "the default threshold is the fallback: set it to a number",
        )),
    }
}

struct StandingRuleInput {
    name: String,
    when: tug_protocol::RuleWhenSpec,
    accounts: Option<tug_protocol::RuleAccountsSpec>,
    model: Option<tug_protocol::RuleModelSpec>,
    bucket: Option<ThresholdKey>,
    on_unavailable: Option<tug_protocol::OnUnavailable>,
    provider: Option<tug_protocol::Provider>,
    color: Option<tug_protocol::RuleColor>,
}

fn edit_upsert_standing_rule(
    core: &Core,
    input: StandingRuleInput,
) -> Result<tug_core::SettingsEdit, Refused> {
    let name = RuleName::new(&input.name).map_err(|e| invalid(&e.to_string()))?;
    let mut when = super::rules::when_in(input.when)?;
    if let Some(p) = input.provider {
        let p = super::rules::provider_in(p)?;
        if when.provider.is_none() {
            when.provider = Some(p);
        }
    }
    let accounts = input
        .accounts
        .map(|spec| account_choice_config(core, spec))
        .transpose()?;
    let model = input.model.map(super::rules::model_in).transpose()?;
    let bucket = input.bucket.map(weekly_bucket).transpose()?;
    let on_unavailable = input
        .on_unavailable
        .map(super::rules::on_unavailable_in)
        .transpose()?;
    let color = input.color.map(rule_color_in).transpose()?;
    Ok(tug_core::SettingsEdit::UpsertStandingRule(
        StandingRuleConfig {
            name,
            when: WhenConfig {
                provider: when.provider,
                models: when.models,
            },
            accounts,
            model,
            bucket,
            on_unavailable,
            color,
        },
    ))
}

fn edit_session_titles_width(width: u16) -> Result<tug_core::SettingsEdit, Refused> {
    if !(MIN_SESSION_TITLES_WIDTH..=MAX_SESSION_TITLES_WIDTH).contains(&width) {
        return Err(invalid(&format!(
            "session_titles.width must be between {MIN_SESSION_TITLES_WIDTH} and {MAX_SESSION_TITLES_WIDTH}"
        )));
    }
    Ok(tug_core::SettingsEdit::SessionTitlesWidth(width))
}

fn edit_quota_probe_seconds(seconds: u32) -> Result<tug_core::SettingsEdit, Refused> {
    if seconds != 0 && !(PROBE_MIN_SECONDS..=PROBE_MAX_SECONDS).contains(&seconds) {
        return Err(invalid(&format!(
            "pool.quota_probe_seconds must be 0 or between {PROBE_MIN_SECONDS} and {PROBE_MAX_SECONDS}"
        )));
    }
    Ok(tug_core::SettingsEdit::QuotaProbeSeconds(seconds))
}

fn edit_ends_at(account: u64, ends_at: Option<String>) -> Result<tug_core::SettingsEdit, Refused> {
    if let Some(ref raw) = ends_at
        && parse_ends_at_str(raw).is_none()
    {
        return Err(invalid(
            "ends_at must be an ISO 8601 date/time or positive epoch milliseconds",
        ));
    }
    Ok(tug_core::SettingsEdit::EndsAt {
        account: AccountId::from(account),
        value: ends_at,
    })
}

fn edit_allowed_models(
    account: u64,
    models: Vec<String>,
) -> Result<tug_core::SettingsEdit, Refused> {
    let parsed = super::rules::patterns(models)?;
    Ok(tug_core::SettingsEdit::AllowedModels {
        account: AccountId::from(account),
        models: parsed,
    })
}

fn edit_upstream_proxy(
    proxy: Option<Secret>,
    disabled: bool,
) -> Result<tug_core::SettingsEdit, Refused> {
    if disabled {
        return Ok(tug_core::SettingsEdit::UpstreamProxy(
            UpstreamProxySetting::Disabled,
        ));
    }
    let Some(secret) = proxy else {
        return Ok(tug_core::SettingsEdit::UpstreamProxy(
            UpstreamProxySetting::InheritEnv,
        ));
    };
    let raw = secret.expose().trim();
    if is_clear_word(raw) {
        return Ok(tug_core::SettingsEdit::UpstreamProxy(
            UpstreamProxySetting::InheritEnv,
        ));
    }
    let parsed = RoutingUrl::parse_http_proxy(raw)
        .map_err(|err| Refused::new(ErrorCode::InvalidRouting, Some(Text::new(&err))))?;
    Ok(tug_core::SettingsEdit::UpstreamProxy(
        UpstreamProxySetting::Url(parsed),
    ))
}

fn sx_mode_in(mode: SxMode) -> Result<ConfigSxMode, Refused> {
    match mode {
        SxMode::Off => Ok(ConfigSxMode::Off),
        SxMode::On429 => Ok(ConfigSxMode::On429),
        SxMode::Always => Ok(ConfigSxMode::Always),
        SxMode::Unknown | _ => Err(unsupported("this server does not know that sx mode")),
    }
}

fn advisor_in(mode: AdvisorEligibility) -> Result<DomainAdvisor, Refused> {
    match mode {
        AdvisorEligibility::Strict => Ok(DomainAdvisor::Strict),
        AdvisorEligibility::Prefer => Ok(DomainAdvisor::Prefer),
        AdvisorEligibility::Unknown | _ => Err(unsupported(
            "this server does not know that advisor eligibility",
        )),
    }
}

fn distribution_mode_in(mode: DistributionMode) -> Result<DomainDistribution, Refused> {
    match mode {
        DistributionMode::Off => Ok(DomainDistribution::Off),
        DistributionMode::Even => Ok(DomainDistribution::Even),
        DistributionMode::Adaptive => Ok(DomainDistribution::Adaptive),
        DistributionMode::Load => Ok(DomainDistribution::Load),
        DistributionMode::Unknown | _ => Err(unsupported(
            "this server does not know that session distribution mode",
        )),
    }
}

fn client_mode_in(mode: ClientMode) -> Result<ConfigClientMode, Refused> {
    match mode {
        ClientMode::Mitm => Ok(ConfigClientMode::Mitm),
        ClientMode::BaseUrl => Ok(ConfigClientMode::BaseUrl),
        ClientMode::Unknown | _ => Err(unsupported("this server does not know that client mode")),
    }
}

fn event_logging_in(mode: EventLogging) -> Result<ConfigEventLogging, Refused> {
    match mode {
        EventLogging::Hide => Ok(ConfigEventLogging::Hide),
        EventLogging::Block => Ok(ConfigEventLogging::Block),
        EventLogging::Show => Ok(ConfigEventLogging::Show),
        EventLogging::Unknown | _ => {
            Err(unsupported("this server does not know that event logging"))
        }
    }
}

fn account_sort_in(sort: AccountSort) -> Result<ConfigAccountSort, Refused> {
    match sort {
        AccountSort::Arranged => Ok(ConfigAccountSort::Arranged),
        AccountSort::SessionReset => Ok(ConfigAccountSort::SessionReset),
        AccountSort::WeeklyReset => Ok(ConfigAccountSort::WeeklyReset),
        AccountSort::SonnetReset => Ok(ConfigAccountSort::SonnetReset),
        AccountSort::FableReset => Ok(ConfigAccountSort::FableReset),
        AccountSort::Unknown | _ => Err(unsupported("this server does not know that account sort")),
    }
}

fn account_name(core: &Core, id: u64) -> Result<AccountName, Refused> {
    core.account(AccountId::from(id))
        .map(|(view, _)| view.account().name().clone())
        .ok_or_else(|| Refused::new(ErrorCode::UnknownAccount, None))
}

fn account_choice_config(
    core: &Core,
    spec: RuleAccountsSpec,
) -> Result<AccountChoiceConfig, Refused> {
    let names: Vec<AccountName> = spec
        .accounts
        .into_iter()
        .map(|id| account_name(core, id))
        .collect::<Result<_, _>>()?;
    match spec.kind {
        AccountChoiceKind::Prefer => Ok(AccountChoiceConfig::Prefer(names)),
        AccountChoiceKind::Only => Ok(AccountChoiceConfig::Only(names)),
        AccountChoiceKind::Unknown | _ => {
            Err(unsupported("this server does not know that account choice"))
        }
    }
}

fn weekly_bucket(key: ThresholdKey) -> Result<Bucket, Refused> {
    match key {
        ThresholdKey::Unified7d => Ok(Bucket::Weekly),
        ThresholdKey::Unified7dSonnet => Ok(Bucket::Sonnet),
        ThresholdKey::Unified7dFable => Ok(Bucket::Fable),
        ThresholdKey::Default
        | ThresholdKey::Unified5h
        | ThresholdKey::Tokens
        | ThresholdKey::Requests => Err(invalid(
            "a standing rule's bucket must be unified7d, unified7d_sonnet, or unified7d_fable",
        )),
        ThresholdKey::Unknown | _ => Err(unsupported("this server does not know that bucket")),
    }
}

/// A threshold as the config file keeps it. The command line turns a
/// percentage into it.
fn ratio(ratio: f64) -> Result<Ratio, Refused> {
    Ratio::new(ratio).map_err(|_| invalid("a switch threshold is a number above 0 and at most 1"))
}

/// The entry `key` names, by [`key_of`]'s table read backwards.
fn key(key: ThresholdKey) -> Result<tug_core::ThresholdKey, Refused> {
    if key == ThresholdKey::Default {
        return Ok(tug_core::ThresholdKey::Default);
    }
    BUCKETS
        .into_iter()
        .find(|bucket| key_of(*bucket) == key)
        .map(tug_core::ThresholdKey::Bucket)
        .ok_or_else(|| unsupported("this server does not know that threshold"))
}

fn place(place: Place) -> Result<CorePlace, Refused> {
    Ok(match place {
        Place::At { priority } => CorePlace::At(priority),
        Place::First => CorePlace::First,
        Place::Last => CorePlace::Last,
        _ => return Err(unsupported("this server does not know that place")),
    })
}

fn invalid(why: &str) -> Refused {
    Refused::new(ErrorCode::InvalidSetting, Some(Text::new(why)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each bucket of the domain is in [`BUCKETS`] once, with a key of its
    /// own, and each key of the wire but `default` names one. The `match`
    /// has no catch-all, so a new bucket stops the build here until it is
    /// listed.
    #[test]
    fn each_bucket_has_one_key_and_each_key_one_bucket() {
        for bucket in BUCKETS {
            match bucket {
                Bucket::FiveHour
                | Bucket::Weekly
                | Bucket::Sonnet
                | Bucket::Fable
                | Bucket::Tokens
                | Bucket::Requests => {}
            }
        }
        let keys: Vec<ThresholdKey> = BUCKETS.into_iter().map(key_of).collect();
        let mut wire: Vec<ThresholdKey> = ThresholdKey::KNOWN.to_vec();
        wire.retain(|key| *key != ThresholdKey::Default);
        assert_eq!(keys, wire);
        for wire in wire {
            assert!(matches!(key(wire), Ok(tug_core::ThresholdKey::Bucket(_))));
        }
        assert!(matches!(
            key(ThresholdKey::Default),
            Ok(tug_core::ThresholdKey::Default)
        ));
        assert!(key(ThresholdKey::Unknown).is_err());
    }
}
