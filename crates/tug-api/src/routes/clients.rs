//! `/v1/clients`: per-client-key usage, custom usage dimensions, and active
//! weekly USD spending limits.

use axum::extract::State;
use tug_protocol::ClientsUsage;

use crate::map;
use crate::reply::Reply;
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Get, "/v1/clients", Some("clients.usage"), show)
}

/// Returns per-client-key usage, custom usage dimensions, and active weekly
/// USD spending limits.
#[utoipa::path(
    get,
    path = "/v1/clients",
    operation_id = "clients",
    tag = "clients",
    responses(
        (status = 200, description = "Per-client-key usage, custom dimensions, and weekly limits.",
            body = ClientsUsage),
    ),
)]
pub(crate) async fn show(State(api): State<Api>) -> Reply<ClientsUsage> {
    let (view, last) = api.core.clients_usage();
    Reply::ok(map::clients::usage(&view, last))
}
