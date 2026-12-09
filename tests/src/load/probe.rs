//! Diagnostic memory probe for `tug serve` under benchmark load.
//!
//! Measures resident set size and macOS physical footprint while each wave is
//! held, after each wave finishes, at scheduled intervals after clients
//! disconnect, and after the fake upstream closes all upstream connections.
//!
//! When [`Probe::snapshots`] is set, writes `vmmap --summary` and `heap`
//! outputs for the child process at five points:
//!
//! - `0-held-wave-1`: while the first wave is held in flight
//! - `1-fresh`: fresh server before load
//! - `2-after-load`: immediately after the last wave
//! - `3-idle`: after all post-load waits and nudges
//! - `4-upstream-closed`: after the fake upstream closes all connections
//!
//! When [`Probe::stacks`] is enabled, launches the server with
//! `MallocStackLogging=lite` and captures `malloc_history` during the first
//! held wave. All external tools target only the spawned child PID.
//!
//! See `tests/tests/memory_probe.rs` for the environment-driven entry point.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tug_testkit::Account;

use super::{ACCOUNTS, IsolatedFake, Shape, program, traffic};
use crate::client::{Body, ClientRequest, Route, send_message};
use crate::error::{Error, io};

/// Configuration for a diagnostic memory probe run.
#[derive(Debug, Clone)]
pub struct Probe {
    /// Concurrent in-flight requests per wave (one conversation each).
    pub in_flight: usize,
    /// Request body size in bytes.
    pub body_bytes: usize,
    /// Total number of waves to send, including the first wave.
    pub waves: usize,
    /// Whether the fake upstream tells the proxy to close each upstream
    /// connection after replying.
    pub close_upstream: bool,
    /// Delays after client disconnect at which to sample memory usage.
    pub after: Vec<Duration>,
    /// Optional directory for `vmmap`, `heap`, and `malloc_history` snapshots.
    pub snapshots: Option<PathBuf>,
    /// Extra environment variables passed to the spawned server (for example,
    /// allocator tuning variables).
    pub child_env: Vec<(String, String)>,
    /// Whether to enable `MallocStackLogging=lite` and capture
    /// `malloc_history` during the first held wave.
    pub stacks: bool,
    /// Scheduled idle nudges timed relative to client disconnect, used to
    /// test what triggers allocator page reclamation.
    pub nudges: Vec<(Duration, Nudge)>,
}

/// Light activity sent to an idle server to observe allocator reclamation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nudge {
    /// Sends `GET /v1/server` over the control API socket.
    Api,
    /// Sends one small MITM proxy request on a fresh connection.
    Request,
}

/// Post-load scheduled action: either a memory reading or an idle nudge.
#[derive(Debug, Clone, Copy)]
enum Step {
    Read,
    Nudge(Nudge),
}

/// Runs the memory probe against `program` and returns the formatted report.
///
/// # Errors
///
/// Returns an error if the server fails to start or stop, any wave fails, or a
/// memory tool invocation fails.
pub async fn run(program: &Path, probe: &Probe) -> Result<String, Error> {
    super::traffic::raise_open_files();
    let accounts: Vec<Account> = (1..=ACCOUNTS)
        .map(|number| Account::new(&format!("bench-{number}")))
        .collect();
    let fake = IsolatedFake::start(accounts.clone()).await?;
    let mut folder = program::Folder::new(&fake.fake()?.base_url(), &accounts)?;
    for (name, value) in &probe.child_env {
        folder.set_env(name, value);
    }
    if probe.stacks {
        folder.set_env("MallocStackLogging", "lite");
    }
    let server = program::Server::start(program, &folder).await?;
    let mut out = String::new();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let _ = writeln!(out, "fresh: {}", sizes(&server)?);
    snapshot(&server, probe, "1-fresh")?;
    waves(&fake, &server, probe, &mut out).await?;
    drop(fake);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = writeln!(
        out,
        "3s after the upstream connections closed: {}",
        sizes(&server)?
    );
    snapshot(&server, probe, "4-upstream-closed")?;
    server.stop().await?;
    Ok(out)
}

/// The waves, and the readings once the clients have left, with the
/// upstream connections the proxy keeps counted at the fake.
async fn waves(
    fake: &IsolatedFake,
    server: &program::Server,
    probe: &Probe,
    out: &mut String,
) -> Result<(), Error> {
    let shape = Shape {
        sessions: probe.in_flight,
        conversations: 1,
        body_bytes: probe.body_bytes,
        ..Shape::small()
    };
    // Stores the measurement taken while each wave is held. It must outlive
    // `traffic`, which borrows this binding in its callback closure.
    let held = RefCell::new(String::new());
    let mut traffic = traffic::Traffic::open(fake.fake()?, server, &shape).await?;
    if probe.close_upstream {
        traffic.close_upstream();
    }
    for wave in 1..=probe.waves {
        let reading = &held;
        traffic
            .one_wave(move || {
                *reading.borrow_mut() = sizes(server)?;
                match wave {
                    1 => {
                        snapshot(server, probe, "0-held-wave-1")?;
                        history(server, probe, "0-held-wave-1")
                    }
                    _ => Ok(()),
                }
            })
            .await?;
        let open = fake.fake()?.connections().open;
        let _ = writeln!(
            out,
            "wave {wave}: held {}; after {}; upstream open {open}",
            held.borrow(),
            sizes(server)?
        );
    }
    snapshot(server, probe, "2-after-load")?;
    drop(traffic);
    let left = Instant::now();
    let mut steps: Vec<(Duration, Step)> = probe.after.iter().map(|at| (*at, Step::Read)).collect();
    steps.extend(
        probe
            .nudges
            .iter()
            .map(|(at, nudge)| (*at, Step::Nudge(*nudge))),
    );
    steps.sort_by_key(|(at, _)| *at);
    for (at, step) in steps {
        tokio::time::sleep((left + at).saturating_duration_since(Instant::now())).await;
        let seconds = at.as_secs_f64();
        match step {
            Step::Read => {
                let open = fake.fake()?.connections().open;
                let _ = writeln!(
                    out,
                    "{seconds}s after the clients left: {}; upstream open {open}",
                    sizes(server)?
                );
            }
            Step::Nudge(nudge) => {
                let answered = send_nudge(server, nudge).await;
                let _ = writeln!(
                    out,
                    "{seconds}s: nudged with {nudge:?}, answered {answered}"
                );
            }
        }
    }
    snapshot(server, probe, "3-idle")
}

/// Sends one light nudge to the idle server and returns a short status summary.
async fn send_nudge(server: &program::Server, nudge: Nudge) -> String {
    match nudge {
        Nudge::Api => server.ask_api().await.to_string(),
        Nudge::Request => {
            let route = match server.mitm() {
                Ok(mitm) => Route::Mitm(mitm),
                Err(error) => return error.to_string(),
            };
            let body = Body::Plain {
                text: "a nudge".to_owned(),
            };
            let request = ClientRequest::new("probe-nudge", "claude-opus-5", body);
            match send_message(&route, &request).await {
                Ok(reply) => reply.status().to_string(),
                Err(error) => error.to_string(),
            }
        }
    }
}

/// The server's resident size from `ps`, and its physical footprint from
/// `vmmap --summary` where that tool is, as the bench reads them.
fn sizes(server: &program::Server) -> Result<String, Error> {
    let resident = mb(server.resident()?);
    let footprint = server
        .footprint()
        .map_or_else(|| "unknown".to_owned(), |bytes| format!("{} MB", mb(bytes)));
    Ok(format!("resident {resident} MB, footprint {footprint}"))
}

/// Writes `vmmap --summary` and `heap` of the server under `name`.
fn snapshot(server: &program::Server, probe: &Probe, name: &str) -> Result<(), Error> {
    let Some(folder) = &probe.snapshots else {
        return Ok(());
    };
    let pid = server.pid().to_string();
    write_tool(folder, name, "vmmap", &["--summary", pid.as_str()])?;
    write_tool(folder, name, "heap", &[pid.as_str()])
}

/// Writes every live allocation of the server with its stack, grouped by
/// size, under `name`, when the probe asked for stacks.
fn history(server: &program::Server, probe: &Probe, name: &str) -> Result<(), Error> {
    let (Some(folder), true) = (&probe.snapshots, probe.stacks) else {
        return Ok(());
    };
    let pid = server.pid().to_string();
    write_tool(
        folder,
        name,
        "malloc_history",
        &[pid.as_str(), "-allBySize"],
    )
}

fn write_tool(folder: &Path, name: &str, tool: &str, args: &[&str]) -> Result<(), Error> {
    std::fs::create_dir_all(folder).map_err(io("make the probe's folder"))?;
    let output = Command::new(tool)
        .args(args)
        .output()
        .map_err(io("run a memory tool"))?;
    let mut text = output.stdout;
    text.extend_from_slice(&output.stderr);
    std::fs::write(folder.join(format!("{name}-{tool}.txt")), text)
        .map_err(io("write a memory snapshot"))
}

// Sizes far below 2^52 bytes.
#[allow(clippy::cast_precision_loss)]
fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1e6)
}
