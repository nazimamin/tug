//! `tug switch`: makes an account its provider's current selection, or lists
//! available accounts when invoked without an account argument.
//!
//! When invoked inside a Claude Code or Codex session, reminds the user that
//! `tug switch` moves the whole pool and points to `tug pin . <account>` for a
//! single-session override.

use tug_protocol::{Account, AccountState, SwitchReason, Switched};

use crate::account;
use crate::cli::SwitchArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::account_name;
use crate::out::Line;
use crate::server;
use crate::status::is_refusal;

/// `tug switch` with `args`, in `context`.
pub(crate) async fn run(args: &SwitchArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let Some(query) = &args.account else {
        let list = client.accounts().await?;
        if args.json {
            context.print_json(&list)?;
        } else {
            for line in listing(&list.accounts) {
                context.print(&line);
            }
        }
        return Ok(Exit::SUCCESS);
    };
    let account = account::find(&client, query, args.org.as_deref()).await?;
    let switched = client.switch_account(account.id).await?;
    if args.json {
        context.print_json(&switched)?;
    } else {
        let name = &switched.account.name;
        context.print(&Line::of("Switched to \"").text(name).word("\"."));
        // Recorded is not the same as in effect.
        if !switched.eligible {
            context.say(
                &Line::of("tug: warning: \"")
                    .text(name)
                    .word("\" is ")
                    .then(reason(&switched))
                    .word(", so requests will not go to it until that changes."),
            );
        }
    }
    // Inside a Claude Code or Codex session the switch is easy to take for one
    // that moves that session alone.
    let in_session = crate::session_ref::current_session_env(context).is_some();
    if in_session && !args.json {
        context.print(&Line::of(
            "This moved every session. To move this session alone, run: tug pin . <account>",
        ));
    }
    Ok(Exit::SUCCESS)
}

/// `> <name>` for the current account and two spaces before the others, with
/// what would stop traffic reaching an account after its name, a blank line,
/// and how to switch.
fn listing(accounts: &[Account]) -> Vec<Line> {
    if accounts.is_empty() {
        return vec![Line::of(
            "No accounts. Run tug setup (or tug login) to add one.",
        )];
    }
    let mut lines: Vec<Line> = accounts
        .iter()
        .map(|account| {
            let marker = if account.current { "> " } else { "  " };
            let line = Line::of(marker).text(&account.name);
            let state = if account.disabled {
                Some("  (disabled)")
            } else if account.cordoned_at.is_some() {
                Some("  (cordoned)")
            } else {
                match account.state {
                    AccountState::Error { .. } => Some("  (error)"),
                    AccountState::Resting { .. } => Some("  (resting)"),
                    AccountState::Ok => None,
                    AccountState::Unknown | _ => Some("  (in a state this tug does not know)"),
                }
            };
            match state {
                Some(state) => line.word(state),
                None => line,
            }
        })
        .collect();
    lines.push(Line::new());
    lines.push(Line::of("Switch with: tug switch <name>"));
    lines
}

/// Formats why traffic will not route to the switched account immediately
/// (read after `"<name>" is `).
fn reason(switched: &Switched) -> Line {
    let Some(reason) = switched.reason else {
        return Line::of("not able to take traffic now");
    };
    let refused = matches!(
        &switched.account.state,
        AccountState::Error { code, .. } if is_refusal(*code)
    );
    let by = switched.outranked_by.as_ref();
    match reason {
        SwitchReason::Error if refused => Line::of("refused by the provider"),
        SwitchReason::Error => Line::of("in an error state and needs a new sign-in"),
        SwitchReason::OutrankedByPriority => match by {
            Some(by) => Line::of("outranked by higher-priority account \"")
                .then(account_name(by))
                .word("\""),
            None => Line::of("outranked by a higher-priority account"),
        },
        SwitchReason::OutrankedByReset => match by {
            Some(by) => Line::of("outranked by \"")
                .then(account_name(by))
                .word("\", whose weekly quota resets sooner"),
            None => Line::of("outranked by an account whose weekly quota resets sooner"),
        },
        SwitchReason::Disabled => Line::of("disabled"),
        SwitchReason::SpendCapped => Line::of("at its monthly extra-usage spend cap"),
        SwitchReason::Capped | SwitchReason::AdvisorCapped => Line::of("at its hard usage cap"),
        SwitchReason::Resting => Line::of("rate-limited"),
        SwitchReason::Entitlement => Line::of("refused by its organization for now"),
        SwitchReason::Quota | SwitchReason::AdvisorQuota => {
            Line::of("at or above the switch threshold")
        }
        SwitchReason::Billing => Line::of("in a billing cooldown"),
        SwitchReason::Routing => Line::of("unable to reach its routing proxy (cooldown)"),
        SwitchReason::Credential => Line::of("in a 401 credential cooldown"),
        SwitchReason::CreditsRequired => Line::of("held for usage credits"),
        SwitchReason::UpstreamRejected => Line::of("reported as rejected by the provider"),
        SwitchReason::Route => Line::of("excluded by a standing route"),
        SwitchReason::AdvisorRoute => Line::of("excluded by an advisor standing route"),
        SwitchReason::Reserved => Line::of("reserved for another holder"),
        SwitchReason::Cordoned => Line::of("cordoned"),
        SwitchReason::ModelUnsupported => Line::of("not able to serve this model on its plan"),
        SwitchReason::Unknown | _ => Line::of("held back for a reason this tug does not know"),
    }
}
