//! Startup recovery for orphaned credentials renewed during an interrupted
//! import.
//!
//! When an import renews an expired Claude Code login, it writes the rotated
//! token pair to `credentials.json` under the target account ID before calling
//! the profile endpoint, because renewal invalidates Claude Code's previous
//! refresh token. If the server exits before saving the account record, the
//! next startup adopts that credential under its requested name (or the first
//! free `account-<n>`) with empty identity and plan fields that a later
//! `tug login` populates. Any other unowned credential is left for snapshot
//! loading to report.

use std::path::Path;

use tug_core::{Credential, adopted_name};
use tug_domain::{AccountName, AccountSettings, NewAccount, Plan, Provider, Record};
use tug_store::{Secret, Snapshot, Store};

use crate::error::Error;
use crate::serve::bridge;
use crate::serve::seed::on_disk;

/// Recovers orphaned import credentials from `opened` by creating their
/// missing account records and clearing the import-copy marker.
///
/// Each write waits until flushed to disk and logs one warning naming the
/// recovered account ID. If any account was adopted, reopens the store so the
/// returned snapshot includes it.
///
/// # Errors
///
/// Returns [`Error::Store`] if a write or the reopen fails.
pub(crate) fn recover_imports(
    dir: &Path,
    opened: (Snapshot, Store),
) -> Result<(Snapshot, Store), Error> {
    let (snapshot, store) = &opened;
    let mut held: Vec<(AccountName, Option<Credential>)> = snapshot
        .accounts
        .iter()
        .map(|account| {
            let credential = snapshot
                .credentials
                .get(&account.id())
                .and_then(parse_credential);
            (account.name().clone(), credential)
        })
        .collect();
    let mut adopted = 0_usize;
    for account in &snapshot.without_account {
        let Some(copy) = snapshot.credentials.get(account).and_then(parse_credential) else {
            continue;
        };
        let compared: Vec<(&AccountName, Option<&Credential>)> = held
            .iter()
            .map(|(name, credential)| (name, credential.as_ref()))
            .collect();
        let Some(name) = adopted_name(&copy, &compared) else {
            continue;
        };
        let new = NewAccount::new(
            *account,
            Provider::Anthropic,
            name.clone(),
            AccountSettings::default(),
            Plan::default(),
        );
        on_disk(|tell| store.save(vec![Record::Added(new)], tell))?;
        let claimed = copy.claimed();
        let stored = bridge::stored(&claimed);
        on_disk(|tell| store.replace_credential(*account, stored, tell))?;
        tracing::warn!(
            %account,
            "the login an import renewed had no account after the server ended, and its account is added with no identity"
        );
        held.push((name, Some(claimed)));
        adopted += 1;
    }
    if adopted == 0 {
        return Ok(opened);
    }
    drop(opened);
    Ok(Store::open(dir)?)
}

/// Parses a stored credential into `tug-core`'s representation, returning
/// `None` if unreadable (reported later during snapshot loading).
fn parse_credential(stored: &tug_store::Credential) -> Option<Credential> {
    let body = stored.body();
    Credential::from_stored(
        stored.access().expose(),
        stored.refresh().map(Secret::expose),
        stored.expires_at(),
        body.version(),
        body.value(),
    )
    .ok()
}
