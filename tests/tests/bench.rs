//! End-to-end benchmark tests against the compiled `tug serve` binary.
//!
//! Launches `tug serve` as a child process with `testing = true` and an
//! in-process fake upstream under `tug_tests::load`. `cargo xtask bench` runs
//! the ignored `bench` test three times in release mode and formats the target
//! table from the saved reports. A scaled-down test runs during normal
//! `cargo test` to keep the benchmark driver exercised.
//!
//! Each test uses the `tug` binary matching its own Cargo profile: `cargo test`
//! builds it alongside `tug`'s tests, and `cargo xtask bench` builds it in
//! release mode beforehand.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tug_tests::load::{
    self, Alone, AtRest, Choose, Chunk, Load, Machine, PerRequest, Report, Rows, Shape, Spread,
    Start,
};

/// Where `cargo xtask bench` asks for a run's document.
const DOCUMENT_VAR: &str = "TUG_BENCH_DOCUMENT";

/// The target folder, the parent of the one Cargo gives integration tests
/// for their own files.
fn target_dir() -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    tmp.parent().unwrap().to_owned()
}

/// `tug` as Cargo built it for the profile this test was built in.
fn program() -> PathBuf {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let program = target_dir().join(profile).join("tug");
    assert!(
        program.is_file(),
        "{} is not built; `cargo build -p tug` builds it, and `cargo test --workspace` \
         builds it with its own tests",
        program.display()
    );
    program
}

/// The text of a command's output, or nothing when it cannot run.
fn output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// Fails when `json` holds a path, the host's name or the user's name: in
/// any string value that starts as a path does, or anywhere in the text for
/// the folders and names this machine has.
fn assert_private(json: &str) {
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    let mut strings = Vec::new();
    collect_strings(&value, &mut strings);
    for text in &strings {
        assert!(
            !text.starts_with('/') && !text.starts_with('~') && !text.contains(":\\"),
            "a path in the document: {text}"
        );
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut private = vec![
        repository.display().to_string(),
        std::env::temp_dir().display().to_string(),
        target_dir().display().to_string(),
        output("hostname", &[]),
        output("uname", &["-n"]),
        output("id", &["-un"]),
    ];
    private.extend(["HOME", "USER", "LOGNAME"].map(|name| std::env::var(name).unwrap_or_default()));
    for word in private.iter().filter(|word| word.len() >= 3) {
        assert!(!json.contains(word.as_str()), "the document names {word}");
    }
}

fn collect_strings(value: &serde_json::Value, into: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => into.push(text.clone()),
        serde_json::Value::Array(items) => {
            items.iter().for_each(|item| collect_strings(item, into))
        }
        serde_json::Value::Object(fields) => {
            for (key, item) in fields {
                into.push(key.clone());
                collect_strings(item, into);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

/// A document holds whole nanoseconds and bytes, so it reads back equal
/// whatever was measured. Times such as 7,738,458 ns once came back one
/// float step away from what was written, when they were microseconds with
/// a fraction. The load average is a float rounded to two decimals, which
/// reads back as written.
#[test]
fn a_document_reads_back_equal_whatever_its_numbers() {
    let spread = |median_ns, p99_ns| Spread {
        median_ns,
        p99_ns,
        samples: 1000,
    };
    let report = Report {
        version: Report::VERSION,
        machine: Machine {
            cpu: "a processor".to_owned(),
            cores: 16,
            system: "a system".to_owned(),
            commit: "0".repeat(40),
            dirty: false,
            compiler: "rustc".to_owned(),
            load_average: Some(18.86),
        },
        load: Load {
            shape: Shape::small(),
            requests_in_flight: 8,
            accounts: 20,
        },
        rows: Rows {
            request: Alone {
                median_ns: 7_738_457,
                p99_ns: 7_738_458,
                samples: 200,
                others_in_flight: 199,
            },
            burst: spread(7_738_459, 7_738_460),
            chunk: Chunk {
                through_tug: spread(7_738_458, 7_738_459),
                direct: spread(969_292, 969_291),
                added_p99_ns: -7_738_459,
            },
            choose: Choose {
                serving: spread(292, 416),
                ranking: spread(459, 791),
                spent: spread(500, 875),
                accounts: 20,
                rules: 0,
            },
            memory_at_rest: AtRest {
                after_start_bytes: 8_814_592,
                after_load_bytes: 417_808_384,
                footprint_after_start_bytes: Some(5_347_737),
                footprint_after_load_bytes: None,
            },
            memory_per_request: PerRequest {
                rest_bytes: 8_814_592,
                loaded_bytes: 270_237_696,
                requests: 200,
                body_bytes: 1_048_576,
                per_request_bytes: -720_487,
                held_bytes: vec![270_237_696, 335_855_616],
                after_wave_bytes: vec![270_237_697, 335_855_615],
            },
            start: Start {
                first_ns: 7_738_458_000,
                median_ns: 7_738_458,
                starts: 10,
            },
        },
    };
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("awkward.json");
    report.write(&path).unwrap();
    let read: Report = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(read, report);
    for load in [18.86, 0.29, 23.69, 7.74] {
        let text = serde_json::to_string(&load).unwrap();
        assert_eq!(serde_json::from_str::<f64>(&text).unwrap(), load, "{text}");
    }
}

/// The machine's state is read without a host name, a user name or a path,
/// and says how busy the machine was.
#[test]
fn the_machine_is_described_without_a_path_a_host_or_a_user() {
    let machine = Machine::read(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap());
    let json = serde_json::to_string(&machine).unwrap();
    assert!(machine.cores >= 1, "{json}");
    assert!(!machine.compiler.is_empty(), "{json}");
    assert_private(&json);
}

/// Runs the scaled-down benchmark (two sessions of four conversations with
/// 16 KiB bodies) and checks that every target row is populated without
/// leaking paths, hostnames, or usernames.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bench_runs_and_reports_every_row() {
    let shape = Shape::small();
    assert_eq!((shape.sessions, shape.body_bytes), (2, 16 * 1024));
    let report = load::run(&shape, &program()).await.unwrap();

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("bench").join("run.json");
    report.write(&path).unwrap();
    let json = std::fs::read_to_string(&path).unwrap();
    println!("{json}");
    assert_private(&json);
    let read: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(read, report);

    let rows = &read.rows;
    let in_flight = shape.sessions * shape.conversations;
    // The row times one request at a time, with every other conversation's
    // request held at the fake all the while.
    assert_eq!(rows.request.samples, shape.timed_requests);
    assert_ne!(shape.timed_requests, in_flight * shape.waves);
    assert_eq!(rows.request.others_in_flight, in_flight - 1);
    assert!(rows.request.median_ns > 0 && rows.request.p99_ns >= rows.request.median_ns);
    // The bursts, every request of a wave sent at once, are kept beside it.
    assert_eq!(rows.burst.samples, in_flight * shape.waves);
    assert!(rows.burst.median_ns > 0 && rows.burst.p99_ns >= rows.burst.median_ns);
    assert_eq!(rows.chunk.through_tug.samples, shape.streams * shape.pings);
    assert_eq!(rows.chunk.direct.samples, shape.streams * shape.pings);
    let through_tug = i64::try_from(rows.chunk.through_tug.p99_ns).unwrap();
    let direct = i64::try_from(rows.chunk.direct.p99_ns).unwrap();
    assert_eq!(rows.chunk.added_p99_ns, through_tug - direct);
    // The chooser is timed in three states of the pool.
    for spread in [rows.choose.serving, rows.choose.ranking, rows.choose.spent] {
        assert_eq!(spread.samples, shape.choose_calls);
    }
    assert_eq!(rows.choose.accounts, 20);
    assert_eq!(rows.choose.rules, 200);
    assert!(rows.memory_at_rest.after_start_bytes > 0);
    assert!(rows.memory_at_rest.after_load_bytes > 0);
    // On macOS, idle memory is evaluated using physical footprint at both
    // checkpoints. Other platforms omit physical footprint.
    let footprints = [
        rows.memory_at_rest.footprint_after_start_bytes,
        rows.memory_at_rest.footprint_after_load_bytes,
    ];
    for footprint in footprints {
        assert_eq!(
            footprint.is_some(),
            cfg!(target_os = "macos"),
            "{footprints:?}"
        );
        assert_ne!(footprint, Some(0));
    }
    let per_request = &rows.memory_per_request;
    assert_eq!(per_request.requests, in_flight);
    assert_eq!(per_request.body_bytes, shape.body_bytes);
    assert!(per_request.loaded_bytes > 0 && per_request.rest_bytes > 0);
    // The cost is read against the fresh server and the first wave held,
    // and every wave's readings are kept, the warm-up wave's first.
    assert_eq!(
        per_request.rest_bytes,
        rows.memory_at_rest.after_start_bytes
    );
    assert_eq!(per_request.held_bytes.len(), shape.waves + 1);
    assert_eq!(per_request.after_wave_bytes.len(), shape.waves + 1);
    assert_eq!(per_request.loaded_bytes, per_request.held_bytes[0]);
    assert_eq!(rows.start.starts, shape.starts);
    assert!(rows.start.first_ns > 0 && rows.start.median_ns > 0);
    assert_eq!(read.load.requests_in_flight, in_flight);
    assert_eq!(read.load.accounts, 20);
}

/// Verifies that the warm-up wave completes even when the fake upstream's
/// worker threads stall for 30 ms right after accepting the first connection.
///
/// macOS caps listening backlogs at 128 (`kern.ipc.somaxconn`) and resets
/// connections past that limit, so dialing 200 upstream connections at once
/// fails if the accept loop falls briefly behind. Batching the warm-up wave
/// lets every request succeed under a 30 ms stall.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_warm_up_wave_survives_the_fake_held_back_for_30_ms() {
    let shape = Shape {
        sessions: 50,
        conversations: 4,
        ..Shape::small()
    };
    load::warm_up_with_the_fake_held(&shape, &program(), Duration::from_millis(30))
        .await
        .unwrap();
}

/// Stress-tests six consecutive rounds of the full 200-request 1 MiB warm-up
/// wave with a 30 ms upstream stall in release mode.
///
/// Run manually with `cargo build --release -p tug` followed by
/// `cargo test --release -p tug-tests --test bench -- --ignored the_full_warm_up_wave`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "full-size 1-minute load benchmark, run by hand in release mode"]
async fn the_full_warm_up_wave_survives_the_fake_held_back_for_30_ms_six_times() {
    for round in 1..=6 {
        let outcome =
            load::warm_up_with_the_fake_held(&Shape::full(), &program(), Duration::from_millis(30))
                .await;
        assert!(outcome.is_ok(), "round {round}: {outcome:?}");
    }
}

/// Full release benchmark run invoked three times by `cargo xtask bench`.
///
/// Writes its JSON report to `TUG_BENCH_DOCUMENT`, or to `target/bench/` when
/// unset.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "the bench: minutes of load, run by `cargo xtask bench` in release mode"]
async fn bench() {
    let report = load::run(&Shape::full(), &program()).await.unwrap();
    let path = std::env::var_os(DOCUMENT_VAR).map_or_else(
        || {
            let seconds = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            target_dir()
                .join("bench")
                .join(format!("bench-{seconds}.json"))
        },
        PathBuf::from,
    );
    report.write(&path).unwrap();
    println!("bench: the document is {}", path.display());
}
