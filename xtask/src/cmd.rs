//! Subprocess helpers for `xtask` commands.
//!
//! All child processes are constructed through [`command`] so loopback proxy
//! environment variables are stripped consistently.

use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::OnceLock;

use crate::error::Error;
use crate::proxy;

/// The variables every child loses, decided once from xtask's own environment.
static DROPPED: OnceLock<Vec<String>> = OnceLock::new();

/// Builds a [`Command`] for `program` with local loopback proxy environment
/// variables removed.
///
/// Logs the stripped variable names (never their values) the first time any
/// are dropped.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in DROPPED.get_or_init(dropped_from_this_environment) {
        command.env_remove(name);
    }
    command
}

fn dropped_from_this_environment() -> Vec<String> {
    let vars: Vec<(String, String)> = env::vars_os()
        .map(|(name, value)| {
            let name = name.to_string_lossy().into_owned();
            (name, value.to_string_lossy().into_owned())
        })
        .collect();
    let dropped = proxy::to_drop(&vars);
    if !dropped.is_empty() {
        println!(
            "xtask: these variables name a proxy on this machine and are not passed on: {}",
            dropped.join(", ")
        );
    }
    dropped
}

/// Builds a `cargo` command rooted at `root` using the active `CARGO` binary.
pub fn cargo(root: &Path) -> Command {
    let mut command = command(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(root);
    command
}

/// Runs `command` with captured output, forwarding stdout and stderr only if
/// the command exits with failure.
pub fn quiet(command: &mut Command) -> Result<(), Error> {
    output(command).map(|_| ())
}

/// Runs `command` with captured output and returns its standard output bytes.
///
/// Prints captured stdout and stderr when the command fails.
pub fn stdout(command: &mut Command) -> Result<Vec<u8>, Error> {
    output(command).map(|output| output.stdout)
}

/// Runs `command` with inherited stdio streaming directly to the terminal.
pub fn loud(command: &mut Command) -> Result<(), Error> {
    let status = command.status().map_err(start_error(command))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Exit {
            command: describe(command),
            status,
        })
    }
}

fn output(command: &mut Command) -> Result<Output, Error> {
    let output = command.output().map_err(start_error(command))?;
    if output.status.success() {
        return Ok(output);
    }
    eprint!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    Err(Error::Exit {
        command: describe(command),
        status: output.status,
    })
}

fn start_error(command: &Command) -> impl FnOnce(std::io::Error) -> Error {
    let program = command.get_program().to_string_lossy().into_owned();
    move |source| Error::Start { program, source }
}

/// Formats `command` as a human-readable invocation string for diagnostics.
pub fn describe(command: &Command) -> String {
    let program = Path::new(command.get_program())
        .file_name()
        .unwrap_or(command.get_program())
        .to_string_lossy()
        .into_owned();
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned());
    std::iter::once(program)
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ")
}
