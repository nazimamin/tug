//! Loopback Codex test server ([`FakeCodex`]) and synthetic JWT helper.
//!
//! Stands in locally for `chatgpt.com` (`/backend-api/codex/*` plus non-Codex
//! passthrough paths) and `auth.openai.com` (`/oauth/token`) so no test ever
//! reaches OpenAI or ChatGPT servers.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::Error;

use futures_util::{SinkExt, StreamExt};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONNECTION, CONTENT_TYPE, HeaderName, HeaderValue, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role as WsRole;

/// Builds an unsigned three-part JWT carrying OpenAI's `id_token` claim shape.
#[must_use]
pub fn codex_id_token(
    email: Option<&str>,
    account_id: Option<&str>,
    user_id: Option<&str>,
    plan_type: Option<&str>,
) -> String {
    let header = base64url(br#"{"alg":"none","typ":"JWT"}"#);
    let mut claims = Map::new();
    if let Some(email) = email {
        claims.insert("email".to_owned(), json!(email));
    }
    let mut auth = Map::new();
    if let Some(account_id) = account_id {
        auth.insert("chatgpt_account_id".to_owned(), json!(account_id));
    }
    if let Some(user_id) = user_id {
        auth.insert("chatgpt_user_id".to_owned(), json!(user_id));
    }
    if let Some(plan_type) = plan_type {
        auth.insert("chatgpt_plan_type".to_owned(), json!(plan_type));
    }
    if !auth.is_empty() {
        claims.insert(
            "https://api.openai.com/auth".to_owned(),
            Value::Object(auth),
        );
    }
    let payload = serde_json::to_vec(&Value::Object(claims)).unwrap_or_default();
    format!("{header}.{}.sig", base64url(&payload))
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, usize::from);
        let b2 = chunk.get(2).copied().map_or(0, usize::from);
        out.push(char::from(TABLE[b0 >> 2]));
        out.push(char::from(TABLE[((b0 & 3) << 4) | (b1 >> 4)]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)]));
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[b2 & 0x3f]));
        }
    }
    out
}

/// One Codex account hosted by [`FakeCodex`].
#[derive(Debug, Clone)]
pub struct CodexAccount {
    /// Logical account name used in test assertions.
    pub id: String,
    /// Access token recognized by `FakeCodex`.
    pub access_token: String,
    /// Refresh token accepted at `/oauth/token`.
    pub refresh_token: String,
    /// `ChatGPT-Account-Id` expected for this account.
    pub chatgpt_account_id: String,
    /// `chatgpt_user_id` embedded in minted `id_token`s.
    pub chatgpt_user_id: String,
    /// Email embedded in minted `id_token`s.
    pub email: String,
    /// Plan type (`"plus"`, `"pro"`, etc.).
    pub plan_type: String,
}

impl CodexAccount {
    /// Constructs a synthetic Codex account with deterministic made-up tokens.
    #[must_use]
    pub fn new(id: &str) -> CodexAccount {
        CodexAccount {
            id: id.to_owned(),
            access_token: format!("codex-access-{id}"),
            refresh_token: format!("codex-refresh-{id}"),
            chatgpt_account_id: format!("acct-codex-{id}"),
            chatgpt_user_id: format!("user-codex-{id}"),
            email: format!("{id}@codex.test"),
            plan_type: "plus".to_owned(),
        }
    }

    /// Sets this account's `plan_type`.
    #[must_use]
    pub fn with_plan(mut self, plan: &str) -> CodexAccount {
        self.plan_type = plan.to_owned();
        self
    }

    /// Mints a matching unsigned JWT `id_token` for this account.
    #[must_use]
    pub fn id_token(&self) -> String {
        codex_id_token(
            Some(&self.email),
            Some(&self.chatgpt_account_id),
            Some(&self.chatgpt_user_id),
            Some(&self.plan_type),
        )
    }
}

/// `x-codex-*` quota headers emitted on Codex replies.
#[derive(Debug, Clone, Default)]
pub struct CodexHeaders {
    /// `x-codex-primary-used-percent` (0..=100).
    pub primary_used_pct: Option<f64>,
    /// `x-codex-primary-window-minutes` (default 300 = 5h).
    pub primary_window_minutes: Option<u32>,
    /// `x-codex-primary-reset-after-seconds`.
    pub primary_reset_after_secs: Option<u64>,
    /// `x-codex-secondary-used-percent` (0..=100).
    pub secondary_used_pct: Option<f64>,
    /// `x-codex-secondary-window-minutes` (default 10080 = 7d).
    pub secondary_window_minutes: Option<u32>,
    /// `x-codex-secondary-reset-after-seconds`.
    pub secondary_reset_after_secs: Option<u64>,
    /// Extra named-family headers `(slug, used_pct, window_minutes, reset_after_secs)`.
    pub extra: Vec<(String, f64, u32, u64)>,
}

/// One scripted upstream reply for [`FakeCodex`].
#[derive(Debug, Clone)]
pub enum CodexReply {
    /// `200 OK` JSON Responses payload.
    OkJson {
        /// Input tokens reported.
        input_tokens: u64,
        /// Output tokens reported.
        output_tokens: u64,
        /// Cached input tokens reported.
        cached_tokens: u64,
        /// Quota headers attached to the reply.
        headers: CodexHeaders,
    },
    /// `200 OK` SSE Responses stream (`headerless = true` omits `Content-Type`).
    OkSse {
        /// Omit `Content-Type: text/event-stream` to test headerless SSE detection.
        headerless: bool,
        /// Input tokens reported in `response.completed`.
        input_tokens: u64,
        /// Output tokens reported in `response.completed`.
        output_tokens: u64,
        /// Cached input tokens reported in `response.completed`.
        cached_tokens: u64,
        /// Quota headers attached to the reply.
        headers: CodexHeaders,
    },
    /// `429 Too Many Requests` with `x-codex-*` headers and optional `Retry-After`.
    RateLimited {
        /// Quota headers attached to the 429.
        headers: CodexHeaders,
        /// Optional `Retry-After` seconds.
        retry_after: Option<u64>,
    },
    /// `400 Bad Request` model-unsupported payload for `model`.
    ModelUnsupported {
        /// Model ID named in the ChatGPT refusal text.
        model: String,
    },
    /// `401 Unauthorized`.
    Unauthorized,
}

/// One request recorded by [`FakeCodex`].
#[derive(Debug, Clone)]
pub struct CodexRecorded {
    /// HTTP method (`GET`, `POST`, ...).
    pub method: String,
    /// Request path and query.
    pub path: String,
    /// Matched account ID (by bearer token), or `None` for client-credential passthrough.
    pub account: Option<String>,
    /// Raw `Authorization` header sent to `FakeCodex`.
    pub authorization: Option<String>,
    /// Raw `ChatGPT-Account-Id` header sent to `FakeCodex`.
    pub chatgpt_account_id: Option<String>,
    /// Request body bytes as UTF-8 (lossy).
    pub body: String,
}

/// One scripted WebSocket turn for [`FakeCodex`].
#[derive(Debug, Clone)]
pub enum CodexWsTurn {
    /// Sends the given JSON text frames in order and leaves the socket open.
    Frames(Vec<String>),
    /// Sends the given JSON text frames in order and then closes the socket.
    FramesAndClose(Vec<String>),
    /// Sends `frames`, then drops the socket immediately without a WebSocket
    /// close handshake (simulating an abrupt mid-stream TCP drop).
    MidStreamDrop(Vec<String>),
    /// Sends `frames` to finish the turn, then while the socket sits idle sends
    /// a `Ping` (recording the matching `Pong`), pushes unsolicited `idle_frames`,
    /// and optionally closes the socket.
    FramesThenIdlePush {
        /// Frames emitted during the turn itself.
        frames: Vec<String>,
        /// Ping payload sent while idle after the turn completes.
        ping_payload: Vec<u8>,
        /// Unsolicited JSON frames pushed after the `Pong` arrives.
        idle_frames: Vec<String>,
        /// Whether to close the upstream socket after pushing `idle_frames`.
        close_after: bool,
    },
    /// Sends `response.created` and an initial delta, waits for a client
    /// `response.interrupt` frame, then answers `response.interrupt.accepted`
    /// and `response.incomplete`.
    PauseUntilInterrupt {
        /// Response ID reported in `response.created` and `response.incomplete`.
        response_id: String,
        /// Initial output text delta emitted before pausing for interrupt.
        delta: String,
    },
    /// Closes the upstream socket immediately without emitting any frame.
    CloseImmediately,
}

/// One client-to-server WebSocket text frame recorded by [`FakeCodex`].
#[derive(Debug, Clone)]
pub struct CodexWsRecorded {
    /// Logical account ID that owned the upstream WebSocket connection.
    pub account: String,
    /// Monotonic upstream WebSocket connection ID (`1`, `2`, ...).
    pub connection_id: u32,
    /// Raw UTF-8 text frame received from the proxy.
    pub text: String,
}

struct State {
    accounts: Vec<CodexAccount>,
    default_headers: HashMap<String, CodexHeaders>,
    usage_bodies: HashMap<String, Value>,
    scripts: HashMap<String, VecDeque<CodexReply>>,
    ws_scripts: HashMap<String, VecDeque<CodexWsTurn>>,
    recorded: Vec<CodexRecorded>,
    ws_frames: Vec<CodexWsRecorded>,
    ws_connections: u32,
    ws_pongs: u32,
    ws_seq: u32,
    granted: u32,
}

/// Local loopback fake for `chatgpt.com` and `auth.openai.com`.
pub struct FakeCodex {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    server: JoinHandle<()>,
}

impl fmt::Debug for FakeCodex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeCodex")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeCodex {
    /// Starts `FakeCodex` on `127.0.0.1:0`.
    ///
    /// # Errors
    ///
    /// [`Error::Listen`] when loopback cannot bind.
    pub async fn start(accounts: Vec<CodexAccount>) -> Result<FakeCodex, Error> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(Error::Listen)?;
        let addr = listener.local_addr().map_err(Error::Listen)?;
        let state = Arc::new(Mutex::new(State {
            accounts,
            default_headers: HashMap::new(),
            usage_bodies: HashMap::new(),
            scripts: HashMap::new(),
            ws_scripts: HashMap::new(),
            recorded: Vec::new(),
            ws_frames: Vec::new(),
            ws_connections: 0,
            ws_pongs: 0,
            ws_seq: 0,
            granted: 0,
        }));
        let shared = Arc::clone(&state);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let svc = service_fn(move |req| handle(req, Arc::clone(&shared)));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });
        Ok(FakeCodex {
            addr,
            state,
            server,
        })
    }

    /// Returns the loopback base URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns the OAuth token endpoint URL (`http://127.0.0.1:<port>/oauth/token`).
    #[must_use]
    pub fn token_endpoint(&self) -> String {
        format!("http://{}/oauth/token", self.addr)
    }

    /// Sets default `x-codex-*` headers emitted on `account`'s 200 replies.
    pub fn set_headers(&self, account: &str, headers: CodexHeaders) {
        lock(&self.state)
            .default_headers
            .insert(account.to_owned(), headers);
    }

    /// Sets the JSON body returned by `GET /backend-api/wham/usage` for `account`.
    pub fn set_usage(&self, account: &str, usage: Value) {
        lock(&self.state)
            .usage_bodies
            .insert(account.to_owned(), usage);
    }

    /// Queues a scripted reply for `account`'s next Codex request.
    pub fn script(&self, account: &str, reply: CodexReply) {
        lock(&self.state)
            .scripts
            .entry(account.to_owned())
            .or_default()
            .push_back(reply);
    }

    /// Queues a scripted WebSocket turn for `account`'s next `response.create`.
    pub fn script_ws(&self, account: &str, turn: CodexWsTurn) {
        lock(&self.state)
            .ws_scripts
            .entry(account.to_owned())
            .or_default()
            .push_back(turn);
    }

    /// Returns a snapshot of every recorded request so far.
    #[must_use]
    pub fn requests(&self) -> Vec<CodexRecorded> {
        lock(&self.state).recorded.clone()
    }

    /// Drains and returns recorded requests.
    #[must_use]
    pub fn take_requests(&self) -> Vec<CodexRecorded> {
        std::mem::take(&mut lock(&self.state).recorded)
    }

    /// Returns a snapshot of every WebSocket text frame received so far.
    #[must_use]
    pub fn ws_frames(&self) -> Vec<CodexWsRecorded> {
        lock(&self.state).ws_frames.clone()
    }

    /// Drains and returns recorded WebSocket text frames.
    #[must_use]
    pub fn take_ws_frames(&self) -> Vec<CodexWsRecorded> {
        std::mem::take(&mut lock(&self.state).ws_frames)
    }

    /// Number of upstream WebSocket upgrades accepted so far.
    #[must_use]
    pub fn ws_connections(&self) -> u32 {
        lock(&self.state).ws_connections
    }

    /// Number of `Pong` replies received for server-initiated idle `Ping`s.
    #[must_use]
    pub fn ws_pongs(&self) -> u32 {
        lock(&self.state).ws_pongs
    }
}

impl Drop for FakeCodex {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle(
    mut req: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<String>, Infallible> {
    let is_upgrade = req.headers().contains_key(UPGRADE);
    let sec_ws_key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let on_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut req));
    let method = req.method().clone();
    let path = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    let auth = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let account_header = req
        .headers()
        .get("chatgpt-account-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = if is_upgrade {
        String::new()
    } else {
        let body_bytes = crate::read_body(req.into_body()).await;
        String::from_utf8_lossy(&body_bytes).into_owned()
    };

    if method == Method::POST && path.starts_with("/oauth/token") {
        return Ok(handle_oauth(&state, &path, auth, account_header, body));
    }

    let mut guard = lock(&state);
    let bearer = auth.as_deref().and_then(|h| {
        h.strip_prefix("Bearer ")
            .or_else(|| h.strip_prefix("bearer "))
    });
    let matched = bearer.and_then(|tok| {
        guard
            .accounts
            .iter()
            .find(|a| a.access_token == tok)
            .map(|a| a.id.clone())
    });
    guard.recorded.push(CodexRecorded {
        method: method.as_str().to_owned(),
        path: path.clone(),
        account: matched.clone(),
        authorization: auth,
        chatgpt_account_id: account_header,
        body: body.clone(),
    });

    if let Some(resp) = handle_wham_usage(&guard, &method, &path, matched.as_deref()) {
        return Ok(resp);
    }

    if !path.starts_with("/backend-api/codex") {
        let mut resp = Response::new(json!({"passthrough": true, "path": path}).to_string());
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return Ok(resp);
    }

    let Some(account_id) = matched else {
        let mut resp = Response::new(r#"{"detail":"invalid token"}"#.to_owned());
        *resp.status_mut() = StatusCode::UNAUTHORIZED;
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return Ok(resp);
    };

    let scripted = guard
        .scripts
        .get_mut(&account_id)
        .and_then(VecDeque::pop_front);
    let defaults = guard
        .default_headers
        .get(&account_id)
        .cloned()
        .unwrap_or_default();

    if let Some(upgrade) = on_upgrade {
        if let Some(reply) = scripted {
            drop(guard);
            return Ok(build_codex_reply(reply));
        }
        guard.ws_connections = guard.ws_connections.saturating_add(1);
        let conn_id = guard.ws_connections;
        drop(guard);
        return Ok(handle_ws_upgrade(
            &state,
            account_id,
            conn_id,
            sec_ws_key.as_deref(),
            &defaults,
            upgrade,
        ));
    }
    drop(guard);

    let wants_stream = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("stream").and_then(Value::as_bool))
        .unwrap_or(false);
    let default_reply = if wants_stream {
        CodexReply::OkSse {
            headerless: false,
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 0,
            headers: defaults,
        }
    } else {
        CodexReply::OkJson {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 0,
            headers: defaults,
        }
    };
    let reply = scripted.unwrap_or(default_reply);
    Ok(build_codex_reply(reply))
}

fn handle_ws_upgrade(
    state: &Arc<Mutex<State>>,
    account_id: String,
    conn_id: u32,
    sec_ws_key: Option<&str>,
    defaults: &CodexHeaders,
    on_upgrade: hyper::upgrade::OnUpgrade,
) -> Response<String> {
    let Some(key) = sec_ws_key else {
        return json_response(
            StatusCode::BAD_REQUEST,
            r#"{"detail":"missing ws key"}"#.to_owned(),
        );
    };
    let accept = derive_accept_key(key.as_bytes());
    let shared = Arc::clone(state);
    tokio::spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        let ws =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), WsRole::Server, None).await;
        serve_fake_ws(shared, account_id, conn_id, ws).await;
    });
    let mut resp = Response::new(String::new());
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    resp.headers_mut()
        .insert(UPGRADE, HeaderValue::from_static("websocket"));
    resp.headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("upgrade"));
    if let Ok(val) = HeaderValue::from_str(&accept) {
        resp.headers_mut().insert("sec-websocket-accept", val);
    }
    resp.headers_mut()
        .insert("x-reasoning-included", HeaderValue::from_static("true"));
    resp.headers_mut().insert(
        "x-codex-websocket-max-message-bytes",
        HeaderValue::from_static("16777216"),
    );
    apply_codex_headers(&mut resp, defaults);
    resp
}

async fn serve_fake_ws(
    state: Arc<Mutex<State>>,
    account_id: String,
    conn_id: u32,
    mut ws: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
) {
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Text(text) => {
                if !handle_fake_ws_text(&state, &account_id, conn_id, &mut ws, text.as_str()).await
                {
                    break;
                }
            }
            Message::Ping(p) => {
                if ws.send(Message::Pong(p)).await.is_err() {
                    break;
                }
            }
            Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            Message::Close(_) => break,
        }
    }
}

async fn handle_fake_ws_text(
    state: &Arc<Mutex<State>>,
    account_id: &str,
    conn_id: u32,
    ws: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    text: &str,
) -> bool {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let kind = parsed
        .as_ref()
        .and_then(|v| v.get("type").and_then(Value::as_str))
        .unwrap_or("");
    let (scripted, seq) = {
        let mut guard = lock(state);
        guard.ws_frames.push(CodexWsRecorded {
            account: account_id.to_owned(),
            connection_id: conn_id,
            text: text.to_owned(),
        });
        let scripted = if kind == "response.create" {
            guard
                .ws_scripts
                .get_mut(account_id)
                .and_then(VecDeque::pop_front)
        } else {
            None
        };
        guard.ws_seq = guard.ws_seq.saturating_add(1);
        (scripted, guard.ws_seq)
    };
    if kind == "response.interrupt" {
        let resp_id = parsed
            .as_ref()
            .and_then(|v| v.get("response_id").and_then(Value::as_str))
            .unwrap_or("resp_unknown");
        let ack = json!({
            "type": "response.interrupt.accepted",
            "response_id": resp_id,
        })
        .to_string();
        return ws.send(Message::Text(ack.into())).await.is_ok();
    }
    if kind != "response.create" {
        return true;
    }
    let is_warmup = parsed
        .as_ref()
        .and_then(|v| v.get("generate").and_then(Value::as_bool))
        == Some(false);
    dispatch_fake_ws_turn(state, account_id, conn_id, ws, scripted, seq, is_warmup).await
}

async fn dispatch_fake_ws_turn(
    state: &Arc<Mutex<State>>,
    account_id: &str,
    conn_id: u32,
    ws: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    scripted: Option<CodexWsTurn>,
    seq: u32,
    is_warmup: bool,
) -> bool {
    match scripted {
        Some(CodexWsTurn::Frames(frames)) => send_fake_frames(ws, frames).await,
        Some(CodexWsTurn::FramesAndClose(frames)) => {
            let _ = send_fake_frames(ws, frames).await;
            let _ = ws.send(Message::Close(None)).await;
            false
        }
        Some(CodexWsTurn::MidStreamDrop(frames)) => {
            let _ = send_fake_frames(ws, frames).await;
            false
        }
        Some(CodexWsTurn::FramesThenIdlePush {
            frames,
            ping_payload,
            idle_frames,
            close_after,
        }) => {
            serve_idle_push_turn(state, ws, frames, &ping_payload, idle_frames, close_after).await
        }
        Some(CodexWsTurn::PauseUntilInterrupt { response_id, delta }) => {
            serve_paused_turn(state, account_id, conn_id, ws, &response_id, &delta).await
        }
        Some(CodexWsTurn::CloseImmediately) => false,
        None => send_fake_frames(ws, default_ws_frames(account_id, seq, is_warmup)).await,
    }
}

async fn send_fake_frames(
    ws: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    frames: Vec<String>,
) -> bool {
    for frame in frames {
        if ws.send(Message::Text(frame.into())).await.is_err() {
            return false;
        }
    }
    true
}

async fn serve_idle_push_turn(
    state: &Arc<Mutex<State>>,
    ws: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    frames: Vec<String>,
    ping_payload: &[u8],
    idle_frames: Vec<String>,
    close_after: bool,
) -> bool {
    if !send_fake_frames(ws, frames).await
        || ws
            .send(Message::Ping(ping_payload.to_vec().into()))
            .await
            .is_err()
    {
        return false;
    }
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Pong(got) => {
                if got.as_ref() == ping_payload {
                    let mut guard = lock(state);
                    guard.ws_pongs = guard.ws_pongs.saturating_add(1);
                }
                break;
            }
            Message::Close(_) => return false,
            Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Frame(_) => {}
        }
    }
    if !send_fake_frames(ws, idle_frames).await {
        return false;
    }
    if close_after {
        let _ = ws.send(Message::Close(None)).await;
        return false;
    }
    true
}

fn default_ws_frames(account_id: &str, seq: u32, is_warmup: bool) -> Vec<String> {
    let resp_id = format!("resp_{account_id}_{seq}");
    let mut frames = vec![
        json!({"type": "response.created", "response": {"id": resp_id}}).to_string(),
        json!({
            "type": "codex.response.metadata",
            "headers": {
                "x-codex-turn-state": format!("ts-{account_id}-{seq}"),
            }
        })
        .to_string(),
    ];
    if !is_warmup {
        frames.push(
            json!({
                "type": "response.output_text.delta",
                "delta": format!("hello from {account_id}")
            })
            .to_string(),
        );
    }
    frames.push(
        json!({
            "type": "response.completed",
            "response": {
                "id": resp_id,
                "status": "completed",
                "usage": {
                    "input_tokens": if is_warmup { 0 } else { 100 },
                    "output_tokens": if is_warmup { 0 } else { 20 },
                    "input_tokens_details": { "cached_tokens": if is_warmup { 0 } else { 40 } }
                }
            }
        })
        .to_string(),
    );
    frames
}

async fn serve_paused_turn(
    state: &Arc<Mutex<State>>,
    account_id: &str,
    conn_id: u32,
    ws: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    response_id: &str,
    delta: &str,
) -> bool {
    let start = vec![
        json!({"type": "response.created", "response": {"id": response_id}}).to_string(),
        json!({"type": "response.output_text.delta", "delta": delta}).to_string(),
    ];
    if !send_fake_frames(ws, start).await {
        return false;
    }
    while let Some(Ok(msg)) = ws.next().await {
        if let Message::Text(text) = msg {
            lock(state).ws_frames.push(CodexWsRecorded {
                account: account_id.to_owned(),
                connection_id: conn_id,
                text: text.as_str().to_owned(),
            });
            let end = vec![
                json!({"type": "response.interrupt.accepted", "response_id": response_id})
                    .to_string(),
                json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": response_id,
                        "status": "incomplete",
                        "usage": { "input_tokens": 50, "output_tokens": 5 }
                    }
                })
                .to_string(),
            ];
            return send_fake_frames(ws, end).await;
        }
        if matches!(msg, Message::Close(_)) {
            return false;
        }
    }
    false
}

fn json_response(status: StatusCode, body: String) -> Response<String> {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

fn handle_wham_usage(
    guard: &State,
    method: &Method,
    path: &str,
    matched: Option<&str>,
) -> Option<Response<String>> {
    if *method != Method::GET || !path.starts_with("/backend-api/wham/usage") {
        return None;
    }
    let Some(account_id) = matched else {
        return Some(json_response(
            StatusCode::UNAUTHORIZED,
            r#"{"detail":"invalid token"}"#.to_owned(),
        ));
    };
    let payload = guard
        .usage_bodies
        .get(account_id)
        .cloned()
        .unwrap_or_else(|| json!({}));
    Some(json_response(StatusCode::OK, payload.to_string()))
}

fn handle_oauth(
    state: &Mutex<State>,
    path: &str,
    auth: Option<String>,
    account_header: Option<String>,
    body: String,
) -> Response<String> {
    let mut guard = lock(state);
    let refresh_token = body
        .split('&')
        .find_map(|pair| pair.strip_prefix("refresh_token="))
        .map(str::to_owned)
        .or_else(|| {
            serde_json::from_str::<Value>(&body).ok().and_then(|v| {
                v.get("refresh_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });
    let idx = refresh_token
        .as_deref()
        .and_then(|rt| guard.accounts.iter().position(|a| a.refresh_token == rt));
    let account_name = idx.map(|i| guard.accounts[i].id.clone());
    guard.recorded.push(CodexRecorded {
        method: "POST".to_owned(),
        path: path.to_owned(),
        account: account_name,
        authorization: auth,
        chatgpt_account_id: account_header,
        body,
    });
    let Some(i) = idx else {
        return json_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#.to_owned(),
        );
    };
    guard.granted += 1;
    let n = guard.granted;
    let id_str = guard.accounts[i].id.clone();
    let new_access = format!("codex-renewed-access-{id_str}-{n}");
    let new_refresh = format!("codex-renewed-refresh-{id_str}-{n}");
    guard.accounts[i].access_token.clone_from(&new_access);
    guard.accounts[i].refresh_token.clone_from(&new_refresh);
    let id_token = guard.accounts[i].id_token();
    let answer = json!({
        "access_token": new_access,
        "refresh_token": new_refresh,
        "expires_in": 3600,
        "token_type": "Bearer",
        "id_token": id_token,
    });
    json_response(StatusCode::OK, answer.to_string())
}

fn build_codex_reply(reply: CodexReply) -> Response<String> {
    match reply {
        CodexReply::OkJson {
            input_tokens,
            output_tokens,
            cached_tokens,
            headers,
        } => {
            let body = json!({
                "id": "resp_1",
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "input_tokens_details": { "cached_tokens": cached_tokens }
                }
            })
            .to_string();
            let mut resp = Response::new(body);
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            apply_codex_headers(&mut resp, &headers);
            resp
        }
        CodexReply::OkSse {
            headerless,
            input_tokens,
            output_tokens,
            cached_tokens,
            headers,
        } => {
            let payload = json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_sse_1",
                    "status": "completed",
                    "usage": {
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "input_tokens_details": { "cached_tokens": cached_tokens }
                    }
                }
            });
            let sse = format!("event: response.completed\ndata: {payload}\n\n");
            let mut resp = Response::new(sse);
            if !headerless {
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
            }
            apply_codex_headers(&mut resp, &headers);
            resp
        }
        CodexReply::RateLimited {
            headers,
            retry_after,
        } => {
            let mut resp = Response::new(r#"{"detail":"Rate limit reached"}"#.to_owned());
            *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            if let Some(secs) = retry_after
                && let Ok(val) = HeaderValue::from_str(&secs.to_string())
            {
                resp.headers_mut().insert("retry-after", val);
            }
            apply_codex_headers(&mut resp, &headers);
            resp
        }
        CodexReply::ModelUnsupported { model } => {
            let body = json!({
                "detail": format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")
            })
            .to_string();
            let mut resp = Response::new(body);
            *resp.status_mut() = StatusCode::BAD_REQUEST;
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            resp
        }
        CodexReply::Unauthorized => {
            let mut resp = Response::new(r#"{"detail":"Unauthorized"}"#.to_owned());
            *resp.status_mut() = StatusCode::UNAUTHORIZED;
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            resp
        }
    }
}

fn apply_codex_headers(resp: &mut Response<String>, h: &CodexHeaders) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let put = |resp: &mut Response<String>, name: &str, value: String| {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            resp.headers_mut().insert(k, v);
        }
    };
    if let Some(pct) = h.primary_used_pct {
        put(resp, "x-codex-primary-used-percent", format!("{pct}"));
        put(
            resp,
            "x-codex-primary-window-minutes",
            h.primary_window_minutes.unwrap_or(300).to_string(),
        );
    }
    if let Some(secs) = h.primary_reset_after_secs {
        put(
            resp,
            "x-codex-primary-reset-at",
            (now_secs + secs).to_string(),
        );
    }
    if let Some(pct) = h.secondary_used_pct {
        put(resp, "x-codex-secondary-used-percent", format!("{pct}"));
        put(
            resp,
            "x-codex-secondary-window-minutes",
            h.secondary_window_minutes.unwrap_or(10_080).to_string(),
        );
    }
    if let Some(secs) = h.secondary_reset_after_secs {
        put(
            resp,
            "x-codex-secondary-reset-at",
            (now_secs + secs).to_string(),
        );
    }
    for (slug, pct, mins, reset_secs) in &h.extra {
        put(resp, &format!("x-codex-{slug}-limit-name"), slug.clone());
        put(
            resp,
            &format!("x-codex-{slug}-primary-used-percent"),
            format!("{pct}"),
        );
        put(
            resp,
            &format!("x-codex-{slug}-primary-window-minutes"),
            mins.to_string(),
        );
        put(
            resp,
            &format!("x-codex-{slug}-primary-reset-at"),
            (now_secs + reset_secs).to_string(),
        );
    }
}
