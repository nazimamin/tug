//! Pass-through TCP tunneling for non-intercepted `CONNECT` hosts.
//!
//! Validates targets against the SSRF destination policy, dials the validated
//! addresses within a shared 30-second timeout, and relays raw bytes
//! bidirectionally without inspecting, counting, or logging payloads. Half-close
//! EOF propagates cleanly from either side while errors or 30 seconds of
//! bidirectional silence close both sides. The client receives `200 OK` only
//! after the upstream TCP connection succeeds.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep_until, timeout_at};
use tug_core::net;
use tug_providers::Cause;

use crate::connect::Target;
use crate::policy::{self, Blocked, Refused, Scope};
use crate::proxy::Shared;
use crate::reply::{self, Body};

/// Shared timeout for DNS lookup plus TCP dial, and idle timeout for open tunnels.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Copy buffer size per direction.
const COPY_BUF_SIZE: usize = 16 * 1024;

/// Failure reason when opening a pass-through tunnel.
#[derive(Debug)]
pub(crate) enum DialError {
    /// Blocked by the destination policy or targeting this proxy's own listener.
    Refused(Refused),
    /// DNS lookup failed or returned no addresses.
    Unresolved(io::Error),
    /// Connecting to every validated address failed.
    Failed(Cause),
    /// Lookup and connect exceeded [`IDLE_TIMEOUT`].
    TimedOut,
}

impl DialError {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            DialError::Refused(_) => StatusCode::FORBIDDEN,
            DialError::Unresolved(_) | DialError::Failed(_) => StatusCode::BAD_GATEWAY,
            DialError::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        }
    }
}

/// Handles a pass-through `CONNECT` request by dialing `target` first, then
/// replying `200 OK` and spawning a tracked bidirectional copy task.
pub(crate) async fn open(
    shared: &Arc<Shared>,
    target: &Target,
    mut request: Request<Incoming>,
) -> Response<Body> {
    let upstream = match reach(target, shared.policy_scope, shared.listen.port()).await {
        Ok(upstream) => upstream,
        Err(unreached) => {
            let status = unreached.status();
            match &unreached {
                DialError::Refused(why) => {
                    tracing::info!(%target, %why, "a CONNECT was refused by the destination policy");
                }
                DialError::Unresolved(error) => {
                    tracing::info!(%target, %error, "a tunnel's destination has no address");
                }
                DialError::Failed(cause) => {
                    tracing::info!(%target, %cause, "a tunnel could not be dialed");
                }
                DialError::TimedOut => {
                    tracing::info!(%target, "a tunnel's destination did not answer in 30 seconds");
                }
            }
            return reply::closed(status);
        }
    };
    let upgrade = hyper::upgrade::on(&mut request);
    let (stop, cut) = (shared.stop.clone(), shared.cut.clone());
    let target = target.clone();
    shared.tasks.spawn(async move {
        // Graceful stop closes pass-through tunnels immediately because no
        // finite HTTP response is in progress.
        let ended = tokio::select! {
            ended = relay_upgraded(upgrade, upstream) => ended,
            () = stop.cancelled() => None,
            () = cut.cancelled() => None,
        };
        tracing::debug!(%target, ?ended, "a pass-through tunnel ended");
    });
    reply::established()
}

async fn relay_upgraded(upgrade: OnUpgrade, upstream: TcpStream) -> Option<TunnelEnd> {
    let client = upgrade.await.ok()?;
    Some(copy(TokioIo::new(client), upstream).await)
}

/// Resolves and connects to `target` under the SSRF policy and a shared
/// 30-second deadline covering both lookup and TCP connect.
///
/// Dials only the validated socket addresses so DNS cannot change between check
/// and connect, then verifies the connected peer is not this proxy's own
/// listening port.
pub(crate) async fn reach(
    target: &Target,
    scope: Scope,
    own_port: u16,
) -> Result<TcpStream, DialError> {
    reach_with(target, scope, own_port, policy::lookup).await
}

async fn reach_with<L, F>(
    target: &Target,
    scope: Scope,
    own_port: u16,
    lookup: L,
) -> Result<TcpStream, DialError>
where
    L: FnOnce(String, u16) -> F,
    F: Future<Output = io::Result<Vec<SocketAddr>>>,
{
    let deadline = Instant::now() + IDLE_TIMEOUT;
    let host = target.host();
    let checking = policy::check(host, target.port(), scope, lookup);
    let addresses = match timeout_at(deadline, checking).await {
        Ok(Ok(addresses)) => addresses,
        Ok(Err(Blocked::Refused(refused))) => return Err(DialError::Refused(refused)),
        Ok(Err(Blocked::Unresolved(error))) => return Err(DialError::Unresolved(error)),
        Err(_) => return Err(DialError::TimedOut),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    // Dial only validated addresses, then check the connected socket against own_port.
    let stream = net::connect(&addresses, left).await.map_err(|cause| {
        if cause == Cause::ConnectTimeout {
            DialError::TimedOut
        } else {
            DialError::Failed(cause)
        }
    })?;
    let (peer, local) = (stream.peer_addr(), stream.local_addr());
    let (Ok(peer), Ok(local)) = (peer, local) else {
        return Err(DialError::Failed(Cause::ConnectionReset));
    };
    if peer.port() == own_port && local.ip() == peer.ip() {
        return Err(DialError::Refused(Refused::own_listener(host)));
    }
    Ok(stream)
}

/// Reason a pass-through tunnel terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TunnelEnd {
    /// Both directions closed cleanly with half-close EOF propagated.
    Closed,
    /// Neither side transferred bytes for 30 seconds.
    Silent,
    /// Reading or writing failed on either side.
    Failed,
}

/// Copies bytes bidirectionally between `client` and `upstream` with half-close
/// propagation and a 30-second idle timeout reset by any read or write.
pub(crate) async fn copy<C, U>(client: C, upstream: U) -> TunnelEnd
where
    C: AsyncRead + AsyncWrite,
    U: AsyncRead + AsyncWrite,
{
    let start = Instant::now();
    let moved = AtomicU64::new(0);
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let up = copy_one_way(&mut client_read, &mut upstream_write, &moved, start);
    let down = copy_one_way(&mut upstream_read, &mut client_write, &moved, start);
    let silent = wait_for_idle_timeout(&moved, start);
    tokio::pin!(up, down, silent);
    let (mut up_open, mut down_open) = (true, true);
    while up_open || down_open {
        let ended = tokio::select! {
            ended = &mut up, if up_open => {
                up_open = false;
                ended
            }
            ended = &mut down, if down_open => {
                down_open = false;
                ended
            }
            () = &mut silent => TunnelEnd::Silent,
        };
        if ended != TunnelEnd::Closed {
            return ended;
        }
    }
    TunnelEnd::Closed
}

async fn copy_one_way<R, W>(
    from: &mut R,
    to: &mut W,
    moved: &AtomicU64,
    start: Instant,
) -> TunnelEnd
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0; COPY_BUF_SIZE];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) => {
                return to
                    .shutdown()
                    .await
                    .map_or(TunnelEnd::Failed, |()| TunnelEnd::Closed);
            }
            Ok(read) => read,
            Err(_) => return TunnelEnd::Failed,
        };
        record_activity(moved, start);
        if to.write_all(&buffer[..read]).await.is_err() {
            return TunnelEnd::Failed;
        }
        record_activity(moved, start);
    }
}

fn record_activity(moved: &AtomicU64, start: Instant) {
    let since = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    moved.store(since, Ordering::Relaxed);
}

async fn wait_for_idle_timeout(moved: &AtomicU64, start: Instant) {
    loop {
        let last = start + Duration::from_millis(moved.load(Ordering::Relaxed));
        let deadline = last + IDLE_TIMEOUT;
        if Instant::now() >= deadline {
            return;
        }
        sleep_until(deadline).await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{DuplexStream, duplex};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::*;

    fn tunnel() -> (DuplexStream, DuplexStream, JoinHandle<TunnelEnd>) {
        let (client, client_end) = duplex(64 * 1024);
        let (upstream_end, upstream) = duplex(64 * 1024);
        let copying = tokio::spawn(copy(client_end, upstream_end));
        (client, upstream, copying)
    }

    async fn send_and_receive(from: &mut DuplexStream, to: &mut DuplexStream, bytes: &[u8]) {
        from.write_all(bytes).await.unwrap();
        let mut got = vec![0; bytes.len()];
        to.read_exact(&mut got).await.unwrap();
        assert_eq!(got, bytes);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_copies_both_ways_and_ends_after_30_seconds_of_silence() {
        let (mut client, mut upstream, copying) = tunnel();
        send_and_receive(&mut client, &mut upstream, b"PING").await;
        send_and_receive(&mut upstream, &mut client, b"PONG").await;
        let large = vec![7; 3 * COPY_BUF_SIZE + 5];
        let (sent, received) = tokio::join!(client.write_all(&large), async {
            let mut got = vec![0; large.len()];
            upstream.read_exact(&mut got).await.map(|_| got)
        });
        sent.unwrap();
        assert_eq!(received.unwrap(), large);

        // Bytes either way keep it open past 30 seconds in all.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(29)).await;
            tokio::task::yield_now().await;
            assert!(!copying.is_finished());
            send_and_receive(&mut upstream, &mut client, b"x").await;
        }
        // Then silence: it ends at 30 seconds after the last byte, not before.
        let last = Instant::now();
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert!(
            !copying.is_finished(),
            "it ended before 30 seconds of silence"
        );
        assert_eq!(copying.await.unwrap(), TunnelEnd::Silent);
        assert_eq!(Instant::now() - last, Duration::from_secs(30));
        // Both sides are closed.
        let mut rest = Vec::new();
        assert_eq!(client.read_to_end(&mut rest).await.unwrap(), 0);
        assert_eq!(upstream.read_to_end(&mut rest).await.unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_on_one_side_is_passed_on_and_the_other_way_goes_on_until_it_ends() {
        // Half-close EOF propagates without tearing down the reverse direction.
        for client_ends in [true, false] {
            let (mut client, mut upstream, copying) = tunnel();
            send_and_receive(&mut client, &mut upstream, b"hello").await;
            let (ender, other) = if client_ends {
                (&mut client, &mut upstream)
            } else {
                (&mut upstream, &mut client)
            };
            ender.write_all(b"last").await.unwrap();
            ender.shutdown().await.unwrap();
            let mut rest = Vec::new();
            other.read_to_end(&mut rest).await.unwrap();
            assert_eq!(rest, b"last");
            other.write_all(b"answer").await.unwrap();
            let mut got = [0; 6];
            let read = timeout(Duration::from_secs(1), ender.read_exact(&mut got)).await;
            assert!(
                matches!(read, Ok(Ok(_))),
                "client ends: {client_ends}: the answer after the end was lost: {read:?}"
            );
            assert_eq!(&got, b"answer");
            other.shutdown().await.unwrap();
            assert_eq!(
                copying.await.unwrap(),
                TunnelEnd::Closed,
                "client ends: {client_ends}"
            );
            let mut after = Vec::new();
            assert_eq!(ender.read_to_end(&mut after).await.unwrap(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_open_one_way_ends_after_30_seconds_of_silence() {
        let (mut client, mut upstream, copying) = tunnel();
        client.shutdown().await.unwrap();
        let mut rest = Vec::new();
        upstream.read_to_end(&mut rest).await.unwrap();
        let ended = Instant::now();
        assert_eq!(copying.await.unwrap(), TunnelEnd::Silent);
        assert_eq!(Instant::now() - ended, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_is_passed_on_before_the_streams_are_dropped() {
        let (mut client, mut client_end) = duplex(1024);
        let (mut upstream_end, mut upstream) = duplex(1024);
        client.write_all(b"last").await.unwrap();
        client.shutdown().await.unwrap();
        upstream.shutdown().await.unwrap();
        assert_eq!(
            copy(&mut client_end, &mut upstream_end).await,
            TunnelEnd::Closed
        );
        let mut rest = Vec::new();
        let read = timeout(Duration::from_secs(1), upstream.read_to_end(&mut rest)).await;
        assert_eq!(
            read.ok().and_then(Result::ok),
            Some(4),
            "no end reached the far side"
        );
        assert_eq!(rest, b"last");
        let read = timeout(Duration::from_secs(1), client.read_to_end(&mut rest)).await;
        assert_eq!(read.ok().and_then(Result::ok), Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_byte_read_or_written_on_either_side_restarts_the_30_seconds() {
        let (mut client, client_end) = duplex(16);
        let (upstream_end, mut upstream) = duplex(1024);
        let copying = tokio::spawn(copy(client_end, upstream_end));
        send_and_receive(&mut upstream, &mut client, b"a").await;
        tokio::time::advance(Duration::from_secs(20)).await;
        upstream.write_all(&[1; 32]).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert!(
            !copying.is_finished(),
            "the read at 20 seconds did not count"
        );
        let mut got = [0; 32];
        client.read_exact(&mut got).await.unwrap();
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert!(
            !copying.is_finished(),
            "the write at 35 seconds did not count"
        );
        assert_eq!(copying.await.unwrap(), TunnelEnd::Silent);
    }

    #[tokio::test(start_paused = true)]
    async fn a_side_that_goes_away_ends_the_tunnel() {
        let (client, mut upstream, copying) = tunnel();
        drop(client);
        let mut rest = Vec::new();
        assert_eq!(upstream.read_to_end(&mut rest).await.unwrap(), 0);
        upstream.write_all(b"x").await.unwrap();
        assert_eq!(copying.await.unwrap(), TunnelEnd::Failed);
    }

    fn target(text: &str) -> Target {
        Target::parse(text).unwrap()
    }

    #[test]
    fn each_way_a_destination_is_unreached_has_its_status() {
        let refused = DialError::Refused(Refused::own_listener(target("127.0.0.1:1").host()));
        let unresolved = DialError::Unresolved(io::Error::from(io::ErrorKind::NotFound));
        let failed = DialError::Failed(Cause::ConnectionRefused);
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(unresolved.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(DialError::TimedOut.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    fn scope(allow_loopback: bool) -> Scope {
        Scope {
            allow_loopback,
            loopback_only: false,
        }
    }

    #[tokio::test]
    async fn a_refused_destination_is_never_dialed() {
        let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = trap.local_addr().unwrap().port();
        for written in [
            format!("127.0.0.1:{port}"),
            format!("127.1.2.3:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
            format!("0.0.0.0:{port}"),
            format!("[::ffff:127.0.0.1]:{port}"),
            "169.254.169.254:80".to_owned(),
            "[fe80::1]:80".to_owned(),
        ] {
            let reached = reach(&target(&written), scope(false), 3457).await;
            assert!(
                matches!(reached, Err(DialError::Refused(_))),
                "{written}: {reached:?}"
            );
        }
        let accepted = timeout(Duration::from_millis(50), trap.accept()).await;
        assert!(accepted.is_err(), "a refused destination was dialed");
    }

    #[tokio::test]
    async fn a_tunnel_to_its_own_listener_is_refused_even_with_the_allowance() {
        let own = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = own.local_addr().unwrap().port();
        let to_self = target(&format!("127.0.0.1:{port}"));
        let reached = reach(&to_self, scope(true), port).await;
        let Err(DialError::Refused(refused)) = reached else {
            panic!("the proxy's own listener was reached: {reached:?}");
        };
        assert_eq!(refused.to_string(), "that is this proxy's own listener");
        assert!(
            reach(&to_self, scope(true), port.wrapping_add(1))
                .await
                .is_ok()
        );
        assert!(matches!(
            reach(&to_self, scope(false), 1).await,
            Err(DialError::Refused(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_destination_that_does_not_answer_in_30_seconds_is_a_504() {
        let started = Instant::now();
        let never = |_: String, _: u16| std::future::pending();
        let slow = target("slow.example:443");
        let reaching = reach_with(&slow, scope(false), 1, never);
        let reached = timeout(Duration::from_secs(60), reaching)
            .await
            .expect("no time limit");
        assert!(matches!(reached, Err(DialError::TimedOut)), "{reached:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn a_first_address_that_refuses_hands_over_to_the_next_at_once() {
        // When the first address refuses, dialing advances immediately instead
        // of waiting for the Happy Eyeballs stagger delay.
        let open = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open_at = open.local_addr().unwrap();
        let closed_at = freed().await;
        let both = move |_: String, _: u16| std::future::ready(Ok(vec![closed_at, open_at]));
        let started = std::time::Instant::now();
        let reached = reach_with(&target("two.example:443"), scope(true), 1, both).await;
        assert_eq!(reached.unwrap().peer_addr().unwrap(), open_at);
        let took = started.elapsed();
        assert!(took < Duration::from_millis(200), "it took {took:?}");
    }

    #[tokio::test]
    async fn the_addresses_are_raced_with_the_two_families_taking_turns() {
        // Interleaves address families per RFC 8305 section 4 so a failing
        // first family falls over to the alternate family immediately.
        let Ok(v6) = TcpListener::bind("[::1]:0").await else {
            eprintln!("this machine has no IPv6 loopback; the race of families is not tried");
            return;
        };
        let v6_at = v6.local_addr().unwrap();
        let v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v4_at = v4.local_addr().unwrap();
        let closed_at = freed().await;
        let three = move |_: String, _: u16| std::future::ready(Ok(vec![closed_at, v4_at, v6_at]));
        let reached = reach_with(&target("three.example:443"), scope(true), 1, three).await;
        assert_eq!(reached.unwrap().peer_addr().unwrap(), v6_at);
    }

    #[tokio::test(start_paused = true)]
    async fn the_dial_has_what_the_lookup_left_of_the_30_seconds() {
        // Lookup and dial share one 30-second budget so an exhausted lookup
        // produces 504 TimedOut rather than 502 Failed.
        let closed_at = freed().await;
        let slow = move |_: String, _: u16| async move {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            io::Result::Ok(vec![closed_at])
        };
        let started = Instant::now();
        let reached = reach_with(&target("slow.example:443"), scope(true), 1, slow).await;
        assert!(matches!(reached, Err(DialError::TimedOut)), "{reached:?}");
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
    }

    async fn freed() -> SocketAddr {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        closed.local_addr().unwrap()
    }

    #[tokio::test]
    async fn a_dial_that_fails_is_a_502() {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let reached = reach(&target(&format!("127.0.0.1:{port}")), scope(true), 1).await;
        let unreached = reached.err().unwrap();
        assert_eq!(unreached.status(), StatusCode::BAD_GATEWAY);
        let DialError::Failed(cause) = unreached else {
            panic!("not a failed dial: {unreached:?}");
        };
        assert_eq!(cause, Cause::ConnectionRefused);
    }
}
