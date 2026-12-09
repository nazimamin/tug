//! Request body buffering, size caps, preparation for upstream accounts, and
//! HTTP/1.1 request-header size caps.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::StatusCode;
use http_body_util::Full;
use hyper::body::Frame;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tug_testkit::AccountId;

use crate::bench::{STREAM, Setup, WHOLE, uuid, whole};
use crate::through::{HTTP11, Mitm};

/// A body sent in these chunks, with no stated length.
struct Chunked(VecDeque<Bytes>);

impl hyper::body::Body for Chunked {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(self.get_mut().0.pop_front().map(|b| Ok(Frame::data(b))))
    }
}

#[tokio::test]
async fn a_3_mb_body_reaches_the_upstream_byte_for_byte_with_the_accounts_token() {
    // "an OAuth account replaces the client bearer and sends no x-api-key": the
    // client's own bearer, the key it gave the proxy and its proxy credentials
    // stay here. The body goes up as it came, with the serving account's UUID
    // spliced into its metadata.
    let bench = Setup::new(&["a"]).start().await;
    let old = "4c39e915-eb47-450d-9bf4-4cbbcd049a08";
    let text = "x".repeat(3 * 1024 * 1024);
    let body = format!(
        r#"{{"model":"claude-opus-5","max_tokens":1,"metadata":{{"user_id":"{{\"device_id\":\"d\",\"account_uuid\":\"{old}\"}}"}},"messages":[{{"role":"user","content":"{text}"}}]}}"#
    );
    let answer = bench
        .client
        .post(
            "/v1/messages?beta=true",
            &[
                ("authorization", "Bearer client-own-oauth-token"),
                ("x-api-key", "tc-proxy-key"),
                ("proxy-authorization", "Basic dHVnOnNlY3JldA=="),
                ("accept-encoding", "gzip, br"),
                ("anthropic-version", "2023-06-01"),
            ],
            &body,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());

    let requests = bench.fake.requests();
    assert_eq!(requests.len(), 1);
    let up = &requests[0];
    assert_eq!(up.path, "/v1/messages?beta=true");
    let token = bench.fake.tokens(&AccountId::new("a")).unwrap().access;
    assert_eq!(
        up.header("authorization"),
        Some(format!("Bearer {token}").as_str())
    );
    for gone in ["x-api-key", "proxy-authorization", "accept-encoding"] {
        assert_eq!(up.header(gone), None, "{gone} went up");
    }
    assert_eq!(up.header("anthropic-version"), Some("2023-06-01"));
    let sent = body.replace(old, &uuid(0));
    assert_eq!(
        up.header("content-length"),
        Some(sent.len().to_string().as_str())
    );
    assert!(up.body == sent.as_bytes(), "the body changed on its way up");
}

#[tokio::test]
async fn a_body_over_the_limit_is_a_413_and_one_under_it_goes_up() {
    // "a body past the cap is refused with a 413 and never forwarded", and, "a
    // body under the cap is forwarded as before".
    const LIMIT: usize = 4096;
    let bench = Setup::new(&["a"])
        .max_body_bytes(LIMIT as u64)
        .start()
        .await;
    let over = format!(
        r#"{{"model":"claude-opus-5","messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(4 * LIMIT)
    );
    // A stated length over the limit is refused before a byte is read.
    let stated = bench.client.post("/v1/messages", &[], &over).await;
    assert_eq!(stated.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(stated.text().contains("too large"), "{}", stated.text());

    // A body with no stated length is refused at the chunk that passes the
    // limit.
    let chunks: VecDeque<Bytes> = Bytes::from(over)
        .chunks(1024)
        .map(Bytes::copy_from_slice)
        .collect();
    let request = bench
        .client
        .to("/v1/messages")
        .header("content-type", "application/json")
        .body(Chunked(chunks))
        .unwrap();
    let chunked = whole(bench.client.open(request).await.unwrap())
        .await
        .unwrap();
    assert_eq!(chunked.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(bench.fake.requests().is_empty(), "a refused body went up");

    // A body of the limit exactly passes, as `bytes > cap` reads it.
    let pad = LIMIT - WHOLE.len();
    let at = WHOLE.replacen("\"hi\"", &format!("\"hi{}\"", " ".repeat(pad)), 1);
    assert_eq!(at.len(), LIMIT);
    let answer = bench.client.post("/v1/messages", &[], &at).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let answer = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "a"]);
}

#[tokio::test]
async fn a_body_that_breaks_off_is_never_sent() {
    // A client that leaves in the middle of its body, as Ctrl+C in Claude Code
    // does while a large request goes up, leaves nothing to send. The part that
    // came is not a request: the proxy's read rejects there, and its outer
    // catch sends nothing.
    let bench = Setup::new(&["a"]).start().await;
    let mut tcp = TcpStream::connect(bench.client.address).await.unwrap();
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
        bench.client.address
    );
    let part = r#"{"model":"claude-opus-5","messages":["#;
    tcp.write_all(head.as_bytes()).await.unwrap();
    tcp.write_all(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes())
        .await
        .unwrap();
    tcp.flush().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(tcp);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(bench.fake.requests().is_empty(), "a part of a body went up");
    let whole_one = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(whole_one.status, StatusCode::OK);
}

/// Verifies the 16 KiB HTTP/1.1 request-header cap on both the outer listener
/// and inside intercepted tunnels: headers inside the cap succeed and headers
/// past it return 431 without touching an upstream account.
#[tokio::test]
async fn a_request_head_past_16_kib_is_a_431_and_one_inside_it_is_served() {
    let bench = Setup::new(&["a"]).start().await;
    let inside = "x".repeat(12 * 1024);
    let past = "x".repeat(20 * 1024);

    let served = bench
        .client
        .post("/v1/messages", &[("x-padding", &inside)], STREAM)
        .await;
    assert_eq!(served.status, StatusCode::OK, "{}", served.text());
    let refused = bench
        .client
        .post("/v1/messages", &[("x-padding", &past)], STREAM)
        .await;
    assert_eq!(refused.status, StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);

    for (padding, status) in [
        (&inside, StatusCode::OK),
        (&past, StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE),
    ] {
        let mut mitm = Mitm::open(&bench, &[HTTP11], None).await;
        let request = mitm
            .to("/v1/messages?beta=true")
            .header("content-type", "application/json")
            .header("x-padding", padding.as_str())
            .body(Full::new(Bytes::from_static(STREAM.as_bytes())))
            .unwrap();
        let answer = whole(mitm.send(request).await.unwrap()).await.unwrap();
        assert_eq!(answer.status, status, "{}", answer.text());
    }
    assert_eq!(bench.served(), ["a", "a"]);
}
