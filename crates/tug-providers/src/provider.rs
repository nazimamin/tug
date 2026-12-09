//! The [`Provider`] trait dispatching Anthropic and Codex wire rules behind
//! one boundary inside `tug-providers`.

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode, Uri};
use tug_domain::{AuthKind, Head, Model, Readings, Time};

use crate::codex::{
    CODEX_TOKEN_ENDPOINT, CodexTokenReply, classify_codex_failed_body, classify_codex_reply,
    codex_refresh_request, read_codex_quota, read_codex_token_reply, wants_codex_body,
};
use crate::error::Error;
use crate::host::{API_ORIGIN, CODEX_ORIGIN};
use crate::identity::AccountUuid;
use crate::path::{PathClass, classify_codex_path, classify_path, rejects_upgrade};
use crate::reply::{ReplyTo, classify_failed_body, classify_reply, read_quota, wants_body};
use crate::request::{RequestFacts, read_codex_request, read_request};
use crate::stream::StreamScanner;
use crate::token::{
    AccessToken, AuthRequest, Grant, REFRESH_TIMEOUT, RefreshToken, TOKEN_ENDPOINT, TokenReply,
    read_token_reply, refresh_request,
};
use crate::transport::Cause;
use crate::upstream::{
    OutgoingBody, ReplyHead, Upstream, WirePolicy, prepare, prepare_api_key, prepare_codex,
    reply_head,
};

/// Codex upstream response-headers timeout: 5 minutes, because ChatGPT's
/// backend holds response headers open while the model reasons.
pub const CODEX_HEADERS_TIMEOUT: Duration = Duration::from_secs(300);

/// Wire behavior for one upstream subscription provider (Anthropic or Codex).
///
/// Keeps all provider-specific hosts, paths, headers, body framing, quota
/// parsing, stream scanning, and token refresh rules inside `tug-providers`,
/// so `tug-core` and `tug-proxy` stay provider-agnostic.
pub trait Provider: Sync {
    /// Domain provider identifier.
    fn kind(&self) -> tug_domain::Provider;

    /// Default upstream origin when no override is configured.
    fn default_origin(&self) -> &'static str;

    /// OAuth token endpoint for refreshing this provider's tokens.
    fn token_endpoint(&self) -> &'static str;

    /// Provider-specific upstream response-headers timeout, or `None` to use
    /// the proxy's default.
    fn headers_timeout(&self) -> Option<Duration>;

    /// Whether Anthropic-specific body rewrites (tool-block repair and UUID
    /// splice) apply.
    fn rewrites_body(&self) -> bool;

    /// Classifies `target` for a request with `method`.
    ///
    /// # Errors
    ///
    /// [`Error::NotAPath`] or [`Error::DotSegment`].
    fn classify_path(&self, method: &Method, target: &str) -> Result<PathClass, Error>;

    /// Whether a WebSocket `Upgrade` request for `target` must be refused with
    /// `501 Not Implemented`.
    fn rejects_upgrade(&self, target: &str) -> bool;

    /// Extracts session, caller, model, stream flag, effort, and conversation
    /// facts from a request's headers and body.
    ///
    /// # Errors
    ///
    /// [`Error::RepeatedKey`] when a routed key appears twice.
    fn read_request(&self, headers: &HeaderMap, body: &[u8]) -> Result<RequestFacts, Error>;

    /// Prepares the client body once across retries for this provider.
    fn outgoing_body(&self, target: &str, headers: &HeaderMap, body: Bytes) -> OutgoingBody;

    /// Builds outgoing headers and body for one pooled account attempt.
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        method: &Method,
        headers: &HeaderMap,
        body: &OutgoingBody,
        token: &AccessToken,
        auth_kind: AuthKind,
        account: Option<&AccountUuid>,
        policy: WirePolicy,
    ) -> Upstream;

    /// Whether the proxy should buffer the error body before calling
    /// [`Provider::classify_reply`].
    fn wants_body(&self, status: StatusCode, headers: &HeaderMap) -> bool;

    /// Parses this provider's quota headers into domain [`Readings`].
    fn read_quota(&self, headers: &HeaderMap) -> Readings;

    /// Classifies an upstream reply head into a domain [`Head`].
    fn classify_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: Option<&[u8]>,
        request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head;

    /// Classifies an upstream reply whose error body failed to read.
    fn classify_failed_body(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        cause: Cause,
        request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head;

    /// Builds the client-bound reply head and detects SSE streaming.
    fn reply_head(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        asked_stream: bool,
        policy: WirePolicy,
    ) -> ReplyHead;

    /// Creates a streaming or buffered JSON usage/failure scanner for this
    /// provider's wire dialect.
    fn scanner(&self, stream: bool) -> StreamScanner;

    /// Number of attempts for one OAuth token refresh (3 for Anthropic, 1 for
    /// Codex).
    fn refresh_attempts(&self) -> usize;

    /// Per-attempt timeout for an OAuth token refresh.
    fn refresh_timeout(&self) -> Duration;

    /// Builds an OAuth refresh request for `token` at `endpoint`.
    fn refresh_request(&self, token: &RefreshToken, endpoint: &Uri) -> AuthRequest;

    /// Parses a refresh reply into a [`TokenReply`].
    fn read_refresh_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: &[u8],
        sent: &RefreshToken,
        now: Time,
    ) -> TokenReply;
}

/// Anthropic Messages API provider implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct Anthropic;

/// OpenAI Codex (ChatGPT backend) provider implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct Codex;

/// Returns the static [`Provider`] implementation for `kind`.
#[must_use]
pub fn provider(kind: tug_domain::Provider) -> &'static dyn Provider {
    match kind {
        tug_domain::Provider::Anthropic => &Anthropic,
        tug_domain::Provider::Codex => &Codex,
    }
}

impl Provider for Anthropic {
    fn kind(&self) -> tug_domain::Provider {
        tug_domain::Provider::Anthropic
    }

    fn default_origin(&self) -> &'static str {
        API_ORIGIN
    }

    fn token_endpoint(&self) -> &'static str {
        TOKEN_ENDPOINT
    }

    fn headers_timeout(&self) -> Option<Duration> {
        None
    }

    fn rewrites_body(&self) -> bool {
        true
    }

    fn classify_path(&self, method: &Method, target: &str) -> Result<PathClass, Error> {
        classify_path(method, target)
    }

    fn rejects_upgrade(&self, _target: &str) -> bool {
        false
    }

    fn read_request(&self, headers: &HeaderMap, body: &[u8]) -> Result<RequestFacts, Error> {
        read_request(headers, body)
    }

    fn outgoing_body(&self, target: &str, headers: &HeaderMap, body: Bytes) -> OutgoingBody {
        OutgoingBody::new(target, headers, body)
    }

    fn prepare(
        &self,
        method: &Method,
        headers: &HeaderMap,
        body: &OutgoingBody,
        token: &AccessToken,
        auth_kind: AuthKind,
        account: Option<&AccountUuid>,
        policy: WirePolicy,
    ) -> Upstream {
        match auth_kind {
            AuthKind::OAuth => prepare(method, headers, body, token, account, policy),
            AuthKind::ApiKey => prepare_api_key(method, headers, body, token, policy),
        }
    }

    fn wants_body(&self, status: StatusCode, headers: &HeaderMap) -> bool {
        wants_body(status, headers)
    }

    fn read_quota(&self, headers: &HeaderMap) -> Readings {
        read_quota(headers)
    }

    fn classify_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: Option<&[u8]>,
        _request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head {
        classify_reply(status, headers, body, to)
    }

    fn classify_failed_body(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        cause: Cause,
        _request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head {
        classify_failed_body(status, headers, cause, to)
    }

    fn reply_head(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        asked_stream: bool,
        policy: WirePolicy,
    ) -> ReplyHead {
        reply_head(status, headers, asked_stream, policy)
    }

    fn scanner(&self, stream: bool) -> StreamScanner {
        if stream {
            StreamScanner::events()
        } else {
            StreamScanner::json()
        }
    }

    fn refresh_attempts(&self) -> usize {
        3
    }

    fn refresh_timeout(&self) -> Duration {
        REFRESH_TIMEOUT
    }

    fn refresh_request(&self, token: &RefreshToken, endpoint: &Uri) -> AuthRequest {
        refresh_request(token, endpoint)
    }

    fn read_refresh_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: &[u8],
        sent: &RefreshToken,
        now: Time,
    ) -> TokenReply {
        read_token_reply(status, headers, body, Grant::Refresh(sent), now)
    }
}

impl Provider for Codex {
    fn kind(&self) -> tug_domain::Provider {
        tug_domain::Provider::Codex
    }

    fn default_origin(&self) -> &'static str {
        CODEX_ORIGIN
    }

    fn token_endpoint(&self) -> &'static str {
        CODEX_TOKEN_ENDPOINT
    }

    fn headers_timeout(&self) -> Option<Duration> {
        Some(CODEX_HEADERS_TIMEOUT)
    }

    fn rewrites_body(&self) -> bool {
        false
    }

    fn classify_path(&self, method: &Method, target: &str) -> Result<PathClass, Error> {
        classify_codex_path(method, target)
    }

    fn rejects_upgrade(&self, target: &str) -> bool {
        rejects_upgrade(target)
    }

    fn read_request(&self, headers: &HeaderMap, body: &[u8]) -> Result<RequestFacts, Error> {
        read_codex_request(headers, body)
    }

    fn outgoing_body(&self, _target: &str, _headers: &HeaderMap, body: Bytes) -> OutgoingBody {
        OutgoingBody::raw(body)
    }

    fn prepare(
        &self,
        method: &Method,
        headers: &HeaderMap,
        body: &OutgoingBody,
        token: &AccessToken,
        _auth_kind: AuthKind,
        account: Option<&AccountUuid>,
        policy: WirePolicy,
    ) -> Upstream {
        prepare_codex(method, headers, body, token, account, policy)
    }

    fn wants_body(&self, status: StatusCode, headers: &HeaderMap) -> bool {
        wants_codex_body(status, headers)
    }

    fn read_quota(&self, headers: &HeaderMap) -> Readings {
        read_codex_quota(headers)
    }

    fn classify_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: Option<&[u8]>,
        request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head {
        classify_codex_reply(status, headers, body, request_model, to)
    }

    fn classify_failed_body(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        cause: Cause,
        request_model: Option<&Model>,
        to: ReplyTo,
    ) -> Head {
        classify_codex_failed_body(status, headers, cause, request_model, to)
    }

    fn reply_head(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        asked_stream: bool,
        policy: WirePolicy,
    ) -> ReplyHead {
        reply_head(status, headers, asked_stream, policy)
    }

    fn scanner(&self, stream: bool) -> StreamScanner {
        if stream {
            StreamScanner::codex_events()
        } else {
            StreamScanner::codex_json()
        }
    }

    fn refresh_attempts(&self) -> usize {
        1
    }

    fn refresh_timeout(&self) -> Duration {
        REFRESH_TIMEOUT
    }

    fn refresh_request(&self, token: &RefreshToken, endpoint: &Uri) -> AuthRequest {
        codex_refresh_request(token, endpoint)
    }

    fn read_refresh_reply(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        body: &[u8],
        sent: &RefreshToken,
        now: Time,
    ) -> TokenReply {
        match read_codex_token_reply(status, headers, body, Grant::Refresh(sent), now) {
            CodexTokenReply::Granted { tokens, .. } => TokenReply::Granted(tokens),
            CodexTokenReply::Refused(refusal) => TokenReply::Refused(refusal),
        }
    }
}
