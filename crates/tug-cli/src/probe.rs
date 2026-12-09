//! `tug probe [now|off|<seconds>] [--json]`: inspect prober status, trigger an
//! on-demand zero-spend quota probe cycle (`POST /v1/probe`), or configure
//! `pool.quota_probe_seconds` (online via `PATCH /v1/settings`, or offline in
//! `config.toml`).
//!
//! `tug probe now` runs one on-demand zero-spend cycle even when periodic
//! probing is disabled.

use tug_client::Error as ClientError;
use tug_config::{Edit, PROBE_MAX_SECONDS, PROBE_MIN_SECONDS};
use tug_protocol::{AccountProbe, ProbeState, ProbeStatus, SettingsEdit, Text};

use crate::cli::ProbeArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, Span, millis};
use crate::out::Line;
use crate::server;
use crate::settings;

/// What `tug probe` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// Show the current probe schedule and latest per-account status.
    Show,
    /// Trigger one immediate zero-spend probe cycle against the running server.
    Now,
    /// Set `pool.quota_probe_seconds` (`0` disables periodic probing).
    Set(u32),
}

/// Usage errors for `tug probe` (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Usage {
    /// Argument was neither `now`, `off`, nor a whole number of seconds.
    BadArg(Text),
    /// Non-zero interval fell outside `30..=604800`.
    OutOfRange(u32),
}

impl Usage {
    pub(crate) fn exit(&self) -> Exit {
        Exit::USAGE
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Usage::BadArg(raw) => vec![
                Line::of("tug: \"")
                    .text(raw)
                    .word("\" is not a valid probe argument."),
                Line::of("Use: tug probe [now | off | <30-604800>]"),
            ],
            Usage::OutOfRange(seconds) => vec![
                Line::of("tug: probe interval ")
                    .shown(*seconds)
                    .word("s is out of range (must be 0/off or between ")
                    .shown(PROBE_MIN_SECONDS)
                    .word(" and ")
                    .shown(PROBE_MAX_SECONDS)
                    .word(" seconds)."),
            ],
        }
    }
}

/// Runs `tug probe`.
pub(crate) async fn run(args: &ProbeArgs, context: &mut Context) -> Result<Exit, Error> {
    let request = parse_action(args.action.as_deref())?;
    let client = server::client(context)?;
    match request {
        Request::Show => run_show(&client, args.json, context).await,
        Request::Now => run_now(&client, args.json, context).await,
        Request::Set(seconds) => run_set(&client, seconds, args.json, context).await,
    }
}

fn parse_action(raw: Option<&str>) -> Result<Request, Error> {
    let Some(word) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Request::Show);
    };
    if word.eq_ignore_ascii_case("now") {
        return Ok(Request::Now);
    }
    if word.eq_ignore_ascii_case("off") {
        return Ok(Request::Set(0));
    }
    let Ok(seconds) = word.parse::<u32>() else {
        return Err(Error::Probe(Usage::BadArg(Text::new(word))));
    };
    if seconds != 0 && !(PROBE_MIN_SECONDS..=PROBE_MAX_SECONDS).contains(&seconds) {
        return Err(Error::Probe(Usage::OutOfRange(seconds)));
    }
    Ok(Request::Set(seconds))
}

async fn run_show(
    client: &tug_client::Client,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    match client.server().await {
        Ok(state) => {
            let status = state.probe.unwrap_or(ProbeStatus {
                enabled: false,
                interval_seconds: 0,
                running: false,
                last_run_started_at: None,
                last_run_finished_at: None,
                next_run_at: None,
                accounts: Vec::new(),
            });
            if as_json {
                context.print_json(&status)?;
            } else {
                render_status(&status, millis(context.now()), false, context);
            }
            Ok(Exit::SUCCESS)
        }
        Err(ClientError::NotRunning) => {
            let file = settings::read_file(context).await?;
            let seconds = file.config().quota_probe_seconds();
            let status = ProbeStatus {
                enabled: seconds > 0,
                interval_seconds: seconds,
                running: false,
                last_run_started_at: None,
                last_run_finished_at: None,
                next_run_at: None,
                accounts: Vec::new(),
            };
            if as_json {
                context.print_json(&status)?;
            } else {
                render_status(&status, millis(context.now()), true, context);
            }
            Ok(Exit::SUCCESS)
        }
        Err(err) => Err(err.into()),
    }
}

async fn run_now(
    client: &tug_client::Client,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let status = client.probe().await?;
    if as_json {
        context.print_json(&status)?;
    } else {
        render_status(&status, millis(context.now()), false, context);
    }
    Ok(Exit::SUCCESS)
}

async fn run_set(
    client: &tug_client::Client,
    seconds: u32,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let wire = [SettingsEdit::QuotaProbeSeconds { seconds }];
    let changed = match settings::on_server(client, &wire).await {
        Err(error) if server::is_down(&error) => {
            let (_, after) =
                settings::on_file(context, vec![Edit::QuotaProbeSeconds(seconds)]).await?;
            settings::changed_on_file(&after, Vec::new())
        }
        answered => answered?,
    };
    if as_json {
        context.print_json(&changed)?;
    } else if seconds == 0 {
        context.print(&Line::of("Background quota probing disabled."));
    } else {
        context.print(
            &Line::of("Background quota probing set to every ")
                .shown(Span(i64::from(seconds) * 1_000))
                .word(" (")
                .shown(seconds)
                .word("s)."),
        );
    }
    Ok(Exit::SUCCESS)
}

fn render_status(status: &ProbeStatus, now_ms: i64, offline: bool, context: &mut Context) {
    let schedule = if status.enabled && status.interval_seconds > 0 {
        Line::of("every ")
            .shown(Span(i64::from(status.interval_seconds) * 1_000))
            .word(" (")
            .shown(status.interval_seconds)
            .word("s)")
    } else {
        Line::of("off")
    };
    let mut head = Line::of("Quota probe: ").then(schedule);
    if offline {
        head = head.word("  (server not running; read from config)");
    } else if status.running {
        head = head.word("  (running)");
    }
    context.print(&head);

    if let Some(finished) = status.last_run_finished_at {
        context.print(&Line::of("Last run:    ").shown(Ago(now_ms - finished.unix_millis())));
    }
    if let Some(next) = status.next_run_at
        && next.unix_millis() > now_ms
    {
        context.print(&Line::of("Next run:    in ").shown(Span(next.unix_millis() - now_ms)));
    }

    for acct in &status.accounts {
        context.print(&account_line(acct, now_ms));
    }

    if !offline && status.accounts.is_empty() && status.last_run_finished_at.is_none() {
        context.print(&Line::of(
            "Run once with: tug probe now   or enable periodic probing with: tug probe 300",
        ));
    }
}

fn account_line(acct: &AccountProbe, now_ms: i64) -> Line {
    let state = match acct.status {
        ProbeState::Never => "never",
        ProbeState::Running => "running",
        ProbeState::Ok => "ok",
        ProbeState::Error => "error",
        ProbeState::Timeout => "timeout",
        ProbeState::NotApplicable => "n/a",
        ProbeState::Unknown | _ => "unknown",
    };
    let name = acct
        .account
        .name
        .as_ref()
        .map_or_else(|| Text::new(&format!("#{}", acct.account.id)), Clone::clone);
    let mut line = Line::of("  ").text(&name).word("  ").word(state);
    if let Some(ms) = acct.duration_ms {
        line = line.word("  ").shown(ms).word("ms");
    }
    if let Some(at) = acct.last_probed_at {
        line = line.word("  ").shown(Ago(now_ms - at.unix_millis()));
    }
    if let Some(err) = &acct.error {
        line = line.word("  (").text(err).word(")");
    }
    line
}
