//! Sequential local CI runner (`cargo xtask ci`).
//!
//! Runs formatting, Clippy, Rustdoc, workspace tests, generated schema checks,
//! workspace dependency rules, `cargo-deny`, and `typos`, printing one status
//! line per step and stopping at the first failure.

use std::path::Path;
use std::time::Instant;

use crate::cmd;
use crate::error::Error;
use crate::generated::{OPENAPI, SCHEMA};
use crate::rule;
use crate::tools;

/// Runs every CI check in order from repository root `root`.
pub fn run(root: &Path) -> Result<(), Error> {
    let started = Instant::now();
    step("fmt", || {
        cmd::quiet(cmd::cargo(root).args(["fmt", "--check"]))
    })?;
    step("clippy", || {
        cmd::quiet(cmd::cargo(root).args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]))
    })?;
    step("doc", || {
        cmd::quiet(
            cmd::cargo(root)
                .args(["doc", "--workspace", "--no-deps"])
                .env("RUSTDOCFLAGS", "-D warnings"),
        )
    })?;
    step("test", || {
        cmd::quiet(cmd::cargo(root).args(["test", "--workspace"]))
    })?;
    step("generated files", || {
        OPENAPI.check(root)?;
        SCHEMA.check(root)
    })?;
    step("dependency rule", || rule::check(root))?;
    let tools = tools::ensure(root)?;
    let path = tools.path()?;
    step("cargo deny", || {
        cmd::quiet(cmd::cargo(root).args(["deny", "check"]).env("PATH", &path))
    })?;
    step("typos", || {
        cmd::quiet(cmd::command(tools.typos()).current_dir(root))
    })?;
    println!("ci: passed in {:.0}s", started.elapsed().as_secs_f64());
    Ok(())
}

fn step(name: &str, work: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
    let started = Instant::now();
    let result = work();
    match &result {
        Ok(()) => println!(
            "ci: {name:<16} ok ({:.1}s)",
            started.elapsed().as_secs_f64()
        ),
        Err(_) => println!("ci: {name:<16} FAILED"),
    }
    result
}
