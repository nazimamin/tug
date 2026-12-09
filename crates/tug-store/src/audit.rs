//! Read-only health inspection for a Tug state directory.
//!
//! Used by `tug doctor` to check schema version, file permissions, orphaned
//! credentials, and accounts missing credentials without acquiring the folder
//! lock, modifying disk state, or exposing secrets.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use tug_domain::AccountId;

use crate::codec::account_id_from;
use crate::credentials::{self, FILE as CREDENTIALS_FILE};
use crate::database::FILE as DB_FILE;
use crate::error::Error;
use crate::schema::{LATEST, READ_VERSION};

/// Read-only audit of a Tug state directory's database and credentials file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDirAudit {
    /// Current `PRAGMA user_version` of `state.db`, or `None` if `state.db` is absent.
    pub schema_version: Option<i64>,
    /// Newest schema version this binary supports.
    pub latest_schema_version: i64,
    /// Number of accounts recorded in `state.db`.
    pub account_count: usize,
    /// Number of entries in `credentials.json`.
    pub credential_count: usize,
    /// Account IDs present in `state.db` with no matching entry in `credentials.json`.
    pub without_credential: Vec<AccountId>,
    /// Account IDs present in `credentials.json` with no matching account row in `state.db`.
    pub without_account: Vec<AccountId>,
    /// Unix permission bits (`mode & 0o777`) of `state.db` when present.
    pub db_mode: Option<u32>,
    /// Unix permission bits (`mode & 0o777`) of `credentials.json` when present.
    pub credentials_mode: Option<u32>,
}

/// Inspects `dir` read-only (never locking, creating, or modifying any file).
///
/// # Errors
///
/// [`Error::File`], [`Error::CredentialsUnreadable`], [`Error::NewerCredentials`],
/// or [`Error::Database`] when an existing file cannot be read or parsed.
pub fn audit_state_dir(dir: &Path) -> Result<StateDirAudit, Error> {
    let db_path = dir.join(DB_FILE);
    let cred_path = dir.join(CREDENTIALS_FILE);

    let db_mode = file_mode(&db_path)?;
    let credentials_mode = file_mode(&cred_path)?;

    let (schema_version, db_accounts) = read_db_accounts(&db_path)?;
    let cred_ids = read_credential_ids(&cred_path)?;

    let without_credential = db_accounts
        .iter()
        .filter(|id| !cred_ids.contains(id))
        .copied()
        .collect();
    let without_account = cred_ids
        .iter()
        .filter(|id| !db_accounts.contains(id))
        .copied()
        .collect();

    Ok(StateDirAudit {
        schema_version,
        latest_schema_version: LATEST,
        account_count: db_accounts.len(),
        credential_count: cred_ids.len(),
        without_credential,
        without_account,
        db_mode,
        credentials_mode,
    })
}

fn file_mode(path: &Path) -> Result<Option<u32>, Error> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.permissions().mode() & 0o777)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::File {
            path: path.to_owned(),
            source,
        }),
    }
}

fn read_db_accounts(path: &Path) -> Result<(Option<i64>, BTreeSet<AccountId>), Error> {
    if !path.exists() {
        return Ok((None, BTreeSet::new()));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|source| Error::Database {
        path: path.to_owned(),
        source,
    })?;
    let failed = |source| Error::Database {
        path: path.to_owned(),
        source,
    };
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(failed)?;
    let version: i64 = conn
        .query_row(READ_VERSION, [], |row| row.get(0))
        .map_err(failed)?;
    if version == 0 {
        return Ok((Some(0), BTreeSet::new()));
    }
    let mut stmt = conn.prepare("SELECT id FROM accounts").map_err(failed)?;
    let mut rows = stmt.query([]).map_err(failed)?;
    let mut ids = BTreeSet::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let raw: i64 = row.get(0).map_err(failed)?;
        ids.insert(account_id_from(raw));
    }
    Ok((Some(version), ids))
}

fn read_credential_ids(path: &Path) -> Result<BTreeSet<AccountId>, Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(source) => {
            return Err(Error::File {
                path: path.to_owned(),
                source,
            });
        }
    };
    let entries = credentials::parse_read_only(path, &bytes)?;
    Ok(entries.into_keys().collect())
}
