//! Benchmark load driver for `tug serve`.
//!
//! Launches the built `tug serve` binary as a child process with its own
//! temporary directory, `testing = true`, a 20-account seed, and an in-process
//! fake upstream. [`run`] executes the six benchmark measurements sequentially
//! so none interfere with each other and returns a [`Report`] for
//! `cargo xtask bench`.
//!
//! ```no_run
//! # async fn example(program: &std::path::Path) -> Result<(), tug_tests::Error> {
//! use tug_tests::load::{self, Shape};
//!
//! let report = load::run(&Shape::small(), program).await?;
//! report.write(std::path::Path::new("target/bench/example.json"))?;
//! # Ok(())
//! # }
//! ```
//!
//! [`probe`] runs the same load to inspect where server memory goes.
//!
//! The fake upstream runs on a dedicated Tokio runtime so benchmark clients
//! never delay its request arrival timestamps. Every socket binds loopback on
//! an OS-chosen port, the child environment is built from scratch, and the
//! child terminates when the run ends (including on error or panic). The
//! report records numbers and system state without any hostname, username, or
//! filesystem path.

mod choose;
mod machine;
pub mod probe;
mod program;
mod traffic;

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tug_testkit::{Account, FakeAnthropic};

use crate::error::{Error, io};

pub use machine::Machine;

/// How many accounts the pool has, and the chooser's pool too.
const ACCOUNTS: u64 = 20;
/// The worker threads of the fake's own runtime.
const FAKE_THREADS: usize = 4;

/// Benchmark workload parameters.
///
/// [`Shape::full`] defines the release benchmark load. [`Shape::small`] scales
/// every parameter down for routine test runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shape {
    /// Concurrent sessions, each owning its own conversations.
    pub sessions: usize,
    /// Conversations per session, each using one connection with one in-flight
    /// request.
    pub conversations: usize,
    /// Size in bytes of each request body containing tool blocks.
    pub body_bytes: usize,
    /// Number of sequential requests timed while every other conversation is
    /// held at the fake upstream.
    pub timed_requests: usize,
    /// Number of measured simultaneous request waves after the discarded
    /// warm-up wave.
    pub waves: usize,
    /// Concurrent ping streams measured through Tug and directly against the
    /// fake upstream.
    pub streams: usize,
    /// Number of pings emitted per stream.
    pub pings: usize,
    /// Interval between consecutive pings.
    #[serde(rename = "ping_every_ms", with = "millis")]
    pub ping_every: Duration,
    /// Untimed routing decisions run before timing begins.
    pub choose_warm: usize,
    /// Timed routing decisions measured per pool state.
    pub choose_calls: usize,
    /// Warm server starts timed on a directory that already has its
    /// certificate chain, after the initial cold start.
    pub starts: usize,
    /// Wait duration after server start before reading idle memory.
    #[serde(rename = "rest_after_start_ms", with = "millis")]
    pub rest_after_start: Duration,
    /// Wait duration after the final wave before reading post-load idle
    /// memory.
    #[serde(rename = "rest_after_load_ms", with = "millis")]
    pub rest_after_load: Duration,
}

impl Shape {
    /// Returns the full release benchmark workload.
    ///
    /// Runs 50 sessions of 4 conversations (200 in-flight 1 MiB requests),
    /// 200 sequential timed requests with 199 others held, 5 measured bursts,
    /// 50 streams of 200 pings spaced 10 ms apart, 200,000 timed routing
    /// decisions after 10,000 warm-up calls in each of three pool states, and
    /// 10 warm starts.
    pub fn full() -> Shape {
        Shape {
            sessions: 50,
            conversations: 4,
            body_bytes: 1024 * 1024,
            timed_requests: 200,
            waves: 5,
            streams: 50,
            pings: 200,
            ping_every: Duration::from_millis(10),
            choose_warm: 10_000,
            choose_calls: 200_000,
            starts: 10,
            rest_after_start: Duration::from_secs(2),
            rest_after_load: Duration::from_secs(5),
        }
    }

    /// Returns a scaled-down workload for routine automated tests.
    ///
    /// Uses two sessions and 16 KiB bodies with reduced sample counts across
    /// every measurement.
    pub fn small() -> Shape {
        Shape {
            sessions: 2,
            conversations: 4,
            body_bytes: 16 * 1024,
            timed_requests: 5,
            waves: 1,
            streams: 2,
            pings: 5,
            ping_every: Duration::from_millis(10),
            choose_warm: 100,
            choose_calls: 1_000,
            starts: 2,
            rest_after_start: Duration::from_millis(100),
            rest_after_load: Duration::from_millis(100),
        }
    }

    fn in_flight(&self) -> usize {
        self.sessions * self.conversations
    }
}

/// A [`Duration`] as whole milliseconds in the document.
mod millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &Duration, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_u64(u64::try_from(value.as_millis()).unwrap_or(u64::MAX))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Duration, D::Error> {
        u64::deserialize(from).map(Duration::from_millis)
    }
}

/// Benchmark report produced by [`run`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Report schema version, set to [`Report::VERSION`].
    pub version: u32,
    /// Host machine state captured when the run started.
    pub machine: Machine,
    /// Workload configuration and derived counts for the run.
    pub load: Load,
    /// Six benchmark target rows plus accompanying burst measurements.
    pub rows: Rows,
}

impl Report {
    /// Schema version expected by `cargo xtask bench`.
    ///
    /// - Version 2 stores latencies as whole nanoseconds, compares per-request
    ///   memory against the fresh server, and keeps every wave's readings.
    /// - Version 3 times request overhead sequentially with other requests
    ///   held (keeping burst timings alongside), records macOS physical
    ///   footprint at rest, and measures account selection in three pool
    ///   states.
    pub const VERSION: u32 = 3;

    /// Serializes the report as pretty-printed JSON to `path`, creating parent
    /// directories as needed.
    pub fn write(&self, path: &Path) -> Result<(), Error> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(io("make the bench's folder"))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|error| Error::Unexpected {
            what: "the bench's document",
            detail: error.to_string(),
        })?;
        std::fs::write(path, json + "\n").map_err(io("write the bench's document"))
    }
}

/// Workload configuration and derived concurrency counts for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Load {
    /// Input workload shape.
    #[serde(flatten)]
    pub shape: Shape,
    /// Total requests in flight per wave (`sessions * conversations`).
    pub requests_in_flight: usize,
    /// Number of seeded accounts in the pool.
    pub accounts: usize,
}

/// Measured benchmark rows and accompanying burst timings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rows {
    /// Request proxy overhead before forwarding upstream.
    ///
    /// Timed sequentially while all other conversations are held at the fake
    /// upstream, measuring from the client's final write to header arrival at
    /// the fake.
    pub request: Alone,
    /// Simultaneous burst latency recorded alongside [`Self::request`].
    ///
    /// Measures request queuing when every conversation writes at once. Kept
    /// for diagnostics and not checked against a target threshold.
    pub burst: Spread,
    /// Added latency on streamed SSE chunks.
    pub chunk: Chunk,
    /// Routing decision latency across three pool states.
    pub choose: Choose,
    /// Idle server memory before and after load.
    pub memory_at_rest: AtRest,
    /// Server memory growth per in-flight request beyond its body size.
    pub memory_per_request: PerRequest,
    /// Server startup latency until listening.
    pub start: Start,
}

/// Median and 99th-percentile latency summary in whole nanoseconds.
///
/// Stores integer nanoseconds rather than floating-point numbers so JSON
/// round-trips preserve exact values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spread {
    /// Median latency in nanoseconds.
    pub median_ns: u64,
    /// 99th-percentile latency in nanoseconds, computed by nearest rank.
    pub p99_ns: u64,
    /// Number of latency samples collected.
    pub samples: usize,
}

impl Spread {
    /// The spread of `times`, or an error for none.
    fn of(mut times: Vec<Duration>, what: &'static str) -> Result<Spread, Error> {
        if times.is_empty() {
            return Err(Error::Unexpected {
                what,
                detail: "nothing was measured".to_owned(),
            });
        }
        times.sort_unstable();
        Ok(Spread {
            median_ns: nanos(rank(&times, 50)),
            p99_ns: nanos(rank(&times, 99)),
            samples: times.len(),
        })
    }
}

/// Sequential request latency summary with background traffic held in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alone {
    /// Median latency in nanoseconds.
    pub median_ns: u64,
    /// 99th-percentile latency in nanoseconds, computed by nearest rank.
    pub p99_ns: u64,
    /// Number of sequential requests timed.
    pub samples: usize,
    /// Minimum number of other requests held at the fake upstream gate while
    /// each timed request completed.
    pub others_in_flight: usize,
}

impl Alone {
    fn new(spread: Spread, others_in_flight: usize) -> Alone {
        Alone {
            median_ns: spread.median_ns,
            p99_ns: spread.p99_ns,
            samples: spread.samples,
            others_in_flight,
        }
    }
}

/// The `percent`-th percentile of sorted `times` by nearest rank: the
/// smallest time that many percent of them are at or under.
fn rank(times: &[Duration], percent: usize) -> Duration {
    let place = (times.len() * percent).div_ceil(100).max(1) - 1;
    times.get(place).copied().unwrap_or_default()
}

/// A time as whole nanoseconds.
fn nanos(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// Streamed chunk delay through Tug compared against direct delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    /// Latency from ping emission at the fake upstream to client arrival
    /// through Tug.
    pub through_tug: Spread,
    /// Latency from ping emission at the fake upstream to client arrival over
    /// a direct connection.
    pub direct: Spread,
    /// Difference `through_tug.p99_ns - direct.p99_ns`, negative when direct
    /// pings were slower.
    pub added_p99_ns: i64,
}

impl Chunk {
    fn new(through_tug: Spread, direct: Spread) -> Chunk {
        let signed = |ns: u64| i64::try_from(ns).unwrap_or(i64::MAX);
        Chunk {
            through_tug,
            direct,
            added_p99_ns: signed(through_tug.p99_ns) - signed(direct.p99_ns),
        }
    }
}

/// In-process routing decision latency for `tug_domain::decide` across three
/// pool states.
///
/// The benchmark evaluates this row using the slowest of the three states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choose {
    /// Latency when the current account serves directly (the common path).
    pub serving: Spread,
    /// Latency when the current account exceeds its threshold and the pool
    /// ranks candidates to move.
    pub ranking: Spread,
    /// Latency when every account is spent, the per-minute recheck has already
    /// gone out, and the pool builds a refusal.
    pub spent: Spread,
    /// Number of accounts in the benchmark pool.
    pub accounts: usize,
    /// Number of active routing rules evaluated per decision.
    pub rules: usize,
}

/// Idle server memory readings before and after load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtRest {
    /// Resident set size from `ps` after startup with the pool loaded and
    /// before any traffic.
    pub after_start_bytes: u64,
    /// Resident set size from `ps` after the final wave and ping streams
    /// finish and clients disconnect.
    pub after_load_bytes: u64,
    /// macOS physical footprint from `vmmap --summary` after startup, or
    /// `None` on other platforms.
    ///
    /// macOS evaluates memory at rest using physical footprint because `ps`
    /// still counts pages mimalloc has returned until the OS reclaims them.
    pub footprint_after_start_bytes: Option<u64>,
    /// macOS physical footprint after load, or `None` on other platforms.
    pub footprint_after_load_bytes: Option<u64>,
}

/// Server memory overhead per in-flight request relative to idle baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerRequest {
    /// Fresh idle resident size measured before any traffic.
    pub rest_bytes: u64,
    /// Resident size while the first (warm-up) wave was held at the fake
    /// upstream.
    ///
    /// Later waves start from memory retained by the first wave and are kept
    /// only for reference.
    pub loaded_bytes: u64,
    /// Number of requests held concurrently in each wave.
    pub requests: usize,
    /// Request body size in bytes for each held request.
    pub body_bytes: usize,
    /// Per-request memory overhead beyond the request body, computed as
    /// `(loaded_bytes - rest_bytes) / requests - body_bytes`.
    ///
    /// Negative values indicate the process released memory relative to the
    /// baseline.
    pub per_request_bytes: i64,
    /// Resident size while each wave was held, starting with the warm-up wave.
    pub held_bytes: Vec<u64>,
    /// Resident size after each wave completed, starting with the warm-up wave.
    pub after_wave_bytes: Vec<u64>,
}

impl PerRequest {
    fn new(
        rest_bytes: u64,
        held_bytes: Vec<u64>,
        after_wave_bytes: Vec<u64>,
        requests: usize,
        body_bytes: usize,
    ) -> PerRequest {
        let loaded_bytes = held_bytes.first().copied().unwrap_or(rest_bytes);
        let grown = i128::from(loaded_bytes) - i128::from(rest_bytes);
        let each = grown / i128::try_from(requests.max(1)).unwrap_or(1);
        let beyond = each - i128::try_from(body_bytes).unwrap_or(0);
        PerRequest {
            rest_bytes,
            loaded_bytes,
            requests,
            body_bytes,
            per_request_bytes: i64::try_from(beyond).unwrap_or(i64::MAX),
            held_bytes,
            after_wave_bytes,
        }
    }
}

/// Server startup latency from process spawn to the `listening` log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// Cold start time on an empty state directory in nanoseconds.
    pub first_ns: u64,
    /// Median warm start time across subsequent starts in nanoseconds.
    pub median_ns: u64,
    /// Number of warm starts measured after the cold start.
    pub starts: usize,
}

/// Runs all benchmark measurements against `program` using `shape`.
///
/// # Errors
///
/// Returns the first failure encountered if the server fails to start or stop,
/// a request fails or times out waiting at the fake upstream, or a system
/// reading cannot be collected.
pub async fn run(shape: &Shape, program: &Path) -> Result<Report, Error> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or(Path::new("."))
        .to_owned();
    // Capture host state, especially load average, before adding benchmark load.
    let machine = blocking(move || Machine::read(&repository)).await?;
    traffic::raise_open_files();
    let (warm, calls) = (shape.choose_warm, shape.choose_calls);
    let choose = blocking(move || choose::measure(warm, calls)).await??;

    let accounts: Vec<Account> = (1..=ACCOUNTS)
        .map(|number| Account::new(&format!("bench-{number}")))
        .collect();
    let fake = IsolatedFake::start(accounts.clone()).await?;
    let folder = program::Folder::new(&fake.fake()?.base_url(), &accounts)?;
    let start = program::starts(program, &folder, shape.starts).await?;
    let loaded = under_load(program, &folder, fake.fake()?, &accounts, shape).await?;

    Ok(Report {
        version: Report::VERSION,
        machine,
        load: Load {
            shape: shape.clone(),
            requests_in_flight: shape.in_flight(),
            accounts: accounts.len(),
        },
        rows: Rows {
            request: loaded.request,
            burst: loaded.burst,
            chunk: loaded.chunk,
            choose,
            memory_at_rest: loaded.at_rest,
            memory_per_request: loaded.per_request,
            start,
        },
    })
}

/// Runs only the warm-up wave while stalling the fake upstream runtime for
/// `hold`.
///
/// Once the fake accepts the wave's first connection, every worker thread on
/// its runtime sleeps for `hold` to simulate a busy machine starving the
/// accept loop while the proxy dials upstream connections.
///
/// # Errors
///
/// Returns an error if the server fails to start or stop, or if any wave
/// request fails (annotated with the error cause chain and recent server log
/// lines).
pub async fn warm_up_with_the_fake_held(
    shape: &Shape,
    program: &Path,
    hold: Duration,
) -> Result<(), Error> {
    traffic::raise_open_files();
    let accounts: Vec<Account> = (1..=ACCOUNTS)
        .map(|number| Account::new(&format!("bench-{number}")))
        .collect();
    let fake = IsolatedFake::start(accounts.clone()).await?;
    let folder = program::Folder::new(&fake.fake()?.base_url(), &accounts)?;
    let mut server = program::Server::start(program, &folder).await?;
    let warmed = async {
        let own = fake.fake()?;
        let mut traffic = traffic::Traffic::open(own, &server, shape).await?;
        let before = own.connections().opened;
        let wave = traffic.warm_up();
        tokio::pin!(wave);
        let mut held = false;
        loop {
            tokio::select! {
                done = &mut wave => break done,
                () = first_connection(own, before), if !held => {
                    fake.hold_threads(hold);
                    held = true;
                }
            }
        }
    }
    .await;
    warmed.map_err(|error| server.explain(error))?;
    server.stop().await
}

/// Waits until `fake` has accepted a connection beyond its first `before`.
async fn first_connection(fake: &FakeAnthropic, before: usize) {
    while fake.connections().opened == before {
        tokio::task::yield_now().await;
    }
}

/// The rows measured on the server under load.
#[derive(Debug)]
struct Loaded {
    request: Alone,
    burst: Spread,
    per_request: PerRequest,
    chunk: Chunk,
    at_rest: AtRest,
}

/// Starts the server the load runs against on `folder`, reads its size at
/// rest, sends the requests and the streams of pings through it, reads its
/// size at rest again once they are over, and stops it.
async fn under_load(
    program: &Path,
    folder: &program::Folder,
    fake: &FakeAnthropic,
    accounts: &[Account],
    shape: &Shape,
) -> Result<Loaded, Error> {
    let account = accounts.first().ok_or_else(|| Error::Unexpected {
        what: "the bench's pool",
        detail: "it has no account".to_owned(),
    })?;
    let mut server = program::Server::start(program, folder).await?;
    tokio::time::sleep(shape.rest_after_start).await;
    let after_start_bytes = server.resident()?;
    let footprint_after_start_bytes = footprint(&server)?;
    let measured = async {
        let mut traffic = traffic::Traffic::open(fake, &server, shape).await?;
        let requests = traffic.requests(shape, after_start_bytes).await?;
        let chunk = traffic.pings(shape, account).await?;
        // The clients close their connections, as clients at rest have none.
        drop(traffic);
        Ok::<_, Error>((requests, chunk))
    }
    .await;
    let (requests, chunk) = measured.map_err(|error| server.explain(error))?;
    tokio::time::sleep(shape.rest_after_load).await;
    let after_load_bytes = server.resident()?;
    let footprint_after_load_bytes = footprint(&server)?;
    server.stop().await?;
    Ok(Loaded {
        request: requests.alone,
        burst: requests.burst,
        per_request: requests.per_request,
        chunk,
        at_rest: AtRest {
            after_start_bytes,
            after_load_bytes,
            footprint_after_start_bytes,
            footprint_after_load_bytes,
        },
    })
}

/// The physical footprint of `server` on macOS, where memory at rest is
/// judged on it, and none on another system. On macOS a footprint that
/// cannot be read fails the run, since the row would otherwise be judged on
/// `ps`, which counts the pages the allocator has handed back.
fn footprint(server: &program::Server) -> Result<Option<u64>, Error> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    server
        .footprint()
        .map(Some)
        .ok_or_else(|| Error::Unexpected {
            what: "the server's physical footprint",
            detail: "`vmmap --summary` did not give it".to_owned(),
        })
}

/// Runs `work` on a thread of the blocking pool and waits for it.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Unexpected {
            what: "a step of the bench off the async threads",
            detail: error.to_string(),
        })
}

/// Fake upstream running on a dedicated multi-threaded Tokio runtime.
///
/// Dropping this handle stops the fake and shuts its runtime down in the
/// background without blocking the caller's runtime.
#[derive(Debug)]
struct IsolatedFake {
    fake: Option<FakeAnthropic>,
    runtime: Option<Runtime>,
}

impl IsolatedFake {
    async fn start(accounts: Vec<Account>) -> Result<IsolatedFake, Error> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(FAKE_THREADS)
            .thread_name("bench-fake")
            .enable_all()
            .build()
            .map_err(io("start the fake's runtime"))?;
        // The fake's tasks run on the runtime its start ran on.
        let fake = runtime
            .spawn(FakeAnthropic::start(accounts))
            .await
            .map_err(|error| Error::Unexpected {
                what: "the fake's start",
                detail: error.to_string(),
            })?
            .map_err(Error::Fake)?;
        Ok(IsolatedFake {
            fake: Some(fake),
            runtime: Some(runtime),
        })
    }

    fn fake(&self) -> Result<&FakeAnthropic, Error> {
        self.fake.as_ref().ok_or_else(|| Error::Unexpected {
            what: "the fake",
            detail: "it has stopped".to_owned(),
        })
    }

    /// Blocks every worker thread of the fake's runtime for `hold`, stalling
    /// the entire fake including its accept loop.
    ///
    /// A barrier ensures all spawned tasks occupy distinct worker threads
    /// before sleeping.
    fn hold_threads(&self, hold: Duration) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(FAKE_THREADS));
        for _ in 0..FAKE_THREADS {
            let barrier = std::sync::Arc::clone(&barrier);
            // Blocking a worker is intentional: it stands in for a machine too
            // busy to run the fake.
            drop(runtime.spawn(async move {
                barrier.wait();
                std::thread::sleep(hold);
            }));
        }
    }
}

impl Drop for IsolatedFake {
    fn drop(&mut self) {
        drop(self.fake.take());
        if let Some(runtime) = self.runtime.take() {
            // A runtime dropped inside another one's task would wait for its
            // threads there, which Tokio refuses.
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_percentile_is_the_smallest_time_that_many_percent_are_at_or_under() {
        let times: Vec<Duration> = (1..=200).map(Duration::from_micros).collect();
        assert_eq!(rank(&times, 50), Duration::from_micros(100));
        assert_eq!(rank(&times, 99), Duration::from_micros(198));
        let one = [Duration::from_micros(7)];
        assert_eq!(rank(&one, 99), Duration::from_micros(7));
        assert_eq!(rank(&one, 50), Duration::from_micros(7));
    }

    /// The cost of a request is read from the first wave held, against the
    /// fresh server: later waves start from what the first one left, and
    /// are kept in the document unjudged.
    #[test]
    fn a_request_costs_the_first_held_wave_over_the_fresh_server_less_its_body() {
        let fresh = 10_000_000;
        let held = vec![fresh + 200 * 1_100_000, 900_000_000, 950_000_000];
        let after = vec![400_000_000, 420_000_000, 421_000_000];
        let cost = PerRequest::new(fresh, held.clone(), after.clone(), 200, 1_048_576);
        assert_eq!(cost.rest_bytes, fresh);
        assert_eq!(cost.loaded_bytes, held[0]);
        assert_eq!(cost.per_request_bytes, 1_100_000 - 1_048_576);
        assert_eq!((cost.held_bytes, cost.after_wave_bytes), (held, after));

        // A server that gave memory back costs less than its body.
        let gave_back = PerRequest::new(50_000_000, vec![40_000_000], Vec::new(), 200, 1_048_576);
        assert_eq!(gave_back.per_request_bytes, -50_000 - 1_048_576);
    }
}
