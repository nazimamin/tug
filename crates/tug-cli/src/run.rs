//! `tug claude` (and `tug codex`): finds the server, registers a launch, starts `claude` with an
//! environment that points it at the proxy, passes the signals that stop it on,
//! reports its end and exits with its code.

pub(crate) mod env;

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::timeout;
use tug_client::{Client, Error as ClientError};
use tug_protocol::{
    Account, AccountChoiceKind, Client as Program, ClientMode, LaunchEnd, LaunchRule,
    ModelChoiceKind, NewLaunch, ReserveOthers, RuleAccountsSpec, RuleEndSpec, RuleModelSpec,
    RuleReservationSpec, RuleWhenSpec, Secret, ServerState, Text,
};

use crate::account;
use crate::cli::{Invocation, LaunchFlags, RunArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit, START_IT, shown};
use crate::out::Line;
use crate::server;
use crate::session_ref;
use crate::settings;
use env::{TargetClient, Vars};

/// The program started, found on the child's `PATH`.
const CLAUDE: &str = "claude";
/// The Codex CLI executable started by `tug codex`.
const CODEX: &str = "codex";
/// How long `--auto-fallback` waits for the server before starting `claude`
/// without the pool (matching 600 ms probe).
const FALLBACK_WAIT: Duration = Duration::from_millis(600);
/// How long the end's report may take. It is the last thing `tug claude`
/// does, and a server that does not answer must not hold the terminal.
const END_WITHIN: Duration = Duration::from_secs(2);
/// A `claude` that ends badly within this long of its start did not get to a
/// prompt.
const LOGIN_HINT_WITHIN: Duration = Duration::from_secs(20);

const WITHOUT_POOL: &str =
    "tug: the server is not running; starting claude without the pool (--auto-fallback)";
/// The provider's host is the providers crate's to name, so the line says what
/// the host is for.
const ALL_HOSTS_DROPPED: &str = "tug: NO_PROXY=* is ignored, because it would send claude's \
     requests around the pool. Use --no-mitm to keep the proxy out of claude's other traffic.";
/// Claude Code checks its own login before it sends anything, in either mode,
/// and a lapsed one ends it at once with nothing sent to the proxy, which reads
/// like the pool being broken. Tug does not read it here, so the one sentence
/// says what it is: a hint that holds only if a login error was shown.
const LOGIN_HINT: &str =
    "tug: if Claude Code reported a login error, sign it in with: claude auth login";

/// `tug claude` with `args`, in `context`.
pub(crate) async fn run(args: &RunArgs, context: &mut Context) -> Result<Exit, Error> {
    run_target(TargetClient::Claude, args, context).await
}

/// `tug codex` with `args`, in `context`.
pub(crate) async fn run_codex(args: &RunArgs, context: &mut Context) -> Result<Exit, Error> {
    run_target(TargetClient::Codex, args, context).await
}

async fn run_target(
    target: TargetClient,
    args: &RunArgs,
    context: &mut Context,
) -> Result<Exit, Error> {
    let invocation = args.read()?;
    let client = server::client(context)?;
    match wait_for_pool(invocation.auto_fallback, client.server()).await {
        Ok(Some(server)) => through_pool(target, &client, &server, &invocation, context).await,
        Ok(None) => without_pool(target, &invocation, context).await,
        // Exit code 3 signals that `tug serve` is not running.
        Err(ClientError::NotRunning) => Err(Failure::NotRunning.into()),
        // No server could listen on this path either, so its log has no
        // more to say: the line is the one every command prints.
        Err(error @ ClientError::SocketPathTooLong(_)) => Err(Error::Call(error)),
        Err(
            error @ (ClientError::NoAnswer
            | ClientError::Refused(_)
            | ClientError::Protocol(_)
            | ClientError::Io(_)),
        ) => Err(Failure::Server(error).into()),
    }
}

/// Calls `future`, bounding it to [`FALLBACK_WAIT`] when `auto_fallback` is
/// set. Returns `Ok(None)` when `--auto-fallback` should start `claude`
/// without the pool (timed out, not running, or dropped without an answer).
async fn wait_for_pool<T>(
    auto_fallback: bool,
    future: impl Future<Output = Result<T, ClientError>>,
) -> Result<Option<T>, ClientError> {
    if !auto_fallback {
        return future.await.map(Some);
    }
    match timeout(FALLBACK_WAIT, future).await {
        Ok(Ok(value)) => Ok(Some(value)),
        Err(_) | Ok(Err(ClientError::NotRunning | ClientError::NoAnswer)) => Ok(None),
        Ok(Err(
            error @ (ClientError::Refused(_)
            | ClientError::Protocol(_)
            | ClientError::SocketPathTooLong(_)
            | ClientError::Io(_)),
        )) => Err(error),
    }
}

/// Registers the launch, starts the client through the proxy and reports its
/// end.
async fn through_pool(
    target: TargetClient,
    client: &Client,
    server: &ServerState,
    invocation: &Invocation,
    context: &mut Context,
) -> Result<Exit, Error> {
    let mode = invocation.mode_or(server.proxy.default_client_mode);
    let (profile, rule) = build_launch_spec(client, &invocation.launch, context).await?;
    let program = match target {
        TargetClient::Claude => Program::ClaudeCode,
        TargetClient::Codex => Program::Codex,
    };
    let new = NewLaunch {
        client: program,
        cwd: context.cwd().to_string_lossy().into_owned(),
        pid: std::process::id(),
        mode,
        claude_config_dir: (target == TargetClient::Claude)
            .then(|| {
                context
                    .var("CLAUDE_CONFIG_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(|dir| dir.to_string_lossy().into_owned())
            })
            .flatten(),
        profile,
        rule,
    };
    let launch = match wait_for_pool(invocation.auto_fallback, client.register_launch(&new)).await {
        Ok(Some(launch)) => launch,
        Ok(None) => return without_pool(target, invocation, context).await,
        Err(ClientError::NotRunning) => return Err(Failure::StoppedBeforeLaunch.into()),
        Err(
            error @ (ClientError::NoAnswer
            | ClientError::Refused(_)
            | ClientError::Protocol(_)
            | ClientError::SocketPathTooLong(_)
            | ClientError::Io(_)),
        ) => return Err(Failure::Launch(error).into()),
    };
    let ended = start_through_pool(target, server, mode, &launch.token, invocation, context).await;
    // The end is reported whatever happened, so a launch whose client never
    // started does not stay on file as running. A report that fails is
    // dropped: the client has run, and the launch stays on file until a
    // later `tug doctor` clears it.
    let end = ended
        .as_ref()
        .map_or_else(|_| LaunchEnd::default(), Ended::report);
    let reported = timeout(END_WITHIN, client.end_launch(launch.id, &end)).await;
    drop(reported);
    Ok(ended?.finish(target, context))
}

async fn start_through_pool(
    target: TargetClient,
    server: &ServerState,
    mode: ClientMode,
    token: &Secret,
    invocation: &Invocation,
    context: &mut Context,
) -> Result<Ended, Error> {
    let child = env::through_pool_for(target, context.vars(), mode, &server.proxy, token)?;
    if child.dropped_all_hosts {
        context.say(&Line::of(ALL_HOSTS_DROPPED));
    }
    let codex_args;
    let args = match target {
        TargetClient::Claude => invocation.claude.as_slice(),
        TargetClient::Codex => {
            codex_args = codex_pooled_args(&invocation.claude);
            codex_args.as_slice()
        }
    };
    start(target, args, child.vars, context).await
}

/// Prepends `--no-daemon` for pooled `codex` runs so `codex-cli 0.172+`
/// (`daemon_auto_start = true`) runs in-process with Tug's proxy and CA
/// environment instead of handing off to an unproxied shared `codex
/// app-server` background daemon.
fn codex_pooled_args(args: &[OsString]) -> Vec<OsString> {
    if skip_no_daemon(args) {
        return args.to_vec();
    }
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push(OsString::from("--no-daemon"));
    out.extend_from_slice(args);
    out
}

fn skip_no_daemon(args: &[OsString]) -> bool {
    if args
        .first()
        .is_some_and(|a| matches!(a.to_str(), Some("-h" | "--help" | "-V" | "--version")))
    {
        return true;
    }
    args.iter().any(|a| {
        a.to_str()
            .is_some_and(|s| s == "--no-daemon" || s == "--remote" || s.starts_with("--remote="))
    })
}

/// Starts the client with the parent's environment and no launch, raising its
/// timeout by the hold the config file names, which the server would have
/// named.
async fn without_pool(
    target: TargetClient,
    invocation: &Invocation,
    context: &mut Context,
) -> Result<Exit, Error> {
    match target {
        TargetClient::Claude => context.say(&Line::of(WITHOUT_POOL)),
        TargetClient::Codex => context.say(&Line::of(
            "tug: the server is not running; starting codex without the pool (--auto-fallback)",
        )),
    }
    let mut vars = context.vars().clone();
    if target == TargetClient::Claude {
        // The hold the config file names, which the server would have named. A
        // file that cannot be used is said in one line, as every command says
        // it, and the timeout is left alone.
        match settings::read_file(context).await {
            Ok(file) => env::raise_timeout(&mut vars, file.config().pool().hold().as_secs()),
            Err(error) => {
                let why = error.lines().into_iter().next().unwrap_or_default();
                context.say(&why.word("; API_TIMEOUT_MS is left as it is"));
            }
        }
    }
    Ok(start(target, &invocation.claude, vars, context)
        .await?
        .finish(target, context))
}

/// Starts the client with `args` and the environment `vars`, with the
/// terminal's input and output, and waits for it as its parent. Tug blocks in
/// `spawnSync` and handles no signal.
async fn start(
    target: TargetClient,
    args: &[OsString],
    vars: Vars,
    context: &Context,
) -> Result<Ended, Error> {
    // The handlers are set before the child starts, so no signal that comes
    // once it runs is missed. SIGINT and SIGQUIT are caught and dropped: the
    // terminal sends them to the child too, and tug has to outlive it to
    // report its end. A caught signal, unlike an ignored one, is reset in
    // the child when it starts, so the child gets both as usual.
    let mut terminate = signal(SignalKind::terminate()).map_err(Failure::Signals)?;
    let mut hangup = signal(SignalKind::hangup()).map_err(Failure::Signals)?;
    let _interrupt = signal(SignalKind::interrupt()).map_err(Failure::Signals)?;
    let _quit = signal(SignalKind::quit()).map_err(Failure::Signals)?;
    let own_login = env::names_own_login(&vars);
    let bin = match target {
        TargetClient::Claude => CLAUDE,
        TargetClient::Codex => CODEX,
    };
    let mut command = Command::new(bin);
    command.args(args).env_clear().envs(vars);
    if !context.cwd().as_os_str().is_empty() {
        command.current_dir(context.cwd());
    }
    let started = Instant::now();
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            match target {
                TargetClient::Claude => Failure::NoClaude,
                TargetClient::Codex => Failure::NoCodex,
            }
        } else {
            Failure::Start(error)
        }
    })?;
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .map(Pid::from_raw);
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.map_err(Failure::Wait)?,
            Some(()) = terminate.recv() => pass(pid, Signal::SIGTERM),
            Some(()) = hangup.recv() => pass(pid, Signal::SIGHUP),
        }
    };
    Ok(Ended {
        code: status.code(),
        signal: status.signal(),
        lasted: started.elapsed(),
        own_login,
    })
}

/// Sends `signal` to the child. One that has just exited is gone, and the
/// failed send is harmless: its wait ends the loop.
fn pass(child: Option<Pid>, signal: Signal) {
    if let Some(child) = child {
        let _ = kill(child, signal);
    }
}

/// How `claude` ended.
#[derive(Debug)]
struct Ended {
    code: Option<i32>,
    signal: Option<i32>,
    lasted: Duration,
    /// Its environment named a login of its own.
    own_login: bool,
}

impl Ended {
    fn report(&self) -> LaunchEnd {
        LaunchEnd {
            exit_code: self.code,
            signal: self.signal,
        }
    }

    /// Whether it ended in a way that Claude Code's own lapsed login explains:
    /// an exit code other than 0, within 20 seconds, with no login of its own
    /// in its environment. A child a signal killed has no exit code there
    /// either.
    fn wants_login_hint(&self) -> bool {
        self.code.is_some_and(|code| code != 0)
            && self.lasted < LOGIN_HINT_WITHIN
            && !self.own_login
    }

    /// Prints the login hint when it applies, and gives the exit.
    fn finish(&self, target: TargetClient, context: &mut Context) -> Exit {
        if target == TargetClient::Claude && self.wants_login_hint() {
            context.say(&Line::of(LOGIN_HINT));
        }
        Exit::of_child(self.code, self.signal)
    }
}

/// A forwarded command-line argument.
///
/// May contain prompt text, so `Debug` redacts its contents and only user-facing
/// usage messages echo it back to the caller.
pub(crate) struct Argument(pub(crate) OsString);

impl fmt::Debug for Argument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[argument]")
    }
}

/// Why `tug claude` could not start `claude`, or lost it, with what each
/// prints and its exit.
#[derive(Debug)]
pub(crate) enum Failure {
    /// An argument before `--` that is not one of `tug claude`'s flags.
    BeforeDashes(Argument),
    /// Nothing listens on the server's socket.
    NotRunning,
    /// The server stopped between its state and the launch.
    StoppedBeforeLaunch,
    /// The server's state could not be read.
    Server(ClientError),
    /// The server did not register the launch.
    Launch(ClientError),
    /// The server's launch token has a character an address cannot carry.
    Token,
    /// The handlers that pass signals to `claude` could not be set.
    Signals(io::Error),
    /// No `claude` on the child's `PATH`.
    NoClaude,
    /// No `codex` on the child's `PATH`.
    NoCodex,
    /// `claude` could not be started.
    Start(io::Error),
    /// Waiting for `claude` failed.
    Wait(io::Error),
    /// Both `--account` and `--prefer` were passed on `tug claude`.
    ConflictingAccountFlags,
    /// `--overflow`, `--permanent`, or `--reserve-model` passed without
    /// `--reserve`.
    ReserveWithoutAccount,
    /// Rule modifier flags (`--model`, `--for`, `--on-unavailable`) passed
    /// without any rule effect (`--account`, `--prefer`, `--reserve`,
    /// `--hold-model`).
    ModifierWithoutRule,
    /// `TC_ACCT` did not match any known account (raw value is never printed).
    UnknownEnvPin { preview: Text, len: usize },
    /// `TC_ACCT` matched more than one account (raw value never printed).
    AmbiguousEnvPin {
        preview: Text,
        len: usize,
        count: usize,
    },
    /// `TC_ACCT` named a cordoned account.
    CordonedEnvPin(Text),
}

/// Result of resolving a `TC_ACCT` pin list.
pub(crate) enum PinListError {
    Unknown {
        preview: Text,
        len: usize,
    },
    Ambiguous {
        preview: Text,
        len: usize,
        count: usize,
    },
    Cordoned(Text),
}

/// Resolves a `TC_ACCT` value against `accounts`: tries the whole trimmed
/// string first so names with commas work, else splits on `,` and deduplicates.
pub(crate) fn resolve_pin_list(
    accounts: &[Account],
    raw: &str,
    org: Option<&str>,
) -> Result<Vec<u64>, PinListError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    match account::resolve(accounts, trimmed, org) {
        Ok(one) => {
            if one.cordoned_at.is_some() {
                return Err(PinListError::Cordoned(one.name.clone()));
            }
            return Ok(vec![one.id]);
        }
        Err(Error::Ambiguous { accounts: many, .. }) => {
            return Err(PinListError::Ambiguous {
                preview: pin_preview(trimmed),
                len: trimmed.chars().count(),
                count: many.len(),
            });
        }
        Err(_) => {}
    }
    let mut ids = Vec::new();
    for item in trimmed.split(',') {
        let piece = item.trim();
        let found = match account::resolve(accounts, piece, org) {
            Ok(found) => found,
            Err(Error::Ambiguous { accounts: many, .. }) => {
                return Err(PinListError::Ambiguous {
                    preview: pin_preview(trimmed),
                    len: trimmed.chars().count(),
                    count: many.len(),
                });
            }
            Err(_) => {
                return Err(PinListError::Unknown {
                    preview: pin_preview(trimmed),
                    len: trimmed.chars().count(),
                });
            }
        };
        if found.cordoned_at.is_some() {
            return Err(PinListError::Cordoned(found.name.clone()));
        }
        if !ids.contains(&found.id) {
            ids.push(found.id);
        }
    }
    Ok(ids)
}

/// First two safe characters of a raw pin token, never exposing the full value.
fn pin_preview(raw: &str) -> Text {
    let clean = Text::new(raw);
    let prefix: String = clean.as_str().chars().take(2).collect();
    Text::new(&prefix)
}

async fn build_launch_spec(
    client: &Client,
    flags: &LaunchFlags,
    context: &Context,
) -> Result<(Option<String>, Option<LaunchRule>), Error> {
    validate_launch_flags(flags)?;
    let tc_acct = if flags.account.is_empty() && flags.prefer.is_empty() {
        context
            .var("TC_ACCT")
            .and_then(|v| v.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    if !flags.has_rule() && tc_acct.is_none() {
        return Ok((flags.profile.clone(), None));
    }
    if !flags.has_explicit_effect() && tc_acct.is_none() {
        return Err(Failure::ModifierWithoutRule.into());
    }
    let need_accounts = !flags.account.is_empty()
        || !flags.prefer.is_empty()
        || flags.reserve.is_some()
        || tc_acct.is_some();
    let pool_accounts = if need_accounts {
        client.accounts().await?.accounts
    } else {
        Vec::new()
    };
    let rule = assemble_launch_rule(flags, tc_acct, &pool_accounts)?;
    Ok((flags.profile.clone(), Some(rule)))
}

fn validate_launch_flags(flags: &LaunchFlags) -> Result<(), Error> {
    if !flags.account.is_empty() && !flags.prefer.is_empty() {
        return Err(Failure::ConflictingAccountFlags.into());
    }
    if flags.reserve.is_none()
        && (flags.overflow || flags.permanent || !flags.reserve_model.is_empty())
    {
        return Err(Failure::ReserveWithoutAccount.into());
    }
    if flags.permanent && flags.for_duration.is_some() {
        return Err(session_ref::Failure::PermanentWithFor.into());
    }
    Ok(())
}

fn assemble_launch_rule(
    flags: &LaunchFlags,
    tc_acct: Option<&str>,
    pool_accounts: &[Account],
) -> Result<LaunchRule, Error> {
    let org = flags.org.as_deref();
    let accounts = resolve_launch_accounts(flags, tc_acct, pool_accounts, org)?;
    let when_models = session_ref::model_patterns(&flags.model)?;
    let model = if flags.hold_model.is_empty() {
        None
    } else {
        Some(RuleModelSpec {
            kind: ModelChoiceKind::Only,
            patterns: session_ref::model_patterns(&flags.hold_model)?,
        })
    };
    let reserve = match &flags.reserve {
        Some(query) => {
            let acct = account::resolve(pool_accounts, query, org)?;
            Some(RuleReservationSpec {
                account: acct.id,
                models: session_ref::model_patterns(&flags.reserve_model)?,
                others: if flags.overflow {
                    ReserveOthers::Overflow
                } else {
                    ReserveOthers::Never
                },
                permanent: flags.permanent,
            })
        }
        None => None,
    };
    let default_end = if flags.permanent {
        RuleEndSpec::Cleared
    } else {
        RuleEndSpec::SessionEnd
    };
    let ends = session_ref::rule_end(flags.for_duration.as_deref(), None, default_end)?;
    Ok(LaunchRule {
        when: RuleWhenSpec {
            provider: None,
            models: when_models,
        },
        accounts,
        model,
        reserve,
        on_unavailable: flags.on_unavailable.map(session_ref::on_unavailable),
        ends,
    })
}

fn resolve_launch_accounts(
    flags: &LaunchFlags,
    tc_acct: Option<&str>,
    pool_accounts: &[Account],
    org: Option<&str>,
) -> Result<Option<RuleAccountsSpec>, Error> {
    if !flags.account.is_empty() {
        let mut ids = Vec::with_capacity(flags.account.len());
        for query in &flags.account {
            ids.push(account::resolve(pool_accounts, query, org)?.id);
        }
        return Ok(Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Only,
            accounts: ids,
        }));
    }
    if !flags.prefer.is_empty() {
        let mut ids = Vec::with_capacity(flags.prefer.len());
        for query in &flags.prefer {
            ids.push(account::resolve(pool_accounts, query, org)?.id);
        }
        return Ok(Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Prefer,
            accounts: ids,
        }));
    }
    if let Some(raw) = tc_acct {
        let ids = resolve_pin_list(pool_accounts, raw, org).map_err(|err| match err {
            PinListError::Unknown { preview, len } => Failure::UnknownEnvPin { preview, len },
            PinListError::Ambiguous {
                preview,
                len,
                count,
            } => Failure::AmbiguousEnvPin {
                preview,
                len,
                count,
            },
            PinListError::Cordoned(name) => Failure::CordonedEnvPin(name),
        })?;
        return Ok(Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Only,
            accounts: ids,
        }));
    }
    Ok(None)
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Run(failure)
    }
}

impl Failure {
    /// The code the command exits with.
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::BeforeDashes(_)
            | Failure::ConflictingAccountFlags
            | Failure::ReserveWithoutAccount
            | Failure::ModifierWithoutRule => Exit::USAGE,
            Failure::NotRunning | Failure::StoppedBeforeLaunch => Exit::NOT_RUNNING,
            Failure::CordonedEnvPin(_) => Exit::CONFLICT,
            Failure::Launch(ClientError::Refused(problem)) => Exit::of_refusal(problem.code),
            Failure::Server(_)
            | Failure::Launch(_)
            | Failure::Token
            | Failure::Signals(_)
            | Failure::NoClaude
            | Failure::NoCodex
            | Failure::Start(_)
            | Failure::Wait(_)
            | Failure::UnknownEnvPin { .. }
            | Failure::AmbiguousEnvPin { .. } => Exit::FAILURE,
        }
    }

    /// What the command prints to standard error, one line each.
    pub(crate) fn lines(&self) -> Vec<Line> {
        const LOG: &str = "The terminal that runs tug serve shows why.";
        match self {
            // Tug refuses it, so nothing meant for claude is lost unseen.
            Failure::BeforeDashes(Argument(argument)) => vec![
                Line::of("tug: \"")
                    .text(&Text::new(&argument.to_string_lossy()))
                    .word(
                        "\" comes before -- but is not a flag of tug claude. Write: tug claude \
                         [flags] -- <arguments for claude>",
                    ),
            ],
            Failure::NotRunning => vec![
                Line::of("tug: the server is not running."),
                Line::of(START_IT),
                Line::of(
                    "Or pass --auto-fallback to start claude without the pool while it is down.",
                ),
            ],
            Failure::StoppedBeforeLaunch => vec![
                Line::of("tug: the server stopped before the launch was registered."),
                Line::of(START_IT),
            ],
            Failure::Server(error) => vec![
                Line::of("tug: cannot read the server's state: ").text(&shown(error)),
                Line::of(LOG),
            ],
            Failure::Launch(error) => vec![
                Line::of("tug: the server did not register the launch: ").text(&shown(error)),
                Line::of(LOG),
            ],
            Failure::Token => vec![Line::of(
                "tug: the server's launch token cannot be put in an address; tug and the server \
                 may be different versions",
            )],
            Failure::Signals(error) => vec![
                Line::of("tug: cannot take the signals it passes to claude: ").text(&shown(error)),
            ],
            Failure::NoClaude => vec![Line::of("Claude Code not found in PATH. Install it first.")],
            Failure::NoCodex => vec![Line::of("Codex CLI not found in PATH. Install it first.")],
            Failure::Start(error) => {
                vec![Line::of("Failed to start claude: ").text(&shown(error))]
            }
            Failure::Wait(error) => {
                vec![Line::of("tug: lost track of claude: ").text(&shown(error))]
            }
            Failure::ConflictingAccountFlags => {
                vec![Line::of(
                    "tug: choose either --account or --prefer, not both",
                )]
            }
            Failure::ReserveWithoutAccount => vec![Line::of(
                "tug: --overflow, --permanent, and --reserve-model require --reserve <account>",
            )],
            Failure::ModifierWithoutRule => vec![Line::of(
                "tug: --model, --for, and --on-unavailable require --account, --prefer, --reserve, or --hold-model (pass -- before claude's own flags)",
            )],
            Failure::UnknownEnvPin { preview, len } => vec![
                Line::of("tug: TC_ACCT (starts with \"")
                    .text(preview)
                    .word("\", ")
                    .shown(*len)
                    .word(" chars) does not match any known account"),
            ],
            Failure::AmbiguousEnvPin {
                preview,
                len,
                count,
            } => vec![
                Line::of("tug: TC_ACCT (starts with \"")
                    .text(preview)
                    .word("\", ")
                    .shown(*len)
                    .word(" chars) matches ")
                    .shown(*count)
                    .word(" accounts; narrow with --org or use an ID"),
            ],
            Failure::CordonedEnvPin(name) => vec![
                Line::of("tug: TC_ACCT names cordoned account \"")
                    .text(name)
                    .word("\"; uncordon it or choose another account"),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_hint_needs_a_failure_within_20_seconds_and_no_login_of_its_own() {
        let ended = |code, signal, seconds, own_login| Ended {
            code,
            signal,
            lasted: Duration::from_secs(seconds),
            own_login,
        };
        assert!(ended(Some(1), None, 0, false).wants_login_hint());
        assert!(ended(Some(1), None, 19, false).wants_login_hint());
        assert!(!ended(Some(1), None, 20, false).wants_login_hint());
        assert!(!ended(Some(0), None, 0, false).wants_login_hint());
        assert!(!ended(Some(1), None, 0, true).wants_login_hint());
        assert!(!ended(None, Some(15), 0, false).wants_login_hint());
    }
}
