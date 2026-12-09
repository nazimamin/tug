//! Server-owned `callback.net` poll-token OAuth2 sign-in state machine
//! (`POST /v1/callback/login`, `GET /v1/callback/login/{id}`,
//! `DELETE /v1/callback/login/{id}`).

use std::collections::HashMap;
use std::time::Duration;

use http::Method;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tug_domain::{Text, Time};

use crate::core::Core;
use crate::error::Error;
use crate::sync::auth::{
    CALLBACK_SCOPE, CallbackUser, DEFAULT_POLL_LIFETIME_S, POLL_PAUSE, approval_url,
    parse_token_response, parse_whoami, rest_call, sanitize_line, token_request, url_encode,
};

/// Maximum concurrent `callback.net` sign-ins.
const MAX_ACTIVE_LOGINS: usize = 4;
/// Finished sign-ins stay readable for 10 minutes.
const RETENTION: Duration = Duration::from_secs(10 * 60);

/// State of one `callback.net` poll-token sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackLoginState {
    /// Waiting for the user to approve the sign-in URL in a browser.
    Waiting,
    /// Approved, token exchanged, persisted to `callback.json`, and sync kicked off.
    Succeeded,
    /// Failed before approval or exchange succeeded.
    Failed,
    /// Cancelled by the caller or by server shutdown.
    Cancelled,
    /// Install was already signed in and `force` was false.
    AlreadySignedIn,
}

/// Snapshot of a `callback.net` sign-in returned by the control API. Redacts
/// the poll-token approval URL in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackLoginView {
    /// Server-minted sign-in ID (0 for immediate `AlreadySignedIn`).
    pub id: u64,
    /// Current state.
    pub state: CallbackLoginState,
    /// Approval URL to open in a browser while `Waiting`.
    pub url: Option<Text>,
    /// When the poll token expires while `Waiting`.
    pub expires_at: Option<Time>,
    /// Signed-in user info when `Succeeded` or `AlreadySignedIn`.
    pub user: Option<CallbackUser>,
    /// Safe error summary when `Failed`.
    pub error: Option<Text>,
}

impl std::fmt::Debug for CallbackLoginView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackLoginView")
            .field("id", &self.id)
            .field("state", &self.state)
            .field("url", &self.url.as_ref().map(|_| "[redacted]"))
            .field("expires_at", &self.expires_at)
            .field("user", &self.user)
            .field("error", &self.error)
            .finish()
    }
}

pub(crate) struct LoginEntry {
    pub(crate) view: CallbackLoginView,
    pub(crate) ended_at: Option<Time>,
    pub(crate) cancel: CancellationToken,
}

#[derive(Default)]
pub(crate) struct CallbackLogins {
    entries: HashMap<u64, LoginEntry>,
}

impl CallbackLogins {
    pub(crate) fn prune(&mut self, now: Time) {
        self.entries
            .retain(|_, entry| entry.ended_at.is_none_or(|ended| now - ended < RETENTION));
    }

    pub(crate) fn active_count(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.view.state == CallbackLoginState::Waiting)
            .count()
    }

    pub(crate) fn insert(&mut self, entry: LoginEntry) {
        self.entries.insert(entry.view.id, entry);
    }

    pub(crate) fn get(&self, id: u64) -> Option<CallbackLoginView> {
        self.entries.get(&id).map(|e| e.view.clone())
    }

    pub(crate) fn finish(
        &mut self,
        id: u64,
        state: CallbackLoginState,
        user: Option<CallbackUser>,
        error: Option<Text>,
        now: Time,
    ) {
        if let Some(entry) = self.entries.get_mut(&id) {
            if entry.view.state != CallbackLoginState::Waiting {
                return;
            }
            entry.view.state = state;
            entry.view.user = user;
            entry.view.error = error;
            entry.ended_at = Some(now);
        }
    }

    pub(crate) fn cancel(&mut self, id: u64, now: Time) -> Result<(), Error> {
        let Some(entry) = self.entries.get_mut(&id) else {
            return Err(Error::UnknownCallbackLogin(id));
        };
        if entry.view.state != CallbackLoginState::Waiting {
            return Err(Error::SignInNotWaiting);
        }
        entry.cancel.cancel();
        entry.view.state = CallbackLoginState::Cancelled;
        entry.ended_at = Some(now);
        Ok(())
    }

    pub(crate) fn cancel_all(&mut self, now: Time) {
        for entry in self.entries.values_mut() {
            if entry.view.state == CallbackLoginState::Waiting {
                entry.cancel.cancel();
                entry.view.state = CallbackLoginState::Cancelled;
                entry.ended_at = Some(now);
            }
        }
    }
}

impl Core {
    /// Starts a `callback.net` poll-token sign-in (`POST /v1/callback/login`).
    ///
    /// When already signed in and `force` is `false`, checks `OAuth2:me`:
    /// - If valid, returns `CallbackLoginState::AlreadySignedIn` immediately.
    /// - If the session expired (`login_required`), replaces it with a new sign-in.
    /// - If `callback.net` is unreachable, returns [`Error::Callback`] asking for `--force`.
    ///
    /// # Errors
    ///
    /// [`Error::Stopping`], [`Error::TooManySignIns`], or [`Error::Callback`].
    pub async fn start_callback_login(&self, force: bool) -> Result<CallbackLoginView, Error> {
        if self.inner().cancel.is_cancelled() {
            return Err(Error::Stopping);
        }
        if !force && self.callback_has_token() {
            match self.callback_whoami().await {
                Ok(user) => {
                    return Ok(CallbackLoginView {
                        id: 0,
                        state: CallbackLoginState::AlreadySignedIn,
                        url: None,
                        expires_at: None,
                        user: Some(user),
                        error: None,
                    });
                }
                Err(err) if err.login_required => {}
                Err(err) => {
                    return Err(Error::Callback(format!(
                        "could not check existing callback.net session ({}); pass --force to sign in again regardless",
                        err.message
                    )));
                }
            }
        }

        let (base_url, origin, client_id) = self.callback_endpoint()?;
        if client_id.is_empty() {
            return Err(Error::Callback(
                "no callback.net client id is configured".to_owned(),
            ));
        }

        let id = self.reserve_callback_login_slot()?;
        let app = format!("OAuth2/App/{}", url_encode(&client_id));
        let created = rest_call(
            &self.inner().net,
            &origin,
            Method::POST,
            &format!("{app}:token_create"),
            Some(&json!({ "scope": CALLBACK_SCOPE })),
            None,
            false,
            &self.inner().cancel,
        )
        .await
        .map_err(|err| Error::Callback(err.message))?;

        let polltoken = created
            .get("polltoken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Callback("callback.net did not return a poll token".to_owned()))?
            .to_owned();
        let lifetime_s = created
            .get("lifetime")
            .and_then(Value::as_u64)
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_POLL_LIFETIME_S);
        let xox = created.get("xox").and_then(Value::as_str);
        let url = approval_url(&base_url, &client_id, &polltoken, xox);
        let now = (self.inner().now)();
        let expires_at = now + Duration::from_secs(lifetime_s);

        let view = CallbackLoginView {
            id,
            state: CallbackLoginState::Waiting,
            url: Text::new(&url),
            expires_at: Some(expires_at),
            user: None,
            error: None,
        };
        let cancel = self.inner().cancel.child_token();
        {
            let mut sync = self.inner().sync.lock();
            sync.logins.insert(LoginEntry {
                view: view.clone(),
                ended_at: None,
                cancel: cancel.clone(),
            });
        }

        let core = self.clone();
        self.inner().tasks.spawn(async move {
            core.drive_callback_login(
                id, origin, client_id, app, polltoken, lifetime_s, expires_at, cancel,
            )
            .await;
        });

        Ok(view)
    }

    fn reserve_callback_login_slot(&self) -> Result<u64, Error> {
        let now = (self.inner().now)();
        {
            let mut sync = self.inner().sync.lock();
            sync.logins.prune(now);
            if sync.logins.active_count() >= MAX_ACTIVE_LOGINS {
                return Err(Error::TooManySignIns);
            }
        }
        Ok(self.with(|state, _, t| state.mint(t)))
    }

    /// Reads the state of one `callback.net` sign-in (`GET /v1/callback/login/{id}`).
    ///
    /// # Errors
    ///
    /// [`Error::UnknownCallbackLogin`] if unknown or forgotten after 10 minutes.
    pub fn callback_login(&self, id: u64) -> Result<CallbackLoginView, Error> {
        let now = (self.inner().now)();
        let mut sync = self.inner().sync.lock();
        sync.logins.prune(now);
        sync.logins.get(id).ok_or(Error::UnknownCallbackLogin(id))
    }

    /// Cancels a waiting `callback.net` sign-in (`DELETE /v1/callback/login/{id}`).
    ///
    /// # Errors
    ///
    /// [`Error::UnknownCallbackLogin`] or [`Error::SignInNotWaiting`].
    pub fn cancel_callback_login(&self, id: u64) -> Result<(), Error> {
        let now = (self.inner().now)();
        let mut sync = self.inner().sync.lock();
        sync.logins.prune(now);
        sync.logins.cancel(id, now)
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_callback_login(
        self,
        id: u64,
        origin: crate::net::Origin,
        client_id: String,
        app: String,
        polltoken: String,
        lifetime_s: u64,
        deadline: Time,
        cancel: CancellationToken,
    ) {
        let Some(code) = self
            .poll_callback_code(id, &origin, &app, &polltoken, lifetime_s, deadline, &cancel)
            .await
        else {
            return;
        };
        let Some(token) = self
            .exchange_callback_code(id, &origin, &client_id, &code, &cancel)
            .await
        else {
            return;
        };
        if let Err(err) = self.persist_callback_token(Some(token.clone())).await {
            let msg = sanitize_line(&format!("could not save callback.net session: {err}"), 200);
            self.finish_callback_login(id, CallbackLoginState::Failed, None, Text::new(&msg));
            return;
        }
        let user = rest_call(
            &self.inner().net,
            &origin,
            Method::GET,
            "OAuth2:me",
            None,
            Some(&token.access_token),
            false,
            &cancel,
        )
        .await
        .ok()
        .map(|val| parse_whoami(&val));
        self.finish_callback_login(id, CallbackLoginState::Succeeded, user, None);

        // Kick off an immediate reconciliation pass in the background so rows
        // arrive without waiting for restart.
        let bg = self.clone();
        self.inner().tasks.spawn(async move {
            let _ = bg.callback_sync("login").await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_callback_code(
        &self,
        id: u64,
        origin: &crate::net::Origin,
        app: &str,
        polltoken: &str,
        lifetime_s: u64,
        deadline: Time,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let poll_path = format!("{app}:token_poll");
        let poll_body = json!({ "polltoken": polltoken });
        let poll_pause = self.inner().sync.timings.poll_pause;
        loop {
            if cancel.is_cancelled() {
                self.finish_callback_login(id, CallbackLoginState::Cancelled, None, None);
                return None;
            }
            let polled = match rest_call(
                &self.inner().net,
                origin,
                Method::POST,
                &poll_path,
                Some(&poll_body),
                None,
                false,
                cancel,
            )
            .await
            {
                Ok(val) => val,
                Err(err) => {
                    let state = if cancel.is_cancelled() {
                        CallbackLoginState::Cancelled
                    } else {
                        CallbackLoginState::Failed
                    };
                    self.finish_callback_login(id, state, None, Text::new(&err.message));
                    return None;
                }
            };
            if let Some(resp) = polled.get("response") {
                return match resp
                    .get("code")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(c) => Some(c.to_owned()),
                    None => {
                        self.finish_callback_login(
                            id,
                            CallbackLoginState::Failed,
                            None,
                            Text::new(
                                "callback.net answered the sign-in without an authorization code",
                            ),
                        );
                        None
                    }
                };
            }
            if (self.inner().now)() >= deadline {
                let mins = (lifetime_s + 30) / 60;
                let msg = format!("the sign-in was not approved within {mins} minutes");
                self.finish_callback_login(id, CallbackLoginState::Failed, None, Text::new(&msg));
                return None;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.finish_callback_login(id, CallbackLoginState::Cancelled, None, None);
                    return None;
                }
                () = tokio::time::sleep(poll_pause.min(POLL_PAUSE)) => {}
            }
        }
    }

    async fn exchange_callback_code(
        &self,
        id: u64,
        origin: &crate::net::Origin,
        client_id: &str,
        code: &str,
        cancel: &CancellationToken,
    ) -> Option<crate::sync::CallbackToken> {
        let raw_token = match token_request(
            &self.inner().net,
            origin,
            &[
                ("client_id", client_id),
                ("grant_type", "authorization_code"),
                ("code", code),
            ],
            cancel,
        )
        .await
        {
            Ok(tok) => tok,
            Err(err) => {
                self.finish_callback_login(
                    id,
                    CallbackLoginState::Failed,
                    None,
                    Text::new(&err.message),
                );
                return None;
            }
        };
        let now = (self.inner().now)();
        let Some(token) = parse_token_response(&raw_token, None, client_id, now) else {
            self.finish_callback_login(
                id,
                CallbackLoginState::Failed,
                None,
                Text::new("callback.net answered the token request without an access token"),
            );
            return None;
        };
        Some(token)
    }

    fn finish_callback_login(
        &self,
        id: u64,
        state: CallbackLoginState,
        user: Option<CallbackUser>,
        error: Option<Text>,
    ) {
        let now = (self.inner().now)();
        let mut sync = self.inner().sync.lock();
        sync.logins.finish(id, state, user, error, now);
    }
}
