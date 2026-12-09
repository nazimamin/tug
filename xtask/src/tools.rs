//! Pinned external CI tools installed locally under `target/tools/`.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cmd;
use crate::error::Error;
use crate::workspace;

/// External binary crate installed via `cargo install --locked`.
#[derive(Debug)]
struct Tool {
    package: &'static str,
    version: &'static str,
    binary: &'static str,
}

/// Pinned crates.io versions installed into `target/tools/`.
///
/// Bumping a version here causes the next `cargo xtask ci` or `cargo xtask
/// tools` invocation to rebuild that tool automatically.
const TOOLS: [Tool; 2] = [
    Tool {
        package: "cargo-deny",
        version: "0.22.2",
        binary: "cargo-deny",
    },
    Tool {
        package: "typos-cli",
        version: "1.52.2",
        binary: "typos",
    },
];

/// Paths to the locally installed CI tool binaries.
#[derive(Debug)]
pub struct Tools {
    bin: PathBuf,
}

impl Tools {
    /// Returns a `PATH` string with the local tools directory prepended so
    /// `cargo deny` locates the pinned `cargo-deny` binary.
    pub fn path(&self) -> Result<OsString, Error> {
        let rest = std::env::var_os("PATH").unwrap_or_default();
        let folders = std::iter::once(self.bin.clone()).chain(std::env::split_paths(&rest));
        std::env::join_paths(folders)
            .map_err(|error| Error::Failed(format!("cannot add the tools to PATH: {error}")))
    }

    /// Returns the path to the pinned `typos` executable.
    pub fn typos(&self) -> PathBuf {
        self.bin.join("typos")
    }
}

/// Ensures every pinned tool is installed under `<target>/tools/`.
///
/// Uses the active Cargo target directory so host and Linux container builds
/// maintain separate tool binaries.
pub fn ensure(root: &Path) -> Result<Tools, Error> {
    let tools = workspace::target_dir(&workspace::metadata(root, &["--no-deps"])?)?.join("tools");
    let bin = tools.join("bin");
    let build = tools.join("build");
    for tool in &TOOLS {
        if installed_version(&bin, tool).as_deref() == Some(tool.version) {
            println!("tools: {} {} is installed", tool.package, tool.version);
            continue;
        }
        println!(
            "tools: installing {} {} into {}",
            tool.package,
            tool.version,
            tools.display()
        );
        cmd::loud(
            cmd::cargo(root)
                .args([
                    "install",
                    "--locked",
                    "--version",
                    tool.version,
                    tool.package,
                    "--root",
                ])
                .arg(&tools)
                .arg("--target-dir")
                .arg(&build),
        )?;
    }
    // The build folder holds well over a gigabyte once both tools are built,
    // and nothing reads it again unless a version changes.
    if build.exists() {
        fs::remove_dir_all(&build).map_err(Error::io(&build))?;
    }
    Ok(Tools { bin })
}

/// The version the installed binary reports, such as `0.22.2` from
/// `cargo-deny 0.22.2`. `None` when it is not installed.
fn installed_version(bin: &Path, tool: &Tool) -> Option<String> {
    let output = cmd::command(bin.join(tool.binary))
        .arg("--version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace().nth(1).map(str::to_owned)
}
