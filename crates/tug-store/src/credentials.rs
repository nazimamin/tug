//! Owner-only credentials file (`credentials.json`) in the state directory.
//!
//! Stores each account's OAuth tokens or API key in versioned JSON keyed by
//! numeric account ID, with mode `0600`, written atomically on every update:
//!
//! ```json
//! {
//!   "version": 1,
//!   "accounts": {
//!     "1": {
//!       "access_token": "...",
//!       "refresh_token": "...",
//!       "expires_at": 1800000000000,
//!       "body": { "version": 1, "value": { } }
//!     }
//!   }
//! }
//! ```
//!
//! Files containing unknown fields are rejected rather than loaded so a
//! subsequent write cannot silently discard fields written by another version.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tug_domain::{AccountId, Time};

use crate::body::Body;
use crate::error::Error;
use crate::secret::Secret;

/// The file's name in the state folder.
pub(crate) const FILE: &str = "credentials.json";
/// Where a new version of the file is written before it is renamed over the
/// old one. The folder's lock means one writer at a time, so one name is
/// enough, and a copy left by a crash is removed at the next open.
const TEMPORARY: &str = "credentials.json.tmp";
/// The newest format this Tug reads and the one it writes.
const VERSION: u64 = 1;
/// Readable and writable by the owner alone.
pub(crate) const OWNER_ONLY: u32 = 0o600;

/// Secret authentication material and opaque metadata for one account.
///
/// [`fmt::Debug`] redacts both tokens and prints only the version of [`Body`].
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    access: Secret,
    refresh: Option<Secret>,
    expires_at: Time,
    body: Body,
}

impl Credential {
    /// Creates a credential from an access token, optional refresh token,
    /// expiration timestamp, and opaque caller metadata.
    #[must_use]
    pub fn new(
        access: Secret,
        refresh: Option<Secret>,
        expires_at: Time,
        body: Body,
    ) -> Credential {
        Credential {
            access,
            refresh,
            expires_at,
            body,
        }
    }

    /// Returns the access token or API key.
    #[must_use]
    pub fn access(&self) -> &Secret {
        &self.access
    }

    /// Returns the refresh token, if this credential has one.
    #[must_use]
    pub fn refresh(&self) -> Option<&Secret> {
        self.refresh.as_ref()
    }

    /// Returns when the access token expires.
    #[must_use]
    pub fn expires_at(&self) -> Time {
        self.expires_at
    }

    /// Returns the opaque caller metadata stored alongside the tokens.
    #[must_use]
    pub fn body(&self) -> &Body {
        &self.body
    }
}

/// The tokens print as `[redacted]` and the body as its version alone: the
/// tokens are secrets, and the body may name the account's owner.
impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("access", &self.access)
            .field("refresh", &self.refresh)
            .field("expires_at", &self.expires_at)
            .field("body", &self.body)
            .finish()
    }
}

/// The file and what it holds, as the writer thread keeps it.
#[derive(Debug)]
pub(crate) struct CredentialsFile {
    dir: PathBuf,
    path: PathBuf,
    entries: BTreeMap<AccountId, Credential>,
}

impl CredentialsFile {
    /// Reads the file in `dir`, which may be absent, after removing a copy
    /// that a crash left half written. A file that exists is made readable
    /// by the user alone.
    pub(crate) fn open(dir: &Path) -> Result<CredentialsFile, Error> {
        let path = dir.join(FILE);
        let temporary = dir.join(TEMPORARY);
        remove_if_present(&temporary).map_err(|source| Error::File {
            path: temporary,
            source,
        })?;
        let failed = |source| Error::File {
            path: path.clone(),
            source,
        };
        let entries = match fs::read(&path) {
            Ok(bytes) => {
                fs::set_permissions(&path, Permissions::from_mode(OWNER_ONLY)).map_err(failed)?;
                parse(&path, &bytes)?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(failed(error)),
        };
        Ok(CredentialsFile {
            dir: dir.to_owned(),
            path,
            entries,
        })
    }

    pub(crate) fn entries(&self) -> &BTreeMap<AccountId, Credential> {
        &self.entries
    }

    /// Sets `account`'s credential and writes the file whole. When the
    /// write fails, the file and what is kept here are as they were.
    pub(crate) fn replace(
        &mut self,
        account: AccountId,
        credential: Credential,
    ) -> Result<(), Error> {
        let previous = self.entries.insert(account, credential);
        self.write().inspect_err(|_| match previous {
            Some(previous) => {
                self.entries.insert(account, previous);
            }
            None => {
                self.entries.remove(&account);
            }
        })
    }

    /// Removes `account`'s credential and writes the file whole. Removing
    /// one the file does not hold writes nothing.
    pub(crate) fn remove(&mut self, account: AccountId) -> Result<(), Error> {
        let Some(previous) = self.entries.remove(&account) else {
            return Ok(());
        };
        self.write().inspect_err(|_| {
            self.entries.insert(account, previous);
        })
    }

    fn write(&self) -> Result<(), Error> {
        let accounts = self
            .entries
            .iter()
            .map(|(id, credential)| (u64::from(*id), EntryOut::from(credential)))
            .collect();
        let file = FileOut {
            version: VERSION,
            accounts,
        };
        let failed = |source| Error::File {
            path: self.path.clone(),
            source,
        };
        let mut bytes = serde_json::to_vec_pretty(&file).map_err(|error| failed(error.into()))?;
        bytes.push(b'\n');
        write_atomic(&self.dir, &self.path, &bytes).map_err(failed)
    }
}

/// Read-only parser used by `audit_state_dir` without modifying file permissions.
pub(crate) fn parse_read_only(
    path: &Path,
    bytes: &[u8],
) -> Result<BTreeMap<AccountId, Credential>, Error> {
    parse(path, bytes)
}

/// Reads the file's bytes. An error names the line and column of the fault
/// and never its text, which may be a token.
fn parse(path: &Path, bytes: &[u8]) -> Result<BTreeMap<AccountId, Credential>, Error> {
    let unreadable = |error: serde_json::Error| Error::CredentialsUnreadable {
        path: path.to_owned(),
        line: error.line(),
        column: error.column(),
    };
    let Versioned { version } = serde_json::from_slice(bytes).map_err(unreadable)?;
    if version > VERSION {
        return Err(Error::NewerCredentials {
            path: path.to_owned(),
            found: version,
            known: VERSION,
        });
    }
    let file: FileIn = serde_json::from_slice(bytes).map_err(unreadable)?;
    Ok(file
        .accounts
        .into_iter()
        .map(|(id, entry)| (AccountId::from(id), entry.into()))
        .collect())
}

/// Atomically replaces `path` inside `dir` with `bytes`.
///
/// Writes to a `0600` temporary file in the same directory, calls `sync_all`,
/// renames over `path`, and syncs the parent directory. A crash at any step
/// leaves either the previous file or the complete new file intact.
fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(TEMPORARY);
    remove_if_present(&temporary)?;
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(OWNER_ONLY)
            .open(&temporary)?;
        // The mode at creation is narrowed by the umask; this makes it exact.
        file.set_permissions(Permissions::from_mode(OWNER_ONLY))?;
        file.write_all(bytes)?;
        sync(&file)?;
        rename(&temporary, path)?;
        sync(&File::open(dir)?)
    })();
    if written.is_err() {
        // Best effort: the error that matters is the write's.
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Puts a file's data, or a folder's entries, on the disk. On macOS the
/// standard library asks for the full sync that passes the drive's cache.
fn sync(file: &File) -> io::Result<()> {
    trace::step("sync");
    file.sync_all()
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    trace::step("rename");
    fs::rename(from, to)
}

/// The order of the steps of a whole-file write, for the test that makes
/// sure no step is skipped: a missing sync loses nothing when a process is
/// killed, only when the machine loses power, so no kill test can see one.
#[cfg(test)]
mod trace {
    use std::cell::RefCell;

    thread_local! {
        static STEPS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn step(name: &'static str) {
        STEPS.with_borrow_mut(|steps| steps.push(name));
    }

    pub(super) fn take() -> Vec<&'static str> {
        STEPS.with_borrow_mut(std::mem::take)
    }
}

#[cfg(not(test))]
mod trace {
    pub(super) fn step(_: &'static str) {}
}

/// The version alone, read first, so that a newer file is refused by its
/// version and not by a field this Tug does not know.
#[derive(Deserialize)]
struct Versioned {
    version: u64,
}

#[derive(Serialize)]
struct FileOut<'a> {
    version: u64,
    accounts: BTreeMap<u64, EntryOut<'a>>,
}

#[derive(Serialize)]
struct EntryOut<'a> {
    access_token: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<&'a str>,
    expires_at: i64,
    body: BodyOut<'a>,
}

#[derive(Serialize)]
struct BodyOut<'a> {
    version: u32,
    value: &'a Value,
}

impl<'a> From<&'a Credential> for EntryOut<'a> {
    fn from(credential: &'a Credential) -> EntryOut<'a> {
        EntryOut {
            access_token: credential.access.expose(),
            refresh_token: credential.refresh.as_ref().map(Secret::expose),
            expires_at: credential.expires_at.as_millis(),
            body: BodyOut {
                version: credential.body.version(),
                value: credential.body.value(),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIn {
    // Checked by `Versioned` first. Retained here so `deny_unknown_fields` accepts it.
    #[serde(rename = "version")]
    _version: u64,
    accounts: BTreeMap<u64, EntryIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryIn {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: i64,
    body: BodyIn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyIn {
    version: u32,
    value: Value,
}

impl From<EntryIn> for Credential {
    fn from(entry: EntryIn) -> Credential {
        Credential {
            access: Secret::from(entry.access_token),
            refresh: entry.refresh_token.map(Secret::from),
            expires_at: Time::from_millis(entry.expires_at),
            body: Body::new(entry.body.version, entry.body.value),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::json;

    use super::*;

    fn credential(access: &str) -> Credential {
        Credential::new(
            Secret::from(access),
            Some(Secret::from("refresh-token")),
            Time::from_millis(1_800_000_000_000),
            Body::new(1, json!({ "who": "someone" })),
        )
    }

    #[test]
    fn a_replace_syncs_the_file_renames_it_then_syncs_the_folder() {
        let folder = tempfile::tempdir().unwrap();
        let mut file = CredentialsFile::open(folder.path()).unwrap();
        trace::take();
        file.replace(AccountId::from(1), credential("first"))
            .unwrap();
        assert_eq!(trace::take(), ["sync", "rename", "sync"]);
        file.remove(AccountId::from(1)).unwrap();
        assert_eq!(trace::take(), ["sync", "rename", "sync"]);
        file.remove(AccountId::from(1)).unwrap();
        assert!(trace::take().is_empty(), "removing nothing writes nothing");
    }

    /// The old file is replaced by a rename, never rewritten: a reader that
    /// opened it before the replace still reads the old content.
    #[test]
    fn a_replace_leaves_the_old_file_untouched() {
        let folder = tempfile::tempdir().unwrap();
        let mut file = CredentialsFile::open(folder.path()).unwrap();
        file.replace(AccountId::from(1), credential("old-token"))
            .unwrap();
        let path = folder.path().join(FILE);
        let before = fs::read(&path).unwrap();
        let mut held = File::open(&path).unwrap();

        file.replace(AccountId::from(1), credential("new-token"))
            .unwrap();

        let mut through_old = Vec::new();
        held.read_to_end(&mut through_old).unwrap();
        assert_eq!(through_old, before);
        let now = fs::read_to_string(&path).unwrap();
        assert!(now.contains("new-token") && !now.contains("old-token"));
    }

    #[test]
    fn what_is_written_reads_back_the_same() {
        let folder = tempfile::tempdir().unwrap();
        let mut file = CredentialsFile::open(folder.path()).unwrap();
        let without_refresh = Credential::new(
            Secret::from("only-access"),
            None,
            Time::from_millis(-5),
            Body::new(7, json!(null)),
        );
        file.replace(AccountId::from(u64::MAX), credential("a"))
            .unwrap();
        file.replace(AccountId::from(2), without_refresh).unwrap();
        let again = CredentialsFile::open(folder.path()).unwrap();
        assert_eq!(again.entries(), file.entries());
        assert_eq!(again.entries().len(), 2);
    }

    #[test]
    fn a_failed_write_keeps_what_was_there() {
        let folder = tempfile::tempdir().unwrap();
        let mut file = CredentialsFile::open(folder.path()).unwrap();
        file.replace(AccountId::from(1), credential("kept"))
            .unwrap();
        // A folder where the temporary file goes makes the write fail.
        fs::create_dir(folder.path().join(TEMPORARY)).unwrap();
        file.replace(AccountId::from(1), credential("lost"))
            .unwrap_err();
        file.replace(AccountId::from(2), credential("lost"))
            .unwrap_err();
        assert_eq!(file.entries().len(), 1);
        assert_eq!(
            file.entries()[&AccountId::from(1)].access().expose(),
            "kept"
        );
        fs::remove_dir(folder.path().join(TEMPORARY)).unwrap();
        file.remove(AccountId::from(1)).unwrap();
        assert!(
            CredentialsFile::open(folder.path())
                .unwrap()
                .entries()
                .is_empty()
        );
    }

    #[test]
    fn an_unknown_field_or_a_newer_version_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE);
        fs::write(&path, r#"{"version":1,"accounts":{},"extra":true}"#).unwrap();
        let error = CredentialsFile::open(folder.path()).unwrap_err();
        assert!(
            matches!(error, Error::CredentialsUnreadable { line: 1, .. }),
            "{error:?}"
        );
        fs::write(&path, r#"{"version":2,"accounts":{"1":{"new_shape":[]}}}"#).unwrap();
        let error = CredentialsFile::open(folder.path()).unwrap_err();
        assert!(
            matches!(
                error,
                Error::NewerCredentials {
                    found: 2,
                    known: 1,
                    ..
                }
            ),
            "{error:?}"
        );
    }
}
