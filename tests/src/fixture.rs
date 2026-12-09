//! Golden scenario fixtures stored under `fixtures/runs/`.
//!
//! Each JSON fixture pairs two sections:
//!
//! - `plan`: declarative scenario inputs (accounts, initial quotas, seeded
//!   readings, pool settings, and actions with relative second offsets).
//! - `parts`: per-part recorded [`Row`]s, upstream [`FakeAnswer`]s with
//!   relative reset offsets, and [`BatchBound`] concurrency metrics for
//!   concurrent batches.
//!
//! Fixtures exclude wall-clock timestamps, ports, paths, and PIDs so they stay
//! deterministic across runs. Error `resets_at` fields are normalized to
//! relative `resets_in` seconds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tug_testkit::RecordedRequest;

use crate::bench::Bench;
use crate::client::Ending;
use crate::error::{Error, io};
use crate::plan::{Plan, RunName};
use crate::table::{Endpoint, Exchange, FakeReply, Row, Table};

/// The unified quota windows a reply can state, by their header names.
const QUOTA_WINDOWS: [&str; 3] = ["5h", "7d", "7d_oi"];
/// The prefix of the unified quota headers.
const UNIFIED: &str = "anthropic-ratelimit-unified-";

/// One part of a run as a proxy played it.
#[derive(Debug)]
pub struct PartRecord {
    label: String,
    base: u64,
    table: Table,
    requests: Vec<RecordedRequest>,
    batches: Vec<BatchBound>,
}

impl PartRecord {
    /// The record of the part named `label`, started at `base`, which played
    /// `table` against `bench`.
    pub fn new(label: &str, base: u64, table: Table, bench: &Bench) -> Self {
        let batches = table
            .batches()
            .iter()
            .map(|requests| BatchBound::measure(requests, &table, bench))
            .collect();
        Self {
            label: label.to_owned(),
            base,
            table,
            requests: bench.fake().requests(),
            batches,
        }
    }

    /// The part's name.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The table it played.
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// Every request the fake received in this part.
    pub fn requests(&self) -> &[RecordedRequest] {
        &self.requests
    }

    /// The bounds of each batch sent at once.
    pub fn batches(&self) -> &[BatchBound] {
        &self.batches
    }
}

/// What a batch of requests sent at once came to: how many were served, and
/// for each account the most of them that waited for the fake's headers at
/// once. It says nothing of their order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchBound {
    requests: usize,
    served: usize,
    most_waiting_at_once: BTreeMap<String, usize>,
}

impl BatchBound {
    /// The bounds of a batch of `requests` of which `served` were served,
    /// with the most that waited for headers at once on each account that
    /// one of them reached.
    pub(crate) fn new(
        requests: usize,
        served: usize,
        most_waiting_at_once: BTreeMap<String, usize>,
    ) -> Self {
        Self {
            requests,
            served,
            most_waiting_at_once,
        }
    }

    fn measure(numbers: &[usize], table: &Table, bench: &Bench) -> Self {
        let served = table
            .exchanges()
            .filter(|row| numbers.contains(&row.number()))
            .filter(|row| row.status() == 200 && row.ending() == Ending::MessageStop)
            .count();
        let most_waiting_at_once = bench
            .most_waiting(numbers)
            .into_iter()
            .map(|(account, most)| (account.as_str().to_owned(), most))
            .collect();
        Self {
            requests: numbers.len(),
            served,
            most_waiting_at_once,
        }
    }

    /// How many requests the batch sent.
    pub fn requests(&self) -> usize {
        self.requests
    }

    /// How many were served: a 200 whose stream reached its final event.
    pub fn served(&self) -> usize {
        self.served
    }

    /// The most that waited at once for the fake's headers on `account`.
    pub fn most_waiting_at_once(&self, account: &str) -> Option<usize> {
        self.most_waiting_at_once.get(account).copied()
    }

    /// The most that waited at once on each account, by account.
    pub(crate) fn most_waiting(&self) -> &BTreeMap<String, usize> {
        &self.most_waiting_at_once
    }
}

/// One window as a reply's headers stated it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowHeader {
    window: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    utilization: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_in: Option<i64>,
}

impl WindowHeader {
    /// The window as the header names it: `5h`, `7d` or `7d_oi`.
    pub fn window(&self) -> &str {
        &self.window
    }

    /// `allowed` or `rejected`.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// The share used.
    pub fn utilization(&self) -> Option<f64> {
        self.utilization
    }

    /// When the window resets, in seconds after the start.
    pub fn resets_in(&self) -> Option<i64> {
        self.resets_in
    }
}

/// The fake's answer to one call, as a replay feeds it in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FakeAnswer {
    status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<WindowHeader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    overall: Option<String>,
}

impl FakeAnswer {
    fn new(reply: &FakeReply, base: u64) -> Self {
        let base = i64::try_from(base).unwrap_or(i64::MAX);
        let windows = QUOTA_WINDOWS
            .into_iter()
            .filter_map(|window| {
                let header = |part: &str| reply.header(&format!("{UNIFIED}{window}-{part}"));
                Some(WindowHeader {
                    window: window.to_owned(),
                    status: header("status")?.to_owned(),
                    utilization: header("utilization").and_then(|value| value.parse().ok()),
                    resets_in: header("reset")
                        .and_then(|value| value.parse::<i64>().ok())
                        .map(|reset| reset.saturating_sub(base)),
                })
            })
            .collect();
        Self {
            status: reply.status(),
            retry_after: reply
                .header("retry-after")
                .and_then(|value| value.parse().ok()),
            windows,
            overall: reply.header(&format!("{UNIFIED}status")).map(str::to_owned),
        }
    }

    /// The status, or `None` when the fake closed the connection.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The `retry-after` header, in seconds.
    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }

    /// Each window the reply stated, in header order.
    pub fn windows(&self) -> &[WindowHeader] {
        &self.windows
    }

    /// The overall unified status, `allowed` or `rejected`.
    pub fn overall(&self) -> Option<&str> {
        self.overall.as_deref()
    }
}

/// One saved line: the row, and the fake's answer to each of its calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedLine {
    row: Row,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    answers: Vec<FakeAnswer>,
}

impl SavedLine {
    /// The row two proxies must agree on.
    pub fn row(&self) -> &Row {
        &self.row
    }

    /// The fake's answer to each call of the row, in order.
    pub fn answers(&self) -> &[FakeAnswer] {
        &self.answers
    }
}

/// One saved part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedPart {
    label: String,
    lines: Vec<SavedLine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batches: Vec<BatchBound>,
}

impl SavedPart {
    fn new(record: &PartRecord) -> Result<Self, Error> {
        let lines = record
            .table
            .lines()
            .iter()
            .map(|line| {
                Ok(SavedLine {
                    row: relative_row(line.row(), record.base)?,
                    answers: line
                        .replies()
                        .iter()
                        .map(|reply| FakeAnswer::new(reply, record.base))
                        .collect(),
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            label: record.label.clone(),
            lines,
            batches: record.batches.clone(),
        })
    }

    /// The part's name.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Its lines, in order.
    pub fn lines(&self) -> &[SavedLine] {
        &self.lines
    }

    /// The bounds of each batch sent at once.
    pub fn batches(&self) -> &[BatchBound] {
        &self.batches
    }
}

/// A run's saved table and the plan that made it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fixture {
    source: String,
    plan: Plan,
    parts: Vec<SavedPart>,
}

impl Fixture {
    /// The fixture of `plan`, played part by part as `parts` records.
    pub fn new(plan: &Plan, parts: &[PartRecord]) -> Result<Self, Error> {
        let source = format!("Recorded scenario table for {}", plan.run().as_str());
        Ok(Self {
            source,
            plan: plan.clone(),
            parts: parts.iter().map(SavedPart::new).collect::<Result<_, _>>()?,
        })
    }

    /// `fixtures/runs/` in this repository.
    pub fn runs_dir() -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest
            .parent()
            .unwrap_or(manifest)
            .join("fixtures")
            .join("runs")
    }

    /// The run as plain data.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Each part as played.
    pub fn parts(&self) -> &[SavedPart] {
        &self.parts
    }

    /// Writes the fixture to `<dir>/<run>.json`, replacing an older one, and
    /// returns the path.
    pub fn save(&self, dir: &Path) -> Result<PathBuf, Error> {
        let path = file(dir, self.plan.run());
        let mut text = serde_json::to_string_pretty(self).map_err(|error| Error::Unexpected {
            what: "a table to save",
            detail: error.to_string(),
        })?;
        text.push('\n');
        std::fs::create_dir_all(dir).map_err(io("create the folder of run tables"))?;
        std::fs::write(&path, text).map_err(io("write a run's table"))?;
        Ok(path)
    }

    /// Reads `<dir>/<run>.json`, and refuses a file that names another run or
    /// whose plan names an account a part does not have.
    pub fn load(dir: &Path, run: &RunName) -> Result<Self, Error> {
        let path = file(dir, run);
        let text = std::fs::read_to_string(&path).map_err(io("read a run's table"))?;
        let fixture: Self = serde_json::from_str(&text).map_err(|error| Error::Unexpected {
            what: "a saved table",
            detail: format!("{}: {error}", path.display()),
        })?;
        if fixture.plan.run() != run {
            return Err(Error::Unexpected {
                what: "a saved table",
                detail: format!(
                    "{} holds the run `{}`",
                    path.display(),
                    fixture.plan.run().as_str()
                ),
            });
        }
        fixture.plan.check()?;
        Ok(fixture)
    }
}

/// Returns a human-readable diff for each line or batch bound where `actual`
/// differs from `expected`.
#[must_use]
pub fn part_differences(expected: &SavedPart, actual: &SavedPart) -> Vec<String> {
    let label = expected.label();
    let longest = expected.lines().len().max(actual.lines().len());
    let mut found: Vec<String> = (0..longest)
        .filter_map(|index| {
            let kept = expected.lines().get(index).map(SavedLine::row);
            let played = actual.lines().get(index).map(SavedLine::row);
            (kept != played).then(|| {
                format!(
                    "part `{label}`, line {}:\n  Expected: {}\n  Actual:   {}",
                    index + 1,
                    described(kept),
                    described(played)
                )
            })
        })
        .collect();
    if expected.batches() != actual.batches() {
        found.push(format!(
            "part `{label}`, batches:\n  Expected: {:?}\n  Actual:   {:?}",
            expected.batches(),
            actual.batches()
        ));
    }
    found
}

fn described(row: Option<&Row>) -> String {
    match row {
        None => "no line".to_owned(),
        Some(Row::CurrentAccount { account }) => format!(
            "current {}",
            account.as_ref().map_or("none", |account| account.as_str())
        ),
        Some(Row::Request(exchange)) => {
            let error = exchange.error().map_or_else(String::new, |error| {
                format!(" error {:?} {:?}", error.kind(), error.details())
            });
            format!(
                "#{} {} {:?} {}{error}",
                exchange.number(),
                exchange.model(),
                exchange.shape(),
                calls(exchange)
            )
        }
    }
}

fn calls(exchange: &Exchange) -> String {
    let mut words = vec![format!("{} {:?}", exchange.status(), exchange.ending())];
    for call in exchange.calls() {
        let account = call.account().map_or("?", |a| a.as_str());
        let status = call.status().map_or("closed".to_owned(), |s| s.to_string());
        words.push(match call.endpoint() {
            Endpoint::Messages => format!("{account}:{status}"),
            Endpoint::Token => format!("token({account}):{status}"),
            Endpoint::Other { method, path } => format!("{method} {path}:{status}"),
        });
    }
    words.join(" ")
}

fn file(dir: &Path, run: &RunName) -> PathBuf {
    dir.join(format!("{}.json", run.as_str()))
}

/// `row` with Tug's `error.details.resets_at`, an ISO date, replaced by
/// `resets_in`, the seconds from `base`, so that the saved row is the same on
/// every day.
fn relative_row(row: &Row, base: u64) -> Result<Row, Error> {
    let mut row = row.clone();
    let Row::Request(exchange) = &mut row else {
        return Ok(row);
    };
    let Some(details) = exchange.error_mut().map(|error| error.details_mut()) else {
        return Ok(row);
    };
    if let Some(resets_at) = details.remove("resets_at") {
        let resets_in = match &resets_at {
            Value::String(date) => Value::from(unix_seconds(date)?.saturating_sub(signed(base))),
            Value::Null => Value::Null,
            Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
                return Err(Error::Unexpected {
                    what: "an error's resets_at",
                    detail: resets_at.to_string(),
                });
            }
        };
        details.insert("resets_in".to_owned(), resets_in);
    }
    Ok(row)
}

fn signed(seconds: u64) -> i64 {
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

/// The seconds since the Unix epoch of a UTC date as JavaScript's
/// `toISOString` writes it, such as `2026-11-27T13:00:00.000Z`. Milliseconds
/// are dropped.
fn unix_seconds(date: &str) -> Result<i64, Error> {
    let refused = || Error::Unexpected {
        what: "an ISO date",
        detail: date.to_owned(),
    };
    let number = |text: Option<&str>| -> Result<i64, Error> {
        text.and_then(|text| text.parse().ok()).ok_or_else(refused)
    };
    let (day, time) = date
        .strip_suffix('Z')
        .and_then(|rest| rest.split_once('T'))
        .ok_or_else(refused)?;
    let mut ymd = day.split('-');
    let (year, month, day) = (
        number(ymd.next())?,
        number(ymd.next())?,
        number(ymd.next())?,
    );
    let whole = time.split('.').next().unwrap_or_default();
    let mut hms = whole.split(':');
    let (hour, minute, second) = (
        number(hms.next())?,
        number(hms.next())?,
        number(hms.next())?,
    );
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar, by
/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{AccountPlan, Action, Part};
    use crate::script::Request;

    fn plan(run: &str) -> Plan {
        let part = Part::new("only", vec![AccountPlan::new("a")])
            .then([Action::Send(Request::new("s", "claude-opus-5"))]);
        Plan::new(run, "a test").unwrap().part(part).unwrap()
    }

    fn fixture(run: &str) -> Fixture {
        Fixture {
            source: "test".to_owned(),
            plan: plan(run),
            parts: vec![SavedPart {
                label: "only".to_owned(),
                lines: vec![SavedLine {
                    row: Row::CurrentAccount {
                        account: Some(tug_testkit::AccountId::new("a")),
                    },
                    answers: vec![FakeAnswer::new(
                        &FakeReply::new(
                            Some(429),
                            vec![
                                ("retry-after".to_owned(), "60".to_owned()),
                                (format!("{UNIFIED}5h-status"), "rejected".to_owned()),
                                (format!("{UNIFIED}5h-utilization"), "1".to_owned()),
                                (format!("{UNIFIED}5h-reset"), "1800003600".to_owned()),
                                (format!("{UNIFIED}status"), "rejected".to_owned()),
                            ],
                        ),
                        1_800_000_000,
                    )],
                }],
                batches: Vec::new(),
            }],
        }
    }

    #[test]
    fn a_saved_fixture_loads_as_the_same_value() {
        let dir = tempfile::tempdir().unwrap();
        let saved = fixture("run-00-test");

        let path = saved.save(dir.path()).unwrap();
        let loaded = Fixture::load(dir.path(), saved.plan().run()).unwrap();

        assert_eq!(path, dir.path().join("run-00-test.json"));
        assert_eq!(loaded, saved);
        let answer = &loaded.parts()[0].lines()[0].answers()[0];
        assert_eq!(answer.retry_after(), Some(60));
        assert_eq!(answer.windows()[0].resets_in(), Some(3_600));
        assert_eq!(answer.overall(), Some("rejected"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn a_fixture_saved_for_another_run_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let saved = fixture("run-00-one").save(dir.path()).unwrap();
        std::fs::copy(&saved, dir.path().join("run-00-two.json")).unwrap();
        let two = RunName::new("run-00-two").unwrap();
        assert!(Fixture::load(dir.path(), &two).is_err());
    }

    #[test]
    fn a_difference_is_named_by_its_part_and_line() {
        let saved = fixture("run-00-test");
        let mut now = saved.clone();
        now.parts[0].lines[0].row = Row::CurrentAccount { account: None };
        let found = part_differences(&saved.parts[0], &now.parts[0]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("part `only`, line 1:"), "{found:?}");
    }

    #[test]
    fn an_iso_date_is_read_as_unix_seconds() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00.000Z").unwrap(), 0);
        assert_eq!(
            unix_seconds("2026-11-27T13:00:00.000Z").unwrap(),
            1_795_784_400
        );
        assert_eq!(unix_seconds("2000-02-29T23:59:59Z").unwrap(), 951_868_799);
        for bad in ["", "2026-11-27", "2026-11-27T13:00:00", "x-y-zTa:b:cZ"] {
            assert!(unix_seconds(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_name_that_could_mislead_is_refused() {
        for name in ["", "../x", "Run", "a/b", "a.json"] {
            assert!(RunName::new(name).is_err(), "{name}");
        }
        assert!(serde_json::from_str::<RunName>(r#""../escape""#).is_err());
    }
}
