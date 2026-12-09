//! The signals `tug claude` passes to `claude` and the ones it drops. The test
//! signals its own process, as a terminal or a supervisor signals `tug claude`,
//! so it is alone in this binary: no other test runs while it does.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use clap::Parser;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tug_cli::{Cli, Context, execute_in};

/// A stand-in for `claude` that writes each signal it gets, says when it is
/// ready, and exits 7 at a SIGTERM. It ends by itself, with 9, when no
/// SIGTERM comes, so a test that fails leaves nothing running.
const CLAUDE: &str = r#"#!/bin/sh
out="$TUG_TEST_OUT"
trap 'echo HUP >> "$out/signals"' HUP
trap 'echo INT >> "$out/signals"' INT
trap 'echo TERM >> "$out/signals"; exit 7' TERM
: > "$out/ready"
i=0
while [ "$i" -lt 300 ]; do sleep 0.05; i=$((i + 1)); done
exit 9
"#;

/// Waits up to 10 seconds for `done`, and says whether it came.
async fn until(done: impl Fn() -> bool) -> bool {
    for _ in 0..400 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

fn signals(out: &Path) -> String {
    fs::read_to_string(out.join("signals")).unwrap_or_default()
}

#[tokio::test]
async fn sigterm_and_sighup_reach_claude_and_sigint_does_not() {
    let root = tempfile::tempdir().unwrap();
    let [bin, state, out] = ["bin", "state", "out"].map(|name| root.path().join(name));
    for folder in [&bin, &state, &out] {
        fs::create_dir(folder).unwrap();
    }
    let script = bin.join("claude");
    fs::write(&script, CLAUDE).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    // The server is down, so `--auto-fallback` starts claude with no launch:
    // the signals are the same either way.
    let vars = [
        ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
        ("TUG_STATE_DIR", state.display().to_string()),
        (
            "TUG_CONFIG",
            root.path().join("none.toml").display().to_string(),
        ),
        ("TUG_TEST_OUT", out.display().to_string()),
    ];
    let command = Cli::try_parse_from(["tug", "claude", "--auto-fallback"])
        .unwrap()
        .into_command();
    let context = Context::new(vars, root.path(), std::io::sink());

    let me = Pid::this();
    let signal_it = async {
        // Signalled before `tug claude` takes its signals, this process would
        // end, so the first waits for claude.
        if !until(|| out.join("ready").exists()).await {
            return;
        }
        kill(me, Signal::SIGHUP).unwrap();
        until(|| signals(&out) == "HUP\n").await;
        // An interrupt from the terminal reaches claude from the terminal,
        // so tug drops its own and outlives it.
        kill(me, Signal::SIGINT).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        kill(me, Signal::SIGTERM).unwrap();
    };
    let both = async { tokio::join!(execute_in(command, context), signal_it) };
    let (exit, ()) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .unwrap();

    assert_eq!(signals(&out), "HUP\nTERM\n");
    assert_eq!(exit.code(), 7);
}
