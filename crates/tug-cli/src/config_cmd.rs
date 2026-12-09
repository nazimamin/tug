//! `tug config [path|show|check|schema]`: inspect config path, active settings
//! with `default`/`file` source provenance, validate the file on disk, or print
//! `schemas/config.schema.json`.

use serde::Serialize;
use tug_client::Error as ClientError;
use tug_config::ConfigFile;
use tug_protocol::{
    AccountSort, AdvisorEligibility, ClientMode, EventLogging, Settings, Text, ThresholdKey,
    ValueSource,
};

use crate::cli::{ConfigAction, ConfigArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

#[derive(Debug, Serialize)]
struct ConfigCheckJson {
    path: Text,
    exists: bool,
    ok: bool,
    error: Option<Text>,
}

/// Runs `tug config`.
pub(crate) async fn run(args: &ConfigArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => show(false, context).await,
        Some(ConfigAction::Path) => path(context),
        Some(ConfigAction::Show(s)) => show(s.json, context).await,
        Some(ConfigAction::Check(c)) => check(c.json, context),
        Some(ConfigAction::Schema) => schema(context),
    }
}

fn path(context: &mut Context) -> Result<Exit, Error> {
    let config_path = server::config_path(context)?;
    context.print(&Line::of("").text(&server::shown_path(&config_path)));
    Ok(Exit::SUCCESS)
}

fn schema(context: &mut Context) -> Result<Exit, Error> {
    let rendered = tug_config::json_schema();
    for line in rendered.lines() {
        context.print(&Line::of("").text(&Text::new(line)));
    }
    Ok(Exit::SUCCESS)
}

fn check(as_json: bool, context: &mut Context) -> Result<Exit, Error> {
    let config_path = server::config_path(context)?;
    let exists = config_path.exists();
    match ConfigFile::read(&config_path) {
        Ok(_) => {
            if as_json {
                context.print_json(&ConfigCheckJson {
                    path: server::shown_path(&config_path),
                    exists,
                    ok: true,
                    error: None,
                })?;
                return Ok(Exit::SUCCESS);
            }
            if exists {
                context.print(&Line::of("Config OK: ").text(&server::shown_path(&config_path)));
            } else {
                context.print(
                    &Line::of("Config OK (file does not exist; defaults apply): ")
                        .text(&server::shown_path(&config_path)),
                );
            }
            Ok(Exit::SUCCESS)
        }
        Err(err) => {
            let msg = Text::new(&err.to_string());
            if as_json {
                context.print_json(&ConfigCheckJson {
                    path: server::shown_path(&config_path),
                    exists,
                    ok: false,
                    error: Some(msg),
                })?;
                return Ok(Exit::FAILURE);
            }
            context.say(
                &Line::of("Config invalid (")
                    .text(&server::shown_path(&config_path))
                    .word("): ")
                    .text(&msg),
            );
            Ok(Exit::FAILURE)
        }
    }
}

async fn show(as_json: bool, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match client.settings().await {
        Ok(settings) => {
            if as_json {
                context.print_json(&settings)?;
                return Ok(Exit::SUCCESS);
            }
            render_settings(&settings, context);
            Ok(Exit::SUCCESS)
        }
        Err(ClientError::NotRunning) => show_offline(as_json, context),
        Err(err) => Err(err.into()),
    }
}

const DOCUMENTED_KEYS: &[&str] = &[
    "pool.switch_threshold",
    "pool.hold_seconds",
    "pool.prefer_soonest_weekly_reset",
    "pool.switch_on_session_reset",
    "pool.advisor_eligibility",
    "pool.max_held",
    "proxy.host",
    "proxy.port",
    "proxy.default_client_mode",
    "proxy.terminal_only",
    "proxy.event_logging",
    "proxy.session_titles.enabled",
    "proxy.session_titles.width",
    "display.quota_bar_percent",
    "display.quota_bar_stretch",
    "display.account_sort",
];

fn show_offline(as_json: bool, context: &mut Context) -> Result<Exit, Error> {
    let config_path = server::config_path(context)?;
    let file = ConfigFile::read(&config_path).map_err(|error| Error::Config {
        path: Some(server::shown_path(&config_path)),
        error: Box::new(error),
    })?;
    let cfg = file.config();
    let src = |key: &str| match cfg.source(key) {
        tug_config::ValueSource::Default => "default",
        tug_config::ValueSource::File => "file",
    };
    if as_json {
        #[derive(Serialize)]
        struct OfflineShow {
            path: Text,
            exists: bool,
            server_running: bool,
            sources: std::collections::BTreeMap<String, &'static str>,
        }
        let mapped = DOCUMENTED_KEYS
            .iter()
            .map(|&k| (k.to_owned(), src(k)))
            .collect();
        context.print_json(&OfflineShow {
            path: server::shown_path(&config_path),
            exists: config_path.exists(),
            server_running: false,
            sources: mapped,
        })?;
        return Ok(Exit::SUCCESS);
    }
    context.print(&Line::of("Config file: ").text(&server::shown_path(&config_path)));
    context.print(&Line::of(
        "Server: not running (showing values read from disk)",
    ));
    let default_th = cfg
        .pool()
        .thresholds()
        .for_bucket(tug_domain::Bucket::Weekly)
        .value()
        * 100.0;
    row(
        context,
        "pool.switch_threshold",
        &format!("{default_th:.1}%"),
        src("pool.switch_threshold"),
    );
    row(
        context,
        "pool.hold_seconds",
        &cfg.pool().hold().as_secs().to_string(),
        src("pool.hold_seconds"),
    );
    row(
        context,
        "pool.prefer_soonest_weekly_reset",
        &cfg.pool().prefer_soonest_weekly_reset().to_string(),
        src("pool.prefer_soonest_weekly_reset"),
    );
    row(
        context,
        "pool.switch_on_session_reset",
        &cfg.pool().switch_on_session_reset().to_string(),
        src("pool.switch_on_session_reset"),
    );
    row(
        context,
        "pool.max_held",
        &cfg.max_held().to_string(),
        src("pool.max_held"),
    );
    row(
        context,
        "proxy.listen",
        &cfg.proxy().listen().to_string(),
        src("proxy.port"),
    );
    row(
        context,
        "proxy.default_client_mode",
        cfg.proxy().client_mode().as_str(),
        src("proxy.default_client_mode"),
    );
    row(
        context,
        "proxy.terminal_only",
        &cfg.proxy().terminal_only().to_string(),
        src("proxy.terminal_only"),
    );
    row(
        context,
        "proxy.event_logging",
        cfg.proxy().event_logging().as_str(),
        src("proxy.event_logging"),
    );
    match cfg.proxy().upstream_proxy() {
        tug_config::UpstreamProxySetting::Url(url) => {
            row(
                context,
                "proxy.upstream_proxy",
                &url.masked(),
                src("proxy.upstream_proxy"),
            );
        }
        tug_config::UpstreamProxySetting::Disabled => {
            row(
                context,
                "proxy.upstream_proxy",
                "false",
                src("proxy.upstream_proxy"),
            );
        }
        tug_config::UpstreamProxySetting::InheritEnv => {}
    }
    if let Some(no_proxy) = cfg.proxy().no_proxy() {
        row(context, "proxy.no_proxy", no_proxy, src("proxy.no_proxy"));
    }
    if let Some(up) = cfg.proxy().upstream() {
        row(
            context,
            "proxy.upstream",
            up.as_str(),
            src("proxy.upstream"),
        );
    }
    if cfg.proxy().message_threads() || src("proxy.message_threads") == "file" {
        row(
            context,
            "proxy.message_threads",
            &cfg.proxy().message_threads().to_string(),
            src("proxy.message_threads"),
        );
    }
    if cfg.proxy().synthesize_quota_headers() || src("proxy.synthesize_quota_headers") == "file" {
        row(
            context,
            "proxy.synthesize_quota_headers",
            &cfg.proxy().synthesize_quota_headers().to_string(),
            src("proxy.synthesize_quota_headers"),
        );
    }
    if cfg.sx().api_key().is_some() || cfg.sx().effective_mode() != tug_config::SxMode::Off {
        row(
            context,
            "sx.mode",
            cfg.sx().effective_mode().as_str(),
            src("sx.mode"),
        );
        if cfg.sx().api_key().is_some() {
            row(context, "sx.api_key", "(set)", src("sx.api_key"));
        }
    }
    row(
        context,
        "display.quota_bar_percent",
        &cfg.display().quota_bar_percent().to_string(),
        src("display.quota_bar_percent"),
    );
    row(
        context,
        "display.quota_bar_stretch",
        &cfg.display().quota_bar_stretch().to_string(),
        src("display.quota_bar_stretch"),
    );
    row(
        context,
        "display.account_sort",
        cfg.display().account_sort().as_str(),
        src("display.account_sort"),
    );
    Ok(Exit::SUCCESS)
}

fn render_settings(settings: &Settings, context: &mut Context) {
    context.print(&Line::of("Config file: ").text(&settings.file.path));
    if !settings.file.exists {
        context.print(&Line::of("Status: file does not exist (defaults in force)"));
    } else if let Some(fault) = settings.file.fault.as_ref() {
        context.print(&Line::of("Fault: ").text(fault));
    }
    if !settings.file.restart_needed.is_empty() {
        let keys: Vec<&str> = settings
            .file
            .restart_needed
            .iter()
            .map(Text::as_str)
            .collect();
        context.print(&Line::of("Restart needed for: ").text(&Text::new(&keys.join(", "))));
    }

    let src = |key: &str| match settings.sources.get(key) {
        Some(ValueSource::File) => "file",
        Some(ValueSource::Default | ValueSource::Unknown | _) | None => "default",
    };

    let default_th = settings
        .pool
        .switch_threshold
        .get(ThresholdKey::Default)
        .unwrap_or(0.98)
        * 100.0;
    row(
        context,
        "pool.switch_threshold",
        &format!("{default_th:.1}%"),
        src("pool.switch_threshold"),
    );
    row(
        context,
        "pool.hold_seconds",
        &settings.pool.hold_seconds.to_string(),
        src("pool.hold_seconds"),
    );
    row(
        context,
        "pool.prefer_soonest_weekly_reset",
        &settings.pool.prefer_soonest_weekly_reset.to_string(),
        src("pool.prefer_soonest_weekly_reset"),
    );
    row(
        context,
        "pool.switch_on_session_reset",
        &settings.pool.switch_on_session_reset.to_string(),
        src("pool.switch_on_session_reset"),
    );
    row(
        context,
        "pool.advisor_eligibility",
        advisor_word(settings.pool.advisor_eligibility),
        src("pool.advisor_eligibility"),
    );
    row(
        context,
        "pool.max_held",
        &settings.pool.max_held.to_string(),
        src("pool.max_held"),
    );
    if let Some(proxy) = settings.proxy.as_ref() {
        render_proxy_rows(proxy, &src, context);
    }
    if let Some(sx) = settings
        .sx
        .as_ref()
        .filter(|s| s.configured || s.mode != tug_protocol::SxMode::Off)
    {
        row(context, "sx.mode", sx.mode.as_str(), src("sx.mode"));
        if sx.configured {
            row(context, "sx.api_key", "(set)", src("sx.api_key"));
        }
    }
    if let Some(display) = settings.display.as_ref() {
        row(
            context,
            "display.quota_bar_percent",
            &display.quota_bar_percent.to_string(),
            src("display.quota_bar_percent"),
        );
        row(
            context,
            "display.quota_bar_stretch",
            &display.quota_bar_stretch.to_string(),
            src("display.quota_bar_stretch"),
        );
        row(
            context,
            "display.account_sort",
            sort_word(display.account_sort),
            src("display.account_sort"),
        );
    }
}

fn render_proxy_rows(
    proxy: &tug_protocol::ProxySettings,
    src: &impl Fn(&str) -> &'static str,
    context: &mut Context,
) {
    row(
        context,
        "proxy.listen",
        &format!("{}:{}", proxy.host, proxy.port),
        src("proxy.port"),
    );
    row(
        context,
        "proxy.default_client_mode",
        mode_word(proxy.default_client_mode),
        src("proxy.default_client_mode"),
    );
    row(
        context,
        "proxy.terminal_only",
        &proxy.terminal_only.to_string(),
        src("proxy.terminal_only"),
    );
    row(
        context,
        "proxy.event_logging",
        event_log_word(proxy.event_logging),
        src("proxy.event_logging"),
    );
    row(
        context,
        "proxy.session_titles.enabled",
        &proxy.session_titles.enabled.to_string(),
        src("proxy.session_titles.enabled"),
    );
    row(
        context,
        "proxy.session_titles.width",
        &proxy.session_titles.width.to_string(),
        src("proxy.session_titles.width"),
    );
    if let Some(up) = proxy.upstream_proxy.as_ref() {
        row(
            context,
            "proxy.upstream_proxy",
            up.as_str(),
            src("proxy.upstream_proxy"),
        );
    } else if proxy.upstream_proxy_disabled {
        row(
            context,
            "proxy.upstream_proxy",
            "false",
            src("proxy.upstream_proxy"),
        );
    }
    if let Some(no_proxy) = proxy.no_proxy.as_ref() {
        row(
            context,
            "proxy.no_proxy",
            no_proxy.as_str(),
            src("proxy.no_proxy"),
        );
    }
    if let Some(up) = proxy.upstream.as_ref() {
        row(
            context,
            "proxy.upstream",
            up.as_str(),
            src("proxy.upstream"),
        );
    }
    if proxy.message_threads || src("proxy.message_threads") == "file" {
        row(
            context,
            "proxy.message_threads",
            &proxy.message_threads.to_string(),
            src("proxy.message_threads"),
        );
    }
    if proxy.synthesize_quota_headers || src("proxy.synthesize_quota_headers") == "file" {
        row(
            context,
            "proxy.synthesize_quota_headers",
            &proxy.synthesize_quota_headers.to_string(),
            src("proxy.synthesize_quota_headers"),
        );
    }
}

fn row(context: &mut Context, key: &'static str, value: &str, source: &'static str) {
    context.print(
        &Line::of("  ")
            .word(key)
            .word(" = ")
            .text(&Text::new(value))
            .word("  (")
            .word(source)
            .word(")"),
    );
}

fn advisor_word(mode: AdvisorEligibility) -> &'static str {
    match mode {
        AdvisorEligibility::Strict => "strict",
        AdvisorEligibility::Prefer => "prefer",
        AdvisorEligibility::Unknown | _ => "unknown",
    }
}

fn mode_word(mode: ClientMode) -> &'static str {
    match mode {
        ClientMode::Mitm => "mitm",
        ClientMode::BaseUrl => "base-url",
        ClientMode::Unknown | _ => "unknown",
    }
}

fn event_log_word(mode: EventLogging) -> &'static str {
    match mode {
        EventLogging::Hide => "hide",
        EventLogging::Block => "block",
        EventLogging::Show => "show",
        EventLogging::Unknown | _ => "unknown",
    }
}

fn sort_word(sort: AccountSort) -> &'static str {
    match sort {
        AccountSort::Arranged => "arranged",
        AccountSort::SessionReset => "session-reset",
        AccountSort::WeeklyReset => "weekly-reset",
        AccountSort::SonnetReset => "sonnet-reset",
        AccountSort::FableReset => "fable-reset",
        AccountSort::Unknown | _ => "unknown",
    }
}
