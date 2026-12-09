//! The request ID every reply of the request path carries: the caller's own
//! when it sent one well-formed value, else one made here.

use bytes::Bytes;
use http::StatusCode;
use http_body_util::Full;
use tug_providers::CORRELATION_HEADER;
use tug_testkit::{AccountId, Reply, Rule};

use crate::bench::{Answer, STREAM, Setup, WHOLE};

/// The header carrying Tug's request correlation ID.
const ECHO: &str = "x-tug-request-id";
const DOT_PATH: &str = "/v1/messages/../x";

/// Whether `text` is a version 4 UUID in lower case, as `randomUUID` writes
/// one.
fn is_v4(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => *byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
        })
}

fn echoed(answer: &Answer) -> String {
    answer.header(ECHO).expect("no request ID").to_owned()
}

#[tokio::test]
async fn every_reply_carries_the_request_id() {
    let bench = Setup::new(&["a", "b"]).no_refresh("a").start().await;
    assert_eq!(CORRELATION_HEADER, ECHO);

    // A valid x-request-id is echoed as x-tug-request-id on a refusal.
    let longest = "a".repeat(128);
    for id in ["Req.abc:123-XYZ", "req_1", longest.as_str()] {
        let answer = bench
            .client
            .post(DOT_PATH, &[("x-request-id", id)], WHOLE)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(echoed(&answer), id);
    }

    // An invalid, oversized, duplicated, or missing x-request-id is replaced
    // by a generated UUID.
    let over = "x".repeat(129);
    let cases: [&[&str]; 7] = [
        &["bad id"],
        &["a/b"],
        &["req+1"],
        &[&over],
        &["Req.abc", "Req.abc"],
        &["Req.abc", "Req.def"],
        &[],
    ];
    for values in cases {
        let mut request = bench.client.to(DOT_PATH);
        for value in values {
            request = request.header("x-request-id", *value);
        }
        let request = request.body(Full::new(Bytes::from_static(b"{}"))).unwrap();
        let answer = bench.client.call(request).await.unwrap();
        let id = echoed(&answer);
        assert!(is_v4(&id), "{values:?}: {id}");
        assert!(
            values.iter().all(|value| !value.contains(&id)),
            "{values:?}"
        );
    }
    assert!(bench.fake.requests().is_empty());

    // A streamed SSE response carries the correlation ID from its first byte.
    let streamed = bench
        .client
        .post("/v1/messages", &[("x-request-id", "stream.1")], STREAM)
        .await;
    assert_eq!(streamed.status, StatusCode::OK);
    assert!(
        streamed
            .header("content-type")
            .unwrap()
            .contains("text/event-stream")
    );
    assert_eq!(echoed(&streamed), "stream.1");
    assert!(streamed.text().contains("message_stop"));

    // An upstream x-request-id reaches the client unchanged beside ours, and
    // an upstream sending our correlation header does not replace ours.
    let b = AccountId::new("b");
    let tagged = Rule::next(Reply::Text("ok".to_owned()))
        .with_header("x-request-id", "upstream-req-7f3a")
        .with_header(ECHO, "impostor");
    bench.fake.script(tagged);
    let answer = bench
        .client
        .post("/v1/messages", &[("x-request-id", "caller-1")], WHOLE)
        .await;
    assert_eq!(answer.header("x-request-id"), Some("upstream-req-7f3a"));
    assert_eq!(answer.headers.get_all(ECHO).iter().count(), 1);
    assert_eq!(echoed(&answer), "caller-1");

    // The inbound x-request-id is forwarded upstream unchanged, and Tug's
    // correlation header never goes upstream.
    let ups = bench.fake.requests();
    assert_eq!(ups.last().unwrap().header("x-request-id"), Some("caller-1"));
    assert!(ups.iter().all(|up| up.header(ECHO).is_none()));

    // A failover sends two upstream attempts under the same request ID: the
    // account with no refresh token fails with 401 and the request moves on.
    bench
        .fake
        .revoke_access_token(&AccountId::new("a"))
        .unwrap();
    let before = bench.fake.requests().len();
    let moved = bench
        .client
        .post("/v1/messages", &[("x-request-id", "failover-1")], WHOLE)
        .await;
    assert_eq!(moved.status, StatusCode::OK);
    assert_eq!(echoed(&moved), "failover-1");
    let attempts = &bench.fake.requests()[before..];
    let accounts: Vec<_> = attempts.iter().map(|up| up.account.clone()).collect();
    assert_eq!(accounts.first().unwrap().as_ref().unwrap().as_str(), "a");
    assert_eq!(accounts.last().unwrap().as_ref(), Some(&b));
    assert!(
        attempts
            .iter()
            .all(|up| up.header("x-request-id") == Some("failover-1"))
    );
}

#[tokio::test]
async fn the_pools_own_429_carries_the_request_id() {
    // The all-exhausted 429 carries the correlation ID with no upstream traffic.
    let bench = Setup::new(&[]).start().await;
    let answer = bench
        .client
        .post("/v1/messages", &[("x-request-id", "exhausted-1")], WHOLE)
        .await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(echoed(&answer), "exhausted-1");
    assert!(answer.header("retry-after").is_some());
    assert_eq!(answer.json()["error"]["type"], "rate_limit_error");
    assert!(bench.fake.requests().is_empty());
}
