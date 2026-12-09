//! `/v1/warmup`: keep-warm scheduler status and on-demand sweep.

use axum::extract::State;
use tug_protocol::WarmupStatus;

use crate::map;
use crate::reply::Reply;
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Get, "/v1/warmup", Some("warmup"), show)
        .add(Verb::Post, "/v1/warmup", Some("warmup"), run)
}

/// Returns current keep-warm scheduler status and per-account states without
/// starting a sweep.
#[utoipa::path(
    get,
    path = "/v1/warmup",
    operation_id = "warmup_status",
    tag = "warmup",
    responses(
        (status = 200, description = "Current keep-warm scheduler status.", body = WarmupStatus),
    ),
)]
pub(crate) async fn show(State(api): State<Api>) -> Reply<WarmupStatus> {
    let (view, _) = api.core.warmup_status();
    Reply::ok(map::warmup::status(&view))
}

/// Runs one sequential keep-warm sweep across eligible idle Claude and Codex
/// OAuth accounts and returns updated status.
#[utoipa::path(
    post,
    path = "/v1/warmup",
    operation_id = "warmup_run",
    tag = "warmup",
    responses(
        (status = 200, description = "Keep-warm sweep finished with per-account results.", body = WarmupStatus),
    ),
)]
pub(crate) async fn run(State(api): State<Api>) -> Reply<WarmupStatus> {
    let view = api.core.warmup_now().await;
    Reply::ok(map::warmup::status(&view))
}
