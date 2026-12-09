//! MITM tunnel client speaking TLS over `CONNECT` with a custom trusted CA.
//!
//! Opens `CONNECT api.anthropic.com:443` through the proxy, completes a
//! `rustls` handshake trusting only the supplied [`Authority`], and sends
//! HTTP/1.1 or HTTP/2 requests inside the tunnel.

use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use http_body_util::Full;
use hyper::Request;
use hyper::body::Bytes;
use hyper::http::response::Parts;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use super::exchange_on;
use crate::error::{Error, http, invalid};
use crate::guard;

/// The host Claude Code talks to.
pub(super) const ANTHROPIC_HOST: &str = "api.anthropic.com";
/// What the tunnel is opened to.
const TUNNEL_TARGET: &str = "api.anthropic.com:443";
/// The longest answer to `CONNECT` the client reads before it gives up.
const MAX_TUNNEL_HEAD: usize = 16 * 1024;

/// The HTTP version spoken inside the tunnel, offered by ALPN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// HTTP/1.1, offered as `http/1.1`.
    Http1,
    /// HTTP/2, offered as `h2`. The proxy must choose it.
    Http2,
}

impl Protocol {
    fn alpn(self) -> &'static [u8] {
        match self {
            Self::Http1 => b"http/1.1",
            Self::Http2 => b"h2",
        }
    }
}

/// The certificate authority the client trusts in MITM mode, and no other.
#[derive(Clone)]
pub struct Authority {
    certificate: CertificateDer<'static>,
}

impl Authority {
    /// Parses the first PEM certificate from `pem`.
    pub fn from_pem(pem: &str) -> Result<Self, Error> {
        CertificateDer::from_pem_slice(pem.as_bytes())
            .map(|certificate| Self { certificate })
            .map_err(|error| invalid("an authority certificate", error.to_string()))
    }

    /// Loads the first PEM certificate from `path`.
    pub fn from_pem_file(path: &Path) -> Result<Self, Error> {
        CertificateDer::from_pem_file(path)
            .map(|certificate| Self { certificate })
            .map_err(|error| {
                invalid(
                    "an authority certificate",
                    format!("{}: {error}", path.display()),
                )
            })
    }
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authority")
            .field("der_bytes", &self.certificate.len())
            .finish()
    }
}

/// A proxy reached in MITM mode: its address, the authority it signs with,
/// and the protocol spoken inside the tunnel.
#[derive(Clone)]
pub struct Mitm {
    proxy: SocketAddr,
    tls: Arc<ClientConfig>,
    protocol: Protocol,
    target: String,
}

impl Mitm {
    /// Creates a MITM route targeting `proxy` with TLS trusting only `authority`.
    ///
    /// Rejects non-loopback addresses and the reserved local port.
    pub fn new(
        proxy: SocketAddr,
        authority: &Authority,
        protocol: Protocol,
    ) -> Result<Self, Error> {
        guard::refuse_address(proxy, "the proxy under test")?;
        let mut roots = RootCertStore::empty();
        roots
            .add(authority.certificate.clone())
            .map_err(|error| invalid("an authority certificate", error.to_string()))?;
        let mut config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| invalid("a TLS configuration", error.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![protocol.alpn().to_vec()];
        Ok(Self {
            proxy,
            tls: Arc::new(config),
            protocol,
            target: TUNNEL_TARGET.to_owned(),
        })
    }

    /// Overrides the `CONNECT` authority target (for example, trailing-dot
    /// `api.anthropic.com.:443`) while keeping the same TLS server name.
    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = target.into();
        self
    }

    /// The proxy's address.
    pub fn proxy(&self) -> SocketAddr {
        self.proxy
    }

    /// The protocol spoken inside the tunnel.
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Opens the tunnel over `io`, a connection to the proxy, and completes
    /// TLS inside it, trusting the authority alone.
    pub(crate) async fn connect<IO>(&self, mut io: IO) -> Result<TlsStream<IO>, Error>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        open_tunnel(&mut io, &self.target).await?;
        let name = ServerName::try_from(ANTHROPIC_HOST).map_err(http("name the TLS server"))?;
        let tls = TlsConnector::from(Arc::clone(&self.tls))
            .connect(name, io)
            .await
            .map_err(http("complete TLS with the proxy"))?;
        let chosen = tls.get_ref().1.alpn_protocol();
        if self.protocol == Protocol::Http2 && chosen != Some(b"h2".as_slice()) {
            return Err(Error::Http {
                action: "agree on HTTP/2 with the proxy",
                detail: "the proxy did not choose h2".to_owned(),
            });
        }
        Ok(tls)
    }
}

impl fmt::Debug for Mitm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mitm")
            .field("proxy", &self.proxy)
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

/// Opens the tunnel, completes TLS and sends `request` inside it.
pub(super) async fn send(
    mitm: &Mitm,
    request: Request<Full<Bytes>>,
) -> Result<(Parts, Bytes), Error> {
    guard::refuse_address(mitm.proxy, "the proxy under test")?;
    let tcp = TcpStream::connect(mitm.proxy)
        .await
        .map_err(http("connect to the proxy"))?;
    let tls = mitm.connect(tcp).await?;
    exchange_on(
        tls,
        mitm.protocol,
        request,
        "send a message through the tunnel",
    )
    .await
}

/// Sends `CONNECT` and reads the answer's head one byte at a time, so that
/// nothing of the TLS that follows is read here. Anything but a 2xx is an
/// error that quotes the status line.
async fn open_tunnel<IO>(tcp: &mut IO, target: &str) -> Result<(), Error>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let head = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    tcp.write_all(head.as_bytes())
        .await
        .map_err(http("send CONNECT"))?;
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        if answer.len() >= MAX_TUNNEL_HEAD {
            return Err(Error::Http {
                action: "open a tunnel through the proxy",
                detail: format!("no end to the answer's head within {MAX_TUNNEL_HEAD} bytes"),
            });
        }
        let byte = tcp
            .read_u8()
            .await
            .map_err(http("read the answer to CONNECT"))?;
        answer.push(byte);
    }
    let text = String::from_utf8_lossy(&answer);
    let status_line = text.lines().next().unwrap_or_default();
    let mut words = status_line.split_whitespace();
    let version_ok = words.next().is_some_and(|v| v.starts_with("HTTP/1."));
    let status_ok = words
        .next()
        .is_some_and(|code| code.len() == 3 && code.starts_with('2'));
    if version_ok && status_ok {
        Ok(())
    } else {
        Err(Error::Http {
            action: "open a tunnel through the proxy",
            detail: format!("the proxy answered `{status_line}`"),
        })
    }
}
