//! OAuth sign-in and credential import orchestration.
//!
//! Manages browser PKCE sign-ins, paste-only and long-lived flows, and stored
//! credential imports. Generates PKCE verifiers and state, binds temporary
//! loopback callback listeners, exchanges authorization codes, resolves account
//! identity (via Anthropic's profile endpoint or Codex's `id_token`), and
//! persists upserts through the core mutation queue.

mod adopt;
mod identify;
mod save;
mod target;
mod task;

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tug_config::RoutingUrl;
use tug_domain::{AccountName, AuthKind, Provider, Text, Time};
use tug_providers::{
    AccessToken, Answer, CALLBACK_NOT_FOUND, CODEX_CALLBACK_PATH, CODEX_CALLBACK_PORT,
    CODEX_REDIRECT_URI, Callback, CallbackPage, Cause, CodexAnswer, CodexCallback, CodexPaste,
    CodexSignIn, Paste, Profile, Redirect, RefreshToken, SignIn, Tokens,
};

use crate::core::{Changed, Core};
use crate::error::Error;
use crate::event::Event;
use crate::net::callback::Listener;
use crate::view::AccountView;

pub use adopt::adopted_name;
pub(crate) use identify::Read;
pub(crate) use save::SignInSave;

/// Maximum number of concurrent in-progress sign-ins.
///
/// Allowing four lets a new `tug login` start even if a previously interrupted
/// attempt has not timed out yet.
const MAX_CONCURRENT_SIGN_INS: usize = 4;
/// Wait timeout for browser-callback sign-ins.
const BROWSER_SIGN_IN_TIMEOUT: Duration = Duration::from_secs(120);
/// Wait timeout for paste-only and long-lived sign-ins.
const PASTE_SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// Retention window for completed sign-ins so polling consumers can read the
/// final outcome.
const FINISHED_SIGN_IN_TTL: Duration = Duration::from_secs(10 * 60);

#[cfg(test)]
thread_local! {
    /// Overrides Codex's fixed loopback callback port (`1455`) in unit tests
    /// so parallel tests never contend on one port. `Some(0)` asks the OS for
    /// a free ephemeral port and derives its matching loopback redirect URI.
    pub(crate) static CODEX_PORT_OVERRIDE: std::cell::Cell<Option<u16>> =
        const { std::cell::Cell::new(None) };
}

/// A sign-in's ID. The core mints it as it mints an account's, and never
/// uses one twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SignInId(u64);

impl From<u64> for SignInId {
    fn from(id: u64) -> SignInId {
        SignInId(id)
    }
}

impl From<SignInId> for u64 {
    fn from(id: SignInId) -> u64 {
        id.0
    }
}

impl fmt::Display for SignInId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// How a sign-in ended, as its event says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignInEnd {
    /// The account was added, or its tokens replaced.
    SignedIn,
    /// It failed, and the sign-in's view says why.
    Failed,
    /// Its consumer cancelled it.
    Cancelled,
}

/// How a sign-in or import handles per-account egress routing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SignInRouting {
    /// No `--routing` flag was passed: borrow an existing named account's
    /// routing for token exchange and profile reads without copying it onto a
    /// different identity.
    #[default]
    Keep,
    /// Use this proxy for auth calls and persist it as the account's routing.
    Set(RoutingUrl),
    /// Use fleet egress for auth calls and clear any stored account routing.
    Clear,
}

/// A sign-in to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSignIn {
    /// Which provider this sign-in targets.
    pub provider: Provider,
    /// The name of an account to add. Without one, the account is named
    /// after its profile's email address, else `account-<n>` (or `codex-<n>`).
    /// An account on file keeps its own name.
    pub name: Option<AccountName>,
    /// How the sign-in gets its tokens.
    pub method: Method,
}

/// How a sign-in gets its tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    /// In a browser: the core makes its sign-in link(s) and waits for the
    /// browser's return or a pasted code / redirect URL.
    Browser,
    /// Paste-only OAuth flow (`--token` / remote / headless): no local loopback
    /// listener is bound and the consumer pastes the code or redirect URL.
    Paste,
    /// Anthropic 1-year inference-only OAuth token (`--long-lived`): requests
    /// scope `user:inference` and `expires_in: 31536000`, paste-only with no
    /// loopback listener, skips `/api/oauth/profile`, scrubs any refresh token,
    /// and requires an explicit account name.
    LongLived,
    /// With tokens in hand, as `tug import claude-code` or `tug import codex`
    /// reads them from the client's stored login.
    Tokens(Imported),
}

/// The tokens an import starts with, plus an optional pre-decoded profile
/// (for Codex logins decoded locally from `id_token`). Its `Debug` prints
/// no token or email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    tokens: NewTokens,
    profile: Option<Box<Profile>>,
}

impl Imported {
    /// The tokens: the access token `access`, which expires at
    /// `expires_at`, and the refresh token `refresh`, which lapses at
    /// `refresh_expires_at`, when each is known.
    ///
    /// # Errors
    ///
    /// [`Error::Credential`], naming the token, when a token is empty or not
    /// visible ASCII.
    pub fn new(
        access: &str,
        refresh: Option<&str>,
        expires_at: Time,
        refresh_expires_at: Option<Time>,
    ) -> Result<Imported, Error> {
        let access = AccessToken::new(access).map_err(|_| Error::Credential("access token"))?;
        let refresh = refresh
            .map(RefreshToken::new)
            .transpose()
            .map_err(|_| Error::Credential("refresh token"))?;
        Ok(Imported {
            tokens: NewTokens {
                access,
                refresh,
                expires_at,
                refresh_expires_at,
                long_lived: false,
            },
            profile: None,
        })
    }

    /// Attaches a pre-decoded profile (for example from a Codex `id_token`
    /// JWT in a stored client login).
    #[must_use]
    pub fn with_profile(mut self, profile: Profile) -> Imported {
        self.profile = Some(Box::new(profile));
        self
    }

    /// Attaches Codex identity and plan metadata decoded by a caller importing
    /// a stored Codex login (`tug import codex`).
    ///
    /// # Errors
    ///
    /// [`Error::Credential`] if `codex_account_id` or `codex_user_id` is not a
    /// valid provider identifier.
    pub fn with_codex_identity(
        self,
        codex_account_id: Option<&str>,
        codex_user_id: Option<&str>,
        email: Option<&str>,
        plan_type: Option<&str>,
    ) -> Result<Imported, Error> {
        let account_id = codex_account_id
            .map(tug_providers::AccountUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("codex account ID"))?;
        let user_id = codex_user_id
            .map(tug_providers::AccountUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("codex user ID"))?;
        let email = email.and_then(Text::new);
        let plan = tug_domain::Plan::codex(plan_type.and_then(Text::new));
        let identity = tug_providers::Identity::codex(account_id, user_id);
        Ok(self.with_profile(Profile::from_parts(identity, email, plan)))
    }
}

/// Tokens a sign-in brought: the token endpoint's answer to its code, an
/// import's, or the renewal of an import's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewTokens {
    pub(crate) access: AccessToken,
    pub(crate) refresh: Option<RefreshToken>,
    pub(crate) expires_at: Time,
    pub(crate) refresh_expires_at: Option<Time>,
    pub(crate) long_lived: bool,
}

impl From<&Tokens> for NewTokens {
    fn from(tokens: &Tokens) -> NewTokens {
        NewTokens {
            access: tokens.access().clone(),
            refresh: tokens.refresh().cloned(),
            expires_at: tokens.expires_at(),
            refresh_expires_at: tokens.refresh_expires_at(),
            long_lived: false,
        }
    }
}

/// A sign-in just started: its ID, its links, and how it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct Started {
    /// Its ID.
    pub id: SignInId,
    /// The links of a browser sign-in, given here once. `None` for an
    /// import.
    pub links: Option<Links>,
    /// How it stands.
    pub view: SignInView,
}

/// The links of a browser sign-in, on one challenge and one state. Whoever
/// holds one while the sign-in waits can finish it as another account, so its
/// `Debug` prints `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
pub struct Links {
    manual: String,
    browser: Option<String>,
}

impl Links {
    /// Authorization URL that works from any device.
    ///
    /// For Anthropic the callback page displays a code to paste. For Codex the
    /// user pastes the browser's final redirect URL.
    #[must_use]
    pub fn manual(&self) -> &str {
        &self.manual
    }

    /// The link for a browser on this machine, which comes back to the
    /// core's listener (`None` when Codex port 1455 was already in use and
    /// the flow fell back to redirect-URL paste).
    #[must_use]
    pub fn browser(&self) -> Option<&str> {
        self.browser.as_deref()
    }
}

impl fmt::Debug for Links {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Links([redacted])")
    }
}

/// How a sign-in stands.
#[derive(Debug, Clone, PartialEq)]
pub struct SignInView {
    /// Its ID.
    pub id: SignInId,
    /// Whether an import renewed the tokens it was given, which signs
    /// Claude Code out.
    pub renewed: bool,
    /// Where it is.
    pub stage: Stage,
}

/// Where a sign-in is.
#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    /// It waits for the browser's return or a pasted code.
    Waiting {
        /// When it gives up.
        gives_up_at: Time,
    },
    /// An answer came, and the core is at work on it.
    Finishing(SignInStep),
    /// The account is saved.
    SignedIn(Box<SignedIn>),
    /// It failed, and nothing was saved.
    Failed(Failure),
    /// Its consumer cancelled it.
    Cancelled,
}

/// The step a sign-in that has its answer is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignInStep {
    /// The code is being exchanged for tokens.
    Exchanging,
    /// The profile is being read, and an import's tokens renewed when they
    /// need it.
    Identifying,
    /// The account is being saved.
    Saving,
}

/// A sign-in that saved its account.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedIn {
    /// The account, as it stood once saved.
    pub account: AccountView,
    /// Whether it was added. An account on file that took the new tokens
    /// keeps its name and its ID.
    pub added: bool,
    /// Why the account was saved without reading its profile: a name was
    /// given, or an import had renewed its tokens, and the profile could not
    /// be read or named nobody.
    pub unidentified: Option<Text>,
}

/// Why a sign-in failed. Nothing of the token endpoint's reply is kept but its
/// status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nobody answered within two minutes.
    TimedOut,
    /// The provider sent the browser back with an error.
    RefusedByProvider {
        /// The `error` parameter, made safe and cut to 80 characters.
        error: Option<Text>,
        /// The `error_description` parameter, made safe and cut to 200.
        description: Option<Text>,
    },
    /// The token endpoint did not take the code.
    CodeRefused {
        /// Its status.
        status: u16,
    },
    /// The token endpoint could not be reached, or did not answer within
    /// 30 seconds.
    TokenEndpointUnreachable(Cause),
    /// The token endpoint's answer carried no token.
    NoToken,
    /// A `--long-lived` sign-in received a short-lived token (far shorter than
    /// the requested 1-year lifetime).
    ShortLivedGrant {
        /// Safe summary of the lifetime mismatch.
        detail: Text,
    },
    /// The profile refused the token.
    TokenRejected,
    /// The profile could not be read, or names neither an account nor an
    /// email address, no name was given, and the sign-in did not renew the
    /// tokens of an import.
    NotIdentified {
        /// The profile endpoint's status and its message, made safe, or why
        /// it could not be reached.
        detail: Option<Text>,
    },
    /// Another account has the name.
    NameTaken,
    /// An import whose account has a login on file whose access token expires
    /// later than the imported one's, so the login on file is the newer one.
    /// Nothing was written.
    OlderThanOnFile,
    /// The store did not save the account.
    NotSaved,
    /// The server stopped.
    Stopped,
}

/// The sign-ins the core knows: those under way, and those that ended in
/// the last ten minutes.
#[derive(Debug, Default)]
pub(crate) struct SignIns {
    entries: HashMap<SignInId, Entry>,
}

/// One sign-in.
#[derive(Debug)]
struct Entry {
    stage: Stage,
    renewed: bool,
    /// While it waits: what reads an answer, and where the answer goes.
    waiting: Option<Waiting>,
    /// When it ended, for the sweep.
    ended_at: Option<Time>,
}

/// Provider-specific pending browser PKCE state.
pub(super) enum PendingAuth {
    Anthropic {
        sign_in: SignIn,
        address: Option<SocketAddr>,
    },
    Codex {
        sign_in: CodexSignIn,
        address: Option<SocketAddr>,
    },
}

/// Provider-specific authorization code delivered to the sign-in task.
pub(super) enum AuthAnswer {
    Anthropic(Answer),
    Codex(CodexAnswer),
}

/// What a sign-in that waits holds: its provider PKCE state, the sender that
/// hands a code to its task, and the token that closes its listener (when a
/// listener is bound). Whoever takes it decides how the wait ends.
struct Waiting {
    auth: PendingAuth,
    code: oneshot::Sender<AuthAnswer>,
    close: Option<CancellationToken>,
}

impl Waiting {
    #[cfg(test)]
    pub(super) fn address(&self) -> Option<SocketAddr> {
        match &self.auth {
            PendingAuth::Anthropic { address, .. } | PendingAuth::Codex { address, .. } => *address,
        }
    }
}

impl fmt::Debug for Waiting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = match &self.auth {
            PendingAuth::Anthropic { address, .. } | PendingAuth::Codex { address, .. } => *address,
        };
        f.debug_struct("Waiting")
            .field("address", &address)
            .finish_non_exhaustive()
    }
}

impl SignIns {
    /// Refuses a fifth sign-in under way.
    fn room(&self) -> Result<(), Error> {
        let under_way = self
            .entries
            .values()
            .filter(|entry| entry.ended_at.is_none())
            .count();
        if under_way < MAX_CONCURRENT_SIGN_INS {
            Ok(())
        } else {
            Err(Error::TooManySignIns)
        }
    }

    /// Keeps a new sign-in that is at `stage`, and waits as `waiting` says.
    fn insert(&mut self, id: SignInId, stage: Stage, waiting: Option<Waiting>) {
        let entry = Entry {
            stage,
            renewed: false,
            waiting,
            ended_at: None,
        };
        self.entries.insert(id, entry);
    }

    /// How sign-in `id` stands.
    fn view(&self, id: SignInId) -> Option<SignInView> {
        self.entries.get(&id).map(|entry| SignInView {
            id,
            renewed: entry.renewed,
            stage: entry.stage.clone(),
        })
    }

    /// What sign-in `id` holds while it waits.
    fn waiting(&self, id: SignInId) -> Result<&Waiting, Error> {
        let entry = self.entries.get(&id).ok_or(Error::UnknownSignIn(id))?;
        entry.waiting.as_ref().ok_or(Error::SignInNotWaiting)
    }

    /// Ends the wait of sign-in `id` and closes its listener. Whoever takes
    /// the wait decides how it ends: the first answer wins.
    fn take_wait(&mut self, id: SignInId) -> Result<Waiting, Error> {
        let entry = self.entries.get_mut(&id).ok_or(Error::UnknownSignIn(id))?;
        let waiting = entry.waiting.take().ok_or(Error::SignInNotWaiting)?;
        if let Some(close) = &waiting.close {
            close.cancel();
        }
        Ok(waiting)
    }

    /// Hands `code` to the task of sign-in `id`, which goes on to exchange
    /// it.
    fn answered(&mut self, id: SignInId, code: AuthAnswer) -> Result<(), Error> {
        let waiting = self.take_wait(id)?;
        self.at(id, Stage::Finishing(SignInStep::Exchanging));
        // A task that has ended cannot take it, and has said how it ended.
        let _ = waiting.code.send(code);
        Ok(())
    }

    /// Puts sign-in `id` at `stage`.
    fn at(&mut self, id: SignInId, stage: Stage) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.stage = stage;
        }
    }

    /// Ends sign-in `id` at `stage`, which is one a sign-in ends at, and
    /// says so with `SignInEnded`.
    fn end(&mut self, id: SignInId, stage: Stage, now: Time, changed: &mut Changed) {
        let outcome = match &stage {
            Stage::SignedIn(_) => SignInEnd::SignedIn,
            Stage::Failed(_) => SignInEnd::Failed,
            Stage::Cancelled => SignInEnd::Cancelled,
            Stage::Waiting { .. } | Stage::Finishing(_) => return self.at(id, stage),
        };
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.stage = stage;
            entry.ended_at = Some(now);
            changed.event(Event::SignInEnded {
                sign_in: id,
                outcome,
            });
        }
    }

    /// Forgets each sign-in that ended ten minutes or more before `now`.
    pub(crate) fn sweep(&mut self, now: Time) {
        self.entries.retain(|_, entry| {
            entry
                .ended_at
                .is_none_or(|ended_at| now - ended_at < FINISHED_SIGN_IN_TTL)
        });
    }
}

impl Core {
    /// Starts a browser sign-in, paste-only flow, or credential import.
    ///
    /// Browser flows generate 64 random bytes for PKCE verifier and state, bind
    /// a temporary loopback callback listener (falling back to paste-only when
    /// Codex port 1455 is busy), and return the authorization [`Links`]. Import
    /// flows skip waiting and move straight to token identification. Both run
    /// on the core's task tracker and can be polled via [`Core::sign_in`].
    ///
    /// # Errors
    ///
    /// - [`Error::TooManySignIns`] when four sign-ins are already in progress.
    /// - [`Error::Random`] when the system RNG fails.
    /// - [`Error::Listen`] when binding the loopback callback listener fails.
    /// - [`Error::Stopping`] when the core is shutting down.
    pub async fn start_sign_in(&self, new: NewSignIn) -> Result<Started, Error> {
        self.start_sign_in_with_routing(new, SignInRouting::Keep)
            .await
    }

    /// Like [`Core::start_sign_in`], with explicit per-account egress routing
    /// (`tug login --routing` / `tug import --routing`).
    ///
    /// # Errors
    ///
    /// Same as [`Core::start_sign_in`], plus [`Error::InvalidRouting`] if
    /// `routing` points at Tug's own proxy listener.
    pub async fn start_sign_in_with_routing(
        &self,
        new: NewSignIn,
        routing: SignInRouting,
    ) -> Result<Started, Error> {
        let NewSignIn {
            provider,
            name,
            method,
        } = new;
        if self.inner().cancel.is_cancelled() {
            return Err(Error::Stopping);
        }
        if let SignInRouting::Set(ref url) = routing
            && self.is_self_proxy(url)
        {
            return Err(Error::InvalidRouting(format!(
                "routing URL {} points at Tug's own proxy listener and would loop",
                url.masked()
            )));
        }
        // Refuse an OAuth sign-in or import whose explicit name collides with
        // an existing API-key account before binding a port or spending tokens.
        if let Some(given) = name.as_ref() {
            let collides_api_key = self.with(|state, _, _| {
                state
                    .pool
                    .accounts()
                    .iter()
                    .any(|acct| acct.name() == given && acct.auth_kind() == AuthKind::ApiKey)
            });
            if collides_api_key {
                return Err(Error::Domain(tug_domain::Error::NameTaken));
            }
        }
        let auth_routing = match &routing {
            SignInRouting::Set(url) => Some(url.clone()),
            SignInRouting::Clear => None,
            SignInRouting::Keep => name.as_ref().and_then(|given| {
                self.with(|state, _, _| state.file.config().account(given).routing().cloned())
            }),
        };
        match (provider, method) {
            (Provider::Anthropic, Method::Browser) => {
                self.start_anthropic_oauth(name, auth_routing, routing, false, true)
                    .await
            }
            (Provider::Anthropic, Method::Paste) => {
                self.start_anthropic_oauth(name, auth_routing, routing, false, false)
                    .await
            }
            (Provider::Anthropic, Method::LongLived) => {
                if name.is_none() {
                    return Err(Error::InvalidSignIn(
                        "account name is required for long-lived login".to_owned(),
                    ));
                }
                self.start_anthropic_oauth(name, auth_routing, routing, true, false)
                    .await
            }
            (Provider::Codex, Method::Browser) => {
                self.start_codex_oauth(name, auth_routing, routing, true)
                    .await
            }
            (Provider::Codex, Method::Paste) => {
                self.start_codex_oauth(name, auth_routing, routing, false)
                    .await
            }
            (Provider::Codex, Method::LongLived) => Err(Error::InvalidSignIn(
                "long-lived tokens are supported for Anthropic accounts only".to_owned(),
            )),
            (provider, Method::Tokens(imported)) => {
                self.start_import(provider, name, imported, auth_routing, routing)
            }
        }
    }

    /// How sign-in `id` stands, or `None` when the core does not know it:
    /// one that ended more than ten minutes ago is forgotten.
    #[must_use]
    pub fn sign_in(&self, id: SignInId) -> Option<SignInView> {
        self.with(|state, _, _| state.sign_ins.view(id))
    }

    /// Hands sign-in `id` the text a person pasted from the provider's code
    /// page or browser address bar. A valid code ends the wait and starts
    /// exchange. Blank text changes nothing. Never logs the pasted text.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSignIn`] when the core does not know `id`,
    /// [`Error::SignInNotWaiting`] when it is past waiting, and
    /// [`Error::Paste`] or [`Error::CodexPaste`] when the text holds no
    /// usable code, and then it goes on waiting.
    pub fn submit_code(&self, id: SignInId, text: &str) -> Result<SignInView, Error> {
        self.with(|state, _, _| {
            let sign_ins = &mut state.sign_ins;
            let answer = parse_pasted(sign_ins.waiting(id)?, text)?;
            if let Some(code) = answer {
                sign_ins.answered(id, code)?;
            }
            sign_ins.view(id).ok_or(Error::UnknownSignIn(id))
        })
    }

    /// Cancels sign-in `id`, which closes its listener and exchanges
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSignIn`] when the core does not know `id`, and
    /// [`Error::SignInNotWaiting`] when it is past waiting.
    pub fn cancel_sign_in(&self, id: SignInId) -> Result<(), Error> {
        self.with(|state, changed, now| {
            state.sign_ins.take_wait(id)?;
            state.sign_ins.end(id, Stage::Cancelled, now, changed);
            Ok(())
        })
    }

    async fn start_anthropic_oauth(
        &self,
        name: Option<AccountName>,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
        long_lived: bool,
        bind_listener: bool,
    ) -> Result<Started, Error> {
        self.with(|state, _, _| state.sign_ins.room())?;
        let (verifier, secret) = random_pkce()?;
        let sign_in = if long_lived {
            SignIn::new_long_lived(verifier, secret)
        } else {
            SignIn::new(verifier, secret)
        };
        let listener = if bind_listener {
            Some(
                Listener::bind()
                    .await
                    .map_err(|error| Error::Listen(error.kind()))?,
            )
        } else {
            None
        };
        let address = listener.as_ref().map(Listener::address);
        let links = Links {
            manual: sign_in.authorize_url(Redirect::Manual),
            browser: address.map(|addr| sign_in.authorize_url(Redirect::Loopback(addr.port()))),
        };
        let auth = PendingAuth::Anthropic {
            sign_in: sign_in.clone(),
            address,
        };
        let (id, view, gives_up_at, answered) =
            self.register_oauth_wait(auth, listener, bind_listener)?;
        self.inner()
            .tasks
            .spawn(self.clone().anthropic_browser_sign_in(
                id,
                name,
                sign_in,
                answered,
                gives_up_at,
                auth_routing,
                save_routing,
            ));
        Ok(Started {
            id,
            links: Some(links),
            view,
        })
    }

    async fn start_codex_oauth(
        &self,
        name: Option<AccountName>,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
        bind_listener: bool,
    ) -> Result<Started, Error> {
        self.with(|state, _, _| state.sign_ins.room())?;
        let (verifier, secret) = random_pkce()?;
        let sign_in = CodexSignIn::new(verifier, secret);
        let listener = if bind_listener {
            let requested_port = codex_callback_port();
            match Listener::bind_port(requested_port).await {
                Ok(listener) => Some(listener),
                // Port 1455 busy: fall back cleanly to redirect-URL paste.
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => None,
                Err(error) => return Err(Error::Listen(error.kind())),
            }
        } else {
            None
        };
        let address = listener.as_ref().map(Listener::address);
        let redirect_uri = match address {
            Some(addr) if addr.port() != CODEX_CALLBACK_PORT => {
                format!("http://localhost:{}{CODEX_CALLBACK_PATH}", addr.port())
            }
            Some(_) | None => CODEX_REDIRECT_URI.to_owned(),
        };
        let url = sign_in.authorize_url_with_redirect(&redirect_uri);
        let links = Links {
            browser: listener.as_ref().map(|_| url.clone()),
            manual: url,
        };
        let auth = PendingAuth::Codex {
            sign_in: sign_in.clone(),
            address,
        };
        let (id, view, gives_up_at, answered) =
            self.register_oauth_wait(auth, listener, bind_listener)?;
        self.inner().tasks.spawn(self.clone().codex_browser_sign_in(
            id,
            name,
            sign_in,
            redirect_uri,
            answered,
            gives_up_at,
            auth_routing,
            save_routing,
        ));
        Ok(Started {
            id,
            links: Some(links),
            view,
        })
    }

    fn register_oauth_wait(
        &self,
        auth: PendingAuth,
        listener: Option<Listener>,
        bind_listener: bool,
    ) -> Result<(SignInId, SignInView, Time, oneshot::Receiver<AuthAnswer>), Error> {
        let (code, answered) = oneshot::channel();
        let close = listener.as_ref().map(|_| self.inner().cancel.child_token());
        let waiting = Waiting {
            auth,
            code,
            close: close.clone(),
        };
        let timeout = if bind_listener {
            BROWSER_SIGN_IN_TIMEOUT
        } else {
            PASTE_SIGN_IN_TIMEOUT
        };
        let (id, view, gives_up_at) = self.with(|state, changed, now| {
            state.sign_ins.room()?;
            let id = SignInId::from(state.mint(now));
            let gives_up_at = now + timeout;
            state
                .sign_ins
                .insert(id, Stage::Waiting { gives_up_at }, Some(waiting));
            changed.event(Event::SignInStarted { sign_in: id });
            let view = state.sign_ins.view(id).ok_or(Error::UnknownSignIn(id))?;
            Ok::<_, Error>((id, view, gives_up_at))
        })?;
        if let (Some(listener), Some(close)) = (listener, close) {
            let core = self.clone();
            listener.serve(&self.inner().tasks, close, move |target| {
                core.callback(id, target)
            });
        }
        Ok((id, view, gives_up_at, answered))
    }

    /// An import: the sign-in kept as identifying its tokens, and its task
    /// started.
    fn start_import(
        &self,
        provider: Provider,
        name: Option<AccountName>,
        imported: Imported,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
    ) -> Result<Started, Error> {
        let (id, view) = self.with(|state, changed, now| {
            state.sign_ins.room()?;
            let id = SignInId::from(state.mint(now));
            let stage = Stage::Finishing(SignInStep::Identifying);
            state.sign_ins.insert(id, stage, None);
            changed.event(Event::SignInStarted { sign_in: id });
            let view = state.sign_ins.view(id).ok_or(Error::UnknownSignIn(id))?;
            Ok::<_, Error>((id, view))
        })?;
        self.inner().tasks.spawn(self.clone().import(
            id,
            provider,
            name,
            imported,
            auth_routing,
            save_routing,
        ));
        Ok(Started {
            id,
            links: None,
            view,
        })
    }

    /// The listener's answer to a request for `target`, the path and query of
    /// its request line.
    fn callback(&self, id: SignInId, target: &str) -> CallbackPage {
        let (page, refused) = self.with(|state, changed, now| {
            let sign_ins = &mut state.sign_ins;
            let Ok(waiting) = sign_ins.waiting(id) else {
                return (CALLBACK_NOT_FOUND, false);
            };
            let outcome = read_callback(waiting, target);
            let page = outcome.page;
            let refused = match outcome.action {
                CallbackAction::Code(code) => {
                    let _ = sign_ins.answered(id, code);
                    false
                }
                CallbackAction::Refused { error, description } => {
                    let _ = sign_ins.take_wait(id);
                    let failure = Failure::RefusedByProvider { error, description };
                    sign_ins.end(id, Stage::Failed(failure), now, changed);
                    true
                }
                CallbackAction::Ignore => false,
            };
            (page, refused)
        });
        if refused {
            tracing::warn!(sign_in = %id, failure = "refused_by_provider", "a sign-in failed");
        }
        page
    }

    /// Ends the wait of sign-in `id` as `failure`, unless an answer took it
    /// first. Says whether it did.
    fn give_up(&self, id: SignInId, failure: Failure) -> bool {
        let word = failure.word();
        let gave_up = self.with(|state, changed, now| {
            if state.sign_ins.take_wait(id).is_err() {
                return false;
            }
            state.sign_ins.end(id, Stage::Failed(failure), now, changed);
            true
        });
        if gave_up {
            tracing::warn!(sign_in = %id, failure = word, "a sign-in failed");
        }
        gave_up
    }

    /// Moves sign-in `id` on to `step`.
    fn at_step(&self, id: SignInId, step: SignInStep) {
        self.with(|state, _, _| state.sign_ins.at(id, Stage::Finishing(step)));
    }

    /// Marks import `id` as having renewed the tokens it was given.
    fn renewed(&self, id: SignInId) {
        self.with(|state, _, _| {
            if let Some(entry) = state.sign_ins.entries.get_mut(&id) {
                entry.renewed = true;
            }
        });
    }

    /// Ends sign-in `id` as failed. Its log line names the failure by a
    /// word of its own and nothing the provider said.
    fn fail(&self, id: SignInId, failure: Failure) {
        let word = failure.word();
        self.with(|state, changed, now| {
            state.sign_ins.end(id, Stage::Failed(failure), now, changed);
        });
        tracing::warn!(sign_in = %id, failure = word, "a sign-in failed");
    }

    /// Ends sign-in `id` with its account saved.
    fn saved(&self, id: SignInId, signed: SignedIn) {
        let account = signed.account.account().id();
        let added = signed.added;
        self.with(|state, changed, now| {
            let stage = Stage::SignedIn(Box::new(signed));
            state.sign_ins.end(id, stage, now, changed);
        });
        tracing::info!(sign_in = %id, %account, added, "a sign-in saved its account");
    }
}

fn random_pkce() -> Result<([u8; 32], [u8; 32]), Error> {
    let (mut verifier, mut secret) = ([0; 32], [0; 32]);
    getrandom::fill(&mut verifier).map_err(|_| Error::Random)?;
    getrandom::fill(&mut secret).map_err(|_| Error::Random)?;
    Ok((verifier, secret))
}

fn codex_callback_port() -> u16 {
    #[cfg(test)]
    if let Some(port) = CODEX_PORT_OVERRIDE.get() {
        return port;
    }
    CODEX_CALLBACK_PORT
}

fn parse_pasted(waiting: &Waiting, text: &str) -> Result<Option<AuthAnswer>, Error> {
    match &waiting.auth {
        PendingAuth::Anthropic { sign_in, address } => {
            match sign_in.read_paste(text, address.map(|addr| addr.port())) {
                Paste::Empty => Ok(None),
                Paste::Refused(refusal) => Err(Error::Paste(refusal)),
                Paste::Code(code) => Ok(Some(AuthAnswer::Anthropic(code))),
            }
        }
        PendingAuth::Codex { sign_in, .. } => match sign_in.read_paste(text) {
            CodexPaste::Empty => Ok(None),
            CodexPaste::Refused(refusal) => Err(Error::CodexPaste(refusal)),
            CodexPaste::Code(code) => Ok(Some(AuthAnswer::Codex(code))),
        },
    }
}

struct CallbackOutcome {
    page: CallbackPage,
    action: CallbackAction,
}

enum CallbackAction {
    Code(AuthAnswer),
    Refused {
        error: Option<Text>,
        description: Option<Text>,
    },
    Ignore,
}

fn read_callback(waiting: &Waiting, target: &str) -> CallbackOutcome {
    match &waiting.auth {
        PendingAuth::Anthropic { sign_in, address } => {
            let Some(address) = address else {
                return CallbackOutcome {
                    page: CALLBACK_NOT_FOUND,
                    action: CallbackAction::Ignore,
                };
            };
            let callback = sign_in.read_callback(target, address.port());
            let page = callback.page();
            let action = match callback {
                Callback::Code(code) => CallbackAction::Code(AuthAnswer::Anthropic(code)),
                Callback::Refused { error, description } => {
                    CallbackAction::Refused { error, description }
                }
                Callback::WrongState | Callback::NotFound => CallbackAction::Ignore,
            };
            CallbackOutcome { page, action }
        }
        PendingAuth::Codex { sign_in, .. } => {
            let callback = sign_in.read_callback(target);
            let page = callback.page();
            let action = match callback {
                CodexCallback::Code(code) => CallbackAction::Code(AuthAnswer::Codex(code)),
                CodexCallback::Refused { error, description } => {
                    CallbackAction::Refused { error, description }
                }
                CodexCallback::WrongState | CodexCallback::NotFound => CallbackAction::Ignore,
            };
            CallbackOutcome { page, action }
        }
    }
}

impl Failure {
    /// The failure's name, for a log line.
    fn word(&self) -> &'static str {
        match self {
            Failure::TimedOut => "timed_out",
            Failure::RefusedByProvider { .. } => "refused_by_provider",
            Failure::CodeRefused { .. } => "code_refused",
            Failure::TokenEndpointUnreachable(_) => "token_endpoint_unreachable",
            Failure::NoToken => "no_token",
            Failure::ShortLivedGrant { .. } => "short_lived_grant",
            Failure::TokenRejected => "token_rejected",
            Failure::NotIdentified { .. } => "not_identified",
            Failure::NameTaken => "name_taken",
            Failure::OlderThanOnFile => "older_than_on_file",
            Failure::NotSaved => "not_saved",
            Failure::Stopped => "stopped",
        }
    }
}

#[cfg(test)]
mod tests;
