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

use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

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

struct State {
    accounts: Vec<CodexAccount>,
    default_headers: HashMap<String, CodexHeaders>,
    usage_bodies: HashMap<String, Value>,
    scripts: HashMap<String, VecDeque<CodexReply>>,
    recorded: Vec<CodexRecorded>,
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
            recorded: Vec::new(),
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
}

impl Drop for FakeCodex {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle(
    req: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<String>, Infallible> {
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
    let body_bytes = crate::read_body(req.into_body()).await;
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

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
