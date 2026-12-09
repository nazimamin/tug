//! Driver trait ([`Proxy`]) and runner ([`play`]) for proxy-managed script steps.
//!
//! Abstracts obtaining a client [`Route`], restarting a proxy on its persisted
//! state, and querying its currently active account so one script runner can
//! drive both in-process [`Tug`](crate::tug::Tug) and compiled-binary test
//! harnesses.

use tug_testkit::AccountId;

use crate::bench::Bench;
use crate::client::Route;
use crate::error::Error;
use crate::script::{Pause, Run, Step};
use crate::table::Table;

/// Proxy under test that can execute script-driven restarts and account reads.
///
/// Implementers provide:
///
/// - [`Proxy::route`]: current client route, queried again after every restart
///   because the proxy may bind a new ephemeral port.
/// - [`Proxy::restart`]: graceful stop followed by restart on the same config
///   and state directory.
/// - [`Proxy::current_account`]: active account name reported by the proxy, or
///   `None` when unassigned.
#[expect(
    async_fn_in_trait,
    reason = "the harness awaits a proxy's steps on the test's own task and never spawns them, \
              so no caller needs their futures to be Send"
)]
pub trait Proxy {
    /// How a client reaches the proxy now.
    fn route(&self) -> Route;

    /// Stops the proxy as by hand and starts it again on the same files.
    async fn restart(&mut self) -> Result<(), Error>;

    /// The account the proxy names as its current one.
    async fn current_account(&self) -> Result<Option<AccountId>, Error>;
}

/// Plays `script` from start to end through `proxy`, which forwards to
/// `bench`, taking each [`Pause::Restart`] and [`Pause::ReadCurrentAccount`]
/// to the proxy.
pub async fn play<P: Proxy>(proxy: &mut P, bench: &Bench, script: &[Step]) -> Result<Table, Error> {
    let mut run = Run::new(script);
    loop {
        match run.play(&proxy.route(), bench).await? {
            Pause::Finished => return Ok(run.into_table()),
            Pause::Restart => proxy.restart().await?,
            Pause::ReadCurrentAccount => {
                run.record_current_account(proxy.current_account().await?);
            }
        }
    }
}
