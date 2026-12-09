//! HTTP/1.1 WebSocket upgrade relay on client-credential paths (base-URL and
//! MITM), non-101 upgrade rejections, base-URL CSWSH protection, untimed
//! client-credential long-poll streaming vs bounded forwarding/pooled timeouts,
//! and live `WirePolicy` header hygiene across config reloads.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tug_core::Reloaded;
use tug_providers::CORRELATION_HEADER;

use crate::bench::{Bench, PATIENCE, Setup, WHOLE, sent};
use crate::through::{BOTH, HTTP11, INTERCEPTED, chosen, connect, tls};
use crate::upstream::Server;

const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

/// One HTTP/1.1 upgrade request as the test upstream received it.
#[derive(Debug, Clone)]
struct SeenUpgrade {
    method: String,
    target: String,
    headers: HeaderMap,
}

impl SeenUpgrade {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

/// How [`WsUpstream`] answers incoming requests.
#[derive(Debug, Clone)]
enum WsMode {
    /// Answer `101 Switching Protocols` and run the deterministic bidirectional
    /// + half-close byte exchange.
    Scripted,
    /// Answer `101 Switching Protocols`, send `b"OPEN"`, and keep the socket
    /// open until the peer or server cancels.
    Hold,
    /// Answer a non-101 rejection with `status` and JSON `body`.
    Reject { status: StatusCode, body: String },
}

/// An HTTP/1.1 upgrade-capable test upstream on `127.0.0.1:0`.
#[derive(Debug)]
struct WsUpstream {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<SeenUpgrade>>>,
    cancel: CancellationToken,
    serving: JoinHandle<()>,
}

impl WsUpstream {
    async fn start(mode: WsMode) -> WsUpstream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<SeenUpgrade>>> = Arc::default();
        let cancel = CancellationToken::new();
        let recorded = Arc::clone(&seen);
        let stop = cancel.clone();
        let serving = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = stop.cancelled() => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let mode = mode.clone();
                let conn_stop = stop.clone();
                let task_stop = stop.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let recorded = Arc::clone(&recorded);
                        let mode = mode.clone();
                        let handler_stop = task_stop.clone();
                        async move {
                            Ok::<_, hyper::Error>(handle_ws(req, recorded, mode, handler_stop))
                        }
                    });
                    let conn = server_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades();
                    tokio::select! {
                        _ = conn => {}
                        () = conn_stop.cancelled() => {}
                    }
                });
            }
        });
        WsUpstream {
            address,
            seen,
            cancel,
            serving,
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    fn seen(&self) -> Vec<SeenUpgrade> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for WsUpstream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.serving.abort();
    }
}

fn handle_ws(
    mut req: Request<Incoming>,
    recorded: Arc<Mutex<Vec<SeenUpgrade>>>,
    mode: WsMode,
    stop: CancellationToken,
) -> Response<Full<Bytes>> {
    recorded.lock().unwrap().push(SeenUpgrade {
        method: req.method().to_string(),
        target: req.uri().to_string(),
        headers: req.headers().clone(),
    });
    match mode {
        WsMode::Scripted => {
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let Ok(upgraded) = on_upgrade.await else {
                    return;
                };
                tokio::select! {
                    () = run_scripted_ws(TokioIo::new(upgraded)) => {}
                    () = stop.cancelled() => {}
                }
            });
            switching_reply()
        }
        WsMode::Hold => {
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let Ok(upgraded) = on_upgrade.await else {
                    return;
                };
                let mut io = TokioIo::new(upgraded);
                let _ = io.write_all(b"OPEN").await;
                let _ = io.flush().await;
                let mut drain = [0_u8; 64];
                tokio::select! {
                    _ = io.read(&mut drain) => {}
                    () = stop.cancelled() => {}
                }
            });
            switching_reply()
        }
        WsMode::Reject { status, body } => Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .header("set-cookie", "ws_session=abc")
            .header(CORRELATION_HEADER, "upstream-copy")
            .body(Full::new(Bytes::from(body)))
            .unwrap(),
    }
}

fn switching_reply() -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", WS_ACCEPT)
        .header("keep-alive", "timeout=5")
        .header("proxy-connection", "keep-alive")
        .header(CORRELATION_HEADER, "upstream-impostor")
        .header("x-ws-server", "ok")
        .body(Full::new(Bytes::new()))
        .unwrap()
}

async fn write_and_flush(io: &mut TokioIo<Upgraded>, bytes: &[u8]) {
    io.write_all(bytes).await.unwrap();
    io.flush().await.unwrap();
}

async fn read_expected(io: &mut TokioIo<Upgraded>, expected: &[u8]) {
    let mut buf = vec![0_u8; expected.len()];
    tokio::time::timeout(PATIENCE, io.read_exact(&mut buf))
        .await
        .expect("WebSocket frame timed out")
        .unwrap();
    assert_eq!(buf, expected);
}

async fn run_scripted_ws(mut io: TokioIo<Upgraded>) {
    write_and_flush(&mut io, b"SERVER-HELLO").await;
    read_expected(&mut io, b"CLIENT-MSG-1").await;
    write_and_flush(&mut io, b"SERVER-REPLY-1").await;
    let mut rest = Vec::new();
    io.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, b"CLIENT-FINAL");
    io.write_all(b"SERVER-BYE").await.unwrap();
    io.shutdown().await.unwrap();
}

fn ws_request(host: &str, path: &str, request_id: &str) -> Request<Full<Bytes>> {
    Request::get(path)
        .header("host", host)
        .header("connection", "keep-alive, Upgrade, x-hop-secret")
        .header("upgrade", "websocket")
        .header("sec-websocket-key", WS_KEY)
        .header("sec-websocket-version", "13")
        .header("authorization", "Bearer client-own-ws-token")
        .header("x-api-key", "tc-proxy-key")
        .header("proxy-connection", "keep-alive")
        .header("x-hop-secret", "must-strip")
        .header("x-request-id", request_id)
        .body(Full::new(Bytes::new()))
        .unwrap()
}

async fn send_ws_over<I>(
    io: I,
    request: Request<Full<Bytes>>,
) -> (Response<Incoming>, JoinHandle<()>)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut sender, conn) = client_http1::handshake(io).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let response = tokio::time::timeout(PATIENCE, sender.send_request(request))
        .await
        .expect("upgrade response never arrived")
        .unwrap();
    (response, driver)
}

fn assert_ws_101_headers(response: &Response<Incoming>, expected_req_id: &str) {
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let headers = response.headers();
    assert_eq!(
        headers
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("upgrade")
    );
    assert_eq!(
        headers.get("upgrade").and_then(|v| v.to_str().ok()),
        Some("websocket")
    );
    assert_eq!(
        headers
            .get("sec-websocket-accept")
            .and_then(|v| v.to_str().ok()),
        Some(WS_ACCEPT)
    );
    assert_eq!(
        headers
            .get(CORRELATION_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some(expected_req_id)
    );
    assert_eq!(headers.get("keep-alive"), None);
    assert_eq!(headers.get("proxy-connection"), None);
    assert_eq!(headers.get("content-length"), None);
    assert_eq!(
        headers.get("x-ws-server").and_then(|v| v.to_str().ok()),
        Some("ok")
    );
}

fn assert_ws_upstream_headers(seen: &SeenUpgrade, expected_target: &str) {
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.target, expected_target);
    for (name, expected) in [
        ("connection", Some("upgrade")),
        ("upgrade", Some("websocket")),
        ("sec-websocket-key", Some(WS_KEY)),
        ("sec-websocket-version", Some("13")),
        ("authorization", Some("Bearer client-own-ws-token")),
        ("x-api-key", None),
        ("proxy-connection", None),
        ("x-hop-secret", None),
    ] {
        assert_eq!(seen.header(name), expected, "{name}");
    }
}

async fn assert_ws_exchange(upgraded: Upgraded) {
    let mut io = TokioIo::new(upgraded);
    read_expected(&mut io, b"SERVER-HELLO").await;
    write_and_flush(&mut io, b"CLIENT-MSG-1").await;
    read_expected(&mut io, b"SERVER-REPLY-1").await;
    io.write_all(b"CLIENT-FINAL").await.unwrap();
    io.shutdown().await.unwrap();
    let mut tail = Vec::new();
    tokio::time::timeout(PATIENCE, io.read_to_end(&mut tail))
        .await
        .expect("server close timed out")
        .unwrap();
    assert_eq!(tail, b"SERVER-BYE");
}

#[tokio::test]
async fn base_url_websocket_upgrade_relays_bidirectionally_on_client_credential_paths() {
    let ws = WsUpstream::start(WsMode::Scripted).await;
    let bench = Setup::new(&["a"]).upstream(&ws.origin()).start().await;
    let mut events = bench.events();

    for (path, req_id) in [
        ("/v1/code/sessions", "ws-base-1"),
        ("/v1/session_ingress/abc?token=1", "ws-base-2"),
    ] {
        let tcp = TcpStream::connect(bench.client.address).await.unwrap();
        let host = bench.client.address.to_string();
        let (mut response, driver) =
            send_ws_over(TokioIo::new(tcp), ws_request(&host, path, req_id)).await;
        assert_ws_101_headers(&response, req_id);
        let upgraded = tokio::time::timeout(PATIENCE, hyper::upgrade::on(&mut response))
            .await
            .expect("client upgrade timed out")
            .unwrap();
        assert_ws_exchange(upgraded).await;
        let _ = tokio::time::timeout(PATIENCE, driver).await;

        let seen = ws.seen().pop().unwrap();
        assert_ws_upstream_headers(&seen, path);
    }

    assert!(
        sent(&mut events).is_empty(),
        "a client-credential upgrade opened a pool flight"
    );
}

#[tokio::test]
async fn mitm_http1_websocket_upgrade_relays_bidirectionally_and_stops_cleanly() {
    let ws = WsUpstream::start(WsMode::Scripted).await;
    let bench = Setup::new(&["a"])
        .http1_only()
        .upstream(&ws.origin())
        .start()
        .await;

    for (path, req_id) in [
        ("/v1/code/sessions/s1", "ws-mitm-1"),
        ("/v1/session_ingress/s2?mode=live", "ws-mitm-2"),
    ] {
        let (answered, stream) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
        assert_eq!(answered.status, 200);
        let tls_stream = tls(stream, &bench.ca, INTERCEPTED, BOTH).await.unwrap();
        assert_eq!(chosen(&tls_stream).as_deref(), Some(HTTP11));
        let (mut response, driver) = send_ws_over(
            TokioIo::new(tls_stream),
            ws_request(INTERCEPTED, path, req_id),
        )
        .await;
        assert_ws_101_headers(&response, req_id);
        let upgraded = tokio::time::timeout(PATIENCE, hyper::upgrade::on(&mut response))
            .await
            .expect("MITM client upgrade timed out")
            .unwrap();
        assert_ws_exchange(upgraded).await;
        let _ = tokio::time::timeout(PATIENCE, driver).await;

        let seen = ws.seen().pop().unwrap();
        assert_ws_upstream_headers(&seen, path);
    }

    // Verify `stop` closes an open WebSocket relay cleanly and drains every
    // tracked proxy task.
    let held_ws = WsUpstream::start(WsMode::Hold).await;
    let bench = Setup::new(&["a"])
        .http1_only()
        .upstream(&held_ws.origin())
        .start()
        .await;
    let (answered, stream) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert_eq!(answered.status, 200);
    let tls_stream = tls(stream, &bench.ca, INTERCEPTED, &[HTTP11])
        .await
        .unwrap();
    let (mut response, _driver) = send_ws_over(
        TokioIo::new(tls_stream),
        ws_request(INTERCEPTED, "/v1/code/sessions/held", "ws-hold-1"),
    )
    .await;
    assert_ws_101_headers(&response, "ws-hold-1");
    let upgraded = tokio::time::timeout(PATIENCE, hyper::upgrade::on(&mut response))
        .await
        .unwrap()
        .unwrap();
    let mut io = TokioIo::new(upgraded);
    let mut open = [0_u8; 4];
    io.read_exact(&mut open).await.unwrap();
    assert_eq!(&open, b"OPEN");

    bench.stop.cancel();
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), io.read_to_end(&mut rest)).await;
    let ended = matches!(closed, Ok(Ok(0)))
        || matches!(closed, Ok(Err(ref error)) if error.kind() == std::io::ErrorKind::UnexpectedEof);
    assert!(
        ended && rest.is_empty(),
        "held WebSocket stayed open after stop: {closed:?}, rest={rest:?}"
    );
    bench.tasks.close();
    tokio::time::timeout(Duration::from_secs(2), bench.tasks.wait())
        .await
        .expect("upgrade relay task outlived stop");
}

#[tokio::test]
async fn upgrade_non_101_rejection_and_unreachable_upstream() {
    let body = r#"{"type":"error","error":{"type":"authentication_error","message":"expired"}}"#;
    let ws = WsUpstream::start(WsMode::Reject {
        status: StatusCode::UNAUTHORIZED,
        body: body.to_owned(),
    })
    .await;
    let bench = Setup::new(&["a"]).upstream(&ws.origin()).start().await;
    let host = bench.client.address.to_string();
    let request = ws_request(&host, "/v1/code/sessions/ws", "ws-reject-1");
    let answer = bench.client.call(request).await.unwrap();
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer.text(), body);
    assert_eq!(answer.header("set-cookie"), Some("ws_session=abc"));
    assert_eq!(
        answer.header(CORRELATION_HEADER.as_str()),
        Some("ws-reject-1")
    );

    // Unreachable upstream returns 502 with correlation header stamped.
    let freed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone = format!("http://{}", freed.local_addr().unwrap());
    drop(freed);
    let bench = Setup::new(&["a"]).upstream(&gone).start().await;
    let host = bench.client.address.to_string();
    let request = ws_request(&host, "/v1/code/sessions/ws", "ws-gone-1");
    let answer = bench.client.call(request).await.unwrap();
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY);
    assert_eq!(answer.json()["error"]["message"], "Upstream unreachable");
    assert_eq!(
        answer.header(CORRELATION_HEADER.as_str()),
        Some("ws-gone-1")
    );
}

#[tokio::test]
async fn base_url_websocket_upgrade_blocks_cross_origin_cswsh() {
    let ws = WsUpstream::start(WsMode::Scripted).await;
    let bench = Setup::new(&["a"]).upstream(&ws.origin()).start().await;
    let host = bench.client.address.to_string();

    for (header_name, header_value) in [
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let mut req = ws_request(&host, "/v1/code/sessions", "ws-cswsh");
        req.headers_mut().insert(
            HeaderName::from_static(header_name),
            HeaderValue::from_static(header_value),
        );
        let answer = bench.client.call(req).await.unwrap();
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{header_name}");
        let msg = answer.json()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(msg.contains("cross-origin"), "{msg}");
    }
    for (method, path) in [
        (Method::GET, "/v1/messages/count_tokens"),
        (Method::POST, "/api/event_logging/v2/batch"),
        (Method::POST, "/v1/oauth/token"),
    ] {
        let mut req = ws_request(&host, path, "ws-non-client");
        *req.method_mut() = method.clone();
        let answer = bench.client.call(req).await.unwrap();
        assert_eq!(
            answer.status,
            StatusCode::NOT_IMPLEMENTED,
            "{method} {path}"
        );
        assert_eq!(answer.header("connection"), Some("close"));
        assert_eq!(answer.header("keep-alive"), None);
    }
    assert!(
        ws.seen().is_empty(),
        "a cross-origin or non-client-credential upgrade reached upstream"
    );
}

/// Starts a raw-TCP server whose routes sleep `delay` before headers and/or
/// between chunked body parts.
async fn start_slow_server(delay: Duration) -> (SocketAddr, CancellationToken, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = stop.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else {
                break;
            };
            let conn_stop = stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = serve_slow_conn(stream, delay) => {}
                    () = conn_stop.cancelled() => {}
                }
            });
        }
    });
    (addr, cancel, task)
}

async fn read_request_path(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let first_line = String::from_utf8_lossy(&head);
    let path = first_line
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    Some(path.to_owned())
}

async fn serve_slow_conn(mut stream: TcpStream, delay: Duration) {
    let Some(path) = read_request_path(&mut stream).await else {
        return;
    };
    if path == "/slow-body" {
        serve_slow_body(stream, delay).await;
    } else {
        serve_slow_headers(stream, delay, path.starts_with("/v1/code/")).await;
    }
}

async fn serve_slow_body(mut stream: TcpStream, delay: Duration) {
    let head = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n6\r\nfirst\n\r\n";
    if stream.write_all(head).await.is_ok() {
        tokio::time::sleep(delay).await;
        let _ = stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n").await;
    }
}

async fn serve_slow_headers(mut stream: TcpStream, delay: Duration, second_chunk: bool) {
    tokio::time::sleep(delay).await;
    let reply = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n6\r\npart1\n\r\n";
    if stream.write_all(reply).await.is_err() {
        return;
    }
    let tail: &[u8] = if second_chunk {
        tokio::time::sleep(delay).await;
        b"6\r\npart2\n\r\n0\r\n\r\n"
    } else {
        b"0\r\n\r\n"
    };
    let _ = stream.write_all(tail).await;
}

#[tokio::test]
async fn client_credential_long_poll_streams_untimed_while_forward_and_pooled_stay_bounded() {
    let delay = Duration::from_millis(450);
    let (slow_addr, slow_cancel, slow_task) = start_slow_server(delay).await;
    let slow_origin = format!("http://{slow_addr}");
    let bench = Setup::new(&["a"])
        .allow_loopback()
        .upstream(&slow_origin)
        .proxy("upstream_headers_timeout_ms = 200\nupstream_body_timeout_ms = 200")
        .start()
        .await;

    // 1. ClientCredential long-poll waits past both headers_timeout (200 ms)
    //    and body_timeout (200 ms) and completes cleanly.
    let long_poll = bench
        .client
        .call(bench.client.request(
            Method::GET,
            "/v1/code/sessions/long/events",
            &[("authorization", "Bearer client-own")],
        ))
        .await
        .unwrap();
    assert_eq!(long_poll.status, StatusCode::OK);
    assert_eq!(long_poll.text(), "part1\npart2\n");

    // 2. Plain forwarding still enforces bounded headers_timeout -> 502.
    let fwd_head = bench
        .client
        .call(bench.client.request(
            Method::GET,
            &format!("http://{slow_addr}/slow-headers"),
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(fwd_head.status, StatusCode::BAD_GATEWAY);

    // 3. Plain forwarding still enforces bounded body_timeout -> body cut.
    let fwd_body_head = bench
        .client
        .open(
            bench
                .client
                .request(Method::GET, &format!("http://{slow_addr}/slow-body"), &[]),
        )
        .await
        .unwrap();
    assert_eq!(fwd_body_head.status(), StatusCode::OK);
    let fwd_body = tokio::time::timeout(PATIENCE, fwd_body_head.into_body().collect()).await;
    assert!(
        matches!(fwd_body, Ok(Err(_))),
        "forwarded body did not time out: {fwd_body:?}"
    );

    // 4. Pooled path still enforces bounded headers_timeout (never returns 200).
    let pooled = bench
        .client
        .call(
            bench
                .client
                .to("/v1/messages")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
                .unwrap(),
        )
        .await;
    assert!(
        !matches!(pooled, Ok(ref answer) if answer.status == StatusCode::OK),
        "pooled request ignored bounded headers_timeout: {pooled:?}"
    );

    slow_cancel.cancel();
    slow_task.abort();
}

/// Real provider reply header names read from the checked-in live fixture so
/// this test exercises exact wire names without duplicating provider literals.
#[derive(Debug)]
struct FixtureHeaders {
    overage_status: String,
    overage_reason: String,
    upgrade_paths: String,
    org_header: String,
    five_hour_util: String,
}

fn fixture_headers() -> FixtureHeaders {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../fixtures/anthropic/live-subscription-turn.json"
    ))
    .unwrap();
    let headers = fixture["messages_reply"]["headers"].as_object().unwrap();
    let find_key = |suffix: &str| {
        headers
            .keys()
            .find(|name| name.ends_with(suffix))
            .unwrap()
            .clone()
    };
    let overage_status = find_key("-overage-status");
    let overage_reason = find_key("-overage-disabled-reason");
    let upgrade_paths = overage_status.replace("overage-status", "upgrade-paths");
    let five_hour_util = find_key("-5h-utilization");
    let org_header = fixture["messages_reply"]["header_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_ascii_lowercase)
        .find(|name| name.ends_with("-organization-id"))
        .unwrap();
    FixtureHeaders {
        overage_status,
        overage_reason,
        upgrade_paths,
        org_header,
        five_hour_util,
    }
}

async fn reload_wire_policy(
    bench: &Bench,
    forward_cookies: bool,
    strip_overage_headers: bool,
    strip_org_header: bool,
) {
    let text = format!(
        "[pool.storm_ramp]\nenabled = false\n[proxy]\n\
         forward_cookies = {forward_cookies}\n\
         strip_overage_headers = {strip_overage_headers}\n\
         strip_org_header = {strip_org_header}\n"
    );
    std::fs::write(&bench.config, text).unwrap();
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
}

#[tokio::test]
async fn live_wire_policy_strips_pooled_headers_by_default_and_reloads_live() {
    let names = Arc::new(fixture_headers());
    let reply_names = Arc::clone(&names);
    let upstream = Server::start(move |_| {
        let body = r#"{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-x","usage":{"input_tokens":1,"output_tokens":1}}"#;
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .header("set-cookie", "upstream_sid=secret")
            .header(reply_names.overage_status.as_str(), "rejected")
            .header(reply_names.overage_reason.as_str(), "out_of_credits")
            .header(reply_names.upgrade_paths.as_str(), "max_20x")
            .header(reply_names.org_header.as_str(), "org-123")
            .header(reply_names.five_hour_util.as_str(), "0.25")
            .header("proxy-connection", "keep-alive")
            .header("connection", "x-reply-hop")
            .header("x-reply-hop", "strip-me")
            .body(Full::new(Bytes::from_static(body.as_bytes())))
            .unwrap()
    })
    .await;
    let bench = Setup::new(&["a"])
        .upstream(&upstream.origin())
        .start()
        .await;

    let req_headers = [
        ("cookie", "client_sid=secret"),
        ("proxy-connection", "keep-alive"),
        ("connection", "x-req-hop"),
        ("x-req-hop", "strip-me"),
    ];

    // 1. Default config on pooled path strips cookies, overage/upgrade
    //    headers, org header, proxy-connection, and Connection-nominated hops.
    let pooled = bench.client.post("/v1/messages", &req_headers, WHOLE).await;
    assert_eq!(pooled.status, StatusCode::OK);
    assert_eq!(pooled.header("set-cookie"), None);
    assert_eq!(pooled.header(&names.overage_status), None);
    assert_eq!(pooled.header(&names.overage_reason), None);
    assert_eq!(pooled.header(&names.upgrade_paths), None);
    assert_eq!(pooled.header(&names.org_header), None);
    assert_eq!(pooled.header("proxy-connection"), None);
    assert_eq!(pooled.header("x-reply-hop"), None);
    assert_eq!(pooled.header(&names.five_hour_util), Some("0.25"));
    let seen = upstream.seen().pop().unwrap();
    assert_eq!(seen.header("cookie"), None);
    assert_eq!(seen.header("proxy-connection"), None);
    assert_eq!(seen.header("x-req-hop"), None);

    // 2. ClientCredential path keeps cookies and org header, while stripping
    //    overage/upgrade headers (parity across all relay paths),
    //    proxy-connection, and Connection-nominated hops.
    let mut client_headers = req_headers.to_vec();
    client_headers.push(("authorization", "Bearer client-own"));
    let profile = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/oauth/profile", &client_headers),
        )
        .await
        .unwrap();
    assert_eq!(profile.status, StatusCode::OK);
    assert_eq!(profile.header("set-cookie"), Some("upstream_sid=secret"));
    assert_eq!(profile.header(&names.overage_status), None);
    assert_eq!(profile.header(&names.upgrade_paths), None);
    assert_eq!(profile.header(&names.org_header), Some("org-123"));
    assert_eq!(profile.header("proxy-connection"), None);
    assert_eq!(profile.header("x-reply-hop"), None);
    let seen = upstream.seen().pop().unwrap();
    assert_eq!(seen.header("cookie"), Some("client_sid=secret"));
    assert_eq!(seen.header("proxy-connection"), None);
    assert_eq!(seen.header("x-req-hop"), None);

    // 3. Reloading config flips all three WirePolicy flags live without restart,
    //    including overage headers on ClientCredential paths.
    reload_wire_policy(&bench, true, false, false).await;
    let profile_relaxed = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/oauth/profile", &client_headers),
        )
        .await
        .unwrap();
    assert_eq!(profile_relaxed.status, StatusCode::OK);
    assert_eq!(
        profile_relaxed.header(&names.overage_status),
        Some("rejected")
    );
    assert_eq!(
        profile_relaxed.header(&names.upgrade_paths),
        Some("max_20x")
    );
    let relaxed = bench.client.post("/v1/messages", &req_headers, WHOLE).await;
    assert_eq!(relaxed.status, StatusCode::OK);
    assert_eq!(relaxed.header("set-cookie"), Some("upstream_sid=secret"));
    assert_eq!(relaxed.header(&names.overage_status), Some("rejected"));
    assert_eq!(
        relaxed.header(&names.overage_reason),
        Some("out_of_credits")
    );
    assert_eq!(relaxed.header(&names.upgrade_paths), Some("max_20x"));
    assert_eq!(relaxed.header(&names.org_header), Some("org-123"));
    assert_eq!(relaxed.header("proxy-connection"), None);
    assert_eq!(relaxed.header("x-reply-hop"), None);
    let seen = upstream.seen().pop().unwrap();
    assert_eq!(seen.header("cookie"), Some("client_sid=secret"));
    assert_eq!(seen.header("proxy-connection"), None);
    assert_eq!(seen.header("x-req-hop"), None);

    // 4. Reloading back restores strict defaults live.
    reload_wire_policy(&bench, false, true, true).await;
    let strict_again = bench.client.post("/v1/messages", &req_headers, WHOLE).await;
    assert_eq!(strict_again.status, StatusCode::OK);
    assert_eq!(strict_again.header("set-cookie"), None);
    assert_eq!(strict_again.header(&names.overage_status), None);
    assert_eq!(strict_again.header(&names.upgrade_paths), None);
    assert_eq!(strict_again.header(&names.org_header), None);
    let seen = upstream.seen().pop().unwrap();
    assert_eq!(seen.header("cookie"), None);
}

#[tokio::test]
async fn websocket_upgrade_strips_overage_headers_on_101_and_rejection() {
    let names = Arc::new(fixture_headers());

    // 1. 101 Switching Protocols: overage headers stripped when strip_overage_headers = true
    //    and preserved when reloaded to false.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let srv_names = Arc::clone(&names);
    let srv = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = stop_srv.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else { break };
            let names = Arc::clone(&srv_names);
            let conn_stop = stop_srv.clone();
            tokio::spawn(async move {
                let service = service_fn(move |mut req: Request<Incoming>| {
                    let names = Arc::clone(&names);
                    let path = req.uri().path().to_owned();
                    async move {
                        if path.contains("reject") {
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::FORBIDDEN)
                                    .header("content-type", "application/json")
                                    .header(names.overage_status.as_str(), "rejected")
                                    .header(names.upgrade_paths.as_str(), "max_20x")
                                    .body(Full::new(Bytes::from_static(br#"{"error":"denied"}"#)))
                                    .unwrap(),
                            )
                        } else {
                            let on_up = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                let _ = on_up.await;
                            });
                            Ok(Response::builder()
                                .status(StatusCode::SWITCHING_PROTOCOLS)
                                .header("connection", "upgrade")
                                .header("upgrade", "websocket")
                                .header("sec-websocket-accept", WS_ACCEPT)
                                .header(names.overage_status.as_str(), "rejected")
                                .header(names.upgrade_paths.as_str(), "max_20x")
                                .body(Full::new(Bytes::new()))
                                .unwrap())
                        }
                    }
                });
                let conn = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades();
                tokio::select! {
                    _ = conn => {}
                    () = conn_stop.cancelled() => {}
                }
            });
        }
    });

    let bench = Setup::new(&["a"])
        .upstream(&format!("http://{addr}"))
        .start()
        .await;
    let host = bench.client.address.to_string();

    // Default (strip_overage_headers = true): both 101 and 403 strip overage headers.
    let (res_101, _up) = open_ws_via_base(&bench, &host, "/v1/session_ingress/ws/s1").await;
    assert_eq!(res_101.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert!(res_101.headers().get(&names.overage_status).is_none());
    assert!(res_101.headers().get(&names.upgrade_paths).is_none());

    let res_403 = bench
        .client
        .call(ws_request(&host, "/v1/session_ingress/ws/reject", "ws-r1"))
        .await
        .unwrap();
    assert_eq!(res_403.status, StatusCode::FORBIDDEN);
    assert_eq!(res_403.header(&names.overage_status), None);
    assert_eq!(res_403.header(&names.upgrade_paths), None);

    // Reload strip_overage_headers = false: both 101 and 403 preserve them.
    reload_wire_policy(&bench, false, false, true).await;
    let (res_101_b, _up_b) = open_ws_via_base(&bench, &host, "/v1/session_ingress/ws/s2").await;
    assert_eq!(res_101_b.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        res_101_b
            .headers()
            .get(&names.overage_status)
            .and_then(|v| v.to_str().ok()),
        Some("rejected")
    );
    assert_eq!(
        res_101_b
            .headers()
            .get(&names.upgrade_paths)
            .and_then(|v| v.to_str().ok()),
        Some("max_20x")
    );

    let res_403_b = bench
        .client
        .call(ws_request(&host, "/v1/session_ingress/ws/reject", "ws-r2"))
        .await
        .unwrap();
    assert_eq!(res_403_b.status, StatusCode::FORBIDDEN);
    assert_eq!(res_403_b.header(&names.overage_status), Some("rejected"));
    assert_eq!(res_403_b.header(&names.upgrade_paths), Some("max_20x"));

    stop.cancel();
    srv.abort();
}

async fn open_ws_via_base(
    bench: &Bench,
    host: &str,
    path: &str,
) -> (Response<Incoming>, hyper::upgrade::OnUpgrade) {
    let stream = TcpStream::connect(bench.client.address).await.unwrap();
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let mut req = ws_request(host, path, "ws-hdr-test");
    let on_upgrade = hyper::upgrade::on(&mut req);
    let res = sender.send_request(req).await.unwrap();
    (res, on_upgrade)
}

#[tokio::test]
async fn websocket_upgrade_allows_local_origin_ipv6_host_and_rejects_bad_targets_with_400() {
    let ws = WsUpstream::start(WsMode::Hold).await;
    let bench = Setup::new(&["a"]).upstream(&ws.origin()).start().await;
    let port = bench.client.address.port();

    // 1. Key-less local Origin + bracketed IPv6 loopback Host succeeds (101).
    let stream = TcpStream::connect(bench.client.address).await.unwrap();
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let mut req = ws_request(
        &format!("[::1]:{port}"),
        "/v1/session_ingress/ws/local",
        "ws-v6",
    );
    req.headers_mut().insert(
        "origin",
        HeaderValue::from_str(&format!("http://localhost:{port}")).unwrap(),
    );
    let res = sender.send_request(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);

    // 2. Crafted targets (`//evil.example/p`, `/\evil`, absolute-form URI)
    //    are refused with 400 Bad Request + Connection: close and never hit upstream.
    let before = ws.seen().len();
    for raw_target in [
        "//evil.example/v1/session_ingress/ws",
        "/\\evil.example/v1/session_ingress/ws",
        "http://evil.example/v1/session_ingress/ws",
    ] {
        let mut raw = TcpStream::connect(bench.client.address).await.unwrap();
        let req_bytes = format!(
            "GET {raw_target} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Key: {WS_KEY}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        raw.write_all(req_bytes.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let Ok(b) = tokio::time::timeout(PATIENCE, raw.read_u8()).await.unwrap() else {
                break;
            };
            head.push(b);
        }
        let text = String::from_utf8_lossy(&head);
        assert!(
            text.starts_with("HTTP/1.1 400 "),
            "expected 400 for {raw_target:?}, got: {text:?}"
        );
        assert!(
            text.to_ascii_lowercase().contains("connection: close"),
            "expected connection: close for {raw_target:?}, got: {text:?}"
        );
    }
    assert_eq!(
        ws.seen().len(),
        before,
        "malformed upgrade target must never reach upstream"
    );
}
