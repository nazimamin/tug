//! `tug pin` and `tug unpin`: pin one session to one or more accounts (hard or
//! soft, optionally per model and time-limited) and remove session pins.

use tug_protocol::{
    AccountChoiceKind, AddedRule, NewRule, RuleAccountsSpec, RuleEndSpec, RuleScopeSpec,
    RuleWhenSpec, RulesChanged, Text, UnpinRequest,
};

use crate::account;
use crate::cli::{PinArgs, UnpinArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;
use crate::session_ref::{self, Failure as SessionFailure};

/// `tug pin` with `args`, in `context`.
pub(crate) async fn pin(args: &PinArgs, context: &mut Context) -> Result<Exit, Error> {
    if args.soft && args.hard {
        return Err(SessionFailure::BothStrengthFlags.into());
    }
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let list = client.accounts().await?;
    let mut account_ids = Vec::with_capacity(args.accounts.len());
    let mut account_names = Vec::with_capacity(args.accounts.len());
    for query in &args.accounts {
        let found = account::resolve(&list.accounts, query, args.org.as_deref())?;
        account_ids.push(found.id);
        account_names.push(found.name.clone());
    }
    let models = session_ref::model_patterns(&args.model)?;
    let ends = session_ref::rule_end(
        args.for_duration.as_deref(),
        args.until,
        RuleEndSpec::Cleared,
    )?;
    let kind = if args.soft {
        AccountChoiceKind::Prefer
    } else {
        AccountChoiceKind::Only
    };
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id.clone(),
        },
        when: RuleWhenSpec {
            provider: None,
            models: models.clone(),
        },
        accounts: Some(RuleAccountsSpec {
            kind,
            accounts: account_ids,
        }),
        model: None,
        reserve: None,
        on_unavailable: args.on_unavailable.map(session_ref::on_unavailable),
        ends,
    };
    let added = client.add_rule(&req).await?;
    if args.json {
        context.print_json(&added)?;
        return Ok(Exit::SUCCESS);
    }
    if added.session_seen == Some(false) {
        context.say(
            &Line::of("tug: warning: session \"")
                .text(&Text::new(&session.id))
                .word("\" has not sent traffic recently; pin saved anyway"),
        );
    }
    context.print(&render_pinned(&added, &account_names, &models, args.soft));
    Ok(Exit::SUCCESS)
}

/// `tug unpin` with `args`, in `context`.
pub(crate) async fn unpin(args: &UnpinArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let models = session_ref::model_patterns(&args.model)?;
    let changed = client
        .unpin(&UnpinRequest {
            session: session.id.clone(),
            launch: session.launch,
            models: models.clone(),
        })
        .await?;
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(&render_unpinned(&session.id, &models, changed));
    Ok(Exit::SUCCESS)
}

fn render_pinned(added: &AddedRule, names: &[Text], models: &[String], soft: bool) -> Line {
    let joined = Line::join(names.iter().map(|n| Line::new().text(n)), ", ");
    let mut line = Line::of("Pinned session ")
        .text(&Text::new(match &added.rule.scope {
            tug_protocol::RuleScope::Session { session } => session.as_str(),
            tug_protocol::RuleScope::Launch { .. }
            | tug_protocol::RuleScope::Profile { .. }
            | tug_protocol::RuleScope::Standing { .. }
            | tug_protocol::RuleScope::Unknown
            | _ => added.rule.id.as_str(),
        }))
        .word(if soft { " (soft) to " } else { " to " })
        .then(joined);
    if !models.is_empty() {
        line = line.word(" for ").text(&Text::new(&models.join(", ")));
    }
    line.word(" (rule ").text(&added.rule.id).word(").")
}

fn render_unpinned(session: &str, models: &[String], changed: RulesChanged) -> Line {
    if changed.changed == 0 {
        return Line::of("No pins matched session ")
            .text(&Text::new(session))
            .word(".");
    }
    let mut line = Line::of("Unpinned session ").text(&Text::new(session));
    if !models.is_empty() {
        line = line.word(" for ").text(&Text::new(&models.join(", ")));
    }
    line.word(" (")
        .shown(changed.changed)
        .word(if changed.changed == 1 {
            " rule updated)."
        } else {
            " rules updated)."
        })
}
