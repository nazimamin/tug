//! Dedicated, non-pooled upstream calls that bypass the admission gate.
//!
//! Three operations dial a fresh connection of their own so control traffic and
//! relays never queue behind pooled model inference:
//!
//! - [`Connector::call`] reads a bounded auth or profile reply in full.
//! - [`Connector::pipe`] streams request and response bodies in both directions
//!   for client-owned endpoints and plain HTTP forwarding.
//! - [`Connector::upgrade`] performs an HTTP/1.1 protocol upgrade.

use std::error::Error as StdError;
use std::fmt;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::header::HOST;
use http::uri::PathAndQuery;
use http::{HeaderMap, Request, Response, StatusCode, Uri};
use tokio_util::sync::CancellationToken;
use tug_config::RoutingUrl;
use tug_domain::Provider;
use tug_providers::{AuthRequest, Cause};

use super::dial::{DIAL_TIMEOUT, Stop};
use super::tunnel::{EgressKind, EgressProxy};
use super::{Body, Chunks, Connector, Incoming, Lane, Names, Origin, cause};

/// The most of a reply [`Connector::call`] reads. A token endpoint's answer
/// is a few hundred bytes.
const CALL_BODY_MAX: usize = 1024 * 1024;

/// Timeout policy for [`Connector::pipe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PipeTimeouts {
    /// Bounded waits for the reply head and between body frames.
    Bounded {
        /// Longest wait for the reply head, including the dial.
        headers: Duration,
        /// Longest silence between consecutive body frames.
        body: Duration,
    },
    /// Bounded dial only. Headers and body stream without timeouts until the
    /// peer closes or the connector shuts down.
    Stream,
}

/// Why [`Connector::call`] returned no reply, separating failures known to
/// happen before the request left this client from ambiguous post-send
/// failures where the peer may already have processed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallError {
    /// The request was never dispatched on the wire and may be retried safely.
    PreSend(Cause),
    /// The request was handed to the connection driver, so the peer may have
    /// acted on it (for example, rotated a single-use refresh token).
    Ambiguous(Cause),
}

impl CallError {
    /// The underlying transport cause.
    #[must_use]
    pub fn cause(self) -> Cause {
        match self {
            CallError::PreSend(cause) | CallError::Ambiguous(cause) => cause,
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::PreSend(cause) => write!(f, "failed before send: {cause}"),
            CallError::Ambiguous(cause) => write!(f, "failed after send: {cause}"),
        }
    }
}

impl StdError for CallError {}

/// An upstream HTTP/1.1 connection that answered `101 Switching Protocols`
/// and is upgrading to a raw byte stream.
///
/// Keeps the connection driver's shutdown handle alive until
/// [`UpstreamUpgrade::ready`] resolves so hyper can hand off the socket
/// before the driver exits.
pub struct UpstreamUpgrade {
    on_upgrade: hyper::upgrade::OnUpgrade,
    _stop: Stop,
}

impl UpstreamUpgrade {
    /// Waits for hyper's connection driver to hand over the upgraded stream.
    ///
    /// # Errors
    ///
    /// The [`Cause`] if the connection closed or failed before upgrading.
    pub async fn ready(self) -> Result<hyper::upgrade::Upgraded, Cause> {
        let Self { on_upgrade, _stop } = self;
        let upgraded = on_upgrade.await.map_err(|error| cause::of_hyper(&error))?;
        drop(_stop);
        Ok(upgraded)
    }
}

impl fmt::Debug for UpstreamUpgrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamUpgrade").finish_non_exhaustive()
    }
}

/// What the upstream answered to an HTTP/1.1 upgrade request.
pub enum UpgradeOutcome {
    /// The upstream answered `101 Switching Protocols`.
    Switched {
        /// The `101 Switching Protocols` status.
        status: StatusCode,
        /// The handshake headers sent by the upstream.
        headers: HeaderMap,
        /// Upgrade handle yielding the raw bidirectional stream.
        upstream: UpstreamUpgrade,
    },
    /// The upstream refused the upgrade with a regular HTTP reply.
    Rejected(Incoming),
}

impl fmt::Debug for UpgradeOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpgradeOutcome::Switched {
                status,
                headers,
                upstream,
            } => f
                .debug_struct("Switched")
                .field("status", status)
                .field("headers", &Names(headers))
                .field("upstream", upstream)
                .finish(),
            UpgradeOutcome::Rejected(incoming) => {
                f.debug_tuple("Rejected").field(incoming).finish()
            }
        }
    }
}

impl Connector {
    /// Sends `request` on a dedicated connection on `lane`, reads the reply in
    /// full, and closes the connection.
    ///
    /// Intended for token refreshes and profile reads. The request goes in
    /// origin form with the destination's `host` header. The combined dial,
    /// send, and body read are bounded by `limit` (with up to 10 seconds for
    /// the dial).
    ///
    /// Connector shutdown does not abort an in-flight call. Once a refresh
    /// token leaves the process, the provider may rotate it and the reply holds
    /// the only copy of the new token, so `limit` bounds the wait instead.
    /// Requests are never logged because they carry credentials.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::PreSend`] when the call fails before wire
    /// dispatch, or [`CallError::Ambiguous`] when failure happens after
    /// dispatch. Non-HTTP(S) addresses or missing hosts yield
    /// `PreSend(Cause::Other)`. Replies larger than 1 MiB yield
    /// `Ambiguous(Cause::Other)`.
    pub async fn call(
        &self,
        lane: Lane,
        request: AuthRequest,
        limit: Duration,
    ) -> Result<Response<Bytes>, CallError> {
        let request = request.into_http();
        let to = Origin::try_from(request.uri()).map_err(|_| CallError::PreSend(Cause::Other))?;
        let own = CancellationToken::new();
        self.call_raw(
            lane,
            &to,
            request.map(Chunks::from),
            limit,
            CALL_BODY_MAX,
            &own,
        )
        .await
    }

    /// Like [`Connector::call`], explicitly tunneling through `routing` when
    /// provided (for `tug login --routing` / `tug import --routing` before the
    /// account exists in the pool). Falls back to fleet `upstream_proxy` when
    /// `routing` is `None`.
    ///
    /// # Errors
    ///
    /// Same as [`Connector::call`].
    pub async fn call_with_routing(
        &self,
        routing: Option<&RoutingUrl>,
        request: AuthRequest,
        limit: Duration,
    ) -> Result<Response<Bytes>, CallError> {
        let request = request.into_http();
        let to = Origin::try_from(request.uri()).map_err(|_| CallError::PreSend(Cause::Other))?;
        let own = CancellationToken::new();
        let egress = match routing {
            Some(url) => Some(EgressProxy {
                url: url.clone(),
                kind: EgressKind::AccountRouting,
            }),
            None => self.resolve_egress(Lane::Ephemeral, &to, false, false).0,
        };
        self.call_raw_egress(
            Lane::Ephemeral,
            &to,
            egress.as_ref(),
            request.map(Chunks::from),
            limit,
            CALL_BODY_MAX,
            &own,
        )
        .await
    }

    /// Sends an arbitrary HTTP/1.1 `request` directly to `to`, bypassing
    /// per-account routing, `sx.org`, and fleet `upstream_proxy` (used for
    /// `sx.org` REST API calls).
    pub(crate) async fn call_direct_raw(
        &self,
        to: &Origin,
        request: Request<Chunks>,
        limit: Duration,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Response<Bytes>, CallError> {
        self.call_raw_egress(Lane::Ephemeral, to, None, request, limit, max_bytes, cancel)
            .await
    }

    /// Sends an arbitrary HTTP/1.1 `request` on a dedicated connection on
    /// `lane` to `to`, reads the entire reply up to `max_bytes`, and closes
    /// the connection without following redirects. Bounded by `limit` and
    /// aborted if `cancel` fires.
    ///
    /// # Errors
    ///
    /// [`CallError::PreSend`] before wire dispatch, or [`CallError::Ambiguous`]
    /// after dispatch (including replies exceeding `max_bytes`).
    pub(crate) async fn call_raw(
        &self,
        lane: Lane,
        to: &Origin,
        request: Request<Chunks>,
        limit: Duration,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Response<Bytes>, CallError> {
        let (egress, _) = self.resolve_egress(lane, to, false, false);
        self.call_raw_egress(lane, to, egress.as_ref(), request, limit, max_bytes, cancel)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_raw_egress(
        &self,
        lane: Lane,
        to: &Origin,
        egress: Option<&EgressProxy>,
        request: Request<Chunks>,
        limit: Duration,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Response<Bytes>, CallError> {
        let request = in_origin_form(request, to);
        let dispatched = AtomicBool::new(false);
        let exchange = async {
            let (mut sender, stop) = self
                .dialer
                .dial_with_egress::<Chunks>(
                    lane,
                    to,
                    None,
                    egress,
                    DIAL_TIMEOUT,
                    false,
                    &self.tasks,
                    cancel,
                )
                .await
                .map_err(CallError::PreSend)?;
            sender
                .ready()
                .await
                .map_err(|error| CallError::PreSend(cause::of_hyper(&error)))?;
            dispatched.store(true, Ordering::Release);
            let reply = sender
                .try_send_request(request)
                .await
                .map_err(|error| classify_try_send(&error))?;
            let (head, mut body) = reply.into_parts();
            let whole = read_whole_limited(&mut body, max_bytes)
                .await
                .map_err(CallError::Ambiguous)?;
            drop(stop);
            Ok(Response::from_parts(head, whole))
        };
        let timed = tokio::time::timeout(limit, exchange);
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if dispatched.load(Ordering::Acquire) {
                    return Err(CallError::Ambiguous(Cause::Aborted));
                }
                return Err(CallError::PreSend(Cause::Aborted));
            }
            res = timed => res,
        };
        match outcome {
            Ok(result) => result,
            Err(_) if dispatched.load(Ordering::Acquire) => {
                Err(CallError::Ambiguous(Cause::Aborted))
            }
            Err(_) => Err(CallError::PreSend(Cause::Aborted)),
        }
    }

    /// Sends `request` on a connection of its own on `lane` to `to` and
    /// returns at the reply's head, with a body that streams as the request's
    /// own body still may. The request goes in origin form with the `host` of
    /// `to`. With `addrs` those addresses are dialed and no name is resolved,
    /// so an address the caller checked is the one reached.
    ///
    /// Under [`PipeTimeouts::Bounded`], the dial and the head finish within
    /// `headers` and the body enforces `body` between frames. Under
    /// [`PipeTimeouts::Stream`], only the dial is bounded (10 seconds), while
    /// the head and body wait without timeouts until closed or cancelled. The
    /// connection closes when the reply's body ends or is dropped, and at the
    /// connector's shutdown.
    ///
    /// # Errors
    ///
    /// The [`Cause`] the call failed with before the head: the dial's,
    /// `HeadersTimeout` past a bounded head's deadline, and `Aborted` at the
    /// connector's shutdown.
    pub async fn pipe<B>(
        &self,
        lane: Lane,
        to: &Origin,
        addrs: Option<&[SocketAddr]>,
        timeouts: PipeTimeouts,
        request: Request<B>,
    ) -> Result<Incoming, Cause>
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        let request = in_origin_form(request, to);
        let (headers_limit, body_limit) = match timeouts {
            PipeTimeouts::Bounded { headers, body } => (Some(headers), Some(body)),
            PipeTimeouts::Stream => (None, None),
        };
        let egress = if addrs.is_some() {
            None
        } else {
            self.resolve_egress(lane, to, false, false).0
        };
        let exchange = async {
            let (mut sender, stop) = self
                .dialer
                .dial_with_egress::<B>(
                    lane,
                    to,
                    addrs,
                    egress.as_ref(),
                    DIAL_TIMEOUT,
                    false,
                    &self.tasks,
                    &self.cancel,
                )
                .await?;
            let reply = sender
                .send_request(request)
                .await
                .map_err(|error| cause::of_hyper(&error))?;
            let (head, body) = reply.into_parts();
            Ok(Incoming {
                status: head.status,
                headers: head.headers,
                body: Body::own(body, stop, body_limit),
            })
        };
        race_pipe(exchange, headers_limit, &self.cancel).await
    }

    /// Sends an HTTP/1.1 upgrade `request` on a dedicated upgrade-capable
    /// connection on `lane` to `to`, bounded by `headers_timeout` and
    /// cancelled cleanly on shutdown.
    ///
    /// On `101 Switching Protocols`, returns [`UpgradeOutcome::Switched`] with
    /// an [`UpstreamUpgrade`] that keeps the driver alive until upgraded. On
    /// any other status, returns [`UpgradeOutcome::Rejected`] carrying the
    /// full reply body.
    ///
    /// # Errors
    ///
    /// The [`Cause`] the dial or handshake failed with before a reply head.
    pub async fn upgrade(
        &self,
        lane: Lane,
        to: &Origin,
        request: Request<Chunks>,
    ) -> Result<UpgradeOutcome, Cause> {
        let (egress, _) = self.resolve_egress(lane, to, false, false);
        self.upgrade_raw(
            lane,
            to,
            egress.as_ref(),
            request,
            self.limits.headers_timeout,
        )
        .await
    }

    /// Sends an HTTP/1.1 upgrade `request` for `provider` on `lane`, honoring
    /// an optional per-account `custom_origin`, optional `sx.org` egress
    /// (`use_sx`), and provider-specific `headers_timeout`.
    ///
    /// # Errors
    ///
    /// Same as [`Connector::upgrade`].
    #[allow(clippy::too_many_arguments)]
    pub async fn upgrade_for_target(
        &self,
        provider: Provider,
        custom_origin: Option<&Origin>,
        lane: Lane,
        request: Request<Chunks>,
        use_sx: bool,
        headers_timeout: Option<Duration>,
    ) -> Result<UpgradeOutcome, Cause> {
        let to = custom_origin.unwrap_or_else(|| self.origin_for(provider));
        let (egress, _) = self.resolve_egress(lane, to, true, use_sx);
        let timeout = headers_timeout.unwrap_or(self.limits.headers_timeout);
        self.upgrade_raw(lane, to, egress.as_ref(), request, timeout)
            .await
    }

    async fn upgrade_raw(
        &self,
        lane: Lane,
        to: &Origin,
        egress: Option<&EgressProxy>,
        request: Request<Chunks>,
        headers_timeout: Duration,
    ) -> Result<UpgradeOutcome, Cause> {
        let request = in_origin_form(request, to);
        let exchange = async {
            let (mut sender, stop) = self
                .dialer
                .dial_with_egress::<Chunks>(
                    lane,
                    to,
                    None,
                    egress,
                    DIAL_TIMEOUT,
                    true,
                    &self.tasks,
                    &self.cancel,
                )
                .await?;
            let mut reply = sender
                .send_request(request)
                .await
                .map_err(|error| cause::of_hyper(&error))?;
            if reply.status() == StatusCode::SWITCHING_PROTOCOLS {
                let on_upgrade = hyper::upgrade::on(&mut reply);
                let (head, _body) = reply.into_parts();
                return Ok(UpgradeOutcome::Switched {
                    status: head.status,
                    headers: head.headers,
                    upstream: UpstreamUpgrade {
                        on_upgrade,
                        _stop: stop,
                    },
                });
            }
            let (head, body) = reply.into_parts();
            Ok(UpgradeOutcome::Rejected(Incoming {
                status: head.status,
                headers: head.headers,
                body: Body::own(body, stop, Some(self.limits.body_timeout)),
            }))
        };
        let headed = tokio::time::timeout(headers_timeout, exchange);
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Cause::Aborted),
            sent = headed => sent.unwrap_or(Err(Cause::HeadersTimeout)),
        }
    }
}

fn classify_try_send<T>(error: &hyper::client::conn::TrySendError<T>) -> CallError {
    let cause = cause::of_hyper(error.error());
    if error.message().is_some() {
        CallError::PreSend(cause)
    } else {
        CallError::Ambiguous(cause)
    }
}

/// `request` with its target in origin form and the `host` of `to`, as
/// [`Connector::send`] sends a pooled request.
fn in_origin_form<B>(mut request: Request<B>, to: &Origin) -> Request<B> {
    let target = request
        .uri()
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    *request.uri_mut() = Uri::from(target);
    request.headers_mut().insert(HOST, to.authority.clone());
    request
}

/// A reply's body read whole, up to `max_bytes`.
async fn read_whole_limited(
    body: &mut hyper::body::Incoming,
    max_bytes: usize,
) -> Result<Bytes, Cause> {
    let mut whole = BytesMut::new();
    while let Some(frame) =
        poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut *body), cx)).await
    {
        let frame = frame.map_err(|error| cause::of_hyper(&error))?;
        if let Ok(data) = frame.into_data() {
            if whole.len().saturating_add(data.len()) > max_bytes {
                return Err(Cause::Other);
            }
            whole.extend_from_slice(&data);
        }
    }
    Ok(whole.freeze())
}

/// Races a piped exchange against cancellation and an optional header deadline.
async fn race_pipe<F>(
    exchange: F,
    headers_limit: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<Incoming, Cause>
where
    F: Future<Output = Result<Incoming, Cause>>,
{
    match headers_limit {
        Some(limit) => {
            let headed = tokio::time::timeout(limit, exchange);
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Cause::Aborted),
                sent = headed => sent.unwrap_or(Err(Cause::HeadersTimeout)),
            }
        }
        None => {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Cause::Aborted),
                sent = exchange => sent,
            }
        }
    }
}
