//! Tests of the race between a destination's addresses, on Tokio's paused
//! clock with a network the test plays, and one on loopback with real
//! sockets. No test reaches the network.

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use super::*;

/// What an address does with a connection attempt.
#[derive(Debug, Clone, Copy)]
enum Peer {
    /// Drops the packets: the attempt never ends.
    Silent,
    /// Refuses at once.
    Refuses,
    /// Takes it after this long.
    Answers(Duration),
}

type Attempt = Pin<Box<dyn Future<Output = io::Result<SocketAddr>> + Send>>;

/// A network of `peers`, which records each address an attempt is opened
/// to, with the time since `began`.
fn network(
    peers: Vec<(SocketAddr, Peer)>,
    began: tokio::time::Instant,
    opened: Arc<Mutex<Vec<(SocketAddr, Duration)>>>,
) -> impl FnMut(SocketAddr) -> Attempt {
    move |addr| {
        opened.lock().unwrap().push((addr, began.elapsed()));
        let peer = peers
            .iter()
            .find(|(at, _)| *at == addr)
            .map_or(Peer::Refuses, |(_, peer)| *peer);
        Box::pin(async move {
            match peer {
                Peer::Silent => std::future::pending().await,
                Peer::Refuses => Err(io::Error::from(io::ErrorKind::ConnectionRefused)),
                Peer::Answers(after) => {
                    tokio::time::sleep(after).await;
                    Ok(addr)
                }
            }
        })
    }
}

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

/// What a race over `peers` gave, when, and the attempts it opened.
async fn race_over(
    peers: Vec<(SocketAddr, Peer)>,
    within: Duration,
) -> (
    Result<SocketAddr, Cause>,
    Duration,
    Vec<(SocketAddr, Duration)>,
) {
    let addrs: Vec<SocketAddr> = peers.iter().map(|(at, _)| *at).collect();
    let opened = Arc::new(Mutex::new(Vec::new()));
    let began = tokio::time::Instant::now();
    let open = network(peers, began, Arc::clone(&opened));
    let got = connect_with(&addrs, within, ATTEMPT_DELAY, open).await;
    let tried = opened.lock().unwrap().clone();
    (got, began.elapsed(), tried)
}

const MS: Duration = Duration::from_millis(1);
const TEN_SECONDS: Duration = Duration::from_secs(10);

/// With a first address that drops packets and a healthy second address, the
/// second attempt starts after the 250 ms head start while the first stays in
/// flight. The dial connects quickly instead of waiting out its full deadline
/// on the first address (RFC 8305, section 5).
#[tokio::test(start_paused = true)]
async fn a_silent_first_address_has_the_next_started_after_its_head_start() {
    let (silent, good) = (addr("[::1]:1"), addr("127.0.0.1:2"));
    let peers = vec![
        (silent, Peer::Silent),
        (good, Peer::Answers(Duration::ZERO)),
    ];
    let (got, took, tried) = race_over(peers, TEN_SECONDS).await;
    assert_eq!(got, Ok(good));
    assert_eq!(took, 250 * MS);
    assert_eq!(tried, [(silent, Duration::ZERO), (good, 250 * MS)]);
}

/// RFC 8305, section 5: an address that refuses starts the next one at
/// once, with no head start to wait out.
#[tokio::test(start_paused = true)]
async fn a_refusing_address_has_the_next_started_at_once() {
    let (refuses, good) = (addr("127.0.0.1:1"), addr("127.0.0.1:2"));
    let peers = vec![
        (refuses, Peer::Refuses),
        (good, Peer::Answers(Duration::ZERO)),
    ];
    let (got, took, _) = race_over(peers, TEN_SECONDS).await;
    assert_eq!((got, took), (Ok(good), Duration::ZERO));
}

/// Each address waits for the head start of the one before it, every
/// attempt goes on beside the later ones, and the first to connect wins.
#[tokio::test(start_paused = true)]
async fn the_first_to_connect_wins_and_each_address_waits_its_turn() {
    let (silent, slow, quick) = (
        addr("127.0.0.1:1"),
        addr("127.0.0.1:2"),
        addr("127.0.0.1:3"),
    );
    let peers = vec![
        (silent, Peer::Silent),
        (slow, Peer::Answers(Duration::from_secs(1))),
        (quick, Peer::Answers(100 * MS)),
    ];
    let (got, took, tried) = race_over(peers, TEN_SECONDS).await;
    assert_eq!((got, took), (Ok(quick), 600 * MS));
    assert_eq!(
        tried,
        [
            (silent, Duration::ZERO),
            (slow, 250 * MS),
            (quick, 500 * MS)
        ]
    );
}

/// RFC 8305, section 4: the two families take turns, beginning with the
/// first address's, so a family whose packets are dropped holds up every
/// other attempt at most once. Past the deadline the answer is
/// `ConnectTimeout`.
#[tokio::test(start_paused = true)]
async fn the_two_families_take_turns_until_the_deadline() {
    let (v6a, v6b, v4a, v4b) = (
        addr("[::1]:1"),
        addr("[::1]:2"),
        addr("127.0.0.1:3"),
        addr("127.0.0.1:4"),
    );
    let peers = [v6a, v6b, v4a, v4b]
        .into_iter()
        .map(|at| (at, Peer::Silent))
        .collect();
    let (got, took, tried) = race_over(peers, Duration::from_secs(2)).await;
    assert_eq!(
        (got, took),
        (Err(Cause::ConnectTimeout), Duration::from_secs(2))
    );
    let order: Vec<SocketAddr> = tried.iter().map(|(at, _)| *at).collect();
    assert_eq!(order, [v6a, v4a, v6b, v4b]);
}

/// When every address refuses, the last failure is returned. When no
/// addresses are supplied, `NameNotFound` is returned.
#[tokio::test(start_paused = true)]
async fn every_address_failing_gives_the_last_failure() {
    let peers = vec![
        (addr("127.0.0.1:1"), Peer::Refuses),
        (addr("[::1]:2"), Peer::Refuses),
    ];
    let (got, took, _) = race_over(peers, TEN_SECONDS).await;
    assert_eq!((got, took), (Err(Cause::ConnectionRefused), Duration::ZERO));
    let (got, _, tried) = race_over(Vec::new(), TEN_SECONDS).await;
    assert_eq!((got, tried.len()), (Err(Cause::NameNotFound), 0));
}

/// The public call, with real sockets on loopback: a port that refuses,
/// then one that listens.
#[tokio::test]
async fn connect_reaches_a_listener_past_a_port_that_refuses() {
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap();
    let stream = connect(&[closed, open], TEN_SECONDS).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), open);
}
