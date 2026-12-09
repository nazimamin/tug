//! Plain HTTP/HTTPS forwarding for absolute-URI requests from `HTTP_PROXY` clients.
//!
//! Forwards requests directly to the target host using the client's own
//! headers without involving pooled accounts or stamping correlation IDs. The
//! SSRF destination policy runs before dialing, the connector dials only the
//! validated addresses (preventing DNS rebinding), and requests targeting this
//! proxy's own listener are refused to prevent loops.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName,
    PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, Request, Response, Uri};
use hyper::body::Incoming;
use tug_core::net::{Connector, Lane, Origin};
use tug_core::{API_KEY_HEADER, KeyRing};
use tug_providers::{ProxyRefusal, strip_nominated_hop_headers, strip_overage_headers};

use crate::connect::Host;
use crate::path::body;
use crate::policy::{self, Blocked, BlockedClass, Refused, Scope};
use crate::proxy::Shared;
use crate::reply::{self, Body};

/// Timeout for DNS resolution before forwarding. TCP connect uses the connector timeout.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");
const HTTP2_SETTINGS: HeaderName = HeaderName::from_static("http2-settings");

/// Hop-by-hop and proxy-only request headers stripped before forwarding.
///
/// `host` is regenerated from the target URI. Destination credentials, cookies,
/// and `accept-encoding` stay intact.
const NOT_FORWARDED: [HeaderName; 10] = [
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

/// Hop-by-hop reply headers stripped before returning to the client.
///
/// Bodies pass through undecoded, so `content-length` and `content-encoding`
/// are preserved.
const NOT_RETURNED: [HeaderName; 8] = [
    CONNECTION,
    KEEP_ALIVE,
    TRANSFER_ENCODING,
    UPGRADE,
    PROXY_CONNECTION,
    TE,
    TRAILER,
    HTTP2_SETTINGS,
];

/// Request headers that RFC 9110 section 7.6.1 `Connection` nomination may
/// never strip from a forwarded request.
const PROTECTED_FORWARDED: [HeaderName; 4] = [AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST];

/// Reply headers that RFC 9110 section 7.6.1 `Connection` nomination may
/// never strip from a forwarded reply. Plain forwarding preserves
/// `content-length`, so it stays protected here too.
const PROTECTED_RETURNED: [HeaderName; 3] = [CONTENT_LENGTH, CONTENT_TYPE, CONTENT_ENCODING];

/// Where a forwarded request goes: the origin the connector dials, the host
/// the policy judges, and the port.
#[derive(Debug)]
struct Destination {
    origin: Origin,
    host: Host,
    port: u16,
    /// The URL's host with its port when it names one other than the scheme's,
    /// as a refusal names it.
    named: String,
}

impl Destination {
    /// The destination of an absolute URL: `http` or `https`, a host the proxy
    /// can read, and no user. `None` for anything else, which is a 400.
    fn of(uri: &Uri) -> Option<Destination> {
        let origin = Origin::try_from(uri).ok()?;
        let default = if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        };
        let port = uri.port_u16().unwrap_or(default);
        let written = uri.host()?;
        let host = Host::parse(written)?;
        let shown = match &host {
            Host::Address(IpAddr::V6(v6)) => format!("[{v6}]"),
            Host::Address(IpAddr::V4(_)) | Host::Name(_) => host.to_string(),
        };
        let named = match uri.port_u16() {
            Some(port) if port != default => format!("{shown}:{port}"),
            Some(_) | None => shown,
        };
        Some(Destination {
            origin,
            host,
            port,
            named,
        })
    }
}

/// Forwards an absolute-URI request directly after enforcing the SSRF policy.
///
/// Refusals before dialing drain the request body (up to `max_body_bytes`) so the
/// client's HTTP/1.1 connection can stay open.
pub(crate) async fn forward_request(
    shared: &Shared,
    ring: &KeyRing,
    request: Request<Incoming>,
) -> Response<Body> {
    let Some(destination) = Destination::of(request.uri()) else {
        tracing::debug!("a forwarded request named no destination the proxy can reach; 400");
        let refusal = reply::own(ProxyRefusal::MalformedForward.reply());
        return body::drain_and_reply(request, shared.max_body_bytes, refusal).await;
    };
    // Log only the parsed host and port. Paths, queries, and headers may carry secrets.
    tracing::debug!(host = %destination.host, port = destination.port, "a request to forward");
    let judged = resolve_and_check_addresses(
        &destination,
        shared.policy_scope,
        shared.listen,
        policy::lookup,
    );
    let addresses = match judged.await {
        Ok(addresses) => addresses,
        Err(refusal) => {
            let refusal = reply::own(refusal.reply());
            return body::drain_and_reply(request, shared.max_body_bytes, refusal).await;
        }
    };
    let (parts, body) = request.into_parts();
    let mut outgoing = Request::new(body);
    *outgoing.method_mut() = parts.method;
    *outgoing.uri_mut() = parts.uri;
    *outgoing.headers_mut() = prepare_forwarded_headers(&parts.headers, ring);
    send(
        shared.core.net(),
        &destination,
        &addresses,
        outgoing,
        shared.core.wire_policy().strip_overage_headers(),
    )
    .await
}

/// Sends `request` exclusively to the pre-validated `addresses` of `destination`.
async fn send<B>(
    net: &Connector,
    destination: &Destination,
    addresses: &[SocketAddr],
    request: Request<B>,
    strip_overage: bool,
) -> Response<Body>
where
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match net
        .pipe(
            Lane::Ephemeral,
            &destination.origin,
            Some(addresses),
            net.limits().pipe_timeouts(),
            request,
        )
        .await
    {
        Ok(incoming) => {
            let mut response = Response::new(Body::pipe(incoming.body));
            *response.status_mut() = incoming.status;
            *response.headers_mut() = prepare_returned_headers(incoming.headers, strip_overage);
            response
        }
        Err(cause) => {
            let (host, port) = (&destination.host, destination.port);
            tracing::info!(%host, port, %cause, "a forwarded request could not reach its destination");
            reply::own(ProxyRefusal::Unreachable.reply())
        }
    }
}

/// Resolves and validates `destination` against the SSRF policy and own-listener
/// loop guard within [`LOOKUP_TIMEOUT`].
async fn resolve_and_check_addresses<L, F>(
    destination: &Destination,
    scope: Scope,
    listen: SocketAddr,
    lookup: L,
) -> Result<Vec<SocketAddr>, ProxyRefusal>
where
    L: FnOnce(String, u16) -> F,
    F: Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    let (host, port) = (&destination.host, destination.port);
    let checking = policy::check(host, port, scope, lookup);
    let refused = |refused: Refused| {
        tracing::info!(%host, port, why = %refused, "a forwarded request was refused by the destination policy");
        ProxyRefusal::forward_refused(&destination.named, &refused.to_string())
    };
    let addresses = match tokio::time::timeout(LOOKUP_TIMEOUT, checking).await {
        Ok(Ok(addresses)) => addresses,
        Ok(Err(Blocked::Refused(why))) => return Err(refused(why)),
        Ok(Err(Blocked::Unresolved(error))) => {
            tracing::info!(%host, port, %error, "a forwarded request's destination has no address");
            return Err(ProxyRefusal::Unreachable);
        }
        Err(_) => {
            tracing::info!(%host, port, "a forwarded request's destination was not found in 30 seconds");
            return Err(ProxyRefusal::Unreachable);
        }
    };
    if addresses
        .iter()
        .any(|address| is_own_listener(*address, listen))
    {
        return Err(refused(Refused::own_listener(host)));
    }
    Ok(addresses)
}

fn is_own_listener(address: SocketAddr, listen: SocketAddr) -> bool {
    address.port() == listen.port()
        && (policy::class(address.ip()) == Some(BlockedClass::Loopback)
            || address.ip() == listen.ip())
}

/// Filters client request headers for plain forwarding, stripping any proxy API
/// key header that matched a configured proxy key while preserving
/// destination-owned keys.
fn prepare_forwarded_headers(headers: &HeaderMap, ring: &KeyRing) -> HeaderMap {
    let mut kept = headers.clone();
    strip_nominated_hop_headers(&mut kept, &PROTECTED_FORWARDED);
    for name in &NOT_FORWARDED {
        kept.remove(name);
    }
    let strip_key = kept
        .get(&API_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| ring.matches_configured_key(v));
    if strip_key {
        kept.remove(&API_KEY_HEADER);
    }
    kept
}

fn prepare_returned_headers(mut headers: HeaderMap, strip_overage: bool) -> HeaderMap {
    strip_nominated_hop_headers(&mut headers, &PROTECTED_RETURNED);
    for name in &NOT_RETURNED {
        headers.remove(name);
    }
    if strip_overage {
        strip_overage_headers(&mut headers);
    }
    headers
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    fn destination(url: &str) -> Destination {
        Destination::of(&url.parse::<Uri>().unwrap()).unwrap()
    }

    const LISTEN: &str = "127.0.0.1:3457";

    fn listen() -> SocketAddr {
        LISTEN.parse().unwrap()
    }

    #[test]
    fn a_destination_is_an_http_url_with_a_host_and_no_user() {
        // Explicit non-default ports are preserved in `named`.
        let named = |url: &str| destination(url).named;
        assert_eq!(named("http://Example.org/x"), "example.org");
        assert_eq!(named("http://example.org:80/x"), "example.org");
        assert_eq!(named("https://example.org:443/x"), "example.org");
        assert_eq!(named("http://example.org:8080/x"), "example.org:8080");
        assert_eq!(destination("https://example.org/").port, 443);
        assert_eq!(destination("http://[::1]:81/").named, "[::1]:81");
        for refused in [
            "ftp://example.org/x",
            "http://user:pw@example.org/",
            "http://a*b/",
        ] {
            let uri = refused.parse::<Uri>().unwrap();
            assert!(Destination::of(&uri).is_none(), "{refused}");
        }
    }

    fn scope(allow_loopback: bool) -> Scope {
        Scope {
            allow_loopback,
            loopback_only: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_does_not_answer_in_30_seconds_is_a_502() {
        let started = tokio::time::Instant::now();
        let never = |_: String, _: u16| std::future::pending::<io::Result<Vec<SocketAddr>>>();
        let judged = resolve_and_check_addresses(
            &destination("http://slow.example/"),
            scope(false),
            listen(),
            never,
        )
        .await;
        assert_eq!(judged, Err(ProxyRefusal::Unreachable));
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn a_refusal_names_its_reason_once_and_the_own_listener_is_refused() {
        let to = |addresses: &'static [&'static str]| {
            move |_: String, port: u16| {
                let found = addresses
                    .iter()
                    .map(|a| SocketAddr::new(a.parse().unwrap(), port))
                    .collect();
                std::future::ready(io::Result::Ok(found))
            }
        };
        let sneaky = destination("http://sneaky.example:8080/x");
        let judged = resolve_and_check_addresses(
            &sneaky,
            scope(false),
            listen(),
            to(&["93.184.216.34", "::1"]),
        )
        .await;
        let said = judged.unwrap_err().reply();
        let body = String::from_utf8(said.body().to_vec()).unwrap();
        assert_eq!(said.status(), http::StatusCode::FORBIDDEN);
        assert_eq!(body.matches("refused").count(), 1, "{body}");
        assert!(
            body.contains("Forward to sneaky.example:8080 refused: sneaky.example resolves to ::1, a loopback address"),
            "{body}"
        );
        // With allow_loopback, loopback passes, but the proxy's own listener is still refused.
        for url in [
            "http://127.0.0.1:3457/",
            "http://localhost:3457/",
            "http://[::ffff:127.0.0.1]:3457/",
        ] {
            let own = destination(url);
            let judged =
                resolve_and_check_addresses(&own, scope(true), listen(), to(&["127.0.0.1"])).await;
            let body = judged.unwrap_err().reply();
            let body = String::from_utf8(body.body().to_vec()).unwrap();
            assert!(
                body.contains("that is this proxy's own listener"),
                "{url}: {body}"
            );
        }
        // A proxy bound to a LAN address is its own listener there too.
        let lan: SocketAddr = "10.0.0.5:3457".parse().unwrap();
        let on_lan = destination("http://10.0.0.5:3457/");
        let judged = resolve_and_check_addresses(&on_lan, scope(false), lan, to(&[])).await;
        assert!(judged.is_err(), "{judged:?}");
        let other = destination("http://127.0.0.1:3458/");
        let judged = resolve_and_check_addresses(&other, scope(true), listen(), to(&[])).await;
        assert_eq!(judged.unwrap(), [SocketAddr::from(([127, 0, 0, 1], 3458))]);
        // A name with no address maps to 502 Unreachable, not 403 Refused.
        let empty = destination("http://empty.example/");
        assert_eq!(
            resolve_and_check_addresses(&empty, scope(false), listen(), to(&[])).await,
            Err(ProxyRefusal::Unreachable)
        );
    }

    #[tokio::test]
    async fn the_addresses_checked_are_the_ones_dialed() {
        // A name the resolver never sees: the policy's lookup gave this
        // address, and the dial goes there without resolving the name again.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(tokio::io::AsyncReadExt::read_u8(&mut stream).await.unwrap());
            }
            let answer = b"HTTP/1.1 204 No Content\r\nx-reached: yes\r\n\r\n";
            tokio::io::AsyncWriteExt::write_all(&mut stream, answer)
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        });
        let (tasks, cancel) = (
            tokio_util::task::TaskTracker::new(),
            tokio_util::sync::CancellationToken::new(),
        );
        let origin = Origin::try_from(&"http://upstream.example".parse::<Uri>().unwrap()).unwrap();
        let net = Connector::new(origin, tug_core::net::Limits::default(), tasks, cancel).unwrap();
        let unresolvable = destination(&format!(
            "http://never-resolved.invalid:{}/x",
            address.port()
        ));
        let request = Request::get("http://never-resolved.invalid/x")
            .body(http_body_util::Empty::<Bytes>::new())
            .unwrap();
        let reply = send(&net, &unresolvable, &[address], request, true).await;
        assert_eq!(reply.status(), http::StatusCode::NO_CONTENT);
        assert_eq!(reply.headers()["x-reached"], "yes");
        let head = serving.await.unwrap();
        assert!(head.starts_with("GET /x HTTP/1.1\r\n"), "{head}");
        let host = format!("host: never-resolved.invalid:{}\r\n", address.port());
        assert!(head.to_ascii_lowercase().contains(&host), "{head}");
    }

    #[test]
    fn hop_headers_stay_behind_both_ways_and_the_rest_goes_as_it_came() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("host", "proxy"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("proxy-authorization", "Basic x"),
            ("proxy-connection", "keep-alive"),
            ("te", "trailers"),
            ("authorization", "Bearer theirs"),
            ("x-api-key", "theirs"),
            ("accept-encoding", "gzip"),
            ("content-length", "3"),
        ] {
            headers.insert(HeaderName::from_static(name), value.parse().unwrap());
        }
        let up = prepare_forwarded_headers(&headers, &KeyRing::default());
        let mut names: Vec<&str> = up.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        let kept = [
            "accept-encoding",
            "authorization",
            "content-length",
            "x-api-key",
        ];
        assert_eq!(names, kept);
        let mut back = HeaderMap::new();
        for (name, value) in [
            ("connection", "close"),
            ("transfer-encoding", "chunked"),
            ("http2-settings", "x"),
            ("trailer", "x"),
            ("content-length", "3"),
            ("content-encoding", "gzip"),
            ("x-served-by", "target"),
        ] {
            back.insert(HeaderName::from_static(name), value.parse().unwrap());
        }
        let mut names: Vec<String> = prepare_returned_headers(back, true)
            .keys()
            .map(|name| name.as_str().to_owned())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["content-encoding", "content-length", "x-served-by"]);
    }

    #[test]
    fn connection_nominated_hop_headers_strip_on_forwarded_requests_while_mandatory_headers_stay() {
        let mut request = HeaderMap::new();
        for (name, value) in [
            ("connection", "x-custom-hop, authorization, content-length"),
            ("connection", "content-type, host, x-second-hop"),
            ("proxy-connection", "keep-alive"),
            ("x-custom-hop", "drop-me"),
            ("x-second-hop", "drop-me-too"),
            ("authorization", "Bearer destination-secret"),
            ("content-length", "42"),
            ("content-type", "application/json"),
            ("host", "proxy.local"),
            ("x-keep", "stays"),
        ] {
            request.append(HeaderName::from_static(name), value.parse().unwrap());
        }
        let up = prepare_forwarded_headers(&request, &KeyRing::default());
        let mut names: Vec<&str> = up.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["authorization", "content-length", "content-type", "x-keep"]
        );
        assert_eq!(up["authorization"], "Bearer destination-secret");
        assert_eq!(up["content-length"], "42");
        assert_eq!(up["content-type"], "application/json");
        assert_eq!(up["x-keep"], "stays");
    }

    #[test]
    fn connection_nominated_hop_headers_strip_on_returned_replies_while_mandatory_headers_stay() {
        let mut reply = HeaderMap::new();
        for (name, value) in [
            (
                "connection",
                "x-reply-hop, content-length, content-type, content-encoding",
            ),
            ("connection", "x-reply-hop-2"),
            ("proxy-connection", "keep-alive"),
            ("x-reply-hop", "drop-me"),
            ("x-reply-hop-2", "drop-me-too"),
            ("content-length", "12"),
            ("content-type", "text/plain"),
            ("content-encoding", "br"),
            ("x-served-by", "target"),
        ] {
            reply.append(HeaderName::from_static(name), value.parse().unwrap());
        }
        let down = prepare_returned_headers(reply, true);
        let mut names: Vec<&str> = down.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "content-encoding",
                "content-length",
                "content-type",
                "x-served-by",
            ]
        );
        assert_eq!(down["content-length"], "12");
        assert_eq!(down["content-type"], "text/plain");
        assert_eq!(down["content-encoding"], "br");
        assert_eq!(down["x-served-by"], "target");
    }
}
