//! `tug hook`: Stop hook handler (`tug hook stop`) and opt-in installers
//! (`tug hook install`, `tug hook uninstall`, `tug hook print`) for Claude Code
//! and Codex.
//!
//! Safety contract for `tug hook stop`:
//! - Never blocks on a TTY stdin.
//! - Caps stdin reading to 256 KiB and 1,000 ms on a dedicated thread.
//! - Bounds control API calls to `TUG_SURFACE_TIMEOUT_MS` (default 1,000 ms).
//! - Silently prints nothing and exits 0 on any error, offline server, timeout,
//!   missing session ID, or disabled advice so the host CLI is never disrupted.

pub(crate) mod install;

use serde::Serialize;
use tokio::time::timeout;
use tug_client::{Client, SOCKET_NAME};
use tug_domain::SessionId;
use tug_protocol::{StopHookAction, Text};

use crate::advice::shell_word;
use crate::cli::{HookArgs, HookCommand};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::server;
use crate::session_ref;
use crate::statusline::{read_stdin_session, surface_timeout};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemMessageOut {
    system_message: String,
}

#[derive(Serialize)]
struct BlockOut {
    decision: &'static str,
    reason: String,
}

/// Runs `tug hook ...`. `tug hook stop` never returns an error and always exits 0.
pub(crate) async fn run(args: &HookArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.command {
        HookCommand::Stop => Ok(run_stop(context).await),
        HookCommand::Install { scope, force } => install::install(scope, *force, context),
        HookCommand::Uninstall { scope } => install::uninstall(scope, context),
        HookCommand::Print { scope } => install::print(scope, context),
    }
}

async fn run_stop(context: &mut Context) -> Exit {
    let stdin_session = read_stdin_session(context).await;
    let env_session = session_ref::current_session_env(context).map(str::to_owned);
    let session = stdin_session
        .filter(|id| SessionId::try_from(id.as_str()).is_ok())
        .or_else(|| env_session.filter(|id| SessionId::try_from(id.as_str()).is_ok()));
    let Some(session_id) = session else {
        return Exit::SUCCESS;
    };
    let Ok(state_dir) = server::state_dir(context) else {
        return Exit::SUCCESS;
    };
    let api_timeout = surface_timeout(context);
    let client = Client::with_timeout(state_dir.join(SOCKET_NAME), api_timeout);
    let Ok(Ok(action)) = timeout(api_timeout, client.stop_hook(&session_id)).await else {
        return Exit::SUCCESS;
    };
    if let Some(json) = render_action(&action) {
        let line = format!("{json}\n");
        context.write_raw(line.as_bytes());
    }
    Exit::SUCCESS
}

/// Renders one Stop-hook JSON line for `action`, or `None` when silent.
pub(crate) fn render_action(action: &StopHookAction) -> Option<String> {
    match action {
        StopHookAction::None => None,
        StopHookAction::PinnedUnavailable { account, to } => {
            let acct = clip_name(account);
            let pinned = format!("tug: the pinned account \"{acct}\" cannot serve this session.");
            let msg = match to {
                Some(dest) => {
                    let cmd = move_command(dest);
                    format!("{pinned} Move it with: {cmd}")
                }
                None => format!(
                    "{pinned} No other account is known to take it now; drop the pin with: tug unpin ."
                ),
            };
            serde_json::to_string(&SystemMessageOut {
                system_message: msg,
            })
            .ok()
        }
        StopHookAction::OutOfBand {
            account,
            to,
            reread,
            block,
        } => {
            let acct = clip_name(account);
            let dest = clip_name(to);
            let cost = reread.map_or_else(String::new, |n| {
                format!(" (it re-reads about {n} tokens of context there)")
            });
            let move_text =
                format!("tug suggests moving this session from \"{acct}\" to \"{dest}\"{cost}.");
            let move_cmd = move_command(to);
            if *block {
                let reason = format!(
                    "{move_text} Ask the user whether to move it, and do not move it without an answer. \
                     To move: {move_cmd}. To keep it on \"{acct}\": tug advice decline ."
                );
                serde_json::to_string(&BlockOut {
                    decision: "block",
                    reason,
                })
                .ok()
            } else {
                let msg = format!(
                    "{move_text} Move with: {move_cmd}, or keep it with: tug advice decline ."
                );
                serde_json::to_string(&SystemMessageOut {
                    system_message: msg,
                })
                .ok()
            }
        }
        StopHookAction::Unknown | _ => None,
    }
}

fn clip_name(name: &Text) -> String {
    let clipped: String = name.as_str().chars().take(60).collect();
    Text::new(&clipped).as_str().to_owned()
}

fn move_command(to: &Text) -> String {
    format!("tug pin . {}", shell_word(to.as_str()))
}
