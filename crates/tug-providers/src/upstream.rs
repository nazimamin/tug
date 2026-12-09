//! Outgoing request preparation and client-bound reply head filtering.
//!
//! Strips hop-by-hop and privacy-sensitive headers, injects account
//! credentials, splices account UUIDs inside `metadata.user_id`, and prepares
//! client-credential, token-refresh, and WebSocket upgrade headers.

mod uuid;

use std::fmt;

use bytes::Bytes;
use http::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_TYPE, COOKIE, HOST, HeaderName, HeaderValue, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION,
    SET_COOKIE, TE, TRAILER, TRANSFER_ENCODING, UPGRADE, USER_AGENT,
};
use http::{HeaderMap, Method, StatusCode};

use crate::identity::AccountUuid;
use crate::token::AccessToken;

/// The header the proxy names a reply's request ID in, for the caller to
/// match it: `x-tug-request-id`. The proxy sets it on every reply, so any
/// upstream copy is dropped.
pub const CORRELATION_HEADER: HeaderName = HeaderName::from_static("x-tug-request-id");

/// Anthropic's API-key header (`x-api-key`), also used by proxy clients to
/// present a proxy key. Exported so other crates never hardcode the wire header
/// literal.
pub const API_KEY_HEADER: HeaderName = HeaderName::from_static("x-api-key");

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");
const HTTP2_SETTINGS: HeaderName = HeaderName::from_static("http2-settings");
const X_API_KEY: HeaderName = API_KEY_HEADER;
const CHATGPT_ACCOUNT_ID: HeaderName = HeaderName::from_static("chatgpt-account-id");
const X_CODEX_TURN_STATE: HeaderName = HeaderName::from_static("x-codex-turn-state");
const SEC_WEBSOCKET_KEY: HeaderName = HeaderName::from_static("sec-websocket-key");
const SEC_WEBSOCKET_ACCEPT: HeaderName = HeaderName::from_static("sec-websocket-accept");
const SEC_WEBSOCKET_VERSION: HeaderName = HeaderName::from_static("sec-websocket-version");
const SEC_WEBSOCKET_EXTENSIONS: HeaderName = HeaderName::from_static("sec-websocket-extensions");

/// Prefix of overage rate-limit headers stripped on pooled replies when
/// [`WirePolicy::strip_overage_headers`] is set.
const OVERAGE_HEADER_PREFIX: &str = "anthropic-ratelimit-unified-overage-";
const UPGRADE_PATHS_HEADER: HeaderName =
    HeaderName::from_static("anthropic-ratelimit-unified-upgrade-paths");
const ORGANIZATION_ID_HEADER: HeaderName = HeaderName::from_static("anthropic-organization-id");
const UNIFIED_STATUS_HEADER: HeaderName =
    HeaderName::from_static("anthropic-ratelimit-unified-status");
const GRACE_HEADER_PREFIX: &str = "anthropic-ratelimit-unified-grace-";

/// Prefix of WebSocket handshake headers preserved on upgrade relay.
const WEBSOCKET_HEADER_PREFIX: &str = "sec-websocket-";

/// Hop-by-hop request headers that describe the local hop to the proxy and
/// never forward upstream.
const HOP_BY_HOP: [HeaderName; 10] = [
    HOST,
    CONNECTION,
    KEEP_ALIVE,
    TRANSFER_ENCODING,
    TE,
    TRAILER,
    UPGRADE,
    PROXY_AUTHORIZATION,
    PROXY_AUTHENTICATE,
    PROXY_CONNECTION,
];

/// Request headers that RFC 9110 section 7.6.1 `Connection` nomination may
/// never strip.
const PROTECTED_REQUEST_HEADERS: [HeaderName; 4] =
    [AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST];

/// Reply headers that RFC 9110 section 7.6.1 `Connection` nomination may
/// never strip.
const PROTECTED_REPLY_HEADERS: [HeaderName; 3] =
    [CONTENT_TYPE, CONTENT_ENCODING, CORRELATION_HEADER];

/// Request headers dropped on a WebSocket upgrade relay: non-upgrade
/// hop-by-hop headers, `connection` (rewritten cleanly as `upgrade` when
/// `upgrade` is present), the proxy key and upstream correlation copies.
const UPGRADE_REQUEST_DROPPED: [HeaderName; 12] = [
    HOST,
    CONNECTION,
    KEEP_ALIVE,
    TRANSFER_ENCODING,
    TE,
    TRAILER,
    HTTP2_SETTINGS,
    PROXY_AUTHORIZATION,
    PROXY_AUTHENTICATE,
    PROXY_CONNECTION,
    X_API_KEY,
    CORRELATION_HEADER,
];

/// Request headers protected from `Connection` nomination on a WebSocket
/// upgrade relay.
const UPGRADE_REQUEST_PROTECTED: [HeaderName; 5] =
    [UPGRADE, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST];

/// Reply headers dropped on a WebSocket upgrade relay: non-upgrade
/// connection-specific headers, `connection` (rewritten cleanly as `upgrade`
/// when `upgrade` is present), `content-length` (forbidden on 101 by RFC 9110
/// §6.3), proxy auth and upstream correlation copies.
const UPGRADE_REPLY_DROPPED: [HeaderName; 11] = [
    CONNECTION,
    CONTENT_LENGTH,
    KEEP_ALIVE,
    TRANSFER_ENCODING,
    PROXY_CONNECTION,
    TE,
    TRAILER,
    HTTP2_SETTINGS,
    PROXY_AUTHORIZATION,
    PROXY_AUTHENTICATE,
    CORRELATION_HEADER,
];

/// Reply headers protected from `Connection` nomination on a WebSocket
/// upgrade relay.
const UPGRADE_REPLY_PROTECTED: [HeaderName; 4] =
    [UPGRADE, CONTENT_TYPE, CONTENT_ENCODING, CORRELATION_HEADER];

/// The client's credentials, dropped from a pooled request whatever the
/// account's kind, so the client's bearer can never ride along beside the
/// account's.
const CLIENT_CREDENTIALS: [HeaderName; 2] = [AUTHORIZATION, X_API_KEY];

/// Reply headers that describe the hop from the provider and never reach the
/// client. Most would make an HTTP/2 response's head fail.
const CONNECTION_SPECIFIC: [HeaderName; 8] = [
    CONNECTION,
    KEEP_ALIVE,
    TRANSFER_ENCODING,
    UPGRADE,
    PROXY_CONNECTION,
    TE,
    TRAILER,
    HTTP2_SETTINGS,
];

/// Which privacy-sensitive headers a request or reply strips and which it
/// passes through.
///
/// Pooled traffic runs on a pool account's credential, so [`WirePolicy::default`]
/// drops client `cookie` headers, upstream `set-cookie`, overage and upgrade
/// rate-limit headers, and `anthropic-organization-id`. Client-credential
/// traffic uses the client's own credential, so [`WirePolicy::client_credential`]
/// leaves all of them untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WirePolicy {
    forward_cookies: bool,
    strip_overage_headers: bool,
    strip_org_header: bool,
}

impl Default for WirePolicy {
    fn default() -> WirePolicy {
        WirePolicy::pooled(false, true, true)
    }
}

impl WirePolicy {
    /// Policy for a pooled request or reply.
    #[must_use]
    pub const fn pooled(
        forward_cookies: bool,
        strip_overage_headers: bool,
        strip_org_header: bool,
    ) -> WirePolicy {
        WirePolicy {
            forward_cookies,
            strip_overage_headers,
            strip_org_header,
        }
    }

    /// Policy for a client-credential path: cookies, overage headers and the
    /// organization ID header pass through untouched.
    #[must_use]
    pub const fn client_credential() -> WirePolicy {
        WirePolicy::client_credential_with_overage(false)
    }

    /// Policy for a client-credential path that still honors
    /// `proxy.strip_overage_headers` across all relay paths.
    #[must_use]
    pub const fn client_credential_with_overage(strip_overage_headers: bool) -> WirePolicy {
        WirePolicy {
            forward_cookies: true,
            strip_overage_headers,
            strip_org_header: false,
        }
    }

    /// Whether `cookie` on requests and `set-cookie` on replies pass through.
    #[must_use]
    pub const fn forward_cookies(self) -> bool {
        self.forward_cookies
    }

    /// Whether `anthropic-ratelimit-unified-overage-*` and
    /// `anthropic-ratelimit-unified-upgrade-paths` are stripped from replies.
    #[must_use]
    pub const fn strip_overage_headers(self) -> bool {
        self.strip_overage_headers
    }

    /// Whether `anthropic-organization-id` is stripped from replies.
    #[must_use]
    pub const fn strip_org_header(self) -> bool {
        self.strip_org_header
    }
}

/// Header names nominated by `Connection` headers (RFC 9110 section 7.6.1).
fn nominated_connection_headers(headers: &HeaderMap) -> Vec<HeaderName> {
    let mut nominated = Vec::new();
    for value in headers.get_all(CONNECTION) {
        for token in value.as_bytes().split(|&byte| byte == b',') {
            let trimmed = token.trim_ascii();
            if let Ok(name) = HeaderName::from_bytes(trimmed)
                && !nominated.contains(&name)
            {
                nominated.push(name);
            }
        }
    }
    nominated
}

/// Whether `name` is nominated by `Connection` and not protected.
fn is_nominated_hop(nominated: &[HeaderName], name: &HeaderName, protected: &[HeaderName]) -> bool {
    !protected.contains(name) && nominated.contains(name)
}

/// Removes every header nominated by `headers`'s own `Connection` header
/// fields (RFC 9110 section 7.6.1), except those listed in `protected`.
///
/// Call this before stripping the `Connection` header itself.
pub fn strip_nominated_hop_headers(headers: &mut HeaderMap, protected: &[HeaderName]) {
    for name in nominated_connection_headers(headers) {
        if !protected.contains(&name) {
            headers.remove(&name);
        }
    }
}

/// Headers reserved by HTTP or by Anthropic and Codex clients that may never
/// be configured as `proxy.usage_dimensions` headers.
const RESERVED_DIMENSION_HEADERS: [&str; 10] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "x-app",
    "x-claude-code-session-id",
    "x-claude-code-agent-id",
    "x-claude-code-parent-agent-id",
    "x-anthropic-additional-protection",
    "chatgpt-account-id",
];

/// Whether `header` (compared ASCII case-insensitively) is reserved and may not
/// be read or stripped as a usage dimension.
#[must_use]
pub fn is_reserved_dimension_header(header: &str) -> bool {
    RESERVED_DIMENSION_HEADERS
        .iter()
        .any(|reserved| header.eq_ignore_ascii_case(reserved))
}

/// Removes caller-configured extra headers (such as `proxy.usage_dimensions`
/// headers) before forwarding upstream, preserving WebSocket handshake headers
/// when `keep_websocket` is true.
pub fn strip_extra_headers(headers: &mut HeaderMap, extra: &[HeaderName], keep_websocket: bool) {
    for name in extra {
        if keep_websocket
            && (*name == CONNECTION
                || *name == UPGRADE
                || name.as_str().starts_with(WEBSOCKET_HEADER_PREFIX))
        {
            continue;
        }
        headers.remove(name);
    }
}

fn is_overage_header(name: &HeaderName) -> bool {
    name.as_str().starts_with(OVERAGE_HEADER_PREFIX) || name == UPGRADE_PATHS_HEADER
}

/// Removes `anthropic-ratelimit-unified-overage-*` and
/// `anthropic-ratelimit-unified-upgrade-paths` from `headers` for non-pooled
/// relay paths such as plain HTTP forwarding.
pub fn strip_overage_headers(headers: &mut HeaderMap) {
    let remove: Vec<HeaderName> = headers
        .keys()
        .filter(|name| is_overage_header(name))
        .cloned()
        .collect();
    for name in remove {
        headers.remove(&name);
    }
}

/// Rewrites client-bound Anthropic unified rate-limit headers (`5h`, `7d`,
/// `7d_oi`) to reflect the pool's lowest utilization among eligible accounts.
pub fn apply_pool_quota_headers(headers: &mut HeaderMap, pool: &tug_domain::PoolQuotaReadings) {
    let windows = [
        ("5h", pool.five_hour),
        ("7d", pool.weekly),
        ("7d_oi", pool.fable),
    ];
    for (name, reading) in windows {
        let surpassed = format!("anthropic-ratelimit-unified-{name}-surpassed-threshold");
        let status_key = format!("anthropic-ratelimit-unified-{name}-status");
        let util_key = format!("anthropic-ratelimit-unified-{name}-utilization");
        let reset_key = format!("anthropic-ratelimit-unified-{name}-reset");
        headers.remove(surpassed.as_str());
        if headers.contains_key(status_key.as_str())
            && let Ok(hdr) = HeaderName::from_bytes(status_key.as_bytes())
        {
            headers.insert(hdr, HeaderValue::from_static("allowed"));
        }
        if !headers.contains_key(util_key.as_str()) {
            continue;
        }
        if let Some(reading) = reading {
            if let Ok(hdr) = HeaderName::from_bytes(util_key.as_bytes())
                && let Ok(val) = HeaderValue::from_str(&reading.utilization.to_string())
            {
                headers.insert(hdr, val);
            }
            let secs = reading.resets_at.as_millis().div_euclid(1_000);
            if let Ok(hdr) = HeaderName::from_bytes(reset_key.as_bytes())
                && let Ok(val) = HeaderValue::from_str(&secs.to_string())
            {
                headers.insert(hdr, val);
            }
        } else {
            headers.remove(util_key.as_str());
            headers.remove(reset_key.as_str());
        }
    }
    let grace: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(GRACE_HEADER_PREFIX))
        .cloned()
        .collect();
    for name in grace {
        headers.remove(&name);
    }
    if headers
        .get(&UNIFIED_STATUS_HEADER)
        .is_some_and(|v| v.as_bytes() == b"allowed_warning")
    {
        headers.insert(UNIFIED_STATUS_HEADER, HeaderValue::from_static("allowed"));
    }
}

fn is_websocket_header(name: &HeaderName) -> bool {
    name.as_str().starts_with(WEBSOCKET_HEADER_PREFIX)
}

/// The headers whose value is a credential or a cookie. Each copy this
/// module makes of one is marked sensitive, so the `Debug` of a header map it
/// returns prints `Sensitive` in its place, and HTTP/2 never puts it in a
/// compression table. What is sent is the same.
const SECRET_VALUES: [HeaderName; 4] = [AUTHORIZATION, X_API_KEY, COOKIE, SET_COOKIE];

/// `value`, marked sensitive when `name` is one of [`SECRET_VALUES`].
fn copied(name: &HeaderName, value: &HeaderValue) -> HeaderValue {
    let mut value = value.clone();
    if SECRET_VALUES.contains(name) {
        value.set_sensitive(true);
    }
    value
}

/// A body type is an event stream when it holds this.
const EVENT_STREAM: &str = "text/event-stream";

/// A request body made ready to go up, once for a client request and then
/// for each account it is sent to: its unpaired tool blocks removed, and the
/// place of the account UUID found. Its `Debug` shows the body's length, not
/// its bytes.
#[derive(Clone)]
pub struct OutgoingBody {
    bytes: Bytes,
    uuid_at: Option<usize>,
}

impl fmt::Debug for OutgoingBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingBody")
            .field("bytes", &self.bytes.len())
            .field("names_account_uuid", &self.uuid_at.is_some())
            .finish()
    }
}

impl OutgoingBody {
    /// The body bytes as they will be sent (prior to per-account UUID rewrite),
    /// for opt-in request logging (`--log-to DIR`).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Prepares `body` once for a client request targeting `target` with
    /// `headers`, after [`read_request`](crate::read_request) has accepted it.
    ///
    /// On messages paths containing tool blocks, runs unpaired tool-block
    /// repair once across all retry attempts, then locates any `metadata.user_id`
    /// account UUID offset for zero-copy splicing.
    #[must_use]
    pub fn new(target: &str, headers: &HeaderMap, body: Bytes) -> OutgoingBody {
        let content_type = headers.get(CONTENT_TYPE).map(HeaderValue::as_bytes);
        let bytes = crate::repair::repair(target, content_type, &body).map_or(body, Bytes::from);
        let uuid_at = uuid::find(&bytes);
        OutgoingBody { bytes, uuid_at }
    }

    /// The body as the client sent it, untouched: no Anthropic tool-block
    /// repair and no UUID scan, for providers with `rewrites_body == false`
    /// such as Codex.
    #[must_use]
    pub fn raw(body: Bytes) -> OutgoingBody {
        OutgoingBody {
            bytes: body,
            uuid_at: None,
        }
    }

    /// The body after the repair, before any account's UUID is spliced in.
    #[must_use]
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// A request made ready for one account. Its `Debug` shows the headers'
/// names and the body's length: the values hold the account's bearer and the
/// client's cookie.
pub struct Upstream {
    headers: HeaderMap,
    body: UpstreamBody,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("headers", &HeaderNames(&self.headers))
            .field("body", &self.body)
            .finish()
    }
}

impl Upstream {
    /// The headers to send.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The headers and the body, to build the request from.
    #[must_use]
    pub fn into_parts(self) -> (HeaderMap, UpstreamBody) {
        (self.headers, self.body)
    }

    /// Applies per-account request rewrites (`content.<block>`,
    /// `cache_control.<subfield>`, `model_map`, top-level
    /// `strip_request_fields`) after tool-pair repair and UUID splicing,
    /// refreshing `content-length` when the body changes.
    pub fn apply_rewrite(
        &mut self,
        provider: tug_domain::Provider,
        target: &str,
        content_type: Option<&str>,
        config: &crate::rewrite::RewriteConfig<'_>,
    ) {
        if config.is_empty() || self.body.is_empty() {
            return;
        }
        let flat = self.body.flatten();
        let orig_ptr = flat.as_ptr();
        let orig_len = flat.len();
        let rewritten = crate::rewrite::rewrite_body(provider, flat, target, content_type, config);
        if rewritten.as_ptr() == orig_ptr && rewritten.len() == orig_len {
            return;
        }
        let len = rewritten.len();
        self.body = UpstreamBody {
            head: rewritten,
            uuid: Bytes::new(),
            tail: Bytes::new(),
        };
        self.headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
}

/// The body to send: the client's bytes up to the account UUID, the serving
/// account's UUID, and the bytes after it. Each part shares the client's
/// buffer, so no part of the body is copied. Its `Debug` shows each part's
/// length.
#[derive(Clone, Default)]
pub struct UpstreamBody {
    head: Bytes,
    uuid: Bytes,
    tail: Bytes,
}

impl fmt::Debug for UpstreamBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamBody")
            .field("head", &self.head.len())
            .field("uuid", &self.uuid.len())
            .field("tail", &self.tail.len())
            .finish()
    }
}

/// A header map's names, each once, in order: what `Debug` may show of it.
struct HeaderNames<'h>(&'h HeaderMap);

impl fmt::Debug for HeaderNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl UpstreamBody {
    /// The body's length in bytes, which `content-length` states.
    #[must_use]
    pub fn len(&self) -> usize {
        self.head.len() + self.uuid.len() + self.tail.len()
    }

    /// Whether the body is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The parts in order, the empty ones left out: one for a body with no
    /// UUID to change, three for one with.
    pub fn into_chunks(self) -> impl Iterator<Item = Bytes> {
        [self.head, self.uuid, self.tail]
            .into_iter()
            .filter(|chunk| !chunk.is_empty())
    }

    /// Concatenates the body parts into one contiguous `Bytes` buffer (zero
    /// copy when only one part is non-empty).
    #[must_use]
    pub fn flatten(&self) -> Bytes {
        if self.uuid.is_empty() && self.tail.is_empty() {
            return self.head.clone();
        }
        let mut out = bytes::BytesMut::with_capacity(self.len());
        out.extend_from_slice(&self.head);
        out.extend_from_slice(&self.uuid);
        out.extend_from_slice(&self.tail);
        out.freeze()
    }
}

/// The request to send for the serving account: the client's `headers` with the
/// hop-by-hop ones (including `Connection`-nominated headers per RFC 9110
/// section 7.6.1, except mandatory request headers), both credential headers,
/// `accept-encoding`, and `cookie` (unless `policy.forward_cookies`) dropped,
/// the account's bearer put in, and `content-length` stating the body sent. A
/// `GET` or `HEAD` goes with no body. The connector sets `host` from the
/// upstream address.
///
/// `accept-encoding` is dropped so the provider answers uncompressed and the
/// relay can inspect stream usage. When `account` carries a 36-character UUID,
/// it replaces the 36-byte account UUID inside `metadata.user_id` (escaped
/// JSON or legacy flat format) so the body matches the injected token. A UUID
/// of another length leaves the body untouched. The remaining bytes share the
/// client's buffer without copying.
#[must_use]
pub fn prepare(
    method: &Method,
    headers: &HeaderMap,
    body: &OutgoingBody,
    token: &AccessToken,
    account: Option<&AccountUuid>,
    policy: WirePolicy,
) -> Upstream {
    build_upstream(method, headers, body, policy, None, account, |up| {
        up.insert(AUTHORIZATION, token.bearer().clone());
    })
}

/// The request to send for an Anthropic API-key account: drops hop-by-hop
/// headers, client `authorization` and `x-api-key`, `accept-encoding`,
/// `content-length`, and `cookie` (unless `policy.forward_cookies`), injects
/// `x-api-key: <key>` (never `Authorization: Bearer`), and skips
/// `metadata.user_id` UUID rewriting.
#[must_use]
pub fn prepare_api_key(
    method: &Method,
    headers: &HeaderMap,
    body: &OutgoingBody,
    key: &AccessToken,
    policy: WirePolicy,
) -> Upstream {
    build_upstream(method, headers, body, policy, None, None, |up| {
        if let Some(value) = key.raw_header_value() {
            up.insert(X_API_KEY, value);
        }
    })
}

/// The request to send for a pooled Codex account: drops hop-by-hop headers,
/// client credentials, any client `chatgpt-account-id`, `accept-encoding`,
/// `content-length`, and `cookie` (unless `policy.forward_cookies`), injects
/// `authorization: Bearer <token>` and `chatgpt-account-id` (when known), and
/// forwards the body untouched with no UUID rewrite.
#[must_use]
pub fn prepare_codex(
    method: &Method,
    headers: &HeaderMap,
    body: &OutgoingBody,
    token: &AccessToken,
    account: Option<&AccountUuid>,
    policy: WirePolicy,
) -> Upstream {
    build_upstream(
        method,
        headers,
        body,
        policy,
        Some(&CHATGPT_ACCOUNT_ID),
        None,
        |up| {
            up.insert(AUTHORIZATION, token.bearer().clone());
            if let Some(account_id) = account
                && let Ok(val) = HeaderValue::from_str(account_id.as_str())
            {
                up.insert(CHATGPT_ACCOUNT_ID, val);
            }
        },
    )
}

fn build_upstream(
    method: &Method,
    headers: &HeaderMap,
    body: &OutgoingBody,
    policy: WirePolicy,
    extra_drop: Option<&HeaderName>,
    splice_account: Option<&AccountUuid>,
    inject_auth: impl FnOnce(&mut HeaderMap),
) -> Upstream {
    let nominated = nominated_connection_headers(headers);
    let mut up = HeaderMap::with_capacity(headers.len() + 3);
    for (name, value) in headers {
        if !drop_pooled_request_header(name, &nominated, policy) && extra_drop != Some(name) {
            up.append(name, copied(name, value));
        }
    }
    inject_auth(&mut up);
    if method == Method::GET || method == Method::HEAD {
        return Upstream {
            headers: up,
            body: UpstreamBody::default(),
        };
    }
    let body = splice(body, splice_account);
    up.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
    Upstream { headers: up, body }
}

fn drop_pooled_request_header(
    name: &HeaderName,
    nominated: &[HeaderName],
    policy: WirePolicy,
) -> bool {
    if HOP_BY_HOP.contains(name)
        || is_nominated_hop(nominated, name, &PROTECTED_REQUEST_HEADERS)
        || CLIENT_CREDENTIALS.contains(name)
        || name == ACCEPT_ENCODING
        || name == CONTENT_LENGTH
    {
        return true;
    }
    !policy.forward_cookies() && name == COOKIE
}

fn splice(body: &OutgoingBody, account: Option<&AccountUuid>) -> UpstreamBody {
    let whole = UpstreamBody {
        head: body.bytes.clone(),
        ..UpstreamBody::default()
    };
    let (Some(at), Some(account)) = (body.uuid_at, account) else {
        return whole;
    };
    let uuid = account.as_str().as_bytes();
    if uuid.len() != uuid::UUID_LEN {
        return whole;
    }
    // A body cut short inside the UUID has only its last bytes replaced.
    let end = (at + uuid::UUID_LEN).min(body.bytes.len());
    let new = uuid.get(..end - at).unwrap_or_default();
    if body.bytes.get(at..end) == Some(new) {
        return whole;
    }
    UpstreamBody {
        head: body.bytes.slice(..at),
        uuid: Bytes::copy_from_slice(new),
        tail: body.bytes.slice(end..),
    }
}

/// The headers of a request that goes up on the client's own credential: all of
/// the client's but the hop-by-hop ones (including `Connection`-nominated
/// headers except mandatory request headers), `accept-encoding` and
/// `x-api-key`, which is how the client signed in to the proxy. Its
/// `authorization` and cookies stay.
#[must_use]
pub fn client_headers(headers: &HeaderMap) -> HeaderMap {
    let nominated = nominated_connection_headers(headers);
    let mut up = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let dropped = HOP_BY_HOP.contains(name)
            || is_nominated_hop(&nominated, name, &PROTECTED_REQUEST_HEADERS)
            || name == ACCEPT_ENCODING
            || name == X_API_KEY;
        if !dropped {
            up.append(name, copied(name, value));
        }
    }
    up
}

/// The headers of a WebSocket upgrade request relayed on the client's own
/// credential: preserves `upgrade`, `sec-websocket-*` and the client's
/// `authorization`, normalizes `connection` to `upgrade` when `upgrade` is
/// present, and strips `host`, non-upgrade hop-by-hop headers, `x-api-key`,
/// `proxy-authorization`, `proxy-connection`, upstream correlation copies,
/// and non-protected `Connection`-nominated headers.
#[must_use]
pub fn upgrade_request_headers(headers: &HeaderMap) -> HeaderMap {
    let nominated = nominated_connection_headers(headers);
    let mut up = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let nominated_hop = !is_websocket_header(name)
            && is_nominated_hop(&nominated, name, &UPGRADE_REQUEST_PROTECTED);
        if !UPGRADE_REQUEST_DROPPED.contains(name) && !nominated_hop {
            up.append(name, copied(name, value));
        }
    }
    if up.contains_key(UPGRADE) {
        up.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    }
    up
}

/// The headers of a WebSocket upgrade reply (101 Switching Protocols) relayed
/// back to the client: preserves `upgrade` and `sec-websocket-*`, normalizes
/// `connection` to `upgrade` when `upgrade` is present, and strips
/// `content-length`, non-upgrade connection-specific headers, proxy auth,
/// upstream correlation copies, and non-protected `Connection`-nominated
/// headers.
#[must_use]
pub fn upgrade_reply_headers(headers: &HeaderMap) -> HeaderMap {
    upgrade_reply_headers_with(headers, false)
}

/// Like [`upgrade_reply_headers`], also stripping overage and upgrade-path
/// rate-limit headers when `strip_overage` is `true`.
#[must_use]
pub fn upgrade_reply_headers_with(headers: &HeaderMap, strip_overage: bool) -> HeaderMap {
    let nominated = nominated_connection_headers(headers);
    let mut down = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let nominated_hop = !is_websocket_header(name)
            && is_nominated_hop(&nominated, name, &UPGRADE_REPLY_PROTECTED);
        let overage = strip_overage && is_overage_header(name);
        if !UPGRADE_REPLY_DROPPED.contains(name) && !nominated_hop && !overage {
            down.append(name, copied(name, value));
        }
    }
    if down.contains_key(UPGRADE) {
        down.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    }
    down
}

/// Sanitizes a client's Codex WebSocket upgrade headers into a reusable
/// template for initial and failover upstream handshakes.
///
/// Drops client credentials, `chatgpt-account-id`, `x-codex-turn-state`,
/// `sec-websocket-*`, hop-by-hop headers, `content-length`, and any configured
/// usage-dimension headers in `strip_headers`.
#[must_use]
pub fn codex_ws_template_headers(headers: &HeaderMap, strip_headers: &[HeaderName]) -> HeaderMap {
    let nominated = nominated_connection_headers(headers);
    let mut template = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let drop_specific = UPGRADE_REQUEST_DROPPED.contains(name)
            || CLIENT_CREDENTIALS.contains(name)
            || *name == CHATGPT_ACCOUNT_ID
            || *name == X_CODEX_TURN_STATE
            || *name == CONTENT_LENGTH
            || *name == UPGRADE
            || is_websocket_header(name)
            || strip_headers.contains(name);
        let nominated_hop = is_nominated_hop(&nominated, name, &UPGRADE_REQUEST_PROTECTED);
        if !drop_specific && !nominated_hop {
            template.append(name, copied(name, value));
        }
    }
    template
}

/// Builds upstream HTTP/1.1 WebSocket upgrade headers for a pooled Codex
/// account from a sanitized `template` produced by [`codex_ws_template_headers`].
///
/// Injects pooled `authorization`, optional `chatgpt-account-id`, `upgrade:
/// websocket`, `connection: upgrade`, `sec-websocket-version: 13`, and a fresh
/// `sec-websocket-key`. Omits `sec-websocket-extensions` so frames stay
/// uncompressed UTF-8 JSON.
#[must_use]
pub fn prepare_codex_ws_upgrade(
    template: &HeaderMap,
    token: &AccessToken,
    account_id: Option<&str>,
    ws_key: &str,
    policy: WirePolicy,
) -> HeaderMap {
    let mut up = HeaderMap::with_capacity(template.len() + 6);
    for (name, value) in template {
        if *name == COOKIE && !policy.forward_cookies {
            continue;
        }
        up.append(name, copied(name, value));
    }
    up.insert(AUTHORIZATION, token.bearer().clone());
    if let Some(id) = account_id.and_then(|raw| HeaderValue::from_str(raw).ok()) {
        up.insert(CHATGPT_ACCOUNT_ID, id);
    }
    up.insert(UPGRADE, HeaderValue::from_static("websocket"));
    up.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    up.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    if let Ok(key) = HeaderValue::from_str(ws_key) {
        up.insert(SEC_WEBSOCKET_KEY, key);
    }
    up
}

/// Builds the downstream `101 Switching Protocols` headers for a pooled Codex
/// WebSocket client from upstream's handshake response headers.
///
/// Replaces `sec-websocket-accept` with `client_accept_key` (derived from the
/// client's own `sec-websocket-key`) and strips `sec-websocket-extensions`
/// because Tug negotiates uncompressed framing.
#[must_use]
pub fn prepare_codex_ws_reply_headers(
    upstream_headers: &HeaderMap,
    client_accept_key: &str,
    strip_overage: bool,
) -> HeaderMap {
    let mut down = upgrade_reply_headers_with(upstream_headers, strip_overage);
    down.remove(SEC_WEBSOCKET_EXTENSIONS);
    down.insert(UPGRADE, HeaderValue::from_static("websocket"));
    down.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    if let Ok(accept) = HeaderValue::from_str(client_accept_key) {
        down.insert(SEC_WEBSOCKET_ACCEPT, accept);
    }
    down
}

/// The headers of the client's own token refresh: its `content-type`, `accept`
/// and `user-agent`, or `application/json`, `application/json` and `node` in
/// their place, and nothing else. The refresh token is in the body, so the
/// request needs no credential. `content-length` states `body_len` when the
/// body is not empty.
#[must_use]
pub fn client_refresh_headers(headers: &HeaderMap, body_len: usize) -> HeaderMap {
    let defaults = [
        (CONTENT_TYPE, "application/json"),
        (ACCEPT, "application/json"),
        (USER_AGENT, "node"),
    ];
    let mut up = HeaderMap::with_capacity(defaults.len() + 1);
    for (name, default) in defaults {
        let mut sent = headers.get_all(&name).iter().peekable();
        if sent.peek().is_none() {
            up.insert(name, HeaderValue::from_static(default));
        } else {
            for value in sent {
                up.append(&name, value.clone());
            }
        }
    }
    if body_len > 0 {
        up.insert(CONTENT_LENGTH, HeaderValue::from(body_len));
    }
    up
}

/// The head of a reply on its way to the client. Its `Debug` shows the
/// headers' names: a value can be a cookie the provider sets.
#[derive(Clone)]
pub struct ReplyHead {
    headers: HeaderMap,
    stream: bool,
}

impl fmt::Debug for ReplyHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyHead")
            .field("headers", &HeaderNames(&self.headers))
            .field("stream", &self.stream)
            .finish()
    }
}

impl ReplyHead {
    /// The headers to send to the client.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The headers, to build the reply from.
    #[must_use]
    pub fn into_headers(self) -> HeaderMap {
        self.headers
    }

    /// Whether the body is an event stream, to be relayed chunk by chunk.
    #[must_use]
    pub fn is_stream(&self) -> bool {
        self.stream
    }

    /// Applies [`apply_pool_quota_headers`] to the client-bound reply headers.
    pub fn apply_pool_quota(&mut self, pool: &tug_domain::PoolQuotaReadings) {
        apply_pool_quota_headers(&mut self.headers, pool);
    }

    /// Synthesizes `anthropic-ratelimit-unified-*` headers from probed
    /// third-party backend windows when `proxy.synthesize_quota_headers` is
    /// enabled and the upstream reply carries no unified rate-limit headers of
    /// its own.
    pub fn apply_synthesized_quota(
        &mut self,
        windows: &crate::backend_quota::BackendQuotaWindows,
        now_ms: i64,
    ) {
        let already_present = self
            .headers
            .keys()
            .any(|name| name.as_str().starts_with("anthropic-ratelimit-unified-"));
        if already_present {
            return;
        }
        for (name, value) in crate::backend_quota::backend_quota_headers(windows, now_ms) {
            if let Ok(hv) = HeaderValue::from_str(&value) {
                self.headers.insert(HeaderName::from_static(name), hv);
            }
        }
    }
}

/// Builds the client-bound reply head for a response with `status` and
/// `headers`, filtered under `policy`.
///
/// Drops connection-specific headers, `Connection`-nominated headers (except
/// protected reply headers), `content-length` (reframed by the relay), any
/// upstream [`CORRELATION_HEADER`], and privacy-sensitive headers disabled by
/// `policy` (`set-cookie`, `anthropic-ratelimit-unified-overage-*`,
/// `anthropic-ratelimit-unified-upgrade-paths`, and
/// `anthropic-organization-id`). All other headers, including core rate-limit
/// headers, pass through. A response below `400` with no `content-type` for a
/// streaming request (`asked_stream == true`) is treated as `text/event-stream`.
///
/// Client-credential paths call this with `asked_stream = false` and
/// [`WirePolicy::client_credential`].
///
/// `content-encoding` is preserved because the proxy relays upstream bytes
/// without transparent decompression (and requests drop `accept-encoding`, so
/// upstream replies are normally uncompressed).
#[must_use]
pub fn reply_head(
    status: StatusCode,
    headers: &HeaderMap,
    asked_stream: bool,
    policy: WirePolicy,
) -> ReplyHead {
    let nominated = nominated_connection_headers(headers);
    let mut down = HeaderMap::with_capacity(headers.len() + 1);
    for (name, value) in headers {
        if !drop_reply_header(name, &nominated, policy) {
            down.append(name, copied(name, value));
        }
    }
    let named = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .any(|value| !value.as_bytes().is_empty());
    let assumed = !named && status.as_u16() < 400 && asked_stream;
    if assumed {
        down.insert(CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM));
    }
    let stream = assumed
        || headers
            .get_all(CONTENT_TYPE)
            .iter()
            .any(|value| String::from_utf8_lossy(value.as_bytes()).contains(EVENT_STREAM));
    ReplyHead {
        headers: down,
        stream,
    }
}

fn drop_reply_header(name: &HeaderName, nominated: &[HeaderName], policy: WirePolicy) -> bool {
    if CONNECTION_SPECIFIC.contains(name)
        || is_nominated_hop(nominated, name, &PROTECTED_REPLY_HEADERS)
        || name == CONTENT_LENGTH
        || name == CORRELATION_HEADER
    {
        return true;
    }
    let cookie = !policy.forward_cookies() && name == SET_COOKIE;
    let overage = policy.strip_overage_headers() && is_overage_header(name);
    let org = policy.strip_org_header() && name == ORGANIZATION_ID_HEADER;
    cookie || overage || org
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "4c39e915-eb47-450d-9bf4-4cbbcd049a08";
    const NEW: &str = "11111111-2222-3333-4444-555555555555";

    fn map(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.append(name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    fn names(headers: &HeaderMap) -> Vec<String> {
        let mut names: Vec<String> = headers.keys().map(ToString::to_string).collect();
        names.sort();
        names
    }

    fn token() -> AccessToken {
        AccessToken::new("account-token").unwrap()
    }

    fn joined(body: UpstreamBody) -> Vec<u8> {
        body.into_chunks()
            .flat_map(|chunk| chunk.to_vec())
            .collect()
    }

    fn client() -> HeaderMap {
        map(&[
            ("host", "api.anthropic.com"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("te", "trailers"),
            ("trailer", "x"),
            ("upgrade", "h2c"),
            ("proxy-authorization", "Basic x"),
            ("proxy-authenticate", "Basic"),
            ("proxy-connection", "keep-alive"),
            ("authorization", "Bearer client-own-token"),
            ("x-api-key", "proxy-key"),
            ("accept-encoding", "gzip, br"),
            ("content-length", "999"),
            ("content-type", "application/json"),
            ("user-agent", "claude-cli/2.1.332"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "a"),
            ("anthropic-beta", "b"),
            ("x-request-id", "req-1"),
            ("x-claude-code-session-id", "s"),
            ("x-stainless-lang", "js"),
        ])
    }

    #[test]
    fn a_pooled_request_keeps_the_clients_headers_but_its_credentials_and_hops() {
        // An OAuth account replaces the client bearer, drops `x-api-key`, and
        // strips hop-by-hop headers.
        let body = OutgoingBody::new("/v1/messages", &client(), Bytes::from_static(b"{}"));
        let up = prepare(
            &Method::POST,
            &client(),
            &body,
            &token(),
            None,
            WirePolicy::default(),
        );
        assert_eq!(
            names(up.headers()),
            [
                "anthropic-beta",
                "anthropic-version",
                "authorization",
                "content-length",
                "content-type",
                "user-agent",
                "x-claude-code-session-id",
                "x-request-id",
                "x-stainless-lang",
            ]
        );
        assert_eq!(up.headers()["authorization"], "Bearer account-token");
        assert!(up.headers()["authorization"].is_sensitive());
        assert_eq!(up.headers()["content-length"], "2");
        assert_eq!(up.headers().get_all("anthropic-beta").iter().count(), 2);
        assert_eq!(up.headers()["x-request-id"], "req-1");
    }

    #[test]
    fn a_get_goes_with_no_body_and_no_length() {
        let body = OutgoingBody::new(
            "/api/claude_code/metrics",
            &HeaderMap::new(),
            Bytes::from_static(b"x"),
        );
        let up = prepare(
            &Method::GET,
            &client(),
            &body,
            &token(),
            None,
            WirePolicy::default(),
        );
        assert!(up.headers().get("content-length").is_none());
        let (_, body) = up.into_parts();
        assert!(body.is_empty());
    }

    #[test]
    fn the_account_uuid_is_spliced_in_and_the_rest_is_the_clients_buffer() {
        // "patches account_uuid inside metadata.user_id (escaped) same-length".
        let raw = format!(
            r#"{{"model":"claude","metadata":{{"user_id":"{{\"device_id\":\"abc\",\"account_uuid\":\"{OLD}\",\"x\":1}}"}}}}"#
        );
        let client_body = Bytes::from(raw.clone());
        let body = OutgoingBody::new("/v1/messages", &HeaderMap::new(), client_body.clone());
        let account = AccountUuid::try_from(NEW).unwrap();
        let up = prepare(
            &Method::POST,
            &HeaderMap::new(),
            &body,
            &token(),
            Some(&account),
            WirePolicy::default(),
        );
        let (headers, sent) = up.into_parts();
        assert_eq!(headers["content-length"], raw.len().to_string().as_str());
        let chunks: Vec<Bytes> = sent.clone().into_chunks().collect();
        assert_eq!(chunks.len(), 3);
        // The head and tail point into the client's buffer: nothing copied.
        assert_eq!(chunks[0].as_ptr(), client_body.as_ptr());
        let bytes = joined(sent);
        assert_eq!(bytes, raw.replace(OLD, NEW).into_bytes());
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let inner: serde_json::Value =
            serde_json::from_str(parsed["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(inner["account_uuid"], NEW);
        assert_eq!(inner["device_id"], "abc");
    }

    #[test]
    fn no_splice_when_the_uuid_is_already_the_accounts_or_has_another_length() {
        // "no-op when already the target / no user_id / bad uuid length".
        let raw = format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{NEW}\"}}"}}}}"#);
        let body = OutgoingBody::new("/v1/messages", &HeaderMap::new(), Bytes::from(raw.clone()));
        let same = AccountUuid::try_from(NEW).unwrap();
        let sent = prepare(
            &Method::POST,
            &HeaderMap::new(),
            &body,
            &token(),
            Some(&same),
            WirePolicy::default(),
        )
        .into_parts()
        .1;
        assert_eq!(sent.into_chunks().count(), 1);
        let short = AccountUuid::try_from("account-ada").unwrap();
        let sent = prepare(
            &Method::POST,
            &HeaderMap::new(),
            &body,
            &token(),
            Some(&short),
            WirePolicy::default(),
        )
        .into_parts()
        .1;
        assert_eq!(joined(sent), raw.into_bytes());
    }

    #[test]
    fn the_uuid_is_spliced_in_only_over_a_uuid() {
        // Splicing only replaces a validated 36-byte UUID so malformed or
        // truncated values cannot corrupt adjacent JSON or smuggle fields.
        let account = AccountUuid::try_from(NEW).unwrap();
        let sent = |raw: &str| {
            let body = OutgoingBody::new(
                "/v1/messages",
                &HeaderMap::new(),
                Bytes::from(raw.to_owned()),
            );
            joined(
                prepare(
                    &Method::POST,
                    &HeaderMap::new(),
                    &body,
                    &token(),
                    Some(&account),
                    WirePolicy::default(),
                )
                .into_parts()
                .1,
            )
        };
        for raw in [
            r#"{"metadata":{"user_id":"account_uuid\":\""},"model":"claude-haiku-4-5","p":"PPPPPPP"},"model":"claude-fable-5","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"abc\"}"},"model":"claude-opus-5-5","messages":[{"role":"user","content":"hello there, this is message text"}]}"#,
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"\",\"session_id\":\"0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b\"}"}}"#,
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a0\"}"}}"#,
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"4c39e915eb47-450d-9bf4-4cbbcd049a08x\"}"}}"#,
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a0g\"}"}}"#,
        ] {
            assert_eq!(sent(raw), raw.as_bytes(), "{raw}");
        }
        // A UUID in either case is replaced, and the body stays the JSON it was.
        let upper = format!(
            r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{}\"}}"}}}}"#,
            OLD.to_uppercase()
        );
        let out = sent(&upper);
        assert_eq!(out, upper.replace(&OLD.to_uppercase(), NEW).into_bytes());
        serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    }

    #[test]
    fn a_continue_after_a_tool_call_goes_up_byte_for_byte() {
        // A thread continue after a tool call is forwarded byte for byte.
        let raw = r#"{"model":"claude","thread":{"type":"continue","previous_message_id":"msg_prev"},"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_thread","content":"done"}]},{"role":"system","content":[{"type":"text","text":"a mid-conversation reminder"}]}],"max_tokens":100}"#;
        let headers = map(&[("content-type", "application/json")]);
        let body = OutgoingBody::new(
            "/v1/messages?beta=true",
            &headers,
            Bytes::from_static(raw.as_bytes()),
        );
        let sent = prepare(
            &Method::POST,
            &headers,
            &body,
            &token(),
            None,
            WirePolicy::default(),
        )
        .into_parts()
        .1;
        assert_eq!(joined(sent), raw.as_bytes());
    }

    #[test]
    fn the_clients_own_paths_keep_its_bearer_and_drop_the_proxy_key() {
        // Client-credential paths preserve the client bearer and strip hop
        // headers and `x-api-key`.
        let up = client_headers(&client());
        assert_eq!(up["authorization"], "Bearer client-own-token");
        for gone in [
            "x-api-key",
            "accept-encoding",
            "host",
            "connection",
            "te",
            "proxy-authorization",
            "proxy-connection",
        ] {
            assert!(up.get(gone).is_none(), "{gone}");
        }
        assert_eq!(up["content-length"], "999");
    }

    #[test]
    fn the_clients_refresh_goes_with_three_headers_or_their_defaults() {
        let up = client_refresh_headers(&client(), 42);
        assert_eq!(
            names(&up),
            ["accept", "content-length", "content-type", "user-agent"]
        );
        assert_eq!(up["accept"], "application/json");
        assert_eq!(up["content-type"], "application/json");
        assert_eq!(up["user-agent"], "claude-cli/2.1.332");
        let bare = client_refresh_headers(&HeaderMap::new(), 0);
        assert_eq!(bare["user-agent"], "node");
        assert!(bare.get("content-length").is_none());
    }

    #[test]
    fn the_hop_headers_length_and_correlation_copy_of_a_reply_are_dropped() {
        // Hop-by-hop headers, `content-length`, and upstream correlation
        // copies are stripped on the reply head.
        let upstream = map(&[
            ("content-type", "text/event-stream; charset=utf-8"),
            ("transfer-encoding", "chunked"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("cache-control", "no-cache"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("request-id", "req_1"),
            ("x-request-id", "abc"),
            ("x-tug-request-id", "upstream-copy"),
            ("content-length", "10"),
            ("proxy-connection", "x"),
            ("http2-settings", "x"),
            ("upgrade", "x"),
            ("te", "x"),
            ("trailer", "x"),
            ("content-encoding", "identity"),
        ]);
        let head = reply_head(StatusCode::OK, &upstream, true, WirePolicy::default());
        assert!(head.is_stream());
        assert_eq!(
            names(head.headers()),
            [
                "anthropic-ratelimit-unified-5h-status",
                "cache-control",
                "content-encoding",
                "content-type",
                "request-id",
                "x-request-id",
            ]
        );
    }

    #[test]
    fn a_headerless_success_to_a_stream_request_is_a_stream() {
        let policy = WirePolicy::default();
        let head = reply_head(StatusCode::OK, &HeaderMap::new(), true, policy);
        assert!(head.is_stream());
        assert_eq!(head.headers()["content-type"], "text/event-stream");
        assert!(!reply_head(StatusCode::OK, &HeaderMap::new(), false, policy).is_stream());
        assert!(!reply_head(StatusCode::BAD_REQUEST, &HeaderMap::new(), true, policy).is_stream());
        let json = map(&[("content-type", "application/json")]);
        assert!(!reply_head(StatusCode::OK, &json, true, policy).is_stream());
    }

    #[test]
    fn wire_policy_controls_request_cookies() {
        assert_eq!(WirePolicy::default(), WirePolicy::pooled(false, true, true));
        assert_eq!(
            WirePolicy::client_credential(),
            WirePolicy::pooled(true, false, false)
        );
        let req = map(&[
            ("content-type", "application/json"),
            ("cookie", "sessionKey=secret-cookie"),
        ]);
        let body = OutgoingBody::new("/v1/messages", &req, Bytes::from_static(b"{}"));
        let stripped = prepare(
            &Method::POST,
            &req,
            &body,
            &token(),
            None,
            WirePolicy::default(),
        );
        assert!(stripped.headers().get("cookie").is_none());

        let forwarded = prepare(
            &Method::POST,
            &req,
            &body,
            &token(),
            None,
            WirePolicy::pooled(true, true, true),
        );
        assert_eq!(forwarded.headers()["cookie"], "sessionKey=secret-cookie");
        assert!(forwarded.headers()["cookie"].is_sensitive());
    }

    #[test]
    fn wire_policy_controls_reply_cookies_overage_and_org_headers() {
        let mut upstream = map(&[
            ("content-type", "text/event-stream"),
            ("set-cookie", "__cf_bm=abc"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
            (
                "anthropic-ratelimit-unified-overage-disabled-reason",
                "out_of_credits",
            ),
            ("anthropic-ratelimit-unified-upgrade-paths", "max_20x"),
            ("anthropic-organization-id", "org-123"),
        ]);
        // Mixed-case header names normalize via HeaderName and must also strip.
        upstream.append(
            HeaderName::from_bytes(b"Anthropic-Ratelimit-Unified-Overage-Reset").unwrap(),
            HeaderValue::from_static("1800000000"),
        );

        let cases: [(WirePolicy, &[&str]); 4] = [
            (
                WirePolicy::default(),
                &["anthropic-ratelimit-unified-5h-status", "content-type"],
            ),
            (
                WirePolicy::client_credential(),
                &[
                    "anthropic-organization-id",
                    "anthropic-ratelimit-unified-5h-status",
                    "anthropic-ratelimit-unified-overage-disabled-reason",
                    "anthropic-ratelimit-unified-overage-reset",
                    "anthropic-ratelimit-unified-overage-status",
                    "anthropic-ratelimit-unified-upgrade-paths",
                    "content-type",
                    "set-cookie",
                ],
            ),
            (
                WirePolicy::pooled(false, true, false),
                &[
                    "anthropic-organization-id",
                    "anthropic-ratelimit-unified-5h-status",
                    "content-type",
                ],
            ),
            (
                WirePolicy::pooled(false, false, true),
                &[
                    "anthropic-ratelimit-unified-5h-status",
                    "anthropic-ratelimit-unified-overage-disabled-reason",
                    "anthropic-ratelimit-unified-overage-reset",
                    "anthropic-ratelimit-unified-overage-status",
                    "anthropic-ratelimit-unified-upgrade-paths",
                    "content-type",
                ],
            ),
        ];
        for (policy, want) in cases {
            let head = reply_head(StatusCode::OK, &upstream, true, policy);
            assert_eq!(names(head.headers()), want, "{policy:?}");
        }
        let client_cred = reply_head(
            StatusCode::OK,
            &upstream,
            true,
            WirePolicy::client_credential(),
        );
        assert!(client_cred.headers()["set-cookie"].is_sensitive());
    }

    #[test]
    fn connection_nominated_request_headers_strip_except_mandatory() {
        // RFC 9110 section 7.6.1: Connection-nominated hop headers drop across
        // prepare, client_headers and strip_nominated_hop_headers.
        let req = map(&[
            (
                "connection",
                "keep-alive, X-Custom-Hop, , authorization, content-length, content-type, host",
            ),
            ("connection", "x-second-hop"),
            ("host", "api.anthropic.com"),
            ("authorization", "Bearer client-own"),
            ("content-length", "2"),
            ("content-type", "application/json"),
            ("x-custom-hop", "drop-1"),
            ("x-second-hop", "drop-2"),
            ("x-keep-me", "stay"),
        ]);
        let body = OutgoingBody::new("/v1/messages", &req, Bytes::from_static(b"{}"));
        let pooled = prepare(
            &Method::POST,
            &req,
            &body,
            &token(),
            None,
            WirePolicy::default(),
        );
        assert_eq!(
            names(pooled.headers()),
            [
                "authorization",
                "content-length",
                "content-type",
                "x-keep-me"
            ]
        );
        assert_eq!(pooled.headers()["authorization"], "Bearer account-token");

        let cli = client_headers(&req);
        assert_eq!(
            names(&cli),
            [
                "authorization",
                "content-length",
                "content-type",
                "x-keep-me"
            ]
        );
        assert_eq!(cli["authorization"], "Bearer client-own");

        let mut raw_req = req.clone();
        strip_nominated_hop_headers(&mut raw_req, &PROTECTED_REQUEST_HEADERS);
        assert_eq!(
            names(&raw_req),
            [
                "authorization",
                "connection",
                "content-length",
                "content-type",
                "host",
                "x-keep-me",
            ]
        );
    }

    #[test]
    fn connection_nominated_reply_headers_strip_except_mandatory() {
        let reply = map(&[
            (
                "connection",
                "X-Upstream-Hop, content-type, content-encoding, x-tug-request-id",
            ),
            ("content-type", "text/event-stream"),
            ("content-encoding", "gzip"),
            ("x-tug-request-id", "spoofed"),
            ("x-upstream-hop", "drop"),
            ("x-reply-keep", "stay"),
        ]);
        let head = reply_head(StatusCode::OK, &reply, true, WirePolicy::default());
        assert_eq!(
            names(head.headers()),
            ["content-encoding", "content-type", "x-reply-keep"]
        );

        let mut raw_reply = reply.clone();
        strip_nominated_hop_headers(&mut raw_reply, &PROTECTED_REPLY_HEADERS);
        assert_eq!(
            names(&raw_reply),
            [
                "connection",
                "content-encoding",
                "content-type",
                "x-reply-keep",
                "x-tug-request-id",
            ]
        );
    }

    #[test]
    fn upgrade_request_headers_preserve_handshake_and_strip_proxy_headers() {
        let mut req = map(&[
            ("host", "api.anthropic.com"),
            (
                "connection",
                "keep-alive, Upgrade, x-custom-hop, sec-websocket-key",
            ),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "anthropic-v1"),
            ("authorization", "Bearer client-ws-token"),
            ("cookie", "sessionKey=ws-cookie"),
            ("x-api-key", "proxy-key"),
            ("proxy-authorization", "Basic x"),
            ("proxy-authenticate", "Basic"),
            ("proxy-connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("te", "trailers"),
            ("trailer", "x"),
            ("http2-settings", "abc"),
            ("x-tug-request-id", "spoof-1"),
            ("x-custom-hop", "drop"),
            ("origin", "https://claude.ai"),
        ]);
        req.append(CONNECTION, HeaderValue::from_static("close"));
        let up = upgrade_request_headers(&req);
        assert_eq!(
            names(&up),
            [
                "authorization",
                "connection",
                "cookie",
                "origin",
                "sec-websocket-key",
                "sec-websocket-protocol",
                "sec-websocket-version",
                "upgrade",
            ]
        );
        assert_eq!(up.get_all(CONNECTION).iter().count(), 1);
        assert_eq!(up[CONNECTION], "upgrade");
        assert_eq!(up["authorization"], "Bearer client-ws-token");
        assert!(up["authorization"].is_sensitive());
        assert!(up["cookie"].is_sensitive());
        assert_eq!(up["sec-websocket-key"], "dGhlIHNhbXBsZSBub25jZQ==");
    }

    #[test]
    fn upgrade_reply_headers_preserve_handshake_and_strip_proxy_headers() {
        let mut rep = map(&[
            (
                "connection",
                "keep-alive, Upgrade, x-reply-hop, sec-websocket-accept",
            ),
            ("upgrade", "websocket"),
            ("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
            ("sec-websocket-protocol", "anthropic-v1"),
            ("set-cookie", "__cf_bm=ws"),
            ("content-length", "0"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("proxy-connection", "keep-alive"),
            ("proxy-authorization", "Basic x"),
            ("proxy-authenticate", "Basic"),
            ("te", "trailers"),
            ("trailer", "x"),
            ("http2-settings", "abc"),
            ("x-tug-request-id", "spoof-1"),
            ("x-reply-hop", "drop"),
            ("x-request-id", "req-ws-1"),
        ]);
        rep.append(CONNECTION, HeaderValue::from_static("close"));
        let down = upgrade_reply_headers(&rep);
        assert_eq!(
            names(&down),
            [
                "connection",
                "sec-websocket-accept",
                "sec-websocket-protocol",
                "set-cookie",
                "upgrade",
                "x-request-id",
            ]
        );
        assert_eq!(down.get_all(CONNECTION).iter().count(), 1);
        assert_eq!(down[CONNECTION], "upgrade");
        assert!(down["set-cookie"].is_sensitive());
        assert_eq!(down["sec-websocket-accept"], "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn strip_overage_headers_removes_overage_and_upgrade_paths_only() {
        let mut h = map(&[
            ("anthropic-ratelimit-unified-overage-status", "allowed"),
            ("anthropic-ratelimit-unified-overage-utilization", "0.42"),
            ("anthropic-ratelimit-unified-upgrade-paths", "max_20x"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.50"),
            ("content-type", "application/json"),
        ]);
        strip_overage_headers(&mut h);
        assert_eq!(
            names(&h),
            ["anthropic-ratelimit-unified-5h-utilization", "content-type"]
        );
    }

    #[test]
    fn pool_quota_headers_rewrites_measured_drops_unmeasured_and_clears_warnings() {
        let mut h = map(&[
            ("anthropic-ratelimit-unified-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-5h-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.97"),
            ("anthropic-ratelimit-unified-5h-reset", "1800000100"),
            ("anthropic-ratelimit-unified-5h-surpassed-threshold", "0.95"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.92"),
            ("anthropic-ratelimit-unified-7d-reset", "1800100000"),
            ("anthropic-ratelimit-unified-grace-period-seconds", "300"),
            ("content-type", "text/event-stream"),
        ]);
        let pool = tug_domain::PoolQuotaReadings {
            five_hour: Some(tug_domain::PoolWindowReading {
                utilization: 0.25,
                resets_at: tug_domain::Time::from_millis(1_800_005_000_000),
            }),
            weekly: None,
            fable: None,
        };
        apply_pool_quota_headers(&mut h, &pool);
        assert_eq!(h["anthropic-ratelimit-unified-status"], "allowed");
        assert_eq!(h["anthropic-ratelimit-unified-5h-status"], "allowed");
        assert_eq!(h["anthropic-ratelimit-unified-5h-utilization"], "0.25");
        assert_eq!(h["anthropic-ratelimit-unified-5h-reset"], "1800005000");
        assert!(!h.contains_key("anthropic-ratelimit-unified-5h-surpassed-threshold"));
        assert!(!h.contains_key("anthropic-ratelimit-unified-7d-utilization"));
        assert!(!h.contains_key("anthropic-ratelimit-unified-7d-reset"));
        assert!(!h.contains_key("anthropic-ratelimit-unified-grace-period-seconds"));
    }

    #[test]
    fn prepare_api_key_injects_sensitive_x_api_key_strips_bearer_and_skips_uuid_rewrite() {
        let client_headers = map(&[
            ("authorization", "Bearer client-oauth-secret"),
            ("x-api-key", "client-proxy-key"),
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
        ]);
        let raw_body = Bytes::from_static(
            br#"{"model":"claude-opus-5","metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\"}"}}"#,
        );
        let outgoing = OutgoingBody::new("/v1/messages", &client_headers, raw_body.clone());
        let key = AccessToken::new("sk-ant-api03-test-secret-key").unwrap();
        let up = prepare_api_key(
            &Method::POST,
            &client_headers,
            &outgoing,
            &key,
            WirePolicy::default(),
        );
        assert!(!up.headers().contains_key(AUTHORIZATION));
        assert_eq!(up.headers()[X_API_KEY], "sk-ant-api03-test-secret-key");
        assert!(up.headers()[X_API_KEY].is_sensitive());
        assert_eq!(up.headers()["anthropic-version"], "2023-06-01");
        let (_, body) = up.into_parts();
        let bytes: Vec<u8> = body.into_chunks().flat_map(|c| c.to_vec()).collect();
        assert_eq!(bytes, raw_body.as_ref());
    }
}
