//! Anthropic OAuth sign-in flow: PKCE authorization URLs, pasted callback
//! parsing, loopback callback handling, and authorization-code exchange.
//!
//! Each sign-in produces two authorize URLs sharing one PKCE challenge and
//! state so the browser's loopback callback and a manually pasted code can
//! race. The first usable answer is exchanged under the redirect URI it came
//! from.

use std::borrow::Cow;
use std::fmt;

use http::{StatusCode, Uri};
use sha2::{Digest, Sha256};
use tug_domain::Text;

use crate::encode::{Url, base64url, query_encode, query_get};
use crate::text::safe_line;
use crate::token::{AuthRequest, CLIENT_ID, json_string, post_json};

/// Authorization endpoint where the browser signs in.
pub const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";

/// The page that shows a code to paste, which works from any device.
pub const MANUAL_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";

/// The scopes a sign-in asks for.
pub const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

/// The scope a long-lived sign-in asks for.
pub const LONG_LIVED_SCOPES: &str = "user:inference";

/// Requested lifetime for a long-lived sign-in in seconds: 365 days.
pub const LONG_LIVED_EXPIRES_IN: u64 = 365 * 24 * 3600;

/// Slack subtracted from [`LONG_LIVED_EXPIRES_IN`] when verifying that the
/// token endpoint actually honored the long-lived request.
pub const LONG_LIVED_SLACK_SECS: u64 = 86_400;

/// Days before a long-lived token expires when status and upkeep start warning.
pub const LONG_LIVED_WARN_DAYS: i64 = 14;

/// Where the loopback listener sends the browser once it has the code.
pub const CALLBACK_SUCCESS: &str = "https://platform.claude.com/oauth/code/success?app=claude-code";

/// The loopback listener's path.
const CALLBACK_PATH: &str = "/callback";

/// One answer of the loopback listener: its status, the headers it sets and its
/// body each. A [`Callback`] names its page with [`Callback::page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallbackPage {
    status: StatusCode,
    headers: &'static [(&'static str, &'static str)],
    body: &'static str,
}

impl CallbackPage {
    pub(crate) const fn new(
        status: StatusCode,
        headers: &'static [(&'static str, &'static str)],
        body: &'static str,
    ) -> CallbackPage {
        CallbackPage {
            status,
            headers,
            body,
        }
    }

    /// The status.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The headers the page sets, by name and value, names in lower case.
    #[must_use]
    pub fn headers(&self) -> &'static [(&'static str, &'static str)] {
        self.headers
    }

    /// The body, empty for the redirect.
    #[must_use]
    pub fn body(&self) -> &'static str {
        self.body
    }
}

const HTML: &[(&str, &str)] = &[("content-type", "text/html")];

/// The browser's return with a code: a redirect to [`CALLBACK_SUCCESS`].
pub const CALLBACK_SIGNED_IN: CallbackPage = CallbackPage {
    status: StatusCode::FOUND,
    headers: &[("location", CALLBACK_SUCCESS)],
    body: "",
};

/// The provider refused the sign-in.
pub const CALLBACK_FAILED: CallbackPage = CallbackPage {
    status: StatusCode::OK,
    headers: HTML,
    body: "<html><body><h2>Authentication failed</h2><p>You can close this tab.</p></body></html>",
};

/// A return with no state, or with another sign-in's.
pub const CALLBACK_WRONG_STATE: CallbackPage = CallbackPage {
    status: StatusCode::BAD_REQUEST,
    headers: HTML,
    body: "<html><body><h2>Invalid request</h2><p>State mismatch. You can close this tab.</p></body></html>",
};

/// Any other target.
pub const CALLBACK_NOT_FOUND: CallbackPage = CallbackPage {
    status: StatusCode::NOT_FOUND,
    headers: &[],
    body: "Not found",
};

/// A request line whose target cannot be read, which the listener answers
/// before calling [`SignIn::read_callback`].
pub const CALLBACK_BAD_REQUEST: CallbackPage = CallbackPage {
    status: StatusCode::BAD_REQUEST,
    headers: &[],
    body: "Bad request",
};

/// Where a code is sent back to, and so the redirect its exchange names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Redirect {
    /// The code page, [`MANUAL_REDIRECT`].
    Manual,
    /// `http://localhost:<port>/callback`, a listener on this machine.
    Loopback(u16),
}

impl Redirect {
    fn uri(self) -> String {
        match self {
            Redirect::Manual => MANUAL_REDIRECT.to_owned(),
            Redirect::Loopback(port) => format!("http://localhost:{port}{CALLBACK_PATH}"),
        }
    }
}

/// An authorization code. It is good for one exchange, so its `Debug`
/// prints `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
struct AuthCode(Box<str>);

impl fmt::Debug for AuthCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthCode([redacted])")
    }
}

/// A code to exchange, with the redirect it was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    code: AuthCode,
    redirect: Redirect,
}

impl Answer {
    /// The redirect the code was issued for.
    #[must_use]
    pub fn redirect(&self) -> Redirect {
        self.redirect
    }
}

/// What a paste was read as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Paste {
    /// Nothing but white space: the prompt keeps waiting.
    Empty,
    /// A code to exchange.
    Code(Answer),
    /// A paste that cannot be used, and why. The prompt asks again.
    Refused(PasteRefusal),
}

/// Why a paste cannot be used. `Display` gives the sentence the proxy prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteRefusal {
    /// The sign-in link itself, pasted back. It carries `code=true`, which
    /// would otherwise be sent as the code.
    AuthorizeLink,
    /// An address with neither a code nor an error.
    NoCode,
    /// An address with no state.
    NoState,
    /// A state from another sign-in.
    StateMismatch,
    /// `code#state` with a half missing.
    Partial,
    /// An address that reports the provider refused the sign-in.
    Refused {
        /// The `error` parameter, cleaned and cut to 80 characters.
        error: Option<Text>,
        /// The `error_description` parameter, cleaned and cut to 200.
        description: Option<Text>,
    },
}

impl fmt::Display for PasteRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PasteRefusal::AuthorizeLink => f.write_str(
                "That is the sign-in link itself. Open it in a browser, sign in, and paste the code the page shows",
            ),
            PasteRefusal::NoCode => f.write_str(
                "That address carries no code. Paste the code the page shows after you sign in, or the whole address it was sent to",
            ),
            PasteRefusal::NoState => {
                f.write_str("That address has no state. Paste the whole address, not only the code")
            }
            PasteRefusal::StateMismatch => f.write_str(
                "OAuth state mismatch: that code is from a different sign-in attempt. Open this link again and paste the new code",
            ),
            PasteRefusal::Partial => f.write_str(
                "That is not the whole code. Paste all of what the page shows, the part after the # included",
            ),
            PasteRefusal::Refused { error, description } => {
                write!(f, "The sign-in was refused: {}", error.as_ref().map_or("", Text::as_str))?;
                match description {
                    Some(description) => write!(f, " ({description})"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// What the loopback listener does with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callback {
    /// The browser's return with a code: redirect it to
    /// [`CALLBACK_SUCCESS`] and exchange the code.
    Code(Answer),
    /// The provider refused the sign-in: answer 200 "Authentication failed"
    /// and end the sign-in.
    Refused {
        /// The `error` parameter, cleaned and cut to 80 characters.
        error: Option<Text>,
        /// The `error_description` parameter, cleaned and cut to 200.
        description: Option<Text>,
    },
    /// A return with no state or another sign-in's state: answer `400` and
    /// keep waiting. A stray request to the port must not end the sign-in.
    WrongState,
    /// Any other request: answer 404 and keep waiting.
    NotFound,
}

impl Callback {
    /// The page the listener answers with.
    #[must_use]
    pub fn page(&self) -> CallbackPage {
        match self {
            Callback::Code(_) => CALLBACK_SIGNED_IN,
            Callback::Refused { .. } => CALLBACK_FAILED,
            Callback::WrongState => CALLBACK_WRONG_STATE,
            Callback::NotFound => CALLBACK_NOT_FOUND,
        }
    }
}

/// One sign-in: its PKCE verifier and challenge, its state, and whether it
/// requests a 1-year inference-only long-lived token.
#[derive(Clone)]
pub struct SignIn {
    verifier: String,
    challenge: String,
    state: String,
    long_lived: bool,
}

/// The verifier and the state are both left out: the state is what a forged
/// return to the loopback listener would need.
impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn")
            .field("verifier", &"[redacted]")
            .field("state", &"[redacted]")
            .field("long_lived", &self.long_lived)
            .finish()
    }
}

impl SignIn {
    /// A sign-in from 32 random bytes for its verifier and 32 for its state,
    /// which the caller draws: this crate reads no source of randomness. The
    /// verifier is the bytes in base64url, its challenge the base64url of the
    /// verifier's SHA-256, and the state the other bytes in base64url.
    #[must_use]
    pub fn new(verifier: [u8; 32], state: [u8; 32]) -> SignIn {
        let verifier = base64url(&verifier);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        SignIn {
            verifier,
            challenge,
            state: base64url(&state),
            long_lived: false,
        }
    }

    /// Creates a long-lived (1-year, `user:inference` scope) sign-in.
    #[must_use]
    pub fn new_long_lived(verifier: [u8; 32], state: [u8; 32]) -> SignIn {
        let mut sign_in = SignIn::new(verifier, state);
        sign_in.long_lived = true;
        sign_in
    }

    /// Whether this sign-in requests a 1-year inference-only long-lived token.
    #[must_use]
    pub fn is_long_lived(&self) -> bool {
        self.long_lived
    }

    /// The sign-in's state, which the URL carries and an answer must match.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Builds the authorize URL for `redirect` with its query parameters in
    /// canonical order. Display the [`Redirect::Manual`] URL for copy-paste,
    /// and open [`Redirect::Loopback`] in a local browser.
    #[must_use]
    pub fn authorize_url(&self, redirect: Redirect) -> String {
        let scopes = if self.long_lived {
            LONG_LIVED_SCOPES
        } else {
            SCOPES
        };
        let parameters = [
            ("code", "true".to_owned()),
            ("client_id", CLIENT_ID.to_owned()),
            ("response_type", "code".to_owned()),
            ("redirect_uri", redirect.uri()),
            ("scope", scopes.to_owned()),
            ("code_challenge", self.challenge.clone()),
            ("code_challenge_method", "S256".to_owned()),
            ("state", self.state.clone()),
        ];
        let query: Vec<String> = parameters
            .iter()
            .map(|(name, value)| format!("{name}={}", query_encode(value)))
            .collect();
        format!("{AUTHORIZE_URL}?{}", query.join("&"))
    }

    /// What a pasted `text` is: an address with `code` and `state`, a
    /// `code#state`, or a bare code, which takes this sign-in's state, since
    /// PKCE already binds the exchange to this sign-in's verifier. A form that
    /// carries a state must carry this one. An address's `error` is reported
    /// only once its state checks out. With `loopback`, the listener's port, a
    /// pasted `http://localhost:<port>/callback` address is exchanged under the
    /// loopback redirect, and everything else under the code page's.
    #[must_use]
    pub fn read_paste(&self, text: &str, loopback: Option<u16>) -> Paste {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Paste::Empty;
        }
        let address = pasted_address(trimmed);
        let url = address.as_deref().and_then(Url::parse);
        if url.as_ref().is_some_and(is_authorize_url) {
            return Paste::Refused(PasteRefusal::AuthorizeLink);
        }
        let code = match &url {
            Some(url) => self.code_in_address(url),
            None => self.code_in_text(trimmed),
        };
        let redirect = match (loopback, &url) {
            (Some(port), Some(url)) if is_loopback(url, port) => Redirect::Loopback(port),
            (Some(_) | None, _) => Redirect::Manual,
        };
        match code {
            Ok(code) => Paste::Code(Answer {
                code: AuthCode(code.into()),
                redirect,
            }),
            Err(refusal) => Paste::Refused(refusal),
        }
    }

    fn code_in_address(&self, url: &Url<'_>) -> Result<String, PasteRefusal> {
        let get = |name: &str| query_get(url.query, name).filter(|value| !value.is_empty());
        let (code, error, state) = (get("code"), get("error"), get("state"));
        if code.is_none() && error.is_none() {
            return Err(PasteRefusal::NoCode);
        }
        let state = state.ok_or(PasteRefusal::NoState)?;
        if state != self.state {
            return Err(PasteRefusal::StateMismatch);
        }
        if let Some(error) = error {
            return Err(PasteRefusal::Refused {
                error: safe_line(&error, 80),
                description: get("error_description")
                    .and_then(|description| safe_line(&description, 200)),
            });
        }
        code.ok_or(PasteRefusal::NoCode)
    }

    fn code_in_text(&self, trimmed: &str) -> Result<String, PasteRefusal> {
        let Some((code, state)) = trimmed.split_once('#') else {
            return Ok(trimmed.to_owned());
        };
        let (code, state) = (code.trim(), state.trim());
        if code.is_empty() || state.is_empty() {
            return Err(PasteRefusal::Partial);
        }
        if state != self.state {
            return Err(PasteRefusal::StateMismatch);
        }
        Ok(code.to_owned())
    }

    /// What the loopback listener on `port` does with a request for `target`,
    /// its path and query. The state is checked before anything else.
    #[must_use]
    pub fn read_callback(&self, target: &str, port: u16) -> Callback {
        let target = target.split('#').next().unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != CALLBACK_PATH {
            return Callback::NotFound;
        }
        let get = |name: &str| query_get(query, name).filter(|value| !value.is_empty());
        if get("state").as_deref() != Some(self.state.as_str()) {
            return Callback::WrongState;
        }
        if let Some(error) = get("error") {
            return Callback::Refused {
                error: safe_line(&error, 80),
                description: get("error_description")
                    .and_then(|description| safe_line(&description, 200)),
            };
        }
        match get("code") {
            Some(code) => Callback::Code(Answer {
                code: AuthCode(code.into()),
                redirect: Redirect::Loopback(port),
            }),
            None => Callback::NotFound,
        }
    }

    /// Builds the request that exchanges `answer`'s code at `endpoint`
    /// (normally [`TOKEN_ENDPOINT`](crate::TOKEN_ENDPOINT)).
    ///
    /// Sends a JSON `POST` carrying the authorization code, state, grant type,
    /// Claude Code client ID, redirect URI, and PKCE verifier. Parse the
    /// response with [`read_token_reply`](crate::read_token_reply) and
    /// [`Grant::SignIn`](crate::Grant).
    #[must_use]
    pub fn exchange_request(&self, answer: &Answer, endpoint: &Uri) -> AuthRequest {
        let expires_field = if self.long_lived {
            format!(r#","expires_in":{LONG_LIVED_EXPIRES_IN}"#)
        } else {
            String::new()
        };
        let body = format!(
            r#"{{"code":{},"state":{},"grant_type":"authorization_code","client_id":{},"redirect_uri":{},"code_verifier":{}{}}}"#,
            json_string(&answer.code.0),
            json_string(&self.state),
            json_string(CLIENT_ID),
            json_string(&answer.redirect.uri()),
            json_string(&self.verifier),
            expires_field,
        );
        post_json(endpoint, body)
    }
}

/// Checks that a long-lived code exchange actually granted close to the
/// requested 1-year lifetime.
///
/// Refuses a reply whose `expires_at` is earlier than `requested_at` plus
/// `LONG_LIVED_EXPIRES_IN - LONG_LIVED_SLACK_SECS` (364 days), so a silent
/// short-lived token is never saved under `--long-lived`.
///
/// # Errors
///
/// Returns a human-readable explanation when the granted lifetime is too short.
pub fn check_long_lived_lifetime(
    expires_at: tug_domain::Time,
    requested_at: tug_domain::Time,
) -> Result<(), String> {
    let min_ms = i64::try_from(LONG_LIVED_EXPIRES_IN.saturating_sub(LONG_LIVED_SLACK_SECS))
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    let floor = requested_at.as_millis().saturating_add(min_ms);
    if expires_at.as_millis() < floor {
        let hours = ((expires_at.as_millis() - requested_at.as_millis()).max(0)) / 3_600_000;
        return Err(format!(
            "long-lived sign-in returned a short-lived token (~{hours}h instead of 365d); \
             refusing to save without a refresh token"
        ));
    }
    Ok(())
}

/// Loopback hosts recognized in scheme-less pastes and loopback redirect checks.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// Strips an ASCII prefix from `text`, ignoring ASCII case, without slicing
/// across UTF-8 character boundaries.
fn strip_ascii_prefix<'t>(text: &'t str, prefix: &str) -> Option<&'t str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| text.get(prefix.len()..))
        .flatten()
}

/// A paste as an address, when it is one: anything with a scheme, and a
/// loopback address (`localhost`, `127.0.0.1` or `[::1]`, with or without a
/// port) without one, which some browsers show with no `http://`.
fn pasted_address(trimmed: &str) -> Option<Cow<'_, str>> {
    let schemed = trimmed.split_once("://").is_some_and(|(scheme, _)| {
        let mut letters = scheme.bytes();
        letters.next().is_some_and(|b| b.is_ascii_alphabetic())
            && letters.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    });
    if schemed {
        return Some(Cow::Borrowed(trimmed));
    }
    let tail = LOOPBACK_HOSTS
        .iter()
        .find_map(|host| strip_ascii_prefix(trimmed, host))?;
    let loopback = if let Some(rest) = tail.strip_prefix(':') {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && rest.as_bytes().get(digits) == Some(&b'/')
    } else {
        tail.starts_with('/')
    };
    loopback.then(|| Cow::Owned(format!("http://{trimmed}")))
}

/// The authorize URL itself, pasted back by mistake.
fn is_authorize_url(url: &Url<'_>) -> bool {
    let address = format!("{}://{}{}", url.scheme, url.host, url.path);
    address == AUTHORIZE_URL && matches!(url.port, None | Some(443))
}

/// An `http` address on this machine at the listener's port, including IPv6
/// `[::1]`.
fn is_loopback(url: &Url<'_>, port: u16) -> bool {
    url.scheme == "http"
        && LOOPBACK_HOSTS.contains(&url.host.as_str())
        && url.port.unwrap_or(80) == port
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// RFC 7636 appendix B: the verifier's 32 octets.
    const RFC_VERIFIER: [u8; 32] = [
        116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37,
        77, 105, 214, 191, 240, 91, 88, 5, 88, 83, 132, 141, 121,
    ];

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../../fixtures/anthropic/sign-in.json")).unwrap()
    }

    fn sign_in() -> SignIn {
        SignIn::new(RFC_VERIFIER, [7; 32])
    }

    #[test]
    fn the_authorize_url_carries_this_sign_ins_state() {
        // fixtures/anthropic/sign-in.json, "authorize_url": the same URL with
        // the fixture's made-up state in place of this sign-in's.
        let fixture = fixture();
        let sign_in = sign_in();
        assert_eq!(
            sign_in.verifier,
            fixture["authorize_url"]["code_verifier"].as_str().unwrap()
        );
        let want = fixture["authorize_url"]["url"]
            .as_str()
            .unwrap()
            .replace("fake-state-made-up-for-the-fixture", sign_in.state());
        assert_eq!(sign_in.authorize_url(Redirect::Manual), want);
        let loopback = sign_in.authorize_url(Redirect::Loopback(54321));
        assert!(loopback.contains("redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback"));
    }

    #[test]
    fn the_exchange_is_the_one_the_fixture_records() {
        let fixture = fixture();
        let sign_in = sign_in();
        let Paste::Code(answer) =
            sign_in.read_paste(&format!("fake-code-1#{}", sign_in.state()), None)
        else {
            panic!("the paste was not read as a code");
        };
        let endpoint = Uri::from_static(crate::TOKEN_ENDPOINT);
        let request = sign_in.exchange_request(&answer, &endpoint);
        let shown = format!("{request:?}");
        assert!(
            !shown.contains("fake-code-1") && !shown.contains(&sign_in.verifier),
            "{shown}"
        );
        let request = request.into_http();
        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(request.headers()["content-type"], "application/json");
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        let mut want = fixture["exchange"]["body"].clone();
        want["state"] = Value::String(sign_in.state().to_owned());
        assert_eq!(body, want);
        // The JSON fields appear in canonical order.
        let text = String::from_utf8(request.body().to_vec()).unwrap();
        let order: Vec<usize> = [
            "\"code\"",
            "\"state\"",
            "\"grant_type\"",
            "\"client_id\"",
            "\"redirect_uri\"",
            "\"code_verifier\"",
        ]
        .iter()
        .map(|key| text.find(key).unwrap())
        .collect();
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn paste(text: &str) -> Paste {
        SignIn {
            verifier: String::new(),
            challenge: String::new(),
            state: "st1".to_owned(),
            long_lived: false,
        }
        .read_paste(text, None)
    }

    fn code(text: &str) -> Option<String> {
        match paste(text) {
            Paste::Code(answer) => Some(answer.code.0.into_string()),
            Paste::Empty | Paste::Refused(_) => None,
        }
    }

    fn refusal(text: &str) -> Option<PasteRefusal> {
        match paste(text) {
            Paste::Refused(refusal) => Some(refusal),
            Paste::Empty | Paste::Code(_) => None,
        }
    }

    #[test]
    fn a_paste_is_parsed_correctly() {
        for text in [
            "https://console.anthropic.com/oauth/code/callback?code=abc&state=st1",
            " abc#st1 ",
            "abc",
            "localhost:54321/callback?code=abc&state=st1",
        ] {
            assert_eq!(code(text).as_deref(), Some("abc"), "{text}");
        }
        for (text, want) in [
            (
                "https://example.test/cb?code=abc&state=other",
                PasteRefusal::StateMismatch,
            ),
            ("abc#other", PasteRefusal::StateMismatch),
            ("https://example.test/cb?foo=1", PasteRefusal::NoCode),
            ("https://example.test/cb?code=abc", PasteRefusal::NoState),
            ("abc#", PasteRefusal::Partial),
            ("#st1", PasteRefusal::Partial),
            (
                "https://claude.ai/oauth/authorize?code=true&state=st1",
                PasteRefusal::AuthorizeLink,
            ),
        ] {
            assert_eq!(refusal(text), Some(want), "{text}");
        }
        assert_eq!(paste("   "), Paste::Empty);
    }

    #[test]
    fn an_error_in_an_address_is_reported_after_the_state_as_plain_text() {
        let description = "%1B%5D52%3Bc%3BYXR0YWNr%07";
        assert_eq!(
            refusal(&format!(
                "https://example.test/cb?error=denied&error_description={description}&state=other"
            )),
            Some(PasteRefusal::StateMismatch)
        );
        let refused = refusal(&format!(
            "https://example.test/cb?error=denied&error_description={description}&state=st1"
        ))
        .unwrap();
        let shown = refused.to_string();
        assert!(
            shown.starts_with("The sign-in was refused: denied"),
            "{shown}"
        );
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }

    #[test]
    fn a_pasted_loopback_address_is_exchanged_under_the_loopback() {
        let sign_in = sign_in();
        let state = sign_in.state().to_owned();
        let at = |text: &str, port: u16| match sign_in.read_paste(text, Some(port)) {
            Paste::Code(answer) => {
                let redirect = answer.redirect();
                (answer.code.0.into_string(), redirect)
            }
            Paste::Empty | Paste::Refused(_) => panic!("not a code: {text}"),
        };
        let cases = [
            (
                format!("http://localhost:54321/callback?code=c&state={state}"),
                54321,
                Redirect::Loopback(54321),
            ),
            (
                format!("localhost:54321/callback?code=c&state={state}"),
                54321,
                Redirect::Loopback(54321),
            ),
            (
                format!("http://[::1]:54321/callback?code=c&state={state}"),
                54321,
                Redirect::Loopback(54321),
            ),
            (
                format!("[::1]:54321/callback?code=c&state={state}"),
                54321,
                Redirect::Loopback(54321),
            ),
            (
                format!("http://[::1]/callback?code=c&state={state}"),
                54321,
                Redirect::Manual,
            ),
            (
                format!("http://[::1]/callback?code=c&state={state}"),
                80,
                Redirect::Loopback(80),
            ),
            (
                format!("[::1]/callback?code=c&state={state}"),
                80,
                Redirect::Loopback(80),
            ),
            (
                format!("http://localhost:1/callback?code=c&state={state}"),
                54321,
                Redirect::Manual,
            ),
            (
                format!("http://[::1]:1/callback?code=c&state={state}"),
                54321,
                Redirect::Manual,
            ),
            (format!("c#{state}"), 54321, Redirect::Manual),
        ];
        for (text, port, want) in cases {
            assert_eq!(at(&text, port), ("c".to_owned(), want), "{text}");
        }
        // Wrong state on scheme-less IPv6 proves it is read as an address, not a bare code.
        assert_eq!(
            sign_in.read_paste("[::1]:54321/callback?code=c&state=other", Some(54321)),
            Paste::Refused(PasteRefusal::StateMismatch)
        );
        // Multibyte UTF-8 text is safe (no fixed byte-index slicing).
        assert_eq!(code("éééééééééé").as_deref(), Some("éééééééééé"));
    }

    #[test]
    fn the_listener_checks_the_state_first() {
        // A callback without the expected state is refused and does not settle;
        // an upstream error is reported with the right state.
        let sign_in = sign_in();
        let state = sign_in.state().to_owned();
        assert_eq!(
            sign_in.read_callback("/callback?error=x", 9),
            Callback::WrongState
        );
        assert_eq!(
            sign_in.read_callback("/callback?code=c&state=other", 9),
            Callback::WrongState
        );
        assert!(matches!(
            sign_in.read_callback(&format!("/callback?error=access_denied&state={state}"), 9),
            Callback::Refused {
                error: Some(_),
                description: None
            }
        ));
        let Callback::Code(answer) =
            sign_in.read_callback(&format!("/callback?code=c&state={state}"), 9)
        else {
            panic!("no code");
        };
        assert_eq!(answer.redirect(), Redirect::Loopback(9));
        assert_eq!(
            sign_in.read_callback(&format!("/callback?state={state}"), 9),
            Callback::NotFound
        );
        assert_eq!(sign_in.read_callback("/favicon.ico", 9), Callback::NotFound);
    }

    /// Verifies each callback page rendered by the loopback listener.
    ///
    /// A code with the expected state redirects (`302`) to the provider's
    /// success page. An error with the expected state returns a `200` failure
    /// page. A missing or mismatched state returns a `400` page without
    /// settling the sign-in. Unknown paths return `404`, and unreadable
    /// request lines return `400`.
    #[test]
    fn the_listeners_four_answers_render_expected_html() {
        let sign_in = sign_in();
        let state = sign_in.state().to_owned();
        let html = vec![("content-type", "text/html")];
        let wrong_state = "<html><body><h2>Invalid request</h2><p>State mismatch. You can close \
                           this tab.</p></body></html>";
        let answers = [
            (
                format!("/callback?code=abc&state={state}"),
                302,
                vec![(
                    "location",
                    "https://platform.claude.com/oauth/code/success?app=claude-code",
                )],
                "",
            ),
            (
                format!("/callback?error=access_denied&error_description=nope&state={state}"),
                200,
                html.clone(),
                "<html><body><h2>Authentication failed</h2><p>You can close this tab.</p>\
                 </body></html>",
            ),
            (
                "/callback?error=access_denied".to_owned(),
                400,
                html.clone(),
                wrong_state,
            ),
            (
                "/callback?error=access_denied&state=other".to_owned(),
                400,
                html.clone(),
                wrong_state,
            ),
            (
                "/callback?code=abc&state=other".to_owned(),
                400,
                html.clone(),
                wrong_state,
            ),
            ("/callback?code=abc".to_owned(), 400, html, wrong_state),
            ("/favicon.ico".to_owned(), 404, vec![], "Not found"),
        ];
        for (target, status, headers, body) in answers {
            let page = sign_in.read_callback(&target, 9).page();
            assert_eq!(page.status().as_u16(), status, "{target}");
            assert_eq!(page.headers(), headers.as_slice(), "{target}");
            assert_eq!(page.body(), body, "{target}");
        }
        let unreadable = CALLBACK_BAD_REQUEST;
        assert_eq!(unreadable.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            (unreadable.headers(), unreadable.body()),
            (&[][..], "Bad request")
        );
    }

    #[test]
    fn a_sign_in_never_prints_its_verifier_or_a_code() {
        let sign_in = sign_in();
        let printed = format!("{sign_in:?}");
        assert!(!printed.contains(&sign_in.verifier) && !printed.contains(sign_in.state()));
        assert_eq!(
            format!("{:?}", AuthCode("secret".into())),
            "AuthCode([redacted])"
        );
    }

    #[test]
    fn long_lived_sign_in_uses_inference_scope_expires_in_and_lifetime_check() {
        let sign_in = SignIn::new_long_lived([1; 32], [2; 32]);
        assert!(sign_in.is_long_lived());
        let url = sign_in.authorize_url(Redirect::Manual);
        assert!(url.contains("scope=user%3Ainference&"), "{url}");
        assert!(!url.contains("user%3Aprofile"), "{url}");

        let Paste::Code(answer) = sign_in.read_paste("code-xyz", None) else {
            panic!("expected code");
        };
        let req = sign_in
            .exchange_request(&answer, &Uri::from_static("http://127.0.0.1/token"))
            .into_http();
        let body: serde_json::Value = serde_json::from_slice(req.body()).unwrap();
        assert_eq!(body["expires_in"], serde_json::json!(LONG_LIVED_EXPIRES_IN));

        let requested = tug_domain::Time::from_millis(1_700_000_000_000);
        let full_year = tug_domain::Time::from_millis(
            requested.as_millis() + (LONG_LIVED_EXPIRES_IN as i64) * 1000,
        );
        let short_8h = tug_domain::Time::from_millis(requested.as_millis() + 8 * 3_600_000);
        assert!(check_long_lived_lifetime(full_year, requested).is_ok());
        assert!(check_long_lived_lifetime(short_8h, requested).is_err());
    }
}
