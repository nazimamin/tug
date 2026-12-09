//! The listener a browser sign-in waits on, for the browser's return to
//! `http://localhost:<port>/callback`.
//!
//! Tug binds `127.0.0.1` on a port the system chooses and `[::1]` at the same
//! port, so that no other program can take the IPv6 side of `localhost`. It
//! reads a request's head and no body, hands the request line's target to its
//! sign-in, and writes the page the sign-in answers with, one of the providers
//! crate's, in HTTP/1.1, then closes the connection. A request line with an
//! unreadable or unparsable target is answered with [`CALLBACK_BAD_REQUEST`].
//! A head has two seconds to arrive, 64 connections are read at a time, and
//! when all 64 places are held the oldest that has sent nothing is dropped to
//! make room, so silent connections cannot keep the browser's return waiting.
//! Each connection is a task of the core's tracker. The listener closes when
//! its token is cancelled: when its sign-in stops waiting, and at the core's
//! stop.
//!
//! Every process on this machine and every page open in a browser here can
//! reach the port, and nothing off the machine can. None can settle the
//! sign-in without its state, which the sign-in checks first.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http::Uri;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_providers::{CALLBACK_BAD_REQUEST, CallbackPage};

/// How long a request's head may take to arrive.
const HEAD_WAIT: Duration = Duration::from_secs(2);
/// How many connections are read at once. When all are held, the oldest that
/// has sent nothing is dropped to make room.
const PLACES: usize = 64;
/// How many ports the bind tries before it gives up, when another program holds
/// the IPv6 loopback at the port the system chose.
const PORT_TRIES: usize = 8;
/// The longest head read. A browser's return is a request line with a code
/// and a state, and a few headers.
const HEAD_MAX: usize = 16 * 1024;
/// How long a failed accept waits before the next, as when the process is
/// out of file handles.
const ACCEPT_PAUSE: Duration = Duration::from_millis(10);

#[cfg(test)]
thread_local! {
    /// The error the next bind on this thread meets instead of binding. A
    /// test sets it to see a sign-in whose listener cannot be bound, since
    /// nothing a test can do makes the system refuse a port it chooses on
    /// `127.0.0.1`. A paused clock runs every task on the test's thread.
    pub(crate) static FAIL_NEXT_BIND: std::cell::Cell<Option<io::ErrorKind>> =
        const { std::cell::Cell::new(None) };
}

/// A listener bound for one sign-in: `127.0.0.1` and, where the machine has
/// one, `[::1]`, at one port.
#[derive(Debug)]
pub(crate) struct Listener {
    listeners: Vec<TcpListener>,
    address: SocketAddr,
}

impl Listener {
    /// Binds `127.0.0.1` on a port the system chooses, and `[::1]` at the same
    /// port, so that no other program can hold either loopback address there
    /// and read the browser's return to `localhost`.
    ///
    /// # Errors
    ///
    /// The system's error when `127.0.0.1` cannot be bound, and `AddrInUse`
    /// when another program held `[::1]` at each of eight ports.
    pub(crate) async fn bind() -> io::Result<Listener> {
        #[cfg(test)]
        if let Some(kind) = FAIL_NEXT_BIND.take() {
            return Err(kind.into());
        }
        bind_with(|port| bind_one(SocketAddr::from((Ipv6Addr::LOCALHOST, port))))
    }

    /// Binds `127.0.0.1` and `[::1]` on a fixed `port` (for providers whose
    /// OAuth redirect URI registers an exact loopback port, such as Codex port
    /// 1455). Returns `AddrInUse` if either loopback address is occupied so the
    /// sign-in falls back cleanly to redirect-URL paste.
    ///
    /// # Errors
    ///
    /// The system's error when `127.0.0.1:port` cannot be bound, or `AddrInUse`
    /// when `[::1]:port` is held by another program.
    pub(crate) async fn bind_port(port: u16) -> io::Result<Listener> {
        #[cfg(test)]
        if let Some(kind) = FAIL_NEXT_BIND.take() {
            return Err(kind.into());
        }
        let v4 = bind_one(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        let address = v4.local_addr()?;
        match bind_one(SocketAddr::from((Ipv6Addr::LOCALHOST, address.port()))) {
            Ok(v6) => Ok(Listener {
                listeners: vec![v4, v6],
                address,
            }),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => Err(error),
            Err(error) => {
                tracing::debug!(kind = ?error.kind(), "a fixed-port sign-in listens on 127.0.0.1 alone, as the IPv6 loopback cannot be bound");
                Ok(Listener {
                    listeners: vec![v4],
                    address,
                })
            }
        }
    }

    /// Where it is bound: `127.0.0.1` and the port of both addresses.
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    /// Serves requests on each address as tasks of `tasks` until `close` is
    /// cancelled, and answers each with the page `answer` gives for its
    /// target, the path and query of its request line. The two addresses
    /// share the places of [`PLACES`].
    pub(crate) fn serve(
        self,
        tasks: &TaskTracker,
        close: CancellationToken,
        answer: impl Fn(&str) -> CallbackPage + Send + Sync + 'static,
    ) {
        let answer = Arc::new(answer);
        let places = Arc::new(Places::default());
        for listener in self.listeners {
            tasks.spawn(accept(
                listener,
                tasks.clone(),
                close.clone(),
                Arc::clone(&answer),
                Arc::clone(&places),
            ));
        }
    }
}

/// Binds `127.0.0.1` on a port the system chooses, then the IPv6 loopback at
/// that port with `v6`. When `v6` finds the port taken, the pair is let go
/// and another port tried, [`PORT_TRIES`] times in all. Any other failure of
/// `v6` means the machine has no IPv6 loopback, and `127.0.0.1` alone is
/// enough.
fn bind_with(mut v6: impl FnMut(u16) -> io::Result<TcpListener>) -> io::Result<Listener> {
    for _ in 0..PORT_TRIES {
        let v4 = bind_one(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let address = v4.local_addr()?;
        match v6(address.port()) {
            Ok(v6) => {
                return Ok(Listener {
                    listeners: vec![v4, v6],
                    address,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
            Err(error) => {
                tracing::debug!(kind = ?error.kind(), "a sign-in listens on 127.0.0.1 alone, as the IPv6 loopback cannot be bound");
                return Ok(Listener {
                    listeners: vec![v4],
                    address,
                });
            }
        }
    }
    Err(io::ErrorKind::AddrInUse.into())
}

/// A listener on `address`, made with no wait: the address is a number,
/// so nothing is looked up.
fn bind_one(address: SocketAddr) -> io::Result<TcpListener> {
    let listener = std::net::TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// The connections being read, oldest first, which both addresses share.
#[derive(Default)]
struct Places {
    held: Mutex<VecDeque<Place>>,
    /// Told when a connection lets go of its place.
    freed: Notify,
    /// Numbers the connections.
    count: AtomicU64,
}

/// One connection's place: whether it has sent a byte, and what drops it.
struct Place {
    number: u64,
    spoke: Arc<AtomicBool>,
    drop: CancellationToken,
}

/// What a connection holds while it is read: its number, its flag, and the
/// token that drops it. Dropped, it lets go of the place.
struct Held {
    places: Arc<Places>,
    number: u64,
    spoke: Arc<AtomicBool>,
    drop: CancellationToken,
}

impl Places {
    /// A place for a new connection, once there is one: at once while fewer
    /// than [`PLACES`] are held, else by dropping the oldest connection that
    /// has sent nothing, else when one lets go. `None` once `close` is
    /// cancelled.
    async fn take(self: &Arc<Self>, close: &CancellationToken) -> Option<Held> {
        loop {
            let freed = self.freed.notified();
            if let Some(held) = self.room() {
                return Some(held);
            }
            close.run_until_cancelled(freed).await?;
        }
    }

    /// A place, when one is free or a silent connection gives up its own.
    fn room(self: &Arc<Self>) -> Option<Held> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.len() >= PLACES {
            let silent = held
                .iter()
                .position(|place| !place.spoke.load(Ordering::Relaxed))?;
            if let Some(dropped) = held.remove(silent) {
                dropped.drop.cancel();
            }
        }
        let number = self.count.fetch_add(1, Ordering::Relaxed);
        let (spoke, drop) = (Arc::new(AtomicBool::new(false)), CancellationToken::new());
        held.push_back(Place {
            number,
            spoke: Arc::clone(&spoke),
            drop: drop.clone(),
        });
        Some(Held {
            places: Arc::clone(self),
            number,
            spoke,
            drop,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = self
            .places
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.retain(|place| place.number != self.number);
        drop(held);
        self.places.freed.notify_waiters();
    }
}

/// Takes connections until `close` is cancelled, each once it has a place,
/// and then drops the listener, which frees the port.
async fn accept<F>(
    listener: TcpListener,
    tasks: TaskTracker,
    close: CancellationToken,
    answer: Arc<F>,
    places: Arc<Places>,
) where
    F: Fn(&str) -> CallbackPage + Send + Sync + 'static,
{
    while let Some(stream) = next(&listener, &close).await {
        let Some(held) = places.take(&close).await else {
            break;
        };
        tasks.spawn(connection(stream, close.clone(), Arc::clone(&answer), held));
    }
}

/// The next connection, or `None` once `close` is cancelled. A failed
/// accept, as when the process is out of file handles, waits a moment
/// before the next.
async fn next(listener: &TcpListener, close: &CancellationToken) -> Option<TcpStream> {
    loop {
        match close.run_until_cancelled(listener.accept()).await? {
            Ok((stream, _)) => return Some(stream),
            Err(error) => {
                tracing::debug!(kind = ?error.kind(), "a sign-in's listener could not accept a connection");
                close
                    .run_until_cancelled(tokio::time::sleep(ACCEPT_PAUSE))
                    .await?;
            }
        }
    }
}

/// One connection: its head, read until the listener closes, the connection
/// is dropped to make room, or two seconds pass, then one answer, and the
/// close. A connection that closes before its head, or takes too long, gets
/// no answer. Once the head is read the answer is written whatever closes
/// meanwhile: it may carry the code's redirect.
async fn connection<F>(mut stream: TcpStream, close: CancellationToken, answer: Arc<F>, held: Held)
where
    F: Fn(&str) -> CallbackPage + Send + Sync + 'static,
{
    let head = tokio::select! {
        biased;
        () = close.cancelled() => return,
        () = held.drop.cancelled() => return,
        head = tokio::time::timeout(HEAD_WAIT, read_head(&mut stream, &held.spoke)) => head,
    };
    let page = match head {
        Ok(Ok(head)) => match head.as_deref().and_then(target) {
            Some(target) => answer(&target),
            None => CALLBACK_BAD_REQUEST,
        },
        Ok(Err(_)) | Err(_) => return,
    };
    let _ = tokio::time::timeout(HEAD_WAIT, write(&mut stream, page)).await;
}

/// The request's head, up to and with its blank line, or `None` when it
/// passes [`HEAD_MAX`] first. `spoke` is set at the first byte.
async fn read_head(stream: &mut TcpStream, spoke: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        spoke.store(true, Ordering::Relaxed);
        head.extend_from_slice(chunk.get(..read).unwrap_or_default());
        let ended = head.windows(4).any(|end| end == b"\r\n\r\n")
            || head.windows(2).any(|end| end == b"\n\n");
        if ended {
            return Ok(Some(head));
        }
        if head.len() > HEAD_MAX {
            return Ok(None);
        }
    }
}

/// The path and query of the target of `head`'s request line, or `None` when
/// the line is not `<method> <target> HTTP/1.<n>` or its target is not a valid
/// URI. A target in absolute form returns its path and query.
fn target(head: &[u8]) -> Option<String> {
    let line = head.split(|byte| *byte == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut parts = line.split(' ');
    let (_method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let uri = target.parse::<Uri>().ok()?;
    Some(
        uri.path_and_query()
            .map_or_else(String::new, |path| path.as_str().to_owned()),
    )
}

/// Writes `page` with its length, says the connection closes, and closes
/// it.
async fn write(stream: &mut TcpStream, page: CallbackPage) -> io::Result<()> {
    let status = page.status();
    let mut answer = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_str(),
        status.canonical_reason().unwrap_or_default()
    );
    for (name, value) in page.headers() {
        answer.push_str(&format!("{name}: {value}\r\n"));
    }
    answer.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        page.body().len()
    ));
    answer.push_str(page.body());
    stream.write_all(answer.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use tug_providers::CALLBACK_NOT_FOUND;

    use super::*;
    use crate::testing::{SECOND, freeze, real_pause, within};

    /// Whether `stream` has had nothing to read: no answer, and no close.
    fn quiet(stream: &TcpStream) -> bool {
        let mut byte = [0; 1];
        matches!(stream.try_read(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    }

    /// Everything `stream` reads until it is closed.
    async fn rest(stream: &mut TcpStream) -> String {
        let mut answer = Vec::new();
        within(stream.read_to_end(&mut answer)).await.unwrap();
        String::from_utf8(answer).unwrap()
    }

    /// Starts a listener that answers every target with a 404, as a test's
    /// sign-in would answer a stray request.
    async fn serving() -> (TaskTracker, CancellationToken, SocketAddr) {
        let (tasks, close) = (TaskTracker::new(), CancellationToken::new());
        let listener = Listener::bind().await.unwrap();
        let address = listener.address();
        listener.serve(&tasks, close.clone(), |_| CALLBACK_NOT_FOUND);
        (tasks, close, address)
    }

    /// Lets the listener's tasks run, with the clock where it is.
    async fn settle() {
        for _ in 0..5 {
            real_pause().await;
        }
    }

    /// Connections that send nothing do not keep one that sends its head
    /// waiting. A hundred silent connections are opened first, and the one
    /// that speaks is answered without the clock moving: the listener reads
    /// 64 heads at once, and when all 64 places are held it drops the oldest
    /// connection that has sent nothing. A connection that has sent part of its
    /// head keeps its place. A head has two seconds, and a connection that
    /// sends none in that time is closed with no answer. The port is freed when
    /// the listener closes.
    #[tokio::test(start_paused = true)]
    async fn silent_connections_make_room_for_one_that_sends_its_head() {
        let _frozen = freeze();
        let (tasks, close, address) = serving().await;
        let mut started = within(TcpStream::connect(address)).await.unwrap();
        within(started.write_all(b"GET /callback?code="))
            .await
            .unwrap();
        settle().await;
        let mut silent = Vec::new();
        for _ in 0..100 {
            silent.push(within(TcpStream::connect(address)).await.unwrap());
        }
        settle().await;
        let mut speaking = within(TcpStream::connect(address)).await.unwrap();
        within(speaking.write_all(b"GET /favicon.ico HTTP/1.1\r\n\r\n"))
            .await
            .unwrap();
        let answer = rest(&mut speaking).await;
        assert!(answer.starts_with("HTTP/1.1 404 Not Found\r\n"), "{answer}");
        assert!(
            quiet(&started),
            "the connection that had begun its head lost its place"
        );
        assert_eq!(
            rest(&mut silent[0]).await,
            "",
            "the oldest silent one is dropped"
        );

        tokio::time::advance(SECOND).await;
        settle().await;
        assert!(quiet(&started), "closed at one second");
        tokio::time::advance(SECOND).await;
        assert_eq!(rest(&mut started).await, "", "closed with no answer");
        for stream in silent.iter_mut().skip(40) {
            assert_eq!(rest(stream).await, "", "closed with no answer");
        }

        close.cancel();
        tasks.close();
        within(tasks.wait()).await;
        assert!(TcpStream::connect(address).await.is_err());
    }

    /// Whether this machine has an IPv6 loopback.
    fn has_ipv6() -> bool {
        std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok()
    }

    /// The listener holds both loopback addresses at its port, so no other
    /// program can take `[::1]` there and read the browser's return when
    /// `localhost` resolves to `::1` first. Both serve the sign-in.
    #[tokio::test(start_paused = true)]
    async fn the_listener_holds_both_loopback_addresses_at_its_port() {
        let _frozen = freeze();
        let (tasks, close, address) = serving().await;
        assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, address.port()));
        for at in [address, v6] {
            if at.is_ipv6() && !has_ipv6() {
                continue;
            }
            let mut stream = within(TcpStream::connect(at)).await.unwrap();
            within(stream.write_all(b"GET / HTTP/1.1\r\n\r\n"))
                .await
                .unwrap();
            let answer = rest(&mut stream).await;
            assert!(
                answer.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "{at}: {answer}"
            );
        }
        if has_ipv6() {
            let taken = std::net::TcpListener::bind(v6).unwrap_err();
            assert_eq!(taken.kind(), io::ErrorKind::AddrInUse);
        }
        close.cancel();
        tasks.close();
        within(tasks.wait()).await;
    }

    /// A port another program holds on `[::1]` is left for another, eight times
    /// at most, and then the bind fails as the port being in use. A machine
    /// with no IPv6 loopback listens on `127.0.0.1` alone.
    #[tokio::test]
    async fn a_port_taken_on_the_ipv6_loopback_is_left_for_another() {
        let mut tried = Vec::new();
        let bound = bind_with(|port| {
            tried.push(port);
            if tried.len() < 4 {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                bind_one(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            }
        })
        .unwrap();
        assert_eq!(tried.len(), 4);
        assert_eq!(tried.last(), Some(&bound.address().port()));
        assert_eq!(bound.listeners.len(), 2);

        let mut tries = 0;
        let refused = bind_with(|_| {
            tries += 1;
            Err(io::ErrorKind::AddrInUse.into())
        })
        .unwrap_err();
        assert_eq!(
            (refused.kind(), tries),
            (io::ErrorKind::AddrInUse, PORT_TRIES)
        );

        let alone = bind_with(|_| Err(io::ErrorKind::AddrNotAvailable.into())).unwrap();
        assert_eq!(alone.listeners.len(), 1);
    }
}
