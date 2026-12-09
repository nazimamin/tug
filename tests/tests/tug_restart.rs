//! End-to-end restart persistence test through the full Tug server and SQLite
//! store.
//!
//! Exercises saving live pool state to disk and restoring it across a real
//! server restart without waiting on simulated timers.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use tug_testkit::{AccountId, Clock};
use tug_tests::script::Step;
use tug_tests::tug::Tug;
use tug_tests::{Bench, Row, runs};

/// Verifies that restarting Tug preserves the current account in the store.
///
/// Replays run 5 with a restart after the second request: a plain 403 on
/// `soon` moves the pool to `mid`, and with the soonest-reset preference off
/// the pool stays on `mid` even though `soon` resets sooner. Because Tug
/// persists the current account across restarts, requests after the restart
/// remain on `mid`. See also `tests/tests/replay.rs`
/// (`a_restart_keeps_the_current_account_from_the_records`) for the domain-only
/// counterpart.
#[tokio::test]
async fn a_restart_keeps_the_current_account() {
    let plan = runs::run_05_soonest_weekly_reset().unwrap();
    let part = &plan.parts()[0];
    assert_eq!(part.label(), "preference-off");
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let bench = Bench::start_with_clock(part.bench_accounts(base), Clock::System)
        .await
        .unwrap();
    let mut script = part.script(base);
    // After the second request, which the 403 on `soon` resent to `mid`.
    let sent = |step: &Step| matches!(step, Step::Send(_));
    let second = script
        .iter()
        .enumerate()
        .filter(|(_, step)| sent(step))
        .nth(1)
        .map(|(at, _)| at)
        .unwrap();
    script.splice(
        second + 1..second + 1,
        [
            Step::ReadCurrentAccount,
            Step::Restart,
            Step::ReadCurrentAccount,
        ],
    );
    let mut tug = Tug::start(&part.config(&bench, base).unwrap())
        .await
        .unwrap();

    let table = tug.play(&bench, &script).await.unwrap();
    tug.stop().await.unwrap();

    print!("{table}");
    let currents: Vec<Option<&str>> = table
        .rows()
        .filter_map(|row| match row {
            Row::CurrentAccount { account } => Some(account.as_ref().map(AccountId::as_str)),
            Row::Request(_) => None,
        })
        .collect();
    assert_eq!(
        currents,
        [Some("mid"); 3],
        "the restart lost the current account"
    );
    let served: Vec<Option<&str>> = table
        .exchanges()
        .map(|row| row.account().map(AccountId::as_str))
        .collect();
    assert_eq!(
        served,
        [Some("soon"), Some("mid"), Some("mid"), Some("mid")],
        "{table}"
    );
}
