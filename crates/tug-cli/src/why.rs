//! `tug why [session]`: explains why a session's last request landed where it
//! did, listing active rules and every passed-over account with its reason.

use tug_protocol::{DecisionRecord, Role, SessionDetail, Text};

use crate::cli::WhyArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, account_name, millis};
use crate::out::Line;
use crate::rules_cmd;
use crate::server;
use crate::session_ref;
use crate::status::row;

/// `tug why` with `args`, in `context`.
pub(crate) async fn run(args: &WhyArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let query = args.session.as_deref().unwrap_or(".");
    let session = session_ref::resolve(&client, query, context).await?;
    let detail = client.session_detail(&session.id).await?;
    if args.json {
        context.print_json(&detail)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render(&detail, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

/// Renders the explanation of `detail` at `now` (Unix milliseconds).
pub(crate) fn render(detail: &SessionDetail, now: i64) -> Vec<Line> {
    let mut head = Line::of("Session ").text(&detail.id);
    if let Some(title) = &detail.title {
        head = head.word("  ").text(title);
    }
    let mut lines = vec![head];
    if !detail.rules.is_empty() {
        lines.push(Line::of("Active rules:"));
        for rule in &detail.rules {
            lines.push(Line::of("  ").then(rules_cmd::summary_line(rule, now)));
        }
    }
    let Some(decision) = &detail.last_decision else {
        lines.push(Line::of("No decision recorded for this session yet."));
        return lines;
    };
    lines.extend(render_decision(decision, now));
    lines
}

/// Renders a single [`DecisionRecord`] with its outcome, model, move, matched
/// rules, and passed-over accounts.
pub(crate) fn render_decision(decision: &DecisionRecord, now: i64) -> Vec<Line> {
    let mut lines = Vec::new();
    lines.push(row("Decision", outcome_line(decision, now)));
    if let Some(model) = &decision.model {
        let mut line = Line::new()
            .text(model)
            .word(" (")
            .word(role_word(decision.role))
            .word(")");
        if let Some(advisor) = &decision.advisor_model {
            line = line.word(", advisor ").text(advisor);
        }
        lines.push(row("Model", line));
    }
    if decision.moved {
        let from = decision
            .from_account
            .as_ref()
            .map_or_else(|| Line::of("none"), account_name);
        let to = decision
            .account
            .as_ref()
            .map_or_else(|| Line::of("none"), account_name);
        lines.push(row("Moved", from.word(" -> ").then(to)));
    }
    if let Some(reason) = &decision.reason {
        lines.push(row("Reason", Line::new().text(reason)));
    }
    if !decision.rule_ids.is_empty() {
        let ids = Line::join(
            decision.rule_ids.iter().map(|id| Line::new().text(id)),
            ", ",
        );
        lines.push(row("Matched", ids));
    }
    if !decision.passed_over.is_empty() {
        lines.push(Line::of("Passed over:"));
        for passed in &decision.passed_over {
            lines.push(
                Line::of("  ")
                    .then(account_name(&passed.account))
                    .word(": ")
                    .text(&passed.reason),
            );
        }
    }
    lines
}

/// One-line summary of a [`DecisionRecord`]'s outcome and age.
pub(crate) fn outcome_line(decision: &DecisionRecord, now: i64) -> Line {
    let ago = Ago(now - decision.at.unix_millis());
    let summary = match decision.outcome.as_str() {
        "serve" => {
            let acct = decision
                .account
                .as_ref()
                .map_or_else(|| Line::of("unknown account"), account_name);
            let line = Line::of("served on ").then(acct);
            match &decision.how {
                Some(how) => line.word(" (").text(how).word(")"),
                None => line,
            }
        }
        "wait" => Line::of("waited"),
        "refuse" => Line::of("refused"),
        other => Line::new().text(&Text::new(other)),
    };
    summary.word(" — ").shown(ago)
}

fn role_word(role: Role) -> &'static str {
    match role {
        Role::Main => "main",
        Role::Subagent => "subagent",
        Role::Unknown | _ => "unknown role",
    }
}
