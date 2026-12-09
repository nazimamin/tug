//! End-to-end proxy tests: drain/undrain & in-flight tracking, remote proxy
//! auth & forwarding-header guard, CONNECT 407 auth, client keys & weekly USD
//! spending caps, usage-dimension stripping & tracking, and `--log-to`
//! per-request logging.

use std::fs;
use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use http::header::{CONNECTION, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, RETRY_AFTER};
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tug_core::{API_KEY_HEADER, LogLevel};
use tug_proxy::RequestLogSettings;
use tug_testkit::{Gate, Reply, Rule};

use crate::bench::{Setup, eventually};

async fn send_raw(
    addr: SocketAddr,
    req: Request<Full<Bytes>>,
) -> (StatusCode, http::HeaderMap, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let res = sender.send_request(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn msg_req(headers: &[(&str, &str)], body: &str) -> Request<Full<Bytes>> {
    let mut builder = Request::post("/v1/messages")
        .header("host", "127.0.0.1:3457")
        .header("content-type", "application/json");
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Full::new(Bytes::from(body.to_owned())))
        .unwrap()
}

fn json_ok(body: &str) -> Reply {
    Reply::Json {
        status: StatusCode::OK.as_u16(),
        body: body.to_owned(),
    }
}

#[tokio::test]
async fn drain_refuses_new_requests_with_503_while_in_flight_finishes() {
    let bench = Setup::new(&["a"]).start().await;
    let gate = Gate::new();
    bench.fake.script(
        Rule::next(json_ok(
            r#"{"id":"m1","usage":{"input_tokens":5,"output_tokens":3}}"#,
        ))
        .held_by(&gate),
    );
    let addr = bench.client.address;
    let first = tokio::spawn(async move {
        send_raw(
            addr,
            msg_req(&[], r#"{"model":"claude-opus-5-5","messages":[]}"#),
        )
        .await
    });

    // Wait until request 1 is in flight at upstream.
    eventually("request 1 in flight", || {
        bench.core.drain_status().in_flight == 1
    })
    .await;

    // Start draining while request 1 is in flight.
    let (drain_st, _) = bench.core.start_drain();
    assert!(drain_st.draining);
    assert_eq!(drain_st.in_flight, 1);

    // Request 2 is refused with 503 overloaded_error + Retry-After: 5 + Connection: close.
    let (status, headers, body) = send_raw(
        addr,
        msg_req(&[], r#"{"model":"claude-opus-5-5","messages":[]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get(RETRY_AFTER).unwrap(), "5");
    assert_eq!(headers.get(CONNECTION).unwrap(), "close");
    assert!(body.contains(r#""error_code":"draining""#), "{body}");

    // Release request 1 -> completes 200 and `wait_for_idle` resolves true.
    gate.open();
    let (s1, _, _) = first.await.unwrap();
    assert_eq!(s1, StatusCode::OK);
    assert!(
        bench
            .core
            .drain_state()
            .wait_for_idle(Duration::from_secs(2))
            .await
    );
    assert_eq!(bench.core.drain_status().in_flight, 0);

    // Undrain restores normal traffic.
    let (undrained, _) = bench.core.stop_drain();
    assert!(!undrained.draining);
    bench.fake.script(Rule::next(json_ok(
        r#"{"id":"m2","usage":{"input_tokens":1,"output_tokens":1}}"#,
    )));
    let (s3, _, _) = send_raw(
        addr,
        msg_req(&[], r#"{"model":"claude-opus-5-5","messages":[]}"#),
    )
    .await;
    assert_eq!(s3, StatusCode::OK);
}

#[tokio::test]
async fn proxy_auth_forwarding_guard_connect_407_dimensions_and_weekly_limit() {
    let log_dir = tempfile::tempdir().unwrap();
    let proxy_cfg = r#"
api_key = "op-secret"
trust_loopback = true

[[proxy.client_keys]]
name = "alice"
key = "alice-secret"
scope = "full"
weekly_usd = 0.01

[[proxy.usage_dimensions]]
name = "project"
header = "x-project"
"#;
    let bench = Setup::new(&["a"])
        .proxy(proxy_cfg)
        .request_log(RequestLogSettings {
            dir: Some(log_dir.path().to_path_buf()),
            level: LogLevel::Body,
            max_body_bytes: 262_144,
            retention_hours: 0,
        })
        .start()
        .await;
    let addr = bench.client.address;

    // 1. Loopback WITH X-Forwarded-For bypasses loopback trust -> 401 without key.
    let (status, _, body) = send_raw(
        addr,
        msg_req(
            &[("x-forwarded-for", "203.0.113.10")],
            r#"{"model":"claude-opus-5-5","messages":[]}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("Invalid proxy API key"), "{body}");

    // 2. CONNECT with X-Forwarded-For and no Proxy-Authorization -> 407 Proxy-Authenticate.
    let connect_req = Request::connect("www.example.org:443")
        .header("host", "www.example.org:443")
        .header("x-forwarded-for", "203.0.113.10")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (c_status, c_headers, _) = send_raw(addr, connect_req).await;
    assert_eq!(c_status, StatusCode::PROXY_AUTHENTICATION_REQUIRED);
    assert!(
        c_headers
            .get(PROXY_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Basic")
    );

    // 3. CONNECT with valid Basic key succeeds (200) even with X-Forwarded-For.
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice-secret:")
    );
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let ok_connect = Request::connect("www.example.org:443")
        .header("host", "www.example.org:443")
        .header("x-forwarded-for", "203.0.113.10")
        .header(PROXY_AUTHORIZATION, basic)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let ok_res = sender.send_request(ok_connect).await.unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);

    // 4. Alice sends a request with `x-project` and a remote Host
    //    (valid key holder bypasses browser ForeignHost check!).
    //    Response spends 1000 output tokens on claude-opus-5-5 ($20/MTok -> $0.02 > $0.01 limit).
    bench.fake.script(Rule::next(json_ok(
        r#"{"id":"m1","usage":{"input_tokens":500,"output_tokens":1000}}"#,
    )));
    let (s1, _, _) = send_raw(
        addr,
        Request::post("/v1/messages")
            .header("host", "remote.proxy.example:3457")
            .header("content-type", "application/json")
            .header(API_KEY_HEADER, "alice-secret")
            .header("x-project", "  tug\t\tcore  ")
            .body(Full::new(Bytes::from(
                r#"{"model":"claude-opus-5-5","messages":[]}"#,
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);

    // Upstream must NOT receive `x-project` or alice's proxy key.
    let seen = bench.fake.requests();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0]
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-project"))
    );
    assert!(
        !seen[0]
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(API_KEY_HEADER.as_str()))
    );

    // Wait for RelayBody/Flight drop to settle usage counters.
    eventually("alice output_tokens recorded", || {
        let (u, _) = bench.core.clients_usage();
        u.clients
            .first()
            .is_some_and(|c| c.total.output_tokens == 1000)
    })
    .await;

    let (usage, _) = bench.core.clients_usage();
    assert_eq!(usage.clients.len(), 1);
    assert_eq!(usage.clients[0].name, "alice");
    assert_eq!(usage.clients[0].total.requests, 1);
    assert_eq!(usage.clients[0].total.input_tokens, 500);
    assert_eq!(usage.clients[0].total.output_tokens, 1000);
    assert_eq!(usage.dimensions.len(), 1);
    assert_eq!(usage.dimensions[0].name, "project");
    assert_eq!(usage.dimensions[0].rows[0].name, "tug core");
    assert_eq!(usage.limits.len(), 1);
    assert_eq!(usage.limits[0].name, "alice");
    assert!(usage.limits[0].spent_usd >= 0.02);

    // 5. Alice's next request is refused 403 permission_error (weekly USD cap)
    //    without touching upstream!
    let (s2, _, b2) = send_raw(
        addr,
        Request::post("/v1/messages")
            .header("host", "127.0.0.1:3457")
            .header("content-type", "application/json")
            .header(API_KEY_HEADER, "alice-secret")
            .body(Full::new(Bytes::from(
                r#"{"model":"claude-opus-5-5","messages":[]}"#,
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(s2, StatusCode::FORBIDDEN);
    assert!(b2.contains("permission_error"), "{b2}");
    assert!(
        b2.contains("weekly spending limit of $0.01 reached"),
        "{b2}"
    );
    assert_eq!(
        bench.fake.requests().len(),
        1,
        "capped request must not reach upstream"
    );

    // 6. Request logger wrote 1 file with fully redacted credentials (never alice-secret).
    let files: Vec<_> = fs::read_dir(log_dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let logged = fs::read_to_string(&files[0]).unwrap();
    assert!(!logged.contains("alice-secret"), "{logged}");
    assert!(logged.contains("=== REQUEST (account: 1"), "{logged}");
    assert!(logged.contains("=== RESPONSE 200 ==="), "{logged}");
    assert!(logged.contains("caller: alice"), "{logged}");
}
