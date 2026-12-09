//! Who a sign-in's tokens belong to: the profile read, the renewal an import's
//! tokens may need first, and what the answer decides.

use std::future::Future;

use tug_domain::{AccountId, AccountName, Provider, Text, Time};
use tug_providers::{
    AccessToken, Profile, ProfileReply, REFRESH_TIMEOUT, RefreshToken, TokenRefusal, Tokens,
    profile_request, read_profile,
};

use super::{Failure, NewTokens, SignInId};
use crate::core::Core;
use crate::login::Credential;
use crate::login::renew::{Answer, lapse};
use crate::net::Lane;
use crate::save::Save;

/// Why a profile that was read cannot name an account.
const NAMES_NOBODY: &str = "the profile names neither an account nor an email address";

/// What the profile said of a sign-in's tokens.
#[derive(Debug)]
pub(crate) enum Read {
    /// Who the account is.
    Profile(Profile),
    /// The profile endpoint refused the token, its last word on it: a 401. With
    /// its status and message.
    Rejected(Option<Text>),
    /// The profile could not be read, for this reason.
    Unread(Option<Text>),
}

/// What `read` decides of a sign-in: the profile to save the account with, and
/// why it does not identify the account when something may stand in for it. A
/// name given may stand in for a profile that could not be read or names
/// nobody, and a 401 is final also with a name. An import that `renewed` its
/// tokens is always saved, a 401 on the new token included, since nothing else
/// holds the renewed login.
///
/// # Errors
///
/// [`Failure::TokenRejected`] for a 401, and [`Failure::NotIdentified`] for
/// a profile that could not be read or names nobody with no name given,
/// both only when the import did not renew.
pub(super) fn decide(
    read: Read,
    named: bool,
    renewed: bool,
) -> Result<(Option<Profile>, Option<Text>), Failure> {
    let (profile, why) = match read {
        Read::Rejected(said) if renewed => (None, said),
        Read::Rejected(_) => return Err(Failure::TokenRejected),
        Read::Profile(profile) if profile.identifies() => return Ok((Some(profile), None)),
        Read::Profile(profile) => (Some(profile), Text::new(NAMES_NOBODY)),
        Read::Unread(detail) => (None, detail),
    };
    if named || renewed {
        Ok((profile, why))
    } else {
        Err(Failure::NotIdentified { detail: why })
    }
}

impl Core {
    /// Reads the profile `access` belongs to on `lane`, in 30 seconds at most.
    pub(crate) async fn read_profile(&self, lane: Lane, access: &AccessToken) -> Read {
        self.read_profile_within(lane, access, REFRESH_TIMEOUT)
            .await
    }

    /// Reads the profile `access` belongs to on `lane`, timing out after
    /// `timeout`.
    pub(crate) async fn read_profile_within(
        &self,
        lane: Lane,
        access: &AccessToken,
        timeout: std::time::Duration,
    ) -> Read {
        self.read_profile_with_routing(lane, None, access, timeout)
            .await
    }

    /// Reads the profile `access` belongs to, explicitly tunneling through
    /// `routing` when provided (`login --routing` / `import --routing`).
    pub(crate) async fn read_profile_with_routing(
        &self,
        lane: Lane,
        routing: Option<&tug_config::RoutingUrl>,
        access: &AccessToken,
        timeout: std::time::Duration,
    ) -> Read {
        let inner = self.inner();
        let request = profile_request(access, &inner.profile_url);
        let res = if let Some(url) = routing {
            inner
                .net
                .call_with_routing(Some(url), request, timeout)
                .await
        } else {
            inner.net.call(lane, request, timeout).await
        };
        match res {
            Ok(reply) => read(&read_profile(reply.status(), reply.body())),
            Err(error) => Read::Unread(Text::new(&format!(
                "the profile could not be reached: {}",
                error.cause()
            ))),
        }
    }

    /// `work`, or [`Failure::Stopped`] when the core stops first.
    pub(super) async fn stoppable<T>(&self, work: impl Future<Output = T>) -> Result<T, Failure> {
        tokio::select! {
            biased;
            () = self.inner().cancel.cancelled() => Err(Failure::Stopped),
            done = work => Ok(done),
        }
    }

    /// Identifies imported tokens, renewing them first when expired or rejected.
    ///
    /// Returns the final token pair, profile read outcome, and (when renewed)
    /// the account ID under which the pre-profile backup copy was saved.
    ///
    /// 1. If the access token is not expired by the local clock, reads the
    ///    profile. Any reply other than `401` settles the step.
    /// 2. Without a refresh token, the profile result on the supplied access
    ///    token is final.
    /// 3. Otherwise renews via the token endpoint (using standard refresh
    ///    retries), preserves the earlier refresh-token lapse date, writes a
    ///    backup copy via [`Core::keep_copy`], and reads the profile with the
    ///    new access token.
    /// 4. If renewal fails, tries the supplied access token once (if not tried
    ///    in step 1) so clock skew does not reject a working token. A `401` is
    ///    fatal only if the token endpoint refused the grant. Otherwise the
    ///    profile stays unread so an explicitly named import can still succeed.
    ///
    /// A `403` leaves the profile unread without renewing. Shutdown cancels the
    /// import until a renewal request leaves the process. Once renewal starts,
    /// the provider may rotate the single-use refresh token, so the renewed
    /// pair is written before reading the profile.
    pub(super) async fn identify_import(
        &self,
        id: SignInId,
        given: NewTokens,
        name: Option<&AccountName>,
        routing: Option<&tug_config::RoutingUrl>,
    ) -> Result<(NewTokens, Read, Option<AccountId>), Failure> {
        let mut first = None;
        if (self.inner().now)() < given.expires_at {
            let read = self
                .stoppable(self.read_profile_with_routing(
                    Lane::Ephemeral,
                    routing,
                    &given.access,
                    REFRESH_TIMEOUT,
                ))
                .await?;
            if !matches!(read, Read::Rejected(_)) {
                return Ok((given, read, None));
            }
            first = Some(read);
        }
        let Some(refresh) = given.refresh.clone() else {
            let read = match first {
                Some(read) => read,
                None => {
                    self.stoppable(self.read_profile_with_routing(
                        Lane::Ephemeral,
                        routing,
                        &given.access,
                        REFRESH_TIMEOUT,
                    ))
                    .await?
                }
            };
            return Ok((given, read, None));
        };
        let failed = match self
            .ask_with_routing(Provider::Anthropic, routing, &refresh)
            .await
        {
            Answer::Stopped => return Err(Failure::Stopped),
            Answer::Granted { tokens, .. } => {
                let renewed = renewal(&given, &refresh, &tokens, (self.inner().now)());
                return Ok(self.read_renewed(id, renewed, name, routing).await);
            }
            failed @ (Answer::Refused { .. } | Answer::Failed(_) | Answer::Ambiguous(_)) => failed,
        };
        let read = match first {
            Some(read) => read,
            None => {
                self.read_profile_with_routing(
                    Lane::Ephemeral,
                    routing,
                    &given.access,
                    REFRESH_TIMEOUT,
                )
                .await
            }
        };
        let read = match read {
            Read::Rejected(said) if !refuses_grant(&failed) => {
                Read::Unread(not_renewed(said.as_ref(), &failed))
            }
            read @ (Read::Profile(_) | Read::Rejected(_) | Read::Unread(_)) => read,
        };
        Ok((given, read, None))
    }

    /// Step 3 of an import once its tokens are `renewed`: the sign-in says
    /// so, the copy goes on file, and the profile is read with the new
    /// token.
    async fn read_renewed(
        &self,
        id: SignInId,
        renewed: NewTokens,
        name: Option<&AccountName>,
        routing: Option<&tug_config::RoutingUrl>,
    ) -> (NewTokens, Read, Option<AccountId>) {
        self.renewed(id);
        let copy = self.keep_copy(&renewed, name).await;
        let read = self
            .read_profile_with_routing(Lane::Ephemeral, routing, &renewed.access, REFRESH_TIMEOUT)
            .await;
        (renewed, read, Some(copy))
    }

    /// Writes the copy of an import's renewed `tokens`, with the `name` the
    /// import was given, under a new ID, and waits for the store's answer.
    /// The account takes that ID if the import adds it. A write that fails
    /// is logged and the import goes on, since the tokens are still in
    /// hand.
    async fn keep_copy(&self, tokens: &NewTokens, name: Option<&AccountName>) -> AccountId {
        let account = self.with(|state, _, now| AccountId::from(state.mint(now)));
        let credential = Credential::renewed_import(tokens.clone(), name.cloned());
        let saved = self
            .save(|done| Save::Credential {
                account,
                credential,
                done,
            })
            .await;
        if let Err(not) = saved {
            tracing::error!(%account, %not, "an import's renewed tokens were not written before its profile read");
        }
        account
    }

    /// Takes the copy an import kept under `copy` off the file, once the
    /// tokens are another account's.
    pub(super) async fn drop_copy(&self, copy: AccountId) {
        let removed = self
            .save(|done| Save::RemoveCredential {
                account: copy,
                done,
            })
            .await;
        if let Err(not) = removed {
            tracing::error!(account = %copy, %not, "the copy of an import's renewed tokens is still in the credentials file");
        }
    }
}

/// Combines freshly refreshed `tokens` with `given`'s earlier refresh-token
/// lapse deadline.
fn renewal(given: &NewTokens, refresh: &RefreshToken, tokens: &Tokens, now: Time) -> NewTokens {
    let rotated = tokens.refresh() != Some(refresh);
    NewTokens {
        refresh_expires_at: lapse(
            given.refresh_expires_at,
            tokens.refresh_expires_at(),
            rotated,
            now,
        ),
        ..NewTokens::from(tokens)
    }
}

/// What a profile reply is to a sign-in. A refusal is formatted as `HTTP
/// <status>: <message>`, with the message sanitized by [`read_profile`].
fn read(reply: &ProfileReply) -> Read {
    match reply {
        ProfileReply::Profile(profile) => Read::Profile(profile.clone()),
        ProfileReply::Refused { status, detail } => {
            let said = match detail {
                Some(detail) => format!("HTTP {}: {detail}", status.as_u16()),
                None => format!("HTTP {}", status.as_u16()),
            };
            if reply.rejects_token() {
                Read::Rejected(Text::new(&said))
            } else {
                Read::Unread(Text::new(&said))
            }
        }
    }
}

/// Whether a failed renewal says the refresh token itself is dead: the token
/// endpoint refused the grant or put the account on hold. A page in front of
/// the endpoint, a 5xx, a 429 or no answer says nothing about the token.
fn refuses_grant(failed: &Answer) -> bool {
    match failed {
        Answer::Refused { refusal, .. } => match refusal {
            TokenRefusal::GrantRefused { .. } | TokenRefusal::OnHold { .. } => true,
            TokenRefusal::NoAccessToken
            | TokenRefusal::RateLimited { .. }
            | TokenRefusal::Failed { .. } => false,
        },
        Answer::Granted { .. } | Answer::Failed(_) | Answer::Ambiguous(_) | Answer::Stopped => {
            false
        }
    }
}

/// Why a profile's 401 after a renewal that failed for another reason is no
/// verdict: the profile's words, then the renewal's status or why it got no
/// answer, and nothing of the token endpoint's own text.
fn not_renewed(said: Option<&Text>, failed: &Answer) -> Option<Text> {
    let profile = said.map_or("HTTP 401", Text::as_str);
    let renewal = match failed {
        Answer::Refused { status, .. } => {
            format!("the token endpoint answered {}", status.as_u16())
        }
        Answer::Failed(cause) => cause.to_string(),
        Answer::Ambiguous(cause) => {
            format!("connection ended after send ({cause}); token may have rotated")
        }
        Answer::Granted { .. } | Answer::Stopped => String::new(),
    };
    Text::new(&format!(
        "{profile}; the token could not be renewed: {renewal}"
    ))
}
