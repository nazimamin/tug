//! Persistence for the `callback.net` cross-machine sync session token (`callback.json`).
//!
//! - Stored with owner-only (`0600`) permissions and replaced atomically via a
//!   synced temporary file, rename, and parent-directory sync.
//! - Missing or unreadable JSON is treated as signed out (`None`) so a corrupt
//!   sync token never blocks server startup.

use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tug_domain::Time;

use crate::credentials::OWNER_ONLY;
use crate::error::Error;
use crate::secret::Secret;

/// File name in the state folder.
pub(crate) const FILE: &str = "callback.json";
const TEMPORARY: &str = "callback.json.tmp";

/// Stored `callback.net` OAuth2 session token for cross-machine token sync.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackToken {
    /// Bearer access token.
    pub access_token: Secret,
    /// Optional refresh token used to renew `access_token`.
    pub refresh_token: Option<Secret>,
    /// Token type reported by the server (usually `"Bearer"`).
    pub token_type: Option<String>,
    /// Stated access-token lifetime in seconds, if provided.
    pub expires_in: Option<u64>,
    /// OAuth2 client ID the token was issued to (required for refreshes).
    pub client_id: String,
    /// Epoch milliseconds when `access_token` was obtained.
    pub obtained_at: Time,
    /// Epoch milliseconds when this sign-in session started.
    ///
    /// Preserved across token renewals and reset on each new sign-in so
    /// pending removals can detect a session change.
    pub signed_in_at: Option<Time>,
}

impl fmt::Debug for CallbackToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackToken")
            .field("access_token", &self.access_token)
            .field("refresh_token", &self.refresh_token)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("client_id", &self.client_id)
            .field("obtained_at", &self.obtained_at)
            .field("signed_in_at", &self.signed_in_at)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct StoredCallbackToken {
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_in: Option<u64>,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    obtained_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signed_in_at: Option<i64>,
}

/// Manages `callback.json` on the store writer thread.
#[derive(Debug)]
pub(crate) struct CallbackFile {
    dir: PathBuf,
    path: PathBuf,
    token: Option<CallbackToken>,
}

impl CallbackFile {
    /// Opens `callback.json` in `dir`, cleaning up any leftover temporary file.
    ///
    /// Missing or malformed JSON reads as `None` (signed out).
    pub(crate) fn open(dir: &Path) -> Result<CallbackFile, Error> {
        let path = dir.join(FILE);
        let temp = dir.join(TEMPORARY);
        if let Err(source) = remove_if_present(&temp) {
            return Err(Error::File { path: temp, source });
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(CallbackFile {
                    dir: dir.to_owned(),
                    path,
                    token: None,
                });
            }
            Err(source) => return Err(Error::File { path, source }),
        };
        let _ = fs::set_permissions(&path, Permissions::from_mode(OWNER_ONLY));
        let token = parse_tolerant(&bytes);
        Ok(CallbackFile {
            dir: dir.to_owned(),
            path,
            token,
        })
    }

    pub(crate) fn token(&self) -> Option<CallbackToken> {
        self.token.clone()
    }

    /// Saves `Some(token)` atomically with mode `0600`, or removes
    /// `callback.json` when `None`.
    pub(crate) fn save(&mut self, token: Option<CallbackToken>) -> Result<(), Error> {
        let failed = |source| Error::File {
            path: self.path.clone(),
            source,
        };
        match &token {
            Some(tok) => {
                let wire = StoredCallbackToken {
                    access_token: tok.access_token.expose().to_owned(),
                    refresh_token: tok.refresh_token.as_ref().map(|s| s.expose().to_owned()),
                    token_type: tok.token_type.clone(),
                    expires_in: tok.expires_in,
                    client_id: tok.client_id.clone(),
                    obtained_at: tok.obtained_at.as_millis(),
                    signed_in_at: tok.signed_in_at.map(Time::as_millis),
                };
                let mut bytes =
                    serde_json::to_vec_pretty(&wire).map_err(|error| failed(error.into()))?;
                bytes.push(b'\n');
                write_atomic(&self.dir, &self.path, &bytes).map_err(failed)?;
            }
            None => {
                remove_if_present(&self.path).map_err(failed)?;
                let _ = File::open(&self.dir).and_then(|d| d.sync_all());
            }
        }
        self.token = token;
        Ok(())
    }
}

/// Parses `callback.json` tolerantly, returning `None` for invalid JSON or an
/// empty `access_token`.
fn parse_tolerant(bytes: &[u8]) -> Option<CallbackToken> {
    let wire: StoredCallbackToken = serde_json::from_slice(bytes).ok()?;
    if wire.access_token.is_empty() {
        return None;
    }
    Some(CallbackToken {
        access_token: Secret::from(wire.access_token),
        refresh_token: wire
            .refresh_token
            .filter(|s| !s.is_empty())
            .map(Secret::from),
        token_type: wire.token_type,
        expires_in: wire.expires_in,
        client_id: wire.client_id,
        obtained_at: Time::from_millis(wire.obtained_at),
        signed_in_at: wire.signed_in_at.map(Time::from_millis),
    })
}

fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(TEMPORARY);
    remove_if_present(&temporary)?;
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(OWNER_ONLY)
            .open(&temporary)?;
        file.set_permissions(Permissions::from_mode(OWNER_ONLY))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(dir)?.sync_all()
    })();
    if written.is_err() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_token() -> CallbackToken {
        CallbackToken {
            access_token: Secret::from("cb-access-secret"),
            refresh_token: Some(Secret::from("cb-refresh-secret")),
            token_type: Some("Bearer".to_owned()),
            expires_in: Some(3600),
            client_id: "oaap-test".to_owned(),
            obtained_at: Time::from_millis(1_800_000_000_000),
            signed_in_at: Some(Time::from_millis(1_799_999_000_000)),
        }
    }

    #[test]
    fn round_trips_with_0600_mode_and_redacts_debug() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = CallbackFile::open(dir.path()).unwrap();
        assert!(file.token().is_none());

        let tok = sample_token();
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains("cb-access-secret"));
        assert!(!dbg.contains("cb-refresh-secret"));

        file.save(Some(tok.clone())).unwrap();
        let meta = fs::metadata(dir.path().join(FILE)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(!dir.path().join(TEMPORARY).exists());

        let reopened = CallbackFile::open(dir.path()).unwrap();
        assert_eq!(reopened.token(), Some(tok));

        file.save(None).unwrap();
        assert!(!dir.path().join(FILE).exists());
        assert!(CallbackFile::open(dir.path()).unwrap().token().is_none());
    }

    #[test]
    fn corrupt_or_empty_token_file_reads_as_signed_out() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), b"{not-json").unwrap();
        assert!(CallbackFile::open(dir.path()).unwrap().token().is_none());

        fs::write(dir.path().join(FILE), br#"{"access_token":""}"#).unwrap();
        assert!(CallbackFile::open(dir.path()).unwrap().token().is_none());
    }
}
