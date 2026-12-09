//! Response-header synchronization primitives: manual [`Gate`]s and fixed delays.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

/// Barrier that pauses scripted replies before their headers are sent.
///
/// Attach a gate to a rule with [`Rule::held_by`](crate::Rule::held_by). The
/// fake selects the reply as soon as the request arrives and pauses only the
/// response headers, allowing tests to overlap concurrent requests on the same
/// account and assert exact ordering instead of relying on timers.
///
/// Dropping the fake server cancels every connection, including replies still
/// waiting at an unopened gate.
///
/// ```no_run
/// # async fn example(fake: tug_testkit::FakeAnthropic, b: tug_testkit::AccountId) {
/// use std::time::Duration;
/// use tug_testkit::{Gate, Reply, Rule};
///
/// let gate = Gate::new();
/// for _ in 0..3 {
///     fake.script(Rule::for_account(&b, Reply::Text("ok".to_owned())).held_by(&gate));
/// }
/// // ... send three requests through the program under test ...
/// tokio::time::timeout(Duration::from_secs(10), gate.wait_until_held(3)).await.unwrap();
/// gate.open();
/// # }
/// ```
#[derive(Debug, Clone, Default)]
pub struct Gate {
    state: Arc<watch::Sender<GateState>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct GateState {
    open: bool,
    held: usize,
}

impl Gate {
    /// Creates a closed gate with no waiting replies.
    pub fn new() -> Gate {
        Gate::default()
    }

    /// Releases all replies waiting at this gate and lets future arrivals pass immediately.
    ///
    /// Calling `open` more than once has no effect.
    pub fn open(&self) {
        self.state.send_modify(|state| state.open = true);
    }

    /// Returns the number of replies currently waiting at this gate.
    pub fn held(&self) -> usize {
        self.state.borrow().held
    }

    /// Waits until at least `count` replies are simultaneously held at this gate.
    ///
    /// Wrap calls in a timeout because this future never resolves if fewer than
    /// `count` replies arrive.
    pub async fn wait_until_held(&self, count: usize) {
        let mut seen = self.state.subscribe();
        // The sender lives in `self`, so it cannot close while this waits,
        // and the wait ends only by its condition.
        let _ = seen.wait_for(|state| state.held >= count).await;
    }

    /// Waits at the gate until it opens, tracking this caller in `held` meanwhile.
    pub(crate) async fn pass(&self) {
        let mut seen = self.state.subscribe();
        self.state.send_modify(|state| state.held += 1);
        // Decrement on exit even if the connection task is aborted when the fake drops.
        let _guard = HeldGuard(self);
        let _ = seen.wait_for(|state| state.open).await;
    }
}

/// Decrements a gate's held count when dropped.
struct HeldGuard<'a>(&'a Gate);

impl Drop for HeldGuard<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .send_modify(|state| state.held = state.held.saturating_sub(1));
    }
}

/// What a reply waits for before its headers go out.
#[derive(Debug, Clone)]
pub(crate) enum Hold {
    /// A fixed pause.
    Delay(Duration),
    /// A gate the test opens.
    Gate(Gate),
}

impl Hold {
    pub(crate) async fn wait(&self) {
        match self {
            Hold::Delay(pause) => tokio::time::sleep(*pause).await,
            Hold::Gate(gate) => gate.pass().await,
        }
    }
}
