//! `/v1/probe`: on-demand zero-spend quota and profile probe cycle.

use axum::extract::State;
use tug_protocol::ProbeStatus;

use crate::map;
use crate::reply::Reply;
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Post, "/v1/probe", Some("probe"), run)
}

/// Runs one zero-spend quota probe cycle across all eligible accounts and
/// returns updated prober status.
///
/// Executes on demand even when periodic probing is disabled in config.
#[utoipa::path(
    post,
    path = "/v1/probe",
    operation_id = "probe",
    tag = "probe",
    responses(
        (status = 200, description = "Quota probe cycle finished with per-account results.", body = ProbeStatus),
    ),
)]
pub(crate) async fn run(State(api): State<Api>) -> Reply<ProbeStatus> {
    let view = api.core.probe_now().await;
    Reply::ok(map::probe::status(&view))
}
