//! An HTTP/1.1 connection kept between requests: a reply the proxy gives
//! without reading the request's body leaves it usable, and every reply on
//! it says how long it is kept.

use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::bench::{Bench, PATIENCE, Setup, WHOLE};
use crate::through::{H2, HTTP11, INTERCEPTED, Mitm, connect};

const BATCH: &str = "/api/event_logging/v2/batch";
const TOKEN: &str = "5d0c6a3e9f1b2c4d7e8f9a0b1c2d3e4f5d0c6a3e9f1b2c4d7e8f9a0b1c2d3e4f";

/// A body large enough that a client still sends it when the reply comes,
/// and under the default limit.
fn large() -> Bytes {
    Bytes::from(vec![b' '; 1024 * 1024])
}

/// Sends `first` and then a pooled request on one connection, each reply
/// read whole: the first's status, and whether the second was served.
async fn twice(
    bench: &Bench,
    first: Request<Full<Bytes>>,
) -> (StatusCode, Result<StatusCode, String>) {
    let tcp = TcpStream::connect(bench.client.address).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    let _driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let reply = tokio::time::timeout(PATIENCE, sender.send_request(first))
        .await
        .expect("no reply")
        .unwrap();
    let status = reply.status();
    let body = tokio::time::timeout(PATIENCE, reply.into_body().collect()).await;
    assert!(
        matches!(body, Ok(Ok(_))),
        "the reply was not read whole: {body:?}"
    );
    let again = bench
        .client
        .to("/v1/messages")
        .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
        .unwrap();
    let second = async {
        sender.ready().await.map_err(|error| error.to_string())?;
        let reply = sender
            .send_request(again)
            .await
            .map_err(|error| error.to_string())?;
        Ok(reply.status())
    };
    let second = tokio::time::timeout(PATIENCE, second)
        .await
        .unwrap_or_else(|_| Err("no second reply".to_owned()));
    (status, second)
}

#[tokio::test]
async fn a_reply_given_before_the_body_is_read_keeps_the_connection() {
    // hyper closes an HTTP/1.1 connection whose request body was left unread,
    // which causes a client still writing to see a reset. Early responses
    // therefore drain the request body first (except 413, which closes on
    // purpose).
    let bench = Setup::new(&["a"])
        .proxy("event_logging = \"block\"")
        .start()
        .await;
    let post = |target: &str, headers: &[(&str, &str)]| {
        let mut request = bench.client.request(Method::POST, target, headers);
        *request.body_mut() = Full::new(large());
        request
    };
    let launch = format!("/tug-launch/{TOKEN}");
    let cases = [
        ("telemetry under block", post(BATCH, &[]), StatusCode::OK),
        (
            "a page's request",
            post("/v1/messages", &[("origin", "https://evil.example")]),
            StatusCode::FORBIDDEN,
        ),
        (
            "a dot segment",
            post("/v1/../x", &[]),
            StatusCode::BAD_REQUEST,
        ),
        (
            "a launch prefix with no path",
            post(&launch, &[]),
            StatusCode::NOT_FOUND,
        ),
        (
            "a forward the policy refuses",
            post("http://127.0.0.1:9/x", &[]),
            StatusCode::FORBIDDEN,
        ),
        (
            "a forward to no origin",
            post("ftp://example.org/x", &[]),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (case, request, status) in cases {
        let (first, second) = twice(&bench, request).await;
        assert_eq!(first, status, "{case}");
        assert_eq!(
            second,
            Ok(StatusCode::OK),
            "{case}: the connection was not kept"
        );
    }

    // An upgrade's 501 closes the connection on purpose; the client still
    // reads all of it.
    let mut upgrade = post(
        "/v1/messages",
        &[("connection", "upgrade"), ("upgrade", "websocket")],
    );
    upgrade.headers_mut().remove("content-length");
    let (first, _) = twice(&bench, upgrade).await;
    assert_eq!(first, StatusCode::NOT_IMPLEMENTED);

    // Inside an HTTP/1.1 tunnel, as Claude Code sends its batches.
    let mut mitm = Mitm::open(&bench, &[HTTP11], None).await;
    for _ in 0..3 {
        let batch = mitm.to(BATCH).body(Full::new(large())).unwrap();
        let reply = mitm.send(batch).await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        reply.into_body().collect().await.unwrap();
    }
    assert!(!mitm.driver.is_finished(), "a batch ended the tunnel");
}

#[tokio::test]
async fn an_http11_reply_says_how_long_its_connection_is_kept() {
    // Advertises `Keep-Alive: timeout=120` matching the proxy's idle timeout so
    // client connection pools close idle sockets first.
    let bench = Setup::new(&["a"]).start().await;
    let pooled = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(pooled.header("keep-alive"), Some("timeout=120"));
    let refused = bench.client.post("/v1/../x", &[], WHOLE).await;
    assert_eq!(refused.header("keep-alive"), Some("timeout=120"));
    let mut tunnelled = Mitm::open(&bench, &[HTTP11], None).await;
    let request = tunnelled
        .to("/v1/messages")
        .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
        .unwrap();
    let reply = tunnelled.send(request).await.unwrap();
    assert_eq!(reply.headers()["keep-alive"], "timeout=120");

    // None on a reply that closes its connection, on HTTP/2, or on the
    // answer to a `CONNECT`.
    let upgrade = bench
        .client
        .to("/v1/messages")
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let closed = bench.client.call(upgrade).await.unwrap();
    assert_eq!(closed.header("keep-alive"), None);
    let last = bench
        .client
        .to("/v1/messages")
        .header("connection", "close")
        .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
        .unwrap();
    let last = bench.client.call(last).await.unwrap();
    assert_eq!(last.status, StatusCode::OK);
    assert_eq!(last.header("keep-alive"), None, "the client closes it");
    let mut http2 = Mitm::open(&bench, &[H2], None).await;
    let request = http2
        .to("/v1/messages")
        .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
        .unwrap();
    let reply = http2.send(request).await.unwrap();
    assert!(reply.headers().get("keep-alive").is_none());
    let (answered, _) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert!(
        answered
            .lines
            .iter()
            .all(|line| !line.starts_with("keep-alive")),
        "{answered:?}"
    );
}
