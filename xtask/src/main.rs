//! Repository maintenance tasks for Tug (`cargo xtask`).
//!
//! Runs local CI checks, Linux container CI checks, release benchmarks, schema
//! generation (`schemas/openapi.json` and `schemas/config.schema.json`), and
//! pinned tool installation under `target/`. Never writes outside the
//! repository or installs tools globally.

mod bench;
mod ci;
mod cmd;
mod error;
mod generated;
mod linux;
mod proxy;
mod rule;
mod tools;
mod workspace;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::error::Error;

const USAGE: &str = "usage: cargo xtask <command>

commands:
  ci                the whole check
  ci --linux        the whole check in a rust:1.100 container
  bench             three runs of the bench in release mode against performance targets
  bench --save      the same, saving the three JSON run documents under target/bench/
  openapi           write schemas/openapi.json from the control API definition
  schema            write schemas/config.schema.json from tug-config's schema definition
  tools             install cargo-deny and typos at pinned versions under target/";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let root = root();
    let result = match args.as_slice() {
        ["ci"] => ci::run(&root),
        ["ci", "--linux"] => linux::run(&root),
        ["bench"] => bench::run(&root, false),
        ["bench", "--save"] => bench::run(&root, true),
        ["openapi"] => generated::OPENAPI.write(&root),
        ["schema"] => generated::SCHEMA.write(&root),
        ["tools"] => tools::ensure(&root).map(|_| ()),
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(Error::Usage(USAGE)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The repository root, which is the folder above this package.
fn root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}
