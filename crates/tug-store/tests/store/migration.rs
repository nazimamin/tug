//! Numbered migrations at open: an older database is copied beside itself
//! first, and a newer one is refused and left as it is.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::Connection;
use tug_domain::Record;
use tug_store::{Error, Store};

use crate::support::{
    assert_migrated_from, database, folder, new_account, open, seed_schema_at, wait,
};

fn version(connection: &Connection) -> i64 {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

fn copies(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".bak"))
        .collect();
    names.sort();
    names
}

/// A file made by hand at version 0, holding a table of its own.
#[test]
fn an_older_database_is_copied_beside_itself_then_migrated() {
    let folder = folder();
    let dir = folder.path();
    database(dir)
        .execute_batch("CREATE TABLE notes (text TEXT); INSERT INTO notes VALUES ('kept');")
        .unwrap();

    let (snapshot, store) = open(dir);
    assert!(snapshot.accounts.is_empty());
    assert_eq!(copies(dir), ["state.db.v0.bak"]);
    let copy_path = dir.join("state.db.v0.bak");
    let mode = fs::metadata(&copy_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let copy = Connection::open(&copy_path).unwrap();
    assert_eq!(version(&copy), 0);
    let note: String = copy
        .query_row("SELECT text FROM notes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(note, "kept");
    assert_eq!(version(&database(dir)), 8);

    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    drop(store);
    fs::remove_file(&copy_path).unwrap();
    let (snapshot, _store) = open(dir);
    assert_eq!(snapshot.accounts.len(), 1);
    assert!(
        copies(dir).is_empty(),
        "a database at the newest version is not copied"
    );
}

#[test]
fn a_v1_database_is_backed_up_to_v1_bak_and_migrated_to_v2() {
    let folder = folder();
    let dir = folder.path();
    let conn = database(dir);
    seed_schema_at(&conn, 1);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled) VALUES (1, 'anthropic', 'work', 0);",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(dir);
    assert_eq!(copies(dir), ["state.db.v1.bak"]);
    assert_migrated_from(dir, 1);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].name().as_str(), "work");
    assert_eq!(snapshot.accounts[0].cordoned_at(), None);
    drop(store);
}

#[test]
fn a_new_folder_has_nothing_to_copy() {
    let folder = folder();
    let _store = open(folder.path());
    assert!(copies(folder.path()).is_empty());
    assert_eq!(version(&database(folder.path())), 8);
}

#[test]
fn a_database_from_a_newer_tug_is_refused_and_left_as_it_is() {
    let folder = folder();
    let dir = folder.path();
    database(dir)
        .execute_batch("CREATE TABLE later (x INTEGER); PRAGMA user_version = 99;")
        .unwrap();
    let before = fs::read(dir.join("state.db")).unwrap();

    let error = Store::open(dir).unwrap_err();
    assert!(
        matches!(
            error,
            Error::NewerDatabase {
                found: 99,
                known: 8,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("newer Tug"), "{error}");
    assert_eq!(fs::read(dir.join("state.db")).unwrap(), before);
    assert!(copies(dir).is_empty());

    // The refusal let go of the folder: the next try is refused the same way.
    let again = Store::open(dir).unwrap_err();
    assert!(matches!(again, Error::NewerDatabase { .. }), "{again:?}");
}
