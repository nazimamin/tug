//! `/v1/logins`: a sign-in the server runs, how it stands, a code pasted for
//! it, and its cancel. The two links of a browser sign-in are in the reply that
//! starts it and in no other.

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use tug_core::SignInId;
use tug_protocol::{ErrorCode, NewSignIn, PastedCode, Problem, SignIn, SignInStarted};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb, parse_u64_id};

pub(super) fn routes(routes: Routes) -> Routes {
    let sign_in = Some("sign_in");
    routes
        .add(Verb::Post, "/v1/logins", sign_in, start)
        .add(Verb::Get, "/v1/logins/{id}", sign_in, show)
        .add(Verb::Post, "/v1/logins/{id}/code", sign_in, code)
        .add(Verb::Delete, "/v1/logins/{id}", sign_in, cancel)
}

/// Starts a server-managed OAuth sign-in or credential import.
///
/// Browser sign-ins return their authorization URLs only in this creation
/// response. Credential imports return no links.
#[utoipa::path(
    post,
    path = "/v1/logins",
    operation_id = "start_sign_in",
    tag = "logins",
    request_body = NewSignIn,
    responses(
        (status = 201, description = "The sign-in, and for a browser sign-in its two links, \
            given this once.", body = SignInStarted),
        (status = 400, description = "`invalid_name`, `invalid_credential`, whose detail names \
            the token, or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`too_many_sign_ins`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 500, description = "`internal`: no port for the browser's return, or no \
            random bytes.", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn start(
    State(api): State<Api>,
    JsonBody(new): JsonBody<NewSignIn>,
) -> Result<Reply<SignInStarted>, Refused> {
    let (new, routing) = map::sign_in::new_sign_in(new)?;
    let started = api
        .core
        .start_sign_in_with_routing(new, routing)
        .await
        .map_err(|error| map::problem::refusal("POST /v1/logins", error))?;
    Ok(Reply::created(map::sign_in::started(&started)))
}

/// Returns the current state of an active or recently finished sign-in.
///
/// Completed sign-ins are retained for ten minutes before returning
/// `404 unknown_sign_in`.
#[utoipa::path(
    get,
    path = "/v1/logins/{id}",
    operation_id = "sign_in",
    tag = "logins",
    params(("id" = u64, Path, description = "The sign-in's ID.")),
    responses(
        (status = 200, description = "The sign-in as it stands.", body = SignIn),
        (status = 404, description = "`unknown_sign_in`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn show(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<SignIn>, Refused> {
    let id = parse_sign_in_id(id)?;
    let Some(view) = api.core.sign_in(id) else {
        return Err(map::problem::refusal(
            "GET /v1/logins/{id}",
            tug_core::Error::UnknownSignIn(id),
        ));
    };
    Ok(Reply::ok(map::sign_in::one(&view)))
}

/// Submits a pasted authorization code for a waiting sign-in.
///
/// Empty input leaves the sign-in unchanged. Malformed or mismatched codes
/// return `422 paste_refused` with a user-facing detail while keeping the
/// sign-in waiting.
#[utoipa::path(
    post,
    path = "/v1/logins/{id}/code",
    operation_id = "submit_code",
    tag = "logins",
    params(("id" = u64, Path, description = "The sign-in's ID.")),
    request_body = PastedCode,
    responses(
        (status = 200, description = "The sign-in as it stands.", body = SignIn),
        (status = 400, description = "`bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_sign_in`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`sign_in_not_waiting`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 422, description = "`paste_refused`: the detail says why, in a sentence to \
            show as it is.", body = Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn code(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
    JsonBody(pasted): JsonBody<PastedCode>,
) -> Result<Reply<SignIn>, Refused> {
    let id = parse_sign_in_id(id)?;
    let view = api
        .core
        .submit_code(id, pasted.text.expose())
        .map_err(|error| map::problem::refusal("POST /v1/logins/{id}/code", error))?;
    Ok(Reply::ok(map::sign_in::one(&view)))
}

/// Cancels a waiting sign-in and closes its loopback callback listener.
#[utoipa::path(
    delete,
    path = "/v1/logins/{id}",
    operation_id = "cancel_sign_in",
    tag = "logins",
    params(("id" = u64, Path, description = "The sign-in's ID.")),
    responses(
        (status = 204, description = "The sign-in is cancelled."),
        (status = 404, description = "`unknown_sign_in`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`sign_in_not_waiting`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn cancel(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<StatusCode, Refused> {
    let id = parse_sign_in_id(id)?;
    api.core
        .cancel_sign_in(id)
        .map_err(|error| map::problem::refusal("DELETE /v1/logins/{id}", error))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Parses a sign-in ID path segment, returning `404 unknown_sign_in` when it
/// is not a non-negative integer.
fn parse_sign_in_id(path: Result<Path<u64>, PathRejection>) -> Result<SignInId, Refused> {
    parse_u64_id(
        path,
        ErrorCode::UnknownSignIn,
        "a sign-in's ID is a whole number",
    )
    .map(SignInId::from)
}
