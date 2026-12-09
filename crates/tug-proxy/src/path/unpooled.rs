//! Pass-through request paths sent on the client's own credential rather than
//! a pooled account.
//!
//! Covers three flows:
//! - Client identity and control-plane endpoints (`relay`), piped untimed
//!   without taking an admission-gate slot.
//! - Client OAuth token refreshes (`refresh`), buffered up to `max_body_bytes` and
//!   forwarded through `Connector::send`.
//! - Single fallback retries of `GET` requests whose pooled token drew a scope
//!   403 (`on_client_credential`), sent with an empty body on the client's
//!   original bearer token.
//!
//! None of these select a pooled account or feed quota/health state back into
//! the pool, and all stream responses directly back to the client.

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, HeaderName};
use http::uri::PathAndQuery;
use http::{HeaderMap, Request, Response, Uri};
use hyper::body::Incoming;
use tug_core::net::{Chunks, Incoming as Reply, Lane, Outgoing, PipeTimeouts, Unsent};
use tug_core::{Core, End, Flight, Provider};
use tug_providers::{
    ProxyRefusal, WirePolicy, client_headers, client_refresh_headers, reply_head,
    strip_extra_headers,
};

use super::Prepared;
use super::body::{self, BodyError};
use super::capture::Capture;
use crate::error::Cut;
use crate::proxy::Shared;
use crate::reply::{self, Body};

/// Relays a client-credential request directly on [`Lane::ClientCredential`]
/// without entering the admission gate or touching any pooled account.
///
/// Uses [`PipeTimeouts::Stream`] so long-poll endpoints stay open past 120 s.
/// Transport failures before headers return HTTP 502, and mid-body failures
/// cut the client response.
pub(crate) async fn relay(
    shared: &Shared,
    provider: Provider,
    strip_headers: &[HeaderName],
    request: Request<Incoming>,
) -> Response<Body> {
    let (mut parts, body) = request.into_parts();
    parts.headers = client_headers(&parts.headers);
    strip_extra_headers(&mut parts.headers, strip_headers, false);
    let upstream = Request::from_parts(parts, body);
    let net = shared.core.net();
    match net
        .pipe(
            Lane::ClientCredential,
            net.origin_for(provider),
            None,
            PipeTimeouts::Stream,
            upstream,
        )
        .await
    {
        Ok(reply) => pipe_reply(reply, shared.core.wire_policy().strip_overage_headers()),
        Err(cause) => {
            tracing::warn!(%cause, "a request on the client's own credential got no reply; 502");
            reply::own(ProxyRefusal::Unreachable.reply())
        }
    }
}

/// Forwards a client OAuth token refresh (`POST /v1/oauth/token`) through the
/// admission gate with minimal headers and no pooled credential.
///
/// Buffers the request body under `max_body_bytes` (returning 413 if exceeded) and
/// maps every pre-header transport or queue failure to HTTP 502.
pub(crate) async fn refresh(
    shared: &Shared,
    request: Request<Incoming>,
    capture: &mut Capture,
) -> Result<Response<Body>, Cut> {
    let (parts, body) = request.into_parts();
    let body = match read_refresh_body(body, &parts.headers, shared).await? {
        Ok(body) => body,
        Err(refusal) => return Ok(refusal),
    };
    capture.read(body.len());
    let outgoing = Outgoing {
        method: parts.method,
        target: extract_target(&parts.uri),
        headers: client_refresh_headers(&parts.headers, body.len()),
        body: Chunks::from(body),
    };
    Ok(
        match shared
            .core
            .net()
            .send(Lane::ClientCredential, outgoing)
            .await
        {
            Ok(reply) => pipe_reply(reply, shared.core.wire_policy().strip_overage_headers()),
            Err(unsent) => reply_unanswered(unsent, ProxyRefusal::Unreachable),
        },
    )
}

/// Retries a `GET` request whose pooled token received a scope 403 once using
/// the client's own bearer token and an empty body.
///
/// Maps queue saturation to HTTP 503 and other pre-header failures to HTTP 502.
/// Strips `content-length` because the retry sends no body. Ends the flight
/// immediately on headers since the pooled account was already released.
pub(crate) async fn on_client_credential(
    core: &Core,
    mut flight: Flight,
    request: &Prepared,
) -> Response<Body> {
    let mut headers = client_headers(&request.headers);
    strip_extra_headers(&mut headers, &request.strip_headers, false);
    headers.remove(CONTENT_LENGTH);
    let outgoing = Outgoing {
        method: request.method.clone(),
        target: request.target.clone(),
        headers,
        body: Chunks::default(),
    };
    let response = match core
        .net()
        .send_for(
            request.provider,
            Lane::ClientCredential,
            outgoing,
            None,
            None,
        )
        .await
    {
        Ok(reply) => pipe_reply(reply, core.wire_policy().strip_overage_headers()),
        Err(unsent) => reply_unanswered(unsent, ProxyRefusal::QueueFull),
    };
    let status = response.status();
    flight.end(if status.as_u16() >= 400 {
        End::Refused {
            status,
            error_type: None,
        }
    } else {
        End::Completed {
            status,
            usage: None,
        }
    });
    response
}

async fn read_refresh_body(
    body: Incoming,
    headers: &HeaderMap,
    shared: &Shared,
) -> Result<Result<Bytes, Response<Body>>, Cut> {
    match body::read(body, headers, shared.max_body_bytes).await {
        Ok(body) => Ok(Ok(body)),
        Err(BodyError::TooLarge) => {
            tracing::info!("a request body over the limit was refused with a 413");
            Ok(Err(reply::own(ProxyRefusal::BodyTooLarge.reply())))
        }
        Err(BodyError::Cut(cut)) => Err(cut),
    }
}

fn extract_target(uri: &Uri) -> PathAndQuery {
    uri.path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"))
}

fn pipe_reply(reply: Reply, strip_overage: bool) -> Response<Body> {
    let head = reply_head(
        reply.status,
        &reply.headers,
        false,
        WirePolicy::client_credential_with_overage(strip_overage),
    );
    let mut response = Response::new(Body::pipe(reply.body));
    *response.status_mut() = reply.status;
    *response.headers_mut() = head.into_headers();
    response
}

fn reply_unanswered(unsent: Unsent, full: ProxyRefusal) -> Response<Body> {
    tracing::warn!(%unsent, "a request on the client's own credential got no reply");
    reply::own(map_unsent_refusal(unsent, full).reply())
}

fn map_unsent_refusal(unsent: Unsent, full: ProxyRefusal) -> ProxyRefusal {
    match unsent {
        Unsent::QueueFull => full,
        Unsent::Failed(_) => ProxyRefusal::Unreachable,
    }
}

#[cfg(test)]
mod tests {
    use tug_providers::Cause;

    use super::*;

    #[test]
    fn a_full_queue_is_a_503_only_for_the_resend_on_the_clients_credential() {
        // Queue saturation returns 503 for client-credential fallback retries,
        // while token refreshes map all pre-header failures to 502.
        let failed = Unsent::Failed(Cause::ConnectionReset);
        let (full, unreachable) = (ProxyRefusal::QueueFull, ProxyRefusal::Unreachable);
        assert_eq!(map_unsent_refusal(Unsent::QueueFull, full.clone()), full);
        assert_eq!(map_unsent_refusal(failed, full), unreachable);
        assert_eq!(
            map_unsent_refusal(Unsent::QueueFull, unreachable.clone()),
            unreachable
        );
        assert_eq!(map_unsent_refusal(failed, unreachable.clone()), unreachable);
    }
}
