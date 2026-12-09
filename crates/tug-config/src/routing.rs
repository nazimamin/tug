//! Per-account egress routing URLs, global upstream proxy resolution, `no_proxy`
//! suffix matching, password masking, and the self-proxy loop guard.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tug_domain::{RoutingTag, Text};

/// Protocols supported by `accounts.<name>.routing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoutingScheme {
    /// HTTP `CONNECT` proxy (default port `8080`).
    Http,
    /// SOCKS4 proxy with local IPv4 DNS resolution (default port `1080`).
    Socks4,
    /// SOCKS4a proxy with remote DNS resolution (default port `1080`).
    Socks4a,
    /// SOCKS5 proxy with local dual-stack DNS resolution (default port `1080`).
    Socks5,
    /// SOCKS5h proxy with remote DNS resolution (default port `1080`).
    Socks5h,
}

impl RoutingScheme {
    /// Lowercase URL scheme name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RoutingScheme::Http => "http",
            RoutingScheme::Socks4 => "socks4",
            RoutingScheme::Socks4a => "socks4a",
            RoutingScheme::Socks5 => "socks5",
            RoutingScheme::Socks5h => "socks5h",
        }
    }

    /// Default TCP port when the URL omits one (`8080` for HTTP, `1080` for
    /// SOCKS).
    #[must_use]
    pub fn default_port(self) -> u16 {
        match self {
            RoutingScheme::Http => 8080,
            RoutingScheme::Socks4
            | RoutingScheme::Socks4a
            | RoutingScheme::Socks5
            | RoutingScheme::Socks5h => 1080,
        }
    }

    fn parse(raw: &str) -> Option<RoutingScheme> {
        match raw {
            "http" => Some(RoutingScheme::Http),
            "socks4" => Some(RoutingScheme::Socks4),
            "socks4a" => Some(RoutingScheme::Socks4a),
            "socks5" => Some(RoutingScheme::Socks5),
            "socks5h" => Some(RoutingScheme::Socks5h),
            _ => None,
        }
    }

    fn is_socks4(self) -> bool {
        matches!(self, RoutingScheme::Socks4 | RoutingScheme::Socks4a)
    }

    fn is_socks5(self) -> bool {
        matches!(self, RoutingScheme::Socks5 | RoutingScheme::Socks5h)
    }
}

impl fmt::Display for RoutingScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A parsed, validated egress proxy URL (`accounts.<name>.routing` or
/// `proxy.upstream_proxy`).
///
/// `Debug` and `Display` always mask any password with `***` so credentials
/// cannot reach logs, errors, events, or snapshots.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RoutingUrl {
    scheme: RoutingScheme,
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
}

impl fmt::Debug for RoutingUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RoutingUrl").field(&self.masked()).finish()
    }
}

impl fmt::Display for RoutingUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.masked())
    }
}

impl RoutingUrl {
    /// Parses a per-account routing URL.
    ///
    /// Returns `Ok(None)` for empty input or the clearing words `none`, `off`,
    /// and `-` (case-insensitive). Every error message masks any embedded
    /// password with [`mask_routing_url`].
    ///
    /// # Errors
    ///
    /// Returns a human-readable message with any password masked when the URL
    /// is malformed, uses an unsupported protocol (such as `https`), has port
    /// `0`, carries a malformed `%`-escape, puts a password on `socks4`/`socks4a`,
    /// or exceeds SOCKS5's 255-byte username/password limit.
    pub fn parse(raw: &str) -> Result<Option<RoutingUrl>, String> {
        let trimmed = raw.trim();
        if is_clear_word(trimmed) {
            return Ok(None);
        }
        parse_routing_inner(trimmed, false).map(Some)
    }

    /// Parses a global `proxy.upstream_proxy` URL.
    ///
    /// Only `http://` (or bare `host[:port]`) is accepted. `https://` and
    /// `socks*://` schemes are refused.
    ///
    /// # Errors
    ///
    /// Returns a masked error message if the URL is invalid, uses a protocol
    /// other than `http`, or specifies port `0`.
    pub fn parse_http_proxy(raw: &str) -> Result<RoutingUrl, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("upstream proxy URL is empty".to_owned());
        }
        parse_routing_inner(trimmed, true)
    }

    /// Proxy protocol scheme.
    #[must_use]
    pub fn scheme(&self) -> RoutingScheme {
        self.scheme
    }

    /// Lowercase proxy host (bare IPv6 address without surrounding brackets).
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Proxy TCP port (`1..=65535`).
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Decoded proxy username, when configured.
    #[must_use]
    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    /// Decoded proxy password, when configured. Never log or display this value.
    #[must_use]
    pub fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    /// Renders a masked display string. Safe for logs, API replies, CLI output,
    /// and TUI rows.
    #[must_use]
    pub fn masked(&self) -> String {
        let host = bracket_if_ipv6(&self.host);
        match (&self.username, &self.password) {
            (Some(user), Some(_)) => format!("{}://{user}:***@{host}:{}", self.scheme, self.port),
            (Some(user), None) => format!("{}://{user}@{host}:{}", self.scheme, self.port),
            (None, Some(_)) => format!("{}://:***@{host}:{}", self.scheme, self.port),
            (None, None) => format!("{}://{host}:{}", self.scheme, self.port),
        }
    }

    /// Renders the canonical storable URL with credentials intact for writing
    /// to `config.toml`. Never pass this to logs or API replies.
    #[must_use]
    pub fn to_canonical_url(&self) -> String {
        let host = bracket_if_ipv6(&self.host);
        let auth = match (&self.username, &self.password) {
            (Some(u), Some(p)) => {
                format!("{}:{}@", encode_userinfo(u), encode_userinfo(p))
            }
            (Some(u), None) => format!("{}@", encode_userinfo(u)),
            (None, Some(p)) => format!(":{}@", encode_userinfo(p)),
            (None, None) => String::new(),
        };
        format!("{}://{auth}{host}:{}", self.scheme, self.port)
    }

    /// Builds the secret-free [`RoutingTag`] passed into `tug-domain`.
    #[must_use]
    pub fn tag(&self) -> Option<RoutingTag> {
        let label = Text::new(&self.masked())?;
        Some(RoutingTag::new(
            label,
            fnv1a_64(self.to_canonical_url().as_bytes()),
        ))
    }
}

/// Whether `raw` is empty or one of the routing-clear words (`none`, `off`,
/// `-`), case-insensitively.
#[must_use]
pub fn is_clear_word(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed == "-"
}

/// Masks the password in a raw routing or proxy URL string as typed, even if
/// the URL fails to parse.
///
/// Cuts at the **last** `@` so an unescaped `@` inside a password cannot leak
/// its tail into error text or MCP audit logs.
#[must_use]
pub fn mask_routing_url(raw: &str) -> String {
    let Some(at) = raw.rfind('@') else {
        return raw.to_owned();
    };
    let start = raw.find("://").map_or(0, |idx| idx + 3);
    let Some(rel_colon) = raw[start..at].find(':') else {
        return raw.to_owned();
    };
    let colon = start + rel_colon;
    format!("{}:***{}", &raw[..colon], &raw[at..])
}

/// Configured `proxy.upstream_proxy` value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpstreamProxySetting {
    /// Unset in config: fall back to `HTTPS_PROXY` / `ALL_PROXY` environment
    /// variables.
    #[default]
    InheritEnv,
    /// Explicitly disabled (`proxy.upstream_proxy = false`): connect directly
    /// and ignore proxy environment variables.
    Disabled,
    /// Configured HTTP `CONNECT` proxy URL (`http://[user:pass@]host[:port]`).
    Url(RoutingUrl),
}

/// Origin of the active fleet upstream proxy setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamProxySource {
    /// Disabled by `proxy.upstream_proxy = false`.
    Disabled,
    /// Configured by `proxy.upstream_proxy`.
    Config,
    /// Taken from an environment variable (`HTTPS_PROXY`, `https_proxy`,
    /// `ALL_PROXY`, or `all_proxy`).
    Env(&'static str),
    /// Ignored because the resolved proxy pointed at Tug's own listener.
    SelfProxy {
        /// Masked address that was ignored.
        ignored: String,
        /// Where that address came from (`"the config"` or env var name).
        from: &'static str,
    },
    /// No upstream proxy configured or set in environment.
    None,
}

/// Resolved fleet upstream proxy state for runtime dialing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUpstreamProxy {
    /// Active fleet HTTP proxy, or `None` for direct egress.
    pub proxy: Option<RoutingUrl>,
    /// Where the decision came from (for startup logging and status).
    pub source: UpstreamProxySource,
    /// Comma-separated `no_proxy` bypass list (from config or `NO_PROXY`/`no_proxy`).
    pub no_proxy: Option<String>,
}

/// Environment variables consulted for fleet upstream proxy in standard order.
/// `HTTP_PROXY` is never read.
const PROXY_ENV_VARS: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"];

/// Resolves the fleet upstream proxy from `setting`, `config_no_proxy`,
/// `listener`, and an environment lookup `env`.
///
/// # Errors
///
/// Returns a masked error message if an environment variable holds an invalid
/// proxy URL.
pub fn resolve_upstream_proxy(
    setting: &UpstreamProxySetting,
    config_no_proxy: Option<&str>,
    listener: Option<SocketAddr>,
    mut env: impl FnMut(&str) -> Option<String>,
) -> Result<ResolvedUpstreamProxy, String> {
    if matches!(setting, UpstreamProxySetting::Disabled) {
        return Ok(ResolvedUpstreamProxy {
            proxy: None,
            source: UpstreamProxySource::Disabled,
            no_proxy: None,
        });
    }
    let no_proxy = config_no_proxy
        .map(str::to_owned)
        .or_else(|| env("NO_PROXY").filter(|v| !v.trim().is_empty()))
        .or_else(|| env("no_proxy").filter(|v| !v.trim().is_empty()));

    let (proxy, source_label, source) = match setting {
        UpstreamProxySetting::Url(url) => (url.clone(), "the config", UpstreamProxySource::Config),
        UpstreamProxySetting::InheritEnv => {
            let Some((var, raw)) = first_env_proxy(&mut env) else {
                return Ok(ResolvedUpstreamProxy {
                    proxy: None,
                    source: UpstreamProxySource::None,
                    no_proxy,
                });
            };
            let parsed = RoutingUrl::parse_http_proxy(&raw)
                .map_err(|err| format!("invalid {var}: {err}"))?;
            (parsed, var, UpstreamProxySource::Env(var))
        }
        UpstreamProxySetting::Disabled => unreachable!(),
    };

    if let Some(listen) = listener
        && is_self_proxy(proxy.host(), proxy.port(), listen)
    {
        return Ok(ResolvedUpstreamProxy {
            proxy: None,
            source: UpstreamProxySource::SelfProxy {
                ignored: proxy.masked(),
                from: source_label,
            },
            no_proxy,
        });
    }
    Ok(ResolvedUpstreamProxy {
        proxy: Some(proxy),
        source,
        no_proxy,
    })
}

fn first_env_proxy(env: &mut impl FnMut(&str) -> Option<String>) -> Option<(&'static str, String)> {
    for var in PROXY_ENV_VARS {
        if let Some(val) = env(var)
            && !val.trim().is_empty()
        {
            return Some((var, val));
        }
    }
    None
}

/// Whether `host` matches any entry in a comma-separated `no_proxy` list.
#[must_use]
pub fn bypasses_proxy(host: &str, no_proxy: &str) -> bool {
    let target = normalize_host(host);
    if target.is_empty() {
        return false;
    }
    for raw_entry in no_proxy.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let cleaned = strip_no_proxy_port(entry);
        let suffix = cleaned.trim_start_matches('.').trim_end_matches('.');
        if suffix.is_empty() {
            continue;
        }
        if target == suffix
            || (target.len() > suffix.len()
                && target.ends_with(suffix)
                && target.as_bytes()[target.len() - suffix.len() - 1] == b'.')
        {
            return true;
        }
    }
    false
}

fn strip_no_proxy_port(entry: &str) -> String {
    let lower = entry.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest[..end].to_owned();
    }
    // Single colon on a non-IPv6 entry strips `:port`.
    if lower.matches(':').count() == 1
        && let Some((host, _)) = lower.rsplit_once(':')
    {
        return host.to_owned();
    }
    lower
}

/// Whether a proxy at `(proxy_host, proxy_port)` resolves to Tug's own local
/// listener.
#[must_use]
pub fn is_self_proxy(proxy_host: &str, proxy_port: u16, listener: SocketAddr) -> bool {
    if listener.port() == 0 || proxy_port != listener.port() {
        return false;
    }
    let target = normalize_host(proxy_host);
    let bind = listener.ip();
    if let Ok(target_ip) = target.parse::<IpAddr>()
        && target_ip == bind
    {
        return true;
    }
    (bind.is_unspecified() || bind.is_loopback()) && is_loopback_host(&target)
}

/// Whether `host` names a loopback address (`localhost`, `127.0.0.0/8`, `::1`).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let norm = normalize_host(host);
    if norm == "localhost" {
        return true;
    }
    match norm.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn bracket_if_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn parse_routing_inner(raw: &str, http_only: bool) -> Result<RoutingUrl, String> {
    let shown = mask_routing_url(raw);
    let (scheme, rest) = split_scheme(raw, &shown, http_only)?;
    let authority = extract_authority(rest, &shown)?;
    let (userinfo, hostport) = split_userinfo(authority);
    let (host, port) = parse_host_port(hostport, scheme, &shown)?;
    let (username, password) = parse_credentials(userinfo, scheme, &shown)?;
    Ok(RoutingUrl {
        scheme,
        host,
        port,
        username,
        password,
    })
}

fn split_scheme<'a>(
    raw: &'a str,
    shown: &str,
    http_only: bool,
) -> Result<(RoutingScheme, &'a str), String> {
    let Some((raw_scheme, rest)) = raw.split_once("://") else {
        return Ok((RoutingScheme::Http, raw));
    };
    if raw_scheme.is_empty()
        || !raw_scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return Err(format!("invalid routing URL: {shown}"));
    }
    let lower = raw_scheme.to_ascii_lowercase();
    if http_only {
        if lower == "https" {
            return Err(format!(
                "TLS to the proxy itself is not supported; use http://host:port: {shown}"
            ));
        }
        if lower != "http" {
            return Err(format!(
                "unsupported upstream proxy protocol \"{lower}\" (only http is supported): {shown}"
            ));
        }
        return Ok((RoutingScheme::Http, rest));
    }
    RoutingScheme::parse(&lower)
        .map(|scheme| (scheme, rest))
        .ok_or_else(|| {
            format!(
                "unsupported routing protocol \"{lower}\" (one of http, socks4, socks4a, socks5, socks5h): {shown}"
            )
        })
}

fn extract_authority<'a>(rest: &'a str, shown: &str) -> Result<&'a str, String> {
    if let Some(pos) = rest.find(['/', '?', '#']) {
        let tail = &rest[pos..];
        if tail != "/" {
            return Err(format!(
                "routing URL must not carry a path, query, or fragment: {shown}"
            ));
        }
        return Ok(&rest[..pos]);
    }
    Ok(rest)
}

fn split_userinfo(authority: &str) -> (Option<&str>, &str) {
    match authority.rsplit_once('@') {
        Some((info, hostport)) => (Some(info), hostport),
        None => (None, authority),
    }
}

fn parse_host_port(
    hostport: &str,
    scheme: RoutingScheme,
    shown: &str,
) -> Result<(String, u16), String> {
    let (raw_host, raw_port) = split_host_port(hostport, shown)?;
    if raw_host.is_empty()
        || raw_host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(format!("routing URL has no host: {shown}"));
    }
    let port = match raw_port {
        None | Some("") => scheme.default_port(),
        Some(digits) => {
            if !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("routing URL has an invalid port: {shown}"));
            }
            digits
                .parse::<u16>()
                .ok()
                .filter(|&p| p >= 1)
                .ok_or_else(|| format!("routing URL has an invalid port: {shown}"))?
        }
    };
    Ok((raw_host.to_ascii_lowercase(), port))
}

fn split_host_port<'a>(
    hostport: &'a str,
    shown: &str,
) -> Result<(&'a str, Option<&'a str>), String> {
    if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((inside, rest)) = after_open.split_once(']') else {
            return Err(format!("invalid routing URL: {shown}"));
        };
        if inside.parse::<Ipv6Addr>().is_err() {
            return Err(format!("invalid IPv6 host in routing URL: {shown}"));
        }
        if rest.is_empty() {
            return Ok((inside, None));
        }
        let Some(port) = rest.strip_prefix(':') else {
            return Err(format!("invalid routing URL: {shown}"));
        };
        return Ok((inside, Some(port)));
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) => {
            if host.contains(':') {
                return Err(format!("invalid routing URL (bracket IPv6 hosts): {shown}"));
            }
            Ok((host, Some(port)))
        }
        None => Ok((hostport, None)),
    }
}

fn parse_credentials(
    userinfo: Option<&str>,
    scheme: RoutingScheme,
    shown: &str,
) -> Result<(Option<String>, Option<String>), String> {
    let Some(info) = userinfo else {
        return Ok((None, None));
    };
    let (raw_user, raw_pass) = match info.split_once(':') {
        Some((u, p)) => (u, Some(p)),
        None => (info, None),
    };
    let username = if raw_user.is_empty() {
        None
    } else {
        Some(decode_percent(raw_user, shown)?)
    };
    let password = match raw_pass {
        Some(p) if !p.is_empty() => Some(decode_percent(p, shown)?),
        _ => None,
    };
    if password.is_some() && scheme.is_socks4() {
        return Err(format!(
            "SOCKS4 has no password authentication; use socks5 for user:pass auth: {shown}"
        ));
    }
    if scheme.is_socks5()
        && (username.as_ref().is_some_and(|u| u.len() > 255)
            || password.as_ref().is_some_and(|p| p.len() > 255))
    {
        return Err(format!(
            "SOCKS5 username and password must each be at most 255 bytes: {shown}"
        ));
    }
    Ok((username, password))
}

fn decode_percent(input: &str, shown: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(percent_error(shown));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| percent_error(shown))?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| percent_error(shown))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| percent_error(shown))
}

fn percent_error(shown: &str) -> String {
    format!(
        "routing URL credentials have a malformed percent-escape (write a literal % as %25): {shown}"
    )
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// `sx.org` residential proxy mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SxMode {
    /// Disabled. Keeps any stored `api_key` so enabling later provisions lazily.
    #[default]
    Off,
    /// Connect directly by default, and route through `sx.org` on a non-quota 429 retry.
    On429,
    /// Route all unrouted upstream traffic through `sx.org`.
    Always,
}

impl SxMode {
    /// Config / wire string name (`"off"`, `"429"`, `"always"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SxMode::Off => "off",
            SxMode::On429 => "429",
            SxMode::Always => "always",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_schemes_defaults_and_clear_words() {
        for word in ["", "  ", "none", "NONE", "off", "Off", "-"] {
            assert_eq!(RoutingUrl::parse(word).unwrap(), None, "{word:?}");
        }
        let bare = RoutingUrl::parse("proxy.example:3128").unwrap().unwrap();
        assert_eq!(
            (bare.scheme(), bare.host(), bare.port()),
            (RoutingScheme::Http, "proxy.example", 3128)
        );
        let default_http = RoutingUrl::parse("proxy.example").unwrap().unwrap();
        assert_eq!(default_http.port(), 8080);

        let socks = RoutingUrl::parse("socks5h://u:p%40ss@127.0.0.1")
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                socks.scheme(),
                socks.port(),
                socks.username(),
                socks.password(),
                socks.masked(),
                socks.to_canonical_url(),
            ),
            (
                RoutingScheme::Socks5h,
                1080,
                Some("u"),
                Some("p@ss"),
                "socks5h://u:***@127.0.0.1:1080".to_owned(),
                "socks5h://u:p%40ss@127.0.0.1:1080".to_owned(),
            )
        );
        assert!(!format!("{socks:?}").contains("p@ss"));
        assert_eq!(
            RoutingUrl::parse("socks5://none:1080")
                .unwrap()
                .unwrap()
                .host(),
            "none"
        );
        let v6 = RoutingUrl::parse("socks5://[::1]:1080").unwrap().unwrap();
        assert_eq!(
            (v6.host(), v6.masked().as_str()),
            ("::1", "socks5://[::1]:1080")
        );
        assert_eq!(
            RoutingUrl::parse(&v6.to_canonical_url()).unwrap().unwrap(),
            v6
        );
    }

    #[test]
    fn rejects_invalid_schemes_ports_escapes_and_masks_passwords() {
        let cases = [
            (
                "https://u:supersecret@proxy:443",
                "unsupported routing protocol",
                "supersecret",
            ),
            ("http://u:secret@proxy:0", "invalid port", "secret"),
            ("http://u:bad%ZZ@proxy:8080", "%25", "bad%ZZ"),
            ("socks4a://u:secret@proxy:1080", "SOCKS4", "secret"),
        ];
        for (raw, expected_err, leaked) in cases {
            let err = RoutingUrl::parse(raw).unwrap_err();
            assert!(err.contains(expected_err), "{err}");
            assert!(!err.contains(leaked), "{err}");
        }
        assert_eq!(
            mask_routing_url("http://user:pa@ss@host:8080"),
            "http://user:***@host:8080"
        );
        let long_user = "a".repeat(256);
        let too_long =
            RoutingUrl::parse(&format!("socks5://{long_user}:pw@proxy:1080")).unwrap_err();
        assert!(too_long.contains("255 bytes"), "{too_long}");
        assert!(RoutingUrl::parse_http_proxy("socks5://proxy:1080").is_err());
        assert!(RoutingUrl::parse_http_proxy("https://proxy:443").is_err());
    }

    #[test]
    fn no_proxy_matching_and_self_proxy_guard() {
        let no_proxy_cases = [
            ("api.example.com", "*", true),
            ("api.example.com", "example.com", true),
            ("api.example.com", ".example.com:443", true),
            ("notexample.com", "example.com", false),
            ("localhost", "localhost,127.0.0.1", true),
            ("::1", "[::1]:3457", true),
        ];
        for (host, list, want) in no_proxy_cases {
            assert_eq!(bypasses_proxy(host, list), want, "{host} vs {list}");
        }
        let loopback: SocketAddr = "127.0.0.1:3457".parse().unwrap();
        let wildcard: SocketAddr = "0.0.0.0:3457".parse().unwrap();
        let self_cases = [
            ("127.0.0.1", 3457, loopback, true),
            ("localhost", 3457, loopback, true),
            ("::1", 3457, loopback, true),
            ("127.0.0.1", 3457, wildcard, true),
            ("127.0.0.1", 8080, loopback, false),
            ("proxy.example", 3457, wildcard, false),
        ];
        for (host, port, addr, want) in self_cases {
            assert_eq!(is_self_proxy(host, port, addr), want, "{host}:{port}");
        }
    }

    #[test]
    fn upstream_proxy_precedence_and_self_proxy_drop() {
        let listen: SocketAddr = "127.0.0.1:3457".parse().unwrap();
        // Disabled ignores env.
        let disabled =
            resolve_upstream_proxy(&UpstreamProxySetting::Disabled, None, Some(listen), |k| {
                (k == "HTTPS_PROXY").then(|| "http://proxy:8080".to_owned())
            })
            .unwrap();
        assert_eq!(disabled.proxy, None);
        assert_eq!(disabled.source, UpstreamProxySource::Disabled);

        // Env fallback reads HTTPS_PROXY and ignores HTTP_PROXY.
        let from_env =
            resolve_upstream_proxy(&UpstreamProxySetting::InheritEnv, None, Some(listen), |k| {
                match k {
                    "HTTP_PROXY" => Some("http://wrong:8080".to_owned()),
                    "ALL_PROXY" => Some("http://env-proxy:8888".to_owned()),
                    "NO_PROXY" => Some("localhost,.internal".to_owned()),
                    _ => None,
                }
            })
            .unwrap();
        assert_eq!(
            from_env.proxy.as_ref().map(RoutingUrl::masked).as_deref(),
            Some("http://env-proxy:8888")
        );
        assert_eq!(from_env.source, UpstreamProxySource::Env("ALL_PROXY"));
        assert_eq!(from_env.no_proxy.as_deref(), Some("localhost,.internal"));

        // Self-proxy in env is dropped cleanly.
        let self_dropped =
            resolve_upstream_proxy(&UpstreamProxySetting::InheritEnv, None, Some(listen), |k| {
                (k == "HTTPS_PROXY").then(|| "http://localhost:3457".to_owned())
            })
            .unwrap();
        assert_eq!(self_dropped.proxy, None);
        assert!(matches!(
            self_dropped.source,
            UpstreamProxySource::SelfProxy {
                from: "HTTPS_PROXY",
                ..
            }
        ));
    }
}
