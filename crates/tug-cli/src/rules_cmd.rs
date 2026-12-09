//! `tug rules [list|show|add|rm]`: inspect active rules across sessions,
//! launches, profiles, and config, and add or remove standing `[[rules]]` or
//! saved rules.

use tug_domain::RuleName;
use tug_protocol::{
    AccountChoiceKind, ModelChoiceKind, Provider, ReserveOthers, Rule, RuleAccountsSpec, RuleEnd,
    RuleList, RuleModelSpec, RuleScope, RuleWhenSpec, SettingsEdit, Text, ThresholdKey,
};

use crate::account;
use crate::cli::{
    BucketArg, RuleAddArgs, RuleColorArg, RuleProviderArg, RuleRmArgs, RuleShowArgs, RulesAction,
    RulesArgs, RulesListArgs,
};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Ago, Span, account_name, millis};
use crate::out::Line;
use crate::server;
use crate::session_ref;
use crate::settings;

/// Failures specific to `tug rules`.
#[derive(Debug)]
pub(crate) enum Failure {
    BothAccountLists,
    BothModelLists,
    EmptyStandingRule,
    InvalidRuleName(Text),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Rule(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        Exit::USAGE
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::BothAccountLists => {
                vec![Line::of(
                    "tug: choose either --accounts or --prefer, not both",
                )]
            }
            Failure::BothModelLists => vec![Line::of(
                "tug: choose either --model-only or --model-never, not both",
            )],
            Failure::EmptyStandingRule => vec![Line::of(
                "tug: a standing rule needs at least one of --accounts, --prefer, --model-only, --model-never, or --bucket",
            )],
            Failure::InvalidRuleName(name) => vec![
                Line::of("tug: \"")
                    .text(name)
                    .word("\" is not a valid standing rule name"),
            ],
        }
    }
}

/// `tug rules` with `args`, in `context`.
pub(crate) async fn run(args: &RulesArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => list(&args.list, context).await,
        Some(RulesAction::List(list_args)) => list(list_args, context).await,
        Some(RulesAction::Show(show_args)) => show(show_args, context).await,
        Some(RulesAction::Add(add_args)) => add(add_args, context).await,
        Some(RulesAction::Rm(rm_args)) => rm(rm_args, context).await,
    }
}

async fn list(args: &RulesListArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let list = client.rules().await?;
    if args.json {
        context.print_json(&list)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render_list(&list, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

async fn show(args: &RuleShowArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let rule = client.rule(&args.id).await?;
    if args.json {
        context.print_json(&rule)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render_detail(&rule, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

async fn add(args: &RuleAddArgs, context: &mut Context) -> Result<Exit, Error> {
    if RuleName::new(&args.name).is_err() {
        return Err(Failure::InvalidRuleName(Text::new(&args.name)).into());
    }
    if !args.accounts.is_empty() && !args.prefer.is_empty() {
        return Err(Failure::BothAccountLists.into());
    }
    if !args.model_only.is_empty() && !args.model_never.is_empty() {
        return Err(Failure::BothModelLists.into());
    }
    if args.accounts.is_empty()
        && args.prefer.is_empty()
        && args.model_only.is_empty()
        && args.model_never.is_empty()
        && args.bucket.is_none()
    {
        return Err(Failure::EmptyStandingRule.into());
    }
    let client = server::client(context)?;
    let account_list = client.accounts().await?;
    let org = args.org.as_deref();
    let accounts = if !args.accounts.is_empty() {
        Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Only,
            accounts: resolve_accounts(&account_list.accounts, &args.accounts, org)?,
        })
    } else if !args.prefer.is_empty() {
        Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Prefer,
            accounts: resolve_accounts(&account_list.accounts, &args.prefer, org)?,
        })
    } else {
        None
    };
    let model = if !args.model_only.is_empty() {
        Some(RuleModelSpec {
            kind: ModelChoiceKind::Only,
            patterns: session_ref::model_patterns(&args.model_only)?,
        })
    } else if !args.model_never.is_empty() {
        Some(RuleModelSpec {
            kind: ModelChoiceKind::Never,
            patterns: session_ref::model_patterns(&args.model_never)?,
        })
    } else {
        None
    };
    let match_models = session_ref::model_patterns(&args.match_models)?;
    let provider = args
        .provider
        .map(|p| match p {
            RuleProviderArg::Anthropic => Provider::Anthropic,
            RuleProviderArg::Codex => Provider::Codex,
        })
        .or_else(|| (!args.model_only.is_empty()).then_some(Provider::Anthropic));
    let bucket = args.bucket.map(|b| match b {
        BucketArg::Unified7d => ThresholdKey::Unified7d,
        BucketArg::Unified7dSonnet => ThresholdKey::Unified7dSonnet,
        BucketArg::Unified7dFable => ThresholdKey::Unified7dFable,
    });
    let color = args.color.map(|c| match c {
        RuleColorArg::Red => tug_protocol::RuleColor::Red,
        RuleColorArg::Green => tug_protocol::RuleColor::Green,
        RuleColorArg::Yellow => tug_protocol::RuleColor::Yellow,
        RuleColorArg::Blue => tug_protocol::RuleColor::Blue,
        RuleColorArg::Magenta => tug_protocol::RuleColor::Magenta,
        RuleColorArg::Cyan => tug_protocol::RuleColor::Cyan,
    });
    let edit = SettingsEdit::UpsertStandingRule {
        name: args.name.clone(),
        when: RuleWhenSpec {
            provider,
            models: match_models,
        },
        accounts,
        model,
        bucket,
        on_unavailable: args.on_unavailable.map(session_ref::on_unavailable),
        provider,
        color,
    };
    let changed = settings::on_server(&client, &[edit]).await?;
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(
        &Line::of("Saved standing rule \"")
            .text(&Text::new(&args.name))
            .word("\"."),
    );
    Ok(Exit::SUCCESS)
}

async fn rm(args: &RuleRmArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let standing_name = if args.standing {
        let name = args.id.strip_prefix("standing:").unwrap_or(&args.id);
        if RuleName::new(name).is_err() {
            return Err(Failure::InvalidRuleName(Text::new(name)).into());
        }
        Some(name.to_owned())
    } else {
        let list = client.rules().await?;
        list.rules.iter().find_map(|r| {
            if let RuleScope::Standing { name } = &r.scope
                && (r.id.as_str() == args.id || name.as_str() == args.id)
            {
                Some(name.as_str().to_owned())
            } else {
                None
            }
        })
    };
    if let Some(name) = standing_name {
        let edit = SettingsEdit::RemoveStandingRule { name: name.clone() };
        let changed = settings::on_server(&client, &[edit]).await?;
        if args.json {
            context.print_json(&changed)?;
            return Ok(Exit::SUCCESS);
        }
        context.print(
            &Line::of("Removed standing rule \"")
                .text(&Text::new(&name))
                .word("\"."),
        );
        return Ok(Exit::SUCCESS);
    }
    client.remove_rule(&args.id).await?;
    if args.json {
        context.print_json(&serde_json::json!({ "removed": args.id }))?;
        return Ok(Exit::SUCCESS);
    }
    context.print(
        &Line::of("Removed rule ")
            .text(&Text::new(&args.id))
            .word("."),
    );
    Ok(Exit::SUCCESS)
}

fn resolve_accounts(
    accounts: &[tug_protocol::Account],
    queries: &[String],
    org: Option<&str>,
) -> Result<Vec<u64>, Error> {
    queries
        .iter()
        .map(|q| Ok(account::resolve(accounts, q, org)?.id))
        .collect()
}

/// Renders `tug rules list`.
pub(crate) fn render_list(list: &RuleList, now: i64) -> Vec<Line> {
    if list.rules.is_empty() {
        return vec![Line::of("No active rules.")];
    }
    list.rules
        .iter()
        .map(|rule| summary_line(rule, now))
        .collect()
}

/// Renders `tug rules show <id>`.
pub(crate) fn render_detail(rule: &Rule, now: i64) -> Vec<Line> {
    let mut lines = vec![
        Line::of("Rule ").text(&rule.id),
        Line::of("  Scope:    ").then(scope_label(&rule.scope)),
    ];
    append_rule_constraints(&mut lines, rule);
    lines.push(Line::of("  Ends:     ").then(end_label(&rule.ends, now)));
    lines.push(Line::of("  Created:  ").shown(Ago(now - rule.created_at.unix_millis())));
    if rule.shadowed {
        lines.push(Line::of("  Note:     shadowed by a standing model block"));
    } else if let Some(target) = &rule.target {
        lines.push(Line::of("  Target:   ").then(account_name(target)));
    }
    lines
}

fn append_rule_constraints(lines: &mut Vec<Line>, rule: &Rule) {
    if let Some(provider) = rule.when.provider {
        lines.push(Line::of("  Provider: ").word(provider.as_str()));
    }
    if !rule.when.models.is_empty() {
        lines.push(Line::of("  When:     ").then(join_texts(&rule.when.models)));
    }
    if let Some(accounts) = &rule.accounts {
        lines.push(
            Line::of("  Accounts: ")
                .word(accounts.kind.as_str())
                .word(" ")
                .then(Line::join(accounts.accounts.iter().map(account_name), ", ")),
        );
    }
    if let Some(model) = &rule.model {
        lines.push(
            Line::of("  Model:    ")
                .word(model.kind.as_str())
                .word(" ")
                .then(join_texts(&model.patterns)),
        );
    }
    if let Some(res) = &rule.reserve {
        lines.push(Line::of("  Reserve:  ").then(reserve_detail(res)));
    }
    if let Some(bucket) = rule.bucket {
        lines.push(Line::of("  Bucket:   ").word(bucket.as_str()));
    }
    if let Some(policy) = rule.on_unavailable {
        lines.push(Line::of("  On unav:  ").word(policy.as_str()));
    }
}

fn reserve_detail(res: &tug_protocol::RuleReservation) -> Line {
    let mut line = account_name(&res.account);
    if !res.models.is_empty() {
        line = line.word(" (").then(join_texts(&res.models)).word(")");
    }
    if res.others == ReserveOthers::Overflow {
        line = line.word(" [overflow]");
    }
    if res.permanent {
        line = line.word(" [permanent]");
    }
    line
}

fn join_texts(items: &[Text]) -> Line {
    Line::join(items.iter().map(|m| Line::new().text(m)), ", ")
}

pub(crate) fn summary_line(rule: &Rule, now: i64) -> Line {
    let mut parts = vec![scope_label(&rule.scope)];
    append_summary_parts(&mut parts, rule);
    if rule.shadowed {
        parts.push(Line::of("[shadowed]"));
    } else if let Some(t) = &rule.target {
        parts.push(Line::of("-> ").then(account_name(t)));
    }
    let mut line = Line::new()
        .text(&rule.id)
        .word("  ")
        .then(Line::join(parts, " | "));
    if !matches!(rule.ends, RuleEnd::Cleared) {
        line = line.word("  (").then(end_label(&rule.ends, now)).word(")");
    }
    line
}

fn append_summary_parts(parts: &mut Vec<Line>, rule: &Rule) {
    if !rule.when.models.is_empty() {
        parts.push(Line::of("when ").then(join_texts(&rule.when.models)));
    } else if let Some(provider) = rule.when.provider {
        parts.push(Line::of("when ").word(provider.as_str()));
    }
    if let Some(a) = &rule.accounts {
        parts.push(
            Line::of(a.kind.as_str())
                .word(" ")
                .then(Line::join(a.accounts.iter().map(account_name), ", ")),
        );
    }
    if let Some(m) = &rule.model {
        parts.push(
            Line::of("model ")
                .word(m.kind.as_str())
                .word(" ")
                .then(join_texts(&m.patterns)),
        );
    }
    if let Some(r) = &rule.reserve {
        parts.push(Line::of("reserve ").then(reserve_detail(r)));
    }
}

pub(crate) fn scope_label(scope: &RuleScope) -> Line {
    match scope {
        RuleScope::Session { session } => Line::of("session ").text(session),
        RuleScope::Launch { launch } => Line::of("launch ").shown(*launch),
        RuleScope::Profile { profile } => Line::of("profile ").text(profile),
        RuleScope::Standing { name } => Line::of("standing ").text(name),
        RuleScope::Unknown | _ => Line::of("unknown scope"),
    }
}

pub(crate) fn end_label(ends: &RuleEnd, now: i64) -> Line {
    match ends {
        RuleEnd::Cleared => Line::of("until cleared"),
        RuleEnd::SessionEnd => Line::of("until exit"),
        RuleEnd::At { at } => {
            let delta = at.unix_millis() - now;
            if delta > 0 {
                Line::of("ends in ").shown(Span(delta))
            } else {
                Line::of("expired ").shown(Ago(-delta))
            }
        }
        RuleEnd::Unknown | _ => Line::of("unknown end"),
    }
}
