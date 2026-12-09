//! `tug usage`: shows persisted request, token, prompt-cache, and estimated
//! USD cost totals grouped by session, account, model, or client.

use tug_protocol::{
    ClientUsageRow, ClientsUsage, UsageGroupBy, UsageRow, UsageSummary, UsageTotals, UsageWindow,
};

use crate::cli::{UsageArgs, UsageByArg, UsageWindowArg};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Count, Usd, counted};
use crate::out::Line;
use crate::server;

/// `tug usage` with `args`, in `context`.
pub(crate) async fn run(args: &UsageArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    if args.clients {
        let usage = client.clients_usage().await?;
        if args.json {
            context.print_json(&usage)?;
            return Ok(Exit::SUCCESS);
        }
        for line in render_clients(&usage) {
            context.print(&line);
        }
        return Ok(Exit::SUCCESS);
    }
    let by = map_by(args.by);
    let window = map_window(args.window);
    let summary = client.usage(by, window, args.cursor, args.limit).await?;
    if args.json {
        context.print_json(&summary)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render(&summary) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

/// Renders `GET /v1/clients`: named client keys, custom usage dimensions, and
/// weekly USD limits.
pub(crate) fn render_clients(usage: &ClientsUsage) -> Vec<Line> {
    let mut lines = Vec::new();
    lines.push(Line::of("Client usage"));
    if usage.clients.is_empty() && usage.dimensions.is_empty() && usage.limits.is_empty() {
        lines.push(Line::of("No client key or dimension usage recorded."));
        return lines;
    }
    if !usage.clients.is_empty() {
        lines.push(Line::new());
        lines.push(Line::of("Clients:"));
        for row in &usage.clients {
            lines.push(render_client_row(row));
        }
    }
    for dim in &usage.dimensions {
        if dim.rows.is_empty() {
            continue;
        }
        lines.push(Line::new());
        lines.push(Line::of("Dimension ").text(&dim.name).word(":"));
        for row in &dim.rows {
            lines.push(render_client_row(row));
        }
    }
    if !usage.limits.is_empty() {
        lines.push(Line::new());
        lines.push(Line::of("Weekly limits:"));
        for limit in &usage.limits {
            lines.push(
                Line::of("  ")
                    .text(&limit.name)
                    .word("  ")
                    .shown(Usd::from_usd(limit.spent_usd))
                    .word(" / ")
                    .shown(Usd::from_usd(limit.weekly_usd))
                    .word(" (remaining ")
                    .shown(Usd::from_usd(limit.remaining_usd))
                    .word(", resets ")
                    .shown(limit.resets_at)
                    .word(")"),
            );
        }
    }
    lines
}

fn render_client_row(row: &ClientUsageRow) -> Line {
    let mut line = Line::of("  ").text(&row.name).word("  ").then(counted(
        row.total.requests,
        "request",
        "requests",
    ));
    if row.total.connections > 0 {
        line = line
            .word(", ")
            .then(counted(row.total.connections, "connection", "connections"));
    }
    let total_tok = row
        .total
        .input_tokens
        .saturating_add(row.total.output_tokens);
    line.word(", ")
        .shown(Count(total_tok))
        .word(" tok (in ")
        .shown(Count(row.total.input_tokens))
        .word(", out ")
        .shown(Count(row.total.output_tokens))
        .word(")")
}

fn map_by(by: UsageByArg) -> UsageGroupBy {
    match by {
        UsageByArg::Session => UsageGroupBy::Session,
        UsageByArg::Account => UsageGroupBy::Account,
        UsageByArg::Model => UsageGroupBy::Model,
        UsageByArg::Client => UsageGroupBy::Client,
    }
}

fn map_window(window: UsageWindowArg) -> UsageWindow {
    match window {
        UsageWindowArg::FiveHour => UsageWindow::FiveHour,
        UsageWindowArg::SevenDay => UsageWindow::SevenDay,
        UsageWindowArg::ThirtyDay => UsageWindow::ThirtyDay,
        UsageWindowArg::All => UsageWindow::All,
    }
}

/// Renders `summary` as a heading, totals line, grouped rows, and optional
/// cursor hint.
pub(crate) fn render(summary: &UsageSummary) -> Vec<Line> {
    let mut lines = vec![
        Line::of("Usage (")
            .word(summary.window.as_str())
            .word(", by ")
            .word(summary.group_by.as_str())
            .word(")"),
    ];
    if summary.totals.requests == 0 {
        lines.push(Line::of("No usage recorded in this window."));
        return lines;
    }
    lines.push(Line::of("Totals: ").then(format_totals(summary.totals)));
    if !summary.rows.is_empty() {
        lines.push(Line::new());
        for row in &summary.rows {
            lines.push(render_row(row));
        }
    }
    if let Some(next) = summary.next_cursor {
        lines.push(Line::new());
        lines.push(Line::of("More rows available: pass --cursor ").shown(next));
    }
    lines
}

/// Formats one [`UsageTotals`] summary: request count, total tokens, breakdown,
/// and estimated API-equivalent USD cost.
pub(crate) fn format_totals(totals: UsageTotals) -> Line {
    let mut line = counted(totals.requests, "request", "requests")
        .word(", ")
        .shown(Count(totals.tokens))
        .word(" tok (in ")
        .shown(Count(totals.input))
        .word(", out ")
        .shown(Count(totals.output))
        .word(", cache read ")
        .shown(Count(totals.cache_read))
        .word(", cache write ")
        .shown(Count(totals.cache_creation))
        .word("), est. ");
    if totals.cost_micro == 0 && totals.unpriced_requests > 0 {
        line = line.word("-");
    } else {
        line = line.shown(Usd(totals.cost_micro));
    }
    if totals.unpriced_requests > 0 {
        line = line
            .word(" (")
            .shown(totals.unpriced_requests)
            .word(" unpriced)");
    }
    line
}

fn render_row(row: &UsageRow) -> Line {
    let name = row.label.as_ref().unwrap_or(&row.key);
    Line::of("  ")
        .text(name)
        .word("  ")
        .then(format_totals(row.totals))
}
