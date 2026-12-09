//! Unix-socket control API listener and HTTP/1.1 connection lifecycle.
//!
//! The accept loop and every accepted connection run as tracked tasks on the
//! caller's `TaskTracker`. When `stop` is cancelled, the accept loop closes
//! the listener and removes the socket file. Idle connections close
//! immediately, while connections with an in-flight response receive a 2-second
//! grace window before being dropped. Mutations already queued in `Core` still
//! complete even if the client disconnects before receiving the reply.

use std::future::poll_fn;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::Core;
use tug_store::StoreReader;

use crate::error::Error;
use crate::map::{self, server::ProxyFacts};
use crate::routes::{self, Api};
use crate::socket;

/// Grace period for an in-flight HTTP reply after `stop` is cancelled.
const GRACE: Duration = Duration::from_secs(2);
/// Maximum wait for request headers on a new or kept-alive connection.
///
/// Hyper applies this timer while waiting for the next request head, so it
/// also bounds idle keep-alive connections.
const HEAD_WAIT: Duration = Duration::from_secs(30);
/// Backoff after a failed `accept` call so `EMFILE` bursts do not spin.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);
/// Maximum unread client body bytes discarded after sending a final reply.
///
/// Set to 16 times the 64 KiB route body cap so clients still uploading a
/// rejected body can read the error response without hitting `ECONNRESET`.
const DRAIN_MAX: usize = 1024 * 1024;
/// Maximum time spent waiting for a client to close its side after a reply.
///
/// Local API clients read the reply and close within milliseconds. Any peer
/// that stays open past a second is dropped.
const DRAIN_WAIT: Duration = Duration::from_secs(1);

/// Listener metadata reported by `GET /v1/server` that `Core` does not own.
///
/// Populated by the server wiring once the proxy and optional TCP control
/// listener have bound their addresses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Facts {
    /// Bound address of the data-plane proxy listener, including the chosen
    /// port when configured with port `0`.
    pub proxy: SocketAddr,
    /// Path to the local MITM certificate authority (`ca.pem`).
    pub authority_certificate: PathBuf,
    /// Timestamp from which a future startup renews the CA certificate chain.
    pub authority_renews_from: SystemTime,
    /// Base URL (`http://<host>:<port>`) of the optional TCP control listener,
    /// when enabled.
    pub control_url: Option<String>,
}

impl Facts {
    /// Converts listener metadata into [`ProxyFacts`], verifying that the CA
    /// certificate path is valid UTF-8.
    pub(crate) fn into_proxy_facts(self) -> Result<ProxyFacts, Error> {
        let Some(certificate) = self.authority_certificate.to_str() else {
            return Err(Error::CertificatePath {
                path: self.authority_certificate,
            });
        };
        Ok(ProxyFacts {
            address: self.proxy,
            authority_certificate: certificate.to_owned(),
            authority_renews_from: map::system_time(self.authority_renews_from),
            control_url: self.control_url,
        })
    }
}

/// Binds an owner-only Unix socket at `socket` and serves `/v1/*` until `stop`
/// is cancelled.
///
/// Returns as soon as the socket is bound and listening. The accept loop and
/// each accepted connection are spawned onto `tasks`. When `stop` fires, the
/// accept loop stops taking connections and removes the socket file.
///
/// The parent directory must disallow group and world access (`0700`). Any
/// existing file at `socket` causes [`Error::Bind`] rather than being
/// overwritten. History routes return empty results because no `StoreReader`
/// is attached. Use [`start_with_reader`] when persisted session and usage
/// history should be queried.
///
/// # Errors
///
/// - [`Error::CertificatePath`] if `facts.authority_certificate` is not valid
///   UTF-8.
/// - [`Error::PathTooLong`] if `socket` exceeds the OS Unix socket path limit.
/// - [`Error::Folder`] or [`Error::FolderOpen`] if the parent directory is
///   missing, unreadable, or accessible to non-owners.
/// - [`Error::Bind`] or [`Error::Permissions`] if binding the socket or
///   setting mode `0600` fails.
pub async fn start(
    core: Core,
    facts: Facts,
    socket: &Path,
    tasks: TaskTracker,
    stop: CancellationToken,
) -> Result<(), Error> {
    start_with_reader(core, None, facts, socket, tasks, stop).await
}

/// Binds the Unix-socket control API with an optional read-only [`StoreReader`]
/// for persisted history routes.
///
/// Enables SQLite-backed queries for `GET /v1/sessions/{id}`,
/// `GET /v1/sessions/{id}/timeline`, and `GET /v1/usage`.
///
/// Callers must cancel `stop`, close `tasks`, and wait for `tasks.wait()` to
/// finish before closing the owning `Store`, so SQLite's closing WAL truncate
/// checkpoint runs with no active readers.
///
/// # Errors
///
/// Returns the same errors as [`start`].
pub async fn start_with_reader(
    core: Core,
    reader: Option<Arc<StoreReader>>,
    facts: Facts,
    socket: &Path,
    tasks: TaskTracker,
    stop: CancellationToken,
) -> Result<(), Error> {
    let proxy = facts.into_proxy_facts()?;
    let listener = socket::bind(socket)?;
    let router = routes::router(Api {
        core,
        reader,
        proxy: Arc::new(proxy),
        tasks: tasks.clone(),
        stop: stop.clone(),
        sse_limit: None,
    });
    let accepting = accept(listener, router, socket.to_owned(), tasks.clone(), stop);
    tasks.spawn(accepting);
    Ok(())
}

/// Accepts Unix connections until `stop` fires, then closes the listener and
/// removes the socket file.
async fn accept(
    listener: UnixListener,
    router: Router,
    path: PathBuf,
    tasks: TaskTracker,
    stop: CancellationToken,
) {
    loop {
        // `accept` is cancel-safe. `stop` is polled first so no new connection
        // is accepted once shutdown begins.
        let accepted = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => {
                let service = TowerToHyperService::new(router.clone());
                tasks.spawn(serve_http1_connection(
                    stream,
                    service,
                    stop.clone(),
                    "an API connection",
                ));
            }
            Err(error) if pause_after_accept_error("the API", &error, &stop).await => {}
            Err(_) => break,
        }
    }
    drop(listener);
    socket::remove(&path);
}

/// Logs an accept error and pauses briefly unless `stop` fires first.
pub(crate) async fn pause_after_accept_error(
    listener: &str,
    error: &std::io::Error,
    stop: &CancellationToken,
) -> bool {
    tracing::warn!(%error, "{listener} could not accept a connection");
    tokio::select! {
        () = stop.cancelled() => false,
        () = tokio::time::sleep(ACCEPT_PAUSE) => true,
    }
}

/// Serves one HTTP/1.1 connection until EOF, error, or graceful shutdown
/// timeout, then drains unread client bytes.
pub(crate) async fn serve_http1_connection<IO, S>(
    stream: IO,
    service: S,
    stop: CancellationToken,
    label: &str,
) where
    IO: AsyncRead + AsyncWrite + Unpin,
    S: hyper::service::HttpService<Incoming, ResBody = Body> + Unpin,
    S::Future: Unpin,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_WAIT);
    // Let `drain_connection` manage the half-close after the final response.
    let mut connection = builder.serve_connection(TokioIo::new(stream), service);
    match run_connection(&mut connection, &stop).await {
        Some(Ok(())) => drain_connection(connection.into_parts().io.into_inner(), &stop).await,
        // A client disconnecting early ends the connection with an error. That
        // is expected client behavior, not a server fault.
        Some(Err(error)) => tracing::debug!(%error, "{label} ended with an error"),
        None => tracing::debug!("{label} was dropped with its reply in hand"),
    }
}

/// Polls `connection` until completion or shutdown, giving in-flight replies up
/// to [`GRACE`] after `stop` is cancelled.
async fn run_connection<IO, S>(
    connection: &mut http1::Connection<TokioIo<IO>, S>,
    stop: &CancellationToken,
) -> Option<hyper::Result<()>>
where
    IO: AsyncRead + AsyncWrite + Unpin,
    S: hyper::service::HttpService<Incoming, ResBody = Body> + Unpin,
    S::Future: Unpin,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // Poll by reference so cancelling the select branch leaves the connection
    // intact for `graceful_shutdown`.
    tokio::select! {
        ended = poll_fn(|cx| connection.poll_without_shutdown(cx)) => Some(ended),
        () = stop.cancelled() => {
            // HTTP/1.1 closes idle connections immediately and finishes any
            // response currently being written.
            std::pin::Pin::new(&mut *connection).graceful_shutdown();
            let finished = poll_fn(|cx| connection.poll_without_shutdown(cx));
            tokio::time::timeout(GRACE, finished).await.ok()
        }
    }
}

/// Half-closes the write side and discards bounded unread request bytes so
/// clients can read early error replies cleanly on Linux.
///
/// When a route rejects an oversized body or unknown path without reading the
/// request body, closing a socket with unread bytes in the kernel buffer
/// causes Linux to send `ECONNRESET`, which can hide the error response from
/// the client. Draining up to [`DRAIN_MAX`] bytes for at most [`DRAIN_WAIT`]
/// avoids that reset for normal clients while keeping shutdown bounded.
async fn drain_connection<IO: AsyncRead + AsyncWrite + Unpin>(
    mut stream: IO,
    stop: &CancellationToken,
) {
    if stream.shutdown().await.is_err() {
        return;
    }
    let mut buffer = vec![0; 16 * 1024];
    let mut taken = 0;
    let taking = async {
        while taken < DRAIN_MAX {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => taken += read,
            }
        }
    };
    tokio::select! {
        () = taking => {}
        () = tokio::time::sleep(DRAIN_WAIT) => {}
        () = stop.cancelled() => {}
    }
}
