//! Rebuilds `tug-core` startup state from a `tug-store` [`Snapshot`].
//!
//! Because `tug-core` never depends on `tug-store`, this module converts every
//! persisted store type into its core or domain counterpart through their
//! validating constructors.

use std::collections::HashSet;
use std::path::PathBuf;

use http::Uri;
use tug_config::{Config, ConfigFile, TestConfig};
use tug_core::net::Origin;
use tug_core::{CallbackToken, Credential, Launch, LaunchId, Now, SessionSave, Start, SyncTimings};
use tug_domain::{Account, AccountId};
use tug_providers::{
    API_ORIGIN, CODEX_ORIGIN, CODEX_TOKEN_ENDPOINT, CODEX_USAGE_URL, PROFILE_URL, TOKEN_ENDPOINT,
    USAGE_URL, codex_usage_url, profile_url, usage_url,
};
use tug_store::{Secret, SessionEntry, Snapshot, StoredAccount};

use crate::error::Error;

/// Builds [`tug_core::Start`] from a store `snapshot`, `config`, weekly client
/// spend totals, `claude_config_dir`, and clock `now`.
///
/// - Accounts preserve store order (which breaks routing ties) and take their
///   priority and thresholds from `[accounts.<name>]` in `config`, falling
///   back to defaults.
/// - Credentials are validated through `Credential::from_stored`. Unreadable
///   credentials are logged by numeric account ID and skipped so the account
///   starts in error. Orphaned credentials with no matching account are logged
///   once by ID and skipped.
/// - Active launches are restored with their token hashes.
/// - Provider origins and endpoints come from `test.*` overrides under
///   `testing = true`, `proxy.upstream` where configured, or `tug-providers`
///   defaults so this crate embeds no provider wire paths.
///
/// # Errors
///
/// Returns [`Error::Upstream`] if a configured upstream origin is invalid, or
/// [`Error::Builtin`] if a compiled-in provider URL constant cannot be parsed.
pub(crate) fn build_start(
    config: ConfigFile,
    snapshot: Snapshot,
    weekly_client_spend: Vec<(String, u64)>,
    claude_config_dir: PathBuf,
    now: Now,
) -> Result<Start, Error> {
    let settings = config.config();
    let upstream = upstream(settings)?;
    let codex_upstream = codex_upstream(settings)?;
    let token_endpoint = token_endpoint(settings)?;
    let codex_token_endpoint = codex_token_endpoint(settings)?;
    let profile_url = profile(settings)?;
    let usage_url = usage(settings)?;
    let codex_usage_url = codex_usage(settings)?;
    let Snapshot {
        accounts,
        standings,
        launches,
        credentials,
        rules,
        sessions,
        burn_rates,
        outside_spend,
        quota_series,
        concurrency_caps,
        session_affinity,
        advice_notices,
        callback_token,
        client_usage,
        credit_ledgers,
        ..
    } = snapshot;
    let known: HashSet<AccountId> = accounts.iter().map(StoredAccount::id).collect();
    let logins = credentials
        .into_iter()
        .filter_map(|(account, stored)| {
            if known.contains(&account) {
                login(account, &stored)
            } else {
                tracing::warn!(%account, "a credential on file has no account, and is not used");
                None
            }
        })
        .collect();
    let accounts = accounts
        .into_iter()
        .map(|stored| restore(settings, stored))
        .collect();
    let launches = launches.iter().map(launch).collect();
    let sessions = sessions.into_iter().map(session_save).collect();
    Ok(Start {
        config,
        accounts,
        standings,
        logins,
        launches,
        rules,
        sessions,
        burn_rates,
        outside_spend,
        quota_series,
        conc_caps: concurrency_caps,
        session_affinity,
        advice_notices,
        client_usage: client_usage.map(|b| (b.version(), b.value().clone())),
        credit_ledgers: credit_ledgers
            .into_iter()
            .map(|(id, b)| (id, b.version(), b.value().clone()))
            .collect(),
        weekly_client_spend,
        warmup_runner: None,
        upstream,
        codex_upstream,
        token_endpoint,
        codex_token_endpoint,
        profile_url,
        usage_url,
        codex_usage_url,
        claude_config_dir,
        callback_token: callback_token.map(callback_token_from_store),
        callback_by: None,
        sync_timings: SyncTimings::default(),
        probe_on_start: false,
        now,
    })
}

fn callback_token_from_store(stored: tug_store::CallbackToken) -> CallbackToken {
    CallbackToken {
        access_token: stored.access_token.expose().to_owned(),
        refresh_token: stored.refresh_token.map(|s| s.expose().to_owned()),
        token_type: stored.token_type,
        expires_in: stored.expires_in,
        client_id: stored.client_id,
        obtained_at: stored.obtained_at,
        signed_in_at: stored.signed_in_at,
    }
}

fn session_save(entry: SessionEntry) -> SessionSave {
    SessionSave {
        id: entry.id,
        client: entry.client,
        launch_id: entry.launch_id,
        folder: entry.folder,
        pid: entry.pid,
        pid_started_at: entry.pid_started_at,
        title: entry.title,
        first_seen_at: entry.first_seen_at,
        last_seen_at: entry.last_seen_at,
    }
}

/// `stored`, with the settings of its table in `config`.
fn restore(config: &Config, stored: StoredAccount) -> Account {
    let table = config.account(stored.name());
    stored.restore(table.to_domain_settings())
}

/// `account`'s credential as the core keeps it, or `None`, logged, when the
/// core cannot read it.
fn login(account: AccountId, stored: &tug_store::Credential) -> Option<(AccountId, Credential)> {
    let body = stored.body();
    let read = Credential::from_stored(
        stored.access().expose(),
        stored.refresh().map(Secret::expose),
        stored.expires_at(),
        body.version(),
        body.value(),
    );
    match read {
        Ok(credential) => Some((account, credential)),
        Err(error) => {
            // The core's error names the field that failed, never its value.
            tracing::warn!(
                %account,
                %error,
                "a credential on file cannot be read, and its account starts in error"
            );
            None
        }
    }
}

/// A launch the store kept, as the core knows it: by the bytes of its
/// token's hash.
fn launch(stored: &tug_store::Launch) -> Launch {
    let body = stored.body();
    Launch {
        id: LaunchId::from(u64::from(stored.id())),
        token_hash: *stored.token().as_bytes(),
        started_at: stored.started_at(),
        body: (body.version(), body.value().clone()),
    }
}

/// `test.upstream`, else `proxy.upstream`, else the provider's API, as an origin.
fn upstream(config: &Config) -> Result<Origin, Error> {
    let address = match config.testing().and_then(TestConfig::upstream) {
        Some(address) => address.clone(),
        None => match config.proxy().upstream() {
            Some(custom) => custom.origin_uri(),
            None => builtin(API_ORIGIN, "API_ORIGIN")?,
        },
    };
    Origin::try_from(&address).map_err(Error::Upstream)
}

/// `test.codex_upstream`, else the Codex upstream origin.
fn codex_upstream(config: &Config) -> Result<Origin, Error> {
    let address = match config.testing().and_then(TestConfig::codex_upstream) {
        Some(address) => address.clone(),
        None => builtin(CODEX_ORIGIN, "CODEX_ORIGIN")?,
    };
    Origin::try_from(&address).map_err(Error::Upstream)
}

/// `test.token_endpoint`, else the provider's token endpoint.
fn token_endpoint(config: &Config) -> Result<Uri, Error> {
    match config.testing().and_then(TestConfig::token_endpoint) {
        Some(address) => Ok(address.clone()),
        None => builtin(TOKEN_ENDPOINT, "TOKEN_ENDPOINT"),
    }
}

/// `test.codex_token_endpoint`, else the Codex token endpoint.
fn codex_token_endpoint(config: &Config) -> Result<Uri, Error> {
    match config.testing().and_then(TestConfig::codex_token_endpoint) {
        Some(address) => Ok(address.clone()),
        None => builtin(CODEX_TOKEN_ENDPOINT, "CODEX_TOKEN_ENDPOINT"),
    }
}

/// Where a sign-in reads the profile: at `test.upstream`, which stands in
/// for the provider's API, else the provider's own address.
fn profile(config: &Config) -> Result<Uri, Error> {
    match config.testing().and_then(TestConfig::upstream) {
        Some(address) => Ok(profile_url(address)),
        None => builtin(PROFILE_URL, "PROFILE_URL"),
    }
}

/// Where the zero-spend Anthropic usage probe reads quota and spend.
fn usage(config: &Config) -> Result<Uri, Error> {
    match config.testing().and_then(TestConfig::upstream) {
        Some(address) => Ok(usage_url(address)),
        None => builtin(USAGE_URL, "USAGE_URL"),
    }
}

/// Where the zero-spend Codex usage probe reads subscription usage.
fn codex_usage(config: &Config) -> Result<Uri, Error> {
    match config.testing().and_then(TestConfig::codex_upstream) {
        Some(address) => Ok(codex_usage_url(address)),
        None => builtin(CODEX_USAGE_URL, "CODEX_USAGE_URL"),
    }
}

fn builtin(address: &'static str, name: &'static str) -> Result<Uri, Error> {
    address.parse().map_err(|_| Error::Builtin(name))
}

#[cfg(test)]
mod tests;
