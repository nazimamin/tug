//! HTTP/1.1 request-response client for Tug's `/v1` control API.

use std::error::Error as _;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, UnixStream};
use tokio::time::timeout;
use tug_protocol::{
    Account, AccountList, AccountRemoved, AddAccount, AddedRule, AdviceDeclineReply,
    ApiCallRequest, ApiCallResponse, CallbackLogin, CallbackLoginRequest, CallbackLogoutReply,
    CallbackStatus, CallbackSyncReply, CheckRoutingReply, CheckRoutingRequest,
    ClearModelHoldRequest, ClientsUsage, Cordoned, DrainReply, Launch, LaunchEnd, NewLaunch,
    NewRule, NewSignIn, PastedCode, ProbeStatus, Problem, QuotaSummary, Released, RenameAccount,
    ReplaceCredential, ReservationList, ResetReadReply, ResetReadRequest, ResetRedeemReply,
    ResetRedeemRequest, ResetsSnapshot, RoutePreviewList, Rule, RuleList, RulesChanged,
    ServerState, SessionAdvice, SessionDetail, SessionList, SessionTimeline, SetAccountRouting,
    Settings, SettingsChanged, SettingsPatch, SignIn, SignInStarted, SocketPathTooLong,
    StopHookAction, Switched, SxBalance, UnpinRequest, UnreserveRequest, UsageGroupBy,
    UsageSummary, UsageWindow, WarmupStatus,
};

use crate::error::Error;

/// Connection timeout before reporting [`Error::NotRunning`]. A local server
/// accepts immediately, so a stopped server delays a launch by at most this.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(600);
/// Default end-to-end exchange timeout once connected (request send plus
/// complete response body, or response headers for [`Client::events`]).
pub(crate) const DEFAULT_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum exchange timeout for `POST /v1/probe` and reset read/redeem calls,
/// which wait on upstream requests and optional HTTP 401 token refreshes.
const PROBE_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(45);
/// Minimum exchange timeout for `POST /v1/warmup`, which runs sequential
/// one-shot warm-up runs across eligible accounts.
const WARMUP_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(300);
/// Minimum exchange timeout for `POST /v1/api`, allowing an optional OAuth
/// token refresh plus a 60-second upstream call.
const API_CALL_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(75);
/// Minimum exchange timeout for `/v1/callback*` routes that reach
/// `callback.net` (45-second upstream timeout plus local persistence).
const CALLBACK_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);
/// Default maximum response body size in bytes (16 MiB).
pub(crate) const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum response body size for `POST /v1/api` (24 MiB, accommodating a
/// 16 MiB upstream body after JSON string escaping plus response metadata).
const MAX_API_CALL_REPLY_BYTES: usize = 24 * 1024 * 1024;
const APPLICATION_JSON: &str = "application/json";

/// Bearer API key held by a TCP [`Client`]. Prints `[redacted]` in `Debug`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RedactedKey(String);

impl fmt::Debug for RedactedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Target transport used by [`Client`]: local Unix socket or TCP listener.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Transport {
    Unix(PathBuf),
    Tcp {
        addr: SocketAddr,
        api_key: Option<RedactedKey>,
    },
}

/// Connected client transport stream (Unix socket or TCP).
pub(crate) enum TransportStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportStream::Unix(s) => Pin::new(s).poll_read(cx, buf),
            TransportStream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TransportStream::Unix(s) => Pin::new(s).poll_write(cx, buf),
            TransportStream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportStream::Unix(s) => Pin::new(s).poll_flush(cx),
            TransportStream::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportStream::Unix(s) => Pin::new(s).poll_shutdown(cx),
            TransportStream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Typed client for Tug's `/v1` control API over a Unix socket or TCP listener.
///
/// Stateless and cheap to clone: no persistent socket is held open between
/// calls. Each request opens a connection, sends one HTTP/1.1 request, and
/// reads the complete response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Client {
    transport: Transport,
    answer_within: Duration,
}

impl Client {
    /// Creates a client targeting the local Unix socket at `socket` (usually
    /// [`SOCKET_NAME`](crate::SOCKET_NAME) in the state directory).
    ///
    /// No connection is opened until a method is awaited.
    #[must_use]
    pub fn new(socket: impl Into<PathBuf>) -> Client {
        Client {
            transport: Transport::Unix(socket.into()),
            answer_within: DEFAULT_EXCHANGE_TIMEOUT,
        }
    }

    /// Creates a Unix-socket client with a custom exchange timeout (for fast
    /// callers such as `tug statusline`).
    #[must_use]
    pub fn with_timeout(socket: impl Into<PathBuf>, answer_within: Duration) -> Client {
        Client {
            transport: Transport::Unix(socket.into()),
            answer_within,
        }
    }

    /// Creates a client targeting an optional TCP control API listener,
    /// sending `Authorization: Bearer <key>` on every request when `api_key`
    /// is non-empty.
    #[must_use]
    pub fn tcp(addr: SocketAddr, api_key: Option<String>) -> Client {
        Client::tcp_with_timeout(addr, api_key, DEFAULT_EXCHANGE_TIMEOUT)
    }

    /// Creates a TCP control API client with an explicit per-exchange timeout.
    #[must_use]
    pub fn tcp_with_timeout(
        addr: SocketAddr,
        api_key: Option<String>,
        answer_within: Duration,
    ) -> Client {
        Client {
            transport: Transport::Tcp {
                addr,
                api_key: api_key.filter(|k| !k.is_empty()).map(RedactedKey),
            },
            answer_within,
        }
    }

    /// Returns the Unix socket path, or an empty path when using TCP transport.
    #[must_use]
    pub fn socket(&self) -> &Path {
        match &self.transport {
            Transport::Unix(path) => path.as_path(),
            Transport::Tcp { .. } => Path::new(""),
        }
    }

    /// Returns the target TCP socket address when using TCP transport, or
    /// `None` for Unix-socket clients.
    #[must_use]
    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        match &self.transport {
            Transport::Unix(_) => None,
            Transport::Tcp { addr, .. } => Some(*addr),
        }
    }

    /// Returns the HTTP `Host` header value for the active transport.
    pub(crate) fn host_header(&self) -> String {
        match &self.transport {
            Transport::Unix(_) => "localhost".to_owned(),
            Transport::Tcp { addr, .. } => addr.to_string(),
        }
    }

    /// Builds the optional `Authorization: Bearer <key>` header for TCP calls.
    pub(crate) fn auth_header(&self) -> Result<Option<HeaderValue>, Error> {
        match &self.transport {
            Transport::Unix(_) | Transport::Tcp { api_key: None, .. } => Ok(None),
            Transport::Tcp {
                api_key: Some(key), ..
            } => {
                let value = HeaderValue::from_str(&format!("Bearer {}", key.0)).map_err(|_| {
                    Error::Protocol("the API key cannot be sent in an HTTP header".to_owned())
                })?;
                Ok(Some(value))
            }
        }
    }

    /// Fetches the server state and proxy connection details (`GET /v1/server`).
    ///
    /// # Errors
    ///
    /// Returns:
    /// - [`Error::NotRunning`] if nothing accepts on the socket within 600 ms.
    /// - [`Error::NoAnswer`] if the exchange times out or the server closes
    ///   the connection without replying.
    /// - [`Error::Refused`] if the server replies with a structured [`Problem`].
    /// - [`Error::Protocol`] if the reply violates HTTP/1.1, media type, JSON
    ///   schema, or body size limits.
    /// - [`Error::SocketPathTooLong`] if the Unix socket path exceeds the
    ///   platform limit.
    /// - [`Error::Io`] for other transport I/O errors.
    ///
    /// All other methods on [`Client`] return the same base error variants.
    pub async fn server(&self) -> Result<ServerState, Error> {
        self.get("/v1/server").await
    }

    /// Enters graceful proxy drain mode (`POST /v1/server/drain`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn drain(&self) -> Result<DrainReply, Error> {
        self.post_empty("/v1/server/drain").await
    }

    /// Cancels graceful proxy drain mode (`POST /v1/server/undrain`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn undrain(&self) -> Result<DrainReply, Error> {
        self.post_empty("/v1/server/undrain").await
    }

    /// Fetches per-client-key usage, custom dimensions, and active weekly USD
    /// spending limits (`GET /v1/clients`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn clients_usage(&self) -> Result<ClientsUsage, Error> {
        self.get("/v1/clients").await
    }

    /// Lists every pooled account in pool order (`GET /v1/accounts`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn accounts(&self) -> Result<AccountList, Error> {
        self.get("/v1/accounts").await
    }

    /// Registers an account with existing credentials without making upstream
    /// network calls (`POST /v1/accounts`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_name`, `invalid_credential`, `name_taken`, `account_exists`,
    /// `api_key_provider_unsupported`, `invalid_routing`, and `not_saved`.
    pub async fn add_account(&self, new: &AddAccount) -> Result<Account, Error> {
        self.post_created("/v1/accounts", new).await
    }

    /// Rotates an API-key account's key in place and clears error, 401
    /// cooldown, and billing holds (`PUT /v1/accounts/{account}/credential`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_credential`, `unknown_account`, `not_api_key_account`,
    /// `not_saved`, and `stopping`.
    pub async fn replace_credential(
        &self,
        account: u64,
        credential: &ReplaceCredential,
    ) -> Result<Account, Error> {
        let path = format!("/v1/accounts/{account}/credential");
        self.send_body(Method::PUT, path, credential).await
    }

    /// Sets or clears `accounts.<name>.routing` in `config.toml` and evicts
    /// the account's connection pool (`PUT /v1/accounts/{account}/routing`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_routing`, `unknown_account`, `config_invalid`,
    /// `config_changed`, `config_locked`, `config_not_written`, and
    /// `stopping`.
    pub async fn set_account_routing(
        &self,
        account: u64,
        routing: &SetAccountRouting,
    ) -> Result<Account, Error> {
        let path = format!("/v1/accounts/{account}/routing");
        self.send_body(Method::PUT, path, routing).await
    }

    /// Tests a routing proxy URL by opening a tunnel (and TLS handshake for
    /// `https` upstreams) without sending an HTTP request
    /// (`POST /v1/routing/check`).
    ///
    /// Enforces a minimum 25-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses invalid or
    /// self-pointing proxy URLs with `invalid_routing`.
    pub async fn check_routing(
        &self,
        request: &CheckRoutingRequest,
    ) -> Result<CheckRoutingReply, Error> {
        let body = Some(encode_json(request)?);
        self.send_ok_within(
            Method::POST,
            "/v1/routing/check",
            body,
            Duration::from_secs(25),
        )
        .await
    }

    /// Reads the live `sx.org` account balance and remaining traffic when
    /// configured (`GET /v1/sx/balance`).
    ///
    /// Enforces a minimum 20-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn sx_balance(&self) -> Result<SxBalance, Error> {
        self.send_ok_within(Method::GET, "/v1/sx/balance", None, Duration::from_secs(20))
            .await
    }

    /// Sends one authenticated HTTP request to a provider API using a pooled
    /// account's stored credential (`POST /v1/api`).
    ///
    /// Enforces a minimum 75-second exchange deadline and a 24 MiB response cap.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_api_target`, `unknown_account`, `provider_mismatch`,
    /// `upstream_failed`, and `stopping`.
    pub async fn call_api(&self, request: &ApiCallRequest) -> Result<ApiCallResponse, Error> {
        let route = Route::new(Method::POST, "/v1/api".to_owned(), StatusCode::OK);
        let body = Some(encode_json(request)?);
        self.send_route(
            route,
            body,
            API_CALL_EXCHANGE_TIMEOUT,
            MAX_API_CALL_REPLY_BYTES,
        )
        .await
    }

    /// Reads current `callback.net` sign-in and sync status (`GET /v1/callback`).
    ///
    /// Enforces a minimum 60-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn callback_status(&self) -> Result<CallbackStatus, Error> {
        self.send_ok_within(Method::GET, "/v1/callback", None, CALLBACK_EXCHANGE_TIMEOUT)
            .await
    }

    /// Starts a server-owned poll-token sign-in with `callback.net`, or
    /// returns `already_signed_in` if `force` is `false`
    /// (`POST /v1/callback/login`).
    ///
    /// Enforces a minimum 60-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `too_many_sign_ins`, `callback_error`, and `stopping`.
    pub async fn callback_login(&self, force: bool) -> Result<CallbackLogin, Error> {
        let body = Some(encode_json(&CallbackLoginRequest { force })?);
        self.send_ok_within(
            Method::POST,
            "/v1/callback/login",
            body,
            CALLBACK_EXCHANGE_TIMEOUT,
        )
        .await
    }

    /// Reads the state of one `callback.net` poll-token sign-in
    /// (`GET /v1/callback/login/{id}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses unknown IDs with
    /// `unknown_callback_login`.
    pub async fn callback_login_status(&self, id: u64) -> Result<CallbackLogin, Error> {
        self.get(format!("/v1/callback/login/{id}")).await
    }

    /// Cancels a waiting `callback.net` poll-token sign-in
    /// (`DELETE /v1/callback/login/{id}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_callback_login` and `sign_in_not_waiting`.
    pub async fn callback_login_cancel(&self, id: u64) -> Result<(), Error> {
        self.send_no_content(Method::DELETE, format!("/v1/callback/login/{id}"), None)
            .await
    }

    /// Runs one token reconciliation pass against `callback.net`
    /// (`POST /v1/callback/sync`).
    ///
    /// Enforces a minimum 60-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses upstream failures
    /// with `callback_error`.
    pub async fn callback_sync(&self) -> Result<CallbackSyncReply, Error> {
        self.send_ok_within(
            Method::POST,
            "/v1/callback/sync",
            None,
            CALLBACK_EXCHANGE_TIMEOUT,
        )
        .await
    }

    /// Revokes the `callback.net` session token and clears local sync state
    /// (`POST /v1/callback/logout`).
    ///
    /// Enforces a minimum 60-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses persistence
    /// failures with `not_saved`.
    pub async fn callback_logout(&self) -> Result<CallbackLogoutReply, Error> {
        self.send_ok_within(
            Method::POST,
            "/v1/callback/logout",
            None,
            CALLBACK_EXCHANGE_TIMEOUT,
        )
        .await
    }

    /// Registers a coding-agent launch and returns its ID and one-time launch
    /// token (`POST /v1/launches`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_profile`, `invalid_rule`, `unknown_account`,
    /// `account_cordoned`, `rule_overlap`, `incompatible_rule`, and `not_saved`.
    pub async fn register_launch(&self, new: &NewLaunch) -> Result<Launch, Error> {
        self.post_created("/v1/launches", new).await
    }

    /// Reports how a registered launch process exited
    /// (`POST /v1/launches/{launch}/end`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_launch` and `not_saved`.
    pub async fn end_launch(&self, launch: u64, end: &LaunchEnd) -> Result<(), Error> {
        let path = format!("/v1/launches/{launch}/end");
        self.send_no_content(Method::POST, path, Some(encode_json(end)?))
            .await
    }

    /// Re-enables an account for rotation and clears any error or billing
    /// cooldown (`POST /v1/accounts/{account}/enable`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_account`, `not_saved`, and `stopping`.
    pub async fn enable_account(&self, account: u64) -> Result<Account, Error> {
        self.post_empty(format!("/v1/accounts/{account}/enable"))
            .await
    }

    /// Disables an account and removes it from rotation
    /// (`POST /v1/accounts/{account}/disable`).
    ///
    /// # Errors
    ///
    /// Same errors as [`Client::enable_account`].
    pub async fn disable_account(&self, account: u64) -> Result<Account, Error> {
        self.post_empty(format!("/v1/accounts/{account}/disable"))
            .await
    }

    /// Renames an account in both the pool and `config.toml`
    /// (`POST /v1/accounts/{account}/rename`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_name`, `unknown_account`, `name_taken`, `config_invalid`,
    /// `config_locked`, `config_not_written`, `config_table_exists`,
    /// `not_saved`, and `stopping`.
    pub async fn rename_account(
        &self,
        account: u64,
        rename: &RenameAccount,
    ) -> Result<Account, Error> {
        let path = format!("/v1/accounts/{account}/rename");
        self.send_body(Method::POST, path, rename).await
    }

    /// Removes an account and its stored credential (`DELETE /v1/accounts/{account}`).
    ///
    /// The returned [`AccountRemoved::table_left`] indicates whether the
    /// account's `[accounts.<name>]` table remained in `config.toml`.
    ///
    /// # Errors
    ///
    /// Same errors as [`Client::enable_account`].
    pub async fn remove_account(&self, account: u64) -> Result<AccountRemoved, Error> {
        let path = format!("/v1/accounts/{account}");
        self.send_ok_within(Method::DELETE, path, None, self.answer_within)
            .await
    }

    /// Sets an account as its provider's current default account
    /// (`POST /v1/accounts/{account}/switch`).
    ///
    /// The switch is recorded regardless of account health. Check
    /// [`Switched::eligible`] to see whether traffic will actually route to it.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_account` and `stopping`.
    pub async fn switch_account(&self, account: u64) -> Result<Switched, Error> {
        self.post_empty(format!("/v1/accounts/{account}/switch"))
            .await
    }

    /// Lists live sessions tracked in memory, optionally filtered to sessions
    /// with placements on `account` (`GET /v1/sessions`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses an unrecognized
    /// filter ID with `unknown_account`.
    pub async fn sessions(&self, account: Option<u64>) -> Result<SessionList, Error> {
        let path = match account {
            Some(account) => format!("/v1/sessions?account={account}"),
            None => "/v1/sessions".to_owned(),
        };
        self.get(path).await
    }

    /// Fetches per-account and weighted pool-wide quota summaries
    /// (`GET /v1/quota`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn quota(&self) -> Result<QuotaSummary, Error> {
        self.get("/v1/quota").await
    }

    /// Fetches active settings and config file metadata (`GET /v1/settings`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn settings(&self) -> Result<Settings, Error> {
        self.get("/v1/settings").await
    }

    /// Applies one to eight edits to `config.toml` atomically and reloads the
    /// result (`PATCH /v1/settings`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_setting`, `unknown_account`, `config_invalid`,
    /// `config_changed`, `config_locked`, `config_not_written`, and `stopping`.
    /// On `config_locked`, another process holds the lock file and callers may
    /// retry.
    pub async fn edit_settings(&self, patch: &SettingsPatch) -> Result<SettingsChanged, Error> {
        self.send_body(Method::PATCH, "/v1/settings", patch).await
    }

    /// Reloads `config.toml` from disk and applies reloadable settings
    /// (`POST /v1/server/reload`).
    ///
    /// Check [`SettingsFile::restart_needed`](tug_protocol::SettingsFile::restart_needed)
    /// for keys that require a server restart.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses an invalid file
    /// with `config_invalid` (keeping prior settings active) and returns
    /// `stopping` during shutdown.
    pub async fn reload(&self) -> Result<Settings, Error> {
        self.post_empty("/v1/server/reload").await
    }

    /// Starts an interactive or credential-import OAuth sign-in
    /// (`POST /v1/logins`).
    ///
    /// For browser and paste flows, authorization URLs are returned once inside
    /// [`SignInStarted`].
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_name`, `invalid_credential`, `too_many_sign_ins`,
    /// `invalid_routing`, `internal`, and `stopping`.
    pub async fn start_sign_in(&self, new: &NewSignIn) -> Result<SignInStarted, Error> {
        self.post_created("/v1/logins", new).await
    }

    /// Reads the current status of a sign-in flow (`GET /v1/logins/{sign_in}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses unknown or
    /// expired IDs with `unknown_sign_in`.
    pub async fn sign_in(&self, sign_in: u64) -> Result<SignIn, Error> {
        self.get(format!("/v1/logins/{sign_in}")).await
    }

    /// Submits a pasted authorization code or callback URL to a waiting
    /// sign-in (`POST /v1/logins/{sign_in}/code`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_sign_in`, `sign_in_not_waiting`, and `paste_refused` (whose
    /// `detail` explains the rejection while keeping the sign-in waiting).
    pub async fn submit_code(&self, sign_in: u64, code: &PastedCode) -> Result<SignIn, Error> {
        let path = format!("/v1/logins/{sign_in}/code");
        self.send_body(Method::POST, path, code).await
    }

    /// Cancels a waiting sign-in (`DELETE /v1/logins/{sign_in}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_sign_in` and `sign_in_not_waiting`.
    pub async fn cancel_sign_in(&self, sign_in: u64) -> Result<(), Error> {
        self.send_no_content(Method::DELETE, format!("/v1/logins/{sign_in}"), None)
            .await
    }

    /// Cordons an account so existing conversations continue while no new
    /// sessions or pins are admitted (`POST /v1/accounts/{account}/cordon`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_account`, `not_saved`, and `stopping`.
    pub async fn cordon_account(&self, account: u64) -> Result<Cordoned, Error> {
        self.post_empty(format!("/v1/accounts/{account}/cordon"))
            .await
    }

    /// Returns a cordoned account to normal rotation
    /// (`POST /v1/accounts/{account}/uncordon`).
    ///
    /// # Errors
    ///
    /// Same errors as [`Client::cordon_account`].
    pub async fn uncordon_account(&self, account: u64) -> Result<Cordoned, Error> {
        self.post_empty(format!("/v1/accounts/{account}/uncordon"))
            .await
    }

    /// Releases conversation placements currently pinned to an account
    /// (`POST /v1/accounts/{account}/release`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_account` and `stopping`.
    pub async fn release_account(&self, account: u64) -> Result<Released, Error> {
        self.post_empty(format!("/v1/accounts/{account}/release"))
            .await
    }

    /// Lists all active rules across sessions, launches, profiles, and
    /// standing config entries (`GET /v1/rules`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn rules(&self) -> Result<RuleList, Error> {
        self.get("/v1/rules").await
    }

    /// Fetches one active rule by ID (`GET /v1/rules/{id}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_rule` and `unknown_rule`.
    pub async fn rule(&self, id: &str) -> Result<Rule, Error> {
        self.get(format!("/v1/rules/{}", encode_segment(id))).await
    }

    /// Creates a persisted session or launch routing rule (`POST /v1/rules`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_rule`, `unknown_account`, `unknown_launch`,
    /// `account_cordoned`, `rule_overlap`, `incompatible_rule`, `not_saved`,
    /// and `stopping`.
    pub async fn add_rule(&self, new: &NewRule) -> Result<AddedRule, Error> {
        self.post_created("/v1/rules", new).await
    }

    /// Removes a persisted rule by ID (`DELETE /v1/rules/{id}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_rule`, `unknown_rule`, `incompatible_rule`, `not_saved`, and
    /// `stopping`.
    pub async fn remove_rule(&self, id: &str) -> Result<(), Error> {
        let path = format!("/v1/rules/{}", encode_segment(id));
        self.send_no_content(Method::DELETE, path, None).await
    }

    /// Removes account pins on a session while preserving any reservations or
    /// model holds on the same rule (`POST /v1/rules/unpin`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn unpin(&self, request: &UnpinRequest) -> Result<RulesChanged, Error> {
        self.send_body(Method::POST, "/v1/rules/unpin", request)
            .await
    }

    /// Removes reservations on an account while preserving any pins on the
    /// same rule (`POST /v1/rules/unreserve`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn unreserve(&self, request: &UnreserveRequest) -> Result<RulesChanged, Error> {
        self.send_body(Method::POST, "/v1/rules/unreserve", request)
            .await
    }

    /// Clears a session's model hold while keeping standing `never` rules
    /// intact (`POST /v1/rules/clear-model-hold`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn clear_model_hold(
        &self,
        request: &ClearModelHoldRequest,
    ) -> Result<RulesChanged, Error> {
        self.send_body(Method::POST, "/v1/rules/clear-model-hold", request)
            .await
    }

    /// Lists all active reservations across the pool (`GET /v1/reservations`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn reservations(&self) -> Result<ReservationList, Error> {
        self.get("/v1/reservations").await
    }

    /// Fetches standing routes and auto-detected model families with live
    /// targets and per-account eligibility (`GET /v1/routes/preview`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn routes_preview(&self) -> Result<RoutePreviewList, Error> {
        self.get("/v1/routes/preview").await
    }

    /// Fetches combined live and persisted detail for one session, including
    /// active rules, usage totals, and last decision (`GET /v1/sessions/{id}`).
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `invalid_rule` and `unknown_session`.
    pub async fn session_detail(&self, id: &str) -> Result<SessionDetail, Error> {
        self.get(format!("/v1/sessions/{}", encode_segment(id)))
            .await
    }

    /// Fetches a cursor-paged decision trail for one session, ordered newest
    /// first (`GET /v1/sessions/{id}/timeline`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn session_timeline(
        &self,
        id: &str,
        before: Option<i64>,
        limit: Option<usize>,
    ) -> Result<SessionTimeline, Error> {
        let mut params = Vec::new();
        if let Some(before) = before {
            params.push(format!("before={before}"));
        }
        if let Some(limit) = limit {
            params.push(format!("limit={limit}"));
        }
        let encoded = encode_segment(id);
        let path = if params.is_empty() {
            format!("/v1/sessions/{encoded}/timeline")
        } else {
            format!("/v1/sessions/{encoded}/timeline?{}", params.join("&"))
        };
        self.get(path).await
    }

    /// Fetches persisted usage totals and grouped breakdowns (`GET /v1/usage`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn usage(
        &self,
        by: UsageGroupBy,
        window: UsageWindow,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<UsageSummary, Error> {
        let mut params = vec![
            format!("by={}", by.as_str()),
            format!("window={}", window.as_str()),
        ];
        if let Some(cursor) = cursor {
            params.push(format!("cursor={cursor}"));
        }
        if let Some(limit) = limit {
            params.push(format!("limit={limit}"));
        }
        self.get(format!("/v1/usage?{}", params.join("&"))).await
    }

    /// Runs one zero-spend quota probe cycle across eligible accounts and
    /// returns the updated prober status (`POST /v1/probe`).
    ///
    /// Enforces a minimum 45-second exchange deadline because upstream usage
    /// requests and optional HTTP 401 token refreshes can exceed the default
    /// 5-second timeout.
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn probe(&self) -> Result<ProbeStatus, Error> {
        self.send_ok_within(Method::POST, "/v1/probe", None, PROBE_EXCHANGE_TIMEOUT)
            .await
    }

    /// Fetches keep-warm scheduler status and per-account states without
    /// starting a sweep (`GET /v1/warmup`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn warmup_status(&self) -> Result<WarmupStatus, Error> {
        self.get("/v1/warmup").await
    }

    /// Runs one sequential keep-warm sweep across eligible idle subscription
    /// accounts (`POST /v1/warmup`).
    ///
    /// Enforces a minimum 300-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn warmup_now(&self) -> Result<WarmupStatus, Error> {
        self.send_ok_within(Method::POST, "/v1/warmup", None, WARMUP_EXCHANGE_TIMEOUT)
            .await
    }

    /// Fetches a read-only snapshot of cached reset grants, fleet holds, and
    /// Codex auto-redeem standing (`GET /v1/resets`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn resets(&self) -> Result<ResetsSnapshot, Error> {
        self.get("/v1/resets").await
    }

    /// Queries live banked reset grants or credits for one account, respecting
    /// the 2-minute floor and upstream `Retry-After` (`POST /v1/resets/read`).
    ///
    /// Enforces a minimum 45-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refuses unknown IDs with
    /// `unknown_account`.
    pub async fn resets_read(&self, account: u64) -> Result<ResetReadReply, Error> {
        let body = Some(encode_json(&ResetReadRequest { account })?);
        self.send_ok_within(
            Method::POST,
            "/v1/resets/read",
            body,
            PROBE_EXCHANGE_TIMEOUT,
        )
        .await
    }

    /// Manually redeems one banked reset grant or Codex reset credit
    /// (`POST /v1/resets/redeem`).
    ///
    /// Enforces a minimum 45-second exchange deadline.
    ///
    /// # Errors
    ///
    /// Same base errors as [`Client::server`]. Server refusals include
    /// `unknown_account`, `reset_held`, `reset_declined`, and `reset_uncertain`.
    pub async fn resets_redeem(
        &self,
        account: u64,
        grant_id: &str,
        force: bool,
    ) -> Result<ResetRedeemReply, Error> {
        let body = encode_json(&ResetRedeemRequest {
            account,
            grant_id: grant_id.to_owned(),
            force,
        })?;
        self.send_ok_within(
            Method::POST,
            "/v1/resets/redeem",
            Some(body),
            PROBE_EXCHANGE_TIMEOUT,
        )
        .await
    }

    /// Evaluates session move advice for `id` (`GET /v1/sessions/{id}/advice`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn session_advice(&self, id: &str) -> Result<SessionAdvice, Error> {
        self.get(format!("/v1/sessions/{}/advice", encode_segment(id)))
            .await
    }

    /// Declines move advice for `id`, starting the configured decline cooldown
    /// (`POST /v1/sessions/{id}/advice/decline`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn decline_session_advice(&self, id: &str) -> Result<AdviceDeclineReply, Error> {
        self.post_empty(format!(
            "/v1/sessions/{}/advice/decline",
            encode_segment(id)
        ))
        .await
    }

    /// Evaluates one Claude Code Stop-hook turn for `id` using persisted
    /// once-only notice state (`POST /v1/sessions/{id}/advice/stop-hook`).
    ///
    /// # Errors
    ///
    /// Same transport and protocol errors as [`Client::server`].
    pub async fn stop_hook(&self, id: &str) -> Result<StopHookAction, Error> {
        self.post_empty(format!(
            "/v1/sessions/{}/advice/stop-hook",
            encode_segment(id)
        ))
        .await
    }

    async fn get<T: DeserializeOwned>(&self, path: impl Into<String>) -> Result<T, Error> {
        self.send_ok_within(Method::GET, path, None, self.answer_within)
            .await
    }

    async fn post_empty<T: DeserializeOwned>(&self, path: impl Into<String>) -> Result<T, Error> {
        self.send_ok_within(Method::POST, path, None, self.answer_within)
            .await
    }

    async fn post_created<B: Serialize, T: DeserializeOwned>(
        &self,
        path: impl Into<String>,
        body: &B,
    ) -> Result<T, Error> {
        let route = Route::new(Method::POST, path.into(), StatusCode::CREATED);
        self.send_route(
            route,
            Some(encode_json(body)?),
            self.answer_within,
            MAX_REPLY_BYTES,
        )
        .await
    }

    async fn send_body<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: impl Into<String>,
        body: &B,
    ) -> Result<T, Error> {
        self.send_ok_within(method, path, Some(encode_json(body)?), self.answer_within)
            .await
    }

    async fn send_ok_within<T: DeserializeOwned>(
        &self,
        method: Method,
        path: impl Into<String>,
        body: Option<Vec<u8>>,
        min_timeout: Duration,
    ) -> Result<T, Error> {
        let route = Route::new(method, path.into(), StatusCode::OK);
        self.send_route(route, body, min_timeout, MAX_REPLY_BYTES)
            .await
    }

    async fn send_route<T: DeserializeOwned>(
        &self,
        route: Route,
        body: Option<Vec<u8>>,
        min_timeout: Duration,
        max_bytes: usize,
    ) -> Result<T, Error> {
        let within = self.answer_within.max(min_timeout);
        let reply = self
            .send_raw_with_limits(&route, body, within, max_bytes)
            .await?;
        route.decode_json(&reply)
    }

    async fn send_no_content(
        &self,
        method: Method,
        path: impl Into<String>,
        body: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let route = Route::new(method, path.into(), StatusCode::NO_CONTENT);
        self.send_raw_with_limits(&route, body, self.answer_within, MAX_REPLY_BYTES)
            .await
            .map(drop)
    }

    async fn send_raw_with_limits(
        &self,
        route: &Route,
        body: Option<Vec<u8>>,
        within: Duration,
        max_bytes: usize,
    ) -> Result<Bytes, Error> {
        let stream = self.connect().await?;
        let request = route.request(body, &self.host_header(), self.auth_header()?)?;
        let (status, reply) = timeout(within, exchange_limited(stream, request, max_bytes))
            .await
            .map_err(|_| Error::NoAnswer)??;
        route.expect_status(status, reply)
    }

    /// Opens a fresh Unix-socket or TCP transport stream to the control API.
    pub(crate) async fn connect(&self) -> Result<TransportStream, Error> {
        let connect_limit = CONNECT_TIMEOUT.min(self.answer_within);
        match &self.transport {
            Transport::Unix(socket) => {
                // Check before connect so oversized paths report a clear error
                // instead of the OS "path must be shorter than SUN_LEN".
                SocketPathTooLong::check(socket).map_err(Error::SocketPathTooLong)?;
                match timeout(connect_limit, UnixStream::connect(socket)).await {
                    Ok(Ok(stream)) => Ok(TransportStream::Unix(stream)),
                    Ok(Err(error))
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        Err(Error::NotRunning)
                    }
                    Ok(Err(error)) => Err(Error::Io(error)),
                    Err(_) => Err(Error::NotRunning),
                }
            }
            Transport::Tcp { addr, .. } => {
                match timeout(connect_limit, TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nodelay(true);
                        Ok(TransportStream::Tcp(stream))
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        Err(Error::NotRunning)
                    }
                    Ok(Err(error)) => Err(Error::Io(error)),
                    Err(_) => Err(Error::NotRunning),
                }
            }
        }
    }
}

/// Percent-encodes one URI path segment (RFC 3986 unreserved characters plus
/// `:`, encoding `.`/`..` dot-segments and all delimiters, control bytes, and
/// non-ASCII bytes) so caller-supplied IDs cannot inject path separators.
fn encode_segment(raw: &str) -> String {
    use std::fmt::Write as _;
    if raw == "." {
        return "%2E".to_owned();
    }
    if raw == ".." {
        return "%2E%2E".to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn encode_json<T: Serialize>(body: &T) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(body)
        .map_err(|_| Error::Protocol("the request could not be written as JSON".to_owned()))
}

/// Sends `request` over `stream` and collects the full response body up to
/// `max_bytes`, driving the HTTP/1.1 connection inline so no background task
/// outlives the call.
async fn exchange_limited(
    stream: TransportStream,
    request: Request<Full<Bytes>>,
    max_bytes: usize,
) -> Result<(StatusCode, Bytes), Error> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(map_hyper_error)?;
    let answer = async move {
        let response = sender
            .send_request(request)
            .await
            .map_err(map_pre_response_error)?;
        let status = response.status();
        let body = Limited::new(response.into_body(), max_bytes)
            .collect()
            .await
            .map_err(|err| map_body_error_with_limit(err, max_bytes))?;
        Ok((status, body.to_bytes()))
    };
    tokio::pin!(answer, connection);
    tokio::select! {
        result = &mut answer => result,
        // If the connection finishes first, its result surfaces immediately
        // when awaiting `answer`.
        _ = &mut connection => answer.await,
    }
}

/// Maps a hyper error occurring before response headers arrive.
///
/// Closing a socket without writing a response produces an incomplete-message
/// error on macOS and `ECONNRESET` on Linux when unread bytes remain. Both map
/// to [`Error::NoAnswer`]. A reset after response headers arrive stays
/// [`Error::Io`].
pub(crate) fn map_pre_response_error(error: hyper::Error) -> Error {
    if io_error_source(&error).map(io::Error::kind) == Some(io::ErrorKind::ConnectionReset) {
        return Error::NoAnswer;
    }
    map_hyper_error(error)
}

fn io_error_source(error: &hyper::Error) -> Option<&io::Error> {
    error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
}

pub(crate) fn map_hyper_error(error: hyper::Error) -> Error {
    if error.is_incomplete_message() || error.is_canceled() || error.is_closed() {
        return Error::NoAnswer;
    }
    if error.is_parse() || error.is_parse_status() {
        return Error::Protocol("the reply is not HTTP/1.1".to_owned());
    }
    match io_error_source(&error) {
        Some(io) => Error::Io(io::Error::new(io.kind(), io.to_string())),
        None => Error::Protocol(format!("the connection failed: {error}")),
    }
}

pub(crate) fn map_body_error(error: Box<dyn std::error::Error + Send + Sync>) -> Error {
    map_body_error_with_limit(error, MAX_REPLY_BYTES)
}

fn map_body_error_with_limit(
    error: Box<dyn std::error::Error + Send + Sync>,
    max_bytes: usize,
) -> Error {
    if error.is::<LengthLimitError>() {
        return Error::Protocol(format!("the reply is over {} MiB", max_bytes >> 20));
    }
    match error.downcast::<hyper::Error>() {
        Ok(error) => map_hyper_error(*error),
        Err(_) => Error::Protocol("the reply's body could not be read".to_owned()),
    }
}

/// Expected HTTP method, URI path, and success status code for one control API
/// route.
pub(crate) struct Route {
    method: Method,
    path: String,
    success: StatusCode,
}

impl Route {
    pub(crate) fn new(method: Method, path: String, success: StatusCode) -> Route {
        Route {
            method,
            path,
            success,
        }
    }

    fn request(
        &self,
        body: Option<Vec<u8>>,
        host: &str,
        auth: Option<HeaderValue>,
    ) -> Result<Request<Full<Bytes>>, Error> {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(self.path.as_str())
            .header(HOST, host)
            .header(ACCEPT, APPLICATION_JSON);
        if let Some(auth) = auth {
            request = request.header(AUTHORIZATION, auth);
        }
        if body.is_some() {
            request = request.header(CONTENT_TYPE, APPLICATION_JSON);
        }
        request
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|_| Error::Protocol(format!("{} could not be written as a request", self)))
    }

    fn expect_status(&self, status: StatusCode, reply: Bytes) -> Result<Bytes, Error> {
        if status == self.success {
            return Ok(reply);
        }
        Err(self.parse_error_response(status, &reply))
    }

    /// Maps a non-success response status to [`Error::Refused`] (when a
    /// [`Problem`] document decodes) or [`Error::Protocol`].
    pub(crate) fn parse_error_response(&self, status: StatusCode, reply: &[u8]) -> Error {
        if status.is_client_error() || status.is_server_error() {
            return match serde_json::from_slice::<Problem>(reply) {
                Ok(problem) => Error::Refused(problem),
                Err(_) => Error::Protocol(format!(
                    "{self} was answered {} with no problem document",
                    status.as_u16()
                )),
            };
        }
        Error::Protocol(format!(
            "{self} was answered {} where the route promises {}",
            status.as_u16(),
            self.success.as_u16()
        ))
    }

    /// Decodes the JSON response body without echoing raw payload text on error.
    fn decode_json<T: DeserializeOwned>(&self, reply: &[u8]) -> Result<T, Error> {
        serde_json::from_slice(reply).map_err(|error| {
            Error::Protocol(format!(
                "the reply to {self} is not what the route promises (line {}, column {})",
                error.line(),
                error.column()
            ))
        })
    }
}

impl std::fmt::Display for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.method, self.path)
    }
}
