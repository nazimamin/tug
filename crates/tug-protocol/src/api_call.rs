//! Direct authenticated provider API calls (`POST /v1/api`).

use serde::{Deserialize, Serialize};

use crate::common::Provider;
use crate::text::Text;

/// Request body for `POST /v1/api`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiCallRequest {
    /// Relative provider path (such as `/v1/models`) or an absolute URL on a
    /// known provider host (or a configured test override origin when testing
    /// is enabled).
    pub path: String,
    /// HTTP method (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, or `HEAD`).
    /// Defaults to `GET` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Explicit account ID to authenticate with. When omitted, the server
    /// picks an OAuth account matching the URL's provider host, or falls back
    /// to the first Anthropic OAuth or pool account for a relative path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<u64>,
    /// Optional raw request body, sent verbatim with `Content-Type:
    /// application/json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// One sanitized response header from an upstream provider API reply.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiHeader {
    /// Lowercased HTTP header name.
    pub name: Text,
    /// Header value, sanitized for terminal display.
    pub value: Text,
}

/// Response body of `POST /v1/api` carrying the upstream HTTP reply.
///
/// Any received upstream HTTP status (including 3xx, 4xx, and 5xx) is returned
/// inside a `200 OK` control API response so callers can inspect the upstream
/// payload directly. Response bodies are capped at 16 MiB.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiCallResponse {
    /// Account ID whose stored credential authenticated the request.
    pub account: u64,
    /// Provider that served the request.
    pub provider: Provider,
    /// Upstream HTTP status code.
    pub status: u16,
    /// Canonical HTTP reason phrase.
    pub reason: Text,
    /// Sanitized upstream response headers with sensitive auth and cookie
    /// headers stripped.
    #[serde(default)]
    pub headers: Vec<ApiHeader>,
    /// Upstream response body decoded with lossy UTF-8 (up to 16 MiB).
    pub body: String,
    /// Masked per-account egress routing proxy URL if the chosen account is
    /// routed, or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Text>,
}
