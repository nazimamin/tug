//! Pure-domain replay of saved [`Fixture`] tables through `tug-domain` alone.
//!
//! For each part of a [`Fixture`], the replay constructs the initial pool from
//! the plan's settings and seed (`start`), steps requests through the core
//! routing state machine on a deterministic clock (`flight`), and feeds back
//! each recorded upstream answer. Comparing output rows against the fixture
//! ([`Replay::first_difference`]) verifies that `tug-domain` reproduces every
//! routing decision without the proxy or network.
//!
//! Small in-module stand-ins cover the provider parsing and token refresh
//! boundaries (`provider` and `tokens`). When `tug-domain` dispatches a call
//! to an account that has no recorded answer at that step, the part halts and
//! records a [`Divergence`].
//!
//! # Timing assumptions
//!
//! - The synthetic clock starts at a fixed epoch and advances by 10 ms per
//!   upstream call (including token refreshes and delayed replies).
//! - Scripted waits advance to their target timestamp, and domain waits finish
//!   at their scheduled wake time.
//! - Fake-only mutations (`SetQuota`, `Answer`, `RevokeAccessToken`) are no-ops
//!   during replay because their effects already appear in recorded answers.
//!
//! ```no_run
//! # fn example() -> Result<(), tug_tests::Error> {
//! use tug_tests::{Fixture, RunName, replay::Replay};
//!
//! let run = RunName::new("run-01-rotation")?;
//! let fixture = Fixture::load(&Fixture::runs_dir(), &run)?;
//! let replay = Replay::of(&fixture)?;
//! if let Some(difference) = replay.first_difference(&fixture) {
//!     println!("{difference}");
//! }
//! # Ok(())
//! # }
//! ```

mod compare;
mod flight;
mod provider;
mod start;
mod tokens;

use std::collections::BTreeMap;

use tug_domain::{Current, Provider, Time};
use tug_testkit::AccountId as Named;

use crate::client::Ending;
use crate::error::Error;
use crate::fixture::{BatchBound, Fixture, SavedLine, SavedPart};
use crate::plan::{Action, Part};
use crate::script;
use crate::table::Row;

pub use compare::Difference;
use flight::{Flight, World};
use start::{Start, Store, at};
use tokens::Tokens;

// The settings a plan gives the domain, which Tug must read from the config
// the harness writes for it.
#[cfg(test)]
pub(crate) use start::{account_settings, settings as pool_settings};

/// The moment every replay starts at, in epoch seconds. Any moment would do:
/// every time in a plan is counted from it.
const START_SECONDS: i64 = 1_800_000_000;

/// The most steps the requests of one script step may take, so that two
/// requests that keep waking each other fail the replay instead of hanging
/// it.
const MOST_STEPS: usize = 100_000;

/// What the domain made of one run's table: for each part, the rows its
/// choices give, and the bounds of each batch sent at once.
#[derive(Debug, Clone, PartialEq)]
pub struct Replay {
    parts: Vec<PartReplay>,
}

impl Replay {
    /// Replays every part of `fixture` from a fresh domain pool.
    ///
    /// A part whose domain call differs from the recorded table halts at that
    /// call and exposes the mismatch via [`PartReplay::divergence`] rather than
    /// returning an `Err`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] when an input cannot be mapped into `tug-domain`
    /// (unknown model family, unsupported reply body, unmodeled next step, or
    /// malformed fixture line).
    pub fn of(fixture: &Fixture) -> Result<Replay, Error> {
        let saved = fixture.parts();
        let parts = fixture
            .plan()
            .parts()
            .iter()
            .enumerate()
            .map(|(index, part)| {
                let lines = saved.get(index).map_or(&[][..], SavedPart::lines);
                play(part, lines)
            })
            .collect::<Result<_, _>>()?;
        Ok(Replay { parts })
    }

    /// Returns the replayed results for each part in order.
    pub fn parts(&self) -> &[PartReplay] {
        &self.parts
    }

    /// Returns the first mismatch between this replay and `fixture`, or `None` if identical.
    pub fn first_difference(&self, fixture: &Fixture) -> Option<Difference> {
        compare::first(self, fixture)
    }
}

/// One part as the domain played it.
#[derive(Debug, Clone, PartialEq)]
pub struct PartReplay {
    label: String,
    rows: Vec<Row>,
    batches: Vec<BatchBound>,
    divergence: Option<Divergence>,
}

impl PartReplay {
    /// The part's name.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The rows, in the order of the script, up to the divergence if any.
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The bounds of each batch sent at once.
    pub fn batches(&self) -> &[BatchBound] {
        &self.batches
    }

    /// Where the domain parted, when it did.
    pub fn divergence(&self) -> Option<&Divergence> {
        self.divergence.as_ref()
    }
}

/// The call at which the domain sent a request where the recorded table did
/// not, so that the table holds no answer to feed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    request: usize,
    call: usize,
    expected: String,
    domain: String,
}

impl Divergence {
    /// The request's number in its part, from 1.
    pub fn request(&self) -> usize {
        self.request
    }

    /// The call of the request, from 1.
    pub fn call(&self) -> usize {
        self.call
    }

    /// What the recorded table did at that call, as a sentence.
    pub fn expected(&self) -> &str {
        &self.expected
    }

    /// What the domain did there, as a sentence.
    pub fn domain(&self) -> &str {
        &self.domain
    }
}

/// Why a part stops before its end: the domain diverged from the table, or
/// the replay could not go on.
#[derive(Debug)]
pub(crate) enum Halt {
    Diverged(Divergence),
    Failed(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Halt {
        Halt::Failed(error)
    }
}

/// Plays `part` from its start, feeding its requests the answers of `lines`.
fn play(part: &Part, lines: &[SavedLine]) -> Result<PartReplay, Error> {
    let mut player = Player::start(part, lines)?;
    for action in part.actions() {
        match player.act(action) {
            Ok(()) => {}
            Err(Halt::Diverged(divergence)) => {
                player.played.divergence = Some(divergence);
                break;
            }
            Err(Halt::Failed(error)) => return Err(error),
        }
    }
    Ok(player.played)
}

/// One part being played.
#[derive(Debug)]
struct Player<'f> {
    world: World,
    lines: &'f [SavedLine],
    played: PartReplay,
    /// The requests sent so far, which numbers the next one.
    requests: usize,
}

impl<'f> Player<'f> {
    /// `part` at its start: the pool opened from the seed at the start of the
    /// replay's clock.
    fn start(part: &Part, lines: &'f [SavedLine]) -> Result<Player<'f>, Error> {
        let t0 = Time::from_millis(START_SECONDS.saturating_mul(1000));
        let start = Start::of(part)?;
        let mut store = Store::seeded(part, &start, t0)?;
        let pool = store.open(&start, t0)?;
        let tokens = Tokens::of(part, &start, t0);
        let world = World {
            pool,
            clock: t0,
            t0,
            start,
            store,
            tokens,
            changed: false,
        };
        Ok(Player {
            world,
            lines,
            played: PartReplay {
                label: part.label().to_owned(),
                rows: Vec::new(),
                batches: Vec::new(),
                divergence: None,
            },
            requests: 0,
        })
    }

    /// Takes one step of the script.
    fn act(&mut self, action: &'f Action) -> Result<(), Halt> {
        match action {
            Action::Send(request) => self.send(std::slice::from_ref(request), false),
            Action::SendAtOnce(requests) => self.send(requests, true),
            Action::RefuseRefresh { account } => {
                let id = self.world.start.id(account).ok_or_else(|| Error::Script {
                    detail: format!("the part has no account `{account}`"),
                })?;
                self.world.tokens.refuse_next(id);
                Ok(())
            }
            Action::WaitUntil { at: offset } => {
                self.world.clock = self.world.clock.max(at(self.world.t0, *offset));
                Ok(())
            }
            Action::NoLaterThan { at: offset } => self.no_later_than(*offset),
            Action::Restart => self.restart(),
            Action::ReadCurrentAccount => self.read_current_account(),
            // What the fake is told to do shows in its recorded answers, and
            // the proxy learns nothing from it before a reply.
            Action::SetQuota { .. } | Action::Answer { .. } | Action::RevokeAccessToken { .. } => {
                Ok(())
            }
        }
    }

    /// The script says the run reached this point before `offset` seconds.
    /// On the replay's clock it always does, unless the replay itself is
    /// wrong about how long something took.
    fn no_later_than(&self, offset: i64) -> Result<(), Halt> {
        let deadline = at(self.world.t0, offset);
        if self.world.clock < deadline {
            return Ok(());
        }
        Err(Halt::from(Error::Script {
            detail: format!(
                "the replay's clock reached {} s, past the {offset} s the script allows here",
                (self.world.clock.as_millis() - self.world.t0.as_millis()) / 1000
            ),
        }))
    }

    /// A restart: the pool is built again from what the store holds, which
    /// is the seed and every record the pool emitted since. The clock and the
    /// tokens carry on, as the credentials file does.
    fn restart(&mut self) -> Result<(), Halt> {
        let world = &mut self.world;
        world.pool = world.store.open(&world.start, world.clock)?;
        Ok(())
    }

    /// Records the active Anthropic account without mutating pool state.
    fn read_current_account(&mut self) -> Result<(), Halt> {
        let account = match self.world.pool.current(Provider::Anthropic) {
            Current::None => None,
            Current::Auto(id) | Current::Chosen(id) => Some(Named::new(self.world.start.name(id)?)),
        };
        self.played.rows.push(Row::CurrentAccount { account });
        Ok(())
    }

    /// Sends `requests`, alone or at once, and plays them to their answers.
    /// A batch sent at once also gets its bounds.
    fn send(&mut self, requests: &'f [script::Request], batch: bool) -> Result<(), Halt> {
        let mut flights = Vec::with_capacity(requests.len());
        for asked in requests {
            self.requests += 1;
            let line = self.line(self.requests)?;
            flights.push(Flight::open(&mut self.world, self.requests, asked, line)?);
        }
        let most = fly(&mut self.world, &mut flights)?;
        let rows = flights
            .into_iter()
            .map(|flight| flight.into_row(self.world.t0))
            .collect::<Result<Vec<_>, _>>()?;
        if batch {
            let served = rows.iter().filter(|row| served(row)).count();
            let most = most
                .into_iter()
                .map(|(id, count)| Ok((self.world.start.name(id)?.to_owned(), count)))
                .collect::<Result<_, Error>>()?;
            let bound = BatchBound::new(requests.len(), served, most);
            self.played.batches.push(bound);
        }
        self.played.rows.extend(rows);
        Ok(())
    }

    /// The recorded line for request `number`.
    fn line(&self, number: usize) -> Result<&'f SavedLine, Error> {
        let line = self
            .lines
            .iter()
            .find(
                |line| matches!(line.row(), Row::Request(exchange) if exchange.number() == number),
            )
            .ok_or_else(|| Error::Script {
                detail: format!("the table has no line for request {number}"),
            })?;
        let calls = match line.row() {
            Row::Request(exchange) => exchange.calls().len(),
            Row::CurrentAccount { .. } => 0,
        };
        if calls != line.answers().len() {
            return Err(Error::Script {
                detail: format!(
                    "request {number} has {calls} calls and {} answers in the table",
                    line.answers().len()
                ),
            });
        }
        Ok(line)
    }
}

/// Whether a row is a request served whole: a 200 whose stream reached its
/// final event.
fn served(row: &Row) -> bool {
    match row {
        Row::Request(exchange) => {
            exchange.status() == 200 && exchange.ending() == Ending::MessageStop
        }
        Row::CurrentAccount { .. } => false,
    }
}

/// Advances `flights` on a shared deterministic clock until all complete.
///
/// The soonest-ready flight steps first (breaking ties by index). Whenever a
/// step mutates the pool, other flights waiting on pool changes wake at the
/// current clock time. Returns the peak concurrent requests waiting for
/// response headers per account.
fn fly(
    world: &mut World,
    flights: &mut [Flight<'_>],
) -> Result<BTreeMap<tug_domain::AccountId, usize>, Halt> {
    let mut most = BTreeMap::new();
    for _ in 0..MOST_STEPS {
        let Some(next) = soonest(flights) else {
            return Ok(most);
        };
        let Some(flight) = flights.get_mut(next) else {
            return Ok(most);
        };
        world.clock = world.clock.max(flight.ready().unwrap_or(world.clock));
        world.changed = false;
        flight.step(world)?;
        if world.changed {
            let others = flights
                .iter_mut()
                .enumerate()
                .filter(|(index, _)| *index != next);
            others.for_each(|(_, flight)| flight.wake(world.clock));
        }
        count_waiting(flights, &mut most);
    }
    Err(Halt::from(Error::Script {
        detail: format!("requests sent together took more than {MOST_STEPS} steps"),
    }))
}

/// The request that is ready soonest, the first in order on a tie.
fn soonest(flights: &[Flight<'_>]) -> Option<usize> {
    flights
        .iter()
        .enumerate()
        .filter_map(|(index, flight)| Some((flight.ready()?, index)))
        .min()
        .map(|(_, index)| index)
}

/// Raises `most` to the number of `flights` waiting for a head on each
/// account now.
fn count_waiting(flights: &[Flight<'_>], most: &mut BTreeMap<tug_domain::AccountId, usize>) {
    let mut now: BTreeMap<tug_domain::AccountId, usize> = BTreeMap::new();
    for account in flights.iter().filter_map(Flight::waiting_on) {
        *now.entry(account).or_default() += 1;
    }
    for (account, count) in now {
        let kept = most.entry(account).or_default();
        *kept = (*kept).max(count);
    }
}

#[cfg(test)]
mod tests {
    use tug_domain::{Account, CreditsHold, Entitlement, Health, Pool, Quota, advance};

    use super::*;
    use crate::plan::RunName;
    use crate::runs;

    /// Persisted fields reconstructed for each account across a restart.
    type SavedAccountState = (
        Quota,
        Health,
        Option<Entitlement>,
        Option<Time>,
        Vec<CreditsHold>,
    );

    /// Captures all persistable state of `pool` at `now`.
    fn saved(pool: &Pool, now: Time) -> (Vec<SavedAccountState>, Current) {
        let mut pool = pool.clone();
        let _ = advance(&mut pool, now);
        let accounts = pool
            .accounts()
            .iter()
            .map(|account: &Account| {
                (
                    account.quota().clone(),
                    account.health().clone(),
                    account.entitlement().cloned(),
                    account.billing_until(),
                    account.credits().to_vec(),
                )
            })
            .collect();
        (accounts, pool.current(Provider::Anthropic))
    }

    /// Verifies that rebuilding the pool from emitted persistence records after
    /// every step matches the live pool state across all twelve fixtures.
    #[test]
    fn a_restart_rebuilds_from_the_records_what_the_pool_holds() {
        for plan in runs::all().unwrap() {
            let run: &RunName = plan.run();
            let fixture = Fixture::load(&Fixture::runs_dir(), run).unwrap();
            let parts = fixture.plan().parts().iter().zip(fixture.parts());
            for (part, saved_part) in parts {
                let mut player = Player::start(part, saved_part.lines()).unwrap();
                for (step, action) in part.actions().iter().enumerate() {
                    match player.act(action) {
                        Ok(()) => {}
                        Err(Halt::Diverged(_)) => break,
                        Err(Halt::Failed(error)) => panic!("{error}"),
                    }
                    let world = &mut player.world;
                    let now = world.clock;
                    let rebuilt = world.store.clone().open(&world.start, now).unwrap();
                    assert_eq!(
                        saved(&rebuilt, now),
                        saved(&world.pool, now),
                        "{} part {} after step {}",
                        run.as_str(),
                        part.label(),
                        step + 1
                    );
                }
            }
        }
    }
}
