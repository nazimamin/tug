//! `tug advice [show [session] | decline [session]] [--json]`:
//! inspect session move advice for a session or decline a move suggestion
//! (arming `pool.session_advice.cooldown_minutes`).

use tug_protocol::{AdviceDeclineReply, AdviceReason, AdviceVia, SessionAdvice, Text};

use crate::cli::{AdviceArgs, AdviceCommand};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Span, millis};
use crate::out::Line;
use crate::server;
use crate::session_ref;

/// Runs `tug advice`.
pub(crate) async fn run(args: &AdviceArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match &args.command {
        None => run_show(&client, ".", args.json, context).await,
        Some(AdviceCommand::Show { session }) => {
            run_show(
                &client,
                session.as_deref().unwrap_or("."),
                args.json,
                context,
            )
            .await
        }
        Some(AdviceCommand::Decline { session }) => {
            run_decline(
                &client,
                session.as_deref().unwrap_or("."),
                args.json,
                context,
            )
            .await
        }
    }
}

async fn run_show(
    client: &tug_client::Client,
    query: &str,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let session = session_ref::resolve(client, query, context).await?;
    let advice = client.session_advice(&session.id).await?;
    if as_json {
        context.print_json(&advice)?;
    } else {
        render_advice(&session.id, &advice, context);
    }
    Ok(Exit::SUCCESS)
}

async fn run_decline(
    client: &tug_client::Client,
    query: &str,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let session = session_ref::resolve(client, query, context).await?;
    let reply = client.decline_session_advice(&session.id).await?;
    if as_json {
        context.print_json(&reply)?;
    } else {
        render_decline(&session.id, &reply, millis(context.now()), context);
    }
    Ok(Exit::SUCCESS)
}

fn render_advice(session_id: &str, advice: &SessionAdvice, context: &mut Context) {
    let mut head = Line::of("Session: ").text(&Text::new(session_id));
    if let Some(acct) = &advice.account {
        let name = acct
            .name
            .as_ref()
            .map_or_else(|| Text::new(&format!("#{}", acct.id)), Clone::clone);
        head = head.word("  on ").text(&name);
        if let Some(via) = advice.via {
            let tag = match via {
                AdviceVia::Manual => " (pinned)",
                AdviceVia::Affinity => " (affinity)",
                AdviceVia::Unknown | _ => "",
            };
            head = head.word(tag);
        }
    }
    context.print(&head);
    context.print(&Line::of("Reason:  ").word(reason_word(advice.reason)));
    if let Some(ctx) = advice.context {
        context.print(&Line::of("Context: ").shown(ctx).word(" tokens"));
    }
    if let Some(rec) = &advice.recommendation {
        let to_name = rec
            .to
            .name
            .as_ref()
            .map_or_else(|| Text::new(&format!("#{}", rec.to.id)), Clone::clone);
        let mut line = Line::of("Move to: ").text(&to_name);
        if let Some(reread) = rec.reread {
            line = line.word(" (re-reads ~").shown(reread).word(" tokens)");
        }
        context.print(&line);
        context.print(
            &Line::of("Run:     tug pin . ")
                .text(&Text::new(&shell_word(to_name.as_str())))
                .word("   or   tug advice decline ."),
        );
    }
}

fn render_decline(
    session_id: &str,
    reply: &AdviceDeclineReply,
    now_ms: i64,
    context: &mut Context,
) {
    if !reply.recorded {
        context.print(&Line::of(
            "Session move advice is disabled; no cooldown recorded.",
        ));
        return;
    }
    let mut line = Line::of("Move advice declined for ").text(&Text::new(session_id));
    if let Some(until) = reply.cooldown_until
        && until.unix_millis() > now_ms
    {
        line = line
            .word(" (quiet for ")
            .shown(Span(until.unix_millis() - now_ms))
            .word(")");
    }
    context.print(&line.word("."));
}

fn reason_word(reason: AdviceReason) -> &'static str {
    match reason {
        AdviceReason::Disabled => "disabled",
        AdviceReason::UnknownSession => "unknown_session",
        AdviceReason::PinnedUnavailable => "pinned_unavailable",
        AdviceReason::ExpiryRoutingOff => "expiry_routing_off",
        AdviceReason::Cooldown => "cooldown",
        AdviceReason::ContextOverCeiling => "context_over_ceiling",
        AdviceReason::CurrentUnavailable => "current_unavailable",
        AdviceReason::RouterMoves => "router_moves",
        AdviceReason::InBand => "in_band",
        AdviceReason::OutOfBand => "out_of_band",
        AdviceReason::NoDestination => "no_destination",
        AdviceReason::Unknown | _ => "unknown",
    }
}

/// POSIX single-quoted shell word.
pub(crate) fn shell_word(raw: &str) -> String {
    let clean = Text::new(raw);
    let s = clean.as_str();
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-' | b'_'
                )
        })
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}
