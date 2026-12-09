//! Launch-token extraction from `CONNECT` credentials and base-URL path prefixes.
//!
//! Launches started via `tug claude` or `tug codex` attach a bearer launch
//! token either as the Basic password in `Proxy-Authorization` (MITM mode) or
//! in a `/tug-launch/<token>/` path prefix (base-URL mode). This module only
//! extracts the raw token. Hashing and lookup happen in `tug-core`. Missing or
//! malformed credentials simply yield no launch rather than a refusal.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD_PAD_INDIFFERENT;
use http::HeaderMap;
use http::header::PROXY_AUTHORIZATION;

/// The prefix of a base-URL path that names a launch, before the token.
const PATH_PREFIX: &str = "/tug-launch/";

/// The first segment of that prefix, as the classification reads it.
const PREFIX_SEGMENT: &str = "tug-launch";

/// The scheme of the credentials a proxy URL with a user and a password gives.
const BASIC: &str = "basic";

/// Redacted launch bearer token extracted from a client request.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LaunchToken(Box<str>);

impl LaunchToken {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for LaunchToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LaunchToken([redacted])")
    }
}

/// Extracts a launch token from the password of a `CONNECT` request's
/// `Proxy-Authorization: Basic` header (`http://tug:<token>@<address>`).
pub(crate) fn from_connect_headers(headers: &HeaderMap) -> Option<LaunchToken> {
    let value = headers.get(PROXY_AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, credentials) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case(BASIC) {
        return None;
    }
    let decoded = STANDARD_PAD_INDIFFERENT.decode(credentials.trim()).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (_, password) = decoded.split_once(':')?;
    (!password.is_empty()).then(|| LaunchToken(password.into()))
}

/// Strips a leading `/tug-launch/<token>/` prefix from `target`, returning the
/// extracted token and the remaining path starting with `/`.
pub(crate) fn strip_from_path(target: &str) -> (Option<LaunchToken>, &str) {
    let Some(after) = target.strip_prefix(PATH_PREFIX) else {
        return (None, target);
    };
    match after.find('/') {
        Some(end) if end > 0 => (Some(LaunchToken(after[..end].into())), &after[end..]),
        Some(_) | None => (None, target),
    }
}

/// Returns `true` if `target` still names `tug-launch` as its first normalized
/// path segment (for example `/tug-launch/<token>` with no trailing path,
/// `//tug-launch/...`, or percent-encoded variants), preventing malformed
/// launch prefixes from being forwarded upstream.
pub(crate) fn has_launch_prefix_segment(target: &str) -> bool {
    let form = tug_providers::classification_form(target);
    let first = form.trim_start_matches('/').split('/').next();
    first.is_some_and(|segment| segment.eq_ignore_ascii_case(PREFIX_SEGMENT))
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    const TOKEN: &str = "0f6b7f2a1c3d4e5f8a9b0c1d2e3f4a5b0f6b7f2a1c3d4e5f8a9b0c1d2e3f4a5b";

    fn presented(value: Option<&str>) -> Option<String> {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(PROXY_AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        }
        from_connect_headers(&headers).map(|token| token.as_str().to_owned())
    }

    fn basic(credentials: impl AsRef<[u8]>) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials)
        )
    }

    /// The token each `Proxy-Authorization` gives, or none.
    fn read_from_credentials() {
        // Seven bytes, which take two `=` of padding when it is written.
        let unpadded = base64::engine::general_purpose::STANDARD_NO_PAD.encode("tug:abc");
        let cases = [
            // Standard proxy URL credentials (`http://tug:<token>@127.0.0.1:3457`).
            (Some(basic(format!("tug:{TOKEN}"))), Some(TOKEN)),
            // The scheme in any case, the credentials trimmed and padding left
            // off, and a password with a colon.
            (Some(format!("  bAsIc   {unpadded}  ")), Some("abc")),
            (Some(basic("tug:a:b")), Some("a:b")),
            // No launch, and no refusal either: no header, another scheme,
            // credentials that do not decode, and no password.
            (None, None),
            (Some(format!("Bearer {TOKEN}")), None),
            (Some("Basic".to_owned()), None),
            (Some("Basic not*base64".to_owned()), None),
            (Some(basic("tug")), None),
            (Some(basic("tug:")), None),
            (Some(basic([b't', b':', 0xff])), None),
        ];
        for (value, token) in cases {
            assert_eq!(presented(value.as_deref()).as_deref(), token, "{value:?}");
        }
    }

    /// The token and the rest of each base-URL target.
    fn read_from_paths() {
        // `ANTHROPIC_BASE_URL=http://127.0.0.1:3457/tug-launch/<token>`, with
        // the path Claude Code puts after it.
        let launched = format!("/tug-launch/{TOKEN}/v1/messages?beta=true");
        let cases = [
            (launched.as_str(), Some(TOKEN), "/v1/messages?beta=true"),
            ("/tug-launch/t/", Some("t"), "/"),
            // Token runs to the next `/` and must be non-empty. Everything else
            // passes through untouched.
            ("/v1/messages", None, "/v1/messages"),
            ("/tug-launch//v1/messages", None, "/tug-launch//v1/messages"),
            ("/tug-launch/t", None, "/tug-launch/t"),
            ("/tug-launch/t?beta=true", None, "/tug-launch/t?beta=true"),
            (
                "/tug-launchx/t/v1/messages",
                None,
                "/tug-launchx/t/v1/messages",
            ),
            (
                "/TUG-LAUNCH/t/v1/messages",
                None,
                "/TUG-LAUNCH/t/v1/messages",
            ),
            (
                "/v1/tug-launch/t/messages",
                None,
                "/v1/tug-launch/t/messages",
            ),
        ];
        for (target, token, rest) in cases {
            let (found, after) = strip_from_path(target);
            let found = found.map(|token| token.as_str().to_owned());
            assert_eq!((found.as_deref(), after), (token, rest), "{target}");
        }
    }

    #[test]
    fn a_launch_token_is_read_from_basic_credentials_and_from_a_path_prefix() {
        read_from_credentials();
        read_from_paths();
    }

    #[test]
    fn a_target_that_still_names_the_prefix_is_known_as_one() {
        for named in [
            "/tug-launch/t",
            "/tug-launch/t?beta=true",
            "//tug-launch/t/v1/messages",
            "/TUG-LAUNCH/t/v1/messages",
            "/%74ug-launch/t/v1/messages",
            "/tug-launch%2Ft%2Fv1/messages",
            "/tug-launch",
            "/tug-launch?x",
            "\\tug-launch\\t",
        ] {
            assert!(has_launch_prefix_segment(named), "{named}");
        }
        for other in [
            "/v1/messages",
            "/tug-launchx/t/v1",
            "/v1/tug-launch/t/",
            "/",
            "",
        ] {
            assert!(!has_launch_prefix_segment(other), "{other}");
        }
    }

    #[test]
    fn a_token_never_prints() {
        let (token, _) = strip_from_path(&format!("/tug-launch/{TOKEN}/v1/messages"));
        let printed = format!("{token:?} {token:#?}");
        assert!(!printed.contains(TOKEN), "{printed}");
        assert!(printed.contains("[redacted]"), "{printed}");
    }
}
