//! `tug reserve` and `tug unreserve`: reserve an account (or specific models on
//! an account) for a session or named profile, and release reservations.
//!
//! Profile reservations edit `config.toml` via `PATCH /v1/settings` when the
//! server is running, or directly via `ConfigFile::edit` when the server is
//! down, matching `tug threshold` and `tug accounts priority`.

use tug_client::Error as ClientError;
use tug_config::{Edit, ReservationConfig};
use tug_domain::{AccountName, ModelPattern, ProfileName, ReserveOthers as DomainOthers};
use tug_protocol::{
    NewRule, ReserveOthers, RuleEndSpec, RuleReservationSpec, RuleScopeSpec, RuleWhenSpec,
    SettingsEdit, Text, UnreserveRequest,
};

use crate::account;
use crate::cli::{ReserveArgs, UnreserveArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;
use crate::session_ref;
use crate::settings;

/// `tug reserve` with `args`, in `context`.
pub(crate) async fn reserve(args: &ReserveArgs, context: &mut Context) -> Result<Exit, Error> {
    let models = session_ref::model_patterns(&args.model)?;
    let others = if args.overflow {
        ReserveOthers::Overflow
    } else {
        ReserveOthers::Never
    };
    if let Some(profile) = &args.profile {
        return reserve_profile(args, profile, &models, others, context).await;
    }
    if args.permanent && args.for_duration.is_some() {
        return Err(session_ref::Failure::PermanentWithFor.into());
    }
    let client = server::client(context)?;
    let acct = account::find(&client, &args.account, args.org.as_deref()).await?;
    let session_query = args.session.as_deref().unwrap_or(".");
    let session = session_ref::resolve(&client, session_query, context).await?;
    let default_end = if args.permanent {
        RuleEndSpec::Cleared
    } else {
        RuleEndSpec::SessionEnd
    };
    let ends = session_ref::rule_end(args.for_duration.as_deref(), None, default_end)?;
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id.clone(),
        },
        when: RuleWhenSpec {
            provider: None,
            models: models.clone(),
        },
        // A standalone reservation prefers the reserved account for its holder
        // without imposing a hard `only` pin, so the holder falls back to the
        // pool if the account is spent and `unreserve` or idle release removes
        // the rule cleanly.
        accounts: None,
        model: None,
        reserve: Some(RuleReservationSpec {
            account: acct.id,
            models: models.clone(),
            others,
            permanent: args.permanent,
        }),
        on_unavailable: None,
        ends,
    };
    let added = client.add_rule(&req).await?;
    if args.json {
        context.print_json(&added)?;
        return Ok(Exit::SUCCESS);
    }
    let mut line = Line::of("Reserved \"").text(&acct.name).word("\"");
    if !models.is_empty() {
        line = line
            .word(" (")
            .text(&Text::new(&models.join(", ")))
            .word(")");
    }
    line = line.word(" for session ").text(&Text::new(&session.id));
    if args.overflow {
        line = line.word(" [overflow]");
    }
    if args.permanent {
        line = line.word(" [permanent]");
    }
    context.print(&line.word(" (rule ").text(&added.rule.id).word(")."));
    Ok(Exit::SUCCESS)
}

async fn reserve_profile(
    args: &ReserveArgs,
    profile: &str,
    models: &[String],
    others: ReserveOthers,
    context: &mut Context,
) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match client.accounts().await {
        Ok(list) => {
            let acct = account::resolve(&list.accounts, &args.account, args.org.as_deref())?;
            let edit = SettingsEdit::UpsertProfileReservation {
                profile: profile.to_owned(),
                account: acct.id,
                models: models.to_vec(),
                others,
                permanent: args.permanent,
            };
            let changed = settings::on_server(&client, &[edit]).await?;
            if args.json {
                context.print_json(&changed)?;
                return Ok(Exit::SUCCESS);
            }
            print_profile_reserved(
                &acct.name,
                profile,
                models,
                args.overflow,
                args.permanent,
                context,
            );
            Ok(Exit::SUCCESS)
        }
        Err(ClientError::NotRunning) => {
            let profile_name = ProfileName::new(profile).map_err(|_| {
                Error::Session(session_ref::Failure::InvalidProfile(Text::new(profile)))
            })?;
            let acct_name = AccountName::new(&args.account)
                .map_err(|_| Error::InvalidName(Text::new(&args.account)))?;
            let parsed_models: Vec<ModelPattern> = models
                .iter()
                .map(|m| ModelPattern::new(m))
                .collect::<Result<_, _>>()
                .map_err(|_| {
                    Error::Session(session_ref::Failure::InvalidPattern(Text::new(
                        &models.join(","),
                    )))
                })?;
            let domain_others = if args.overflow {
                DomainOthers::Overflow
            } else {
                DomainOthers::Never
            };
            let res = ReservationConfig {
                account: acct_name.clone(),
                models: parsed_models,
                others: domain_others,
                permanent: args.permanent,
            };
            let (_, edited) = settings::on_file(
                context,
                vec![Edit::UpsertProfileReservation {
                    profile: profile_name,
                    reservation: res,
                }],
            )
            .await?;
            if args.json {
                let changed = settings::changed_on_file(&edited, Vec::new());
                context.print_json(&changed)?;
                return Ok(Exit::SUCCESS);
            }
            print_profile_reserved(
                &Text::new(acct_name.as_str()),
                profile,
                models,
                args.overflow,
                args.permanent,
                context,
            );
            context.say(&Line::of(
                "tug: saved to config.toml (the server is not running; takes effect at next start)",
            ));
            Ok(Exit::SUCCESS)
        }
        Err(error) => Err(error.into()),
    }
}

fn print_profile_reserved(
    account_name: &Text,
    profile: &str,
    models: &[String],
    overflow: bool,
    permanent: bool,
    context: &mut Context,
) {
    let mut line = Line::of("Reserved \"").text(account_name).word("\"");
    if !models.is_empty() {
        line = line
            .word(" (")
            .text(&Text::new(&models.join(", ")))
            .word(")");
    }
    line = line.word(" for profile ").text(&Text::new(profile));
    if overflow {
        line = line.word(" [overflow]");
    }
    if permanent {
        line = line.word(" [permanent]");
    }
    context.print(&line.word("."));
}

/// `tug unreserve` with `args`, in `context`.
pub(crate) async fn unreserve(args: &UnreserveArgs, context: &mut Context) -> Result<Exit, Error> {
    let models = session_ref::model_patterns(&args.model)?;
    if let Some(profile) = &args.profile {
        return unreserve_profile(args, profile, &models, context).await;
    }
    let Some(account_query) = &args.account else {
        return Err(session_ref::Failure::MissingAccount.into());
    };
    let client = server::client(context)?;
    let acct = account::find(&client, account_query, args.org.as_deref()).await?;
    let session = match &args.session {
        Some(q) => Some(session_ref::resolve(&client, q, context).await?.id),
        None => None,
    };
    let changed = client
        .unreserve(&UnreserveRequest {
            account: acct.id,
            session,
            models: models.clone(),
        })
        .await?;
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    if changed.changed == 0 {
        context.print(
            &Line::of("No reservations matched account \"")
                .text(&acct.name)
                .word("\"."),
        );
    } else {
        context.print(
            &Line::of("Cleared reservation on \"")
                .text(&acct.name)
                .word("\" (")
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

async fn unreserve_profile(
    args: &UnreserveArgs,
    profile: &str,
    models: &[String],
    context: &mut Context,
) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let edit = SettingsEdit::RemoveProfileReservation {
        profile: profile.to_owned(),
        models: models.to_vec(),
    };
    match settings::on_server(&client, &[edit]).await {
        Ok(changed) => {
            if args.json {
                context.print_json(&changed)?;
                return Ok(Exit::SUCCESS);
            }
            context.print(
                &Line::of("Cleared reservation for profile ")
                    .text(&Text::new(profile))
                    .word("."),
            );
            Ok(Exit::SUCCESS)
        }
        Err(Error::Call(ClientError::NotRunning)) => {
            let profile_name = ProfileName::new(profile).map_err(|_| {
                Error::Session(session_ref::Failure::InvalidProfile(Text::new(profile)))
            })?;
            let parsed_models: Vec<ModelPattern> = models
                .iter()
                .map(|m| ModelPattern::new(m))
                .collect::<Result<_, _>>()
                .map_err(|_| {
                    Error::Session(session_ref::Failure::InvalidPattern(Text::new(
                        &models.join(","),
                    )))
                })?;
            let (_, edited) = settings::on_file(
                context,
                vec![Edit::RemoveProfileReservation {
                    profile: profile_name,
                    models: parsed_models,
                }],
            )
            .await?;
            if args.json {
                let changed = settings::changed_on_file(&edited, Vec::new());
                context.print_json(&changed)?;
                return Ok(Exit::SUCCESS);
            }
            context.print(
                &Line::of("Cleared reservation for profile ")
                    .text(&Text::new(profile))
                    .word("."),
            );
            context.say(&Line::of(
                "tug: saved to config.toml (the server is not running; takes effect at next start)",
            ));
            Ok(Exit::SUCCESS)
        }
        Err(error) => Err(error),
    }
}
