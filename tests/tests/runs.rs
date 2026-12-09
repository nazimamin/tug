//! Twelve scripted routing scenarios played through Tug in base-URL mode
//! (and rotation once more in MITM HTTP/2 mode), each verified against its
//! saved golden table under `fixtures/runs/`.
//!
//! Each test plays its plan from `tug_tests::runs` through Tug started in
//! this process, part by part, and asserts that Tug sends the expected calls,
//! returns the expected status/stream/error, and updates the current account
//! identically. Run 9 also checks storm-ramp concurrency bounds, and runs 3
//! and 7 verify real-time rate-limit wait and hold durations.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::time::Duration;

use tokio::sync::Semaphore;
use tug_tests::plan::Plan;
use tug_tests::tug::{Mode, play_plan_in};
use tug_tests::{Fixture, PartRecord, Protocol, Row, part_differences, runs};

/// Limits concurrent real-time scripted runs so parallel debug-mode startups
/// do not contend past tight `NoLaterThan` script deadlines.
static CONCURRENCY: Semaphore = Semaphore::const_new(2);

/// Plays `plan` through Tug in base-URL mode and prints each part's table.
async fn play(plan: &Plan) -> Vec<PartRecord> {
    play_in(plan, Mode::BaseUrl).await
}

/// Plays `plan` through Tug with every request sent in `mode`, and prints
/// each part's table.
async fn play_in(plan: &Plan, mode: Mode) -> Vec<PartRecord> {
    let _permit = CONCURRENCY.acquire().await.unwrap();
    let parts = play_plan_in(plan, mode).await.unwrap();
    for part in &parts {
        println!(
            "{} / {} through Tug, {mode:?}",
            plan.run().as_str(),
            part.label()
        );
        print!("{}", part.table());
        for batch in part.batches() {
            println!("     batch: {batch:?}");
        }
    }
    parts
}

/// Fails with every place where Tug's play of `plan` differs from its saved
/// golden table.
fn assert_matches_golden(plan: &Plan, parts: &[PartRecord]) {
    let saved = Fixture::load(&Fixture::runs_dir(), plan.run()).unwrap();
    assert_eq!(
        saved.plan(),
        plan,
        "{} changed since its golden table was recorded",
        plan.run().as_str()
    );
    // The same shape as the saved table: errors name a reset as seconds from
    // the part's start, and each batch is kept as its bounds.
    let played = Fixture::new(plan, parts).unwrap();
    let mut found = Vec::new();
    for (kept, tug) in saved.parts().iter().zip(played.parts()) {
        found.extend(part_differences(kept, tug));
    }
    assert!(
        found.is_empty(),
        "{} through Tug differs from saved golden table:\n{}",
        plan.run().as_str(),
        found.join("\n")
    );
}

/// How long request `number` of a part took, its stream read to the end.
fn elapsed(part: &PartRecord, number: usize) -> Duration {
    part.table()
        .lines()
        .iter()
        .find(|line| matches!(line.row(), Row::Request(x) if x.number() == number))
        .unwrap()
        .timing()
        .elapsed()
}

#[tokio::test]
async fn run_01_rotation() {
    let plan = runs::run_01_rotation().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

/// The rotation script through `HTTPS_PROXY`: each request opens a `CONNECT`
/// tunnel through Tug, does TLS trusting only the CA from `GET /v1/server`,
/// and speaks HTTP/2.
#[tokio::test]
async fn run_01_rotation_through_mitm_with_http2() {
    let plan = runs::run_01_rotation().unwrap();
    let parts = play_in(&plan, Mode::Mitm(Protocol::Http2)).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_02_quota_refusal() {
    let plan = runs::run_02_quota_refusal().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

/// The second request waits out `a`'s one-second pause, and the fleet-wide 429
/// reaches the client with the `retry-after` the fake gave.
#[tokio::test]
async fn run_03_per_minute_limit() {
    let plan = runs::run_03_per_minute_limit().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
    let waited = elapsed(&parts[0], 2);
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    let refused = &parts[1].table().lines()[0];
    assert_eq!(refused.timing().retry_after(), Some(300));
}

#[tokio::test]
async fn run_04_priority_tiers() {
    let plan = runs::run_04_priority_tiers().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_05_soonest_weekly_reset() {
    let plan = runs::run_05_soonest_weekly_reset().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_06_session_reset() {
    let plan = runs::run_06_session_reset().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

/// One recheck, a short hold, and a 429 when the hold runs out.
#[tokio::test]
async fn run_07_every_account_spent() {
    let plan = runs::run_07_every_account_spent().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
    let held = elapsed(&parts[0], 1);
    assert!(
        (Duration::from_secs(3)..Duration::from_secs(10)).contains(&held),
        "{held:?}"
    );
    let refused = &parts[1].table().lines()[0];
    let retry_after = refused.timing().retry_after().unwrap();
    assert!((3590..=3600).contains(&retry_after), "{retry_after}");
    assert!(refused.timing().elapsed() >= Duration::from_millis(1_900));
}

#[tokio::test]
async fn run_08_token_refresh() {
    let plan = runs::run_08_token_refresh().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

/// Verifies storm-ramp concurrency bounds across four concurrent requests.
#[tokio::test]
async fn run_09_storm_control() {
    let plan = runs::run_09_storm_control().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_10_thread_continue() {
    let plan = runs::run_10_thread_continue().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_11_advisor_eligibility() {
    let plan = runs::run_11_advisor_eligibility().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

#[tokio::test]
async fn run_12_stale_fable_reading() {
    let plan = runs::run_12_stale_fable_reading().unwrap();
    let parts = play(&plan).await;
    assert_matches_golden(&plan, &parts);
}

/// The saved table of `run`, and the same table with `alter` applied to its
/// JSON, as if Tug had played it so.
fn saved_and_altered(run: &str, alter: impl FnOnce(&mut serde_json::Value)) -> (Fixture, Fixture) {
    let name = tug_tests::RunName::new(run).unwrap();
    let saved = Fixture::load(&Fixture::runs_dir(), &name).unwrap();
    let mut value = serde_json::to_value(&saved).unwrap();
    alter(&mut value);
    (saved, serde_json::from_value(value).unwrap())
}

/// The comparison itself, against tables altered by hand, since one that
/// cannot fail proves nothing. A request sent to another account and a read
/// of the current account that names another are each reported at their
/// line, with both sides.
#[test]
fn the_comparison_reports_each_row_that_differs() {
    let (saved, altered) = saved_and_altered("run-01-rotation", |table| {
        let lines = &mut table["parts"][0]["lines"];
        assert_eq!(lines[7]["row"]["request"]["calls"][0]["account"], "c");
        lines[7]["row"]["request"]["calls"][0]["account"] = "b".into();
        lines[12]["row"]["current_account"]["account"] = "a".into();
    });
    let found = part_differences(&saved.parts()[0], &altered.parts()[0]);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(found[0].starts_with("part `pool-wide-threshold`, line 8:"));
    assert!(found[0].contains("Expected: #8 claude-opus-5 Plain 200 MessageStop c:200"));
    assert!(found[0].contains("Actual:   #8 claude-opus-5 Plain 200 MessageStop b:200"));
    assert!(found[1].contains("line 13:") && found[1].ends_with("Actual:   current a"));
}

/// A line too few and a batch with other bounds are reported, and a table
/// compared with itself has no difference.
#[test]
fn the_comparison_reports_a_missing_line_and_a_batch_and_nothing_else() {
    let (saved, altered) = saved_and_altered("run-09-storm-control", |table| {
        let part = &mut table["parts"][0];
        part["lines"].as_array_mut().unwrap().pop();
        part["batches"][0]["most_waiting_at_once"]["b"] = 2.into();
    });
    let found = part_differences(&saved.parts()[0], &altered.parts()[0]);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(found[0].contains("line 7:") && found[0].ends_with("Actual:   no line"));
    assert!(
        found[1].starts_with("part `ramp-of-one`, batches:"),
        "{}",
        found[1]
    );

    let (saved, same) = saved_and_altered("run-08-token-refresh", |_| {});
    for (kept, tug) in saved.parts().iter().zip(same.parts()) {
        assert_eq!(part_differences(kept, tug), Vec::<String>::new());
    }
}
