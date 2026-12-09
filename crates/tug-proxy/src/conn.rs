//! Connection drivers for outer HTTP/1.1 listeners and inner MITM TLS tunnels.
//!
//! Each outer TCP connection runs hyper's HTTP/1.1 server with upgrades
//! enabled and dispatches three request forms:
//!
//! - `CONNECT` requests enter [`connect::connect`] for MITM interception,
//!   self-test termination, or pass-through tunneling.
//! - Absolute-URI requests enter [`forward::forward_request`] for direct
//!   HTTP/HTTPS forwarding.
//! - Origin-form requests enter base-URL mode after browser-origin and
//!   local-`Host` checks.
//!
//! Inside an intercepted TLS tunnel, ALPN selects HTTP/2 or HTTP/1.1 and every
//! request goes directly to the request path without running browser guards.
//! On graceful `stop`, HTTP/1.1 finishes the current reply, HTTP/2 sends
//! `GOAWAY` and drains active streams, and pending TLS handshakes close. On
//! `cut`, all connections and streams drop immediately.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use http::header::{CONNECTION, HeaderName, UPGRADE};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, Version};
use hyper::body::Incoming;
use hyper::rt::{Read, Write};
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{API_KEY_HEADER, AuthVerdict, KeyRing, LaunchId, Provider};

use crate::authority::HTTP2;
use crate::error::Cut;
use crate::path::body;
use crate::proxy::Shared;
use crate::reply::{self, Body};
use crate::{connect, forward, guard, launch, path};

/// Idle and request-head read timeout for HTTP/1.1 connections on both the
/// outer listener and intercepted tunnels.
const HEAD_WAIT: Duration = Duration::from_secs(120);

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");

/// Per-connection HTTP/1.1 buffer cap (16 KiB) bounding both request header
/// size and per-connection read/write memory overhead.
const HTTP1_BUFFER: usize = 16 * 1024;

/// Per-stream HTTP/2 send buffer limit (64 KiB) for slow clients.
const STREAM_BUFFER: usize = 64 * 1024;

/// Maximum accepted HTTP/2 header list size (64 KiB).
const HEADER_LIST: u32 = 64 * 1024;

/// Maximum concurrent HTTP/2 streams permitted per intercepted tunnel.
const STREAMS: u32 = 200;

/// Timeout for TLS handshakes inside intercepted tunnels and for receiving
/// the single request on a self-test tunnel.
const HANDSHAKE: Duration = Duration::from_secs(30);

/// Serves one accepted TCP connection until it closes, `cut` fires, or `stop`
/// fires and the active reply completes. Half-close remains disabled so client
/// disconnects cancel in-flight requests immediately.
pub(crate) async fn serve(stream: TcpStream, peer: SocketAddr, shared: Arc<Shared>) {
    let (stop, cut) = (shared.stop.clone(), shared.cut.clone());
    let service =
        service_fn(move |request| handle_outer_request(Arc::clone(&shared), peer, request));
    let connection = http1_builder(HEAD_WAIT)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    let ended = drive(
        connection,
        |connection| connection.graceful_shutdown(),
        &stop,
        &cut,
    )
    .await;
    // Client disconnects or intentional request cuts terminate connections with
    // errors that are expected in normal operation.
    if let Some(Err(error)) = ended {
        tracing::debug!(%error, "a client connection ended with an error");
    }
}

/// hyper's HTTP/1.1 server as every connection of the proxy uses it, with
/// `head_wait` for a request's head.
fn http1_builder(head_wait: Duration) -> http1::Builder {
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(head_wait)
        .max_buf_size(HTTP1_BUFFER);
    builder
}

/// Polls `connection` until it ends, or returns `None` when `cut` fires. On
/// `stop` it calls `shutdown` once and goes on polling, so that the reply in
/// hand finishes.
async fn drive<C, E>(
    connection: C,
    shutdown: impl Fn(Pin<&mut C>),
    stop: &CancellationToken,
    cut: &CancellationToken,
) -> Option<Result<(), E>>
where
    C: Future<Output = Result<(), E>>,
{
    let mut connection = pin!(connection);
    let mut stopping = false;
    loop {
        tokio::select! {
            ended = connection.as_mut() => return Some(ended),
            () = cut.cancelled() => return None,
            () = stop.cancelled(), if !stopping => {
                stopping = true;
                shutdown(connection.as_mut());
            }
        }
    }
}

/// Dispatches an outer-listener request after enforcing configured proxy key auth.
async fn handle_outer_request(
    shared: Arc<Shared>,
    peer: SocketAddr,
    request: Request<Incoming>,
) -> Result<Response<Body>, Cut> {
    if request.method() == Method::CONNECT {
        return Ok(connect::connect(&shared, peer, request).await);
    }
    let kept = keeps_connection_alive(&request);
    let ring = shared.core.auth_ring();
    let presented = request
        .headers()
        .get(&API_KEY_HEADER)
        .and_then(|v| v.to_str().ok());
    let verdict = ring.authenticate(presented);
    let exempt = ring.is_loopback_exempt(request.headers(), peer.ip());
    if !verdict.is_ok() && !exempt {
        let refusal = reply::own(tug_providers::ProxyRefusal::InvalidProxyKey.reply());
        let mut response = body::drain_and_reply(request, shared.max_body_bytes, refusal).await;
        add_keep_alive_header(kept, &mut response);
        return Ok(response);
    }
    // Plain forwarding runs before browser guards because browsers cannot send
    // absolute-form HTTP proxy requests from page scripts.
    let mut response = if request.uri().scheme().is_some() {
        if request.headers().contains_key(UPGRADE) {
            body::drain_and_reply(
                request,
                shared.max_body_bytes,
                reply::closed(StatusCode::BAD_REQUEST),
            )
            .await
        } else {
            forward::forward_request(&shared, &ring, request).await
        }
    } else {
        handle_base_url(&shared, &ring, verdict, exempt, request).await?
    };
    add_keep_alive_header(kept, &mut response);
    Ok(response)
}

/// Advertised HTTP/1.1 `Keep-Alive: timeout=<seconds>` value matching
/// [`HEAD_WAIT`] so client connection pools close idle sockets first.
static KEEP_ALIVE_VALUE: LazyLock<Option<HeaderValue>> =
    LazyLock::new(|| HeaderValue::from_str(&format!("timeout={}", HEAD_WAIT.as_secs())).ok());

fn keeps_connection_alive(request: &Request<Incoming>) -> bool {
    request.version() == Version::HTTP_11 && !has_connection_close(request.headers())
}

fn has_connection_close(headers: &HeaderMap) -> bool {
    headers
        .get_all(CONNECTION)
        .iter()
        .any(|value| value.as_bytes().eq_ignore_ascii_case(b"close"))
}

fn add_keep_alive_header(kept: bool, response: &mut Response<Body>) {
    if !kept
        || response.status() == StatusCode::SWITCHING_PROTOCOLS
        || has_connection_close(response.headers())
    {
        return;
    }
    if let Some(value) = KEEP_ALIVE_VALUE.as_ref() {
        response.headers_mut().insert(KEEP_ALIVE, value.clone());
    }
}

/// Handles a direct base-URL request after enforcing browser guards (unless
/// key-authenticated) and extracting any `/tug-launch/<token>/` prefix.
async fn handle_base_url(
    shared: &Shared,
    ring: &KeyRing,
    verdict: AuthVerdict,
    exempt: bool,
    mut request: Request<Incoming>,
) -> Result<Response<Body>, Cut> {
    let key_authenticated = matches!(verdict, AuthVerdict::Operator | AuthVerdict::Client { .. });
    let is_upgrade = request.headers().contains_key(UPGRADE);
    if let Some(refusal) = check_base_url_guard(
        is_upgrade,
        key_authenticated,
        exempt,
        ring,
        request.headers(),
        shared.listen,
    ) {
        return Ok(body::drain_and_reply(
            request,
            shared.max_body_bytes,
            reply::own(refusal.reply()),
        )
        .await);
    }
    let client_key = verdict.client_name().map(str::to_owned);
    let target = request
        .uri()
        .path_and_query()
        .map_or("", PathAndQuery::as_str);
    if is_upgrade && !tug_providers::is_valid_upgrade_target(target) {
        return Ok(body::drain_and_reply(
            request,
            shared.max_body_bytes,
            reply::closed(StatusCode::BAD_REQUEST),
        )
        .await);
    }
    let (token, rest) = launch::strip_from_path(target);
    let Some(token) = token else {
        if launch::has_launch_prefix_segment(target) {
            tracing::debug!("a target named the launch prefix with no token cut off; 404");
            let refusal = reply::own(tug_providers::ProxyRefusal::LaunchPrefix.reply());
            return Ok(body::drain_and_reply(request, shared.max_body_bytes, refusal).await);
        }
        return path::serve(shared, None, None, client_key, request).await;
    };
    let launch = shared.core.launch_of(token.as_str());
    match rest.parse::<Uri>() {
        Ok(rest) => *request.uri_mut() = rest,
        Err(_) => {
            let refusal = reply::own(tug_providers::ProxyRefusal::NotAPath.reply());
            return Ok(body::drain_and_reply(request, shared.max_body_bytes, refusal).await);
        }
    }
    path::serve(shared, launch, None, client_key, request).await
}

fn check_base_url_guard(
    is_upgrade: bool,
    key_authenticated: bool,
    exempt: bool,
    ring: &KeyRing,
    headers: &HeaderMap,
    listen: SocketAddr,
) -> Option<tug_providers::ProxyRefusal> {
    if key_authenticated {
        return None;
    }
    if !is_upgrade {
        return guard::check_browser(headers, listen).err();
    }
    if ring.has_keys() && !exempt {
        return Some(tug_providers::ProxyRefusal::InvalidProxyKey);
    }
    guard::check_ws_browser(headers, listen)
        .err()
        .map(|refusal| {
            if ring.has_keys() {
                tug_providers::ProxyRefusal::InvalidProxyKey
            } else {
                refusal
            }
        })
}

/// Handler mode for a TLS-terminated MITM `CONNECT` tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TunnelMode {
    /// Routes inner requests through the proxy request path for `provider`.
    Intercept {
        launch: Option<LaunchId>,
        provider: Provider,
        client_key: Option<String>,
    },
    /// Answers inner requests locally with the MITM self-test JSON response.
    SelfTest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandshakeError {
    /// Client disconnected before hyper handed over the upgraded stream.
    Upgrade,
    /// TLS handshake failed (most often because the client does not trust `ca.pem`).
    Handshake,
    /// TLS handshake exceeded [`HANDSHAKE`].
    Slow,
    /// Proxy shutdown interrupted the handshake.
    Stopped,
}

/// Spawns a tracked task to terminate TLS and serve HTTP inside a `CONNECT` tunnel.
pub(crate) fn terminate(shared: &Arc<Shared>, upgrade: OnUpgrade, mode: TunnelMode) {
    let tunnel = terminated(Arc::clone(shared), upgrade, mode);
    shared.tasks.spawn(tunnel);
}

async fn terminated(shared: Arc<Shared>, upgrade: OnUpgrade, mode: TunnelMode) {
    let acceptor = match mode {
        TunnelMode::Intercept { .. } => &shared.intercept,
        TunnelMode::SelfTest => &shared.self_test,
    };
    let tls = match handshake(&shared, upgrade, acceptor).await {
        Ok(tls) => tls,
        Err(why) => {
            tracing::debug!(?why, "a tunnel closed before its TLS handshake ended");
            return;
        }
    };
    if let Some(Err(error)) = inside_tls(tls, shared, mode).await {
        tracing::debug!(%error, "a connection inside a tunnel ended with an error");
    }
}

async fn inside_tls(
    tls: TlsStream<TokioIo<Upgraded>>,
    shared: Arc<Shared>,
    mode: TunnelMode,
) -> Option<Result<(), hyper::Error>> {
    let http2 = tls.get_ref().1.alpn_protocol() == Some(HTTP2);
    let io = TokioIo::new(tls);
    match mode {
        TunnelMode::SelfTest => self_test(io, &shared.stop, &shared.cut).await,
        TunnelMode::Intercept {
            launch,
            provider,
            client_key,
        } if http2 => intercepted_http2(io, shared, launch, provider, client_key).await,
        TunnelMode::Intercept {
            launch,
            provider,
            client_key,
        } => intercepted_http1(io, shared, launch, provider, client_key).await,
    }
}

async fn handshake(
    shared: &Shared,
    upgrade: OnUpgrade,
    acceptor: &TlsAcceptor,
) -> Result<TlsStream<TokioIo<Upgraded>>, HandshakeError> {
    let opening = async {
        let client = upgrade.await.map_err(|_| HandshakeError::Upgrade)?;
        match tokio::time::timeout(HANDSHAKE, acceptor.accept(TokioIo::new(client))).await {
            Ok(Ok(tls)) => Ok(tls),
            Ok(Err(_)) => Err(HandshakeError::Handshake),
            Err(_) => Err(HandshakeError::Slow),
        }
    };
    tokio::select! {
        opened = opening => opened,
        () = shared.stop.cancelled() => Err(HandshakeError::Stopped),
        () = shared.cut.cancelled() => Err(HandshakeError::Stopped),
    }
}

async fn self_test<I>(
    io: I,
    stop: &CancellationToken,
    cut: &CancellationToken,
) -> Option<Result<(), hyper::Error>>
where
    I: Read + Write + Unpin,
{
    let service = service_fn(|request| std::future::ready(connect::self_test(&request)));
    let connection = http1_builder(HANDSHAKE).serve_connection(io, service);
    drive(
        connection,
        |connection| connection.graceful_shutdown(),
        stop,
        cut,
    )
    .await
}

/// Serves an intercepted HTTP/1.1 tunnel with 120-second keep-alive and
/// upgrade support for client-credential WebSocket relays.
async fn intercepted_http1<I>(
    io: I,
    shared: Arc<Shared>,
    launch: Option<LaunchId>,
    provider: Provider,
    client_key: Option<String>,
) -> Option<Result<(), hyper::Error>>
where
    I: Read + Write + Unpin + Send + 'static,
{
    let (stop, cut) = (shared.stop.clone(), shared.cut.clone());
    let service = service_fn(move |request: Request<Incoming>| {
        let kept = keeps_connection_alive(&request);
        let served = handle_tunnel_request(
            Arc::clone(&shared),
            launch,
            provider,
            client_key.clone(),
            request,
        );
        async move {
            let mut response = served.await?;
            add_keep_alive_header(kept, &mut response);
            Ok::<_, Cut>(response)
        }
    });
    let connection = http1_builder(HEAD_WAIT)
        .serve_connection(io, service)
        .with_upgrades();
    drive(
        connection,
        |connection| connection.graceful_shutdown(),
        &stop,
        &cut,
    )
    .await
}

/// Serves an intercepted HTTP/2 tunnel with tracked per-stream tasks.
///
/// Individual stream resets and cuts stay isolated from sibling streams,
/// HTTP/2 extended `CONNECT` remains disabled, and no idle connection timeout
/// is imposed.
async fn intercepted_http2<I>(
    io: I,
    shared: Arc<Shared>,
    launch: Option<LaunchId>,
    provider: Provider,
    client_key: Option<String>,
) -> Option<Result<(), hyper::Error>>
where
    I: Read + Write + Unpin + Send + 'static,
{
    let (stop, cut) = (shared.stop.clone(), shared.cut.clone());
    let executor = TrackedExecutor {
        tasks: shared.tasks.clone(),
        cut: cut.clone(),
    };
    let service = service_fn(move |request| {
        handle_tunnel_request(
            Arc::clone(&shared),
            launch,
            provider,
            client_key.clone(),
            request,
        )
    });
    let mut builder = http2::Builder::new(executor);
    builder
        .timer(TokioTimer::new())
        .max_concurrent_streams(STREAMS)
        .max_header_list_size(HEADER_LIST)
        .max_send_buf_size(STREAM_BUFFER);
    let connection = builder.serve_connection(io, service);
    drive(
        connection,
        |connection| connection.graceful_shutdown(),
        &stop,
        &cut,
    )
    .await
}

async fn handle_tunnel_request(
    shared: Arc<Shared>,
    launch: Option<LaunchId>,
    provider: Provider,
    client_key: Option<String>,
    request: Request<Incoming>,
) -> Result<Response<Body>, Cut> {
    path::serve(&shared, launch, Some(provider), client_key, request).await
}

/// Hyper HTTP/2 stream executor that tracks every stream on `tasks` and aborts
/// it immediately when `cut` fires.
#[derive(Clone)]
struct TrackedExecutor {
    tasks: TaskTracker,
    cut: CancellationToken,
}

impl<F> hyper::rt::Executor<F> for TrackedExecutor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, future: F) {
        let cut = self.cut.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                _ = future => {}
                () = cut.cancelled() => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::Instant;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_self_test_answers_one_request_and_waits_30_seconds_for_it() {
        // Self-test answers one request and closes idle connections after 30 seconds.
        let (stop, cut) = (CancellationToken::new(), CancellationToken::new());
        let (_client, server) = duplex(4096);
        let started = Instant::now();
        let ended = self_test(TokioIo::new(server), &stop, &cut).await;
        assert!(ended.is_some());
        assert_eq!(started.elapsed(), HANDSHAKE);

        let (mut client, server) = duplex(4096);
        let serving = tokio::spawn(async move {
            let (stop, cut) = (CancellationToken::new(), CancellationToken::new());
            self_test(TokioIo::new(server), &stop, &cut).await
        });
        client
            .write_all(b"POST /p HTTP/1.1\r\nhost: www.example.org\r\ncontent-length: 2\r\n\r\n{}")
            .await
            .unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
        assert!(
            answer.ends_with(r#"{"tug":"mitm-proxy-ok","host":"www.example.org","path":"/p"}"#),
            "{answer}"
        );
        assert!(serving.await.unwrap().is_some());
    }
}
