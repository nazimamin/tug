//! Destination SSRF policy for pass-through tunnels and plain HTTP forwarding.
//!
//! Blocks loopback, unspecified, link-local, and cloud metadata addresses while
//! permitting public and private LAN destinations. Hostnames are validated
//! before DNS lookup and again across every resolved IP address so DNS
//! rebinding or mixed public/loopback records cannot bypass the policy.
//!
//! In test configurations, [`Scope::allow_loopback`] admits loopback addresses
//! (while still blocking unspecified, link-local, and metadata ranges), and
//! [`Scope::loopback_only`] rejects non-loopback targets before DNS resolution.

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::connect::Host;

/// Category of IP address blocked by the destination SSRF policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BlockedClass {
    /// `127.0.0.0/8` and `::1`.
    Loopback,
    /// `0.0.0.0/8` and `::` (connecting to `0.0.0.0` routes to loopback).
    Unspecified,
    /// `169.254.0.0/16` and `fe80::/10` (includes IPv4 cloud metadata).
    LinkLocal,
    /// `fd00:ec2::254`, the IPv6 cloud metadata address inside the ULA range.
    Metadata,
}

impl BlockedClass {
    fn as_str(self) -> &'static str {
        match self {
            BlockedClass::Loopback => "loopback",
            BlockedClass::Unspecified => "unspecified",
            BlockedClass::LinkLocal => "link-local",
            BlockedClass::Metadata => "metadata",
        }
    }

    fn article(self) -> &'static str {
        match self {
            BlockedClass::Unspecified => "an",
            BlockedClass::Loopback | BlockedClass::LinkLocal | BlockedClass::Metadata => "a",
        }
    }
}

/// Forbidden IPv4 CIDR ranges as `(base, prefix_len, class)`.
const FORBIDDEN_V4: [(Ipv4Addr, u32, BlockedClass); 3] = [
    (Ipv4Addr::new(127, 0, 0, 0), 8, BlockedClass::Loopback),
    (Ipv4Addr::new(0, 0, 0, 0), 8, BlockedClass::Unspecified),
    (Ipv4Addr::new(169, 254, 0, 0), 16, BlockedClass::LinkLocal),
];

/// Forbidden IPv6 CIDR ranges. IPv4-mapped and IPv4-compatible IPv6 addresses
/// are also classified by their embedded IPv4 address.
const FORBIDDEN_V6: [(Ipv6Addr, u32, BlockedClass); 4] = [
    (Ipv6Addr::UNSPECIFIED, 128, BlockedClass::Unspecified),
    (Ipv6Addr::LOCALHOST, 128, BlockedClass::Loopback),
    (
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0),
        10,
        BlockedClass::LinkLocal,
    ),
    (
        Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
        128,
        BlockedClass::Metadata,
    ),
];

/// Returns the blocked address class for `address`, or `None` if allowed.
pub(crate) fn class(address: IpAddr) -> Option<BlockedClass> {
    match address {
        IpAddr::V4(v4) => class_v4(v4),
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            let found = FORBIDDEN_V6
                .iter()
                .find(|(base, prefix, _)| matches_cidr(bits, u128::from(*base), *prefix, 128));
            match found {
                Some((_, _, class)) => Some(*class),
                // Check embedded IPv4 addresses in `::ffff:a.b.c.d` and `::a.b.c.d`.
                None => v6.to_ipv4().and_then(class_v4),
            }
        }
    }
}

fn class_v4(v4: Ipv4Addr) -> Option<BlockedClass> {
    let bits = u128::from(u32::from(v4));
    FORBIDDEN_V4
        .iter()
        .find(|(base, prefix, _)| matches_cidr(bits, u128::from(u32::from(*base)), *prefix, 32))
        .map(|(_, _, class)| *class)
}

fn matches_cidr(address: u128, base: u128, prefix: u32, width: u32) -> bool {
    let shift = width - prefix;
    address >> shift == base >> shift
}

/// Destination policy refusal formatted into logs and 403 error responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    host: Host,
    why: RefusalReason,
}

/// Destination policy scope flags copied from proxy settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Scope {
    pub(crate) allow_loopback: bool,
    pub(crate) loopback_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefusalReason {
    /// `localhost` or a subdomain reserved for loopback by RFC 6761.
    LoopbackName,
    /// Host literal belongs to a blocked IP class.
    Address(BlockedClass),
    /// Hostname resolved to at least one IP in a blocked class.
    Resolves(IpAddr, BlockedClass),
    /// Non-loopback destination blocked in testing mode before DNS lookup.
    LoopbackOnly,
    /// Target resolves to this proxy's own listening socket (request loop).
    OwnListener,
}

impl Refused {
    pub(crate) fn own_listener(host: &Host) -> Refused {
        Refused {
            host: host.clone(),
            why: RefusalReason::OwnListener,
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = &self.host;
        match self.why {
            RefusalReason::LoopbackName => write!(f, "{host} is a loopback name"),
            RefusalReason::Address(class) => {
                write!(
                    f,
                    "{host} is {} {} address",
                    class.article(),
                    class.as_str()
                )
            }
            RefusalReason::Resolves(address, class) => write!(
                f,
                "{host} resolves to {address}, {} {} address",
                class.article(),
                class.as_str()
            ),
            RefusalReason::LoopbackOnly => {
                write!(f, "{host} is outside loopback, refused in testing mode")
            }
            RefusalReason::OwnListener => f.write_str("that is this proxy's own listener"),
        }
    }
}

/// Pre-dial failure returned by [`check`].
#[derive(Debug)]
pub(crate) enum Blocked {
    /// Blocked by the destination policy (maps to HTTP 403).
    Refused(Refused),
    /// DNS lookup failed or returned no addresses (maps to HTTP 502).
    Unresolved(io::Error),
}

impl From<Refused> for Blocked {
    fn from(refused: Refused) -> Blocked {
        Blocked::Refused(refused)
    }
}

fn is_allowed_by_override(class: BlockedClass, allow_loopback: bool) -> bool {
    allow_loopback && class == BlockedClass::Loopback
}

/// Checks `host` before any DNS lookup against reserved loopback names,
/// literal blocked ranges, and testing-mode loopback restrictions.
pub(crate) fn check_host(host: &Host, scope: Scope) -> Result<(), Refused> {
    let why = match host {
        Host::Name(name) if name.as_ref() == "localhost" || name.ends_with(".localhost") => {
            Some((RefusalReason::LoopbackName, BlockedClass::Loopback))
        }
        Host::Name(_) => None,
        Host::Address(address) => {
            class(*address).map(|class| (RefusalReason::Address(class), class))
        }
    };
    match why {
        Some((why, class)) if !is_allowed_by_override(class, scope.allow_loopback) => {
            return Err(Refused {
                host: host.clone(),
                why,
            });
        }
        Some((_, BlockedClass::Loopback)) => return Ok(()),
        Some(_) | None => {}
    }
    if scope.loopback_only {
        return Err(Refused {
            host: host.clone(),
            why: RefusalReason::LoopbackOnly,
        });
    }
    Ok(())
}

/// Validates every IP returned by DNS resolution for `host`.
///
/// A single forbidden IP refuses the entire destination so a host with both a
/// public A record and a loopback AAAA record cannot bypass the policy.
pub(crate) fn check_resolved_ips(
    host: &Host,
    addresses: impl IntoIterator<Item = IpAddr>,
    scope: Scope,
) -> Result<(), Refused> {
    for address in addresses {
        let found = class(address);
        if let Some(class) =
            found.filter(|class| !is_allowed_by_override(*class, scope.allow_loopback))
        {
            return Err(Refused {
                host: host.clone(),
                why: RefusalReason::Resolves(address, class),
            });
        }
        if scope.loopback_only && found != Some(BlockedClass::Loopback) {
            return Err(Refused {
                host: host.clone(),
                why: RefusalReason::LoopbackOnly,
            });
        }
    }
    Ok(())
}

/// Resolves `name:port` through the system resolver.
pub(crate) async fn lookup(name: String, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok(tokio::net::lookup_host((name, port)).await?.collect())
}

/// Validates `host` and resolves its allowed socket addresses using `lookup`.
///
/// Callers dial only the returned addresses without resolving again, and
/// enforce their own timeout around this future.
pub(crate) async fn check<L, F>(
    host: &Host,
    port: u16,
    scope: Scope,
    lookup: L,
) -> Result<Vec<SocketAddr>, Blocked>
where
    L: FnOnce(String, u16) -> F,
    F: Future<Output = io::Result<Vec<SocketAddr>>>,
{
    check_host(host, scope)?;
    let name = match host {
        Host::Address(address) => return Ok(vec![SocketAddr::new(*address, port)]),
        Host::Name(name) => name,
    };
    let found = lookup(name.to_string(), port)
        .await
        .map_err(Blocked::Unresolved)?;
    check_resolved_ips(host, found.iter().map(SocketAddr::ip), scope)?;
    if found.is_empty() {
        let none = io::Error::new(io::ErrorKind::NotFound, "the name has no address");
        return Err(Blocked::Unresolved(none));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(text: &str) -> Host {
        Host::parse(text).unwrap()
    }

    fn address(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn loopback_unspecified_and_link_local_are_refused_and_private_ranges_pass() {
        use BlockedClass::{LinkLocal, Loopback, Metadata, Unspecified};
        let cases = [
            // Loopback, unspecified, and link-local addresses in all supported spellings.
            ("127.0.0.1", Some(Loopback)),
            ("127.255.0.9", Some(Loopback)),
            ("::1", Some(Loopback)),
            ("::ffff:127.0.0.1", Some(Loopback)),
            ("::ffff:7f00:1", Some(Loopback)),
            ("::127.0.0.1", Some(Loopback)),
            ("0.0.0.0", Some(Unspecified)),
            ("0.1.2.3", Some(Unspecified)),
            ("::", Some(Unspecified)),
            ("169.254.169.254", Some(LinkLocal)),
            ("fe80::1", Some(LinkLocal)),
            ("FE80::1", Some(LinkLocal)),
            ("febf::1", Some(LinkLocal)),
            // Deprecated IPv4-compatible IPv6 form `::2` maps to `0.0.0.2`.
            ("::2", Some(Unspecified)),
            ("::7f00:1", Some(Loopback)),
            // Cloud metadata over IPv6.
            ("fd00:ec2::254", Some(Metadata)),
            ("FD00:EC2:0:0:0:0:0:254", Some(Metadata)),
            // Public and private (LAN) addresses and boundary checks.
            ("8.8.8.8", None),
            ("10.0.0.5", None),
            ("172.16.4.4", None),
            ("192.168.1.20", None),
            ("2001:db8::1", None),
            ("::ffff:10.0.0.5", None),
            ("fec0::1", None),
            ("fd00::1", None),
            ("fd00:ec2::253", None),
            ("fd00:ec2::1:254", None),
            ("128.0.0.0", None),
            ("126.255.255.255", None),
            ("1.0.0.0", None),
            ("169.253.255.255", None),
            ("169.255.0.0", None),
            ("fe7f:ffff::1", None),
            ("fec0::", None),
        ];
        for (written, class_of) in cases {
            assert_eq!(class(address(written)), class_of, "{written}");
        }
    }

    #[test]
    fn a_refusal_explains_why_clearly() {
        let cases = [
            ("localhost", None, Some("localhost is a loopback name")),
            ("LOCALHOST.", None, Some("localhost is a loopback name")),
            (
                "foo.localhost",
                None,
                Some("foo.localhost is a loopback name"),
            ),
            ("127.0.0.1", None, Some("127.0.0.1 is a loopback address")),
            ("[::1]", None, Some("::1 is a loopback address")),
            ("0.0.0.0", None, Some("0.0.0.0 is an unspecified address")),
            (
                "169.254.169.254",
                None,
                Some("169.254.169.254 is a link-local address"),
            ),
            (
                "[fd00:ec2::254]",
                None,
                Some("fd00:ec2::254 is a metadata address"),
            ),
            ("localtest.me", None, None),
            ("notlocalhost", None, None),
            (
                "localtest.me",
                Some("127.0.0.1"),
                Some("localtest.me resolves to 127.0.0.1, a loopback address"),
            ),
            (
                "metadata.internal",
                Some("169.254.169.254"),
                Some("metadata.internal resolves to 169.254.169.254, a link-local address"),
            ),
            ("example.com", Some("93.184.216.34"), None),
            ("nas.lan", Some("192.168.1.20"), None),
        ];
        for (name, to, why) in cases {
            let host = host(name);
            let scope = Scope::default();
            let judged = check_host(&host, scope)
                .and_then(|()| check_resolved_ips(&host, to.map(address), scope));
            let said = judged.err().map(|refused| refused.to_string());
            assert_eq!(said.as_deref(), why, "{name} {to:?}");
        }
        assert_eq!(
            Refused::own_listener(&host("127.0.0.1")).to_string(),
            "that is this proxy's own listener"
        );
    }

    /// A resolver that answers from `table`, and fails as a real one does
    /// for a name it does not know.
    fn table(
        rows: &'static [(&'static str, &'static [&'static str])],
    ) -> impl FnOnce(String, u16) -> std::future::Ready<io::Result<Vec<SocketAddr>>> {
        move |name, port| {
            let found = rows
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, addresses)| {
                    addresses
                        .iter()
                        .map(|a| SocketAddr::new(a.parse().unwrap(), port))
                        .collect()
                });
            std::future::ready(found.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
        }
    }

    const NAMES: &[(&str, &[&str])] = &[
        ("good.example", &["93.184.216.34", "2606:2800::1"]),
        ("sneaky.example", &["93.184.216.34", "::1"]),
        ("metadata.example", &["169.254.169.254"]),
        ("me.example", &["127.0.0.1"]),
        ("link.example", &["169.254.1.1"]),
        ("empty.example", &[]),
    ];

    fn scope(allow_loopback: bool) -> Scope {
        Scope {
            allow_loopback,
            loopback_only: false,
        }
    }

    async fn checked(name: &str, allow_loopback: bool) -> Result<Vec<SocketAddr>, Blocked> {
        check(&host(name), 443, scope(allow_loopback), table(NAMES)).await
    }

    fn is_refused(result: &Result<Vec<SocketAddr>, Blocked>) -> bool {
        matches!(result, Err(Blocked::Refused(_)))
    }

    fn is_unresolved(result: &Result<Vec<SocketAddr>, Blocked>) -> bool {
        matches!(result, Err(Blocked::Unresolved(_)))
    }

    #[tokio::test]
    async fn one_forbidden_address_refuses_the_name() {
        // Any single forbidden resolved address rejects the destination.
        // Allowed addresses keep the resolver's order.
        let good = checked("good.example", false).await.unwrap();
        let good: Vec<String> = good.iter().map(ToString::to_string).collect();
        assert_eq!(good, ["93.184.216.34:443", "[2606:2800::1]:443"]);
        for name in ["sneaky.example", "metadata.example"] {
            assert!(is_refused(&checked(name, false).await), "{name}");
        }
        let Err(Blocked::Refused(sneaky)) = checked("sneaky.example", false).await else {
            panic!("sneaky.example was not refused");
        };
        assert_eq!(
            sneaky.to_string(),
            "sneaky.example resolves to ::1, a loopback address"
        );
        // Resolver failures and empty results map to Unresolved (502, not 403).
        assert!(is_unresolved(&checked("missing.example", false).await));
        assert!(is_unresolved(&checked("empty.example", false).await));
    }

    #[tokio::test]
    async fn a_refused_name_and_an_address_are_never_looked_up() {
        // Obvious refusals and literal IPs never invoke DNS.
        let never = |_: String, _: u16| async { panic!("the resolver was asked") };
        let refused = check(&host("localhost"), 80, scope(false), never).await;
        assert!(is_refused(&refused));
        let lan = check(&host("10.0.0.5"), 8080, scope(false), never)
            .await
            .unwrap();
        assert_eq!(lan, [SocketAddr::from(([10, 0, 0, 5], 8080))]);
        let v6 = check(&host("[::ffff:127.0.0.1]"), 80, scope(false), never).await;
        assert!(is_refused(&v6), "a mapped loopback address");
        // Direct IP checks do not touch the system resolver either.
        let direct = check(&host("[2001:db8::1]"), 443, scope(false), lookup)
            .await
            .unwrap();
        assert_eq!(direct, [SocketAddr::new(address("2001:db8::1"), 443)]);
    }

    #[tokio::test]
    async fn the_test_allowance_admits_loopback_alone() {
        let me = checked("me.example", true).await.unwrap();
        assert_eq!(me, [SocketAddr::from(([127, 0, 0, 1], 443))]);
        assert!(is_refused(&checked("link.example", true).await));
        assert!(is_refused(&checked("me.example", false).await));
        // By name: loopback passes, while unspecified and link-local stay blocked.
        for name in ["localhost", "127.0.0.1", "[::1]", "[::ffff:127.0.0.1]"] {
            assert_eq!(check_host(&host(name), scope(true)), Ok(()), "{name}");
        }
        for name in ["0.0.0.0", "[::]", "169.254.169.254", "[fe80::1]"] {
            assert!(check_host(&host(name), scope(true)).is_err(), "{name}");
        }
    }

    #[tokio::test]
    async fn loopback_only_refuses_external_and_trailing_dot_names_without_dns_lookup() {
        let never = |_: String, _: u16| async { panic!("DNS lookup escaped testing mode") };
        let testing = Scope {
            allow_loopback: true,
            loopback_only: true,
        };
        for external in ["example.com.", "example.com", "8.8.8.8", "10.0.0.5"] {
            let result = check(&host(external), 80, testing, never).await;
            assert!(is_refused(&result), "{external}: {result:?}");
        }
        let local = check(&host("127.0.0.1"), 8080, testing, never)
            .await
            .unwrap();
        assert_eq!(local, [SocketAddr::from(([127, 0, 0, 1], 8080))]);
        let sneaky = check_resolved_ips(
            &host("localhost"),
            [address("127.0.0.1"), address("93.184.216.34")],
            testing,
        );
        assert!(sneaky.is_err());
    }
}
