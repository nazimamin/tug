//! Background OAuth token refresh for a single account.
//!
//! Each refresh runs on the core's task tracker so client disconnects do not
//! cancel it, and concurrent requests for the same account coalesce onto the
//! same in-flight task.
//!
//! # Safety invariants
//!
//! - **Write before use**: rotated tokens are persisted to `credentials.json`
//!   (bounded by [`WRITE_LIMIT`]) before requests carry them. If persistence
//!   fails or times out, the tokens still enter memory marked unsaved because
//!   the provider has already retired the old refresh token.
//! - **Redacted errors**: token endpoint error bodies never reach clients,
//!   logs, or account error details. Refused grants report only their HTTP
//!   status code.
//! - **Single-use refresh protection**: transport errors or timeouts after a
//!   refresh request has been handed to the connection driver
//!   ([`CallError::Ambiguous`]) are never retried automatically and impose a
//!   30-second hold so a rotated single-use refresh token is not burned. Only
//!   pre-send failures ([`CallError::PreSend`]) and 5xx replies retry.
//! - **Dead-token guard**: a refused `400`, `401`, or `403` grant blocks
//!   further refresh attempts until a new sign-in or operator re-enable.

use std::time::Duration;

use http::StatusCode;
use tug_domain::{
    AccountId, Command, NotRenewed, Provider, Text, Time, apply, login_lost, mark_routing_failed,
};
use tug_providers::{
    Cause, CodexTokenReply, Grant, Profile, REFRESH_PAUSES, RefreshToken, TokenRefusal, TokenReply,
    Tokens, read_codex_token_reply, read_token_reply,
};

use super::{Credential, Renewal};
use crate::core::{Changed, Core, State};
use crate::event::Event;
use crate::net::{CallError, Lane};
use crate::save::{NotSaved, Save};
use crate::sync::refresh::RefreshCoord;

/// The longest a refresh waits for the store to answer the write of its
/// new tokens. A working store answers in milliseconds: one small file
/// written whole and synced. Ten seconds is what `tug serve` gives the core
/// to finish its writes at a stop, so no request waits longer on a disk
/// that hangs than a stop would. Past it the tokens are put in use, marked
/// unsaved, as when the store answers that the write failed: the provider
/// has already retired the old refresh token.
pub(crate) const WRITE_LIMIT: Duration = Duration::from_secs(10);

/// Default refresh cooldown after an unheaded `429`, a non-grant `400`/`401`/`403`,
/// or an ambiguous post-send transport failure.
const DEFAULT_HOLD: Duration = Duration::from_secs(30);

/// Outcome of contacting the token endpoint after all permitted attempts.
#[derive(Debug)]
pub(crate) enum Answer {
    Granted {
        tokens: Tokens,
        /// Decoded profile claims when the refresh reply carries them (Codex `id_token`).
        profile: Option<Box<Profile>>,
    },
    Refused {
        refusal: TokenRefusal,
        status: StatusCode,
    },
    /// The last attempt failed before sending the request (safe to retry).
    Failed(Cause),
    /// The request was dispatched to the connection driver before failing.
    ///
    /// Retrying could burn a rotated single-use refresh token.
    Ambiguous(Cause),
    /// The core stopped before an attempt went out.
    Stopped,
}

impl Answer {
    /// Whether another attempt follows: after a 5xx, and after a pre-send
    /// transport failure. Post-send (`Ambiguous`) failures are never retried
    /// because the token may have rotated.
    fn is_retried(&self) -> bool {
        match self {
            Answer::Refused { refusal, .. } => refusal.is_retried(),
            // Routing proxy failure fails fast without sleeping through
            // `REFRESH_PAUSES` so the caller fails over immediately.
            Answer::Failed(Cause::RoutingFailed) => false,
            Answer::Failed(_) => true,
            Answer::Ambiguous(_) | Answer::Granted { .. } | Answer::Stopped => false,
        }
    }

    /// Why the last attempt got no answer, when it got none.
    fn cause(&self) -> Option<Cause> {
        match self {
            Answer::Failed(cause) | Answer::Ambiguous(cause) => Some(*cause),
            Answer::Granted { .. } | Answer::Refused { .. } | Answer::Stopped => None,
        }
    }
}

/// State updates left on an account's login after a failed refresh attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    /// The refresh token was refused: it is not sent again, and the account
    /// goes into error.
    dead: Option<NotRenewed>,
    /// Refreshes wait this long, and whose refreshes: those of whatever
    /// tokens the account holds, or of the tokens sent alone.
    hold: Option<(Duration, Whose)>,
    /// The token endpoint's status, for the pool's 503.
    status: Option<u16>,
}

/// Whose refreshes a hold stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whose {
    /// Every token the account holds, also one that arrived while the refresh
    /// was out: a 429 asks to be left alone.
    Any,
    /// The token sent alone: whatever answered had that token in front of it.
    Sent,
}

/// Follow-up persistence work required after releasing the state lock.
#[derive(Debug)]
enum PostInstallAction {
    Nothing,
    /// The account left while its new tokens were being written: take them
    /// off the file again.
    Remove,
    /// A sign-in replaced the tokens while the write was out: the file must
    /// hold these, the ones in use.
    Save(Box<Credential>),
}

impl Core {
    /// Starts `renewal` as a task of its own on the core's tracker.
    pub(crate) fn renew(&self, renewal: Renewal) {
        let core = self.clone();
        self.inner().tasks.spawn(core.renewal(renewal));
    }

    /// Runs one refresh from start to finish and signals all waiting requests.
    ///
    /// Coordinates through `callback.net`'s 30-second advisory lock when signed in.
    async fn renewal(self, renewal: Renewal) {
        let Renewal {
            account,
            provider,
            sent,
            lapse,
            force,
            done,
        } = renewal;
        tracing::info!(%account, ?provider, "renewing an account's token");
        let coord = self
            .coordinate_refresh(account, provider, &sent, lapse, force)
            .await;
        self.apply_refresh_coord(account, provider, &sent, lapse, coord)
            .await;
        // Every request waiting on it hears the end, and the login's check
        // no longer finds it under way.
        done.send_replace(true);
    }

    async fn apply_refresh_coord(
        &self,
        account: AccountId,
        provider: Provider,
        sent: &RefreshToken,
        lapse: Option<Time>,
        coord: RefreshCoord,
    ) {
        match coord {
            RefreshCoord::Direct => {
                let answer = self.ask(provider, Lane::Account(account), sent).await;
                self.finish_refresh_answer(account, sent, lapse, answer)
                    .await;
            }
            RefreshCoord::KeepCurrent => {
                tracing::info!(%account, "keeping current token while another install renews");
            }
            RefreshCoord::Adopted(blob) => {
                self.adopt_sync_tokens(account, &blob, "coordinated refresh")
                    .await;
            }
            RefreshCoord::Renewed { tokens, profile } => {
                self.granted(account, sent, lapse, &tokens, profile.as_deref())
                    .await;
            }
            RefreshCoord::LockUnavailable => {
                tracing::warn!(%account, "callback.net refresh lock unavailable; failing transiently");
            }
            RefreshCoord::Failed(answer) => {
                self.finish_refresh_answer(account, sent, lapse, answer)
                    .await;
            }
        }
    }

    async fn finish_refresh_answer(
        &self,
        account: AccountId,
        sent: &RefreshToken,
        lapse: Option<Time>,
        answer: Answer,
    ) {
        match answer {
            Answer::Granted { tokens, profile } => {
                self.granted(account, sent, lapse, &tokens, profile.as_deref())
                    .await;
            }
            Answer::Stopped => tracing::info!(%account, "a renewal stopped with the server"),
            other @ (Answer::Refused { .. } | Answer::Failed(_) | Answer::Ambiguous(_)) => {
                self.record_renewal_failure(account, sent, other).await;
            }
        }
    }

    async fn record_renewal_failure(
        &self,
        account: AccountId,
        sent: &RefreshToken,
        answer: Answer,
    ) {
        let cause = answer.cause();
        if matches!(cause, Some(Cause::RoutingFailed)) {
            tracing::warn!(%account, "a renewal could not reach the account's routing proxy");
            self.with(|state, changed, now| {
                changed.absorb(mark_routing_failed(&mut state.pool, account, now));
            });
            return;
        }
        let failure = failure(&answer);
        let is_dead = failure.dead.is_some();
        tracing::warn!(%account, status = ?failure.status, ?cause, "a renewal of an account's token failed");
        self.with(|state, changed, now| {
            failed(state, changed, now, account, sent, failure);
        });
        if is_dead {
            self.sync_on_account_error(account).await;
        }
    }

    /// Calls `provider`'s token endpoint on `lane` with provider isolation.
    ///
    /// Anthropic retries up to 3 times using [`REFRESH_PAUSES`], while Codex
    /// attempts once. Ambiguous post-send failures stop immediately so a rotated
    /// single-use refresh token is not burned. Core shutdown is observed before
    /// each attempt and during retry pauses, but not mid-flight once a request
    /// is out because the reply may carry the only copy of a rotated token.
    pub(crate) async fn ask(&self, provider: Provider, lane: Lane, sent: &RefreshToken) -> Answer {
        self.ask_with_budget_and_routing(provider, lane, None, sent, None)
            .await
    }

    /// Like [`Core::ask`], using an explicit per-account `routing` URL (for
    /// `tug import --routing` before the account exists in the pool).
    pub(crate) async fn ask_with_routing(
        &self,
        provider: Provider,
        routing: Option<&tug_config::RoutingUrl>,
        sent: &RefreshToken,
    ) -> Answer {
        self.ask_with_budget_and_routing(provider, Lane::Ephemeral, routing, sent, None)
            .await
    }

    /// Like [`Core::ask`], bounded to an optional overall time `budget` so a
    /// `callback.net`-locked refresh finishes within its lease.
    pub(crate) async fn ask_with_budget(
        &self,
        provider: Provider,
        lane: Lane,
        sent: &RefreshToken,
        budget: Option<Duration>,
    ) -> Answer {
        self.ask_with_budget_and_routing(provider, lane, None, sent, budget)
            .await
    }

    async fn ask_with_budget_and_routing(
        &self,
        provider: Provider,
        lane: Lane,
        routing: Option<&tug_config::RoutingUrl>,
        sent: &RefreshToken,
        budget: Option<Duration>,
    ) -> Answer {
        let prov = tug_providers::provider(provider);
        let attempts = prov.refresh_attempts().max(1);
        let deadline = budget.map(|b| tokio::time::Instant::now() + b);
        let mut answer = Answer::Stopped;
        for attempt in 0..attempts {
            if !self.wait_retry_pause(attempt, deadline).await {
                return if self.inner().cancel.is_cancelled() {
                    Answer::Stopped
                } else {
                    Answer::Failed(Cause::Aborted)
                };
            }
            let timeout = match deadline {
                Some(end) => {
                    let rem = end.saturating_duration_since(tokio::time::Instant::now());
                    if rem.is_zero() {
                        return Answer::Failed(Cause::Aborted);
                    }
                    prov.refresh_timeout().min(rem)
                }
                None => prov.refresh_timeout(),
            };
            answer = self
                .ask_once_with_timeout(provider, lane, routing, sent, timeout)
                .await;
            if !answer.is_retried() {
                break;
            }
        }
        answer
    }

    async fn wait_retry_pause(
        &self,
        attempt: usize,
        deadline: Option<tokio::time::Instant>,
    ) -> bool {
        let inner = self.inner();
        let pause = attempt
            .checked_sub(1)
            .and_then(|before| REFRESH_PAUSES.get(before));
        if let Some(pause) = pause {
            if let Some(end) = deadline
                && end.saturating_duration_since(tokio::time::Instant::now()) <= *pause
            {
                return false;
            }
            tokio::select! {
                biased;
                () = inner.cancel.cancelled() => return false,
                () = tokio::time::sleep(*pause) => {}
            }
        }
        !inner.cancel.is_cancelled()
    }

    async fn ask_once_with_timeout(
        &self,
        provider: Provider,
        lane: Lane,
        routing: Option<&tug_config::RoutingUrl>,
        sent: &RefreshToken,
        timeout: Duration,
    ) -> Answer {
        let inner = self.inner();
        let prov = tug_providers::provider(provider);
        let endpoint = match provider {
            Provider::Anthropic => &inner.token_endpoint,
            Provider::Codex => &inner.codex_token_endpoint,
        };
        let request = prov.refresh_request(sent, endpoint);
        let sent_req = if let Some(url) = routing {
            inner
                .net
                .call_with_routing(Some(url), request, timeout)
                .await
        } else {
            inner.net.call(lane, request, timeout).await
        };
        match sent_req {
            Ok(reply) => read(provider, &reply, sent, (inner.now)()),
            Err(CallError::PreSend(cause)) => Answer::Failed(cause),
            Err(CallError::Ambiguous(cause)) => Answer::Ambiguous(cause),
        }
    }

    /// New tokens: built, saved, then put in use. Once the token endpoint has
    /// answered, the core's stop is not heard: the new refresh token exists
    /// nowhere else.
    async fn granted(
        &self,
        account: AccountId,
        sent: &RefreshToken,
        lapse: Option<Time>,
        tokens: &Tokens,
        profile: Option<&Profile>,
    ) {
        // A removal, or a sign-in, can land while the grant is out: the result
        // belongs to the tokens sent and is dropped. An account leaves the pool
        // with its login, in one hold of the lock, so a login that is there is
        // an account that is there.
        let built = self.with(|state, _, now| {
            let held = &state.logins.get(&account)?.credential;
            (held.refresh.as_ref() == Some(sent)).then(|| {
                let renewed = held.renewed(tokens, lapse, now);
                match profile {
                    Some(profile) => renewed.with_profile(profile),
                    None => renewed,
                }
            })
        });
        let Some(credential) = built else {
            tracing::info!(%account, "a renewal's tokens are dropped: the account left or signed in again meanwhile");
            return;
        };
        let saved = self
            .save_within(WRITE_LIMIT, |done| Save::Credential {
                account,
                credential: credential.clone(),
                done,
            })
            .await;
        let failed = saved.as_ref().err().cloned();
        let then = self.with(|state, changed, now| {
            install(
                state, changed, now, account, sent, credential, profile, saved,
            )
        });
        self.after_install(account, then, failed).await;
    }

    /// Runs post-install logging or reconciliation writes after releasing the
    /// state lock.
    async fn after_install(
        &self,
        account: AccountId,
        action: PostInstallAction,
        failed: Option<NotSaved>,
    ) {
        let saved = match action {
            PostInstallAction::Nothing => {
                // Written after the lock is let go: a log write is I/O.
                if let Some(not) = failed {
                    tracing::error!(%account, %not, "renewed tokens are in use, and the credentials file does not have them");
                }
                return;
            }
            PostInstallAction::Remove => {
                self.save_within(WRITE_LIMIT, |done| Save::RemoveCredential { account, done })
                    .await
            }
            PostInstallAction::Save(credential) => {
                let saved = self
                    .save_within(WRITE_LIMIT, |done| Save::Credential {
                        account,
                        credential: *credential,
                        done,
                    })
                    .await;
                // Every write of an account's tokens is followed by this
                // look: an account that left while they were written has them
                // taken off the file again (`Core::change`).
                let gone = self.with(|state, _, _| !state.logins.contains_key(&account));
                if gone {
                    self.take_off(account).await;
                }
                saved
            }
        };
        if let Err(not) = saved {
            tracing::error!(%account, %not, "the credentials file does not match the tokens in use");
        }
    }

    /// Sends again the tokens of every login whose renewed tokens the
    /// credentials file does not have yet, and marks each saved once the
    /// store says so, unless the tokens changed meanwhile. The upkeep job
    /// calls it on each of its passes. An account removed while its tokens
    /// were being written has them taken off the file again.
    pub(crate) async fn save_unsaved(&self) {
        let unsaved: Vec<(AccountId, Credential)> = self.with(|state, _, _| {
            state
                .logins
                .iter()
                .filter(|(_, login)| login.unsaved)
                .map(|(account, login)| (*account, login.credential.clone()))
                .collect()
        });
        for (account, credential) in unsaved {
            let written = credential.clone();
            let saved = self
                .save_within(WRITE_LIMIT, |done| Save::Credential {
                    account,
                    credential,
                    done,
                })
                .await;
            if let Err(not) = &saved {
                tracing::error!(%account, %not, "renewed tokens are still not in the credentials file");
            }
            let gone = self.with(|state, _, _| match state.logins.get_mut(&account) {
                Some(login) => {
                    if login.credential == written {
                        login.unsaved = saved.is_err();
                    }
                    false
                }
                None => true,
            });
            if gone {
                self.take_off(account).await;
            }
        }
    }

    /// Takes `account`'s tokens off the file, for an account that left the
    /// pool while they were being written.
    pub(crate) async fn take_off(&self, account: AccountId) {
        let removed = self
            .save_within(WRITE_LIMIT, |done| Save::RemoveCredential { account, done })
            .await;
        if let Err(not) = removed {
            tracing::error!(%account, %not, "tokens of an account that left are still in the credentials file");
        }
    }
}

/// What a reply to the refresh of `sent` says, read at `now`. The reply is
/// never logged: it holds the new tokens.
fn read(
    provider: Provider,
    reply: &http::Response<bytes::Bytes>,
    sent: &RefreshToken,
    now: Time,
) -> Answer {
    let status = reply.status();
    match provider {
        Provider::Anthropic => {
            let read = read_token_reply(
                status,
                reply.headers(),
                reply.body(),
                Grant::Refresh(sent),
                now,
            );
            match read {
                TokenReply::Granted(tokens) => Answer::Granted {
                    tokens,
                    profile: None,
                },
                TokenReply::Refused(refusal) => Answer::Refused { refusal, status },
            }
        }
        Provider::Codex => {
            let read = read_codex_token_reply(
                status,
                reply.headers(),
                reply.body(),
                Grant::Refresh(sent),
                now,
            );
            match read {
                CodexTokenReply::Granted { tokens, profile } => Answer::Granted {
                    tokens,
                    profile: Some(profile),
                },
                CodexTokenReply::Refused(refusal) => Answer::Refused { refusal, status },
            }
        }
    }
}

/// Puts the new tokens in use, once the store has answered their write, or has
/// not within [`WRITE_LIMIT`]. They go in use when the write failed too,
/// because the provider has retired the old refresh token: the login is then
/// marked unsaved and the write is made again later. It logs nothing: it runs
/// under the lock.
#[allow(clippy::too_many_arguments)]
fn install(
    state: &mut State,
    changed: &mut Changed,
    now: Time,
    account: AccountId,
    sent: &RefreshToken,
    credential: Credential,
    profile: Option<&Profile>,
    saved: Result<(), NotSaved>,
) -> PostInstallAction {
    let Some(login) = state.logins.get_mut(&account) else {
        return PostInstallAction::Remove;
    };
    if login.credential.refresh.as_ref() != Some(sent) {
        return PostInstallAction::Save(Box::new(login.credential.clone()));
    }
    login.credential = credential;
    login.renewed_at = Some(now);
    login.held_until = None;
    login.failed_status = None;
    login.dead_refresh = None;
    login.minted = true;
    login.unsaved = saved.is_err();
    if let Some(plan) = profile.map(Profile::plan)
        && plan.codex_plan_type().is_some()
        && state
            .pool
            .account(account)
            .is_some_and(|found| found.plan().codex_plan_type() != plan.codex_plan_type())
        && let Ok(plan_changes) = apply(
            &mut state.pool,
            &Command::SignedIn {
                account,
                plan: plan.clone(),
            },
            now,
        )
    {
        changed.absorb(plan_changes);
    }
    changed.event(Event::LoginRenewed { account });
    if saved.is_err() {
        changed.event(Event::CredentialNotSaved { account });
    }
    PostInstallAction::Nothing
}

/// Classifies a refresh failure into dead-token and hold actions.
fn failure(answer: &Answer) -> Failure {
    let nothing = Failure {
        dead: None,
        hold: None,
        status: None,
    };
    let (refusal, status) = match answer {
        Answer::Ambiguous(_) => {
            return Failure {
                hold: Some((DEFAULT_HOLD, Whose::Sent)),
                ..nothing
            };
        }
        Answer::Refused { refusal, status } => (refusal, status),
        Answer::Granted { .. } | Answer::Failed(_) | Answer::Stopped => return nothing,
    };
    let status = Some(status.as_u16());
    match refusal {
        TokenRefusal::GrantRefused { .. } => Failure {
            dead: Some(rejected(status)),
            status,
            ..nothing
        },
        TokenRefusal::OnHold { appeal } => Failure {
            dead: Some(NotRenewed::OnHold {
                appeal: appeal.clone(),
            }),
            status,
            ..nothing
        },
        // A stated zero holds nothing: the hold would end where it starts.
        TokenRefusal::RateLimited { retry_after } => Failure {
            hold: Some(retry_after.unwrap_or(DEFAULT_HOLD))
                .filter(|wait| !wait.is_zero())
                .map(|wait| (wait, Whose::Any)),
            status,
            ..nothing
        },
        TokenRefusal::Failed {
            status: refused, ..
        } => Failure {
            hold: matches!(refused.as_u16(), 400 | 401 | 403)
                .then_some((DEFAULT_HOLD, Whose::Sent)),
            status,
            ..nothing
        },
        TokenRefusal::NoAccessToken => nothing,
    }
}

/// Formats a refused grant using only the HTTP status code (omitting upstream body text).
fn rejected(status: Option<u16>) -> NotRenewed {
    let status = status.map_or_else(String::new, |status| format!(" ({status})"));
    let sentence = format!("upstream rejected its refresh token{status}");
    Text::new(&sentence).map_or(
        NotRenewed::Held {
            until: None,
            status: None,
        },
        |detail| NotRenewed::GrantRefused { detail },
    )
}

/// Leaves `failure` on `account`'s login, as the refresh of `sent` found it. A
/// refusal of the refresh token and the hold of a 400, 401 or 403 concern the
/// tokens sent alone: tokens a sign-in brought meanwhile keep their own chance.
/// A 429 holds whatever tokens the account has. A refused grant also puts the
/// account into error now, before the next request reaches it.
fn failed(
    state: &mut State,
    changed: &mut Changed,
    now: Time,
    account: AccountId,
    sent: &RefreshToken,
    failure: Failure,
) {
    let State { pool, logins, .. } = state;
    let Some(login) = logins.get_mut(&account) else {
        return;
    };
    let ours = login.credential.refresh.as_ref() == Some(sent);
    let hold = failure
        .hold
        .filter(|(_, whose)| ours || *whose == Whose::Any);
    if ours || hold.is_some() {
        login.failed_status = failure.status;
    }
    if let Some((wait, _)) = hold {
        let until = now + wait;
        login.held_until = Some(until);
        changed.event(Event::RenewalHeld { account, until });
    }
    if let Some(cause) = failure.dead.filter(|_| ours) {
        changed.absorb(login_lost(pool, account, &cause, now));
        login.dead = Some(cause);
        login.dead_refresh = Some(sent.clone());
    }
}

impl Credential {
    /// These tokens after a refresh that gave `tokens` at `now`, when the
    /// refresh token's lapse date was `held` as it went out. The account's
    /// identity, email address and source stay. A reply to a refresh that names no
    /// new refresh token keeps the one sent (`read_token_reply`).
    fn renewed(&self, tokens: &Tokens, held: Option<Time>, now: Time) -> Credential {
        let refresh = tokens.refresh().cloned();
        let rotated = refresh != self.refresh;
        Credential {
            access: tokens.access().clone(),
            refresh_expires_at: lapse(held, tokens.refresh_expires_at(), rotated, now),
            refresh,
            expires_at: tokens.expires_at(),
            identity: self.identity.clone(),
            email: self.email.clone(),
            source: self.source,
            long_lived: false,
            awaits_account: None,
        }
    }
}

/// Computes the refresh-token lapse timestamp after a renewal.
///
/// Takes the earlier of the previously known lapse date and any newly stated
/// date so rotation never extends a family deadline. If the refresh token
/// rotated, an already-passed prior deadline is discarded because the
/// successful refresh disproved it. If the token was not rotated, the prior
/// deadline is kept.
pub(crate) fn lapse(
    held: Option<Time>,
    stated: Option<Time>,
    rotated: bool,
    now: Time,
) -> Option<Time> {
    let kept = if rotated {
        held.filter(|at| *at > now)
    } else {
        held
    };
    match (kept, stated) {
        (Some(kept), Some(stated)) => Some(kept.min(stated)),
        (kept, stated) => kept.or(stated),
    }
}

#[cfg(test)]
mod tests;
