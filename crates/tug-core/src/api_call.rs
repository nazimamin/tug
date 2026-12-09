//! Authenticated direct provider API requests (`tug api` / `POST /v1/api`).
//!
//! Direct calls execute inside `tug-core` over the `0600` control socket so
//! `tug-cli` never reads or holds credentials:
//!
//! - Refreshes expiring OAuth tokens proactively before sending.
//! - Restricts targets to relative paths and allowlisted provider hosts
//!   (plus `[test]` override origins when `testing = true`), validated by
//!   `tug-providers`.
//! - Prevents cross-provider credential routing both with and without an
//!   explicit account selector.
//! - Enforces manual redirects, a 16 MiB reply cap, a 60-second timeout, and
//!   sensitive response header stripping via `tug-providers`.

use bytes::Bytes;
use http::Request;
use tug_domain::{AccountId, AuthKind, Provider};
use tug_providers::{
    API_CALL_MAX_REPLY_BYTES, API_CALL_TIMEOUT, AccessToken, ApiTarget, build_api_request_headers,
    parse_api_method, resolve_api_target, sanitize_api_response_headers,
};

use crate::core::{Core, State};
use crate::error::Error;
use crate::net::{CallError, Chunks, Lane};

/// Inputs for [`Core::call_provider_api`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiCallInput {
    /// Relative `/...` path or allowed absolute provider URL.
    pub path: String,
    /// HTTP method (default `GET`).
    pub method: String,
    /// Explicit account ID, or `None` to pick by host / default.
    pub account: Option<AccountId>,
    /// Optional raw request body (sent with `Content-Type: application/json`).
    pub data: Option<String>,
}

/// Sanitized upstream HTTP response returned by [`Core::call_provider_api`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiCallOutcome {
    /// Account whose credential authenticated the request.
    pub account: AccountId,
    /// Provider that served the request.
    pub provider: Provider,
    /// Upstream HTTP status code (including 3xx/4xx/5xx).
    pub status: u16,
    /// Canonical HTTP reason phrase.
    pub reason: String,
    /// Sanitized upstream response headers.
    pub headers: Vec<(String, String)>,
    /// UTF-8 lossy upstream response body (up to 16 MiB).
    pub body: String,
    /// Masked per-account routing proxy URL if the picked account is routed.
    pub routing: Option<String>,
}

#[derive(Debug, Clone)]
struct PickedAccount {
    id: AccountId,
    provider: Provider,
    auth_kind: AuthKind,
}

impl Core {
    /// Executes one authenticated provider API call on behalf of `POST /v1/api`.
    ///
    /// Returns `Ok(ApiCallOutcome)` for any received upstream HTTP response
    /// (including 3xx, 4xx, and 5xx) without following redirects.
    ///
    /// # Errors
    ///
    /// - [`Error::Stopping`] when the server is shutting down.
    /// - [`Error::InvalidApiTarget`] when the method, path, or host is refused.
    /// - [`Error::Domain`] (`UnknownAccount`) when an explicit `account` ID
    ///   does not exist.
    /// - [`Error::ProviderMismatch`] when no matching provider account exists
    ///   for the target host, the named account belongs to a different
    ///   provider than the URL host, or the pool has no accounts.
    /// - [`Error::UpstreamFailed`] when no credential is available, token
    ///   refresh fails, or the upstream call fails before a reply is read.
    pub async fn call_provider_api(&self, input: ApiCallInput) -> Result<ApiCallOutcome, Error> {
        if self.inner().cancel.is_cancelled() {
            return Err(Error::Stopping);
        }
        let method = parse_api_method(&input.method)
            .map_err(|err| Error::InvalidApiTarget(err.to_string()))?;
        let testing = self.inner().started.testing().is_some();
        let anthropic_test =
            testing.then(|| self.inner().net.origin_for(Provider::Anthropic).to_string());
        let codex_test = testing.then(|| self.inner().net.origin_for(Provider::Codex).to_string());
        let target = resolve_api_target(
            &input.path,
            anthropic_test.as_deref(),
            codex_test.as_deref(),
            testing,
        )
        .map_err(|err| Error::InvalidApiTarget(err.to_string()))?;

        let picked = self.with(|state, _, _| pick_account(state, input.account, &target))?;
        let (token, codex_account_id) = self.credential_for_api(&picked).await?;

        let has_body = input.data.is_some();
        let headers = build_api_request_headers(
            picked.provider,
            picked.auth_kind,
            &token,
            codex_account_id.as_deref(),
            has_body,
        );
        let body = input
            .data
            .map_or_else(Chunks::default, |raw| Chunks::from(Bytes::from(raw)));
        let mut request = Request::new(body);
        *request.method_mut() = method;
        *request.uri_mut() = http::Uri::from(target.path_and_query().clone());
        *request.headers_mut() = headers;

        let origin = self.inner().net.origin_for(picked.provider).clone();
        let reply = self
            .inner()
            .net
            .call_raw(
                Lane::Account(picked.id),
                &origin,
                request,
                API_CALL_TIMEOUT,
                API_CALL_MAX_REPLY_BYTES,
                &self.inner().cancel,
            )
            .await
            .map_err(|err| upstream_call_error(err, self.inner().cancel.is_cancelled()))?;

        let status = reply.status();
        let reason = status.canonical_reason().unwrap_or("").to_owned();
        let resp_headers = sanitize_api_response_headers(reply.headers());
        let resp_body = String::from_utf8_lossy(reply.body()).into_owned();
        let routing = self.with(|state, _, _| {
            state
                .pool
                .account(picked.id)
                .and_then(|acct| acct.routing().map(|t| t.as_str().to_owned()))
        });
        Ok(ApiCallOutcome {
            account: picked.id,
            provider: picked.provider,
            status: status.as_u16(),
            reason,
            headers: resp_headers,
            body: resp_body,
            routing,
        })
    }

    async fn credential_for_api(
        &self,
        picked: &PickedAccount,
    ) -> Result<(AccessToken, Option<String>), Error> {
        let token = match picked.auth_kind {
            AuthKind::ApiKey => self.with(|state, _, _| {
                state
                    .logins
                    .get(&picked.id)
                    .map(|login| login.credential().access().clone())
                    .ok_or_else(|| {
                        Error::UpstreamFailed("no credential on file for account".to_owned())
                    })
            })?,
            AuthKind::OAuth => self
                .ensure_token_for_probe(picked.id, picked.provider, None)
                .await
                .map_err(|detail| {
                    let msg = detail.map_or_else(
                        || "account credential could not be refreshed".to_owned(),
                        |text| text.as_str().to_owned(),
                    );
                    Error::UpstreamFailed(msg)
                })?,
        };
        let codex_account_id = self.with(|state, _, _| {
            state
                .logins
                .get(&picked.id)
                .and_then(|login| login.credential().identity().codex_account_id())
                .map(|id| id.as_str().to_owned())
        });
        Ok((token, codex_account_id))
    }
}

fn pick_account(
    state: &State,
    explicit: Option<AccountId>,
    target: &ApiTarget,
) -> Result<PickedAccount, Error> {
    if let Some(id) = explicit {
        let account = state
            .pool
            .account(id)
            .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(id)))?;
        if let ApiTarget::Absolute {
            provider: host_provider,
            host,
            ..
        } = target
            && account.provider() != *host_provider
        {
            return Err(Error::ProviderMismatch(format!(
                "account {} belongs to {}, not {} ({host})",
                u64::from(id),
                provider_label(account.provider()),
                provider_label(*host_provider),
            )));
        }
        return Ok(PickedAccount {
            id: account.id(),
            provider: account.provider(),
            auth_kind: account.auth_kind(),
        });
    }

    let accounts = state.pool.accounts();
    match target {
        ApiTarget::Absolute {
            provider: host_provider,
            host,
            ..
        } => {
            // An explicit provider host selects the first OAuth login of that
            // provider and refuses to send another provider's credential there.
            let found = accounts
                .iter()
                .find(|a| a.auth_kind() == AuthKind::OAuth && a.provider() == *host_provider);
            let Some(account) = found else {
                return Err(Error::ProviderMismatch(format!(
                    "No {} login to use on {host}. Name the account with --account to pick one explicitly.",
                    provider_label(*host_provider),
                )));
            };
            Ok(PickedAccount {
                id: account.id(),
                provider: account.provider(),
                auth_kind: account.auth_kind(),
            })
        }
        ApiTarget::Relative { .. } => {
            let found = accounts
                .iter()
                .find(|a| a.auth_kind() == AuthKind::OAuth && a.provider() == Provider::Anthropic)
                .or_else(|| accounts.first());
            let Some(account) = found else {
                return Err(Error::ProviderMismatch("no accounts configured".to_owned()));
            };
            Ok(PickedAccount {
                id: account.id(),
                provider: account.provider(),
                auth_kind: account.auth_kind(),
            })
        }
    }
}

fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::Codex => "codex",
    }
}

fn upstream_call_error(err: CallError, stopping: bool) -> Error {
    if stopping {
        return Error::Stopping;
    }
    Error::UpstreamFailed(format!("upstream request failed: {}", err.cause()))
}
