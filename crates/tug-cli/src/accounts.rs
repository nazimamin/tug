//! `tug accounts`: list, rename, remove, enable, disable, cordon, uncordon,
//! release, order, and configure accounts through the control API.
//!
//! Listing reads state solely from the server without performing side effects.

use tug_client::{Client, Error as ClientError};
use tug_domain::Time;
use tug_protocol::{
    Account, AccountList, AccountState, AuthKind, CheckRoutingRequest, ErrorCode, Place,
    RenameAccount, ReplaceCredential, Secret, SetAccountRouting, SettingsEdit, Source, Text,
};

use crate::account;
use crate::cli::{
    AccountModelsArgs, AccountsAction, AccountsArgs, ActionArgs, EndsArgs, ListArgs, PriorityArgs,
    RenameArgs, RoutingArgs,
};
use crate::execute::Context;
use crate::exit::{Error, Exit, START_IT, TABLE_LEFT};
use crate::format::{millis, plan_line};
use crate::out::Line;
use crate::server;
use crate::session_ref;
use crate::settings;

/// `tug accounts` with `args`, in `context`.
pub(crate) async fn run(args: &AccountsArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => list(&args.list, context).await,
        Some(AccountsAction::List(list_args)) => list(list_args, context).await,
        Some(AccountsAction::Rename(rename_args)) => rename(rename_args, context).await,
        Some(AccountsAction::Remove(remove_args)) => remove(remove_args, context).await,
        Some(AccountsAction::Priority(priority_args)) => priority(priority_args, context).await,
        Some(AccountsAction::Ends(ends_args)) => ends(ends_args, context).await,
        Some(AccountsAction::SetKey(set_key_args)) => set_key(set_key_args, context).await,
        Some(action) => run_state_action(action, context).await,
    }
}

async fn run_state_action(action: &AccountsAction, context: &mut Context) -> Result<Exit, Error> {
    match action {
        AccountsAction::Enable(args) => set_enabled(args, true, context).await,
        AccountsAction::Disable(args) => set_enabled(args, false, context).await,
        AccountsAction::Cordon(args) => set_cordoned(args, true, context).await,
        AccountsAction::Uncordon(args) => set_cordoned(args, false, context).await,
        AccountsAction::Release(args) => release(args, context).await,
        AccountsAction::Models(args) => models(args, context).await,
        AccountsAction::Routing(args) => routing(args, context).await,
        AccountsAction::List(_)
        | AccountsAction::Rename(_)
        | AccountsAction::Remove(_)
        | AccountsAction::Priority(_)
        | AccountsAction::Ends(_)
        | AccountsAction::SetKey(_) => Ok(Exit::SUCCESS),
    }
}

async fn list(args: &ListArgs, context: &mut Context) -> Result<Exit, Error> {
    let list = server::client(context)?.accounts().await?;
    if args.json {
        context.print_json(&list)?;
        return Ok(Exit::SUCCESS);
    }
    for line in render(&list, args.verbose, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

/// The list at `now`, in milliseconds since 1970: for each account its name,
/// its plan and how it came, its priority and a state that is not active, then
/// its email address where it differs from the name, its organization, its ID,
/// and with `verbose` when its access token expires and its UUID.
pub(crate) fn render(list: &AccountList, verbose: bool, now: i64) -> Vec<Line> {
    if list.accounts.is_empty() {
        return vec![
            Line::of("No accounts."),
            Line::of("Add one with: tug login, or tug import claude-code"),
        ];
    }
    let mut lines = Vec::new();
    for account in &list.accounts {
        lines.push(head(account));
        push_account_details(&mut lines, account);
        lines.push(Line::of("       ID:    ").shown(account.id));
        if verbose {
            push_verbose_lines(&mut lines, account, now);
        }
    }
    lines
}

fn push_account_details(lines: &mut Vec<Line>, account: &Account) {
    let identity = account.identity.as_ref();
    let email = identity.and_then(|identity| identity.email.as_ref());
    if let Some(email) = email.filter(|email| **email != account.name) {
        lines.push(Line::of("       Email: ").text(email));
    }
    if let Some(organization) =
        identity.and_then(|identity| identity.org_name.as_ref().or(identity.org_uuid.as_ref()))
    {
        lines.push(Line::of("       Org:   ").text(organization));
    }
    if let Some(workspace) = identity.and_then(|identity| identity.workspace_id.as_ref()) {
        lines.push(Line::of("       WS:    ").text(workspace));
    }
    if !account.allowed_models.is_empty() {
        lines.push(Line::of("       Models: ").then(Line::join(
            account.allowed_models.iter().map(|m| Line::new().text(m)),
            ", ",
        )));
    }
    if let Some(upstream) = account.upstream.as_ref() {
        let mut line = Line::of("       Up:    ").text(upstream);
        if account.is_local_upstream {
            line = line.word(" (local)");
        }
        lines.push(line);
    }
    if let Some(route) = account.routing.as_ref() {
        lines.push(Line::of("       Route: ").text(route));
    }
    if let Some(path) = account.import_from.as_ref() {
        lines.push(Line::of("       Import: ").text(path));
    }
}

fn push_verbose_lines(lines: &mut Vec<Line>, account: &Account, now: i64) {
    if account.auth_kind == AuthKind::ApiKey {
        lines.push(Line::of("       Auth:  API key"));
    } else if let Some(login) = &account.login {
        let prefix = if login.long_lived {
            "       Token: long-lived, "
        } else {
            "       Token: "
        };
        lines.push(Line::of(prefix).then(expires(login.expires_at.unix_millis() - now)));
    }
    let identity = account.identity.as_ref();
    if let Some(uuid) = identity.and_then(|identity| identity.account_uuid.as_ref()) {
        lines.push(Line::of("       UUID:  ").text(uuid));
    }
    if let Some(codex_id) = identity.and_then(|identity| identity.codex_account_id.as_ref()) {
        lines.push(Line::of("       Codex: ").text(codex_id));
    }
}

/// `> work (Claude Max, login) prio 0 disabled`. The marker stands, which no
/// command takes.
fn head(account: &Account) -> Line {
    let marker = if account.current { "> " } else { "  " };
    let line = if account.auth_kind == AuthKind::ApiKey {
        Line::of(marker)
            .text(&account.name)
            .word(" (")
            .word(crate::format::provider_word(account.provider))
            .word(", api_key)  prio ")
            .shown(account.priority)
    } else {
        let source = match account.source {
            Some(Source::Login) => Some("login"),
            Some(Source::Import) => Some("import"),
            Some(_) | None => None,
        };
        let plan =
            plan_line(account.provider, &account.plan).unwrap_or_else(|| Line::of("plan unknown"));
        let line = Line::of(marker).text(&account.name).word(" (").then(plan);
        let line = match source {
            Some(source) => line.word(", ").word(source),
            None => line,
        };
        let line = if account.login.as_ref().is_some_and(|login| login.long_lived) {
            line.word(", long-lived")
        } else {
            line
        };
        line.word(")  prio ").shown(account.priority)
    };
    let states = head_states(account);
    if states.is_empty() {
        line
    } else {
        line.word("  ").then(Line::join(states, " / "))
    }
}

fn head_states(account: &Account) -> Vec<Line> {
    let mut states = Vec::new();
    if account.disabled {
        states.push(Line::of("disabled"));
    }
    if account.cordoned_at.is_some() {
        states.push(Line::of("cordoned"));
    }
    match account.state {
        AccountState::Ok => {}
        AccountState::Resting { .. } => states.push(Line::of("resting")),
        AccountState::Error { .. } => states.push(Line::of("error")),
        AccountState::Unknown | _ => states.push(Line::of("in a state this tug does not know")),
    }
    if crate::status::is_unidentified(account) {
        states.push(Line::of("unidentified"));
    }
    states
}

/// When an access token expires, `left` milliseconds from now.
fn expires(left: i64) -> Line {
    if left <= 0 {
        return Line::of("expired");
    }
    let minutes = left.unsigned_abs() / 60_000;
    let hours = minutes / 60;
    if hours > 0 {
        Line::of("expires in ")
            .shown(hours)
            .word("h ")
            .shown(minutes % 60)
            .word("m")
    } else {
        Line::of("expires in ").shown(minutes).word("m")
    }
}

/// `Renamed "<old>" to "<new>".`.
async fn rename(args: &RenameArgs, context: &mut Context) -> Result<Exit, Error> {
    account::new_name(&args.name)?;
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    let new = RenameAccount {
        name: args.name.clone(),
    };
    // The rename edits the config file, so a held lock is asked again as the
    // settings commands ask.
    let renamed = settings::asking_again(&client, || client.rename_account(account.id, &new))
        .await
        .map_err(|error| {
            if let Error::Call(ClientError::Refused(problem)) = &error
                && problem.code == ErrorCode::ConfigTableExists
            {
                return Failure::TableLeft(Text::new(args.name.trim())).into();
            }
            error
        })?;
    if args.json {
        context.print_json(&renamed)?;
    } else {
        context.print(
            &Line::of("Renamed \"")
                .text(&account.name)
                .word("\" to \"")
                .text(&renamed.name)
                .word("\"."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `Removed account "<name>".`, and a warning when its table stayed in the
/// config file.
async fn remove(args: &ActionArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    let removed = client.remove_account(account.id).await?;
    if args.json {
        context.print_json(&removed)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(
        &Line::of("Removed account \"")
            .text(&account.name)
            .word("\"."),
    );
    if removed.table_left {
        context.say(
            &Line::of("tug: warning: the table of \"")
                .text(&account.name)
                .word("\" stayed in the config file, and the next account to take the name takes its settings."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `Enabled account "<name>".` or `Disabled account "<name>".`.
async fn set_enabled(
    args: &ActionArgs,
    enabled: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    let changed = if enabled {
        client.enable_account(account.id).await?
    } else {
        client.disable_account(account.id).await?
    };
    if args.json {
        context.print_json(&changed)?;
    } else {
        let verb = if enabled { "Enabled" } else { "Disabled" };
        context.print(
            &Line::of(verb)
                .word(" account \"")
                .text(&changed.name)
                .word("\"."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `tug accounts cordon` and `tug accounts uncordon`.
async fn set_cordoned(
    args: &ActionArgs,
    cordoned: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    let reply = if cordoned {
        client.cordon_account(account.id).await?
    } else {
        client.uncordon_account(account.id).await?
    };
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    if cordoned {
        context.print(
            &Line::of("Cordoned account \"")
                .text(&reply.account.name)
                .word("\" (")
                .shown(reply.remaining)
                .word(" remaining)."),
        );
        if reply.in_service == 0 {
            context.say(&Line::of(
                "tug: warning: no accounts remain in service for this provider; new work will be \
                 refused until one is uncordoned.",
            ));
        }
    } else {
        context.print(
            &Line::of("Uncordoned account \"")
                .text(&reply.account.name)
                .word("\"."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `tug accounts release`: releases conversation placements pinned to an
/// account without changing config.
async fn release(args: &ActionArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    let reply = client.release_account(account.id).await?;
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(
        &Line::of("Released ")
            .then(crate::format::counted(
                reply.released.into(),
                "conversation",
                "conversations",
            ))
            .word(" from \"")
            .text(&reply.account.name)
            .word("\"."),
    );
    if reply.still_current {
        context.say(&Line::of("tug: note: \"").text(&reply.account.name).word(
            "\" is still the current account, so new requests will return to it until you \
                     switch or cordon it.",
        ));
    }
    Ok(Exit::SUCCESS)
}

/// Updates an account's priority (`Set priority of "<name>" to <n> (lower is
/// preferred).`).
///
/// When online, the server computes `--first` and `--last` from the config file
/// on disk. When the server is down, the command edits `config.toml` directly
/// using the literal argument as the account name, refusing `--org` and
/// all-digit IDs because pool metadata is unavailable offline.
async fn priority(args: &PriorityArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let (wire, file) = match (args.priority, args.first) {
        (Some(priority), _) => (Place::At { priority }, tug_config::Place::At(priority)),
        (None, true) => (Place::First, tug_config::Place::First),
        (None, false) => (Place::Last, tug_config::Place::Last),
    };
    let (shown_name, written, changed) = match named(&client, &args.named).await {
        Ok(account) => {
            let edit = SettingsEdit::Priority {
                account: account.id,
                place: wire,
            };
            let changed = settings::on_server(&client, &[edit]).await?;
            let written = changed
                .accounts
                .iter()
                .find(|changed| changed.id == account.id)
                .map(|changed| changed.priority)
                .ok_or_else(|| {
                    Error::Call(tug_client::Error::Protocol(
                        "the reply names no account".to_owned(),
                    ))
                })?;
            (account.name, written, changed)
        }
        Err(error) if server::is_down(&error) => {
            edit_account_offline(
                &args.named,
                context,
                |account| tug_config::Edit::Priority {
                    account,
                    place: file,
                },
                |acct| acct.priority(),
            )
            .await?
        }
        Err(error) => return Err(error),
    };
    if args.json {
        context.print_json(&changed)?;
    } else {
        context.print(
            &Line::of("Set priority of \"")
                .text(&shown_name)
                .word("\" to ")
                .shown(written)
                .word(" (lower is preferred)."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `tug accounts ends <account> <time>|--clear`: record when an account stops
/// being usable so the pool spends it beforehand.
async fn ends(args: &EndsArgs, context: &mut Context) -> Result<Exit, Error> {
    let raw_time = if args.clear {
        None
    } else {
        args.time.as_deref()
    };
    let parsed = match raw_time {
        Some(raw) => match tug_config::parse_ends_at_str(raw) {
            Some(at) => Some(at),
            None => return Err(Failure::BadTime(Text::new(raw)).into()),
        },
        None => None,
    };
    let client = server::client(context)?;
    let value = raw_time.map(str::to_owned);
    let (shown_name, written, changed) = match named(&client, &args.named).await {
        Ok(account) => {
            let edit = SettingsEdit::EndsAt {
                account: account.id,
                ends_at: value,
            };
            let changed = settings::on_server(&client, &[edit]).await?;
            let written = changed
                .accounts
                .iter()
                .find(|a| a.id == account.id)
                .map_or(parsed, |a| {
                    a.ends_at.map(|ts| Time::from_millis(ts.unix_millis()))
                });
            (account.name, written, changed)
        }
        Err(error) if server::is_down(&error) => {
            edit_account_offline(
                &args.named,
                context,
                |account| tug_config::Edit::EndsAt { account, value },
                |acct| acct.ends_at(),
            )
            .await?
        }
        Err(error) => return Err(error),
    };
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    print_ends_result(&shown_name, written, context);
    Ok(Exit::SUCCESS)
}

fn print_ends_result(shown_name: &Text, written: Option<Time>, context: &mut Context) {
    let Some(ends_at) = written else {
        context.print(
            &Line::of("Cleared the end time of \"")
                .text(shown_name)
                .word("\"."),
        );
        return;
    };
    let now = Time::from_millis(millis(context.now()));
    let desc = if context.var("TZ").and_then(|v| v.to_str()) == Some("UTC") {
        tug_config::describe_ends_at_utc(ends_at, now)
    } else {
        tug_config::describe_ends_at(ends_at, now)
    };
    context.print(
        &Line::of("Account \"")
            .text(shown_name)
            .word("\" ends ")
            .text(&Text::new(&desc))
            .word("."),
    );
    if ends_at <= now {
        context.print(&Line::of(
            "That time has already passed, so it has no effect on which account is chosen.",
        ));
    }
}

/// `tug accounts models <account> <model...|--clear>`: sets or clears
/// `accounts.<name>.allowed_models`.
async fn models(args: &AccountModelsArgs, context: &mut Context) -> Result<Exit, Error> {
    let patterns = if args.clear {
        Vec::new()
    } else {
        session_ref::parsed_model_patterns(&args.models)?
    };
    let client = server::client(context)?;
    let (shown_name, written, changed) = match named(&client, &args.named).await {
        Ok(account) => {
            let wire_models: Vec<String> = patterns.iter().map(|p| p.as_str().to_owned()).collect();
            let edit = SettingsEdit::AllowedModels {
                account: account.id,
                models: wire_models,
            };
            let changed = settings::on_server(&client, &[edit]).await?;
            let written = changed
                .accounts
                .iter()
                .find(|a| a.id == account.id)
                .map_or_else(
                    || patterns.iter().map(|p| Text::new(p.as_str())).collect(),
                    |a| a.allowed_models.clone(),
                );
            (account.name, written, changed)
        }
        Err(error) if server::is_down(&error) => {
            edit_account_offline(
                &args.named,
                context,
                |account| tug_config::Edit::AllowedModels {
                    account,
                    models: patterns,
                },
                |acct| {
                    acct.allowed_models()
                        .iter()
                        .map(|p| Text::new(p.as_str()))
                        .collect()
                },
            )
            .await?
        }
        Err(error) => return Err(error),
    };
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    print_models_result(&shown_name, &written, context);
    Ok(Exit::SUCCESS)
}

fn print_models_result(shown_name: &Text, written: &[Text], context: &mut Context) {
    if written.is_empty() {
        context.print(
            &Line::of("Cleared the model restriction on \"")
                .text(shown_name)
                .word("\"."),
        );
        return;
    }
    context.print(
        &Line::of("Restricted account \"")
            .text(shown_name)
            .word("\" to models: ")
            .then(Line::join(
                written.iter().map(|m| Line::new().text(m)),
                ", ",
            ))
            .word("."),
    );
}

/// `tug accounts set-key <account>`: rotates an API-key account's secret in
/// `credentials.json` (`0600`) without changing its ID, name, settings, or
/// rules (`PUT /v1/accounts/{id}/credential`).
async fn set_key(args: &ActionArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account = named(&client, &args.named).await?;
    if account.auth_kind != AuthKind::ApiKey {
        return Err(Failure::NotApiKey(account.name).into());
    }
    let key = crate::login::read_secret_line("New Anthropic API key: ", context)
        .map_err(crate::login::Failure::ReadKey)?
        .ok_or(crate::login::Failure::EmptyApiKey)?;
    let updated = client
        .replace_credential(account.id, &ReplaceCredential { api_key: key })
        .await?;
    if args.json {
        context.print_json(&updated)?;
    } else {
        context.print(
            &Line::of("Updated API key for \"")
                .text(&updated.name)
                .word("\"."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `tug accounts routing <account> [url|none|off|-] [--check|--no-check]`.
async fn routing(args: &RoutingArgs, context: &mut Context) -> Result<Exit, Error> {
    let Some(raw) = args.routing.as_deref() else {
        return routing_show(args, context).await;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || tug_config::is_clear_word(trimmed) {
        return routing_clear(args, context).await;
    }
    routing_set(args, trimmed, context).await
}

async fn routing_show(args: &RoutingArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match named(&client, &args.named).await {
        Ok(account) => {
            let check = if args.check && account.routing.is_some() {
                let req = CheckRoutingRequest {
                    routing: None,
                    account: Some(account.id),
                    provider: Some(account.provider),
                };
                Some(client.check_routing(&req).await?)
            } else {
                None
            };
            if args.json {
                context.print_json(&serde_json::json!({
                    "account": account,
                    "check": check,
                }))?;
                return Ok(if check.as_ref().is_some_and(|c| !c.ok) {
                    Exit::FAILURE
                } else {
                    Exit::SUCCESS
                });
            }
            print_routing_current(&account.name, account.routing.as_ref(), context);
            if let Some(check) = check {
                if check.ok {
                    let mut line = Line::of("Routing proxy OK: reached ").text(&check.host);
                    if let Some(ms) = check.ms {
                        line = line.word(" in ").shown(ms).word("ms");
                    }
                    context.print(&line);
                } else {
                    let detail = check
                        .error
                        .unwrap_or_else(|| Text::new("proxy check failed"));
                    return Err(Failure::RoutingCheckFailed(detail).into());
                }
            }
            Ok(Exit::SUCCESS)
        }
        Err(error) if server::is_down(&error) => routing_show_offline(args, context).await,
        Err(error) => Err(error),
    }
}

async fn routing_show_offline(args: &RoutingArgs, context: &mut Context) -> Result<Exit, Error> {
    if args.check {
        return Err(Failure::NeedsServer(Unchecked::RoutingCheck).into());
    }
    let name = offline_account_name(&args.named)?;
    let file = settings::read_file(context).await?;
    let masked = file
        .config()
        .account(&name)
        .routing()
        .map(|u| Text::new(&u.masked()));
    if args.json {
        context.print_json(&serde_json::json!({
            "account": name.as_str(),
            "routing": masked,
        }))?;
        return Ok(Exit::SUCCESS);
    }
    print_routing_current(&Text::new(name.as_str()), masked.as_ref(), context);
    Ok(Exit::SUCCESS)
}

fn print_routing_current(name: &Text, routing: Option<&Text>, context: &mut Context) {
    match routing {
        Some(masked) => context.print(&Line::new().text(name).word(": ").text(masked)),
        None => context.print(&Line::new().text(name).word(
            ": no routing (uses fleet egress: upstream proxy when configured, direct otherwise)",
        )),
    }
}

async fn routing_clear(args: &RoutingArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    match named(&client, &args.named).await {
        Ok(account) => {
            let body = SetAccountRouting { routing: None };
            let updated =
                settings::asking_again(&client, || client.set_account_routing(account.id, &body))
                    .await?;
            if args.json {
                context.print_json(&updated)?;
            } else {
                context.print(
                    &Line::of("Cleared routing for \"")
                        .text(&updated.name)
                        .word("\"."),
                );
            }
            Ok(Exit::SUCCESS)
        }
        Err(error) if server::is_down(&error) => routing_edit_offline(args, None, context).await,
        Err(error) => Err(error),
    }
}

async fn routing_set(args: &RoutingArgs, raw: &str, context: &mut Context) -> Result<Exit, Error> {
    let parsed = match tug_config::RoutingUrl::parse(raw) {
        Ok(Some(url)) => url,
        Ok(None) => return routing_clear(args, context).await,
        Err(err) => return Err(Failure::BadRouting(Text::new(&err.to_string())).into()),
    };
    let client = server::client(context)?;
    match named(&client, &args.named).await {
        Ok(account) => routing_set_online(args, &client, &account, raw, &parsed, context).await,
        Err(error) if server::is_down(&error) => {
            routing_edit_offline(args, Some(parsed), context).await
        }
        Err(error) => Err(error),
    }
}

async fn routing_set_online(
    args: &RoutingArgs,
    client: &Client,
    account: &Account,
    raw: &str,
    parsed: &tug_config::RoutingUrl,
    context: &mut Context,
) -> Result<Exit, Error> {
    if !args.no_check {
        let req = CheckRoutingRequest {
            routing: Some(Secret::new(raw)),
            account: None,
            provider: Some(account.provider),
        };
        let check = client.check_routing(&req).await?;
        if !check.ok {
            let detail = check
                .error
                .unwrap_or_else(|| Text::new("proxy check failed"));
            return Err(Failure::RoutingCheckFailed(detail).into());
        }
        if !args.json {
            let mut line = Line::of("Routing proxy OK: reached ")
                .text(&check.host)
                .word(" through ")
                .text(&Text::new(&parsed.masked()));
            if let Some(ms) = check.ms {
                line = line.word(" in ").shown(ms).word("ms");
            }
            context.print(&line);
        }
    }
    let body = SetAccountRouting {
        routing: Some(Secret::new(raw)),
    };
    let updated =
        settings::asking_again(client, || client.set_account_routing(account.id, &body)).await?;
    if args.json {
        context.print_json(&updated)?;
    } else {
        let shown = updated
            .routing
            .clone()
            .unwrap_or_else(|| Text::new(&parsed.masked()));
        context.print(
            &Line::of("Routing \"")
                .text(&updated.name)
                .word("\" via ")
                .text(&shown)
                .word("."),
        );
    }
    Ok(Exit::SUCCESS)
}

async fn routing_edit_offline(
    args: &RoutingArgs,
    parsed: Option<tug_config::RoutingUrl>,
    context: &mut Context,
) -> Result<Exit, Error> {
    let name = offline_account_name(&args.named)?;
    let existing = settings::read_file(context).await?;
    if let Some(ref url) = parsed {
        let listen = existing.config().proxy().listen();
        if tug_config::is_self_proxy(url.host(), url.port(), listen) {
            return Err(Failure::BadRouting(Text::new(&format!(
                "{} points at Tug's own proxy listener ({listen}) and would loop",
                url.masked()
            )))
            .into());
        }
    }
    context.say(&Line::of(
        "tug: the server is not running, so the name and proxy connectivity were not checked.",
    ));
    let edit = tug_config::Edit::AccountRouting {
        account: name.clone(),
        routing: parsed.clone(),
    };
    let (_, edited) = settings::on_file(context, vec![edit]).await?;
    let changed = settings::changed_on_file(&edited, Vec::new());
    if args.json {
        context.print_json(&changed)?;
        return Ok(Exit::SUCCESS);
    }
    match parsed {
        Some(url) => context.print(
            &Line::of("Routing \"")
                .text(&Text::new(name.as_str()))
                .word("\" via ")
                .text(&Text::new(&url.masked()))
                .word("."),
        ),
        None => context.print(
            &Line::of("Cleared routing for \"")
                .text(&Text::new(name.as_str()))
                .word("\"."),
        ),
    }
    Ok(Exit::SUCCESS)
}

/// Edits one account table in `config.toml` directly when the server is down,
/// creating a table for a name not yet in the pool after refusing `--org` and
/// all-digit IDs that only the server can resolve.
async fn edit_account_offline<T>(
    named: &crate::cli::Named,
    context: &mut Context,
    build_edit: impl FnOnce(tug_domain::AccountName) -> tug_config::Edit,
    read_back: impl FnOnce(tug_config::AccountConfig) -> T,
) -> Result<(Text, T, tug_protocol::SettingsChanged), Error> {
    let name = offline_account_name(named)?;
    context.say(&Line::of(
        "tug: the server is not running, so the name was not checked against the pool.",
    ));
    let (_, edited) = settings::on_file(context, vec![build_edit(name.clone())]).await?;
    let written = read_back(edited.config().account(&name));
    Ok((
        Text::new(name.as_str()),
        written,
        settings::changed_on_file(&edited, Vec::new()),
    ))
}

fn offline_account_name(named: &crate::cli::Named) -> Result<tug_domain::AccountName, Error> {
    if named.org.is_some() {
        return Err(Failure::NeedsServer(Unchecked::Organization).into());
    }
    if !named.account.is_empty() && named.account.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Failure::NeedsServer(Unchecked::Id(Text::new(&named.account))).into());
    }
    account::new_name(&named.account)
}

/// Why an action of `tug accounts` was not made, with what each prints and
/// its exit.
#[derive(Debug)]
pub(crate) enum Failure {
    /// With the server down, a word for `tug accounts priority` or `ends` that
    /// only the server could read.
    NeedsServer(Unchecked),
    /// A rename's new name keys a table the config file still holds.
    TableLeft(Text),
    /// `tug accounts ends` was given a time string that could not be parsed.
    BadTime(Text),
    /// `tug accounts set-key` targeted an OAuth account.
    NotApiKey(Text),
    /// `tug accounts routing` was given an invalid or self-looping proxy URL.
    BadRouting(Text),
    /// The pre-save or `--check` routing proxy connectivity test failed.
    RoutingCheckFailed(Text),
}

/// What `tug accounts priority` cannot read with the server down, since
/// only the server knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unchecked {
    /// `--org`: each account's organization.
    Organization,
    /// A word of digits alone: an account's ID.
    Id(Text),
    /// `tug accounts routing --check` needs the server to test connectivity.
    RoutingCheck,
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Accounts(failure)
    }
}

impl Failure {
    /// The code the command exits with: 3 for what needs the server, and 4
    /// for a table in the way, a conflict.
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::NeedsServer(_) => Exit::NOT_RUNNING,
            Failure::TableLeft(_) | Failure::NotApiKey(_) => Exit::CONFLICT,
            Failure::BadTime(_) => Exit::USAGE,
            Failure::BadRouting(_) | Failure::RoutingCheckFailed(_) => Exit::FAILURE,
        }
    }

    /// What the command prints to standard error, one line each.
    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NeedsServer(unchecked) => {
                let what = Line::of("tug: the server is not running, and only the server ");
                let what = match unchecked {
                    Unchecked::Organization => what.word(
                        "knows each account's organization, so --org cannot narrow the account.",
                    ),
                    Unchecked::Id(word) => what
                        .word("knows each account's ID, so \"")
                        .text(word)
                        .word("\" cannot name an account."),
                    Unchecked::RoutingCheck => {
                        what.word("can run a live routing proxy check (--check).")
                    }
                };
                vec![what, Line::of(START_IT)]
            }
            Failure::TableLeft(name) => vec![
                Line::of("tug: the config file still has a table for \"")
                    .text(name)
                    .word("\", ")
                    .word(TABLE_LEFT),
            ],
            Failure::BadTime(raw) => vec![
                Line::of("tug: \"").text(raw).word("\" is not a time."),
                Line::of(
                    "Use an ISO 8601 date or date-time (2026-12-01, 2026-12-01T09:00:00Z) or epoch milliseconds.",
                ),
            ],
            Failure::NotApiKey(name) => vec![
                Line::of("tug: \"")
                    .text(name)
                    .word("\" uses OAuth, not an API key; sign in again with tug login."),
            ],
            Failure::BadRouting(detail) => vec![Line::of("tug: ").text(detail)],
            Failure::RoutingCheckFailed(detail) => vec![
                Line::of("tug: routing proxy check failed: ").text(detail),
                Line::of(
                    "Nothing was changed. Fix the proxy or the URL, or pass --no-check to skip \
                     this test.",
                ),
            ],
        }
    }
}

/// The account `named` names, from the server's list.
async fn named(client: &Client, named: &crate::cli::Named) -> Result<Account, Error> {
    account::find(client, &named.account, named.org.as_deref()).await
}

#[cfg(test)]
mod tests {
    use tug_protocol::{AccountErrorCode, Identity, Login, Timestamp};

    use super::*;

    fn base_account(name: &str) -> Account {
        Account {
            login: Some(Login {
                expires_at: Timestamp::from_unix_millis(1_795_861_800_000).unwrap(),
                refresh_expires_at: None,
                renewed_at: None,
                renewable: true,
                long_lived: false,
                held_until: None,
                unsaved: false,
            }),
            source: Some(Source::Login),
            ..account::stub_account(1, name, 0)
        }
    }

    #[test]
    fn unidentified_accounts_show_an_unidentified_badge() {
        // Active account with login and no identity shows `unidentified`.
        let active = base_account("account-1");
        assert_eq!(
            head(&active).render(false),
            "  account-1 (plan unknown, login)  prio 0  unidentified"
        );

        // Resting account with Identity missing account_uuid joins states.
        let mut resting = base_account("account-2");
        resting.state = AccountState::Resting {
            until: Timestamp::from_unix_millis(1_795_861_800_000).unwrap(),
        };
        resting.identity = Some(Identity {
            email: Some(Text::new("ada@example.com")),
            ..Identity::default()
        });
        assert_eq!(
            head(&resting).render(false),
            "  account-2 (plan unknown, login)  prio 0  resting / unidentified"
        );

        // Identified, disabled, errored, and login-less accounts do not show `unidentified`.
        let mut identified = base_account("work");
        identified.identity = Some(Identity {
            account_uuid: Some(Text::new("uuid-1")),
            ..Identity::default()
        });
        assert_eq!(
            head(&identified).render(false),
            "  work (plan unknown, login)  prio 0"
        );

        let mut disabled = base_account("spare");
        disabled.disabled = true;
        assert_eq!(
            head(&disabled).render(false),
            "  spare (plan unknown, login)  prio 0  disabled"
        );

        let mut errored = base_account("alt");
        errored.state = AccountState::Error {
            code: AccountErrorCode::RefreshRejected,
            detail: Text::new("refused"),
            since: None,
            link: None,
            remedy: None,
        };
        assert_eq!(
            head(&errored).render(false),
            "  alt (plan unknown, login)  prio 0  error"
        );

        let mut no_login = base_account("stub");
        no_login.login = None;
        assert_eq!(
            head(&no_login).render(false),
            "  stub (plan unknown, login)  prio 0"
        );
    }
}
