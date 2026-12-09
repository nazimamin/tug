//! Test-mode account seeding from the JSON file named by `test.seed`.
//!
//! Under `testing = true`, an empty state directory is pre-populated from the
//! seed file before `Core` starts. Seeding fixes account ordering (which
//! breaks ties in the domain router) and supplies initial quota readings with
//! observation timestamps that are not accepted over the control API.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tug_config::{Config, TestConfig};
use tug_core::Credential;
use tug_domain::{
    AccountId, AccountName, AccountSettings, NewAccount, Plan, Provider, Quota, Record, Seen, Time,
    Used, Window,
};
use tug_store::{Snapshot, Store};

use crate::error::{Error, SeedFault};
use crate::serve::bridge;

/// Account fixture document read from `test.seed` under `testing = true`.
///
/// Accounts are inserted in slice order, preserving pool tie-break ordering.
/// `Debug` output redacts all credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    /// Seed schema version (must equal [`Seed::VERSION`]).
    pub version: u32,
    /// Accounts to insert into an empty state directory, in pool order.
    pub accounts: Vec<SeedAccount>,
}

/// One account entry in a [`Seed`] fixture.
///
/// `Debug` replaces `access_token` and `refresh_token` with `[redacted]`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedAccount {
    /// Numeric account ID preserved in the pool.
    pub id: u64,
    /// Account name matching `[accounts.<name>]` in `config.toml`.
    pub name: String,
    /// Provider name (`"anthropic"` or `"codex"`, defaults to `"anthropic"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional Codex account ID stored in credential metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_account_id: Option<String>,
    /// Optional Codex plan type (such as `"plus"` or `"pro"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_plan_type: Option<String>,
    /// Access token for the account.
    pub access_token: String,
    /// Optional refresh token for the account.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Access token expiry timestamp in Unix epoch milliseconds.
    pub expires_at: i64,
    /// Initial shared 5-hour quota window reading, if any.
    #[serde(default)]
    pub five_hour: Option<SeedReading>,
    /// Initial shared weekly quota window reading, if any.
    #[serde(default)]
    pub weekly: Option<SeedReading>,
    /// Initial Fable weekly quota window reading, if any.
    #[serde(default)]
    pub fable: Option<SeedReading>,
}

/// Initial quota reading for one window inside [`SeedAccount`].
///
/// Timestamps are expressed in Unix epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedReading {
    /// Fraction of the window used (may exceed `1.0`).
    pub used: f64,
    /// Next window reset timestamp in Unix epoch milliseconds, if known.
    #[serde(default)]
    pub resets_at: Option<i64>,
    /// Timestamp when the reading was observed, in Unix epoch milliseconds.
    pub seen_at: i64,
}

impl Seed {
    /// The version of the shape this Tug reads and writes.
    pub const VERSION: u32 = 1;

    /// The seed in the file at `path`. The version is read first, so that a
    /// seed of another version is refused by its version and not by a field
    /// this Tug does not know.
    fn read(path: &Path) -> Result<Seed, SeedFault> {
        let bytes = fs::read(path).map_err(SeedFault::Read)?;
        let Versioned { version } = serde_json::from_slice(&bytes).map_err(syntax)?;
        if version != Seed::VERSION {
            return Err(SeedFault::Version(version));
        }
        serde_json::from_slice(&bytes).map_err(syntax)
    }
}

/// The tokens print as `[redacted]`, so a seed can be printed in a test's
/// failure.
impl fmt::Debug for SeedAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeedAccount")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("expires_at", &self.expires_at)
            .field("five_hour", &self.five_hour)
            .field("weekly", &self.weekly)
            .field("fable", &self.fable)
            .finish()
    }
}

/// The version alone, read before the rest.
#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

/// Where a seed is not JSON, or not a seed. serde's own message is left
/// out, because it can repeat a value of the file, such as a token.
fn syntax(error: serde_json::Error) -> SeedFault {
    SeedFault::Syntax {
        line: error.line(),
        column: error.column(),
    }
}

/// Populates an empty state directory from `test.seed` when `testing = true`.
///
/// If the store already holds any account or credential, returns `opened`
/// untouched so test restarts preserve prior state. Validates the entire seed
/// before writing anything, then writes each account's credential and rows
/// synchronously and reopens the store. Run on Tokio's blocking pool alongside
/// `Store::open`.
///
/// # Errors
///
/// Returns [`Error::Seed`] if the seed file is unreadable, uses an unsupported
/// version, or fails validation, and [`Error::Store`] if writing or reopening
/// fails.
pub(crate) fn fill(
    config: &Config,
    dir: &Path,
    opened: (Snapshot, Store),
) -> Result<(Snapshot, Store), Error> {
    let Some(path) = config.testing().and_then(TestConfig::seed) else {
        return Ok(opened);
    };
    let (snapshot, store) = &opened;
    if !snapshot.accounts.is_empty() || !snapshot.credentials.is_empty() {
        tracing::info!(seed = ?path, "the state folder has accounts already, so the seed is not used");
        return Ok(opened);
    }
    let fault = |fault| Error::Seed {
        path: path.to_owned(),
        fault,
    };
    let seed = Seed::read(path).map_err(fault)?;
    let accounts = check(&seed).map_err(fault)?;
    for account in accounts {
        write(store, account)?;
    }
    drop(opened);
    let reopened = Store::open(dir)?;
    tracing::info!(accounts = seed.accounts.len(), seed = ?path, "the state folder was filled from the seed");
    Ok(reopened)
}

/// One account of a seed, checked, as the store writes it.
struct Checked {
    id: AccountId,
    credential: tug_store::Credential,
    records: Vec<Record>,
}

/// Every account of `seed`, checked through the core's and the domain's own
/// constructors, or the first that one of them refuses. Two accounts with
/// one ID or one name are refused as the pool would refuse them.
fn check(seed: &Seed) -> Result<Vec<Checked>, SeedFault> {
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut checked = Vec::with_capacity(seed.accounts.len());
    for (place, account) in (1..).zip(&seed.accounts) {
        let refused = |problem| SeedFault::Account { place, problem };
        let one = checked_account(account).map_err(refused)?;
        if !ids.insert(one.id) {
            return Err(refused("an ID an earlier account has"));
        }
        if !names.insert(account.name.trim()) {
            return Err(refused("a name an earlier account has"));
        }
        checked.push(one);
    }
    Ok(checked)
}

fn checked_account(account: &SeedAccount) -> Result<Checked, &'static str> {
    let id = AccountId::from(account.id);
    let name = AccountName::new(&account.name).map_err(
        |_| "a name that is empty, longer than 128 characters or has a control character",
    )?;
    let provider = match account.provider.as_deref() {
        None | Some("anthropic") => Provider::Anthropic,
        Some("codex") => Provider::Codex,
        Some(_) => return Err("an unknown provider (expected \"anthropic\" or \"codex\")"),
    };
    let mut body = serde_json::Map::new();
    if let Some(codex_id) = &account.codex_account_id {
        body.insert("codex_account_id".to_owned(), json!(codex_id));
    }
    let credential = Credential::from_stored(
        &account.access_token,
        account.refresh_token.as_deref(),
        Time::from_millis(account.expires_at),
        1,
        &serde_json::Value::Object(body),
    )
    .map_err(|_| "a token that is empty or holds a character that is not visible ASCII")?;
    let mut plan = Plan::default();
    if let Some(plan_type) = &account.codex_plan_type {
        plan = plan.with_codex_plan_type(tug_domain::Text::new(plan_type));
    }
    let new = NewAccount::new(id, provider, name, AccountSettings::default(), plan);
    let quota = Record::Quota {
        account: id,
        quota: quota(account).ok_or("a reading that is not a finite number")?,
    };
    Ok(Checked {
        id,
        credential: bridge::stored(&credential),
        records: vec![Record::Added(new), quota],
    })
}

/// Converts seeded quota readings into a domain [`Quota`], returning `None`
/// if any utilization value is non-finite.
///
/// Presence of a seeded 5-hour or weekly reading marks which shared quota
/// windows the account's plan meters, matching live provider response headers.
fn quota(account: &SeedAccount) -> Option<Quota> {
    let five_hour = window(account.five_hour)?;
    let weekly = window(account.weekly)?;
    let fable = window(account.fable)?;
    let mut quota = Quota::default()
        .with_five_hour(five_hour)
        .with_weekly(weekly)
        .with_fable(fable);
    if account.five_hour.is_some() || account.weekly.is_some() {
        quota = quota
            .with_five_hour_stated(Some(account.five_hour.is_some()))
            .with_weekly_stated(Some(account.weekly.is_some()));
    }
    Some(quota)
}

/// A window from its seeded reading: empty with none, `None` when the
/// reading is not a finite number.
fn window(reading: Option<SeedReading>) -> Option<Window> {
    let Some(reading) = reading else {
        return Some(Window::default());
    };
    let used = Used::new(reading.used).ok()?;
    let seen = Seen::new(used, Time::from_millis(reading.seen_at));
    Some(Window::new(
        Some(seen),
        reading.resets_at.map(Time::from_millis),
    ))
}

/// Writes one account: its credential, then its rows, each waited for until
/// it is on disk.
fn write(store: &Store, account: Checked) -> Result<(), Error> {
    let Checked {
        id,
        credential,
        records,
    } = account;
    on_disk(|tell| store.replace_credential(id, credential, tell))?;
    on_disk(|tell| store.save(records, tell))
}

/// Makes one acknowledged write with `submit`, and waits on this thread for
/// the store to say how it went. The store answers every write once, with
/// [`tug_store::Error::Stopped`] when its writer has stopped.
pub(super) fn on_disk(
    submit: impl FnOnce(Box<dyn FnOnce(Result<(), tug_store::Error>) + Send>),
) -> Result<(), Error> {
    let (tell, hear) = mpsc::sync_channel(1);
    submit(Box::new(move |result| {
        // This thread waits for the answer until it comes.
        let _ = tell.send(result);
    }));
    let result = hear.recv().unwrap_or(Err(tug_store::Error::Stopped));
    result.map_err(Error::from)
}

#[cfg(test)]
mod tests;
