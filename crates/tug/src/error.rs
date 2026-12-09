//! Top-level error types for `tug` runtime initialization and `tug serve`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Failure starting or configuring `tug serve` or the Tokio runtime.
///
/// Formatted messages name the failing file or setting along with corrective
/// guidance. No variant stores tokens, keys, email addresses, prompt/reply
/// text, or raw contents from a seed file.
#[derive(Debug)]
pub enum Error {
    /// Failed to resolve the config file or state directory path.
    Paths(tug_config::Error),
    /// Neither `CLAUDE_CONFIG_DIR` nor `HOME` is set to locate Claude Code's
    /// config directory.
    NoClaudeConfigDir,
    /// Failed to read or validate `config.toml`.
    Config(tug_config::Error),
    /// Another `tug serve` instance already holds the state directory lock.
    Locked {
        /// Path to the locked state directory.
        dir: PathBuf,
        /// Process ID recorded in the lock file, when available.
        pid: Option<u32>,
    },
    /// Group or world permission bits are set on the state directory.
    ///
    /// Refused before opening credentials or binding the Unix control socket.
    FolderOpen {
        /// Path to the state directory.
        path: PathBuf,
        /// Observed Unix permission bits.
        mode: u32,
    },
    /// Opening, reading, or writing the persistent store failed.
    Store(tug_store::Error),
    /// Loading or validating the JSON seed file configured by `test.seed`
    /// failed.
    Seed {
        /// Path to the seed file.
        path: PathBuf,
        /// Specific validation or read error.
        fault: SeedFault,
    },
    /// Initializing `tug-core` failed.
    Core(tug_core::Error),
    /// An upstream URL cannot be converted into a valid connector origin.
    Upstream(tug_core::net::Error),
    /// Preparing the MITM certificate chain or binding the proxy listener
    /// failed.
    Proxy(tug_proxy::Error),
    /// Removing a stale Unix socket file left by an earlier server failed.
    StaleSocket {
        /// Path to the stale socket file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Binding the Unix or TCP control API listener failed.
    Api(tug_api::Error),
    /// Opening or setting `0600` permissions on the `--activity-log` file
    /// failed.
    ActivityLog {
        /// Path to the activity log file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// A compiled-in provider endpoint constant failed to parse (indicates a
    /// bug in Tug).
    Builtin(&'static str),
    /// `TUG_LOG` contains an unrecognized log level.
    LogLevel,
    /// `TUG_HOST` is not a valid IPv4 or IPv6 address.
    BindHost,
    /// `--control` is not a valid `HOST:PORT` socket address.
    ControlAddress,
    /// Installing the global tracing subscriber failed because one is already
    /// installed in this process.
    Log,
    /// Registering Unix shutdown signal handlers failed.
    Signals(io::Error),
    /// Building the multi-threaded Tokio runtime failed.
    Runtime(io::Error),
    /// A blocking startup or shutdown task failed to complete (panicked or was
    /// cancelled during runtime teardown).
    Unfinished(&'static str),
}

/// Specific reason a `test.seed` JSON file was rejected.
///
/// Variants never echo raw values from the seed file so credentials cannot
/// leak into error output.
#[derive(Debug)]
pub enum SeedFault {
    /// Reading the seed file from disk failed.
    Read(io::Error),
    /// The file is not valid seed JSON at the given 1-based line and column.
    Syntax {
        /// 1-based line number.
        line: usize,
        /// 1-based column number.
        column: usize,
    },
    /// The seed declares a schema version not supported by this build.
    Version(u32),
    /// An account entry failed domain or credential validation.
    Account {
        /// 1-based index of the account in `Seed::accounts`.
        place: usize,
        /// Static description completing `"its account number N has <problem>"`.
        problem: &'static str,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Paths(error) => write!(f, "{error}"),
            Error::NoClaudeConfigDir => f.write_str(
                "no path names Claude Code's config folder: CLAUDE_CONFIG_DIR and HOME are both \
                 unset",
            ),
            // The safe form: the start's error line goes where the log goes.
            Error::Config(error) => {
                write!(f, "the config file cannot be used: {}", error.safe())
            }
            Error::Locked { dir, pid } => {
                let holder = pid
                    .map(|pid| format!(" (process {pid})"))
                    .unwrap_or_default();
                write!(
                    f,
                    "another `tug serve`{holder} has the state folder {}; stop it first, or set \
                     TUG_STATE_DIR to another folder",
                    dir.display()
                )
            }
            Error::FolderOpen { path, mode } => folder_open(f, path, *mode),
            Error::Store(error) => write!(f, "the state folder cannot be used: {error}"),
            Error::Seed { path, fault } => {
                write!(
                    f,
                    "the seed file {} cannot be used: {fault}",
                    path.display()
                )
            }
            Error::Core(error) => write!(f, "the pool cannot start: {error}"),
            Error::Upstream(error) => write!(f, "{error}"),
            Error::Proxy(error) => write!(f, "the proxy cannot start: {error}"),
            Error::StaleSocket { path, source } => write!(
                f,
                "the socket file {path:?}, which a stopped server left, cannot be removed: \
                 {source}; remove it by hand"
            ),
            Error::Api(error) => api(f, error),
            Error::Builtin(name) => write!(
                f,
                "the built-in address `{name}` cannot be read; this is a bug in Tug"
            ),
            Error::LogLevel => {
                f.write_str("TUG_LOG must name a level: off, error, warn, info, debug or trace")
            }
            Error::BindHost => f.write_str("TUG_HOST must be an IPv4 or IPv6 address"),
            Error::ControlAddress => {
                f.write_str("--control must be a HOST:PORT socket address (such as 127.0.0.1:3458)")
            }
            Error::Log => f.write_str("the log is set up already in this process"),
            Error::Signals(error) => {
                write!(f, "cannot take the signals that stop tug serve: {error}")
            }
            Error::Runtime(error) => write!(f, "the async runtime cannot start: {error}"),
            Error::Unfinished(step) => write!(f, "{step} did not finish"),
            Error::ActivityLog { path, source } => {
                write!(f, "cannot open activity log {}: {source}", path.display())
            }
        }
    }
}

/// Why the control API could not listen, with what to do where the program
/// knows better than `tug-api`: the command that closes the state folder to
/// other users, and the variable that moves it to a shorter path.
fn api(f: &mut fmt::Formatter<'_>, error: &tug_api::Error) -> fmt::Result {
    match error {
        tug_api::Error::FolderOpen { path, mode } => folder_open(f, path, *mode),
        tug_api::Error::PathTooLong { .. } => write!(
            f,
            "the control API cannot listen: {error}; {}",
            tug_protocol::SocketPathTooLong::ADVICE
        ),
        tug_api::Error::Folder { .. }
        | tug_api::Error::Bind { .. }
        | tug_api::Error::Permissions { .. }
        | tug_api::Error::CertificatePath { .. }
        | tug_api::Error::InsecureBind { .. }
        | tug_api::Error::TcpBind { .. } => {
            write!(f, "the control API cannot listen: {error}")
        }
    }
}

/// Formats the `FolderOpen` guidance with a copy-pasteable `chmod 700` command.
///
/// Startup checks the state directory before opening the store, and `tug-api`
/// checks it again before binding the Unix socket. Both render the same message.
fn folder_open(f: &mut fmt::Formatter<'_>, path: &Path, mode: u32) -> fmt::Result {
    write!(
        f,
        "other users can open the state folder {path:?}, whose mode is {mode:03o}; run \
         `chmod 700 {}` and start again",
        shell_word(path)
    )
}

/// `path` as one word of a shell command: as it is when it holds nothing a
/// shell reads specially, else in single quotes, with each single quote in
/// it closed, escaped and opened again.
fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.into_owned();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl fmt::Display for SeedFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeedFault::Read(error) => write!(f, "{error}"),
            SeedFault::Syntax { line, column } => write!(
                f,
                "it is not the JSON of a seed at line {line}, column {column}"
            ),
            SeedFault::Version(found) => write!(
                f,
                "it has version {found}, and this Tug reads version {}",
                crate::serve::Seed::VERSION
            ),
            SeedFault::Account { place, problem } => {
                write!(f, "its account number {place} has {problem}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Paths(error) | Error::Config(error) => Some(error),
            Error::FolderOpen { .. } => None,
            Error::Store(error) => Some(error),
            Error::Seed {
                fault: SeedFault::Read(error),
                ..
            } => Some(error),
            Error::Core(error) => Some(error),
            Error::Upstream(error) => Some(error),
            Error::Proxy(error) => Some(error),
            Error::StaleSocket { source, .. } => Some(source),
            Error::Api(error) => Some(error),
            Error::ActivityLog { source, .. } => Some(source),
            Error::Signals(error) | Error::Runtime(error) => Some(error),
            Error::NoClaudeConfigDir
            | Error::Locked { .. }
            | Error::Seed { .. }
            | Error::Builtin(_)
            | Error::LogLevel
            | Error::BindHost
            | Error::ControlAddress
            | Error::Log
            | Error::Unfinished(_) => None,
        }
    }
}

impl From<tug_config::Error> for Error {
    fn from(error: tug_config::Error) -> Error {
        Error::Config(error)
    }
}

/// The store's lock becomes the program's own words.
impl From<tug_store::Error> for Error {
    fn from(error: tug_store::Error) -> Error {
        match error {
            tug_store::Error::Locked { dir, pid } => Error::Locked { dir, pid },
            other @ (tug_store::Error::File { .. }
            | tug_store::Error::Database { .. }
            | tug_store::Error::NewerDatabase { .. }
            | tug_store::Error::Corrupt { .. }
            | tug_store::Error::CredentialsUnreadable { .. }
            | tug_store::Error::NewerCredentials { .. }
            | tug_store::Error::LaunchExists(_)
            | tug_store::Error::UnknownLaunch(_)
            | tug_store::Error::Busy
            | tug_store::Error::Cancelled
            | tug_store::Error::Stopped
            | tug_store::Error::Spawn(_)) => Error::Store(other),
        }
    }
}

impl From<tug_core::Error> for Error {
    fn from(error: tug_core::Error) -> Error {
        Error::Core(error)
    }
}

impl From<tug_proxy::Error> for Error {
    fn from(error: tug_proxy::Error) -> Error {
        Error::Proxy(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error crosses from the blocking steps of a start to its caller.
    #[test]
    fn the_error_can_cross_threads() {
        fn shared<T: Send + Sync + 'static>() {}
        shared::<Error>();
    }

    #[test]
    fn the_store_lock_is_said_in_the_programs_words() {
        let locked = tug_store::Error::Locked {
            dir: PathBuf::from("/state"),
            pid: Some(41),
        };
        assert_eq!(
            Error::from(locked).to_string(),
            "another `tug serve` (process 41) has the state folder /state; stop it first, or \
             set TUG_STATE_DIR to another folder"
        );
        let stopped = Error::from(tug_store::Error::Stopped);
        assert!(matches!(stopped, Error::Store(_)), "{stopped:?}");
    }

    /// A state folder other users can open is refused with the command that
    /// closes it, a path that a shell would split or read being quoted so
    /// that the command can be pasted as it is. The start's own check and
    /// the control API's say the same.
    #[test]
    fn an_open_state_folder_says_the_command_that_closes_it() {
        let open = |path: &str| {
            let path = PathBuf::from(path);
            let own = Error::FolderOpen {
                path: path.clone(),
                mode: 0o755,
            };
            let api = Error::Api(tug_api::Error::FolderOpen { path, mode: 0o755 });
            assert_eq!(own.to_string(), api.to_string());
            own.to_string()
        };
        assert_eq!(
            open("/home/me/.local/state/tug"),
            "other users can open the state folder \"/home/me/.local/state/tug\", whose mode is \
             755; run `chmod 700 /home/me/.local/state/tug` and start again"
        );
        assert!(
            open("/my state/it's").contains(r"`chmod 700 '/my state/it'\''s'`"),
            "{}",
            open("/my state/it's")
        );
    }

    /// A socket path the system cannot bind says to move the state folder.
    #[test]
    fn a_socket_path_too_long_says_to_set_the_state_folder() {
        let error = Error::Api(tug_api::Error::PathTooLong {
            path: PathBuf::from("/a/long/path/tug.sock"),
            max: 103,
        });
        let message = error.to_string();
        assert!(message.contains("\"/a/long/path/tug.sock\""), "{message}");
        assert!(
            message.ends_with("; set TUG_STATE_DIR to a shorter path"),
            "{message}"
        );
    }
}
