//! Server status, config reload, and proxy drain routes under `/v1/server`.

use axum::Extension;
use axum::extract::State;
use tug_core::Reloaded;
use tug_protocol::{CallerInfo, DrainReply, Problem, ServerState, Settings};

use crate::map;
use crate::reply::{Refused, Reply};
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Get, "/v1/server", None, show)
        .add(
            Verb::Post,
            "/v1/server/reload",
            Some("server.reload"),
            reload,
        )
        .add(Verb::Post, "/v1/server/drain", Some("server.drain"), drain)
        .add(
            Verb::Post,
            "/v1/server/undrain",
            Some("server.drain"),
            undrain,
        )
}

/// Returns server state, listener metadata, active pool status, and counters.
///
/// Clients such as `tug claude` read the proxy address, default client mode,
/// hold duration, and CA certificate path from this endpoint.
#[utoipa::path(
    get,
    path = "/v1/server",
    operation_id = "server",
    tag = "server",
    responses(
        (status = 200, description = "The server's state.", body = ServerState),
    ),
)]
pub(crate) async fn show(
    State(api): State<Api>,
    caller: Option<Extension<CallerInfo>>,
) -> Reply<ServerState> {
    let (view, last) = api.core.server();
    Reply::ok(map::server::state(
        &view,
        last,
        &api.proxy,
        caller.map(|Extension(info)| info),
    ))
}

/// Reloads `config.toml` from disk and applies live settings.
///
/// Keys requiring a restart are listed in `file.restart_needed`. Returns
/// `409 config_invalid` without changing active settings if validation fails.
#[utoipa::path(
    post,
    path = "/v1/server/reload",
    operation_id = "reload",
    tag = "server",
    responses(
        (status = 200, description = "The file is in force but for the keys that wait for a \
            restart.", body = Settings),
        (status = 409, description = "`config_invalid`: the file fails its check, and the \
            settings in force stay. The detail is the check's own words.",
            body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn reload(State(api): State<Api>) -> Result<Reply<Settings>, Refused> {
    let reloaded = api
        .core
        .reload()
        .await
        .map_err(|error| map::problem::refusal("POST /v1/server/reload", error))?;
    match reloaded {
        Reloaded::InForce { .. } => {
            let (view, last) = api.core.settings();
            Ok(Reply::ok(map::settings::map_settings(&view, last)))
        }
        Reloaded::Refused { fault } => Err(map::problem::config_invalid(&fault)),
    }
}

/// Enters graceful drain mode on the proxy listener.
///
/// New proxy requests receive `503` with `Retry-After: 5` while in-flight
/// requests run to completion. Idempotent.
#[utoipa::path(
    post,
    path = "/v1/server/drain",
    operation_id = "drain",
    tag = "server",
    responses(
        (status = 200, description = "The server is draining.", body = DrainReply),
    ),
)]
pub(crate) async fn drain(State(api): State<Api>) -> Reply<DrainReply> {
    let (status, last) = api.core.start_drain();
    Reply::ok(map::clients::drain_reply(status, last))
}

/// Cancels graceful drain mode so the proxy accepts new requests again.
///
/// Idempotent.
#[utoipa::path(
    post,
    path = "/v1/server/undrain",
    operation_id = "undrain",
    tag = "server",
    responses(
        (status = 200, description = "Drain mode is cleared.", body = DrainReply),
    ),
)]
pub(crate) async fn undrain(State(api): State<Api>) -> Reply<DrainReply> {
    let (status, last) = api.core.stop_drain();
    Reply::ok(map::clients::drain_reply(status, last))
}
