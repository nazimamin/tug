//! Persists a completed sign-in by updating a matching account or adding a new one.
//!
//! When a second organization under the same email is added, the existing
//! account keeps its name while the new account is disambiguated. New tokens
//! are always written to `credentials.json` before taking effect in memory.

use tug_domain::{AccountId, AccountName, AuthKind, Command, Plan, Provider, Text, apply, prepare};
use tug_providers::{Identity, Profile};

use super::identify::Read;
use super::target::{self, OnFile};
use super::{NewTokens, SignInRouting, SignedIn};
use crate::core::{Core, State};
use crate::error::Error;
use crate::event::Event;
use crate::login::{Credential, Login, Source};
use crate::queue::adding;
use crate::save::Save;
use crate::view::{self, AccountView};

/// What a sign-in hands the queue to save. Its `Debug` prints no token and
/// no email address.
#[derive(Debug, Clone)]
pub(crate) struct SignInSave {
    /// Which provider this account belongs to.
    pub(crate) provider: Provider,
    /// The name given for the account.
    pub(crate) name: Option<AccountName>,
    /// The tokens.
    pub(crate) tokens: NewTokens,
    /// The profile, when it was read.
    pub(crate) profile: Option<Profile>,
    /// Why the profile could not identify the account, when a name stands
    /// in for it.
    pub(crate) unidentified: Option<Text>,
    /// How the tokens came.
    pub(crate) source: Source,
    /// For an import that renewed its tokens, the ID their copy is on file
    /// under: an account it adds takes that ID, and one on file that takes
    /// the tokens leaves the copy to be taken off the file.
    pub(crate) copy: Option<AccountId>,
    /// Explicit `--routing` change to persist onto the saved account.
    pub(crate) routing: SignInRouting,
}

/// What the save does, as one hold of the lock found it.
enum Found {
    /// The account on file whose tokens the sign-in replaces, with the new
    /// credential, the one it holds now when it holds one, and the plan to keep.
    Replace(Box<FoundReplace>),
    /// A new account, under this name.
    Add {
        name: AccountName,
        credential: Box<Credential>,
    },
}

struct FoundReplace {
    account: AccountId,
    credential: Credential,
    held: Option<Credential>,
    plan: Plan,
}

impl SignInSave {
    /// The copy an import kept of its renewed tokens, as it was written
    /// before the profile read.
    fn copy(&self) -> Option<(AccountId, Credential)> {
        self.copy.map(|account| {
            let name = self.name.clone();
            (
                account,
                Credential::renewed_import(self.tokens.clone(), name),
            )
        })
    }
}

impl Core {
    /// Saves a sign-in's account: the queue's job, and at a stop the
    /// import's renewal's own. It answers the account as it stands once
    /// saved.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] with `NameTaken` when an account to add has the
    /// name of another, before any write, and [`Error::NotSaved`] when a
    /// write failed.
    pub(crate) async fn save_sign_in(&self, save: SignInSave) -> Result<SignedIn, Error> {
        let copy = save.copy();
        let SignInSave {
            provider,
            name,
            tokens,
            profile,
            unidentified,
            source,
            copy: _,
            routing,
        } = save;
        let plan = profile
            .as_ref()
            .map(|profile| profile.plan().clone())
            .unwrap_or_default();
        let credential = Credential::signed_in(tokens, profile.as_ref(), source);
        let renewed = copy.is_some();
        let found = self.with(|state, _, _| {
            found(state, provider, name.as_ref(), &plan, credential, renewed)
        })?;
        let (account, added) = match found {
            Found::Replace(found) => {
                let FoundReplace {
                    account,
                    credential,
                    held,
                    plan,
                } = *found;
                let view = self.replace(account, credential, held, plan).await?;
                if let Some((copy, _)) = copy {
                    self.drop_copy(copy).await;
                }
                (view, false)
            }
            Found::Add { name, credential } => {
                let (account, command, records) = self.with(|state, _, now| {
                    let account = match &copy {
                        Some((copy, _)) => *copy,
                        None => AccountId::from(state.mint(now)),
                    };
                    adding(state, account, name, provider, plan)
                })?;
                let leave = copy.map(|(_, copy)| copy);
                let view = self
                    .insert(account, command, records, *credential, leave)
                    .await?;
                (view, true)
            }
        };
        let mut account = account;
        if let Some(new_routing) = match routing {
            SignInRouting::Keep => None,
            SignInRouting::Set(url) => Some(Some(url)),
            SignInRouting::Clear => Some(None),
        } {
            let id = account.account().id();
            if let Ok(edited) = self
                .edit_settings(vec![crate::SettingsEdit::AccountRouting {
                    account: id,
                    routing: new_routing,
                }])
                .await
                && let Some(updated) = edited.accounts.into_iter().next()
            {
                account = updated;
            }
        }
        self.notify_sign_in_for_sync(account.account().id());
        Ok(SignedIn {
            account,
            added,
            unidentified,
        })
    }

    /// Replaces `account`'s credential with `credential` and applies `plan`.
    ///
    /// Persistence proceeds in three crash-safe steps after preparing the merged
    /// credential under lock:
    ///
    /// 1. Write `credential` to `credentials.json` and await acknowledgment.
    /// 2. Write any domain records produced by `Command::SignedIn` (clearing
    ///    error health and updating the plan) and await acknowledgment. If this
    ///    write fails, the in-memory login still adopts the persisted tokens
    ///    while returning [`Error::NotSaved`].
    /// 3. Under lock, apply `Command::SignedIn`, swap the in-memory [`Login`]
    ///    (clearing any dead refresh guard, hold, and failed status), and emit
    ///    `Event::LoginReplaced` to wake held requests.
    ///
    /// The account keeps its existing ID and name. If a concurrent token refresh
    /// raced between preparing the credential and step 3, the new login is
    /// marked unsaved and flushed again immediately.
    async fn replace(
        &self,
        account: AccountId,
        credential: Credential,
        held: Option<Credential>,
        plan: Plan,
    ) -> Result<AccountView, Error> {
        let written = credential.clone();
        self.save(|done| Save::Credential {
            account,
            credential: written,
            done,
        })
        .await?;
        let command = Command::SignedIn { account, plan };
        let records = self.with(|state, _, _| prepare(&state.pool, &command))?;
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
        let (view, raced) = self.with(|state, changed, now| {
            if saved.is_ok() {
                changed.absorb(apply(&mut state.pool, &command, now)?);
            }
            let raced = state.logins.get(&account).map(Login::credential) != held.as_ref();
            state
                .logins
                .insert(account, Login::signed_in(credential, !raced));
            state.sync_account_metadata(account);
            changed.event(Event::LoginReplaced { account });
            let view = view::account(state, account, now)
                .ok_or(Error::Domain(tug_domain::Error::UnknownAccount(account)))?;
            Ok::<_, Error>((view, raced))
        })?;
        self.inner().net.evict_lane(account);
        if raced {
            self.save_unsaved().await;
        }
        saved.map_err(Error::NotSaved)?;
        Ok(view)
    }
}

impl Core {
    /// Whether the account an import of `tokens` belongs to, by the profile
    /// `read` gave and the name `given`, has a login on file whose access token
    /// expires later. The account is found as the save finds it, so a profile
    /// that could not be read, or that names nobody, finds the account of the
    /// name given. An import that renewed is never older: its tokens are the
    /// newest there are. A 401 finds no account, since the import fails on it.
    pub(super) fn older_than_on_file(
        &self,
        provider: Provider,
        given: Option<&AccountName>,
        tokens: &NewTokens,
        read: &Read,
    ) -> bool {
        let unknown = Identity::default();
        let (identity, email) = match read {
            Read::Profile(profile) => (profile.identity(), profile.email()),
            Read::Unread(_) => (&unknown, None),
            Read::Rejected(_) => return false,
        };
        self.with(|state, _, _| {
            let names = state.pool.accounts().iter().map(tug_domain::Account::name);
            let Ok(name) = target::new_name(given, email, names) else {
                return false;
            };
            target::find(&on_file(state, provider), &name, identity)
                .and_then(|account| state.logins.get(&account))
                .is_some_and(|login| {
                    // Switching between long-lived and renewable OAuth is
                    // always a mode change and never rejected as staler.
                    login.credential().is_long_lived() == tokens.long_lived
                        && login.credential().expires_at() > tokens.expires_at
                })
        })
    }
}

/// Collects existing OAuth accounts for `provider` together with their stored
/// identity metadata for upsert target matching.
fn on_file(state: &State, provider: Provider) -> Vec<OnFile<'_>> {
    state
        .pool
        .accounts()
        .iter()
        .filter(|account| account.provider() == provider && account.auth_kind() == AuthKind::OAuth)
        .map(|account| OnFile {
            id: account.id(),
            name: account.name(),
            identity: state
                .logins
                .get(&account.id())
                .map(|login| login.credential().identity()),
        })
        .collect()
}

/// What a sign-in of `credential` saves for `provider`, under the name given:
/// the account it belongs to among `provider`'s accounts, each with the
/// identity its credential on file states, or a new one.
fn found(
    state: &State,
    provider: Provider,
    given: Option<&AccountName>,
    plan: &Plan,
    credential: Credential,
    renewed: bool,
) -> Result<Found, Error> {
    let on_file = on_file(state, provider);
    let lookup_name = target::new_name(
        given,
        credential.email(),
        state.pool.accounts().iter().map(tug_domain::Account::name),
    )?;
    let identity = credential.identity();
    if let Some(account) = target::find(&on_file, &lookup_name, identity) {
        let held = state
            .logins
            .get(&account)
            .map(|login| login.credential().clone());
        let preserved_plan = if credential.is_long_lived() {
            // Long-lived sign-ins skip `/api/oauth/profile`, so replacing an
            // existing account keeps its previously known plan instead of
            // clearing it.
            state
                .pool
                .account(account)
                .map(|existing| existing.plan().clone())
                .unwrap_or_else(|| plan.clone())
        } else {
            plan.clone()
        };
        let credential = match &held {
            Some(held) => credential.merged(held),
            None => credential,
        };
        return Ok(Found::Replace(Box::new(FoundReplace {
            account,
            credential,
            held,
            plan: preserved_plan,
        })));
    }
    let name = target::new_name_for_provider(
        provider,
        given,
        credential.email(),
        plan,
        state.pool.accounts().iter().map(tug_domain::Account::name),
    )?;
    let name = if provider == Provider::Anthropic
        && given.is_none()
        && target::second_organization(&on_file, identity)
    {
        target::with_organization(&name, identity)
    } else {
        name
    };
    let taken = |name: &AccountName| state.pool.accounts().iter().any(|on| on.name() == name);
    let name = if renewed && taken(&name) {
        target::numbered(state.pool.accounts().iter().map(tug_domain::Account::name))?
    } else {
        name
    };
    Ok(Found::Add {
        name,
        credential: Box::new(credential),
    })
}
