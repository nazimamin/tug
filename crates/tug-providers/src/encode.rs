//! The encodings the wire uses: base64url, and the form encoding of a URL's
//! query, written out because each is a few lines.

/// Encodes `bytes` as unpadded base64url (RFC 4648 section 5).
pub(crate) fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        // Three bytes make four characters, one or two make two or three.
        for at in 0..=chunk.len() {
            let index = (group >> (18 - 6 * at)) & 63;
            let digit = ALPHABET.get(index as usize).copied().unwrap_or(b'A');
            text.push(char::from(digit));
        }
    }
    text
}

/// Decodes unpadded or padded base64url (RFC 4648 section 5), such as JWT
/// segments. Returns `None` on invalid alphabet bytes or an impossible tail
/// length (`len % 4 == 1`).
pub(crate) fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let (chunks, remainder) = trimmed.as_bytes().as_chunks::<4>();
    for chunk in chunks {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let c = b64_val(chunk[2])?;
        let d = b64_val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }
    match remainder {
        [] => Some(out),
        [x, y] => {
            let (a, b) = (b64_val(*x)?, b64_val(*y)?);
            out.push((a << 2) | (b >> 4));
            Some(out)
        }
        [x, y, z] => {
            let (a, b, c) = (b64_val(*x)?, b64_val(*y)?, b64_val(*z)?);
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            Some(out)
        }
        _ => None,
    }
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' | b'+' => Some(62),
        b'_' | b'/' => Some(63),
        _ => None,
    }
}

/// Encodes `text` using `application/x-www-form-urlencoded` rules: spaces as
/// `+`, ASCII letters, digits, and `*-._` verbatim, and all other bytes as
/// `%XX`.
pub(crate) fn query_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b'-' | b'.' | b'_') {
            out.push(char::from(byte));
        } else if byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Returns the first decoded value of `name` in an
/// `application/x-www-form-urlencoded` query string, or `None` when absent.
///
/// Decodes `+` as space and `%XX` as a raw byte, leaves malformed escapes
/// literal, and replaces invalid UTF-8 sequences with U+FFFD.
pub(crate) fn query_get(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find(|(key, _)| form_decode(key) == name)
        .map(|(_, value)| form_decode(value))
}

fn form_decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let raw = text.as_bytes();
    let mut i = 0;
    while let Some(&byte) = raw.get(i) {
        let escaped = (byte == b'%')
            .then(|| raw.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (byte, escaped) {
            (_, Some(decoded)) => {
                bytes.push(decoded);
                i += 3;
            }
            (b'+', None) => {
                bytes.push(b' ');
                i += 1;
            }
            (other, None) => {
                bytes.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Parsed components of an absolute URL needed for OAuth callbacks and link
/// validation: lowercased scheme and host, optional port, path, and query.
#[derive(Debug)]
pub(crate) struct Url<'t> {
    pub(crate) scheme: String,
    pub(crate) host: String,
    pub(crate) port: Option<u16>,
    pub(crate) path: &'t str,
    pub(crate) query: &'t str,
}

impl<'t> Url<'t> {
    /// `text` read as `scheme://authority/path?query#fragment`, or `None`
    /// when it has no scheme, no host or a port that is not a number. Supports
    /// bracketed IPv6 hosts such as `[::1]` with or without a port.
    pub(crate) fn parse(text: &'t str) -> Option<Url<'t>> {
        let (scheme, rest) = text.split_once("://")?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, rest) = rest.split_at(end);
        let host_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let (host, port) = parse_host_port(host_port)?;
        if host.is_empty() {
            return None;
        }
        let rest = rest.split('#').next().unwrap_or_default();
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        Some(Url {
            scheme: scheme.to_ascii_lowercase(),
            host: host.to_ascii_lowercase(),
            port,
            path,
            query,
        })
    }
}

fn parse_host_port(host_port: &str) -> Option<(&str, Option<u16>)> {
    if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        if close <= 1 {
            return None;
        }
        let host = host_port.get(..=close)?;
        let tail = host_port.get(close + 1..)?;
        return match tail {
            "" | ":" => Some((host, None)),
            _ => Some((host, Some(parse_port(tail.strip_prefix(':')?)?))),
        };
    }
    match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() => Some((host, Some(parse_port(port)?))),
        Some((host, _)) => Some((host, None)),
        None => Some((host_port, None)),
    }
}

fn parse_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_matches_rfc_4648_for_every_tail_length() {
        // RFC 4648 section 10, without padding, in the URL-safe alphabet.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64url(input.as_bytes()), expected, "{input:?}");
        }
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn a_query_is_read_and_written_as_url_search_params_does() {
        assert_eq!(query_encode("a b:c/~"), "a+b%3Ac%2F%7E");
        let query = "code=a%2Bb+c&state=&code=second&broken=%zz&e=%C3%A9";
        assert_eq!(query_get(query, "code").as_deref(), Some("a+b c"));
        assert_eq!(query_get(query, "state").as_deref(), Some(""));
        assert_eq!(query_get(query, "broken").as_deref(), Some("%zz"));
        assert_eq!(query_get(query, "e").as_deref(), Some("é"));
        assert_eq!(query_get(query, "missing"), None);
    }

    #[test]
    fn a_url_is_cut_into_its_parts() {
        let url = Url::parse("HTTP://user@LocalHost:5432/callback?code=x#frag").unwrap();
        assert_eq!(
            (url.scheme.as_str(), url.host.as_str()),
            ("http", "localhost")
        );
        assert_eq!(
            (url.port, url.path, url.query),
            (Some(5432), "/callback", "code=x")
        );
        assert!(Url::parse("no scheme here").is_none());
        assert!(Url::parse("https://host:port/").is_none());
    }

    #[test]
    fn bracketed_ipv6_urls_parse_with_and_without_a_port() {
        let with_port = Url::parse("http://[::1]:1234/callback?code=c&state=s").unwrap();
        assert_eq!(
            (
                with_port.scheme.as_str(),
                with_port.host.as_str(),
                with_port.port,
                with_port.path,
                with_port.query
            ),
            ("http", "[::1]", Some(1234), "/callback", "code=c&state=s")
        );
        let portless = Url::parse("http://[::1]/callback?code=c&state=s").unwrap();
        assert_eq!(
            (
                portless.scheme.as_str(),
                portless.host.as_str(),
                portless.port,
                portless.path,
                portless.query
            ),
            ("http", "[::1]", None, "/callback", "code=c&state=s")
        );
        let trailing_colon = Url::parse("http://[::1]:/callback").unwrap();
        assert_eq!(
            (trailing_colon.host.as_str(), trailing_colon.port),
            ("[::1]", None)
        );
        let with_user = Url::parse("HTTP://u@[::A]:8080/p").unwrap();
        assert_eq!(
            (
                with_user.scheme.as_str(),
                with_user.host.as_str(),
                with_user.port
            ),
            ("http", "[::a]", Some(8080))
        );
        for bad in [
            "http://[]/callback",
            "http://[::1/callback",
            "http://[::1]:port/callback",
            "http://[::1]:99999/callback",
            "http://[::1]:+80/callback",
            "http://[::1].example/callback",
        ] {
            assert!(Url::parse(bad).is_none(), "{bad}");
        }
    }
}
