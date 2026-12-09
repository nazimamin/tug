//! `/v1/resets`: cached banked resets snapshot, on-demand upstream reads, and
//! manual reset grant/credit redemption.

use axum::extract::State;
use tug_core::{AccountId, RedeemOutcomeKind};
use tug_protocol::{
    ErrorCode, Problem, ResetReadReply, ResetReadRequest, ResetRedeemReply, ResetRedeemRequest,
    ResetsSnapshot, Text,
};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Get, "/v1/resets", Some("resets"), list)
        .add(Verb::Post, "/v1/resets/read", Some("resets"), read)
        .add(Verb::Post, "/v1/resets/redeem", Some("resets"), redeem)
}

/// Returns the cached fleet snapshot of banked reset grants, credits, holds,
/// and Codex auto-redeem policy standing without making upstream network calls.
#[utoipa::path(
    get,
    path = "/v1/resets",
    operation_id = "resets",
    tag = "resets",
    responses(
        (status = 200, description = "Cached reset grants, holds, and policy standing.", body = ResetsSnapshot),
    ),
)]
pub(crate) async fn list(State(api): State<Api>) -> Reply<ResetsSnapshot> {
    let (view, last) = api.core.resets_snapshot();
    Reply::ok(map::resets::snapshot(&view, last))
}

/// Reads live banked reset grants or credits for one account.
///
/// Honors the per-account 2-minute poll floor and any upstream `Retry-After`
/// header.
#[utoipa::path(
    post,
    path = "/v1/resets/read",
    operation_id = "resets_read",
    tag = "resets",
    request_body = ResetReadRequest,
    responses(
        (status = 200, description = "Fresh or cached reset details for the account.", body = ResetReadReply),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn read(
    State(api): State<Api>,
    JsonBody(body): JsonBody<ResetReadRequest>,
) -> Result<Reply<ResetReadReply>, Refused> {
    let outcome = api
        .core
        .read_resets(AccountId::from(body.account))
        .await
        .map_err(|e| map::problem::refusal("POST /v1/resets/read", e))?;
    Ok(Reply::ok(map::resets::read_reply(&outcome)))
}

/// Redeems one banked Claude reset grant or Codex reset credit on an account.
#[utoipa::path(
    post,
    path = "/v1/resets/redeem",
    operation_id = "resets_redeem",
    tag = "resets",
    request_body = ResetRedeemRequest,
    responses(
        (status = 200, description = "The reset landed.", body = ResetRedeemReply),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`reset_held` (active fleet hold without `force`) or `reset_declined` (refused locally or upstream).", body = Problem,
            content_type = "application/problem+json"),
        (status = 502, description = "`reset_uncertain`: claim sent with no readable verdict and fleet hold armed.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn redeem(
    State(api): State<Api>,
    JsonBody(body): JsonBody<ResetRedeemRequest>,
) -> Result<Reply<ResetRedeemReply>, Refused> {
    let outcome = api
        .core
        .redeem_reset(AccountId::from(body.account), &body.grant_id, body.force)
        .await
        .map_err(|e| map::problem::refusal("POST /v1/resets/redeem", e))?;
    match outcome.status {
        RedeemOutcomeKind::Redeemed => Ok(Reply::ok(map::resets::redeem_reply(&outcome))),
        RedeemOutcomeKind::Held => Err(Refused::new(
            ErrorCode::ResetHeld,
            Some(Text::new(outcome.message.as_str())),
        )),
        RedeemOutcomeKind::Declined => Err(Refused::new(
            ErrorCode::ResetDeclined,
            Some(Text::new(outcome.message.as_str())),
        )),
        RedeemOutcomeKind::Uncertain => Err(Refused::new(
            ErrorCode::ResetUncertain,
            Some(Text::new(outcome.message.as_str())),
        )),
    }
}
