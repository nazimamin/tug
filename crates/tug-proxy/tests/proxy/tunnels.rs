//! Pass-through `CONNECT`: a host the proxy does not intercept gets its bytes
//! copied both ways untouched, once the destination policy has passed and
//! the dial is up, and a destination it may not or cannot reach gets a
//! status line and no tunnel.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::bench::{PATIENCE, Setup};
use crate::through::{Answered, connect, connect_with};

/// A server on loopback that sends back every byte it reads, and counts the
/// connections it accepted.
struct Echo {
    address: SocketAddr,
    accepted: Arc<AtomicUsize>,
    _serving: JoinHandle<()>,
}

impl Echo {
    async fn start() -> Echo {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&accepted);
        let serving = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (mut from, mut to) = stream.into_split();
                    let _ = tokio::io::copy(&mut from, &mut to).await;
                    let _ = to.shutdown().await;
                });
            }
        });
        Echo {
            address,
            accepted,
            _serving: serving,
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Reads exactly `length` bytes.
async fn read(stream: &mut TcpStream, length: usize) -> Vec<u8> {
    let mut got = vec![0; length];
    tokio::time::timeout(PATIENCE, stream.read_exact(&mut got))
        .await
        .expect("the bytes never came back")
        .unwrap();
    got
}

/// Whether the proxy closed `stream` after its answer, with nothing more.
async fn closed(stream: &mut TcpStream) -> bool {
    let mut rest = Vec::new();
    let read = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut rest)).await;
    matches!(read, Ok(Ok(0)))
}

/// A refusal of a `CONNECT`: its status, `connection: close`, and the
/// connection closed after it.
async fn refused(answered: &Answered, stream: &mut TcpStream, status: u16) {
    assert_eq!(answered.status, status, "{answered:?}");
    assert!(answered.has("connection: close"), "{answered:?}");
    assert!(closed(stream).await, "the connection stayed open");
}

#[tokio::test]
async fn a_connect_for_another_host_is_passed_through_untouched() {
    // "CONNECT to a non-intercepted host is blind-tunneled": a server that
    // echoes stands in for another host, on loopback, which the test allowance
    // admits. Bytes the client sent with its `CONNECT` go up first, and every
    // byte value comes back as it went.
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let echo = Echo::start().await;
    let target = echo.address.to_string();
    let (answered, mut stream) = connect_with(bench.client.address, &target, &[], b"EARLY").await;
    assert_eq!(answered.status, 200, "{answered:?}");
    assert_eq!(read(&mut stream, 5).await, b"EARLY");
    let every: Vec<u8> = (0..=255).cycle().take(70 * 1024).collect();
    let (mut reading, mut writing) = stream.split();
    let (sent, got) = tokio::join!(writing.write_all(&every), async {
        let mut got = vec![0; every.len()];
        let read = tokio::time::timeout(PATIENCE, reading.read_exact(&mut got)).await;
        read.expect("the bytes never came back").unwrap();
        got
    });
    sent.unwrap();
    assert!(got == every, "the bytes changed on their way");
    // The client ends its side; the end is passed on, the echo ends its
    // side, and that end comes back.
    stream.shutdown().await.unwrap();
    assert!(closed(&mut stream).await);
    assert_eq!(echo.accepted(), 1);
    assert!(
        bench.fake.requests().is_empty(),
        "a tunnel reached the pool"
    );
}

#[tokio::test]
async fn a_connect_to_loopback_is_403() {
    // "CONNECT to a loopback target is refused with 403 and never dialled", in
    // every spelling the proxy tries.
    let bench = Setup::new(&["a"]).start().await;
    let trap = Echo::start().await;
    let port = trap.address.port();
    for target in [
        format!("127.0.0.1:{port}"),
        format!("127.1.2.3:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        format!("0.0.0.0:{port}"),
        format!("[::ffff:127.0.0.1]:{port}"),
        "169.254.169.254:80".to_owned(),
        "[fe80::1]:80".to_owned(),
        "[fd00:ec2::254]:80".to_owned(),
    ] {
        let (answered, mut stream) = connect(bench.client.address, &target).await;
        refused(&answered, &mut stream, 403).await;
    }
    assert_eq!(trap.accepted(), 0, "a loopback target was dialed");
}

#[tokio::test]
async fn a_connect_to_the_proxy_port_is_403() {
    // "CONNECT to the proxy's own port is refused even where loopback is
    // admitted": the address class refuses it without the allowance, and the
    // own-listener rule with it.
    for bench in [
        Setup::new(&["a"]).start().await,
        Setup::new(&["a"]).allow_loopback().start().await,
    ] {
        let own = bench.client.address.to_string();
        let (answered, mut stream) = connect(bench.client.address, &own).await;
        refused(&answered, &mut stream, 403).await;
    }
}

#[tokio::test]
async fn a_failed_dial_is_502() {
    // "tunnel: upstream connect failure returns 502, not a silent drop": a port
    // nothing listens on, which the allowance lets the proxy try.
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let freed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = freed.local_addr().unwrap();
    drop(freed);
    let (answered, mut stream) = connect(bench.client.address, &address.to_string()).await;
    refused(&answered, &mut stream, 502).await;
}

#[tokio::test]
async fn a_destination_answers_through_a_tunnel_after_the_clients_end_of_input() {
    // Half-close EOF propagates cleanly while the reverse direction stays open
    // until the destination finishes writing.
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let _destination = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        let answer = format!("got {} bytes", got.len());
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    let (answered, mut stream) = connect(bench.client.address, &target).await;
    assert_eq!(answered.status, 200, "{answered:?}");
    stream.write_all(b"hello").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut answer))
        .await
        .expect("the tunnel never ended")
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&answer), "got 5 bytes");
}
