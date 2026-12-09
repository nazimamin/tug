//! Row keying, version-1 blob encoding and decoding, identity matching,
//! conflict resolution, and tombstone rules for cross-machine `callback.net`
//! token sync.

use std::fmt;

use serde_json::{Map, Value, json};
use tug_domain::{Account, AuthKind, Plan, Provider, Text, Time};
use tug_providers::{AccountUuid, Identity, OrgUuid};

use crate::login::Credential;

/// Prefix of every `callback.net` `User/Credential` key owned by Tug.
pub const KEY_PREFIX: &str = "teamrouter.";

/// Blob schema version.
pub const BLOB_VERSION: u64 = 1;

/// An `(access_token, refresh_token)` pair tracked in memory for anti-revival.
/// Never prints tokens.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TokenPair {
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
}

impl fmt::Debug for TokenPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenPair")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .finish()
    }
}

/// Token payload carried inside a sync blob. Never prints tokens in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SyncTokens {
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) expires_at: Time,
    pub(crate) refresh_expires_at: Option<Time>,
}

impl fmt::Debug for SyncTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncTokens")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .finish()
    }
}

/// Snapshot of one local account's sync-relevant metadata (identity, plan,
/// auth kind, error status, and tokens). Never prints secrets.
#[derive(Clone)]
pub(crate) struct SyncAccount {
    pub(crate) name: String,
    pub(crate) provider: Provider,
    pub(crate) auth_kind: AuthKind,
    pub(crate) identity: Identity,
    pub(crate) plan: Plan,
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_at: Time,
    pub(crate) refresh_expires_at: Option<Time>,
    pub(crate) in_error: bool,
    pub(crate) dead_refresh_token: Option<String>,
    pub(crate) minted: bool,
    pub(crate) has_custom_upstream: bool,
    pub(crate) long_lived: bool,
}

impl fmt::Debug for SyncAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncAccount")
            .field("provider", &self.provider)
            .field("auth_kind", &self.auth_kind)
            .field("in_error", &self.in_error)
            .field("minted", &self.minted)
            .finish_non_exhaustive()
    }
}

impl SyncAccount {
    /// Captures a local account and its login for a sync operation.
    pub(crate) fn from_account(
        account: &Account,
        credential: &Credential,
        dead_refresh_token: Option<String>,
        minted: bool,
        long_lived: bool,
    ) -> SyncAccount {
        let refresh = credential.refresh().map(|tok| tok.expose().to_owned());
        let in_error = matches!(account.health(), tug_domain::Health::Error(_))
            || dead_refresh_token
                .as_deref()
                .is_some_and(|dead| !dead.is_empty() && refresh.as_deref() == Some(dead));
        SyncAccount {
            name: account.name().as_str().to_owned(),
            provider: account.provider(),
            auth_kind: account.auth_kind(),
            identity: credential.identity().clone(),
            plan: account.plan().clone(),
            access_token: credential.access().expose().to_owned(),
            refresh_token: refresh,
            expires_at: credential.expires_at(),
            refresh_expires_at: credential.refresh_expires_at(),
            in_error,
            dead_refresh_token,
            minted,
            has_custom_upstream: account.has_custom_upstream(),
            long_lived,
        }
    }

    pub(crate) fn is_syncable(&self) -> bool {
        !self.has_custom_upstream
            && !self.long_lived
            && is_syncable(self.provider, self.auth_kind, &self.identity)
    }

    pub(crate) fn sync_key(&self) -> Option<String> {
        if self.has_custom_upstream || self.long_lived {
            return None;
        }
        sync_key_for(self.provider, self.auth_kind, &self.identity)
    }

    /// Exact `callback.net` row key for removal tombstones: long-lived accounts
    /// never push or pull tokens, but removing one that carries BOTH `account`
    /// and `org` UUIDs still tombstones any pre-existing ordinary row under
    /// that exact key (never matching fuzzily by name).
    pub(crate) fn removal_key(&self) -> Option<String> {
        if self.has_custom_upstream {
            return None;
        }
        if self.long_lived {
            if self.provider != Provider::Anthropic || self.auth_kind != AuthKind::OAuth {
                return None;
            }
            let uuid = self.identity.account()?.as_str();
            let org = self.identity.org()?.as_str();
            return Some(format!(
                "{KEY_PREFIX}anthropic.{}.{}",
                segment(uuid),
                segment(org)
            ));
        }
        sync_key_for(self.provider, self.auth_kind, &self.identity)
    }

    pub(crate) fn tokens(&self) -> Option<SyncTokens> {
        let refresh = self.refresh_token.as_ref().filter(|s| !s.is_empty())?;
        if self.access_token.is_empty() {
            return None;
        }
        Some(SyncTokens {
            access_token: self.access_token.clone(),
            refresh_token: refresh.clone(),
            expires_at: self.expires_at,
            refresh_expires_at: self.refresh_expires_at,
        })
    }
}

/// Decoded version-1 `callback.net` credential blob. Never prints tokens.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) provider: Provider,
    pub(crate) name: String,
    pub(crate) identity: Identity,
    pub(crate) plan: Plan,
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) expires_at: Time,
    pub(crate) refresh_expires_at: Option<Time>,
    pub(crate) updated_at: Time,
    pub(crate) by: String,
}

impl fmt::Debug for Blob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blob")
            .field("provider", &self.provider)
            .field("expires_at", &self.expires_at)
            .field("needs_sign_in", &self.needs_sign_in())
            .field("by", &self.by)
            .finish_non_exhaustive()
    }
}

impl Blob {
    /// Whether this blob is the "needs a sign-in" marker.
    pub(crate) fn needs_sign_in(&self) -> bool {
        self.refresh_token.is_empty()
    }

    pub(crate) fn holds_pair(&self, pair: &TokenPair) -> bool {
        self.access_token == pair.access_token && self.refresh_token == pair.refresh_token
    }
}

/// One parsed `User/Credential` row from `callback.net`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) blob: Option<Blob>,
    pub(crate) deleted_at: Option<Time>,
    pub(crate) updated_ms: i64,
}

impl Row {
    pub(crate) fn from_wire(value: &Value, data_override: Option<&str>) -> Option<Row> {
        let id = value.get("User_Credential__").and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })?;
        let key = value.get("Key").and_then(Value::as_str)?.to_owned();
        let data = data_override.or_else(|| value.get("Data").and_then(Value::as_str));
        let blob = data.and_then(decode_blob);
        let deleted_at = data.and_then(tombstone_of);
        let updated_ms = value
            .get("Updated")
            .and_then(|u| u.get("unixms"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        Some(Row {
            id,
            key,
            blob,
            deleted_at,
            updated_ms,
        })
    }
}

/// Sanitizes one key segment: replaces runs of non-`[A-Za-z0-9_-]` with `_`,
/// caps at 48 characters, defaults to `"none"`.
#[must_use]
pub(crate) fn segment(raw: &str) -> String {
    let mut out = String::new();
    let mut in_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            in_sep = false;
        } else if !in_sep {
            out.push('_');
            in_sep = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    if out.len() > 48 {
        out.truncate(48);
    }
    if out.is_empty() {
        "none".to_owned()
    } else {
        out
    }
}

/// Whether an account is eligible for `callback.net` sync: OAuth only, with
/// provider identity.
#[must_use]
pub(crate) fn is_syncable(provider: Provider, auth_kind: AuthKind, identity: &Identity) -> bool {
    if auth_kind != AuthKind::OAuth {
        return false;
    }
    match provider {
        Provider::Codex => identity.codex_account_id().is_some(),
        Provider::Anthropic => identity.account().is_some(),
    }
}

/// Computes the deterministic `callback.net` key for an account.
#[must_use]
pub(crate) fn sync_key_for(
    provider: Provider,
    auth_kind: AuthKind,
    identity: &Identity,
) -> Option<String> {
    if !is_syncable(provider, auth_kind, identity) {
        return None;
    }
    match provider {
        Provider::Codex => {
            let acct = identity.codex_account_id()?.as_str();
            Some(format!("{KEY_PREFIX}codex.{}", segment(acct)))
        }
        Provider::Anthropic => {
            let uuid = identity.account()?.as_str();
            let org = identity
                .org()
                .map(OrgUuid::as_str)
                .or_else(|| identity.org_name().map(Text::as_str))
                .unwrap_or("org");
            Some(format!(
                "{KEY_PREFIX}anthropic.{}.{}",
                segment(uuid),
                segment(org)
            ))
        }
    }
}

/// Compares two accounts by provider and identity, falling back to account
/// name when identity fields are absent.
#[must_use]
pub(crate) fn same_identity(
    a_provider: Provider,
    a_identity: &Identity,
    a_name: &str,
    b_provider: Provider,
    b_identity: &Identity,
    b_name: &str,
) -> bool {
    if a_provider != b_provider {
        return false;
    }
    match a_identity.same_account(b_identity) {
        Some(same) => same,
        None => a_name == b_name,
    }
}

/// Encodes a normal version-1 blob JSON string.
pub(crate) fn encode_blob(
    account: &SyncAccount,
    tokens: &SyncTokens,
    now: Time,
    by: &str,
) -> String {
    let mut obj = Map::new();
    obj.insert("v".to_owned(), json!(BLOB_VERSION));
    obj.insert("provider".to_owned(), json!(account.provider.as_str()));
    obj.insert("name".to_owned(), json!(account.name));
    insert_identity_and_plan(&mut obj, &account.identity, &account.plan);
    obj.insert("accessToken".to_owned(), json!(tokens.access_token));
    obj.insert("refreshToken".to_owned(), json!(tokens.refresh_token));
    obj.insert("expiresAt".to_owned(), json!(tokens.expires_at.as_millis()));
    if let Some(ref_exp) = tokens.refresh_expires_at
        && ref_exp.as_millis() > 0
    {
        obj.insert(
            "refreshTokenExpiresAt".to_owned(),
            json!(ref_exp.as_millis()),
        );
    }
    obj.insert("updatedAt".to_owned(), json!(now.as_millis()));
    obj.insert("by".to_owned(), json!(by));
    Value::Object(obj).to_string()
}

/// Encodes a placeholder row (`pending: true`, no tokens) created solely to
/// acquire a lock before the first renewal.
pub(crate) fn placeholder_blob(account: &SyncAccount, now: Time, by: &str) -> String {
    let mut obj = Map::new();
    obj.insert("v".to_owned(), json!(BLOB_VERSION));
    obj.insert("provider".to_owned(), json!(account.provider.as_str()));
    obj.insert("name".to_owned(), json!(account.name));
    insert_identity_and_plan(&mut obj, &account.identity, &account.plan);
    obj.insert("pending".to_owned(), json!(true));
    obj.insert("updatedAt".to_owned(), json!(now.as_millis()));
    obj.insert("by".to_owned(), json!(by));
    Value::Object(obj).to_string()
}

fn insert_identity_and_plan(obj: &mut Map<String, Value>, id: &Identity, plan: &Plan) {
    insert_identity(obj, id);
    insert_plan(obj, plan);
}

fn insert_identity(obj: &mut Map<String, Value>, id: &Identity) {
    if let Some(v) = id.account() {
        obj.insert("accountUuid".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = id.org() {
        obj.insert("orgUuid".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = id.org_name() {
        obj.insert("orgName".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = id.codex_account_id() {
        obj.insert("accountId".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = id.codex_user_id() {
        obj.insert("userId".to_owned(), json!(v.as_str()));
    }
}

fn insert_plan(obj: &mut Map<String, Value>, plan: &Plan) {
    if let Some(v) = plan.organization_type() {
        obj.insert("organizationType".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = plan.rate_limit_tier() {
        obj.insert("rateLimitTier".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = plan.seat_tier() {
        obj.insert("seatTier".to_owned(), json!(v.as_str()));
    }
    if let Some(v) = plan.max() {
        obj.insert("hasClaudeMax".to_owned(), json!(v));
    }
    if let Some(v) = plan.pro() {
        obj.insert("hasClaudePro".to_owned(), json!(v));
    }
}

/// Preserves row identity/name when an under-identified local account patches
/// an existing row.
pub(crate) fn over_row(existing: Option<&Blob>, account: &SyncAccount) -> SyncAccount {
    let Some(blob) = existing else {
        return account.clone();
    };
    let known = account.is_syncable();
    if known
        && !same_identity(
            blob.provider,
            &blob.identity,
            &blob.name,
            account.provider,
            &account.identity,
            &account.name,
        )
    {
        return account.clone();
    }
    let (name, first_id, then_id, first_plan, then_plan) = if known {
        (
            account.name.clone(),
            &account.identity,
            &blob.identity,
            &account.plan,
            &blob.plan,
        )
    } else {
        (
            blob.name.clone(),
            &blob.identity,
            &account.identity,
            &blob.plan,
            &account.plan,
        )
    };
    let merged_id = merge_identities(account.provider, first_id, then_id);
    let merged_plan = merge_plans(first_plan, then_plan);
    SyncAccount {
        name,
        identity: merged_id,
        plan: merged_plan,
        ..account.clone()
    }
}

fn merge_identities(provider: Provider, first: &Identity, then: &Identity) -> Identity {
    match provider {
        Provider::Codex => Identity::codex(
            first
                .codex_account_id()
                .or_else(|| then.codex_account_id())
                .cloned(),
            first
                .codex_user_id()
                .or_else(|| then.codex_user_id())
                .cloned(),
        ),
        Provider::Anthropic => Identity::new(
            first.account().or_else(|| then.account()).cloned(),
            first.org().or_else(|| then.org()).cloned(),
            first.org_name().or_else(|| then.org_name()).cloned(),
        ),
    }
}

fn merge_plans(first: &Plan, then: &Plan) -> Plan {
    let base = Plan::new(
        first
            .organization_type()
            .or_else(|| then.organization_type())
            .cloned(),
        first
            .rate_limit_tier()
            .or_else(|| then.rate_limit_tier())
            .cloned(),
        first.seat_tier().or_else(|| then.seat_tier()).cloned(),
        first.max().or_else(|| then.max()),
        first.pro().or_else(|| then.pro()),
    );
    match first
        .codex_plan_type()
        .or_else(|| then.codex_plan_type())
        .cloned()
    {
        Some(plan_type) => base.with_codex_plan_type(Some(plan_type)),
        None => base,
    }
}

/// Decodes a `Data` JSON string into a [`Blob`], returning `None` for
/// tombstones, placeholders, wrong versions, or invalid fields.
#[must_use]
pub(crate) fn decode_blob(raw: &str) -> Option<Blob> {
    let obj = serde_json::from_str::<Value>(raw).ok()?;
    let map = obj.as_object()?;
    if map.get("v").and_then(Value::as_u64) != Some(BLOB_VERSION) {
        return None;
    }
    let access = map.get("accessToken").and_then(Value::as_str)?;
    if access.is_empty() {
        return None;
    }
    let refresh = map.get("refreshToken").and_then(Value::as_str)?;
    let expires_f = map.get("expiresAt").and_then(Value::as_f64)?;
    if !expires_f.is_finite() {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let expires_at = Time::from_millis(expires_f as i64);
    let name = map.get("name").and_then(Value::as_str)?.to_owned();
    let provider = match map.get("provider").and_then(Value::as_str) {
        Some("codex") => Provider::Codex,
        _ => Provider::Anthropic,
    };
    let identity = decode_identity(provider, map);
    let plan = decode_plan(map);
    let refresh_expires_at = map
        .get("refreshTokenExpiresAt")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            Time::from_millis(v as i64)
        });
    let updated_at = map
        .get("updatedAt")
        .and_then(Value::as_i64)
        .map_or(Time::from_millis(0), Time::from_millis);
    let by = map
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(Blob {
        provider,
        name,
        identity,
        plan,
        access_token: access.to_owned(),
        refresh_token: refresh.to_owned(),
        expires_at,
        refresh_expires_at,
        updated_at,
        by,
    })
}

fn decode_identity(provider: Provider, map: &Map<String, Value>) -> Identity {
    match provider {
        Provider::Codex => {
            let acct = map
                .get("accountId")
                .and_then(Value::as_str)
                .and_then(|s| AccountUuid::try_from(s).ok());
            let user = map
                .get("userId")
                .and_then(Value::as_str)
                .and_then(|s| AccountUuid::try_from(s).ok());
            Identity::codex(acct, user)
        }
        Provider::Anthropic => {
            let acct = map
                .get("accountUuid")
                .and_then(Value::as_str)
                .and_then(|s| AccountUuid::try_from(s).ok());
            let org = map
                .get("orgUuid")
                .and_then(Value::as_str)
                .and_then(|s| OrgUuid::try_from(s).ok());
            let org_name = map
                .get("orgName")
                .and_then(Value::as_str)
                .and_then(Text::new);
            Identity::new(acct, org, org_name)
        }
    }
}

fn decode_plan(map: &Map<String, Value>) -> Plan {
    let text = |k: &str| map.get(k).and_then(Value::as_str).and_then(Text::new);
    Plan::new(
        text("organizationType"),
        text("rateLimitTier"),
        text("seatTier"),
        map.get("hasClaudeMax").and_then(Value::as_bool),
        map.get("hasClaudePro").and_then(Value::as_bool),
    )
}

/// Parses `{ "_deleted": <ISO8601 | epoch_ms> }` into the deletion timestamp.
#[must_use]
pub(crate) fn tombstone_of(raw: &str) -> Option<Time> {
    let val = serde_json::from_str::<Value>(raw).ok()?;
    let deleted = val.as_object()?.get("_deleted")?;
    if let Some(ms) = deleted.as_i64() {
        return Some(Time::from_millis(ms));
    }
    if let Some(f) = deleted.as_f64()
        && f.is_finite()
    {
        #[allow(clippy::cast_possible_truncation)]
        return Some(Time::from_millis(f as i64));
    }
    let s = deleted.as_str()?;
    tug_providers::parse_iso_ms(s)
        .map(Time::from_millis)
        .or_else(|| tug_config::parse_ends_at_str(s))
}

/// Builds `{ "_deleted": "<ISO8601 UTC>" }`.
#[must_use]
pub(crate) fn tombstone_json(now: Time) -> String {
    json!({ "_deleted": tug_providers::format_iso_utc(now) }).to_string()
}

/// Whether `blob` carries newer tokens than `account`.
#[must_use]
pub(crate) fn supersedes(blob: Option<&Blob>, account: &SyncAccount) -> bool {
    let Some(blob) = blob else {
        return false;
    };
    if blob.needs_sign_in() {
        return false;
    }
    if blob.access_token == account.access_token
        && account.refresh_token.as_deref() == Some(blob.refresh_token.as_str())
    {
        return false;
    }
    blob.expires_at > account.expires_at
}

/// Whether a row read under lock carries tokens written elsewhere that this
/// install must adopt instead of renewing.
#[must_use]
pub(crate) fn held_elsewhere(
    blob: Option<&Blob>,
    account: &SyncAccount,
    by: &str,
    renewed_from: Option<&TokenPair>,
) -> bool {
    let Some(blob) = blob else {
        return false;
    };
    if blob.needs_sign_in() {
        return false;
    }
    if blob.access_token == account.access_token
        && account.refresh_token.as_deref() == Some(blob.refresh_token.as_str())
    {
        return false;
    }
    if let Some(prev) = renewed_from
        && blob.holds_pair(prev)
    {
        return false;
    }
    !(blob.by == by && blob.expires_at < account.expires_at)
}

/// Whether `blob` holds the exact refresh token upstream rejected on this
/// install.
#[must_use]
pub(crate) fn holds_rejected_token(blob: Option<&Blob>, account: &SyncAccount) -> bool {
    let Some(blob) = blob else {
        return false;
    };
    let Some(dead) = account
        .dead_refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    account.refresh_token.as_deref() == Some(dead) && blob.refresh_token == dead
}

/// Whether `blob` can revive an account in error.
#[must_use]
pub(crate) fn revives(blob: Option<&Blob>, account: &SyncAccount) -> bool {
    let Some(blob) = blob else {
        return false;
    };
    if blob.needs_sign_in() {
        return false;
    }
    if blob.access_token == account.access_token
        && account.refresh_token.as_deref() == Some(blob.refresh_token.as_str())
    {
        return false;
    }
    match account
        .dead_refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        Some(dead) => blob.refresh_token != dead,
        None => true,
    }
}

/// Whether a local minted account is ahead of `row`.
#[must_use]
pub(crate) fn is_ahead(row: &Row, account: &SyncAccount) -> bool {
    let Some(blob) = &row.blob else {
        return true;
    };
    blob.expires_at < account.expires_at || blob.needs_sign_in()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sync_account(provider: Provider, id: Identity) -> SyncAccount {
        SyncAccount {
            name: "work".to_owned(),
            provider,
            auth_kind: AuthKind::OAuth,
            identity: id,
            plan: Plan::default(),
            access_token: "acc-1".to_owned(),
            refresh_token: Some("ref-1".to_owned()),
            expires_at: Time::from_millis(1_800_000_000_000),
            refresh_expires_at: Some(Time::from_millis(1_801_000_000_000)),
            in_error: false,
            dead_refresh_token: None,
            minted: true,
            has_custom_upstream: false,
            long_lived: false,
        }
    }

    #[test]
    fn sync_keys_exclude_api_keys() {
        let anthro = Identity::new(
            Some(AccountUuid::try_from("u-123").unwrap()),
            Some(OrgUuid::try_from("o-456").unwrap()),
            None,
        );
        assert_eq!(
            sync_key_for(Provider::Anthropic, AuthKind::OAuth, &anthro).as_deref(),
            Some("teamrouter.anthropic.u-123.o-456")
        );
        assert_eq!(
            sync_key_for(Provider::Anthropic, AuthKind::ApiKey, &anthro),
            None
        );

        let no_org = Identity::new(
            Some(AccountUuid::try_from("u-123").unwrap()),
            None,
            Text::new("Acme Corp!"),
        );
        assert_eq!(
            sync_key_for(Provider::Anthropic, AuthKind::OAuth, &no_org).as_deref(),
            Some("teamrouter.anthropic.u-123.Acme_Corp_")
        );

        let codex = Identity::codex(Some(AccountUuid::try_from("acct-9").unwrap()), None);
        assert_eq!(
            sync_key_for(Provider::Codex, AuthKind::OAuth, &codex).as_deref(),
            Some("teamrouter.codex.acct-9")
        );
    }

    #[test]
    fn blob_round_trips_and_redacts_debug() {
        let id = Identity::new(
            Some(AccountUuid::try_from("u-1").unwrap()),
            Some(OrgUuid::try_from("o-1").unwrap()),
            None,
        );
        let acct = sample_sync_account(Provider::Anthropic, id);
        let tokens = acct.tokens().unwrap();
        let now = Time::from_millis(1_799_000_000_123);

        let encoded = encode_blob(&acct, &tokens, now, "host-a");
        let decoded = decode_blob(&encoded).unwrap();
        assert_eq!(decoded.access_token, "acc-1");
        assert_eq!(decoded.refresh_token, "ref-1");
        assert_eq!(decoded.by, "host-a");
        assert!(!decoded.needs_sign_in());
        assert!(!format!("{decoded:?}").contains("acc-1"));
        assert!(!format!("{decoded:?}").contains("ref-1"));
    }

    #[test]
    fn placeholder_and_tombstone_parse_separately_from_blobs() {
        let id = Identity::new(
            Some(AccountUuid::try_from("u-1").unwrap()),
            Some(OrgUuid::try_from("o-1").unwrap()),
            None,
        );
        let acct = sample_sync_account(Provider::Anthropic, id);
        let now = Time::from_millis(1_799_000_000_123);

        let ph = placeholder_blob(&acct, now, "host-a");
        assert!(decode_blob(&ph).is_none());
        assert!(tombstone_of(&ph).is_none());

        let stone = tombstone_json(now);
        assert!(decode_blob(&stone).is_none());
        assert_eq!(tombstone_of(&stone), Some(now));
    }

    #[test]
    fn held_elsewhere_respects_renewed_from_and_self_older_guards() {
        let id = Identity::new(Some(AccountUuid::try_from("u-1").unwrap()), None, None);
        let acct = sample_sync_account(Provider::Anthropic, id.clone());
        let other_blob = Blob {
            provider: Provider::Anthropic,
            name: "work".to_owned(),
            identity: id,
            plan: Plan::default(),
            access_token: "acc-old".to_owned(),
            refresh_token: "ref-old".to_owned(),
            expires_at: Time::from_millis(1_799_000_000_000),
            refresh_expires_at: None,
            updated_at: Time::from_millis(1_799_000_000_000),
            by: "host-b".to_owned(),
        };
        // Different host with earlier expiry is STILL adopted under lock.
        assert!(held_elsewhere(Some(&other_blob), &acct, "host-a", None));
        // Unless it matches the token pair we already rotated away from.
        let prev = TokenPair {
            access_token: "acc-old".to_owned(),
            refresh_token: "ref-old".to_owned(),
        };
        assert!(!held_elsewhere(
            Some(&other_blob),
            &acct,
            "host-a",
            Some(&prev)
        ));
        // Or written by self with an earlier expiry.
        let mut self_older = other_blob;
        self_older.by = "host-a".to_owned();
        assert!(!held_elsewhere(Some(&self_older), &acct, "host-a", None));
    }

    #[test]
    fn revives_and_holds_rejected_token_handle_error_accounts() {
        let id = Identity::new(Some(AccountUuid::try_from("u-1").unwrap()), None, None);
        let mut acct = sample_sync_account(Provider::Anthropic, id.clone());
        acct.in_error = true;
        acct.dead_refresh_token = Some("ref-1".to_owned());

        let same_dead = Blob {
            provider: Provider::Anthropic,
            name: "work".to_owned(),
            identity: id.clone(),
            plan: Plan::default(),
            access_token: "acc-2".to_owned(),
            refresh_token: "ref-1".to_owned(),
            expires_at: Time::from_millis(1_799_000_000_000),
            refresh_expires_at: None,
            updated_at: Time::from_millis(1_799_000_000_000),
            by: "host-b".to_owned(),
        };
        assert!(holds_rejected_token(Some(&same_dead), &acct));
        assert!(!revives(Some(&same_dead), &acct));

        let fresh = Blob {
            refresh_token: "ref-fresh".to_owned(),
            ..same_dead.clone()
        };
        assert!(!holds_rejected_token(Some(&fresh), &acct));
        assert!(revives(Some(&fresh), &acct));

        let emptied = Blob {
            refresh_token: String::new(),
            ..same_dead
        };
        assert!(emptied.needs_sign_in());
        assert!(!revives(Some(&emptied), &acct));
    }
}
