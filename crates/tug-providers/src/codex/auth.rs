//! Codex OAuth sign-in, token refresh against `auth.openai.com`, JWT
//! `id_token` claim decoding, and `~/.codex/auth.json` import.

use std::fmt;

use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tug_domain::{Plan, Text, Time};

use crate::encode::{Url, base64url, base64url_decode, query_encode, query_get};
use crate::error::Error;
use crate::identity::{AccountUuid, Identity};
use crate::profile::Profile;
use crate::sign_in::{CALLBACK_FAILED, CALLBACK_NOT_FOUND, CALLBACK_WRONG_STATE, CallbackPage};
use crate::text::safe_line;
use crate::token::{
    AccessToken, AuthRequest, Grant, RefreshToken, TokenRefusal, Tokens, json_string,
    oauth_error_summary, post_json_accept, retry_after_header, tokens_from_value,
};

/// Where the browser signs in for Codex.
pub const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
/// Where Codex OAuth tokens are granted and refreshed.
pub const CODEX_TOKEN_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
/// Codex CLI's registered OAuth client ID.
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Scopes requested by Codex login.
pub const CODEX_SCOPES: &str = "openid profile email offline_access";
/// Fixed loopback callback port required by OpenAI's registered redirect.
pub const CODEX_CALLBACK_PORT: u16 = 1455;
/// Callback path.
pub const CODEX_CALLBACK_PATH: &str = "/auth/callback";
/// Registered redirect URI.
pub const CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
/// Directory under `$HOME` where Codex CLI stores its credentials.
pub const CODEX_CONFIG_DIR: &str = ".codex";
/// File inside [`CODEX_CONFIG_DIR`] holding the Codex CLI login.
pub const CODEX_STORED_LOGIN_FILE: &str = "auth.json";

/// JWT namespace claim carrying ChatGPT account/user/plan metadata.
const AUTH_CLAIMS_KEY: &str = "https://api.openai.com/auth";

const HTML: &[(&str, &str)] = &[("content-type", "text/html")];

/// HTML page returned on a successful Codex loopback callback.
pub const CODEX_CALLBACK_SIGNED_IN: CallbackPage = CallbackPage::new(
    StatusCode::OK,
    HTML,
    "<html><body><h2>Signed in</h2><p>You can close this tab and return to the terminal.</p></body></html>",
);

/// An authorization code from a Codex sign-in. Redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CodexAnswer(Box<str>);

impl fmt::Debug for CodexAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CodexAnswer([redacted])")
    }
}

/// What a pasted Codex redirect URL was read as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexPaste {
    /// Blank or whitespace-only input: keep waiting.
    Empty,
    /// Valid authorization code verified against this sign-in's state.
    Code(CodexAnswer),
    /// Invalid or refused paste, with the sentence to show the user.
    Refused(CodexPasteRefusal),
}

/// Why a pasted Codex redirect URL was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexPasteRefusal {
    /// The sign-in link itself was pasted back.
    AuthorizeLink,
    /// The address carried neither `code` nor `error`.
    NoCode,
    /// The address carried no `state`.
    NoState,
    /// The `state` did not match this sign-in.
    StateMismatch,
    /// OpenAI refused the sign-in (reported only after `state` verified).
    Refused {
        /// Sanitized `error` parameter (max 80 chars).
        error: Option<Text>,
        /// Sanitized `error_description` parameter (max 200 chars).
        description: Option<Text>,
    },
}

impl fmt::Display for CodexPasteRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodexPasteRefusal::AuthorizeLink => f.write_str(
                "That is the sign-in link itself. Open it in a browser, sign in, and paste the address the browser ends up on",
            ),
            CodexPasteRefusal::NoCode => write!(
                f,
                "That is not the sign-in address. Paste the whole address the browser was sent to; it starts {CODEX_REDIRECT_URI}?code="
            ),
            CodexPasteRefusal::NoState => f.write_str(
                "That address has no state. Paste the whole address from the browser, not only the code",
            ),
            CodexPasteRefusal::StateMismatch => f.write_str(
                "That address is from a different sign-in attempt (the state does not match). Open this link again and paste the new address",
            ),
            CodexPasteRefusal::Refused { error, description } => {
                write!(
                    f,
                    "OpenAI refused the sign-in: {}",
                    error.as_ref().map_or("", Text::as_str)
                )?;
                match description {
                    Some(desc) => write!(f, " ({desc})"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// What the Codex loopback callback listener does with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexCallback {
    /// Valid code under this sign-in's state.
    Code(CodexAnswer),
    /// Provider refused the sign-in, or returned no code despite valid state.
    Refused {
        /// Sanitized `error` parameter or missing-code reason.
        error: Option<Text>,
        /// Sanitized `error_description` parameter.
        description: Option<Text>,
    },
    /// Missing or mismatched `state`: return 400 and keep waiting.
    WrongState,
    /// Any other path: return 404 and keep waiting.
    NotFound,
}

impl CodexCallback {
    /// The HTTP page the loopback listener answers with.
    #[must_use]
    pub fn page(&self) -> CallbackPage {
        match self {
            CodexCallback::Code(_) => CODEX_CALLBACK_SIGNED_IN,
            CodexCallback::Refused { .. } => CALLBACK_FAILED,
            CodexCallback::WrongState => CALLBACK_WRONG_STATE,
            CodexCallback::NotFound => CALLBACK_NOT_FOUND,
        }
    }
}

/// One Codex PKCE sign-in attempt. Verifier and state are redacted in `Debug`.
#[derive(Clone)]
pub struct CodexSignIn {
    verifier: String,
    challenge: String,
    state: String,
}

impl fmt::Debug for CodexSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexSignIn")
            .field("verifier", &"[redacted]")
            .field("state", &"[redacted]")
            .finish()
    }
}

impl CodexSignIn {
    /// Creates a Codex PKCE sign-in from 32 random bytes for the verifier and
    /// 32 random bytes for the state.
    #[must_use]
    pub fn new(verifier: [u8; 32], state: [u8; 32]) -> CodexSignIn {
        let verifier = base64url(&verifier);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        CodexSignIn {
            verifier,
            challenge,
            state: base64url(&state),
        }
    }

    /// The sign-in's CSRF state token.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Builds the OpenAI OAuth authorize URL with query parameters in
    /// canonical order.
    #[must_use]
    pub fn authorize_url(&self) -> String {
        self.authorize_url_with_redirect(CODEX_REDIRECT_URI)
    }

    /// Builds the authorize URL for a custom redirect URI (primarily tests).
    #[must_use]
    pub fn authorize_url_with_redirect(&self, redirect_uri: &str) -> String {
        let parameters = [
            ("response_type", "code"),
            ("client_id", CODEX_CLIENT_ID),
            ("redirect_uri", redirect_uri),
            ("scope", CODEX_SCOPES),
            ("code_challenge", &self.challenge),
            ("code_challenge_method", "S256"),
            ("state", &self.state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "codex_cli_rs"),
        ];
        let query: Vec<String> = parameters
            .iter()
            .map(|(name, value)| format!("{name}={}", query_encode(value)))
            .collect();
        format!("{CODEX_AUTHORIZE_URL}?{}", query.join("&"))
    }

    /// Parses a loopback callback request target. Checks state before reading
    /// `error` or `code`.
    #[must_use]
    pub fn read_callback(&self, target: &str) -> CodexCallback {
        let target = target.split('#').next().unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != CODEX_CALLBACK_PATH {
            return CodexCallback::NotFound;
        }
        let get = |name: &str| query_get(query, name).filter(|v| !v.is_empty());
        if get("state").as_deref() != Some(self.state.as_str()) {
            return CodexCallback::WrongState;
        }
        if let Some(error) = get("error") {
            return CodexCallback::Refused {
                error: safe_line(&error, 80),
                description: get("error_description").and_then(|d| safe_line(&d, 200)),
            };
        }
        match get("code") {
            Some(code) => CodexCallback::Code(CodexAnswer(code.into())),
            None => CodexCallback::Refused {
                error: Text::new("OAuth callback carried no code"),
                description: None,
            },
        }
    }

    /// Parses a pasted redirect URL. Accepts scheme-less `localhost:1455/...`.
    #[must_use]
    pub fn read_paste(&self, text: &str) -> CodexPaste {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return CodexPaste::Empty;
        }
        let with_scheme = if has_scheme(trimmed) {
            trimmed.to_owned()
        } else {
            format!("http://{trimmed}")
        };
        let Some(url) = Url::parse(&with_scheme) else {
            return CodexPaste::Refused(CodexPasteRefusal::NoCode);
        };
        if is_codex_authorize_url(&url) {
            return CodexPaste::Refused(CodexPasteRefusal::AuthorizeLink);
        }
        let get = |name: &str| query_get(url.query, name).filter(|v| !v.is_empty());
        let (code, error, state) = (get("code"), get("error"), get("state"));
        if code.is_none() && error.is_none() {
            return CodexPaste::Refused(CodexPasteRefusal::NoCode);
        }
        let Some(state) = state else {
            return CodexPaste::Refused(CodexPasteRefusal::NoState);
        };
        if state != self.state {
            return CodexPaste::Refused(CodexPasteRefusal::StateMismatch);
        }
        if let Some(error) = error {
            return CodexPaste::Refused(CodexPasteRefusal::Refused {
                error: safe_line(&error, 80),
                description: get("error_description").and_then(|d| safe_line(&d, 200)),
            });
        }
        match code {
            Some(code) => CodexPaste::Code(CodexAnswer(code.into())),
            None => CodexPaste::Refused(CodexPasteRefusal::NoCode),
        }
    }

    /// Builds the PKCE code-exchange request.
    #[must_use]
    pub fn exchange_request(&self, answer: &CodexAnswer, endpoint: &Uri) -> AuthRequest {
        self.exchange_request_with_redirect(answer, CODEX_REDIRECT_URI, endpoint)
    }

    /// Builds the code-exchange request with an explicit redirect URI.
    #[must_use]
    pub fn exchange_request_with_redirect(
        &self,
        answer: &CodexAnswer,
        redirect_uri: &str,
        endpoint: &Uri,
    ) -> AuthRequest {
        let body = format!(
            r#"{{"grant_type":"authorization_code","code":{},"client_id":{},"redirect_uri":{},"code_verifier":{}}}"#,
            json_string(&answer.0),
            json_string(CODEX_CLIENT_ID),
            json_string(redirect_uri),
            json_string(&self.verifier),
        );
        post_json_accept(endpoint, body)
    }
}

fn has_scheme(text: &str) -> bool {
    text.split_once("://").is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    })
}

fn is_codex_authorize_url(url: &Url<'_>) -> bool {
    let address = format!("{}://{}{}", url.scheme, url.host, url.path);
    address == CODEX_AUTHORIZE_URL && matches!(url.port, None | Some(443))
}

/// Builds a Codex OAuth token refresh request.
#[must_use]
pub fn codex_refresh_request(token: &RefreshToken, endpoint: &Uri) -> AuthRequest {
    let body = format!(
        r#"{{"grant_type":"refresh_token","refresh_token":{},"client_id":{}}}"#,
        json_string(token.expose()),
        json_string(CODEX_CLIENT_ID),
    );
    post_json_accept(endpoint, body)
}

/// What OpenAI's token endpoint answered to a Codex sign-in or refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexTokenReply {
    /// Granted tokens plus decoded `id_token` profile claims (when present).
    Granted {
        /// Access and refresh tokens and their expiry.
        tokens: Tokens,
        /// ChatGPT account/user identity, plan type, and redacted email hint.
        profile: Box<Profile>,
    },
    /// Refused or failed grant.
    Refused(TokenRefusal),
}

/// Parses OpenAI's token endpoint reply.
///
/// Key differences from Anthropic:
/// - Does NOT assume a 30-day refresh-token expiry on sign-in.
/// - Any `400`, `401`, or `403` is a fatal [`TokenRefusal::GrantRefused`].
#[must_use]
pub fn read_codex_token_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    grant: Grant<'_>,
    now: Time,
) -> CodexTokenReply {
    let data = serde_json::from_slice::<Value>(body).ok();
    if status.is_success() {
        let Some(data) = data.as_ref() else {
            return CodexTokenReply::Refused(TokenRefusal::NoAccessToken);
        };
        let Some(tokens) = tokens_from_value(data, grant, now, false) else {
            return CodexTokenReply::Refused(TokenRefusal::NoAccessToken);
        };
        let profile = Box::new(profile_from_id_token(
            data.get("id_token").and_then(Value::as_str),
            None,
        ));
        return CodexTokenReply::Granted { tokens, profile };
    }
    let summary = data.as_ref().and_then(oauth_error_summary);
    if matches!(status.as_u16(), 400 | 401 | 403) {
        return CodexTokenReply::Refused(TokenRefusal::GrantRefused { summary });
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return CodexTokenReply::Refused(TokenRefusal::RateLimited {
            retry_after: retry_after_header(headers, now),
        });
    }
    CodexTokenReply::Refused(TokenRefusal::Failed { status, summary })
}

/// A Codex login imported from `~/.codex/auth.json`. Tokens and email are
/// redacted in `Debug`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexStoredLogin {
    access: AccessToken,
    refresh: Option<RefreshToken>,
    profile: Profile,
}

impl CodexStoredLogin {
    /// The access token.
    #[must_use]
    pub fn access(&self) -> &AccessToken {
        &self.access
    }

    /// The refresh token, if present in the stored login.
    #[must_use]
    pub fn refresh(&self) -> Option<&RefreshToken> {
        self.refresh.as_ref()
    }

    /// The decoded profile (ChatGPT account ID, user ID, plan type, redacted email).
    #[must_use]
    pub fn profile(&self) -> &Profile {
        &self.profile
    }
}

/// Builds a synthetic ChatGPT-mode `auth.json` for an isolated Codex keep-warm
/// subprocess. The dummy token carries a far-future `exp` so Codex CLI sends
/// its request in ChatGPT subscription mode without refreshing, and Tug's proxy
/// swaps in the pooled account's real OAuth token and `chatgpt-account-id`.
#[must_use]
pub fn codex_warmup_auth_json(now_secs: i64) -> String {
    let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let exp = now_secs.saturating_add(86_400 * 365);
    let payload = serde_json::json!({
        "sub": "tug-warm",
        "exp": exp,
        AUTH_CLAIMS_KEY: {
            "chatgpt_account_id": "tug-warm",
            "chatgpt_user_id": "tug-warm",
            "chatgpt_plan_type": "plus"
        }
    });
    let body = base64url(payload.to_string().as_bytes());
    let jwt = format!("{header}.{body}.tug-warm");
    let last_refresh =
        crate::cliproxy::format_iso_utc(Time::from_millis(now_secs.saturating_mul(1000)));
    serde_json::json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": Value::Null,
        "tokens": {
            "id_token": jwt,
            "access_token": jwt,
            "refresh_token": "tug-warm-refresh",
            "account_id": "tug-warm"
        },
        "last_refresh": last_refresh
    })
    .to_string()
}

/// Reads Codex CLI's `~/.codex/auth.json` document.
///
/// Prefers `chatgpt_account_id` from the `id_token` JWT over `tokens.account_id`.
/// Returns `Ok(None)` if the JSON holds no usable `tokens.access_token`.
///
/// # Errors
///
/// [`Error::NotJson`] when `bytes` is not valid JSON.
pub fn read_codex_stored_login(bytes: &[u8]) -> Result<Option<CodexStoredLogin>, Error> {
    let root: Value = serde_json::from_slice(bytes).map_err(|_| Error::NotJson)?;
    let Some(tokens) = root.get("tokens").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(access) = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .and_then(|raw| AccessToken::new(raw).ok())
    else {
        return Ok(None);
    };
    let refresh = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .and_then(|raw| RefreshToken::new(raw).ok());
    let fallback_account = tokens.get("account_id").and_then(Value::as_str);
    let id_token = tokens.get("id_token").and_then(Value::as_str);
    let profile = profile_from_id_token(id_token, fallback_account);
    Ok(Some(CodexStoredLogin {
        access,
        refresh,
        profile,
    }))
}

/// Decodes an unverified JWT payload into a [`Profile`]. Missing or malformed
/// JWTs yield an empty Codex profile.
fn profile_from_id_token(id_token: Option<&str>, fallback_account_id: Option<&str>) -> Profile {
    let claims = id_token.and_then(decode_jwt_claims);
    let auth = claims
        .as_ref()
        .and_then(|v| v.get(AUTH_CLAIMS_KEY))
        .and_then(Value::as_object);
    let claim_str = |key: &str| auth.and_then(|a| a.get(key)).and_then(Value::as_str);
    let account_id = claim_str("chatgpt_account_id")
        .or(fallback_account_id)
        .and_then(|raw| AccountUuid::try_from(raw).ok());
    let user_id = claim_str("chatgpt_user_id")
        .or_else(|| claim_str("user_id"))
        .and_then(|raw| AccountUuid::try_from(raw).ok());
    let plan_type = claim_str("chatgpt_plan_type").and_then(Text::new);
    let email = claims
        .as_ref()
        .and_then(|v| v.get("email"))
        .and_then(Value::as_str)
        .and_then(Text::new);
    Profile::from_parts(
        Identity::codex(account_id, user_id),
        email,
        Plan::codex(plan_type),
    )
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64url_decode(payload)?;
    serde_json::from_slice(&decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Time = Time::from_millis(1_700_000_000_000);

    fn fake_jwt(payload: &Value) -> String {
        let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = base64url(payload.to_string().as_bytes());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn authorize_url_has_expected_parameters_and_order() {
        let sign_in = CodexSignIn::new([3; 32], [9; 32]);
        let url = sign_in.authorize_url();
        assert!(url.starts_with(CODEX_AUTHORIZE_URL));
        let keys = [
            "response_type=code",
            "client_id=app_EMoamEEZ73f0CkXaXp7hrann",
            "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
            "scope=openid+profile+email+offline_access",
            "code_challenge=",
            "code_challenge_method=S256",
            "state=",
            "id_token_add_organizations=true",
            "codex_cli_simplified_flow=true",
            "originator=codex_cli_rs",
        ];
        let positions: Vec<usize> = keys.iter().map(|k| url.find(k).unwrap()).collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn callback_checks_state_before_error() {
        let sign_in = CodexSignIn::new([1; 32], [2; 32]);
        let state = sign_in.state().to_owned();
        assert_eq!(sign_in.read_callback("/other"), CodexCallback::NotFound);
        assert_eq!(
            sign_in.read_callback("/auth/callback?error=denied"),
            CodexCallback::WrongState
        );
        assert_eq!(
            sign_in.read_callback("/auth/callback?code=c&state=wrong"),
            CodexCallback::WrongState
        );
        let ok = sign_in.read_callback(&format!("/auth/callback?code=c1&state={state}"));
        assert!(matches!(ok, CodexCallback::Code(_)));
        assert_eq!(ok.page(), CODEX_CALLBACK_SIGNED_IN);
    }

    #[test]
    fn paste_checks_state_before_error() {
        let sign_in = CodexSignIn::new([1; 32], [2; 32]);
        let state = sign_in.state().to_owned();
        assert_eq!(sign_in.read_paste("   "), CodexPaste::Empty);
        assert_eq!(
            sign_in.read_paste(&sign_in.authorize_url()),
            CodexPaste::Refused(CodexPasteRefusal::AuthorizeLink)
        );
        assert_eq!(
            sign_in.read_paste("localhost:1455/auth/callback?code=abc"),
            CodexPaste::Refused(CodexPasteRefusal::NoState)
        );
        assert_eq!(
            sign_in.read_paste("localhost:1455/auth/callback?error=x&state=wrong"),
            CodexPaste::Refused(CodexPasteRefusal::StateMismatch)
        );
        assert!(matches!(
            sign_in.read_paste(&format!(
                "localhost:1455/auth/callback?code=abc&state={state}"
            )),
            CodexPaste::Code(_)
        ));
    }

    #[test]
    fn token_reply_decodes_jwt_claims_and_treats_any_400_401_403_as_fatal() {
        let jwt = fake_jwt(&serde_json::json!({
            "email": "user@example.test",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-123",
                "chatgpt_user_id": "user-456",
                "chatgpt_plan_type": "pro"
            }
        }));
        let body = serde_json::json!({
            "access_token": "tok-access",
            "refresh_token": "tok-refresh",
            "expires_in": 3600,
            "id_token": jwt,
        })
        .to_string();
        let CodexTokenReply::Granted { tokens, profile } = read_codex_token_reply(
            StatusCode::OK,
            &HeaderMap::new(),
            body.as_bytes(),
            Grant::SignIn,
            NOW,
        ) else {
            panic!("expected Granted");
        };
        assert_eq!(tokens.access().expose(), "tok-access");
        assert_eq!(
            tokens.refresh().map(RefreshToken::expose),
            Some("tok-refresh")
        );
        // Codex sign-in does NOT invent a 30-day refresh token expiry.
        assert_eq!(tokens.refresh_expires_at(), None);
        assert_eq!(
            profile
                .identity()
                .codex_account_id()
                .map(AccountUuid::as_str),
            Some("acct-123")
        );
        assert_eq!(
            profile.identity().codex_user_id().map(AccountUuid::as_str),
            Some("user-456")
        );
        assert_eq!(
            profile.plan().codex_plan_type().map(Text::as_str),
            Some("pro")
        );

        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ] {
            let reply = read_codex_token_reply(
                status,
                &HeaderMap::new(),
                b"<html>blocked</html>",
                Grant::SignIn,
                NOW,
            );
            assert!(
                matches!(
                    reply,
                    CodexTokenReply::Refused(TokenRefusal::GrantRefused { .. })
                ),
                "{status}"
            );
        }
    }

    #[test]
    fn stored_login_prefers_id_token_account_id_over_tokens_account_id() {
        let jwt = fake_jwt(&serde_json::json!({
            "email": "dev@example.test",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "jwt-acct",
                "user_id": "legacy-user",
                "chatgpt_plan_type": "plus"
            }
        }));
        let doc = serde_json::json!({
            "tokens": {
                "access_token": "at-1",
                "refresh_token": "rt-1",
                "account_id": "stored-acct",
                "id_token": jwt
            }
        })
        .to_string();
        let login = read_codex_stored_login(doc.as_bytes()).unwrap().unwrap();
        assert_eq!(login.access().expose(), "at-1");
        assert_eq!(login.refresh().map(RefreshToken::expose), Some("rt-1"));
        assert_eq!(
            login
                .profile()
                .identity()
                .codex_account_id()
                .map(AccountUuid::as_str),
            Some("jwt-acct")
        );
        assert_eq!(
            login
                .profile()
                .identity()
                .codex_user_id()
                .map(AccountUuid::as_str),
            Some("legacy-user")
        );
        assert_eq!(
            login.profile().plan().codex_plan_type().map(Text::as_str),
            Some("plus")
        );
        assert_eq!(read_codex_stored_login(b"not json"), Err(Error::NotJson));
    }

    #[test]
    fn codex_warmup_auth_json_is_valid_chatgpt_stub() {
        let json = codex_warmup_auth_json(1_700_000_000);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["auth_mode"], "chatgpt");
        assert!(parsed["OPENAI_API_KEY"].is_null());
        let login = read_codex_stored_login(json.as_bytes()).unwrap().unwrap();
        assert_eq!(
            login
                .profile()
                .identity()
                .codex_account_id()
                .map(AccountUuid::as_str),
            Some("tug-warm")
        );
    }
}
