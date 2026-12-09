//! OAuth token types, refresh requests, and token-endpoint reply parsing.
//!
//! Defines redacted secret wrappers ([`AccessToken`], [`RefreshToken`]),
//! builds refresh requests, normalizes token lifetimes and `Retry-After`
//! headers, and classifies token-endpoint refusals.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, USER_AGENT};
use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Request, StatusCode, Uri};
use serde_json::Value;
use tug_domain::{Link, Text, Time};

use crate::credit::{IsoOptions, days_from_civil, parse_iso_with};
use crate::error::Error;
use crate::identity::{AccountUuid, Identity, OrgUuid};
use crate::link::anthropic_link;
use crate::text::safe_line;

/// Where Claude Code's tokens are granted and refreshed.
pub const TOKEN_ENDPOINT: &str = "https://platform.claude.com/v1/oauth/token";

/// Claude Code's OAuth client ID, which sign-in and refresh both send.
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// How long one attempt of a refresh may take.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long before its end a token is renewed before it is sent. The core
/// renews by it, and an import says by it when Tug will renew a login.
pub const RENEW_AHEAD: Duration = Duration::from_secs(5 * 60);

/// The pauses before the second and the third attempt of a refresh. A refresh
/// is tried again only after a 5xx or a failed connection, never after a 429 or
/// another 4xx.
pub const REFRESH_PAUSES: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(1000)];

/// The longest wait a `Retry-After` is taken at: one stated as millennia held
/// an account's refreshes until a restart.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(3600);

/// An expiry with no usable figure is an hour out, which only makes the next
/// refresh come early.
pub(crate) const DEFAULT_LIFETIME_MS: f64 = 3_600_000.0;

/// A figure below this is epoch seconds, above it epoch milliseconds.
const SECONDS_BELOW: f64 = 1e12;

/// What a stated refresh-token lapse may be and still be believed.
const DAY_MS: f64 = 86_400_000.0;
pub(crate) const LAPSE_AHEAD_MS: f64 = 10.0 * 365.0 * DAY_MS;

/// A sign-in that states no lapse for its refresh token is given 30 days,
/// Claude Code's own fallback.
const ASSUMED_SIGN_IN_LAPSE_MS: f64 = 30.0 * DAY_MS;

/// Where an account on hold appeals when the refusal names no Anthropic link.
const DEFAULT_APPEAL: &str = "https://claude.ai/restricted";

/// The headers of the refresh request, as Claude Code's own refresh sends them.
const REFRESH_ACCEPT: &str = "application/json, text/plain, */*";
const REFRESH_USER_AGENT: &str = "axios/1.13.6";

/// An access token, held as the `authorization` value that presents it. Its
/// `Debug` prints `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    bearer: HeaderValue,
}

const BEARER: &str = "Bearer ";

impl AccessToken {
    /// The token `raw`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidToken`] when `raw` is empty or holds a character that
    /// is not visible ASCII, which no header could carry.
    pub fn new(raw: &str) -> Result<AccessToken, Error> {
        let raw = visible(raw)?;
        let mut bearer =
            HeaderValue::from_str(&format!("{BEARER}{raw}")).map_err(|_| Error::InvalidToken)?;
        bearer.set_sensitive(true);
        Ok(AccessToken { bearer })
    }

    /// The token's text, for the credentials file and nothing else.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.bearer
            .to_str()
            .ok()
            .and_then(|value| value.get(BEARER.len()..))
            .unwrap_or_default()
    }

    /// `Bearer <token>`, marked sensitive so HTTP/2 never indexes it.
    pub(crate) fn bearer(&self) -> &HeaderValue {
        &self.bearer
    }

    /// The raw token text as a sensitive [`HeaderValue`] (without `"Bearer "`),
    /// for API-key `x-api-key` signing.
    pub(crate) fn raw_header_value(&self) -> Option<HeaderValue> {
        let mut value = HeaderValue::from_str(self.expose()).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken([redacted])")
    }
}

/// A refresh token. Its `Debug` prints `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshToken(Box<str>);

impl RefreshToken {
    /// The token `raw`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidToken`] when `raw` is empty or holds a character that
    /// is not visible ASCII.
    pub fn new(raw: &str) -> Result<RefreshToken, Error> {
        visible(raw).map(|raw| RefreshToken(raw.into()))
    }

    /// The token's text, for the credentials file and the refresh request.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RefreshToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RefreshToken([redacted])")
    }
}

fn visible(raw: &str) -> Result<&str, Error> {
    let fits = !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_graphic());
    if fits {
        Ok(raw)
    } else {
        Err(Error::InvalidToken)
    }
}

/// The tokens a grant gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    access: AccessToken,
    refresh: Option<RefreshToken>,
    expires_at: Time,
    refresh_expires_at: Option<Time>,
    identity: Option<Identity>,
}

impl Tokens {
    /// The access token.
    #[must_use]
    pub fn access(&self) -> &AccessToken {
        &self.access
    }

    /// The refresh token: the new one, else on a refresh the one sent, which
    /// stays good. A sign-in that gave none has none.
    #[must_use]
    pub fn refresh(&self) -> Option<&RefreshToken> {
        self.refresh.as_ref()
    }

    /// When the access token expires.
    #[must_use]
    pub fn expires_at(&self) -> Time {
        self.expires_at
    }

    /// When the refresh token lapses, as stated by the reply, or 30 days out
    /// on a sign-in that omits it. Callers merging a refresh reply should keep
    /// the earlier of this value and the account's previously stored expiry.
    #[must_use]
    pub fn refresh_expires_at(&self) -> Option<Time> {
        self.refresh_expires_at
    }

    /// Optional account and organization identity carried directly in the token
    /// endpoint's JSON reply. Used by `--long-lived`, whose `user:inference`
    /// scope cannot read `/api/oauth/profile`.
    #[must_use]
    pub fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    /// Returns a copy with `refresh` and `refresh_expires_at` cleared, as
    /// `--long-lived` always scrubs any stray refresh token.
    #[must_use]
    pub fn without_refresh(mut self) -> Tokens {
        self.refresh = None;
        self.refresh_expires_at = None;
        self
    }
}

/// Which grant a reply answers.
#[derive(Debug, Clone, Copy)]
pub enum Grant<'t> {
    /// A sign-in's code exchange.
    SignIn,
    /// A refresh of this token.
    Refresh(&'t RefreshToken),
}

/// What the token endpoint answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenReply {
    /// New tokens.
    Granted(Tokens),
    /// No tokens, and why.
    Refused(TokenRefusal),
}

/// Why the token endpoint gave no tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenRefusal {
    /// A 2xx with no usable access token. One used to be stored and sent as
    /// `Bearer undefined`.
    NoAccessToken,
    /// A 400, 401, or 403 refusing the grant itself (`invalid_grant`). The
    /// refresh token is dead and the account needs a fresh sign-in. `summary`
    /// holds the truncated error code and reason.
    GrantRefused {
        /// `invalid_grant: <reason>`, cleaned.
        summary: Option<Text>,
    },
    /// A 400, 401 or 403 that says the account is on hold, which a sign-in does
    /// not lift.
    OnHold {
        /// Where to appeal: the refusal's own Anthropic link, else
        /// `https://claude.ai/restricted`.
        appeal: Link,
    },
    /// A 429: the account's refreshes wait, for `retry_after` when the reply
    /// stated it, at most an hour.
    RateLimited {
        /// The reply's `Retry-After`, in seconds or as an HTTP date.
        retry_after: Option<Duration>,
    },
    /// Any other answer: a 5xx, or a 4xx that does not refuse the grant, such
    /// as a firewall's page, which says nothing about the token.
    Failed {
        /// The reply's status.
        status: StatusCode,
        /// The endpoint's OAuth code and reason, when the body carries one.
        summary: Option<Text>,
    },
}

impl TokenRefusal {
    /// Whether a refresh tries again after this answer: a 5xx is.
    #[must_use]
    pub fn is_retried(&self) -> bool {
        match self {
            TokenRefusal::Failed { status, .. } => status.is_server_error(),
            TokenRefusal::NoAccessToken
            | TokenRefusal::GrantRefused { .. }
            | TokenRefusal::OnHold { .. }
            | TokenRefusal::RateLimited { .. } => false,
        }
    }
}

/// A request to the token endpoint or the profile endpoint: a refresh, a
/// sign-in's code exchange, or a profile read. Its body carries a refresh
/// token, or a code with the sign-in's verifier, or its header a bearer, so
/// its `Debug` shows the method, the path, and how many headers and body
/// bytes it has, and nothing they hold.
pub struct AuthRequest(Request<Bytes>);

impl AuthRequest {
    /// The method.
    #[must_use]
    pub fn method(&self) -> &Method {
        self.0.method()
    }

    /// The address it goes to.
    #[must_use]
    pub fn uri(&self) -> &Uri {
        self.0.uri()
    }

    /// The request to send, made where it is sent. The `http::Request` this
    /// gives prints every header and the whole body through its `Debug`, the
    /// refresh token, the code and the verifier among them: never log it.
    #[must_use]
    pub fn into_http(self) -> Request<Bytes> {
        self.0
    }
}

impl fmt::Debug for AuthRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthRequest")
            .field("method", self.0.method())
            .field("path", &self.0.uri().path())
            .field("headers", &self.0.headers().len())
            .field("body_bytes", &self.0.body().len())
            .finish()
    }
}

/// The request that renews `token` at `endpoint`, normally [`TOKEN_ENDPOINT`]:
/// a JSON `POST` of the grant type, the token and Claude Code's client ID, with
/// the headers Claude Code's own refresh sends.
#[must_use]
pub fn refresh_request(token: &RefreshToken, endpoint: &Uri) -> AuthRequest {
    let body = format!(
        r#"{{"grant_type":"refresh_token","refresh_token":{},"client_id":{}}}"#,
        json_string(token.expose()),
        json_string(CLIENT_ID)
    );
    let mut request = post_json(endpoint, body);
    let headers = request.0.headers_mut();
    headers.insert(ACCEPT, HeaderValue::from_static(REFRESH_ACCEPT));
    headers.insert(USER_AGENT, HeaderValue::from_static(REFRESH_USER_AGENT));
    request
}

/// A JSON `POST` of `body` to `endpoint`, with its type and length.
pub(crate) fn post_json(endpoint: &Uri, body: String) -> AuthRequest {
    let mut request = Request::new(Bytes::from(body));
    *request.method_mut() = Method::POST;
    *request.uri_mut() = endpoint.clone();
    let length = request.body().len();
    let headers = request.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    AuthRequest(request)
}

/// A JSON `POST` of `body` to `endpoint` that also sends `Accept:
/// application/json`, as Codex sign-in and refresh send.
pub(crate) fn post_json_accept(endpoint: &Uri, body: String) -> AuthRequest {
    let mut request = post_json(endpoint, body);
    request
        .0
        .headers_mut()
        .insert(ACCEPT, HeaderValue::from_static("application/json"));
    request
}

/// Replaces `origin`'s path and query with a static `path_and_query`, falling
/// back to the bare path when `origin` cannot be reassembled.
pub(crate) fn url_at(origin: &Uri, path_and_query: &'static str) -> Uri {
    let mut parts = origin.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::from_static(path_and_query));
    Uri::from_parts(parts).unwrap_or_else(|_| Uri::from_static(path_and_query))
}

/// A `GET` of `url` with `token` as its bearer, and no other header.
pub(crate) fn get_with(token: &AccessToken, url: &Uri) -> AuthRequest {
    let mut request = Request::new(Bytes::new());
    *request.uri_mut() = url.clone();
    request
        .headers_mut()
        .insert(AUTHORIZATION, token.bearer().clone());
    AuthRequest(request)
}

impl AuthRequest {
    /// Adds a header to this outbound auth/probe request.
    pub(crate) fn insert_header(&mut self, name: http::header::HeaderName, value: HeaderValue) {
        self.0.headers_mut().insert(name, value);
    }
}

/// `text` as a JSON string, quotes included.
pub(crate) fn json_string(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// What the token endpoint's reply with `status`, `headers` and `body` says,
/// to the `grant` it answers, read at `now`.
#[must_use]
pub fn read_token_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    grant: Grant<'_>,
    now: Time,
) -> TokenReply {
    let data = serde_json::from_slice::<Value>(body).ok();
    if status.is_success() {
        return data
            .as_ref()
            .and_then(|data| tokens(data, grant, now))
            .map_or(
                TokenReply::Refused(TokenRefusal::NoAccessToken),
                TokenReply::Granted,
            );
    }
    TokenReply::Refused(refusal(status, headers, data.as_ref(), now))
}

/// Parses an OAuth token response JSON object into [`Tokens`].
///
/// When `assume_sign_in_lapse` is `true` (Anthropic), a sign-in reply that
/// omits refresh-token expiry defaults to 30 days. Codex passes `false`.
pub(crate) fn tokens_from_value(
    data: &Value,
    grant: Grant<'_>,
    now: Time,
    assume_sign_in_lapse: bool,
) -> Option<Tokens> {
    let access = data
        .get("access_token")
        .and_then(Value::as_str)
        .and_then(|raw| AccessToken::new(raw).ok())?;
    let given = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .and_then(|raw| RefreshToken::new(raw).ok());
    let refresh = match grant {
        Grant::SignIn => given,
        Grant::Refresh(sent) => given.or_else(|| Some(sent.clone())),
    };
    let millis = now.as_millis() as f64;
    let expires = expires_at(data.get("expires_at"))
        .or_else(|| {
            json_f64(data.get("expires_in"))
                .filter(|s| *s > 0.0)
                .map(|s| millis + s * 1000.0)
        })
        .unwrap_or(millis + DEFAULT_LIFETIME_MS);
    let stated = refresh_lapse(data, millis);
    let refresh_expires_at = match grant {
        Grant::SignIn if assume_sign_in_lapse && !states_lapse(data) && refresh.is_some() => {
            Some(millis + ASSUMED_SIGN_IN_LAPSE_MS)
        }
        Grant::SignIn | Grant::Refresh(_) => stated,
    };
    Some(Tokens {
        access,
        refresh,
        expires_at: time(expires),
        refresh_expires_at: refresh_expires_at.map(time),
        identity: token_response_identity(data),
    })
}

/// Extracts `{ account.uuid, organization.uuid, organization.name? }` from a
/// token exchange reply only when both UUIDs are present and valid.
fn token_response_identity(data: &Value) -> Option<Identity> {
    let acct_raw = data.get("account")?.get("uuid")?.as_str()?.trim();
    let org_raw = data.get("organization")?.get("uuid")?.as_str()?.trim();
    if acct_raw.is_empty() || org_raw.is_empty() {
        return None;
    }
    let account = AccountUuid::try_from(acct_raw).ok()?;
    let org = OrgUuid::try_from(org_raw).ok()?;
    let org_name = data
        .get("organization")
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .and_then(|s| safe_line(s, 128));
    Some(Identity::new(Some(account), Some(org), org_name))
}

fn tokens(data: &Value, grant: Grant<'_>, now: Time) -> Option<Tokens> {
    tokens_from_value(data, grant, now, true)
}

/// Normalizes a positive epoch timestamp to milliseconds, scaling values below
/// `1e12` from seconds to milliseconds.
pub(crate) fn expires_at(value: Option<&Value>) -> Option<f64> {
    let figure = json_f64(value).filter(|figure| *figure > 0.0)?;
    Some(if figure < SECONDS_BELOW {
        figure * 1000.0
    } else {
        figure
    })
}

/// Parses a finite JSON number or numeric string into `f64`. Non-numeric or
/// non-finite values return `None`.
pub(crate) fn json_f64(value: Option<&Value>) -> Option<f64> {
    let figure = match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }?;
    figure.is_finite().then_some(figure)
}

/// The refresh token's lapse a reply states, as `refresh_token_expires_in`
/// seconds or `refresh_token_expires_at` (epoch seconds, epoch milliseconds, or
/// an RFC 3339 / ISO-8601 UTC timestamp), the sooner when it states both, and
/// only when it can be believed.
fn refresh_lapse(data: &Value, now: f64) -> Option<f64> {
    let within = json_f64(data.get("refresh_token_expires_in"))
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| now + seconds * 1000.0);
    let at = refresh_expires_at(data.get("refresh_token_expires_at"));
    [within, at]
        .into_iter()
        .flatten()
        .filter(|lapse| *lapse > now - DAY_MS && *lapse <= now + LAPSE_AHEAD_MS)
        .min_by(f64::total_cmp)
        .map(f64::round)
}

fn refresh_expires_at(value: Option<&Value>) -> Option<f64> {
    if let Some(at) = json_f64(value).filter(|at| *at > 0.0) {
        return Some(if at < 1e11 { at * 1000.0 } else { at });
    }
    value
        .and_then(Value::as_str)
        .and_then(iso8601_millis)
        .map(|ms| ms as f64)
}

/// Whether a reply states a lapse at all, believable or not.
fn states_lapse(data: &Value) -> bool {
    ["refresh_token_expires_in", "refresh_token_expires_at"]
        .iter()
        .any(|key| data.get(key).is_some_and(|value| !value.is_null()))
}

pub(crate) fn time(millis: f64) -> Time {
    Time::from_millis(millis as i64)
}

/// The OAuth error a refusal's body carries, flat as RFC 6749 writes it or
/// nested as an Anthropic API error.
struct OauthError<'v> {
    code: &'v str,
    description: Option<&'v Value>,
    uri: Option<&'v Value>,
    message: Option<&'v Value>,
}

fn oauth_error(data: &Value) -> Option<OauthError<'_>> {
    let error = data.get("error")?;
    if let Some(code) = error.as_str() {
        return Some(OauthError {
            code,
            description: data.get("error_description"),
            uri: data.get("error_uri"),
            message: None,
        });
    }
    let code = error.as_object()?.get("type")?.as_str()?;
    let nested = |key: &str| {
        error
            .get(key)
            .filter(|value| !value.is_null())
            .or_else(|| data.get(key))
    };
    Some(OauthError {
        code,
        description: nested("error_description"),
        uri: nested("error_uri"),
        message: error.get("message"),
    })
}

fn refusal(
    status: StatusCode,
    headers: &HeaderMap,
    data: Option<&Value>,
    now: Time,
) -> TokenRefusal {
    let oauth = data.and_then(oauth_error);
    let refuses = matches!(status.as_u16(), 400 | 401 | 403);
    if let Some(appeal) = oauth.as_ref().filter(|_| refuses).and_then(hold_appeal) {
        return TokenRefusal::OnHold { appeal };
    }
    let summary = oauth.as_ref().and_then(summary);
    if refuses
        && oauth
            .as_ref()
            .is_some_and(|oauth| oauth.code == "invalid_grant")
    {
        return TokenRefusal::GrantRefused { summary };
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return TokenRefusal::RateLimited {
            retry_after: retry_after_header(headers, now),
        };
    }
    TokenRefusal::Failed { status, summary }
}

/// The appeal link of a hold: `invalid_grant` or `access_denied` with the
/// description `account_on_hold`.
fn hold_appeal(oauth: &OauthError<'_>) -> Option<Link> {
    let held = matches!(oauth.code, "invalid_grant" | "access_denied")
        && oauth.description.and_then(Value::as_str) == Some("account_on_hold");
    if !held {
        return None;
    }
    oauth
        .uri
        .and_then(Value::as_str)
        .and_then(anthropic_link)
        .or_else(|| Link::new(DEFAULT_APPEAL).ok())
}

pub(crate) fn oauth_error_summary(data: &Value) -> Option<Text> {
    oauth_error(data).as_ref().and_then(summary)
}

/// `invalid_grant: <reason>`, as status shows it beside the error.
fn summary(oauth: &OauthError<'_>) -> Option<Text> {
    let code = oauth.code;
    let plain = !code.is_empty()
        && code.len() <= 40
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !plain {
        return None;
    }
    let said = oauth
        .description
        .and_then(Value::as_str)
        .or_else(|| oauth.message.and_then(Value::as_str))
        .and_then(|said| safe_line(said, 100));
    match said {
        Some(reason) => Text::new(&format!("{code}: {reason}")),
        None => Text::new(code),
    }
}

/// Parses the `Retry-After` response header as a wait capped at one hour.
pub(crate) fn retry_after_header(headers: &HeaderMap, now: Time) -> Option<Duration> {
    headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| retry_after(raw, now))
}

/// A `Retry-After` as a wait: delta-seconds or an HTTP date, at most an hour,
/// and `None` when it is neither.
fn retry_after(value: &str, now: Time) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let seconds = trimmed.parse::<u64>().unwrap_or(u64::MAX);
        return Some(Duration::from_secs(seconds).min(RETRY_AFTER_MAX));
    }
    let at = http_date(trimmed)?;
    let wait = u64::try_from(at.saturating_sub(now.as_millis())).unwrap_or(0);
    Some(Duration::from_millis(wait).min(RETRY_AFTER_MAX))
}

/// An HTTP date in its one current form, `Tue, 13 Oct 2026 00:01:00 GMT`
/// (RFC 9110 section 5.6.7), as epoch milliseconds. The two obsolete forms
/// are not read.
///
/// Every component must be unsigned digits within its valid range, with the
/// year in `1970..=9999`. Rejecting out-of-range years prevents integer
/// overflow in epoch arithmetic.
fn http_date(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = text.split_ascii_whitespace();
    let (_weekday, day, month, year, clock_text) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    if parts.next() != Some("GMT") || parts.next().is_some() {
        return None;
    }
    let day = number(day, 1..=31)?;
    let month = MONTHS.iter().position(|name| *name == month)? as i64 + 1;
    let year = number(year, 1970..=9999)?;
    let (hour, minute, second) = clock(clock_text)?;
    let days = days_from_civil(year, month, day);
    // The ranges keep every product far inside an `i64`; the checked forms
    // say so where a reader looks for it.
    days.checked_mul(24)?
        .checked_add(hour)?
        .checked_mul(60)?
        .checked_add(minute)?
        .checked_mul(60_000)?
        .checked_add(second.checked_mul(1000)?)
}

/// `hh:mm:ss`, each part in its range.
fn clock(text: &str) -> Option<(i64, i64, i64)> {
    let mut parts = text.split(':');
    let hour = number(parts.next()?, 0..=23)?;
    let minute = number(parts.next()?, 0..=59)?;
    let second = number(parts.next()?, 0..=60)?;
    parts.next().is_none().then_some((hour, minute, second))
}

/// `text` as a number in `range`, when it is ASCII digits and nothing else.
fn number(text: &str, range: std::ops::RangeInclusive<i64>) -> Option<i64> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| range.contains(value))
}

/// Parses an RFC 3339 / ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS(.fff)?Z` or
/// `±HH:MM`) into epoch milliseconds since `1970-01-01T00:00:00Z`.
pub(crate) fn iso8601_millis(text: &str) -> Option<i64> {
    parse_iso_with(
        text,
        IsoOptions {
            allow_space: false,
            allow_leap_second: true,
            min_year: 1970,
            require_non_negative: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Time = Time::from_millis(1_700_000_000_000);

    fn granted(body: &str, grant: Grant<'_>) -> Tokens {
        match read_token_reply(
            StatusCode::OK,
            &HeaderMap::new(),
            body.as_bytes(),
            grant,
            NOW,
        ) {
            TokenReply::Granted(tokens) => tokens,
            TokenReply::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }

    fn refused(status: u16, headers: &HeaderMap, body: &str) -> TokenRefusal {
        let status = StatusCode::from_u16(status).unwrap();
        match read_token_reply(status, headers, body.as_bytes(), Grant::SignIn, NOW) {
            TokenReply::Refused(refusal) => refusal,
            TokenReply::Granted(_) => panic!("granted"),
        }
    }

    #[test]
    fn the_fixtures_grant_reads_into_tokens() {
        // fixtures/anthropic/token-refresh.json, "granted".
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/token-refresh.json"
        ))
        .unwrap();
        let sent = RefreshToken::new("fake-refresh-a-0").unwrap();
        let tokens = granted(
            fixture["granted"]["body"].as_str().unwrap(),
            Grant::Refresh(&sent),
        );
        assert_eq!(tokens.access().expose(), "fake-access-a-1");
        assert_eq!(
            tokens.refresh().map(RefreshToken::expose),
            Some("fake-refresh-a-1")
        );
        assert_eq!(
            tokens.expires_at(),
            Time::from_millis(NOW.as_millis() + 28_800_000)
        );
        assert_eq!(tokens.refresh_expires_at(), None);
    }

    #[test]
    fn a_reply_without_a_usable_access_token_is_refused() {
        // "a token response without a usable access_token is an error".
        for body in [
            "{}",
            r#"{"access_token":""}"#,
            r#"{"access_token":42}"#,
            r#"{"access_token":null}"#,
            "null",
            "not json",
        ] {
            let reply = read_token_reply(
                StatusCode::OK,
                &HeaderMap::new(),
                body.as_bytes(),
                Grant::SignIn,
                NOW,
            );
            assert_eq!(
                reply,
                TokenReply::Refused(TokenRefusal::NoAccessToken),
                "{body}"
            );
        }
    }

    #[test]
    fn the_refresh_token_is_taken_only_as_a_non_empty_string() {
        let previous = RefreshToken::new("old-rt").unwrap();
        let rotated = granted(
            r#"{"access_token":"at","refresh_token":"new-rt"}"#,
            Grant::Refresh(&previous),
        );
        assert_eq!(rotated.refresh().unwrap().expose(), "new-rt");
        for rt in [r#""""#, "7", "null"] {
            let body = format!(r#"{{"access_token":"at","refresh_token":{rt}}}"#);
            assert_eq!(
                granted(&body, Grant::Refresh(&previous))
                    .refresh()
                    .unwrap()
                    .expose(),
                "old-rt",
                "{rt}"
            );
        }
        assert_eq!(
            granted(r#"{"access_token":"at"}"#, Grant::SignIn).refresh(),
            None
        );
    }

    #[test]
    fn the_expiry_is_parsed_correctly() {
        // "the expiry is a number".
        let at = |extra: &str| {
            granted(&format!(r#"{{"access_token":"at"{extra}}}"#), Grant::SignIn)
                .expires_at()
                .as_millis()
        };
        let now = NOW.as_millis();
        assert_eq!(at(r#","expires_at":1700003600"#), 1_700_003_600_000);
        assert_eq!(at(r#","expires_at":1700003600000"#), 1_700_003_600_000);
        assert_eq!(at(r#","expires_at":"1700003600""#), 1_700_003_600_000);
        assert_eq!(at(r#","expires_in":600"#), now + 600_000);
        assert_eq!(at(r#","expires_in":"600""#), now + 600_000);
        for garbage in [
            "",
            r#","expires_at":"soon""#,
            r#","expires_at":"soon","expires_in":"later""#,
            r#","expires_in":-5"#,
            r#","expires_at":{}"#,
        ] {
            assert_eq!(at(garbage), now + 3_600_000, "{garbage}");
        }
    }

    #[test]
    fn a_sign_in_dates_its_refresh_token_and_a_refresh_keeps_what_it_states() {
        let now = NOW.as_millis();
        let sign_in = granted(
            r#"{"access_token":"at","refresh_token":"rt"}"#,
            Grant::SignIn,
        );
        assert_eq!(
            sign_in.refresh_expires_at(),
            Some(Time::from_millis(now + 30 * 86_400_000))
        );
        let stated = granted(
            r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_in":86400}"#,
            Grant::SignIn,
        );
        assert_eq!(
            stated.refresh_expires_at(),
            Some(Time::from_millis(now + 86_400_000))
        );
        let unbelievable = granted(
            r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_in":0}"#,
            Grant::SignIn,
        );
        assert_eq!(unbelievable.refresh_expires_at(), None);
        let both = granted(
            r#"{"access_token":"at","refresh_token_expires_in":7200,"refresh_token_expires_at":1700003600}"#,
            Grant::SignIn,
        );
        assert_eq!(
            both.refresh_expires_at(),
            Some(Time::from_millis(1_700_003_600_000))
        );
        let sent = RefreshToken::new("r").unwrap();
        assert_eq!(
            granted(r#"{"access_token":"at"}"#, Grant::Refresh(&sent)).refresh_expires_at(),
            None
        );
    }

    #[test]
    fn iso8601_timestamps_parse_utc_fractional_seconds_and_offsets() {
        // NOW = 1_700_000_000_000 ms = 2023-11-14T22:13:20Z.
        let oct_2026 = http_date("Tue, 13 Oct 2026 00:01:00 GMT").unwrap();
        let valid = [
            ("1970-01-01T00:00:00Z", 0),
            ("2023-11-14T22:13:20Z", 1_700_000_000_000),
            ("2023-11-14T22:13:20.25Z", 1_700_000_000_250),
            ("2023-11-14T22:13:20.123456Z", 1_700_000_000_123),
            ("2023-11-14T22:13:20+00:00", 1_700_000_000_000),
            ("2023-11-14t22:13:20.500-00:00", 1_700_000_000_500),
            ("2023-11-15T00:13:20+02:00", 1_700_000_000_000),
            ("2026-10-13T00:01:00Z", oct_2026),
            ("2024-02-29T00:00:00Z", 1_709_164_800_000),
            ("2000-02-29T00:00:00Z", 951_782_400_000),
        ];
        for (input, want) in valid {
            assert_eq!(iso8601_millis(input), Some(want), "{input}");
        }
        for bad in [
            "",
            "2023-11-14T22:13:20",
            "2023-11-14 22:13:20Z",
            "2023-02-29T00:00:00Z",
            "2100-02-29T00:00:00Z",
            "2023-13-01T00:00:00Z",
            "2023-11-14T24:00:00Z",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20.12aZ",
            "2023-11-14T22:13:20+25:00",
            "2023-11-14T22:13:20Zextra",
            "1970-01-01T00:00:00+02:00",
        ] {
            assert_eq!(iso8601_millis(bad), None, "{bad}");
        }
    }

    #[test]
    fn token_replies_parse_iso8601_refresh_token_expires_at() {
        let now = NOW.as_millis();
        let cases = [
            (
                r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_at":"2023-11-15T22:13:20.500Z"}"#,
                Some(Time::from_millis(now + 86_400_500)),
            ),
            (
                r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_at":"2023-11-15T22:13:20+00:00"}"#,
                Some(Time::from_millis(now + 86_400_000)),
            ),
            // Invalid ISO-8601 string still counts as stated, so sign-in does not invent 30 days.
            (
                r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_at":"not-a-date"}"#,
                None,
            ),
            // More than 10 years out is filtered as unbelievable.
            (
                r#"{"access_token":"at","refresh_token":"rt","refresh_token_expires_at":"2099-01-01T00:00:00Z"}"#,
                None,
            ),
        ];
        for (body, want) in cases {
            assert_eq!(
                granted(body, Grant::SignIn).refresh_expires_at(),
                want,
                "{body}"
            );
        }
    }

    #[test]
    fn a_dead_grant_and_a_hold_are_told_apart() {
        // Verify invalid_grant vs account_on_hold cases.
        let none = HeaderMap::new();
        let restricted = TokenRefusal::OnHold {
            appeal: Link::new(DEFAULT_APPEAL).unwrap(),
        };
        let held = |uri: &str| {
            format!(
                r#"{{"error":"invalid_grant","error_description":"account_on_hold","error_uri":"{uri}"}}"#
            )
        };
        let cases = [
            (400, r#"{"error":"invalid_grant"}"#.to_owned(), TokenRefusal::GrantRefused { summary: Text::new("invalid_grant") }),
            (
                400,
                r#"{"type":"error","error":{"type":"invalid_grant","message":"Refresh token expired"}}"#.to_owned(),
                TokenRefusal::GrantRefused { summary: Text::new("invalid_grant: Refresh token expired") },
            ),
            (400, held("https://claude.ai/restricted"), restricted.clone()),
            (403, r#"{"error":"access_denied","error_description":"account_on_hold"}"#.to_owned(), restricted.clone()),
            (400, held("http://claude.ai/restricted"), restricted.clone()),
            (400, held("https://claude.ai.example.com/x"), restricted.clone()),
            (400, held("https://user@claude.ai/x"), restricted.clone()),
            (400, held("https://claude.ai:8443/x"), restricted.clone()),
            (400, held("https://claude.ai/x#y"), restricted),
        ];
        for (status, body, want) in cases {
            assert_eq!(refused(status, &none, &body), want, "{body}");
        }
    }

    #[test]
    fn a_429_and_a_firewall_page_are_held_and_a_5xx_is_retried() {
        let none = HeaderMap::new();
        let mut after = HeaderMap::new();
        after.insert("retry-after", HeaderValue::from_static("120"));
        assert_eq!(
            refused(429, &after, "{}"),
            TokenRefusal::RateLimited {
                retry_after: Some(Duration::from_secs(120))
            }
        );
        assert_eq!(
            refused(429, &none, "{}"),
            TokenRefusal::RateLimited { retry_after: None }
        );
        let page = refused(403, &none, "<html>blocked</html>");
        assert_eq!(
            page,
            TokenRefusal::Failed {
                status: StatusCode::FORBIDDEN,
                summary: None
            }
        );
        assert!(!page.is_retried());
        assert!(refused(503, &none, "{}").is_retried());
    }

    #[test]
    fn retry_after_reads_seconds_and_a_date_and_caps_at_an_hour() {
        // Verify delta-seconds, IMF-fixdate, and 1-hour ceiling.
        let now = Time::from_millis(http_date("Tue, 13 Oct 2026 00:00:00 GMT").unwrap());
        let seconds = |n| Some(Duration::from_secs(n));
        let nines = "9".repeat(400);
        let cases = [
            ("120", seconds(120)),
            (" 7 ", seconds(7)),
            ("Tue, 13 Oct 2026 00:01:00 GMT", seconds(60)),
            ("Mon, 12 Oct 2026 23:00:00 GMT", seconds(0)),
            ("", None),
            ("  ", None),
            ("soon", None),
            ("3599", seconds(3599)),
            ("3600", seconds(3600)),
            ("3601", seconds(3600)),
            ("99999999999", seconds(3600)),
            (nines.as_str(), seconds(3600)),
            ("Tue, 13 Oct 2026 01:00:01 GMT", seconds(3600)),
            ("Fri, 31 Dec 9999 23:59:59 GMT", seconds(3600)),
        ];
        for (header, want) in cases {
            assert_eq!(retry_after(header, now), want, "{header}");
        }
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
    }

    #[test]
    fn a_date_outside_four_digit_years_or_with_a_signed_clock_is_no_date() {
        // A token endpoint's 429 with such a `Retry-After` overflowed the
        // arithmetic, which panics in a debug build and wraps in a release one.
        let now = Time::from_millis(1_700_000_000_000);
        for header in [
            "Tue, 14 Nov 9000000000000000 22:23:20 GMT",
            "Tue, 14 Nov 9223372036854775807 22:23:20 GMT",
            "Tue, 14 Nov -9223372036854775808 22:23:20 GMT",
            "Tue, 14 Nov 1969 23:59:59 GMT",
            "Tue, 14 Nov 10000 00:00:00 GMT",
            "Tue, 14 Nov 2026 -9223372036854775808:00:00 GMT",
            "Tue, 14 Nov 2026 00:-9223372036854775808:00 GMT",
            "Tue, 14 Nov 2026 00:00:-9223372036854775808 GMT",
            "Tue, 14 Nov 2026 -1:00:00 GMT",
            "Tue, +14 Nov 2026 00:00:00 GMT",
            "Tue, 14 Nov +2026 00:00:00 GMT",
        ] {
            assert_eq!(retry_after(header, now), None, "{header}");
        }
        assert_eq!(
            http_date("Fri, 31 Dec 9999 23:59:59 GMT"),
            Some(253_402_300_799_000)
        );
    }

    #[test]
    fn the_refresh_request_is_the_one_claude_code_sends() {
        let endpoint = Uri::from_static(TOKEN_ENDPOINT);
        let request = refresh_request(&RefreshToken::new("fake-refresh-a-0").unwrap(), &endpoint);
        let shown = format!("{request:?}");
        assert!(!shown.contains("fake-refresh-a-0"), "{shown}");
        let request = request.into_http();
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.uri(), &endpoint);
        assert_eq!(request.headers()["content-type"], "application/json");
        assert_eq!(request.headers()["accept"], REFRESH_ACCEPT);
        assert_eq!(request.headers()["user-agent"], REFRESH_USER_AGENT);
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["refresh_token"], "fake-refresh-a-0");
        assert_eq!(body["client_id"], CLIENT_ID);
    }

    #[test]
    fn a_secret_never_prints() {
        let access = AccessToken::new("sk-secret").unwrap();
        let refresh = RefreshToken::new("rt-secret").unwrap();
        assert_eq!(
            format!("{access:?} {refresh:?}"),
            "AccessToken([redacted]) RefreshToken([redacted])"
        );
        assert_eq!(access.expose(), "sk-secret");
        assert_eq!(AccessToken::new(""), Err(Error::InvalidToken));
        assert_eq!(AccessToken::new("a b"), Err(Error::InvalidToken));
        assert_eq!(RefreshToken::new("a\nb"), Err(Error::InvalidToken));
    }

    #[test]
    fn token_response_identity_requires_both_uuids_and_without_refresh_scrubs() {
        let body = serde_json::json!({
            "access_token": "tok-1",
            "refresh_token": "stray-rt",
            "expires_in": 31_536_000,
            "account": { "uuid": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" },
            "organization": {
                "uuid": "11111111-1111-4111-8111-111111111111",
                "name": "Acme"
            }
        });
        let TokenReply::Granted(tokens) = read_token_reply(
            StatusCode::OK,
            &HeaderMap::new(),
            body.to_string().as_bytes(),
            Grant::SignIn,
            Time::from_millis(1_700_000_000_000),
        ) else {
            panic!("expected grant");
        };
        let id = tokens.identity().expect("identity extracted");
        assert_eq!(
            id.account().map(AccountUuid::as_str),
            Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
        );
        assert_eq!(
            id.org().map(OrgUuid::as_str),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(id.org_name().map(Text::as_str), Some("Acme"));
        let scrubbed = tokens.without_refresh();
        assert!(scrubbed.refresh().is_none());
        assert!(scrubbed.refresh_expires_at().is_none());

        // Missing org uuid -> identity is None.
        let partial = serde_json::json!({
            "access_token": "tok-2",
            "expires_in": 3600,
            "account": { "uuid": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" }
        });
        let TokenReply::Granted(t2) = read_token_reply(
            StatusCode::OK,
            &HeaderMap::new(),
            partial.to_string().as_bytes(),
            Grant::SignIn,
            Time::from_millis(1_700_000_000_000),
        ) else {
            panic!("expected grant");
        };
        assert!(t2.identity().is_none());
    }
}
