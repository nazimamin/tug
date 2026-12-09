//! Child-process harness for benchmarking `tug serve`.
//!
//! Creates an isolated temporary directory for config, seed, state, and home
//! files, times cold and warm server starts, and launches the load-test server
//! discovered through its control API socket.
//!
//! The child environment is built from scratch with system `PATH` and
//! directory-scoped `HOME`, `TUG_CONFIG`, `TUG_STATE_DIR`, and
//! `CLAUDE_CONFIG_DIR`. Config sets `testing = true` pointing solely at the
//! fake upstream and token endpoint. Dropping a child handle kills the process
//! so no child outlives the run.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::Full;
use hyper::Request;
use hyper::body::Bytes;
use hyper::header::HOST;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child as Process, ChildStderr, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tug::serve::{Seed, SeedAccount, SeedReading};
use tug_testkit::Account;

use super::{Spread, Start};
use crate::client::{Authority, Mitm, Protocol, exchange_on};
use crate::error::{Error, io};
use crate::guard;

/// Maximum time to wait for a server start or graceful shutdown.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Polling interval while waiting for the control API socket to respond.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Number of trailing stderr lines retained for failure diagnostics.
const LOG_TAIL_LINES: usize = 40;
/// Log token emitted once the proxy and control API are listening
/// (`crates/tug/src/serve/log.rs`, `started`).
const LISTENING: &str = "listening";
/// Control API Unix socket filename inside the state directory.
const SOCKET: &str = "tug.sock";
const HOUR_MS: i64 = 60 * 60 * 1000;

/// The temporary folder of one server: its config, its seed, its state
/// folder, Claude Code's config folder and a home. Removed when dropped.
#[derive(Debug)]
pub(super) struct Folder {
    dir: TempDir,
    /// Variables the memory probe gives the server beside its own, such as
    /// the allocator's settings.
    extra: Vec<(String, String)>,
}

impl Folder {
    /// A folder whose config points the server at the fake at `origin`,
    /// with a seed of `accounts` as the fake knows them.
    pub(super) fn new(origin: &str, accounts: &[Account]) -> Result<Folder, Error> {
        let dir = tempfile::Builder::new()
            .prefix("tug-bench-")
            .tempdir()
            .map_err(io("make the bench's folder"))?;
        let folder = Folder {
            dir,
            extra: Vec::new(),
        };
        std::fs::create_dir(folder.path("home")).map_err(io("make the bench's home"))?;
        let seed = seed(accounts);
        let json = serde_json::to_string(&seed).map_err(|error| Error::Unexpected {
            what: "the bench's seed",
            detail: error.to_string(),
        })?;
        std::fs::write(folder.path("seed.json"), json).map_err(io("write the bench's seed"))?;
        let config = config(origin, &folder.path("seed.json"));
        std::fs::write(folder.path("config.toml"), config)
            .map_err(io("write the bench's config"))?;
        Ok(folder)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Gives every later start of the server `name` set to `value`, for the
    /// memory probe.
    pub(super) fn set_env(&mut self, name: &str, value: &str) {
        self.extra.push((name.to_owned(), value.to_owned()));
    }

    fn socket(&self) -> PathBuf {
        self.path("state").join(SOCKET)
    }

    /// `tug serve` on this folder, logging at `level`.
    fn command(&self, program: &Path, level: &str) -> Command {
        let mut command = Command::new(program);
        command
            .arg("serve")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path("home"))
            .env("TUG_CONFIG", self.path("config.toml"))
            .env("TUG_STATE_DIR", self.path("state"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("TUG_LOG", level)
            .envs(self.extra.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

/// Builds the benchmark server configuration targeting the fake upstream.
///
/// Disables hold delays and storm ramping because the fake upstream holds
/// every reply in a wave until the entire wave arrives, which would otherwise
/// stall under storm ramp pacing.
fn config(origin: &str, seed: &Path) -> String {
    let quoted = |text: &str| toml_edit::Value::from(text).to_string();
    format!(
        "testing = true\n\n[pool]\nhold_seconds = 0\n\n[pool.storm_ramp]\nenabled = false\n\n\
         [proxy]\nport = 0\n\n[test]\nupstream = {}\nallow_loopback = true\n\
         token_endpoint = {}\nseed = {}\n",
        quoted(origin),
        quoted(&format!("{origin}/v1/oauth/token")),
        quoted(&seed.display().to_string()),
    )
}

/// Each account with the fake's tokens for it, a day before they expire,
/// and 5-hour and weekly readings that differ from one to the next.
fn seed(accounts: &[Account]) -> Seed {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    let reading = |used: f64, hours: i64| SeedReading {
        used,
        resets_at: Some(now + hours * HOUR_MS),
        seen_at: now,
    };
    let accounts = (1_u32..)
        .zip(accounts)
        .map(|(number, account)| SeedAccount {
            id: u64::from(number),
            name: account.id.as_str().to_owned(),
            provider: None,
            codex_account_id: None,
            codex_plan_type: None,
            access_token: account.access_token.clone(),
            refresh_token: Some(account.refresh_token.clone()),
            expires_at: now + 24 * HOUR_MS,
            five_hour: Some(reading(f64::from(number % 10) / 20.0, 3)),
            weekly: Some(reading(f64::from(number % 7) / 10.0, 72)),
            fable: None,
        })
        .collect();
    Seed {
        version: Seed::VERSION,
        accounts,
    }
}

/// A running child, the task that reads its log, and the moment it wrote
/// its `listening` line.
#[derive(Debug)]
struct Child {
    process: Process,
    pid: u32,
    log: JoinHandle<()>,
    listening: Option<oneshot::Receiver<Instant>>,
    tail: Arc<Mutex<VecDeque<String>>>,
}

impl Child {
    fn spawn(program: &Path, folder: &Folder, level: &str) -> Result<Child, Error> {
        let mut process = folder
            .command(program, level)
            .spawn()
            .map_err(io("start tug serve"))?;
        let pid = process.id().ok_or_else(|| Error::Unexpected {
            what: "tug serve",
            detail: "it ended as it started".to_owned(),
        })?;
        let stderr = process.stderr.take().ok_or_else(|| Error::Unexpected {
            what: "tug serve",
            detail: "its log is not piped".to_owned(),
        })?;
        let (heard, listening) = oneshot::channel();
        let tail = Arc::default();
        let log = tokio::spawn(read_log(stderr, heard, Arc::clone(&tail)));
        Ok(Child {
            process,
            pid,
            log,
            listening: Some(listening),
            tail,
        })
    }

    /// Waits for the child to emit its `listening` log line.
    async fn listening(&mut self) -> Result<Instant, Error> {
        let heard = self
            .listening
            .take()
            .ok_or_else(|| self.failed("it was heard once already"))?;
        match tokio::time::timeout(STARTUP_TIMEOUT, heard).await {
            Ok(Ok(at)) => Ok(at),
            Ok(Err(_)) => Err(self.failed("its log ended before it listened")),
            Err(_) => Err(self.failed("it did not listen in time")),
        }
    }

    /// Sends `SIGTERM` to the child and waits for it to exit cleanly.
    async fn stop(mut self) -> Result<(), Error> {
        let pid =
            i32::try_from(self.pid).map_err(|_| self.failed("its process ID is too large"))?;
        kill(Pid::from_raw(pid), Signal::SIGTERM).map_err(|error| Error::Io {
            action: "signal tug serve",
            source: error.into(),
        })?;
        match tokio::time::timeout(STARTUP_TIMEOUT, self.process.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(self.failed(&format!("it stopped with {status}"))),
            Ok(Err(error)) => Err(self.failed(&error.to_string())),
            Err(_) => Err(self.failed("it did not stop in time")),
        }
    }

    /// The resident size, from `ps`, in bytes.
    fn resident(&self) -> Result<u64, Error> {
        let output = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &self.pid.to_string()])
            .output()
            .map_err(io("run ps"))?;
        let printed = String::from_utf8_lossy(&output.stdout);
        let kib: u64 = printed.trim().parse().map_err(|_| Error::Unexpected {
            what: "the resident size ps printed",
            detail: format!("`{}`", printed.trim()),
        })?;
        Ok(kib * 1024)
    }

    /// macOS's physical footprint, from `vmmap --summary`, in bytes: what
    /// Activity Monitor shows and what macOS charges the process. `ps` counts
    /// more on macOS, the pages an allocator has handed back until the system
    /// takes them. None where the tool is missing or does not give it.
    fn footprint(&self) -> Option<u64> {
        let output = std::process::Command::new("vmmap")
            .args(["--summary", &self.pid.to_string()])
            .output()
            .ok()?;
        footprint_in(&String::from_utf8_lossy(&output.stdout))
    }

    /// An error that says what went wrong with the child, with the end of
    /// its log.
    fn failed(&self, what: &str) -> Error {
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
        Error::Unexpected {
            what: "tug serve",
            detail: format!("{what}. The end of its log:\n{}", lines.join("\n")),
        }
    }
}

/// Extracts the `Physical footprint:` line from `vmmap --summary` output in
/// bytes, ignoring the peak line.
fn footprint_in(summary: &str) -> Option<u64> {
    let value = summary
        .lines()
        .find_map(|line| line.strip_prefix("Physical footprint:"))?;
    parse_vmmap_size(value.trim())
}

/// Parses a `vmmap` size token such as `1984K` or `63.2M` into whole bytes
/// using binary (1024-based) units.
fn parse_vmmap_size(text: &str) -> Option<u64> {
    let (number, unit) = match text.char_indices().last()? {
        (at, 'B') => (text.get(..at)?, 1),
        (at, 'K') => (text.get(..at)?, 1 << 10),
        (at, 'M') => (text.get(..at)?, 1 << 20),
        (at, 'G') => (text.get(..at)?, 1 << 30),
        (at, 'T') => (text.get(..at)?, 1 << 40),
        _ => (text, 1),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let mut bytes = whole.parse::<u64>().ok()?.checked_mul(unit)?;
    if !fraction.is_empty() {
        let digits = fraction.parse::<u64>().ok()?;
        let scale = 10_u64.checked_pow(u32::try_from(fraction.len()).ok()?)?;
        bytes = bytes.checked_add(digits.checked_mul(unit)? / scale)?;
    }
    Some(bytes)
}

impl Drop for Child {
    fn drop(&mut self) {
        // Dropping the process handle kills the child, which closes its stderr
        // pipe. Abort the reader task too in case a descendant inherits the
        // pipe.
        self.log.abort();
    }
}

/// Reads the child's log to its end, keeps its last lines, and notes the
/// moment the `listening` line is read.
async fn read_log(
    stderr: ChildStderr,
    heard: oneshot::Sender<Instant>,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut heard = Some(heard);
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let at = Instant::now();
        if line.contains(LISTENING)
            && let Some(heard) = heard.take()
        {
            // Ignore send errors when the caller is no longer waiting.
            let _ = heard.send(at);
        }
        let mut kept = tail.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len() == LOG_TAIL_LINES {
            kept.pop_front();
        }
        kept.push_back(line);
    }
}

/// The start row: one start on the empty folder, which fills it from the
/// seed and makes its certificate chain, then `count` more on the folder as
/// that start left it, each timed from the moment the process is started to
/// the moment its `listening` line is read, and each stopped before the
/// next.
pub(super) async fn starts(program: &Path, folder: &Folder, count: usize) -> Result<Start, Error> {
    let first = start_once(program, folder).await?;
    let mut times = Vec::with_capacity(count);
    for _ in 0..count {
        times.push(start_once(program, folder).await?);
    }
    let spread = Spread::of(times, "the starts")?;
    Ok(Start {
        first_ns: u64::try_from(first.as_nanos()).unwrap_or(u64::MAX),
        median_ns: spread.median_ns,
        starts: count,
    })
}

/// One start at `info`, where the `listening` line is written, and its stop.
async fn start_once(program: &Path, folder: &Folder) -> Result<Duration, Error> {
    let started = Instant::now();
    let mut child = Child::spawn(program, folder, "info")?;
    let listening = child.listening().await?;
    child.stop().await?;
    Ok(listening.saturating_duration_since(started))
}

/// Running server targeted by the benchmark load.
///
/// Logs at `warn` to avoid log overhead under load, so its proxy address and
/// CA certificate path are discovered via `GET /v1/server` on the control API
/// socket.
#[derive(Debug)]
pub(super) struct Server {
    child: Child,
    proxy: SocketAddr,
    authority: PathBuf,
    /// Control API Unix socket path.
    socket: PathBuf,
}

impl Server {
    pub(super) async fn start(program: &Path, folder: &Folder) -> Result<Server, Error> {
        let mut child = Child::spawn(program, folder, "warn")?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some((proxy, authority)) = server_state(&folder.socket()).await {
                guard::refuse_address(proxy, "the proxy under load")?;
                return Ok(Server {
                    child,
                    proxy,
                    authority,
                    socket: folder.socket(),
                });
            }
            if let Ok(Some(status)) = child.process.try_wait() {
                return Err(child.failed(&format!("it exited with {status} as it started")));
            }
            if Instant::now() >= deadline {
                return Err(child.failed("its control API did not answer in time"));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// How a client reaches the proxy in MITM mode, with HTTP/1.1 inside the
    /// tunnel, as Claude Code speaks there.
    pub(super) fn mitm(&self) -> Result<Mitm, Error> {
        let authority = Authority::from_pem_file(&self.authority)?;
        Mitm::new(self.proxy, &authority, Protocol::Http1)
    }

    pub(super) fn resident(&self) -> Result<u64, Error> {
        self.child.resident()
    }

    /// Asks the control API for `GET /v1/server`, as the memory probe's
    /// nudge, and says whether it answered.
    pub(super) async fn ask_api(&self) -> bool {
        server_state(&self.socket).await.is_some()
    }

    pub(super) fn footprint(&self) -> Option<u64> {
        self.child.footprint()
    }

    /// `error`, with whether the server was still running and the end of
    /// its log, so that a failed measure tells a server that died from one
    /// that refused or dropped a connection.
    pub(super) fn explain(&mut self, error: Error) -> Error {
        let state = match self.child.process.try_wait() {
            Ok(Some(status)) => format!("the server had exited with {status}"),
            Ok(None) => "the server was still running".to_owned(),
            Err(error) => format!("the server's state could not be read: {error}"),
        };
        self.child.failed(&format!("{error}; {state}"))
    }

    /// The server's process ID, for the memory probe's system tools.
    pub(super) fn pid(&self) -> u32 {
        self.child.pid
    }

    pub(super) async fn stop(self) -> Result<(), Error> {
        self.child.stop().await
    }
}

/// Where the proxy at `socket` listens and the certificate it signs with,
/// from `GET /v1/server`, or `None` while it does not answer that.
async fn server_state(socket: &Path) -> Option<(SocketAddr, PathBuf)> {
    let stream = UnixStream::connect(socket).await.ok()?;
    let request = Request::get("/v1/server")
        .header(HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .ok()?;
    let (head, body) = exchange_on(stream, Protocol::Http1, request, "read the server's state")
        .await
        .ok()?;
    if !head.status.is_success() {
        return None;
    }
    let state: Value = serde_json::from_slice(&body).ok()?;
    let proxy = state["proxy"]["address"].as_str()?.parse().ok()?;
    let authority = PathBuf::from(state["proxy"]["authority_certificate"].as_str()?);
    Some((proxy, authority))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `vmmap --summary` gives the footprint in units of 1,024 with one
    /// decimal, and its peak on the next line, which is not the reading.
    #[test]
    fn the_footprint_is_read_from_the_summary_in_bytes() {
        let summary = "Physical footprint:         1984K\nPhysical footprint (peak):  2.5M\n";
        assert_eq!(footprint_in(summary), Some(1984 * 1024));
        let summary = "Physical footprint:         63.2M\n";
        assert_eq!(
            footprint_in(summary),
            Some(63 * 1_048_576 + 2 * 1_048_576 / 10)
        );
        assert_eq!(
            footprint_in("Physical footprint:  1.5G"),
            Some(1_610_612_736)
        );
        assert_eq!(footprint_in("Physical footprint:  512B"), Some(512));
        assert_eq!(footprint_in("Physical footprint (peak):  2.5M\n"), None);
        assert_eq!(footprint_in("Physical footprint:  a lot\n"), None);
        assert_eq!(footprint_in(""), None);
    }

    /// The config passes the program's own check, and names the fake alone.
    #[test]
    fn the_config_is_one_the_program_takes() {
        let text = config("http://127.0.0.1:4242", Path::new("/tmp/x/seed.json"));
        let parsed: tug_config::Config = text.parse().unwrap();
        let test = parsed.testing().unwrap();
        assert!(test.allow_loopback());
        assert_eq!(parsed.proxy().listen().port(), 0);
        assert!(!parsed.pool().ramp().enabled());
        assert_eq!(parsed.pool().hold(), Duration::ZERO);
    }
}
