//! Outbound proxy tunnel handshakes for per-account egress routing, global
//! `proxy.upstream_proxy`, and `sx.org` residential proxies.
//!
//! Handshakes run directly over `tokio::net::TcpStream` and `tokio-rustls`
//! with no extra third-party crates. Any bytes received past a proxy's reply
//! are preserved in [`PrefixedStream`] so the TLS or HTTP/1.1 layer above sees
//! the complete byte stream. Proxy passwords never appear in error text.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::{Buf, Bytes};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tug_config::{RoutingScheme, RoutingUrl};
use tug_providers::Cause;

use super::Origin;
use super::cause;
use super::dial::Dialer;

/// Default timeout for an account routing proxy's tunnel setup and separately
/// for its TLS handshake. Overridable via `TUG_ROUTING_TIMEOUT_MS` for tests.
pub(crate) const DEFAULT_ROUTING_TIMEOUT: Duration = Duration::from_secs(20);

/// Separate tunnel and TLS handshake timeout for fleet `upstream_proxy` and
/// `sx.org` residential exits.
pub(crate) const FLEET_PROXY_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for pre-save [`check_routing`] probes.
pub(crate) const CHECK_ROUTING_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum HTTP `CONNECT` reply header size.
const CONNECT_HEADER_MAX: usize = 65_536;

/// Maximum buffered SOCKS5 reply bytes (VER + REP + RSV + ATYP + 1 + 255 + 2).
const SOCKS5_REPLY_MAX: usize = 262;

/// TCP keepalive settings matching direct upstream sockets.
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(60);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Which egress tier selected this proxy. Determines timeouts and whether a
/// dial/handshake failure classifies as [`Cause::RoutingFailed`] (account-level
/// failover cooldown) or an ordinary transport [`Cause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EgressKind {
    /// Per-account `accounts.<name>.routing` proxy.
    AccountRouting,
    /// Global `proxy.upstream_proxy` or `HTTPS_PROXY`/`ALL_PROXY`.
    FleetProxy,
    /// Provisioned `sx.org` residential proxy.
    Sx,
}

/// Resolved outbound proxy chosen for one dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EgressProxy {
    /// Parsed routing URL (credentials redacted in `Debug`/`Display`).
    pub(crate) url: RoutingUrl,
    /// Egress tier that chose this proxy.
    pub(crate) kind: EgressKind,
}

impl EgressProxy {
    /// Timeout applied separately to tunnel setup and to TLS over the tunnel.
    pub(crate) fn timeout(&self) -> Duration {
        match self.kind {
            EgressKind::AccountRouting => routing_timeout(),
            EgressKind::FleetProxy | EgressKind::Sx => FLEET_PROXY_TIMEOUT,
        }
    }

    /// Maps a tunnel failure into the [`Cause`] the pool learns from.
    pub(crate) fn map_error(&self, err: &TunnelError) -> Cause {
        match self.kind {
            EgressKind::AccountRouting => Cause::RoutingFailed,
            EgressKind::FleetProxy | EgressKind::Sx => err.cause,
        }
    }
}

/// Active account-routing dial/TLS timeout, honouring `TUG_ROUTING_TIMEOUT_MS`
/// when set to a positive integer number of milliseconds.
#[must_use]
pub(crate) fn routing_timeout() -> Duration {
    std::env::var("TUG_ROUTING_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(DEFAULT_ROUTING_TIMEOUT, Duration::from_millis)
}

/// Result of a pre-save [`Connector::check_routing`](crate::net::Connector::check_routing) probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingCheck {
    /// Whether the tunnel (and TLS handshake, for `https` targets) succeeded.
    pub ok: bool,
    /// Target `host[:port]` probed.
    pub host: String,
    /// Round-trip duration in milliseconds when `ok` is true.
    pub ms: Option<u64>,
    /// Masked error message when `ok` is false (never contains proxy password).
    pub error: Option<String>,
}

/// Failure establishing a proxy tunnel. Its `Display` text never includes any
/// proxy password.
#[derive(Debug, Clone)]
pub(crate) struct TunnelError {
    pub(crate) cause: Cause,
    pub(crate) message: String,
}

impl TunnelError {
    fn new(cause: Cause, message: impl Into<String>) -> Self {
        Self {
            cause,
            message: message.into(),
        }
    }
}

impl fmt::Display for TunnelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TunnelError {}

/// Stream wrapper that yields unread bytes left over after a proxy handshake
/// before reading from the underlying socket.
pub(crate) struct PrefixedStream<S> {
    prefix: Bytes,
    inner: S,
}

impl<S> PrefixedStream<S> {
    /// Wraps `inner` with `prefix` bytes queued ahead of it.
    pub(crate) fn new(inner: S, prefix: Bytes) -> Self {
        Self { prefix, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.prefix.is_empty() {
            let take = this.prefix.len().min(buf.remaining());
            buf.put_slice(&this.prefix[..take]);
            this.prefix.advance(take);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Opens a tunnel through `proxy` to `(target_host, target_port)` within
/// `timeout` (covering proxy DNS/TCP connect and the proxy protocol handshake).
pub(crate) async fn open_tunnel(
    proxy: &RoutingUrl,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<PrefixedStream<TcpStream>, TunnelError> {
    let label = proxy.masked();
    let bare_target = target_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(target_host);
    let fut = async {
        let sock = connect_proxy_tcp(proxy, &label).await?;
        match proxy.scheme() {
            RoutingScheme::Http => {
                handshake_http_connect(sock, proxy, bare_target, target_port, &label).await
            }
            RoutingScheme::Socks5 | RoutingScheme::Socks5h => {
                handshake_socks5(sock, proxy, bare_target, target_port, &label).await
            }
            RoutingScheme::Socks4 | RoutingScheme::Socks4a => {
                handshake_socks4(sock, proxy, bare_target, target_port, &label).await
            }
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .unwrap_or_else(|_| {
            Err(TunnelError::new(
                Cause::ConnectTimeout,
                format!(
                    "proxy {label} handshake timed out after {}ms",
                    timeout.as_millis()
                ),
            ))
        })
}

/// Proves a routing proxy can tunnel (and complete TLS for `https` targets) to
/// `target` without sending an HTTP request. Never panics or rejects.
pub(crate) async fn check_routing(
    dialer: &Dialer,
    proxy: &RoutingUrl,
    target: &Origin,
    timeout: Duration,
) -> RoutingCheck {
    let host = target.authority_str().to_owned();
    let started = Instant::now();
    let tunnel = match open_tunnel(proxy, target.host(), target.port(), timeout).await {
        Ok(stream) => stream,
        Err(err) => {
            return RoutingCheck {
                ok: false,
                host,
                ms: None,
                error: Some(err.message),
            };
        }
    };
    if let Some(server_name) = target.server_name() {
        let tls = tokio::time::timeout(
            timeout,
            dialer.connect_tls_ephemeral(server_name.clone(), tunnel),
        )
        .await;
        match tls {
            Ok(Ok(_tls_stream)) => {}
            Ok(Err(err)) => {
                return RoutingCheck {
                    ok: false,
                    host,
                    ms: None,
                    error: Some(format!(
                        "proxy {} TLS handshake failed: {err}",
                        proxy.masked()
                    )),
                };
            }
            Err(_) => {
                return RoutingCheck {
                    ok: false,
                    host,
                    ms: None,
                    error: Some(format!(
                        "proxy {} TLS handshake timed out after {}ms",
                        proxy.masked(),
                        timeout.as_millis()
                    )),
                };
            }
        }
    }
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    RoutingCheck {
        ok: true,
        host,
        ms: Some(elapsed_ms),
        error: None,
    }
}

async fn connect_proxy_tcp(proxy: &RoutingUrl, label: &str) -> Result<TcpStream, TunnelError> {
    let addrs: Vec<SocketAddr> = match proxy.host().parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, proxy.port())],
        Err(_) => tokio::net::lookup_host((proxy.host(), proxy.port()))
            .await
            .map_err(|err| {
                TunnelError::new(
                    Cause::NameNotFound,
                    format!("proxy {label} DNS lookup failed: {err}"),
                )
            })?
            .collect(),
    };
    let sock = super::connect::first_of(&addrs).await.map_err(|cause| {
        TunnelError::new(cause, format!("proxy {label} TCP connect failed ({cause})"))
    })?;
    sock.set_nodelay(true)
        .map_err(|err| TunnelError::new(cause::of_io(&err), format!("proxy {label}: {err}")))?;
    let keepalive = TcpKeepalive::new()
        .with_time(KEEP_ALIVE_IDLE)
        .with_interval(KEEP_ALIVE_INTERVAL);
    SockRef::from(&sock)
        .set_tcp_keepalive(&keepalive)
        .map_err(|err| TunnelError::new(cause::of_io(&err), format!("proxy {label}: {err}")))?;
    Ok(sock)
}

/// HTTP `CONNECT` tunnel.
async fn handshake_http_connect(
    mut sock: TcpStream,
    proxy: &RoutingUrl,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<PrefixedStream<TcpStream>, TunnelError> {
    let authority = format_connect_authority(bare_target, target_port);
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(user) = proxy.username() {
        let raw = format!("{user}:{}", proxy.password().unwrap_or(""));
        let encoded = BASE64.encode(raw.as_bytes());
        head.push_str("Proxy-Authorization: Basic ");
        head.push_str(&encoded);
        head.push_str("\r\n");
    }
    head.push_str("Proxy-Connection: keep-alive\r\n\r\n");
    sock.write_all(head.as_bytes()).await.map_err(|err| {
        TunnelError::new(
            cause::of_io(&err),
            format!("proxy {label} CONNECT write failed: {err}"),
        )
    })?;

    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos;
        }
        if buf.len() > CONNECT_HEADER_MAX {
            return Err(TunnelError::new(
                Cause::Other,
                format!("proxy {label} CONNECT response too large"),
            ));
        }
        let n = sock.read(&mut chunk).await.map_err(|err| {
            TunnelError::new(
                cause::of_io(&err),
                format!("proxy {label} CONNECT read failed: {err}"),
            )
        })?;
        if n == 0 {
            return Err(TunnelError::new(
                Cause::ConnectionReset,
                format!("proxy {label} closed connection during CONNECT"),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let status_end = find_crlf(&buf[..header_end]).unwrap_or(header_end);
    let status_line = String::from_utf8_lossy(&buf[..status_end]);
    if !is_connect_200(&status_line) {
        return Err(TunnelError::new(
            Cause::Other,
            format!("proxy {label} refused CONNECT: {status_line}"),
        ));
    }
    let rest = Bytes::copy_from_slice(&buf[header_end + 4..]);
    Ok(PrefixedStream::new(sock, rest))
}

fn format_connect_authority(bare_host: &str, port: u16) -> String {
    if bare_host.parse::<Ipv6Addr>().is_ok() {
        format!("[{bare_host}]:{port}")
    } else {
        format!("{bare_host}:{port}")
    }
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

fn is_connect_200(status_line: &str) -> bool {
    let Some(rest) = status_line.strip_prefix("HTTP/") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 7
        || !bytes[0].is_ascii_digit()
        || bytes[1] != b'.'
        || !bytes[2].is_ascii_digit()
    {
        return false;
    }
    let after_ver = rest[3..].trim_start_matches([' ', '\t']);
    after_ver.starts_with("200")
        && after_ver
            .as_bytes()
            .get(3)
            .is_none_or(|b| matches!(b, b' ' | b'\t'))
}

/// SOCKS5 / SOCKS5h tunnel handshake (RFC 1928 and RFC 1929).
async fn handshake_socks5(
    mut sock: TcpStream,
    proxy: &RoutingUrl,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<PrefixedStream<TcpStream>, TunnelError> {
    let target_body = build_socks5_target(proxy.scheme(), bare_target, target_port, label).await?;
    let mut reader = BufReaderState::new(&mut sock, label);

    socks5_negotiate(&mut reader, proxy, label).await?;

    let mut connect_req = Vec::with_capacity(3 + target_body.len());
    connect_req.extend_from_slice(&[0x05, 0x01, 0x00]);
    connect_req.extend_from_slice(&target_body);
    reader.write_all(&connect_req).await?;

    socks5_read_reply(&mut reader, bare_target, target_port, label).await?;
    let rest = reader.into_rest();
    Ok(PrefixedStream::new(sock, rest))
}

async fn socks5_negotiate(
    reader: &mut BufReaderState<'_>,
    proxy: &RoutingUrl,
    label: &str,
) -> Result<(), TunnelError> {
    let greeting: &[u8] = if proxy.username().is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    reader.write_all(greeting).await?;

    let head = reader.read_exact_slice(2, "SOCKS5").await?;
    if head[0] != 0x05 {
        return Err(TunnelError::new(
            Cause::Other,
            format!(
                "proxy {label}: not a SOCKS5 proxy (greeting version {})",
                head[0]
            ),
        ));
    }
    match head[1] {
        0x00 => Ok(()),
        0x02 if proxy.username().is_some() => socks5_auth(reader, proxy, label).await,
        0xff => {
            let hint = if proxy.username().is_some() {
                ""
            } else {
                " (it may require credentials)"
            };
            Err(TunnelError::new(
                Cause::Other,
                format!(
                    "proxy {label}: SOCKS5 proxy accepts no offered authentication method{hint}"
                ),
            ))
        }
        other => Err(TunnelError::new(
            Cause::Other,
            format!("proxy {label}: SOCKS5 proxy chose unsupported auth method 0x{other:02x}"),
        )),
    }
}

async fn socks5_read_reply(
    reader: &mut BufReaderState<'_>,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<(), TunnelError> {
    // Judge VER and REP before sizing BND.ADDR so a proxy refusing CONNECT with
    // ATYP=0 or a short reply surfaces the real refusal reason.
    let reply_head = reader.read_exact_slice(2, "SOCKS5").await?;
    if reply_head[0] != 0x05 {
        return Err(TunnelError::new(
            Cause::Other,
            format!(
                "proxy {label}: not a SOCKS5 proxy (reply version {})",
                reply_head[0]
            ),
        ));
    }
    if reply_head[1] != 0x00 {
        return Err(TunnelError::new(
            Cause::Other,
            format!(
                "proxy {label}: SOCKS5 CONNECT to {bare_target}:{target_port} failed: {}",
                socks5_rep_reason(reply_head[1])
            ),
        ));
    }
    let rsv_atyp = reader.read_exact_slice(2, "SOCKS5").await?;
    let addr_len = match rsv_atyp[1] {
        0x01 => 4_usize,
        0x04 => 16_usize,
        0x03 => usize::from(reader.read_exact_slice(1, "SOCKS5").await?[0]),
        other => {
            return Err(TunnelError::new(
                Cause::Other,
                format!("proxy {label}: SOCKS5 reply has unknown address type {other}"),
            ));
        }
    };
    let _ = reader.read_exact_slice(addr_len + 2, "SOCKS5").await?;
    Ok(())
}

async fn socks5_auth(
    reader: &mut BufReaderState<'_>,
    proxy: &RoutingUrl,
    label: &str,
) -> Result<(), TunnelError> {
    let uname = proxy.username().unwrap_or("").as_bytes();
    let passwd = proxy.password().unwrap_or("").as_bytes();
    let (Ok(ulen), Ok(plen)) = (u8::try_from(uname.len()), u8::try_from(passwd.len())) else {
        return Err(TunnelError::new(
            Cause::Other,
            format!("proxy {label}: SOCKS5 credentials exceed 255 bytes"),
        ));
    };
    let mut auth = Vec::with_capacity(3 + uname.len() + passwd.len());
    auth.push(0x01);
    auth.push(ulen);
    auth.extend_from_slice(uname);
    auth.push(plen);
    auth.extend_from_slice(passwd);
    reader.write_all(&auth).await?;

    let resp = reader.read_exact_slice(2, "SOCKS5").await?;
    if resp[1] != 0x00 {
        return Err(TunnelError::new(
            Cause::Other,
            format!("proxy {label}: SOCKS5 authentication failed"),
        ));
    }
    Ok(())
}

async fn build_socks5_target(
    scheme: RoutingScheme,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<Vec<u8>, TunnelError> {
    let mut out = Vec::with_capacity(24);
    if scheme == RoutingScheme::Socks5h {
        let host = bare_target.as_bytes();
        let Ok(len) = u8::try_from(host.len()) else {
            return Err(TunnelError::new(
                Cause::Other,
                format!("proxy {label}: target hostname too long for SOCKS5"),
            ));
        };
        out.push(0x03);
        out.push(len);
        out.extend_from_slice(host);
        out.extend_from_slice(&target_port.to_be_bytes());
        return Ok(out);
    }
    let ip = match bare_target.parse::<IpAddr>() {
        Ok(ip) => ip,
        Err(_) => tokio::net::lookup_host((bare_target, target_port))
            .await
            .map_err(|err| {
                TunnelError::new(
                    Cause::NameNotFound,
                    format!(
                        "proxy {label}: local DNS lookup of {bare_target} failed (use socks5h to resolve at the proxy): {err}"
                    ),
                )
            })?
            .next()
            .map(|sa| sa.ip())
            .ok_or_else(|| {
                TunnelError::new(
                    Cause::NameNotFound,
                    format!("proxy {label}: local DNS lookup of {bare_target} returned no addresses"),
                )
            })?,
    };
    match ip {
        IpAddr::V4(v4) => {
            out.push(0x01);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(0x04);
            out.extend_from_slice(&v6.octets());
        }
    }
    out.extend_from_slice(&target_port.to_be_bytes());
    Ok(out)
}

fn socks5_rep_reason(rep: u8) -> &'static str {
    match rep {
        0x01 => "general failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown error",
    }
}

/// SOCKS4 / SOCKS4a tunnel.
async fn handshake_socks4(
    mut sock: TcpStream,
    proxy: &RoutingUrl,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<PrefixedStream<TcpStream>, TunnelError> {
    let req = build_socks4_request(proxy, bare_target, target_port, label).await?;
    let mut reader = BufReaderState::new(&mut sock, label);
    reader.write_all(&req).await?;

    let reply = reader.read_exact_slice(8, "SOCKS4").await?;
    if reply[0] != 0x00 {
        return Err(TunnelError::new(
            Cause::Other,
            format!(
                "proxy {label}: not a SOCKS4 proxy (reply version {})",
                reply[0]
            ),
        ));
    }
    if reply[1] != 0x5a {
        return Err(TunnelError::new(
            Cause::Other,
            format!(
                "proxy {label}: SOCKS4 CONNECT to {bare_target}:{target_port} failed: {}",
                socks4_code_reason(reply[1])
            ),
        ));
    }
    let rest = reader.into_rest();
    Ok(PrefixedStream::new(sock, rest))
}

async fn build_socks4_request(
    proxy: &RoutingUrl,
    bare_target: &str,
    target_port: u16,
    label: &str,
) -> Result<Vec<u8>, TunnelError> {
    let (ip, domain): ([u8; 4], Option<&[u8]>) = if proxy.scheme() == RoutingScheme::Socks4a {
        ([0, 0, 0, 1], Some(bare_target.as_bytes()))
    } else {
        let v4 = resolve_ipv4(bare_target, target_port, label).await?;
        (v4.octets(), None)
    };
    let userid = proxy.username().unwrap_or("").as_bytes();
    let mut out = Vec::with_capacity(10 + userid.len() + domain.map_or(0, |d| d.len() + 1));
    out.extend_from_slice(&[0x04, 0x01]);
    out.extend_from_slice(&target_port.to_be_bytes());
    out.extend_from_slice(&ip);
    out.extend_from_slice(userid);
    out.push(0x00);
    if let Some(d) = domain {
        out.extend_from_slice(d);
        out.push(0x00);
    }
    Ok(out)
}

async fn resolve_ipv4(host: &str, port: u16, label: &str) -> Result<Ipv4Addr, TunnelError> {
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return Ok(v4);
    }
    let found = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| {
            TunnelError::new(
                Cause::NameNotFound,
                format!(
                    "proxy {label}: SOCKS4 needs an IPv4 target and local DNS lookup of {host} failed (use socks4a to resolve at the proxy): {err}"
                ),
            )
        })?
        .find_map(|sa| match sa.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        });
    found.ok_or_else(|| {
        TunnelError::new(
            Cause::NameNotFound,
            format!(
                "proxy {label}: SOCKS4 needs an IPv4 target and {host} resolved to no IPv4 address (use socks4a)"
            ),
        )
    })
}

fn socks4_code_reason(code: u8) -> &'static str {
    match code {
        0x5b => "request rejected or failed",
        0x5c => "identd unreachable at the client",
        0x5d => "identd reports a different user id",
        _ => "unknown error",
    }
}

/// Small buffered reader used by SOCKS handshakes so extra bytes that arrived
/// in the same TCP segment as the proxy reply are retained for
/// [`PrefixedStream`].
struct BufReaderState<'a> {
    sock: &'a mut TcpStream,
    label: &'a str,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a> BufReaderState<'a> {
    fn new(sock: &'a mut TcpStream, label: &'a str) -> Self {
        Self {
            sock,
            label,
            buf: Vec::with_capacity(64),
            pos: 0,
        }
    }

    async fn write_all(&mut self, bytes: &[u8]) -> Result<(), TunnelError> {
        self.sock.write_all(bytes).await.map_err(|err| {
            TunnelError::new(
                cause::of_io(&err),
                format!("proxy {} write failed: {err}", self.label),
            )
        })
    }

    async fn read_exact_slice(&mut self, n: usize, proto: &str) -> Result<Vec<u8>, TunnelError> {
        let mut chunk = [0_u8; 512];
        while self.buf.len() - self.pos < n {
            let read = self.sock.read(&mut chunk).await.map_err(|err| {
                TunnelError::new(
                    cause::of_io(&err),
                    format!("proxy {} {proto} read failed: {err}", self.label),
                )
            })?;
            if read == 0 {
                return Err(TunnelError::new(
                    Cause::ConnectionReset,
                    format!(
                        "proxy {}: connection closed during the {proto} handshake",
                        self.label
                    ),
                ));
            }
            if self.buf.len().saturating_add(read) > SOCKS5_REPLY_MAX * 4 {
                return Err(TunnelError::new(
                    Cause::Other,
                    format!("proxy {}: {proto} reply too large", self.label),
                ));
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
        let slice = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(slice)
    }

    fn into_rest(self) -> Bytes {
        if self.pos < self.buf.len() {
            Bytes::copy_from_slice(&self.buf[self.pos..])
        } else {
            Bytes::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn http_connect_sends_basic_auth_and_preserves_trailing_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = vec![0_u8; 512];
            let n = sock.read(&mut req).await.unwrap();
            let text = String::from_utf8_lossy(&req[..n]).into_owned();
            assert!(
                text.starts_with("CONNECT 127.0.0.1:443 HTTP/1.1\r\n"),
                "{text}"
            );
            let expected_auth = format!("Basic {}", BASE64.encode(b"alice:s3cr3t"));
            assert!(text.contains(&expected_auth), "{text}");
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nHELLO-AFTER")
                .await
                .unwrap();
        });

        let proxy = RoutingUrl::parse(&format!("http://alice:s3cr3t@127.0.0.1:{port}"))
            .unwrap()
            .unwrap();
        let mut stream = open_tunnel(&proxy, "127.0.0.1", 443, Duration::from_secs(5))
            .await
            .unwrap();
        let mut out = [0_u8; 11];
        stream.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"HELLO-AFTER");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_connect_refusal_never_leaks_proxy_password() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0_u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock
                .write_all(b"HTTP/1.1 407 Proxy Auth Required\r\n\r\n")
                .await;
        });
        let proxy = RoutingUrl::parse(&format!("http://u:TOPSECRET@127.0.0.1:{port}"))
            .unwrap()
            .unwrap();
        let err = open_tunnel(&proxy, "127.0.0.1", 443, Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert!(err.message.contains("407"), "{}", err.message);
        assert!(!err.message.contains("TOPSECRET"), "{}", err.message);
    }

    #[tokio::test]
    async fn socks5h_auth_and_refusal_before_atyp_work() {
        // 1. Success with RFC 1929 auth + trailing payload bytes.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ok_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0_u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();
            let mut auth = [0_u8; 12];
            sock.read_exact(&mut auth).await.unwrap();
            assert_eq!(&auth, b"\x01\x03bob\x06secret");
            sock.write_all(&[0x01, 0x00]).await.unwrap();
            let mut req = vec![0_u8; 4 + 1 + 11 + 2];
            sock.read_exact(&mut req).await.unwrap();
            assert_eq!(&req[..5], &[0x05, 0x01, 0x00, 0x03, 11]);
            assert_eq!(&req[5..16], b"example.com");
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, b'O', b'K'])
                .await
                .unwrap();
        });
        let proxy = RoutingUrl::parse(&format!("socks5h://bob:secret@127.0.0.1:{port}"))
            .unwrap()
            .unwrap();
        let mut stream = open_tunnel(&proxy, "example.com", 443, Duration::from_secs(5))
            .await
            .unwrap();
        let mut tail = [0_u8; 2];
        stream.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"OK");
        ok_server.await.unwrap();

        // 2. Refusal with truncated reply (REP=0x05, no BND.ADDR) surfaces "connection refused".
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = bad_listener.accept().await.unwrap();
            let mut greet = [0_u8; 3];
            sock.read_exact(&mut greet).await.unwrap();
            sock.write_all(&[0x05, 0x00]).await.unwrap();
            let mut req = [0_u8; 10];
            let _ = sock.read(&mut req).await;
            let _ = sock.write_all(&[0x05, 0x05]).await;
        });
        let proxy = RoutingUrl::parse(&format!("socks5://127.0.0.1:{bad_port}"))
            .unwrap()
            .unwrap();
        let err = open_tunnel(&proxy, "127.0.0.1", 443, Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert!(
            err.message.contains("connection refused"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn socks4a_sends_domain_and_rejects_non_socks4_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 64];
            let n = sock.read(&mut buf).await.unwrap();
            // VN=4, CD=1, port=443, 0.0.0.1, userid="u"\0, domain="api.test"\0
            assert_eq!(&buf[..8], &[0x04, 0x01, 0x01, 0xbb, 0, 0, 0, 1]);
            assert_eq!(&buf[8..n], b"u\0api.test\0");
            sock.write_all(&[0x00, 0x5a, 0, 0, 0, 0, 0, 0, b'!'])
                .await
                .unwrap();
        });
        let proxy = RoutingUrl::parse(&format!("socks4a://u@127.0.0.1:{port}"))
            .unwrap()
            .unwrap();
        let mut stream = open_tunnel(&proxy, "api.test", 443, Duration::from_secs(5))
            .await
            .unwrap();
        let mut b = [0_u8; 1];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"!");
        srv.await.unwrap();

        // HTTP reply to SOCKS4 client rejected by VN != 0x00 check.
        let bad = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_port = bad.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = bad.accept().await.unwrap();
            let mut buf = [0_u8; 64];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\n\r\n").await;
        });
        let proxy = RoutingUrl::parse(&format!("socks4://127.0.0.1:{bad_port}"))
            .unwrap()
            .unwrap();
        let err = open_tunnel(&proxy, "127.0.0.1", 80, Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert!(
            err.message.contains("not a SOCKS4 proxy"),
            "{}",
            err.message
        );
    }
}
