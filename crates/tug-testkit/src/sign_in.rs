//! Synthetic OAuth2 + PKCE sign-in approval and token-exchange validation.
//!
//! Validates authorize URLs produced by Tug's OAuth flow, records their state,
//! redirect URI, and S256 PKCE challenge, and verifies the subsequent
//! `authorization_code` exchange on the fake token endpoint.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::account::AccountId;
use crate::error::Error;

/// Claude Code's OAuth client ID.
pub(crate) const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Authorize endpoint path expected on sign-in URLs.
const AUTHORIZE_PATH: &str = "/oauth/authorize";

/// Authorize query parameters that must match fixed values.
const FIXED_PARAMS: [(&str, &str); 4] = [
    ("code", "true"),
    ("client_id", CLIENT_ID),
    ("response_type", "code"),
    ("code_challenge_method", "S256"),
];

/// Authorize query parameters that must be present and non-empty.
const REQUIRED_PARAMS: [&str; 3] = ["redirect_uri", "code_challenge", "state"];

/// Required OAuth scope for inference requests.
const INFERENCE_SCOPE: &str = "user:inference";

/// Result of approving an OAuth sign-in URL with [`FakeAnthropic::authorize`](crate::FakeAnthropic::authorize).
///
/// Provides the single-use authorization code, original `state`, full
/// loopback callback URL, and manual `code#state` paste string.
///
/// ```no_run
/// # fn example(fake: tug_testkit::FakeAnthropic, url: &str) -> Result<(), tug_testkit::Error> {
/// use tug_testkit::AccountId;
///
/// // `url` is the authorize URL the program under test printed.
/// let approved = fake.authorize(&AccountId::new("c"), url)?;
/// // Either visit the loopback redirect, as the browser would ...
/// let visit = approved.callback_url();
/// // ... or paste what the code page shows.
/// let paste = approved.pasted_code();
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorization {
    code: String,
    state: String,
    redirect_uri: String,
}

impl Authorization {
    /// Returns the single-use authorization code.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns the `state` value copied from the authorize URL.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Builds the redirect callback URL with `code` and `state` appended as query parameters.
    pub fn callback_url(&self) -> String {
        let joint = if self.redirect_uri.contains('?') {
            '&'
        } else {
            '?'
        };
        format!(
            "{}{joint}code={}&state={}",
            self.redirect_uri,
            percent_encode(&self.code),
            percent_encode(&self.state)
        )
    }

    /// Formats `code#state` for manual code-paste flows.
    pub fn pasted_code(&self) -> String {
        format!("{}#{}", self.code, self.state)
    }
}

/// Approved sign-in waiting for its authorization code to be exchanged.
#[derive(Debug)]
pub(crate) struct PendingSignIn {
    pub(crate) account: AccountId,
    code: String,
    state: String,
    redirect_uri: String,
    challenge: String,
}

impl PendingSignIn {
    /// Validates `url` and creates a pending sign-in for `account` under `code`.
    pub(crate) fn approve(
        account: AccountId,
        code: String,
        url: &str,
    ) -> Result<PendingSignIn, Error> {
        let (path, query) = url
            .split_once('?')
            .ok_or(Error::AuthorizeUrl { parameter: "query" })?;
        if !path.ends_with(AUTHORIZE_PATH) {
            return Err(Error::AuthorizeUrl { parameter: "path" });
        }
        let params = QueryParams::parse(query);
        if let Some(&(name, _)) = FIXED_PARAMS
            .iter()
            .find(|(name, value)| params.get(name) != Some(*value))
        {
            return Err(Error::AuthorizeUrl { parameter: name });
        }
        if let Some(&name) = REQUIRED_PARAMS
            .iter()
            .find(|name| params.get(name).is_none())
        {
            return Err(Error::AuthorizeUrl { parameter: name });
        }
        let scopes = params.get("scope").unwrap_or_default();
        if !scopes.split(' ').any(|scope| scope == INFERENCE_SCOPE) {
            return Err(Error::AuthorizeUrl { parameter: "scope" });
        }
        let own = |name| params.get(name).unwrap_or_default().to_owned();
        Ok(PendingSignIn {
            account,
            code,
            state: own("state"),
            redirect_uri: own("redirect_uri"),
            challenge: own("code_challenge"),
        })
    }

    pub(crate) fn code(&self) -> &str {
        &self.code
    }

    pub(crate) fn authorization(&self) -> Authorization {
        Authorization {
            code: self.code.clone(),
            state: self.state.clone(),
            redirect_uri: self.redirect_uri.clone(),
        }
    }

    /// Checks an exchange of this sign-in's code, and says what is wrong.
    pub(crate) fn check(&self, exchange: &Exchange) -> Result<(), &'static str> {
        if exchange.client_id != CLIENT_ID {
            return Err("client_id is not Claude Code's");
        }
        if exchange.redirect_uri != self.redirect_uri {
            return Err("redirect_uri is not the one the code was issued for");
        }
        if exchange.state != self.state {
            return Err("state is not the one the code was issued for");
        }
        if challenge(&exchange.code_verifier) != self.challenge {
            return Err("code_verifier does not match the code_challenge");
        }
        Ok(())
    }
}

/// Fields parsed from an `authorization_code` token exchange request.
#[derive(Debug)]
pub(crate) struct Exchange {
    pub(crate) code: String,
    state: String,
    client_id: String,
    redirect_uri: String,
    code_verifier: String,
}

impl Exchange {
    /// Extracts exchange fields from a JSON request body, returning `None` if any field is missing.
    pub(crate) fn from_body(body: &Value) -> Option<Exchange> {
        let field = |name: &str| body.get(name)?.as_str().map(str::to_owned);
        Some(Exchange {
            code: field("code")?,
            state: field("state")?,
            client_id: field("client_id")?,
            redirect_uri: field("redirect_uri")?,
            code_verifier: field("code_verifier")?,
        })
    }
}

/// Computes the PKCE S256 challenge (base64url without padding of SHA-256).
fn challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// Encodes `bytes` as unpadded base64url (RFC 4648 section 5).
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        // Three input bytes encode to four chars. One or two bytes encode to two or three chars.
        for at in 0..=chunk.len() {
            let index = (group >> (18 - 6 * at)) & 63;
            text.push(char::from(ALPHABET[index as usize]));
        }
    }
    text
}

/// Decoded `application/x-www-form-urlencoded` query parameters.
#[derive(Debug)]
struct QueryParams(Vec<(String, String)>);

impl QueryParams {
    fn parse(query: &str) -> QueryParams {
        let query = query.split('#').next().unwrap_or_default();
        let pairs = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter_map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                Some((form_decode(name)?, form_decode(value)?))
            })
            .collect();
        QueryParams(pairs)
    }

    /// Returns the first non-empty value for `name`.
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(have, _)| have == name)
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    }
}

/// Decodes form-encoded text where `+` is space and `%XX` is a byte.
fn form_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let high = hex(rest.next()?)?;
                let low = hex(rest.next()?)?;
                bytes.push((high << 4) | low);
            }
            other => bytes.push(other),
        }
    }
    String::from_utf8(bytes).ok()
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set as `%XX`.
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_the_one_rfc_7636_gives_for_its_verifier() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn base64url_matches_rfc_4648_for_every_tail_length() {
        // RFC 4648 section 10, without padding, in the URL-safe alphabet. The
        // two-letter test vector is omitted because the spell-checker flags it
        // as a typo, and "fooba" exercises the same two-byte tail length.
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
    fn a_query_decodes_as_a_form_and_encodes_back() {
        let params = QueryParams::parse("a=x%3Ay+z&b=&a=second&broken=%zz#frag");
        assert_eq!(params.get("a"), Some("x:y z"));
        assert_eq!(params.get("b"), None);
        assert_eq!(params.get("broken"), None);
        assert_eq!(percent_encode("a b/c~d"), "a%20b%2Fc~d");
    }
}
