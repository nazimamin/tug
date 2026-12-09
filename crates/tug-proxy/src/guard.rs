//! Browser-origin and DNS-rebinding guards for direct base-URL requests.
//!
//! Unauthenticated requests sent directly to the proxy listener pass two checks
//! before their body is read:
//!
//! 1. **Origin guard**: rejects cross-origin browser requests based on
//!    `Sec-Fetch-Site` (or `Origin` when `Sec-Fetch-Site` is absent) so web
//!    pages cannot invoke the pool.
//! 2. **Host guard**: rejects non-local `Host` headers to prevent DNS rebinding
//!    attacks from reading proxy replies.
//!
//! CLI and coding-agent clients do not attach browser fetch headers. Neither
//! guard runs inside intercepted TLS tunnels or for requests authenticated
//! with a configured proxy key.

use std::net::{IpAddr, SocketAddr};

use http::header::{HOST, HeaderName, ORIGIN};
use http::{HeaderMap, HeaderValue};
use tug_core::is_local_origin_header;
use tug_providers::ProxyRefusal;

/// The header a browser marks a request's origin with, relative to the page
/// that made it.
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

/// The values of `Sec-Fetch-Site` that are no page reaching across: the proxy's
/// own page, and an address typed in the address bar.
const SAME_SITE: [&str; 2] = ["same-origin", "none"];

/// The names a browser can reach this machine by. `::ffff:127.0.0.1` is how a
/// dual-stack listener reports loopback.
const LOCAL_NAMES: [&str; 4] = ["localhost", "127.0.0.1", "::1", "::ffff:127.0.0.1"];

/// Enforces the cross-origin and local-`Host` guards on a direct HTTP request.
pub(crate) fn check_browser(headers: &HeaderMap, listen: SocketAddr) -> Result<(), ProxyRefusal> {
    if is_cross_origin(headers) {
        return Err(ProxyRefusal::CrossOrigin);
    }
    if !is_local_host_header(headers.get(HOST), listen.ip()) {
        return Err(ProxyRefusal::ForeignHost);
    }
    Ok(())
}

/// Enforces the WebSocket upgrade guard on the base-URL listener.
///
/// Permits a loopback `Origin` header (which local WebSocket clients may send
/// without `Sec-Fetch-Site`) while still rejecting cross-site `Sec-Fetch-Site`,
/// non-loopback `Origin`, and non-local `Host` values (including bracketed
/// IPv6 `[::1]:port`).
pub(crate) fn check_ws_browser(
    headers: &HeaderMap,
    listen: SocketAddr,
) -> Result<(), ProxyRefusal> {
    let mut sites = headers.get_all(SEC_FETCH_SITE).iter();
    match (sites.next(), sites.next()) {
        (Some(_), Some(_)) => return Err(ProxyRefusal::CrossOrigin),
        (Some(site), None) if !site.is_empty() && !SAME_SITE.iter().any(|same| site == *same) => {
            return Err(ProxyRefusal::CrossOrigin);
        }
        (Some(_), None) | (None, _) => {}
    }
    let mut origins = headers.get_all(ORIGIN).iter();
    match (origins.next(), origins.next()) {
        (Some(_), Some(_)) => return Err(ProxyRefusal::CrossOrigin),
        (Some(origin), None) if !origin.is_empty() => {
            let Ok(text) = origin.to_str() else {
                return Err(ProxyRefusal::CrossOrigin);
            };
            if !text.trim().is_empty() && !is_local_origin_header(text) {
                return Err(ProxyRefusal::CrossOrigin);
            }
        }
        (Some(_), None) | (None, _) => {}
    }
    if !is_local_host_header(headers.get(HOST), listen.ip()) {
        return Err(ProxyRefusal::ForeignHost);
    }
    Ok(())
}

/// Returns `true` when browser headers indicate a cross-origin request.
///
/// `Sec-Fetch-Site` takes precedence when present. Otherwise any non-empty
/// `Origin` header is rejected. Duplicate header occurrences are always
/// rejected.
fn is_cross_origin(headers: &HeaderMap) -> bool {
    let mut sites = headers.get_all(SEC_FETCH_SITE).iter();
    match (sites.next(), sites.next()) {
        (Some(_), Some(_)) => true,
        (Some(site), None) if !site.is_empty() => !SAME_SITE.iter().any(|same| site == *same),
        (Some(_), None) | (None, _) => {
            let mut origins = headers.get_all(ORIGIN).iter();
            match (origins.next(), origins.next()) {
                (Some(_), Some(_)) => true,
                (Some(origin), None) => !origin.is_empty(),
                (None, _) => false,
            }
        }
    }
}

/// Returns `true` when `host` names loopback or this proxy's concrete bind IP.
///
/// Wildcard bind addresses (`0.0.0.0`, `::`) do not widen the allowed set.
/// Missing or empty `Host` headers are permitted for HTTP/1.0 clients.
fn is_local_host_header(host: Option<&HeaderValue>, bound: IpAddr) -> bool {
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return true;
    };
    let Some(name) = host.to_str().ok().and_then(extract_hostname) else {
        return false;
    };
    LOCAL_NAMES.contains(&name.as_str()) || (!bound.is_unspecified() && bound.to_string() == name)
}

/// Extracts the lowercased hostname from a `Host` header value, stripping any
/// port suffix and IPv6 brackets.
fn extract_hostname(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_prefix('[') {
        return rest.find(']').map(|end| rest[..end].to_owned());
    }
    let mut colons = value.match_indices(':');
    match (colons.next(), colons.next()) {
        (Some((first, _)), None) => Some(value[..first].to_owned()),
        (Some(_), Some(_)) | (None, _) => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 3457);
    const EVIL: &str = "https://evil.example";
    const HOST: (&str, &str) = ("host", "127.0.0.1:3457");

    type Pairs<'a> = &'a [(&'static str, &'a str)];

    fn headers(pairs: Pairs<'_>) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(name, value) in pairs {
            map.append(name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn at(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 3456)
    }

    /// `refusal` when `refused`, else a pass.
    fn verdict(refused: bool, refusal: ProxyRefusal) -> Result<(), ProxyRefusal> {
        if refused { Err(refusal) } else { Ok(()) }
    }

    #[test]
    fn a_page_in_a_browser_is_refused_and_a_plain_client_is_not() {
        let cases: [(Pairs<'_>, bool); 14] = [
            // Sec-Fetch-Site takes precedence, falling back to Origin when absent.
            (&[("sec-fetch-site", "same-origin"), HOST], false),
            (&[("sec-fetch-site", "none"), HOST], false),
            (&[("sec-fetch-site", "cross-site"), HOST], true),
            (&[("sec-fetch-site", "same-site"), HOST], true),
            (
                &[("sec-fetch-site", "same-origin"), ("origin", EVIL), HOST],
                false,
            ),
            (&[("origin", EVIL), HOST], true),
            (&[HOST], false),
            // Empty header values are treated as absent.
            (&[("sec-fetch-site", ""), HOST], false),
            (&[("origin", ""), HOST], false),
            (&[("sec-fetch-site", ""), ("origin", EVIL), HOST], true),
            // Duplicate headers are always rejected.
            (
                &[
                    ("sec-fetch-site", "same-origin"),
                    ("sec-fetch-site", "same-origin"),
                    HOST,
                ],
                true,
            ),
            (&[("origin", ""), ("origin", ""), HOST], true),
            // Values are matched case-sensitively as sent by browsers.
            (&[("sec-fetch-site", "Same-Origin"), HOST], true),
            // Origin check runs before Host check.
            (&[("origin", EVIL), ("host", "attacker.example")], true),
        ];
        for (pairs, refused) in cases {
            let want = verdict(refused, ProxyRefusal::CrossOrigin);
            assert_eq!(check_browser(&headers(pairs), LOOPBACK), want, "{pairs:?}");
        }
    }

    #[test]
    fn a_host_that_names_another_machine_is_refused() {
        let same = ("sec-fetch-site", "same-origin");
        let cases: [(Pairs<'_>, &str, bool); 11] = [
            // A rebound name is refused even on loopback with same-origin.
            (&[("host", "attacker.example"), same], "127.0.0.1", true),
            // Standard local browser host spellings are accepted.
            (&[("host", "localhost:3457"), same], "127.0.0.1", false),
            (&[("host", "127.0.0.1:3457"), same], "127.0.0.1", false),
            (&[("host", "[::1]:3457"), same], "127.0.0.1", false),
            (&[("host", "LocalHost"), same], "127.0.0.1", false),
            // A concrete bind IP is accepted, while wildcard binds widen nothing.
            (&[("host", "192.0.2.10:3456")], "192.0.2.10", false),
            (&[("host", "192.0.2.11:3456")], "192.0.2.10", true),
            (&[("host", "0.0.0.0:3456")], "0.0.0.0", true),
            (&[("host", "localhost:3456")], "0.0.0.0", false),
            (&[("host", "[::]:3456")], "::", true),
            // An HTTP/1.0 request without Host is permitted.
            (&[], "127.0.0.1", false),
        ];
        for (pairs, bound, refused) in cases {
            let want = verdict(refused, ProxyRefusal::ForeignHost);
            assert_eq!(
                check_browser(&headers(pairs), at(bound)),
                want,
                "{pairs:?} at {bound}"
            );
        }
        // Non-UTF-8 Host headers are refused.
        let mut binary = HeaderMap::new();
        binary.insert(
            HOST.0,
            HeaderValue::from_bytes(b"\xff\xfe.example").unwrap(),
        );
        assert_eq!(
            check_browser(&binary, LOOPBACK),
            Err(ProxyRefusal::ForeignHost)
        );
    }

    #[test]
    fn the_host_is_parsed_correctly() {
        let cases: [(Option<&str>, &str, bool); 17] = [
            (Some("localhost"), "127.0.0.1", true),
            (Some("localhost:3456"), "127.0.0.1", true),
            (Some("127.0.0.1:3456"), "127.0.0.1", true),
            (Some("[::1]:3456"), "127.0.0.1", true),
            (Some("::1"), "127.0.0.1", true),
            (Some(""), "127.0.0.1", true),
            (None, "127.0.0.1", true),
            (Some("attacker.example"), "127.0.0.1", false),
            (Some("127.0.0.1.attacker.example"), "127.0.0.1", false),
            (Some("localhost.attacker.example"), "127.0.0.1", false),
            (Some("[::1"), "127.0.0.1", false),
            (Some("192.0.2.10:1"), "192.0.2.10", true),
            (Some("[fe80::1]:1"), "fe80::1", true),
            (Some("0.0.0.0"), "0.0.0.0", false),
            (Some("::"), "::", false),
            (Some("[::ffff:127.0.0.1]:3456"), "127.0.0.1", true),
            (Some("[FE80::1]"), "fe80::1", true),
        ];
        for (host, bound, local) in cases {
            let value = host.map(|host| HeaderValue::from_str(host).unwrap());
            let named = is_local_host_header(value.as_ref(), bound.parse().unwrap());
            assert_eq!(named, local, "{host:?} at {bound}");
        }
    }
}
