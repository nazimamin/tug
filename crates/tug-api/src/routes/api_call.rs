//! `POST /v1/api`: direct authenticated provider API call (`tug api`).

use axum::extract::State;
use tug_core::{AccountId, ApiCallInput};
use tug_protocol::{ApiCallRequest, ApiCallResponse, ApiHeader, Problem, Text};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Post, "/v1/api", Some("api"), call)
}

/// Sends one authenticated HTTP request to a provider API using a stored
/// account credential.
///
/// Targets are restricted to relative `/...` paths and known provider hosts
/// (plus configured test override origins in testing mode). Returns `200 OK`
/// wrapping any received upstream HTTP status (including 3xx, 4xx, and 5xx)
/// without following redirects.
#[utoipa::path(
    post,
    path = "/v1/api",
    operation_id = "call_api",
    tag = "api",
    request_body = ApiCallRequest,
    responses(
        (status = 200, description = "Upstream HTTP status, sanitized headers, and body.", body = ApiCallResponse),
        (status = 400, description = "`bad_request` or `invalid_api_target`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 409, description = "`provider_mismatch`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 502, description = "`upstream_failed`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn call(
    State(api): State<Api>,
    JsonBody(body): JsonBody<ApiCallRequest>,
) -> Result<Reply<ApiCallResponse>, Refused> {
    let input = ApiCallInput {
        path: body.path,
        method: body.method.unwrap_or_else(|| "GET".to_owned()),
        account: body.account.map(AccountId::from),
        data: body.data,
    };
    let outcome = api
        .core
        .call_provider_api(input)
        .await
        .map_err(|err| map::problem::refusal("POST /v1/api", err))?;
    Ok(Reply::ok(ApiCallResponse {
        account: u64::from(outcome.account),
        provider: map::provider(outcome.provider),
        status: outcome.status,
        reason: Text::new(&outcome.reason),
        headers: outcome
            .headers
            .into_iter()
            .map(|(name, value)| ApiHeader {
                name: Text::new(&name),
                value: Text::new(&value),
            })
            .collect(),
        body: outcome.body,
        routing: outcome.routing.as_deref().map(Text::new),
    }))
}
