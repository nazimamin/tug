//! Launches: registered and ended as acknowledged writes, kept by the hash
//! of their token, and read back while they have not ended, so that a
//! running client's token is still known after a restart.

use serde_json::json;
use tug_store::{Body, Error, Launch, LaunchId, TokenHash};

use crate::support::{HOUR, NOW, database, folder, launch, open, wait};

#[test]
fn a_launch_is_read_back_until_it_ends_and_its_token_is_known_by_its_hash() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    let body = json!({ "rule": { "prefer": ["work"] }, "client": "claude" });
    let late = Launch::new(
        LaunchId::from(u64::MAX),
        TokenHash::of("launch-token-late"),
        NOW + HOUR,
        Body::new(3, body),
    );
    for started in [launch(2), late.clone(), launch(1), launch(3)] {
        wait(|done| store.register_launch(started, done)).unwrap();
    }
    wait(|done| store.end_launch(LaunchId::from(2), NOW + HOUR, done)).unwrap();
    drop(store);

    let (snapshot, _store) = open(dir);
    assert_eq!(snapshot.launches, [launch(1), launch(3), late]);
    let first = &snapshot.launches[0];
    assert_eq!(first.token(), TokenHash::of("launch-token-1"));
    assert_ne!(first.token(), TokenHash::of("launch-token-2"));
}

/// Ending a launch that ended already keeps its first end; ending one that
/// was never registered, or registering one twice, is refused with the ID.
#[test]
fn a_launch_ends_once_and_is_registered_once() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.register_launch(launch(1), done)).unwrap();
    wait(|done| store.end_launch(LaunchId::from(1), NOW + HOUR, done)).unwrap();
    wait(|done| store.end_launch(LaunchId::from(1), NOW + 2 * HOUR, done)).unwrap();
    let unknown = wait(|done| store.end_launch(LaunchId::from(9), NOW, done)).unwrap_err();
    assert!(matches!(unknown, Error::UnknownLaunch(id) if id == LaunchId::from(9)));
    let again = wait(|done| store.register_launch(launch(1), done)).unwrap_err();
    assert!(matches!(again, Error::LaunchExists(id) if id == LaunchId::from(1)));
    drop(store);

    let sql = "SELECT ended_at FROM launches WHERE id = 1";
    let ended: i64 = database(dir).query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(ended, (NOW + HOUR).as_millis());
}
