//! The twelve golden routing tables replayed directly through `tug-domain`.
//! Each test loads `fixtures/runs/<run>.json`, plays its plan through the
//! domain's pure functions with the recorded answers fed back, and asserts
//! that the domain's rows match the saved table.
//!
//! The last tests check the replay itself against a table altered by hand,
//! since a replay that cannot fail proves nothing.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use serde_json::Value;
use tug_tests::replay::{Difference, Replay};
use tug_tests::{Fixture, RunName};

/// The saved table of `run`.
fn fixture(run: &str) -> Fixture {
    Fixture::load(&Fixture::runs_dir(), &RunName::new(run).unwrap()).unwrap()
}

/// The saved table of `run`, changed by `alter` as JSON.
fn altered(run: &str, alter: impl FnOnce(&mut Value)) -> Fixture {
    let mut value = serde_json::to_value(fixture(run)).unwrap();
    alter(&mut value);
    serde_json::from_value(value).unwrap()
}

/// Replays `run` and fails with the first difference from the saved table.
fn assert_replays(run: &str) {
    let fixture = fixture(run);
    let replay = Replay::of(&fixture).unwrap();
    if let Some(difference) = replay.first_difference(&fixture) {
        panic!("the domain does not replay the recorded table:\n{difference}");
    }
}

#[test]
fn replay_run_01_rotation() {
    assert_replays("run-01-rotation");
}

#[test]
fn replay_run_02_quota_refusal() {
    assert_replays("run-02-quota-refusal");
}

#[test]
fn replay_run_03_per_minute_limit() {
    assert_replays("run-03-per-minute-limit");
}

#[test]
fn replay_run_04_priority_tiers() {
    assert_replays("run-04-priority-tiers");
}

#[test]
fn replay_run_05_soonest_weekly_reset() {
    assert_replays("run-05-soonest-weekly-reset");
}

#[test]
fn replay_run_06_session_reset() {
    assert_replays("run-06-session-reset");
}

#[test]
fn replay_run_07_every_account_spent() {
    assert_replays("run-07-every-account-spent");
}

#[test]
fn replay_run_08_token_refresh() {
    assert_replays("run-08-token-refresh");
}

/// Storm control is compared as bounds: how many of the four requests sent at
/// once waited for headers on the new account at the same moment, and that all
/// four were served. Their rows are compared too, since every one of them is
/// one call to `b` and holds no order.
#[test]
fn replay_run_09_storm_control() {
    assert_replays("run-09-storm-control");
}

#[test]
fn replay_run_10_thread_continue() {
    assert_replays("run-10-thread-continue");
}

#[test]
fn replay_run_11_advisor_eligibility() {
    assert_replays("run-11-advisor-eligibility");
}

#[test]
fn replay_run_12_stale_fable_reading() {
    assert_replays("run-12-stale-fable-reading");
}

/// A restart rebuilds the pool from the records the domain emitted. In run 5
/// a plain 403 on `soon` moved the pool to `mid`, and with the preference off
/// it stays there although `soon`'s weekly window resets sooner. A restart
/// after that keeps `mid` because Tug saves the current account, so a store
/// that lost it would send request 3 back to `soon`.
#[test]
fn a_restart_keeps_the_current_account_from_the_records() {
    let fixture = altered("run-05-soonest-weekly-reset", |table| {
        let actions = table["plan"]["parts"][0]["actions"].as_array_mut().unwrap();
        assert_eq!(actions[2]["send"]["model"], "claude-opus-5");
        actions.insert(3, "restart".into());
    });
    let replay = Replay::of(&fixture).unwrap();
    if let Some(difference) = replay.first_difference(&fixture) {
        panic!("{difference}");
    }
}

/// Run 1's request 8 is the first after `a` crosses its threshold and goes to
/// `c`. A table that says it went to `b` has no answer for the call the domain
/// makes to `c`, and the replay must report that divergence at request 8,
/// call 1.
#[test]
fn a_table_that_names_another_account_is_reported_at_that_request() {
    let fixture = altered("run-01-rotation", |table| {
        let line = &mut table["parts"][0]["lines"][7];
        assert_eq!(line["row"]["request"]["number"], 8);
        assert_eq!(line["row"]["request"]["calls"][0]["account"], "c");
        line["row"]["request"]["calls"][0]["account"] = "b".into();
    });
    let replay = Replay::of(&fixture).unwrap();
    let difference = replay.first_difference(&fixture).unwrap();
    let Difference::Diverged { divergence, .. } = &difference else {
        panic!("not a divergence: {difference}");
    };
    assert_eq!((divergence.request(), divergence.call()), (8, 1));
    assert!(divergence.expected().contains("`b`"), "{difference}");
    assert!(divergence.domain().contains("`c`"), "{difference}");
    let report = difference.to_string();
    assert!(report.contains("request 8, call 1"), "{report}");
}

/// A table whose last read of the current account names another account
/// differs at that line, though every request replays.
#[test]
fn a_table_that_names_another_current_account_differs_at_that_line() {
    let fixture = altered("run-01-rotation", |table| {
        let line = &mut table["parts"][0]["lines"][12];
        assert_eq!(line["row"]["current_account"]["account"], "c");
        line["row"]["current_account"]["account"] = "a".into();
    });
    let replay = Replay::of(&fixture).unwrap();
    let difference = replay.first_difference(&fixture).unwrap();
    assert!(
        matches!(difference, Difference::Line { line: 13, .. }),
        "{difference}"
    );
    assert!(difference.to_string().contains("current account c"));
}
