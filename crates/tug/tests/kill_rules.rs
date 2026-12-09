//! Crash and restart durability tests for routing rules and reservations:
//!
//! 1. A pin reported as saved is there after a `SIGKILL`.
//! 2. A rule reported as removed stays removed after a `SIGKILL`.
//! 3. A launch with its reservation survives a `SIGKILL` while its client keeps
//!    running.
//! 4. A permanent reservation with no running holder is there after a `SIGKILL`.
//! 5. A clean stop drops `StoreReader` before closing `Store`, allowing SQLite
//!    to truncate `state.db-wal` cleanly.
//!
//! Each kill test starts a child process running `tug::serve::start` on a
//! temporary folder, performs `SaveGate`-acknowledged mutations through
//! `running.core()`, signals readiness on stdout, and receives `SIGKILL`
//! immediately (so `Running::stop` never runs). The parent then starts the
//! built `tug serve` binary on the exact same folder and proves the routing
//! behavior with live proxy requests against `FakeAnthropic`.

#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::env;
use std::io::{self, BufRead, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tug::serve::{self, Paths};
use tug_config::ClientMode;
use tug_core::{Client, LaunchRuleEnd, LaunchRuleSpec, NewLaunch, NewRule};
use tug_domain::{
    AccountChoice, AccountId, ModelPattern, Reservation, ReserveOthers, RuleScope, SessionId, When,
};
use tug_testkit::AccountId as FakeAccountId;

use program::{Bed, PATIENCE, ask, ask_tunnel};

const CHILD_SPEC: &str = "TUG_KILL_RULES_SPEC";
const READY_PREFIX: &str = "@ready ";
const ORPHANED: i32 = 125;
const OPUS: &str = "claude-opus-5";
const FABLE: &str = "claude-fable-5";
const PINNED_SESSION: &str = "session-kill-pin-1";
const OUTSIDER_SESSION: &str = "session-kill-outsider-1";
const PERMANENT_SESSION: &str = "session-kill-perm-1";

#[derive(Debug, Serialize, Deserialize)]
struct Spec {
    scenario: String,
    config: PathBuf,
    state_dir: PathBuf,
    claude_config_dir: PathBuf,
    client_pid: Option<u32>,
}

/// Drops a spawned child by sending `SIGKILL` and reaping it, so no process
/// ever outlives a test even on assertion failure.
struct GuardedChild {
    child: Child,
}

impl GuardedChild {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn kill_and_reap(mut self) {
        let _ = kill(
            Pid::from_raw(self.child.id().cast_signed()),
            Signal::SIGKILL,
        );
        let _ = self.child.wait();
    }
}

impl Drop for GuardedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The child side of the kill tests. Never run directly.
#[test]
#[ignore = "child process invoked by kill-rule tests"]
fn child() {
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        std::process::exit(ORPHANED);
    });
    let raw = env::var(CHILD_SPEC).unwrap();
    let spec: Spec = serde_json::from_str(&raw).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(run_child(spec));
}

async fn run_child(spec: Spec) {
    let paths = Paths {
        config: spec.config,
        state_dir: spec.state_dir,
        claude_config_dir: spec.claude_config_dir.clone(),
    };
    let running = serve::start(paths, serve::system_time()).await.unwrap();
    let core = running.core();
    let reply = match spec.scenario.as_str() {
        "pin_saved" => {
            core.add_rule(pin_session_b(PINNED_SESSION)).await.unwrap();
            "ok".to_owned()
        }
        "rule_removed" => {
            let added = core.add_rule(pin_session_b(PINNED_SESSION)).await.unwrap();
            core.remove_rule(added.rule.id).await.unwrap();
            "ok".to_owned()
        }
        "launch_reservation" => {
            let pid = spec.client_pid.expect("client_pid required");
            let work = spec.claude_config_dir.join("work");
            std::fs::create_dir_all(&work).unwrap();
            let reg = core
                .register_launch(NewLaunch {
                    pid,
                    cwd: work,
                    mode: ClientMode::Mitm,
                    client: Client::ClaudeCode,
                    claude_config_dir: None,
                    profile: None,
                    rule: Some(LaunchRuleSpec {
                        when: When {
                            provider: None,
                            models: vec![ModelPattern::new("*fable*").unwrap()],
                        },
                        accounts: Some(AccountChoice::Only(vec![AccountId::from(1)])),
                        model: None,
                        reserve: Some(Reservation {
                            account: AccountId::from(1),
                            models: vec![ModelPattern::new("*fable*").unwrap()],
                            others: ReserveOthers::Never,
                            permanent: false,
                        }),
                        on_unavailable: None,
                        ends: LaunchRuleEnd::SessionEnd,
                    }),
                })
                .await
                .unwrap();
            reg.token.as_str().to_owned()
        }
        "permanent_reservation" => {
            // Write a dead-PID Claude session record to prove upkeep never
            // drops a permanent reservation even when its client PID is gone.
            let sessions_dir = spec.claude_config_dir.join("sessions");
            std::fs::create_dir_all(&sessions_dir).unwrap();
            std::fs::write(
                sessions_dir.join("999999.json"),
                json!({
                    "pid": 999_999_u32,
                    "sessionId": PERMANENT_SESSION,
                    "cwd": "/tmp/gone",
                    "startedAt": 1_700_000_000_000_i64,
                })
                .to_string(),
            )
            .unwrap();
            core.add_rule(NewRule {
                scope: RuleScope::Session(SessionId::try_from(PERMANENT_SESSION).unwrap()),
                when: When {
                    provider: None,
                    models: vec![ModelPattern::new("*fable*").unwrap()],
                },
                accounts: Some(AccountChoice::Only(vec![AccountId::from(1)])),
                model: None,
                reserve: Some(Reservation {
                    account: AccountId::from(1),
                    models: vec![ModelPattern::new("*fable*").unwrap()],
                    others: ReserveOthers::Never,
                    permanent: true,
                }),
                on_unavailable: None,
                ends: LaunchRuleEnd::Cleared,
            })
            .await
            .unwrap();
            "ok".to_owned()
        }
        other => panic!("unknown scenario: {other}"),
    };
    println!("{READY_PREFIX}{reply}");
    io::stdout().flush().unwrap();
    // Stay alive without running `stop()` so the parent's `SIGKILL` ends us.
    std::future::pending::<()>().await;
}

fn pin_session_b(session: &str) -> NewRule {
    NewRule {
        scope: RuleScope::Session(SessionId::try_from(session).unwrap()),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![AccountId::from(2)])),
        model: None,
        reserve: None,
        on_unavailable: None,
        ends: LaunchRuleEnd::Cleared,
    }
}

/// Runs `scenario` in a child process until it prints `@ready <payload>`, then
/// sends `SIGKILL` and waits for the child to die.
async fn run_and_kill_child(bed: &Bed, scenario: &str, client_pid: Option<u32>) -> String {
    let spec = Spec {
        scenario: scenario.to_owned(),
        config: bed.folder.config(),
        state_dir: bed.folder.state(),
        claude_config_dir: bed.folder.path("claude"),
        client_pid,
    };
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .args(["--test-threads", "1", "-q"])
        .env(CHILD_SPEC, serde_json::to_string(&spec).unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let guarded = GuardedChild { child };
    let payload = tokio::task::spawn_blocking(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some((_, payload)) = line.split_once(READY_PREFIX) {
                return payload.to_owned();
            }
        }
        panic!("child exited before reporting readiness");
    });
    let payload = tokio::time::timeout(PATIENCE, payload)
        .await
        .expect("timed out waiting for kill-test child")
        .unwrap();
    guarded.kill_and_reap();
    payload
}

fn take_messages(bed: &Bed) -> Vec<tug_testkit::RecordedRequest> {
    bed.fake
        .take_requests()
        .into_iter()
        .filter(|request| request.path.starts_with("/v1/messages"))
        .collect()
}

// ----------------------------------------------------------------- proofs

/// Proof 1: a pin reported as saved is still in force after `SIGKILL`.
#[tokio::test]
async fn a_pin_reported_as_saved_is_there_after_a_kill() {
    let bed = Bed::new(&["a", "b"], &[(1, "a", json!({})), (2, "b", json!({}))], "").await;
    run_and_kill_child(&bed, "pin_saved", None).await;

    let (served, at) = bed.start().await;
    let _ = take_messages(&bed);
    let status = ask(at.proxy, "", PINNED_SESSION, OPUS).await;
    assert_eq!(status, 200);
    let reached = take_messages(&bed);
    assert_eq!(reached.len(), 1);
    assert_eq!(
        reached[0].account,
        Some(FakeAccountId::new("b")),
        "saved hard pin to `b` must survive SIGKILL"
    );
    drop(served);
}

/// Proof 2: a rule reported as removed stays removed after `SIGKILL`.
#[tokio::test]
async fn a_rule_reported_as_removed_stays_removed_after_a_kill() {
    let bed = Bed::new(&["a", "b"], &[(1, "a", json!({})), (2, "b", json!({}))], "").await;
    run_and_kill_child(&bed, "rule_removed", None).await;

    let (served, at) = bed.start().await;
    let _ = take_messages(&bed);
    let status = ask(at.proxy, "", PINNED_SESSION, OPUS).await;
    assert_eq!(status, 200);
    let reached = take_messages(&bed);
    assert_eq!(reached.len(), 1);
    assert_eq!(
        reached[0].account,
        Some(FakeAccountId::new("a")),
        "removed pin must stay removed after SIGKILL"
    );
    drop(served);
}

/// Proof 3: a launch with its reservation survives `SIGKILL` while its client
/// process keeps running.
#[tokio::test]
async fn a_launch_with_its_reservation_survives_a_kill_while_its_client_keeps_running() {
    let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
    let client = GuardedChild {
        child: Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    };
    let token = run_and_kill_child(&bed, "launch_reservation", Some(client.pid())).await;

    let (served, at) = bed.start().await;
    let cert = bed.folder.state().join("ca").join("ca.pem");
    let _ = take_messages(&bed);

    // Outsider asking for Fable is refused because the launch holds Fable on `a`.
    let outsider_fable = ask(at.proxy, "", OUTSIDER_SESSION, FABLE).await;
    assert_eq!(outsider_fable, 429, "outsider Fable must be refused");
    assert!(
        take_messages(&bed).is_empty(),
        "refused Fable must not reach upstream"
    );

    // Outsider asking for Opus still succeeds on `a`.
    let outsider_opus = ask(at.proxy, "", OUTSIDER_SESSION, OPUS).await;
    assert_eq!(outsider_opus, 200, "outsider Opus must succeed");
    assert_eq!(take_messages(&bed).len(), 1);

    // The launch holder carrying its MITM tunnel token succeeds for Fable on `a`.
    let holder_fable = ask_tunnel(at.proxy, &token, &cert, "holder-session", FABLE).await;
    assert_eq!(holder_fable, "200", "launch holder Fable must succeed");
    let reached = take_messages(&bed);
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0].account, Some(FakeAccountId::new("a")));

    drop(served);
    client.kill_and_reap();
}

/// Proof 4: a permanent reservation with no running holder survives `SIGKILL`
/// and startup upkeep.
#[tokio::test]
async fn a_permanent_reservation_with_no_running_holder_is_there_after_a_kill() {
    let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
    run_and_kill_child(&bed, "permanent_reservation", None).await;

    let (served, at) = bed.start().await;
    // Allow startup upkeep a beat to inspect `<claude_config_dir>/sessions/`.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = take_messages(&bed);

    // Outsider asking for Fable is still refused.
    let outsider_fable = ask(at.proxy, "", OUTSIDER_SESSION, FABLE).await;
    assert_eq!(
        outsider_fable, 429,
        "permanent reservation must keep refusing outsider Fable"
    );
    assert!(take_messages(&bed).is_empty());

    // The named holder session can still use Fable on `a`.
    let holder_fable = ask(at.proxy, "", PERMANENT_SESSION, FABLE).await;
    assert_eq!(holder_fable, 200, "holder Fable must succeed");
    assert_eq!(take_messages(&bed).len(), 1);

    drop(served);
}

/// Shutdown order proof: `Running:stop` drains the API router (dropping
/// `StoreReader`) before closing `Store`, so SQLite truncates `state.db-wal`
/// cleanly on exit.
#[tokio::test]
async fn clean_stop_drops_store_reader_before_closing_store_and_truncates_wal() {
    let bed = Bed::new(&["a", "b"], &[(1, "a", json!({})), (2, "b", json!({}))], "").await;
    let paths = Paths {
        config: bed.folder.config(),
        state_dir: bed.folder.state(),
        claude_config_dir: bed.folder.path("claude"),
    };
    let running = serve::start(paths, serve::system_time()).await.unwrap();
    running
        .core()
        .add_rule(pin_session_b(PINNED_SESSION))
        .await
        .unwrap();
    let status = ask(running.proxy(), "", PINNED_SESSION, OPUS).await;
    assert_eq!(status, 200);

    running.stop().await.unwrap();

    let wal = bed.folder.state().join("state.db-wal");
    let wal_len = std::fs::metadata(&wal).map_or(0, |meta| meta.len());
    assert_eq!(
        wal_len, 0,
        "WAL file must be absent or truncated to 0 bytes after clean stop"
    );
}
