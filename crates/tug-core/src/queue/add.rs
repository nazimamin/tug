//! Adding accounts with credentials and rotating API-key credentials.
//!
//! Handles [`Core::add_account`], [`Core::replace_credential`], and the shared
//! two-phase credential-then-record insertion path also used when a browser or
//! import sign-in creates a new account (`sign_in/save.rs`).

use tug_config::{ConfigFile, Edit, Place, RoutingUrl, UpstreamUrl};
use tug_domain::{
    AccountId, AccountName, AuthKind, Command, NewAccount, Plan, Provider, Record, apply, prepare,
};
use tug_providers::AccessToken;

use super::Job;
use super::reload::settle;
use super::restart::restart_keys;
use crate::core::{Core, State};
use crate::error::Error;
use crate::event::Event;
use crate::login::{Credential, Login};
use crate::save::Save;
use crate::view::{self, AccountView};

/// An account to add, with its credential, as `POST /v1/accounts` gives it.
/// The core mints its ID, and its priority and thresholds are the settings
/// file's for its name (or `priority`, written atomically into `config.toml`
/// when provided). Its `Debug` prints no token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddAccount {
    /// Its name.
    pub name: AccountName,
    /// Who serves it.
    pub provider: Provider,
    /// Whether this account authenticates with OAuth or a provider API key.
    pub auth_kind: AuthKind,
    /// Its tokens or API key. The API builds OAuth credentials with
    /// [`Credential::from_stored`](crate::Credential::from_stored), body
    /// version 1, and API-key credentials with [`Credential::api_key`].
    pub credential: Credential,
    /// Optional known plan metadata (such as Codex `plan_type`).
    pub plan: Plan,
    /// Optional initial priority written to `config.toml` before the account
    /// joins the pool (e.g. `Some(100)` for `tug login --api-key`).
    pub priority: Option<i32>,
    /// Optional per-account custom upstream URL (`accounts.<name>.upstream`,
    /// written atomically into `config.toml` for `tug login --backend URL`).
    pub upstream: Option<UpstreamUrl>,
}

impl Core {
    /// Adds an account with its credential, and answers how it reads now.
    /// The credential is saved first and the account's record second, so a
    /// crash between the two leaves a credential with no account, which a
    /// start reports and ignores, and never an account with no credential.
    /// When the record's write fails, the credential is taken off the file
    /// again.
    ///
    /// # Errors
    ///
    /// [`Error::ApiKeyProviderUnsupported`] when `auth_kind == AuthKind::ApiKey`
    /// is combined with a non-Anthropic provider,
    /// [`Error::Domain`] when another account has the name,
    /// [`Error::AccountExists`] when an OAuth account of the pool is signed in as
    /// the same account (matching account UUID within the same organization),
    /// [`Error::Config`] when writing `priority` to `config.toml` fails,
    /// [`Error::NotSaved`] when either store write failed, and then the pool has
    /// no such account, and [`Error::Stopping`] when the core is stopping.
    pub async fn add_account(&self, new: AddAccount) -> Result<AccountView, Error> {
        self.add_account_internal(new, true).await
    }

    /// Adds an account internally, controlling whether its login is marked
    /// `minted`.
    ///
    /// Pass `true` for user-supplied or API adds, and `false` when admitting
    /// an account from `callback.net` sync so it is not pushed straight back.
    pub(crate) async fn add_account_internal(
        &self,
        new: AddAccount,
        minted: bool,
    ) -> Result<AccountView, Error> {
        self.queued(|answer| Job::Add {
            new,
            minted,
            answer,
        })
        .await
    }

    /// Replaces an API-key account's secret in `credentials.json` and clears
    /// its error, 401 credential-rejection, and billing holds while keeping its
    /// account ID, name, settings, and rules.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`) when `account` is not in the pool,
    /// [`Error::NotApiKeyAccount`] when `account` uses OAuth rather than an API key,
    /// [`Error::NotSaved`] when writing the credential or clearing stored rests fails,
    /// and [`Error::Stopping`] when the core is stopping.
    pub async fn replace_credential(
        &self,
        account: AccountId,
        key: AccessToken,
    ) -> Result<AccountView, Error> {
        self.queued(|answer| Job::ReplaceCredential {
            account,
            key,
            answer,
        })
        .await
    }

    pub(super) async fn add(&self, new: AddAccount, minted: bool) -> Result<AccountView, Error> {
        let AddAccount {
            name,
            provider,
            auth_kind,
            credential,
            plan,
            priority,
            upstream,
        } = new;
        if auth_kind == AuthKind::ApiKey && provider != Provider::Anthropic {
            return Err(Error::ApiKeyProviderUnsupported);
        }
        let step = self.with(|state, _, now| {
            if state
                .pool
                .accounts()
                .iter()
                .any(|existing| existing.name() == &name)
            {
                return Err(Error::Domain(tug_domain::Error::NameTaken));
            }
            // One sign-in, one account: a second account on the same tokens
            // would break the first at its next refresh, or be broken by it.
            // Name collisions are checked first. Interactive sign-ins update
            // the matching existing account instead (`sign_in/save.rs`).
            // Multi-org identities with the same account UUID in distinct
            // organizations are treated as distinct accounts.
            if auth_kind == AuthKind::OAuth
                && let Some((found, _)) = state.logins.iter().find(|(id, login)| {
                    state.pool.account(**id).is_some_and(|existing| {
                        existing.provider() == provider && existing.auth_kind() == AuthKind::OAuth
                    }) && login
                        .credential()
                        .identity()
                        .same_account(credential.identity())
                        == Some(true)
                })
            {
                return Err(Error::AccountExists(*found));
            }
            let acct_cfg = state.file.config().account(&name);
            let mut edits = Vec::new();
            if let Some(p) = priority.filter(|&p| p != acct_cfg.priority()) {
                edits.push(Edit::Priority {
                    account: name.clone(),
                    place: Place::At(p),
                });
            }
            if let Some(ref url) = upstream
                && acct_cfg.upstream() != Some(url)
            {
                edits.push(Edit::AccountUpstream {
                    account: name.clone(),
                    upstream: Some(url.clone()),
                });
            }
            if !edits.is_empty() {
                return Ok::<_, Error>(Err((state.file.path().to_owned(), edits)));
            }
            let account = AccountId::from(state.mint(now));
            let added = adding_with_kind(
                state,
                account,
                name.clone(),
                provider,
                auth_kind,
                plan.clone(),
                state.file.config(),
            )?;
            Ok(Ok(added))
        })?;
        let ((account, command, records), settled_file) = match step {
            Ok(added) => (added, None),
            Err((path, edits)) => {
                let written = self.edit_file(path, edits).await?;
                let restart = restart_keys(&self.inner().started, written.file.config());
                let added = self.with(|state, _, now| {
                    let account = AccountId::from(state.mint(now));
                    adding_with_kind(
                        state,
                        account,
                        name,
                        provider,
                        auth_kind,
                        plan,
                        written.file.config(),
                    )
                })?;
                (added, Some((written.file, restart)))
            }
        };
        let view = self
            .insert_with_file(
                account,
                command,
                records,
                credential,
                None,
                settled_file,
                minted,
            )
            .await?;
        if minted && auth_kind == AuthKind::OAuth && upstream.is_none() {
            self.notify_sign_in_for_sync(account);
        }
        Ok(view)
    }

    pub(super) async fn replace_api_key(
        &self,
        account: AccountId,
        key: AccessToken,
    ) -> Result<AccountView, Error> {
        let command = Command::CredentialReplaced { account };
        let records = self.with(|state, _, _| {
            let found = state
                .pool
                .account(account)
                .ok_or(tug_domain::Error::UnknownAccount(account))?;
            if found.auth_kind() != AuthKind::ApiKey {
                return Err(Error::NotApiKeyAccount(account));
            }
            Ok::<_, Error>(prepare(&state.pool, &command)?)
        })?;
        let credential = Credential::api_key(key);
        let written = credential.clone();
        self.save(|done| Save::Credential {
            account,
            credential: written,
            done,
        })
        .await?;
        let saved = if records.is_empty() {
            Ok(())
        } else {
            self.save(|done| Save::Records {
                records,
                done,
                gate: None,
            })
            .await
        };
        let view = self.with(|state, changed, now| {
            if saved.is_ok() {
                changed.absorb(apply(&mut state.pool, &command, now)?);
            }
            state.logins.insert(account, Login::new(credential));
            state.sync_account_metadata(account);
            changed.event(Event::LoginReplaced { account });
            view::account(state, account, now)
                .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))
        })?;
        self.inner().net.evict_lane(account);
        saved.map_err(Error::NotSaved)?;
        Ok(view)
    }

    /// Persists a newly added account in two phases: credential first, pool
    /// record second, and in-memory state last.
    ///
    /// Returns the account view once installed. If writing the pool record
    /// fails, the credential is removed again, or restored to `leave` when an
    /// import already rotated tokens under this ID so the next start can adopt
    /// them.
    pub(crate) async fn insert(
        &self,
        account: AccountId,
        command: Command,
        records: Vec<Record>,
        credential: Credential,
        leave: Option<Credential>,
    ) -> Result<AccountView, Error> {
        self.insert_with_file(account, command, records, credential, leave, None, true)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_with_file(
        &self,
        account: AccountId,
        command: Command,
        records: Vec<Record>,
        credential: Credential,
        leave: Option<Credential>,
        settled_file: Option<(ConfigFile, Vec<&'static str>)>,
        minted: bool,
    ) -> Result<AccountView, Error> {
        let kept = credential.clone();
        self.save(|done| Save::Credential {
            account,
            credential: kept,
            done,
        })
        .await?;
        if let Err(not) = self
            .save(|done| Save::Records {
                records,
                done,
                gate: None,
            })
            .await
        {
            // The account was never added: its tokens come off the file
            // again, under the ID that was minted for it and is never used
            // again, unless they are an import's renewed tokens, which
            // nothing else holds.
            let undone = match leave {
                Some(credential) => {
                    self.save(|done| Save::Credential {
                        account,
                        credential,
                        done,
                    })
                    .await
                }
                None => {
                    self.save(|done| Save::RemoveCredential { account, done })
                        .await
                }
            };
            if let Err(also) = undone {
                tracing::error!(%account, %also, "the credential of an account that was not added is still in the credentials file");
            }
            return Err(Error::NotSaved(not));
        }
        let view = self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            if let Some((file, restart)) = settled_file {
                settle(state, changed, now, file, restart, false, true)?;
            }
            let login = if minted {
                Login::new_minted(credential)
            } else {
                Login::new(credential)
            };
            state.logins.insert(account, login);
            state.sync_account_metadata(account);
            view::account(state, account, now)
                .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))
        })?;
        self.sync_egress_from_config(false);
        Ok(view)
    }

    /// Sets `routing` on `account` atomically after creation (used by
    /// `POST /v1/accounts` when `routing` is provided).
    ///
    /// # Errors
    ///
    /// Same as [`Core::edit`], including [`Error::InvalidRouting`] if `routing`
    /// points at Tug's own proxy listener.
    pub async fn set_account_routing(
        &self,
        account: AccountId,
        routing: Option<RoutingUrl>,
    ) -> Result<AccountView, Error> {
        let edited = self
            .edit(vec![crate::SettingsEdit::AccountRouting {
                account,
                routing,
            }])
            .await?;
        edited
            .accounts
            .into_iter()
            .next()
            .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))
    }

    /// Sets or clears `upstream` (`accounts.<name>.upstream`) on `account`.
    ///
    /// # Errors
    ///
    /// Same as [`Core::edit`].
    pub async fn set_account_upstream(
        &self,
        account: AccountId,
        upstream: Option<UpstreamUrl>,
    ) -> Result<AccountView, Error> {
        let edited = self
            .edit(vec![crate::SettingsEdit::AccountUpstream {
                account,
                upstream,
            }])
            .await?;
        edited
            .accounts
            .into_iter()
            .next()
            .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))
    }
}

/// A new OAuth account `account` named `name`, of `provider` with `plan`: its
/// ID, the command that adds it with the settings file's priority and
/// thresholds for its name, and the records it saves.
pub(crate) fn adding(
    state: &State,
    account: AccountId,
    name: AccountName,
    provider: Provider,
    plan: Plan,
) -> Result<(AccountId, Command, Vec<Record>), Error> {
    adding_with_kind(
        state,
        account,
        name,
        provider,
        AuthKind::OAuth,
        plan,
        state.file.config(),
    )
}

fn adding_with_kind(
    state: &State,
    account: AccountId,
    name: AccountName,
    provider: Provider,
    auth_kind: AuthKind,
    plan: Plan,
    config: &tug_config::Config,
) -> Result<(AccountId, Command, Vec<Record>), Error> {
    let settings = config.account(&name).to_domain_settings();
    let new = NewAccount::new(account, provider, name, settings, plan).with_auth_kind(auth_kind);
    let command = Command::Add(new);
    let records = prepare(&state.pool, &command)?;
    Ok((account, command, records))
}
