//! How a command ends: the fixed exit codes, the failures several commands
//! share with what each prints, and one variant for each command's own
//! failures, which its file keeps with their lines and their exit.

use std::fmt;
use std::process::ExitCode;

use tug_client::Error as ClientError;
use tug_protocol::{ErrorCode, Problem, SocketPathTooLong, Text};

use crate::out::Line;
use crate::{
    accounts, alias, callback, dashboard, distribute, env, hook, import, login, probe, rules_cmd,
    run, service, session_ref, setup, skill, threshold, warmup,
};

/// Exit status returned by `tug` CLI commands.
///
/// Tug uses five standard exit codes (`0` through `4`). Wrapper commands such
/// as `tug claude` and `tug codex` may also propagate the child process's exit
/// code (or `128 + signal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Exit(u8);

impl Exit {
    /// Command succeeded (`0`).
    pub const SUCCESS: Exit = Exit(0);
    /// Command failed (`1`).
    pub const FAILURE: Exit = Exit(1);
    /// Invalid command-line arguments or usage (`2`).
    pub const USAGE: Exit = Exit(2);
    /// Local `tug serve` instance is not running (`3`).
    pub const NOT_RUNNING: Exit = Exit(3);
    /// Request was refused due to a conflict such as a duplicate name, held
    /// lock, or cordoned account (`4`).
    pub const CONFLICT: Exit = Exit(4);

    /// Returns the numeric exit code passed to the operating system.
    #[must_use]
    pub fn code(self) -> u8 {
        self.0
    }

    /// Maps a child process's exit status or terminating signal to an [`Exit`].
    ///
    /// Uses the child's exit code directly, or `128 + signal` following shell
    /// convention when killed by a signal.
    pub(crate) fn of_child(code: Option<i32>, signal: Option<i32>) -> Exit {
        let shell = signal.and_then(|signal| signal.checked_add(128));
        code.or(shell)
            .and_then(|code| u8::try_from(code).ok())
            .map_or(Exit::FAILURE, Exit)
    }

    /// Maps a server refusal [`ErrorCode`] to its CLI exit code.
    ///
    /// Conflicts exit `4`, a stopping server exits `3`, invalid names or rules
    /// exit `2`, and all other refusals exit `1`.
    pub(crate) fn of_refusal(code: ErrorCode) -> Exit {
        if CONFLICTS.contains(&code) {
            Exit::CONFLICT
        } else if code == ErrorCode::Stopping {
            Exit::NOT_RUNNING
        } else if code == ErrorCode::InvalidName || code == ErrorCode::InvalidRule {
            Exit::USAGE
        } else {
            Exit::FAILURE
        }
    }
}

/// The refusals that are a conflict, and exit 4.
const CONFLICTS: [ErrorCode; 12] = [
    ErrorCode::NameTaken,
    ErrorCode::AccountExists,
    ErrorCode::ConfigLocked,
    ErrorCode::TooManySignIns,
    ErrorCode::SignInNotWaiting,
    ErrorCode::ConfigTableExists,
    ErrorCode::AccountCordoned,
    ErrorCode::RuleOverlap,
    ErrorCode::IncompatibleRule,
    ErrorCode::ResetHeld,
    ErrorCode::ResetDeclined,
    ErrorCode::NotApiKeyAccount,
];

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> ExitCode {
        ExitCode::from(exit.0)
    }
}

/// One of several accounts a word names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) name: Text,
    pub(crate) organization: Option<Text>,
    pub(crate) id: u64,
}

/// Why a command could not do what it was asked. Each prints its lines and
/// exits with its code.
#[derive(Debug)]
pub(crate) enum Error {
    /// `--mitm` and `--no-mitm` together, for `tug claude` and `tug env`.
    BothModes,
    /// `serve` was handed to this crate, which cannot run it.
    Serve,
    /// `tui` was handed to this crate, which cannot run it.
    Tui,
    /// No path names the state folder, so the server's socket cannot be
    /// found.
    NoStateDir(tug_config::Error),
    /// The server named a client mode this build does not know.
    Mode,
    /// A control API call to the server failed.
    Call(ClientError),
    /// No account is named by the word given.
    NoAccount {
        /// The word.
        query: Text,
        /// Every account's name.
        known: Vec<Text>,
    },
    /// Several accounts are named by the word given.
    Ambiguous {
        /// The word.
        query: Text,
        /// The accounts it names.
        accounts: Vec<Candidate>,
    },
    /// A name no account may have, given for an account.
    InvalidName(Text),
    /// The config file could not be found, read, checked or written by the
    /// command itself, with the server down: the file's path when one names
    /// it, and why.
    Config {
        path: Option<Text>,
        error: Box<tug_config::Error>,
    },
    /// The server refused a change or a reload because the config file
    /// fails its check: the file's path and the fault in the server's full
    /// words, when its settings could be read, else the problem's detail.
    ConfigInvalid {
        path: Option<Text>,
        fault: Option<Text>,
    },
    /// Another program held the config file's lock for 5 seconds. The lock
    /// file, when known.
    LockHeld(Option<Text>),
    /// A reply could not be written as JSON.
    Json(serde_json::Error),
    /// Work handed to another thread ended without its result.
    Stopped,
    /// `tug claude`'s own.
    Run(run::Failure),
    /// `tug env`'s own.
    Env(env::Failure),
    /// `tug threshold`'s arguments are not a form it takes.
    Threshold(threshold::Usage),
    /// `tug probe`'s arguments are not a form it takes.
    Probe(probe::Usage),
    /// `tug warmup`'s arguments are not a form it takes.
    Warmup(warmup::Usage),
    /// `tug distribute`'s arguments are not a form it takes.
    Distribute(distribute::Usage),
    /// `tug accounts`'s own.
    Accounts(accounts::Failure),
    /// `tug login`'s own, and a sign-in `tug import claude-code` follows.
    Login(login::Failure),
    /// `tug import claude-code` or `tug import codex` found no login it could send.
    Import(import::Refusal),
    /// `tug service` failed.
    Service(service::Failure),
    /// `tug alias` failed.
    Alias(alias::Failure),
    /// `tug skill` failed.
    Skill(skill::Failure),
    /// `tug hook` install/uninstall/print failed.
    Hook(hook::install::Failure),
    /// Session selector, model pattern, or rule flag error.
    Session(session_ref::Failure),
    /// `tug rules` argument validation error.
    Rule(rules_cmd::Failure),
    /// `tug callback` failed.
    Callback(callback::Failure),
    /// `tug dashboard` failed.
    Dashboard(dashboard::Failure),
    /// `tug setup` failed or was cancelled.
    Setup(setup::Failure),
}

impl From<ClientError> for Error {
    fn from(error: ClientError) -> Error {
        Error::Call(error)
    }
}

impl Error {
    /// The code the command exits with.
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Error::BothModes | Error::InvalidName(_) => Exit::USAGE,
            Error::LockHeld(_) => Exit::CONFLICT,
            Error::Call(error) => call_exit(error),
            Error::Run(failure) => failure.exit(),
            Error::Env(failure) => failure.exit(),
            Error::Threshold(usage) => usage.exit(),
            Error::Probe(usage) => usage.exit(),
            Error::Warmup(usage) => usage.exit(),
            Error::Distribute(usage) => usage.exit(),
            Error::Accounts(failure) => failure.exit(),
            Error::Login(failure) => failure.exit(),
            Error::Import(refusal) => refusal.exit(),
            Error::Service(failure) => failure.exit(),
            Error::Alias(failure) => failure.exit(),
            Error::Skill(failure) => failure.exit(),
            Error::Hook(failure) => failure.exit(),
            Error::Session(failure) => failure.exit(),
            Error::Rule(failure) => failure.exit(),
            Error::Callback(failure) => failure.exit(),
            Error::Dashboard(failure) => failure.exit(),
            Error::Setup(failure) => failure.exit(),
            Error::Serve
            | Error::Tui
            | Error::NoStateDir(_)
            | Error::Mode
            | Error::NoAccount { .. }
            | Error::Ambiguous { .. }
            | Error::Config { .. }
            | Error::ConfigInvalid { .. }
            | Error::Json(_)
            | Error::Stopped => Exit::FAILURE,
        }
    }

    /// What the command prints to standard error, one line each.
    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Error::Call(error) => call_lines(error),
            Error::NoAccount { query, known } => no_account(query, known),
            Error::Ambiguous { query, accounts } => ambiguous(query, accounts),
            Error::LockHeld(path) => lock_held(path.as_ref()),
            // `tug claude`, `tug codex`, and `tug env` share the same refusal line.
            Error::BothModes => vec![Line::of("tug: choose either --mitm or --no-mitm")],
            Error::Serve => vec![Line::of("tug: this program cannot run `tug serve`")],
            Error::Tui => vec![Line::of("tug: this program cannot run `tug tui`")],
            Error::NoStateDir(error) => vec![Line::of("tug: ").text(&shown(error))],
            Error::Mode => vec![Line::of(
                "tug: the server's client mode is not one this tug knows; tug and the server may \
                 be different versions",
            )],
            Error::InvalidName(name) => vec![
                Line::of("tug: \"")
                    .text(name)
                    .word("\" is not a name an account may have: ")
                    .text(&name_rule()),
            ],
            Error::Config { path, error } => vec![config_line(path.as_ref(), error)],
            Error::ConfigInvalid { path, fault } => {
                vec![fault_line(path.as_ref(), fault.as_ref())]
            }
            Error::Json(error) => {
                vec![Line::of("tug: the reply could not be written as JSON: ").text(&shown(error))]
            }
            Error::Stopped => vec![Line::of("tug: the work stopped before it was done")],
            Error::Run(failure) => failure.lines(),
            Error::Env(failure) => failure.lines(),
            Error::Threshold(usage) => usage.lines(),
            Error::Probe(usage) => usage.lines(),
            Error::Warmup(usage) => usage.lines(),
            Error::Distribute(usage) => usage.lines(),
            Error::Accounts(failure) => failure.lines(),
            Error::Login(failure) => failure.lines(),
            Error::Import(refusal) => refusal.lines(),
            Error::Service(failure) => failure.lines(),
            Error::Alias(failure) => failure.lines(),
            Error::Skill(failure) => failure.lines(),
            Error::Hook(failure) => failure.lines(),
            Error::Session(failure) => failure.lines(),
            Error::Rule(failure) => failure.lines(),
            Error::Callback(failure) => failure.lines(),
            Error::Dashboard(failure) => failure.lines(),
            Error::Setup(failure) => failure.lines(),
        }
    }
}

/// The line after a failure that the server's absence explains.
pub(crate) const START_IT: &str = "Start it with: tug serve";

/// An error's message as text that is safe to print: it can name a path or
/// carry the system's reason.
pub(crate) fn shown(error: &impl fmt::Display) -> Text {
    Text::new(&error.to_string())
}

fn call_exit(error: &ClientError) -> Exit {
    match error {
        ClientError::NotRunning => Exit::NOT_RUNNING,
        ClientError::Refused(problem) => Exit::of_refusal(problem.code),
        ClientError::NoAnswer
        | ClientError::Protocol(_)
        | ClientError::SocketPathTooLong(_)
        | ClientError::Io(_) => Exit::FAILURE,
    }
}

/// The lines of a failed call.
fn call_lines(error: &ClientError) -> Vec<Line> {
    match error {
        ClientError::NotRunning => vec![
            Line::of("tug: the server is not running."),
            Line::of(START_IT),
        ],
        ClientError::NoAnswer => vec![
            Line::of("tug: the server took the request and did not answer within 5 seconds."),
            Line::of(
                "It may be overloaded or stalled. The terminal that runs tug serve shows its log.",
            ),
        ],
        ClientError::Refused(problem) => refused(problem),
        ClientError::Protocol(_) => vec![Line::of(
            "tug: the server's reply is not one this tug understands. tug and the server may be \
             different versions.",
        )],
        // What `tug serve` says when it cannot listen on the same path.
        ClientError::SocketPathTooLong(too_long) => vec![
            Line::of("tug: ")
                .text(&shown(too_long))
                .word("; ")
                .word(SocketPathTooLong::ADVICE),
        ],
        ClientError::Io(error) => {
            vec![Line::of("tug: cannot reach the server's socket: ").text(&shown(error))]
        }
    }
}

/// What follows the new name in the refusal of a rename onto a table the
/// config file still holds.
pub(crate) const TABLE_LEFT: &str = "left by an account removed before, so nothing was renamed. Take the \
                          table out of the file, or choose another name.";

/// Formats a server refusal for stderr.
///
/// Frequently encountered error codes use tailored user-facing messages. Every
/// other code renders as `tug: <title> (<detail>)` from the problem document.
fn refused(problem: &Problem) -> Vec<Line> {
    let detail = problem.detail.as_ref();
    match problem.code {
        ErrorCode::ConfigInvalid => vec![fault_line(None, detail)],
        ErrorCode::ConfigLocked => {
            let mut lines = vec![Line::of(
                "tug: another program holds the config file's lock, so nothing was changed.",
            )];
            lines.extend(detail.map(|path| Line::of("The lock file is ").text(path).word(".")));
            lines
        }
        ErrorCode::ConfigTableExists => vec![
            Line::of("tug: the config file still has a table under the new name, ")
                .word(TABLE_LEFT),
        ],
        // A server whose check of a name is stricter than this tug's.
        ErrorCode::InvalidName => {
            vec![Line::of("tug: the name is not one an account may have: ").text(&name_rule())]
        }
        ErrorCode::NotApiKeyAccount => vec![Line::of(
            "tug: that account uses OAuth, not an API key; sign in again with tug login.",
        )],
        ErrorCode::InvalidApiTarget
        | ErrorCode::ProviderMismatch
        | ErrorCode::UpstreamFailed
        | ErrorCode::CallbackError => {
            vec![match detail {
                Some(detail) => Line::of("tug: ").text(detail),
                None => Line::of("tug: ").text(&problem.title),
            }]
        }
        ErrorCode::BadRequest
        | ErrorCode::NotFound
        | ErrorCode::MethodNotAllowed
        | ErrorCode::InvalidCredential
        | ErrorCode::NameTaken
        | ErrorCode::AccountExists
        | ErrorCode::UnknownLaunch
        | ErrorCode::NotSaved
        | ErrorCode::Stopping
        | ErrorCode::Internal
        | ErrorCode::UnknownAccount
        | ErrorCode::UnknownSignIn
        | ErrorCode::SignInNotWaiting
        | ErrorCode::TooManySignIns
        | ErrorCode::PasteRefused
        | ErrorCode::InvalidSetting
        | ErrorCode::ConfigChanged
        | ErrorCode::ConfigNotWritten
        | ErrorCode::AccountCordoned
        | ErrorCode::RuleOverlap
        | ErrorCode::UnknownRule
        | ErrorCode::IncompatibleRule
        | ErrorCode::UnknownProfile
        | ErrorCode::UnknownSession
        | ErrorCode::InvalidRule
        | ErrorCode::ResetHeld
        | ErrorCode::ResetDeclined
        | ErrorCode::ResetUncertain
        | ErrorCode::ApiKeyProviderUnsupported
        | ErrorCode::UnknownCallbackLogin
        | ErrorCode::Unauthorized
        | ErrorCode::Forbidden
        | ErrorCode::TooManyStreams
        | ErrorCode::Unknown
        | _ => {
            let line = Line::of("tug: ").text(&problem.title);
            vec![match detail {
                Some(detail) => line.word(" (").text(detail).word(")"),
                None => line,
            }]
        }
    }
}

/// What a name must be, in the domain's words.
fn name_rule() -> Text {
    Text::new(&tug_domain::Error::InvalidName.to_string())
}

/// `tug: the config file <path> does not pass its check: <fault>`, as much
/// of it as is known.
fn fault_line(path: Option<&Text>, fault: Option<&Text>) -> Line {
    let line = Line::of("tug: the config file ");
    let line = match path {
        Some(path) => line.text(path).word(" "),
        None => line,
    };
    let line = line.word("does not pass its check");
    match fault {
        Some(fault) => line.word(": ").text(fault),
        None => line.word("."),
    }
}

/// Formats a config file error produced locally while the server is down.
///
/// Validation failures include the config path in the same format `tug serve`
/// uses, while I/O and path errors already carry their own context. Uses
/// [`tug_config::Error::full`] because the message is printed directly to the
/// operator's terminal rather than shared logs.
pub(crate) fn config_line(path: Option<&Text>, error: &tug_config::Error) -> Line {
    use tug_config::Error as Config;
    let full = Text::new(&error.full().to_string());
    match error {
        Config::Syntax { .. }
        | Config::UnknownKey { .. }
        | Config::Invalid { .. }
        | Config::Refused { .. }
        | Config::SpacedName { .. }
        | Config::RuleInvalid { .. }
        | Config::NotLoopback { .. }
        | Config::TestingOff { .. }
        | Config::AccountExists { .. } => fault_line(path, Some(&full)),
        Config::Changed { .. }
        | Config::Lock { .. }
        | Config::LockHeld { .. }
        | Config::Read { .. }
        | Config::Write { .. }
        | Config::NotText { .. }
        | Config::NoPath
        | Config::NoStateDir => Line::of("tug: ").text(&full),
    }
}

/// Formats the message when no account matches `query`.
fn no_account(query: &Text, known: &[Text]) -> Vec<Line> {
    let mut lines = vec![
        Line::of("tug: no account is named \"")
            .text(query)
            .word("\"."),
    ];
    if known.is_empty() {
        lines.push(Line::of(
            "There are no accounts. Run tug setup (or tug login) to add one.",
        ));
        return lines;
    }
    lines.push(Line::of("Known accounts:"));
    lines.extend(known.iter().map(|name| Line::of("  ").text(name)));
    lines
}

/// Formats the message when `query` matches multiple accounts.
fn ambiguous(query: &Text, accounts: &[Candidate]) -> Vec<Line> {
    let mut lines = vec![
        Line::of("tug: \"")
            .text(query)
            .word("\" names ")
            .shown(accounts.len())
            .word(" accounts. Narrow it with --org <name or UUID>, or use an ID:"),
    ];
    for candidate in accounts {
        let line = Line::of("  ").text(&candidate.name).word("  (");
        let line = match &candidate.organization {
            Some(organization) => line.word("org: ").text(organization).word(", "),
            None => line,
        };
        lines.push(line.word("ID ").shown(candidate.id).word(")"));
    }
    lines
}

/// Formats the error shown when another process holds the config lock for 5 seconds.
fn lock_held(path: Option<&Text>) -> Vec<Line> {
    let mut lines = vec![Line::of(
        "tug: another program has held the config file's lock for 5 seconds, so nothing was \
         changed.",
    )];
    if let Some(path) = path {
        lines.push(Line::of("The lock file is ").text(path).word("."));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_ends_with_its_code_or_128_plus_the_signal_that_killed_it() {
        assert_eq!(Exit::of_child(Some(0), None), Exit::SUCCESS);
        assert_eq!(Exit::of_child(Some(7), None).code(), 7);
        assert_eq!(Exit::of_child(None, Some(15)).code(), 143);
        assert_eq!(Exit::of_child(None, Some(9)).code(), 137);
        assert_eq!(Exit::of_child(None, None), Exit::FAILURE);
        assert_eq!(Exit::of_child(Some(300), None), Exit::FAILURE);
    }

    #[test]
    fn the_server_down_is_3_wrong_usage_is_2_and_a_conflict_is_4() {
        let refusal = |code| Error::Call(ClientError::Refused(Problem::new(code, None)));
        let cases = [
            (Error::Run(run::Failure::NotRunning), 3),
            (Error::Run(run::Failure::StoppedBeforeLaunch), 3),
            (Error::Call(ClientError::NotRunning), 3),
            (Error::Env(env::Failure::PortUnknown), 3),
            (Error::BothModes, 2),
            (refusal(ErrorCode::InvalidName), 2),
            (Error::Threshold(threshold::Usage::Form), 2),
            (Error::Run(run::Failure::NoClaude), 1),
            (Error::Call(ClientError::NoAnswer), 1),
            (Error::LockHeld(None), 4),
            // A server that is stopping is as good as down.
            (refusal(ErrorCode::Stopping), 3),
            (refusal(ErrorCode::UnknownAccount), 1),
            (refusal(ErrorCode::ConfigInvalid), 1),
            (refusal(ErrorCode::NotSaved), 1),
            (refusal(ErrorCode::Unknown), 1),
        ];
        for (error, code) in cases {
            assert_eq!(error.exit().code(), code, "{error:?}");
        }
        // Conflict error codes all map to Exit::CONFLICT.
        for code in CONFLICTS {
            assert_eq!(refusal(code).exit(), Exit::CONFLICT, "{code}");
        }
    }

    #[test]
    fn a_held_lock_and_a_file_that_fails_its_check_have_sentences_of_their_own() {
        // A refusal a person meets often is said in the command's own words,
        // and never as the problem's title, which is written for programs. A
        // held lock reaches a person this way only from a route that does not
        // wait it out, and a fault without its words from a server that gave
        // none.
        let lock = "/Users/ada/.config/tug/config.toml.lock";
        let lines = |code, detail: Option<&str>| -> Vec<String> {
            let problem = Problem::new(code, detail.map(Text::new));
            Error::Call(ClientError::Refused(problem))
                .lines()
                .iter()
                .map(|line| line.render(false))
                .collect()
        };
        assert_eq!(
            lines(ErrorCode::ConfigLocked, Some(lock)),
            [
                "tug: another program holds the config file's lock, so nothing was changed."
                    .to_owned(),
                format!("The lock file is {lock}."),
            ]
        );
        assert_eq!(
            lines(ErrorCode::ConfigInvalid, None),
            ["tug: the config file does not pass its check."]
        );
        assert_eq!(
            lines(ErrorCode::ConfigTableExists, None),
            [
                "tug: the config file still has a table under the new name, left by an account \
                 removed before, so nothing was renamed. Take the table out of the file, or \
                 choose another name."
            ]
        );
    }
}
