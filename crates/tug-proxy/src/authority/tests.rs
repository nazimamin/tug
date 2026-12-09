//! Unit tests for local CA generation, validation, renewal, and TLS handshakes
//! over in-memory streams trusting `ca.pem` alone.

use std::collections::BTreeMap;

use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tug_providers::CERTIFICATE_HOSTS;

use super::*;

/// 2027-01-15T08:00:00Z, a whole second, for a chain no handshake uses.
fn fixed() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

fn folder() -> (tempfile::TempDir, PathBuf) {
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("ca");
    (state, dir)
}

fn ensure(dir: &Path, now: SystemTime) -> Authority {
    Authority::ensure(dir, CERTIFICATE_HOSTS, now).unwrap()
}

/// Every file in `dir`, by name.
fn files(dir: &Path) -> BTreeMap<String, String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read_to_string(entry.path()).unwrap())
        })
        .collect()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn store(dir: &Path, now: SystemTime, lifetimes: Lifetimes) -> Pems {
    let pems = generate_chain(&normalize_hosts(CERTIFICATE_HOSTS), now, lifetimes).unwrap();
    ensure_dir(dir).unwrap();
    pems.write(dir).unwrap();
    pems
}

fn days(count: u64) -> Duration {
    Duration::from_secs(count * 86_400)
}

/// A TLS handshake with `authority`, offering `h2` and `http/1.1`, from a
/// client that trusts the certificate in `ca` alone, asks for `name` and
/// offers `alpn`. The protocol chosen, or why the client refused.
async fn handshake(
    authority: &Authority,
    ca: &Path,
    name: &str,
    alpn: &[&[u8]],
) -> Result<Option<Vec<u8>>, String> {
    offered(authority.offering(false), ca, name, alpn).await
}

/// A TLS handshake with the server's settings `tls`, as [`handshake`] makes
/// it.
async fn offered(
    tls: Arc<ServerConfig>,
    ca: &Path,
    name: &str,
    alpn: &[&[u8]],
) -> Result<Option<Vec<u8>>, String> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(&fs::read(ca).unwrap()).unwrap())
        .unwrap();
    let mut config = ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    let connector = TlsConnector::from(Arc::new(config));
    let acceptor = TlsAcceptor::from(tls);
    let (client_io, server_io) = duplex(64 * 1024);
    let server = async {
        let mut tls = acceptor.accept(server_io).await?;
        tls.write_all(b"ok").await?;
        tls.flush().await
    };
    let client = async {
        let name = ServerName::try_from(name.to_owned()).map_err(|error| error.to_string())?;
        let mut tls = connector
            .connect(name, client_io)
            .await
            .map_err(|error| error.to_string())?;
        let mut said = [0; 2];
        tls.read_exact(&mut said)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(&said, b"ok");
        Ok(tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec))
    };
    let (_, chosen) = tokio::join!(server, client);
    chosen
}

#[tokio::test]
async fn a_new_chain_serves_every_listed_host() {
    // "a TLS server using the leaf is trusted by a client that trusts the CA",
    // for each host the chain names and the self-test host.
    let (_state, dir) = folder();
    let authority = ensure(&dir, SystemTime::now());
    let ca = authority.certificate_path().to_owned();
    assert_eq!(ca, dir.join("ca.pem"));
    for host in CERTIFICATE_HOSTS.iter().copied().chain([SELF_TEST_HOST]) {
        let chosen = handshake(&authority, &ca, host, &[]).await;
        assert!(chosen.is_ok(), "{host}: {chosen:?}");
    }
    // A name the chain does not list is refused.
    assert!(
        handshake(&authority, &ca, "other.example", &[])
            .await
            .is_err()
    );
    // "handshake fails when the client does NOT trust our CA": a client that
    // trusts another authority refuses it.
    let (_other_state, other) = folder();
    let stranger = ensure(&other, SystemTime::now());
    let refused = handshake(&authority, stranger.certificate_path(), SELF_TEST_HOST, &[]).await;
    assert!(refused.is_err(), "{refused:?}");
}

#[tokio::test]
async fn tls_offers_h2_first_and_http11_alone_under_http1_only() {
    // `proxy.http1_only`: one chain serves both, and only what TLS offers
    // changes.
    let (_state, dir) = folder();
    let authority = ensure(&dir, SystemTime::now());
    let ca = authority.certificate_path().to_owned();
    let both: &[&[u8]] = &[HTTP2, HTTP11];
    assert_eq!(
        offered(authority.offering(false), &ca, SELF_TEST_HOST, both).await,
        Ok(Some(HTTP2.to_vec()))
    );
    assert_eq!(
        offered(authority.offering(false), &ca, SELF_TEST_HOST, &[HTTP11]).await,
        Ok(Some(HTTP11.to_vec()))
    );
    assert_eq!(
        offered(authority.offering(true), &ca, SELF_TEST_HOST, both).await,
        Ok(Some(HTTP11.to_vec()))
    );
}

/// Whether a start at `now` keeps the chain in `dir` as it is.
fn kept_at(dir: &Path, now: SystemTime) -> bool {
    let before = files(dir);
    ensure(dir, now);
    files(dir) == before
}

/// Whether a start at `now` keeps a chain made at `now` with `lifetimes`.
fn keeps(now: SystemTime, authority: u64, host: u64) -> bool {
    let (_state, dir) = folder();
    let lifetimes = Lifetimes {
        authority: days(authority),
        host: days(host),
    };
    store(&dir, now, lifetimes);
    kept_at(&dir, now)
}

#[test]
fn a_chain_with_under_30_days_left_is_made_again_and_one_with_30_is_kept() {
    let (_state, dir) = folder();
    let made = fixed();
    assert_eq!(ensure(&dir, made).renews_from(), made + days(825 - 30));
    // Exactly 30 days left on the host certificate is enough, and `validTo -
    // now < 30 days` is not.
    assert!(kept_at(&dir, made + days(825 - 30)));
    // "Judged from a clock 20 days before the leaf's expiry: too close."
    let later = made + days(825 - 20);
    assert!(!kept_at(&dir, later));
    // "and the renewed chain is then kept", with 825 days from the renewal.
    assert!(kept_at(&dir, later));
    assert_eq!(ensure(&dir, later).renews_from(), later + days(825 - 30));
    // Again, "on either certificate": a short host certificate, a short
    // authority, a day short of the line, and both exactly on it.
    for (authority, host, kept) in [
        (3_650, 10, false),
        (10, 825, false),
        (3_650, 29, false),
        (29, 825, false),
        (30, 30, true),
    ] {
        assert_eq!(
            keeps(made, authority, host),
            kept,
            "{authority} and {host} days"
        );
    }
}

#[test]
fn a_key_that_is_not_the_certificates_makes_a_new_chain() {
    // A crash between file renames can leave a leaf cert beside a mismatched key.
    let made = fixed();
    let (_state, dir) = folder();
    let first = store(&dir, made, LIFETIMES);
    let (_other_state, other) = folder();
    let second = store(&other, made, LIFETIMES);
    write_atomic(&dir, KEY_FILE, &second.key, SECRET_MODE).unwrap();
    ensure(&dir, made);
    let now = files(&dir);
    assert_ne!(now[AUTHORITY_FILE], first.authority);
    assert_ne!(now[KEY_FILE], second.key);
    // The new chain is whole: kept at the next start.
    ensure(&dir, made);
    assert_eq!(files(&dir), now);
}

#[test]
fn a_chain_cut_short_by_a_crash_between_its_renames_is_made_again() {
    // A start that wrote the first file or the first two of a new chain
    // over an old one and died. Each mix is refused and replaced whole.
    let made = fixed();
    let (_other_state, other) = folder();
    let new = store(&other, made, LIFETIMES);
    for written in [1, 2] {
        let (_state, dir) = folder();
        let old = store(&dir, made, LIFETIMES);
        let order = [(KEY_FILE, &new.key), (HOST_FILE, &new.host)];
        for (name, contents) in order.into_iter().take(written) {
            write_atomic(&dir, name, contents, PUBLIC_MODE).unwrap();
        }
        ensure(&dir, made);
        let now = files(&dir);
        let replaced = now[AUTHORITY_FILE] != old.authority && now[AUTHORITY_FILE] != new.authority;
        assert!(replaced, "{written} of the new files");
    }
}

#[test]
fn a_write_that_fails_leaves_no_temporary_file() {
    // A folder where the file should be makes the rename fail.
    let (_state, dir) = folder();
    ensure_dir(&dir).unwrap();
    fs::create_dir_all(dir.join(KEY_FILE).join("inside")).unwrap();
    let failed = write_atomic(&dir, KEY_FILE, "contents", SECRET_MODE);
    assert!(matches!(failed, Err(Error::ChainFile { .. })), "{failed:?}");
    let names: Vec<String> = files_and_folders(&dir);
    assert_eq!(names, [KEY_FILE]);
}

/// The names in `dir`.
fn files_and_folders(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_chain_another_authority_signed_or_that_misses_a_host_is_made_again() {
    let made = fixed();
    // "still replaces a mismatched pair": a host certificate and its key that
    // another authority signed.
    let (_state, dir) = folder();
    let first = store(&dir, made, LIFETIMES);
    let (_other_state, other) = folder();
    let second = store(&other, made, LIFETIMES);
    write_atomic(&dir, HOST_FILE, &second.host, PUBLIC_MODE).unwrap();
    write_atomic(&dir, KEY_FILE, &second.key, SECRET_MODE).unwrap();
    ensure(&dir, made);
    let renewed = files(&dir);
    assert_ne!(renewed[AUTHORITY_FILE], first.authority);
    assert_ne!(renewed[HOST_FILE], second.host);

    // A chain that omits a requested host must be regenerated.
    let (_state, dir) = folder();
    let fewer = generate_chain(&normalize_hosts(&[]), made, LIFETIMES).unwrap();
    ensure_dir(&dir).unwrap();
    fewer.write(&dir).unwrap();
    ensure(&dir, made);
    assert_ne!(files(&dir)[AUTHORITY_FILE], fewer.authority);

    // A file that is gone or does not parse.
    for (name, contents) in [(KEY_FILE, None), (HOST_FILE, Some("not a certificate"))] {
        let (_state, dir) = folder();
        let stored = store(&dir, made, LIFETIMES);
        match contents {
            Some(contents) => write_atomic(&dir, name, contents, PUBLIC_MODE).unwrap(),
            None => fs::remove_file(dir.join(name)).unwrap(),
        }
        ensure(&dir, made);
        assert_ne!(files(&dir)[AUTHORITY_FILE], stored.authority, "{name}");
    }
}

/// Whether the one private key in `written` is the host certificate's: its
/// public half is inside the host certificate and not inside the
/// authority's, and no other file holds a key.
fn the_one_key_is_the_hosts(written: &BTreeMap<String, String>) -> bool {
    let keys: usize = written
        .values()
        .map(|text| text.matches("-----BEGIN PRIVATE KEY-----").count())
        .sum();
    let key = KeyPair::from_pem(&written[KEY_FILE]).unwrap();
    let der = |name: &str| CertificateDer::from_pem_slice(written[name].as_bytes()).unwrap();
    keys == 1
        && holds(&der(HOST_FILE), key.public_key_raw())
        && !holds(&der(AUTHORITY_FILE), key.public_key_raw())
}

#[test]
fn the_authority_key_is_in_no_file_and_each_file_has_its_mode() {
    // Generates CA and leaf covering the configured hosts and self-test host
    // idempotently without writing the CA private key to disk.
    let (_state, dir) = folder();
    ensure(&dir, fixed());
    let written = files(&dir);
    let names: Vec<&str> = written.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [BUNDLE_FILE, AUTHORITY_FILE, KEY_FILE, HOST_FILE],
        "no other file is left"
    );
    for (path, wanted, label) in [
        // Expected Unix permission modes written as literals rather than reusing constants.
        (dir.clone(), 0o700, ""),
        (dir.join(AUTHORITY_FILE), 0o644, "CERTIFICATE"),
        (dir.join(HOST_FILE), 0o644, "CERTIFICATE"),
        (dir.join(KEY_FILE), 0o600, "PRIVATE KEY"),
    ] {
        assert_eq!(mode(&path), wanted, "{}", path.display());
        let blocks = fs::read_to_string(&path).map_or(1, |text| {
            text.matches(&format!("-----BEGIN {label}-----")).count()
        });
        assert_eq!(blocks, 1, "{}", path.display());
    }
    assert_eq!(mode(&dir.join(BUNDLE_FILE)), 0o644);
    assert!(written[BUNDLE_FILE].contains(written[AUTHORITY_FILE].trim()));
    assert!(the_one_key_is_the_hosts(&written));
    // A second start keeps the chain, and a folder that was left open is
    // made the owner's alone again.
    fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
    assert!(kept_at(&dir, fixed()));
    assert_eq!(mode(&dir), 0o700);
}

#[test]
fn the_bundle_rebuilds_when_missing_or_after_renewal() {
    let (_state, dir) = folder();
    let made = fixed();
    ensure(&dir, made);
    let first = files(&dir);
    assert!(first[BUNDLE_FILE].contains(first[AUTHORITY_FILE].trim()));

    // Removing ca-bundle.pem alone rebuilds the bundle while keeping ca.pem.
    fs::remove_file(dir.join(BUNDLE_FILE)).unwrap();
    ensure(&dir, made);
    let rebuilt = files(&dir);
    assert_eq!(rebuilt[AUTHORITY_FILE], first[AUTHORITY_FILE]);
    assert_eq!(rebuilt[BUNDLE_FILE], first[BUNDLE_FILE]);

    // Renewing the chain replaces the old authority in ca-bundle.pem.
    let later = made + days(825 - 20);
    ensure(&dir, later);
    let renewed = files(&dir);
    assert_ne!(renewed[AUTHORITY_FILE], first[AUTHORITY_FILE]);
    assert!(renewed[BUNDLE_FILE].contains(renewed[AUTHORITY_FILE].trim()));
    assert!(!renewed[BUNDLE_FILE].contains(first[AUTHORITY_FILE].trim()));
}

/// Whether `der` holds `bytes` in a row.
fn holds(der: &[u8], bytes: &[u8]) -> bool {
    der.windows(bytes.len()).any(|window| window == bytes)
}

#[test]
fn the_new_chain_has_expected_x509_extensions() {
    // Verify DER-encoded X.509 extensions for both CA and leaf certificates.
    // The ECDSA leaf excludes keyEncipherment, which applies only to RSA keys.
    let made = fixed();
    let pems = generate_chain(&normalize_hosts(CERTIFICATE_HOSTS), made, LIFETIMES).unwrap();
    let chain = Chain::parse(&pems).unwrap();
    assert!(chain.fits(&normalize_hosts(CERTIFICATE_HOSTS), made));
    let (authority, host) = (chain.authority.as_ref(), chain.host.as_ref());
    let constraints: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff];
    let usage: &[u8] = &[
        0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02,
    ];
    let server: &[u8] = &[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
    let ecdsa_sha256: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
    let first = CERTIFICATE_HOSTS[0].as_bytes();
    let length = u8::try_from(first.len()).unwrap();
    let cases: [(&str, &[u8], Vec<u8>, bool); 11] = [
        // `basicConstraints`, critical: `cA` true; an empty sequence.
        (
            "authority is a CA",
            authority,
            [constraints, &[0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff]].concat(),
            true,
        ),
        (
            "host is no CA",
            host,
            [constraints, &[0x04, 0x02, 0x30, 0x00]].concat(),
            true,
        ),
        // `keyUsage`, critical: digital signature, certificate and CRL
        // signing; digital signature alone.
        (
            "authority signs",
            authority,
            [usage, &[0x01, 0x86]].concat(),
            true,
        ),
        (
            "host signs alone",
            host,
            [usage, &[0x07, 0x80]].concat(),
            true,
        ),
        // `extKeyUsage` server authentication, on the host certificate alone.
        ("host serves", host, server.to_vec(), true),
        ("authority serves not", authority, server.to_vec(), false),
        // Both signed with ECDSA and SHA-256.
        (
            "authority signed with ECDSA",
            authority,
            ecdsa_sha256.to_vec(),
            true,
        ),
        ("host signed with ECDSA", host, ecdsa_sha256.to_vec(), true),
        // `CN=Tug Local CA`, and the host certificate after the first host.
        (
            "authority's name",
            authority,
            b"\x0c\x0cTug Local CA".to_vec(),
            true,
        ),
        (
            "host's name",
            host,
            [&[0x55, 0x04, 0x03, 0x0c, length][..], first].concat(),
            true,
        ),
        (
            "host's issuer",
            host,
            b"\x0c\x0cTug Local CA".to_vec(),
            true,
        ),
    ];
    for (what, certificate, bytes, present) in cases {
        assert_eq!(holds(certificate, &bytes), present, "{what}");
    }
    // Each ends when its lifetime says.
    assert_eq!(
        (not_after(host), not_after(authority)),
        (Some(made + days(825)), Some(made + days(3_650)))
    );
    assert!(pems.key.starts_with("-----BEGIN PRIVATE KEY-----"));
}

#[test]
fn a_new_chain_starts_an_hour_back_with_a_random_serial_and_names_each_host_once() {
    // Certificates are backdated by 1 hour for clock skew and carry random 16-byte serials.
    let made = fixed();
    let hosts = normalize_hosts(&[SELF_TEST_HOST, "a.example", "", "a.example"]);
    assert_eq!(hosts, [SELF_TEST_HOST, "a.example"]);
    let chain = Chain::parse(&generate_chain(&hosts, made, LIFETIMES).unwrap()).unwrap();
    let at =
        |time: SystemTime| UnixTime::since_unix_epoch(time.duration_since(UNIX_EPOCH).unwrap());
    let minutes = |count: u64| Duration::from_secs(count * 60);
    assert!(chain.serves(&hosts, at(made - minutes(59))));
    assert!(!chain.serves(&hosts, at(made - minutes(61))));
    let serial = |der: &[u8]| {
        let (certificate, _) = parse_der_element(der, SEQUENCE).unwrap();
        let (tbs, _) = parse_der_element(certificate, SEQUENCE).unwrap();
        let (_, number, _) = parse_der_tlv(skip_der_element(tbs).unwrap()).unwrap();
        number.to_vec()
    };
    let other = Chain::parse(&generate_chain(&hosts, made, LIFETIMES).unwrap()).unwrap();
    let serials = [
        serial(&chain.authority),
        serial(&chain.host),
        serial(&other.authority),
        serial(&other.host),
    ];
    for (index, number) in serials.iter().enumerate() {
        assert!((15..=17).contains(&number.len()), "{number:?}");
        assert!(
            !serials[index + 1..].contains(number),
            "a serial came twice"
        );
    }
}

#[test]
fn the_end_of_a_certificate_is_read_in_both_forms_of_time() {
    // RFC 5280 writes a date before 2050 as a `UTCTime` and a later one as
    // a `GeneralizedTime`; `rcgen` does the same.
    let made = fixed();
    let long = Lifetimes {
        authority: days(40 * 365),
        host: days(825),
    };
    let chain = Chain::parse(&generate_chain(&normalize_hosts(&[]), made, long).unwrap()).unwrap();
    let host = chain.host.as_ref();
    let cut = &host[..host.len() / 2];
    for (der, end) in [
        (chain.authority.as_ref(), Some(made + days(40 * 365))),
        (host, Some(made + days(825))),
        // Cut short, not a certificate, or nothing.
        (cut, None),
        (b"\x30\x03\x02\x01\x00".as_slice(), None),
        (b"".as_slice(), None),
    ] {
        assert_eq!(not_after(der), end, "{} bytes", der.len());
    }
    let cases: [(u8, &[u8], Option<u64>); 14] = [
        // A two-digit year of 50 or more is in the 1900s, below 50 in the
        // 2000s.
        (UTC_TIME, b"491231235959Z", Some(2_524_607_999)),
        (UTC_TIME, b"700101000000Z", Some(0)),
        (UTC_TIME, b"000229120000Z", Some(951_825_600)),
        (GENERALIZED_TIME, b"20500101000000Z", Some(2_524_608_000)),
        (UTC_TIME, b"20500101000000Z", None),
        (GENERALIZED_TIME, b"500101000000Z", None),
        (UTC_TIME, b"701301000000Z", None),
        (UTC_TIME, b"700100000000Z", None),
        (UTC_TIME, b"700101240000Z", None),
        (UTC_TIME, b"700101006000Z", None),
        (UTC_TIME, b"7001010000+0Z", None),
        (UTC_TIME, b"700101000000", None),
        (SEQUENCE, b"700101000000Z", None),
        // Before 1970: no end a running chain can have.
        (UTC_TIME, b"500101000000Z", None),
    ];
    for (tag, text, seconds) in cases {
        let end = seconds.map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(
            read_time(tag, text),
            end,
            "{}",
            String::from_utf8_lossy(text)
        );
    }
}

#[test]
fn the_authority_prints_no_key() {
    let (_state, dir) = folder();
    let authority = ensure(&dir, fixed());
    let key = &files(&dir)[KEY_FILE];
    let body: Vec<&str> = key
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let printed = format!("{authority:?} {authority:#?}");
    for line in body {
        assert!(!printed.contains(line), "{printed}");
    }
    assert!(printed.contains("ca.pem"), "{printed}");
}

#[tokio::test]
async fn a_chain_made_while_the_clock_ran_ahead_is_made_again() {
    // A chain whose certificates begin after `now` is rejected by clients as
    // not yet valid, so validation checks both `now` and 30 days ahead.
    let (_state, dir) = folder();
    let now = SystemTime::now();
    store(&dir, now + days(10), LIFETIMES);
    assert!(!kept_at(&dir, now), "a chain not yet valid was kept");
    let authority = ensure(&dir, now);
    let ca = authority.certificate_path().to_owned();
    let chosen = handshake(&authority, &ca, SELF_TEST_HOST, &[]).await;
    assert!(chosen.is_ok(), "{chosen:?}");
    // Inside the hour each certificate is backdated by, a chain made a
    // little ahead is valid now, and kept.
    let (_state, near) = folder();
    store(&near, now + Duration::from_secs(1_800), LIFETIMES);
    assert!(kept_at(&near, now));
}
