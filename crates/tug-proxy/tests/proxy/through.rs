//! A client in MITM mode, as Claude Code is one through `HTTPS_PROXY`: it
//! sends `CONNECT` to the proxy, does TLS inside the tunnel with the test's
//! `ca.pem` as its only root, and speaks HTTP/1.1 or HTTP/2 there, as ALPN
//! chose.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::bench::{Bench, PATIENCE};

/// The host the proxy intercepts, as the client names it.
pub(crate) const INTERCEPTED: &str = tug_providers::INTERCEPTED_HOSTS[0];

/// The protocols a client offers by ALPN.
pub(crate) const H2: &[u8] = b"h2";
pub(crate) const HTTP11: &[u8] = b"http/1.1";
pub(crate) const BOTH: &[&[u8]] = &[H2, HTTP11];

/// The head of the proxy's answer to a `CONNECT`.
#[derive(Debug)]
pub(crate) struct Answered {
    pub(crate) status: u16,
    /// The head's lines after the status line, in lower case.
    pub(crate) lines: Vec<String>,
}

impl Answered {
    pub(crate) fn has(&self, line: &str) -> bool {
        self.lines.iter().any(|have| have == line)
    }
}

/// Sends `CONNECT target` to `proxy` with the `extra` header lines and
/// `early` bytes in the same write, and reads the answer's head a byte at a
/// time, so that nothing after it is taken from the tunnel.
pub(crate) async fn connect_with(
    proxy: SocketAddr,
    target: &str,
    extra: &[(&str, &str)],
    early: &[u8],
) -> (Answered, TcpStream) {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    let mut head = format!("CONNECT {target} HTTP/1.1\r\nhost: {target}\r\n");
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut sent = head.into_bytes();
    sent.extend_from_slice(early);
    stream.write_all(&sent).await.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        let byte = tokio::time::timeout(PATIENCE, stream.read_u8())
            .await
            .expect("the CONNECT was never answered")
            .unwrap_or_else(|error| {
                panic!(
                    "the proxy closed before its answer ended: {error}, {:?}",
                    String::from_utf8_lossy(&answer)
                )
            });
        answer.push(byte);
    }
    let text = String::from_utf8(answer).unwrap();
    let mut lines = text.lines().filter(|line| !line.is_empty());
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let answered = Answered {
        status: status.parse().unwrap(),
        lines: lines.map(str::to_ascii_lowercase).collect(),
    };
    (answered, stream)
}

/// Sends `CONNECT target` and reads the answer's head.
pub(crate) async fn connect(proxy: SocketAddr, target: &str) -> (Answered, TcpStream) {
    connect_with(proxy, target, &[], b"").await
}

/// TLS over `stream` to `name`, trusting `ca` alone and offering `alpn`.
pub(crate) async fn tls(
    stream: TcpStream,
    ca: &Path,
    name: &str,
    alpn: &[&[u8]],
) -> std::io::Result<TlsStream<TcpStream>> {
    let mut roots = RootCertStore::empty();
    let pem = std::fs::read(ca).unwrap();
    roots
        .add(CertificateDer::from_pem_slice(&pem).unwrap())
        .unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    let name = ServerName::try_from(name.to_owned()).unwrap();
    let connecting = TlsConnector::from(Arc::new(config)).connect(name, stream);
    tokio::time::timeout(PATIENCE, connecting)
        .await
        .expect("the TLS handshake never ended")
}

/// The protocol ALPN chose on `tls`.
pub(crate) fn chosen(tls: &TlsStream<TcpStream>) -> Option<Vec<u8>> {
    tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec)
}

/// How a tunnel's client sends.
#[derive(Debug)]
enum Sender {
    Http1(http1::SendRequest<Full<Bytes>>),
    Http2(http2::SendRequest<Full<Bytes>>),
}

/// An HTTP connection inside a tunnel to the intercepted host.
#[derive(Debug)]
pub(crate) struct Mitm {
    sender: Sender,
    /// The task that drives the connection; aborting it closes the tunnel.
    pub(crate) driver: JoinHandle<()>,
}

impl Mitm {
    /// A tunnel to the intercepted host through `bench`'s proxy, TLS in it
    /// offering `alpn`, and HTTP as the proxy chose. `credentials` go in
    /// `Proxy-Authorization`, as `tug claude` puts its launch token there.
    pub(crate) async fn open(bench: &Bench, alpn: &[&[u8]], credentials: Option<&str>) -> Mitm {
        let target = format!("{INTERCEPTED}:443");
        let authorization = credentials.map(|value| ("proxy-authorization", value));
        let extra: Vec<(&str, &str)> = authorization.into_iter().collect();
        let (answered, stream) = connect_with(bench.client.address, &target, &extra, b"").await;
        assert_eq!(answered.status, 200, "{answered:?}");
        let tls = tls(stream, &bench.ca, INTERCEPTED, alpn).await.unwrap();
        Mitm::over(tls).await
    }

    /// HTTP over `tls`, as its ALPN chose.
    pub(crate) async fn over(tls: TlsStream<TcpStream>) -> Mitm {
        let io = TokioIo::new(tls);
        if chosen(io.inner()).as_deref() == Some(H2) {
            let (sender, connection) = http2::handshake(TokioExecutor::new(), io).await.unwrap();
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            return Mitm {
                sender: Sender::Http2(sender),
                driver,
            };
        }
        let (sender, connection) = http1::handshake(io).await.unwrap();
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        Mitm {
            sender: Sender::Http1(sender),
            driver,
        }
    }

    /// Whether the proxy chose HTTP/2.
    pub(crate) fn is_http2(&self) -> bool {
        matches!(self.sender, Sender::Http2(_))
    }

    /// A request for `path` on the intercepted host, in the form the
    /// protocol takes: an absolute URL for HTTP/2, a path and `host` for
    /// HTTP/1.1.
    pub(crate) fn to(&self, path: &str) -> http::request::Builder {
        match self.sender {
            Sender::Http1(_) => Request::post(path).header("host", INTERCEPTED),
            Sender::Http2(_) => Request::post(format!("https://{INTERCEPTED}{path}")),
        }
    }

    /// Sends `request` and returns at the reply's head.
    pub(crate) async fn send(
        &mut self,
        request: Request<Full<Bytes>>,
    ) -> Result<Response<Incoming>, hyper::Error> {
        let sent = match &mut self.sender {
            Sender::Http1(sender) => {
                sender.ready().await?;
                tokio::time::timeout(PATIENCE, sender.send_request(request)).await
            }
            Sender::Http2(sender) => {
                tokio::time::timeout(PATIENCE, sender.send_request(request)).await
            }
        };
        sent.expect("the reply's head never came")
    }

    /// A sender of its own for one more HTTP/2 stream on this connection.
    pub(crate) fn stream(&self) -> http2::SendRequest<Full<Bytes>> {
        match &self.sender {
            Sender::Http2(sender) => sender.clone(),
            Sender::Http1(_) => panic!("HTTP/1.1 has one request at a time"),
        }
    }
}
