//! Cargo workspace metadata helpers for `xtask`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cmd;
use crate::error::Error;

/// Runs `cargo metadata --format-version 1` in `root` with `extra` flags and
/// parses the JSON response.
pub fn metadata(root: &Path, extra: &[&str]) -> Result<Value, Error> {
    let stdout = cmd::stdout(
        cmd::cargo(root)
            .args(["metadata", "--format-version", "1"])
            .args(extra),
    )?;
    serde_json::from_slice(&stdout).map_err(|error| {
        Error::Failed(format!(
            "cannot read what `cargo metadata` printed: {error}"
        ))
    })
}

/// Extracts `target_directory` from parsed `cargo metadata` JSON, respecting
/// `CARGO_TARGET_DIR` and Cargo configuration.
pub fn target_dir(metadata: &Value) -> Result<PathBuf, Error> {
    metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| Error::Failed("`cargo metadata` names no target folder".to_owned()))
}
