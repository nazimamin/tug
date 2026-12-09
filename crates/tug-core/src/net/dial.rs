//! Opening one upstream connection: TCP, TLS for an `https` origin, and
//! hyper's HTTP/1.1 handshake, with the connection's driver spawned on the
//! connector's tracker.
//!
//! [`Dialer::dial_with_egress`] is generic over the request body, so a
//! dedicated connection (a token refresh or a streamed relay) is dialed the same
//! way as a pooled connection, either to an origin or to pre-resolved
//! addresses.
//!
//! Connections use HTTP/1.1 exclusively with one request in flight per socket.
//! Multiplexing large concurrent uploads over a single HTTP/2 connection would
//! stall small requests behind its shared flow-control window, so the TLS
//! handshake offers `http/1.1` ALPN alone. Direct dials never inspect
//! `HTTP_PROXY` or `HTTPS_PROXY` environment variables so MITM proxy setups
//! cannot loop back into Tug itself.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::Resumption;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_domain::AccountId;
use tug_providers::Cause;

use super::cause;
use super::tunnel::{EgressKind, EgressProxy, open_tunnel};
use super::{Lane, Origin};

/// Maximum time allowed for DNS lookup, TCP connect, and TLS handshake combined.
pub(crate) const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// The only protocol the TLS handshake offers.
const HTTP_11: &[u8] = b"http/1.1";

/// TCP keepalive idle time before probing an otherwise quiet upstream socket.
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(60);

/// TCP keepalive probe interval once idle.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// TLS session tickets cached per isolated lane.
const SESSION_CACHE_SIZE: usize = 16;

/// Opens connections with per-lane TLS session isolation.
#[derive(Clone)]
pub(crate) struct Dialer {
    base: ClientConfig,
    ephemeral: TlsConnector,
    client_credential: TlsConnector,
    accounts: Arc<Mutex<HashMap<AccountId, TlsConnector>>>,
}

impl Dialer {
    /// A dialer that trusts the public roots bundled in `webpki-roots` and no
    /// store of the system's.
    pub(crate) fn public() -> Result<Dialer, rustls::Error> {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Dialer::trusting(roots)
    }

    /// A dialer that trusts `roots` alone: TLS 1.2 and 1.3 on `ring`, no
    /// client certificate, `http/1.1` the one protocol offered, no 0-RTT early
    /// data, and isolated TLS session caches per lane.
    pub(crate) fn trusting(roots: RootCertStore) -> Result<Dialer, rustls::Error> {
        let mut base = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        base.alpn_protocols = vec![HTTP_11.to_vec()];
        base.enable_early_data = false;
        base.resumption = Resumption::disabled();
        let ephemeral = TlsConnector::from(Arc::new(base.clone()));
        let mut client_cfg = base.clone();
        client_cfg.resumption = Resumption::in_memory_sessions(SESSION_CACHE_SIZE);
        let client_credential = TlsConnector::from(Arc::new(client_cfg));
        Ok(Dialer {
            base,
            ephemeral,
            client_credential,
            accounts: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Drops `account`'s TLS session cache so future handshakes start fresh.
    pub(crate) fn evict(&self, account: AccountId) {
        self.accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&account);
    }

    /// Drops every account's TLS session cache (used when fleet egress changes).
    pub(crate) fn evict_all(&self) {
        self.accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Runs a single ephemeral TLS handshake over `io` (for `check_routing`).
    pub(crate) async fn connect_tls_ephemeral<S>(
        &self,
        server_name: tokio_rustls::rustls::pki_types::ServerName<'static>,
        io: S,
    ) -> std::io::Result<tokio_rustls::client::TlsStream<S>>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        self.ephemeral.connect(server_name, io).await
    }

    fn connector(&self, lane: Lane) -> TlsConnector {
        match lane {
            Lane::Ephemeral => self.ephemeral.clone(),
            Lane::ClientCredential => self.client_credential.clone(),
            Lane::Account(account) => {
                let mut accounts = self.accounts.lock().unwrap_or_else(PoisonError::into_inner);
                accounts
                    .entry(account)
                    .or_insert_with(|| {
                        let mut cfg = self.base.clone();
                        cfg.resumption = Resumption::in_memory_sessions(SESSION_CACHE_SIZE);
                        TlsConnector::from(Arc::new(cfg))
                    })
                    .clone()
            }
        }
    }

    /// Opens a connection to `to` on `lane`, within `within`, and starts its
    /// driver on `tasks`. With `addrs`, those addresses are raced and no name
    /// is resolved, so an address the caller checked is the one dialed.
    /// Otherwise the origin's host is resolved and the addresses it gives are
    /// raced ([`super::connect`]). The driver stops when the returned [`Stop`]
    /// is dropped, when `cancel` is, and when the peer closes the connection.
    ///
    /// The driver is spawned last, in the same poll that returns, so a dial
    /// dropped at any await leaves no task behind.
    #[cfg(test)]
    pub(crate) async fn dial<B>(
        &self,
        lane: Lane,
        to: &Origin,
        addrs: Option<&[SocketAddr]>,
        within: Duration,
        tasks: &TaskTracker,
        cancel: &CancellationToken,
    ) -> Result<(SendRequest<B>, Stop), Cause>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        self.dial_with_egress(lane, to, addrs, None, within, false, tasks, cancel)
            .await
    }

    /// Opens an HTTP/1.1 connection (ordinary or upgrade-capable) to `to` on
    /// `lane`, routing through `egress` when given.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dial_with_egress<B>(
        &self,
        lane: Lane,
        to: &Origin,
        addrs: Option<&[SocketAddr]>,
        egress: Option<&EgressProxy>,
        within: Duration,
        upgrades: bool,
        tasks: &TaskTracker,
        cancel: &CancellationToken,
    ) -> Result<(SendRequest<B>, Stop), Cause>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        if let Some(proxy) = egress {
            return self
                .open_via_proxy(lane, to, proxy, upgrades, tasks, cancel)
                .await;
        }
        let target = Target {
            lane,
            to,
            addrs,
            within,
            upgrades,
        };
        self.open(target, tasks, cancel).await
    }

    async fn open_via_proxy<B>(
        &self,
        lane: Lane,
        to: &Origin,
        proxy: &EgressProxy,
        upgrades: bool,
        tasks: &TaskTracker,
        cancel: &CancellationToken,
    ) -> Result<(SendRequest<B>, Stop), Cause>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        let timeout = proxy.timeout();
        let tunnel = open_tunnel(&proxy.url, to.host(), to.port(), timeout)
            .await
            .map_err(|err| proxy.map_error(&err))?;
        match to.server_name() {
            None => start_mode(tunnel, upgrades, tasks, cancel).await,
            Some(name) => {
                let tls = tokio::time::timeout(
                    timeout,
                    self.connector(lane).connect(name.clone(), tunnel),
                )
                .await;
                let stream = match tls {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        return Err(if proxy.kind == EgressKind::AccountRouting {
                            Cause::RoutingFailed
                        } else {
                            cause::of_io(&error)
                        });
                    }
                    Err(_) => {
                        return Err(if proxy.kind == EgressKind::AccountRouting {
                            Cause::RoutingFailed
                        } else {
                            Cause::ConnectTimeout
                        });
                    }
                };
                start_mode(stream, upgrades, tasks, cancel).await
            }
        }
    }

    async fn open<B>(
        &self,
        target: Target<'_>,
        tasks: &TaskTracker,
        cancel: &CancellationToken,
    ) -> Result<(SendRequest<B>, Stop), Cause>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        let open = async {
            let tcp = tcp(target.to, target.addrs).await?;
            match target.to.server_name() {
                None => start_mode(tcp, target.upgrades, tasks, cancel).await,
                Some(name) => {
                    let tls = self
                        .connector(target.lane)
                        .connect(name.clone(), tcp)
                        .await
                        .map_err(|error| cause::of_io(&error))?;
                    start_mode(tls, target.upgrades, tasks, cancel).await
                }
            }
        };
        tokio::time::timeout(target.within, open)
            .await
            .unwrap_or(Err(Cause::ConnectTimeout))
    }
}

struct Target<'a> {
    lane: Lane,
    to: &'a Origin,
    addrs: Option<&'a [SocketAddr]>,
    within: Duration,
    upgrades: bool,
}

/// Opens a TCP connection to the first reachable address using RFC 8305 racing
/// ([`super::connect()`]).
///
/// Returns [`Cause::NameNotFound`] when DNS resolution fails or returns no
/// addresses. Otherwise returns the last connection failure.
async fn tcp(to: &Origin, addrs: Option<&[SocketAddr]>) -> Result<TcpStream, Cause> {
    let found: Vec<SocketAddr>;
    let addrs = match addrs {
        Some(addrs) => addrs,
        None => match to.host().parse::<IpAddr>() {
            Ok(ip) => {
                found = vec![SocketAddr::new(ip, to.port())];
                &found
            }
            Err(_) => {
                let lookup = tokio::net::lookup_host((to.host(), to.port())).await;
                found = lookup.map_err(|_| Cause::NameNotFound)?.collect();
                &found
            }
        },
    };
    let tcp = super::connect::first_of(addrs).await?;
    // hyper writes a request's head and body in one vectored write, so
    // nothing is gained by holding back a short one.
    tcp.set_nodelay(true)
        .map_err(|error| cause::of_io(&error))?;
    let keepalive = TcpKeepalive::new()
        .with_time(KEEP_ALIVE_IDLE)
        .with_interval(KEEP_ALIVE_INTERVAL);
    SockRef::from(&tcp)
        .set_tcp_keepalive(&keepalive)
        .map_err(|error| cause::of_io(&error))?;
    Ok(tcp)
}

/// hyper's handshake on `io`, and its driver spawned on `tasks`. hyper is
/// told to write vectored, so a body's parts are queued as they are and not
/// copied into its own buffer.
#[cfg(test)]
pub(crate) async fn start<T, B>(
    io: T,
    tasks: &TaskTracker,
    cancel: &CancellationToken,
) -> Result<(SendRequest<B>, Stop), Cause>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    start_mode(io, false, tasks, cancel).await
}

async fn start_mode<T, B>(
    io: T,
    upgrades: bool,
    tasks: &TaskTracker,
    cancel: &CancellationToken,
) -> Result<(SendRequest<B>, Stop), Cause>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let (sender, connection) = http1::Builder::new()
        .writev(true)
        .handshake(TokioIo::new(io))
        .await
        .map_err(|error| cause::of_hyper(&error))?;
    let stop = cancel.child_token();
    let stopped = stop.clone();
    if upgrades {
        tasks.spawn(async move {
            tokio::select! {
                _ = connection.with_upgrades() => {}
                () = stopped.cancelled() => {}
            }
        });
    } else {
        tasks.spawn(async move {
            // The connection's own end, an error included, closes the socket
            // as the stop does; whoever waits on it hears of the error through
            // hyper.
            tokio::select! {
                _ = connection => {}
                () = stopped.cancelled() => {}
            }
        });
    }
    Ok((sender, Stop(stop)))
}

/// One connection's driver, stopped when this is dropped, which closes the
/// socket at once.
#[derive(Debug)]
pub(crate) struct Stop(CancellationToken);

impl Stop {
    /// Whether the driver was stopped, by this or by the connector's shutdown.
    pub(crate) fn is_stopped(&self) -> bool {
        self.0.is_cancelled()
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    use super::super::Chunks;
    use super::*;

    const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

    fn origin(text: &str) -> Origin {
        Origin::try_from(&text.parse::<http::Uri>().unwrap()).unwrap()
    }

    fn request(host: &str) -> http::Request<Chunks> {
        http::Request::builder()
            .uri("/")
            .header("host", host)
            .body(Chunks::default())
            .unwrap()
    }

    async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        head
    }

    /// A test authority, and a server certificate for `localhost` it signed,
    /// served with the TLS `versions` given.
    fn authority(
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (CertificateDer<'static>, Arc<ServerConfig>) {
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(DnType::CommonName, "tug-core test authority");
        ca.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = KeyPair::generate().unwrap();
        let ca_certificate = ca.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca, ca_key);
        let mut leaf = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_certificate = leaf.signed_by(&leaf_key, &issuer).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        let mut server = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf_certificate.der().clone()], key)
            .unwrap();
        server.alpn_protocols = vec![b"h2".to_vec(), HTTP_11.to_vec()];
        (ca_certificate.der().clone(), Arc::new(server))
    }

    #[tokio::test]
    async fn tls_to_a_trusted_server_names_the_host_and_agrees_on_http11() {
        // A server that speaks TLS 1.3 and 1.2, and one that speaks 1.2 alone.
        let both: &[&'static rustls::SupportedProtocolVersion] =
            &[&rustls::version::TLS13, &rustls::version::TLS12];
        for versions in [both, &[&rustls::version::TLS12]] {
            let (root, config) = authority(versions);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(None));
            let record = Arc::clone(&seen);
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = TlsAcceptor::from(config).accept(tcp).await.unwrap();
                let (_, session) = tls.get_ref();
                *record.lock().unwrap() = Some((
                    session.server_name().map(str::to_owned),
                    session.alpn_protocol().map(<[u8]>::to_vec),
                ));
                let head = read_head(&mut tls).await;
                tls.write_all(REPLY).await.unwrap();
                head
            });
            let mut roots = RootCertStore::empty();
            roots.add(root).unwrap();
            let dialer = Dialer::trusting(roots).unwrap();
            let to = origin(&format!("https://localhost:{port}"));
            let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
            let (mut sender, _stop) = dialer
                .dial::<Chunks>(Lane::Ephemeral, &to, None, DIAL_TIMEOUT, &tasks, &cancel)
                .await
                .unwrap();
            let reply = sender
                .send_request(request(&format!("localhost:{port}")))
                .await
                .unwrap();
            assert_eq!(reply.status(), 200);
            let head = String::from_utf8(server.await.unwrap()).unwrap();
            assert!(head.starts_with("GET / HTTP/1.1\r\n"), "{head}");
            let (name, alpn) = seen.lock().unwrap().clone().unwrap();
            assert_eq!(name.as_deref(), Some("localhost"));
            assert_eq!(alpn.as_deref(), Some(HTTP_11));
        }
    }

    /// An in-memory stream that takes vectored writes and keeps the address
    /// and length of every slice it is handed.
    struct Recording {
        inner: tokio::io::DuplexStream,
        slices: Arc<Mutex<Vec<(usize, usize)>>>,
    }

    impl Recording {
        fn keep(&self, slices: &[std::io::IoSlice<'_>]) {
            let mut kept = self.slices.lock().unwrap();
            kept.extend(
                slices
                    .iter()
                    .map(|slice| (slice.as_ptr().addr(), slice.len())),
            );
        }
    }

    impl AsyncRead for Recording {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Recording {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            this.keep(&[std::io::IoSlice::new(buf)]);
            std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
        }

        fn poll_write_vectored(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            this.keep(bufs);
            std::pin::Pin::new(&mut this.inner).poll_write_vectored(cx, bufs)
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn a_body_is_written_from_its_own_buffer_and_never_copied() {
        // No part of a 1 MiB body is copied on its way to the socket. Every
        // slice hyper writes either lies inside the body's own buffer or is
        // the request's head. None is a copy of the body.
        let (near, mut far) = tokio::io::duplex(256 * 1024);
        let slices = Arc::new(Mutex::new(Vec::new()));
        let io = Recording {
            inner: near,
            slices: Arc::clone(&slices),
        };
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let (mut sender, _stop) = start::<_, Chunks>(io, &tasks, &cancel).await.unwrap();
        let body = bytes::Bytes::from(vec![b'a'; 1024 * 1024]);
        let inside = body.as_ptr().addr()..body.as_ptr().addr() + body.len();
        let server = tokio::spawn(async move {
            read_head(&mut far).await;
            let mut received = vec![0; 1024 * 1024];
            far.read_exact(&mut received).await.unwrap();
            far.write_all(REPLY).await.unwrap();
            received
        });
        let request = http::Request::post("/")
            .header("host", "upstream.example")
            .header("content-length", body.len())
            .body(Chunks::from(body.clone()))
            .unwrap();
        let reply = sender.send_request(request).await.unwrap();
        assert_eq!(reply.status(), 200);
        assert_eq!(server.await.unwrap(), body);
        let slices = slices.lock().unwrap();
        let from_body: usize = slices.iter().filter(|(at, _)| inside.contains(at)).count();
        assert!(from_body > 0, "no slice came from the body's buffer");
        let other = slices.iter().filter(|(at, _)| !inside.contains(at));
        assert!(
            other.clone().all(|(_, length)| *length < 4096),
            "a slice outside the body's buffer is a copy of it: {:?}",
            other.map(|(_, length)| length).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn a_connection_sends_without_delay_and_enables_tcp_keepalive() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = tcp(&origin(&format!("http://{addr}")), None).await.unwrap();
        assert!(tcp.nodelay().unwrap());
        assert!(SockRef::from(&tcp).keepalive().unwrap());
        drop(listener);
    }

    #[tokio::test]
    async fn tls_sessions_are_isolated_per_lane_disabled_for_ephemeral_and_evicted() {
        let (root, config) = authority(&[&rustls::version::TLS13]);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let kinds = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&kinds);
        let server = tokio::spawn(async move {
            for _ in 0..6 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = TlsAcceptor::from(Arc::clone(&config))
                    .accept(tcp)
                    .await
                    .unwrap();
                let (_, session) = tls.get_ref();
                record.lock().unwrap().push(session.handshake_kind());
                let _ = read_head(&mut tls).await;
                tls.write_all(REPLY).await.unwrap();
                let _ = tls.shutdown().await;
            }
        });
        let mut roots = RootCertStore::empty();
        roots.add(root).unwrap();
        let dialer = Dialer::trusting(roots).unwrap();
        let to = origin(&format!("https://localhost:{port}"));
        let host = format!("localhost:{port}");
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());

        let one = async |lane: Lane| {
            let (mut sender, stop) = dialer
                .dial::<Chunks>(lane, &to, None, DIAL_TIMEOUT, &tasks, &cancel)
                .await
                .unwrap();
            let reply = sender.send_request(request(&host)).await.unwrap();
            assert_eq!(reply.status(), 200);
            let mut body = reply.into_body();
            while std::future::poll_fn(|cx| {
                hyper::body::Body::poll_frame(std::pin::Pin::new(&mut body), cx)
            })
            .await
            .is_some()
            {}
            drop(stop);
        };

        let a1 = AccountId::from(1);
        let a2 = AccountId::from(2);
        // 1: Account 1 first handshake -> Full
        one(Lane::Account(a1)).await;
        // 2: Account 1 second handshake -> Resumed (same account's cache)
        one(Lane::Account(a1)).await;
        // 3: Account 2 handshake -> Full (isolated from Account 1)
        one(Lane::Account(a2)).await;
        // 4: Ephemeral first -> Full
        one(Lane::Ephemeral).await;
        // 5: Ephemeral second -> Full (resumption disabled)
        one(Lane::Ephemeral).await;
        // 6: Evict Account 1, then reconnect -> Full
        dialer.evict(a1);
        one(Lane::Account(a1)).await;

        server.await.unwrap();
        let kinds = kinds.lock().unwrap().clone();
        assert_eq!(
            kinds,
            vec![
                Some(rustls::HandshakeKind::Full),
                Some(rustls::HandshakeKind::Resumed),
                Some(rustls::HandshakeKind::Full),
                Some(rustls::HandshakeKind::Full),
                Some(rustls::HandshakeKind::Full),
                Some(rustls::HandshakeKind::Full),
            ]
        );
    }

    #[tokio::test]
    async fn a_dial_that_hangs_in_tls_fails_as_a_connect_timeout() {
        // The listener takes the TCP connection and never answers the
        // client's hello.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            // Read until the client gives up and closes.
            let mut sink = Vec::new();
            tcp.read_to_end(&mut sink).await.unwrap_or_default()
        });
        let dialer = Dialer::public().unwrap();
        let to = origin(&format!("https://127.0.0.1:{port}"));
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let started = tokio::time::Instant::now();
        let failed = dialer
            .dial::<Chunks>(
                Lane::Ephemeral,
                &to,
                None,
                Duration::from_millis(100),
                &tasks,
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(failed, Cause::ConnectTimeout);
        assert!(started.elapsed() < Duration::from_secs(5));
        // The socket was closed when the dial gave up, and no task is left.
        server.await.unwrap();
        tasks.close();
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn given_addresses_are_dialed_and_no_name_is_looked_up() {
        // `.invalid` never resolves (RFC 6761), and it is never asked: the
        // address given is dialed.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let head = read_head(&mut tcp).await;
            tcp.write_all(REPLY).await.unwrap();
            head
        });
        let dialer = Dialer::public().unwrap();
        let to = origin("http://upstream.invalid");
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let (mut sender, _stop) = dialer
            .dial::<Chunks>(
                Lane::Ephemeral,
                &to,
                Some(&[addr]),
                DIAL_TIMEOUT,
                &tasks,
                &cancel,
            )
            .await
            .unwrap();
        let reply = sender
            .send_request(request("upstream.invalid"))
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        server.await.unwrap();

        let none = dialer
            .dial::<Chunks>(
                Lane::Ephemeral,
                &to,
                Some(&[]),
                DIAL_TIMEOUT,
                &tasks,
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(none, Cause::NameNotFound);
    }

    #[tokio::test]
    async fn a_refused_connection_is_connection_refused_and_a_stop_ends_the_driver() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dialer = Dialer::public().unwrap();
        let to = origin(&format!("http://{addr}"));
        let (tasks, cancel) = (TaskTracker::new(), CancellationToken::new());
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut sink = Vec::new();
            tcp.read_to_end(&mut sink).await.unwrap()
        });
        let (sender, stop) = dialer
            .dial::<Chunks>(Lane::Ephemeral, &to, None, DIAL_TIMEOUT, &tasks, &cancel)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        drop(stop);
        // The peer reads the close, and the driver's task is gone.
        let read = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert_eq!(read.unwrap().unwrap(), 0);
        tasks.close();
        tasks.wait().await;
        assert!(sender.is_closed());

        let refused = dialer
            .dial::<Chunks>(Lane::Ephemeral, &to, None, DIAL_TIMEOUT, &tasks, &cancel)
            .await
            .unwrap_err();
        assert_eq!(refused, Cause::ConnectionRefused);
    }
}
