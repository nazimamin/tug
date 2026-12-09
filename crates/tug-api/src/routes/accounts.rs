//! Account pool routes under `/v1/accounts` and `/v1/routing/check`.

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use tug_core::{AccountName, Command, Core, Outcome};
use tug_protocol::{
    Account, AccountList, AccountRemoved, AddAccount, CheckRoutingReply, CheckRoutingRequest,
    Cordoned, ErrorCode, Problem, Provider, Released, RenameAccount, ReplaceCredential,
    SetAccountRouting, Switched, Text,
};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb, parse_account_id};

pub(super) fn routes(routes: Routes) -> Routes {
    let change = Some("accounts.change");
    let cordon_cap = Some("accounts.cordon");
    routes
        .add(Verb::Get, "/v1/accounts", None, list)
        .add(Verb::Post, "/v1/accounts", Some("accounts.add"), add)
        .add(Verb::Post, "/v1/accounts/{id}/enable", change, enable)
        .add(Verb::Post, "/v1/accounts/{id}/disable", change, disable)
        .add(Verb::Post, "/v1/accounts/{id}/rename", change, rename)
        .add(Verb::Delete, "/v1/accounts/{id}", change, remove)
        .add(
            Verb::Post,
            "/v1/accounts/{id}/switch",
            Some("accounts.switch"),
            switch,
        )
        .add(Verb::Post, "/v1/accounts/{id}/cordon", cordon_cap, cordon)
        .add(
            Verb::Post,
            "/v1/accounts/{id}/uncordon",
            cordon_cap,
            uncordon,
        )
        .add(
            Verb::Post,
            "/v1/accounts/{id}/release",
            Some("accounts.release"),
            release,
        )
        .add(
            Verb::Put,
            "/v1/accounts/{id}/credential",
            Some("accounts.credential"),
            replace_credential,
        )
        .add(
            Verb::Put,
            "/v1/accounts/{id}/routing",
            Some("accounts.routing"),
            set_routing,
        )
        .add(
            Verb::Post,
            "/v1/routing/check",
            Some("accounts.routing"),
            check_routing,
        )
}

/// Lists every account in pool order.
#[utoipa::path(
    get,
    path = "/v1/accounts",
    operation_id = "accounts",
    tag = "accounts",
    responses((status = 200, description = "Every account, in the pool's order.", body = AccountList)),
)]
pub(crate) async fn list(State(api): State<Api>) -> Reply<AccountList> {
    let (views, last) = api.core.accounts();
    Reply::ok(map::account::list(&views, last))
}

/// Adds an account with a pre-existing credential.
///
/// The credential is stored as provided without making any upstream network
/// call and is never returned in subsequent API responses.
#[utoipa::path(
    post,
    path = "/v1/accounts",
    operation_id = "add_account",
    tag = "accounts",
    request_body = AddAccount,
    responses(
        (status = 201, description = "The account added.", body = Account),
        (status = 400, description = "`invalid_name`, `invalid_credential`, \
            `api_key_provider_unsupported` or `bad_request`.",
            body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "`name_taken`, whose detail names the account by its ID, \
            `account_exists`, `config_invalid` or `config_changed`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 423, description = "`config_locked`: the detail names the lock file.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`not_saved` or `config_not_written`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn add(
    State(api): State<Api>,
    JsonBody(new): JsonBody<AddAccount>,
) -> Result<Reply<Account>, Refused> {
    let (new, routing) = map::account::add_account(new)?;
    if let Some(ref url) = routing
        && api.core.is_self_proxy(url)
    {
        return Err(Refused::new(
            ErrorCode::InvalidRouting,
            Some(Text::new(&format!(
                "routing URL {} points at Tug's own proxy listener and would loop",
                url.masked()
            ))),
        ));
    }
    let name = new.name.clone();
    let mut view = match api.core.add_account(new).await {
        Ok(view) => view,
        Err(error) => return Err(named_refusal(&api.core, "POST /v1/accounts", error, &name)),
    };
    if let Some(url) = routing {
        view = api
            .core
            .set_account_routing(view.account().id(), Some(url))
            .await
            .map_err(|error| map::problem::refusal("POST /v1/accounts", error))?;
    }
    Ok(Reply::created(map::account::one(&view)))
}

/// Re-enables an account and clears any active error or billing cooldown.
///
/// Always clears error and billing holds even if the account was already
/// enabled.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/enable",
    operation_id = "enable_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account as it stands.", body = Account),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn enable(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Account>, Refused> {
    let account = parse_account_id(id)?;
    let what = "POST /v1/accounts/{id}/enable";
    answered(what, api.core.command(Command::Enable { account }).await)
}

/// Disables an account, removing it from active rotation.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/disable",
    operation_id = "disable_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account as it stands.", body = Account),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn disable(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Account>, Refused> {
    let account = parse_account_id(id)?;
    let what = "POST /v1/accounts/{id}/disable";
    answered(what, api.core.command(Command::Disable { account }).await)
}

/// Renames an account and updates its matching `[accounts.<name>]` table in
/// `config.toml` so it preserves its priority and thresholds.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/rename",
    operation_id = "rename_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    request_body = RenameAccount,
    responses(
        (status = 200, description = "The account under its new name.", body = Account),
        (status = 400, description = "`invalid_name` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`name_taken` (detail identifies the account by ID), \
            `config_table_exists` (config still has a table under the new name), or \
            `config_invalid`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 423, description = "`config_locked`: the detail names the lock file.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`config_not_written` or `not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn rename(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
    JsonBody(rename): JsonBody<RenameAccount>,
) -> Result<Reply<Account>, Refused> {
    let account = parse_account_id(id)?;
    let name = map::account::name(&rename.name)?;
    let what = "POST /v1/accounts/{id}/rename";
    let command = Command::Rename {
        account,
        name: name.clone(),
    };
    match api.core.command(command).await {
        Ok(outcome) => answered(what, Ok(outcome)),
        Err(error) => Err(named_refusal(&api.core, what, error, &name)),
    }
}

/// Removes an account from the pool and deletes its stored credential.
///
/// Returns `table_left = true` if the account's config table could not be
/// removed (for example, when another process holds the config lock).
#[utoipa::path(
    delete,
    path = "/v1/accounts/{id}",
    operation_id = "remove_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account is gone, and the reply says whether its \
            table stayed in the config file.", body = AccountRemoved),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn remove(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<AccountRemoved>, Refused> {
    let account = parse_account_id(id)?;
    // The name as the pool held it just before: once the account is gone,
    // nothing names it. A rename between the two is the caller's own race.
    let name = api
        .core
        .account(account)
        .map(|(view, _)| view.account().name().clone());
    let outcome = api
        .core
        .command(Command::Remove { account })
        .await
        .map_err(|error| map::problem::refusal("DELETE /v1/accounts/{id}", error))?;
    Ok(Reply::ok(AccountRemoved {
        account: map::account::named(account, name.as_ref()),
        table_left: outcome.table_left,
    }))
}

/// Switches the preferred active account for its provider.
///
/// Records the preference regardless of current account health and reports
/// whether traffic will actually route to it (or why another account takes
/// precedence).
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/switch",
    operation_id = "switch_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account switched to, and whether traffic follows it.",
            body = Switched),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn switch(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Switched>, Refused> {
    let account = parse_account_id(id)?;
    let what = "POST /v1/accounts/{id}/switch";
    let outcome = api
        .core
        .command(Command::Switch { account })
        .await
        .map_err(|error| map::problem::refusal(what, error))?;
    let (Some(view), Some(eligibility)) = (outcome.account, outcome.eligibility) else {
        return Err(Refused::internal(what, &"a switch answered no account"));
    };
    let name_of = |id| Some(api.core.account(id)?.0.account().name().clone());
    let switched = map::account::switched(map::account::one(&view), eligibility, name_of);
    Ok(Reply::ok(switched))
}

/// Cordons an account so no new sessions are placed on it while active work
/// drains.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/cordon",
    operation_id = "cordon_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account is cordoned.", body = Cordoned),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn cordon(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Cordoned>, Refused> {
    let account = parse_account_id(id)?;
    let outcome = api
        .core
        .cordon(account)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/accounts/{id}/cordon", error))?;
    Ok(Reply::ok(map::account::cordoned(&outcome)))
}

/// Uncordons an account, returning it to normal placement.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/uncordon",
    operation_id = "uncordon_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "The account is uncordoned.", body = Cordoned),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn uncordon(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Cordoned>, Refused> {
    let account = parse_account_id(id)?;
    let outcome = api
        .core
        .uncordon(account)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/accounts/{id}/uncordon", error))?;
    Ok(Reply::ok(map::account::cordoned(&outcome)))
}

/// Releases conversation placements held on an account so subsequent turns
/// can move elsewhere.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/release",
    operation_id = "release_account",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    responses(
        (status = 200, description = "Conversation placements released from this account.",
            body = Released),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn release(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<Released>, Refused> {
    let account = parse_account_id(id)?;
    let outcome = api
        .core
        .release(account)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/accounts/{id}/release", error))?;
    Ok(Reply::ok(map::account::released(&outcome)))
}

/// Rotates the stored API key for an API-key account.
///
/// Clears active error, 401 credential cooldown, and billing holds. Rejects
/// OAuth accounts with `409 not_api_key_account`.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/credential",
    operation_id = "replace_credential",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    request_body = ReplaceCredential,
    responses(
        (status = 200, description = "The account with its rotated API key.", body = Account),
        (status = 400, description = "`invalid_credential` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`not_api_key_account`: the account uses OAuth.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn replace_credential(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
    JsonBody(body): JsonBody<ReplaceCredential>,
) -> Result<Reply<Account>, Refused> {
    let account = parse_account_id(id)?;
    let key = map::account::api_key(&body.api_key)?;
    let view = api
        .core
        .replace_credential(account, key)
        .await
        .map_err(|error| map::problem::refusal("PUT /v1/accounts/{id}/credential", error))?;
    Ok(Reply::ok(map::account::one(&view)))
}

/// Sets or clears the per-account egress routing proxy in `config.toml` and
/// evicts its pooled connection lane.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/routing",
    operation_id = "set_account_routing",
    tag = "accounts",
    params(("id" = u64, Path, description = "The account's ID.")),
    request_body = SetAccountRouting,
    responses(
        (status = 200, description = "The account with its updated masked routing URL.", body = Account),
        (status = 400, description = "`invalid_routing` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`config_invalid` or `config_changed`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 423, description = "`config_locked`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`config_not_written`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn set_routing(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
    JsonBody(body): JsonBody<SetAccountRouting>,
) -> Result<Reply<Account>, Refused> {
    let account = parse_account_id(id)?;
    let parsed = map::account::parse_optional_routing(body.routing.as_ref())?;
    let view = api
        .core
        .set_account_routing(account, parsed)
        .await
        .map_err(|error| map::problem::refusal("PUT /v1/accounts/{id}/routing", error))?;
    Ok(Reply::ok(map::account::one(&view)))
}

/// Probes tunnel and TLS connectivity through a candidate or stored account
/// routing proxy without sending an upstream HTTP request.
#[utoipa::path(
    post,
    path = "/v1/routing/check",
    operation_id = "check_routing",
    tag = "accounts",
    request_body = CheckRoutingRequest,
    responses(
        (status = 200, description = "Result of probing the routing proxy.", body = CheckRoutingReply),
        (status = 400, description = "`invalid_routing` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account` when checking by account ID.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn check_routing(
    State(api): State<Api>,
    JsonBody(body): JsonBody<CheckRoutingRequest>,
) -> Result<Reply<CheckRoutingReply>, Refused> {
    let provider_override = match body.provider {
        None => None,
        Some(Provider::Anthropic) => Some(tug_core::Provider::Anthropic),
        Some(Provider::Codex) => Some(tug_core::Provider::Codex),
        Some(_) => {
            return Err(map::unsupported("this server does not serve that provider"));
        }
    };
    let res = if let Some(raw) = body.routing.as_ref() {
        let Some(proxy) = map::account::parse_optional_routing(Some(raw))? else {
            return Err(Refused::new(
                ErrorCode::InvalidRouting,
                Some(Text::new("a routing proxy URL is required for check")),
            ));
        };
        if api.core.is_self_proxy(&proxy) {
            return Err(Refused::new(
                ErrorCode::InvalidRouting,
                Some(Text::new(&format!(
                    "routing URL {} points at Tug's own proxy listener and would loop",
                    proxy.masked()
                ))),
            ));
        }
        let provider = provider_override.unwrap_or(tug_core::Provider::Anthropic);
        api.core.check_account_routing(&proxy, provider, None).await
    } else if let Some(raw_id) = body.account {
        let id = tug_core::AccountId::from(raw_id);
        api.core
            .check_stored_account_routing(id, provider_override, None)
            .await
            .map_err(|error| map::problem::refusal("POST /v1/routing/check", error))?
    } else {
        return Err(Refused::new(
            ErrorCode::InvalidRouting,
            Some(Text::new("a routing proxy URL or account ID is required")),
        ));
    };
    Ok(Reply::ok(CheckRoutingReply {
        ok: res.ok,
        host: Text::new(&res.host),
        ms: res.ms,
        error: res.error.as_deref().map(Text::new),
    }))
}

/// The account a command answered with, as it stands after it.
fn answered(
    what: &str,
    outcome: Result<Outcome, tug_core::Error>,
) -> Result<Reply<Account>, Refused> {
    let outcome = outcome.map_err(|error| map::problem::refusal(what, error))?;
    let Some(view) = outcome.account else {
        return Err(Refused::internal(what, &"a command answered no account"));
    };
    Ok(Reply::ok(map::account::one(&view)))
}

/// The core's refusal of a change that gave the account `name`. A `name_taken`
/// names the account that has the name, as `account <id>` and by its ID alone:
/// a name is often an email address, and the standards keep those out of
/// errors. The title already says the account has the name, so the detail does
/// not say it again.
fn named_refusal(core: &Core, what: &str, error: tug_core::Error, name: &AccountName) -> Refused {
    let refused = map::problem::refusal(what, error);
    if refused.code() != ErrorCode::NameTaken {
        return refused;
    }
    let (views, _) = core.accounts();
    let holder = views
        .iter()
        .map(|view| view.account())
        .find(|account| account.name() == name)
        .map(|account| Text::new(&format!("account {}", account.id())));
    refused.with_detail(holder)
}
