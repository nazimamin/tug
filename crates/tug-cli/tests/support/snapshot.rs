//! Snapshot test helper comparing command output against `tests/snapshots/`.
//!
//! Run `TUG_UPDATE_SNAPSHOTS=1 cargo test -p tug-cli` to regenerate snapshot
//! files locally (disabled when `CI` is set). Test binaries include this file
//! via `#[path]`.

use std::env;
use std::fs;
use std::path::PathBuf;

/// Compares `actual` with the file `name` under `tests/snapshots/`, and
/// fails with both when they differ.
pub fn snapshot(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("snapshots")
        .join(name);
    if env::var_os("TUG_UPDATE_SNAPSHOTS").is_some_and(|update| update == "1") {
        assert!(
            env::var_os("CI").is_none(),
            "snapshots are not written again where CI is set"
        );
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "no snapshot {}: {error}. Write it with TUG_UPDATE_SNAPSHOTS=1, and read it before \
             it is committed.\n--- printed\n{actual}",
            path.display()
        )
    });
    assert!(
        expected == actual,
        "the output differs from the snapshot {}\n--- snapshot\n{expected}\n--- printed\n{actual}",
        path.display()
    );
}
