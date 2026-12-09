//! Pooled HTTP/1.1 upstream transport for provider API traffic and direct
//! control calls.
//!
//! Every pooled provider request flows through a single [`Connector`], which
//! enforces admission limits, pools keep-alive connections per `(Origin, Lane)`,
//! and streams reply bodies with back-pressure. Dedicated, non-pooled calls
//! bypass the admission gate so control traffic never queues behind inference:
//! [`Connector::call`] reads a short auth or profile reply whole,
//! [`Connector::pipe`] streams arbitrary relays both ways, and
//! [`Connector::upgrade`] handles HTTP/1.1 protocol upgrades.
//!
//! # Transport invariants
//!
//! - **Bounded admission**: at most `max_sockets` requests hold a connection at
//!   once, and at most `max_queue` wait for one up to `queue_timeout`. Excess
//!   or timed-out requests fail with [`Unsent::QueueFull`] without dialing.
//! - **Per-lane HTTP/1.1 keep-alive**: each connection carries one request at a
//!   time and is reused in LIFO order within its `(Origin, Lane)`. Idle sockets
//!   close after 90 seconds, and burst sockets above the warm floor trim after
//!   3 seconds. A failure on a reused connection is surfaced as a reset rather
//!   than retried transparently.
//! - **Deadlines**: response headers must arrive within `headers_timeout` of
//!   acquiring a permit (dial included). Inter-frame body silence is bounded by
//!   `body_timeout`.
//! - **Direct and transparent**: proxy environment variables are never read
//!   automatically, and HTTP 3xx redirects are returned verbatim to callers.
//! - **Structured shutdown**: every connection driver and the idle-socket
//!   reaper run on the caller's [`TaskTracker`] and exit when its
//!   [`CancellationToken`] fires.
//! - **Redacted formatting**: `Debug` implementations show only header names
//!   and byte counts, never header values or body bytes.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use tokio_util::sync::CancellationToken;
//! use tokio_util::task::TaskTracker;
//! use tug_core::net::{Chunks, Connector, Lane, Limits, Origin, Outgoing};
//!
//! let origin = Origin::try_from(&"https://upstream.example".parse()?)?;
//! let net = Connector::new(origin, Limits::default(), TaskTracker::new(), CancellationToken::new())?;
//! let mut reply = net
//!     .send(
//!         Lane::ClientCredential,
//!         Outgoing {
//!             method: http::Method::GET,
//!             target: "/v1/models".parse()?,
//!             headers: http::HeaderMap::new(),
//!             body: Chunks::default(),
//!         },
//!     )
//!     .await?;
//! // A `Cause` is a value to act on, not an error to print.
//! while let Ok(Some(chunk)) = reply.body.chunk().await {
//!     println!("{} bytes", chunk.len());
//! }
//! # Ok(())
//! # }
//! ```

mod body;
pub(crate) mod callback;
mod cause;
mod connect;
mod dial;
mod gate;
mod once;
pub(crate) mod tunnel;

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use http::header::HOST;
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use hyper::client::conn::http1::SendRequest;
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio::time::Instant;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_config::{
    ProxyConfig, ResolvedUpstreamProxy, RoutingUrl, UpstreamProxySource, bypasses_proxy,
};
use tug_domain::{AccountId, Provider};
use tug_providers::Cause;

pub use body::{Body, Chunks};
pub use connect::connect;
pub use once::{CallError, PipeTimeouts, UpgradeOutcome, UpstreamUpgrade};
pub use tunnel::RoutingCheck;

use crate::sx::SxManager;
use dial::{DIAL_TIMEOUT, Dialer, Stop};
use gate::Gate;
use tunnel::{CHECK_ROUTING_TIMEOUT, EgressKind, EgressProxy};

/// How long a warm connection may sit idle before the reaper closes it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// How long excess burst connections above [`WARM_IDLE_PER_LANE`] stay parked
/// before the reaper trims them. Keeping them briefly avoids churn across
/// back-to-back burst waves without overflowing macOS `somaxconn`.
const EXCESS_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Warm idle connections retained per lane for [`IDLE_TIMEOUT`].
const WARM_IDLE_PER_LANE: usize = 4;

/// Which egress lane a request uses: each pool account has its own TCP pool
/// and TLS session cache, client-credential traffic has its own lane, and
/// unassociated traffic uses an ephemeral lane with TLS resumption disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    /// Pooled inference, token refreshes, and profile reads for one account.
    Account(AccountId),
    /// Client-credential relays, client token refreshes, and 403-scope retries.
    ClientCredential,
    /// Brand-new sign-ins and plain HTTP forwarding (no pooling, no TLS resumption).
    Ephemeral,
}

/// Where the connector sends requests: a scheme, a host and a port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    host: Box<str>,
    port: u16,
    /// The name TLS checks, for `https` alone.
    tls: Option<ServerName<'static>>,
    /// The `host` header every request carries.
    authority: HeaderValue,
}

impl Origin {
    /// The host to resolve: a name, or an address with no brackets.
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn server_name(&self) -> Option<&ServerName<'static>> {
        self.tls.as_ref()
    }

    /// `host[:port]` authority text as sent in `Host`.
    pub(crate) fn authority_str(&self) -> &str {
        self.authority.to_str().unwrap_or(&self.host)
    }
}

/// The origin of an `http` or `https` address that names a host and no user.
/// Its path and query are not part of an origin and are left out. The port
/// is the scheme's own when the address names none.
impl TryFrom<&Uri> for Origin {
    type Error = Error;

    fn try_from(uri: &Uri) -> Result<Origin, Error> {
        let (default_port, secure) = match uri.scheme_str() {
            Some("http") => (80, false),
            Some("https") => (443, true),
            _ => return Err(Error::Scheme),
        };
        let authority = uri.authority().ok_or(Error::NoHost)?;
        if authority.as_str().contains('@') {
            return Err(Error::UserInfo);
        }
        let named = authority.host();
        let host = named.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(Error::NoHost);
        }
        let port = authority.port_u16().unwrap_or(default_port);
        let header = if port == default_port {
            HeaderValue::from_str(named)
        } else {
            HeaderValue::from_str(&format!("{named}:{port}"))
        };
        let tls = secure
            .then(|| ServerName::try_from(host.to_owned()))
            .transpose()
            .map_err(|_| Error::ServerName)?;
        Ok(Origin {
            host: host.into(),
            port,
            tls,
            authority: header.map_err(|_| Error::NoHost)?,
        })
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        let authority = String::from_utf8_lossy(self.authority.as_bytes());
        write!(f, "{scheme}://{authority}")
    }
}

/// The connector's limits, from the `[proxy]` table of the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Limits {
    /// Requests that may hold a connection at once,
    /// `proxy.upstream_max_sockets`.
    pub max_sockets: NonZeroU32,
    /// Requests that may wait for one, `proxy.upstream_max_queue`. A value of
    /// `0` refuses overflow immediately.
    pub max_queue: u32,
    /// How long one may wait, `proxy.upstream_queue_timeout_ms`.
    pub queue_timeout: Duration,
    /// How long the reply's head may take from the permit,
    /// `proxy.upstream_headers_timeout_ms`.
    pub headers_timeout: Duration,
    /// How long a wait for the body's next frame may last,
    /// `proxy.upstream_body_timeout_ms`.
    pub body_timeout: Duration,
}

impl Limits {
    /// The bounded [`PipeTimeouts`] policy matching these connector limits.
    #[must_use]
    pub fn pipe_timeouts(&self) -> PipeTimeouts {
        PipeTimeouts::Bounded {
            headers: self.headers_timeout,
            body: self.body_timeout,
        }
    }
}

impl From<&ProxyConfig> for Limits {
    fn from(proxy: &ProxyConfig) -> Limits {
        Limits {
            max_sockets: proxy.max_sockets(),
            max_queue: proxy.max_queue(),
            queue_timeout: proxy.queue_timeout(),
            headers_timeout: proxy.headers_timeout(),
            body_timeout: proxy.body_timeout(),
        }
    }
}

/// The settings' defaults: 256 connections, 64 waiting for 5 seconds, two
/// minutes for a head and for a silence.
impl Default for Limits {
    fn default() -> Limits {
        Limits::from(&ProxyConfig::default())
    }
}

/// A request as it goes up: the client's target as it came, and the headers
/// and body the providers crate prepared. The connector adds `host`.
pub struct Outgoing {
    /// The method.
    pub method: Method,
    /// The path and query, as the client sent them.
    pub target: PathAndQuery,
    /// The headers to send, without `host`.
    pub headers: HeaderMap,
    /// The body to send.
    pub body: Chunks,
}

impl fmt::Debug for Outgoing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outgoing")
            .field("method", &self.method)
            .field("path", &self.target.path())
            .field("headers", &Names(&self.headers))
            .field("body", &self.body)
            .finish()
    }
}

/// A reply's head, and its body still to read.
pub struct Incoming {
    /// The status.
    pub status: StatusCode,
    /// The headers, as the upstream sent them.
    pub headers: HeaderMap,
    /// The body, which holds the connection and the permit until it ends or
    /// is dropped.
    pub body: Body,
}

impl fmt::Debug for Incoming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Incoming")
            .field("status", &self.status)
            .field("headers", &Names(&self.headers))
            .field("body", &self.body)
            .finish()
    }
}

/// A header map's names, each once: what `Debug` may show of it.
struct Names<'h>(&'h HeaderMap);

impl fmt::Debug for Names<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// Why [`Connector::send`] returned no reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unsent {
    /// Every connection was busy and the queue was full, or the wait for one
    /// ran out. The proxy is saturated, not the account: the proxy answers 503
    /// and moves the request nowhere.
    QueueFull,
    /// The call failed before the reply's head.
    Failed(Cause),
}

impl fmt::Display for Unsent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unsent::QueueFull => {
                f.write_str("every upstream connection is busy and the queue is full")
            }
            Unsent::Failed(cause) => {
                write!(f, "the upstream call failed before its head: {cause}")
            }
        }
    }
}

impl std::error::Error for Unsent {}

/// Active and queued request counts for the connector's admission gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PoolStatus {
    active: u32,
    queued: u32,
}

impl PoolStatus {
    /// Requests holding a connection now.
    #[must_use]
    pub fn active(self) -> u32 {
        self.active
    }

    /// Requests waiting for one.
    #[must_use]
    pub fn queued(self) -> u32 {
        self.queued
    }
}

/// Why an origin or a connector could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Error {
    /// The address is not `http` or `https`.
    Scheme,
    /// The address names no host.
    NoHost,
    /// The address names a user, which could carry a password into a log.
    UserInfo,
    /// The host of an `https` address is no name TLS can check.
    ServerName,
    /// The TLS settings could not be built.
    Tls,
    /// The connector was made outside a Tokio runtime, which it needs to
    /// start its task.
    NoRuntime,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Scheme => "the upstream address is not http or https",
            Error::NoHost => "the upstream address names no host",
            Error::UserInfo => "the upstream address names a user",
            Error::ServerName => "the upstream host is no name TLS can check",
            Error::Tls => "the TLS settings for upstream connections could not be built",
            Error::NoRuntime => "the upstream connector was made outside a Tokio runtime",
        })
    }
}

impl std::error::Error for Error {}

/// Live outbound proxy snapshot read on every dial without touching the pool
/// lock.
#[derive(Debug, Clone)]
struct EgressState {
    account_routes: HashMap<AccountId, RoutingUrl>,
    upstream_proxy: ResolvedUpstreamProxy,
}

impl Default for EgressState {
    fn default() -> Self {
        Self {
            account_routes: HashMap::new(),
            upstream_proxy: ResolvedUpstreamProxy {
                proxy: None,
                source: UpstreamProxySource::None,
                no_proxy: None,
            },
        }
    }
}

/// Sends requests to each provider's origin over a pool of connections. See the
/// module's comment.
pub struct Connector {
    origins: [Origin; Provider::COUNT],
    limits: Limits,
    gate: Gate,
    idle: Arc<Idle>,
    dialer: Dialer,
    egress: RwLock<EgressState>,
    sx: Arc<SxManager>,
    tasks: TaskTracker,
    cancel: CancellationToken,
}

fn provider_slot(provider: Provider) -> usize {
    match provider {
        Provider::Anthropic => 0,
        Provider::Codex => 1,
    }
}

impl Connector {
    /// Creates a connector whose providers share a single `origin`.
    ///
    /// Background tasks run on `tasks` and exit when `cancel` fires. Any
    /// request sent or queued after cancellation fails with
    /// [`Unsent::Failed`] wrapping [`Cause::Aborted`]. Must be called inside a
    /// Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoRuntime`] outside a Tokio runtime, or [`Error::Tls`]
    /// if the TLS client configuration cannot be built.
    pub fn new(
        origin: Origin,
        limits: Limits,
        tasks: TaskTracker,
        cancel: CancellationToken,
    ) -> Result<Connector, Error> {
        Connector::new_multi([origin.clone(), origin], limits, tasks, cancel)
    }

    /// A connector serving one [`Origin`] per provider (indexed in
    /// [`Provider::ALL`] order).
    ///
    /// # Errors
    ///
    /// [`Error::NoRuntime`] outside a runtime, and [`Error::Tls`] when the
    /// TLS settings cannot be built.
    pub fn new_multi(
        origins: [Origin; Provider::COUNT],
        limits: Limits,
        tasks: TaskTracker,
        cancel: CancellationToken,
    ) -> Result<Connector, Error> {
        let dialer = Dialer::public().map_err(|_| Error::Tls)?;
        Connector::with_dialer(origins, limits, dialer, tasks, cancel)
    }

    fn with_dialer(
        origins: [Origin; Provider::COUNT],
        limits: Limits,
        dialer: Dialer,
        tasks: TaskTracker,
        cancel: CancellationToken,
    ) -> Result<Connector, Error> {
        tokio::runtime::Handle::try_current().map_err(|_| Error::NoRuntime)?;
        let idle = Arc::new(Idle::default());
        tasks.spawn(reap(Arc::clone(&idle), cancel.clone()));
        Ok(Connector {
            gate: Gate::new(limits.max_sockets, limits.max_queue, limits.queue_timeout),
            origins,
            limits,
            idle,
            dialer,
            egress: RwLock::new(EgressState::default()),
            sx: Arc::new(SxManager::new()),
            tasks,
            cancel,
        })
    }

    /// Sends one Anthropic request on `lane` through the admission gate and
    /// returns when the reply's head has arrived.
    ///
    /// # Errors
    ///
    /// [`Unsent::QueueFull`] when the request was not admitted, and
    /// [`Unsent::Failed`] with the cause when the call failed before the
    /// head, `HeadersTimeout` included.
    pub async fn send(&self, lane: Lane, request: Outgoing) -> Result<Incoming, Unsent> {
        self.send_for(Provider::Anthropic, lane, request, None, None)
            .await
    }

    /// Sends one request for `provider` on `lane` through the admission gate,
    /// optionally overriding the per-call headers or body-idle timeout (for
    /// example, Codex's 5-minute headers timeout).
    ///
    /// [`Lane::Account`] and [`Lane::ClientCredential`] pool keep-alive
    /// connections per `(Origin, Lane)`. [`Lane::Ephemeral`] dials fresh and
    /// drops its connection when the reply body ends while still holding its
    /// permit until body end.
    ///
    /// # Errors
    ///
    /// [`Unsent::QueueFull`] when the request was not admitted, and
    /// [`Unsent::Failed`] with the cause when the call failed before the
    /// head, `HeadersTimeout` included.
    pub async fn send_for(
        &self,
        provider: Provider,
        lane: Lane,
        request: Outgoing,
        headers_timeout: Option<Duration>,
        body_timeout: Option<Duration>,
    ) -> Result<Incoming, Unsent> {
        self.send_for_egress(
            provider,
            lane,
            request,
            false,
            headers_timeout,
            body_timeout,
        )
        .await
    }

    /// Sends one request for `provider` on `lane`, optionally forcing `sx.org`
    /// egress on this attempt (`use_sx`) when the account has no routing proxy
    /// of its own.
    ///
    /// # Errors
    ///
    /// Same as [`Connector::send_for`].
    pub async fn send_for_egress(
        &self,
        provider: Provider,
        lane: Lane,
        request: Outgoing,
        use_sx: bool,
        headers_timeout: Option<Duration>,
        body_timeout: Option<Duration>,
    ) -> Result<Incoming, Unsent> {
        self.send_for_target(
            provider,
            None,
            lane,
            request,
            use_sx,
            headers_timeout,
            body_timeout,
        )
        .await
    }

    /// Sends one request for `provider` on `lane`, optionally targeting a
    /// per-account `custom_origin` (pooled dynamically per `(Origin, Lane)`)
    /// and optionally forcing `sx.org` egress (`use_sx`) when the account has
    /// no per-account routing proxy.
    ///
    /// # Errors
    ///
    /// Same as [`Connector::send_for`].
    #[allow(clippy::too_many_arguments)]
    pub async fn send_for_target(
        &self,
        provider: Provider,
        custom_origin: Option<&Origin>,
        lane: Lane,
        request: Outgoing,
        use_sx: bool,
        headers_timeout: Option<Duration>,
        body_timeout: Option<Duration>,
    ) -> Result<Incoming, Unsent> {
        let headers = headers_timeout.unwrap_or(self.limits.headers_timeout);
        let body = body_timeout.unwrap_or(self.limits.body_timeout);
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Unsent::Failed(Cause::Aborted)),
            sent = self.admit_and_send(provider, custom_origin, lane, request, use_sx, headers, body) => sent,
        }
    }

    /// Drops every parked connection and TLS session cached for `account`, and
    /// prevents any in-flight body on that account's lane from re-parking its
    /// connection.
    pub fn evict_lane(&self, account: AccountId) {
        self.idle.evict_lane(Lane::Account(account));
        self.dialer.evict(account);
    }

    /// Drops every parked connection and TLS session cache across all lanes
    /// (used when fleet `upstream_proxy` / `no_proxy` changes).
    pub fn evict_all_lanes(&self) {
        self.idle.clear();
        self.dialer.evict_all();
    }

    /// Shared `sx.org` residential proxy manager.
    #[must_use]
    pub fn sx(&self) -> &Arc<SxManager> {
        &self.sx
    }

    /// Snapshot of the resolved fleet `upstream_proxy` setting.
    #[must_use]
    pub fn upstream_proxy(&self) -> ResolvedUpstreamProxy {
        self.egress
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .upstream_proxy
            .clone()
    }

    /// Replaces the live account-routing map and fleet upstream proxy snapshot,
    /// evicting any lane whose effective egress changed.
    pub(crate) fn sync_egress(
        &self,
        account_routes: HashMap<AccountId, RoutingUrl>,
        upstream_proxy: ResolvedUpstreamProxy,
    ) {
        let (changed_accounts, fleet_changed) = {
            let mut state = self.egress.write().unwrap_or_else(PoisonError::into_inner);
            let fleet_changed = state.upstream_proxy.proxy != upstream_proxy.proxy
                || state.upstream_proxy.no_proxy != upstream_proxy.no_proxy;
            let mut changed = Vec::new();
            for (id, prev) in &state.account_routes {
                if account_routes.get(id) != Some(prev) {
                    changed.push(*id);
                }
            }
            for (id, next) in &account_routes {
                if state.account_routes.get(id) != Some(next) && !changed.contains(id) {
                    changed.push(*id);
                }
            }
            state.account_routes = account_routes;
            state.upstream_proxy = upstream_proxy;
            (changed, fleet_changed)
        };
        if fleet_changed {
            self.evict_all_lanes();
        } else {
            for id in changed_accounts {
                self.evict_lane(id);
            }
        }
    }

    /// Updates a single account's live routing URL and evicts its lane if it
    /// changed.
    pub(crate) fn set_account_routing(&self, account: AccountId, routing: Option<RoutingUrl>) {
        let changed = {
            let mut state = self.egress.write().unwrap_or_else(PoisonError::into_inner);
            let prev = state.account_routes.get(&account);
            if prev == routing.as_ref() {
                false
            } else {
                match routing {
                    Some(url) => {
                        state.account_routes.insert(account, url);
                    }
                    None => {
                        state.account_routes.remove(&account);
                    }
                }
                true
            }
        };
        if changed {
            self.evict_lane(account);
        }
    }

    /// Pre-save routing probe: opens a tunnel through `proxy` to `target` (and
    /// completes TLS for `https` targets) without sending any HTTP request.
    pub async fn check_routing(
        &self,
        proxy: &RoutingUrl,
        target: &Origin,
        timeout: Option<Duration>,
    ) -> RoutingCheck {
        tunnel::check_routing(
            &self.dialer,
            proxy,
            target,
            timeout.unwrap_or(CHECK_ROUTING_TIMEOUT),
        )
        .await
    }

    /// Resolves outbound proxy precedence for one dial:
    /// 1. Per-account `accounts.<name>.routing` (never chained with `sx` or
    ///    `upstream_proxy`).
    /// 2. `sx.org` (when `allow_sx` and `(use_sx || sx.use_by_default())`,
    ///    always one-shot).
    /// 3. Global `proxy.upstream_proxy` / env unless `no_proxy` matches
    ///    `to.host()`.
    /// 4. Direct connection.
    pub(crate) fn resolve_egress(
        &self,
        lane: Lane,
        to: &Origin,
        allow_sx: bool,
        use_sx: bool,
    ) -> (Option<EgressProxy>, bool) {
        let guard = self.egress.read().unwrap_or_else(PoisonError::into_inner);
        if let Lane::Account(id) = lane
            && let Some(url) = guard.account_routes.get(&id)
        {
            return (
                Some(EgressProxy {
                    url: url.clone(),
                    kind: EgressKind::AccountRouting,
                }),
                false,
            );
        }
        if allow_sx
            && matches!(lane, Lane::Account(_))
            && (use_sx || self.sx.use_by_default())
            && let Some(url) = self.sx.proxy()
        {
            return (
                Some(EgressProxy {
                    url,
                    kind: EgressKind::Sx,
                }),
                true,
            );
        }
        if let Some(url) = &guard.upstream_proxy.proxy {
            let bypassed = guard
                .upstream_proxy
                .no_proxy
                .as_deref()
                .is_some_and(|list| bypasses_proxy(to.host(), list));
            if !bypassed {
                return (
                    Some(EgressProxy {
                        url: url.clone(),
                        kind: EgressKind::FleetProxy,
                    }),
                    false,
                );
            }
        }
        (None, false)
    }

    /// The upstream origin for the default provider (Anthropic).
    #[must_use]
    pub fn origin(&self) -> &Origin {
        self.origin_for(Provider::Anthropic)
    }

    /// The upstream origin for `provider`: the provider's API, or the fake's
    /// under `test.upstream` / `test.codex_upstream`.
    #[must_use]
    pub fn origin_for(&self, provider: Provider) -> &Origin {
        &self.origins[provider_slot(provider)]
    }

    /// The limits this connector enforces.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// The counts of requests holding a connection and waiting for one.
    #[must_use]
    pub fn status(&self) -> PoolStatus {
        PoolStatus {
            active: self.gate.active(),
            queued: self.gate.queued(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_and_send(
        &self,
        provider: Provider,
        custom_origin: Option<&Origin>,
        lane: Lane,
        request: Outgoing,
        use_sx: bool,
        headers_timeout: Duration,
        body_timeout: Duration,
    ) -> Result<Incoming, Unsent> {
        let permit = self.gate.enter().await.ok_or(Unsent::QueueFull)?;
        // The head's deadline starts once the permit is held, so a wait in the
        // queue does not spend it, and it covers the dial.
        let deadline = Instant::now() + headers_timeout;
        match tokio::time::timeout_at(
            deadline,
            self.exchange(
                provider,
                custom_origin,
                lane,
                request,
                use_sx,
                permit,
                body_timeout,
            ),
        )
        .await
        {
            Ok(sent) => sent.map_err(Unsent::Failed),
            Err(_) => Err(Unsent::Failed(Cause::HeadersTimeout)),
        }
    }

    /// A connection on `(origin, lane)`, the request on it, and the reply's
    /// head. A failure drops the connection, which closes it.
    #[allow(clippy::too_many_arguments)]
    async fn exchange(
        &self,
        provider: Provider,
        custom_origin: Option<&Origin>,
        lane: Lane,
        request: Outgoing,
        use_sx: bool,
        permit: OwnedSemaphorePermit,
        body_timeout: Duration,
    ) -> Result<Incoming, Cause> {
        let origin = custom_origin.unwrap_or_else(|| self.origin_for(provider));
        let (egress, one_shot) = self.resolve_egress(lane, origin, true, use_sx);
        let (mut conn, back) = match lane {
            Lane::Account(_) | Lane::ClientCredential if !one_shot => {
                let pool = self.idle.lane(origin, lane);
                let conn = self
                    .connection(origin, lane, &pool, egress.as_ref())
                    .await?;
                (conn, Some((pool, Arc::clone(&self.idle.wake))))
            }
            Lane::Account(_) | Lane::ClientCredential | Lane::Ephemeral => {
                let (sender, stop) = self
                    .dialer
                    .dial_with_egress(
                        Lane::Ephemeral,
                        origin,
                        None,
                        egress.as_ref(),
                        DIAL_TIMEOUT,
                        false,
                        &self.tasks,
                        &self.cancel,
                    )
                    .await?;
                (Conn { sender, stop }, None)
            }
        };
        let request = Self::request(origin, request);
        let reply = conn
            .sender
            .send_request(request)
            .await
            .map_err(|error| cause::of_hyper(&error))?;
        let (head, body) = reply.into_parts();
        let body = Body::pooled(body, conn, back, permit, body_timeout);
        Ok(Incoming {
            status: head.status,
            headers: head.headers,
            body,
        })
    }

    /// The newest idle connection on `pool` that is still open, or a new one
    /// dialed on `lane` to `origin`.
    async fn connection(
        &self,
        origin: &Origin,
        lane: Lane,
        pool: &LanePool,
        egress: Option<&EgressProxy>,
    ) -> Result<Conn, Cause> {
        while let Some(mut conn) = pool.take() {
            // hyper may still be closing the last exchange; a connection
            // that closed meanwhile is dropped and the next one tried. No
            // request was written to it.
            if conn.sender.ready().await.is_ok() {
                return Ok(conn);
            }
        }
        let dial_lane = if pool.is_evicted() {
            Lane::Ephemeral
        } else {
            lane
        };
        let (sender, stop) = self
            .dialer
            .dial_with_egress(
                dial_lane,
                origin,
                None,
                egress,
                DIAL_TIMEOUT,
                false,
                &self.tasks,
                &self.cancel,
            )
            .await?;
        Ok(Conn { sender, stop })
    }

    /// The request hyper sends: the target in origin form, the headers with
    /// the origin's `host`, HTTP/1.1.
    fn request(origin: &Origin, outgoing: Outgoing) -> http::Request<Chunks> {
        let Outgoing {
            method,
            target,
            mut headers,
            body,
        } = outgoing;
        headers.insert(HOST, origin.authority.clone());
        let mut request = http::Request::new(body);
        *request.method_mut() = method;
        *request.uri_mut() = Uri::from(target);
        *request.headers_mut() = headers;
        request
    }
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("origins", &self.origins)
            .field("limits", &self.limits)
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

/// A pooled connection: the handle requests go on, and the stop of its
/// driver. Dropping it closes the connection.
pub(crate) struct Conn {
    sender: SendRequest<Chunks>,
    stop: Stop,
}

/// Joins an optional custom upstream base path prefix (such as `"/anthropic"`
/// or `"/api"`) with a client request's path and query.
#[must_use]
pub fn join_base_path(base_path: &str, target: &PathAndQuery) -> PathAndQuery {
    let prefix = base_path.trim_end_matches('/');
    if prefix.is_empty() {
        return target.clone();
    }
    let joined = format!("{prefix}{target}");
    joined
        .parse::<PathAndQuery>()
        .unwrap_or_else(|_| target.clone())
}

/// Idle connections partitioned by `(Origin, Lane)`.
#[derive(Default)]
pub(crate) struct Idle {
    lanes: Mutex<HashMap<(Origin, Lane), Arc<LanePool>>>,
    wake: Arc<Notify>,
}

/// One lane's parked connections, oldest first, plus an explicit eviction bit
/// so an in-flight body can never re-park into an evicted lane.
#[derive(Default)]
struct LaneParked {
    parked: Vec<(Conn, Instant)>,
    evicted: bool,
}

/// The idle pool for one [`Lane`].
#[derive(Default)]
pub(crate) struct LanePool {
    state: Mutex<LaneParked>,
}

impl LanePool {
    fn lock(&self) -> MutexGuard<'_, LaneParked> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The newest connection whose driver still runs. Those found closed on
    /// the way are dropped.
    fn take(&self) -> Option<Conn> {
        let mut state = self.lock();
        while let Some((conn, _)) = state.parked.pop() {
            if !conn.sender.is_closed() {
                return Some(conn);
            }
        }
        None
    }

    /// Parks a connection whose reply ended cleanly.
    ///
    /// Drops the connection immediately if it is closed, stopped, or belongs
    /// to an evicted lane. Excess burst connections are never dropped
    /// synchronously so macOS `somaxconn` is not overflowed. Wakes the reaper
    /// when the first connection parks or when burst trimming becomes armed.
    pub(crate) fn put(&self, conn: Conn, wake: &Notify) {
        if conn.sender.is_closed() || conn.stop.is_stopped() {
            return;
        }
        let notify = {
            let mut state = self.lock();
            if state.evicted {
                return;
            }
            state.parked.push((conn, Instant::now()));
            let len = state.parked.len();
            len == 1 || len == WARM_IDLE_PER_LANE + 1
        };
        if notify {
            wake.notify_one();
        }
    }

    /// Drops expired or closed connections, trims oldest excess connections
    /// above [`WARM_IDLE_PER_LANE`] after [`EXCESS_IDLE_TIMEOUT`], and returns
    /// the earliest instant the reaper needs to wake next for this lane.
    fn expire(&self, now: Instant) -> Option<Instant> {
        let mut state = self.lock();
        state
            .parked
            .retain(|(conn, since)| *since + IDLE_TIMEOUT > now && !conn.sender.is_closed());
        let excess = state.parked.len().saturating_sub(WARM_IDLE_PER_LANE);
        let trim = state.parked[..excess]
            .iter()
            .take_while(|(_, since)| *since + EXCESS_IDLE_TIMEOUT <= now)
            .count();
        if trim > 0 {
            state.parked.drain(..trim);
        }
        let oldest = state.parked.first().map(|(_, since)| *since)?;
        let life_due = oldest + IDLE_TIMEOUT;
        if state.parked.len() > WARM_IDLE_PER_LANE {
            Some(life_due.min(oldest + EXCESS_IDLE_TIMEOUT))
        } else {
            Some(life_due)
        }
    }

    /// Whether this lane has been evicted.
    fn is_evicted(&self) -> bool {
        self.lock().evicted
    }

    /// Marks this lane evicted and drops every parked connection immediately.
    fn evict(&self) {
        let mut state = self.lock();
        state.evicted = true;
        state.parked.clear();
    }
}

impl Idle {
    fn lock(&self) -> MutexGuard<'_, HashMap<(Origin, Lane), Arc<LanePool>>> {
        // Nothing here leaves the map half changed if a thread panics.
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lane(&self, origin: &Origin, lane: Lane) -> Arc<LanePool> {
        let mut guard = self.lock();
        if let Some(pool) = guard.get(&(origin.clone(), lane)) {
            return Arc::clone(pool);
        }
        let pool = Arc::new(LanePool::default());
        guard.insert((origin.clone(), lane), Arc::clone(&pool));
        pool
    }

    fn evict_lane(&self, lane: Lane) {
        let mut guard = self.lock();
        let keys: Vec<(Origin, Lane)> = guard.keys().filter(|(_, l)| *l == lane).cloned().collect();
        for key in keys {
            if let Some(pool) = guard.remove(&key) {
                pool.evict();
            }
        }
    }

    fn expire(&self, now: Instant) -> Option<Instant> {
        let pools: Vec<Arc<LanePool>> = self.lock().values().cloned().collect();
        pools.into_iter().filter_map(|pool| pool.expire(now)).min()
    }

    fn clear(&self) {
        let pools: Vec<Arc<LanePool>> = self.lock().drain().map(|(_, pool)| pool).collect();
        for pool in pools {
            pool.evict();
        }
    }
}

/// Background reaper for a connector.
///
/// Closes connections idle for [`IDLE_TIMEOUT`], trims excess burst sockets
/// above [`WARM_IDLE_PER_LANE`] after [`EXCESS_IDLE_TIMEOUT`], and closes
/// every idle socket at shutdown.
async fn reap(idle: Arc<Idle>, cancel: CancellationToken) {
    loop {
        let due = idle.expire(Instant::now());
        tokio::select! {
            () = cancel.cancelled() => break,
            () = idle.wake.notified() => {}
            () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {}
        }
    }
    idle.clear();
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    use super::*;

    fn origin(text: &str) -> Result<Origin, Error> {
        Origin::try_from(&text.parse::<Uri>().unwrap())
    }

    #[test]
    fn an_origin_is_http_or_https_with_a_host_and_no_user() {
        // (address, host to resolve, port, `host` header, TLS)
        let table = [
            (
                "https://upstream.example/v1/messages?beta=true",
                "upstream.example",
                443,
                "upstream.example",
                true,
            ),
            (
                "https://upstream.example:443",
                "upstream.example",
                443,
                "upstream.example",
                true,
            ),
            (
                "http://127.0.0.1:8080",
                "127.0.0.1",
                8080,
                "127.0.0.1:8080",
                false,
            ),
            ("http://[::1]:9000", "::1", 9000, "[::1]:9000", false),
            ("https://[::1]", "::1", 443, "[::1]", true),
        ];
        for (address, host, port, header, tls) in table {
            let made = origin(address).unwrap();
            let seen = (made.host(), made.port(), made.authority.to_str().unwrap());
            assert_eq!(seen, (host, port, header), "{address}");
            assert_eq!(made.server_name().is_some(), tls, "{address}");
        }
        let shown = origin("https://upstream.example/v1/messages").unwrap();
        assert_eq!(shown.to_string(), "https://upstream.example");
    }

    #[test]
    fn an_address_that_is_no_origin_is_refused_without_its_text() {
        for (address, refused) in [
            ("ftp://upstream.example", Error::Scheme),
            ("/v1/messages", Error::Scheme),
            ("https://user:secret@upstream.example", Error::UserInfo),
        ] {
            assert_eq!(origin(address), Err(refused), "{address}");
        }
        let named = origin("https://user:secret@upstream.example").unwrap_err();
        assert!(!named.to_string().contains("secret"));
        assert!(!format!("{named:?}").contains("secret"));
    }

    #[test]
    fn limits_come_from_the_proxy_settings() {
        let text = "[proxy]\nupstream_max_sockets = 8\nupstream_max_queue = 0\n\
                    upstream_queue_timeout_ms = 300\nupstream_headers_timeout_ms = 1000\n\
                    upstream_body_timeout_ms = 2000\n";
        let config: tug_config::Config = text.parse().unwrap();
        let limits = Limits::from(config.proxy());
        assert_eq!(
            limits,
            Limits {
                max_sockets: NonZeroU32::new(8).unwrap(),
                max_queue: 0,
                queue_timeout: Duration::from_millis(300),
                headers_timeout: Duration::from_secs(1),
                body_timeout: Duration::from_secs(2),
            }
        );
        let default = Limits::default();
        assert_eq!(default.max_sockets.get(), 256);
        assert_eq!(default.max_queue, 64);
        assert_eq!(default.queue_timeout, Duration::from_secs(5));
        assert_eq!(default.headers_timeout, Duration::from_secs(120));
        assert_eq!(default.body_timeout, Duration::from_secs(120));
    }

    /// A call that failed before its head is told with its cause's own
    /// sentence, and never the name of the cause's variant.
    #[test]
    fn an_unsent_call_says_its_cause_in_words() {
        assert_eq!(
            Unsent::Failed(Cause::ConnectionRefused).to_string(),
            "the upstream call failed before its head: the upstream refused the connection"
        );
        assert_eq!(
            Unsent::QueueFull.to_string(),
            "every upstream connection is busy and the queue is full"
        );
    }

    #[test]
    fn a_connector_needs_a_runtime() {
        let api = origin("https://upstream.example").unwrap();
        let made = Connector::new(
            api,
            Limits::default(),
            TaskTracker::new(),
            CancellationToken::new(),
        );
        assert_eq!(made.err(), Some(Error::NoRuntime));
    }

    /// A connector says where it sends: the origin it was made with, for
    /// the proxy's own relays.
    #[tokio::test]
    async fn a_connector_names_its_origin() {
        let api = origin("https://upstream.example:8443/v1/messages").unwrap();
        let made = Connector::new(
            api.clone(),
            Limits::default(),
            TaskTracker::new(),
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(made.origin(), &api);
        assert_ne!(made.origin(), &origin("https://upstream.example").unwrap());
    }

    /// A connection over an in-memory pipe, its driver on `tasks`, and the
    /// far end of the pipe. No socket, so the paused clock is safe.
    async fn piped(tasks: &TaskTracker, cancel: &CancellationToken) -> (Conn, DuplexStream) {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (sender, stop) = dial::start(near, tasks, cancel).await.unwrap();
        (Conn { sender, stop }, far)
    }

    /// Whether the far end of a pipe has been closed by its connection.
    async fn closed(far: &mut DuplexStream) -> bool {
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), far.read_to_end(&mut rest))
            .await
            .is_ok_and(|read| read.is_ok())
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_is_closed_after_90_seconds() {
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let idle = Arc::new(Idle::default());
        let lane = Lane::Account(AccountId::from(1));
        tasks.spawn(reap(Arc::clone(&idle), cancel.clone()));
        // The sweeper is waiting with nothing to wait for when the first
        // connection is parked, so the park must wake it.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let api = origin("http://127.0.0.1:9").unwrap();
        let pool = idle.lane(&api, lane);
        let (conn, mut far) = piped(&tasks, &cancel).await;
        pool.put(conn, &idle.wake);
        assert_eq!(pool.lock().parked.len(), 1);
        tokio::time::sleep(Duration::from_secs(89)).await;
        assert_eq!(pool.lock().parked.len(), 1);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(pool.lock().parked.len(), 0);
        assert!(
            closed(&mut far).await,
            "the driver stopped and closed the pipe"
        );

        // At shutdown every idle connection is closed and the task ends.
        let (conn, mut far) = piped(&tasks, &cancel).await;
        pool.put(conn, &idle.wake);
        cancel.cancel();
        tasks.close();
        tasks.wait().await;
        assert_eq!(pool.lock().parked.len(), 0);
        assert!(pool.lock().evicted);
        assert!(closed(&mut far).await);
    }

    #[tokio::test(start_paused = true)]
    async fn excess_burst_connections_stay_parked_and_trim_after_short_idle() {
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let idle = Arc::new(Idle::default());
        let lane = Lane::Account(AccountId::from(1));
        tasks.spawn(reap(Arc::clone(&idle), cancel.clone()));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let api = origin("http://127.0.0.1:9").unwrap();
        let pool = idle.lane(&api, lane);
        let mut fars = Vec::new();
        for _ in 0..10 {
            let (conn, far) = piped(&tasks, &cancel).await;
            pool.put(conn, &idle.wake);
            fars.push(far);
        }
        // Burst connections are never dropped synchronously on put.
        assert_eq!(pool.lock().parked.len(), 10);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(pool.lock().parked.len(), 10);
        // After EXCESS_IDLE_TIMEOUT (3s), oldest 6 excess connections are trimmed, keeping 4 warm.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(pool.lock().parked.len(), WARM_IDLE_PER_LANE);
        for far in &mut fars[..6] {
            assert!(closed(far).await, "oldest excess sockets were trimmed");
        }
        for far in &mut fars[6..] {
            assert!(!closed(far).await, "newest warm sockets stay open");
        }
        // After IDLE_TIMEOUT (90s), the remaining 4 warm sockets expire too.
        tokio::time::sleep(Duration::from_secs(90)).await;
        assert_eq!(pool.lock().parked.len(), 0);
        for far in &mut fars[6..] {
            assert!(closed(far).await);
        }
        cancel.cancel();
        tasks.close();
        tasks.wait().await;
    }

    #[tokio::test(start_paused = true)]
    async fn evicting_a_lane_drops_parked_sockets_and_blocks_in_flight_return() {
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let idle = Arc::new(Idle::default());
        let lane_a = Lane::Account(AccountId::from(1));
        let lane_b = Lane::Account(AccountId::from(2));
        let api = origin("http://127.0.0.1:9").unwrap();
        let pool_a = idle.lane(&api, lane_a);
        let pool_b = idle.lane(&api, lane_b);

        let (parked_a, mut parked_a_far) = piped(&tasks, &cancel).await;
        let (in_flight_a, mut in_flight_a_far) = piped(&tasks, &cancel).await;
        let (parked_b, mut parked_b_far) = piped(&tasks, &cancel).await;
        pool_a.put(parked_a, &idle.wake);
        pool_b.put(parked_b, &idle.wake);

        idle.evict_lane(lane_a);
        assert!(closed(&mut parked_a_far).await);
        assert!(!closed(&mut parked_b_far).await);
        assert_eq!(pool_b.lock().parked.len(), 1);

        // An in-flight body finishing after eviction cannot resurrect the evicted pool.
        pool_a.put(in_flight_a, &idle.wake);
        assert_eq!(pool_a.lock().parked.len(), 0);
        assert!(closed(&mut in_flight_a_far).await);
        cancel.cancel();
        tasks.close();
        tasks.wait().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_newest_open_idle_connection_is_taken() {
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let idle = Idle::default();
        let api = origin("http://127.0.0.1:9").unwrap();
        let pool = idle.lane(&api, Lane::Account(AccountId::from(1)));
        let (oldest, mut oldest_far) = piped(&tasks, &cancel).await;
        let (middle, mut middle_far) = piped(&tasks, &cancel).await;
        let (newest, newest_far) = piped(&tasks, &cancel).await;
        pool.put(oldest, &idle.wake);
        pool.put(middle, &idle.wake);
        pool.put(newest, &idle.wake);
        // The newest one's peer closes it, and its driver sees the close.
        drop(newest_far);
        for _ in 0..100 {
            if pool
                .lock()
                .parked
                .last()
                .is_some_and(|(conn, _)| conn.sender.is_closed())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        let taken = pool.take().unwrap();
        assert_eq!(
            pool.lock().parked.len(),
            1,
            "the closed one was dropped on the way"
        );
        drop(taken);
        assert!(closed(&mut middle_far).await, "the middle one was taken");
        assert!(
            !closed(&mut oldest_far).await,
            "the oldest one is still idle"
        );
        assert_eq!(pool.lock().parked.len(), 1);
    }

    /// Waits for the driver of the last parked connection to see it closed.
    async fn last_closes(pool: &LanePool) {
        for _ in 0..100 {
            if pool
                .lock()
                .parked
                .last()
                .is_some_and(|(conn, _)| conn.sender.is_closed())
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the connection never closed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_or_stopped_connection_is_never_parked_and_a_closed_one_is_swept() {
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let idle = Idle::default();
        let api = origin("http://127.0.0.1:9").unwrap();
        let pool = idle.lane(&api, Lane::Account(AccountId::from(1)));

        // Closed by its peer while idle: gone at the next sweep, long before
        // its 90 seconds.
        let (conn, far) = piped(&tasks, &cancel).await;
        pool.put(conn, &idle.wake);
        drop(far);
        last_closes(&pool).await;
        assert_eq!(idle.expire(Instant::now()), None);
        assert_eq!(pool.lock().parked.len(), 0);

        // Closed before its reply's end was handed back.
        let (conn, far) = piped(&tasks, &cancel).await;
        drop(far);
        pool.put(conn, &idle.wake);
        last_closes(&pool).await;
        let (closed_conn, _) = pool.lock().parked.pop().unwrap();
        pool.put(closed_conn, &idle.wake);
        assert_eq!(pool.lock().parked.len(), 0);

        // Stopped by the connector's shutdown.
        let (conn, _far) = piped(&tasks, &cancel).await;
        cancel.cancel();
        pool.put(conn, &idle.wake);
        assert_eq!(pool.lock().parked.len(), 0);
    }

    #[tokio::test]
    async fn a_parked_connection_is_used_once_hyper_says_it_is_ready() {
        // A connection whose first exchange hyper has not finished takes no
        // second request: `send_request` would refuse it as not ready, which
        // reads as a reset. `connection` waits for hyper first.
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let api = origin("http://127.0.0.1:9").unwrap();
        let dialer = Dialer::public().unwrap();
        let net = Connector::with_dialer(
            [api.clone(), api],
            Limits::default(),
            dialer,
            tasks.clone(),
            cancel.clone(),
        )
        .unwrap();
        let get = || {
            http::Request::get("/")
                .header("host", "upstream.example")
                .body(Chunks::default())
                .unwrap()
        };
        let lane = Lane::Account(AccountId::from(1));
        let pool = net.idle.lane(net.origin(), lane);
        let (mut conn, mut far) = piped(&tasks, &cancel).await;
        let first = tokio::spawn(conn.sender.send_request(get()));
        pool.put(conn, &net.idle.wake);
        let upstream = tokio::spawn(async move {
            for _ in 0..2 {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(far.read_u8().await.unwrap());
                }
                far.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                    .await
                    .unwrap();
            }
        });
        let mut conn = net
            .connection(net.origin(), lane, &pool, None)
            .await
            .unwrap();
        let second = conn.sender.send_request(get()).await;
        assert_eq!(second.unwrap().status(), 200);
        assert_eq!(first.await.unwrap().unwrap().status(), 200);
        upstream.await.unwrap();
        cancel.cancel();
    }
}
