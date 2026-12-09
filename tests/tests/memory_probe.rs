//! Environment-driven entry point for `tug_tests::load::probe`.
//!
//! Run manually in release mode against the compiled `tug` binary:
//!
//! ```sh
//! cargo build --release -p tug
//! TUG_PROBE_OUT=/some/folder cargo test --release -p tug-tests --test memory_probe \
//!     -- --ignored --nocapture
//! ```
//!
//! Environment variables:
//! - `TUG_PROBE_IN_FLIGHT`: requests per wave (default `200`).
//! - `TUG_PROBE_BODY`: request body size in bytes (default `1048576`).
//! - `TUG_PROBE_WAVES`: wave count (default `20`).
//! - `TUG_PROBE_CLOSE`: set to `1` to close upstream connections after replies.
//! - `TUG_PROBE_AFTER`: comma-separated post-load wait seconds (default `5,30,120`).
//! - `TUG_PROBE_OUT`: output directory for `vmmap` and `heap` snapshots (unset skips snapshots).
//! - `TUG_PROBE_CHILD_ENV`: extra child env pairs as `NAME=value,NAME=value`.
//! - `TUG_PROBE_STACKS`: set to `1` to enable allocation stack logging (`malloc_history`).
//! - `TUG_PROBE_PROGRAM`: path to an alternate `tug` binary to probe.
//! - `TUG_PROBE_NUDGE`: scheduled idle nudges as `api@6,request@12`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use tug_tests::load::probe::{self, Nudge, Probe};

fn setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "the memory probe: minutes of load, run by hand"]
async fn memory_probe() {
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let probe = Probe {
        in_flight: setting("TUG_PROBE_IN_FLIGHT", "200").parse().unwrap(),
        body_bytes: setting("TUG_PROBE_BODY", "1048576").parse().unwrap(),
        waves: setting("TUG_PROBE_WAVES", "20").parse().unwrap(),
        close_upstream: setting("TUG_PROBE_CLOSE", "0") == "1",
        after: setting("TUG_PROBE_AFTER", "5,30,120")
            .split(',')
            .map(|seconds| Duration::from_secs_f64(seconds.trim().parse().unwrap()))
            .collect(),
        snapshots: std::env::var_os("TUG_PROBE_OUT").map(PathBuf::from),
        child_env: setting("TUG_PROBE_CHILD_ENV", "")
            .split(',')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        stacks: setting("TUG_PROBE_STACKS", "0") == "1",
        nudges: setting("TUG_PROBE_NUDGE", "")
            .split(',')
            .filter_map(|step| step.split_once('@'))
            .map(|(kind, at)| {
                let nudge = match kind {
                    "api" => Nudge::Api,
                    "request" => Nudge::Request,
                    other => panic!("no nudge is called {other}"),
                };
                (Duration::from_secs_f64(at.trim().parse().unwrap()), nudge)
            })
            .collect(),
    };
    let program = std::env::var_os("TUG_PROBE_PROGRAM")
        .map_or_else(|| target.join(profile).join("tug"), PathBuf::from);
    let lines = probe::run(&program, &probe).await.unwrap();
    println!("{probe:?}\n{lines}");
}
