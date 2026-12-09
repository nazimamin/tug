//! `/v1/quota`: each account's quota and the pool's.

use axum::extract::State;
use tug_protocol::QuotaSummary;

use crate::map;
use crate::reply::Reply;
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Get, "/v1/quota", Some("quota"), show)
}

/// Returns plan-weighted quota utilization for each account and the active pool.
///
/// Built solely from cached pool state without making upstream network calls.
#[utoipa::path(
    get,
    path = "/v1/quota",
    operation_id = "quota",
    tag = "quota",
    responses((status = 200, description = "Each account's quota and the pool's.",
        body = QuotaSummary)),
)]
pub(crate) async fn show(State(api): State<Api>) -> Reply<QuotaSummary> {
    let (view, last) = api.core.quota();
    Reply::ok(map::quota::summary(&view, last))
}
