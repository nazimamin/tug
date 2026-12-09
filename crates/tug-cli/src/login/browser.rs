//! Best-effort browser launcher for sign-in links.
//!
//! Only `http://` and `https://` links are passed to the platform opener
//! (`open` on macOS, `xdg-open` elsewhere), resolved on the command context's
//! `PATH` and invoked directly without a shell. Standard streams are detached
//! and the child starts in its own process group so a text browser cannot seize
//! the terminal and `Ctrl-C` stays scoped to `tug`. The sign-in never blocks on
//! the opener. Its exit is observed concurrently while waiting, and a non-zero
//! exit prints a single fallback notice.

use std::io;
use std::process::{ExitStatus, Stdio};

use tokio::process::{Child, Command};
use tug_protocol::{Secret, Text};

use crate::execute::Context;
use crate::out::Line;

/// The program that opens a link in the default browser.
#[cfg(target_os = "macos")]
const OPENER: &str = "open";
#[cfg(not(target_os = "macos"))]
const OPENER: &str = "xdg-open";

/// The schemes of a link that is opened.
const WEB: [&str; 2] = ["http://", "https://"];

/// The opener, started and not yet ended.
#[derive(Debug)]
pub(crate) struct Opener {
    child: Child,
}

/// Opens the browser on `link`. A link that is not `http` or `https`, an
/// opener that is not on the `PATH` and one that cannot be started each
/// print one line and give `None`.
pub(crate) fn open(link: &Secret, context: &mut Context) -> Option<Opener> {
    match start(link, context) {
        Ok(child) => Some(Opener { child }),
        Err(why) => {
            context.say(&failure(why));
            None
        }
    }
}

fn start(link: &Secret, context: &Context) -> Result<Child, Line> {
    let link = link.expose();
    let web = WEB.iter().any(|scheme| {
        link.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if !web {
        return Err(Line::of("the link is not an http or https link"));
    }
    let program = context
        .program(OPENER)
        .ok_or_else(|| Line::of("it is not on the PATH"))?;
    Command::new(program)
        .arg(link)
        .env_clear()
        .envs(context.vars())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| Line::new().text(&Text::new(&error.to_string())))
}

/// Waits for `opener` to exit, or stays pending when no opener was started.
pub(crate) async fn ended(opener: &mut Option<Opener>) -> io::Result<ExitStatus> {
    match opener {
        Some(opener) => opener.child.wait().await,
        None => std::future::pending().await,
    }
}

/// Reports an opener that ended with a code other than 0. One that a signal
/// ended, or whose end could not be read, says nothing.
pub(crate) fn report(ended: io::Result<ExitStatus>, context: &mut Context) {
    let failed = ended
        .ok()
        .and_then(|status| status.code())
        .filter(|code| *code != 0);
    if let Some(code) = failed {
        context.say(&failure(Line::of("exit code ").shown(code)));
    }
}

/// `tug: could not open a browser (<program>): <why>. Open the link by
/// hand.`
fn failure(why: Line) -> Line {
    Line::of("tug: could not open a browser (")
        .word(OPENER)
        .word("): ")
        .then(why)
        .word(". Open the link by hand.")
}
