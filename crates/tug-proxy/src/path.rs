//! End-to-end request pipeline for base-URL and MITM-intercepted traffic.
//!
//! [`serve`] is the single entry point after outer connection auth, browser
//! guards, and launch-prefix extraction:
//!
//! 1. Assigns or preserves the correlation request ID.
//! 2. Classifies the path and enforces upgrade rules, telemetry blocking, and
//!    graceful drain gating.
//! 3. Buffers and inspects pooled request bodies, enforces weekly client spend
//!    caps and `compact_before_switch`, and opens a core [`Flight`].
//! 4. Drives the `Flight` attempt loop (sending upstream, inspecting response
//!    headers/error bodies/stream heads, and retrying when directed) and starts
//!    pull-driven streaming relay on the chosen reply.

pub(crate) mod body;
mod capture;
mod codex_ws;
pub(crate) mod head;
pub(crate) mod relay;
mod unpooled;
mod upgrade;

use bytes::Bytes;
use http::header::{HOST, HeaderName, UPGRADE};
use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Request, Response, StatusCode, Version};
use hyper::body::Incoming;
use tug_core::net::{Chunks, Lane, Outgoing, Unsent};
use tug_core::{
    AccountId, After, Core, End, EventLogging, Flight, Head, LaunchId, Lease, Provider, Reply,
    RequestAttribution, Step, Text, extract_usage_dimensions,
};
use tug_providers::{
    OutgoingBody, PathClass, ProxyRefusal, ReplyTo, RequestFacts, render, strip_extra_headers,
};

use self::body::BodyError;
use self::capture::Capture;
use self::head::KeptRefusal;
use crate::connect::Host;
use crate::error::Cut;
use crate::proxy::Shared;
use crate::reply::{self, Body, Correlation};
use crate::request_log::{RequestLogFile, RequestLogger};

/// Body size threshold above which body inspection offloads to Tokio's blocking
/// pool. A 1 MiB body scans in ~0.2 ms inline, whereas multi-megabyte bodies
/// offload so large requests never stall async worker threads.
const OFFLOAD_BODY_THRESHOLD: usize = 2 * 1024 * 1024;

/// Serves one request on the path: its reply, or [`Cut`] to end it with no
/// reply. Every reply carries the request's ID. A request that is classified
/// gets its capture line at `debug` once the reply's head is in, or when it
/// ends with no reply.
pub(crate) async fn serve(
    shared: &Shared,
    launch: Option<LaunchId>,
    tunnel_provider: Option<Provider>,
    client_key: Option<String>,
    request: Request<Incoming>,
) -> Result<Response<Body>, Cut> {
    let correlation = Correlation::of(request.headers());
    let request_id = correlation.as_text();
    let mut capture = Capture::none();
    let mut response = route(
        shared,
        launch,
        tunnel_provider,
        client_key,
        request_id,
        request,
        &mut capture,
    )
    .await?;
    correlation.stamp(response.headers_mut());
    capture.answered(&response);
    Ok(response)
}

/// Routes a request through path classification, upgrade handling, telemetry
/// blocking, the drain gate, and either the pooled or client-credential path.
async fn route(
    shared: &Shared,
    launch: Option<LaunchId>,
    tunnel_provider: Option<Provider>,
    client_key: Option<String>,
    request_id: Option<Text>,
    request: Request<Incoming>,
    capture: &mut Capture,
) -> Result<Response<Body>, Cut> {
    // Extended `CONNECT` inside an intercepted HTTP/2 tunnel carries an
    // authority-form URI (no leading `/`), so refuse it before `classify_path`.
    if request.method() == Method::CONNECT {
        return Ok(refuse_connect(shared, request).await);
    }
    let target = request
        .uri()
        .path_and_query()
        .map_or("", PathAndQuery::as_str);
    let provider = tunnel_provider.unwrap_or_else(|| tug_providers::provider_for_path(target));
    let prov = tug_providers::provider(provider);
    let class = match prov.classify_path(request.method(), target) {
        Ok(class) => class,
        Err(error) => {
            let refusal = reply::own(ProxyRefusal::from(error).reply());
            return Ok(body::drain_and_reply(request, shared.max_body_bytes, refusal).await);
        }
    };
    if request.headers().contains_key(UPGRADE) {
        return Ok(route_upgrade(
            shared,
            provider,
            launch,
            tunnel_provider.is_some(),
            class,
            client_key,
            request_id,
            request,
            capture,
        )
        .await);
    }
    *capture = Capture::of(&request, class);
    if class == PathClass::Telemetry && shared.core.event_logging() == EventLogging::Block {
        let blocked = reply::telemetry_blocked();
        return Ok(body::drain_and_reply(request, shared.max_body_bytes, blocked).await);
    }
    // Drain gate: after dot-segment 400, upgrades, and blocked telemetry,
    // before pooled / client-credential / refresh paths.
    let Some(drain_guard) = shared.core.drain_state().try_enter() else {
        let http1 = request.version() != Version::HTTP_2;
        let refusal = reply::own(ProxyRefusal::Draining { http1 }.reply());
        return Ok(body::drain_and_reply(request, shared.max_body_bytes, refusal).await);
    };
    let ring = shared.core.auth_ring();
    let dimensions = extract_usage_dimensions(ring.dimensions(), request.headers());
    let strip_headers = ring.dimension_headers().to_vec();
    let mut response = match class {
        PathClass::Telemetry | PathClass::Completion | PathClass::Pooled => {
            pooled(
                shared,
                provider,
                launch,
                client_key,
                dimensions,
                strip_headers,
                request_id,
                class,
                request,
                capture,
            )
            .await?
        }
        PathClass::ClientCredential => {
            unpooled::relay(shared, provider, &strip_headers, request).await
        }
        PathClass::ClientTokenRefresh => unpooled::refresh(shared, request, capture).await?,
    };
    response.body_mut().attach_drain(drain_guard);
    Ok(response)
}

async fn refuse_connect(shared: &Shared, request: Request<Incoming>) -> Response<Body> {
    tracing::info!(
        "CONNECT inside an intercepted tunnel is not supported; set proxy.http1_only = true for WebSocket upgrades"
    );
    let refusal = reply::own(ProxyRefusal::Upgrade.reply());
    body::drain_and_reply(request, shared.max_body_bytes, refusal).await
}

/// Validates an HTTP/1.1 upgrade request: relays client-credential upgrades,
/// serves pooled Codex WebSocket upgrades through [`codex_ws`], refuses
/// unsupported upgrades with 501, and refuses misdirected tunnel hosts with 421.
#[allow(clippy::too_many_arguments)]
async fn route_upgrade(
    shared: &Shared,
    provider: Provider,
    launch: Option<LaunchId>,
    in_tunnel: bool,
    class: PathClass,
    client_key: Option<String>,
    request_id: Option<Text>,
    request: Request<Incoming>,
    capture: &mut Capture,
) -> Response<Body> {
    if in_tunnel && misdirected_tunnel_host(shared, request.headers()) {
        return body::drain_and_reply(
            request,
            shared.max_body_bytes,
            reply::closed(StatusCode::MISDIRECTED_REQUEST),
        )
        .await;
    }
    let target = request
        .uri()
        .path_and_query()
        .map_or("", PathAndQuery::as_str);
    let rejects = tug_providers::provider(provider).rejects_upgrade(target);
    if !rejects && request.version() == Version::HTTP_11 {
        if class == PathClass::ClientCredential {
            *capture = Capture::of(&request, class);
            return upgrade::relay(shared, provider, client_key.as_deref(), request).await;
        }
        if tug_providers::is_pooled_websocket(provider, class)
            && is_websocket_upgrade(request.headers())
        {
            *capture = Capture::of(&request, class);
            return codex_ws::serve(shared, provider, launch, client_key, request_id, request)
                .await;
        }
    }
    let refusal = reply::own(ProxyRefusal::Upgrade.reply());
    body::drain_and_reply(request, shared.max_body_bytes, refusal).await
}

/// True when `Upgrade` requests RFC 6455 WebSocket (case-insensitive token).
fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers.get_all(UPGRADE).iter().any(|value| {
        value.to_str().is_ok_and(|raw| {
            raw.split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
        })
    })
}

/// True when an upgrade inside an intercepted tunnel carries a `Host` header
/// naming a host that is not currently intercepted. Supports both domain names
/// and IP literals (such as a custom `proxy.upstream` bound to an IP address).
fn misdirected_tunnel_host(shared: &Shared, headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(HOST).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(target) = crate::connect::Target::parse(raw.trim()) else {
        return true;
    };
    match target.host() {
        Host::Name(name) => {
            let allowed = tug_providers::intercept_hosts(
                shared.core.has_codex_accounts(),
                shared.core.terminal_only(),
            );
            let matches_global =
                shared.core.global_anthropic_upstream_host() == Some(name.as_ref());
            !matches_global && !allowed.contains(&name.as_ref())
        }
        Host::Address(ip) => {
            let ip_text = ip.to_string();
            shared.core.global_anthropic_upstream_host() != Some(ip_text.as_str())
        }
    }
}

/// A pooled request once its body is in: what goes up for every account it
/// is sent to. Its `Debug` shows the path, the headers' names and the body's
/// length: a header's value can be a credential, and the query and the body
/// can hold anything the client sent.
struct Prepared {
    provider: Provider,
    method: Method,
    target: PathAndQuery,
    headers: HeaderMap,
    body: OutgoingBody,
    /// The body asked for a stream.
    streams: bool,
    /// Custom usage-dimension header names to strip before forwarding upstream.
    strip_headers: Vec<HeaderName>,
    /// Correlation request ID, for opt-in request logging.
    request_id: Option<Text>,
    /// Named client key, for opt-in request logging.
    client_key: Option<String>,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("provider", &self.provider)
            .field("method", &self.method)
            .field("path", &self.target.path())
            .field("headers", &reply::HeaderNames(&self.headers))
            .field("body", &self.body)
            .field("streams", &self.streams)
            .finish()
    }
}

/// Buffers and inspects a pooled request, applies spend caps and
/// `compact_before_switch`, opens a [`Flight`], and runs the attempt loop.
#[allow(clippy::too_many_arguments)]
async fn pooled(
    shared: &Shared,
    provider: Provider,
    launch: Option<LaunchId>,
    client_key: Option<String>,
    dimensions: Vec<(String, String)>,
    strip_headers: Vec<HeaderName>,
    request_id: Option<Text>,
    class: PathClass,
    request: Request<Incoming>,
    capture: &mut Capture,
) -> Result<Response<Body>, Cut> {
    let (parts, body) = request.into_parts();
    let body = match body::read(body, &parts.headers, shared.max_body_bytes).await {
        Ok(body) => {
            capture.read(body.len());
            body
        }
        Err(BodyError::TooLarge) => {
            tracing::info!("a request body over the limit was refused with a 413");
            return Ok(reply::own(ProxyRefusal::BodyTooLarge.reply()));
        }
        Err(BodyError::Cut(cut)) => return Err(cut),
    };
    let body_len = body.len();
    let target = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    let (facts, body) = match check_body(shared, provider, &parts.headers, &target, body).await {
        Ok(checked) => checked,
        Err(refusal) => return Ok(reply::own(refusal.reply())),
    };
    let method_text = Text::new(parts.method.as_str());
    let path_text = Text::new(&tug_providers::path_shape(target.as_str()).to_string());
    // Weekly USD spending limit runs after body check and before
    // compact_before_switch and account selection.
    if let Some(client) = client_key.as_deref()
        && let Some(msg) = shared.core.check_weekly_limit(client)
    {
        shared.core.record_capped_request(
            provider,
            &facts,
            class,
            request_id,
            method_text,
            path_text,
            client.to_owned(),
        );
        let refusal = Text::new(&msg).map_or(ProxyRefusal::Internal, ProxyRefusal::WeeklyLimit);
        return Ok(reply::own(refusal.reply()));
    }
    let prepared = Prepared {
        provider,
        method: parts.method,
        target,
        headers: parts.headers,
        body,
        streams: facts.streams(),
        strip_headers,
        request_id: request_id.clone(),
        client_key: client_key.clone(),
    };
    let mut flight = shared.core.open_request(
        provider,
        &facts,
        class,
        launch,
        request_id,
        method_text,
        path_text,
    );
    // `compact_before_switch`: answer locally with a synthetic 400 "prompt is
    // too long" before touching the upstream when the cached Anthropic
    // subscription is within margin of its switch threshold.
    if class == PathClass::Completion
        && provider == Provider::Anthropic
        && prepared.method == Method::POST
        && tug_providers::is_messages_path(prepared.target.as_str())
        && flight.check_compact_before_switch(body_len)
    {
        return Ok(end_as_refused(
            &mut flight,
            reply::own(tug_providers::prompt_too_long_reply(body_len)),
        ));
    }
    flight.record_attribution(RequestAttribution {
        client_key,
        dimensions,
    });
    attempts(&shared.core, shared.logger.as_deref(), flight, &prepared).await
}

async fn check_body(
    shared: &Shared,
    provider: Provider,
    headers: &HeaderMap,
    target: &PathAndQuery,
    body: Bytes,
) -> Result<(RequestFacts, OutgoingBody), ProxyRefusal> {
    if body.len() <= OFFLOAD_BODY_THRESHOLD {
        return inspect_and_prepare_body(provider, headers, target, body)
            .map_err(ProxyRefusal::from);
    }
    let Ok(permit) = std::sync::Arc::clone(&shared.check_slots)
        .acquire_owned()
        .await
    else {
        return Err(ProxyRefusal::Internal);
    };
    let (headers, at) = (headers.clone(), target.clone());
    let work = move || {
        let _permit = permit;
        inspect_and_prepare_body(provider, &headers, &at, body)
    };
    match tokio::task::spawn_blocking(work).await {
        Ok(checked) => checked.map_err(ProxyRefusal::from),
        Err(_) => Err(ProxyRefusal::Internal),
    }
}

fn inspect_and_prepare_body(
    provider: Provider,
    headers: &HeaderMap,
    target: &PathAndQuery,
    body: Bytes,
) -> Result<(RequestFacts, OutgoingBody), tug_providers::Error> {
    let prov = tug_providers::provider(provider);
    let facts = prov.read_request(headers, &body)?;
    Ok((facts, prov.outgoing_body(target.as_str(), headers, body)))
}

#[derive(Default)]
struct KeptRefusals {
    credits: Option<KeptRefusal>,
    unsupported: Option<KeptRefusal>,
}

/// Drives the [`Flight`] attempt loop until the pool produces a local answer,
/// commits a reply to relay, or cuts the request. Dropping this future at any
/// await reports a client disconnect via the flight's drop guard.
async fn attempts(
    core: &Core,
    logger: Option<&RequestLogger>,
    mut flight: Flight,
    request: &Prepared,
) -> Result<Response<Body>, Cut> {
    let mut kept = KeptRefusals::default();
    let mut attempt = 0_u32;
    loop {
        let lease = match flight.next().await {
            Step::Send(lease) => lease,
            Step::Answer(reply) => return Ok(answer(&mut flight, &reply, kept)),
            Step::HeldFull { retry_after } => {
                return Ok(refuse_with(
                    &mut flight,
                    ProxyRefusal::HeldFull { retry_after },
                ));
            }
        };
        attempt = attempt.saturating_add(1);
        let account = lease.account();
        // Custom upstreams that keep no Anthropic message-thread state refuse
        // thread continues with 400 + x-should-retry: false before touching the
        // wire.
        if let Some(refusal) = maybe_refuse_thread_continue(core, &mut flight, request, &lease) {
            flight.unsent(lease);
            return Ok(refusal);
        }
        if let Some(requested) = flight.model().map(|m| m.id().as_str()) {
            let sent = tug_providers::mapped_model(requested, lease.rewrite_config().model_map);
            flight.note_sent_model(sent.to_owned());
        }
        let mut transport_err: Option<String> = None;
        let (head, pending) = match send(core, request, &lease).await {
            Ok(incoming) => {
                observe_direct_api_identity(&flight, &lease, &incoming.headers);
                let to = ReplyTo::new(&request.method, &request.headers, lease.renewable());
                head::read(&flight, request.streams, to, core.wire_policy(), incoming).await
            }
            // Local admission-gate saturation is not the account's fault: release the lease immediately.
            Err(Unsent::QueueFull) => {
                tracing::warn!(%account, "the upstream queue is full; 503 to the client, no account moves");
                flight.unsent(lease);
                return Ok(refuse_with(&mut flight, ProxyRefusal::QueueFull));
            }
            Err(Unsent::Failed(cause)) => {
                tracing::warn!(%account, %cause, "the upstream call failed before its head");
                transport_err = Some(cause.to_string());
                let other_host =
                    cause.is_host_transient() && flight.has_other_host_available(account);
                (cause.head_with(other_host), None)
            }
        };
        remember_kept(&mut kept, &head, pending.as_ref());
        // Dropping `pending` drops any unread upstream body, closing its connection.
        match flight.head(lease, head) {
            After::Again => continue,
            After::Relay => {
                return Ok(match pending {
                    Some(mut pending) => {
                        if pending.status.as_u16() < 400 {
                            if let Some(windows) = flight.synthesized_quota_windows(account) {
                                pending
                                    .head
                                    .apply_synthesized_quota(&windows, core.now().as_millis());
                            }
                            if let Some(readings) = flight.pool_quota_readings(account) {
                                pending.head.apply_pool_quota(&readings);
                            }
                        }
                        let log_file = logger.map(|lg| {
                            let mut f = open_request_log(lg, account, attempt, request);
                            f.write_response_head(
                                pending.status.as_u16(),
                                pending.head.headers(),
                                pending.head.is_stream(),
                            );
                            f
                        });
                        relay::start(flight, pending, &request.method, log_file)
                    }
                    None => refuse_with(&mut flight, ProxyRefusal::Internal),
                });
            }
            After::Answer(reply) => {
                if let (Some(lg), Some(err)) = (logger, transport_err.as_deref()) {
                    open_request_log(lg, account, attempt, request).write_error(err);
                }
                return Ok(answer(&mut flight, &reply, kept));
            }
            After::OnClientCredential => {
                return Ok(unpooled::on_client_credential(core, flight, request).await);
            }
            After::Cut | After::Done => {
                if let (Some(lg), Some(err)) = (logger, transport_err.as_deref()) {
                    open_request_log(lg, account, attempt, request).write_error(err);
                }
                flight.end(End::UpstreamDropped { usage: None });
                return Err(Cut::Transient);
            }
        }
    }
}

fn open_request_log(
    logger: &RequestLogger,
    account: AccountId,
    attempt: u32,
    request: &Prepared,
) -> RequestLogFile {
    let mut file = logger.open();
    file.write_request(
        account,
        attempt,
        request.request_id.as_ref().map(Text::as_str),
        request.client_key.as_deref(),
        request.method.as_str(),
        request.target.as_str(),
        &request.headers,
        request.body.as_bytes(),
    );
    file
}

fn observe_direct_api_identity(flight: &Flight, lease: &Lease, headers: &HeaderMap) {
    if lease.is_direct_api_key()
        && let Some((org, workspace)) = tug_providers::read_response_identity(headers)
    {
        flight.observe_api_identity(lease.account(), org, workspace);
    }
}

fn remember_kept(kept: &mut KeptRefusals, head: &Head, pending: Option<&head::PendingReply>) {
    if matches!(head, Head::CreditsRequired { .. }) {
        kept.credits = pending.map(head::PendingReply::kept);
    } else if matches!(head, Head::ModelUnsupported { .. }) {
        kept.unsupported = pending.map(head::PendingReply::kept);
    }
}

/// Prepares `request` for `lease`, applies any per-account `model_map` or
/// `strip_request_fields` rewrites, and sends it to the account's target origin.
async fn send(
    core: &Core,
    request: &Prepared,
    lease: &Lease,
) -> Result<tug_core::net::Incoming, Unsent> {
    let prov = tug_providers::provider(request.provider);
    let mut upstream = prov.prepare(
        &request.method,
        &request.headers,
        &request.body,
        lease.token(),
        lease.auth_kind(),
        lease.wire_account_id(),
        core.wire_policy(),
    );
    let content_type = request
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    upstream.apply_rewrite(
        request.provider,
        request.target.as_str(),
        content_type,
        &lease.rewrite_config(),
    );
    let (mut headers, body) = upstream.into_parts();
    strip_extra_headers(&mut headers, &request.strip_headers, false);
    let target = tug_core::join_base_path(lease.base_path(), &request.target);
    let outgoing = Outgoing {
        method: request.method.clone(),
        target,
        headers,
        body: Chunks::from(body),
    };
    core.net()
        .send_for_target(
            request.provider,
            lease.custom_origin(),
            Lane::Account(lease.account()),
            outgoing,
            lease.use_sx(),
            Some(core.headers_timeout_for(request.provider)),
            Some(core.body_timeout_for(request.provider, request.streams)),
        )
        .await
}

fn maybe_refuse_thread_continue(
    core: &Core,
    flight: &mut Flight,
    request: &Prepared,
    lease: &Lease,
) -> Option<Response<Body>> {
    let effective = lease.effective_upstream()?;
    let refuses = tug_providers::refuses_thread_continue(
        request.provider,
        request.body.as_bytes(),
        request.target.as_str(),
        effective,
        lease.has_account_upstream(),
        lease.account_message_threads(),
        lease.fleet_message_threads(),
    );
    if !refuses {
        return None;
    }
    let account = lease.account();
    if core.note_thread_refusal_logged(account) {
        let scope = if lease.has_account_upstream() {
            "on the account"
        } else {
            "at the top level of the config"
        };
        tracing::warn!(
            %account,
            scope,
            "refusing message-thread continues (upstream keeps no thread state; set message_threads = true if it does)"
        );
    }
    Some(end_as_refused(
        flight,
        reply::own(tug_providers::thread_unsupported_reply()),
    ))
}

fn answer(flight: &mut Flight, reply: &Reply, kept: KeptRefusals) -> Response<Body> {
    if matches!(reply, Reply::ModelUnsupported { .. })
        && let Some(saved) = kept.unsupported
    {
        return end_as_refused(flight, saved.reply());
    }
    let response = match (render(reply), kept.credits) {
        (Some(own), _) => reply::own(own),
        (None, Some(saved)) => saved.reply(),
        (None, None) => reply::own(ProxyRefusal::Internal.reply()),
    };
    end_as_refused(flight, response)
}

fn refuse_with(flight: &mut Flight, refusal: ProxyRefusal) -> Response<Body> {
    end_as_refused(flight, reply::own(refusal.reply()))
}

fn end_as_refused(flight: &mut Flight, response: Response<Body>) -> Response<Body> {
    let error_type = response
        .body()
        .full_bytes()
        .and_then(|bytes| tug_providers::error_type(bytes));
    flight.end(End::Refused {
        status: response.status(),
        error_type,
    });
    response
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::HeaderValue;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tug_core::net::{Connector, Limits, Origin};
    use tug_providers::{StreamScanner, WirePolicy, reply_head};

    use super::*;

    /// A reply's body from a real upstream connection, whose bytes are
    /// marked: what `net::Body` holds is never in hand without one.
    async fn upstream_body() -> tug_core::net::Incoming {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let answer = b"HTTP/1.1 200 OK\r\nset-cookie: SECRET-COOKIE\r\ncontent-length: 14\r\n\r\nSECRET-UPSTREAM";
            stream.write_all(answer).await.unwrap();
        });
        let origin =
            Origin::try_from(&format!("http://{address}").parse::<http::Uri>().unwrap()).unwrap();
        let net = Connector::new(
            origin.clone(),
            Limits::default(),
            tokio_util::task::TaskTracker::new(),
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let request = Request::get("/")
            .body(tug_core::net::Chunks::default())
            .unwrap();
        net.pipe(
            Lane::Ephemeral,
            &origin,
            None,
            net.limits().pipe_timeouts(),
            request,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn nothing_the_request_path_holds_prints_a_header_value_or_a_body() {
        // The crate never prints a token, a key or message text, and a
        // `Debug` is one `{:?}` away from a log line: the request as it
        // goes up for each account, a reply not yet relayed, a kept refusal
        // and a reply's body print names and lengths alone.
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer SECRET-BEARER"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("SECRET-KEY"));
        let target = PathAndQuery::from_static("/v1/messages?key=SECRET-QUERY");
        let text = Bytes::from_static(br#"{"model":"m","messages":[{"content":"SECRET-TEXT"}]}"#);
        let prepared = Prepared {
            provider: Provider::Anthropic,
            method: Method::POST,
            body: OutgoingBody::new(target.as_str(), &headers, text.clone()),
            target,
            headers,
            streams: true,
            strip_headers: Vec::new(),
            request_id: None,
            client_key: None,
        };
        let incoming = upstream_body().await;
        let pending = head::PendingReply {
            status: incoming.status,
            head: reply_head(
                incoming.status,
                &incoming.headers,
                false,
                WirePolicy::client_credential(),
            ),
            held: vec![Bytes::from_static(b"SECRET-HELD")],
            body: incoming.body,
            failed: None,
            scanner: Some(StreamScanner::events()),
        };
        let kept = pending.kept();
        let full = reply::Body::full(Some(Bytes::from_static(b"SECRET-FULL")));
        let piped = reply::Body::pipe(upstream_body().await.body);
        let printed = [
            format!("{prepared:?} {prepared:#?}"),
            format!("{pending:?} {pending:#?}"),
            format!("{kept:?} {kept:#?}"),
            format!("{full:?} {full:#?}"),
            format!("{piped:?} {piped:#?}"),
        ];
        for printed in &printed {
            assert!(!printed.contains("SECRET"), "{printed}");
        }
        assert!(printed[0].contains("authorization"), "{}", printed[0]);
        assert!(printed[0].contains("/v1/messages"), "{}", printed[0]);
        assert!(printed[1].contains("set-cookie"), "{}", printed[1]);
        assert!(
            printed[3].contains("11"),
            "the length of the body: {}",
            printed[3]
        );
    }
}
