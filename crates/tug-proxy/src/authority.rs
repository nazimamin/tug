//! Local certificate authority and leaf certificate chain for intercepted MITM tunnels.
//!
//! Generates an ECDSA P-256 root CA (`ca.pem`) and leaf certificate
//! (`host.pem`, `host.key`) on demand, plus a combined root bundle
//! (`ca-bundle.pem`) for clients whose trust-store environment variable
//! replaces system roots. The CA private key is discarded immediately after
//! signing the leaf so on-disk material can only serve the listed hostnames
//! and cannot sign new certificates.
//!
//! Existing chains are validated on load for private-key match, SAN host
//! coverage, validity at the current time, and at least 30 days of remaining
//! lifetime. Only `tug serve` creates or rotates the chain.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SerialNumber,
};
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::ServerCertVerifier;
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, RootCertStore, ServerConfig};

use crate::connect::SELF_TEST_HOST;
use crate::error::Error;

/// Authority certificate (`ca.pem`) appended to client trust stores (for
/// example via `NODE_EXTRA_CA_CERTS`).
const AUTHORITY_FILE: &str = "ca.pem";
/// Combined CA bundle (system public root CAs plus `ca.pem`) for clients such
/// as `codex-cli` whose `SSL_CERT_FILE` / `CODEX_CA_CERTIFICATE` replaces the
/// default trust store rather than appending to it.
const BUNDLE_FILE: &str = "ca-bundle.pem";
/// Standard system root CA bundle locations on macOS and Linux.
const SYSTEM_CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
];
/// The host certificate.
const HOST_FILE: &str = "host.pem";
/// The host certificate's private key, PKCS#8. The one secret on disk, and it
/// can serve the listed hosts alone.
const KEY_FILE: &str = "host.key";

const FOLDER_MODE: u32 = 0o700;
const PUBLIC_MODE: u32 = 0o644;
const SECRET_MODE: u32 = 0o600;

/// The authority's subject, `CN=Tug Local CA`.
const AUTHORITY_NAME: &str = "Tug Local CA";

/// Minimum remaining validity required to reuse a stored chain.
///
/// Renewing 30 days early prevents a running server from crossing expiry while
/// active.
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 86_400);

/// How far back a new certificate starts, for a client whose clock is a little
/// behind.
const BACKDATE: Duration = Duration::from_secs(3_600);

/// How long a new authority and a new host certificate are valid.
#[derive(Debug, Clone, Copy)]
struct Lifetimes {
    authority: Duration,
    host: Duration,
}

/// 3,650 days and 825 days.
const LIFETIMES: Lifetimes = Lifetimes {
    authority: Duration::from_secs(3_650 * 86_400),
    host: Duration::from_secs(825 * 86_400),
};

/// The protocols the proxy offers inside a tunnel, by ALPN.
pub(crate) const HTTP2: &[u8] = b"h2";
const HTTP11: &[u8] = b"http/1.1";

/// Local TLS certificate authority and leaf certificate chain for intercepted
/// MITM tunnels.
///
/// [`fmt::Debug`] omits the TLS configuration because it holds the leaf
/// certificate's private key.
pub struct Authority {
    config: Arc<ServerConfig>,
    certificate: PathBuf,
    renews_from: SystemTime,
    hosts: Vec<String>,
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authority")
            .field("certificate", &self.certificate)
            .field("renews_from", &self.renews_from)
            .finish_non_exhaustive()
    }
}

impl Authority {
    /// Loads the local certificate chain in `dir`, or generates and writes a
    /// new one if it is missing, unreadable, missing any host in `hosts`, not
    /// yet valid at `now`, or has fewer than 30 days of validity left.
    ///
    /// The self-test hostname (`www.example.org`) is always included in the
    /// leaf certificate SAN list, and `ca-bundle.pem` is ensured alongside
    /// `ca.pem`.
    ///
    /// The certificate chain is independent of ALPN protocol selection:
    /// [`Settings::http1_only`](crate::Settings::http1_only) controls whether
    /// intercepted tunnels offer `h2` when passed to
    /// [`Proxy::bind`](crate::Proxy::bind).
    ///
    /// This performs synchronous file I/O and key generation and should be
    /// called once before starting the listener. Generating a new chain creates
    /// a new CA, so clients launched against the previous CA must restart to
    /// trust it.
    ///
    /// # Errors
    ///
    /// - [`Error::ChainFile`] if the directory or certificate files cannot be
    ///   created or written.
    /// - [`Error::ChainNotMade`] if key generation, signing, or self-validation
    ///   fails.
    pub fn ensure(dir: &Path, hosts: &[&str], now: SystemTime) -> Result<Authority, Error> {
        let hosts = normalize_hosts(hosts);
        ensure_dir(dir)?;
        let stored = Pems::read(dir).and_then(|pems| {
            let chain = Chain::parse(&pems).filter(|chain| chain.fits(&hosts, now))?;
            Some((pems, chain))
        });
        let chain = match stored {
            Some((pems, chain)) => {
                ensure_bundle(dir, &pems.authority)?;
                chain
            }
            None => {
                let pems = generate_chain(&hosts, now, LIFETIMES)?;
                pems.write(dir)?;
                Chain::parse(&pems)
                    .filter(|chain| chain.fits(&hosts, now))
                    .ok_or_else(|| chain_not_made("the new chain fails its own check"))?
            }
        };
        Ok(Authority {
            config: Arc::new(chain.server_config().map_err(chain_not_made)?),
            certificate: dir.join(AUTHORITY_FILE),
            renews_from: chain.renews_from(),
            hosts,
        })
    }

    /// Returns the lowercase DNS hostnames covered by the loaded leaf certificate.
    #[must_use]
    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    /// Returns the path to `ca.pem`, the local authority certificate that
    /// clients are configured to trust.
    #[must_use]
    pub fn certificate_path(&self) -> &Path {
        &self.certificate
    }

    /// Returns when this chain becomes due for renewal (30 days before the
    /// earlier expiry of the CA and leaf certificates).
    #[must_use]
    pub fn renews_from(&self) -> SystemTime {
        self.renews_from
    }

    /// Builds a [`ServerConfig`] for the leaf certificate with ALPN set to
    /// `http/1.1` only when `http1_only` is `true`, or `h2` then `http/1.1`
    /// otherwise.
    pub(crate) fn offering(&self, http1_only: bool) -> Arc<ServerConfig> {
        let mut config = ServerConfig::clone(&self.config);
        config.alpn_protocols = alpn(http1_only);
        Arc::new(config)
    }
}

/// Deduplicates `hosts` in order, drops empty entries, and appends the self-test host.
fn normalize_hosts(hosts: &[&str]) -> Vec<String> {
    let mut named: Vec<String> = Vec::with_capacity(hosts.len() + 1);
    for host in hosts.iter().copied().chain([SELF_TEST_HOST]) {
        if !host.is_empty() && !named.iter().any(|known| known == host) {
            named.push(host.to_owned());
        }
    }
    named
}

/// The three files of a chain as text. The key is a secret: the type has no
/// `Debug`.
struct Pems {
    authority: String,
    host: String,
    key: String,
}

impl Pems {
    /// The three files in `dir`, or `None` when one cannot be read, which makes
    /// a new chain.
    fn read(dir: &Path) -> Option<Pems> {
        let read = |name: &str| fs::read_to_string(dir.join(name)).ok();
        Some(Pems {
            authority: read(AUTHORITY_FILE)?,
            host: read(HOST_FILE)?,
            key: read(KEY_FILE)?,
        })
    }

    /// Atomically writes key, host cert, CA cert, and bundle, then syncs `dir`.
    ///
    /// A crash between renames leaves either a key mismatch or a signature
    /// mismatch, both of which `Chain::fits` detects and regenerates on the
    /// next startup.
    fn write(&self, dir: &Path) -> Result<(), Error> {
        write_atomic(dir, KEY_FILE, &self.key, SECRET_MODE)?;
        write_atomic(dir, HOST_FILE, &self.host, PUBLIC_MODE)?;
        write_atomic(dir, AUTHORITY_FILE, &self.authority, PUBLIC_MODE)?;
        ensure_bundle(dir, &self.authority)?;
        File::open(dir)
            .and_then(|folder| folder.sync_all())
            .map_err(|source| Error::ChainFile {
                path: dir.to_owned(),
                source,
            })
    }
}

/// Ensures `ca-bundle.pem` exists in `dir` and ends with `authority_pem`
/// appended to the host's public root CAs (falling back to `authority_pem`
/// alone if no standard system bundle is present).
fn ensure_bundle(dir: &Path, authority_pem: &str) -> Result<(), Error> {
    let trimmed = authority_pem.trim();
    let existing = fs::read_to_string(dir.join(BUNDLE_FILE)).ok();
    if existing
        .as_deref()
        .is_some_and(|text| text.contains(trimmed))
    {
        return Ok(());
    }
    let system = SYSTEM_CA_BUNDLES
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .filter(|text| text.contains("BEGIN CERTIFICATE"));
    let mut bundle = String::new();
    if let Some(roots) = system {
        bundle.push_str(&roots);
        if !bundle.ends_with('\n') {
            bundle.push('\n');
        }
    }
    bundle.push_str(authority_pem);
    if !bundle.ends_with('\n') {
        bundle.push('\n');
    }
    write_atomic(dir, BUNDLE_FILE, &bundle, PUBLIC_MODE)
}

/// A chain read from its files.
struct Chain {
    authority: CertificateDer<'static>,
    host: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    /// The nearer end of the two certificates.
    ends: SystemTime,
}

impl Chain {
    /// The chain the files hold, or `None` when one does not parse.
    fn parse(pems: &Pems) -> Option<Chain> {
        let authority = CertificateDer::from_pem_slice(pems.authority.as_bytes()).ok()?;
        let host = CertificateDer::from_pem_slice(pems.host.as_bytes()).ok()?;
        let key = PrivateKeyDer::from_pem_slice(pems.key.as_bytes()).ok()?;
        let ends = not_after(&authority)?.min(not_after(&host)?);
        Some(Chain {
            authority,
            host,
            key,
            ends,
        })
    }

    /// Returns `true` if this chain can be reused at `now`: the private key
    /// matches the leaf, both certificates have at least 30 days remaining,
    /// and the leaf verifies under this CA for every host at both `now` and
    /// `now + 30 days`. Checking at `now` also rejects chains generated with a
    /// forward-skewed clock that clients would reject as not yet valid.
    fn fits(&self, hosts: &[String], now: SystemTime) -> bool {
        let Some(then) = now.checked_add(RENEW_BEFORE) else {
            return false;
        };
        let at = |moment: SystemTime| {
            moment
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(UnixTime::since_unix_epoch)
        };
        let (Some(now_at), Some(then_at)) = (at(now), at(then)) else {
            return false;
        };
        self.server_config().is_ok()
            && self.ends >= then
            && self.serves(hosts, now_at)
            && self.serves(hosts, then_at)
    }

    fn serves(&self, hosts: &[String], at: UnixTime) -> bool {
        let mut roots = RootCertStore::empty();
        if roots.add(self.authority.clone()).is_err() {
            return false;
        }
        let Ok(verifier) =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), crypto_provider()).build()
        else {
            return false;
        };
        hosts.iter().all(|host| {
            ServerName::try_from(host.as_str()).is_ok_and(|name| {
                verifier
                    .verify_server_cert(&self.host, &[], &name, &[], at)
                    .is_ok()
            })
        })
    }

    /// Builds a rustls [`ServerConfig`] for the leaf and key, verifying they match.
    fn server_config(&self) -> Result<ServerConfig, rustls::Error> {
        ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![self.host.clone()], self.key.clone_key())
    }

    fn renews_from(&self) -> SystemTime {
        self.ends.checked_sub(RENEW_BEFORE).unwrap_or(UNIX_EPOCH)
    }
}

fn alpn(http1_only: bool) -> Vec<Vec<u8>> {
    if http1_only {
        vec![HTTP11.to_vec()]
    } else {
        vec![HTTP2.to_vec(), HTTP11.to_vec()]
    }
}

fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Generates a new CA and leaf chain covering `hosts`, backdated by one hour
/// from `now`. The CA private key is dropped after signing and never written
/// to disk.
fn generate_chain(hosts: &[String], now: SystemTime, lifetimes: Lifetimes) -> Result<Pems, Error> {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let epoch = rcgen::date_time_ymd(1970, 1, 1);
    let not_before = epoch + since_epoch.saturating_sub(BACKDATE);

    let mut authority = CertificateParams::default();
    authority.distinguished_name = common_name(AUTHORITY_NAME);
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    authority.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    authority.serial_number = Some(serial()?);
    authority.not_before = not_before;
    authority.not_after = epoch + since_epoch + lifetimes.authority;
    let authority_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(chain_not_made)?;
    let authority_pem = authority
        .self_signed(&authority_key)
        .map_err(chain_not_made)?
        .pem();
    let issuer = Issuer::new(authority, authority_key);

    let mut host = CertificateParams::new(hosts.to_vec()).map_err(chain_not_made)?;
    host.distinguished_name = common_name(hosts.first().map_or(SELF_TEST_HOST, String::as_str));
    host.is_ca = IsCa::ExplicitNoCa;
    host.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    host.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    host.serial_number = Some(serial()?);
    host.not_before = not_before;
    host.not_after = epoch + since_epoch + lifetimes.host;
    let host_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(chain_not_made)?;
    let host_pem = host
        .signed_by(&host_key, &issuer)
        .map_err(chain_not_made)?
        .pem();
    drop(issuer);

    Ok(Pems {
        authority: authority_pem,
        host: host_pem,
        key: host_key.serialize_pem(),
    })
}

fn common_name(name: &str) -> DistinguishedName {
    let mut distinguished = DistinguishedName::new();
    distinguished.push(DnType::CommonName, name);
    distinguished
}

/// Generates a random 16-byte positive certificate serial number.
fn serial() -> Result<SerialNumber, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(chain_not_made)?;
    Ok(SerialNumber::from_slice(&bytes))
}

fn chain_not_made(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::ChainNotMade {
        source: source.into(),
    }
}

/// Creates `dir` if missing and enforces mode `0700` regardless of umask.
fn ensure_dir(dir: &Path) -> Result<(), Error> {
    DirBuilder::new()
        .recursive(true)
        .mode(FOLDER_MODE)
        .create(dir)
        // Enforce exact mode even when umask narrowed creation or dir already existed.
        .and_then(|()| fs::set_permissions(dir, Permissions::from_mode(FOLDER_MODE)))
        .map_err(|source| Error::ChainFile {
            path: dir.to_owned(),
            source,
        })
}

/// Atomically writes `contents` to `dir/name` with `mode` via a synced temp file and rename.
fn write_atomic(dir: &Path, name: &str, contents: &str, mode: u32) -> Result<(), Error> {
    let path = dir.join(name);
    let temporary = dir.join(format!("{name}.tmp"));
    let written = (|| {
        match fs::remove_file(&temporary) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            Ok(()) | Err(_) => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    })();
    if written.is_err() {
        // Best effort: the error that matters is the write's.
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(|source| Error::ChainFile { path, source })
}

const SEQUENCE: u8 = 0x30;
/// `[0]`, the version of a certificate, which a version 1 certificate omits.
const VERSION: u8 = 0xa0;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

/// Extracts `notAfter` from `tbsCertificate.validity` (RFC 5280 section 4.1).
///
/// Trust anchors are not expiry-checked during a TLS handshake, so the CA's
/// own expiry is inspected directly here.
fn not_after(der: &[u8]) -> Option<SystemTime> {
    let (certificate, _) = parse_der_element(der, SEQUENCE)?;
    let (mut tbs, _) = parse_der_element(certificate, SEQUENCE)?;
    if tbs.first() == Some(&VERSION) {
        tbs = skip_der_element(tbs)?;
    }
    // Skip serialNumber, signature algorithm, and issuer.
    for _ in 0..3 {
        tbs = skip_der_element(tbs)?;
    }
    let (validity, _) = parse_der_element(tbs, SEQUENCE)?;
    let (tag, time, _) = parse_der_tlv(skip_der_element(validity)?)?;
    read_time(tag, time)
}

/// Parses one DER tag-length-value element with a length encoding of up to 4 bytes.
fn parse_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let (bytes, rest) = rest.split_at_checked(count)?;
        let length = bytes
            .iter()
            .fold(0_usize, |length, byte| (length << 8) | usize::from(*byte));
        (length, rest)
    };
    let (contents, rest) = rest.split_at_checked(length)?;
    Some((tag, contents, rest))
}

fn parse_der_element(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (found, contents, rest) = parse_der_tlv(input)?;
    (found == tag).then_some((contents, rest))
}

fn skip_der_element(input: &[u8]) -> Option<&[u8]> {
    parse_der_tlv(input).map(|(_, _, rest)| rest)
}

/// Parses `UTCTime` (`YYMMDDHHMMSSZ`, years 1950-2049) or `GeneralizedTime`
/// (`YYYYMMDDHHMMSSZ`) per RFC 5280 section 4.1.2.5.
fn read_time(tag: u8, text: &[u8]) -> Option<SystemTime> {
    let digits = std::str::from_utf8(text).ok()?.strip_suffix('Z')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = |at: usize, width: usize| digits.get(at..at + width)?.parse::<i64>().ok();
    let (year, rest) = match (tag, digits.len()) {
        (UTC_TIME, 12) => {
            let short = number(0, 2)?;
            (
                if short >= 50 {
                    1900 + short
                } else {
                    2000 + short
                },
                2,
            )
        }
        (GENERALIZED_TIME, 14) => (number(0, 4)?, 4),
        _ => return None,
    };
    let (month, day) = (number(rest, 2)?, number(rest + 2, 2)?);
    let (hour, minute, second) = (
        number(rest + 4, 2)?,
        number(rest + 6, 2)?,
        number(rest + 8, 2)?,
    );
    let fits = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    if !fits {
        return None;
    }
    let day_ms = tug_providers::utc_date_ms(
        i32::try_from(year).ok()?,
        u32::try_from(month).ok()?,
        u8::try_from(day).ok()?,
    );
    let seconds = day_ms / 1_000 + hour * 3_600 + minute * 60 + second;
    u64::try_from(seconds)
        .ok()
        .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests;
