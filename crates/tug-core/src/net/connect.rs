//! Happy Eyeballs (RFC 8305) TCP connection racing across resolved destination
//! addresses.
//!
//! Each address receives a short head start, and the next attempt starts beside
//! it when that delay elapses or the attempt fails. The first connection to
//! succeed wins. Sequential dialing under one deadline would otherwise stall
//! the entire budget on a black-holed address (such as broken IPv6).

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tug_providers::Cause;

use super::cause;

/// Connection Attempt Delay before racing the next address (RFC 8305, section 5).
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Opens a TCP connection to the first reachable address in `addrs` within
/// `within`, racing addresses according to RFC 8305.
///
/// Addresses are interleaved by IP family starting with the first address's
/// family (RFC 8305, section 4). Each attempt gets a 250 ms head start before
/// the next begins, and an immediate failure starts the next attempt right
/// away. Losing attempts are dropped and closed. No DNS resolution is
/// performed, and the returned [`TcpStream`] has default OS socket options.
///
/// # Errors
///
/// Returns [`Cause::NameNotFound`] when `addrs` is empty,
/// [`Cause::ConnectTimeout`] when `within` elapses before any attempt
/// succeeds, or the [`Cause`] of the last failed attempt.
pub async fn connect(addrs: &[SocketAddr], within: Duration) -> Result<TcpStream, Cause> {
    connect_with(addrs, within, ATTEMPT_DELAY, TcpStream::connect).await
}

/// [`connect`] with no deadline of its own, for a dial whose deadline
/// covers the name's lookup and the TLS handshake too.
pub(super) async fn first_of(addrs: &[SocketAddr]) -> Result<TcpStream, Cause> {
    race(addrs, ATTEMPT_DELAY, TcpStream::connect).await
}

/// [`connect`], with the head start and the way an address is opened
/// given, so that the dialer races with the same code and a test can play a
/// network that drops packets.
pub(crate) async fn connect_with<T, F, Fut>(
    addrs: &[SocketAddr],
    within: Duration,
    delay: Duration,
    open: F,
) -> Result<T, Cause>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    tokio::time::timeout(within, race(addrs, delay, open))
        .await
        .unwrap_or(Err(Cause::ConnectTimeout))
}

/// What one look at the attempts found.
enum Turn<T> {
    Connected(T),
    Failed(io::Error),
    /// The head start of the newest attempt has passed.
    Due,
}

/// The attempts under way, and the addresses not tried yet.
struct Race<F, Fut> {
    waiting: VecDeque<SocketAddr>,
    open: F,
    tries: Vec<Pin<Box<Fut>>>,
    /// When the next address starts, while one is waiting.
    next: Option<Pin<Box<Sleep>>>,
    delay: Duration,
}

/// The race itself, with no deadline of its own.
async fn race<T, F, Fut>(addrs: &[SocketAddr], delay: Duration, open: F) -> Result<T, Cause>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut race = Race {
        waiting: turns(addrs),
        open,
        tries: Vec::new(),
        next: None,
        delay,
    };
    let mut failed = Cause::NameNotFound;
    race.start_next();
    while !race.tries.is_empty() {
        match poll_fn(|cx| race.poll(cx)).await {
            Turn::Connected(opened) => return Ok(opened),
            Turn::Failed(error) => {
                failed = cause::of_io(&error);
                race.start_next();
            }
            Turn::Due => race.start_next(),
        }
    }
    Err(failed)
}

impl<T, F, Fut> Race<F, Fut>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    /// Starts the next address waiting, if any, with its head start.
    fn start_next(&mut self) {
        let Some(addr) = self.waiting.pop_front() else {
            self.next = None;
            return;
        };
        self.tries.push(Box::pin((self.open)(addr)));
        self.next = (!self.waiting.is_empty())
            .then(|| Box::pin(tokio::time::sleep_until(Instant::now() + self.delay)));
    }

    /// The first attempt that ended, else the head start's end.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Turn<T>> {
        for index in 0..self.tries.len() {
            if let Poll::Ready(ended) = self.tries[index].as_mut().poll(cx) {
                drop(self.tries.swap_remove(index));
                return Poll::Ready(match ended {
                    Ok(opened) => Turn::Connected(opened),
                    Err(error) => Turn::Failed(error),
                });
            }
        }
        match self.next.as_mut().map(|next| next.as_mut().poll(cx)) {
            Some(Poll::Ready(())) => Poll::Ready(Turn::Due),
            Some(Poll::Pending) | None => Poll::Pending,
        }
    }
}

/// `addrs` with the two families taking turns, beginning with the first
/// address's, each family in its own order (RFC 8305, section 4).
fn turns(addrs: &[SocketAddr]) -> VecDeque<SocketAddr> {
    let Some(first) = addrs.first() else {
        return VecDeque::new();
    };
    let (mut ours, mut theirs): (VecDeque<SocketAddr>, VecDeque<SocketAddr>) = addrs
        .iter()
        .partition(|addr| addr.is_ipv6() == first.is_ipv6());
    let mut turns = VecDeque::with_capacity(addrs.len());
    while !ours.is_empty() || !theirs.is_empty() {
        turns.extend(ours.pop_front());
        turns.extend(theirs.pop_front());
    }
    turns
}

#[cfg(test)]
mod tests;
