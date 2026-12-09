//! Opt-in CLIProxyAPI-compatible read-only usage endpoints (`/v0/management/*`)
//! mounted on the TCP control listener.
//!
//! Provider URL allowlisting and usage payload synthesis live in
//! `tug-providers`, orchestrated by `tug-core`. This module handles HTTP
//! framing, query parsing, body size limits (`413`), and `Cache-Control: no-store`.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{any, get, post};
use serde_json::{Value, json};
use tug_core::{CliProxyApiMode, CliProxyAuthFilesQuery, CliProxyReply};

use crate::reply::{BodyReadError, read_limited_body};
use crate::routes::Api;

/// Mounts `/v0/management/*` routes onto a TCP control router.
pub(crate) fn mount(router: Router<Api>) -> Router<Api> {
    router
        .route("/v0/management/auth-files", get(auth_files))
        .route("/v0/management/api-call", post(api_call))
        .route("/v0/management/reset-quota", any(reset_quota))
        .route("/v0/management", any(not_found))
        .route("/v0/management/{*rest}", any(not_found))
}

async fn auth_files(State(api): State<Api>, uri: Uri) -> Response {
    if api.core.cliproxy_api_mode() != CliProxyApiMode::Read {
        return disabled_response();
    }
    let query = parse_auth_files_query(uri.query());
    reply_to_response(api.core.cliproxy_auth_files(&query))
}

async fn api_call(State(api): State<Api>, request: Request) -> Response {
    if api.core.cliproxy_api_mode() != CliProxyApiMode::Read {
        return disabled_response();
    }
    let bytes = match read_limited_body(request).await {
        Ok(bytes) => bytes,
        Err(err) => {
            let (status, msg) = match err {
                BodyReadError::TooLarge => {
                    (StatusCode::PAYLOAD_TOO_LARGE, "request body exceeds 64 KiB")
                }
                BodyReadError::Interrupted => (StatusCode::BAD_REQUEST, "request body interrupted"),
                BodyReadError::TimedOut => (StatusCode::BAD_REQUEST, "request body timed out"),
            };
            return json_response(status, &json!({ "error": msg }));
        }
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(val) => val,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "invalid JSON body" }),
            );
        }
    };
    reply_to_response(api.core.cliproxy_api_call(&body))
}

async fn reset_quota(State(api): State<Api>) -> Response {
    if api.core.cliproxy_api_mode() != CliProxyApiMode::Read {
        return disabled_response();
    }
    json_response(
        StatusCode::NOT_IMPLEMENTED,
        &json!({ "error": "reset-quota is not supported" }),
    )
}

async fn not_found() -> Response {
    json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }))
}

fn disabled_response() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": "CLIProxyAPI endpoint is disabled" }),
    )
}

fn parse_auth_files_query(raw: Option<&str>) -> CliProxyAuthFilesQuery {
    let mut query = CliProxyAuthFilesQuery::default();
    let Some(qs) = raw else {
        return query;
    };
    for pair in qs.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let val = percent_decode(v);
        match k {
            "name" if !val.is_empty() => query.name = Some(val),
            "auth_index" if !val.is_empty() => query.auth_index = Some(val),
            "page" => query.page = Some(val),
            "page_size" => query.page_size = Some(val),
            _ => {}
        }
    }
    query
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn reply_to_response(reply: CliProxyReply) -> Response {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_response(status, &reply.body)
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(payload));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
