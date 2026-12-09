//! Opt-in TCP control API listener, threat-model security controls, static web
//! dashboard assets, and CLIProxyAPI usage routes (`/v0/management/*`).

use std::net::SocketAddr;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tug_api::{Error as ApiError, TcpConfig, start_tcp};
use tug_domain::{Quota, Seen, Used, Window};
use tug_protocol::{CallerKind, ClientKeyScope, ErrorCode, Problem, ServerState};
use tug_providers::{API_KEY_HEADER, CODEX_RESET_CREDITS_URL, USAGE_URL};

use crate::bench::{NOW, Setup, facts};

const FULL_CONFIG: &str = "\
[proxy]
api_key = \"op-secret-key\"
trust_loopback = false
cliproxy_api = \"read\"

[[proxy.client_keys]]
name = \"full-bot\"
key = \"full-secret-key\"
scope = \"full\"

[[proxy.client_keys]]
name = \"read-bot\"
key = \"read-secret-key\"
scope = \"read\"

[[proxy.client_keys]]
name = \"inf-bot\"
key = \"inf-secret-key\"
scope = \"inference\"
";

struct RawReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawReply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut has_host = false;
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_host {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    req.push_str("Connection: close\r\n\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_part) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let parsed_headers = lines
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            Some((k.trim().to_owned(), v.trim().to_owned()))
        })
        .collect();
    RawReply {
        status,
        headers: parsed_headers,
        body: body_part.to_owned(),
    }
}

#[tokio::test]
async fn non_loopback_tcp_bind_without_keys_is_refused() {
    let bench = Setup::new().start().await;
    let addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let err = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig::new(addr),
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ApiError::InsecureBind { .. }), "{err}");
    bench.stop().await;
}

#[tokio::test]
async fn static_dashboard_assets_bypass_auth_and_carry_strict_csp() {
    let bench = Setup::new().config(FULL_CONFIG).start().await;
    let addr = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig::new("127.0.0.1:0".parse().unwrap()),
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap();

    for (path, expected_ct) in [
        ("/", "text/html"),
        ("/dashboard", "text/html"),
        ("/app.css", "text/css"),
        ("/app.js", "application/javascript"),
    ] {
        let reply = send_raw(addr, "GET", path, &[], "").await;
        assert_eq!(reply.status, 200, "{path}");
        assert!(reply.header("content-type").unwrap().contains(expected_ct));
        let csp = reply.header("content-security-policy").unwrap();
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert!(!csp.contains("unsafe-inline"), "{csp}");
        assert_eq!(reply.header("cache-control"), Some("no-store"));
        assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
    }

    // Without key and trust_loopback = false, /v1/server requires auth.
    let unauth = send_raw(addr, "GET", "/v1/server", &[], "").await;
    assert_eq!(unauth.status, 401);
    let problem: Problem = serde_json::from_str(&unauth.body).unwrap();
    assert_eq!(problem.code, ErrorCode::Unauthorized);

    bench.stop().await;
}

#[tokio::test]
async fn csrf_dns_rebinding_and_forwarding_header_guards_enforce_threat_model() {
    let bench = Setup::new()
        .config("[proxy]\napi_key = \"op-secret-key\"\ntrust_loopback = true\n")
        .start()
        .await;
    let addr = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig::new("127.0.0.1:0".parse().unwrap()),
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap();

    // Key-less direct loopback with local Host succeeds and reports operator caller + control_url.
    let ok = send_raw(addr, "GET", "/v1/server", &[], "").await;
    assert_eq!(ok.status, 200);
    let state: ServerState = serde_json::from_str(&ok.body).unwrap();
    assert_eq!(state.caller.as_ref().unwrap().kind, CallerKind::Operator);
    assert_eq!(
        state.control_url.as_ref().map(|t| t.as_str()),
        Some(format!("http://{addr}").as_str())
    );

    // X-Forwarded-For disables loopback exemption -> 401.
    let fwd = send_raw(
        addr,
        "GET",
        "/v1/server",
        &[("X-Forwarded-For", "203.0.113.9")],
        "",
    )
    .await;
    assert_eq!(fwd.status, 401);

    // Key-less loopback with non-local Host (DNS rebinding) -> 403.
    let rebind = send_raw(
        addr,
        "GET",
        "/v1/server",
        &[("Host", "evil.example:3458")],
        "",
    )
    .await;
    assert_eq!(rebind.status, 403);

    // Cross-site mutation EVEN WITH valid operator key -> 403.
    let csrf = send_raw(
        addr,
        "POST",
        "/v1/server/drain",
        &[
            ("Authorization", "Bearer op-secret-key"),
            ("Sec-Fetch-Site", "cross-site"),
        ],
        "",
    )
    .await;
    assert_eq!(csrf.status, 403);

    // Mutation with bare Origin and no Sec-Fetch-Site -> 403.
    let bare_origin = send_raw(
        addr,
        "POST",
        "/v1/server/drain",
        &[
            ("Authorization", "Bearer op-secret-key"),
            ("Origin", "https://evil.example"),
        ],
        "",
    )
    .await;
    assert_eq!(bare_origin.status, 403);

    // Same-origin mutation with valid operator key -> 200.
    let allowed = send_raw(
        addr,
        "POST",
        "/v1/server/drain",
        &[
            ("Authorization", "Bearer op-secret-key"),
            ("Sec-Fetch-Site", "same-origin"),
            ("Origin", &format!("http://{addr}")),
        ],
        "",
    )
    .await;
    assert_eq!(allowed.status, 200);

    bench.stop().await;
}

#[tokio::test]
async fn client_key_scopes_enforce_inference_read_full_and_operator_tiers() {
    let bench = Setup::new()
        .config(FULL_CONFIG)
        .account(1, "work")
        .start()
        .await;
    let addr = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig::new("127.0.0.1:0".parse().unwrap()),
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap();

    // Inference key: 403 on both /v1/* and /v0/management/*.
    let inf = [("Authorization", "Bearer inf-secret-key")];
    assert_eq!(
        send_raw(addr, "GET", "/v1/server", &inf, "").await.status,
        403
    );
    assert_eq!(
        send_raw(addr, "GET", "/v0/management/auth-files", &inf, "")
            .await
            .status,
        403
    );

    // Read key: allowed on safe GETs + management; refused on excluded GETs and all writes.
    let read_hdr = [("Authorization", "Bearer read-secret-key")];
    let srv = send_raw(addr, "GET", "/v1/server", &read_hdr, "").await;
    assert_eq!(srv.status, 200);
    let state: ServerState = serde_json::from_str(&srv.body).unwrap();
    let caller = state.caller.unwrap();
    assert_eq!(caller.kind, CallerKind::Client);
    assert_eq!(caller.client.unwrap().as_str(), "read-bot");
    assert_eq!(caller.scope, Some(ClientKeyScope::Read));
    assert!(caller.refused.iter().any(|r| r.as_str() == "reload"));
    assert_eq!(
        send_raw(addr, "GET", "/v0/management/auth-files", &read_hdr, "")
            .await
            .status,
        200
    );
    for blocked in ["/v1/resets", "/v1/callback", "/v1/sessions/s1/advice"] {
        assert_eq!(
            send_raw(addr, "GET", blocked, &read_hdr, "").await.status,
            403,
            "{blocked}"
        );
    }
    assert_eq!(
        send_raw(addr, "POST", "/v1/server/reload", &read_hdr, "")
            .await
            .status,
        403
    );

    // Full key: allowed on switch, reload, probe; refused on admin mutations and excluded GETs.
    let full_hdr = [("Authorization", "Bearer full-secret-key")];
    assert_eq!(
        send_raw(addr, "POST", "/v1/accounts/1/switch", &full_hdr, "")
            .await
            .status,
        200
    );
    assert_eq!(
        send_raw(addr, "POST", "/v1/server/reload", &full_hdr, "")
            .await
            .status,
        200
    );
    for (method, path) in [
        ("POST", "/v1/accounts/1/disable"),
        ("POST", "/v1/server/drain"),
        ("PATCH", "/v1/settings"),
        ("GET", "/v1/resets"),
    ] {
        assert_eq!(
            send_raw(addr, method, path, &full_hdr, "").await.status,
            403,
            "{method} {path}"
        );
    }

    // Operator key: allowed on admin mutations (drain / undrain).
    let api_key_hdr = API_KEY_HEADER;
    let op_hdr = [(api_key_hdr.as_str(), "op-secret-key")];
    assert_eq!(
        send_raw(addr, "POST", "/v1/server/drain", &op_hdr, "")
            .await
            .status,
        200
    );
    assert_eq!(
        send_raw(addr, "POST", "/v1/server/undrain", &op_hdr, "")
            .await
            .status,
        200
    );

    bench.stop().await;
}

#[tokio::test]
async fn cliproxy_routes_synthesize_usage_enforce_cap_and_respect_off_mode() {
    let win = Window::new(Some(Seen::new(Used::new(0.45).unwrap(), NOW)), None);
    let quota = Quota::default()
        .with_five_hour(win)
        .with_weekly(win)
        .with_five_hour_stated(Some(true))
        .with_weekly_stated(Some(true));
    let bench = Setup::new()
        .config(FULL_CONFIG)
        .account(1, "claude-a")
        .quota(quota)
        .start()
        .await;
    let addr = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig::new("127.0.0.1:0".parse().unwrap()),
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap();

    let mgmt = [("X-Management-Key", "op-secret-key")];
    let files = send_raw(addr, "GET", "/v0/management/auth-files", &mgmt, "").await;
    assert_eq!(files.status, 200);
    assert_eq!(files.header("cache-control"), Some("no-store"));
    let parsed: Value = serde_json::from_str(&files.body).unwrap();
    assert_eq!(parsed["files"].as_array().unwrap().len(), 1);

    let call_body = json!({
        "auth_index": "1",
        "method": "GET",
        "url": USAGE_URL,
    })
    .to_string();
    let usage = send_raw(addr, "POST", "/v0/management/api-call", &mgmt, &call_body).await;
    assert_eq!(usage.status, 200);
    let env: Value = serde_json::from_str(&usage.body).unwrap();
    assert_eq!(env["status_code"], 200);
    let inner: Value = serde_json::from_str(env["body"].as_str().unwrap()).unwrap();
    assert_eq!(inner["five_hour"]["utilization"], 45.0);

    // Reset credits URL -> 501; reset-quota path -> 501; oversized body -> 413.
    let reset_body = json!({
        "auth_index": "1",
        "method": "GET",
        "url": CODEX_RESET_CREDITS_URL,
    })
    .to_string();
    assert_eq!(
        send_raw(addr, "POST", "/v0/management/api-call", &mgmt, &reset_body)
            .await
            .status,
        501
    );
    assert_eq!(
        send_raw(addr, "POST", "/v0/management/reset-quota", &mgmt, "")
            .await
            .status,
        501
    );
    let huge = "x".repeat(65 * 1024);
    assert_eq!(
        send_raw(addr, "POST", "/v0/management/api-call", &mgmt, &huge)
            .await
            .status,
        413
    );

    bench.stop().await;

    // When cliproxy_api is off (default), /v0/management/* returns 404.
    let off_bench = Setup::new().start().await;
    let off_addr = start_tcp(
        off_bench.core.clone(),
        None,
        facts(&off_bench.folder),
        TcpConfig::new("127.0.0.1:0".parse().unwrap()),
        off_bench.tasks.clone(),
        off_bench.stop.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        send_raw(off_addr, "GET", "/v0/management/auth-files", &[], "")
            .await
            .status,
        404
    );
    off_bench.stop().await;
}

#[tokio::test]
async fn tcp_sse_enforces_concurrent_stream_limit_and_releases_on_drop() {
    let bench = Setup::new().start().await;
    let addr = start_tcp(
        bench.core.clone(),
        None,
        facts(&bench.folder),
        TcpConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            max_sse_streams: 2,
        },
        bench.tasks.clone(),
        bench.stop.clone(),
    )
    .await
    .unwrap();

    async fn open_sse(addr: SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET /v1/events HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0_u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        s
    }

    let s1 = open_sse(addr).await;
    let s2 = open_sse(addr).await;

    // 3rd concurrent stream receives 503 too_many_streams.
    let third = send_raw(addr, "GET", "/v1/events", &[], "").await;
    assert_eq!(third.status, 503);
    let problem: Problem = serde_json::from_str(&third.body).unwrap();
    assert_eq!(problem.code, ErrorCode::TooManyStreams);

    // Dropping one stream frees a slot once the server sees EOF / next event.
    drop(s1);
    let _ = bench.core.start_drain();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let s3 = open_sse(addr).await;
    drop(s2);
    drop(s3);

    bench.stop().await;
}
