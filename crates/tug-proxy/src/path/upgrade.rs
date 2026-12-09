//! HTTP/1.1 WebSocket upgrade relay on client-credential paths.
//!
//! Only `HTTP/1.1` upgrade requests classified as `PathClass::ClientCredential`
//! reach this module. The upstream handshake runs on [`Lane::ClientCredential`]
//! through [`tug_core::net::Connector::upgrade`]. On `101 Switching Protocols`,
//! the handshake headers go back through [`upgrade_reply_headers_with`] (never
//! [`reply_head`]) and a tracked task on `shared.tasks` joins both upgraded
//! streams and copies bytes bidirectionally until both sides close, either
//! side errors, or `shared.stop` or `shared.cut` fires (matching
//! [`crate::tunnel`]). Non-101 replies pipe back through [`reply_head`] under
//! [`WirePolicy::client_credential_with_overage`] so error bodies arrive intact.

use std::io;
use std::time::Instant;

use http::header::CONTENT_LENGTH;
use http::uri::PathAndQuery;
use http::{Request, Response, Uri};
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tug_core::Provider;
use tug_core::net::{Chunks, Lane, UpgradeOutcome, UpstreamUpgrade};
use tug_providers::{
    Cause, ProxyRefusal, WirePolicy, reply_head, strip_extra_headers, upgrade_reply_headers_with,
    upgrade_request_headers,
};

use crate::proxy::Shared;
use crate::reply::{self, Body};

/// Termination reason for an upgraded bidirectional relay. Logged at debug
/// level only and holds no headers, paths, or payload bytes.
#[derive(Debug)]
enum Outcome {
    /// Both sides closed cleanly after transferring `up` (client -> upstream)
    /// and `down` (upstream -> client) bytes.
    Closed { up: u64, down: u64 },
    /// Hyper could not hand over the client's upgraded socket.
    ClientUpgradeFailed,
    /// The upstream connection failed before handing over its upgraded socket.
    UpstreamUpgradeFailed(Cause),
    /// Reading or writing failed on either side during bidirectional copy.
    RelayFailed(io::ErrorKind),
    /// The proxy stopped or was cut.
    Stopped,
}

/// Relays an HTTP/1.1 upgrade `request` on [`Lane::ClientCredential`]. Strips
/// configured usage-dimension headers while preserving WebSocket handshake
/// headers, and records one client connection on `101` when `client_key` is
/// present.
pub(crate) async fn relay(
    shared: &Shared,
    provider: Provider,
    client_key: Option<&str>,
    mut request: Request<Incoming>,
) -> Response<Body> {
    let client_upgrade = hyper::upgrade::on(&mut request);
    let (parts, body) = request.into_parts();
    let strip_overage = shared.core.wire_policy().strip_overage_headers();
    let upstream_req = build_upstream_upgrade(shared, provider, &parts);

    let net = shared.core.net();
    match net
        .upgrade(
            Lane::ClientCredential,
            net.origin_for(provider),
            upstream_req,
        )
        .await
    {
        Err(cause) => {
            tracing::warn!(%cause, "an upgrade on the client's own credential got no reply; 502");
            let response = reply::own(ProxyRefusal::Unreachable.reply());
            drain_or_close(body, &parts.headers, shared.max_body_bytes, response).await
        }
        Ok(UpgradeOutcome::Rejected(incoming)) => {
            tracing::info!(
                status = incoming.status.as_u16(),
                "WebSocket upgrade refused by upstream"
            );
            let head = reply_head(
                incoming.status,
                &incoming.headers,
                false,
                WirePolicy::client_credential_with_overage(strip_overage),
            );
            let mut response = Response::new(Body::pipe(incoming.body));
            *response.status_mut() = incoming.status;
            *response.headers_mut() = head.into_headers();
            drain_or_close(body, &parts.headers, shared.max_body_bytes, response).await
        }
        Ok(UpgradeOutcome::Switched {
            status,
            headers,
            upstream,
        }) => {
            tracing::info!("WebSocket upgrade connected");
            if let Some(client) = client_key {
                shared.core.record_client_connection(client);
            }
            spawn_bridge(shared, client_upgrade, upstream, Instant::now());
            let mut response = Response::new(Body::full(None));
            *response.status_mut() = status;
            *response.headers_mut() = upgrade_reply_headers_with(&headers, strip_overage);
            response
        }
    }
}

fn build_upstream_upgrade(
    shared: &Shared,
    provider: Provider,
    parts: &http::request::Parts,
) -> Request<Chunks> {
    let target = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    let target = if provider == Provider::Anthropic {
        tug_core::join_base_path(shared.core.global_anthropic_base_path(), &target)
    } else {
        target
    };
    let ring = shared.core.auth_ring();
    let mut headers = upgrade_request_headers(&parts.headers);
    strip_extra_headers(&mut headers, ring.dimension_headers(), true);
    // The upstream upgrade request carries an empty body (`Chunks::default()`),
    // so never forward a client-supplied `content-length`.
    headers.remove(CONTENT_LENGTH);
    let mut upstream_req = Request::new(Chunks::default());
    *upstream_req.method_mut() = parts.method.clone();
    *upstream_req.uri_mut() = Uri::from(target);
    *upstream_req.headers_mut() = headers;
    upstream_req
}

async fn drain_or_close(
    body: Incoming,
    headers: &http::HeaderMap,
    max_body_bytes: Option<std::num::NonZeroU64>,
    mut response: Response<Body>,
) -> Response<Body> {
    if !super::body::drain(body, headers, max_body_bytes).await {
        response.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
    }
    response
}

/// Spawns the tracked bidirectional copy task on `shared.tasks`.
///
/// Like [`crate::tunnel`], both `stop` and `cut` close an open upgraded stream
/// because no finite HTTP reply is owed once protocols have switched.
fn spawn_bridge(
    shared: &Shared,
    client_upgrade: OnUpgrade,
    upstream: UpstreamUpgrade,
    started_at: Instant,
) {
    let (stop, cut) = (shared.stop.clone(), shared.cut.clone());
    shared.tasks.spawn(async move {
        let outcome = tokio::select! {
            outcome = bridge(client_upgrade, upstream) => outcome,
            () = stop.cancelled() => Outcome::Stopped,
            () = cut.cancelled() => Outcome::Stopped,
        };
        let elapsed_ms = started_at.elapsed().as_millis();
        match outcome {
            Outcome::Closed { up, down } => {
                tracing::info!(up, down, elapsed_ms, "WebSocket relay closed");
            }
            Outcome::ClientUpgradeFailed => {
                tracing::debug!(elapsed_ms, "a client connection closed before its upgrade finished");
            }
            Outcome::UpstreamUpgradeFailed(cause) => {
                tracing::debug!(%cause, elapsed_ms, "an upstream connection failed before its upgrade finished");
            }
            Outcome::RelayFailed(kind) => {
                tracing::info!(?kind, elapsed_ms, "WebSocket relay ended with an I/O error");
            }
            Outcome::Stopped => {
                tracing::info!(elapsed_ms, "WebSocket relay closed on shutdown");
            }
        }
    });
}

/// Waits for both upgraded sockets and copies bytes bidirectionally until both
/// sides close or either side fails.
async fn bridge(client_upgrade: OnUpgrade, upstream: UpstreamUpgrade) -> Outcome {
    let client = async {
        client_upgrade
            .await
            .map_err(|_| Outcome::ClientUpgradeFailed)
    };
    let upstream = async {
        upstream
            .ready()
            .await
            .map_err(Outcome::UpstreamUpgradeFailed)
    };
    let (client, upstream) = match tokio::try_join!(client, upstream) {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };
    let mut client = TokioIo::new(client);
    let mut upstream = TokioIo::new(upstream);
    match tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
        Ok((up, down)) => Outcome::Closed { up, down },
        Err(error) => Outcome::RelayFailed(error.kind()),
    }
}
