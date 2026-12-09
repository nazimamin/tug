//! `tug callback`: manage cross-machine OAuth token sync through
//! `callback.net` (`status`, `login`, `sync`, `logout`).
//!
//! `tug-core` owns `<state_dir>/callback.json` (`0600`), poll-token sign-in
//! tasks, sync passes, and removal tombstones, while this module talks to the
//! server solely through `tug-client`.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout};
use tug_client::{Client, Error as ClientError};
use tug_protocol::{
    CallbackLogin, CallbackLoginState, CallbackLogoutReply, CallbackStatus, CallbackSyncReply,
    CallbackSyncSummary, CallbackUser, ErrorCode, Text,
};

use crate::cli::{
    CallbackAction, CallbackArgs, CallbackLoginArgs, CallbackLogoutArgs, CallbackStatusArgs,
    CallbackSyncArgs,
};
use crate::execute::Context;
use crate::exit::{Error, Exit, shown};
use crate::format::{Ago, Span, counted, millis};
use crate::login::{Signals, browser};
use crate::out::Line;
use crate::server;

/// How often `tug callback login` polls the server for approval status.
const POLL_EVERY: Duration = Duration::from_millis(250);
/// Maximum time spent cancelling a server-owned sign-in after a signal.
const CANCEL_WITHIN: Duration = Duration::from_secs(2);

/// Failures owned by `tug callback`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Taking signal handlers before starting a login failed.
    Signals(io::Error),
    /// The `callback.net` session has expired.
    Expired,
    /// Checking the `callback.net` session returned an upstream error.
    Unreachable(Text),
    /// `tug callback sync` was called while signed out.
    NotSignedIn,
    /// A reconciliation pass returned an error.
    SyncFailed(Text),
    /// The poll-token sign-in failed on the server.
    LoginFailed(Option<Text>),
    /// The poll-token sign-in was cancelled.
    Cancelled,
    /// The server restarted or forgot the poll-token sign-in.
    Forgotten,
    /// The server stopped while following the sign-in.
    Stopped,
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Callback(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::Stopped => Exit::NOT_RUNNING,
            Failure::Signals(_)
            | Failure::Expired
            | Failure::Unreachable(_)
            | Failure::NotSignedIn
            | Failure::SyncFailed(_)
            | Failure::LoginFailed(_)
            | Failure::Cancelled
            | Failure::Forgotten => Exit::FAILURE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::Signals(error) => vec![
                Line::of("tug: cannot take the signals that cancel a sign-in: ")
                    .text(&shown(error)),
            ],
            Failure::Expired => vec![Line::of(
                "tug: the callback.net session has expired. Run: tug callback login",
            )],
            Failure::Unreachable(detail) => {
                vec![Line::of("tug: could not reach callback.net: ").text(detail)]
            }
            Failure::NotSignedIn => vec![Line::of(
                "tug: not signed in to callback.net. Run: tug callback login",
            )],
            Failure::SyncFailed(detail) => {
                vec![Line::of("tug: callback.net sync failed: ").text(detail)]
            }
            Failure::LoginFailed(Some(detail)) => {
                vec![Line::of("tug: callback.net sign-in failed: ").text(detail)]
            }
            Failure::LoginFailed(None) => vec![Line::of("tug: callback.net sign-in failed.")],
            Failure::Cancelled => vec![Line::of("tug: the callback.net sign-in was cancelled.")],
            Failure::Forgotten => vec![Line::of(
                "tug: the server no longer knows this sign-in. Run tug callback login again.",
            )],
            Failure::Stopped => vec![Line::of(
                "tug: the server stopped during the callback.net sign-in.",
            )],
        }
    }
}

/// Runs `tug callback [status|login|sync|logout]`.
pub(crate) async fn run(args: &CallbackArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => run_status(&args.status, context).await,
        Some(CallbackAction::Status(status)) => run_status(status, context).await,
        Some(CallbackAction::Login(login)) => run_login(login, context).await,
        Some(CallbackAction::Sync(sync)) => run_sync(sync, context).await,
        Some(CallbackAction::Logout(logout)) => run_logout(logout, context).await,
    }
}

async fn run_status(args: &CallbackStatusArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let status = client.callback_status().await?;
    if args.json {
        context.print_json(&status)?;
        return Ok(Exit::SUCCESS);
    }
    print_status(&status, millis(context.now()), context)?;
    Ok(Exit::SUCCESS)
}

fn print_status(status: &CallbackStatus, now: i64, context: &mut Context) -> Result<(), Error> {
    if status.expired {
        return Err(Failure::Expired.into());
    }
    if let Some(error) = &status.error {
        return Err(Failure::Unreachable(error.clone()).into());
    }
    if !status.signed_in {
        context.print(&Line::of(
            "Not signed in to callback.net. Sign in with: tug callback login",
        ));
        return Ok(());
    }
    context.print(&signed_in_line(
        "Signed in to callback.net",
        status.user.as_ref(),
    ));
    context.print(&sync_summary_line(&status.sync, now));
    Ok(())
}

fn sync_summary_line(sync: &CallbackSyncSummary, now: i64) -> Line {
    let mut line = Line::of("Sync: ")
        .then(counted(u64::from(sync.rows), "account", "accounts"))
        .word(" in the store");
    if let Some(at) = sync.last_sync_at {
        line = line.word(", last pass ").shown(Ago(now - at.unix_millis()));
    }
    if sync.sign_in_needed > 0 {
        line = line
            .word(", ")
            .shown(sync.sign_in_needed)
            .word(" need sign-in");
    }
    if sync.pending_removals > 0 {
        line = line.word(", ").then(counted(
            u64::from(sync.pending_removals),
            "pending removal",
            "pending removals",
        ));
    }
    if let Some(err) = &sync.last_error {
        line = line.word("; last error: ").text(err);
    }
    line.word(".")
}

async fn run_sync(args: &CallbackSyncArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let reply = client.callback_sync().await?;
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    if !reply.signed_in {
        return Err(Failure::NotSignedIn.into());
    }
    if let Some(error) = &reply.last_error {
        return Err(Failure::SyncFailed(error.clone()).into());
    }
    context.print(&format_sync_reply(&reply));
    Ok(Exit::SUCCESS)
}

fn format_sync_reply(reply: &CallbackSyncReply) -> Line {
    let changes = [
        (reply.adopted, "adopted"),
        (reply.pushed, "pushed"),
        (reply.created, "created"),
        (reply.added, "added"),
        (reply.evicted, "evicted"),
        (reply.expired, "expired"),
        (reply.emptied, "emptied"),
    ];
    let parts: Vec<Line> = changes
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| Line::new().shown(count).word(" ").word(label))
        .collect();
    let base = Line::of("Synced with callback.net: ")
        .then(counted(u64::from(reply.rows), "account", "accounts"))
        .word(" in the store");
    if parts.is_empty() {
        base.word(" (up to date).")
    } else {
        base.word(" (").then(Line::join(parts, ", ")).word(").")
    }
}

async fn run_logout(args: &CallbackLogoutArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let reply = client.callback_logout().await?;
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    print_logout(&reply, context);
    Ok(Exit::SUCCESS)
}

fn print_logout(reply: &CallbackLogoutReply, context: &mut Context) {
    let line = if !reply.was_signed_in {
        Line::of("Not signed in to callback.net.")
    } else if reply.revoked {
        Line::of("Signed out of callback.net.")
    } else {
        Line::of(
            "Signed out of callback.net locally (upstream token could not be revoked; it expires \
             on its own).",
        )
    };
    context.print(&line);
}

async fn run_login(args: &CallbackLoginArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let signals = Signals::take().map_err(Failure::Signals)?;
    let started = client.callback_login(args.force).await?;
    if started.state == CallbackLoginState::AlreadySignedIn {
        if args.json {
            context.print_json(&started)?;
        } else {
            context.print(&signed_in_line(
                "Already signed in to callback.net",
                started.user.as_ref(),
            ));
            context.print(&Line::of(
                "Run `tug callback logout` first, or pass --force to sign in again.",
            ));
        }
        return Ok(Exit::SUCCESS);
    }
    let opener = show_login_link(&started, args.no_browser, context)?;
    let finished = follow_login(&client, started, opener, signals, context).await;
    finish_login(finished, args.json, context)
}

enum LoginOutcome {
    Succeeded(CallbackLogin),
    Failed {
        last: Option<CallbackLogin>,
        error: Error,
    },
}

fn finish_login(outcome: LoginOutcome, json: bool, context: &mut Context) -> Result<Exit, Error> {
    match outcome {
        LoginOutcome::Succeeded(login) => {
            if json {
                context.print_json(&login)?;
            } else {
                context.print(&signed_in_line(
                    "Signed in to callback.net",
                    login.user.as_ref(),
                ));
            }
            Ok(Exit::SUCCESS)
        }
        LoginOutcome::Failed { last, error } => {
            if json && let Some(last) = last {
                context.print_json(&last)?;
            }
            Err(error)
        }
    }
}

fn show_login_link(
    started: &CallbackLogin,
    no_browser: bool,
    context: &mut Context,
) -> Result<Option<browser::Opener>, Error> {
    let Some(link) = started.url.as_ref() else {
        return Ok(None);
    };
    context.say(&Line::of("Open this link to sign in to callback.net:"));
    context.say(&Line::new());
    context.say(&Line::of("  ").text(&Text::new(link.expose())));
    context.say(&Line::new());
    let wait_line = match started.expires_at {
        Some(expires_at) => {
            let left = expires_at.unix_millis() - millis(context.now());
            if left > 0 {
                Line::of("Waiting for approval (link good for ")
                    .shown(Span(left))
                    .word("; Ctrl-C to cancel)...")
            } else {
                Line::of("Waiting for approval (Ctrl-C to cancel)...")
            }
        }
        None => Line::of("Waiting for approval (Ctrl-C to cancel)..."),
    };
    context.say(&wait_line);
    if no_browser || crate::osc::is_remote_session(context) {
        return Ok(None);
    }
    Ok(browser::open(link, context))
}

enum Event {
    Poll,
    Signal,
    Opened(io::Result<ExitStatus>),
}

async fn next_event(
    ticks: &mut Interval,
    signals: &mut Signals,
    opener: &mut Option<browser::Opener>,
) -> Event {
    tokio::select! {
        _ = ticks.tick() => Event::Poll,
        () = signals.recv() => Event::Signal,
        ended = browser::ended(opener) => Event::Opened(ended),
    }
}

async fn follow_login(
    client: &Client,
    initial: CallbackLogin,
    mut opener: Option<browser::Opener>,
    mut signals: Signals,
    context: &mut Context,
) -> LoginOutcome {
    if let Some(done) = check_login_state(initial.clone()) {
        return done;
    }
    let id = initial.id;
    let mut last = initial;
    let mut ticks = interval_at(Instant::now() + POLL_EVERY, POLL_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        match next_event(&mut ticks, &mut signals, &mut opener).await {
            Event::Poll => match client.callback_login_status(id).await {
                Ok(current) => {
                    last = current.clone();
                    if let Some(done) = check_login_state(current) {
                        return done;
                    }
                }
                Err(error) => {
                    return LoginOutcome::Failed {
                        last: Some(last),
                        error: poll_error(error),
                    };
                }
            },
            Event::Signal => {
                let _ = timeout(CANCEL_WITHIN, client.callback_login_cancel(id)).await;
                last.state = CallbackLoginState::Cancelled;
                return LoginOutcome::Failed {
                    last: Some(last),
                    error: Failure::Cancelled.into(),
                };
            }
            Event::Opened(ended) => {
                opener = None;
                browser::report(ended, context);
            }
        }
    }
}

fn check_login_state(login: CallbackLogin) -> Option<LoginOutcome> {
    match login.state {
        CallbackLoginState::Waiting => None,
        CallbackLoginState::Succeeded | CallbackLoginState::AlreadySignedIn => {
            Some(LoginOutcome::Succeeded(login))
        }
        CallbackLoginState::Failed => {
            let error = Failure::LoginFailed(login.error.clone()).into();
            Some(LoginOutcome::Failed {
                last: Some(login),
                error,
            })
        }
        CallbackLoginState::Cancelled => Some(LoginOutcome::Failed {
            last: Some(login),
            error: Failure::Cancelled.into(),
        }),
        CallbackLoginState::Unknown | _ => Some(LoginOutcome::Failed {
            last: Some(login),
            error: Error::Call(ClientError::Protocol(
                "the callback sign-in is in a state this tug does not know".to_owned(),
            )),
        }),
    }
}

fn poll_error(error: ClientError) -> Error {
    match &error {
        ClientError::NotRunning => Failure::Stopped.into(),
        ClientError::Refused(problem) if problem.code == ErrorCode::Stopping => {
            Failure::Stopped.into()
        }
        ClientError::Refused(problem) if problem.code == ErrorCode::UnknownCallbackLogin => {
            Failure::Forgotten.into()
        }
        ClientError::NoAnswer
        | ClientError::Refused(_)
        | ClientError::Protocol(_)
        | ClientError::SocketPathTooLong(_)
        | ClientError::Io(_) => Error::Call(error),
    }
}

/// Formats `prefix` with `as <user>.` when a user profile is present.
fn signed_in_line(prefix: &'static str, user: Option<&CallbackUser>) -> Line {
    let Some(user) = user else {
        return Line::of(prefix).word(".");
    };
    let who = match (&user.email, &user.name, &user.id) {
        (Some(email), Some(name), _) if email != name => {
            Line::new().text(name).word(" <").text(email).word(">")
        }
        (Some(email), _, _) => Line::new().text(email),
        (None, Some(name), _) => Line::new().text(name),
        (None, None, Some(id)) => Line::new().text(id),
        (None, None, None) => return Line::of(prefix).word("."),
    };
    Line::of(prefix).word(" as ").then(who).word(".")
}
