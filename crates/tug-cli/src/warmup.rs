//! `tug warmup [now|off|<seconds>|reset <HH:MM>|rolling <HH:MM>] [--timezone TZ] [--json]`:
//! inspect keep-warm status, trigger an immediate sweep (`POST /v1/warmup`), or
//! configure `pool.warmup_seconds` / `pool.warmup_schedule` (online via
//! `PATCH /v1/settings`, or offline in `config.toml`).

use tug_client::Error as ClientError;
use tug_config::{
    Edit, WARMUP_MAX_SECONDS, WARMUP_MIN_SECONDS, WarmupSchedule as ConfigSchedule,
    WarmupScheduleMode as ConfigScheduleMode, create_rolling_warmup_schedule,
    format_warmup_schedule_confirmation, local_timezone_name, resolve_warmup_schedule,
    validate_warmup_schedule,
};
use tug_domain::Time;
use tug_protocol::{
    AccountWarmup, ResolvedWarmupSchedule, SettingsEdit, Text, Timestamp, WarmupMode,
    WarmupSchedule, WarmupScheduleMode, WarmupScheduleSpec, WarmupState, WarmupStatus,
};

use crate::cli::WarmupArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, Span, millis};
use crate::out::Line;
use crate::server;
use crate::settings;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    Show,
    Now,
    Interval(u32),
    Schedule {
        mode: ConfigScheduleMode,
        reset_time: String,
        timezone: Option<String>,
    },
}

/// Usage errors for `tug warmup` (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Usage {
    BadArg(Text),
    MissingTime(Text),
    UnexpectedTime(Text),
    OutOfRange(u32),
    InvalidSchedule(Text),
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
                    .word("\" is not a valid warmup argument."),
                Line::of(
                    "Use: tug warmup [now | off | <60-604800> | reset <HH:MM> | rolling <HH:MM>] [--timezone <TZ>]",
                ),
            ],
            Usage::MissingTime(mode) => vec![
                Line::of("tug: `tug warmup ")
                    .text(mode)
                    .word("` requires a target reset time in HH:MM (24-hour, e.g. 09:00)."),
            ],
            Usage::UnexpectedTime(extra) => vec![
                Line::of("tug: unexpected extra argument \"")
                    .text(extra)
                    .word("\"."),
                Line::of(
                    "Use: tug warmup [now | off | <60-604800> | reset <HH:MM> | rolling <HH:MM>]",
                ),
            ],
            Usage::OutOfRange(seconds) => vec![
                Line::of("tug: warmup interval ")
                    .shown(*seconds)
                    .word("s is out of range (must be 0/off or between ")
                    .shown(WARMUP_MIN_SECONDS)
                    .word(" and ")
                    .shown(WARMUP_MAX_SECONDS)
                    .word(" seconds)."),
            ],
            Usage::InvalidSchedule(why) => vec![Line::of("tug: ").text(why)],
        }
    }
}

/// Runs `tug warmup`.
pub(crate) async fn run(args: &WarmupArgs, context: &mut Context) -> Result<Exit, Error> {
    let request = parse_request(args)?;
    let client = server::client(context)?;
    match request {
        Request::Show => run_show(&client, args.json, context).await,
        Request::Now => run_now(&client, args.json, context).await,
        Request::Interval(seconds) => run_interval(&client, seconds, args.json, context).await,
        Request::Schedule {
            mode,
            reset_time,
            timezone,
        } => {
            run_schedule(
                &client,
                mode,
                &reset_time,
                timezone.as_deref(),
                args.json,
                context,
            )
            .await
        }
    }
}

fn parse_request(args: &WarmupArgs) -> Result<Request, Error> {
    let Some(word) = args
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Request::Show);
    };
    if word.eq_ignore_ascii_case("reset") || word.eq_ignore_ascii_case("rolling") {
        let Some(time) = args
            .time
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(Error::Warmup(Usage::MissingTime(Text::new(word))));
        };
        let mode = if word.eq_ignore_ascii_case("reset") {
            ConfigScheduleMode::Reset
        } else {
            ConfigScheduleMode::Rolling
        };
        return Ok(Request::Schedule {
            mode,
            reset_time: time.to_owned(),
            timezone: args.timezone.clone(),
        });
    }
    if let Some(extra) = args
        .time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(Error::Warmup(Usage::UnexpectedTime(Text::new(extra))));
    }
    if word.eq_ignore_ascii_case("now") {
        return Ok(Request::Now);
    }
    if word.eq_ignore_ascii_case("off") {
        return Ok(Request::Interval(0));
    }
    let Ok(seconds) = word.parse::<u32>() else {
        return Err(Error::Warmup(Usage::BadArg(Text::new(word))));
    };
    if seconds != 0 && !(WARMUP_MIN_SECONDS..=WARMUP_MAX_SECONDS).contains(&seconds) {
        return Err(Error::Warmup(Usage::OutOfRange(seconds)));
    }
    Ok(Request::Interval(seconds))
}

async fn run_show(
    client: &tug_client::Client,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    match client.warmup_status().await {
        Ok(status) => {
            if as_json {
                context.print_json(&status)?;
            } else {
                render_status(&status, millis(context.now()), false, context);
            }
            Ok(Exit::SUCCESS)
        }
        Err(ClientError::NotRunning) => {
            let file = settings::read_file(context).await?;
            let now_ms = millis(context.now());
            let status = offline_status(file.config(), Time::from_millis(now_ms));
            if as_json {
                context.print_json(&status)?;
            } else {
                render_status(&status, now_ms, true, context);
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
    let status = client.warmup_now().await?;
    if as_json {
        context.print_json(&status)?;
    } else {
        render_status(&status, millis(context.now()), false, context);
    }
    Ok(Exit::SUCCESS)
}

async fn run_interval(
    client: &tug_client::Client,
    seconds: u32,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let wire = [SettingsEdit::WarmupSeconds { seconds }];
    let changed = match settings::on_server(client, &wire).await {
        Err(error) if server::is_down(&error) => {
            let (_, after) = settings::on_file(context, vec![Edit::WarmupSeconds(seconds)]).await?;
            settings::changed_on_file(&after, Vec::new())
        }
        answered => answered?,
    };
    if as_json {
        context.print_json(&changed)?;
    } else if seconds == 0 {
        context.print(&Line::of("Background keep-warm disabled."));
    } else {
        context.print(
            &Line::of("Background keep-warm set to every ")
                .shown(Span(i64::from(seconds) * 1_000))
                .word(" (")
                .shown(seconds)
                .word("s)."),
        );
    }
    Ok(Exit::SUCCESS)
}

async fn run_schedule(
    client: &tug_client::Client,
    mode: ConfigScheduleMode,
    reset_time: &str,
    timezone: Option<&str>,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let tz = timezone
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(local_timezone_name, str::to_owned);
    let now = Time::from_millis(millis(context.now()));
    let valid = match mode {
        ConfigScheduleMode::Reset => validate_warmup_schedule(&ConfigSchedule {
            mode,
            reset_time: reset_time.to_owned(),
            timezone: tz.clone(),
            anchor_reset_at: None,
        }),
        ConfigScheduleMode::Rolling => create_rolling_warmup_schedule(reset_time, &tz, now),
    }
    .map_err(|why| Error::Warmup(Usage::InvalidSchedule(Text::new(&why))))?;

    let wire = [SettingsEdit::WarmupSchedule {
        schedule: Some(WarmupScheduleSpec {
            mode: match valid.mode {
                ConfigScheduleMode::Reset => WarmupScheduleMode::Reset,
                ConfigScheduleMode::Rolling => WarmupScheduleMode::Rolling,
            },
            reset_time: valid.reset_time.clone(),
            timezone: valid.timezone.clone(),
            anchor_reset_at: valid.anchor_reset_at.clone(),
        }),
    }];
    let changed = match settings::on_server(client, &wire).await {
        Err(error) if server::is_down(&error) => {
            let (_, after) =
                settings::on_file(context, vec![Edit::WarmupSchedule(Some(valid.clone()))]).await?;
            settings::changed_on_file(&after, Vec::new())
        }
        answered => answered?,
    };
    if as_json {
        context.print_json(&changed)?;
    } else if let Ok(text) = format_warmup_schedule_confirmation(&valid, now) {
        for raw_line in text.lines() {
            context.print(&Line::new().text(&Text::new(raw_line)));
        }
    }
    Ok(Exit::SUCCESS)
}

fn offline_status(config: &tug_config::Config, now: Time) -> WarmupStatus {
    let seconds = config.warmup_seconds();
    let sched = config.warmup_schedule();
    let mode = match (sched, seconds) {
        (Some(s), _) if s.mode == ConfigScheduleMode::Rolling => WarmupMode::Rolling,
        (Some(_), _) => WarmupMode::Reset,
        (None, s) if s > 0 => WarmupMode::Interval,
        (None, _) => WarmupMode::Off,
    };
    let resolved = sched
        .and_then(|s| resolve_warmup_schedule(s, now).ok())
        .and_then(|r| {
            Some(ResolvedWarmupSchedule {
                mode: wire_schedule_mode(r.mode),
                timezone: Text::new(&r.timezone),
                reset_time: Text::new(&r.reset_time),
                warmup_time: r.warmup_time.as_deref().map(Text::new),
                anchor_reset_at: r.anchor_reset_at.as_deref().map(Text::new),
                anchor_reset_time: r
                    .anchor_reset_time
                    .and_then(|t| Timestamp::from_unix_millis(t.as_millis()).ok()),
                cadence_seconds: r.cadence_seconds,
                window_seconds: r.window_seconds,
                near_reset_tolerance_seconds: r.near_reset_tolerance_seconds,
                post_reset_buffer_seconds: r.post_reset_buffer_seconds,
                next_warmup_at: Timestamp::from_unix_millis(r.next_warmup_at.as_millis()).ok()?,
                next_target_reset_at: Timestamp::from_unix_millis(
                    r.next_target_reset_at.as_millis(),
                )
                .ok()?,
            })
        });
    let next_run_at = resolved.as_ref().map(|r| r.next_warmup_at);
    WarmupStatus {
        enabled: mode != WarmupMode::Off,
        mode,
        interval_seconds: seconds,
        schedule: sched.map(|s| WarmupSchedule {
            mode: wire_schedule_mode(s.mode),
            reset_time: Text::new(&s.reset_time),
            timezone: Text::new(&s.timezone),
            anchor_reset_at: s.anchor_reset_at.as_deref().map(Text::new),
        }),
        resolved,
        running: false,
        last_run_started_at: None,
        last_run_finished_at: None,
        next_run_at,
        accounts: Vec::new(),
    }
}

fn wire_schedule_mode(mode: ConfigScheduleMode) -> WarmupScheduleMode {
    match mode {
        ConfigScheduleMode::Reset => WarmupScheduleMode::Reset,
        ConfigScheduleMode::Rolling => WarmupScheduleMode::Rolling,
    }
}

fn render_status(status: &WarmupStatus, now_ms: i64, offline: bool, context: &mut Context) {
    let summary = mode_summary(status);
    let mut head = Line::of("Keep-warm:   ").then(summary);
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
    if !offline && !status.enabled && status.accounts.is_empty() {
        context.print(&Line::of(
            "Run once with: tug warmup now   or schedule with: tug warmup reset 09:00",
        ));
    }
}

fn mode_summary(status: &WarmupStatus) -> Line {
    match status.mode {
        WarmupMode::Off => Line::of("off"),
        WarmupMode::Interval => Line::of("every ")
            .shown(Span(i64::from(status.interval_seconds) * 1_000))
            .word(" (")
            .shown(status.interval_seconds)
            .word("s)"),
        WarmupMode::Reset => match &status.schedule {
            Some(s) => Line::of("daily reset ")
                .text(&s.reset_time)
                .word(" ")
                .text(&s.timezone),
            None => Line::of("reset"),
        },
        WarmupMode::Rolling => match &status.schedule {
            Some(s) => Line::of("rolling 5h anchored ")
                .text(&s.reset_time)
                .word(" ")
                .text(&s.timezone),
            None => Line::of("rolling"),
        },
        WarmupMode::Unknown | _ => Line::of("unknown"),
    }
}

fn account_line(acct: &AccountWarmup, now_ms: i64) -> Line {
    let state = match acct.status {
        WarmupState::Never => "never",
        WarmupState::Running => "running",
        WarmupState::Ok => "ok",
        WarmupState::Error => "error",
        WarmupState::NotApplicable => "n/a",
        WarmupState::Unknown | _ => "unknown",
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
    if let Some(at) = acct.last_warmed_at {
        line = line.word("  ").shown(Ago(now_ms - at.unix_millis()));
    }
    if let Some(err) = &acct.error {
        line = line.word("  (").text(err).word(")");
    }
    line
}
