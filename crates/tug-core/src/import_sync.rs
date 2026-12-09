//! Automatic credential sync for `[accounts.<name>] import_from`.
//!
//! Periodically watches external Claude Code or Codex credential files named by
//! `accounts.<name>.import_from` (every 2 seconds by `(len, mtime)` file
//! stamp, plus immediate runs at startup and after `tug reload`), and adopts
//! newer tokens into Tug's pool and `credentials.json` without ever writing
//! back to the source file.
//!
//! On macOS, strictly when the expanded path matches the default Claude Code
//! stored-login path (`<HOME>/<CONFIG_IN_HOME>/<STORED_LOGIN_FILE>`), reads
//! the macOS Keychain first via `/usr/bin/security` (or `test.keychain_binary`
//! when `testing = true`), falling back to the file when the Keychain holds no
//! usable login. Custom paths never touch the Keychain.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant, SystemTime};

use tug_config::expand_tilde;
use tug_domain::{
    AccountId, AccountName, AuthKind, Command, Health, Plan, Provider, Text, Time, apply, prepare,
};
use tug_providers::{
    AccessToken, CONFIG_IN_HOME, Error as ProviderError, Identity, RefreshToken, STORED_LOGIN_FILE,
    keychain_lookups, read_codex_stored_login, read_stored_login,
};

use crate::core::Core;
use crate::event::Event;
use crate::login::{Credential, Login};
use crate::queue::AddAccount;
use crate::save::Save;

/// Fixed macOS Keychain lookup tool so `PATH` cannot hijack it.
const SECURITY: &str = "/usr/bin/security";
/// Maximum bytes read from an external credential file or decoded Keychain item.
const READ_AT_MOST: u64 = 64 * 1024;
/// Maximum raw bytes read from `security find-generic-password -w` (macOS
/// hex-encodes non-ASCII secrets, doubling length).
const KEYCHAIN_READ_AT_MOST: u64 = 128 * 1024;
/// Fallback lifetime for Codex `auth.json` tokens (1 hour).
const CODEX_DEFAULT_TTL: Duration = Duration::from_secs(3_600);
/// How often the watcher checks `(len, mtime)` stamps of configured
/// `import_from` files.
const WATCH_EVERY: Duration = Duration::from_secs(2);
/// How often macOS Keychain is re-checked for accounts pointing at the default
/// Claude Code stored-login path.
const KEYCHAIN_RECHECK: Duration = Duration::from_secs(30);
/// Maximum time a single background Keychain lookup may wait before being
/// terminated cleanly.
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// File stamp `(byte_len, modified)` used to skip re-reading unchanged files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// Configured `import_from` target snapshot taken under the pool lock.
#[derive(Debug, Clone)]
struct ImportTarget {
    name: AccountName,
    raw_path: String,
    existing_provider: Option<Provider>,
}

/// Decoded credentials read from an external `import_from` file or Keychain.
/// Its `Debug` prints no tokens or email.
struct FreshImport {
    provider: Provider,
    access: AccessToken,
    refresh: Option<RefreshToken>,
    expires_at: Time,
    refresh_expires_at: Option<Time>,
    has_explicit_expiry: bool,
    identity: Identity,
    email: Option<Text>,
    plan: Plan,
}

impl std::fmt::Debug for FreshImport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FreshImport")
            .field("provider", &self.provider)
            .field("expires_at", &self.expires_at)
            .field("has_refresh", &self.refresh.is_some())
            .finish_non_exhaustive()
    }
}

/// Runs the startup pass and 2-second file-stamp watcher for
/// `accounts.<name>.import_from` until the core stops.
pub(crate) async fn run(core: Core) {
    let mut stamps: HashMap<PathBuf, Option<FileStamp>> = HashMap::new();
    let mut last_keychain: Option<Instant> = None;

    // Immediate startup pass.
    sync_pass(&core, &mut stamps, &mut last_keychain, true).await;

    let cancel = core.inner().cancel.clone();
    let wake = std::sync::Arc::clone(&core.inner().import_sync_wake);
    loop {
        let woken = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            () = wake.notified() => true,
            () = tokio::time::sleep(WATCH_EVERY) => false,
        };
        if cancel.is_cancelled() {
            return;
        }
        sync_pass(&core, &mut stamps, &mut last_keychain, woken).await;
    }
}

impl Core {
    /// Synchronizes every `[accounts.<name>] import_from` entry immediately
    /// (called on `tug reload` and by tests). Returns the number of accounts
    /// newly added or updated.
    pub async fn sync_import_from_now(&self) -> usize {
        let mut stamps = HashMap::new();
        let mut last_keychain = None;
        sync_pass(self, &mut stamps, &mut last_keychain, true).await
    }
}

/// Per-pass environment snapshot for resolving `~` and macOS Keychain lookups.
struct PassEnv {
    home: Option<PathBuf>,
    user: Option<String>,
    default_claude: Option<PathBuf>,
    keychain_binary: PathBuf,
}

impl PassEnv {
    fn from_host(keychain_binary: PathBuf) -> PassEnv {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let user = ["USER", "LOGNAME"]
            .into_iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
        let default_claude = home
            .as_deref()
            .map(|h| h.join(CONFIG_IN_HOME).join(STORED_LOGIN_FILE));
        PassEnv {
            home,
            user,
            default_claude,
            keychain_binary,
        }
    }

    fn resolve(&self, raw_path: &str) -> Option<(PathBuf, bool)> {
        if (raw_path == "~" || raw_path.starts_with("~/")) && self.home.is_none() {
            return None;
        }
        let expanded = expand_tilde(raw_path, self.home.as_deref());
        let use_keychain =
            cfg!(target_os = "macos") && self.default_claude.as_ref() == Some(&expanded);
        Some((expanded, use_keychain))
    }
}

async fn sync_pass(
    core: &Core,
    stamps: &mut HashMap<PathBuf, Option<FileStamp>>,
    last_keychain: &mut Option<Instant>,
    force: bool,
) -> usize {
    let _guard = core.inner().import_sync_lock.lock().await;
    let (targets, keychain_binary) = collect_targets(core);
    if targets.is_empty() {
        stamps.clear();
        return 0;
    }
    let env = PassEnv::from_host(keychain_binary);
    let keychain_due = force
        || last_keychain
            .is_none_or(|prev| Instant::now().saturating_duration_since(prev) >= KEYCHAIN_RECHECK);
    let mut checked_keychain = false;
    let mut active_paths = Vec::with_capacity(targets.len());
    let mut updated = 0_usize;

    for target in targets {
        let Some((expanded, use_keychain)) = env.resolve(&target.raw_path) else {
            tracing::warn!(
                account = %target.name,
                "import_from uses ~ but HOME is unset; skipping sync"
            );
            continue;
        };
        active_paths.push(expanded.clone());
        let stamp_changed = check_and_update_stamp(core, stamps, &expanded).await;
        if !force && !stamp_changed && !(use_keychain && keychain_due) {
            continue;
        }
        checked_keychain |= use_keychain;
        if sync_one(core, &target, expanded, use_keychain, &env).await {
            updated = updated.saturating_add(1);
        }
    }
    if checked_keychain {
        *last_keychain = Some(Instant::now());
    }
    stamps.retain(|path, _| active_paths.contains(path));
    updated
}

fn collect_targets(core: &Core) -> (Vec<ImportTarget>, PathBuf) {
    core.with(|state, _, _| {
        let cfg = state.file.config();
        let security = cfg
            .testing()
            .and_then(tug_config::TestConfig::keychain_binary)
            .map_or_else(|| PathBuf::from(SECURITY), Path::to_path_buf);
        let targets = cfg
            .accounts()
            .iter()
            .filter_map(|acct_cfg| {
                let raw = acct_cfg.import_from()?;
                let existing_provider = state
                    .pool
                    .accounts()
                    .iter()
                    .find(|a| a.name() == acct_cfg.name())
                    .map(tug_domain::Account::provider);
                Some(ImportTarget {
                    name: acct_cfg.name().clone(),
                    raw_path: raw.to_owned(),
                    existing_provider,
                })
            })
            .collect();
        (targets, security)
    })
}

async fn check_and_update_stamp(
    core: &Core,
    stamps: &mut HashMap<PathBuf, Option<FileStamp>>,
    path: &Path,
) -> bool {
    let owned = path.to_path_buf();
    let current = core
        .blocking(move || read_file_stamp(&owned))
        .await
        .flatten();
    match stamps.get(path) {
        Some(prev) if *prev == current => false,
        Some(_) | None => {
            stamps.insert(path.to_path_buf(), current);
            true
        }
    }
}

fn read_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

async fn sync_one(
    core: &Core,
    target: &ImportTarget,
    path: PathBuf,
    use_keychain: bool,
    env: &PassEnv,
) -> bool {
    let now = (core.inner().now)();
    let expected = target.existing_provider;
    let keychain_binary = env.keychain_binary.clone();
    let user = env.user.clone();
    let read = core
        .blocking(move || {
            read_external_credentials(
                &path,
                expected,
                use_keychain,
                &keychain_binary,
                user.as_deref(),
                now,
            )
        })
        .await;
    let Some(result) = read else {
        return false;
    };
    let fresh = match result {
        Ok(Some(fresh)) => fresh,
        Ok(None) => return false,
        Err(reason) => {
            tracing::warn!(
                account = %target.name,
                reason = %reason,
                "import_from credential sync failed"
            );
            return false;
        }
    };
    apply_fresh_import(core, &target.name, fresh).await
}

fn read_external_credentials(
    path: &Path,
    expected_provider: Option<Provider>,
    use_keychain: bool,
    keychain_binary: &Path,
    user: Option<&str>,
    now: Time,
) -> Result<Option<FreshImport>, String> {
    if use_keychain
        && expected_provider != Some(Provider::Codex)
        && let Some(login) = read_from_keychain(keychain_binary, user, now)
    {
        return Ok(Some(login));
    }
    let bytes = match read_bounded_file(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read credential file: {}", err.kind())),
    };
    parse_external_document(&bytes, expected_provider, now)
}

fn read_bounded_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(READ_AT_MOST + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > READ_AT_MOST {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "credential file exceeds 64 KiB",
        ));
    }
    Ok(buf)
}

fn parse_external_document(
    bytes: &[u8],
    expected_provider: Option<Provider>,
    now: Time,
) -> Result<Option<FreshImport>, String> {
    match expected_provider {
        Some(Provider::Anthropic) => parse_claude_document(bytes, now),
        Some(Provider::Codex) => parse_codex_document(bytes, now),
        None => {
            if looks_like_codex(bytes) {
                parse_codex_document(bytes, now)
            } else {
                parse_claude_document(bytes, now)
            }
        }
    }
}

fn looks_like_codex(bytes: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    val.get("tokens")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|t| t.contains_key("access_token"))
}

fn parse_claude_document(bytes: &[u8], now: Time) -> Result<Option<FreshImport>, String> {
    match read_stored_login(bytes, now) {
        Ok(Some(stored)) => Ok(Some(FreshImport {
            provider: Provider::Anthropic,
            access: stored.access().clone(),
            refresh: stored.refresh().cloned(),
            expires_at: stored.expires_at(),
            refresh_expires_at: stored.refresh_expires_at(),
            has_explicit_expiry: true,
            identity: Identity::default(),
            email: None,
            plan: Plan::default(),
        })),
        Ok(None) => Ok(None),
        Err(ProviderError::NotJson) => Err("credential file is not valid JSON".to_owned()),
        Err(_) => Err("credential file holds an unusable token or expiry".to_owned()),
    }
}

fn parse_codex_document(bytes: &[u8], now: Time) -> Result<Option<FreshImport>, String> {
    match read_codex_stored_login(bytes) {
        Ok(Some(stored)) => {
            let profile = stored.profile();
            Ok(Some(FreshImport {
                provider: Provider::Codex,
                access: stored.access().clone(),
                refresh: stored.refresh().cloned(),
                expires_at: now + CODEX_DEFAULT_TTL,
                refresh_expires_at: None,
                has_explicit_expiry: false,
                identity: profile.identity().clone(),
                email: profile.email().cloned(),
                plan: profile.plan().clone(),
            }))
        }
        Ok(None) => Ok(None),
        Err(ProviderError::NotJson) => Err("credential file is not valid JSON".to_owned()),
        Err(_) => Err("credential file holds an unusable token".to_owned()),
    }
}

/// Existing-account decision made under the pool lock.
enum ApplyDecision {
    Skip,
    AddNew,
    Update(Box<PendingUpdate>),
}

struct PendingUpdate {
    account: AccountId,
    credential: Credential,
    plan: Plan,
    needs_signed_in: bool,
}

async fn apply_fresh_import(core: &Core, name: &AccountName, fresh: FreshImport) -> bool {
    let decision = core.with(|state, _, _| decide_apply(state, name, &fresh));
    match decision {
        ApplyDecision::Skip => false,
        ApplyDecision::AddNew => add_from_import_sync(core, name.clone(), fresh).await,
        ApplyDecision::Update(pending) => {
            update_from_import_sync(
                core,
                pending.account,
                name,
                pending.credential,
                pending.plan,
                pending.needs_signed_in,
            )
            .await
        }
    }
}

fn decide_apply(
    state: &crate::core::State,
    name: &AccountName,
    fresh: &FreshImport,
) -> ApplyDecision {
    let Some(acct) = state.pool.accounts().iter().find(|a| a.name() == name) else {
        return ApplyDecision::AddNew;
    };
    if acct.auth_kind() != AuthKind::OAuth || acct.provider() != fresh.provider {
        return ApplyDecision::Skip;
    }
    let id = acct.id();
    let in_error = matches!(acct.health(), Health::Error(_));
    let credential = match state.logins.get(&id).map(Login::credential) {
        Some(held) => {
            let mode_changed = held.is_long_lived();
            let same_tokens =
                held.access() == &fresh.access && held.refresh() == fresh.refresh.as_ref();
            if !mode_changed && same_tokens {
                return ApplyDecision::Skip;
            }
            // Never regress healthy in-memory tokens with staler ones from
            // disk.
            let disk_is_staler = !mode_changed
                && !in_error
                && fresh.has_explicit_expiry
                && fresh.expires_at < held.expires_at();
            if disk_is_staler {
                return ApplyDecision::Skip;
            }
            held.adopted_from_import_sync(
                fresh.access.clone(),
                fresh.refresh.clone(),
                fresh.expires_at,
                fresh.refresh_expires_at,
                &fresh.identity,
                fresh.email.as_ref(),
            )
        }
        None => Credential::from_import_sync(
            fresh.access.clone(),
            fresh.refresh.clone(),
            fresh.expires_at,
            fresh.refresh_expires_at,
            fresh.identity.clone(),
            fresh.email.clone(),
        ),
    };
    let plan = if has_plan_info(&fresh.plan) {
        fresh.plan.clone()
    } else {
        acct.plan().clone()
    };
    let needs_signed_in = in_error || plan != *acct.plan();
    ApplyDecision::Update(Box::new(PendingUpdate {
        account: id,
        credential,
        plan,
        needs_signed_in,
    }))
}

fn has_plan_info(plan: &Plan) -> bool {
    plan.organization_type().is_some()
        || plan.rate_limit_tier().is_some()
        || plan.seat_tier().is_some()
        || plan.max().is_some()
        || plan.pro().is_some()
        || plan.codex_plan_type().is_some()
}

async fn add_from_import_sync(core: &Core, name: AccountName, fresh: FreshImport) -> bool {
    let credential = Credential::from_import_sync(
        fresh.access,
        fresh.refresh,
        fresh.expires_at,
        fresh.refresh_expires_at,
        fresh.identity,
        fresh.email,
    );
    let added = core
        .add_account_internal(
            AddAccount {
                name: name.clone(),
                provider: fresh.provider,
                auth_kind: AuthKind::OAuth,
                credential,
                plan: fresh.plan,
                priority: None,
                upstream: None,
            },
            false,
        )
        .await;
    match added {
        Ok(view) => {
            tracing::info!(
                account = %view.account().id(),
                name = %name,
                "added account from import_from credential file"
            );
            true
        }
        Err(err) => {
            tracing::warn!(name = %name, %err, "import_from could not add account");
            false
        }
    }
}

async fn update_from_import_sync(
    core: &Core,
    account: AccountId,
    name: &AccountName,
    credential: Credential,
    plan: Plan,
    needs_signed_in: bool,
) -> bool {
    let saved = core
        .save_within(crate::login::renew::WRITE_LIMIT, |done| Save::Credential {
            account,
            credential: credential.clone(),
            done,
        })
        .await;
    if let Err(not) = &saved {
        tracing::warn!(%account, %not, "import_from credentials could not be saved yet");
    }
    let command = Command::SignedIn { account, plan };
    let records_saved = if needs_signed_in {
        save_signed_in_records(core, &command).await
    } else {
        true
    };
    core.with(|state, changed, now| {
        if needs_signed_in
            && records_saved
            && let Ok(changes) = apply(&mut state.pool, &command, now)
        {
            changed.absorb(changes);
        }
        match state.logins.get_mut(&account) {
            Some(login) => login.adopt(credential, now, saved.is_err()),
            None => {
                state.logins.insert(account, Login::new(credential));
            }
        }
        state.sync_account_metadata(account);
        changed.event(Event::LoginReplaced { account });
    });
    core.inner().net.evict_lane(account);
    tracing::info!(%account, name = %name, "refreshed credentials from import_from");
    true
}

async fn save_signed_in_records(core: &Core, command: &Command) -> bool {
    let Ok(records) = core.with(|state, _, _| prepare(&state.pool, command)) else {
        return false;
    };
    if records.is_empty() {
        return true;
    }
    core.save(|done| Save::Records {
        records,
        done,
        gate: None,
    })
    .await
    .is_ok()
}

fn read_from_keychain(security: &Path, user: Option<&str>, now: Time) -> Option<FreshImport> {
    for args in keychain_lookups(user) {
        let Some(raw) = run_keychain_lookup(security, &args) else {
            continue;
        };
        if let Some(login) = parse_keychain_bytes(&raw, now) {
            return Some(login);
        }
    }
    None
}

fn run_keychain_lookup(security: &Path, args: &[String]) -> Option<Vec<u8>> {
    let mut child = ProcessCommand::new(security)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + KEYCHAIN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut buf = Vec::new();
                child
                    .stdout
                    .take()?
                    .take(KEYCHAIN_READ_AT_MOST + 1)
                    .read_to_end(&mut buf)
                    .ok()?;
                return (buf.len() as u64 <= KEYCHAIN_READ_AT_MOST).then_some(buf);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn parse_keychain_bytes(raw: &[u8], now: Time) -> Option<FreshImport> {
    if raw.len() as u64 <= READ_AT_MOST
        && let Ok(Some(login)) = parse_claude_document(raw, now)
    {
        return Some(login);
    }
    let decoded = decode_keychain_hex(raw)?;
    parse_claude_document(&decoded, now).ok().flatten()
}

fn decode_keychain_hex(raw: &[u8]) -> Option<Vec<u8>> {
    let trimmed = trim_ascii_whitespace(raw);
    let hex = trimmed
        .strip_prefix(b"0x")
        .or_else(|| trimmed.strip_prefix(b"0X"))
        .unwrap_or(trimmed);
    let (pairs, rem) = hex.as_chunks::<2>();
    if pairs.is_empty() || !rem.is_empty() || pairs.len() as u64 > READ_AT_MOST {
        return None;
    }
    let mut decoded = Vec::with_capacity(pairs.len());
    for &[hi, lo] in pairs {
        decoded.push((hex_nibble(hi)? << 4) | hex_nibble(lo)?);
    }
    Some(decoded)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if !matches!(first, b'\n' | b'\r' | b' ' | b'\t') {
            break;
        }
        bytes = rest;
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if !matches!(last, b'\n' | b'\r' | b' ' | b'\t') {
            break;
        }
        bytes = rest;
    }
    bytes
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tug_domain::{NotRenewed, login_lost};

    use super::*;
    use crate::testing::{HOUR, START, Setup};

    #[tokio::test]
    async fn import_from_adds_guards_staleness_revives_error_and_never_writes_source() {
        let dir = tempfile::tempdir().unwrap();
        let claude_path = dir.path().join("claude-creds.json");
        let codex_path = dir.path().join("codex-auth.json");

        let t1 = (START + HOUR * 4).as_millis();
        let claude_v1 = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"cc-tok-1","refreshToken":"cc-ref-1","expiresAt":{t1}}}}}"#
        );
        fs::write(&claude_path, &claude_v1).unwrap();

        let codex_v1 = r#"{"tokens":{"access_token":"cx-tok-1","refresh_token":"cx-ref-1","account_id":"acct-cx-1"}}"#;
        fs::write(&codex_path, codex_v1).unwrap();

        let cfg_text = format!(
            "[accounts.cc]\nimport_from = \"{}\"\n\n[accounts.cx]\nimport_from = \"{}\"\n",
            claude_path.display(),
            codex_path.display()
        );

        let mut bench = Setup::new(&cfg_text, Vec::new()).start();
        let _disk = bench.disk();

        let _ = bench.core.sync_import_from_now().await;

        let accounts = bench.core.accounts().0;
        let cc = accounts
            .iter()
            .find(|a| a.account().name().as_str() == "cc")
            .unwrap();
        let cx = accounts
            .iter()
            .find(|a| a.account().name().as_str() == "cx")
            .unwrap();
        assert_eq!(cc.provider(), Provider::Anthropic);
        assert_eq!(cx.provider(), Provider::Codex);
        assert_eq!(cc.import_from(), Some(claude_path.to_str().unwrap()));
        assert_eq!(cx.import_from(), Some(codex_path.to_str().unwrap()));
        let cc_id = cc.account().id();
        assert_eq!(
            bench
                .core
                .with(|s, _, _| s.logins[&cc_id].credential().access().expose().to_owned()),
            "cc-tok-1"
        );

        // Staler disk expiry must not overwrite fresher healthy in-memory token.
        let t_stale = (START + HOUR).as_millis();
        let claude_stale = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"cc-tok-stale","refreshToken":"cc-ref-stale","expiresAt":{t_stale}}}}}"#
        );
        fs::write(&claude_path, &claude_stale).unwrap();
        assert_eq!(bench.core.sync_import_from_now().await, 0);
        assert_eq!(
            bench
                .core
                .with(|s, _, _| s.logins[&cc_id].credential().access().expose().to_owned()),
            "cc-tok-1"
        );

        // Once the account is in Health::Error, a different token on disk revives it.
        bench.core.with(|state, changed, now| {
            let cause = NotRenewed::GrantRefused {
                detail: Text::new("token refused").unwrap(),
            };
            changed.absorb(login_lost(&mut state.pool, cc_id, &cause, now));
        });
        let claude_v2 = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"cc-tok-2","refreshToken":"cc-ref-2","expiresAt":{t_stale}}}}}"#
        );
        fs::write(&claude_path, &claude_v2).unwrap();
        assert_eq!(bench.core.sync_import_from_now().await, 1);
        let refreshed = bench.core.account(cc_id).unwrap().0;
        assert_eq!(*refreshed.account().health(), Health::Ok);
        assert_eq!(
            bench
                .core
                .with(|s, _, _| s.logins[&cc_id].credential().access().expose().to_owned()),
            "cc-tok-2"
        );

        // Source files are never modified by Tug.
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), claude_v2);
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), codex_v1);

        bench.core.shutdown(Duration::from_secs(2)).await;
    }
}
