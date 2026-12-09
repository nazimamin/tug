//! Tests of the jobs together: each ends when the core stops.

use std::time::Duration;

use crate::testing::{SECOND, ask, bench, fresh, settle};

/// Tokio's guide to graceful shutdown: a stop ends the upkeep, the title
/// job and the watcher, each in the middle of its wait, with nothing left on
/// the tracker, so the stop waits for none of its limit. A title read under
/// way is a task of the tracker too.
#[tokio::test(start_paused = true)]
async fn each_job_ends_at_shutdown() {
    let bench = bench("", vec![fresh(1)]);
    drop(bench.open(ask(Some("7fc09547-5aee-43e7-ac7d-a48246fb367a"))));
    tokio::time::sleep(45 * SECOND).await;
    settle().await;
    let began = tokio::time::Instant::now();
    bench.core.shutdown(5 * SECOND).await;
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(bench.core.inner().tasks.is_empty());
}
