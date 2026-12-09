//! The MITM client against a small TLS server that stands in for a proxy in
//! MITM mode. The server checks the `CONNECT`, serves a certificate for
//! `api.anthropic.com` signed by a test authority made here, and answers over
//! the protocol the client offered. It listens on `127.0.0.1` alone.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tug_tests::client::{Body, ClientRequest, Ending, send_message};
use tug_tests::{Authority, Error, Mitm, Protocol, Route};

const HOST: &str = "api.anthropic.com";
const ACCEPTED: &str = "HTTP/1.1 200 Connection Established\r\n\r\n";

/// A test authority: its certificate as PEM, and a server set up with a
/// certificate for `api.anthropic.com` that it signed.
fn authority() -> (String, Arc<ServerConfig>) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(DnType::CommonName, "tug-tests authority");
    ca.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_key = KeyPair::generate().unwrap();
    let ca_certificate = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca, ca_key);

    let mut leaf = CertificateParams::new(vec![HOST.to_owned()]).unwrap();
    leaf.distinguished_name.push(DnType::CommonName, HOST);
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_certificate = leaf.signed_by(&leaf_key, &issuer).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    let mut server = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_certificate.der().clone()], key)
        .unwrap();
    server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    (ca_certificate.pem(), Arc::new(server))
}

/// What the server saw of the one connection it served.
#[derive(Debug, Default, Clone)]
struct Seen {
    connect: String,
    version: Option<Version>,
    host: Option<String>,
    path: Option<String>,
    model: Option<String>,
}

/// Starts a server for one connection that answers `CONNECT` with `answer`.
async fn proxy(tls: Arc<ServerConfig>, answer: &'static str) -> (SocketAddr, JoinHandle<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut seen = Seen {
            connect: read_head(&mut tcp).await,
            ..Seen::default()
        };
        tcp.write_all(answer.as_bytes()).await.unwrap();
        if answer == ACCEPTED {
            serve(tcp, tls, &mut seen).await;
        }
        seen
    });
    (addr, served)
}

async fn read_head(tcp: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(tcp.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

/// Completes TLS and answers one request over the protocol ALPN chose. A
/// client that fails TLS leaves nothing to serve.
async fn serve(tcp: TcpStream, tls: Arc<ServerConfig>, seen: &mut Seen) {
    let Ok(stream) = TlsAcceptor::from(tls).accept(tcp).await else {
        return;
    };
    let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let held = Arc::new(Mutex::new(Seen::default()));
    let record = Arc::clone(&held);
    let service = service_fn(move |request| answer(Arc::clone(&record), request));
    let io = TokioIo::new(stream);
    if h2 {
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(io, service)
            .await;
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await;
    }
    let got = held.lock().unwrap().clone();
    seen.version = got.version;
    seen.host = got.host;
    seen.path = got.path;
    seen.model = got.model;
}

async fn answer(
    seen: Arc<Mutex<Seen>>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let version = request.version();
    let host = request
        .uri()
        .authority()
        .map(ToString::to_string)
        .or_else(|| {
            request
                .headers()
                .get("host")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        });
    let path = request.uri().path_and_query().map(ToString::to_string);
    let body = request.into_body().collect().await?.to_bytes();
    let model = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|body| body["model"].as_str().map(str::to_owned));
    *seen.lock().unwrap() = Seen {
        connect: String::new(),
        version: Some(version),
        host,
        path,
        model,
    };
    let stream = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n\
                  event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Ok(Response::builder()
        .header("content-type", "text/event-stream; charset=utf-8")
        .body(Full::new(Bytes::from(stream)))
        .unwrap())
}

fn request() -> ClientRequest {
    let body = Body::Plain {
        text: "the conversation of mitm-session".to_owned(),
    };
    ClientRequest::new("mitm-session", "claude-opus-5", body)
}

async fn through_tunnel(protocol: Protocol) -> (tug_tests::client::Reply, Seen) {
    let (pem, tls) = authority();
    let (addr, served) = proxy(tls, ACCEPTED).await;
    let mitm = Mitm::new(addr, &Authority::from_pem(&pem).unwrap(), protocol).unwrap();
    let reply = send_message(&Route::Mitm(mitm), &request()).await.unwrap();
    (reply, served.await.unwrap())
}

#[tokio::test]
async fn a_request_goes_through_the_tunnel_over_http2() {
    let (reply, seen) = through_tunnel(Protocol::Http2).await;

    assert_eq!(reply.status(), 200);
    assert_eq!(reply.ending(), Ending::MessageStop);
    assert_eq!(reply.message_id().as_deref(), Some("msg_1"));
    assert_eq!(
        seen.connect,
        "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n"
    );
    assert_eq!(seen.version, Some(Version::HTTP_2));
    assert_eq!(seen.host.as_deref(), Some(HOST));
    assert_eq!(seen.path.as_deref(), Some("/v1/messages?beta=true"));
    assert_eq!(seen.model.as_deref(), Some("claude-opus-5"));
}

#[tokio::test]
async fn a_request_goes_through_the_tunnel_over_http1() {
    let (reply, seen) = through_tunnel(Protocol::Http1).await;

    assert_eq!(reply.status(), 200);
    assert_eq!(reply.ending(), Ending::MessageStop);
    assert_eq!(seen.version, Some(Version::HTTP_11));
    assert_eq!(seen.host.as_deref(), Some(HOST));
    assert_eq!(seen.path.as_deref(), Some("/v1/messages?beta=true"));
}

#[tokio::test]
async fn an_authority_in_a_file_is_trusted_as_one_in_text() {
    let (pem, tls) = authority();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &pem).unwrap();
    let (addr, served) = proxy(tls, ACCEPTED).await;
    let authority = Authority::from_pem_file(file.path()).unwrap();
    let mitm = Mitm::new(addr, &authority, Protocol::Http2).unwrap();

    let reply = send_message(&Route::Mitm(mitm), &request()).await.unwrap();

    assert_eq!(reply.status(), 200);
    assert_eq!(served.await.unwrap().version, Some(Version::HTTP_2));
}

#[tokio::test]
async fn a_certificate_from_another_authority_is_refused() {
    let (_, tls) = authority();
    let (other_pem, _) = authority();
    let (addr, served) = proxy(tls, ACCEPTED).await;
    let mitm = Mitm::new(
        addr,
        &Authority::from_pem(&other_pem).unwrap(),
        Protocol::Http2,
    )
    .unwrap();

    let outcome = send_message(&Route::Mitm(mitm), &request()).await;

    assert!(
        matches!(&outcome, Err(Error::Http { action, .. }) if action.contains("TLS")),
        "{outcome:?}"
    );
    assert_eq!(served.await.unwrap().version, None);
}

#[tokio::test]
async fn a_refused_connect_is_an_error_that_quotes_the_proxy() {
    let (pem, tls) = authority();
    let (addr, served) = proxy(tls, "HTTP/1.1 403 Forbidden\r\n\r\n").await;
    let mitm = Mitm::new(addr, &Authority::from_pem(&pem).unwrap(), Protocol::Http1).unwrap();

    let outcome = send_message(&Route::Mitm(mitm), &request()).await;

    let error = outcome.unwrap_err().to_string();
    assert!(error.contains("403 Forbidden"), "{error}");
    served.await.unwrap();
}

#[test]
fn text_that_holds_no_certificate_is_not_an_authority() {
    assert!(Authority::from_pem("not a certificate").is_err());
}
