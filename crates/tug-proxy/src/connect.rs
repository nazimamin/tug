//! `CONNECT` tunnel target parsing, host-mode classification, and MITM self-test responses.
//!
//! Intercepted provider hosts and the self-test host (`www.example.org`)
//! terminate TLS locally using the proxy's [`Authority`](crate::Authority).
//! Every other host passes through as raw TCP bytes after passing the SSRF
//! destination policy.
//!
//! Targets are parsed strictly without a general URL parser: hostnames are
//! normalized to lowercase ASCII without a trailing root dot (rejecting
//! non-ASCII, percent-encoding, and wildcards), IPv4 addresses follow the
//! WHATWG URL Standard (section 3.5) including decimal, octal, hexadecimal,
//! and shorthand forms, and bracketed IPv6 literals are parsed directly.

use std::convert::Infallible;
use std::fmt::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, PROXY_AUTHORIZATION};
use http::uri::PathAndQuery;
use http::{HeaderValue, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use tug_core::Provider;

use crate::conn::{self, TunnelMode};
use crate::proxy::Shared;
use crate::reply::{self, Body};
use crate::{launch, tunnel};

/// Hostname answered locally inside TLS so clients can verify MITM trust
/// without invoking any upstream account.
pub(crate) const SELF_TEST_HOST: &str = "www.example.org";

/// Default port assumed when a `CONNECT` target omits an explicit port.
const DEFAULT_PORT: u16 = 443;

/// Maximum DNS hostname length, bounding both lookups and debug log fields.
const MAX_HOSTNAME_LEN: usize = 253;

/// A host as a client names it, read once where it enters: a name in lower
/// case with no root dot, or an address. It is safe to print, since a name
/// holds letters, digits, `-`, `_` and `.` alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Host {
    /// A name, looked up before it is dialed.
    Name(Box<str>),
    /// An IPv4 or IPv6 address.
    Address(IpAddr),
}

impl Host {
    /// The host in `text`, as a URL names it: an IPv6 address in brackets, an
    /// IPv4 address in any form the URL standard reads, or a name. `None` when
    /// it is none of them.
    pub(crate) fn parse(text: &str) -> Option<Host> {
        if let Some(inner) = text.strip_prefix('[') {
            let inner = inner.strip_suffix(']')?;
            return inner
                .parse::<Ipv6Addr>()
                .ok()
                .map(|v6| Host::Address(v6.into()));
        }
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        if text.is_empty() || !text.chars().all(allowed) {
            return None;
        }
        let lower = text.to_ascii_lowercase();
        if ends_in_a_number(&lower) {
            return parse_ipv4(&lower).map(|v4| Host::Address(v4.into()));
        }
        // Strip a single trailing root dot so `name.` and `name` normalize identically.
        let name = lower.strip_suffix('.').unwrap_or(&lower);
        if name.is_empty() || name.len() > MAX_HOSTNAME_LEN {
            return None;
        }
        Some(Host::Name(name.into()))
    }
}

impl fmt::Display for Host {
    /// A name as it is, an address in its usual form with no brackets.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Host::Name(name) => f.write_str(name),
            Host::Address(address) => write!(f, "{address}"),
        }
    }
}

/// Where a `CONNECT` asks to go.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    host: Host,
    port: u16,
}

impl Target {
    /// The target of a `CONNECT`: `host` or `host:port`, where the host is a
    /// name, an IPv4 address or an IPv6 address in brackets and the port is 1
    /// to 65535, 443 when absent. `None` for anything else, which is answered
    /// 400.
    pub(crate) fn parse(target: &str) -> Option<Target> {
        let (host, rest) = if target.starts_with('[') {
            let end = target.find(']')?;
            target.split_at(end + 1)
        } else {
            // Split at the first colon. Characters outside the allowed host set
            // are rejected by `Host::parse`.
            target.split_at(target.find(':').unwrap_or(target.len()))
        };
        let port = if rest.is_empty() {
            DEFAULT_PORT
        } else {
            let digits = rest.strip_prefix(':')?;
            let shaped =
                (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
            if !shaped {
                return None;
            }
            digits.parse::<u16>().ok().filter(|port| *port != 0)?
        };
        Some(Target {
            host: Host::parse(host)?,
            port,
        })
    }

    /// The host, in lower case with no root dot.
    pub(crate) fn host(&self) -> &Host {
        &self.host
    }

    /// The port, 443 when the target named none.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for Target {
    /// `host:port`, with an IPv6 address in brackets.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Host::Address(IpAddr::V6(v6)) => write!(f, "[{v6}]:{}", self.port),
            Host::Name(_) | Host::Address(IpAddr::V4(_)) => {
                write!(f, "{}:{}", self.host, self.port)
            }
        }
    }
}

/// What the proxy does with a `CONNECT`, chosen by its host alone, the port
/// left out: the first that matches. A host is matched exactly, never as a
/// suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The proxy answers every request inside TLS itself.
    SelfTest,
    /// The proxy ends TLS and serves every request from the pool for this provider.
    Intercept(Provider),
    /// Bytes both ways, untouched.
    PassThrough,
}

impl Mode {
    /// Classifies `host` by exact match (ignoring port).
    ///
    /// Precedence: self-test host, never-intercepted hosts, configured global
    /// Anthropic upstream host, active provider intercept hosts (accounting for
    /// pooled Codex accounts and `proxy.terminal_only`), and pass-through.
    fn of(
        host: &Host,
        has_codex: bool,
        terminal_only: bool,
        global_upstream_host: Option<&str>,
    ) -> Mode {
        let Host::Name(name) = host else {
            return Mode::PassThrough;
        };
        let name = name.as_ref();
        if name == SELF_TEST_HOST {
            return Mode::SelfTest;
        }
        if tug_providers::is_never_intercepted(name) {
            return Mode::PassThrough;
        }
        if global_upstream_host == Some(name) {
            return Mode::Intercept(Provider::Anthropic);
        }
        if tug_providers::intercept_hosts(has_codex, terminal_only).contains(&name) {
            let provider = tug_providers::provider_for_host(name).unwrap_or(Provider::Anthropic);
            return Mode::Intercept(provider);
        }
        Mode::PassThrough
    }
}

/// Answers a `CONNECT` on the outer listener. It reads no body. Enforces
/// `Proxy-Authorization` when keys are configured, answering `407` with
/// `Proxy-Authenticate` on failure. A target the proxy cannot dial is `400`
/// with `connection: close`.
pub(crate) async fn connect(
    shared: &Arc<Shared>,
    peer: SocketAddr,
    mut request: Request<Incoming>,
) -> Response<Body> {
    let ring = shared.core.auth_ring();
    let proxy_auth = request
        .headers()
        .get(PROXY_AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let auth = ring.resolve_connect_auth(proxy_auth, request.headers(), peer.ip());
    if !auth.ok {
        tracing::debug!("an unauthorized CONNECT was refused with 407");
        return reply::proxy_auth_required();
    }
    let Some(target) = parse_authority_target(request.uri()) else {
        tracing::debug!("a CONNECT named no target the proxy can dial; 400");
        return reply::closed(StatusCode::BAD_REQUEST);
    };
    let has_codex = shared.core.has_codex_accounts();
    let terminal_only = shared.core.terminal_only();
    let global_upstream_host = shared.core.global_anthropic_upstream_host();
    match Mode::of(
        target.host(),
        has_codex,
        terminal_only,
        global_upstream_host,
    ) {
        Mode::PassThrough => tunnel::open(shared, &target, request).await,
        Mode::SelfTest => {
            conn::terminate(
                shared,
                hyper::upgrade::on(&mut request),
                TunnelMode::SelfTest,
            );
            reply::established()
        }
        Mode::Intercept(provider) => {
            // Only an intercepted `CONNECT` names a launch. When the Basic
            // password matched a configured proxy key, it is proxy auth rather
            // than a launch token.
            let launch = launch::from_connect_headers(request.headers())
                .filter(|token| !ring.matches_configured_key(token.as_str()))
                .and_then(|token| shared.core.launch_of(token.as_str()));
            let leaf_names_host = matches!(target.host(), Host::Name(name) if shared.cert_hosts.iter().any(|h| h == name.as_ref()));
            if !leaf_names_host {
                if launch.is_some_and(|l| shared.core.launch_pin_wants_pool(l, Some(provider))) {
                    tracing::warn!(
                        host = %target.host(),
                        "CONNECT refused with 503: pinned launch targets a pooled account or custom-upstream API key, and the loaded leaf certificate does not name this host"
                    );
                    return reply::closed(StatusCode::SERVICE_UNAVAILABLE);
                }
                return tunnel::open(shared, &target, request).await;
            }
            let upgrade = hyper::upgrade::on(&mut request);
            conn::terminate(
                shared,
                upgrade,
                TunnelMode::Intercept {
                    launch,
                    provider,
                    client_key: auth.client,
                },
            );
            reply::established()
        }
    }
}

fn parse_authority_target(uri: &Uri) -> Option<Target> {
    if uri.scheme().is_some() || uri.path_and_query().is_some() {
        return None;
    }
    Target::parse(uri.authority()?.as_str())
}

/// The self-test's answer to any request inside its tunnel, whatever its method
/// and body: `200` with the host and the path in JSON, and `connection: close`,
/// after which the tunnel closes. No account and no upstream take part.
pub(crate) fn self_test(request: &Request<Incoming>) -> Result<Response<Body>, Infallible> {
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", PathAndQuery::as_str);
    let body = format!(
        "{{\"tug\":\"mitm-proxy-ok\",\"host\":\"{SELF_TEST_HOST}\",\"path\":{}}}",
        json_string(path)
    );
    let mut response = Response::new(Body::full(Some(Bytes::from(body))));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    Ok(response)
}

/// `text` as a JSON string. A request's path is visible ASCII, so only a
/// quote and a backslash are ever escaped in practice.
fn json_string(text: &str) -> String {
    let mut written = String::with_capacity(text.len() + 2);
    written.push('"');
    for c in text.chars() {
        match c {
            '"' => written.push_str("\\\""),
            '\\' => written.push_str("\\\\"),
            c if c < ' ' => {
                let _ = write!(written, "\\u{:04x}", u32::from(c));
            }
            c => written.push(c),
        }
    }
    written.push('"');
    written
}

/// Checks whether `host` ends in a numeric label per the WHATWG URL Standard
/// (section 3.5).
fn ends_in_a_number(host: &str) -> bool {
    let mut labels: Vec<&str> = host.split('.').collect();
    if labels.last() == Some(&"") {
        if labels.len() == 1 {
            return false;
        }
        labels.pop();
    }
    let last = labels.last().copied().unwrap_or_default();
    (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
        || parse_ipv4_part(last).is_some()
}

/// Parses an IPv4 address per the WHATWG URL Standard (section 3.5), accepting
/// 1 to 4 decimal, octal (`0`), or hexadecimal (`0x`) parts (`127.1` and
/// `0x7f000001` both parse to `127.0.0.1`).
fn parse_ipv4(host: &str) -> Option<Ipv4Addr> {
    let mut parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    if parts.len() > 4 {
        return None;
    }
    let numbers = parts
        .into_iter()
        .map(parse_ipv4_part)
        .collect::<Option<Vec<u64>>>()?;
    let (last, leading) = numbers.split_last()?;
    if leading.iter().any(|n| *n > 255) {
        return None;
    }
    let room = 5 - u32::try_from(numbers.len()).ok()?;
    if *last >= 256_u64.pow(room) {
        return None;
    }
    let mut address = *last;
    for (index, n) in (0_u32..).zip(leading) {
        address += n << (8 * (3 - index));
    }
    u32::try_from(address).ok().map(Ipv4Addr::from)
}

fn parse_ipv4_part(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    let (digits, radix) =
        // The host is in lower case already, so `0X` is `0x` here.
        if let Some(hex) = part.strip_prefix("0x") {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    // A number too long for 64 bits is past every limit above.
    u64::from_str_radix(digits, radix).ok().or(Some(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(target: &str) -> Option<(String, u16)> {
        Target::parse(target).map(|t| (t.host().to_string(), t.port()))
    }

    fn pair(host: &str, port: u16) -> Option<(String, u16)> {
        Some((host.to_owned(), port))
    }

    #[test]
    fn connect_targets_are_parsed_correctly() {
        assert_eq!(read("www.example.org:443"), pair("www.example.org", 443));
        // Uppercase letters and trailing root dots normalize before host matching.
        assert_eq!(read("WWW.EXAMPLE.ORG:443"), pair("www.example.org", 443));
        assert_eq!(read("www.example.org.:443"), pair("www.example.org", 443));
        assert_eq!(read("[::1]:8443"), pair("::1", 8443));
        assert_eq!(read("example.org"), pair("example.org", 443));
        // Empty hosts, invalid ports, and malformed brackets are rejected.
        for bad in [
            ":443",
            "",
            "host:0",
            "host:65536",
            "host:abc",
            "[::1",
            "a:b:c",
            "host/path:443",
            "ho st:443",
            "[]:443",
        ] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
        assert_eq!(read("example.org:0"), None);
        assert_eq!(
            Target::parse("WWW.EXAMPLE.ORG.:443").map(|t| t.host().clone()),
            Some(Host::Name(SELF_TEST_HOST.into()))
        );
    }

    #[test]
    fn each_host_chooses_its_mode_by_an_exact_match() {
        // Exact host matching regardless of port: self-test, never-intercepted,
        // provider intercept hosts (with Codex gated by pooled accounts and
        // `terminal_only`), and pass-through otherwise.
        let mode = |target: &str, has_codex: bool, terminal_only: bool| {
            Mode::of(
                Target::parse(target).unwrap().host(),
                has_codex,
                terminal_only,
                None,
            )
        };
        let intercepted = tug_providers::INTERCEPTED_HOSTS[0];
        assert_eq!(mode("www.example.org:8443", false, false), Mode::SelfTest);
        let shouted = format!("{}.:443", intercepted.to_ascii_uppercase());
        assert_eq!(
            mode(&shouted, false, false),
            Mode::Intercept(Provider::Anthropic)
        );
        assert_eq!(
            mode(&format!("{intercepted}:8443"), false, false),
            Mode::Intercept(Provider::Anthropic)
        );
        let parent = intercepted.split_once('.').unwrap().1;
        let codex_host = tug_providers::CERTIFICATE_HOSTS
            .iter()
            .find(|host| !tug_providers::INTERCEPTED_HOSTS.contains(host))
            .unwrap();
        assert_eq!(
            mode(&format!("{codex_host}:443"), false, false),
            Mode::PassThrough
        );
        assert_eq!(
            mode(&format!("{codex_host}:443"), true, false),
            Mode::Intercept(Provider::Codex)
        );
        assert_eq!(
            mode(&format!("{codex_host}:443"), true, true),
            Mode::PassThrough,
            "proxy.terminal_only keeps the Codex host as a blind tunnel"
        );
        let never = tug_providers::NEVER_INTERCEPTED_HOSTS[0];
        assert_eq!(
            mode(&format!("{never}:443"), true, false),
            Mode::PassThrough
        );
        for passed in [
            format!("x.{intercepted}:443"),
            format!("{parent}:443"),
            format!("{intercepted}.evil.example:443"),
            format!("statsig.{parent}:443"),
            "93.184.216.34:443".to_owned(),
            "[2606:2800::1]:443".to_owned(),
        ] {
            assert_eq!(mode(&passed, false, false), Mode::PassThrough, "{passed}");
        }
    }

    #[test]
    fn a_connect_names_its_target_in_authority_form_alone() {
        let target = |text: &str| {
            parse_authority_target(&text.parse::<Uri>().unwrap()).map(|t| t.to_string())
        };
        assert_eq!(
            target("www.example.org:443").as_deref(),
            Some("www.example.org:443")
        );
        for bad in [
            "http://www.example.org:443/",
            "/www.example.org:443",
            "http://www.example.org",
        ] {
            assert_eq!(target(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_path_is_written_as_a_json_string() {
        assert_eq!(json_string("/hello?x=1"), "\"/hello?x=1\"");
        assert_eq!(json_string("/a\"b\\c\u{1}"), "\"/a\\\"b\\\\c\\u0001\"");
    }

    #[test]
    fn a_port_is_one_to_five_digits_and_nothing_else() {
        assert_eq!(read("host:080"), pair("host", 80));
        assert_eq!(read("host:65535"), pair("host", 65535));
        for bad in [
            "host:",
            "host:+80",
            "host:000000",
            "host:8 ",
            "host:443:443",
            "host:000080",
            "[::1]x",
            "[::1]:",
        ] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_ipv4_address_is_read_in_every_form_the_url_standard_reads() {
        for (written, address) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.1", "127.0.0.1"),
            ("0x7f.1", "127.0.0.1"),
            ("0x7F000001", "127.0.0.1"),
            ("2130706433", "127.0.0.1"),
            ("0177.0.0.1", "127.0.0.1"),
            ("127.0.0.1.", "127.0.0.1"),
            ("0", "0.0.0.0"),
            ("0x", "0.0.0.0"),
            ("169.254.0x1.0", "169.254.1.0"),
            ("10.0.0.5", "10.0.0.5"),
        ] {
            assert_eq!(
                Host::parse(written),
                Some(Host::Address(address.parse().unwrap())),
                "{written}"
            );
        }
        // An address the numbers cannot make is no host at all, as the URL
        // parser fails on it.
        for bad in [
            "256.0.0.1",
            "1.2.3.4.5",
            "1.2.3.256",
            "4294967296",
            "1..2",
            "example.123",
            "09.1",
            "1.2.3.4.0",
            "1.256.0.1",
        ] {
            assert_eq!(Host::parse(bad), None, "{bad}");
        }
        // A last label that is no number makes a name.
        for name in ["1.2.3.example", "0x1g"] {
            assert_eq!(Host::parse(name), Some(Host::Name(name.into())), "{name}");
        }
    }

    #[test]
    fn a_name_is_ascii_in_lower_case_and_at_most_253_characters() {
        assert_eq!(
            Host::parse("Nas_1.LAN"),
            Some(Host::Name("nas_1.lan".into()))
        );
        assert_eq!(Host::parse("."), None);
        for refused in ["bücher.example", "a%41.example", "a*b", "a\\b", "a\u{7}b"] {
            assert_eq!(Host::parse(refused), None, "{refused:?}");
        }
        let longest = format!("{}.example", "a".repeat(MAX_HOSTNAME_LEN - 8));
        assert_eq!(longest.len(), MAX_HOSTNAME_LEN);
        assert!(Host::parse(&longest).is_some());
        assert!(
            Host::parse(&format!("{longest}.")).is_some(),
            "a root dot is not counted"
        );
        assert_eq!(Host::parse(&format!("a{longest}")), None);
    }

    #[test]
    fn an_ipv6_target_keeps_its_brackets_when_printed() {
        let v6 = Target::parse("[::ffff:127.0.0.1]:80").unwrap();
        assert_eq!(
            v6.host(),
            &Host::Address("::ffff:127.0.0.1".parse().unwrap())
        );
        assert_eq!(v6.to_string(), "[::ffff:127.0.0.1]:80");
        assert_eq!(
            Target::parse("Example.org").unwrap().to_string(),
            "example.org:443"
        );
        assert_eq!(
            Target::parse("[fe80::1%25eth0]:80"),
            None,
            "no zone, as in the URL standard"
        );
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(bound).unwrap()).unwrap()
        }

        fn byte(&mut self) -> u8 {
            u8::try_from(self.below(256)).unwrap()
        }
    }

    fn sample_ipv4(rng: &mut Lcg) -> Ipv4Addr {
        match rng.below(10) {
            0 | 1 => Ipv4Addr::new(127, rng.byte(), rng.byte(), rng.byte()),
            2 => Ipv4Addr::new(0, rng.byte(), rng.byte(), rng.byte()),
            3 => Ipv4Addr::new(169, 254, rng.byte(), rng.byte()),
            4 => Ipv4Addr::new(10, rng.byte(), rng.byte(), rng.byte()),
            5 => Ipv4Addr::new(192, 168, rng.byte(), rng.byte()),
            6 => {
                let edges = [
                    Ipv4Addr::new(126, 255, 255, 255),
                    Ipv4Addr::new(128, 0, 0, 0),
                    Ipv4Addr::new(169, 253, 255, 255),
                    Ipv4Addr::new(169, 255, 0, 0),
                    Ipv4Addr::new(0, 0, 0, 0),
                    Ipv4Addr::new(1, 0, 0, 0),
                ];
                edges[rng.below(edges.len())]
            }
            _ => Ipv4Addr::new(rng.byte(), rng.byte(), rng.byte(), rng.byte()),
        }
    }

    fn format_part(rng: &mut Lcg, value: u32) -> String {
        match rng.below(4) {
            0 => format!("{value}"),
            1 => format!("0{value:o}"),
            2 => format!("0x{value:x}"),
            _ => format!("0X{value:X}"),
        }
    }

    fn whatwg_spellings(rng: &mut Lcg, ip: Ipv4Addr) -> Vec<String> {
        let [a, b, c, d] = ip.octets().map(u32::from);
        let tail2 = (c << 8) | d;
        let tail3 = (b << 16) | tail2;
        let whole = u32::from(ip);
        let dot = if rng.below(2) == 0 { "." } else { "" };
        vec![
            format!(
                "{}.{}.{}.{}{dot}",
                format_part(rng, a),
                format_part(rng, b),
                format_part(rng, c),
                format_part(rng, d)
            ),
            format!(
                "{}.{}.{}{dot}",
                format_part(rng, a),
                format_part(rng, b),
                format_part(rng, tail2)
            ),
            format!("{}.{}{dot}", format_part(rng, a), format_part(rng, tail3)),
            format!("{}{dot}", format_part(rng, whole)),
            format!("[::ffff:{ip}]"),
            format!("[::ffff:{:x}:{:x}]", (a << 8) | b, tail2),
            format!("[::{ip}]"),
        ]
    }

    #[test]
    fn whatwg_ipv4_and_mapped_v6_encodings_match_canonical_ssrf_policy() {
        let mut rng = Lcg(0x2026_1206_55af_1234);
        let mut saw_blocked = 0_usize;
        let mut saw_allowed = 0_usize;
        for _ in 0..1_500 {
            let ip = sample_ipv4(&mut rng);
            let expected_class = crate::policy::class(IpAddr::V4(ip));
            if expected_class.is_some() {
                saw_blocked += 1;
            } else {
                saw_allowed += 1;
            }
            for spelling in whatwg_spellings(&mut rng, ip) {
                let target_str = format!("{spelling}:443");
                let parsed = Target::parse(&target_str)
                    .unwrap_or_else(|| panic!("failed to parse {target_str} for {ip}"));
                let Host::Address(parsed_ip) = *parsed.host() else {
                    panic!("{target_str} silently degraded to Host::Name: {parsed}");
                };
                assert_eq!(
                    crate::policy::class(parsed_ip),
                    expected_class,
                    "SSRF class mismatch for {spelling} (canonical {ip}, parsed {parsed_ip})"
                );
            }
        }
        assert!(saw_blocked > 300 && saw_allowed > 300);
    }

    #[test]
    fn arbitrary_target_strings_never_panic_and_enforce_hostname_invariants() {
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '7', '9', 'x', 'X', '.', ':', '[', ']', '-', '_', '/', ' ', '\t',
            '\u{0}', '\u{1b}', '%', 'é',
        ];
        let mut rng = Lcg(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3_000 {
            let len = rng.below(48);
            let mut raw = String::with_capacity(len);
            for _ in 0..len {
                raw.push(ALPHABET[rng.below(ALPHABET.len())]);
            }
            if let Some(target) = Target::parse(&raw) {
                assert!(target.port() >= 1, "zero port accepted for {raw:?}");
                if let Host::Name(name) = target.host() {
                    assert!(!name.is_empty() && name.len() <= MAX_HOSTNAME_LEN);
                    assert!(!name.ends_with('.'), "trailing dot kept: {name:?}");
                    assert!(
                        name.bytes().all(|b| b.is_ascii()
                            && !b.is_ascii_uppercase()
                            && !b.is_ascii_control()),
                        "non-canonical hostname accepted: {name:?}"
                    );
                    assert!(
                        !ends_in_a_number(name),
                        "numeric-ending hostname accepted as Host::Name: {name:?} from {raw:?}"
                    );
                }
            }
        }
    }
}
