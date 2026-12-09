//! Loopback fake `callback.net` server ([`FakeCallback`]) for token-sync tests.
//!
//! Implements the REST and poll-token OAuth2 endpoints used by Tug:
//! - `POST /_special/rest/OAuth2/App/<client_id>:token_create`
//! - `POST /_special/rest/OAuth2/App/<client_id>:token_poll`
//! - `POST /_special/rest/OAuth2:token` (`authorization_code` and `refresh_token`)
//! - `GET  /_special/rest/OAuth2:me`
//! - `POST /_special/rest/OAuth2:revoke`
//! - `GET|POST /_special/rest/User/Credential`
//! - `GET|PATCH|DELETE /_special/rest/User/Credential/<id>`
//! - `POST /_special/rest/User/Credential/<id>:lock`
//! - `POST /_special/rest/User/Credential/<id>:unlock`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::error::Error;

const REST_PREFIX: &str = "/_special/rest/";

/// One `User/Credential` row stored in [`FakeCallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackRow {
    /// Server-assigned row ID (`User_Credential__`).
    pub id: String,
    /// Row key (`Key`, e.g. `teamrouter.anthropic.<uuid>.<org>`).
    pub key: String,
    /// Raw JSON string in `Data`.
    pub data: String,
    /// Last update timestamp (`Updated.unixms`).
    pub updated_ms: i64,
    /// Epoch ms when the advisory lock was acquired, if currently locked.
    pub locked_at_ms: Option<i64>,
}

/// One HTTP request recorded by [`FakeCallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackRecorded {
    /// HTTP method (`GET`, `POST`, `PATCH`, `DELETE`).
    pub method: String,
    /// Path (without query).
    pub path: String,
    /// Raw query string, if any.
    pub query: Option<String>,
    /// `Authorization` header value, if sent.
    pub authorization: Option<String>,
    /// Request body bytes as UTF-8 lossy string.
    pub body: String,
}

#[derive(Debug, Clone)]
struct PollEntry {
    approved: bool,
    retries_before_approve: u32,
    code: String,
}

#[derive(Debug)]
struct Inner {
    valid_access_tokens: HashSet<String>,
    expired_access_tokens: HashSet<String>,
    valid_refresh_tokens: HashSet<String>,
    next_token_seq: u64,
    next_row_seq: u64,
    next_poll_seq: u64,
    auto_approve: bool,
    auto_approve_after_retries: u32,
    poll_lifetime: u64,
    polls: HashMap<String, PollEntry>,
    codes: HashSet<String>,
    rows: BTreeMap<String, CallbackRow>,
    fail_next_refresh_status: Option<u16>,
    force_locked_keys: HashSet<String>,
    recorded: Vec<CallbackRecorded>,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            valid_access_tokens: HashSet::new(),
            expired_access_tokens: HashSet::new(),
            valid_refresh_tokens: HashSet::new(),
            next_token_seq: 1,
            next_row_seq: 1,
            next_poll_seq: 1,
            auto_approve: true,
            auto_approve_after_retries: 0,
            poll_lifetime: 900,
            polls: HashMap::new(),
            codes: HashSet::new(),
            rows: BTreeMap::new(),
            fail_next_refresh_status: None,
            force_locked_keys: HashSet::new(),
            recorded: Vec::new(),
        }
    }
}

/// Loopback stand-in for `https://www.callback.net`.
pub struct FakeCallback {
    addr: SocketAddr,
    inner: Arc<Mutex<Inner>>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for FakeCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeCallback")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl Drop for FakeCallback {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeCallback {
    /// Starts a fake `callback.net` server on `127.0.0.1:0`.
    ///
    /// # Errors
    ///
    /// [`Error::Listen`] if the loopback listener cannot bind.
    pub async fn start() -> Result<FakeCallback, Error> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(Error::Listen)?;
        let addr = listener.local_addr().map_err(Error::Listen)?;
        let inner = Arc::new(Mutex::new(Inner::default()));
        let bg = Arc::clone(&inner);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&bg);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(handle(st, req).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Ok(FakeCallback { addr, inner, task })
    }

    /// Returns the loopback origin URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns the bound loopback socket address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a valid access and optional refresh token pair.
    pub fn register_token(&self, access_token: &str, refresh_token: Option<&str>) {
        let mut s = self.lock();
        s.valid_access_tokens.insert(access_token.to_owned());
        s.expired_access_tokens.remove(access_token);
        if let Some(ref_tok) = refresh_token {
            s.valid_refresh_tokens.insert(ref_tok.to_owned());
        }
    }

    /// Marks `access_token` expired so the next call returns
    /// `invalid_request_token` / `token_expired`.
    pub fn expire_access_token(&self, access_token: &str) {
        let mut s = self.lock();
        s.valid_access_tokens.remove(access_token);
        s.expired_access_tokens.insert(access_token.to_owned());
    }

    /// Controls whether poll tokens approve automatically and after how many
    /// `{ retry: true }` responses.
    pub fn set_auto_approve(&self, auto: bool, retries_before_approve: u32) {
        let mut s = self.lock();
        s.auto_approve = auto;
        s.auto_approve_after_retries = retries_before_approve;
    }

    /// Approves all currently pending poll tokens.
    pub fn approve_all_polls(&self) {
        let mut s = self.lock();
        for poll in s.polls.values_mut() {
            poll.approved = true;
            poll.retries_before_approve = 0;
        }
    }

    /// Makes the next `grant_type=refresh_token` request fail with `status`.
    pub fn set_fail_next_refresh(&self, status: Option<u16>) {
        self.lock().fail_next_refresh_status = status;
    }

    /// Forces `:lock` on `key` to return `error_credential_locked`.
    pub fn set_force_locked(&self, key: &str, locked: bool) {
        let mut s = self.lock();
        if locked {
            s.force_locked_keys.insert(key.to_owned());
        } else {
            s.force_locked_keys.remove(key);
        }
    }

    /// Seeds a `User/Credential` row directly and returns its row ID.
    pub fn seed_row(&self, key: &str, data: &str) -> String {
        let mut s = self.lock();
        let id = format!("cred-{}", s.next_row_seq);
        s.next_row_seq += 1;
        let row = CallbackRow {
            id: id.clone(),
            key: key.to_owned(),
            data: data.to_owned(),
            updated_ms: now_ms(),
            locked_at_ms: None,
        };
        s.rows.insert(id.clone(), row);
        id
    }

    /// Overwrites the raw `Data` JSON of an existing row by ID.
    pub fn update_row_data(&self, id: &str, data: &str) {
        let mut s = self.lock();
        if let Some(row) = s.rows.get_mut(id) {
            row.data = data.to_owned();
            row.updated_ms = now_ms();
        }
    }

    /// Returns all currently stored `User/Credential` rows.
    #[must_use]
    pub fn rows(&self) -> Vec<CallbackRow> {
        self.lock().rows.values().cloned().collect()
    }

    /// Looks up a stored row by its `Key`.
    #[must_use]
    pub fn row_by_key(&self, key: &str) -> Option<CallbackRow> {
        self.lock().rows.values().find(|r| r.key == key).cloned()
    }

    /// Returns all recorded HTTP requests.
    #[must_use]
    pub fn recorded(&self) -> Vec<CallbackRecorded> {
        self.lock().recorded.clone()
    }
}

async fn handle(state: Arc<Mutex<Inner>>, req: Request<Incoming>) -> Response<String> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body_bytes = crate::read_body(req.into_body()).await;
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
    s.recorded.push(CallbackRecorded {
        method: method.as_str().to_owned(),
        path: path.clone(),
        query: query.clone(),
        authorization: authorization.clone(),
        body: body.clone(),
    });

    let Some(rest) = path.strip_prefix(REST_PREFIX) else {
        return json_reply(
            StatusCode::NOT_FOUND,
            &json!({"result": "error", "token": "error_not_found", "error": "not found"}),
        );
    };

    if rest.starts_with("OAuth2/App/") && rest.ends_with(":token_create") && method == Method::POST
    {
        return handle_token_create(&mut s);
    }
    if rest.starts_with("OAuth2/App/") && rest.ends_with(":token_poll") && method == Method::POST {
        return handle_token_poll(&mut s, &body);
    }
    if rest == "OAuth2:token" && method == Method::POST {
        return handle_oauth_token(&mut s, &body);
    }

    // All remaining endpoints require a valid Bearer token.
    if let Some(resp) = auth_rejection(&s, authorization.as_deref()) {
        return resp;
    }

    if rest == "OAuth2:me" && method == Method::GET {
        return json_reply(
            StatusCode::OK,
            &json!({
                "sub": "user-cb-1",
                "email": "owner@example.com",
                "name": "Test Owner",
            }),
        );
    }
    if rest == "OAuth2:revoke" && method == Method::POST {
        if let Ok(v) = serde_json::from_str::<Value>(&body)
            && let Some(tok) = v.get("token").and_then(Value::as_str)
        {
            s.valid_access_tokens.remove(tok);
            s.valid_refresh_tokens.remove(tok);
        }
        return json_reply(StatusCode::OK, &json!({"result": "success", "data": true}));
    }
    if rest == "User/Credential" {
        return match method {
            Method::GET => handle_cred_list(&s, query.as_deref()),
            Method::POST => handle_cred_create(&mut s, &body),
            _ => json_reply(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({"result": "error", "error": "method not allowed"}),
            ),
        };
    }
    if let Some(tail) = rest.strip_prefix("User/Credential/") {
        return handle_cred_item(&mut s, &method, tail, &body);
    }
    json_reply(
        StatusCode::NOT_FOUND,
        &json!({"result": "error", "token": "error_not_found", "error": "not found"}),
    )
}

fn auth_rejection(s: &Inner, auth: Option<&str>) -> Option<Response<String>> {
    let token = auth.and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    if s.valid_access_tokens.contains(token) {
        return None;
    }
    if s.expired_access_tokens.contains(token) {
        return Some(json_reply(
            StatusCode::UNAUTHORIZED,
            &json!({
                "result": "error",
                "token": "invalid_request_token",
                "extra": "token_expired",
                "code": 401,
                "error": "access token expired"
            }),
        ));
    }
    Some(json_reply(
        StatusCode::UNAUTHORIZED,
        &json!({
            "result": "error",
            "token": "error_login_required",
            "code": 401,
            "error": "login required"
        }),
    ))
}

fn handle_token_create(s: &mut Inner) -> Response<String> {
    let seq = s.next_poll_seq;
    s.next_poll_seq += 1;
    let polltoken = format!("poll-{seq}");
    let code = format!("auth-code-{seq}");
    s.polls.insert(
        polltoken.clone(),
        PollEntry {
            approved: s.auto_approve,
            retries_before_approve: s.auto_approve_after_retries,
            code,
        },
    );
    let data = json!({
        "polltoken": polltoken,
        "lifetime": s.poll_lifetime,
        "xox": "oid.jp/TEST01",
    });
    json_reply(StatusCode::OK, &json!({"result": "success", "data": data}))
}

fn handle_token_poll(s: &mut Inner, body: &str) -> Response<String> {
    let polltoken = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("polltoken")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let Some(entry) = s.polls.get_mut(&polltoken) else {
        return json_reply(
            StatusCode::UNAUTHORIZED,
            &json!({"result": "error", "token": "error_login_required", "error": "unknown poll token"}),
        );
    };
    if entry.approved && entry.retries_before_approve == 0 {
        let code = entry.code.clone();
        s.polls.remove(&polltoken);
        s.codes.insert(code.clone());
        return json_reply(
            StatusCode::OK,
            &json!({"result": "success", "data": {"response": {"code": code}}}),
        );
    }
    if entry.retries_before_approve > 0 {
        entry.retries_before_approve -= 1;
    }
    json_reply(
        StatusCode::OK,
        &json!({"result": "success", "data": {"retry": true}}),
    )
}

fn handle_oauth_token(s: &mut Inner, body: &str) -> Response<String> {
    let params = parse_form(body);
    let grant = params.get("grant_type").map(String::as_str).unwrap_or("");
    match grant {
        "authorization_code" => {
            let code = params.get("code").map(String::as_str).unwrap_or("");
            if !s.codes.remove(code) {
                return json_reply(
                    StatusCode::BAD_REQUEST,
                    &json!({"result": "error", "token": "invalid_grant", "code": 400, "error": "invalid code"}),
                );
            }
            let seq = s.next_token_seq;
            s.next_token_seq += 1;
            let access = format!("cb-access-{seq}");
            let refresh = format!("cb-refresh-{seq}");
            s.valid_access_tokens.insert(access.clone());
            s.valid_refresh_tokens.insert(refresh.clone());
            json_reply(
                StatusCode::OK,
                &json!({
                    "access_token": access,
                    "refresh_token": refresh,
                    "token_type": "Bearer",
                    "expires_in": 3600
                }),
            )
        }
        "refresh_token" => {
            if let Some(status) = s.fail_next_refresh_status.take() {
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                return json_reply(
                    code,
                    &json!({"result": "error", "token": "invalid_grant", "code": status, "error": "refresh refused"}),
                );
            }
            let refresh = params
                .get("refresh_token")
                .map(String::as_str)
                .unwrap_or("");
            if !s.valid_refresh_tokens.contains(refresh) {
                return json_reply(
                    StatusCode::BAD_REQUEST,
                    &json!({"result": "error", "token": "invalid_grant", "code": 400, "error": "unknown refresh token"}),
                );
            }
            let seq = s.next_token_seq;
            s.next_token_seq += 1;
            let access = format!("cb-access-{seq}");
            let new_refresh = format!("cb-refresh-{seq}");
            s.valid_access_tokens.insert(access.clone());
            s.valid_refresh_tokens.insert(new_refresh.clone());
            json_reply(
                StatusCode::OK,
                &json!({
                    "access_token": access,
                    "refresh_token": new_refresh,
                    "token_type": "Bearer",
                    "expires_in": 3600
                }),
            )
        }
        _ => json_reply(
            StatusCode::BAD_REQUEST,
            &json!({"result": "error", "code": 400, "error": "unsupported grant_type"}),
        ),
    }
}

fn handle_cred_list(s: &Inner, query: Option<&str>) -> Response<String> {
    let params = query.map(parse_form).unwrap_or_default();
    let per_page: usize = params
        .get("results_per_page")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(100);
    let page_no: usize = params
        .get("page_no")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let all: Vec<&CallbackRow> = s.rows.values().collect();
    let count = all.len();
    let page_max = count.div_ceil(per_page).max(1);
    let start = (page_no - 1).saturating_mul(per_page);
    let page_items: Vec<Value> = all
        .into_iter()
        .skip(start)
        .take(per_page)
        .map(row_json)
        .collect();
    json_reply(
        StatusCode::OK,
        &json!({
            "result": "success",
            "data": page_items,
            "paging": {
                "page_no": page_no,
                "page_max": page_max,
                "count": count
            }
        }),
    )
}

fn handle_cred_create(s: &mut Inner, body: &str) -> Response<String> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return json_reply(
            StatusCode::BAD_REQUEST,
            &json!({"result": "error", "error": "invalid json"}),
        );
    };
    let key = val
        .get("Key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let data = val
        .get("Data")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if s.rows.values().any(|r| r.key == key) {
        return json_reply(
            StatusCode::CONFLICT,
            &json!({"result": "error", "token": "error_key_exists", "code": 409, "error": "key already exists"}),
        );
    }
    let id = format!("cred-{}", s.next_row_seq);
    s.next_row_seq += 1;
    let row = CallbackRow {
        id: id.clone(),
        key,
        data,
        updated_ms: now_ms(),
        locked_at_ms: None,
    };
    let out = row_json(&row);
    s.rows.insert(id, row);
    json_reply(StatusCode::OK, &json!({"result": "success", "data": out}))
}

fn handle_cred_item(s: &mut Inner, method: &Method, tail: &str, body: &str) -> Response<String> {
    if let Some(id) = tail.strip_suffix(":lock")
        && *method == Method::POST
    {
        return handle_cred_lock(s, id, body);
    }
    if let Some(id) = tail.strip_suffix(":unlock")
        && *method == Method::POST
    {
        if let Some(row) = s.rows.get_mut(id) {
            row.locked_at_ms = None;
        }
        return json_reply(StatusCode::OK, &json!({"result": "success", "data": true}));
    }
    match *method {
        Method::GET => match s.rows.get(tail) {
            Some(row) => json_reply(
                StatusCode::OK,
                &json!({"result": "success", "data": row_json(row)}),
            ),
            None => not_found_row(),
        },
        Method::PATCH => {
            let data = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v.get("Data").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default();
            let Some(row) = s.rows.get_mut(tail) else {
                return not_found_row();
            };
            row.data = data;
            row.updated_ms = now_ms();
            let out = row_json(row);
            json_reply(StatusCode::OK, &json!({"result": "success", "data": out}))
        }
        Method::DELETE => match s.rows.remove(tail) {
            Some(_) => json_reply(StatusCode::OK, &json!({"result": "success", "data": true})),
            None => not_found_row(),
        },
        _ => json_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({"result": "error", "error": "method not allowed"}),
        ),
    }
}

fn handle_cred_lock(s: &mut Inner, id: &str, body: &str) -> Response<String> {
    let timeout_s = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("timeout").and_then(Value::as_i64))
        .unwrap_or(30);
    let now = now_ms();
    let Some(row) = s.rows.get_mut(id) else {
        return not_found_row();
    };
    if s.force_locked_keys.contains(&row.key) {
        return json_reply(
            StatusCode::CONFLICT,
            &json!({"result": "error", "token": "error_credential_locked", "code": 423, "error": "credential is locked"}),
        );
    }
    if let Some(locked_at) = row.locked_at_ms
        && now.saturating_sub(locked_at) < timeout_s.saturating_mul(1000)
    {
        return json_reply(
            StatusCode::CONFLICT,
            &json!({"result": "error", "token": "error_credential_locked", "code": 423, "error": "credential is locked"}),
        );
    }
    row.locked_at_ms = Some(now);
    let out = row_json(row);
    json_reply(StatusCode::OK, &json!({"result": "success", "data": out}))
}

fn not_found_row() -> Response<String> {
    json_reply(
        StatusCode::NOT_FOUND,
        &json!({"result": "error", "token": "error_not_found", "code": 404, "error": "credential not found"}),
    )
}

fn row_json(row: &CallbackRow) -> Value {
    json!({
        "User_Credential__": row.id,
        "Key": row.key,
        "Data": row.data,
        "Updated": { "unixms": row.updated_ms }
    })
}

fn json_reply(status: StatusCode, value: &Value) -> Response<String> {
    let mut resp = Response::new(value.to_string());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    resp
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn parse_form(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
