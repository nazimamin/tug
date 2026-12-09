//! Compiled-binary smoke tests: plays key routing scenarios (rotation in
//! base-URL and MITM HTTP/2 modes, quota refusal failover, and token refresh)
//! through the compiled `tug` executable (`target/{debug,release}/tug`) as a
//! child process, exercising `main.rs`, jemalloc, signal shutdown, CLI wiring,
//! and the real store end-to-end against saved golden tables.

#![cfg(test)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::Full;
use hyper::Request;
use hyper::body::Bytes;
use hyper::header::HOST;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tug_testkit::{AccountId, Clock};
use tug_tests::plan::{Part, Plan};
use tug_tests::proxy::{self, Proxy};
use tug_tests::tug::Mode;
use tug_tests::{
    Authority, Bench, Config, Error, Fixture, Mitm, PartRecord, Protocol, Route, part_differences,
    runs,
};

const PATIENCE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(15);
const SOCKET_NAME: &str = "tug.sock";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Locates the compiled `tug` binary matching this test's build profile.
fn program() -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let target = tmp.parent().unwrap();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let bin = target.join(profile).join("tug");
    assert!(
        bin.is_file(),
        "{} is not built; run `cargo build -p tug` or `cargo test --workspace`",
        bin.display()
    );
    bin
}

/// A real `tug serve` child process implementing [`Proxy`].
struct BinaryTug {
    program: PathBuf,
    child: Option<Child>,
    route: Route,
    mode: Mode,
    folder: TempDir,
}

impl BinaryTug {
    async fn start(config: &Config, mode: Mode) -> Result<BinaryTug, Error> {
        let program = program();
        let folder = tempfile::Builder::new()
            .prefix("tug-bin-diff-")
            .tempdir()
            .map_err(|source| Error::Io {
                action: "create temporary folder for compiled tug",
                source,
            })?;
        std::fs::create_dir(folder.path().join("home")).map_err(|source| Error::Io {
            action: "create temporary home",
            source,
        })?;
        let seed_path = folder.path().join("seed.json");
        let seed = config.tug_seed(now_ms())?;
        let seed_json = serde_json::to_vec(&seed).map_err(|error| Error::Unexpected {
            what: "serialize seed",
            detail: error.to_string(),
        })?;
        std::fs::write(&seed_path, seed_json).map_err(|source| Error::Io {
            action: "write seed.json",
            source,
        })?;
        let toml = config.tug_toml(Some(&seed_path))?;
        std::fs::write(folder.path().join("config.toml"), toml).map_err(|source| Error::Io {
            action: "write config.toml",
            source,
        })?;

        let (child, route) = spawn_and_ready(&program, folder.path(), mode).await?;
        Ok(BinaryTug {
            program,
            child: Some(child),
            route,
            mode,
            folder,
        })
    }

    async fn stop(mut self) -> Result<(), Error> {
        if let Some(child) = self.child.take() {
            stop_child(child).await?;
        }
        Ok(())
    }

    fn socket(&self) -> PathBuf {
        self.folder.path().join("state").join(SOCKET_NAME)
    }
}

async fn spawn_and_ready(
    program: &Path,
    folder: &Path,
    mode: Mode,
) -> Result<(Child, Route), Error> {
    let stderr_path = folder.join("serve.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).map_err(|source| Error::Io {
        action: "create compiled tug serve stderr file",
        source,
    })?;
    let mut child = Command::new(program)
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", folder.join("home"))
        .env("TUG_CONFIG", folder.join("config.toml"))
        .env("TUG_STATE_DIR", folder.join("state"))
        .env("CLAUDE_CONFIG_DIR", folder.join("claude"))
        .env("TUG_LOG", "warn")
        // Disable Tug's startup quota probe so recorded upstream calls match
        // the saved golden fixtures.
        .env("TUG_NO_STARTUP_PROBE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| Error::Io {
            action: "spawn compiled tug serve",
            source,
        })?;

    let socket = folder.join("state").join(SOCKET_NAME);
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(state) = read_server_state(&socket).await {
            let proxy: SocketAddr = state["proxy"]["address"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| Error::Unexpected {
                    what: "proxy address from /v1/server",
                    detail: state.to_string(),
                })?;
            let route = match mode {
                Mode::BaseUrl => Route::BaseUrl(proxy),
                Mode::Mitm(protocol) => {
                    let cert = state["proxy"]["authority_certificate"]
                        .as_str()
                        .ok_or_else(|| Error::Unexpected {
                            what: "authority_certificate from /v1/server",
                            detail: state.to_string(),
                        })?;
                    let authority = Authority::from_pem_file(Path::new(cert))?;
                    Route::Mitm(Mitm::new(proxy, &authority, protocol)?)
                }
            };
            return Ok((child, route));
        }
        if let Ok(Some(status)) = child.try_wait() {
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            return Err(Error::Unexpected {
                what: "compiled tug serve",
                detail: format!("exited early with {status}: {}", stderr.trim()),
            });
        }
        if Instant::now() >= deadline {
            return Err(Error::Unexpected {
                what: "compiled tug serve",
                detail: "control API did not answer in time".to_owned(),
            });
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn stop_child(mut child: Child) -> Result<(), Error> {
    if let Some(raw_pid) = child.id()
        && let Ok(pid) = i32::try_from(raw_pid)
    {
        let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
    }
    match tokio::time::timeout(PATIENCE, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(Error::Unexpected {
            what: "stop compiled tug serve",
            detail: format!("exited with {status}"),
        }),
        Ok(Err(source)) => Err(Error::Io {
            action: "wait for compiled tug serve",
            source,
        }),
        Err(_) => Err(Error::Unexpected {
            what: "stop compiled tug serve",
            detail: "did not exit in time".to_owned(),
        }),
    }
}

async fn read_server_state(socket: &Path) -> Option<Value> {
    let stream = UnixStream::connect(socket).await.ok()?;
    let request = Request::get("/v1/server")
        .header(HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .ok()?;
    let (head, body) =
        tug_tests::client::exchange_on(stream, Protocol::Http1, request, "read /v1/server")
            .await
            .ok()?;
    head.status
        .is_success()
        .then(|| serde_json::from_slice(&body).ok())?
}

impl Proxy for BinaryTug {
    fn route(&self) -> Route {
        self.route.clone()
    }

    async fn restart(&mut self) -> Result<(), Error> {
        if let Some(child) = self.child.take() {
            stop_child(child).await?;
        }
        let (child, route) = spawn_and_ready(&self.program, self.folder.path(), self.mode).await?;
        self.child = Some(child);
        self.route = route;
        Ok(())
    }

    async fn current_account(&self) -> Result<Option<AccountId>, Error> {
        let state = read_server_state(&self.socket())
            .await
            .ok_or_else(|| Error::Unexpected {
                what: "GET /v1/server on compiled tug",
                detail: "no answer".to_owned(),
            })?;
        let name = state["current"]
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|entry| entry["provider"].as_str() == Some("anthropic"))
            })
            .and_then(|entry| entry["account"]["name"].as_str())
            .map(AccountId::new);
        Ok(name)
    }
}

async fn play_part(part: &Part, mode: Mode) -> Result<PartRecord, Error> {
    let base = now_ms() / 1000;
    let bench = Bench::start_with_clock(part.bench_accounts(base), Clock::System).await?;
    let config = part.config(&bench, base)?;
    let mut tug = BinaryTug::start(&config, mode).await?;
    let played = proxy::play(&mut tug, &bench, &part.script(base)).await;
    let stopped = tug.stop().await;
    let table = played?;
    stopped?;
    Ok(PartRecord::new(part.label(), base, table, &bench))
}

async fn play_plan(plan: &Plan, mode: Mode) -> Vec<PartRecord> {
    let mut parts = Vec::with_capacity(plan.parts().len());
    for part in plan.parts() {
        parts.push(play_part(part, mode).await.unwrap());
    }
    parts
}

fn assert_matches_golden(plan: &Plan, parts: &[PartRecord]) {
    let saved = Fixture::load(&Fixture::runs_dir(), plan.run()).unwrap();
    let played = Fixture::new(plan, parts).unwrap();
    let mut found = Vec::new();
    for (kept, tug) in saved.parts().iter().zip(played.parts()) {
        found.extend(part_differences(kept, tug));
    }
    assert!(
        found.is_empty(),
        "{} through compiled `tug` differs from golden table:\n{}",
        plan.run().as_str(),
        found.join("\n")
    );
}

#[tokio::test]
async fn compiled_binary_run_01_rotation() {
    let plan = runs::run_01_rotation().unwrap();
    let parts = play_plan(&plan, Mode::BaseUrl).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn compiled_binary_run_01_rotation_mitm_http2() {
    let plan = runs::run_01_rotation().unwrap();
    let parts = play_plan(&plan, Mode::Mitm(Protocol::Http2)).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn compiled_binary_run_02_quota_refusal() {
    let plan = runs::run_02_quota_refusal().unwrap();
    let parts = play_plan(&plan, Mode::BaseUrl).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn compiled_binary_run_08_token_refresh() {
    let plan = runs::run_08_token_refresh().unwrap();
    let parts = play_plan(&plan, Mode::BaseUrl).await;
    assert_matches_golden(&plan, &parts);
}
