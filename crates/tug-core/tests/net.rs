//! Integration tests for [`tug_core::net::Connector`] over loopback sockets.
//!
//! Exercises pooled sends, TLS handshakes with an ephemeral `rcgen` authority,
//! raw HTTP/1.1 framing edge cases, and the non-pooled `call`, `pipe`, and
//! `upgrade` methods.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::convert::Infallible;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::Acceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::net::{
    Body, CallError, Chunks, Connector, Incoming, Lane, Limits, Origin, Outgoing, PipeTimeouts,
    Unsent, UpgradeOutcome,
};
use tug_core::{AccountId, Time};
use tug_providers::{
    AccessToken, AccountUuid, Cause, Grant, OutgoingBody, RefreshToken, TokenReply, prepare,
    read_token_reply, refresh_request,
};
use tug_testkit::{Account, FakeAnthropic, Gate, Reply, Rule};

/// Limits short enough that no test waits long, and wide enough that a busy
/// machine does not trip them where a test does not mean it to.
fn limits() -> Limits {
    Limits {
        max_sockets: NonZeroU32::new(8).unwrap(),
        max_queue: 4,
        queue_timeout: Duration::from_secs(5),
        headers_timeout: Duration::from_secs(5),
        body_timeout: Duration::from_secs(5),
    }
}

/// A connector with its tracker and token.
struct Net {
    connector: Arc<Connector>,
    tasks: TaskTracker,
    cancel: CancellationToken,
}

impl Net {
    fn to(base: &str, limits: Limits) -> Net {
        let origin = Origin::try_from(&base.parse::<http::Uri>().unwrap()).unwrap();
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let connector = Connector::new(origin, limits, tasks.clone(), cancel.clone()).unwrap();
        Net {
            connector: Arc::new(connector),
            tasks,
            cancel,
        }
    }

    fn status(&self) -> (u32, u32) {
        let status = self.connector.status();
        (status.active(), status.queued())
    }

    /// Sends from a task of its own, so the test can drop or watch it.
    fn spawn(&self, request: Outgoing) -> JoinHandle<Result<Incoming, Unsent>> {
        let connector = Arc::clone(&self.connector);
        tokio::spawn(async move { connector.send(lane(), request).await })
    }

    /// Waits up to five seconds for the counts of active and queued requests.
    async fn status_reaches(&self, want: (u32, u32)) {
        eventually(|| self.status() == want, || format!("{:?}", self.status())).await;
    }
}

fn lane() -> Lane {
    Lane::Account(AccountId::from(1))
}

/// Waits up to five seconds for `done`, and fails with `state` otherwise.
async fn eventually(done: impl Fn() -> bool, state: impl Fn() -> String) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never reached; last seen {}", state());
}

/// A `POST /v1/messages` with `token` as its bearer, asking for a stream.
/// `tag` goes in the query, so the fake's record says which request it was.
fn messages(token: &str, tag: &str) -> Outgoing {
    let body = Bytes::from_static(br#"{"model":"m","stream":true,"messages":[]}"#);
    let mut headers = HeaderMap::new();
    let bearer = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
    headers.insert("authorization", bearer);
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("content-length", HeaderValue::from(body.len()));
    Outgoing {
        method: Method::POST,
        target: format!("/v1/messages?n={tag}").parse().unwrap(),
        headers,
        body: Chunks::from(body),
    }
}

fn get(path: &str) -> Outgoing {
    Outgoing {
        method: Method::GET,
        target: path.parse().unwrap(),
        headers: HeaderMap::new(),
        body: Chunks::default(),
    }
}

async fn whole(body: &mut Body) -> Result<Vec<u8>, Cause> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.chunk().await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn fake() -> (FakeAnthropic, Account) {
    let a = Account::new("a");
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    (fake, a)
}

/// The `n` of each request the fake received, in order.
fn tags(fake: &FakeAnthropic) -> Vec<String> {
    fake.requests()
        .iter()
        .map(|request| request.path.rsplit("n=").next().unwrap().to_owned())
        .collect()
}

async fn open_reaches(fake: &FakeAnthropic, open: usize) {
    eventually(
        || fake.connections().open == open,
        || format!("{:?}", fake.connections()),
    )
    .await;
}

/// A server on loopback that runs `serve` on each connection it accepts.
struct Raw {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
}

impl Raw {
    async fn start<F, Fut>(serve: F) -> Raw
    where
        F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(tcp));
            }
        });
        Raw { addr, accepted }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Reads a request's head and the body its `content-length` states.
async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |length| length.trim().parse::<usize>().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    Some(head)
}

/// Reads until the peer closes, and says so.
async fn read_to_close(tcp: &mut TcpStream) -> bool {
    let mut sink = Vec::new();
    tcp.read_to_end(&mut sink).await.is_ok()
}

const CHUNKED: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";

fn chunk(data: &[u8]) -> Vec<u8> {
    let mut framed = format!("{:x}\r\n", data.len()).into_bytes();
    framed.extend_from_slice(data);
    framed.extend_from_slice(b"\r\n");
    framed
}

#[tokio::test]
async fn a_connection_is_used_again_after_its_reply_is_read_whole() {
    // Concurrent requests each open their own connection and run in parallel. A
    // barrier, not a delay: no reply goes out until all eight are held at the
    // gate. Then keep-alive: requests whose replies were read whole go on the
    // connections already open.
    let (fake, a) = fake().await;
    let gate = Gate::new();
    for _ in 0..8 {
        fake.script(Rule::next(Reply::Text("ok".to_owned())).held_by(&gate));
    }
    let net = Net::to(&fake.base_url(), limits());
    let sends: Vec<_> = (0..8)
        .map(|n| net.spawn(messages(&a.access_token, &n.to_string())))
        .collect();
    eventually(|| gate.held() == 8, || format!("{} held", gate.held())).await;
    assert_eq!(fake.connections().opened, 8);
    assert_eq!(net.status(), (8, 0));
    gate.open();
    for send in sends {
        let mut reply = send.await.unwrap().unwrap();
        assert_eq!(reply.status, 200);
        assert!(!whole(&mut reply.body).await.unwrap().is_empty());
    }
    assert_eq!(net.status(), (0, 0));

    for n in 8..16 {
        let mut reply = net
            .connector
            .send(lane(), messages(&a.access_token, &n.to_string()))
            .await
            .unwrap();
        whole(&mut reply.body).await.unwrap();
    }
    assert_eq!(
        fake.connections().opened,
        8,
        "each went on a connection already open"
    );
    assert_eq!(fake.requests().len(), 16);
}

#[tokio::test]
async fn the_queue_is_bounded_in_order_and_a_waiter_that_leaves_frees_its_place() {
    // One connection and two queue slots: a waiter that leaves frees its place
    // at once, overflow is refused immediately, the queue is served in FIFO
    // order, the head's deadline starts at the permit rather than in the queue,
    // and no refused request reaches the upstream.
    let (fake, a) = fake().await;
    let token = a.access_token.as_str();
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(1).unwrap(),
            max_queue: 2,
            headers_timeout: Duration::from_millis(200),
            ..limits()
        },
    );
    let mut hold = net
        .connector
        .send(lane(), messages(token, "hold"))
        .await
        .unwrap();
    hold.body.chunk().await.unwrap().unwrap();

    let leaving = net.spawn(messages(token, "leaving"));
    net.status_reaches((1, 1)).await;
    let first = net.spawn(messages(token, "first"));
    net.status_reaches((1, 2)).await;
    let overflow = net
        .connector
        .send(lane(), messages(token, "overflow"))
        .await;
    assert_eq!(overflow.unwrap_err(), Unsent::QueueFull);
    leaving.abort();
    net.status_reaches((1, 1)).await;
    let second = net.spawn(messages(token, "second"));
    net.status_reaches((1, 2)).await;

    // Both wait longer than the head's deadline before they are admitted.
    tokio::time::sleep(Duration::from_millis(400)).await;
    drop(hold);
    let mut first = first.await.unwrap().unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(
        net.status(),
        (1, 1),
        "the second waits for the first's body"
    );
    whole(&mut first.body).await.unwrap();
    let mut second = second.await.unwrap().unwrap();
    whole(&mut second.body).await.unwrap();
    assert_eq!(net.status(), (0, 0));
    assert_eq!(tags(&fake), ["hold", "first", "second"]);
}

#[tokio::test]
async fn a_wait_for_a_connection_ends_at_the_queue_timeout() {
    // A request that waits past its deadline is refused as the queue's, and
    // never reaches the upstream.
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(1).unwrap(),
            queue_timeout: Duration::from_millis(100),
            ..limits()
        },
    );
    let hold = net
        .connector
        .send(lane(), messages(&a.access_token, "hold"))
        .await
        .unwrap();
    let started = Instant::now();
    let expired = net
        .connector
        .send(lane(), messages(&a.access_token, "expired"));
    let expired = tokio::time::timeout(Duration::from_secs(5), expired).await;
    assert_eq!(expired.unwrap().unwrap_err(), Unsent::QueueFull);
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(net.status(), (1, 0));
    drop(hold);
    assert_eq!(net.status(), (0, 0));
    assert_eq!(tags(&fake), ["hold"]);
}

#[tokio::test]
async fn a_queue_of_zero_refuses_at_once_when_every_connection_is_busy() {
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(1).unwrap(),
            max_queue: 0,
            ..limits()
        },
    );
    let hold = net
        .connector
        .send(lane(), messages(&a.access_token, "hold"))
        .await
        .unwrap();
    let refused = net
        .connector
        .send(lane(), messages(&a.access_token, "refused"))
        .await;
    assert_eq!(refused.unwrap_err(), Unsent::QueueFull);
    drop(hold);
    let mut next = net
        .connector
        .send(lane(), messages(&a.access_token, "next"))
        .await
        .unwrap();
    whole(&mut next.body).await.unwrap();
    assert_eq!(tags(&fake), ["hold", "next"]);
}

#[tokio::test]
async fn a_head_that_does_not_come_fails_as_a_headers_timeout() {
    // The timed-out connection is closed so the next request opens a fresh one.
    let (fake, a) = fake().await;
    let never = Gate::new();
    fake.script(Rule::next(Reply::Text("late".to_owned())).held_by(&never));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            headers_timeout: Duration::from_millis(200),
            ..limits()
        },
    );
    let started = Instant::now();
    let failed = net
        .connector
        .send(lane(), messages(&a.access_token, "hung"))
        .await;
    assert_eq!(failed.unwrap_err(), Unsent::Failed(Cause::HeadersTimeout));
    assert!(Cause::HeadersTimeout.is_transient());
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(200), "{took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(net.status(), (0, 0));
    open_reaches(&fake, 0).await;

    let mut next = net
        .connector
        .send(lane(), messages(&a.access_token, "next"))
        .await
        .unwrap();
    assert_eq!(next.status, 200);
    whole(&mut next.body).await.unwrap();
    assert_eq!(fake.connections().opened, 2);
}

#[tokio::test]
async fn the_heads_deadline_covers_the_dial() {
    // The deadline starts at the permit, so a TLS handshake that never ends is
    // cut by it long before the dial's own 10 seconds.
    let silent = Raw::start(|mut tcp| async move {
        read_to_close(&mut tcp).await;
    })
    .await;
    let net = Net::to(
        &format!("https://localhost:{}", silent.addr.port()),
        Limits {
            headers_timeout: Duration::from_millis(200),
            ..limits()
        },
    );
    let failed = net.connector.send(lane(), get("/")).await;
    assert_eq!(failed.unwrap_err(), Unsent::Failed(Cause::HeadersTimeout));
    assert_eq!(net.status(), (0, 0));
}

#[tokio::test]
async fn a_body_that_goes_silent_fails_and_one_that_keeps_coming_does_not() {
    // One chunk, then silence, fails fast as a transient body timeout. The
    // connection is closed and the permit goes back.
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let silence = Duration::from_millis(200);
    let net = Net::to(
        &fake.base_url(),
        Limits {
            headers_timeout: Duration::from_millis(100),
            body_timeout: silence,
            ..limits()
        },
    );
    let mut stalled = net
        .connector
        .send(lane(), messages(&a.access_token, "stall"))
        .await
        .unwrap();
    stalled.body.chunk().await.unwrap().unwrap();
    let started = Instant::now();
    assert_eq!(stalled.body.chunk().await, Err(Cause::BodyTimeout));
    assert!(started.elapsed() >= silence);
    assert!(Cause::BodyTimeout.is_transient());
    assert_eq!(net.status(), (0, 0));
    assert_eq!(
        stalled.body.chunk().await,
        Ok(None),
        "a failed body stays ended"
    );
    open_reaches(&fake, 0).await;

    // Chunks that keep arriving within the silence limit are never cut off,
    // even when the total body duration exceeds both headers and body timeouts.
    let paced = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        tcp.write_all(CHUNKED).await.unwrap();
        for n in 0..6 {
            tcp.write_all(&chunk(format!("event {n}\n").as_bytes()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        tcp.write_all(b"0\r\n\r\n").await.unwrap();
        read_to_close(&mut tcp).await;
    })
    .await;
    let net = Net::to(
        &paced.base(),
        Limits {
            body_timeout: silence,
            ..limits()
        },
    );
    let started = Instant::now();
    let mut reply = net.connector.send(lane(), get("/paced")).await.unwrap();
    let text = String::from_utf8(whole(&mut reply.body).await.unwrap()).unwrap();
    assert_eq!(text.lines().count(), 6, "{text}");
    assert!(started.elapsed() > silence + Duration::from_millis(100));
}

#[tokio::test]
async fn only_a_wait_for_the_next_frame_counts_as_silence() {
    // The body silence timer counts only time spent waiting on the upstream;
    // pauses taken by the reader between polls do not spend the allowance.
    let slow = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        tcp.write_all(CHUNKED).await.unwrap();
        tcp.write_all(&chunk(b"first\n")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        tcp.write_all(&chunk(b"second\n")).await.unwrap();
        tcp.write_all(b"0\r\n\r\n").await.unwrap();
        read_to_close(&mut tcp).await;
    })
    .await;
    let net = Net::to(
        &slow.base(),
        Limits {
            body_timeout: Duration::from_millis(300),
            ..limits()
        },
    );
    let mut reply = net.connector.send(lane(), get("/slow")).await.unwrap();
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "first\n");
    // The reader is busy for 400 ms, then waits about 100 ms for the next.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "second\n");
    assert_eq!(reply.body.chunk().await, Ok(None));
}

#[tokio::test]
async fn dropping_a_body_closes_its_connection_and_frees_its_permit() {
    // A client that leaves while the upstream is silent frees the connection at
    // once, not at the body's limit, which is a minute here.
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            body_timeout: Duration::from_secs(60),
            ..limits()
        },
    );
    let mut stalled = net
        .connector
        .send(lane(), messages(&a.access_token, "stall"))
        .await
        .unwrap();
    stalled.body.chunk().await.unwrap().unwrap();
    assert_eq!(net.status(), (1, 0));
    assert_eq!(fake.connections().open, 1);
    drop(stalled);
    assert_eq!(net.status(), (0, 0));
    open_reaches(&fake, 0).await;
    // Only the driver's task was ended: the connector's own still runs.
    eventually(
        || net.tasks.len() == 1,
        || format!("{} tasks", net.tasks.len()),
    )
    .await;

    let mut next = net
        .connector
        .send(lane(), messages(&a.access_token, "next"))
        .await
        .unwrap();
    whole(&mut next.body).await.unwrap();
    assert_eq!(
        fake.connections().opened,
        2,
        "the dropped one was not used again"
    );
}

#[tokio::test]
async fn a_reader_that_stops_stops_the_upstream() {
    // The body passes back-pressure on to the socket. The server offers 256 MiB
    // as fast as the socket takes it; while the reader holds still, the server
    // is held to what the socket buffers and hyper's one read buffer take, and
    // it goes on when the reader does.
    const OFFERED: u64 = 256 * 1024 * 1024;
    let written = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&written);
    let endless = Raw::start(move |mut tcp| {
        let count = Arc::clone(&count);
        async move {
            read_request(&mut tcp).await.unwrap();
            tcp.write_all(CHUNKED).await.unwrap();
            let block = chunk(&vec![b'x'; 64 * 1024]);
            while count.load(Ordering::SeqCst) < OFFERED {
                if tcp.write_all(&block).await.is_err() {
                    return;
                }
                count.fetch_add(block.len() as u64, Ordering::SeqCst);
            }
        }
    })
    .await;
    let net = Net::to(&endless.base(), limits());
    let mut reply = net.connector.send(lane(), get("/endless")).await.unwrap();
    reply.body.chunk().await.unwrap().unwrap();

    let held = settled(&written).await;
    assert!(
        held < 64 * 1024 * 1024,
        "the server wrote {held} bytes to a reader that stopped"
    );
    for _ in 0..64 {
        reply.body.chunk().await.unwrap().unwrap();
    }
    let resumed = settled(&written).await;
    assert!(
        resumed > held,
        "reading on let the server go on: {held} then {resumed}"
    );
    assert!(resumed < OFFERED);
    drop(reply);
    assert_eq!(net.status(), (0, 0));
}

/// The count once it has stopped growing for 200 ms.
async fn settled(count: &AtomicU64) -> u64 {
    let mut last = count.load(Ordering::SeqCst);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let now = count.load(Ordering::SeqCst);
        if now == last {
            return now;
        }
        last = now;
    }
    panic!("the count never settled: {last}");
}

/// A test authority's server settings, with a certificate for `localhost`
/// that the authority signed. No client trusts the authority.
fn private_authority() -> Arc<ServerConfig> {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_key = KeyPair::generate().unwrap();
    let issuer = Issuer::new(ca, ca_key);
    let mut leaf = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_certificate = leaf.signed_by(&leaf_key, &issuer).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let server = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_certificate.der().clone()], key)
        .unwrap();
    Arc::new(server)
}

/// What the TLS server read of the client's hello.
#[derive(Debug, Default, Clone)]
struct Hello {
    server_name: Option<String>,
    alpn: Vec<Vec<u8>>,
}

#[tokio::test]
async fn tls_offers_http11_alone_and_a_private_authority_is_not_trusted() {
    let config = private_authority();
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let server = Raw::start(move |tcp| {
        let (config, record) = (Arc::clone(&config), Arc::clone(&record));
        async move {
            let start = LazyConfigAcceptor::new(Acceptor::default(), tcp)
                .await
                .unwrap();
            let hello = start.client_hello();
            *record.lock().unwrap() = Some(Hello {
                server_name: hello.server_name().map(str::to_owned),
                alpn: hello
                    .alpn()
                    .into_iter()
                    .flatten()
                    .map(<[u8]>::to_vec)
                    .collect(),
            });
            // The client refuses the certificate and ends the handshake.
            assert!(start.into_stream(config).await.is_err());
        }
    })
    .await;
    let net = Net::to(
        &format!("https://localhost:{}", server.addr.port()),
        limits(),
    );
    let failed = net.connector.send(lane(), get("/")).await;
    assert_eq!(failed.unwrap_err(), Unsent::Failed(Cause::Other));
    assert!(!Cause::Other.is_transient(), "another account may be tried");
    let hello = seen.lock().unwrap().clone().unwrap();
    assert_eq!(hello.server_name.as_deref(), Some("localhost"));
    assert_eq!(hello.alpn, [b"http/1.1".to_vec()]);
    assert_eq!(net.status(), (0, 0));
}

/// The child half of [`a_proxy_variable_changes_nothing`]: it runs in a
/// process of its own whose environment names a proxy.
#[tokio::test]
#[ignore = "run by a_proxy_variable_changes_nothing, with the proxy variables set"]
async fn child_sends_with_the_proxy_variables_set() {
    let upstream = std::env::var("TUG_NET_TEST_UPSTREAM").unwrap();
    let token = std::env::var("TUG_NET_TEST_TOKEN").unwrap();
    assert!(
        std::env::var("HTTPS_PROXY")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let net = Net::to(&upstream, limits());
    let mut reply = net
        .connector
        .send(lane(), messages(&token, "child"))
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    whole(&mut reply.body).await.unwrap();
}

#[tokio::test]
async fn a_proxy_variable_changes_nothing() {
    // Direct upstream dials must ignore proxy environment variables (in MITM
    // mode those variables point back at Tug itself). Run a child process with
    // all proxy env vars pointed at a decoy listener and verify nothing hits it.
    let (fake, a) = fake().await;
    let decoy = Raw::start(|mut tcp| async move {
        read_to_close(&mut tcp).await;
    })
    .await;
    let proxy = format!("http://127.0.0.1:{}", decoy.addr.port());
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "child_sends_with_the_proxy_variables_set",
            "--exact",
            "--ignored",
            "--quiet",
        ])
        .env("TUG_NET_TEST_UPSTREAM", fake.base_url())
        .env("TUG_NET_TEST_TOKEN", &a.access_token)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for name in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        child.env(name, &proxy);
    }
    let output = child.output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    assert_eq!(tags(&fake), ["child"]);
    assert_eq!(decoy.accepted(), 0);
}

#[tokio::test]
async fn a_send_dropped_in_the_queue_leaves_it_and_dials_nothing() {
    // Dropping a send while queued releases its slot without dialing.
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(1).unwrap(),
            ..limits()
        },
    );
    let hold = net
        .connector
        .send(lane(), messages(&a.access_token, "hold"))
        .await
        .unwrap();
    let waiting = net.spawn(messages(&a.access_token, "waiting"));
    net.status_reaches((1, 1)).await;
    waiting.abort();
    net.status_reaches((1, 0)).await;
    drop(hold);
    assert_eq!(net.status(), (0, 0));
    assert_eq!(fake.connections().opened, 1);
    assert_eq!(tags(&fake), ["hold"]);
}

#[tokio::test]
async fn a_send_dropped_while_dialing_gives_its_permit_back() {
    // Dropping a send during a stalled TLS handshake closes the socket,
    // returns the permit, and spawns no connection driver.
    let (accepted, mut dialing) = tokio::sync::mpsc::channel::<()>(1);
    let closed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&closed);
    let silent = Raw::start(move |mut tcp| {
        let (accepted, count) = (accepted.clone(), Arc::clone(&count));
        async move {
            accepted.send(()).await.unwrap();
            if read_to_close(&mut tcp).await {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let net = Net::to(
        &format!("https://localhost:{}", silent.addr.port()),
        limits(),
    );
    tokio::select! {
        _ = net.connector.send(lane(), get("/")) => panic!("the dial never ends"),
        _ = dialing.recv() => {}
    }
    assert_eq!(net.status(), (0, 0));
    eventually(|| closed.load(Ordering::SeqCst) == 1, || "open".to_owned()).await;
    assert_eq!(net.tasks.len(), 1, "the connector's own task alone");
}

#[tokio::test]
async fn a_send_dropped_while_waiting_for_the_head_closes_its_connection() {
    // Dropping a send while waiting for response headers closes the socket
    // and returns the permit.
    let (requested, mut waiting) = oneshot::channel::<()>();
    let requested = Arc::new(Mutex::new(Some(requested)));
    let closed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&closed);
    let mute = Raw::start(move |mut tcp| {
        let (requested, count) = (Arc::clone(&requested), Arc::clone(&count));
        async move {
            read_request(&mut tcp).await.unwrap();
            requested.lock().unwrap().take().unwrap().send(()).unwrap();
            if read_to_close(&mut tcp).await {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let net = Net::to(&mute.base(), limits());
    tokio::select! {
        _ = net.connector.send(lane(), get("/")) => panic!("no head ever comes"),
        _ = &mut waiting => {}
    }
    assert_eq!(net.status(), (0, 0));
    eventually(|| closed.load(Ordering::SeqCst) == 1, || "open".to_owned()).await;
    eventually(
        || net.tasks.len() == 1,
        || format!("{} tasks", net.tasks.len()),
    )
    .await;
}

#[tokio::test]
async fn a_request_goes_up_as_prepared_with_the_origins_host() {
    // The three parts of a spliced body go up whole and in order, behind the
    // prepared headers, the target as the client sent it, and `host` from
    // the origin.
    let (fake, a) = fake().await;
    let raw = r#"{"model":"m","metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\"}"},"messages":[]}"#;
    let uuid = "11111111-2222-3333-4444-555555555555";
    let mut client = HeaderMap::new();
    client.insert("content-type", HeaderValue::from_static("application/json"));
    client.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    client.insert("host", HeaderValue::from_static("client.example"));
    let outgoing = OutgoingBody::new("/v1/messages", &client, Bytes::from_static(raw.as_bytes()));
    let token = AccessToken::new(&a.access_token).unwrap();
    let account = AccountUuid::try_from(uuid).unwrap();
    let (headers, body) = prepare(
        &Method::POST,
        &client,
        &outgoing,
        &token,
        Some(&account),
        tug_providers::WirePolicy::default(),
    )
    .into_parts();
    let net = Net::to(&fake.base_url(), limits());
    let mut reply = net
        .connector
        .send(
            lane(),
            Outgoing {
                method: Method::POST,
                target: "/v1/messages?beta=true".parse().unwrap(),
                headers,
                body: Chunks::from(body),
            },
        )
        .await
        .unwrap();
    whole(&mut reply.body).await.unwrap();
    let got = &fake.requests()[0];
    assert_eq!(got.method, "POST");
    assert_eq!(got.path, "/v1/messages?beta=true");
    assert_eq!(got.account.as_ref(), Some(&a.id));
    assert_eq!(
        got.header("host"),
        Some(fake.base_url().trim_start_matches("http://"))
    );
    assert_eq!(got.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        got.header("content-length"),
        Some(raw.len().to_string().as_str())
    );
    assert_eq!(
        got.headers
            .iter()
            .filter(|(name, _)| name == "host")
            .count(),
        1
    );
    let sent = raw.replace("4c39e915-eb47-450d-9bf4-4cbbcd049a08", uuid);
    assert_eq!(String::from_utf8(got.body.clone()).unwrap(), sent);
}

#[tokio::test]
async fn a_redirect_is_handed_back_and_not_followed() {
    // Redirects are returned verbatim to callers rather than followed.
    let elsewhere = Raw::start(|mut tcp| async move {
        read_to_close(&mut tcp).await;
    })
    .await;
    let location = format!("{}/elsewhere", elsewhere.base());
    let reply = format!("HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\n\r\n");
    let moved = Raw::start(move |mut tcp| {
        let reply = reply.clone();
        async move {
            read_request(&mut tcp).await.unwrap();
            tcp.write_all(reply.as_bytes()).await.unwrap();
            read_to_close(&mut tcp).await;
        }
    })
    .await;
    let net = Net::to(&moved.base(), limits());
    let mut reply = net.connector.send(lane(), get("/moved")).await.unwrap();
    assert_eq!(reply.status, 302);
    assert_eq!(reply.headers["location"], location.as_str());
    assert_eq!(reply.body.chunk().await, Ok(None));
    assert_eq!(elsewhere.accepted(), 0);
    assert_eq!(moved.accepted(), 1);
}

#[tokio::test]
async fn a_body_cut_after_its_head_fails_as_a_reset_and_its_connection_is_not_kept() {
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::CutStream));
    let net = Net::to(&fake.base_url(), limits());
    let mut cut = net
        .connector
        .send(lane(), messages(&a.access_token, "cut"))
        .await
        .unwrap();
    assert_eq!(cut.status, 200);
    cut.body.chunk().await.unwrap().unwrap();
    assert_eq!(cut.body.chunk().await, Err(Cause::ConnectionReset));
    assert_eq!(net.status(), (0, 0));
    let mut next = net
        .connector
        .send(lane(), messages(&a.access_token, "next"))
        .await
        .unwrap();
    whole(&mut next.body).await.unwrap();
    assert_eq!(fake.connections().opened, 2);
}

#[tokio::test]
async fn a_connection_the_upstream_closed_while_idle_is_not_used() {
    // The server answers one request on each connection and then closes it.
    // The second request must not fail on the first's dead connection.
    let once = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .await
            .unwrap();
    })
    .await;
    let net = Net::to(&once.base(), limits());
    for _ in 0..2 {
        let mut reply = net.connector.send(lane(), get("/once")).await.unwrap();
        assert_eq!(whole(&mut reply.body).await.unwrap(), b"ok");
        // Long enough for the driver to read the server's close.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(once.accepted(), 2);
}

#[tokio::test]
async fn a_reply_with_no_body_dropped_unread_leaves_its_connection_for_the_next() {
    // hyper knows a 204 is whole at its head, so dropping it is a clean end.
    let empty = Raw::start(|mut tcp| async move {
        while read_request(&mut tcp).await.is_some() {
            tcp.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .unwrap();
        }
    })
    .await;
    let net = Net::to(&empty.base(), limits());
    for _ in 0..3 {
        let reply = net.connector.send(lane(), get("/empty")).await.unwrap();
        assert_eq!(reply.status, 204);
        drop(reply);
        assert_eq!(net.status(), (0, 0));
    }
    assert_eq!(empty.accepted(), 1);
}

#[tokio::test]
async fn a_reply_dropped_after_its_last_byte_is_reused_once_hyper_has_finished_it() {
    // The reader takes the whole body and drops the reply without asking for
    // its end, and the next request starts at once. hyper may not have
    // finished the first exchange yet; the connection is taken when it
    // has, and is not handed a request it would refuse as not ready.
    let keep = Raw::start(|mut tcp| async move {
        while read_request(&mut tcp).await.is_some() {
            tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
        }
    })
    .await;
    let net = Net::to(&keep.base(), limits());
    for _ in 0..3 {
        let mut reply = net.connector.send(lane(), get("/keep")).await.unwrap();
        assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "ok");
        drop(reply);
    }
    assert_eq!(keep.accepted(), 1);
    assert_eq!(net.status(), (0, 0));
}

#[tokio::test]
async fn a_connection_closed_by_the_upstream_mid_head_is_a_reset() {
    let rude = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-le")
            .await
            .unwrap();
    })
    .await;
    let net = Net::to(&rude.base(), limits());
    let failed = net.connector.send(lane(), get("/")).await;
    assert_eq!(failed.unwrap_err(), Unsent::Failed(Cause::ConnectionReset));
    assert_eq!(net.status(), (0, 0));

    // Port 1 is never given to a listener on port 0, so no test running
    // beside this one can take it, as it can take a port just let go of.
    let refused = Net::to("http://127.0.0.1:1", limits());
    let failed = refused.connector.send(lane(), get("/")).await;
    assert_eq!(
        failed.unwrap_err(),
        Unsent::Failed(Cause::ConnectionRefused)
    );
    assert_eq!(refused.status(), (0, 0));
}

#[tokio::test]
async fn shutting_down_ends_every_connection_and_task() {
    // One body streaming, one request waiting for its head and one for a
    // permit. Cancelling the token ends them all, and the tracker empties.
    // An idle connection at shutdown is in `net.rs`'s own tests.
    let (fake, a) = fake().await;
    let token = a.access_token.as_str();
    let never = Gate::new();
    fake.script(Rule::next(Reply::StallStream));
    fake.script(Rule::next(Reply::Text("late".to_owned())).held_by(&never));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(2).unwrap(),
            ..limits()
        },
    );
    let mut streaming = net
        .connector
        .send(lane(), messages(token, "stream"))
        .await
        .unwrap();
    streaming.body.chunk().await.unwrap().unwrap();
    let held = net.spawn(messages(token, "held"));
    eventually(|| never.held() == 1, || "not held".to_owned()).await;
    let queued = net.spawn(messages(token, "queued"));
    net.status_reaches((2, 1)).await;
    assert_eq!(fake.connections().open, 2);

    net.cancel.cancel();
    assert_eq!(
        held.await.unwrap().unwrap_err(),
        Unsent::Failed(Cause::Aborted)
    );
    assert_eq!(
        queued.await.unwrap().unwrap_err(),
        Unsent::Failed(Cause::Aborted)
    );
    let ended = streaming.body.chunk().await;
    assert!(ended.is_err(), "{ended:?}");
    net.tasks.close();
    tokio::time::timeout(Duration::from_secs(5), net.tasks.wait())
        .await
        .unwrap();
    open_reaches(&fake, 0).await;
    assert_eq!(net.status(), (0, 0));
    let late = net.connector.send(lane(), messages(token, "late")).await;
    assert_eq!(late.unwrap_err(), Unsent::Failed(Cause::Aborted));
    assert_eq!(tags(&fake), ["stream", "held"]);
}

#[test]
fn debug_shows_no_header_value_and_no_body() {
    let request = messages("secret-token", "debug");
    let shown = format!("{request:?}");
    assert!(!shown.contains("secret-token"), "{shown}");
    assert!(!shown.contains("model"), "{shown}");
    assert!(shown.contains("authorization"), "{shown}");
}

/// A refresh of `token` at `base`'s token endpoint.
fn refresh(base: &str, token: &str) -> tug_providers::AuthRequest {
    let endpoint: http::Uri = format!("{base}/v1/oauth/token").parse().unwrap();
    refresh_request(&RefreshToken::new(token).unwrap(), &endpoint)
}

#[tokio::test]
async fn a_call_reads_its_reply_whole_on_a_connection_of_its_own_and_takes_no_permit() {
    // Auth and profile calls run outside the admission gate: even with the
    // single permit held by a stream and zero queue slots, a refresh still
    // connects to the token endpoint, reads the full reply, and closes.
    let (fake, a) = fake().await;
    fake.script(Rule::next(Reply::StallStream));
    let net = Net::to(
        &fake.base_url(),
        Limits {
            max_sockets: NonZeroU32::new(1).unwrap(),
            max_queue: 0,
            ..limits()
        },
    );
    let mut hold = net
        .connector
        .send(lane(), messages(&a.access_token, "hold"))
        .await
        .unwrap();
    hold.body.chunk().await.unwrap().unwrap();
    let reply = net
        .connector
        .call(
            lane(),
            refresh(&fake.base_url(), &a.refresh_token),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    let sent = RefreshToken::new(&a.refresh_token).unwrap();
    let read = read_token_reply(
        reply.status(),
        reply.headers(),
        reply.body(),
        Grant::Refresh(&sent),
        Time::from_millis(1_800_000_000_000),
    );
    let TokenReply::Granted(tokens) = read else {
        panic!("not granted: {read:?}");
    };
    assert_eq!(tokens.access().expose(), fake.tokens(&a.id).unwrap().access);
    let got = fake.requests().pop().unwrap();
    assert_eq!(
        (got.method.as_str(), got.path.as_str()),
        ("POST", "/v1/oauth/token")
    );
    assert_eq!(got.account.as_ref(), Some(&a.id));
    assert_eq!(
        got.header("host"),
        Some(fake.base_url().trim_start_matches("http://"))
    );
    assert_eq!(net.status(), (1, 0), "the permit is the stream's alone");
    open_reaches(&fake, 1).await;
    drop(hold);
}

#[tokio::test]
async fn a_call_ends_at_its_limit_and_a_reply_over_a_mebibyte_is_refused() {
    // Each call is bounded by its timeout, reporting an ambiguous `Aborted`
    // once dispatched and closing the socket.
    let closed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&closed);
    let silent = Raw::start(move |mut tcp| {
        let count = Arc::clone(&count);
        async move {
            read_request(&mut tcp).await.unwrap();
            if read_to_close(&mut tcp).await {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let net = Net::to("http://127.0.0.1:9", limits());
    let started = Instant::now();
    let failed = net
        .connector
        .call(
            lane(),
            refresh(&silent.base(), "fake-refresh"),
            Duration::from_millis(200),
        )
        .await;
    assert_eq!(failed.unwrap_err(), CallError::Ambiguous(Cause::Aborted));
    assert!(started.elapsed() >= Duration::from_millis(200));
    eventually(|| closed.load(Ordering::SeqCst) == 1, || "open".to_owned()).await;

    let big = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        let body = vec![b'x'; 2 * 1024 * 1024];
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
        tcp.write_all(head.as_bytes()).await.unwrap();
        let _ = tcp.write_all(&body).await;
    })
    .await;
    let refused = net
        .connector
        .call(
            lane(),
            refresh(&big.base(), "fake-refresh"),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(refused.unwrap_err(), CallError::Ambiguous(Cause::Other));

    let elsewhere = refresh_request(
        &RefreshToken::new("fake-refresh").unwrap(),
        &"ftp://upstream.example/token".parse().unwrap(),
    );
    let refused = net
        .connector
        .call(lane(), elsewhere, Duration::from_secs(5))
        .await;
    assert_eq!(refused.unwrap_err(), CallError::PreSend(Cause::Other));
}

#[tokio::test]
async fn a_call_under_way_is_not_cut_by_shutdown() {
    // Once a refresh token has gone out the provider may have rotated it,
    // and its reply holds the only copy of the new one: the connector's
    // shutdown lets the call finish.
    let (heard, mut hearing) = mpsc::channel::<()>(1);
    let (answer, answering) = oneshot::channel::<()>();
    let answering = Arc::new(Mutex::new(Some(answering)));
    let late = Raw::start(move |mut tcp| {
        let (heard, answering) = (heard.clone(), Arc::clone(&answering));
        async move {
            read_request(&mut tcp).await.unwrap();
            heard.send(()).await.unwrap();
            let go = answering.lock().unwrap().take().unwrap();
            go.await.unwrap();
            tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                .await
                .unwrap();
        }
    })
    .await;
    let net = Net::to("http://127.0.0.1:9", limits());
    let connector = Arc::clone(&net.connector);
    let base = late.base();
    let call = tokio::spawn(async move {
        connector
            .call(
                lane(),
                refresh(&base, "fake-refresh"),
                Duration::from_secs(5),
            )
            .await
    });
    hearing.recv().await.unwrap();
    net.cancel.cancel();
    answer.send(()).unwrap();
    let reply = call.await.unwrap().unwrap();
    assert_eq!(
        (reply.status().as_u16(), reply.body().as_ref()),
        (200, &b"{}"[..])
    );
}

/// A request body fed by the test, frame by frame, of no size known ahead,
/// so that it goes chunked.
struct Feed(mpsc::Receiver<Bytes>);

impl hyper::body::Body for Feed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Infallible>>> {
        self.get_mut()
            .0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|chunk| Ok(hyper::body::Frame::data(chunk))))
    }
}

/// Reads one chunk of a chunked body: its data, empty for the last.
async fn read_chunk(tcp: &mut TcpStream) -> Vec<u8> {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        line.push(tcp.read_u8().await.unwrap());
    }
    let size = std::str::from_utf8(&line).unwrap().trim_end();
    let size = usize::from_str_radix(size, 16).unwrap();
    let mut data = vec![0; size + 2];
    tcp.read_exact(&mut data).await.unwrap();
    data.truncate(size);
    data
}

#[tokio::test]
async fn a_pipe_streams_both_ways_to_the_addresses_given() {
    // Piped relays run outside the admission gate on a dedicated connection.
    // The echo server writes headers immediately and echoes each chunk before
    // the next is sent. `.invalid` never resolves (RFC 6761), proving the
    // explicit address list is dialed directly.
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    let echo = Raw::start(move |mut tcp| {
        let seen = Arc::clone(&seen);
        async move {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(tcp.read_u8().await.unwrap());
            }
            seen.lock().unwrap().push(String::from_utf8(head).unwrap());
            tcp.write_all(CHUNKED).await.unwrap();
            loop {
                let data = read_chunk(&mut tcp).await;
                tcp.write_all(&chunk(&data)).await.unwrap();
                if data.is_empty() {
                    tcp.write_all(b"\r\n").await.unwrap();
                    break;
                }
            }
            read_to_close(&mut tcp).await;
        }
    })
    .await;
    let net = Net::to("http://127.0.0.1:9", limits());
    let to = Origin::try_from(&"http://upstream.invalid".parse::<http::Uri>().unwrap()).unwrap();
    let (feed, body) = mpsc::channel(1);
    let request = http::Request::post("http://upstream.invalid/echo?x=1")
        .header("host", "client.example")
        .body(Feed(body))
        .unwrap();
    feed.send(Bytes::from_static(b"one")).await.unwrap();
    let mut reply = net
        .connector
        .pipe(
            Lane::Ephemeral,
            &to,
            Some(&[echo.addr]),
            net.connector.limits().pipe_timeouts(),
            request,
        )
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(net.status(), (0, 0), "no permit is taken");
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "one");
    feed.send(Bytes::from_static(b"two")).await.unwrap();
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "two");
    drop(feed);
    assert_eq!(reply.body.chunk().await, Ok(None));
    let head = heads.lock().unwrap()[0].clone();
    assert!(head.starts_with("POST /echo?x=1 HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("host: upstream.invalid\r\n"), "{head}");
    assert!(!head.contains("client.example"), "{head}");
}

#[tokio::test]
async fn a_pipe_keeps_the_deadlines_of_a_pooled_send() {
    // Bounded piped requests inherit the connector's deadlines: a missing head
    // fails with HeadersTimeout, body silence fails with BodyTimeout, and
    // dropping the body closes the connection.
    let mute = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        read_to_close(&mut tcp).await;
    })
    .await;
    let short = Limits {
        headers_timeout: Duration::from_millis(200),
        body_timeout: Duration::from_millis(200),
        ..limits()
    };
    let net = Net::to("http://127.0.0.1:9", short);
    let get = |base: &str| {
        http::Request::get(format!("{base}/"))
            .body(Chunks::default())
            .unwrap()
    };
    let origin = |base: &str| Origin::try_from(&base.parse::<http::Uri>().unwrap()).unwrap();
    let failed = net
        .connector
        .pipe(
            Lane::Ephemeral,
            &origin(&mute.base()),
            None,
            short.pipe_timeouts(),
            get(&mute.base()),
        )
        .await;
    assert_eq!(failed.unwrap_err(), Cause::HeadersTimeout);

    let closed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&closed);
    let stall = Raw::start(move |mut tcp| {
        let count = Arc::clone(&count);
        async move {
            read_request(&mut tcp).await.unwrap();
            tcp.write_all(CHUNKED).await.unwrap();
            tcp.write_all(&chunk(b"first\n")).await.unwrap();
            if read_to_close(&mut tcp).await {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let mut reply = net
        .connector
        .pipe(
            Lane::Ephemeral,
            &origin(&stall.base()),
            None,
            short.pipe_timeouts(),
            get(&stall.base()),
        )
        .await
        .unwrap();
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "first\n");
    assert_eq!(reply.body.chunk().await, Err(Cause::BodyTimeout));
    eventually(|| closed.load(Ordering::SeqCst) == 1, || "open".to_owned()).await;

    let mut reply = net
        .connector
        .pipe(
            Lane::Ephemeral,
            &origin(&stall.base()),
            None,
            short.pipe_timeouts(),
            get(&stall.base()),
        )
        .await
        .unwrap();
    reply.body.chunk().await.unwrap().unwrap();
    drop(reply);
    eventually(|| closed.load(Ordering::SeqCst) == 2, || "open".to_owned()).await;
    assert_eq!(net.status(), (0, 0));

    net.cancel.cancel();
    let stopped = net
        .connector
        .pipe(
            Lane::Ephemeral,
            &origin(&stall.base()),
            None,
            short.pipe_timeouts(),
            get(&stall.base()),
        )
        .await;
    assert_eq!(stopped.unwrap_err(), Cause::Aborted);
}

#[tokio::test]
async fn lanes_isolate_connections_ephemeral_drops_and_eviction_closes_account_lane() {
    let keep = Raw::start(|mut tcp| async move {
        let port = tcp.peer_addr().unwrap().port();
        let body = port.to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        while read_request(&mut tcp).await.is_some() {
            if tcp.write_all(reply.as_bytes()).await.is_err() {
                break;
            }
        }
    })
    .await;
    let net = Net::to(&keep.base(), limits());
    let ask_port = |lane: Lane| {
        let connector = Arc::clone(&net.connector);
        async move {
            let mut reply = connector.send(lane, get("/port")).await.unwrap();
            String::from_utf8(whole(&mut reply.body).await.unwrap()).unwrap()
        }
    };

    let a1 = Lane::Account(AccountId::from(1));
    let a2 = Lane::Account(AccountId::from(2));
    let cc = Lane::ClientCredential;
    let eph = Lane::Ephemeral;

    let p1_first = ask_port(a1).await;
    let p1_second = ask_port(a1).await;
    assert_eq!(p1_first, p1_second, "same account reuses keep-alive socket");

    let p2_first = ask_port(a2).await;
    assert_ne!(p1_first, p2_first, "distinct accounts never share sockets");
    assert_eq!(ask_port(a2).await, p2_first);

    let pcc_first = ask_port(cc).await;
    assert_ne!(pcc_first, p1_first);
    assert_ne!(pcc_first, p2_first);
    assert_eq!(ask_port(cc).await, pcc_first);

    // Ephemeral dials fresh each time and holds permit until body end.
    let mut eph_reply = net.connector.send(eph, get("/eph")).await.unwrap();
    assert_eq!(net.status(), (1, 0), "ephemeral holds permit while reading");
    let peph_first = String::from_utf8(whole(&mut eph_reply.body).await.unwrap()).unwrap();
    assert_eq!(net.status(), (0, 0));
    let peph_second = ask_port(eph).await;
    assert_ne!(peph_first, peph_second, "ephemeral never pools sockets");

    // Evicting account 1 closes its parked socket without disturbing account 2.
    net.connector.evict_lane(AccountId::from(1));
    let p1_after = ask_port(a1).await;
    assert_ne!(p1_after, p1_first, "evicted account dialed fresh");
    assert_eq!(
        ask_port(a2).await,
        p2_first,
        "other account kept its warm socket"
    );
}

#[tokio::test]
async fn a_stream_pipe_has_no_header_or_body_silence_timeout_and_cancels_cleanly() {
    let slow = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        // Exceed headers_timeout (100 ms) before answering.
        tokio::time::sleep(Duration::from_millis(220)).await;
        tcp.write_all(CHUNKED).await.unwrap();
        tcp.write_all(&chunk(b"first\n")).await.unwrap();
        // Exceed body_timeout (100 ms) between frames.
        tokio::time::sleep(Duration::from_millis(220)).await;
        tcp.write_all(&chunk(b"second\n")).await.unwrap();
        tcp.write_all(b"0\r\n\r\n").await.unwrap();
        read_to_close(&mut tcp).await;
    })
    .await;
    let short = Limits {
        headers_timeout: Duration::from_millis(100),
        body_timeout: Duration::from_millis(100),
        ..limits()
    };
    let net = Net::to("http://127.0.0.1:9", short);
    let to = Origin::try_from(&slow.base().parse::<http::Uri>().unwrap()).unwrap();
    let req = http::Request::get(format!("{}/events", slow.base()))
        .body(Chunks::default())
        .unwrap();
    let mut reply = net
        .connector
        .pipe(Lane::ClientCredential, &to, None, PipeTimeouts::Stream, req)
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "first\n");
    assert_eq!(reply.body.chunk().await.unwrap().unwrap(), "second\n");
    assert_eq!(reply.body.chunk().await, Ok(None));

    // Cancellation still aborts an untimed Stream pipe waiting on headers.
    let mute = Raw::start(|mut tcp| async move {
        read_request(&mut tcp).await.unwrap();
        read_to_close(&mut tcp).await;
    })
    .await;
    let to_mute = Origin::try_from(&mute.base().parse::<http::Uri>().unwrap()).unwrap();
    let connector = Arc::clone(&net.connector);
    let base = mute.base();
    let pending = tokio::spawn(async move {
        let req = http::Request::get(format!("{base}/wait"))
            .body(Chunks::default())
            .unwrap();
        connector
            .pipe(
                Lane::ClientCredential,
                &to_mute,
                None,
                PipeTimeouts::Stream,
                req,
            )
            .await
    });
    eventually(|| mute.accepted() == 1, || "not accepted".to_owned()).await;
    net.cancel.cancel();
    assert_eq!(pending.await.unwrap().unwrap_err(), Cause::Aborted);
}

#[tokio::test]
async fn upgrade_relays_bidirectional_bytes_on_101_and_returns_body_on_rejection() {
    let ws = Raw::start(|mut tcp| async move {
        let head = read_request(&mut tcp).await.unwrap();
        if head.starts_with("GET /reject ") {
            let body = r#"{"error":"forbidden"}"#;
            let reply = format!(
                "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            tcp.write_all(reply.as_bytes()).await.unwrap();
            return;
        }
        tcp.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = [0u8; 5];
        tcp.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        tcp.write_all(b"world").await.unwrap();
        let _ = tcp.shutdown().await;
    })
    .await;
    let net = Net::to(&ws.base(), limits());
    let to = Origin::try_from(&ws.base().parse::<http::Uri>().unwrap()).unwrap();

    // 101 Switching Protocols upgrades cleanly and exchanges raw bytes.
    let req = http::Request::get("/ws")
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .body(Chunks::default())
        .unwrap();
    let outcome = net
        .connector
        .upgrade(Lane::ClientCredential, &to, req)
        .await
        .unwrap();
    let UpgradeOutcome::Switched {
        status,
        headers,
        upstream,
    } = outcome
    else {
        panic!("expected Switched, got {outcome:?}");
    };
    assert_eq!(status, http::StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(headers["upgrade"], "websocket");
    let upgraded = upstream.ready().await.unwrap();
    let mut io = hyper_util::rt::TokioIo::new(upgraded);
    io.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    io.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"world");

    // Non-101 rejection preserves full status, headers, and body.
    let reject_req = http::Request::get("/reject")
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .body(Chunks::default())
        .unwrap();
    let outcome = net
        .connector
        .upgrade(Lane::ClientCredential, &to, reject_req)
        .await
        .unwrap();
    let UpgradeOutcome::Rejected(mut incoming) = outcome else {
        panic!("expected Rejected, got {outcome:?}");
    };
    assert_eq!(incoming.status, http::StatusCode::FORBIDDEN);
    assert_eq!(
        whole(&mut incoming.body).await.unwrap(),
        br#"{"error":"forbidden"}"#
    );
}

#[tokio::test]
async fn call_distinguishes_presend_refusal_from_postsend_reset() {
    let net = Net::to("http://127.0.0.1:9", limits());
    let refused = net
        .connector
        .call(
            Lane::Ephemeral,
            refresh("http://127.0.0.1:1", "fake-refresh"),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, CallError::PreSend(Cause::ConnectionRefused));

    let reset = Raw::start(|mut tcp| async move {
        let _ = read_request(&mut tcp).await;
        drop(tcp);
    })
    .await;
    let ambiguous = net
        .connector
        .call(
            Lane::Ephemeral,
            refresh(&reset.base(), "fake-refresh"),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(ambiguous, CallError::Ambiguous(Cause::ConnectionReset));
}
