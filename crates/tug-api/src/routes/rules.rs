//! `/v1/rules` and `/v1/reservations`: active rules, rule creation/removal,
//! unpin/unreserve/clear-model-hold actions, and active reservations.

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use tug_core::{AccountId, LaunchId, RuleHolder};
use tug_protocol::{
    AddedRule, ClearModelHoldRequest, ErrorCode, NewRule, Problem, ReservationList,
    RoutePreviewList, Rule, RuleList, RulesChanged, Text, UnpinRequest, UnreserveRequest,
};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    let rules_cap = Some("rules");
    routes
        .add(Verb::Get, "/v1/rules", rules_cap, list)
        .add(Verb::Post, "/v1/rules", rules_cap, add)
        .add(Verb::Get, "/v1/rules/{id}", rules_cap, show)
        .add(Verb::Delete, "/v1/rules/{id}", rules_cap, remove)
        .add(Verb::Post, "/v1/rules/unpin", rules_cap, unpin)
        .add(Verb::Post, "/v1/rules/unreserve", rules_cap, unreserve)
        .add(
            Verb::Post,
            "/v1/rules/clear-model-hold",
            rules_cap,
            clear_model_hold,
        )
        .add(
            Verb::Get,
            "/v1/reservations",
            Some("reservations"),
            reservations,
        )
        .add(
            Verb::Get,
            "/v1/routes/preview",
            Some("routes.preview"),
            preview,
        )
}

/// Lists every active rule across sessions, launches, profiles, and standing
/// config rules.
#[utoipa::path(
    get,
    path = "/v1/rules",
    operation_id = "rules",
    tag = "rules",
    responses((status = 200, description = "Every active rule.", body = RuleList)),
)]
pub(crate) async fn list(State(api): State<Api>) -> Reply<RuleList> {
    let (views, last) = api.core.rules();
    Reply::ok(map::rules::list(&views, last))
}

/// Returns one active rule by ID.
#[utoipa::path(
    get,
    path = "/v1/rules/{id}",
    operation_id = "rule",
    tag = "rules",
    params(("id" = String, Path, description = "The rule's ID.")),
    responses(
        (status = 200, description = "The rule.", body = Rule),
        (status = 400, description = "`invalid_rule`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_rule`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn show(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Reply<Rule>, Refused> {
    let id = parse_rule_id(id)?;
    let (view, _) = api.core.rule(&id);
    let Some(view) = view else {
        return Err(Refused::new(
            ErrorCode::UnknownRule,
            Some(Text::new(&format!("rule {id}"))),
        ));
    };
    Ok(Reply::ok(map::rules::rule(&view)))
}

/// Creates a new session-scoped or launch-scoped routing rule.
#[utoipa::path(
    post,
    path = "/v1/rules",
    operation_id = "add_rule",
    tag = "rules",
    request_body = NewRule,
    responses(
        (status = 201, description = "The newly saved rule.", body = AddedRule),
        (status = 400, description = "`invalid_rule` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account` or `unknown_launch`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`account_cordoned`, `rule_overlap`, or `incompatible_rule`.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn add(
    State(api): State<Api>,
    JsonBody(new): JsonBody<NewRule>,
) -> Result<Reply<AddedRule>, Refused> {
    let new = map::rules::new_rule(new)?;
    let added = api
        .core
        .add_rule(new)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/rules", error))?;
    let (view, _) = api.core.rule(&added.rule.id);
    Ok(Reply::created(map::rules::added(
        &api.core,
        &added,
        view.as_ref(),
    )))
}

/// Removes a saved routing rule by ID.
#[utoipa::path(
    delete,
    path = "/v1/rules/{id}",
    operation_id = "remove_rule",
    tag = "rules",
    params(("id" = String, Path, description = "The rule's ID.")),
    responses(
        (status = 204, description = "The rule was removed."),
        (status = 400, description = "`invalid_rule`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_rule`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`incompatible_rule` (for config-managed rules).",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn remove(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, Refused> {
    let id = parse_rule_id(id)?;
    api.core
        .remove_rule(id)
        .await
        .map_err(|error| map::problem::refusal("DELETE /v1/rules/{id}", error))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Clears matching saved session pin rules and returns the count changed.
#[utoipa::path(
    post,
    path = "/v1/rules/unpin",
    operation_id = "unpin",
    tag = "rules",
    request_body = UnpinRequest,
    responses(
        (status = 200, description = "How many rules changed.", body = RulesChanged),
        (status = 400, description = "`invalid_rule` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn unpin(
    State(api): State<Api>,
    JsonBody(req): JsonBody<UnpinRequest>,
) -> Result<Reply<RulesChanged>, Refused> {
    let session = map::rules::session_id(&req.session)?;
    let launch = req.launch.map(LaunchId::from);
    let models = map::rules::patterns(req.models)?;
    let res = api
        .core
        .unpin(session, launch, models)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/rules/unpin", error))?;
    Ok(Reply::ok(RulesChanged {
        changed: u64::try_from(res.changed).unwrap_or(u64::MAX),
    }))
}

/// Clears matching saved reservations while preserving any pins in the same
/// rule.
#[utoipa::path(
    post,
    path = "/v1/rules/unreserve",
    operation_id = "unreserve",
    tag = "rules",
    request_body = UnreserveRequest,
    responses(
        (status = 200, description = "How many rules changed.", body = RulesChanged),
        (status = 400, description = "`invalid_rule` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn unreserve(
    State(api): State<Api>,
    JsonBody(req): JsonBody<UnreserveRequest>,
) -> Result<Reply<RulesChanged>, Refused> {
    let holder = req
        .session
        .as_deref()
        .map(map::rules::session_id)
        .transpose()?
        .map(RuleHolder::Session);
    let models = map::rules::patterns(req.models)?;
    let res = api
        .core
        .unreserve(AccountId::from(req.account), holder, models)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/rules/unreserve", error))?;
    Ok(Reply::ok(RulesChanged {
        changed: u64::try_from(res.changed).unwrap_or(u64::MAX),
    }))
}

/// Clears active model-hold rules for a session and returns the count changed.
#[utoipa::path(
    post,
    path = "/v1/rules/clear-model-hold",
    operation_id = "clear_model_hold",
    tag = "rules",
    request_body = ClearModelHoldRequest,
    responses(
        (status = 200, description = "How many rules changed.", body = RulesChanged),
        (status = 400, description = "`invalid_rule` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn clear_model_hold(
    State(api): State<Api>,
    JsonBody(req): JsonBody<ClearModelHoldRequest>,
) -> Result<Reply<RulesChanged>, Refused> {
    let session = map::rules::session_id(&req.session)?;
    let res = api
        .core
        .clear_model_hold(session)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/rules/clear-model-hold", error))?;
    Ok(Reply::ok(RulesChanged {
        changed: u64::try_from(res.changed).unwrap_or(u64::MAX),
    }))
}

/// Lists every active account reservation across the pool, oldest first.
#[utoipa::path(
    get,
    path = "/v1/reservations",
    operation_id = "reservations",
    tag = "rules",
    responses((status = 200, description = "Every active reservation.", body = ReservationList)),
)]
pub(crate) async fn reservations(State(api): State<Api>) -> Reply<ReservationList> {
    let (views, last) = api.core.reservations();
    Reply::ok(map::rules::reservations(&views, last))
}

/// Previews standing routes and auto-detected model families with live targets
/// and per-account eligibility.
#[utoipa::path(
    get,
    path = "/v1/routes/preview",
    operation_id = "route_previews",
    tag = "rules",
    responses((status = 200, description = "Standing and auto-detected route previews.", body = RoutePreviewList)),
)]
pub(crate) async fn preview(State(api): State<Api>) -> Reply<RoutePreviewList> {
    let (views, last) = api.core.route_previews();
    Reply::ok(map::rules::route_previews(&views, last))
}

fn parse_rule_id(id: Result<Path<String>, PathRejection>) -> Result<tug_core::RuleId, Refused> {
    let Ok(Path(raw)) = id else {
        return Err(Refused::new(
            ErrorCode::InvalidRule,
            Some(Text::new("missing rule ID")),
        ));
    };
    map::rules::rule_id(&raw)
}
