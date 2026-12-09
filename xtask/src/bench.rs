//! Release benchmark runner and target report formatter (`cargo xtask bench`).
//!
//! Builds `tug` in release mode, executes the ignored `bench` integration test
//! in `tug-tests` three times (writing JSON reports under `target/bench/`), and
//! prints a Markdown table showing the worst value across the three runs for
//! each performance target.
//!
//! Runs that start with a one-minute load average above `cores / 4` are marked
//! busy: their numbers are still printed, but the run fails without judging
//! targets or overwriting saved results. Passing `--save` writes three quiet
//! run documents to `target/bench/saved.json`.
//!
//! Benchmarks are excluded from `cargo xtask ci` because they take several
//! minutes and depend on host load.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use serde_json::{Value, json};

use crate::cmd;
use crate::error::Error;
use crate::workspace;

/// How many runs the table takes the worst of.
const RUNS: usize = 3;
/// Where the test writes a run's document, as `tests/tests/bench.rs` reads it.
const DOCUMENT_VAR: &str = "TUG_BENCH_DOCUMENT";
/// Where `--save` writes the three documents, from the repository root.
const SAVED: &str = "target/bench/saved.json";
/// The version of the document's shape this reads, `Report::VERSION` in
/// `tests/src/load.rs`. A document of another version is refused.
const VERSION: u64 = 3;

/// Performance target rows: the measure and target. MB and KB are read as
/// 1,000,000 and 1,000 bytes.
const ROWS: [(&str, &str); 6] = [
    (
        "Time added before a request leaves for the provider",
        "under 1 ms median and under 3 ms p99 (burst: under 25 ms median and under 100 ms p99)",
    ),
    (
        "Delay added to a streamed chunk, after the head of the stream",
        "under 0.5 ms at the 99th percentile",
    ),
    (
        "Choosing an account, with 20 accounts and 200 rules",
        "under 50 microseconds at the 99th percentile",
    ),
    (
        "Memory at rest",
        "under 30 MB footprint and under 60 MB RSS (Linux: under 30 MB RSS)",
    ),
    (
        "Memory for a request in flight",
        "its body, plus under 256 KB on wave 1 and under 320 KB on wave 6",
    ),
    ("Start to listening", "under 200 ms at the median"),
];

/// The states of the pool the chooser is timed in: each one's name in the
/// document, `rows.choose.<name>`, and the words the table gives it.
const CHOOSE_STATES: [(&str, &str); 3] = [
    ("serving", "current account serves"),
    ("ranking", "pool ranked"),
    ("spent", "every account spent"),
];

/// Builds `tug` in release mode, runs three benchmark passes, prints the
/// target table, and fails if any run was busy or missed a target.
pub fn run(root: &Path, save: bool) -> Result<(), Error> {
    let started = Instant::now();
    cmd::loud(cmd::cargo(root).args(["build", "--release", "--package", "tug"]))?;
    let target = workspace::target_dir(&workspace::metadata(root, &["--no-deps"])?)?;
    let folder = target.join("bench");
    fs::create_dir_all(&folder).map_err(Error::io(&folder))?;
    let mut documents = Vec::with_capacity(RUNS);
    for number in 1..=RUNS {
        let path = folder.join(format!("run-{number}.json"));
        if path.exists() {
            fs::remove_file(&path).map_err(Error::io(&path))?;
        }
        println!("bench: run {number} of {RUNS}");
        cmd::loud(
            cmd::cargo(root)
                .args([
                    "test",
                    "--release",
                    "--package",
                    "tug-tests",
                    "--test",
                    "bench",
                ])
                .args(["--", "--ignored", "--exact", "bench", "--nocapture"])
                .env(DOCUMENT_VAR, &path),
        )?;
        let text = fs::read_to_string(&path).map_err(Error::io(&path))?;
        let document: Value = serde_json::from_str(&text)
            .map_err(|error| Error::Failed(format!("{} is not JSON: {error}", path.display())))?;
        documents.push(document);
    }
    let runs = documents
        .iter()
        .map(Run::read)
        .collect::<Result<Vec<_>, _>>()?;
    print!("{}", table(&runs));
    let outcome = judge(&runs);
    if runs.iter().any(Run::busy) {
        if save {
            eprintln!("bench: refusing to overwrite {SAVED} with busy runs");
        }
        return outcome;
    }
    if save {
        let saved = root.join(SAVED);
        let text = serde_json::to_string_pretty(&json!({ "runs": documents }))
            .map_err(|error| Error::Failed(format!("cannot write the documents: {error}")))?;
        fs::write(&saved, text + "\n").map_err(Error::io(&saved))?;
        println!("bench: saved the three documents as {SAVED}");
    }
    println!(
        "bench: three runs in {:.0}s",
        started.elapsed().as_secs_f64()
    );
    outcome
}

/// What the table reads of one run's document.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    load: Option<f64>,
    cores: u64,
    /// Requests in flight in each wave.
    in_flight: u64,
    /// Starts timed after the first.
    starts: u64,
    measured: Measured,
    /// The resident size while each wave was held, the warm-up wave's first.
    held_bytes: Vec<u64>,
    /// The resident size after each wave.
    after_wave_bytes: Vec<u64>,
}

/// The numbers of one run, or the worst of several, row by row: times in
/// whole nanoseconds, as the document holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Measured {
    /// The first row: requests timed one at a time, and the fewest others
    /// held at the fake meanwhile.
    request_median_ns: u64,
    request_p99_ns: u64,
    request_others: u64,
    /// The 200-request bursts, judged alongside the serial row.
    burst_median_ns: u64,
    burst_p99_ns: u64,
    /// The difference of the two 99th percentiles, and the two beside it.
    chunk_added_ns: i64,
    chunk_through_tug_ns: u64,
    chunk_direct_ns: u64,
    /// The chooser's median and 99th percentile in each state of the pool,
    /// in the order of [`CHOOSE_STATES`].
    choose_ns: [(u64, u64); 3],
    /// The two resident sizes at rest, after the start and after the load.
    rest_after_start_bytes: u64,
    rest_after_load_bytes: u64,
    /// macOS's physical footprint at the same two moments, where the
    /// document has it.
    footprint_after_start_bytes: Option<u64>,
    footprint_after_load_bytes: Option<u64>,
    per_request_bytes: i64,
    /// Per-request memory beyond the body on the final wave (wave 6 in the
    /// full shape), judged against the 320 KB ceiling.
    final_wave_per_request_bytes: i64,
    start_median_ns: u64,
    start_first_ns: u64,
}

impl Run {
    fn read(document: &Value) -> Result<Run, Error> {
        let signed = |pointer: &str| {
            document
                .pointer(pointer)
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    Error::Failed(format!("a bench document has no number at {pointer}"))
                })
        };
        let whole = |pointer: &str| {
            document
                .pointer(pointer)
                .and_then(Value::as_u64)
                .ok_or_else(|| Error::Failed(format!("a bench document has no count at {pointer}")))
        };
        let version = whole("/version")?;
        if version != VERSION {
            return Err(Error::Failed(format!(
                "a bench document has version {version}, and this reads {VERSION}"
            )));
        }
        // A `null` field represents `None`, while a missing field rejects the
        // document just like any other required row.
        let optional = |pointer: &str| match document.pointer(pointer) {
            Some(Value::Null) => Ok(None),
            Some(value) => value.as_u64().map(Some).ok_or_else(|| {
                Error::Failed(format!("a bench document has no count at {pointer}"))
            }),
            None => Err(Error::Failed(format!(
                "a bench document has nothing at {pointer}"
            ))),
        };
        let sizes = |pointer: &str| {
            let list = document.pointer(pointer).and_then(Value::as_array);
            list.and_then(|items| items.iter().map(Value::as_u64).collect::<Option<Vec<_>>>())
                .ok_or_else(|| Error::Failed(format!("a bench document has no sizes at {pointer}")))
        };
        let in_flight = whole("/load/requests_in_flight")?;
        let held_bytes = sizes("/rows/memory_per_request/held_bytes")?;
        let after_wave_bytes = sizes("/rows/memory_per_request/after_wave_bytes")?;
        let rest_bytes = whole("/rows/memory_per_request/rest_bytes")?;
        let body_bytes = whole("/rows/memory_per_request/body_bytes")?;
        let per_request_bytes = signed("/rows/memory_per_request/per_request_bytes")?;
        let final_wave_per_request_bytes =
            held_bytes
                .last()
                .copied()
                .map_or(per_request_bytes, |last_held| {
                    let grown = i128::from(last_held) - i128::from(rest_bytes);
                    let each = grown / i128::from(in_flight.max(1));
                    i64::try_from(each - i128::from(body_bytes)).unwrap_or(i64::MAX)
                });
        Ok(Run {
            load: document
                .pointer("/machine/load_average")
                .and_then(Value::as_f64),
            cores: whole("/machine/cores")?,
            in_flight,
            starts: whole("/rows/start/starts")?,
            held_bytes,
            after_wave_bytes,
            measured: Measured {
                request_median_ns: whole("/rows/request/median_ns")?,
                request_p99_ns: whole("/rows/request/p99_ns")?,
                request_others: whole("/rows/request/others_in_flight")?,
                burst_median_ns: whole("/rows/burst/median_ns")?,
                burst_p99_ns: whole("/rows/burst/p99_ns")?,
                chunk_added_ns: signed("/rows/chunk/added_p99_ns")?,
                chunk_through_tug_ns: whole("/rows/chunk/through_tug/p99_ns")?,
                chunk_direct_ns: whole("/rows/chunk/direct/p99_ns")?,
                choose_ns: {
                    let mut each = [(0, 0); 3];
                    for (spread, (state, _)) in each.iter_mut().zip(CHOOSE_STATES) {
                        *spread = (
                            whole(&format!("/rows/choose/{state}/median_ns"))?,
                            whole(&format!("/rows/choose/{state}/p99_ns"))?,
                        );
                    }
                    each
                },
                rest_after_start_bytes: whole("/rows/memory_at_rest/after_start_bytes")?,
                rest_after_load_bytes: whole("/rows/memory_at_rest/after_load_bytes")?,
                footprint_after_start_bytes: optional(
                    "/rows/memory_at_rest/footprint_after_start_bytes",
                )?,
                footprint_after_load_bytes: optional(
                    "/rows/memory_at_rest/footprint_after_load_bytes",
                )?,
                per_request_bytes,
                final_wave_per_request_bytes,
                start_median_ns: whole("/rows/start/median_ns")?,
                start_first_ns: whole("/rows/start/first_ns")?,
            },
        })
    }

    /// Whether the run began with a load average above a quarter of its
    /// cores. A run whose load average could not be read counts as busy.
    fn busy(&self) -> bool {
        // A count of cores is far below 2^52, so the conversion is exact.
        #[allow(clippy::cast_precision_loss)]
        let quarter = self.cores as f64 / 4.0;
        self.load.is_none_or(|load| load > quarter)
    }
}

impl Measured {
    /// The chooser is judged on the worst 99th percentile of its states.
    fn choose_p99_ns(&self) -> u64 {
        self.choose_ns
            .iter()
            .map(|&(_, p99)| p99)
            .max()
            .unwrap_or(0)
    }

    /// The larger of the two resident sizes at rest.
    fn resident_bytes(&self) -> u64 {
        self.rest_after_start_bytes.max(self.rest_after_load_bytes)
    }

    /// Returns the larger of the two idle physical footprints when both exist.
    fn footprint_bytes(&self) -> Option<u64> {
        max_both(
            self.footprint_after_start_bytes,
            self.footprint_after_load_bytes,
        )
    }

    /// Checks whether idle memory meets its target.
    ///
    /// On macOS both physical footprint (< 30 MB) and resident size (< 60 MB)
    /// must pass. On Linux resident size (< 30 MB) is checked.
    fn rest_met(&self) -> bool {
        match self.footprint_bytes() {
            Some(footprint) => footprint < 30_000_000 && self.resident_bytes() < 60_000_000,
            None => self.resident_bytes() < 30_000_000,
        }
    }
}

/// Returns the maximum of two optional readings, or `None` if either is absent.
fn max_both(one: Option<u64>, other: Option<u64>) -> Option<u64> {
    Some(one?.max(other?))
}

/// The worst of `runs`, row by row: for the others held while the first
/// row was timed, the fewest. The chunk row keeps the two 99th percentiles
/// of the run with the largest difference.
fn worst(runs: &[Run]) -> Option<Measured> {
    let mut all = runs.iter().map(|run| run.measured);
    let first = all.next()?;
    Some(all.fold(first, |worst, run| {
        Measured {
            request_median_ns: worst.request_median_ns.max(run.request_median_ns),
            request_p99_ns: worst.request_p99_ns.max(run.request_p99_ns),
            request_others: worst.request_others.min(run.request_others),
            burst_median_ns: worst.burst_median_ns.max(run.burst_median_ns),
            burst_p99_ns: worst.burst_p99_ns.max(run.burst_p99_ns),
            chunk_added_ns: worst.chunk_added_ns.max(run.chunk_added_ns),
            chunk_through_tug_ns: if run.chunk_added_ns > worst.chunk_added_ns {
                run.chunk_through_tug_ns
            } else {
                worst.chunk_through_tug_ns
            },
            chunk_direct_ns: if run.chunk_added_ns > worst.chunk_added_ns {
                run.chunk_direct_ns
            } else {
                worst.chunk_direct_ns
            },
            choose_ns: {
                let mut each = worst.choose_ns;
                for (kept, other) in each.iter_mut().zip(run.choose_ns) {
                    *kept = (kept.0.max(other.0), kept.1.max(other.1));
                }
                each
            },
            rest_after_start_bytes: worst.rest_after_start_bytes.max(run.rest_after_start_bytes),
            rest_after_load_bytes: worst.rest_after_load_bytes.max(run.rest_after_load_bytes),
            // A run without a footprint clears the combined footprint so the
            // row falls back to resident size across all runs.
            footprint_after_start_bytes: max_both(
                worst.footprint_after_start_bytes,
                run.footprint_after_start_bytes,
            ),
            footprint_after_load_bytes: max_both(
                worst.footprint_after_load_bytes,
                run.footprint_after_load_bytes,
            ),
            per_request_bytes: worst.per_request_bytes.max(run.per_request_bytes),
            final_wave_per_request_bytes: worst
                .final_wave_per_request_bytes
                .max(run.final_wave_per_request_bytes),
            start_median_ns: worst.start_median_ns.max(run.start_median_ns),
            start_first_ns: worst.start_first_ns.max(run.start_first_ns),
        }
    }))
}

/// Whether a row is met.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Met {
    Yes,
    No,
    /// A run was busy, so the row is neither met nor failed.
    NotJudged,
}

/// One formatted benchmark row: worst-case summary, target verdict, and
/// accompanying note lines printed underneath.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Verdict {
    shown: String,
    met: Met,
    notes: Vec<(String, &'static str)>,
}

/// Computes the six target verdicts from the worst values across `runs`.
fn verdicts(runs: &[Run]) -> Option<Vec<Verdict>> {
    let worst = worst(runs)?;
    let busy = runs.iter().any(Run::busy);
    let in_flight = runs.first()?.in_flight;
    let wave_count = runs
        .iter()
        .map(|run| run.held_bytes.len())
        .max()
        .unwrap_or(1)
        .max(1);
    let burst_inside = worst.burst_median_ns < 25_000_000 && worst.burst_p99_ns < 100_000_000;
    let burst_met = verdict_for(busy, burst_inside);
    let rows = [
        (
            format!(
                "{:.3} ms median, {:.3} ms p99, one request at a time with {} others held",
                ms(worst.request_median_ns),
                ms(worst.request_p99_ns),
                worst.request_others
            ),
            worst.request_median_ns < 1_000_000 && worst.request_p99_ns < 3_000_000 && burst_inside,
        ),
        (
            format!(
                "{:.3} ms (p99 {:.3} ms through Tug, {:.3} ms straight to the fake)",
                signed_ms(worst.chunk_added_ns),
                ms(worst.chunk_through_tug_ns),
                ms(worst.chunk_direct_ns)
            ),
            worst.chunk_added_ns < 500_000,
        ),
        (choose(&worst), worst.choose_p99_ns() < 50_000),
        (at_rest(&worst), worst.rest_met()),
        (
            format!(
                "wave 1 {:+.1} KB, wave {wave_count} {:+.1} KB beyond the body",
                kilobytes(worst.per_request_bytes),
                kilobytes(worst.final_wave_per_request_bytes),
            ),
            worst.per_request_bytes < 256_000 && worst.final_wave_per_request_bytes < 320_000,
        ),
        (
            format!(
                "{:.1} ms median (the first, on an empty folder: {:.1} ms)",
                ms(worst.start_median_ns),
                ms(worst.start_first_ns)
            ),
            worst.start_median_ns < 200_000_000,
        ),
    ];
    let mut notes: [Vec<(String, &'static str)>; 6] = Default::default();
    notes[0].push((
        format!(
            "A burst of {in_flight} requests sent in the same instant: {:.3} ms median, \
             {:.3} ms p99",
            ms(worst.burst_median_ns),
            ms(worst.burst_p99_ns)
        ),
        met_label(burst_met),
    ));
    // Clarify measurement caveats beneath the chunk, per-request memory, and
    // startup rows.
    notes[1].push((
        "Through Tug the bench's client also decrypts each ping, so the difference holds that \
         work as well as the proxy's"
            .to_owned(),
        "",
    ));
    notes[4].push((
        format!(
            "An average over the {in_flight} requests held at once, which shares what the \
             server grows once among them"
        ),
        "",
    ));
    notes[5].push((
        format!(
            "The median of {} starts on a folder that already has its certificate chain. The \
             first start makes the chain, and its time is beside the median, unjudged",
            runs.first()?.starts
        ),
        "",
    ));
    Some(
        rows.into_iter()
            .zip(notes)
            .map(|((shown, inside), notes)| Verdict {
                shown,
                met: verdict_for(busy, inside),
                notes,
            })
            .collect(),
    )
}

fn verdict_for(busy: bool, inside: bool) -> Met {
    match (busy, inside) {
        (true, _) => Met::NotJudged,
        (false, true) => Met::Yes,
        (false, false) => Met::No,
    }
}

fn met_label(met: Met) -> &'static str {
    match met {
        Met::Yes => "yes",
        Met::No => "no",
        Met::NotJudged => "not judged: a run was busy",
    }
}

/// Overall pass/fail check for `cargo xtask bench`: fails if any run was busy
/// or if any target row was missed.
fn judge(runs: &[Run]) -> Result<(), Error> {
    let Some(verdicts) = verdicts(runs) else {
        return Err(Error::Failed("no benchmark run to judge".to_owned()));
    };
    if runs.iter().any(Run::busy) {
        return Err(Error::Failed(
            "at least one benchmark run exceeded load <= cores / 4; refusing to pass or save"
                .to_owned(),
        ));
    }
    let missed = verdicts
        .iter()
        .filter(|verdict| verdict.met != Met::Yes)
        .count();
    if missed > 0 {
        return Err(Error::Failed(format!(
            "{missed} benchmark row(s) missed target"
        )));
    }
    Ok(())
}

/// The figure of the chooser: the worst 99th percentile, then each state's
/// median and 99th percentile.
fn choose(worst: &Measured) -> String {
    let each: Vec<String> = CHOOSE_STATES
        .iter()
        .zip(worst.choose_ns)
        .map(|((_, words), (median, p99))| {
            format!("{words} {:.2} and {:.2} µs", us(median), us(p99))
        })
        .collect();
    format!(
        "{:.2} µs p99 at worst; median and p99: {}",
        us(worst.choose_p99_ns()),
        each.join(", ")
    )
}

/// The figure of memory at rest: the footprint judged with the resident
/// size beside it, or the resident size judged.
fn at_rest(worst: &Measured) -> String {
    let resident = (
        megabytes(worst.rest_after_start_bytes),
        megabytes(worst.rest_after_load_bytes),
    );
    match (
        worst.footprint_bytes(),
        worst.footprint_after_start_bytes,
        worst.footprint_after_load_bytes,
    ) {
        (Some(judged), Some(start), Some(load)) => format!(
            "{:.1} MB physical footprint ({:.1} MB after start, {:.1} MB after the load); \
             resident {:.1} MB and {:.1} MB",
            megabytes(judged),
            megabytes(start),
            megabytes(load),
            resident.0,
            resident.1
        ),
        (_, _, _) => format!(
            "{:.1} MB resident ({:.1} MB after start, {:.1} MB after the load)",
            megabytes(worst.resident_bytes()),
            resident.0,
            resident.1
        ),
    }
}

// The counts of nanoseconds and bytes here are far below 2^52, where an f64
// stops holding every integer, so each is shown as it was measured.
#[allow(clippy::cast_precision_loss)]
fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

#[allow(clippy::cast_precision_loss)]
fn signed_ms(ns: i64) -> f64 {
    ns as f64 / 1e6
}

#[allow(clippy::cast_precision_loss)]
fn us(ns: u64) -> f64 {
    ns as f64 / 1e3
}

#[allow(clippy::cast_precision_loss)]
fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

#[allow(clippy::cast_precision_loss)]
fn kilobytes(bytes: i64) -> f64 {
    bytes as f64 / 1e3
}

/// Sizes in megabytes, as `120.0, 130.0`.
fn sizes(bytes: &[u64]) -> String {
    let each: Vec<String> = bytes
        .iter()
        .map(|&size| format!("{:.1}", megabytes(size)))
        .collect();
    each.join(", ")
}

/// Formats the per-run summaries and Markdown performance target table.
fn table(runs: &[Run]) -> String {
    let mut text = String::new();
    for (number, run) in (1..).zip(runs) {
        let load = run
            .load
            .map_or_else(|| "unknown".to_owned(), |load| format!("{load:.2}"));
        let state = if run.busy() { ", busy" } else { "" };
        let _ = writeln!(
            text,
            "bench: run {number}: load {load} on {} cores{state}",
            run.cores
        );
        let _ = writeln!(
            text,
            "bench: run {number}: resident with each wave held {} MB; after each wave {} MB",
            sizes(&run.held_bytes),
            sizes(&run.after_wave_bytes)
        );
    }
    let Some(verdicts) = verdicts(runs) else {
        text.push_str("bench: no run to report\n");
        return text;
    };
    let _ = writeln!(
        text,
        "\n| Measure | Target | Worst of {} runs | Met |",
        runs.len()
    );
    text.push_str("| --- | --- | --- | --- |\n");
    for ((measure, target), verdict) in ROWS.iter().zip(verdicts) {
        let met = met_label(verdict.met);
        let _ = writeln!(text, "| {measure} | {target} | {} | {met} |", verdict.shown);
        for (line, last) in &verdict.notes {
            let last = if last.is_empty() {
                String::new()
            } else {
                format!(" {last}")
            };
            let _ = writeln!(text, "| | | {line} |{last} |");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run's document as `tests/src/load.rs` writes it, with the fields
    /// the table reads.
    fn document(load: f64, request_p99_ns: u64, added_ns: i64, rest_bytes: u64) -> Value {
        json!({
            "version": 3,
            "machine": {"cpu": "c", "cores": 16, "system": "s", "commit": "0", "dirty": false,
                        "compiler": "rustc", "load_average": load},
            "load": {"sessions": 50, "requests_in_flight": 200},
            "rows": {
                "request": {"median_ns": 900_000, "p99_ns": request_p99_ns, "samples": 200,
                            "others_in_flight": 199},
                "burst": {"median_ns": 19_930_000, "p99_ns": 35_670_000, "samples": 1000},
                "chunk": {
                    "through_tug": {"median_ns": 100_000, "p99_ns": 300_000 + added_ns, "samples": 10000},
                    "direct": {"median_ns": 90_000, "p99_ns": 300_000, "samples": 10000},
                    "added_p99_ns": added_ns
                },
                "choose": {
                    "serving": {"median_ns": 2_000, "p99_ns": 4_000, "samples": 200000},
                    "ranking": {"median_ns": 3_000, "p99_ns": 5_000, "samples": 200000},
                    "spent": {"median_ns": 3_500, "p99_ns": 6_000, "samples": 200000},
                    "accounts": 20, "rules": 0
                },
                "memory_at_rest": {"after_start_bytes": rest_bytes, "after_load_bytes": 12_000_000,
                                   "footprint_after_start_bytes": null,
                                   "footprint_after_load_bytes": null},
                "memory_per_request": {"rest_bytes": 1, "loaded_bytes": 2, "requests": 200,
                                       "body_bytes": 1_048_576, "per_request_bytes": 40_000,
                                       "held_bytes": [120_000_000, 130_000_000],
                                       "after_wave_bytes": [125_000_000, 126_500_000]},
                "start": {"first_ns": 90_000_000, "median_ns": 20_000_000, "starts": 10}
            }
        })
    }

    fn runs(documents: &[Value]) -> Vec<Run> {
        documents.iter().map(|d| Run::read(d).unwrap()).collect()
    }

    fn met(runs: &[Run]) -> Vec<Met> {
        let verdicts = verdicts(runs).unwrap();
        verdicts.into_iter().map(|verdict| verdict.met).collect()
    }

    fn busy_at(document: &Value, load: Value) -> bool {
        let mut document = document.clone();
        document["machine"]["load_average"] = load;
        Run::read(&document).unwrap().busy()
    }

    #[test]
    fn the_table_takes_the_worst_of_the_runs_and_a_busy_run_meets_nothing() {
        let quiet = [
            document(1.0, 2_000_000, 120_000, 14_000_000),
            document(2.0, 12_000_000, 80_000, 31_000_000),
            document(3.0, 2_500_000, 200_000, 16_000_000),
        ];
        let worst = worst(&runs(&quiet)).unwrap();
        assert_eq!(
            (
                worst.request_p99_ns,
                worst.chunk_added_ns,
                worst.resident_bytes()
            ),
            (12_000_000, 200_000, 31_000_000)
        );
        // The two percentiles of the run with the largest difference.
        assert_eq!(
            (worst.chunk_through_tug_ns, worst.chunk_direct_ns),
            (500_000, 300_000)
        );
        // One run over 3 ms at p99 and one over 30 MB fail their rows across
        // all three runs, while the remaining rows stay within target.
        use Met::{No, Yes};
        assert_eq!(met(&runs(&quiet)), [No, Yes, Yes, No, Yes, Yes]);
        assert!(judge(&runs(&quiet)).is_err());
        let printed = table(&runs(&quiet));
        let row = "| Time added before a request leaves for the provider | under 1 ms median and \
                   under 3 ms p99 (burst: under 25 ms median and under 100 ms p99) | 0.900 ms \
                   median, 12.000 ms p99, one request at a time with 199 others held | no |";
        assert!(printed.contains(row), "{printed}");
    }

    #[test]
    fn a_busy_run_is_not_judged_and_fails_judge() {
        let mut busy = [
            document(1.0, 2_000_000, 120_000, 14_000_000),
            document(4.5, 2_000_000, 80_000, 14_000_000),
            document(3.0, 2_500_000, 200_000, 16_000_000),
        ];
        assert_eq!(met(&runs(&busy)), [Met::NotJudged; 6]);
        assert!(judge(&runs(&busy)).is_err());
        let printed = table(&runs(&busy));
        assert!(
            printed.contains("bench: run 2: load 4.50 on 16 cores, busy\n"),
            "{printed}"
        );
        assert!(
            printed.contains("| not judged: a run was busy |"),
            "{printed}"
        );
        assert!(busy_at(&busy[0], Value::Null));
        assert!(
            !busy_at(&busy[0], json!(4.0)),
            "a quarter itself is not above it"
        );
        busy[1]["machine"]["load_average"] = json!(2.0);
        assert!(judge(&runs(&busy)).is_ok());
    }

    /// Memory at rest is judged on the larger of its two readings and prints
    /// both. Each run's summary also reports resident memory held and after
    /// each wave so plateaus or climbs are visible.
    #[test]
    fn memory_at_rest_prints_both_readings_and_each_run_its_waves() {
        let mut after_load = document(1.0, 1_000, 1_000, 8_800_000);
        after_load["rows"]["memory_at_rest"]["after_load_bytes"] = json!(417_800_000);
        let quiet = [after_load, document(1.0, 1_000, 1_000, 9_100_000)];
        let worst = worst(&runs(&quiet)).unwrap();
        assert_eq!(
            (worst.rest_after_start_bytes, worst.rest_after_load_bytes),
            (9_100_000, 417_800_000)
        );
        assert_eq!(met(&runs(&quiet))[3], Met::No);
        let printed = table(&runs(&quiet));
        let row = "| Memory at rest | under 30 MB footprint and under 60 MB RSS (Linux: under \
                   30 MB RSS) | 417.8 MB resident (9.1 MB after start, 417.8 MB after the load) | \
                   no |";
        assert!(printed.contains(row), "{printed}");
        let waves = "bench: run 1: resident with each wave held 120.0, 130.0 MB; after each \
                     wave 125.0, 126.5 MB\n";
        assert!(printed.contains(waves), "{printed}");
    }

    /// On macOS, memory at rest requires BOTH physical footprint (< 30 MB)
    /// AND resident size (< 60 MB). On Linux (no footprint field), resident
    /// size (< 30 MB) is judged.
    #[test]
    fn memory_at_rest_requires_both_footprint_and_rss_on_macos_and_rss_on_linux() {
        let mut mac = document(1.0, 1_000, 1_000, 9_100_000);
        let at_rest = &mut mac["rows"]["memory_at_rest"];
        at_rest["after_load_bytes"] = json!(54_000_000);
        at_rest["footprint_after_start_bytes"] = json!(5_100_000);
        at_rest["footprint_after_load_bytes"] = json!(12_400_000);
        assert_eq!(met(&runs(std::slice::from_ref(&mac)))[3], Met::Yes);
        assert!(judge(&runs(std::slice::from_ref(&mac))).is_ok());
        let printed = table(&runs(std::slice::from_ref(&mac)));
        let row = "| Memory at rest | under 30 MB footprint and under 60 MB RSS (Linux: under \
                   30 MB RSS) | 12.4 MB physical footprint (5.1 MB after start, 12.4 MB after the \
                   load); resident 9.1 MB and 54.0 MB | yes |";
        assert!(printed.contains(row), "{printed}");

        // High RSS fails macOS even when physical footprint is under 30 MB.
        let mut high_rss = mac.clone();
        high_rss["rows"]["memory_at_rest"]["after_load_bytes"] = json!(306_000_000);
        assert_eq!(met(&runs(std::slice::from_ref(&high_rss)))[3], Met::No);

        // The larger footprint, after the start here, fails the row too.
        let mut grown = mac.clone();
        grown["rows"]["memory_at_rest"]["footprint_after_start_bytes"] = json!(31_000_000);
        assert_eq!(met(&runs(&[mac, grown]))[3], Met::No);

        // With no footprint (Linux) the resident size (< 30 MB) is judged.
        let linux = document(1.0, 1_000, 1_000, 9_100_000);
        assert_eq!(met(&runs(std::slice::from_ref(&linux)))[3], Met::Yes);
        let printed = table(&runs(&[linux]));
        let row = "| Memory at rest | under 30 MB footprint and under 60 MB RSS (Linux: under \
                   30 MB RSS) | 12.0 MB resident (9.1 MB after start, 12.0 MB after the load) | \
                   yes |";
        assert!(printed.contains(row), "{printed}");
    }

    /// Explanatory sub-rows under rows 2, 5, and 6 describe measurement scope
    /// with run counts and carry no verdict.
    #[test]
    fn rows_two_five_and_six_say_under_them_what_their_figure_holds() {
        let quiet = document(1.0, 1_000, 1_000, 1);
        let printed = table(&runs(std::slice::from_ref(&quiet)));
        let under = |row: &str, line: &str| {
            let at = printed
                .lines()
                .position(|printed| printed.starts_with(&format!("| {row} |")))
                .unwrap_or_else(|| panic!("{row}\n{printed}"));
            assert_eq!(printed.lines().nth(at + 1), Some(line), "{printed}");
        };
        under(
            "Delay added to a streamed chunk, after the head of the stream",
            "| | | Through Tug the bench's client also decrypts each ping, so the difference \
             holds that work as well as the proxy's | |",
        );
        under(
            "Memory for a request in flight",
            "| | | An average over the 200 requests held at once, which shares what the server \
             grows once among them | |",
        );
        under(
            "Start to listening",
            "| | | The median of 10 starts on a folder that already has its certificate chain. \
             The first start makes the chain, and its time is beside the median, unjudged | |",
        );
    }

    /// Routing latency is measured across three pool states and judged on the
    /// worst 99th percentile across all runs, while printing each state's
    /// median and 99th percentile.
    #[test]
    fn the_chooser_is_judged_on_the_worst_of_its_three_states() {
        let quiet = document(1.0, 1_000, 1_000, 1);
        assert_eq!(met(&runs(std::slice::from_ref(&quiet)))[2], Met::Yes);
        let printed = table(&runs(std::slice::from_ref(&quiet)));
        let row = "| 6.00 µs p99 at worst; median and p99: current account serves 2.00 and \
                   4.00 µs, pool ranked 3.00 and 5.00 µs, every account spent 3.50 and 6.00 \
                   µs | yes |";
        assert!(printed.contains(row), "{printed}");

        for state in ["serving", "ranking", "spent"] {
            let mut slow = quiet.clone();
            slow["rows"]["choose"][state]["p99_ns"] = json!(50_000);
            assert_eq!(met(&runs(&[quiet.clone(), slow]))[2], Met::No, "{state}");
        }
    }

    /// Both serial latency (< 1 ms median, < 3 ms p99) and the
    /// 200-request burst (< 25 ms median, < 100 ms p99) are judged explicitly.
    #[test]
    fn the_burst_is_judged_explicitly_below_the_first_row() {
        let mut inside_burst = document(1.0, 1_200_000, 1_000, 1);
        inside_burst["rows"]["burst"]["p99_ns"] = json!(90_000_000);
        let quiet = [inside_burst, document(1.0, 1_100_000, 1_000, 1)];
        assert_eq!(met(&runs(&quiet))[0], Met::Yes);
        let printed = table(&runs(&quiet));
        let lines = "| Time added before a request leaves for the provider | under 1 ms median and \
                     under 3 ms p99 (burst: under 25 ms median and under 100 ms p99) | 0.900 ms \
                     median, 1.200 ms p99, one request at a time with 199 others held | yes |\n\
                     | | | A burst of 200 requests sent in the same instant: 19.930 ms median, \
                     90.000 ms p99 | yes |\n";
        assert!(printed.contains(lines), "{printed}");

        // Exceeding 100 ms burst p99 fails both the burst sub-row and Row 1.
        let mut slow_burst = document(1.0, 1_200_000, 1_000, 1);
        slow_burst["rows"]["burst"]["p99_ns"] = json!(105_000_000);
        assert_eq!(met(&runs(std::slice::from_ref(&slow_burst)))[0], Met::No);
        assert!(judge(&runs(std::slice::from_ref(&slow_burst))).is_err());
        let printed = table(&runs(&[slow_burst]));
        assert!(printed.contains("105.000 ms p99 | no |"), "{printed}");
    }

    /// Row 5 judges both wave 1 (< 256 KB) and the final wave (< 320 KB).
    #[test]
    fn memory_per_request_judges_both_wave_one_and_final_wave() {
        let mut climb = document(1.0, 1_000, 1_000, 10_000_000);
        let per_req = &mut climb["rows"]["memory_per_request"];
        per_req["rest_bytes"] = json!(10_000_000);
        per_req["per_request_bytes"] = json!(200_000);
        // 200 * (1_048_576 + 350_000) + 10_000_000 = 289_715_200 -> 350 KB/req on final wave.
        per_req["held_bytes"] = json!([259_715_200, 289_715_200]);
        assert_eq!(met(&runs(std::slice::from_ref(&climb)))[4], Met::No);
        assert!(judge(&runs(std::slice::from_ref(&climb))).is_err());

        // Under 320 KB/req on final wave passes.
        climb["rows"]["memory_per_request"]["held_bytes"] = json!([259_715_200, 279_715_200]);
        assert_eq!(met(&runs(std::slice::from_ref(&climb)))[4], Met::Yes);
        assert!(judge(&runs(std::slice::from_ref(&climb))).is_ok());
    }

    #[test]
    fn a_document_of_another_version_or_without_a_row_is_refused() {
        for version in [1, 2, 4] {
            let mut other = document(1.0, 1_000, 1_000, 1);
            other["version"] = json!(version);
            assert!(Run::read(&other).is_err(), "{version}");
        }
        let mut partial = document(1.0, 1_000, 1_000, 1);
        partial["rows"].as_object_mut().unwrap().remove("start");
        assert!(Run::read(&partial).is_err());
    }

    #[test]
    fn the_rows_are_the_six_targets_in_order() {
        let names = [
            "Time added before a request leaves for the provider",
            "Delay added to a streamed chunk, after the head of the stream",
            "Choosing an account",
            "Memory at rest",
            "Memory for a request in flight",
            "Start to listening",
        ];
        assert_eq!(ROWS.len(), names.len());
        for ((measure, _), name) in ROWS.iter().zip(names) {
            assert!(measure.starts_with(name), "{measure}");
        }
    }
}
