//! `tug hold-model`: hold a session's main task to one or more models (`only`),
//! block models across all roles including subagents and advisors (`--never`),
//! or clear the session's model hold (`--clear`).

use tug_protocol::{
    ClearModelHoldRequest, ModelChoiceKind, NewRule, RuleEndSpec, RuleModelSpec, RuleScopeSpec,
    RuleWhenSpec, Text,
};

use crate::cli::HoldModelArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;
use crate::session_ref::{self, Failure as SessionFailure};

/// `tug hold-model` with `args`, in `context`.
pub(crate) async fn run(args: &HoldModelArgs, context: &mut Context) -> Result<Exit, Error> {
    if args.clear {
        if !args.models.is_empty()
            || args.never
            || args.for_duration.is_some()
            || args.until.is_some()
        {
            return Err(SessionFailure::ClearConflict.into());
        }
        return clear(args, context).await;
    }
    if args.models.is_empty() {
        return Err(SessionFailure::MissingModels.into());
    }
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let patterns = session_ref::model_patterns(&args.models)?;
    let ends = session_ref::rule_end(
        args.for_duration.as_deref(),
        args.until,
        RuleEndSpec::Cleared,
    )?;
    let kind = if args.never {
        ModelChoiceKind::Never
    } else {
        ModelChoiceKind::Only
    };
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id.clone(),
        },
        when: RuleWhenSpec::default(),
        accounts: None,
        model: Some(RuleModelSpec {
            kind,
            patterns: patterns.clone(),
        }),
        reserve: None,
        on_unavailable: None,
        ends,
    };
    let added = client.add_rule(&req).await?;
    if args.json {
        context.print_json(&added)?;
        return Ok(Exit::SUCCESS);
    }
    let verb = if args.never {
        "Blocked models "
    } else {
        "Held session "
    };
    let line = if args.never {
        Line::of(verb)
            .text(&Text::new(&patterns.join(", ")))
            .word(" on session ")
            .text(&Text::new(&session.id))
            .word(" (rule ")
            .text(&added.rule.id)
            .word(").")
    } else {
        Line::of(verb)
            .text(&Text::new(&session.id))
            .word(" to ")
            .text(&Text::new(&patterns.join(", ")))
            .word(" (rule ")
            .text(&added.rule.id)
            .word(").")
    };
    context.print(&line);
    Ok(Exit::SUCCESS)
}

async fn clear(args: &HoldModelArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let session = session_ref::resolve(&client, &args.session, context).await?;
    let changed = client
        .clear_model_hold(&ClearModelHoldRequest {
            session: session.id.clone(),
        })
        .await?;
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    if changed.changed == 0 {
        context.print(
            &Line::of("No session model hold matched ")
                .text(&Text::new(&session.id))
                .word("."),
        );
    } else {
        context.print(
            &Line::of("Cleared model hold on session ")
                .text(&Text::new(&session.id))
                .word(" (")
                .shown(changed.changed)
                .word(if changed.changed == 1 {
                    " rule updated)."
                } else {
                    " rules updated)."
                }),
        );
    }
    Ok(Exit::SUCCESS)
}
