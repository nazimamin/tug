//! Proxy listener settings, TCP socket setup, and connection accept loop.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{AccountId, Core, SessionId};

use crate::authority::Authority;
use crate::conn;
use crate::error::Error;
use crate::request_log::{RequestLogSettings, RequestLogger};

/// How long the loop waits after an accept fails, so that a burst of
/// `EMFILE` does not spin it.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

/// Plain startup settings for [`Proxy::bind`].
///
/// Values are copied from configuration when the proxy starts and take effect
/// on restart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Settings {
    /// Socket address to bind (`proxy.host` and `proxy.port`).
    pub listen: SocketAddr,
    /// When `true`, intercepted TLS tunnels advertise HTTP/1.1 alone via ALPN
    /// (`proxy.http1_only`). The [`Authority`] certificate chain itself is
    /// unchanged.
    pub http1_only: bool,
    /// Maximum buffered request body size in bytes (`proxy.max_body_bytes`),
    /// or `None` for unlimited.
    pub max_body_bytes: Option<NonZeroU64>,
    /// Allows pass-through tunnels and plain forwards to target loopback
    /// addresses (`test.allow_loopback`).
    pub allow_loopback: bool,
    /// Refuses pass-through tunnels and plain forwards targeting hosts outside
    /// loopback before invoking DNS, so test proxies never resolve or dial
    /// external hosts.
    pub loopback_only: bool,
    /// Opt-in per-request file logging (`--log-to DIR` or `proxy.log_*`).
    pub request_log: RequestLogSettings,
}

/// Listening proxy server that accepts client connections and spawns tracked
/// tasks for every connection, tunnel, and HTTP/2 stream.
///
/// # Concurrency and shutdown
///
/// Every accepted connection, pass-through tunnel, and HTTP/2 stream runs on
/// the [`TaskTracker`] supplied to [`Proxy::bind`]. HTTP/1.1 requests execute
/// inline on their connection task with no extra task per request.
///
/// Shutdown is two-phase:
///
/// - Cancelling `stop` stops accepting new connections, lets in-flight
///   HTTP/1.1 replies finish, sends HTTP/2 `GOAWAY` while finishing active
///   streams, and closes idle connections and pass-through tunnels.
/// - Cancelling `cut` drops every remaining connection, tunnel, and stream
///   immediately, reporting in-flight pooled requests as client disconnects.
///
/// ```no_run
/// # async fn example(proxy: tug_proxy::Proxy, tasks: tokio_util::task::TaskTracker,
/// #     stop: tokio_util::sync::CancellationToken, cut: tokio_util::sync::CancellationToken) {
/// use std::time::Duration;
///
/// tasks.spawn(proxy.run());
/// // On graceful shutdown:
/// stop.cancel();
/// tasks.close();
/// if tokio::time::timeout(Duration::from_secs(2), tasks.wait()).await.is_err() {
///     cut.cancel();
///     tasks.wait().await;
/// }
/// # }
/// ```
pub struct Proxy {
    listener: TcpListener,
    shared: Arc<Shared>,
}

/// What every connection shares.
pub(crate) struct Shared {
    pub(crate) core: Core,
    /// The address the socket is bound to, which the browser guard accepts
    /// as a `Host` when it is not a wildcard, and whose port a tunnel may not
    /// reach.
    pub(crate) listen: SocketAddr,
    pub(crate) max_body_bytes: Option<NonZeroU64>,
    /// TLS inside an intercepted tunnel: `h2` and `http/1.1`, or `http/1.1`
    /// alone under `proxy.http1_only`.
    pub(crate) intercept: TlsAcceptor,
    /// TLS inside a tunnel to the self-test host: `http/1.1` alone.
    pub(crate) self_test: TlsAcceptor,
    /// Hostnames covered by the loaded MITM leaf certificate.
    pub(crate) cert_hosts: Vec<String>,
    /// Destination policy flags for pass-through tunnels and forwarded
    /// requests (`test.allow_loopback` and `testing = true` loopback-only).
    pub(crate) policy_scope: crate::policy::Scope,
    /// Bounds concurrent CPU-bound body checks offloaded to Tokio's blocking
    /// pool so a large burst does not spawn dozens of extra OS threads.
    pub(crate) check_slots: Arc<Semaphore>,
    /// Where every task the proxy spawns goes: each connection, each tunnel,
    /// and each HTTP/2 stream.
    pub(crate) tasks: TaskTracker,
    /// Stops accepting new connections, lets in-flight replies finish, and
    /// closes idle connections and tunnels.
    pub(crate) stop: CancellationToken,
    /// Drop every connection, tunnel and request at once.
    pub(crate) cut: CancellationToken,
    /// Opt-in per-request file logger (`--log-to DIR`), when enabled.
    pub(crate) logger: Option<Arc<RequestLogger>>,
    /// Short-lived pooled WebSocket account handoff hints (`session -> target
    /// account`) linking a `previous_response_not_found` close on WS #1 to the
    /// immediate WS #2 reconnect so per-minute RPM pauses do not stall the
    /// detoured turn.
    pub(crate) ws_handoffs: Arc<WsHandoffs>,
}

const WS_HANDOFF_TTL: Duration = Duration::from_secs(10);
const WS_HANDOFF_MAX: usize = 32;

struct WsHandoffEntry {
    session: Option<SessionId>,
    account: AccountId,
    expires_at: Instant,
}

/// Bounded short-lived handoff table pairing an incremental WebSocket reset
/// with the client's immediate reconnect.
#[derive(Default)]
pub(crate) struct WsHandoffs {
    entries: Mutex<VecDeque<WsHandoffEntry>>,
}

impl WsHandoffs {
    pub(crate) fn record(&self, session: Option<SessionId>, account: AccountId) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|e| e.expires_at > now && e.session != session);
        if guard.len() >= WS_HANDOFF_MAX {
            guard.pop_front();
        }
        guard.push_back(WsHandoffEntry {
            session,
            account,
            expires_at: now + WS_HANDOFF_TTL,
        });
    }

    pub(crate) fn take(&self, session: Option<&SessionId>) -> Option<AccountId> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|e| e.expires_at > now);
        let pos = guard.iter().position(|e| e.session.as_ref() == session)?;
        guard.remove(pos).map(|e| e.account)
    }
}

impl Proxy {
    /// Binds the proxy TCP listener on `settings.listen` inside a Tokio runtime.
    ///
    /// Spawned connections run on `tasks`, drain gracefully when `stop` is
    /// cancelled, and abort immediately when `cut` is cancelled.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Listen`] if the socket cannot be bound (for example,
    /// when the port is already in use).
    pub async fn bind(
        core: Core,
        settings: Settings,
        authority: Authority,
        tasks: TaskTracker,
        stop: CancellationToken,
        cut: CancellationToken,
    ) -> Result<Proxy, Error> {
        let Settings {
            listen,
            http1_only,
            max_body_bytes,
            allow_loopback,
            loopback_only,
            request_log,
        } = settings;
        let failed = |source| Error::Listen {
            address: listen,
            source,
        };
        let listener = bind_listener(listen).map_err(failed)?;
        let bound = listener.local_addr().map_err(failed)?;
        let check_limit = std::thread::available_parallelism()
            .map_or(4, NonZeroUsize::get)
            .clamp(4, 16);
        let logger = RequestLogger::start(&request_log, &tasks, &stop, &cut);
        let shared = Shared {
            core,
            listen: bound,
            max_body_bytes,
            intercept: TlsAcceptor::from(authority.offering(http1_only)),
            self_test: TlsAcceptor::from(authority.offering(true)),
            cert_hosts: authority.hosts().to_vec(),
            policy_scope: crate::policy::Scope {
                allow_loopback,
                loopback_only,
            },
            check_slots: Arc::new(Semaphore::new(check_limit)),
            tasks,
            stop,
            cut,
            logger,
            ws_handoffs: Arc::new(WsHandoffs::default()),
        };
        Ok(Proxy {
            listener,
            shared: Arc::new(shared),
        })
    }

    /// Returns the bound local socket address, including the OS-assigned port
    /// when `settings.listen` requested port `0`.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.shared.listen
    }

    /// Runs the accept loop until `stop` is cancelled, spawning a task on
    /// `tasks` for each accepted connection.
    ///
    /// Transient accept errors are logged and followed by a 50 ms backoff so
    /// descriptor exhaustion (`EMFILE`) does not spin the CPU.
    pub async fn run(self) {
        loop {
            let accepted = tokio::select! {
                () = self.shared.stop.cancelled() => break,
                accepted = self.listener.accept() => accepted,
            };
            match accepted {
                Ok((stream, peer)) => self.serve(stream, peer),
                Err(error) if self.paused(&error).await => {}
                Err(_) => break,
            }
        }
    }

    /// Logs a failed accept and waits [`ACCEPT_PAUSE`]: whether to go on,
    /// which is no once `stop` fires.
    async fn paused(&self, error: &io::Error) -> bool {
        tracing::warn!(%error, "the proxy could not accept a connection");
        tokio::select! {
            () = self.shared.stop.cancelled() => false,
            () = tokio::time::sleep(ACCEPT_PAUSE) => true,
        }
    }

    /// Serves one connection on a task of its own.
    fn serve(&self, stream: TcpStream, peer: SocketAddr) {
        // A relayed stream is written chunk by chunk as each event comes;
        // Nagle's delay would hold an event back.
        let _ = stream.set_nodelay(true);
        let connection = conn::serve(stream, peer, Arc::clone(&self.shared));
        self.shared.tasks.spawn(connection);
    }
}

/// Caps `SO_RCVBUF` on macOS loopback listeners before `listen()` so XNU TCP
/// auto-tuning does not grow per-connection loopback receive windows past a
/// megabyte. Concurrent local bursts would otherwise overflow `lo0` and TCP
/// reassembly queues, stalling accepted sockets for macOS's 200 ms+ retransmit
/// floor. At 256 KiB on loopback RTT, each connection still sustains gigabytes
/// per second while preventing queue drops.
#[cfg(target_os = "macos")]
const MACOS_LOOPBACK_RCVBUF: u32 = 256 * 1024;

/// Creates and configures the proxy's TCP socket with `SO_REUSEADDR` and, on
/// macOS loopback, a bounded `SO_RCVBUF` inherited by accepted sockets at
/// SYN-ACK time.
fn configure_listener(listen: SocketAddr) -> io::Result<TcpSocket> {
    let socket = match listen {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    #[cfg(target_os = "macos")]
    if listen.ip().is_loopback() {
        let _ = socket.set_recv_buffer_size(MACOS_LOOPBACK_RCVBUF);
    }
    Ok(socket)
}

/// Binds the proxy's TCP listener with a 1024-entry accept backlog.
fn bind_listener(listen: SocketAddr) -> io::Result<TcpListener> {
    let socket = configure_listener(listen)?;
    socket.bind(listen)?;
    socket.listen(1024)
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("listen", &self.shared.listen)
            .field("max_body_bytes", &self.shared.max_body_bytes)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[tokio::test]
    async fn loopback_listener_binds_with_reuseaddr_and_bounded_macos_rcvbuf() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let socket = configure_listener(addr).unwrap();
        assert!(socket.reuseaddr().unwrap());
        #[cfg(target_os = "macos")]
        assert_eq!(socket.recv_buffer_size().unwrap(), MACOS_LOOPBACK_RCVBUF);

        let listener = bind_listener(addr).unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        assert_ne!(listener.local_addr().unwrap().port(), 0);

        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 0));
        let v6_socket = configure_listener(v6).unwrap();
        assert!(v6_socket.reuseaddr().unwrap());
        #[cfg(target_os = "macos")]
        assert_eq!(v6_socket.recv_buffer_size().unwrap(), MACOS_LOOPBACK_RCVBUF);
    }
}
