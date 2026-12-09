//! Shared client config-directory resolution and atomic file replacement for
//! opt-in CLI installers (`tug alias`, `tug skill`, `tug hook`).

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::execute::Context;

/// Resolves the Claude Code config directory (`$CLAUDE_CONFIG_DIR`, else
/// `$HOME/<CONFIG_IN_HOME>`).
pub(crate) fn claude_config_dir(context: &Context) -> Option<PathBuf> {
    if let Some(dir) = context.var("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = context.var("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(tug_providers::CONFIG_IN_HOME))
}

/// Resolves the Codex CLI config directory (`$CODEX_HOME`, else
/// `$HOME/<CODEX_CONFIG_DIR>`).
pub(crate) fn codex_config_dir(context: &Context) -> Option<PathBuf> {
    if let Some(dir) = context.var("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = context.var("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(tug_providers::CODEX_CONFIG_DIR))
}

/// Atomically replaces `path` with `bytes`, creating missing parent
/// directories, preserving existing Unix file permissions, and syncing the
/// temporary file before renaming.
pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8], tag: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mode = fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777);
    let pid = std::process::id();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{name}.{pid}.tug-{tag}.tmp"));
    let res = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(bits) = mode {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(bits))?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}
