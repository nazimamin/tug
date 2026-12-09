//! Background task driving a single OAuth sign-in or credential import.
//!
//! Waits for the first authorization answer (loopback callback or pasted code)
//! up to the sign-in timeout, exchanges the code, resolves account identity
//! (Anthropic profile read or Codex `id_token` decode), and submits the account
//! upsert to the mutation queue. Import tasks enter directly at identification.

use tokio::sync::oneshot;
use tug_config::RoutingUrl;
use tug_domain::{AccountId, AccountName, Plan, Provider, Text, Time};
use tug_providers::{
    Answer, CodexAnswer, CodexSignIn, CodexTokenReply, Grant, Identity, Profile, REFRESH_TIMEOUT,
    SignIn, TokenRefusal, TokenReply, check_long_lived_lifetime, read_codex_token_reply,
    read_token_reply,
};

use super::identify::{Read, decide};
use super::{
    AuthAnswer, Failure, Imported, NewTokens, SignInId, SignInRouting, SignInSave, SignInStep,
};
use crate::core::Core;
use crate::error::Error;
use crate::login::Source;
use crate::net::Lane;
use crate::queue::Job;
use crate::wait::wait;

impl Core {
    /// An Anthropic browser sign-in, from its wait for an answer to its end.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn anthropic_browser_sign_in(
        self,
        id: SignInId,
        name: Option<AccountName>,
        sign_in: SignIn,
        code: oneshot::Receiver<AuthAnswer>,
        gives_up_at: Time,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
    ) {
        let Some(AuthAnswer::Anthropic(answer)) = self.answer(id, code, gives_up_at).await else {
            return;
        };
        let Some((tokens, token_identity)) = self
            .exchange_anthropic(id, &sign_in, &answer, auth_routing.as_ref())
            .await
        else {
            return;
        };
        self.at_step(id, SignInStep::Identifying);
        // Long-lived tokens carry `user:inference` only, so
        // `/api/oauth/profile` would always fail with 403. Take any identity
        // returned directly in the token response instead.
        if sign_in.is_long_lived() {
            let read = match token_identity {
                Some(identity) => {
                    Read::Profile(Profile::from_parts(identity, None, Plan::default()))
                }
                None => Read::Unread(None),
            };
            self.finish(
                id,
                Provider::Anthropic,
                name,
                tokens,
                read,
                Source::Login,
                None,
                save_routing,
            )
            .await;
            return;
        }
        match self
            .stoppable(self.read_profile_with_routing(
                Lane::Ephemeral,
                auth_routing.as_ref(),
                &tokens.access,
                REFRESH_TIMEOUT,
            ))
            .await
        {
            Ok(read) => {
                self.finish(
                    id,
                    Provider::Anthropic,
                    name,
                    tokens,
                    read,
                    Source::Login,
                    None,
                    save_routing,
                )
                .await;
            }
            Err(failure) => self.fail(id, failure),
        }
    }

    /// A Codex browser sign-in, from its wait for an answer to its end.
    /// Exchanges against `codex_token_endpoint` and decodes identity directly
    /// from the returned `id_token` (never calling Anthropic's profile endpoint).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn codex_browser_sign_in(
        self,
        id: SignInId,
        name: Option<AccountName>,
        sign_in: CodexSignIn,
        redirect_uri: String,
        code: oneshot::Receiver<AuthAnswer>,
        gives_up_at: Time,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
    ) {
        let Some(AuthAnswer::Codex(answer)) = self.answer(id, code, gives_up_at).await else {
            return;
        };
        let Some((tokens, profile)) = self
            .exchange_codex(id, &sign_in, &redirect_uri, &answer, auth_routing.as_ref())
            .await
        else {
            return;
        };
        self.at_step(id, SignInStep::Identifying);
        self.finish(
            id,
            Provider::Codex,
            name,
            tokens,
            Read::Profile(*profile),
            Source::Login,
            None,
            save_routing,
        )
        .await;
    }

    /// An import, from identifying its tokens to its end.
    pub(super) async fn import(
        self,
        id: SignInId,
        provider: Provider,
        name: Option<AccountName>,
        imported: Imported,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
    ) {
        match provider {
            Provider::Anthropic => {
                self.import_anthropic(id, name, imported.tokens, auth_routing, save_routing)
                    .await;
            }
            Provider::Codex => {
                self.import_codex(
                    id,
                    name,
                    imported.tokens,
                    imported.profile.map(|p| *p),
                    save_routing,
                )
                .await;
            }
        }
    }

    async fn import_anthropic(
        self,
        id: SignInId,
        name: Option<AccountName>,
        given: NewTokens,
        auth_routing: Option<RoutingUrl>,
        save_routing: SignInRouting,
    ) {
        match self
            .identify_import(id, given, name.as_ref(), auth_routing.as_ref())
            .await
        {
            Ok((tokens, read, None))
                if self.older_than_on_file(Provider::Anthropic, name.as_ref(), &tokens, &read) =>
            {
                self.fail(id, Failure::OlderThanOnFile);
            }
            Ok((tokens, read, copy)) => {
                self.finish(
                    id,
                    Provider::Anthropic,
                    name,
                    tokens,
                    read,
                    Source::Import,
                    copy,
                    save_routing,
                )
                .await;
            }
            Err(failure) => self.fail(id, failure),
        }
    }

    /// A Codex import (`tug import codex`): uses the locally decoded
    /// `id_token` profile directly and never sends Codex tokens to Anthropic's
    /// endpoints.
    async fn import_codex(
        self,
        id: SignInId,
        name: Option<AccountName>,
        tokens: NewTokens,
        profile: Option<Profile>,
        save_routing: SignInRouting,
    ) {
        let read = match profile {
            Some(profile) => Read::Profile(profile),
            None => Read::Unread(None),
        };
        if self.older_than_on_file(Provider::Codex, name.as_ref(), &tokens, &read) {
            self.fail(id, Failure::OlderThanOnFile);
            return;
        }
        self.finish(
            id,
            Provider::Codex,
            name,
            tokens,
            read,
            Source::Import,
            None,
            save_routing,
        )
        .await;
    }

    /// Waits for the first authorization answer from the callback listener or
    /// a paste, returning `None` if the sign-in ended without one.
    ///
    /// Cancellations and provider errors terminate the wait where they arrive.
    /// Timeouts and core shutdown terminate it here unless an answer won first.
    async fn answer(
        &self,
        id: SignInId,
        mut code: oneshot::Receiver<AuthAnswer>,
        gives_up_at: Time,
    ) -> Option<AuthAnswer> {
        let inner = self.inner();
        let failure = tokio::select! {
            biased;
            got = &mut code => return got.ok(),
            () = inner.cancel.cancelled() => Failure::Stopped,
            () = wait(&inner.now, gives_up_at, None) => Failure::TimedOut,
        };
        if self.give_up(id, failure) {
            return None;
        }
        code.await.ok()
    }

    /// Step 2 (Anthropic): the code exchanged at `token_endpoint` once, in
    /// 30 seconds at most.
    async fn exchange_anthropic(
        &self,
        id: SignInId,
        sign_in: &SignIn,
        answer: &Answer,
        routing: Option<&RoutingUrl>,
    ) -> Option<(NewTokens, Option<Identity>)> {
        let inner = self.inner();
        let requested_at = (inner.now)();
        let request = sign_in.exchange_request(answer, &inner.token_endpoint);
        let reply = match self
            .stoppable(
                inner
                    .net
                    .call_with_routing(routing, request, REFRESH_TIMEOUT),
            )
            .await
        {
            Ok(reply) => reply,
            Err(failure) => {
                self.fail(id, failure);
                return None;
            }
        };
        let failure = match reply {
            Err(error) => Failure::TokenEndpointUnreachable(error.cause()),
            Ok(reply) => {
                let status = reply.status();
                let read = read_token_reply(
                    status,
                    reply.headers(),
                    reply.body(),
                    Grant::SignIn,
                    (inner.now)(),
                );
                match read {
                    TokenReply::Granted(tokens) => {
                        return self.accept_anthropic_tokens(id, sign_in, tokens, requested_at);
                    }
                    TokenReply::Refused(refusal) => refusal_failure(&refusal, status.as_u16()),
                }
            }
        };
        self.fail(id, failure);
        None
    }

    /// Validates a granted Anthropic token set.
    ///
    /// For `--long-lived` logins, verifies the ~1-year lifetime, preserves any
    /// identity returned in the token response, and strips any refresh token.
    fn accept_anthropic_tokens(
        &self,
        id: SignInId,
        sign_in: &SignIn,
        tokens: tug_providers::Tokens,
        requested_at: Time,
    ) -> Option<(NewTokens, Option<Identity>)> {
        let token_identity = tokens.identity().cloned();
        if sign_in.is_long_lived() {
            if let Err(msg) = check_long_lived_lifetime(tokens.expires_at(), requested_at) {
                let detail = Text::new(&msg)
                    .or_else(|| Text::new("token endpoint returned a short-lived token"));
                if let Some(detail) = detail {
                    self.fail(id, Failure::ShortLivedGrant { detail });
                } else {
                    self.fail(id, Failure::NoToken);
                }
                return None;
            }
            let scrubbed = tokens.without_refresh();
            let mut new_tokens = NewTokens::from(&scrubbed);
            new_tokens.long_lived = true;
            return Some((new_tokens, token_identity));
        }
        Some((NewTokens::from(&tokens), token_identity))
    }

    /// Step 2 (Codex): the code exchanged at `codex_token_endpoint` once, in 30
    /// seconds at most.
    async fn exchange_codex(
        &self,
        id: SignInId,
        sign_in: &CodexSignIn,
        redirect_uri: &str,
        answer: &CodexAnswer,
        routing: Option<&RoutingUrl>,
    ) -> Option<(NewTokens, Box<Profile>)> {
        let inner = self.inner();
        let request = sign_in.exchange_request_with_redirect(
            answer,
            redirect_uri,
            &inner.codex_token_endpoint,
        );
        let reply = match self
            .stoppable(
                inner
                    .net
                    .call_with_routing(routing, request, REFRESH_TIMEOUT),
            )
            .await
        {
            Ok(reply) => reply,
            Err(failure) => {
                self.fail(id, failure);
                return None;
            }
        };
        let failure = match reply {
            Err(error) => Failure::TokenEndpointUnreachable(error.cause()),
            Ok(reply) => {
                let status = reply.status();
                let read = read_codex_token_reply(
                    status,
                    reply.headers(),
                    reply.body(),
                    Grant::SignIn,
                    (inner.now)(),
                );
                match read {
                    CodexTokenReply::Granted { tokens, profile } => {
                        return Some((NewTokens::from(&tokens), profile));
                    }
                    CodexTokenReply::Refused(refusal) => refusal_failure(&refusal, status.as_u16()),
                }
            }
        };
        self.fail(id, failure);
        None
    }

    /// Steps 4 and 5: what the profile decides, then the save as a job of
    /// the queue.
    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &self,
        id: SignInId,
        provider: Provider,
        name: Option<AccountName>,
        tokens: NewTokens,
        read: Read,
        source: Source,
        copy: Option<AccountId>,
        routing: SignInRouting,
    ) {
        // Codex sign-ins succeed even when `id_token` omits email/ID claims
        // (naming the account `codex-<N>`).
        let allow_unnamed = name.is_some() || copy.is_some() || provider == Provider::Codex;
        let (profile, mut unidentified) = match decide(read, allow_unnamed, copy.is_some()) {
            Ok(decided) => decided,
            Err(failure) => return self.fail(id, failure),
        };
        // Long-lived logins intentionally skip `/api/oauth/profile`, so missing
        // profile fields are expected rather than an unidentified-profile
        // warning.
        if tokens.long_lived {
            unidentified = None;
        }
        self.at_step(id, SignInStep::Saving);
        let save = SignInSave {
            provider,
            name,
            tokens,
            profile,
            unidentified,
            source,
            copy,
            routing,
        };
        let kept = copy.is_some().then(|| save.clone());
        let saved = match self.queued(|answer| Job::SignIn { save, answer }).await {
            Err(Error::Stopping) => match kept {
                Some(save) => self.save_sign_in(save).await,
                None => Err(Error::Stopping),
            },
            saved => saved,
        };
        match saved {
            Ok(signed) => self.saved(id, signed),
            Err(error) => {
                let failure = failure(&error);
                if failure == Failure::NotSaved {
                    tracing::error!(sign_in = %id, %error, "a sign-in's account was not saved");
                }
                self.fail(id, failure);
            }
        }
    }
}

fn refusal_failure(refusal: &TokenRefusal, status: u16) -> Failure {
    match refusal {
        TokenRefusal::NoAccessToken => Failure::NoToken,
        TokenRefusal::GrantRefused { .. }
        | TokenRefusal::OnHold { .. }
        | TokenRefusal::RateLimited { .. }
        | TokenRefusal::Failed { .. } => Failure::CodeRefused { status },
    }
}

/// The failure of a save that answered `error`.
fn failure(error: &Error) -> Failure {
    if matches!(error, Error::Domain(tug_domain::Error::NameTaken)) {
        Failure::NameTaken
    } else if matches!(error, Error::Stopping) {
        Failure::Stopped
    } else {
        Failure::NotSaved
    }
}
