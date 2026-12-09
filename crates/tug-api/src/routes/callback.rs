//! `/v1/callback`: cross-machine OAuth token sync through `callback.net`
//! (`tug callback [status|login|sync|logout]`).

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use tug_core::{
    CallbackLoginState as CoreLoginState, CallbackLoginView, CallbackLogoutView,
    CallbackStatusView, CallbackSyncReport, CallbackSyncSummary as CoreSummary,
    CallbackUser as CoreUser,
};
use tug_protocol::{
    CallbackLogin, CallbackLoginRequest, CallbackLoginState, CallbackLogoutReply, CallbackStatus,
    CallbackSyncReply, CallbackSyncSummary, CallbackUser, ErrorCode, Problem, Secret, Text,
};

use crate::map::{self, optional_timestamp};
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb, parse_u64_id};

pub(super) fn routes(routes: Routes) -> Routes {
    let cap = Some("callback");
    routes
        .add(Verb::Get, "/v1/callback", cap, status)
        .add(Verb::Post, "/v1/callback/login", cap, start_login)
        .add(Verb::Get, "/v1/callback/login/{id}", cap, show_login)
        .add(Verb::Delete, "/v1/callback/login/{id}", cap, cancel_login)
        .add(Verb::Post, "/v1/callback/sync", cap, sync)
        .add(Verb::Post, "/v1/callback/logout", cap, logout)
}

/// Returns current `callback.net` sign-in status, user profile, and last sync
/// summary.
#[utoipa::path(
    get,
    path = "/v1/callback",
    operation_id = "callback_status",
    tag = "callback",
    responses(
        (status = 200, description = "Current callback.net sign-in and sync status.", body = CallbackStatus),
    ),
)]
pub(crate) async fn status(State(api): State<Api>) -> Reply<CallbackStatus> {
    let view = api.core.callback_status().await;
    Reply::ok(map_status(&view))
}

/// Starts a server-owned poll-token OAuth2 sign-in with `callback.net`.
///
/// Returns `already_signed_in` if a valid session already exists and `force`
/// is false.
#[utoipa::path(
    post,
    path = "/v1/callback/login",
    operation_id = "start_callback_login",
    tag = "callback",
    request_body = CallbackLoginRequest,
    responses(
        (status = 200, description = "Poll-token sign-in started or already signed in.", body = CallbackLogin),
        (status = 400, description = "`bad_request`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`too_many_sign_ins`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 502, description = "`callback_error`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn start_login(
    State(api): State<Api>,
    JsonBody(body): JsonBody<CallbackLoginRequest>,
) -> Result<Reply<CallbackLogin>, Refused> {
    let view = api
        .core
        .start_callback_login(body.force)
        .await
        .map_err(|err| map::problem::refusal("POST /v1/callback/login", err))?;
    Ok(Reply::ok(map_login(&view)))
}

/// Reads the state of an active or recently finished `callback.net` sign-in.
#[utoipa::path(
    get,
    path = "/v1/callback/login/{id}",
    operation_id = "callback_login_status",
    tag = "callback",
    params(("id" = u64, Path, description = "The callback sign-in ID.")),
    responses(
        (status = 200, description = "Current state of the callback sign-in.", body = CallbackLogin),
        (status = 404, description = "`unknown_callback_login`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn show_login(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<Reply<CallbackLogin>, Refused> {
    let id = parse_login_id(id)?;
    let view = api
        .core
        .callback_login(id)
        .map_err(|err| map::problem::refusal("GET /v1/callback/login/{id}", err))?;
    Ok(Reply::ok(map_login(&view)))
}

/// Cancels a waiting `callback.net` poll-token sign-in.
#[utoipa::path(
    delete,
    path = "/v1/callback/login/{id}",
    operation_id = "cancel_callback_login",
    tag = "callback",
    params(("id" = u64, Path, description = "The callback sign-in ID.")),
    responses(
        (status = 204, description = "Cancelled."),
        (status = 404, description = "`unknown_callback_login`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`sign_in_not_waiting`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn cancel_login(
    State(api): State<Api>,
    id: Result<Path<u64>, PathRejection>,
) -> Result<StatusCode, Refused> {
    let id = parse_login_id(id)?;
    api.core
        .cancel_callback_login(id)
        .map_err(|err| map::problem::refusal("DELETE /v1/callback/login/{id}", err))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Runs one reconciliation pass with `callback.net`, coalescing concurrent
/// sync requests.
#[utoipa::path(
    post,
    path = "/v1/callback/sync",
    operation_id = "sync_callback",
    tag = "callback",
    responses(
        (status = 200, description = "Reconciliation counts from the sync pass.", body = CallbackSyncReply),
        (status = 502, description = "`callback_error`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn sync(State(api): State<Api>) -> Result<Reply<CallbackSyncReply>, Refused> {
    let report = api
        .core
        .callback_sync("manual")
        .await
        .map_err(|err| map::problem::refusal("POST /v1/callback/sync", err))?;
    Ok(Reply::ok(map_sync_reply(&report)))
}

/// Revokes the `callback.net` token on a best-effort basis, deletes local
/// `callback.json`, and clears sync state.
#[utoipa::path(
    post,
    path = "/v1/callback/logout",
    operation_id = "logout_callback",
    tag = "callback",
    responses(
        (status = 200, description = "Logout result.", body = CallbackLogoutReply),
        (status = 500, description = "`not_saved`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn logout(State(api): State<Api>) -> Result<Reply<CallbackLogoutReply>, Refused> {
    let view = api
        .core
        .callback_logout()
        .await
        .map_err(|err| map::problem::refusal("POST /v1/callback/logout", err))?;
    Ok(Reply::ok(map_logout(view)))
}

fn parse_login_id(path: Result<Path<u64>, PathRejection>) -> Result<u64, Refused> {
    parse_u64_id(
        path,
        ErrorCode::UnknownCallbackLogin,
        "a callback sign-in ID is a whole number",
    )
}

pub(crate) fn map_summary(summary: &CoreSummary) -> CallbackSyncSummary {
    CallbackSyncSummary {
        signed_in: summary.signed_in,
        last_sync_at: optional_timestamp(summary.last_sync_at),
        last_error: summary.last_error.as_ref().map(|t| Text::new(t.as_str())),
        rows: summary.rows,
        tombstones: summary.tombstones,
        sign_in_needed: summary.sign_in_needed,
        pending_removals: summary.pending_removals,
    }
}

fn map_user(user: &CoreUser) -> CallbackUser {
    CallbackUser {
        id: user.id.as_ref().map(|t| Text::new(t.as_str())),
        email: user.email.as_ref().map(|t| Text::new(t.as_str())),
        name: user.name.as_ref().map(|t| Text::new(t.as_str())),
    }
}

fn map_status(view: &CallbackStatusView) -> CallbackStatus {
    CallbackStatus {
        signed_in: view.signed_in,
        expired: view.expired,
        user: view.user.as_ref().map(map_user),
        error: view.error.as_ref().map(|t| Text::new(t.as_str())),
        sync: map_summary(&view.sync),
    }
}

fn map_login(view: &CallbackLoginView) -> CallbackLogin {
    let state = match view.state {
        CoreLoginState::Waiting => CallbackLoginState::Waiting,
        CoreLoginState::Succeeded => CallbackLoginState::Succeeded,
        CoreLoginState::Failed => CallbackLoginState::Failed,
        CoreLoginState::Cancelled => CallbackLoginState::Cancelled,
        CoreLoginState::AlreadySignedIn => CallbackLoginState::AlreadySignedIn,
    };
    CallbackLogin {
        id: view.id,
        state,
        url: view.url.as_ref().map(|u| Secret::new(u.as_str())),
        expires_at: optional_timestamp(view.expires_at),
        user: view.user.as_ref().map(map_user),
        error: view.error.as_ref().map(|t| Text::new(t.as_str())),
    }
}

fn map_sync_reply(report: &CallbackSyncReport) -> CallbackSyncReply {
    CallbackSyncReply {
        signed_in: report.signed_in,
        adopted: report.adopted,
        pushed: report.pushed,
        created: report.created,
        added: report.added,
        evicted: report.evicted,
        expired: report.expired,
        emptied: report.emptied,
        rows: report.rows,
        last_sync_at: optional_timestamp(report.last_sync_at),
        last_error: report.last_error.as_ref().map(|t| Text::new(t.as_str())),
    }
}

fn map_logout(view: CallbackLogoutView) -> CallbackLogoutReply {
    CallbackLogoutReply {
        was_signed_in: view.was_signed_in,
        revoked: view.revoked,
    }
}
