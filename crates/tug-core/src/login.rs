//! In-memory account credentials and token freshness checks.
//!
//! Tracks each account's active tokens and decides before dispatch (or after an
//! upstream `401`) whether a token is ready to send, waiting on an in-flight
//! refresh, or due for renewal. Background refresh tasks live in [`renew`].

pub(crate) mod renew;

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tug_domain::{AccountId, AccountName, NotRenewed, Provider, Text, Time};
use tug_providers::{AccessToken, AccountUuid, Identity, OrgUuid, Profile, RefreshToken};

use crate::error::Error;
use crate::sign_in::NewTokens;

/// Remaining lifetime below which an access token is proactively refreshed.
const PROACTIVE_RENEW_MARGIN: Duration = tug_providers::RENEW_AHEAD;
/// Minimum interval after a successful refresh before a `401` triggers another forced refresh.
const FORCED_RENEW_COOLDOWN: Duration = Duration::from_secs(10);
/// Schema version written and read by [`Credential::body`].
const BODY_VERSION: u32 = 1;
/// Error detail recorded when an account starts without stored credentials.
const NO_CREDENTIAL: &str = "no credential on file";
/// JSON field marking a temporary copy of tokens renewed during import before the account exists.
const RENEWED_IMPORT: &str = "renewed_import";

/// One account's tokens, and what else is kept with them: when the refresh
/// token lapses, who the account is, its email address, and how it was
/// added. The wiring maps it to and from the store's credential. Its `Debug`
/// prints no token, no email address and no name.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    access: AccessToken,
    refresh: Option<RefreshToken>,
    expires_at: Time,
    refresh_expires_at: Option<Time>,
    identity: Identity,
    email: Option<Text>,
    source: Option<Source>,
    /// Whether this credential is a 1-year `user:inference` OAuth token minted
    /// by `tug login --long-lived`. Long-lived credentials carry no refresh
    /// token and cannot call the profile, usage, or banked-reset endpoints.
    long_lived: bool,
    /// Set on the copy an import writes of tokens it renewed, before it knows
    /// the account they belong to. A start that finds such a copy with no
    /// account adds the account.
    awaits_account: Option<Awaiting>,
}

/// What the copy of an import's renewed tokens keeps until the import has
/// saved its account: the name the import was given.
#[derive(Clone, PartialEq, Eq)]
struct Awaiting {
    name: Option<AccountName>,
}

/// How an account's OAuth tokens originally entered Tug.
///
/// Persisted in [`Credential::body`] and replaced if a later sign-in overwrites
/// the account's tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// `tug login`.
    Login,
    /// `tug import claude-code`.
    Import,
}

impl Source {
    /// The word the credential's body keeps it under.
    fn word(self) -> &'static str {
        match self {
            Source::Login => "login",
            Source::Import => "import",
        }
    }

    /// The source a body's word names, or `None` for a word this core does
    /// not know, which reads as unknown.
    fn of(word: &str) -> Option<Source> {
        [Source::Login, Source::Import]
            .into_iter()
            .find(|source| source.word() == word)
    }
}

impl Credential {
    /// What is kept beside the tokens, as a versioned JSON body that the
    /// store keeps unread: version 1 holds `refresh_expires_at` in epoch
    /// milliseconds, `account_uuid`, `org_uuid`, `org_name` and `email`, each
    /// `null` when unknown, and `source`, `login` or `import`, only when it
    /// is known. The copy an import keeps of tokens it renewed also holds
    /// `renewed_import`, an object with the `name` the import was given, or
    /// `null`.
    #[must_use]
    pub fn body(&self) -> (u32, Value) {
        let text = |text: Option<&str>| text.map_or(Value::Null, Value::from);
        let mut body = json!({
            "refresh_expires_at": self.refresh_expires_at.map(Time::as_millis),
            "account_uuid": text(self.identity.account().map(AccountUuid::as_str)),
            "org_uuid": text(self.identity.org().map(OrgUuid::as_str)),
            "org_name": text(self.identity.org_name().map(Text::as_str)),
            "email": text(self.email.as_ref().map(Text::as_str)),
        });
        if let Some(fields) = body.as_object_mut() {
            if let Some(workspace_id) = self.identity.workspace_id() {
                fields.insert(
                    "workspace_id".to_owned(),
                    Value::from(workspace_id.as_str()),
                );
            }
            if let Some(codex_account) = self.identity.codex_account_id() {
                fields.insert(
                    "codex_account_id".to_owned(),
                    Value::from(codex_account.as_str()),
                );
            }
            if let Some(codex_user) = self.identity.codex_user_id() {
                fields.insert("codex_user_id".to_owned(), Value::from(codex_user.as_str()));
            }
            if let Some(source) = self.source {
                fields.insert("source".to_owned(), Value::from(source.word()));
            }
            if self.long_lived {
                fields.insert("long_lived".to_owned(), Value::from(true));
            }
            if let Some(awaiting) = &self.awaits_account {
                let name = text(awaiting.name.as_ref().map(AccountName::as_str));
                fields.insert(RENEWED_IMPORT.to_owned(), json!({ "name": name }));
            }
        }
        (BODY_VERSION, body)
    }

    /// The credential the store kept: the access token `access`, which
    /// expires at `expires_at`, the refresh token `refresh` when there is
    /// one, and the body [`Credential::body`] wrote, with its `version`. A
    /// field the body leaves out, or holds as `null`, is unknown.
    ///
    /// # Errors
    ///
    /// [`Error::Credential`], naming the field, when a token is empty or not
    /// visible ASCII, the body's version is not 1 or the body is not an
    /// object, or a field of the body has the wrong type or an ID the wrong
    /// shape.
    pub fn from_stored(
        access: &str,
        refresh: Option<&str>,
        expires_at: Time,
        version: u32,
        body: &Value,
    ) -> Result<Credential, Error> {
        if version != BODY_VERSION || !body.is_object() {
            return Err(Error::Credential("body"));
        }
        let access = AccessToken::new(access).map_err(|_| Error::Credential("access token"))?;
        let refresh = refresh
            .map(RefreshToken::new)
            .transpose()
            .map_err(|_| Error::Credential("refresh token"))?;
        let refresh_expires_at = match body.get("refresh_expires_at") {
            None | Some(Value::Null) => None,
            Some(at) => Some(Time::from_millis(
                at.as_i64()
                    .ok_or(Error::Credential("refresh token's lapse"))?,
            )),
        };
        let account = field(body, "account_uuid")?
            .map(AccountUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("account UUID"))?;
        let org = field(body, "org_uuid")?
            .map(OrgUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("organization UUID"))?;
        let org_name = field(body, "org_name")?.and_then(Text::new);
        let workspace_id = match field(body, "workspace_id")? {
            None => None,
            Some(raw) => Some(
                tug_providers::parse_workspace_id(raw).ok_or(Error::Credential("workspace ID"))?,
            ),
        };
        let codex_account = field(body, "codex_account_id")?
            .map(AccountUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("codex account ID"))?;
        let codex_user = field(body, "codex_user_id")?
            .map(AccountUuid::try_from)
            .transpose()
            .map_err(|_| Error::Credential("codex user ID"))?;
        let identity = if codex_account.is_some() || codex_user.is_some() {
            Identity::codex(codex_account, codex_user)
        } else {
            Identity::new(account, org, org_name).with_workspace_id(workspace_id)
        };
        let email = field(body, "email")?.and_then(Text::new);
        let source = field(body, "source")?.and_then(Source::of);
        let long_lived = match body.get("long_lived") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(Error::Credential("long_lived")),
        };
        // Long-lived tokens are inference-only and never carry a refresh token.
        let (refresh, refresh_expires_at) = if long_lived {
            (None, None)
        } else {
            (refresh, refresh_expires_at)
        };
        let awaits_account = match body.get(RENEWED_IMPORT) {
            None | Some(Value::Null) => None,
            Some(marked @ Value::Object(_)) => Some(Awaiting {
                // A name this core would refuse is left for the start to
                // replace with a free one.
                name: field(marked, "name")?.and_then(|name| AccountName::new(name).ok()),
            }),
            Some(_) => return Err(Error::Credential(RENEWED_IMPORT)),
        };
        Ok(Credential {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            identity,
            email,
            source,
            long_lived,
            awaits_account,
        })
    }

    /// The access token.
    #[must_use]
    pub fn access(&self) -> &AccessToken {
        &self.access
    }

    /// The refresh token, when the account has one.
    #[must_use]
    pub fn refresh(&self) -> Option<&RefreshToken> {
        self.refresh.as_ref()
    }

    /// When the access token expires.
    #[must_use]
    pub fn expires_at(&self) -> Time {
        self.expires_at
    }

    /// When the refresh token lapses, when known.
    #[must_use]
    pub fn refresh_expires_at(&self) -> Option<Time> {
        self.refresh_expires_at
    }

    /// Who the account is.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The account's email address, when the profile gave one. It is never
    /// logged.
    pub(crate) fn email(&self) -> Option<&Text> {
        self.email.as_ref()
    }

    /// How the tokens came to the server, when that is known.
    pub(crate) fn source(&self) -> Option<Source> {
        self.source
    }

    /// Whether this credential was minted with `tug login --long-lived`.
    #[must_use]
    pub fn is_long_lived(&self) -> bool {
        self.long_lived
    }

    /// Whether this is the copy an import wrote of tokens it renewed, before
    /// it knew their account. A start that finds one with no account adds
    /// the account ([`adopted_name`](crate::adopted_name)).
    #[must_use]
    pub fn awaits_account(&self) -> bool {
        self.awaits_account.is_some()
    }

    /// The name the import that wrote this copy was given, when it was given
    /// one that is a name.
    #[must_use]
    pub fn import_name(&self) -> Option<&AccountName> {
        self.awaits_account
            .as_ref()
            .and_then(|awaiting| awaiting.name.as_ref())
    }

    /// This credential as the account it belongs to keeps it: without the
    /// mark of an import's copy.
    #[must_use]
    pub fn claimed(self) -> Credential {
        Credential {
            awaits_account: None,
            ..self
        }
    }

    /// The copy an import writes of `tokens`, which it renewed, before it
    /// reads the profile: nothing is known of who the account is, and `name`
    /// is the name the import was given.
    pub(crate) fn renewed_import(tokens: NewTokens, name: Option<AccountName>) -> Credential {
        Credential {
            awaits_account: Some(Awaiting { name }),
            ..Credential::signed_in(tokens, None, Source::Import)
        }
    }

    /// Builds a credential holding a raw provider API key. Stored only in
    /// `credentials.json` (`0600`) with no refresh token and `expires_at = 0`.
    #[must_use]
    pub fn api_key(key: AccessToken) -> Credential {
        Credential {
            access: key,
            refresh: None,
            expires_at: Time::from_millis(0),
            refresh_expires_at: None,
            identity: Identity::default(),
            email: None,
            source: None,
            long_lived: false,
            awaits_account: None,
        }
    }

    /// The credential a sign-in saves: its `tokens`, who `profile` says the
    /// account is, and how the tokens came. Without a profile nothing is
    /// known of who it is.
    pub(crate) fn signed_in(
        tokens: NewTokens,
        profile: Option<&Profile>,
        source: Source,
    ) -> Credential {
        let NewTokens {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            long_lived,
        } = tokens;
        let (refresh, refresh_expires_at) = if long_lived {
            (None, None)
        } else {
            (refresh, refresh_expires_at)
        };
        Credential {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            identity: profile
                .map(|profile| profile.identity().clone())
                .unwrap_or_default(),
            email: profile.and_then(|profile| profile.email().cloned()),
            source: Some(source),
            long_lived,
            awaits_account: None,
        }
    }

    /// This credential, with each field of who the account is that it does not
    /// know taken from `on_file`, the credential of the account whose tokens it
    /// replaces: a profile that did not give a field, or that could not be
    /// read, does not erase what is known. The email address is kept the same
    /// way.
    pub(crate) fn merged(self, on_file: &Credential) -> Credential {
        let identity = merge_identity(&self.identity, &on_file.identity);
        let email = self.email.clone().or_else(|| on_file.email.clone());
        Credential {
            identity,
            email,
            ..self
        }
    }

    /// Builds a credential for an account newly added from `callback.net` token
    /// sync.
    pub(crate) fn from_sync(
        access: AccessToken,
        refresh: Option<RefreshToken>,
        expires_at: Time,
        refresh_expires_at: Option<Time>,
        identity: Identity,
    ) -> Credential {
        Credential {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            identity,
            email: None,
            source: None,
            long_lived: false,
            awaits_account: None,
        }
    }

    /// Builds a credential newly read from an `accounts.<name>.import_from`
    /// external credential file.
    pub(crate) fn from_import_sync(
        access: AccessToken,
        refresh: Option<RefreshToken>,
        expires_at: Time,
        refresh_expires_at: Option<Time>,
        identity: Identity,
        email: Option<Text>,
    ) -> Credential {
        Credential {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            identity,
            email,
            source: Some(Source::Import),
            long_lived: false,
            awaits_account: None,
        }
    }

    /// Adopts tokens refreshed from an `accounts.<name>.import_from` file onto
    /// an existing credential, preserving already-known identity/email while
    /// clearing any prior `long_lived` flag.
    pub(crate) fn adopted_from_import_sync(
        &self,
        access: AccessToken,
        refresh: Option<RefreshToken>,
        expires_at: Time,
        refresh_expires_at: Option<Time>,
        identity: &Identity,
        email: Option<&Text>,
    ) -> Credential {
        let identity = merge_identity(identity, &self.identity);
        let email = email.cloned().or_else(|| self.email.clone());
        Credential {
            access,
            refresh,
            expires_at,
            refresh_expires_at,
            identity,
            email,
            source: Some(Source::Import),
            long_lived: false,
            awaits_account: None,
        }
    }

    /// Adopts synced tokens from `callback.net` onto an existing credential,
    /// preserving any already-known identity fields, email, and source.
    pub(crate) fn adopted_from_sync(
        &self,
        access: AccessToken,
        refresh: RefreshToken,
        expires_at: Time,
        refresh_expires_at: Option<Time>,
        identity: &Identity,
    ) -> Credential {
        let identity = merge_identity(identity, &self.identity);
        Credential {
            access,
            refresh: Some(refresh),
            expires_at,
            refresh_expires_at: refresh_expires_at.or(self.refresh_expires_at),
            identity,
            email: self.email.clone(),
            source: self.source,
            long_lived: false,
            awaits_account: None,
        }
    }

    /// Returns a copy of this credential with identity and email filled in
    /// from `profile` while keeping its tokens, expiry, source, and any
    /// already-known identity fields.
    pub(crate) fn with_profile(&self, profile: &Profile) -> Credential {
        let identity = merge_identity(profile.identity(), &self.identity);
        let email = profile.email().cloned().or_else(|| self.email.clone());
        Credential {
            access: self.access.clone(),
            refresh: self.refresh.clone(),
            expires_at: self.expires_at,
            refresh_expires_at: self.refresh_expires_at,
            identity,
            email,
            source: self.source,
            long_lived: self.long_lived,
            awaits_account: None,
        }
    }
}

/// Merges a newer identity onto an existing one, keeping known fields from
/// either side for both Anthropic and Codex identities.
fn merge_identity(new: &Identity, old: &Identity) -> Identity {
    let codex_account = new.codex_account_id().or(old.codex_account_id()).cloned();
    let codex_user = new.codex_user_id().or(old.codex_user_id()).cloned();
    if codex_account.is_some() || codex_user.is_some() {
        Identity::codex(codex_account, codex_user)
    } else {
        Identity::new(
            new.account().or(old.account()).cloned(),
            new.org().or(old.org()).cloned(),
            new.org_name().or(old.org_name()).cloned(),
        )
        .with_workspace_id(new.workspace_id().or(old.workspace_id()).cloned())
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("expires_at", &self.expires_at)
            .field("renewable", &self.refresh.is_some())
            .field("long_lived", &self.long_lived)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("awaits_account", &self.awaits_account())
            .finish_non_exhaustive()
    }
}

/// The text field `key` of `body`, when it is there and not `null`.
fn field<'b>(body: &'b Value, key: &'static str) -> Result<Option<&'b str>, Error> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(Error::Credential(key)),
    }
}

/// An account's login in memory: its tokens, and what is known about
/// renewing them. Its `Debug` prints no token.
#[derive(Debug)]
pub(crate) struct Login {
    credential: Credential,
    /// The refresh token held was refused, so it is not sent again. A new
    /// sign-in brings a new login, and an operator's enable clears it.
    dead: Option<NotRenewed>,
    /// The exact refresh token upstream permanently rejected, kept redacted so
    /// `callback.net` sync can compare and empty a stale store row without
    /// reviving a rejected token.
    dead_refresh: Option<RefreshToken>,
    /// Refreshes wait until then after a failure.
    held_until: Option<Time>,
    /// The token endpoint's status at the last failed refresh of these tokens,
    /// for the pool's 503.
    failed_status: Option<u16>,
    /// When the tokens were last renewed in this process.
    renewed_at: Option<Time>,
    /// The last refresh started, which says `true` once it has ended, as
    /// does a task that stopped without a word.
    renewing: Option<watch::Receiver<bool>>,
    /// The credentials file does not have these tokens yet.
    unsaved: bool,
    /// Whether these tokens were minted in this process (via live refresh or
    /// sign-in/import/API add) rather than loaded from disk or adopted from
    /// `callback.net`.
    minted: bool,
    /// When the upkeep job last warned that the refresh token lapses soon.
    warned_at: Option<Time>,
    /// When the upkeep job last tried to backfill a missing profile identity.
    profile_checked_at: Option<Time>,
}

/// What the token check says of an account's login before a request goes
/// out on it.
#[derive(Debug)]
pub(crate) enum Check {
    /// The token may go out.
    Ready,
    /// It may not, for this reason.
    Failed(NotRenewed),
    /// A refresh is under way: wait for it, and check again.
    Wait(watch::Receiver<bool>),
    /// Start a refresh, wait for it, and check again.
    Renew,
}

/// What the forced renewal after a 401 does.
#[derive(Debug)]
pub(crate) enum Forced {
    /// Nothing more: choose again, and the request goes out with the token
    /// the login holds.
    Done,
    /// The token could not be renewed, for this reason.
    Failed(NotRenewed),
    /// A refresh is under way: wait for it, and look again.
    Wait(watch::Receiver<bool>),
    /// Start a refresh, wait for it, and look again.
    Renew,
}

/// One refresh, as the request that starts it hands it to its task: the
/// account, its provider, the refresh token sent, the lapse date held for it,
/// and where the task says it has ended.
#[derive(Debug)]
pub(crate) struct Renewal {
    pub(crate) account: AccountId,
    pub(crate) provider: Provider,
    pub(crate) sent: RefreshToken,
    pub(crate) lapse: Option<Time>,
    pub(crate) force: bool,
    pub(crate) done: watch::Sender<bool>,
}

impl Login {
    /// A login for `credential`. A login in memory belongs to its account,
    /// so it never carries the mark of an import's copy, and every later
    /// write of its tokens drops that mark from the file.
    pub(crate) fn new(credential: Credential) -> Login {
        Login {
            credential: credential.claimed(),
            dead: None,
            dead_refresh: None,
            held_until: None,
            failed_status: None,
            renewed_at: None,
            renewing: None,
            unsaved: false,
            minted: false,
            warned_at: None,
            profile_checked_at: None,
        }
    }

    /// A login whose tokens were freshly supplied or minted in this process
    /// (eligible to push on the next `callback.net` sync pass).
    pub(crate) fn new_minted(credential: Credential) -> Login {
        Login {
            minted: true,
            ..Login::new(credential)
        }
    }

    /// A login for the tokens a sign-in brought, which are on file when the
    /// store has said so. Tokens that are not are written again by the
    /// upkeep.
    pub(crate) fn signed_in(credential: Credential, on_file: bool) -> Login {
        Login {
            unsaved: !on_file,
            minted: true,
            ..Login::new(credential)
        }
    }

    /// Whether these tokens were minted in this process.
    pub(crate) fn is_minted(&self) -> bool {
        self.minted
    }

    /// The refresh token text that upstream permanently rejected, if any.
    pub(crate) fn dead_refresh(&self) -> Option<&str> {
        self.dead_refresh.as_ref().map(RefreshToken::expose)
    }

    /// Installs tokens adopted from `callback.net`, clearing error holds and
    /// keeping `minted = false` so this install does not re-push them.
    pub(crate) fn adopt(&mut self, credential: Credential, now: Time, unsaved: bool) {
        self.credential = credential.claimed();
        self.dead = None;
        self.dead_refresh = None;
        self.held_until = None;
        self.failed_status = None;
        self.renewed_at = Some(now);
        self.unsaved = unsaved;
        self.minted = false;
    }

    /// When the upkeep job last warned that the refresh token lapses soon.
    pub(crate) fn warned_at(&self) -> Option<Time> {
        self.warned_at
    }

    /// Remembers that the upkeep job warned at `now`.
    pub(crate) fn warned(&mut self, now: Time) {
        self.warned_at = Some(now);
    }

    /// When the upkeep job last tried to backfill a missing profile identity.
    pub(crate) fn profile_checked_at(&self) -> Option<Time> {
        self.profile_checked_at
    }

    /// Remembers that the upkeep job tried to backfill the profile at `now`.
    pub(crate) fn profile_checked(&mut self, now: Time) {
        self.profile_checked_at = Some(now);
    }

    /// Updates the stored credential in memory (used by profile backfill when
    /// the access token has not changed).
    pub(crate) fn update_credential(&mut self, credential: Credential) {
        self.credential = credential;
    }

    /// The tokens.
    pub(crate) fn credential(&self) -> &Credential {
        &self.credential
    }

    /// When the tokens were last renewed here.
    pub(crate) fn renewed_at(&self) -> Option<Time> {
        self.renewed_at
    }

    /// Until when refreshes wait, when they still do at `now`.
    pub(crate) fn held(&self, now: Time) -> Option<Time> {
        self.held_until.filter(|until| now < *until)
    }

    /// Whether the credentials file lacks these tokens.
    pub(crate) fn unsaved(&self) -> bool {
        self.unsaved
    }

    /// Merges organization and workspace IDs observed on a direct Anthropic
    /// API response. Marks the login unsaved and returns `true` only when
    /// either field changed.
    pub(crate) fn update_response_identity(
        &mut self,
        org: Option<OrgUuid>,
        workspace_id: Option<Text>,
    ) -> bool {
        if self
            .credential
            .identity
            .merge_response_identity(org, workspace_id)
        {
            self.unsaved = true;
            return true;
        }
        false
    }

    /// Marks these tokens as missing from the credentials file, as a failed
    /// write after a refresh leaves them.
    #[cfg(test)]
    pub(crate) fn mark_unsaved(&mut self) {
        self.unsaved = true;
    }

    /// Marks `refresh` as permanently rejected for sync tests.
    #[cfg(test)]
    pub(crate) fn mark_dead_for_test(&mut self, refresh: &str, cause: NotRenewed) {
        self.dead = Some(cause);
        self.dead_refresh = RefreshToken::new(refresh).ok();
    }

    /// Whether this login's refresh token was permanently refused by the
    /// provider.
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.is_some()
    }

    /// Drops what an operator's enable means to try again: the refusal of the
    /// refresh token held.
    pub(crate) fn retry(&mut self) {
        self.dead = None;
        self.dead_refresh = None;
    }

    /// A renewal held for now, until `until`, with the status of the last
    /// failure.
    fn held_for(&self, until: Option<Time>) -> NotRenewed {
        NotRenewed::Held {
            until,
            status: self.failed_status,
        }
    }

    /// Ready while the token has not expired at `now`, else held until
    /// `until`.
    fn unless_expired(&self, now: Time, until: Option<Time>) -> Check {
        if now >= self.credential.expires_at {
            Check::Failed(self.held_for(until))
        } else {
            Check::Ready
        }
    }

    /// The refresh under way: one started that has not said it ended, and
    /// whose task is still there.
    fn under_way(&self) -> Option<&watch::Receiver<bool>> {
        self.renewing
            .as_ref()
            .filter(|renewing| renewing.has_changed().is_ok() && !*renewing.borrow())
    }

    /// Starts a proactive refresh of `account`'s tokens for `provider`: the
    /// refresh token and its lapse date held, and the receiver every request
    /// waits on. `None` when the login has no refresh token.
    pub(crate) fn begin(
        &mut self,
        account: AccountId,
        provider: Provider,
    ) -> Option<(Renewal, watch::Receiver<bool>)> {
        self.begin_with_force(account, provider, false)
    }

    /// Starts a forced refresh after a 401 on `account`'s tokens.
    pub(crate) fn begin_forced(
        &mut self,
        account: AccountId,
        provider: Provider,
    ) -> Option<(Renewal, watch::Receiver<bool>)> {
        self.begin_with_force(account, provider, true)
    }

    fn begin_with_force(
        &mut self,
        account: AccountId,
        provider: Provider,
        force: bool,
    ) -> Option<(Renewal, watch::Receiver<bool>)> {
        let sent = self.credential.refresh.clone()?;
        let (done, ended) = watch::channel(false);
        self.renewing = Some(ended.clone());
        let renewal = Renewal {
            account,
            provider,
            sent,
            lapse: self.credential.refresh_expires_at,
            force,
            done,
        };
        Some((renewal, ended))
    }
}

/// Decides whether `login`'s access token may be sent at `now`.
///
/// Rules are evaluated in order:
///
/// 1. Missing login: fails as a refused grant (`no credential on file`).
/// 2. No refresh token: ready even if expired (a `401` retires the account).
/// 3. Permanently refused refresh token: fails immediately without calling the token endpoint.
/// 4. Active refresh hold: ready while not expired, otherwise held.
/// 5. More than [`PROACTIVE_RENEW_MARGIN`] remaining: ready.
/// 6. Refresh already in flight: wait for it.
/// 7. Otherwise: start a refresh and wait.
///
/// When `waited` is `true`, rules 6 and 7 are skipped (returning ready if not
/// expired, else held) so a request never triggers a second refresh on the same
/// attempt.
pub(crate) fn check(login: Option<&Login>, now: Time, waited: bool) -> Check {
    let Some(login) = login else {
        return Check::Failed(no_credential());
    };
    let credential = &login.credential;
    if credential.refresh.is_none() {
        return Check::Ready;
    }
    if let Some(cause) = &login.dead {
        return Check::Failed(cause.clone());
    }
    if let Some(until) = login.held(now) {
        return login.unless_expired(now, Some(until));
    }
    if credential.expires_at - now > PROACTIVE_RENEW_MARGIN {
        return Check::Ready;
    }
    if waited {
        return login.unless_expired(now, None);
    }
    match login.under_way() {
        Some(renewing) => Check::Wait(renewing.clone()),
        None => Check::Renew,
    }
}

/// Decides how to handle a forced refresh after an upstream `401` for a request
/// that sent `carried`.
///
/// Rules are evaluated in order:
///
/// 1. The login already holds a newer access token: done (retry with it).
/// 2. The refresh token was permanently refused: fail with that cause.
/// 3. Refreshes are currently held: fail as held until the deadline.
/// 4. Renewed less than [`FORCED_RENEW_COOLDOWN`] ago: done (treat the `401` as stale).
/// 5. A refresh is already in flight: wait for it and re-check.
/// 6. Otherwise: start a forced refresh, wait for it, and re-check.
///
/// If `waited` is `true` and the token did not change, fails as held with no
/// deadline.
pub(crate) fn forced(
    login: Option<&Login>,
    carried: &AccessToken,
    now: Time,
    waited: bool,
) -> Forced {
    let Some(login) = login else {
        return Forced::Failed(no_credential());
    };
    if login.credential.access != *carried {
        return Forced::Done;
    }
    if let Some(cause) = &login.dead {
        return Forced::Failed(cause.clone());
    }
    if let Some(until) = login.held(now) {
        return Forced::Failed(login.held_for(Some(until)));
    }
    if login
        .renewed_at
        .is_some_and(|at| now - at < FORCED_RENEW_COOLDOWN)
    {
        return Forced::Done;
    }
    if waited || login.credential.refresh.is_none() {
        return Forced::Failed(login.held_for(None));
    }
    match login.under_way() {
        Some(renewing) => Forced::Wait(renewing.clone()),
        None => Forced::Renew,
    }
}

/// Builds the refusal cause for an account with no tokens on disk.
///
/// Marks the grant as refused so the account enters error until re-authenticated.
/// Because [`NO_CREDENTIAL`] is plain ASCII, [`Text::new`] always succeeds and
/// the held fallback is unreachable.
pub(crate) fn no_credential() -> NotRenewed {
    Text::new(NO_CREDENTIAL).map_or(
        NotRenewed::Held {
            until: None,
            status: None,
        },
        |detail| NotRenewed::GrantRefused { detail },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Time = Time::from_millis(1_800_000_000_000);

    fn credential(refresh: Option<&str>, expires_in: Duration) -> Credential {
        let body = json!({});
        Credential::from_stored("access-a", refresh, NOW + expires_in, 1, &body).unwrap()
    }

    fn login(refresh: bool, expires_in: Duration) -> Login {
        Login::new(credential(refresh.then_some("refresh-a"), expires_in))
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// What a check said, comparable.
    #[derive(Debug, PartialEq, Eq)]
    enum Said {
        Ready,
        Failed(NotRenewed),
        Wait,
        Renew,
        Done,
    }

    fn said(check: Check) -> Said {
        match check {
            Check::Ready => Said::Ready,
            Check::Failed(cause) => Said::Failed(cause),
            Check::Wait(_) => Said::Wait,
            Check::Renew => Said::Renew,
        }
    }

    fn said_forced(forced: Forced) -> Said {
        match forced {
            Forced::Done => Said::Done,
            Forced::Failed(cause) => Said::Failed(cause),
            Forced::Wait(_) => Said::Wait,
            Forced::Renew => Said::Renew,
        }
    }

    fn held_at(until: Option<Time>, status: Option<u16>) -> NotRenewed {
        NotRenewed::Held { until, status }
    }

    /// A login whose refresh is under way, and the sender that ends it.
    fn renewing(expires_in: Duration) -> (Login, watch::Sender<bool>) {
        let mut login = login(true, expires_in);
        let (renewal, _) = login
            .begin(AccountId::from(1), Provider::Anthropic)
            .unwrap();
        (login, renewal.done)
    }

    /// Rows 1 to 7 of the token check, and the check of a request that has
    /// waited for a refresh, which never starts another.
    #[test]
    fn a_token_goes_out_by_the_first_row_that_applies() {
        let held_until = NOW + MINUTE;
        let dead = NotRenewed::GrantRefused {
            detail: Text::new("upstream rejected its refresh token (400)").unwrap(),
        };
        let mut refused = login(true, 60 * MINUTE);
        refused.dead = Some(dead.clone());
        let mut waiting = login(true, 2 * MINUTE);
        waiting.held_until = Some(held_until);
        let mut waited_out = login(true, Duration::ZERO);
        waited_out.held_until = Some(held_until);
        waited_out.failed_status = Some(403);
        let (under_way, _sender) = renewing(2 * MINUTE);
        let (abandoned, sender) = renewing(2 * MINUTE);
        drop(sender);
        let (ended, ending) = renewing(2 * MINUTE);
        ending.send_replace(true);
        let mut failed = login(true, Duration::ZERO);
        failed.failed_status = Some(503);

        let no_credential = NotRenewed::GrantRefused {
            detail: Text::new(NO_CREDENTIAL).unwrap(),
        };
        let rows = [
            ("1: no login", None, NOW, false, Said::Failed(no_credential)),
            (
                "2: no refresh token, expired",
                Some(&login(false, Duration::ZERO)),
                NOW,
                false,
                Said::Ready,
            ),
            (
                "3: refused before",
                Some(&refused),
                NOW,
                false,
                Said::Failed(dead),
            ),
            (
                "4: held, not expired",
                Some(&waiting),
                NOW,
                false,
                Said::Ready,
            ),
            (
                "4: held, expired",
                Some(&waited_out),
                NOW,
                false,
                Said::Failed(held_at(Some(held_until), Some(403))),
            ),
            (
                "5: an hour left",
                Some(&login(true, 60 * MINUTE)),
                NOW,
                false,
                Said::Ready,
            ),
            (
                "5: five minutes and a millisecond left",
                Some(&login(true, 5 * MINUTE + Duration::from_millis(1))),
                NOW,
                false,
                Said::Ready,
            ),
            ("6: under way", Some(&under_way), NOW, false, Said::Wait),
            (
                "6: a task that ended without a word is no refresh under way",
                Some(&abandoned),
                NOW,
                false,
                Said::Renew,
            ),
            (
                "6: a refresh that said it ended is no refresh under way",
                Some(&ended),
                NOW,
                false,
                Said::Renew,
            ),
            (
                "7: five minutes left",
                Some(&login(true, 5 * MINUTE)),
                NOW,
                false,
                Said::Renew,
            ),
            (
                "7: the hold is over",
                Some(&waited_out),
                held_until,
                false,
                Said::Renew,
            ),
            (
                "waited, not expired",
                Some(&under_way),
                NOW,
                true,
                Said::Ready,
            ),
            (
                "waited, expired",
                Some(&failed),
                NOW,
                true,
                Said::Failed(held_at(None, Some(503))),
            ),
        ];
        for (row, login, now, waited, expected) in rows {
            assert_eq!(said(check(login, now, waited)), expected, "{row}");
        }
    }

    /// Rows 1 to 6 of the forced renewal after a 401, and the look of a
    /// request that has waited for a refresh that left the token as it was.
    #[test]
    fn a_forced_renewal_follows_the_first_row_that_applies() {
        let carried = AccessToken::new("access-a").unwrap();
        let other = AccessToken::new("access-b").unwrap();
        let held_until = NOW + MINUTE;
        let dead = NotRenewed::OnHold {
            appeal: tug_domain::Link::new("https://claude.ai/restricted").unwrap(),
        };
        let mut refused = login(true, 60 * MINUTE);
        refused.dead = Some(dead.clone());
        let mut waiting = login(true, 60 * MINUTE);
        waiting.held_until = Some(held_until);
        waiting.failed_status = Some(429);
        let mut renewed = login(true, 60 * MINUTE);
        renewed.renewed_at = Some(NOW - Duration::from_millis(9_999));
        let mut renewed_before = login(true, 60 * MINUTE);
        renewed_before.renewed_at = Some(NOW - Duration::from_secs(10));
        let (under_way, _sender) = renewing(60 * MINUTE);
        let no_credential = NotRenewed::GrantRefused {
            detail: Text::new(NO_CREDENTIAL).unwrap(),
        };
        let fresh = login(true, 60 * MINUTE);
        let rows = [
            (
                "no login",
                None,
                &carried,
                false,
                Said::Failed(no_credential),
            ),
            ("1: another token", Some(&fresh), &other, false, Said::Done),
            (
                "2: refused before",
                Some(&refused),
                &carried,
                false,
                Said::Failed(dead),
            ),
            (
                "3: held",
                Some(&waiting),
                &carried,
                false,
                Said::Failed(held_at(Some(held_until), Some(429))),
            ),
            (
                "4: renewed 9.999 s ago",
                Some(&renewed),
                &carried,
                false,
                Said::Done,
            ),
            (
                "4: renewed 10 s ago",
                Some(&renewed_before),
                &carried,
                false,
                Said::Renew,
            ),
            (
                "5: under way",
                Some(&under_way),
                &carried,
                false,
                Said::Wait,
            ),
            ("6: otherwise", Some(&fresh), &carried, false, Said::Renew),
            (
                "waited, the same token",
                Some(&fresh),
                &carried,
                true,
                Said::Failed(held_at(None, None)),
            ),
            (
                "waited, a new token",
                Some(&fresh),
                &other,
                true,
                Said::Done,
            ),
            (
                "no refresh token",
                Some(&login(false, 60 * MINUTE)),
                &carried,
                false,
                Said::Failed(held_at(None, None)),
            ),
        ];
        for (row, login, carried, waited, expected) in rows {
            assert_eq!(
                said_forced(forced(login, carried, NOW, waited)),
                expected,
                "{row}"
            );
        }
    }

    /// A credential goes into the store's body and comes back the same.
    /// Unknown fields read as unknown, and a body this core did not write is
    /// refused with the field it fails on, never with a token.
    #[test]
    fn a_credential_comes_back_from_its_body() {
        let body = json!({
            "refresh_expires_at": 1_802_592_000_000_i64,
            "account_uuid": "4c39e915-eb47-450d-9bf4-4cbbcd049a08",
            "org_uuid": "11111111-2222-3333-4444-555555555555",
            "org_name": "Example",
            "email": "someone@example.com",
            "source": "import",
        });
        let kept = Credential::from_stored("access-a", Some("refresh-a"), NOW, 1, &body).unwrap();
        let (version, written) = kept.body();
        assert_eq!((version, &written), (1, &body));
        let again =
            Credential::from_stored("access-a", Some("refresh-a"), NOW, version, &written).unwrap();
        assert_eq!(again, kept);
        assert_eq!(kept.access().expose(), "access-a");

        let bare = Credential::from_stored("access-a", None, NOW, 1, &json!({})).unwrap();
        assert_eq!(bare.identity(), &Identity::default());
        assert_eq!(bare.refresh_expires_at(), None);

        let refused = [
            ("", None, 1, json!({}), "access token"),
            ("access-a", Some("two words"), 1, json!({}), "refresh token"),
            ("access-a", None, 2, json!({}), "body"),
            ("access-a", None, 1, json!([]), "body"),
            ("access-a", None, 1, json!({"email": 7}), "email"),
            (
                "access-a",
                None,
                1,
                json!({"account_uuid": "a b"}),
                "account UUID",
            ),
            (
                "access-a",
                None,
                1,
                json!({"refresh_expires_at": "soon"}),
                "refresh token's lapse",
            ),
        ];
        for (access, refresh, version, body, field) in refused {
            let found = Credential::from_stored(access, refresh, NOW, version, &body);
            assert!(
                matches!(found, Err(Error::Credential(named)) if named == field),
                "{field}: {found:?}"
            );
        }
    }

    /// Account provenance (`source`) round-trips through `Credential::body`.
    /// Missing or unrecognized values read as `None` and are omitted on write.
    #[test]
    fn a_credentials_source_comes_back_from_its_body() {
        let read = |body: Value| Credential::from_stored("access-a", None, NOW, 1, &body).unwrap();
        for (word, source) in [("login", Source::Login), ("import", Source::Import)] {
            let kept = read(json!({ "source": word }));
            assert_eq!(kept.source(), Some(source));
            assert_eq!(kept.body().1.get("source"), Some(&json!(word)));
        }
        for body in [json!({}), json!({ "source": "pairing" })] {
            let kept = read(body);
            assert_eq!(kept.source(), None);
            assert!(kept.body().1.get("source").is_none());
        }
    }

    /// A temporary renewed-import copy preserves its marker and optional name
    /// across serialization until claimed by an account or loaded into a
    /// `Login`. Malformed marker shapes fail with `Error::Credential`.
    #[test]
    fn an_imports_copy_keeps_its_mark_and_name_until_its_account_takes_it() {
        let body = json!({ "source": "import", "renewed_import": { "name": "work" } });
        let copy = Credential::from_stored("access-a", Some("refresh-a"), NOW, 1, &body).unwrap();
        assert!(copy.awaits_account());
        assert_eq!(copy.import_name().map(AccountName::as_str), Some("work"));
        assert_eq!(
            copy.body().1.get("renewed_import"),
            body.get("renewed_import")
        );
        let claimed = copy.clone().claimed();
        assert!(!claimed.awaits_account());
        assert!(claimed.body().1.get("renewed_import").is_none());
        assert!(!Login::new(copy).credential().awaits_account());

        let unnamed = json!({ "renewed_import": { "name": null } });
        let copy = Credential::from_stored("access-a", None, NOW, 1, &unnamed).unwrap();
        assert_eq!((copy.awaits_account(), copy.import_name()), (true, None));
        let wrong = json!({ "renewed_import": "work" });
        let found = Credential::from_stored("access-a", None, NOW, 1, &wrong);
        assert!(
            matches!(found, Err(Error::Credential("renewed_import"))),
            "{found:?}"
        );
    }

    /// No token and no email address is printed.
    #[test]
    fn a_credential_prints_no_secret() {
        let body = json!({ "email": "someone@example.com" });
        let kept = Credential::from_stored("access-a", Some("refresh-a"), NOW, 1, &body).unwrap();
        let printed = format!("{kept:?} {:?}", Login::new(kept.clone()));
        for secret in ["access-a", "refresh-a", "someone@example.com"] {
            assert!(!printed.contains(secret), "{printed}");
        }
    }

    #[test]
    fn workspace_id_and_response_identity_round_trip_and_deduplicate() {
        let base = Credential::from_stored("sk-ant-api03-key", None, NOW, 1, &json!({})).unwrap();
        let mut login = Login::new(base);
        let org = OrgUuid::try_from("org-uuid-1").unwrap();
        let ws = tug_providers::parse_workspace_id("wrkspc_01AbCd").unwrap();
        let first_changed = login.update_response_identity(Some(org.clone()), Some(ws.clone()));
        assert_eq!(
            (
                first_changed,
                login.unsaved(),
                login.credential().identity().org(),
                login.credential().identity().workspace_id(),
            ),
            (true, true, Some(&org), Some(&ws))
        );

        login.unsaved = false;
        let second_changed = login.update_response_identity(Some(org.clone()), Some(ws.clone()));
        let (ver, body) = login.credential().body();
        let restored = Credential::from_stored("sk-ant-api03-key", None, NOW, ver, &body).unwrap();
        let bad = Credential::from_stored(
            "sk-ant-api03-key",
            None,
            NOW,
            1,
            &json!({ "workspace_id": "bad/ws id" }),
        );
        assert_eq!(
            (
                second_changed,
                login.unsaved(),
                body.get("workspace_id"),
                restored.identity().org(),
                restored.identity().workspace_id(),
                matches!(bad, Err(Error::Credential("workspace ID"))),
            ),
            (
                false,
                false,
                Some(&json!("wrkspc_01AbCd")),
                Some(&org),
                Some(&ws),
                true,
            )
        );
    }
}
