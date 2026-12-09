//! `tug login`: starts a sign-in on the server, shows its link, opens the
//! browser, reads pasted codes, and follows the sign-in until it ends.
//!
//! `tug import claude-code` follows its sign-in with the same [`follow`],
//! with no link, no paste and no signal to take.

pub(crate) mod browser;

use std::io::{self, BufRead, IsTerminal};
use std::process::ExitStatus;
use std::thread;
use std::time::Duration;

use nix::sys::termios::{LocalFlags, SetArg, Termios, tcgetattr, tcsetattr};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout};
use tug_client::{Client, Error as ClientError};
use tug_protocol::{
    AddAccount, AuthKind, CheckRoutingRequest, ErrorCode, NewCredential, NewSignIn, PastedCode,
    Provider, Secret, SignIn, SignInFailure, SignInMethod, SignInOutcome, SignInStarted,
    SignInState, Text, Timestamp,
};

use crate::account;
use crate::cli::LoginArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit, shown};
use crate::format::subscription;
use crate::import;
use crate::out::Line;
use crate::server;
use crate::settings;

/// How often a sign-in is asked how it stands.
const POLL_EVERY: Duration = Duration::from_millis(250);
/// How long the cancel a signal sends may take. It is the last thing the
/// command does, and a server that does not answer must not hold the
/// terminal.
const CANCEL_WITHIN: Duration = Duration::from_secs(2);
/// The prompt for a paste.
const PROMPT: &str = "Paste the code here, or wait for the browser: ";
/// The prompt for a paste-only Claude sign-in (`--token`, `--long-lived`, or remote).
const PASTE_ONLY_PROMPT: &str = "Paste the code here: ";
/// The prompt for a Codex redirect-URL paste.
const CODEX_PROMPT: &str = "Paste the redirect URL here, or wait for the browser: ";
/// The prompt for a paste-only Codex sign-in (`--token` or remote).
const CODEX_PASTE_ONLY_PROMPT: &str = "Paste the redirect URL here: ";
/// How many lines of input are read ahead of the command.
const READ_AHEAD: usize = 4;
/// The command to run again after a failure.
const COMMAND: &str = "tug login";
/// The command to run again after a Codex sign-in failure.
const CODEX_COMMAND: &str = "tug login --codex";
/// The command to run again after a long-lived sign-in failure.
const LONG_LIVED_COMMAND: &str = "tug login --long-lived";

/// Default priority for `tug login --api-key`: last-resort fallback behind
/// OAuth subscription accounts.
const DEFAULT_API_KEY_PRIORITY: i32 = 100;

/// What kind of login `tug login` is running, chosen by flags or the TTY menu.
enum LoginChoice {
    ClaudeOAuth,
    ApiKey,
    CodexOAuth,
    LongLived { name: Option<String> },
}

/// `tug login` with `args`, in `context`.
pub(crate) async fn run(args: &LoginArgs, context: &mut Context) -> Result<Exit, Error> {
    match resolve_login_choice(args, context)? {
        LoginChoice::ApiKey => login_api_key(args, context).await,
        LoginChoice::ClaudeOAuth => run_oauth(args, false, false, args.name.clone(), context).await,
        LoginChoice::CodexOAuth => run_oauth(args, true, false, args.name.clone(), context).await,
        LoginChoice::LongLived { name } => run_oauth(args, false, true, name, context).await,
    }
}

fn resolve_login_choice(args: &LoginArgs, context: &mut Context) -> Result<LoginChoice, Error> {
    if args.api_key {
        return Ok(LoginChoice::ApiKey);
    }
    if args.long_lived {
        return Ok(LoginChoice::LongLived {
            name: args.name.clone(),
        });
    }
    if args.codex {
        return Ok(LoginChoice::CodexOAuth);
    }
    let explicit_or_non_tty = args.oauth
        || args.token
        || args.json
        || !context.input_is_terminal()
        || !context.output_is_terminal();
    if explicit_or_non_tty {
        return Ok(LoginChoice::ClaudeOAuth);
    }
    prompt_login_menu(args, context)
}

/// Interactive login menu for TTY `tug login` with no mode flags (extended with
/// option 4 for long-lived).
fn prompt_login_menu(args: &LoginArgs, context: &mut Context) -> Result<LoginChoice, Error> {
    context.say(&Line::of("Select login method:"));
    context.say(&Line::new());
    context.say(&Line::of(
        "  1. Claude subscription   (Pro, Max, Team, Enterprise)",
    ));
    context.say(&Line::of(
        "  2. Anthropic API key     (Console API billing)",
    ));
    context.say(&Line::of(
        "  3. Codex subscription    (ChatGPT Plus, Pro, Team)",
    ));
    context.say(&Line::of(
        "  4. Claude long-lived     (1-year inference-only token, requires name)",
    ));
    context.say(&Line::new());
    context.prompt(&Line::of("Choice [1]: "));
    let raw = context
        .read_input_line()
        .map_err(Failure::ReadChoice)?
        .unwrap_or_default();
    match raw.trim() {
        "" | "1" => Ok(LoginChoice::ClaudeOAuth),
        "2" => Ok(LoginChoice::ApiKey),
        "3" => Ok(LoginChoice::CodexOAuth),
        "4" => prompt_long_lived_name(args, context),
        other => Err(Failure::InvalidChoice(Text::new(other)).into()),
    }
}

fn prompt_long_lived_name(args: &LoginArgs, context: &mut Context) -> Result<LoginChoice, Error> {
    if args.name.is_some() {
        return Ok(LoginChoice::LongLived {
            name: args.name.clone(),
        });
    }
    context.prompt(&Line::of("Account name: "));
    let raw = context
        .read_input_line()
        .map_err(Failure::ReadChoice)?
        .unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Failure::LongLivedNeedsName.into());
    }
    Ok(LoginChoice::LongLived {
        name: Some(trimmed.to_owned()),
    })
}

async fn run_oauth(
    args: &LoginArgs,
    codex: bool,
    long_lived: bool,
    name: Option<String>,
    context: &mut Context,
) -> Result<Exit, Error> {
    if long_lived && name.as_deref().map(str::trim).is_none_or(str::is_empty) {
        return Err(Failure::LongLivedNeedsName.into());
    }
    if let Some(name) = &name {
        account::new_name(name)?;
    }
    let client = server::client(context)?;
    let provider = if codex {
        Provider::Codex
    } else {
        Provider::Anthropic
    };
    let (wire_routing, used_routing) = prepare_routing(
        args.routing.as_deref(),
        args.no_check,
        name.as_deref(),
        provider,
        &client,
        context,
    )
    .await?;
    let remote = !long_lived && !args.token && crate::osc::is_remote_session(context);
    let paste_only = long_lived || args.token || remote;
    // Taken before the start, so that a signal from then on cancels the
    // sign-in on the server instead of leaving it to time out there.
    let signals = Signals::take().map_err(Failure::Signals)?;
    let command = oauth_command(codex, long_lived);
    let method = oauth_method(long_lived, paste_only);
    let new = NewSignIn {
        provider: codex.then_some(Provider::Codex),
        name: name.clone(),
        method,
        routing: wire_routing,
    };
    let started = start(&client, &new, command).await?;
    if remote && !args.json {
        say_remote_hint(codex, context);
    }
    let opener = show_link(
        &started,
        codex,
        args.no_browser || paste_only,
        args.json,
        context,
    )?;
    let terminal = context.input_is_terminal();
    let pastes = read_pastes(context.take_input());
    let browser = Browser {
        reading: pastes.is_some(),
        pastes,
        terminal,
        opener,
        signals,
        exchanging_said: false,
        prompt: oauth_prompt(codex, paste_only),
    };
    let ended = Follow::new(&client, started.sign_in, command, Some(browser))
        .run(context)
        .await;
    if args.json {
        emit_sign_in_json(&ended, context)?;
    }
    let finished = ended?;
    report_signed_in(&finished, !args.json, name.as_deref(), context);
    note_unused_routing(&finished, used_routing, args.routing.is_some(), context);
    Ok(Exit::SUCCESS)
}

fn oauth_command(codex: bool, long_lived: bool) -> &'static str {
    if long_lived {
        LONG_LIVED_COMMAND
    } else if codex {
        CODEX_COMMAND
    } else {
        COMMAND
    }
}

fn oauth_method(long_lived: bool, paste_only: bool) -> SignInMethod {
    if long_lived {
        SignInMethod::LongLived
    } else if paste_only {
        SignInMethod::Paste
    } else {
        SignInMethod::Browser
    }
}

fn oauth_prompt(codex: bool, paste_only: bool) -> &'static str {
    match (codex, paste_only) {
        (true, true) => CODEX_PASTE_ONLY_PROMPT,
        (true, false) => CODEX_PROMPT,
        (false, true) => PASTE_ONLY_PROMPT,
        (false, false) => PROMPT,
    }
}

fn say_remote_hint(codex: bool, context: &mut Context) {
    if codex {
        context.say(&Line::of(
            "This looks like a remote session (SSH, or no display): sign in on any device and \
             paste the redirect URL back here.",
        ));
        context.say(&Line::of(
            "Or forward port 1455 over SSH: ssh -L 1455:localhost:1455 <host>",
        ));
    } else {
        context.say(&Line::of(
            "This looks like a remote session (SSH, or no display): sign in on any device and \
             paste the code back here.",
        ));
    }
    context.say(&Line::new());
}

fn emit_sign_in_json(ended: &Result<SignIn, Error>, context: &mut Context) -> Result<(), Error> {
    let last = match ended {
        Ok(sign_in) => Some(sign_in),
        Err(Error::Login(Failure::Unfinished(unfinished))) => unfinished.last.as_ref(),
        Err(_) => None,
    };
    if let Some(last) = last {
        context.print_json(last)?;
    }
    Ok(())
}

/// Validates and optionally probes `--routing` (or an existing `--name`'s
/// stored routing) before a login or import starts.
///
/// Returns `(wire_routing_for_request, used_routing)`.
pub(crate) async fn prepare_routing(
    routing_arg: Option<&str>,
    no_check: bool,
    name: Option<&str>,
    provider: Provider,
    client: &Client,
    context: &mut Context,
) -> Result<(Option<Secret>, bool), Error> {
    if let Some(raw) = routing_arg {
        let trimmed = raw.trim();
        if trimmed.is_empty() || tug_config::is_clear_word(trimmed) {
            return Ok((Some(Secret::new("none")), false));
        }
        let parsed = match tug_config::RoutingUrl::parse(trimmed) {
            Ok(Some(url)) => url,
            Ok(None) => return Ok((Some(Secret::new("none")), false)),
            Err(err) => return Err(Failure::BadRouting(Text::new(&err.to_string())).into()),
        };
        if !no_check {
            let req = CheckRoutingRequest {
                routing: Some(Secret::new(trimmed)),
                account: None,
                provider: Some(provider),
            };
            check_and_log(client, &req, &parsed.masked(), context).await?;
        }
        return Ok((Some(Secret::new(trimmed)), true));
    }
    let Some(name) = name else {
        return Ok((None, false));
    };
    if let Ok(list) = client.accounts().await
        && let Ok(acct) = account::resolve(&list.accounts, name, None)
        && let Some(masked) = acct.routing.as_ref()
    {
        context.say(
            &Line::of("Using the routing stored on \"")
                .text(&acct.name)
                .word("\": ")
                .text(masked),
        );
        if !no_check {
            let req = CheckRoutingRequest {
                routing: None,
                account: Some(acct.id),
                provider: Some(provider),
            };
            check_and_log(client, &req, masked.as_str(), context).await?;
        }
        return Ok((None, true));
    }
    Ok((None, false))
}

async fn check_and_log(
    client: &Client,
    req: &CheckRoutingRequest,
    masked: &str,
    context: &mut Context,
) -> Result<(), Error> {
    let check = client.check_routing(req).await?;
    if !check.ok {
        let detail = check
            .error
            .unwrap_or_else(|| Text::new("proxy check failed"));
        return Err(Failure::RoutingCheckFailed(detail).into());
    }
    let mut line = Line::of("Routing proxy OK: reached ")
        .text(&check.host)
        .word(" through ")
        .text(&Text::new(masked));
    if let Some(ms) = check.ms {
        line = line.word(" in ").shown(ms).word("ms");
    }
    context.say(&line);
    Ok(())
}

/// Prints a note when a sign-in updated an existing routed account without
/// going through its proxy.
pub(crate) fn note_unused_routing(
    sign_in: &SignIn,
    used_routing: bool,
    explicit_routing: bool,
    context: &mut Context,
) {
    if used_routing || explicit_routing {
        return;
    }
    let SignInState::SignedIn { account, .. } = &sign_in.state else {
        return;
    };
    let Some(masked) = account.routing.as_ref() else {
        return;
    };
    context.say(
        &Line::of("Note: \"")
            .text(&account.name)
            .word("\" has its own routing (")
            .text(masked)
            .word("), and this sign-in did not use it."),
    );
    context.say(
        &Line::of("      To route the sign-in too, pass: --name \"")
            .text(&account.name)
            .word("\""),
    );
}

/// Restores terminal echo when dropped after reading a secret from a TTY.
struct EchoGuard {
    saved: Termios,
}

impl EchoGuard {
    fn disable_if_tty() -> Option<EchoGuard> {
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            return None;
        }
        let saved = tcgetattr(&stdin).ok()?;
        let mut quiet = saved.clone();
        quiet.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&stdin, SetArg::TCSANOW, &quiet).ok()?;
        Some(EchoGuard { saved })
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, &self.saved);
    }
}

/// Reads one trimmed non-empty secret line from `context`'s input, turning
/// terminal echo off when reading from an interactive TTY. Never echoes or
/// logs the key.
pub(crate) fn read_secret_line(
    prompt: &'static str,
    context: &mut Context,
) -> Result<Option<Secret>, io::Error> {
    let tty = context.input_is_terminal();
    if tty {
        context.prompt(&Line::of(prompt));
    }
    let _guard = tty.then(EchoGuard::disable_if_tty).flatten();
    let mut input = context.take_input();
    let mut raw = Vec::new();
    let read = input.read_until(b'\n', &mut raw)?;
    if read == 0 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(Secret::new(trimmed)))
}

/// `tug login --api-key [--api] [--name NAME] [--priority N] [--json]`. Stores
/// the key in `credentials.json` (`0600`) via `POST /v1/accounts` with atomic
/// initial priority in `config.toml` and never prints the key or any prefix of
/// it.
async fn login_api_key(args: &LoginArgs, context: &mut Context) -> Result<Exit, Error> {
    if let Some(name) = &args.name {
        account::new_name(name)?;
    }
    let client = server::client(context)?;
    // Reach the server before prompting so a down server exits 3 immediately.
    let existing = client.accounts().await?;
    let name = match &args.name {
        Some(name) => name.trim().to_owned(),
        None => next_api_name(&existing.accounts),
    };
    let (routing, used_routing) = prepare_routing(
        args.routing.as_deref(),
        args.no_check,
        None,
        Provider::Anthropic,
        &client,
        context,
    )
    .await?;
    let routing = routing.filter(|_| used_routing);
    let upstream = parse_backend_arg(args.backend.as_deref())?;
    let key = read_secret_line("Anthropic API key: ", context)
        .map_err(Failure::ReadKey)?
        .ok_or(Failure::EmptyApiKey)?;
    let priority = args.priority.unwrap_or(DEFAULT_API_KEY_PRIORITY);
    let epoch = Timestamp::from_unix_millis(0).map_err(|_| {
        Error::Call(ClientError::Protocol(
            "epoch timestamp could not be constructed".to_owned(),
        ))
    })?;
    let add = AddAccount {
        name,
        provider: Provider::Anthropic,
        auth_kind: AuthKind::ApiKey,
        credential: NewCredential {
            access_token: key,
            refresh_token: None,
            expires_at: epoch,
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        priority: Some(priority),
        routing,
        upstream,
    };
    let added = settings::asking_again(&client, || client.add_account(&add)).await?;
    if args.json {
        context.print_json(&added)?;
        return Ok(Exit::SUCCESS);
    }
    let mut line = Line::of("Added API-key account \"")
        .text(&added.name)
        .word("\" (priority ")
        .shown(added.priority);
    if let Some(up) = added.upstream.as_ref() {
        line = line.word(", upstream ").text(up);
    }
    context.print(&line.word(")."));
    if added.priority == DEFAULT_API_KEY_PRIORITY {
        context.print(
            &Line::of(
                "Last-resort priority (100): used only after OAuth accounts are exhausted. \
                 Change with: tug accounts priority ",
            )
            .text(&added.name)
            .word(" <n>"),
        );
    }
    Ok(Exit::SUCCESS)
}

fn parse_backend_arg(raw: Option<&str>) -> Result<Option<String>, Error> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let parsed = tug_config::UpstreamUrl::parse(raw)
        .map_err(|err| Error::from(Failure::BadUpstream(Text::new(err))))?;
    Ok(Some(parsed.as_str().to_owned()))
}

/// First unused `api-<n>` name (`api-1`, `api-2`...) avoiding existing account
/// names.
fn next_api_name(accounts: &[tug_protocol::Account]) -> String {
    let mut n = 1_u64;
    loop {
        let candidate = format!("api-{n}");
        if !accounts
            .iter()
            .any(|account| account.name.as_str() == candidate)
        {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

/// Starts `new` on the server.
///
/// Server-start failures and concurrency-limit conflicts produce dedicated
/// user-facing messages.
///
/// # Errors
///
/// Returns [`Failure::Unfinished`] for startup or concurrency refusals, and
/// [`Error::Call`] for other API errors.
pub(crate) async fn start(
    client: &Client,
    new: &NewSignIn,
    command: &'static str,
) -> Result<SignInStarted, Error> {
    client.start_sign_in(new).await.map_err(|error| {
        let how = match &error {
            ClientError::Refused(problem) if problem.code == ErrorCode::Internal => How::NotStarted,
            ClientError::Refused(problem) if problem.code == ErrorCode::TooManySignIns => {
                How::TooMany
            }
            ClientError::NotRunning
            | ClientError::NoAnswer
            | ClientError::Refused(_)
            | ClientError::Protocol(_)
            | ClientError::SocketPathTooLong(_)
            | ClientError::Io(_) => return Error::Call(error),
        };
        Error::from(Unfinished {
            how,
            command,
            renewed: false,
            last: None,
        })
    })
}

/// Follows the sign-in that `sign_in` is, with no browser and no input,
/// until it ends: the import's way.
///
/// # Errors
///
/// [`Failure::Unfinished`] when it ended without an account saved, and
/// [`Error::Call`] when it could not be asked how it stands.
pub(crate) async fn follow(
    client: &Client,
    sign_in: SignIn,
    command: &'static str,
    context: &mut Context,
) -> Result<SignIn, Error> {
    Follow::new(client, sign_in, command, None)
        .run(context)
        .await
}

/// Prints the browser sign-in prompt and optionally launches the browser.
///
/// Prints the manual link that works from any device, while launching the local
/// browser on the callback URL when available.
fn show_link(
    started: &SignInStarted,
    codex: bool,
    no_browser: bool,
    json: bool,
    context: &mut Context,
) -> Result<Option<browser::Opener>, Error> {
    let link = started
        .url
        .as_ref()
        .or(started.browser_url.as_ref())
        .ok_or_else(|| {
            Error::Call(ClientError::Protocol(
                "the reply that starts a sign-in holds no link".to_owned(),
            ))
        })?;
    let opener = if no_browser {
        if codex {
            context.say(&Line::of(
                "Visit this link in a browser and paste the redirect URL it lands on:",
            ));
        } else {
            context.say(&Line::of(
                "Visit this link in a browser and paste the code it shows:",
            ));
        }
        None
    } else {
        context.say(&Line::of("Opening the browser to sign in."));
        let opener = browser::open(started.browser_url.as_ref().unwrap_or(link), context);
        if codex {
            context.say(&Line::of(
                "If it does not open, visit this link on any device and paste the redirect URL it \
                 lands on:",
            ));
        } else {
            context.say(&Line::of(
                "If it does not open, visit this link on any device and paste the code it shows:",
            ));
        }
        opener
    };
    if !json && context.messages_is_terminal() {
        let shown = Text::new(link.expose());
        let linked = format!(
            "  {}\n",
            crate::osc::hyperlink(link.expose(), shown.as_str(), Some("tug-login"))
        );
        context.write_raw_messages(linked.as_bytes());
        let seq = crate::osc::clipboard_sequence(link.expose(), crate::osc::in_tmux(context));
        context.write_raw_messages(seq.as_bytes());
    } else {
        context.say(&Line::of("  ").text(&Text::new(link.expose())));
    }
    context.say(&Line::new());
    Ok(opener)
}

/// Prints the completion summary and warnings for a saved sign-in.
///
/// Warns if the account was saved without reading its profile, or if `--name`
/// was supplied for an account already present under another name (which is
/// preserved). When `text` is true, prints the detected plan (Max or Pro) and
/// whether the account was added or updated.
///
/// Updating an existing account without reading its profile may overwrite it
/// with another person's tokens, so the warning notes that ownership could not
/// be verified and omits the stale plan label.
pub(crate) fn report_signed_in(
    sign_in: &SignIn,
    text: bool,
    name: Option<&str>,
    context: &mut Context,
) {
    let SignInState::SignedIn {
        account,
        outcome,
        unidentified,
    } = &sign_in.state
    else {
        return;
    };
    if let Some(why) = unidentified {
        let warning = match outcome {
            SignInOutcome::Updated => Line::of("tug: warning: updated \"")
                .text(&account.name)
                .word("\" without reading the account's profile (")
                .text(why)
                .word("). Tug could not check whose login this is."),
            SignInOutcome::Added => {
                Line::of("tug: warning: added without reading the account's profile (")
                    .text(why)
                    .word(").")
            }
            SignInOutcome::Unknown | _ => {
                Line::of("tug: warning: saved without reading the account's profile (")
                    .text(why)
                    .word(").")
            }
        };
        context.say(&warning);
    }
    let renamed = name.is_some_and(|name| name.trim() != account.name.as_str());
    if *outcome == SignInOutcome::Updated && renamed {
        context.say(
            &Line::of("tug: warning: the account was in the pool already as \"")
                .text(&account.name)
                .word("\" and keeps that name; tug accounts rename changes it."),
        );
    }
    if !text {
        return;
    }
    if unidentified.is_none()
        && let Some(plan) = subscription(&account.plan)
    {
        context.print(&Line::of("Detected a ").word(plan).word(" account."));
    }
    let done = match outcome {
        SignInOutcome::Added => "Added account \"",
        SignInOutcome::Updated => "Updated account \"",
        SignInOutcome::Unknown | _ => "Saved account \"",
    };
    context.print(&Line::of(done).text(&account.name).word("\"."));
    if account.login.as_ref().is_some_and(|login| login.long_lived) {
        context.print(
            &Line::of("A long-lived token serves inference only: saved as \"")
                .text(&account.name)
                .word("\", with no profile lookup."),
        );
    }
}

/// Why `tug login` saved no account, with what each prints and its exit.
/// `tug import claude-code` follows its sign-in with the same steps, and
/// ends the same ways.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The signals that cancel a sign-in could not be taken.
    Signals(io::Error),
    /// The sign-in ended without an account saved, or could not be
    /// followed.
    Unfinished(Unfinished),
    /// `tug login --api-key` received no API key on stdin/TTY.
    EmptyApiKey,
    /// Reading the API key from stdin/TTY failed.
    ReadKey(io::Error),
    /// `--routing` carried an invalid routing proxy URL.
    BadRouting(Text),
    /// `--backend` / `--upstream` carried an invalid upstream URL.
    BadUpstream(Text),
    /// The pre-login routing proxy connectivity probe failed.
    RoutingCheckFailed(Text),
    /// `tug login --long-lived` was run without `--name`.
    LongLivedNeedsName,
    /// Interactive login menu received an unknown choice.
    InvalidChoice(Text),
    /// Reading the interactive menu choice failed.
    ReadChoice(io::Error),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Login(failure)
    }
}

impl From<Unfinished> for Error {
    fn from(unfinished: Unfinished) -> Error {
        Error::Login(Failure::Unfinished(unfinished))
    }
}

impl Failure {
    /// The code the command exits with.
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::Signals(_)
            | Failure::EmptyApiKey
            | Failure::ReadKey(_)
            | Failure::BadRouting(_)
            | Failure::BadUpstream(_)
            | Failure::RoutingCheckFailed(_)
            | Failure::ReadChoice(_) => Exit::FAILURE,
            Failure::LongLivedNeedsName | Failure::InvalidChoice(_) => Exit::USAGE,
            Failure::Unfinished(unfinished) => unfinished.exit(),
        }
    }

    /// What the command prints to standard error, one line each.
    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::Signals(error) => vec![
                Line::of("tug: cannot take the signals that cancel a sign-in: ")
                    .text(&shown(error)),
            ],
            Failure::Unfinished(unfinished) => unfinished.lines(),
            Failure::EmptyApiKey => vec![Line::of("tug: no API key was entered.")],
            Failure::ReadKey(error) => {
                vec![Line::of("tug: cannot read the API key: ").text(&shown(error))]
            }
            Failure::BadRouting(detail) => vec![Line::of("tug: invalid --routing: ").text(detail)],
            Failure::BadUpstream(detail) => vec![Line::of("tug: invalid --backend: ").text(detail)],
            Failure::RoutingCheckFailed(detail) => vec![
                Line::of("tug: routing proxy check failed: ").text(detail),
                Line::of(
                    "Nothing was changed. Fix the proxy or the URL, or pass --no-check to skip \
                     this test.",
                ),
            ],
            Failure::LongLivedNeedsName => vec![
                Line::of(
                    "tug: --long-lived needs --name: its token serves inference only, so the \
                     account cannot be named from its profile.",
                ),
                Line::of("Usage: tug login --long-lived --name <name>"),
            ],
            Failure::InvalidChoice(choice) => {
                vec![Line::of("tug: invalid choice: ").text(choice)]
            }
            Failure::ReadChoice(error) => {
                vec![Line::of("tug: cannot read login choice: ").text(&shown(error))]
            }
        }
    }
}

/// A sign-in that ended without an account saved, or that the command
/// could no longer follow, with what it prints.
#[derive(Debug)]
pub(crate) struct Unfinished {
    how: How,
    /// The command to run again: `tug login` or `tug import claude-code`.
    command: &'static str,
    /// An import renewed the tokens it was given, so Claude Code's own
    /// login is signed out and the new tokens are held by nobody.
    renewed: bool,
    /// The sign-in as it was last read, for `--json`.
    last: Option<SignIn>,
}

/// Reason a sign-in ended without saving an account.
#[derive(Debug)]
enum How {
    /// The server could not start it: no port, or no random bytes.
    NotStarted,
    /// Four are under way already.
    TooMany,
    /// It failed on the server.
    Failed {
        reason: SignInFailure,
        detail: Option<Text>,
    },
    /// It was cancelled.
    Cancelled,
    /// A cancel came after its answer, when the server was at work on it.
    TooLate,
    /// The server no longer knows it: it restarted, or ten minutes passed.
    Forgotten,
    /// The server stopped during it.
    Stopped,
}

impl Unfinished {
    /// The code the command exits with: 4 for a conflict, 3 for a server
    /// that stopped, and 1 for the rest.
    pub(crate) fn exit(&self) -> Exit {
        match &self.how {
            How::TooMany
            | How::Failed {
                reason: SignInFailure::NameTaken,
                ..
            } => Exit::CONFLICT,
            How::Stopped
            | How::Failed {
                reason: SignInFailure::Stopped,
                ..
            } => Exit::NOT_RUNNING,
            How::NotStarted
            | How::Failed { .. }
            | How::Cancelled
            | How::TooLate
            | How::Forgotten => Exit::FAILURE,
        }
    }

    /// Formats the standard-error lines for an unfinished sign-in.
    ///
    /// Appends the Claude Code sign-out notice when an import had already
    /// renewed the source refresh token.
    pub(crate) fn lines(&self) -> Vec<Line> {
        let mut lines = match &self.how {
            How::NotStarted => vec![Line::of(
                "tug: the server could not start a sign-in. The terminal that runs tug serve \
                 shows why.",
            )],
            How::TooMany => vec![Line::of(
                "tug: four sign-ins are under way already. Finish or cancel one, or wait two \
                 minutes.",
            )],
            How::Failed { reason, detail } => failed(*reason, detail.as_ref(), self.command),
            How::Cancelled => vec![Line::of("tug: the sign-in was cancelled.")],
            How::TooLate => vec![Line::of(
                "tug: the sign-in had its answer already and could not be cancelled. tug \
                 accounts shows whether the account was saved.",
            )],
            How::Forgotten => vec![
                Line::of("tug: the server no longer knows this sign-in. ")
                    .then(again(self.command)),
            ],
            How::Stopped => vec![Line::of("tug: the server stopped during the sign-in.")],
        };
        if self.renewed {
            lines.extend(import::signed_out());
        }
        lines
    }
}

/// `Run <command> again.`
fn again(command: &'static str) -> Line {
    Line::of("Run ").word(command).word(" again.")
}

/// The lines of a sign-in that failed on the server, with `command` to run
/// again.
fn failed(reason: SignInFailure, detail: Option<&Text>, command: &'static str) -> Vec<Line> {
    // The detail in parentheses, when the server gave one.
    let within = |line: Line| match detail {
        Some(detail) => line.word(" (").text(detail).word(")"),
        None => line,
    };
    let line = match reason {
        SignInFailure::TimedOut => {
            Line::of("tug: the sign-in timed out after 2 minutes. ").then(again(command))
        }
        // The detail is the provider's error and its description, made safe and
        // cut by the server.
        SignInFailure::RefusedByProvider => match detail {
            Some(detail) => Line::of("tug: the sign-in was refused: ").text(detail),
            None => Line::of("tug: the sign-in was refused."),
        },
        SignInFailure::CodeRefused => {
            within(Line::of("tug: the token endpoint did not accept the code"))
                .word(". ")
                .then(again(command))
        }
        SignInFailure::TokenEndpointUnreachable => {
            within(Line::of("tug: the token endpoint could not be reached"))
                .word(". ")
                .then(again(command))
        }
        SignInFailure::NoToken => Line::of("tug: the token endpoint's answer carried no token."),
        SignInFailure::TokenRejected => {
            Line::of("tug: could not identify the account: the provider rejected its token.")
        }
        SignInFailure::NotIdentified => {
            return vec![
                within(Line::of("tug: could not identify the account")).word("."),
                Line::of("Run ")
                    .word(command)
                    .word(" again, or pass --name to add the account without reading its profile."),
            ];
        }
        SignInFailure::NameTaken => {
            Line::of("tug: another account has that name. Pass --name with a name that is free.")
        }
        SignInFailure::NotSaved => Line::of(
            "tug: the account could not be saved. The terminal that runs tug serve shows why.",
        ),
        SignInFailure::Stopped => Line::of("tug: the server stopped during the sign-in."),
        SignInFailure::OlderThanOnFile => {
            Line::of("tug: Tug already holds a newer login for this account. Nothing was changed.")
        }
        SignInFailure::ShortLivedGrant => within(Line::of(
            "tug: the token endpoint returned a short-lived token",
        ))
        .word(". ")
        .then(again(command)),
        SignInFailure::Unknown | _ => within(Line::of(
            "tug: the sign-in failed for a reason this tug does not know",
        ))
        .word("."),
    };
    vec![line]
}

/// What a browser sign-in waits on besides the server.
struct Browser {
    /// Each line of the input, read on a thread of its own. `None` when
    /// that thread could not be started.
    pastes: Option<mpsc::Receiver<Secret>>,
    /// Whether a line is still taken as a paste: while the sign-in waits
    /// and the input has not ended.
    reading: bool,
    /// The input is a terminal: the prompt is shown, and its end cancels.
    terminal: bool,
    /// The browser's opener, until it ends.
    opener: Option<browser::Opener>,
    signals: Signals,
    /// `Exchanging the code for tokens.` was printed.
    exchanging_said: bool,
    /// Prompt string printed when waiting for pasted code / redirect URL.
    prompt: &'static str,
}

/// What the command heard next.
enum Event {
    /// Time to ask the server how the sign-in stands.
    Poll,
    /// A line of input, or `None` at its end.
    Paste(Option<Secret>),
    /// `SIGINT`, `SIGTERM` or `SIGHUP`.
    Signal,
    /// The browser's opener ended.
    Opened(io::Result<ExitStatus>),
}

/// A sign-in, followed until it ends.
struct Follow<'c> {
    client: &'c Client,
    /// The sign-in as it was last read.
    last: SignIn,
    command: &'static str,
    browser: Option<Browser>,
}

impl<'c> Follow<'c> {
    fn new(
        client: &'c Client,
        sign_in: SignIn,
        command: &'static str,
        browser: Option<Browser>,
    ) -> Follow<'c> {
        Follow {
            client,
            last: sign_in,
            command,
            browser,
        }
    }

    /// Follows the sign-in to its end: the sign-in signed in, or why not.
    async fn run(mut self, context: &mut Context) -> Result<SignIn, Error> {
        if let Some(ended) = self.saw(self.last.clone(), context) {
            return ended;
        }
        self.prompt(context);
        let mut ticks = interval_at(Instant::now() + POLL_EVERY, POLL_EVERY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let event = self.next(&mut ticks).await;
            if let Some(ended) = self.on(event, context).await {
                return ended;
            }
        }
    }

    /// Waits for the next thing to act on. Each future raced here is safe
    /// to drop: a tick, a channel's line, a signal and a child's end are
    /// each kept for the next call when another wins.
    async fn next(&mut self, ticks: &mut Interval) -> Event {
        let Some(browser) = &mut self.browser else {
            ticks.tick().await;
            return Event::Poll;
        };
        tokio::select! {
            _ = ticks.tick() => Event::Poll,
            line = next_paste(&mut browser.pastes), if browser.reading => Event::Paste(line),
            () = browser.signals.recv() => Event::Signal,
            ended = browser::ended(&mut browser.opener) => Event::Opened(ended),
        }
    }

    /// Acts on `event`, and gives how the sign-in ended when it did.
    async fn on(&mut self, event: Event, context: &mut Context) -> Option<Result<SignIn, Error>> {
        match event {
            Event::Poll => match self.client.sign_in(self.last.id).await {
                Ok(sign_in) => self.saw(sign_in, context),
                Err(error) => Some(Err(self.call_failed(error))),
            },
            Event::Paste(Some(text)) => self.paste(text, context).await,
            Event::Paste(None) => self.input_ended().await,
            Event::Signal => Some(Err(self.cancel().await)),
            Event::Opened(ended) => {
                if let Some(browser) = &mut self.browser {
                    browser.opener = None;
                }
                browser::report(ended, context);
                None
            }
        }
    }

    /// Takes `sign_in` as the sign-in's latest state, prints what changed,
    /// and gives how it ended when it did.
    fn saw(&mut self, sign_in: SignIn, context: &mut Context) -> Option<Result<SignIn, Error>> {
        let how = match &sign_in.state {
            SignInState::Waiting { .. } => None,
            SignInState::Finishing { .. } => {
                self.moved_on(context);
                None
            }
            SignInState::SignedIn { .. } => {
                self.moved_on(context);
                return Some(Ok(sign_in));
            }
            SignInState::Failed { reason, detail } => Some(How::Failed {
                reason: *reason,
                detail: detail.clone(),
            }),
            SignInState::Cancelled => Some(How::Cancelled),
            SignInState::Unknown | _ => {
                return Some(Err(Error::Call(ClientError::Protocol(
                    "the sign-in is in a state this tug does not know".to_owned(),
                ))));
            }
        };
        self.last = sign_in;
        how.map(|how| Err(self.unfinished(how)))
    }

    /// The sign-in has its answer: no more pastes are taken, and a browser
    /// sign-in says once that its code is being exchanged.
    fn moved_on(&mut self, context: &mut Context) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        browser.reading = false;
        if !browser.exchanging_said {
            browser.exchanging_said = true;
            context.say(&Line::of("Exchanging the code for tokens."));
        }
    }

    /// Submits a pasted line to the server.
    ///
    /// Empty lines are ignored and refused pastes print the server's message.
    /// In both cases, the interactive prompt is shown again.
    async fn paste(
        &mut self,
        text: Secret,
        context: &mut Context,
    ) -> Option<Result<SignIn, Error>> {
        context.answered();
        if text.expose().trim().is_empty() {
            self.prompt(context);
            return None;
        }
        let code = PastedCode { text };
        match self.client.submit_code(self.last.id, &code).await {
            Ok(sign_in) => {
                let ended = self.saw(sign_in, context);
                self.prompt(context);
                ended
            }
            Err(ClientError::Refused(problem)) if problem.code == ErrorCode::PasteRefused => {
                context.say(&Line::new().text(problem.detail.as_ref().unwrap_or(&problem.title)));
                self.prompt(context);
                None
            }
            // The browser came back first, and the next poll says so.
            Err(ClientError::Refused(problem)) if problem.code == ErrorCode::SignInNotWaiting => {
                None
            }
            Err(error) => Some(Err(self.call_failed(error))),
        }
    }

    /// Shows the prompt, on a terminal while the sign-in waits for a paste.
    fn prompt(&self, context: &mut Context) {
        if let Some(browser) = self.browser.as_ref()
            && browser.terminal
            && browser.reading
            && matches!(self.last.state, SignInState::Waiting { .. })
        {
            context.prompt(&Line::of(browser.prompt));
        }
    }

    /// Handles EOF on stdin while waiting for a browser sign-in.
    ///
    /// On an interactive terminal, EOF cancels the sign-in. On a pipe, stdin
    /// reading stops and the command continues waiting for the browser
    /// callback.
    async fn input_ended(&mut self) -> Option<Result<SignIn, Error>> {
        let browser = self.browser.as_mut()?;
        browser.reading = false;
        if browser.terminal {
            Some(Err(self.cancel().await))
        } else {
            None
        }
    }

    /// Cancels the sign-in on the server, with two seconds for the call, and
    /// gives how it ended. A cancel the server did not answer still ends the
    /// command as cancelled: nothing was exchanged, and the server lets the
    /// sign-in time out.
    async fn cancel(&mut self) -> Error {
        let cancelled = timeout(CANCEL_WITHIN, self.client.cancel_sign_in(self.last.id)).await;
        let how = match cancelled {
            Ok(Err(ClientError::NotRunning)) => How::Stopped,
            Ok(Err(ClientError::Refused(problem))) if problem.code == ErrorCode::UnknownSignIn => {
                How::Forgotten
            }
            Ok(Err(ClientError::Refused(problem)))
                if problem.code == ErrorCode::SignInNotWaiting =>
            {
                How::TooLate
            }
            Ok(Ok(()) | Err(_)) | Err(_) => {
                self.last.state = SignInState::Cancelled;
                How::Cancelled
            }
        };
        self.unfinished(how)
    }

    /// A call about the sign-in failed: the server stopped, or forgot it,
    /// or failed in one of the ways every command reports.
    fn call_failed(&self, error: ClientError) -> Error {
        let how = match &error {
            ClientError::NotRunning => How::Stopped,
            ClientError::Refused(problem) if problem.code == ErrorCode::Stopping => How::Stopped,
            ClientError::Refused(problem) if problem.code == ErrorCode::UnknownSignIn => {
                How::Forgotten
            }
            ClientError::NoAnswer
            | ClientError::Refused(_)
            | ClientError::Protocol(_)
            | ClientError::SocketPathTooLong(_)
            | ClientError::Io(_) => return Error::Call(error),
        };
        self.unfinished(how)
    }

    fn unfinished(&self, how: How) -> Error {
        Error::from(Unfinished {
            how,
            command: self.command,
            renewed: self.last.renewed,
            last: Some(self.last.clone()),
        })
    }
}

/// Returns the next pasted line, `None` at EOF, or stays pending when no
/// paste receiver is attached.
async fn next_paste(pastes: &mut Option<mpsc::Receiver<Secret>>) -> Option<Secret> {
    match pastes {
        Some(pastes) => pastes.recv().await,
        None => std::future::pending().await,
    }
}

/// Reads each line of `input` on a thread of its own and hands it on as a
/// paste, so the command can wait for the server, a signal and a line at
/// once. The channel ends when the input does. A read of a terminal cannot
/// be stopped, so the thread is not joined: it ends at the input's end, or
/// with the process. `None` when the thread could not be started, and no
/// line is read.
fn read_pastes(input: Box<dyn BufRead + Send>) -> Option<mpsc::Receiver<Secret>> {
    let (send, receive) = mpsc::channel(READ_AHEAD);
    thread::Builder::new()
        .name("tug-paste".to_owned())
        .spawn(move || read_lines(input, &send))
        .ok()?;
    Some(receive)
}

/// Sends each line of `input`, without its line break, until the input
/// ends, fails, or nobody takes the lines any more. What a person pastes
/// finishes a sign-in, so it is a [`Secret`] from the moment it is read.
fn read_lines(mut input: Box<dyn BufRead + Send>, send: &mpsc::Sender<Secret>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        let paste = Secret::new(text.trim_end_matches(['\n', '\r']));
        if send.blocking_send(paste).is_err() {
            return;
        }
    }
}

/// The three signals that cancel a sign-in. Once taken they stay taken for
/// the life of the process, so the command handles each until it ends.
pub(crate) struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    pub(crate) fn take() -> io::Result<Signals> {
        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// The next of the three.
    pub(crate) async fn recv(&mut self) {
        tokio::select! {
            Some(()) = self.interrupt.recv() => {}
            Some(()) = self.terminate.recv() => {}
            Some(()) = self.hangup.recv() => {}
            else => std::future::pending().await,
        }
    }
}
