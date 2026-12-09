//! Plain forwarding: a request whose target is an absolute URL goes to the
//! host it names with the client's own headers, after the destination
//! policy.

use bytes::Bytes;
use http::{Method, Response, StatusCode};
use http_body_util::Full;
use tug_providers::CORRELATION_HEADER;

use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::bench::{PATIENCE, Setup};
use crate::upstream::Server;

#[tokio::test]
async fn an_absolute_url_is_forwarded_and_one_to_loopback_is_refused() {
    // "forwards an absolute-form HTTP request to its target host, not to
    // Anthropic";, "forwards a POST body and method";, "returns 502 (not a
    // hang)"; and the credential cases: the client's `x-api-key` and bearer
    // belong to the destination. A server on loopback stands in for another
    // host, which the test allowance admits.
    let target = Server::start(|seen| {
        Response::builder()
            .status(if seen.method == "POST" { 201 } else { 200 })
            .header("x-served-by", "target")
            .header("connection", "close")
            .header("keep-alive", "timeout=5")
            .body(Full::new(Bytes::from(format!(
                "{} {}",
                seen.method,
                String::from_utf8_lossy(&seen.body)
            ))))
            .unwrap()
    })
    .await;
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let url = format!("http://{}/hello?x=1", target.address);
    let headers = [
        ("x-api-key", "destination-key"),
        ("authorization", "Bearer destination-token"),
        ("x-application-header", "preserved"),
        ("proxy-authorization", "Basic dHVnOng="),
        ("proxy-connection", "keep-alive"),
        ("accept-encoding", "gzip"),
    ];
    // A client of `HTTP_PROXY` names the destination in its `Host`, here the
    // remote host the local server stands for; the browser guard, which would
    // refuse that, does not run for forwarding.
    let mut get = bench.client.request(Method::GET, &url, &headers);
    let named = http::HeaderValue::from_static("target.example");
    get.headers_mut().insert(http::header::HOST, named);
    let answer = bench.client.call(get).await.unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("x-served-by"), Some("target"));
    assert_eq!(answer.text(), "GET ");
    assert_eq!(
        answer.header("keep-alive"),
        Some("timeout=120"),
        "the upstream's own"
    );
    assert_eq!(
        answer.header(CORRELATION_HEADER.as_str()),
        None,
        "forwarding adds nothing"
    );
    let seen = target.seen().pop().unwrap();
    assert_eq!(seen.target, "/hello?x=1");
    assert_eq!(
        seen.header("host"),
        Some(target.address.to_string().as_str())
    );
    assert_eq!(seen.header("x-api-key"), Some("destination-key"));
    assert_eq!(
        seen.header("authorization"),
        Some("Bearer destination-token")
    );
    assert_eq!(seen.header("x-application-header"), Some("preserved"));
    assert_eq!(seen.header("accept-encoding"), Some("gzip"));
    assert_eq!(seen.header("proxy-authorization"), None);
    assert_eq!(seen.header("proxy-connection"), None);

    let mut posted =
        bench
            .client
            .request(Method::POST, &format!("http://{}/", target.address), &[]);
    *posted.body_mut() = Full::new(Bytes::from_static(b"payload-123"));
    let answer = bench.client.call(posted).await.unwrap();
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(answer.text(), "POST payload-123");

    let freed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = freed.local_addr().unwrap();
    drop(freed);
    let answer = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, &format!("http://{closed}/"), &[]),
        )
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY);
    assert!(answer.text().contains("proxy_error"), "{}", answer.text());
    assert!(
        bench.fake.requests().is_empty(),
        "a forwarded request reached the pool"
    );

    // :139, "a forward to a loopback address is refused with 403 and never
    // dialled"; "a forward to the proxy's own listener is refused", with and
    // without the allowance; "the link-local range is refused by literal
    // address". The reason is named once.
    let strict = Setup::new(&["a"]).start().await;
    let trap = Server::start(|_| Response::new(Full::new(Bytes::new()))).await;
    let port = trap.address.port();
    for url in [
        format!("http://127.0.0.1:{port}/x"),
        format!("http://localhost:{port}/x"),
        format!("http://[::1]:{port}/x"),
        format!("http://0.0.0.0:{port}/x"),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        format!("http://{}/status", strict.client.address),
    ] {
        let answer = strict
            .client
            .call(strict.client.request(Method::GET, &url, &[]))
            .await
            .unwrap();
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{url}");
        let message = answer.json()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(message.starts_with("Forward to "), "{message}");
        assert_eq!(message.matches("refused").count(), 1, "{message}");
    }
    assert!(trap.seen().is_empty(), "a refused destination was dialed");
    let own = format!("http://{}/status", bench.client.address);
    let answer = bench
        .client
        .call(bench.client.request(Method::GET, &own, &[]))
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert!(answer.text().contains("own listener"), "{}", answer.text());

    // A URL the proxy cannot forward is a 400.
    let answer = strict
        .client
        .call(
            strict
                .client
                .request(Method::GET, "ftp://example.org/x", &[]),
        )
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(answer.text().contains("Malformed forward-proxy URL"));
}

#[tokio::test]
async fn a_forwarded_reply_that_breaks_off_is_cut() {
    // The destination sends one chunk of a chunked body and closes with no
    // last chunk: the client sees its reply end with an error, never a clean
    // end with less than was sent.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let _target = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let answer = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n";
        stream.write_all(answer).await.unwrap();
    });
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let url = format!("http://{address}/partial");
    let response = bench
        .client
        .open(bench.client.request(Method::GET, &url, &[]))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let read = tokio::time::timeout(PATIENCE, response.into_body().collect()).await;
    assert!(
        matches!(read, Ok(Err(_))),
        "the broken reply ended cleanly: {read:?}"
    );
}
