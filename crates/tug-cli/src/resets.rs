//! `tug resets [read <account> | redeem <account> <grant_id> [--force]] [--json]`:
//! inspect cached banked Claude usage-limit resets and Codex reset credits,
//! fetch fresh grants for an account, or spend one grant/credit manually.

use tug_protocol::{
    AccountResetDetails, AccountResets, AutoRedeemStanding, Provider, ResetGrant, ResetGrantKind,
    ResetReadReply, ResetRedeemReply, ResetsSnapshot, Text, Timestamp,
};

use crate::account;
use crate::cli::{ResetsArgs, ResetsCommand, ResetsReadArgs, ResetsRedeemArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, Span, millis};
use crate::out::Line;
use crate::server;

/// Runs `tug resets`.
pub(crate) async fn run(args: &ResetsArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match &args.command {
        None => run_list(&client, args.json, context).await,
        Some(ResetsCommand::Read(read)) => run_read(&client, read, args.json, context).await,
        Some(ResetsCommand::Redeem(redeem)) => {
            run_redeem(&client, redeem, args.json, context).await
        }
    }
}

async fn run_list(
    client: &tug_client::Client,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let snap = client.resets().await?;
    if as_json {
        context.print_json(&snap)?;
    } else {
        render_snapshot(&snap, millis(context.now()), context);
    }
    Ok(Exit::SUCCESS)
}

async fn run_read(
    client: &tug_client::Client,
    args: &ResetsReadArgs,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let acct = account::find(client, &args.account, args.org.as_deref()).await?;
    let reply = client.resets_read(acct.id).await?;
    if as_json {
        context.print_json(&reply)?;
    } else {
        render_read(&reply, millis(context.now()), context);
    }
    Ok(Exit::SUCCESS)
}

async fn run_redeem(
    client: &tug_client::Client,
    args: &ResetsRedeemArgs,
    as_json: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let acct = account::find(client, &args.account, args.org.as_deref()).await?;
    let reply = client
        .resets_redeem(acct.id, &args.grant_id, args.force)
        .await?;
    if as_json {
        context.print_json(&reply)?;
    } else {
        render_redeem(&reply, context);
    }
    Ok(Exit::SUCCESS)
}

fn render_snapshot(snap: &ResetsSnapshot, now_ms: i64, context: &mut Context) {
    let auto = if snap.auto_redeem_resets { "on" } else { "off" };
    context.print(&Line::of("Auto-redeem: ").word(auto));
    if snap.codex_policy.min_days_to_reset > 0.0
        || snap.codex_policy.max_share < 1.0
        || snap.codex_policy.max_per_day > 0
        || snap.codex_redeemed_last_24h > 0
    {
        context.print(
            &Line::of("Codex 24h:   ")
                .shown(snap.codex_redeemed_last_24h)
                .word(" redeemed"),
        );
    }
    render_hold(
        "Claude hold: ",
        snap.claude_fleet_hold_until,
        now_ms,
        context,
    );
    render_hold(
        "Codex hold:  ",
        snap.codex_fleet_hold_until,
        now_ms,
        context,
    );

    if snap.accounts.is_empty() {
        context.print(&Line::of("No accounts configured."));
        return;
    }
    for acct in &snap.accounts {
        render_account_entry(acct, now_ms, context);
    }
}

fn render_hold(label: &'static str, until: Option<Timestamp>, now_ms: i64, context: &mut Context) {
    if let Some(t) = until
        && t.unix_millis() > now_ms
    {
        context.print(
            &Line::of(label)
                .word("active for ")
                .shown(Span(t.unix_millis() - now_ms)),
        );
    }
}

fn render_account_entry(acct: &AccountResets, now_ms: i64, context: &mut Context) {
    let name = acct
        .account
        .name
        .as_ref()
        .map_or_else(|| Text::new(&format!("#{}", acct.account.id)), Clone::clone);
    let prov = match acct.provider {
        Provider::Anthropic => "anthropic",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "unknown",
    };
    let mut head = Line::of("").text(&name).word(" (").word(prov).word(")");
    if let Some(standing) = &acct.standing {
        head = head.word("  ").then(standing_summary(standing));
    }
    context.print(&head);
    match &acct.details {
        Some(details) => render_details(details, now_ms, context),
        None => context.print(
            &Line::of("  not read yet (fetch with: tug resets read ")
                .text(&name)
                .word(")"),
        ),
    }
}

fn standing_summary(s: &AutoRedeemStanding) -> Line {
    if s.armed {
        Line::of("auto-redeem armed")
    } else if let Some(reason) = &s.exempt_reason {
        Line::of("auto-redeem exempt: ").text(reason)
    } else {
        Line::of("auto-redeem exempt")
    }
}

fn render_read(reply: &ResetReadReply, now_ms: i64, context: &mut Context) {
    let name = reply.account.name.as_ref().map_or_else(
        || Text::new(&format!("#{}", reply.account.id)),
        Clone::clone,
    );
    let src = if reply.read { "fresh" } else { "cached" };
    context.print(
        &Line::of("Resets for ")
            .text(&name)
            .word(" (")
            .word(src)
            .word(")"),
    );
    if let Some(details) = &reply.details {
        render_details(details, now_ms, context);
    } else {
        context.print(&Line::of("  no reset details available"));
    }
    if let Some(next) = reply.readable_at
        && next.unix_millis() > now_ms
    {
        context.print(
            &Line::of("  next upstream read allowed in ").shown(Span(next.unix_millis() - now_ms)),
        );
    }
}

fn render_details(details: &AccountResetDetails, now_ms: i64, context: &mut Context) {
    if let Some(err) = &details.error {
        let tag = if details.stale {
            "stale read error: "
        } else {
            "read error: "
        };
        context.print(&Line::of("  ").word(tag).text(err));
    }
    if let Some(seen) = details.seen_at {
        context.print(&Line::of("  last read ").shown(Ago(now_ms - seen.unix_millis())));
    }
    if let Some(reason) = &details.ineligible_reason {
        context.print(&Line::of("  ineligible: ").text(reason));
    }
    if details.grants.is_empty() {
        context.print(&Line::of("  no grants"));
        return;
    }
    for grant in &details.grants {
        context.print(&grant_line(grant, now_ms));
    }
}

fn grant_line(grant: &ResetGrant, now_ms: i64) -> Line {
    let kind = match grant.kind {
        ResetGrantKind::Fable => "fable",
        ResetGrantKind::Session => "session",
        ResetGrantKind::Weekly => "weekly",
        ResetGrantKind::Codex => "codex",
        ResetGrantKind::Unknown | _ => "unknown",
    };
    let mut line = Line::of("  ")
        .text(&grant.id)
        .word("  [")
        .word(kind)
        .word("]  ")
        .shown(grant.resets_left)
        .word(" left");
    if let Some(total) = grant.resets_total {
        line = line.word("/").shown(total);
    }
    if let Some(ends) = grant.ends_at
        && ends.unix_millis() > now_ms
    {
        line = line
            .word("  expires in ")
            .shown(Span(ends.unix_millis() - now_ms));
    }
    if let Some(blocked) = &grant.blocked {
        line = line.word("  blocked: ").text(blocked);
    } else if let Some(warn) = grant.warnings.first() {
        line = line.word("  note: ").text(warn);
    }
    line
}

fn render_redeem(reply: &ResetRedeemReply, context: &mut Context) {
    let name = reply.account.name.as_ref().map_or_else(
        || Text::new(&format!("#{}", reply.account.id)),
        Clone::clone,
    );
    context.print(
        &Line::of("Redeemed on ")
            .text(&name)
            .word(": ")
            .text(&reply.message),
    );
    if !reply.cleared.is_empty() {
        let items: Vec<Line> = reply.cleared.iter().map(|c| Line::new().text(c)).collect();
        context.print(&Line::of("Cleared: ").then(Line::join(items, ", ")));
    }
    if let Some(left) = reply.resets_left {
        context.print(&Line::of("Remaining on grant: ").shown(left));
    }
}
