//! `/v1/launches`: a client that `tug claude` is about to start, and its end.

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use tug_core::LaunchId;
use tug_protocol::{ErrorCode, Launch, LaunchEnd, NewLaunch, Problem};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb, parse_u64_id};

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Post, "/v1/launches", Some("launches"), register)
        .add(Verb::Post, "/v1/launches/{id}/end", Some("launches"), end)
}

/// Registers a client launch and returns its one-time launch token.
///
/// The launch token is returned only in this creation response and is never
/// exposed again.
#[utoipa::path(
    post,
    path = "/v1/launches",
    operation_id = "register_launch",
    tag = "launches",
    request_body = NewLaunch,
    responses(
        (status = 201, description = "The launch's ID, and its token, given this once.",
            body = Launch),
        (status = 400, description = "`bad_request` or `invalid_rule`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_profile` or `unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`account_cordoned`, `rule_overlap`, or `incompatible_rule`.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn register(
    State(api): State<Api>,
    JsonBody(new): JsonBody<NewLaunch>,
) -> Result<Reply<Launch>, Refused> {
    let new = map::launch::new_launch(new)?;
    let registered = api
        .core
        .register_launch(new)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/launches", error))?;
    Ok(Reply::created(map::launch::launch(&registered)))
}

/// Records the end of a registered launch and invalidates its token.
#[utoipa::path(
    post,
    path = "/v1/launches/{id}/end",
    operation_id = "end_launch",
    tag = "launches",
    params(("id" = u64, Path, description = "The launch's ID.")),
    request_body = LaunchEnd,
    responses(
        (status = 204, description = "The end is saved, and the launch's token is known no more."),
        (status = 404, description = "`unknown_launch`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn end(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
    JsonBody(end): JsonBody<LaunchEnd>,
) -> Result<StatusCode, Refused> {
    let id = parse_u64_id(
        id,
        ErrorCode::UnknownLaunch,
        "a launch's ID is a whole number",
    )?;
    api.core
        .end_launch(LaunchId::from(id), map::launch::exit(end))
        .await
        .map_err(|error| map::problem::refusal("POST /v1/launches/{id}/end", error))?;
    Ok(StatusCode::NO_CONTENT)
}
