//! `tug distribute [off|on|even|adaptive|load] [--json]`: show or set session
//! distribution mode (`pool.distribute_sessions`), online via `PATCH /v1/settings`
//! or offline in `config.toml`. When `adaptive` is active on a running server,
//! `tug distribute` also shows the live per-account adaptive scoring breakdown.

use std::collections::BTreeMap;

use serde::Serialize;
use tug_client::Error as ClientError;
use tug_config::Edit;
use tug_domain::DistributionMode as DomainMode;
use tug_protocol::{
    AdaptiveAccountStats, AdaptiveScoring, DistributionMode, ExpiryRoutingSettings, SettingsEdit,
    Text,
};

use crate::cli::DistributeArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::Percent;
use crate::out::Line;
use crate::server;
use crate::settings;

/// What `tug distribute` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// Show the active mode (and adaptive candidate breakdown when active).
    Show,
    /// Set `pool.distribute_sessions`.
    Set(DistributionMode, DomainMode),
}

/// JSON payload for `tug distribute --json`.
#[derive(Debug, Serialize)]
struct DistributeStatus {
    mode: DistributionMode,
    draining_count: u32,
    expiry_routing: Option<ExpiryRoutingSettings>,
    adaptive: Vec<AdaptiveAccountStats>,
}

/// Usage errors for `tug distribute` (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Usage {
    /// Argument was not a recognized distribution mode.
    BadMode(Text),
}

impl Usage {
    pub(crate) fn exit(&self) -> Exit {
        Exit::USAGE
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Usage::BadMode(raw) => vec![
                Line::of("tug: \"")
                    .text(raw)
                    .word("\" is not a valid distribution mode."),
                Line::of("Use: tug distribute [off | even | adaptive | load]"),
            ],
        }
    }
}

/// Runs `tug distribute`.
pub(crate) async fn run(args: &DistributeArgs, context: &mut Context) -> Result<Exit, Error> {
    let request = parse_mode(args.mode.as_deref())?;
    let client = server::client(context)?;
    match request {
        Request::Show => run_show(&client, args.json, context).await,
        Request::Set(wire, domain) => run_set(&client, wire, domain, args.json, context).await,
    }
}

fn parse_mode(raw: Option<&str>) -> Result<Request, Error> {
    let Some(word) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Request::Show);
    };
    let lower = word.to_ascii_lowercase();
    match lower.as_str() {
        "off" | "false" | "no" | "0" => Ok(Request::Set(DistributionMode::Off, DomainMode::Off)),
        "on" | "true" | "yes" | "1" | "even" => {
            Ok(Request::Set(DistributionMode::Even, DomainMode::Even))
        }
        "adaptive" => Ok(Request::Set(
            DistributionMode::Adaptive,
            DomainMode::Adaptive,
        )),
        "load" => Ok(Request::Set(DistributionMode::Load, DomainMode::Load)),
        _ => Err(Error::Distribute(Usage::BadMode(Text::new(word)))),
    }
}

async fn run_show(
    client: &tug_client::Client,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    match client.server().await {
        Ok(state) => {
            let status = DistributeStatus {
                mode: state.distribute_mode,
                draining_count: state.draining_count,
                expiry_routing: state.expiry_routing,
                adaptive: state.adaptive,
            };
            if as_json {
                context.print_json(&status)?;
                return Ok(Exit::SUCCESS);
            }
            let names = fetch_account_names(client, !status.adaptive.is_empty()).await;
            render_status(&status, &names, false, context);
            Ok(Exit::SUCCESS)
        }
        Err(ClientError::NotRunning) => {
            let file = settings::read_file(context).await?;
            let pool = file.config().pool();
            let status = DistributeStatus {
                mode: settings::distribution_mode_of(pool.distribute()),
                draining_count: 0,
                expiry_routing: Some(settings::expiry_routing_of(pool.expiry())),
                adaptive: Vec::new(),
            };
            if as_json {
                context.print_json(&status)?;
            } else {
                render_status(&status, &BTreeMap::new(), true, context);
            }
            Ok(Exit::SUCCESS)
        }
        Err(err) => Err(err.into()),
    }
}

async fn fetch_account_names(client: &tug_client::Client, need: bool) -> BTreeMap<u64, Text> {
    if !need {
        return BTreeMap::new();
    }
    let Ok(list) = client.accounts().await else {
        return BTreeMap::new();
    };
    list.accounts.into_iter().map(|a| (a.id, a.name)).collect()
}

async fn run_set(
    client: &tug_client::Client,
    wire: DistributionMode,
    domain: DomainMode,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let edits = [SettingsEdit::DistributeSessions { mode: wire }];
    let changed = match settings::on_server(client, &edits).await {
        Err(error) if server::is_down(&error) => {
            let (_, after) =
                settings::on_file(context, vec![Edit::DistributeSessions(domain)]).await?;
            settings::changed_on_file(&after, Vec::new())
        }
        answered => answered?,
    };
    if as_json {
        context.print_json(&changed)?;
    } else {
        context.print(&Line::of(said_for(wire)));
    }
    Ok(Exit::SUCCESS)
}

fn render_status(
    status: &DistributeStatus,
    names: &BTreeMap<u64, Text>,
    offline: bool,
    context: &mut Context,
) {
    let mut head = Line::of("Session distribution: ").word(mode_word(status.mode));
    if offline {
        head = head.word("  (server not running; read from config)");
    } else if status.draining_count > 0 {
        let noun = if status.draining_count == 1 {
            "session"
        } else {
            "sessions"
        };
        head = head
            .word("  (draining ")
            .shown(status.draining_count)
            .word(" ")
            .word(noun)
            .word(")");
    }
    context.print(&head);

    if let Some(expiry) = status.expiry_routing.filter(|e| e.enabled) {
        context.print(&Line::of("Expiry routing:       ").then(expiry_summary(expiry)));
    }

    if !status.adaptive.is_empty() {
        context.print(&Line::of("Adaptive candidates:"));
        for stat in &status.adaptive {
            context.print(&adaptive_line(stat, names));
        }
    }

    context.print(&Line::of(
        "Set with: tug distribute <off|even|adaptive|load>",
    ));
}

fn adaptive_line(stat: &AdaptiveAccountStats, names: &BTreeMap<u64, Text>) -> Line {
    let marker = if stat.next { ">" } else { " " };
    let name = names
        .get(&stat.account)
        .cloned()
        .unwrap_or_else(|| Text::new(&format!("#{}", stat.account)));
    let cap = Text::new(&format!("{:.1}", stat.conc_cap));
    let score = Text::new(&format!("{:.3}", stat.score));
    let mut line = Line::of("  ")
        .word(marker)
        .word(" ")
        .text(&name)
        .word("  ")
        .word(scoring_word(stat.scoring))
        .word("  used ")
        .shown(Percent(stat.utilization))
        .word("  headroom ")
        .shown(Percent(Some(stat.headroom)))
        .word("  sess ")
        .shown(stat.sessions)
        .word("  in-flight ")
        .shown(stat.in_flight)
        .word("  cap ")
        .text(&cap)
        .word("  score ")
        .text(&score);
    if let Some(weight) = stat.weight {
        line = line.word(" (").shown(Percent(Some(weight))).word(")");
    }
    line
}

/// Concise summary of active expiry-aware pressure routing settings, shared
/// between `tug distribute` and `tug status`.
pub(crate) fn expiry_summary(expiry: ExpiryRoutingSettings) -> Line {
    let tol = Text::new(&format!("{:.2}", expiry.tolerance))
        .as_str()
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned();
    let mut line = Line::of("on (tolerance ").text(&Text::new(&tol)).word("x");
    if expiry.preempt {
        line = line.word(", preempt");
    }
    if expiry.reclaim_hours > 0.0 {
        let hrs = format!("{:.1}", expiry.reclaim_hours)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned();
        line = line.word(", reclaim ").text(&Text::new(&hrs)).word("h");
        if expiry.reclaim_across_organizations {
            line = line.word(" cross-org");
        }
    }
    line.word(")")
}

/// Canonical word for a [`DistributionMode`].
pub(crate) fn mode_word(mode: DistributionMode) -> &'static str {
    match mode {
        DistributionMode::Off => "off",
        DistributionMode::Even => "even",
        DistributionMode::Adaptive => "adaptive",
        DistributionMode::Load => "load",
        DistributionMode::Unknown | _ => "unknown",
    }
}

fn scoring_word(scoring: AdaptiveScoring) -> &'static str {
    match scoring {
        AdaptiveScoring::Burndown => "burndown",
        AdaptiveScoring::Pressure => "pressure",
        AdaptiveScoring::Unknown | _ => "unknown",
    }
}

fn said_for(mode: DistributionMode) -> &'static str {
    match mode {
        DistributionMode::Off => {
            "Session distribution off — running sessions keep their accounts and drain; new ones rotate by quota."
        }
        DistributionMode::Even => {
            "Session distribution on (even) — new sessions spread across equal-priority accounts, each pinned for cache reuse."
        }
        DistributionMode::Adaptive => {
            "Session distribution adaptive — new sessions concentrate by headroom, burn rate, or expiry pressure, tapering near threshold and backing off under load."
        }
        DistributionMode::Load => {
            "Session distribution by load — new sessions go to the account with the fewest requests in the last ten minutes, each pinned for cache reuse."
        }
        DistributionMode::Unknown | _ => "Session distribution updated.",
    }
}
