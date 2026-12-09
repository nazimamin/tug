//! Pooled Codex Responses API WebSocket switchboard.
//!
//! Accepts HTTP/1.1 WebSocket upgrades on the pooled Codex completion endpoint,
//! dials an initial pooled upstream WebSocket during the `101` handshake so
//! handshake-only metadata headers reach the client intact, and then routes
//! each `response.create` turn through a [`Flight`]:
//!
//! - Same-account turns reuse the warm upstream WebSocket directly (including
//!   connection prewarms and mid-turn `response.interrupt` forwarding).
//! - Live in-band rate-limit and metadata events merge incrementally into the
//!   pool's quota view via [`Core::note_codex_readings`].
//! - Full turns (`previous_response_id: None`) fail over transparently to
//!   another pooled account on pre-commit errors or disconnects without the
//!   client observing an error.
//! - Incremental turns whose `previous_response_id` is not owned by the newly
//!   selected account (or whose owning upstream failed) emit a retryable
//!   `previous_response_not_found` error frame (`retry-after: 0`) and close
//!   cleanly so the client reconnects over WebSocket and resends a full turn.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Instant;

use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderName, HeaderValue};
use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{Role as WsRole, WebSocketConfig};
use tokio_util::sync::CancellationToken;
use tug_core::net::{Chunks, Lane, UpgradeOutcome, UpstreamUpgrade};
use tug_core::{
    AccountId, After, Core, End, Flight, Head, LaunchId, Lease, Provider, Readings, Reply,
    RequestAttribution, SessionId, Step, Text, extract_usage_dimensions,
};
use tug_providers::{
    Cause, CodexWsClientFrame, CodexWsErrorCode, CodexWsServerEvent, HEAD_WAIT, PathClass,
    ProxyRefusal, ReplyTo, RequestFacts, SEC_WEBSOCKET_ACCEPT_HEADER, SEC_WEBSOCKET_KEY_HEADER,
    StreamFailure, Usage, codex_ws_error_frame, codex_ws_previous_response_not_found_frame,
    codex_ws_refusal_frame, codex_ws_template_headers, inspect_codex_ws_server_frame,
    prepare_codex_ws_reply_headers, prepare_codex_ws_upgrade, read_codex_quota,
    read_codex_ws_client_frame, read_codex_ws_handshake_facts, strip_codex_ws_turn_state,
};

use super::head::{self, PendingReply};
use super::{KeptRefusals, answer, refuse_with, remember_kept};
use crate::proxy::{Shared, WsHandoffs};
use crate::reply::{self, Body};

/// Maximum number of response IDs remembered per upstream socket for warm
/// incremental turn reuse.
const MAX_OWNED_RESPONSE_IDS: usize = 64;

/// Maximum buffered uncommitted lifecycle bytes held during pre-commit peek
/// before flushing and committing the turn.
const MAX_PENDING_BYTES: usize = 256 * 1024;

/// Fallback per-frame and per-message size limit when `proxy.max_body_bytes`
/// is configured as unlimited (64 MiB).
const DEFAULT_WS_MAX_BYTES: usize = 64 * 1024 * 1024;

type WsStream = WebSocketStream<TokioIo<Upgraded>>;
type WsNext = Option<Result<Message, tokio_tungstenite::tungstenite::Error>>;

/// Serves a pooled Codex WebSocket upgrade request.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve(
    shared: &Shared,
    provider: Provider,
    launch: Option<LaunchId>,
    client_key: Option<String>,
    request_id: Option<Text>,
    mut request: Request<Incoming>,
) -> Response<Body> {
    let Some(client_accept) = client_accept_key(request.headers()) else {
        return super::body::drain_and_reply(
            request,
            shared.max_body_bytes,
            reply::closed(StatusCode::BAD_REQUEST),
        )
        .await;
    };
    let Some(drain_guard) = shared.core.drain_state().try_enter() else {
        let refusal = reply::own(ProxyRefusal::Draining { http1: true }.reply());
        return super::body::drain_and_reply(request, shared.max_body_bytes, refusal).await;
    };
    let client_upgrade = hyper::upgrade::on(&mut request);
    let (parts, body) = request.into_parts();
    let ring = shared.core.auth_ring();
    let dimensions = extract_usage_dimensions(ring.dimensions(), &parts.headers);
    let strip_headers = ring.dimension_headers().to_vec();
    let template_headers = codex_ws_template_headers(&parts.headers, &strip_headers);
    let target = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    let handshake_facts = read_codex_ws_handshake_facts(&parts.headers);
    let handshake_session = handshake_facts.session().cloned();
    let handoff_account = shared.ws_handoffs.take(handshake_session.as_ref());
    let method_text = Text::new(parts.method.as_str());
    let path_text = Text::new(&tug_providers::path_shape(target.as_str()).to_string());
    let mut flight = shared.core.open_request(
        provider,
        &handshake_facts,
        PathClass::Pooled,
        launch,
        request_id.clone(),
        method_text,
        path_text,
    );
    if let Some(target_account) = handoff_account {
        flight.direct_detour(target_account);
    }
    flight.record_attribution(RequestAttribution {
        client_key: client_key.clone(),
        dimensions: dimensions.clone(),
    });
    let ctx = SessionContext {
        core: shared.core.clone(),
        target,
        template_headers,
        handshake_session,
        launch,
        client_key,
        dimensions,
        request_id,
        max_body_bytes: shared.max_body_bytes,
        ws_handoffs: Arc::clone(&shared.ws_handoffs),
        pending_handoff: handoff_account,
        stop: shared.stop.clone(),
        cut: shared.cut.clone(),
    };
    match handshake_attempts(shared, flight, ctx, client_upgrade, &client_accept).await {
        HandshakeOutcome::Switched(response) => response,
        HandshakeOutcome::Reply(mut response) => {
            response.body_mut().attach_drain(drain_guard);
            drain_or_close(body, &parts.headers, shared.max_body_bytes, response).await
        }
    }
}

enum HandshakeOutcome {
    Switched(Response<Body>),
    Reply(Response<Body>),
}

enum DialResult {
    Switched {
        headers: HeaderMap,
        upstream: UpstreamUpgrade,
    },
    Rejected {
        head: Box<Head>,
        pending: Option<Box<PendingReply>>,
    },
    Failed(Box<Head>),
}

async fn handshake_attempts(
    shared: &Shared,
    mut flight: Flight,
    ctx: SessionContext,
    client_upgrade: OnUpgrade,
    client_accept: &str,
) -> HandshakeOutcome {
    let mut kept = KeptRefusals::default();
    loop {
        let lease = match flight.next().await {
            Step::Send(lease) => lease,
            Step::Answer(reply) => {
                return HandshakeOutcome::Reply(answer(&mut flight, &reply, kept));
            }
            Step::HeldFull { retry_after } => {
                return HandshakeOutcome::Reply(refuse_with(
                    &mut flight,
                    ProxyRefusal::HeldFull { retry_after },
                ));
            }
        };
        let account = lease.account();
        let dialed = dial_upstream_ws(
            &shared.core,
            &ctx.target,
            &ctx.template_headers,
            &lease,
            &flight,
        )
        .await;
        match dialed {
            DialResult::Switched { headers, upstream } => {
                let readings = read_codex_quota(&headers);
                let head = Head::Answered {
                    status: StatusCode::SWITCHING_PROTOCOLS.as_u16(),
                    readings,
                };
                if let Some(done) = settle_handshake_switch(
                    shared,
                    &mut flight,
                    lease,
                    head,
                    account,
                    headers,
                    upstream,
                    &mut kept,
                ) {
                    return match done {
                        SwitchDecision::Switched(headers, upstream) => {
                            HandshakeOutcome::Switched(finish_handshake(
                                shared,
                                ctx,
                                account,
                                headers,
                                upstream,
                                client_upgrade,
                                client_accept,
                            ))
                        }
                        SwitchDecision::Reply(reply) => HandshakeOutcome::Reply(*reply),
                    };
                }
            }
            DialResult::Rejected { head, pending } => {
                remember_kept(&mut kept, &head, pending.as_deref());
                match flight.head(lease, *head) {
                    After::Again => continue,
                    After::Relay => {
                        return HandshakeOutcome::Reply(match pending {
                            Some(pending) => {
                                super::relay::start(flight, *pending, &Method::GET, None)
                            }
                            None => refuse_with(&mut flight, ProxyRefusal::Internal),
                        });
                    }
                    After::Answer(reply) => {
                        return HandshakeOutcome::Reply(answer(&mut flight, &reply, kept));
                    }
                    After::OnClientCredential | After::Cut | After::Done => {
                        return HandshakeOutcome::Reply(refuse_with(
                            &mut flight,
                            ProxyRefusal::Unreachable,
                        ));
                    }
                }
            }
            DialResult::Failed(head) => match flight.head(lease, *head) {
                After::Again => continue,
                After::Answer(reply) => {
                    return HandshakeOutcome::Reply(answer(&mut flight, &reply, kept));
                }
                After::Relay | After::OnClientCredential | After::Cut | After::Done => {
                    return HandshakeOutcome::Reply(refuse_with(
                        &mut flight,
                        ProxyRefusal::Unreachable,
                    ));
                }
            },
        }
    }
}

enum SwitchDecision {
    Switched(HeaderMap, UpstreamUpgrade),
    Reply(Box<Response<Body>>),
}

#[allow(clippy::too_many_arguments)]
fn settle_handshake_switch(
    _shared: &Shared,
    flight: &mut Flight,
    lease: Lease,
    head: Head,
    _account: AccountId,
    headers: HeaderMap,
    upstream: UpstreamUpgrade,
    kept: &mut KeptRefusals,
) -> Option<SwitchDecision> {
    match flight.head(lease, head) {
        After::Again => None,
        After::Relay => {
            // Keep `101` WebSocket upgrades out of `usage_ledger` so `tug usage`
            // counts real model turns rather than transport handshakes.
            flight.end_handoff();
            Some(SwitchDecision::Switched(headers, upstream))
        }
        After::Answer(reply) => {
            let taken = std::mem::take(kept);
            Some(SwitchDecision::Reply(Box::new(answer(
                flight, &reply, taken,
            ))))
        }
        After::OnClientCredential | After::Cut | After::Done => Some(SwitchDecision::Reply(
            Box::new(refuse_with(flight, ProxyRefusal::Unreachable)),
        )),
    }
}

fn finish_handshake(
    shared: &Shared,
    ctx: SessionContext,
    account: AccountId,
    headers: HeaderMap,
    upstream: UpstreamUpgrade,
    client_upgrade: OnUpgrade,
    client_accept: &str,
) -> Response<Body> {
    if let Some(client) = ctx.client_key.as_deref() {
        shared.core.record_client_connection(client);
    }
    let strip_overage = shared.core.wire_policy().strip_overage_headers();
    let down_headers = prepare_codex_ws_reply_headers(&headers, client_accept, strip_overage);
    spawn_session(shared, ctx, account, client_upgrade, upstream);
    let mut response = Response::new(Body::full(None));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    *response.headers_mut() = down_headers;
    response
}

async fn dial_upstream_ws(
    core: &Core,
    target: &PathAndQuery,
    template_headers: &HeaderMap,
    lease: &Lease,
    flight: &Flight,
) -> DialResult {
    let ws_key = generate_key();
    let expected_accept = derive_accept_key(ws_key.as_bytes());
    let headers = prepare_codex_ws_upgrade(
        template_headers,
        lease.token(),
        lease.wire_account_id().map(|id| id.as_str()),
        &ws_key,
        core.wire_policy(),
    );
    let joined = tug_core::join_base_path(lease.base_path(), target);
    let mut req = Request::new(Chunks::default());
    *req.method_mut() = Method::GET;
    *req.uri_mut() = Uri::from(joined);
    *req.headers_mut() = headers;
    let timeout = Some(core.headers_timeout_for(Provider::Codex));
    let account = lease.account();
    match core
        .net()
        .upgrade_for_target(
            Provider::Codex,
            lease.custom_origin(),
            Lane::Account(account),
            req,
            lease.use_sx(),
            timeout,
        )
        .await
    {
        Ok(UpgradeOutcome::Switched {
            headers, upstream, ..
        }) => {
            if accept_matches(&headers, &expected_accept) {
                DialResult::Switched { headers, upstream }
            } else {
                tracing::warn!(%account, "upstream WebSocket accept key mismatch");
                DialResult::Failed(Box::new(Cause::Other.head()))
            }
        }
        Ok(UpgradeOutcome::Rejected(incoming)) => {
            let to = ReplyTo::new(&Method::GET, template_headers, lease.renewable());
            let (head, pending) = head::read(flight, false, to, core.wire_policy(), incoming).await;
            DialResult::Rejected {
                head: Box::new(head),
                pending: pending.map(Box::new),
            }
        }
        Err(cause) => {
            tracing::warn!(%account, %cause, "upstream WebSocket upgrade failed");
            let other_host = cause.is_host_transient() && flight.has_other_host_available(account);
            DialResult::Failed(Box::new(cause.head_with(other_host)))
        }
    }
}

fn client_accept_key(headers: &HeaderMap) -> Option<String> {
    let version_name = HeaderName::from_static("sec-websocket-version");
    let mut versions = headers.get_all(&version_name).iter();
    let version = versions.next()?;
    if versions.next().is_some() || version.to_str().ok()?.trim() != "13" {
        return None;
    }
    let name = HeaderName::from_static(SEC_WEBSOCKET_KEY_HEADER);
    let mut values = headers.get_all(&name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let key = first.to_str().ok()?.trim();
    if key.is_empty() {
        return None;
    }
    Some(derive_accept_key(key.as_bytes()))
}

fn accept_matches(headers: &HeaderMap, expected: &str) -> bool {
    let name = HeaderName::from_static(SEC_WEBSOCKET_ACCEPT_HEADER);
    headers
        .get(&name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|got| got.trim() == expected)
}

async fn drain_or_close(
    body: Incoming,
    headers: &HeaderMap,
    max_body_bytes: Option<NonZeroU64>,
    mut response: Response<Body>,
) -> Response<Body> {
    if !super::body::drain(body, headers, max_body_bytes).await {
        response
            .headers_mut()
            .insert(http::header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

fn ws_config(max_body_bytes: Option<NonZeroU64>) -> WebSocketConfig {
    let limit = max_body_bytes
        .and_then(|n| usize::try_from(n.get()).ok())
        .unwrap_or(DEFAULT_WS_MAX_BYTES);
    WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit))
}

fn spawn_session(
    shared: &Shared,
    ctx: SessionContext,
    initial_account: AccountId,
    client_upgrade: OnUpgrade,
    upstream_upgrade: UpstreamUpgrade,
) {
    let started_at = Instant::now();
    shared.tasks.spawn(async move {
        let cfg = ws_config(ctx.max_body_bytes);
        let client_fut = async { client_upgrade.await.ok() };
        let upstream_fut = async { upstream_upgrade.ready().await.ok() };
        let (client_io, upstream_io) = tokio::join!(client_fut, upstream_fut);
        let (Some(client_io), Some(upstream_io)) = (client_io, upstream_io) else {
            tracing::debug!(
                elapsed_ms = started_at.elapsed().as_millis(),
                "pooled Codex WebSocket upgrade ended before sockets were ready"
            );
            return;
        };
        let client =
            WebSocketStream::from_raw_socket(TokioIo::new(client_io), WsRole::Server, Some(cfg))
                .await;
        let up_stream =
            WebSocketStream::from_raw_socket(TokioIo::new(upstream_io), WsRole::Client, Some(cfg))
                .await;
        let session = CodexWsSession {
            ctx,
            client,
            upstream: Some(UpstreamWs::new(initial_account, up_stream)),
        };
        session.run().await;
        tracing::info!(
            elapsed_ms = started_at.elapsed().as_millis(),
            "pooled Codex WebSocket session closed"
        );
    });
}

struct SessionContext {
    core: Core,
    target: PathAndQuery,
    template_headers: HeaderMap,
    handshake_session: Option<SessionId>,
    launch: Option<LaunchId>,
    client_key: Option<String>,
    dimensions: Vec<(String, String)>,
    request_id: Option<Text>,
    max_body_bytes: Option<NonZeroU64>,
    ws_handoffs: Arc<WsHandoffs>,
    pending_handoff: Option<AccountId>,
    stop: CancellationToken,
    cut: CancellationToken,
}

impl fmt::Debug for SessionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionContext")
            .field("path", &self.target.path())
            .field("headers", &reply::HeaderNames(&self.template_headers))
            .finish_non_exhaustive()
    }
}

struct UpstreamWs {
    account: AccountId,
    stream: WsStream,
    owned_response_ids: VecDeque<String>,
}

impl fmt::Debug for UpstreamWs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamWs")
            .field("account", &self.account)
            .field("owned_response_ids", &self.owned_response_ids.len())
            .finish_non_exhaustive()
    }
}

impl UpstreamWs {
    fn new(account: AccountId, stream: WsStream) -> UpstreamWs {
        UpstreamWs {
            account,
            stream,
            owned_response_ids: VecDeque::new(),
        }
    }

    fn owns_response_id(&self, id: &str) -> bool {
        self.owned_response_ids.iter().any(|stored| stored == id)
    }

    fn record_response_id(&mut self, id: String) {
        if self.owns_response_id(&id) {
            return;
        }
        if self.owned_response_ids.len() >= MAX_OWNED_RESPONSE_IDS {
            self.owned_response_ids.pop_front();
        }
        self.owned_response_ids.push_back(id);
    }

    fn remove_response_id(&mut self, id: &str) {
        self.owned_response_ids.retain(|stored| stored != id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionFlow {
    Continue,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnAttempt {
    Retry,
    Done(SessionFlow),
}

enum EnsureUpstream {
    Ready { switched: bool },
    NeedReset,
    ClientLeft,
    DialFailed(Box<Head>),
}

enum IdleEvent {
    Cut,
    Stop,
    Client(WsNext),
    Upstream(WsNext),
}

async fn race_idle_sockets(
    client: &mut WsStream,
    upstream: Option<&mut WsStream>,
    stop: &CancellationToken,
    cut: &CancellationToken,
) -> IdleEvent {
    let up_next = async {
        match upstream {
            Some(up) => up.next().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cut.cancelled() => IdleEvent::Cut,
        () = stop.cancelled() => IdleEvent::Stop,
        msg = client.next() => IdleEvent::Client(msg),
        msg = up_next => IdleEvent::Upstream(msg),
    }
}

enum WaitOutcome<T> {
    Ready(T),
    Aborted,
}

async fn await_or_client_close<F, T>(
    fut: F,
    client: &mut WsStream,
    cut: &CancellationToken,
) -> WaitOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            () = cut.cancelled() => return WaitOutcome::Aborted,
            out = &mut fut => return WaitOutcome::Ready(out),
            msg = client.next() => match msg {
                Some(Ok(Message::Ping(p))) => {
                    if client.send(Message::Pong(p)).await.is_err() {
                        return WaitOutcome::Aborted;
                    }
                }
                Some(Ok(Message::Pong(_) | Message::Frame(_) | Message::Text(_) | Message::Binary(_))) => {}
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return WaitOutcome::Aborted,
            },
        }
    }
}

enum CommitOutcome {
    Retry,
    Committed,
    Done(SessionFlow),
}

enum TurnSocketEvent {
    Cut,
    Timeout,
    Client(WsNext),
    Upstream(WsNext),
}

async fn race_turn_sockets(
    client: &mut WsStream,
    upstream: &mut WsStream,
    cut: &CancellationToken,
    deadline: TokioInstant,
) -> TurnSocketEvent {
    tokio::select! {
        biased;
        () = cut.cancelled() => TurnSocketEvent::Cut,
        () = tokio::time::sleep_until(deadline) => TurnSocketEvent::Timeout,
        msg = client.next() => TurnSocketEvent::Client(msg),
        msg = upstream.next() => TurnSocketEvent::Upstream(msg),
    }
}

struct UncommittedTurn {
    lease: Option<Lease>,
    account: AccountId,
    deadline: TokioInstant,
    pending: Vec<Message>,
    pending_bytes: usize,
    created_id: Option<String>,
}

impl UncommittedTurn {
    fn new(lease: Lease, deadline: TokioInstant) -> UncommittedTurn {
        let account = lease.account();
        UncommittedTurn {
            lease: Some(lease),
            account,
            deadline,
            pending: Vec::new(),
            pending_bytes: 0,
            created_id: None,
        }
    }

    fn push(&mut self, msg: Message) -> bool {
        self.pending_bytes = self.pending_bytes.saturating_add(msg.len());
        self.pending.push(msg);
        self.pending_bytes >= MAX_PENDING_BYTES
    }
}

struct CodexWsSession {
    ctx: SessionContext,
    client: WsStream,
    upstream: Option<UpstreamWs>,
}

impl CodexWsSession {
    async fn run(mut self) {
        loop {
            let up = self.upstream.as_mut().map(|u| &mut u.stream);
            match race_idle_sockets(&mut self.client, up, &self.ctx.stop, &self.ctx.cut).await {
                IdleEvent::Cut => return,
                IdleEvent::Stop => {
                    self.close_gracefully(CloseCode::Away, "proxy shutting down")
                        .await;
                    return;
                }
                IdleEvent::Client(next) => {
                    if self.dispatch_idle_message(next).await == SessionFlow::Close {
                        break;
                    }
                }
                IdleEvent::Upstream(next) => {
                    if self.dispatch_idle_upstream(next).await == SessionFlow::Close {
                        break;
                    }
                }
            }
        }
        self.close_upstream().await;
    }

    async fn dispatch_idle_upstream(&mut self, next: WsNext) -> SessionFlow {
        match next {
            Some(Ok(Message::Ping(payload))) => {
                self.forward_upstream_msg(Message::Pong(payload)).await;
                SessionFlow::Continue
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => SessionFlow::Continue,
            Some(Ok(Message::Text(text))) => {
                if let Some(account) = self.upstream.as_ref().map(|u| u.account) {
                    let reply_to = ReplyTo::new(&Method::POST, &self.ctx.template_headers, false);
                    if let CodexWsServerEvent::RateLimits(r) | CodexWsServerEvent::Metadata(r) =
                        inspect_codex_ws_server_frame(text.as_str(), None, reply_to)
                    {
                        self.ctx.core.note_codex_readings(account, &r, None);
                    }
                }
                self.send_client_msg(Message::Text(text)).await
            }
            Some(Ok(Message::Binary(bin))) => self.send_client_msg(Message::Binary(bin)).await,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                self.upstream = None;
                SessionFlow::Continue
            }
        }
    }

    async fn dispatch_idle_message(&mut self, next: WsNext) -> SessionFlow {
        match next {
            Some(Ok(Message::Text(text))) => self.handle_client_text(text.as_str()).await,
            Some(Ok(Message::Ping(payload))) => {
                if self.client.send(Message::Pong(payload)).await.is_err() {
                    SessionFlow::Close
                } else {
                    SessionFlow::Continue
                }
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => SessionFlow::Continue,
            Some(Ok(Message::Binary(bin))) => {
                self.forward_upstream_msg(Message::Binary(bin)).await;
                SessionFlow::Continue
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => SessionFlow::Close,
        }
    }

    async fn forward_upstream_msg(&mut self, msg: Message) {
        if let Some(up) = self.upstream.as_mut()
            && up.stream.send(msg).await.is_err()
        {
            self.upstream = None;
        }
    }

    async fn close_gracefully(&mut self, code: CloseCode, reason: &'static str) {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        let _ = self.client.send(Message::Close(Some(frame))).await;
        self.close_upstream().await;
    }

    async fn close_upstream(&mut self) {
        if let Some(mut up) = self.upstream.take() {
            let _ = up.stream.send(Message::Close(None)).await;
        }
    }

    async fn handle_client_text(&mut self, raw: &str) -> SessionFlow {
        match read_codex_ws_client_frame(raw, &self.ctx.template_headers) {
            CodexWsClientFrame::ResponseCreate {
                facts,
                previous_response_id,
                is_warmup,
            } => {
                self.handle_turn(raw, facts, previous_response_id, is_warmup)
                    .await
            }
            CodexWsClientFrame::ResponseInterrupt { .. } | CodexWsClientFrame::Other => {
                self.forward_upstream_msg(Message::Text(raw.to_owned().into()))
                    .await;
                SessionFlow::Continue
            }
        }
    }

    async fn handle_turn(
        &mut self,
        raw: &str,
        facts: RequestFacts,
        previous_response_id: Option<String>,
        is_warmup: bool,
    ) -> SessionFlow {
        let Some(_drain_guard) = self.ctx.core.drain_state().try_enter() else {
            let frame = codex_ws_refusal_frame(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_draining",
                "Tug is draining and not accepting new turns.",
                Some(5),
            );
            let _ = self.send_client_text(frame).await;
            self.close_gracefully(CloseCode::Away, "draining").await;
            return SessionFlow::Close;
        };
        let class = if is_warmup {
            PathClass::Pooled
        } else {
            PathClass::Completion
        };
        let method_text = Text::new("WS");
        let path_text = Text::new(&tug_providers::path_shape(self.ctx.target.as_str()).to_string());
        if !is_warmup
            && let Some(flow) = self
                .check_weekly_cap(&facts, class, method_text.clone(), path_text.clone())
                .await
        {
            return flow;
        }
        let mut flight = self.ctx.core.open_request(
            Provider::Codex,
            &facts,
            class,
            self.ctx.launch,
            self.ctx.request_id.clone(),
            method_text,
            path_text,
        );
        if let Some(target_account) = if is_warmup {
            self.ctx.pending_handoff
        } else {
            self.ctx.pending_handoff.take()
        } {
            flight.direct_detour(target_account);
        }
        flight.record_attribution(RequestAttribution {
            client_key: self.ctx.client_key.clone(),
            dimensions: self.ctx.dimensions.clone(),
        });
        self.turn_attempts(&mut flight, raw, previous_response_id.as_deref())
            .await
    }

    async fn check_weekly_cap(
        &mut self,
        facts: &RequestFacts,
        class: PathClass,
        method_text: Option<Text>,
        path_text: Option<Text>,
    ) -> Option<SessionFlow> {
        let client = self.ctx.client_key.as_deref()?;
        let msg = self.ctx.core.check_weekly_limit(client)?;
        self.ctx.core.record_capped_request(
            Provider::Codex,
            facts,
            class,
            self.ctx.request_id.clone(),
            method_text,
            path_text,
            client.to_owned(),
        );
        let frame = codex_ws_refusal_frame(
            StatusCode::TOO_MANY_REQUESTS,
            "weekly_limit_exceeded",
            &msg,
            None,
        );
        Some(self.send_client_text(frame).await)
    }

    async fn turn_attempts(
        &mut self,
        flight: &mut Flight,
        raw: &str,
        prev_id: Option<&str>,
    ) -> SessionFlow {
        let mut retried_socket = false;
        loop {
            let step =
                match await_or_client_close(flight.next(), &mut self.client, &self.ctx.cut).await {
                    WaitOutcome::Ready(step) => step,
                    WaitOutcome::Aborted => {
                        flight.end(End::ClientLeft { usage: None });
                        self.upstream = None;
                        return SessionFlow::Close;
                    }
                };
            let lease = match step {
                Step::Send(lease) => lease,
                Step::Answer(reply) => return self.reply_turn_error(flight, &reply).await,
                Step::HeldFull { retry_after } => {
                    let frame = codex_ws_refusal_frame(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "held_full",
                        "Tug's wait queue is full; try again shortly.",
                        Some(u64::from(retry_after)),
                    );
                    flight.end(End::Refused {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        error_type: Text::new("held_full"),
                    });
                    return self.send_client_text(frame).await;
                }
            };
            if let Some(requested) = flight.model().map(|m| m.id().as_str()) {
                let sent = tug_providers::mapped_model(requested, lease.rewrite_config().model_map);
                flight.note_sent_model(sent.to_owned());
            }
            match self
                .execute_turn_attempt(flight, lease, raw, prev_id, &mut retried_socket)
                .await
            {
                TurnAttempt::Retry => continue,
                TurnAttempt::Done(flow) => return flow,
            }
        }
    }

    async fn execute_turn_attempt(
        &mut self,
        flight: &mut Flight,
        lease: Lease,
        raw: &str,
        prev_id: Option<&str>,
        retried_socket: &mut bool,
    ) -> TurnAttempt {
        let switched_account = match self.ensure_turn_upstream(flight, &lease, prev_id).await {
            EnsureUpstream::Ready { switched } => switched,
            EnsureUpstream::NeedReset => {
                let target_account = lease.account();
                self.ctx
                    .ws_handoffs
                    .record(self.ctx.handshake_session.clone(), target_account);
                flight.unsent(lease);
                return TurnAttempt::Done(self.emit_previous_response_not_found(flight).await);
            }
            EnsureUpstream::ClientLeft => {
                flight.unsent(lease);
                flight.end(End::ClientLeft { usage: None });
                self.upstream = None;
                return TurnAttempt::Done(SessionFlow::Close);
            }
            EnsureUpstream::DialFailed(head) => {
                return self.settle_turn_failure(flight, lease, *head).await;
            }
        };
        let payload = if switched_account {
            strip_codex_ws_turn_state(raw)
        } else {
            Cow::Borrowed(raw)
        };
        if let Some(up) = self.upstream.as_mut()
            && up
                .stream
                .send(Message::Text(payload.into_owned().into()))
                .await
                .is_err()
        {
            return self
                .recover_dropped_socket(flight, lease, prev_id, retried_socket)
                .await;
        }
        self.drive_turn(flight, lease, prev_id, retried_socket)
            .await
    }

    async fn recover_dropped_socket(
        &mut self,
        flight: &mut Flight,
        lease: Lease,
        prev_id: Option<&str>,
        retried_socket: &mut bool,
    ) -> TurnAttempt {
        self.upstream = None;
        if prev_id.is_some() {
            flight.unsent(lease);
            return TurnAttempt::Done(self.emit_previous_response_not_found(flight).await);
        }
        if !*retried_socket {
            *retried_socket = true;
            flight.unsent(lease);
            return TurnAttempt::Retry;
        }
        self.settle_turn_failure(flight, lease, Head::TransportFailed { transient: false })
            .await
    }

    async fn ensure_turn_upstream(
        &mut self,
        flight: &Flight,
        lease: &Lease,
        prev_id: Option<&str>,
    ) -> EnsureUpstream {
        let account = lease.account();
        if let Some(up) = &self.upstream
            && up.account == account
            && prev_id.is_none_or(|id| up.owns_response_id(id))
        {
            return EnsureUpstream::Ready { switched: false };
        }
        if prev_id.is_some() {
            return EnsureUpstream::NeedReset;
        }
        self.close_upstream().await;
        let dial = dial_upstream_ws(
            &self.ctx.core,
            &self.ctx.target,
            &self.ctx.template_headers,
            lease,
            flight,
        );
        let dialed = match await_or_client_close(dial, &mut self.client, &self.ctx.cut).await {
            WaitOutcome::Ready(result) => result,
            WaitOutcome::Aborted => return EnsureUpstream::ClientLeft,
        };
        match dialed {
            DialResult::Switched { headers, upstream } => {
                let readings = read_codex_quota(&headers);
                self.ctx
                    .core
                    .note_codex_readings(account, &readings, flight.model());
                match upstream.ready().await {
                    Ok(io) => {
                        let cfg = ws_config(self.ctx.max_body_bytes);
                        let stream = WebSocketStream::from_raw_socket(
                            TokioIo::new(io),
                            WsRole::Client,
                            Some(cfg),
                        )
                        .await;
                        self.upstream = Some(UpstreamWs::new(account, stream));
                        EnsureUpstream::Ready { switched: true }
                    }
                    Err(cause) => EnsureUpstream::DialFailed(Box::new(cause.head())),
                }
            }
            DialResult::Rejected { head, .. } | DialResult::Failed(head) => {
                EnsureUpstream::DialFailed(head)
            }
        }
    }

    async fn emit_previous_response_not_found(&mut self, flight: &mut Flight) -> SessionFlow {
        flight.end_handoff();
        self.close_upstream().await;
        let _ = self
            .send_client_text(codex_ws_previous_response_not_found_frame())
            .await;
        let _ = self.client.send(Message::Close(None)).await;
        SessionFlow::Close
    }

    async fn settle_turn_failure(
        &mut self,
        flight: &mut Flight,
        lease: Lease,
        head: Head,
    ) -> TurnAttempt {
        self.upstream = None;
        match flight.head(lease, head) {
            After::Again => TurnAttempt::Retry,
            After::Answer(reply) => TurnAttempt::Done(self.reply_turn_error(flight, &reply).await),
            After::Relay | After::OnClientCredential | After::Cut | After::Done => {
                TurnAttempt::Done(self.reply_turn_error(flight, &Reply::UpstreamFailed).await)
            }
        }
    }

    async fn reply_turn_error(&mut self, flight: &mut Flight, reply: &Reply) -> SessionFlow {
        let status =
            tug_providers::render(reply).map_or(StatusCode::BAD_GATEWAY, |own| own.status());
        flight.end(End::Refused {
            status,
            error_type: None,
        });
        self.send_client_text(codex_ws_error_frame(reply)).await
    }

    async fn send_client_text(&mut self, text: String) -> SessionFlow {
        if self.client.send(Message::Text(text.into())).await.is_err() {
            SessionFlow::Close
        } else {
            SessionFlow::Continue
        }
    }

    async fn send_client_msg(&mut self, msg: Message) -> SessionFlow {
        if self.client.send(msg).await.is_err() {
            SessionFlow::Close
        } else {
            SessionFlow::Continue
        }
    }

    async fn flush_pending(&mut self, pending: Vec<Message>) -> SessionFlow {
        for msg in pending {
            if self.client.send(msg).await.is_err() {
                return SessionFlow::Close;
            }
        }
        SessionFlow::Continue
    }

    fn record_created_id(&mut self, id: Option<String>) {
        if let (Some(id), Some(up)) = (id, self.upstream.as_mut()) {
            up.record_response_id(id);
        }
    }

    async fn drive_turn(
        &mut self,
        flight: &mut Flight,
        lease: Lease,
        prev_id: Option<&str>,
        retried_socket: &mut bool,
    ) -> TurnAttempt {
        let account = lease.account();
        let reply_to = ReplyTo::new(&Method::POST, &self.ctx.template_headers, lease.renewable());
        match self
            .await_commit(flight, lease, prev_id, reply_to, retried_socket)
            .await
        {
            CommitOutcome::Retry => TurnAttempt::Retry,
            CommitOutcome::Done(flow) => TurnAttempt::Done(flow),
            CommitOutcome::Committed => {
                TurnAttempt::Done(self.stream_committed(flight, account, reply_to).await)
            }
        }
    }

    async fn await_commit(
        &mut self,
        flight: &mut Flight,
        lease: Lease,
        prev_id: Option<&str>,
        reply_to: ReplyTo,
        retried_socket: &mut bool,
    ) -> CommitOutcome {
        let mut peek = UncommittedTurn::new(lease, TokioInstant::now() + HEAD_WAIT);
        loop {
            if let Some(outcome) = self
                .step_uncommitted(flight, &mut peek, prev_id, reply_to, retried_socket)
                .await
            {
                return outcome;
            }
        }
    }

    async fn step_uncommitted(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        prev_id: Option<&str>,
        reply_to: ReplyTo,
        retried_socket: &mut bool,
    ) -> Option<CommitOutcome> {
        let Some(up) = self.upstream.as_mut() else {
            return Some(
                self.drop_uncommitted_socket(flight, peek, prev_id, retried_socket)
                    .await,
            );
        };
        match race_turn_sockets(
            &mut self.client,
            &mut up.stream,
            &self.ctx.cut,
            peek.deadline,
        )
        .await
        {
            TurnSocketEvent::Cut => Some(self.abort_uncommitted(flight, peek)),
            TurnSocketEvent::Timeout => Some(self.commit_buffered(flight, peek).await),
            TurnSocketEvent::Client(msg) => self.handle_uncommitted_client(flight, peek, msg).await,
            TurnSocketEvent::Upstream(msg) => {
                self.handle_uncommitted_upstream(
                    flight,
                    peek,
                    prev_id,
                    reply_to,
                    retried_socket,
                    msg,
                )
                .await
            }
        }
    }

    fn abort_uncommitted(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
    ) -> CommitOutcome {
        if let Some(lease) = peek.lease.take() {
            flight.unsent(lease);
        }
        flight.end(End::ClientLeft { usage: None });
        self.upstream = None;
        CommitOutcome::Done(SessionFlow::Close)
    }

    async fn commit_buffered(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
    ) -> CommitOutcome {
        self.record_created_id(peek.created_id.take());
        let pending = std::mem::take(&mut peek.pending);
        if self.flush_pending(pending).await == SessionFlow::Close {
            return self.abort_uncommitted(flight, peek);
        }
        if let Some(lease) = peek.lease.take() {
            let _ = flight.head(
                lease,
                Head::Answered {
                    status: StatusCode::OK.as_u16(),
                    readings: Readings::default(),
                },
            );
        }
        CommitOutcome::Committed
    }

    async fn drop_uncommitted_socket(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        prev_id: Option<&str>,
        retried_socket: &mut bool,
    ) -> CommitOutcome {
        let Some(lease) = peek.lease.take() else {
            return CommitOutcome::Done(SessionFlow::Close);
        };
        match self
            .recover_dropped_socket(flight, lease, prev_id, retried_socket)
            .await
        {
            TurnAttempt::Retry => CommitOutcome::Retry,
            TurnAttempt::Done(flow) => CommitOutcome::Done(flow),
        }
    }

    async fn handle_uncommitted_client(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        msg: WsNext,
    ) -> Option<CommitOutcome> {
        match msg {
            Some(Ok(Message::Ping(p))) => {
                if self.client.send(Message::Pong(p)).await.is_err() {
                    return Some(self.abort_uncommitted(flight, peek));
                }
                None
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => None,
            Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                self.forward_upstream_msg(msg).await;
                Some(self.commit_buffered(flight, peek).await)
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                Some(self.abort_uncommitted(flight, peek))
            }
        }
    }

    async fn handle_uncommitted_upstream(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        prev_id: Option<&str>,
        reply_to: ReplyTo,
        retried_socket: &mut bool,
        msg: WsNext,
    ) -> Option<CommitOutcome> {
        match msg {
            Some(Ok(Message::Ping(p))) => {
                self.forward_upstream_msg(Message::Pong(p)).await;
                None
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => None,
            Some(Ok(Message::Text(text))) => {
                self.handle_uncommitted_text(
                    flight,
                    peek,
                    prev_id,
                    reply_to,
                    retried_socket,
                    Message::Text(text),
                )
                .await
            }
            Some(Ok(msg @ Message::Binary(_))) => {
                let flow = self.commit_and_send(flight, peek, msg).await;
                Some(flow)
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => Some(
                self.drop_uncommitted_socket(flight, peek, prev_id, retried_socket)
                    .await,
            ),
        }
    }

    async fn commit_and_send(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        msg: Message,
    ) -> CommitOutcome {
        let committed = self.commit_buffered(flight, peek).await;
        if !matches!(committed, CommitOutcome::Committed) {
            return committed;
        }
        if self.send_client_msg(msg).await == SessionFlow::Close {
            flight.end(End::ClientLeft { usage: None });
            self.upstream = None;
            return CommitOutcome::Done(SessionFlow::Close);
        }
        CommitOutcome::Committed
    }

    async fn buffer_or_commit(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        msg: Message,
    ) -> Option<CommitOutcome> {
        if peek.push(msg) {
            Some(self.commit_buffered(flight, peek).await)
        } else {
            None
        }
    }

    async fn handle_uncommitted_text(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        prev_id: Option<&str>,
        reply_to: ReplyTo,
        retried_socket: &mut bool,
        msg: Message,
    ) -> Option<CommitOutcome> {
        let Message::Text(ref text) = msg else {
            return None;
        };
        match inspect_codex_ws_server_frame(text.as_str(), flight.model(), reply_to) {
            CodexWsServerEvent::RateLimits(readings) | CodexWsServerEvent::Metadata(readings) => {
                self.ctx
                    .core
                    .note_codex_readings(peek.account, &readings, flight.model());
                self.buffer_or_commit(flight, peek, msg).await
            }
            CodexWsServerEvent::Created { response_id } => {
                if response_id.is_some() {
                    peek.created_id = response_id;
                }
                self.buffer_or_commit(flight, peek, msg).await
            }
            CodexWsServerEvent::Other => self.buffer_or_commit(flight, peek, msg).await,
            CodexWsServerEvent::Output => Some(self.commit_and_send(flight, peek, msg).await),
            CodexWsServerEvent::Completed { usage } => Some(
                self.finish_uncommitted_completed(flight, peek, msg, usage)
                    .await,
            ),
            CodexWsServerEvent::Failed { failure, usage } => Some(
                self.finish_uncommitted_failed(flight, peek, msg, failure, usage)
                    .await,
            ),
            CodexWsServerEvent::Error { status, head, code } => Some(
                self.finish_uncommitted_error(
                    flight,
                    peek,
                    prev_id,
                    retried_socket,
                    msg,
                    status,
                    *head,
                    code,
                )
                .await,
            ),
        }
    }

    async fn finish_uncommitted_completed(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        msg: Message,
        usage: Option<Usage>,
    ) -> CommitOutcome {
        let committed = self.commit_and_send(flight, peek, msg).await;
        if matches!(committed, CommitOutcome::Committed) {
            flight.end(End::Completed {
                status: StatusCode::OK,
                usage,
            });
            CommitOutcome::Done(SessionFlow::Continue)
        } else {
            committed
        }
    }

    async fn finish_uncommitted_failed(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        msg: Message,
        failure: StreamFailure,
        usage: Option<Usage>,
    ) -> CommitOutcome {
        let Some(lease) = peek.lease.take() else {
            return CommitOutcome::Done(SessionFlow::Close);
        };
        let head = if failure.hops() {
            Head::StreamFailed {
                readings: Readings::default(),
            }
        } else {
            Head::Answered {
                status: StatusCode::OK.as_u16(),
                readings: Readings::default(),
            }
        };
        match flight.head(lease, head) {
            After::Again => {
                self.upstream = None;
                CommitOutcome::Retry
            }
            After::Relay => {
                let pending = std::mem::take(&mut peek.pending);
                let flow = if self.flush_pending(pending).await == SessionFlow::Close {
                    SessionFlow::Close
                } else {
                    self.send_client_msg(msg).await
                };
                flight.end(End::FailedInStream { failure, usage });
                CommitOutcome::Done(flow)
            }
            After::Answer(reply) => {
                self.upstream = None;
                CommitOutcome::Done(self.reply_turn_error(flight, &reply).await)
            }
            After::OnClientCredential | After::Cut | After::Done => {
                self.upstream = None;
                CommitOutcome::Done(self.reply_turn_error(flight, &Reply::UpstreamFailed).await)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_uncommitted_error(
        &mut self,
        flight: &mut Flight,
        peek: &mut UncommittedTurn,
        prev_id: Option<&str>,
        retried_socket: &mut bool,
        msg: Message,
        status: u16,
        head: Head,
        code: Option<CodexWsErrorCode>,
    ) -> CommitOutcome {
        if code == Some(CodexWsErrorCode::ConnectionLimitReached) {
            return self
                .drop_uncommitted_socket(flight, peek, prev_id, retried_socket)
                .await;
        }
        let Some(lease) = peek.lease.take() else {
            return CommitOutcome::Done(SessionFlow::Close);
        };
        if code == Some(CodexWsErrorCode::PreviousResponseNotFound)
            && let (Some(id), Some(up)) = (prev_id, self.upstream.as_mut())
        {
            up.remove_response_id(id);
        }
        match flight.head(lease, head) {
            After::Again => {
                self.upstream = None;
                CommitOutcome::Retry
            }
            After::Relay => {
                let flow = self.send_client_msg(msg).await;
                flight.end(End::Completed {
                    status: status_from_u16(status),
                    usage: None,
                });
                CommitOutcome::Done(flow)
            }
            After::Answer(reply) => {
                self.upstream = None;
                CommitOutcome::Done(self.reply_turn_error(flight, &reply).await)
            }
            After::OnClientCredential | After::Cut | After::Done => {
                self.upstream = None;
                CommitOutcome::Done(self.reply_turn_error(flight, &Reply::UpstreamFailed).await)
            }
        }
    }

    async fn stream_committed(
        &mut self,
        flight: &mut Flight,
        account: AccountId,
        reply_to: ReplyTo,
    ) -> SessionFlow {
        let idle_limit = self.ctx.core.body_timeout_for(Provider::Codex, false);
        loop {
            if let Some(flow) = self
                .step_committed(flight, account, reply_to, idle_limit)
                .await
            {
                return flow;
            }
        }
    }

    async fn step_committed(
        &mut self,
        flight: &mut Flight,
        account: AccountId,
        reply_to: ReplyTo,
        idle_limit: std::time::Duration,
    ) -> Option<SessionFlow> {
        let Some(up) = self.upstream.as_mut() else {
            return Some(self.abort_committed_upstream(flight).await);
        };
        let deadline = TokioInstant::now() + idle_limit;
        match race_turn_sockets(&mut self.client, &mut up.stream, &self.ctx.cut, deadline).await {
            TurnSocketEvent::Cut => {
                flight.end(End::ClientLeft { usage: None });
                self.upstream = None;
                Some(SessionFlow::Close)
            }
            TurnSocketEvent::Timeout => Some(self.abort_committed_upstream(flight).await),
            TurnSocketEvent::Client(msg) => self.handle_committed_client(flight, msg).await,
            TurnSocketEvent::Upstream(msg) => {
                self.handle_committed_upstream(flight, account, reply_to, msg)
                    .await
            }
        }
    }

    async fn abort_committed_upstream(&mut self, flight: &mut Flight) -> SessionFlow {
        self.upstream = None;
        flight.end(End::UpstreamDropped { usage: None });
        let _ = self
            .send_client_text(codex_ws_error_frame(&Reply::UpstreamFailed))
            .await;
        let _ = self.client.send(Message::Close(None)).await;
        SessionFlow::Close
    }

    async fn handle_committed_client(
        &mut self,
        flight: &mut Flight,
        msg: WsNext,
    ) -> Option<SessionFlow> {
        match msg {
            Some(Ok(Message::Ping(p))) => {
                if self.client.send(Message::Pong(p)).await.is_err() {
                    flight.end(End::ClientLeft { usage: None });
                    self.upstream = None;
                    return Some(SessionFlow::Close);
                }
                None
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => None,
            Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                self.forward_upstream_msg(msg).await;
                None
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                flight.end(End::ClientLeft { usage: None });
                self.upstream = None;
                Some(SessionFlow::Close)
            }
        }
    }

    async fn handle_committed_upstream(
        &mut self,
        flight: &mut Flight,
        account: AccountId,
        reply_to: ReplyTo,
        msg: WsNext,
    ) -> Option<SessionFlow> {
        match msg {
            Some(Ok(Message::Ping(p))) => {
                self.forward_upstream_msg(Message::Pong(p)).await;
                None
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => None,
            Some(Ok(Message::Text(text))) => {
                self.handle_committed_text(flight, account, reply_to, Message::Text(text))
                    .await
            }
            Some(Ok(msg @ Message::Binary(_))) => {
                if self.send_client_msg(msg).await == SessionFlow::Close {
                    flight.end(End::ClientLeft { usage: None });
                    self.upstream = None;
                    return Some(SessionFlow::Close);
                }
                None
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                Some(self.abort_committed_upstream(flight).await)
            }
        }
    }

    async fn handle_committed_text(
        &mut self,
        flight: &mut Flight,
        account: AccountId,
        reply_to: ReplyTo,
        msg: Message,
    ) -> Option<SessionFlow> {
        let text = match &msg {
            Message::Text(t) => t.as_str(),
            Message::Binary(_)
            | Message::Ping(_)
            | Message::Pong(_)
            | Message::Close(_)
            | Message::Frame(_) => return None,
        };
        let event = inspect_codex_ws_server_frame(text, flight.model(), reply_to);
        match event {
            CodexWsServerEvent::RateLimits(readings) | CodexWsServerEvent::Metadata(readings) => {
                self.ctx
                    .core
                    .note_codex_readings(account, &readings, flight.model());
                self.forward_committed_nonterminal(flight, msg).await
            }
            CodexWsServerEvent::Created { response_id } => {
                self.record_created_id(response_id);
                self.forward_committed_nonterminal(flight, msg).await
            }
            CodexWsServerEvent::Output | CodexWsServerEvent::Other => {
                self.forward_committed_nonterminal(flight, msg).await
            }
            CodexWsServerEvent::Completed { usage } => {
                let flow = self.send_client_msg(msg).await;
                flight.end(End::Completed {
                    status: StatusCode::OK,
                    usage,
                });
                Some(flow)
            }
            CodexWsServerEvent::Failed { failure, usage } => {
                let flow = self.send_client_msg(msg).await;
                flight.end(End::FailedInStream { failure, usage });
                Some(flow)
            }
            CodexWsServerEvent::Error { status, code, .. } => {
                if code == Some(CodexWsErrorCode::ConnectionLimitReached) {
                    self.upstream = None;
                }
                let flow = self.send_client_msg(msg).await;
                flight.end(End::Refused {
                    status: status_from_u16(status),
                    error_type: None,
                });
                Some(flow)
            }
        }
    }

    async fn forward_committed_nonterminal(
        &mut self,
        flight: &mut Flight,
        msg: Message,
    ) -> Option<SessionFlow> {
        if self.send_client_msg(msg).await == SessionFlow::Close {
            flight.end(End::ClientLeft { usage: None });
            self.upstream = None;
            return Some(SessionFlow::Close);
        }
        None
    }
}

fn status_from_u16(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY)
}
