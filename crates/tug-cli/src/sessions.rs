//! `tug sessions`: each client session the server knows, newest first, as a
//! block.

use tug_protocol::{
    Account, DecisionAnswer, LastDecision, PassedOver, PassedOverWhy, PoolReply, ServeHow, Session,
    SessionDetail, SessionList, SessionModel, SessionTimeline,
};

use crate::account;
use crate::cli::{
    SessionShowArgs, SessionTimelineArgs, SessionsAction, SessionsArgs, SessionsListArgs,
};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, Count, Span, account_name, cannot_words, counted, millis};
use crate::out::Line;
use crate::rules_cmd;
use crate::server;
use crate::session_ref;
use crate::status::{row, short_id, title};
use crate::usage;
use crate::why;

/// Where a model's second line starts: two spaces, a label of 8 and a
/// space.
const UNDER_LABEL: &str = "           ";

/// `tug sessions` with `args`, in `context`.
pub(crate) async fn run(args: &SessionsArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => list(&args.list, context).await,
        Some(SessionsAction::List(list_args)) => list(list_args, context).await,
        Some(SessionsAction::Show(show_args)) => show(show_args, context).await,
        Some(SessionsAction::Timeline(timeline_args)) => timeline(timeline_args, context).await,
    }
}

async fn list(args: &SessionsListArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    if args.json && args.account.is_none() {
        context.print_json(&client.sessions(None).await?)?;
        return Ok(Exit::SUCCESS);
    }
    let accounts = client.accounts().await?;
    let on = match &args.account {
        Some(query) => Some(account::resolve(&accounts.accounts, query, args.org.as_deref())?.id),
        None => None,
    };
    let list = client.sessions(on).await?;
    if args.json {
        context.print_json(&list)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render(&list, &accounts.accounts, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

async fn show(args: &SessionShowArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let detail = client.session_detail(&session.id).await?;
    if args.json {
        context.print_json(&detail)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render_detail(&detail, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

async fn timeline(args: &SessionTimelineArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let page = client
        .session_timeline(&session.id, args.before, args.limit)
        .await?;
    if args.json {
        context.print_json(&page)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render_timeline(&page, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

/// Renders `tug sessions show <session>`.
pub(crate) fn render_detail(detail: &SessionDetail, now: i64) -> Vec<Line> {
    let mut head = Line::of("Session ").text(&detail.id);
    if let Some(title) = &detail.title {
        head = head.word("  ").text(title);
    }
    let mut lines = vec![head, row("Client", Line::new().text(&detail.client))];
    if let Some(launch) = detail.launch {
        lines.push(row("Launch", Line::new().shown(launch)));
    }
    if let Some(folder) = &detail.folder {
        lines.push(row("Folder", Line::new().text(folder)));
    }
    if let Some(pid) = detail.pid {
        lines.push(row("PID", Line::new().shown(pid)));
    }
    lines.push(row("Seen", detail_seen(detail, now)));
    append_rows(&mut lines, "Models", detail.models.iter().map(model_line));
    append_rows(
        &mut lines,
        "Usage",
        detail.persisted_usage.iter().map(|item| {
            Line::new()
                .text(&item.model)
                .word(" — ")
                .then(usage::format_totals(item.totals))
        }),
    );
    append_rows(
        &mut lines,
        "Rules",
        detail
            .rules
            .iter()
            .map(|rule| rules_cmd::summary_line(rule, now)),
    );
    if let Some(last) = &detail.last_decision {
        lines.extend(why::render_decision(last, now));
    }
    lines
}

fn append_rows(lines: &mut Vec<Line>, label: &'static str, items: impl Iterator<Item = Line>) {
    for (index, item) in items.enumerate() {
        lines.push(if index == 0 {
            row(label, item)
        } else {
            Line::of(UNDER_LABEL).then(item)
        });
    }
}

fn detail_seen(detail: &SessionDetail, now: i64) -> Line {
    let line = if detail.active {
        Line::of("active")
    } else {
        Line::new().shown(Ago(now - detail.last_seen.unix_millis()))
    };
    let line = if detail.in_flight > 0 {
        line.word(", ")
            .then(counted(detail.in_flight.into(), "request", "requests"))
            .word(" open")
    } else {
        line
    };
    line.word(", ")
        .then(counted(detail.requests, "request", "requests"))
        .word(", ")
        .then(counted(
            detail.conversations.into(),
            "conversation",
            "conversations",
        ))
}

/// Renders `tug sessions timeline <session>` (newest first).
pub(crate) fn render_timeline(page: &SessionTimeline, now: i64) -> Vec<Line> {
    let mut lines = vec![Line::of("Timeline for session ").text(&page.session)];
    if page.entries.is_empty() {
        lines.push(Line::of("No decisions recorded for this session."));
        return lines;
    }
    for entry in &page.entries {
        let mut line = Line::of("  ").then(why::outcome_line(entry, now));
        if let Some(model) = &entry.model {
            line = line.word("  ").text(model);
        }
        if entry.moved {
            let from = entry
                .from_account
                .as_ref()
                .map_or_else(|| Line::of("none"), account_name);
            let to = entry
                .account
                .as_ref()
                .map_or_else(|| Line::of("none"), account_name);
            line = line
                .word("  [moved ")
                .then(from)
                .word(" -> ")
                .then(to)
                .word("]");
        }
        if let Some(reason) = &entry.reason {
            line = line.word("  ").text(reason);
        }
        lines.push(line);
    }
    if let Some(cursor) = page.next_cursor {
        lines.push(Line::new());
        lines.push(Line::of("More entries available: pass --before ").shown(cursor));
    }
    lines
}

/// The list at `now`, in milliseconds since 1970, with `accounts` as the
/// pool stands.
pub(crate) fn render(list: &SessionList, accounts: &[Account], now: i64) -> Vec<Line> {
    if list.sessions.is_empty() {
        return vec![Line::of("No session has sent a request in the last hour.")];
    }
    let mut lines = Vec::new();
    for (index, session) in list.sessions.iter().enumerate() {
        if index > 0 {
            lines.push(Line::new());
        }
        lines.push(short_id(session).word("  ").then(title(session)));
        if let Some(folder) = &session.folder {
            lines.push(row("Folder", Line::new().text(folder)));
        }
        lines.push(row("Seen", seen(session, now)));
        for (index, model) in session.models.iter().enumerate() {
            lines.push(if index == 0 {
                row("Models", model_line(model))
            } else {
                Line::of(UNDER_LABEL).then(model_line(model))
            });
        }
        if let Some(last) = &session.last_decision {
            lines.push(row("Last", decision(last, accounts, now)));
        }
    }
    lines
}

/// `active` or how long ago, then its open requests, its requests and its
/// conversations.
fn seen(session: &Session, now: i64) -> Line {
    let line = if session.active {
        Line::of("active")
    } else {
        Line::new().shown(Ago(now - session.last_seen.unix_millis()))
    };
    let line = if session.in_flight > 0 {
        line.word(", ")
            .then(counted(session.in_flight.into(), "request", "requests"))
            .word(" open")
    } else {
        line
    };
    line.word(", ")
        .then(counted(session.requests, "request", "requests"))
        .word(", ")
        .then(counted(
            session.conversations.into(),
            "conversation",
            "conversations",
        ))
}

/// The model, the account its bucket is placed on, and its four counts of
/// tokens when it has any.
fn model_line(model: &SessionModel) -> Line {
    let line = Line::new().text(&model.model).word(" on ");
    let line = match &model.account {
        Some(account) => line.then(account_name(account)),
        None => line.word("no account"),
    };
    let tokens = model.tokens;
    if tokens == tug_protocol::Tokens::default() {
        return line;
    }
    line.word(" (in ")
        .shown(Count(tokens.input))
        .word(", out ")
        .shown(Count(tokens.output))
        .word(", cache read ")
        .shown(Count(tokens.cache_read))
        .word(", cache write ")
        .shown(Count(tokens.cache_creation))
        .word(")")
}

/// The last decision at `now` in words, then in parentheses the accounts
/// passed over that say why the session is where it is, each with its
/// reason in words.
fn decision(last: &LastDecision, accounts: &[Account], now: i64) -> Line {
    let line = match &last.answer {
        DecisionAnswer::Serve { account, how } => Line::of("served on ")
            .then(account_name(account))
            .word(", ")
            .word(how_words(*how)),
        // A span, as every other time on the screens.
        DecisionAnswer::Wait { until, .. } if until.unix_millis() > now => {
            Line::of("waiting ").shown(Span(until.unix_millis() - now))
        }
        DecisionAnswer::Wait { until, .. } => {
            Line::of("waited until ").shown(Ago(now - until.unix_millis()))
        }
        DecisionAnswer::Refuse { reply } => Line::of("refused: ").word(reply_words(*reply)),
        DecisionAnswer::Unknown | _ => Line::of("an answer this tug does not know"),
    };
    let named = named(last, accounts);
    if named.is_empty() {
        return line;
    }
    let passed = named.into_iter().map(|passed| {
        account_name(&passed.account)
            .word(": ")
            .word(passed_word(passed))
    });
    line.word(" (").then(Line::join(passed, ", ")).word(")")
}

/// Selects which passed-over accounts to mention alongside the last decision.
///
/// After a refusal or a wait, every passed-over account is named because each
/// explains why no account served. After a served decision, only accounts that
/// failed the request or outranked the serving account (either as the current
/// account or by priority order) are listed. Eligible accounts that simply
/// ranked lower are omitted. Priority order reflects the current pool state, so
/// an account removed since the decision is named only if the request failed on
/// it.
fn named<'l>(last: &'l LastDecision, accounts: &[Account]) -> Vec<&'l PassedOver> {
    let mut by_priority: Vec<&Account> = accounts.iter().collect();
    by_priority.sort_by_key(|account| account.priority);
    let place = |id: u64| by_priority.iter().position(|account| account.id == id);
    let current = |id: u64| {
        accounts
            .iter()
            .any(|account| account.id == id && account.current)
    };
    let served = match &last.answer {
        DecisionAnswer::Serve { account, .. } => Some(place(account.id)),
        DecisionAnswer::Wait { .. }
        | DecisionAnswer::Refuse { .. }
        | DecisionAnswer::Unknown
        | _ => None,
    };
    last.passed_over
        .iter()
        .filter(|passed| match (passed.why, served) {
            (PassedOverWhy::Ranked, _) => false,
            (PassedOverWhy::Tried, _) | (_, None) => true,
            (PassedOverWhy::Cannot | PassedOverWhy::Unknown | _, Some(served)) => {
                let id = passed.account.id;
                let before = place(id)
                    .zip(served)
                    .is_some_and(|(at, served)| at < served);
                current(id) || before
            }
        })
        .collect()
}

/// How an account that served a request was reached, in words.
fn how_words(how: ServeHow) -> &'static str {
    match how {
        ServeHow::Current => "the current account",
        ServeHow::Moved => "the pool moved to it",
        ServeHow::Diverted => "around the current account",
        ServeHow::Recheck => "the recheck",
        ServeHow::Detour => "a detour for one request",
        ServeHow::SameAccount => "the same account again",
        ServeHow::CreditsRecheck => "the usage-credits recheck",
        ServeHow::Pinned => "a rule pin",
        ServeHow::Reserved => "its own reservation",
        ServeHow::Overflow => "an overflow reservation",
        ServeHow::CordonedKeep => "kept on a cordoned account",
        ServeHow::ExtraUsage => "extra-usage fallback",
        ServeHow::Distributed => "distributed to this account",
        ServeHow::Draining => "draining its pinned account",
        ServeHow::Untagged => "round-robin for an untagged request",
        ServeHow::Reclaimed => "reclaimed to a sooner-expiring account",
        ServeHow::Rollover => "moved off a rolled-over account",
        ServeHow::Unknown | _ => "a way this tug does not know",
    }
}

/// The pool's own answers, in words.
fn reply_words(reply: PoolReply) -> &'static str {
    match reply {
        PoolReply::Exhausted => "no account can serve it",
        PoolReply::Billing => "every account it could use is in a billing cooldown",
        PoolReply::Refused => "every account it could use refused it",
        PoolReply::KeptCreditsRefusal => "every account holds its model family for usage credits",
        PoolReply::Unrenewed => "no account it reached had a token that could be renewed",
        PoolReply::RateLimited => "a per-minute limit",
        PoolReply::BareRateLimit => "the provider limited the request itself",
        PoolReply::UpstreamFailed => "the provider could not be reached",
        PoolReply::ModelBlocked => "a model block rule refused it",
        PoolReply::ModelHeld => "a session model hold refused it",
        PoolReply::Reserved => "every matching account is reserved for another holder",
        PoolReply::RuleUnavailable => "no account named by its rule can serve it",
        PoolReply::PinnedAccountGone => "its pinned account was removed from the pool",
        PoolReply::PinnedAccountError => "its pinned account is in error",
        PoolReply::ModelUnsupported => "no eligible account supports the model",
        PoolReply::PinnedWrongProvider => "its pinned account belongs to another provider",
        PoolReply::Unknown | _ => "an answer this tug does not know",
    }
}

/// Why an account was passed over, in words: the request failed on it, or
/// the reason it cannot serve.
fn passed_word(passed: &PassedOver) -> &'static str {
    match (passed.why, passed.reason) {
        (PassedOverWhy::Tried, _) => "failed this request",
        (PassedOverWhy::Cannot, Some(reason)) => cannot_words(reason),
        (PassedOverWhy::Cannot, None) => "cannot serve it",
        (PassedOverWhy::Ranked, _) => "could serve it",
        (PassedOverWhy::Unknown | _, _) => "a reason this tug does not know",
    }
}
