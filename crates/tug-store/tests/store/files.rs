//! What is on disk and who may read it: owner-only files, no secret where
//! it does not belong, and the mismatches between the two files.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;
use tug_domain::Record;
use tug_store::{Body, Credential, Error, Launch, LaunchId, Secret, Store, TokenHash};

use crate::support::{HOUR, NOW, credential, folder, id, new_account, open, wait};

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn the_folder_and_every_file_in_it_are_the_owners_alone() {
    let folder = folder();
    let dir = folder.path().join("state");
    let (_, store) = open(&dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    wait(|done| store.replace_credential(id(1), credential(1), done)).unwrap();

    assert_eq!(mode(&dir), 0o700);
    for file in [
        "state.db",
        "state.db-wal",
        "state.db-shm",
        "credentials.json",
        "lock",
    ] {
        assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
    }
}

#[test]
fn files_others_could_read_are_narrowed_at_open() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.replace_credential(id(1), credential(1), done)).unwrap();
    drop(store);
    for file in ["state.db", "credentials.json"] {
        fs::set_permissions(dir.join(file), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let _store = open(dir);
    for file in ["state.db", "credentials.json"] {
        assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
    }
}

const ACCESS: &str = "sk-ant-oat01-access-secret";
const REFRESH: &str = "sk-ant-ort01-refresh-secret";
const LAUNCH: &str = "launch-token-secret";
const EMAIL: &str = "owner@example.com";

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

const SECRETS: [&str; 4] = [ACCESS, REFRESH, LAUNCH, EMAIL];

/// Fails when `text` holds a secret.
fn holds_none(text: &[u8], place: &str) {
    for secret in SECRETS {
        assert!(!contains(text, secret), "{secret} is in {place}");
    }
}

/// Writes an account, a credential whose body names its owner, and a
/// launch, and returns the credential and the launch.
fn write_secrets(store: &Store) -> (Credential, Launch) {
    let kept = Credential::new(
        Secret::from(ACCESS),
        Some(Secret::from(REFRESH)),
        NOW + HOUR,
        Body::new(1, json!({ "email": EMAIL })),
    );
    let started = Launch::new(
        LaunchId::from(1),
        TokenHash::of(LAUNCH),
        NOW,
        Body::new(1, json!({})),
    );
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    wait(|done| store.replace_credential(id(1), kept.clone(), done)).unwrap();
    wait(|done| store.register_launch(started.clone(), done)).unwrap();
    (kept, started)
}

/// The proxy's "exportQuotaState carries only persistable fields and identity,
/// no credentials": no token, and not the owner's address, is in the database
/// or its write-ahead files, while it is open or after.
#[test]
fn a_secret_never_reaches_the_database() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    write_secrets(&store);
    for file in ["state.db", "state.db-wal", "state.db-shm"] {
        holds_none(&fs::read(dir.join(file)).unwrap(), file);
    }
    drop(store);
    holds_none(&fs::read(dir.join("state.db")).unwrap(), "state.db");
}

#[test]
fn a_secret_never_reaches_a_debug_line() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    let (kept, started) = write_secrets(&store);
    drop(store);

    let (snapshot, store) = open(dir);
    assert_eq!(snapshot.credentials[&id(1)], kept);
    assert_eq!(snapshot.launches, std::slice::from_ref(&started));
    let lines = [
        format!("{snapshot:?}"),
        format!("{kept:?}"),
        format!("{started:?}"),
        format!("{:?}", Secret::from(ACCESS)),
        format!("{store:?}"),
    ];
    for line in &lines {
        holds_none(line.as_bytes(), line);
    }
}

/// A token where a number belongs, a token in a field the format does not
/// have, and a newer file, are refused without their text.
#[test]
fn a_secret_never_reaches_an_error() {
    let folder = folder();
    let dir = folder.path();
    let shapes = [
        json!({ "version": 1, "accounts": { "1": {
            "access_token": "a", "expires_at": ACCESS,
            "body": { "version": 1, "value": EMAIL } } } }),
        json!({ "version": 1, "accounts": { "1": { "access_token": 7, "refresh": REFRESH } } }),
        json!({ "version": 9, "accounts": { "1": { "access_token": ACCESS } } }),
    ];
    for shape in shapes {
        fs::write(dir.join("credentials.json"), shape.to_string()).unwrap();
        let error = Store::open(dir).unwrap_err();
        let said = format!("{error} {error:?}");
        let refused = matches!(
            error,
            Error::CredentialsUnreadable { .. } | Error::NewerCredentials { .. }
        );
        assert!(refused, "{said}");
        holds_none(said.as_bytes(), &said);
    }
}

/// A crash between the two writes of an added or a removed account leaves
/// an account with no credential, or a credential with no account. Both are
/// reported, and neither stops the start.
#[test]
fn an_account_without_a_credential_and_a_credential_without_an_account_are_reported() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    let added = (1..=3).map(|number| Record::Added(new_account(number, &format!("a{number}"))));
    wait(|done| store.save(added.collect(), done)).unwrap();
    for number in [2, 4, 5] {
        wait(|done| store.replace_credential(id(number), credential(number), done)).unwrap();
    }
    drop(store);

    let (snapshot, _store) = open(dir);
    assert_eq!(snapshot.without_credential, [id(1), id(3)]);
    assert_eq!(snapshot.without_account, [id(4), id(5)]);
    assert_eq!(snapshot.accounts.len(), 3);
    assert_eq!(snapshot.credentials.len(), 3);
}

/// A removed credential is gone from the file, and removing one the file
/// does not hold succeeds.
#[test]
fn a_credential_removed_is_gone_from_the_file() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    for number in [1, 2] {
        wait(|done| store.replace_credential(id(number), credential(number), done)).unwrap();
    }
    wait(|done| store.remove_credential(id(1), done)).unwrap();
    wait(|done| store.remove_credential(id(9), done)).unwrap();
    let file = fs::read_to_string(dir.join("credentials.json")).unwrap();
    assert!(!file.contains("access-token-1") && file.contains("access-token-2"));
    drop(store);
    let (snapshot, _store) = open(dir);
    assert_eq!(
        snapshot.credentials.keys().copied().collect::<Vec<_>>(),
        [id(2)]
    );
}
