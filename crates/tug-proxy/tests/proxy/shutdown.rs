//! The proxy's two shutdown signals: `stop` closes the listener and lets the
//! reply in hand finish, `cut` drops every connection at once, and every
//! task the proxy spawned ends.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tug_testkit::{Reply, Rule};

use crate::bench::{PATIENCE, STEP, STREAM, Setup, clock_held, eventually};
use crate::through::{H2, INTERCEPTED, Mitm, connect};

/// How soon a signal must close what it closes: well inside the 30 seconds
/// after which a tunnel or a handshake would end by itself.
const PROMPTLY: Duration = Duration::from_secs(5);

#[tokio::test]
async fn stop_lets_the_reply_in_hand_go_on_and_cut_ends_it() {
    // Tug's wiring gives the replies in hand two seconds between the two
    // signals.
    let bench = Setup::new(&["a"]).start().await;
    bench.fake.script(Rule::next(Reply::StallStream));
    let request = bench
        .client
        .to("/v1/messages")
        .body(Full::new(Bytes::from_static(STREAM.as_bytes())))
        .unwrap();
    let mut body = bench.client.open(request).await.unwrap().into_body();
    tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    // A connection kept alive after its one request, idle now.
    let mut idle = TcpStream::connect(bench.client.address).await.unwrap();
    let refused = format!(
        "GET /v1/../x HTTP/1.1\r\nhost: {}\r\ncontent-length: 0\r\n\r\n",
        bench.client.address
    );
    idle.write_all(refused.as_bytes()).await.unwrap();
    // The refusal's body is `{"type":"error","error":{...}}`.
    let mut reply = Vec::new();
    while !reply.ends_with(b"}}") {
        reply.push(idle.read_u8().await.unwrap());
    }

    bench.stop.cancel();
    // The listener goes: a new connection is refused.
    eventually("the listener closes", || {
        std::net::TcpStream::connect_timeout(&bench.client.address, Duration::from_millis(100))
            .is_err()
    })
    .await;
    // The idle connection closes, and the stream in hand goes on.
    let mut rest = Vec::new();
    let read = tokio::time::timeout(PATIENCE, idle.read_to_end(&mut rest)).await;
    assert!(read.is_ok(), "the idle connection stayed open");
    assert!(rest.is_empty());
    let waited = tokio::time::timeout(Duration::from_millis(300), body.frame()).await;
    assert!(waited.is_err(), "the reply in hand ended on stop");
    assert_eq!(bench.fake.connections().open, 1);

    bench.cut.cancel();
    let ended = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    assert!(
        !matches!(ended, Some(Ok(_))),
        "the reply went on after the cut"
    );
    // Every task the proxy spawned ends, and the upstream connection with
    // its reply.
    bench.tasks.close();
    tokio::time::timeout(Duration::from_secs(2), bench.tasks.wait())
        .await
        .expect("a proxy task outlived the cut");
    eventually("the upstream connection closes", || {
        bench.fake.connections().open == 0
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_sends_no_request_head_closes_after_120_seconds() {
    // `server.keepAliveTimeout = 120_000`: a connection that waits for a
    // request's head, a new one or one kept alive, is closed after two minutes.
    // Tokio's clock is paused. It is held until the proxy has taken the
    // connection, which starts its wait, and the wait ends when the proxy's
    // task for the connection does, which no socket delays.
    let bench = Setup::new(&["a"]).start().await;
    let before = bench.tasks.len();
    let started = tokio::time::Instant::now();
    let mut silent = clock_held(async {
        let silent = TcpStream::connect(bench.client.address).await.unwrap();
        let taking = std::time::Instant::now();
        while bench.tasks.len() == before {
            assert!(taking.elapsed() < PATIENCE, "the proxy never took it");
            tokio::task::yield_now().await;
        }
        silent
    })
    .await;
    bench.tasks_fall_to(before).await;
    let waited = started.elapsed();
    let minutes = Duration::from_secs(120);
    assert!(
        (minutes..=minutes + STEP).contains(&waited),
        "closed after {waited:?}"
    );
    let mut rest = Vec::new();
    clock_held(silent.read_to_end(&mut rest)).await.unwrap();
    assert!(rest.is_empty());
}

#[tokio::test]
async fn stop_closes_a_tunnel_and_lets_an_http2_stream_finish_and_cut_ends_it() {
    // A pass-through tunnel holds no reply the proxy owes, so `stop` closes
    // it. An HTTP/2 connection inside an intercepted tunnel sends `GOAWAY`
    // and its stream in hand goes on until `cut`. Every task the proxy
    // spawned, the tunnels' and the streams' included, then ends.
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_at = echo.local_addr().unwrap();
    let _echo = tokio::spawn(async move {
        while let Ok((stream, _)) = echo.accept().await {
            tokio::spawn(async move {
                let (mut from, mut to) = stream.into_split();
                let _ = tokio::io::copy(&mut from, &mut to).await;
            });
        }
    });
    let (answered, mut tunnel) = connect(bench.client.address, &echo_at.to_string()).await;
    assert_eq!(answered.status, 200);
    tunnel.write_all(b"x").await.unwrap();
    assert_eq!(tunnel.read_u8().await.unwrap(), b'x');
    // A tunnel whose client has not begun its handshake.
    let (answered, mut quiet) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert_eq!(answered.status, 200);

    let mut mitm = Mitm::open(&bench, &[H2], None).await;
    assert!(mitm.is_http2());
    bench.fake.script(Rule::next(Reply::StallStream));
    let request = mitm
        .to("/v1/messages")
        .body(Full::new(Bytes::from_static(STREAM.as_bytes())))
        .unwrap();
    let mut body = mitm.send(request).await.unwrap().into_body();
    tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();

    bench.stop.cancel();
    let mut rest = Vec::new();
    let read = tokio::time::timeout(PROMPTLY, tunnel.read_to_end(&mut rest)).await;
    assert!(
        matches!(read, Ok(Ok(0))),
        "the tunnel stayed open: {read:?}"
    );
    let read = tokio::time::timeout(PROMPTLY, quiet.read_to_end(&mut rest)).await;
    assert!(
        matches!(read, Ok(Ok(0))),
        "the quiet tunnel stayed open: {read:?}"
    );
    let waited = tokio::time::timeout(Duration::from_millis(300), body.frame()).await;
    assert!(waited.is_err(), "the stream in hand ended on stop");

    bench.cut.cancel();
    let ended = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    assert!(
        !matches!(ended, Some(Ok(_))),
        "the stream went on after the cut"
    );
    bench.tasks.close();
    tokio::time::timeout(Duration::from_secs(2), bench.tasks.wait())
        .await
        .expect("a proxy task outlived the cut");
    eventually("the upstream connection closes", || {
        bench.fake.connections().open == 0
    })
    .await;
}

#[tokio::test]
async fn a_cut_alone_ends_every_tunnel() {
    // `cut` drops everything at once, whether or not `stop` came first: a
    // pass-through tunnel, an intercepted connection with nothing in hand,
    // and a tunnel whose client has not begun its handshake.
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_at = echo.local_addr().unwrap();
    let _echo = tokio::spawn(async move {
        while let Ok((stream, _)) = echo.accept().await {
            tokio::spawn(async move {
                let (mut from, mut to) = stream.into_split();
                let _ = tokio::io::copy(&mut from, &mut to).await;
            });
        }
    });
    let (answered, tunnel) = connect(bench.client.address, &echo_at.to_string()).await;
    assert_eq!(answered.status, 200);
    let (answered, quiet) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert_eq!(answered.status, 200);
    let mitm = Mitm::open(&bench, &[H2], None).await;
    bench.cut.cancel();
    for (name, mut stream) in [
        ("the pass-through tunnel", tunnel),
        ("the quiet tunnel", quiet),
    ] {
        let mut rest = Vec::new();
        let read = tokio::time::timeout(PROMPTLY, stream.read_to_end(&mut rest)).await;
        assert!(matches!(read, Ok(Ok(0))), "{name} stayed open: {read:?}");
    }
    tokio::time::timeout(PROMPTLY, mitm.driver)
        .await
        .expect("the intercepted connection stayed open")
        .unwrap();
}
