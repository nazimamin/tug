//! Proxy and control-plane key authentication, constant-time verification,
//! loopback trust exemption, forwarding-header detection, and usage-dimension
//! header resolution.
//!
//! Raw API keys and client keys are SHA-256 hashed when the [`KeyRing`] is
//! constructed and never kept in memory or printed in logs or `Debug`.

use std::fmt;
use std::net::IpAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_PAD_INDIFFERENT;
use http::HeaderMap;
use http::header::HeaderName;
use sha2::{Digest, Sha256};
use tug_config::{ClientKeyScope, ProxyConfig};
pub use tug_providers::{API_KEY_HEADER, is_reserved_dimension_header};

/// One compiled client-key entry inside [`KeyRing`]. Holds only the SHA-256
/// digest of the secret key.
#[derive(Clone)]
pub struct ClientKeyEntry {
    /// Configured client name (`[[proxy.client_keys]].name`).
    pub name: String,
    key_hash: [u8; 32],
    /// Access scope (`Full`, `Read`, or `Inference`).
    pub scope: ClientKeyScope,
    /// Optional weekly USD spending cap in microdollars (`1e-6` USD).
    pub weekly_usd_micro: Option<u64>,
}

impl fmt::Debug for ClientKeyEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientKeyEntry")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("weekly_usd_micro", &self.weekly_usd_micro)
            .finish_non_exhaustive()
    }
}

/// One validated custom usage dimension (`[[proxy.usage_dimensions]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDimension {
    /// Dimension display name (e.g. `"project"`).
    pub name: String,
    /// Lowercased HTTP header name to read and strip upstream.
    pub header: HeaderName,
}

/// Result of authenticating a presented key against [`KeyRing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthVerdict {
    /// Neither `proxy.api_key` nor any `proxy.client_keys` is configured.
    Open,
    /// Matched the operator `proxy.api_key`.
    Operator,
    /// Matched a named `[[proxy.client_keys]]` entry.
    Client {
        /// Client name.
        name: String,
        /// Configured scope.
        scope: ClientKeyScope,
        /// Optional weekly USD cap in microdollars.
        weekly_usd_micro: Option<u64>,
    },
    /// Keys are configured and the presented key was absent or did not match.
    Denied,
}

impl AuthVerdict {
    /// True when the presented key authenticated (or auth is in open mode).
    #[must_use]
    pub fn is_ok(&self) -> bool {
        !matches!(self, AuthVerdict::Denied)
    }

    /// Named client identity when authenticated via `[[proxy.client_keys]]`.
    #[must_use]
    pub fn client_name(&self) -> Option<&str> {
        match self {
            AuthVerdict::Client { name, .. } => Some(name.as_str()),
            AuthVerdict::Open | AuthVerdict::Operator | AuthVerdict::Denied => None,
        }
    }
}

/// Result of resolving `CONNECT` proxy authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectAuth {
    /// Whether the `CONNECT` tunnel is authorized.
    pub ok: bool,
    /// Named client key if a `[[proxy.client_keys]]` entry authenticated it.
    pub client: Option<String>,
}

/// Compiled, immutable authentication ring rebuilt on start and config reload.
#[derive(Clone, Default)]
pub struct KeyRing {
    operator_hash: Option<[u8; 32]>,
    client_keys: Vec<ClientKeyEntry>,
    trust_loopback: bool,
    dimensions: Vec<ResolvedDimension>,
    dimension_headers: Vec<HeaderName>,
}

impl fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyRing")
            .field("has_operator_key", &self.operator_hash.is_some())
            .field("client_keys", &self.client_keys.len())
            .field("trust_loopback", &self.trust_loopback)
            .field("dimensions", &self.dimensions.len())
            .finish()
    }
}

impl KeyRing {
    /// Compiles a [`KeyRing`] from `proxy`, preserving the startup-only
    /// `trust_loopback` setting.
    #[must_use]
    pub fn from_proxy(proxy: &ProxyConfig, trust_loopback: bool) -> KeyRing {
        let operator_hash = proxy
            .api_key()
            .map(tug_config::ConfigSecret::as_str)
            .filter(|k| !k.is_empty())
            .map(sha256_bytes);
        let client_keys = proxy
            .client_keys()
            .iter()
            .filter(|ck| !ck.name().trim().is_empty() && !ck.key().as_str().is_empty())
            .map(|ck| ClientKeyEntry {
                name: ck.name().trim().to_owned(),
                key_hash: sha256_bytes(ck.key().as_str()),
                scope: ck.scope(),
                weekly_usd_micro: ck.weekly_usd_micro(),
            })
            .collect();

        let mut dimensions = Vec::new();
        let mut dimension_headers = Vec::new();
        for dim in proxy.usage_dimensions() {
            let header_str = dim.header().trim().to_ascii_lowercase();
            if is_reserved_dimension_header(&header_str) {
                tracing::warn!(
                    dimension = dim.name(),
                    header = %header_str,
                    "skipping usage_dimension bound to a reserved provider header"
                );
                continue;
            }
            let Ok(header) = HeaderName::from_bytes(header_str.as_bytes()) else {
                continue;
            };
            if !dimension_headers.contains(&header) {
                dimension_headers.push(header.clone());
            }
            dimensions.push(ResolvedDimension {
                name: dim.name().trim().to_owned(),
                header,
            });
        }

        KeyRing {
            operator_hash,
            client_keys,
            trust_loopback,
            dimensions,
            dimension_headers,
        }
    }

    /// True if either `proxy.api_key` or at least one `proxy.client_keys` entry
    /// is configured.
    #[must_use]
    pub fn has_keys(&self) -> bool {
        self.operator_hash.is_some() || !self.client_keys.is_empty()
    }

    /// Whether direct loopback connections without forwarding headers bypass
    /// key authentication.
    #[must_use]
    pub fn trust_loopback(&self) -> bool {
        self.trust_loopback
    }

    /// Compiled client-key entries (with secret hashes hidden).
    #[must_use]
    pub fn client_keys(&self) -> &[ClientKeyEntry] {
        &self.client_keys
    }

    /// Configured usage dimensions ready for per-request extraction.
    #[must_use]
    pub fn dimensions(&self) -> &[ResolvedDimension] {
        &self.dimensions
    }

    /// Deduplicated header names configured as usage dimensions, stripped
    /// before forwarding upstream.
    #[must_use]
    pub fn dimension_headers(&self) -> &[HeaderName] {
        &self.dimension_headers
    }

    /// Authenticates `presented` in constant time. Checks `client_keys` before
    /// `operator_key` so a shared value still attributes to its named client
    /// key.
    #[must_use]
    pub fn authenticate(&self, presented: Option<&str>) -> AuthVerdict {
        if !self.has_keys() {
            return AuthVerdict::Open;
        }
        let Some(raw) = presented.filter(|s| !s.is_empty()) else {
            return AuthVerdict::Denied;
        };
        let digest = sha256_bytes(raw);
        let mut matched_client: Option<usize> = None;
        for (idx, entry) in self.client_keys.iter().enumerate() {
            if constant_time_eq_32(&digest, &entry.key_hash) && matched_client.is_none() {
                matched_client = Some(idx);
            }
        }
        let operator_matched = self
            .operator_hash
            .is_some_and(|op| constant_time_eq_32(&digest, &op));
        if let Some(idx) = matched_client {
            let entry = &self.client_keys[idx];
            return AuthVerdict::Client {
                name: entry.name.clone(),
                scope: entry.scope,
                weekly_usd_micro: entry.weekly_usd_micro,
            };
        }
        if operator_matched {
            return AuthVerdict::Operator;
        }
        AuthVerdict::Denied
    }

    /// Returns `true` iff keys are configured and `presented` matches either a
    /// client key or the operator key. Used for stripping proxy `x-api-key` in
    /// plain HTTP forward mode and recognizing a key in `CONNECT` Basic
    /// username slot.
    #[must_use]
    pub fn matches_configured_key(&self, presented: &str) -> bool {
        self.has_keys()
            && matches!(
                self.authenticate(Some(presented)),
                AuthVerdict::Operator | AuthVerdict::Client { .. }
            )
    }

    /// Returns the first configured `weekly_usd_micro` limit for `client_name`,
    /// if any.
    #[must_use]
    pub fn weekly_limit_micro(&self, client_name: &str) -> Option<u64> {
        self.client_keys
            .iter()
            .find(|entry| entry.name == client_name && entry.weekly_usd_micro.is_some())
            .and_then(|entry| entry.weekly_usd_micro)
    }

    /// Evaluates whether a request from `peer` with `headers` is exempt from
    /// key authentication via loopback trust.
    #[must_use]
    pub fn is_loopback_exempt(&self, headers: &HeaderMap, peer: IpAddr) -> bool {
        loopback_exempt(headers, peer, self.trust_loopback)
    }

    /// Authorizes an HTTP `CONNECT` request and resolves its named client
    /// identity.
    #[must_use]
    pub fn resolve_connect_auth(
        &self,
        proxy_authorization: Option<&str>,
        headers: &HeaderMap,
        peer: IpAddr,
    ) -> ConnectAuth {
        if !self.has_keys() {
            return ConnectAuth {
                ok: true,
                client: None,
            };
        }
        let mut verdict = AuthVerdict::Denied;
        if let Some(raw) = proxy_authorization {
            match parse_proxy_authorization(raw) {
                ProxyAuth::Bearer(token) => {
                    verdict = self.authenticate(Some(&token));
                }
                ProxyAuth::Basic { user, pass } => {
                    // Try `pass || user`, then `user` when both exist.
                    let first = if pass.is_empty() { &user } else { &pass };
                    verdict = self.authenticate(Some(first));
                    if !verdict.is_ok() && !pass.is_empty() && !user.is_empty() {
                        verdict = self.authenticate(Some(&user));
                    }
                }
                ProxyAuth::Invalid => {}
            }
        }
        if !verdict.is_ok() && self.is_loopback_exempt(headers, peer) {
            return ConnectAuth {
                ok: true,
                client: None,
            };
        }
        ConnectAuth {
            ok: verdict.is_ok(),
            client: verdict.client_name().map(str::to_owned),
        }
    }
}

/// True for IPv4 loopback (`127.0.0.0/8`), IPv6 loopback (`::1`), and IPv4-mapped
/// IPv6 loopback (`::ffff:127.0.0.0/8`).
#[must_use]
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// True when any reverse-proxy forwarding header (`X-Forwarded-For`,
/// `X-Real-IP`, or `Forwarded`) is present and non-empty.
#[must_use]
pub fn has_forwarding_headers(headers: &HeaderMap) -> bool {
    for name in ["x-forwarded-for", "x-real-ip", "forwarded"] {
        for value in headers.get_all(name) {
            if value.to_str().is_ok_and(|s| !s.trim().is_empty()) {
                return true;
            }
        }
    }
    false
}

/// True when `peer` is loopback, `trust_loopback` is enabled, and no forwarding
/// headers are present.
#[must_use]
pub fn loopback_exempt(headers: &HeaderMap, peer: IpAddr, trust_loopback: bool) -> bool {
    trust_loopback && is_loopback_ip(peer) && !has_forwarding_headers(headers)
}

/// True when `Host` header refers to a local loopback host (`localhost`,
/// `127.0.0.1`, `[::1]`, `::1`, with optional `:port`) for DNS-rebinding
/// protection.
#[must_use]
pub fn is_local_host_header(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    let host = if let Some(rest) = s.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        if !valid_optional_port(after) {
            return false;
        }
        inside
    } else if s.eq_ignore_ascii_case("::1") {
        "::1"
    } else if let Some((h, port)) = s.rsplit_once(':') {
        if !valid_port_digits(port) {
            return false;
        }
        h
    } else {
        s
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// True when an HTTP `Origin` header has scheme `http`/`https` and a local
/// loopback host.
#[must_use]
pub fn is_local_origin_header(raw: &str) -> bool {
    let s = raw.trim();
    let rest = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"));
    let Some(authority) = rest else {
        return false;
    };
    if authority.contains('/') || authority.contains('@') || authority.contains('?') {
        return false;
    }
    is_local_host_header(authority)
}

fn valid_optional_port(after_bracket: &str) -> bool {
    if after_bracket.is_empty() {
        return true;
    }
    after_bracket
        .strip_prefix(':')
        .is_some_and(valid_port_digits)
}

fn valid_port_digits(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Parsed `Proxy-Authorization` header value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyAuth {
    /// `Bearer <token>`.
    Bearer(String),
    /// `Basic <base64(user:pass)>`.
    Basic {
        /// Username before the first `:`.
        user: String,
        /// Password after the first `:` (empty if no colon).
        pass: String,
    },
    /// Missing or unrecognized scheme / malformed base64.
    Invalid,
}

/// Parses a `Proxy-Authorization` header into `Bearer` or `Basic` credentials.
#[must_use]
pub fn parse_proxy_authorization(raw: &str) -> ProxyAuth {
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) else {
        return ProxyAuth::Invalid;
    };
    let cred = rest.trim();
    if cred.is_empty() {
        return ProxyAuth::Invalid;
    }
    if scheme.eq_ignore_ascii_case("bearer") {
        return ProxyAuth::Bearer(cred.to_owned());
    }
    if scheme.eq_ignore_ascii_case("basic") {
        let Some(bytes) = decode_base64_standard(cred) else {
            return ProxyAuth::Invalid;
        };
        let Ok(decoded) = String::from_utf8(bytes) else {
            return ProxyAuth::Invalid;
        };
        let (user, pass) = match decoded.split_once(':') {
            Some((u, p)) => (u.to_owned(), p.to_owned()),
            None => (decoded, String::new()),
        };
        return ProxyAuth::Basic { user, pass };
    }
    ProxyAuth::Invalid
}

fn sha256_bytes(input: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hasher.finalize().into()
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// RFC 4648 standard Base64 decoder (tolerating missing trailing `=` and ASCII
/// whitespace) used for HTTP `Proxy-Authorization: Basic`.
fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    STANDARD_PAD_INDIFFERENT.decode(clean).ok()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use http::HeaderValue;
    use tug_config::ConfigFile;

    use super::*;

    fn test_proxy() -> ProxyConfig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[proxy]
api_key = "op-secret-key"

[[proxy.client_keys]]
name = "alice"
key = "alice-key"
scope = "full"
weekly_usd = 25.0

[[proxy.client_keys]]
name = "shared"
key = "op-secret-key"
scope = "inference"

[[proxy.usage_dimensions]]
name = "project"
header = "x-project"

[[proxy.usage_dimensions]]
name = "bad"
header = "x-app"
"#,
        )
        .unwrap();
        ConfigFile::read(&path).unwrap().config().proxy().clone()
    }

    #[test]
    fn client_key_matches_before_operator_key_and_reserved_dimension_skipped() {
        let ring = KeyRing::from_proxy(&test_proxy(), true);
        let dims: Vec<(&str, &str)> = ring
            .dimensions()
            .iter()
            .map(|d| (d.name.as_str(), d.header.as_str()))
            .collect();
        assert!(ring.has_keys());
        assert_eq!(dims, [("project", "x-project")]);

        // Shared value attributes to named client key first.
        assert_eq!(
            (
                ring.authenticate(Some("op-secret-key")),
                ring.authenticate(Some("alice-key")),
                ring.authenticate(Some("wrong")),
                ring.authenticate(None),
            ),
            (
                AuthVerdict::Client {
                    name: "shared".to_owned(),
                    scope: ClientKeyScope::Inference,
                    weekly_usd_micro: None,
                },
                AuthVerdict::Client {
                    name: "alice".to_owned(),
                    scope: ClientKeyScope::Full,
                    weekly_usd_micro: Some(25_000_000),
                },
                AuthVerdict::Denied,
                AuthVerdict::Denied,
            )
        );

        // Debug must never leak secrets.
        let dbg = format!("{ring:?}");
        assert!(!dbg.contains("op-secret-key") && !dbg.contains("alice-key"));
    }

    #[test]
    fn loopback_exemption_blocks_forwarding_headers_and_non_loopback() {
        let mut headers = HeaderMap::new();
        let lo4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lo6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        let remote = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));

        assert!(loopback_exempt(&headers, lo4, true));
        assert!(loopback_exempt(&headers, lo6, true));
        assert!(loopback_exempt(&headers, mapped, true));
        assert!(!loopback_exempt(&headers, lo4, false));
        assert!(!loopback_exempt(&headers, remote, true));

        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.1"));
        assert!(!loopback_exempt(&headers, lo4, true));
    }

    #[test]
    fn connect_auth_supports_bearer_basic_user_basic_pass_and_loopback() {
        let ring = KeyRing::from_proxy(&test_proxy(), true);
        let remote = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9));
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let empty = HeaderMap::new();

        // Remote without header -> denied.
        assert_eq!(
            ring.resolve_connect_auth(None, &empty, remote),
            ConnectAuth {
                ok: false,
                client: None
            }
        );
        // Loopback without header -> exempt.
        assert_eq!(
            ring.resolve_connect_auth(None, &empty, lo),
            ConnectAuth {
                ok: true,
                client: None
            }
        );
        // Loopback WITH valid client key -> still attributed!
        assert_eq!(
            ring.resolve_connect_auth(Some("Bearer alice-key"), &empty, lo),
            ConnectAuth {
                ok: true,
                client: Some("alice".to_owned())
            }
        );
        // Basic `work:alice-key` -> pass matches.
        // "work:alice-key" in base64 = d29yazphbGljZS1rZXk=
        assert_eq!(
            ring.resolve_connect_auth(Some("Basic d29yazphbGljZS1rZXk="), &empty, remote),
            ConnectAuth {
                ok: true,
                client: Some("alice".to_owned())
            }
        );
        // Basic `alice-key:` -> user matches.
        // "alice-key:" in base64 = YWxpY2Uta2V5Og==
        assert_eq!(
            ring.resolve_connect_auth(Some("Basic YWxpY2Uta2V5Og=="), &empty, remote),
            ConnectAuth {
                ok: true,
                client: Some("alice".to_owned())
            }
        );
    }

    #[test]
    fn host_and_origin_validation_accepts_only_loopback() {
        for good in [
            "localhost",
            "localhost:3458",
            "127.0.0.1:3457",
            "[::1]:3458",
            "::1",
        ] {
            assert!(is_local_host_header(good), "{good}");
        }
        for bad in [
            "",
            "evil.com",
            "127.0.0.1.evil.com",
            "localhost:0",
            "localhost:abc",
        ] {
            assert!(!is_local_host_header(bad), "{bad}");
        }
        assert!(is_local_origin_header("http://localhost:3458"));
        assert!(is_local_origin_header("http://127.0.0.1:3458"));
        assert!(is_local_origin_header("http://[::1]:3458"));
        assert!(!is_local_origin_header("https://evil.example"));
        assert!(!is_local_origin_header("http://localhost:3458@evil.com"));
    }
}
