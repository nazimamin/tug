//! End-to-end tests for pooled Codex Responses API WebSocket support over both
//! MITM (`CONNECT chatgpt.com:443`) and base-URL connections: warm multi-turn
//! reuse and prewarm, live in-band `codex.rate_limits` quota updates, lossless
//! `previous_response_not_found` incremental switches, handshake `429`/`401`
//! failover, transparent full-request in-band failover with `x-codex-turn-state`
//! stripping, mid-turn `response.interrupt` forwarding, and security/drain guards.

#![cfg(test)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use http::Request;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::Response as WsResponse;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::{WebSocketStream, client_async};
use tug::serve::{self, Paths, Seed, SeedAccount};
use tug_testkit::{CodexAccount, CodexHeaders, CodexReply, CodexWsTurn, FakeAnthropic, FakeCodex};

const HOUR_MS: i64 = 3_600_000;

fn now_ms() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(0)
}

fn quoted(value: &str) -> String {
    toml_edit::Value::from(value).to_string()
}

fn seed_codex(id: u64, account: &CodexAccount, expires_at: i64) -> SeedAccount {
    SeedAccount {
        id,
        name: account.id.clone(),
        provider: Some("codex".to_owned()),
        codex_account_id: Some(account.chatgpt_account_id.clone()),
        codex_plan_type: Some(account.plan_type.clone()),
        access_token: account.access_token.clone(),
        refresh_token: Some(account.refresh_token.clone()),
        expires_at,
        five_hour: None,
        weekly: None,
        fable: None,
    }
}

async fn start_tug(
    dir: &Path,
    anthropic: &FakeAnthropic,
    codex: &FakeCodex,
    accounts: Vec<SeedAccount>,
) -> serve::Running {
    start_tug_with_proxy(dir, anthropic, codex, accounts, "").await
}

async fn start_tug_with_proxy(
    dir: &Path,
    anthropic: &FakeAnthropic,
    codex: &FakeCodex,
    accounts: Vec<SeedAccount>,
    extra_proxy: &str,
) -> serve::Running {
    let seed_path = dir.join("seed.json");
    let seed = Seed {
        version: Seed::VERSION,
        accounts,
    };
    std::fs::write(&seed_path, serde_json::to_vec(&seed).unwrap()).unwrap();
    let cfg = format!(
        "testing = true\n\
         [pool.storm_ramp]\n\
         enabled = false\n\
         [proxy]\n\
         port = 0\n\
         {extra_proxy}\n\
         [test]\n\
         upstream = {up}\n\
         codex_upstream = {cx}\n\
         allow_loopback = true\n\
         token_endpoint = {tok}\n\
         codex_token_endpoint = {cxtok}\n\
         seed = {seed}\n",
        up = quoted(&anthropic.base_url()),
        cx = quoted(&codex.base_url()),
        tok = quoted(&format!("{}/v1/oauth/token", anthropic.base_url())),
        cxtok = quoted(&codex.token_endpoint()),
        seed = quoted(&seed_path.to_string_lossy()),
    );
    std::fs::write(dir.join("config.toml"), cfg).unwrap();
    let paths = Paths {
        config: dir.join("config.toml"),
        state_dir: dir.join("state"),
        claude_config_dir: dir.join("claude"),
    };
    serve::start(paths, serve::system_time()).await.unwrap()
}

async fn open_mitm_tls(proxy: SocketAddr, ca_path: &Path) -> TlsStream<TcpStream> {
    let mut tcp = TcpStream::connect(proxy).await.unwrap();
    let connect = "CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n";
    tcp.write_all(connect.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tcp.read(&mut byte).await.unwrap();
        assert!(n > 0, "CONNECT closed early");
        head.push(byte[0]);
    }
    assert!(
        String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"),
        "expected CONNECT 200, got {}",
        String::from_utf8_lossy(&head)
    );
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca_path).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(cfg));
    connector
        .connect(ServerName::try_from("chatgpt.com").unwrap(), tcp)
        .await
        .unwrap()
}

async fn connect_mitm_ws(
    proxy: SocketAddr,
    ca_path: &Path,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (WebSocketStream<TlsStream<TcpStream>>, WsResponse) {
    let tls = open_mitm_tls(proxy, ca_path).await;
    let mut req = Request::builder()
        .uri(format!("wss://chatgpt.com{path}"))
        .header("host", "chatgpt.com")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key());
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    client_async(req.body(()).unwrap(), tls).await.unwrap()
}

async fn connect_base_ws(
    proxy: SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (WebSocketStream<TcpStream>, WsResponse) {
    let tcp = TcpStream::connect(proxy).await.unwrap();
    let mut req = Request::builder()
        .uri(format!("ws://{proxy}{path}"))
        .header("host", proxy.to_string())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key());
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client_async(req.body(()).unwrap(), tcp),
    )
    .await
    .expect("timed out during base WS handshake")
    .unwrap()
}

async fn read_json_until<S>(ws: &mut WebSocketStream<S>, terminal: &[&str]) -> Vec<Value>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut events = Vec::new();
    while let Some(msg) = tokio::time::timeout(std::time::Duration::from_secs(3), ws.next())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {terminal:?}; got so far: {events:?}"))
    {
        match msg.unwrap() {
            Message::Text(text) => {
                let val: Value = serde_json::from_str(text.as_str()).unwrap();
                let kind = val["type"].as_str().unwrap_or("");
                let done = terminal.contains(&kind);
                events.push(val);
                if done {
                    break;
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
        }
    }
    events
}

/// MITM Codex WebSocket forwards handshake-only headers (`x-reasoning-included`),
/// reuses a single warm upstream socket across prewarm + incremental follow-up
/// turns, injects pooled credentials, and persists disjoint token usage.
#[tokio::test]
async fn codex_ws_warm_multiturn_prewarm_and_usage_over_mitm() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a").with_plan("plus");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
    )
    .await;

    let (mut ws, resp) = connect_mitm_ws(
        running.proxy(),
        running.authority_certificate(),
        "/backend-api/codex/responses",
        &[
            ("authorization", "Bearer client-dummy-token"),
            ("session_id", "ws-sess-1"),
        ],
    )
    .await;
    assert_eq!(resp.status().as_u16(), 101);
    assert_eq!(
        resp.headers()
            .get("x-reasoning-included")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        resp.headers()
            .get("x-codex-websocket-max-message-bytes")
            .and_then(|v| v.to_str().ok()),
        Some("16777216")
    );

    // Prewarm turn (`generate: false`).
    let prewarm = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "generate": false,
        "client_metadata": { "session_id": "ws-sess-1" }
    });
    ws.send(Message::Text(prewarm.to_string().into()))
        .await
        .unwrap();
    let prewarm_events = read_json_until(&mut ws, &["response.completed"]).await;
    let prewarm_id = prewarm_events[0]["response"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Incremental turn referencing prewarm's response ID reuses the same warm WS.
    let turn = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "previous_response_id": prewarm_id,
        "reasoning": { "effort": "high" },
        "input": [{ "role": "user", "content": "hello" }]
    });
    ws.send(Message::Text(turn.to_string().into()))
        .await
        .unwrap();
    let turn_events = read_json_until(&mut ws, &["response.completed"]).await;
    assert!(
        turn_events.iter().any(
            |e| e["type"] == "response.output_text.delta" && e["delta"] == "hello from codex-a"
        ),
        "expected output delta from codex-a, got {turn_events:?}"
    );
    assert_eq!(
        fake_codex.ws_connections(),
        1,
        "prewarm + incremental turn must reuse one warm upstream WebSocket"
    );

    let handshakes = fake_codex.requests();
    assert_eq!(handshakes.len(), 1);
    assert_eq!(
        handshakes[0].authorization.as_deref(),
        Some("Bearer codex-access-codex-a")
    );
    assert_eq!(
        handshakes[0].chatgpt_account_id.as_deref(),
        Some("acct-codex-codex-a")
    );

    // Disjoint usage (input 100 - 40 cached = 60, cache_read = 40, output = 20)
    // is recorded on the session.
    let (sessions, _) = running.core().sessions();
    let sess = sessions
        .iter()
        .find(|s| s.id().as_str() == "ws-sess-1")
        .expect("session ws-sess-1 recorded");
    let totals = sess
        .models()
        .iter()
        .find(|m| m.model().id().as_str() == "gpt-5.4")
        .expect("gpt-5.4 totals recorded")
        .totals();
    assert_eq!(totals.input, 60);
    assert_eq!(totals.cache_read, 40);
    assert_eq!(totals.output, 20);

    let _ = ws.close(None).await;
    running.stop().await.unwrap();
}

/// Live in-band `codex.rate_limits` updates the pool's quota view immediately,
/// and when the next incremental turn routes to a second account Tug emits
/// retryable `previous_response_not_found` (`retry-after: 0`) so the client
/// reconnects over WebSocket and sends a lossless full turn on account B.
#[tokio::test]
async fn codex_ws_in_band_rate_limits_and_lossless_incremental_switch() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a").with_plan("plus");
    let codex_b = CodexAccount::new("codex-b").with_plan("plus");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();

    // Turn 1 on codex-a reports 99% 5h usage in-band via `codex.rate_limits`.
    let reset_at = (now_ms() / 1000) + 3600;
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({"type": "response.created", "response": {"id": "resp_a_1"}}).to_string(),
            json!({
                "type": "codex.rate_limits",
                "plan_type": "plus",
                "rate_limits": {
                    "primary": { "used_percent": 99.0, "window_minutes": 300, "reset_at": reset_at },
                    "secondary": { "used_percent": 40.0, "window_minutes": 10080, "reset_at": reset_at + 86400 }
                }
            })
            .to_string(),
            json!({"type": "response.output_text.delta", "delta": "turn 1 on a"}).to_string(),
            json!({
                "type": "response.completed",
                "response": { "id": "resp_a_1", "status": "completed", "usage": { "input_tokens": 20, "output_tokens": 10 } }
            })
            .to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    let (mut ws1, _) = connect_base_ws(
        running.proxy(),
        "/backend-api/codex/responses",
        &[("session_id", "ws-switch-1")],
    )
    .await;

    let turn1 = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "input": [{ "role": "user", "content": "turn 1" }]
    });
    ws1.send(Message::Text(turn1.to_string().into()))
        .await
        .unwrap();
    let events1 = read_json_until(&mut ws1, &["response.completed"]).await;
    assert!(events1.iter().any(|e| e["type"] == "codex.rate_limits"));

    // Verify `codex-a` now has 99% five-hour usage recorded in the live pool.
    let (accounts, _) = running.core().accounts();
    let acct_a = accounts
        .iter()
        .find(|a| a.account().name().as_str() == "codex-a")
        .unwrap();
    let five_h = acct_a
        .account()
        .quota()
        .five_hour()
        .reading()
        .map(|r| r.value().value())
        .unwrap_or(0.0);
    assert!(
        five_h >= 0.98,
        "expected codex-a 5h usage >= 0.98 from in-band codex.rate_limits, got {five_h}"
    );

    // Turn 2 sends incremental `previous_response_id: "resp_a_1"`.
    // Because routing moved to codex-b, Tug emits `previous_response_not_found`
    // with `retry-after: 0` and closes WS #1 cleanly.
    let turn2_inc = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "previous_response_id": "resp_a_1",
        "input": [{ "role": "user", "content": "turn 2" }]
    });
    ws1.send(Message::Text(turn2_inc.to_string().into()))
        .await
        .unwrap();
    let err_events = read_json_until(&mut ws1, &["error"]).await;
    assert_eq!(err_events.len(), 1);
    assert_eq!(err_events[0]["status"], 400);
    assert_eq!(
        err_events[0]["error"]["code"],
        "previous_response_not_found"
    );
    assert_eq!(err_events[0]["headers"]["retry-after"], "0");

    // Client reconnects over WebSocket and sends full lossless turn 2 (with
    // stale turn-state from A, which Tug strips before forwarding to B).
    let (mut ws2, _) = connect_base_ws(
        running.proxy(),
        "/backend-api/codex/responses",
        &[("session_id", "ws-switch-1")],
    )
    .await;
    let turn2_full = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "client_metadata": {
            "session_id": "ws-switch-1",
            "x-codex-turn-state": "stale-from-a"
        },
        "input": [
            { "role": "user", "content": "turn 1" },
            { "role": "assistant", "content": "turn 1 on a" },
            { "role": "user", "content": "turn 2" }
        ]
    });
    ws2.send(Message::Text(turn2_full.to_string().into()))
        .await
        .unwrap();
    let events2 = read_json_until(&mut ws2, &["response.completed"]).await;
    assert!(
        events2.iter().any(
            |e| e["type"] == "response.output_text.delta" && e["delta"] == "hello from codex-b"
        ),
        "expected full retry to serve on codex-b, got {events2:?}"
    );

    let _ = ws2.close(None).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), running.stop())
        .await
        .expect("timed out stopping tug")
        .unwrap();
}

/// Handshake failures (`429` failover to account B, and `401` token refresh on
/// a single account) recover transparently without failing the client's `101`.
#[tokio::test]
async fn codex_ws_handshake_failover_on_429_and_401_refresh() {
    // Part A: 429 on codex-a handshake fails over to codex-b.
    {
        let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
        let codex_a = CodexAccount::new("codex-a");
        let codex_b = CodexAccount::new("codex-b");
        let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
            .await
            .unwrap();
        fake_codex.script(
            "codex-a",
            CodexReply::RateLimited {
                headers: CodexHeaders {
                    primary_used_pct: Some(100.0),
                    primary_window_minutes: Some(300),
                    primary_reset_after_secs: Some(3600),
                    ..CodexHeaders::default()
                },
                retry_after: Some(60),
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let running = start_tug(
            dir.path(),
            &fake_anthropic,
            &fake_codex,
            vec![
                seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
                seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
            ],
        )
        .await;

        let (mut ws, resp) =
            connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
        assert_eq!(resp.status().as_u16(), 101);
        ws.send(Message::Text(
            json!({"type": "response.create", "model": "gpt-5.4"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let events = read_json_until(&mut ws, &["response.completed"]).await;
        assert!(
            events.iter().any(|e| e["delta"] == "hello from codex-b"),
            "expected codex-b after codex-a handshake 429, got {events:?}"
        );
        let _ = ws.close(None).await;
        running.stop().await.unwrap();
    }

    // Part B: 401 on sole account triggers OAuth refresh and retries handshake.
    {
        let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
        let codex_a = CodexAccount::new("codex-a");
        let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
        fake_codex.script("codex-a", CodexReply::Unauthorized);
        let dir = tempfile::tempdir().unwrap();
        let running = start_tug(
            dir.path(),
            &fake_anthropic,
            &fake_codex,
            vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
        )
        .await;

        let (mut ws, resp) =
            connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
        assert_eq!(resp.status().as_u16(), 101);
        let reqs = fake_codex.requests();
        assert!(
            reqs.iter().any(|r| r.path == "/oauth/token"),
            "expected OAuth refresh on 401 handshake: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|r| r
                .authorization
                .as_deref()
                .is_some_and(|a| a.contains("codex-renewed-access-codex-a"))),
            "expected renewed bearer on retry handshake: {reqs:?}"
        );
        let _ = ws.close(None).await;
        running.stop().await.unwrap();
    }
}

/// Full requests (`previous_response_id: None`) fail over transparently in-band
/// on pre-commit `429` errors over the same client WebSocket, stripping stale
/// `x-codex-turn-state` before forwarding to the new account.
#[tokio::test]
async fn codex_ws_transparent_full_request_failover_strips_turn_state() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let codex_b = CodexAccount::new("codex-b");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();

    // First turn on codex-a emits uncommitted `response.created` then a wrapped 429.
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({"type": "response.created", "response": {"id": "resp_a_aborted"}}).to_string(),
            json!({
                "type": "error",
                "status": 429,
                "headers": { "retry-after": "60" },
                "error": {
                    "type": "rate_limit_error",
                    "code": "rate_limit_exceeded",
                    "message": "rate limit reached"
                }
            })
            .to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    let (mut ws, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    let create = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "client_metadata": {
            "session_id": "ws-failover-1",
            "x-codex-turn-state": "stale-token-from-a"
        },
        "input": [{ "role": "user", "content": "solve this" }]
    });
    ws.send(Message::Text(create.to_string().into()))
        .await
        .unwrap();
    let events = read_json_until(&mut ws, &["response.completed"]).await;
    assert!(
        !events.iter().any(|e| e["type"] == "error"),
        "client must not see codex-a's 429 on transparent full-request failover: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| e["response"]["id"] == "resp_a_aborted"),
        "uncommitted response.created from codex-a must not leak: {events:?}"
    );
    assert!(
        events.iter().any(|e| e["delta"] == "hello from codex-b"),
        "expected seamless reply from codex-b, got {events:?}"
    );

    let frames = fake_codex.ws_frames();
    let b_frame = frames
        .iter()
        .find(|f| f.account == "codex-b")
        .expect("codex-b received retried frame");
    let b_json: Value = serde_json::from_str(&b_frame.text).unwrap();
    assert!(
        b_json["client_metadata"]
            .get("x-codex-turn-state")
            .is_none(),
        "stale x-codex-turn-state must be stripped on account switch: {b_json}"
    );
    assert_eq!(b_json["client_metadata"]["session_id"], "ws-failover-1");

    let _ = ws.close(None).await;
    running.stop().await.unwrap();
}

/// Mid-turn `response.interrupt` forwards immediately to upstream while
/// streaming, and browser-origin and drain guards apply cleanly to pooled
/// Codex WebSockets.
#[tokio::test]
async fn codex_ws_mid_turn_interrupt_and_guards() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::PauseUntilInterrupt {
            response_id: "resp_int_1".to_owned(),
            delta: "partial output".to_owned(),
        },
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
    )
    .await;

    // Cross-origin browser CSWSH guard rejects base-URL WS upgrade with 403.
    let tcp = TcpStream::connect(running.proxy()).await.unwrap();
    let evil_req = Request::builder()
        .uri(format!(
            "ws://{}/backend-api/codex/responses",
            running.proxy()
        ))
        .header("host", running.proxy().to_string())
        .header("origin", "https://evil.example")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key())
        .body(())
        .unwrap();
    let err = client_async(evil_req, tcp).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected HTTP 403 error, got {err:?}");
    };
    assert_eq!(resp.status().as_u16(), 403);

    // Mid-turn interrupt forwarding.
    let (mut ws, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let initial = read_json_until(&mut ws, &["response.output_text.delta"]).await;
    assert!(
        initial.iter().any(|e| e["delta"] == "partial output"),
        "expected partial delta before interrupt: {initial:?}"
    );
    ws.send(Message::Text(
        json!({
            "type": "response.interrupt",
            "response_id": "resp_int_1",
            "mode": "discard_partial_items"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let rest = read_json_until(&mut ws, &["response.incomplete"]).await;
    assert!(
        rest.iter()
            .any(|e| e["type"] == "response.interrupt.accepted"),
        "expected response.interrupt.accepted, got {rest:?}"
    );

    // Start drain mode: new handshakes return 503 AND new turns on the open WS
    // return a synthetic 503 error frame and close cleanly.
    let _ = running.core().start_drain();
    let tcp_drain = TcpStream::connect(running.proxy()).await.unwrap();
    let drain_req = Request::builder()
        .uri(format!(
            "ws://{}/backend-api/codex/responses",
            running.proxy()
        ))
        .header("host", running.proxy().to_string())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key())
        .body(())
        .unwrap();
    let drain_err = client_async(drain_req, tcp_drain).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(drain_resp) = drain_err else {
        panic!("expected HTTP 503 while draining, got {drain_err:?}");
    };
    assert_eq!(drain_resp.status().as_u16(), 503);

    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let drain_events = read_json_until(&mut ws, &["error"]).await;
    assert_eq!(drain_events[0]["status"], 503);
    assert_eq!(drain_events[0]["error"]["code"], "server_draining");

    running.stop().await.unwrap();
}

/// Reactive mid-conversation failure on an incremental turn (account A returns
/// wrapped 429 before commit) pauses account A and emits `previous_response_not_found`
/// (`retry-after: 0`) so the client reconnects onto account B, and a full turn
/// hitting `websocket_connection_limit_reached` redials transparently.
#[tokio::test]
async fn codex_ws_reactive_incremental_failover_and_connection_limit_redial() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let codex_b = CodexAccount::new("codex-b");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();

    // Turn 1 on A hits 60-minute connection limit -> Tug transparently redials
    // and succeeds on the very same client WebSocket!
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::FramesAndClose(vec![
            json!({
                "type": "error",
                "status": 400,
                "error": {
                    "type": "invalid_request_error",
                    "code": "websocket_connection_limit_reached",
                    "message": "WebSocket connection limit reached"
                }
            })
            .to_string(),
        ]),
    );
    // Turn 1 retry succeeds on A and produces `resp_a_live`.
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({"type": "response.created", "response": {"id": "resp_a_live"}}).to_string(),
            json!({"type": "response.output_text.delta", "delta": "recovered on a"}).to_string(),
            json!({
                "type": "response.completed",
                "response": { "id": "resp_a_live", "status": "completed", "usage": { "input_tokens": 10, "output_tokens": 5 } }
            })
            .to_string(),
        ]),
    );
    // Turn 2 (incremental referencing `resp_a_live`) hits a spent-window 429 on A.
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({
                "type": "error",
                "status": 429,
                "headers": {
                    "x-codex-primary-used-percent": "100",
                    "x-codex-primary-window-minutes": "300",
                    "retry-after": "60"
                },
                "error": { "type": "rate_limit_error", "code": "rate_limit_exceeded", "message": "throttled" }
            })
            .to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    let (mut ws1, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;

    // Turn 1: connection limit reached -> transparent redial, client never sees error!
    ws1.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let events1 = read_json_until(&mut ws1, &["response.completed"]).await;
    assert!(
        events1.iter().any(|e| e["delta"] == "recovered on a"),
        "expected transparent recovery after websocket_connection_limit_reached: {events1:?}"
    );
    assert!(
        !events1.iter().any(|e| e["type"] == "error"),
        "client should not see websocket_connection_limit_reached on full turn: {events1:?}"
    );

    // Turn 2: incremental turn on A hits 429 -> A paused, Tug emits
    // `previous_response_not_found` (`retry-after: 0`) so client resends full turn on B.
    ws1.send(Message::Text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "previous_response_id": "resp_a_live"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err_events = read_json_until(&mut ws1, &["error"]).await;
    assert_eq!(
        err_events[0]["error"]["code"],
        "previous_response_not_found"
    );
    assert_eq!(err_events[0]["headers"]["retry-after"], "0");

    let (mut ws2, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws2.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let events2 = read_json_until(&mut ws2, &["response.completed"]).await;
    assert!(
        events2.iter().any(|e| e["delta"] == "hello from codex-b"),
        "expected codex-b after reactive incremental failover, got {events2:?}"
    );

    let _ = ws2.close(None).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), running.stop())
        .await
        .expect("timed out stopping tug")
        .unwrap();
}

/// While a client sits idle between turns, Tug answers upstream WebSocket
/// `Ping` keepalives, applies and forwards unsolicited `codex.rate_limits`
/// frames, and cleans up an idle upstream `Close` so the next full turn
/// redials seamlessly.
#[tokio::test]
async fn codex_ws_idle_upstream_ping_unsolicited_rate_limits_and_idle_close() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
    let reset_at = (now_ms() / 1000) + 3600;
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::FramesThenIdlePush {
            frames: vec![
                json!({"type": "response.created", "response": {"id": "resp_idle_1"}}).to_string(),
                json!({"type": "response.output_text.delta", "delta": "turn 1"}).to_string(),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_idle_1", "status": "completed", "usage": { "input_tokens": 10, "output_tokens": 5 } }
                })
                .to_string(),
            ],
            ping_payload: b"keepalive-42".to_vec(),
            idle_frames: vec![
                json!({
                    "type": "codex.rate_limits",
                    "plan_type": "plus",
                    "rate_limits": {
                        "primary": { "used_percent": 77.0, "window_minutes": 300, "reset_at": reset_at }
                    }
                })
                .to_string(),
            ],
            close_after: true,
        },
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
    )
    .await;

    let (mut ws, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = read_json_until(&mut ws, &["response.completed"]).await;

    // While idle between turns, Tug must answer upstream's Ping and forward the
    // unsolicited `codex.rate_limits` frame immediately.
    let idle_events = read_json_until(&mut ws, &["codex.rate_limits"]).await;
    assert_eq!(idle_events.len(), 1);
    assert_eq!(fake_codex.ws_pongs(), 1, "idle upstream Ping must get Pong");

    let (accounts, _) = running.core().accounts();
    let used_5h = accounts[0]
        .account()
        .quota()
        .five_hour()
        .reading()
        .map(|r| r.value().value())
        .unwrap_or(0.0);
    assert!(
        (used_5h - 0.77).abs() < 0.01,
        "idle codex.rate_limits must update pool quota, got {used_5h}"
    );

    // Give idle Close a moment to settle, then send full Turn 2 -> seamless redial!
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let turn2 = read_json_until(&mut ws, &["response.completed"]).await;
    assert!(turn2.iter().any(|e| e["delta"] == "hello from codex-a"));
    assert_eq!(fake_codex.ws_connections(), 2);

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ws.close(None))
        .await
        .expect("ws.close timed out");
    tokio::time::timeout(std::time::Duration::from_secs(3), running.stop())
        .await
        .expect("running.stop timed out")
        .unwrap();
}

/// Dropping a client WebSocket while its turn is held waiting for a paused
/// account immediately cancels the flight and releases `in_flight` instead of
/// waiting out the hold window.
#[tokio::test]
async fn codex_ws_client_disconnect_while_held_releases_immediately() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();

    // First turn pauses sole account for 30s (per-minute 429).
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({
                "type": "error",
                "status": 429,
                "headers": { "retry-after": "30" },
                "error": { "type": "rate_limit_error", "code": "rate_limit_exceeded", "message": "rpm" }
            })
            .to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
    )
    .await;

    let (mut ws, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    // Turn 1 hits the 30s per-minute pause on codex-a and absorbs the wait
    // inline inside `flight.next().await` (ABSORB_MAX = 60s).
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        running.core().drain_state().status().in_flight,
        1,
        "Turn 1 should be actively held in flight"
    );

    // Abruptly drop the client socket without a close handshake!
    drop(ws);

    let cleared = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while running.core().drain_state().status().in_flight > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        cleared.is_ok(),
        "dropping a held WebSocket client must release in_flight immediately"
    );

    tokio::time::timeout(std::time::Duration::from_secs(3), running.stop())
        .await
        .expect("tug stop must not hang after held WS disconnect")
        .unwrap();
}

/// Non-WebSocket `Upgrade: h2c` returns 501, and invalid `Sec-WebSocket-Version`
/// or missing `Sec-WebSocket-Key` returns 400.
#[tokio::test]
async fn codex_ws_rejects_non_websocket_upgrade_and_bad_ws_version() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
    )
    .await;

    let raw_status = |req_text: String| {
        let proxy = running.proxy();
        async move {
            let mut tcp = TcpStream::connect(proxy).await.unwrap();
            tcp.write_all(req_text.as_bytes()).await.unwrap();
            let mut buf = vec![0_u8; 1024];
            let n = tcp.read(&mut buf).await.unwrap();
            let line = String::from_utf8_lossy(&buf[..n]);
            line.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap()
        }
    };

    let h2c = format!(
        "GET /backend-api/codex/responses HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: h2c\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        running.proxy()
    );
    assert_eq!(raw_status(h2c).await, 501);

    let bad_ver = format!(
        "GET /backend-api/codex/responses HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 8\r\n\r\n",
        running.proxy()
    );
    assert_eq!(raw_status(bad_ver).await, 400);

    let no_key = format!(
        "GET /backend-api/codex/responses HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\r\n",
        running.proxy()
    );
    assert_eq!(raw_status(no_key).await, 400);

    assert_eq!(fake_codex.ws_connections(), 0);
    running.stop().await.unwrap();
}

/// A planned `previous_response_not_found` handoff releases slots cleanly
/// without bumping `session.starved` or polluting `usage_ledger`.
#[tokio::test]
async fn codex_ws_planned_handoff_does_not_bump_starved() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let codex_b = CodexAccount::new("codex-b");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();
    let reset_at = (now_ms() / 1000) + 3600;
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({"type": "response.created", "response": {"id": "resp_h_1"}}).to_string(),
            json!({
                "type": "codex.rate_limits",
                "rate_limits": {
                    "primary": { "used_percent": 99.0, "window_minutes": 300, "reset_at": reset_at }
                }
            })
            .to_string(),
            json!({"type": "response.output_text.delta", "delta": "ok"}).to_string(),
            json!({
                "type": "response.completed",
                "response": { "id": "resp_h_1", "status": "completed", "usage": { "input_tokens": 10, "output_tokens": 5 } }
            })
            .to_string(),
        ]),
    );
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    let (mut ws, _) = connect_base_ws(
        running.proxy(),
        "/backend-api/codex/responses",
        &[("session_id", "ws-handoff-clean")],
    )
    .await;
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = read_json_until(&mut ws, &["response.completed"]).await;

    ws.send(Message::Text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "previous_response_id": "resp_h_1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let handoff = read_json_until(&mut ws, &["error"]).await;
    assert_eq!(handoff[0]["error"]["code"], "previous_response_not_found");
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    let (sessions, _) = running.core().sessions();
    let sess = sessions
        .iter()
        .find(|s| s.id().as_str() == "ws-handoff-clean")
        .unwrap();
    assert_eq!(
        sess.starved(),
        0,
        "planned WebSocket handoff must not increment starved"
    );
    assert_eq!(running.core().drain_state().status().in_flight, 0);

    running.stop().await.unwrap();
}

/// Abrupt mid-stream upstream drops after output deltas emit 502 and release
/// `in_flight`, oversized frames exceeding `proxy.max_body_bytes` close cleanly,
/// and multi-megabyte frames within the cap pass intact.
#[tokio::test]
async fn codex_ws_mid_stream_drop_and_frame_size_limits() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::MidStreamDrop(vec![
            json!({"type": "response.created", "response": {"id": "resp_drop_1"}}).to_string(),
            json!({"type": "response.output_text.delta", "delta": "halfway"}).to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug_with_proxy(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS)],
        "max_body_bytes = 262144\n",
    )
    .await;

    // 1. Mid-stream abrupt drop after delta -> emits 502 and closes cleanly.
    let (mut ws1, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws1.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let events = read_json_until(&mut ws1, &["error"]).await;
    assert!(events.iter().any(|e| e["delta"] == "halfway"));
    assert_eq!(events.last().unwrap()["status"], 502);

    // 2. Oversized frame (> 256 KiB cap) closes cleanly without leaking in_flight.
    let (mut ws2, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    let oversized = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "input": "x".repeat(300_000)
    })
    .to_string();
    let _ = ws2.send(Message::Text(oversized.into())).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ws2.next()).await;
    drop(ws2);

    // 3. Subsequent normal client succeeds cleanly and in_flight returns to 0.
    let (mut ws3, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws3.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ok_events = read_json_until(&mut ws3, &["response.completed"]).await;
    assert!(ok_events.iter().any(|e| e["delta"] == "hello from codex-a"));
    let _ = ws3.close(None).await;

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(running.core().drain_state().status().in_flight, 0);
    running.stop().await.unwrap();
}
/// Hostile/malformed frames do not crash a session, 1.5 MiB payloads pass
/// intact, and 8 concurrent multi-turn WebSocket sessions finish cleanly with
/// zero leaked slots.
#[tokio::test]
async fn codex_ws_hostile_frames_large_payload_and_concurrent_stress() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let codex_b = CodexAccount::new("codex-b");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    // Hostile/malformed frames + 1.5 MiB payload on one connection.
    let (mut ws, _) = connect_base_ws(running.proxy(), "/backend-api/codex/responses", &[]).await;
    ws.send(Message::Text("{not valid json".into()))
        .await
        .unwrap();
    ws.send(Message::Text(String::new().into())).await.unwrap();
    ws.send(Message::Binary(vec![0, 1, 2, 3].into()))
        .await
        .unwrap();
    let big = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "input": "a".repeat(1_500_000)
    })
    .to_string();
    ws.send(Message::Text(big.into())).await.unwrap();
    let big_events = read_json_until(&mut ws, &["response.completed"]).await;
    assert!(big_events.iter().any(|e| e["type"] == "response.completed"));
    let _ = ws.close(None).await;

    // 8 concurrent multi-turn sessions (3 turns each = 24 turns in parallel).
    let proxy = running.proxy();
    let mut joins = Vec::new();
    for idx in 0..8_u32 {
        joins.push(tokio::spawn(async move {
            let sid = format!("stress-sess-{idx}");
            let (mut ws, _) = connect_base_ws(
                proxy,
                "/backend-api/codex/responses",
                &[("session_id", &sid)],
            )
            .await;
            let mut prev: Option<String> = None;
            for turn in 0..3_u32 {
                let mut payload = json!({
                    "type": "response.create",
                    "model": "gpt-5.4",
                    "input": [{ "role": "user", "content": format!("s{idx}-t{turn}") }]
                });
                if let Some(id) = &prev {
                    payload["previous_response_id"] = Value::String(id.clone());
                }
                ws.send(Message::Text(payload.to_string().into()))
                    .await
                    .unwrap();
                let events = read_json_until(&mut ws, &["response.completed"]).await;
                assert!(events.iter().any(|e| e["type"] == "response.completed"));
                prev = events[0]["response"]["id"].as_str().map(str::to_owned);
            }
            let _ = ws.close(None).await;
        }));
    }
    for j in joins {
        j.await.unwrap();
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(running.core().drain_state().status().in_flight, 0);
    running.stop().await.unwrap();
}

/// A per-minute burst 429 (`retry-after: 30`, no spent quota window) on an
/// incremental turn records a short-lived handoff hint so WS #2's handshake
/// and full Turn 2 retry immediately land on account B without waiting out
/// account A's 30s pause, and `101` handshakes do not inflate usage counts.
#[tokio::test]
async fn codex_ws_per_minute_rpm_incremental_handoff_skips_pause_and_excludes_101_usage() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_a = CodexAccount::new("codex-a");
    let codex_b = CodexAccount::new("codex-b");
    let fake_codex = FakeCodex::start(vec![codex_a.clone(), codex_b.clone()])
        .await
        .unwrap();

    // Turn 1 succeeds on A, then Turn 2 (incremental) hits a 30s per-minute
    // 429 (NO x-codex-* quota headers, so A stays current but paused for 30s).
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({"type": "response.created", "response": {"id": "resp_rpm_1"}}).to_string(),
            json!({"type": "response.output_text.delta", "delta": "turn 1 on a"}).to_string(),
            json!({
                "type": "response.completed",
                "response": { "id": "resp_rpm_1", "status": "completed", "usage": { "input_tokens": 10, "output_tokens": 5 } }
            })
            .to_string(),
        ]),
    );
    fake_codex.script_ws(
        "codex-a",
        CodexWsTurn::Frames(vec![
            json!({
                "type": "error",
                "status": 429,
                "headers": { "retry-after": "30" },
                "error": { "type": "rate_limit_error", "code": "rate_limit_exceeded", "message": "rpm spike" }
            })
            .to_string(),
        ]),
    );

    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_a, now_ms() + 24 * HOUR_MS),
            seed_codex(2, &codex_b, now_ms() + 24 * HOUR_MS),
        ],
    )
    .await;

    let (mut ws1, _) = connect_base_ws(
        running.proxy(),
        "/backend-api/codex/responses",
        &[("session_id", "ws-rpm-handoff")],
    )
    .await;

    ws1.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = read_json_until(&mut ws1, &["response.completed"]).await;

    // Turn 2 incremental hits the 30s per-minute 429 -> Tug detours to B and
    // emits `previous_response_not_found` (`retry-after: 0`) with handoff hint.
    ws1.send(Message::Text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "previous_response_id": "resp_rpm_1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err = read_json_until(&mut ws1, &["error"]).await;
    assert_eq!(err[0]["error"]["code"], "previous_response_not_found");

    // Reconnecting WS #2 AND running full Turn 2 must finish immediately on
    // codex-b (well under 3s, NOT stalled 30s on codex-a's per-minute pause!).
    let started = std::time::Instant::now();
    let (mut ws2, _) = connect_base_ws(
        running.proxy(),
        "/backend-api/codex/responses",
        &[("session_id", "ws-rpm-handoff")],
    )
    .await;
    ws2.send(Message::Text(
        json!({"type": "response.create", "model": "gpt-5.4"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let events2 = read_json_until(&mut ws2, &["response.completed"]).await;
    assert!(
        events2.iter().any(|e| e["delta"] == "hello from codex-b"),
        "expected WS #2 handoff turn on codex-b, got {events2:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "handoff must not wait out codex-a's 30s pause"
    );
    let _ = ws2.close(None).await;
    // Wait for the batched SQLite writer to flush, then verify `/v1/usage`
    // counts ONLY the 2 real turns (zero `101` handshakes and zero phantom
    // `400` handoffs).
    let mut total_reqs = 0;
    for _ in 0..40 {
        total_reqs = control_usage_requests(running.socket()).await;
        if total_reqs >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        total_reqs, 2,
        "expected exactly 2 real turns in usage_ledger (no 101 or handoff rows), got {total_reqs}"
    );
    running.stop().await.unwrap();
}

async fn control_usage_requests(socket: &Path) -> u64 {
    use http_body_util::{BodyExt, Empty};
    use hyper::body::Bytes;
    use hyper_util::rt::TokioIo;

    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .uri("/v1/usage")
        .header("host", "localhost")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["totals"]["requests"].as_u64().unwrap()
}
