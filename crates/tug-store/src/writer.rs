//! Background writer thread owning `state.db`, `credentials.json`, and `callback.json`.
//!
//! Batched writes enter a bounded queue and flush once per second or on burst
//! threshold. Acknowledged writes run ahead of later batches, and acknowledged
//! record writes flush preceding batched records first so older batched updates
//! cannot overwrite newly committed state.
//!
//! Callers hold the queue mutex only to push, and the writer holds it only to
//! dequeue, never across disk I/O.

use std::collections::VecDeque;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tug_domain::{AccountId, NoticeState, Record, SessionId, Time};

use crate::callback::{CallbackFile, CallbackToken};
use crate::credentials::{Credential, CredentialsFile};
use crate::database::{Batched, Database};
use crate::error::Error;
use crate::launch::{Launch, LaunchId};
use crate::lock::FolderLock;
use crate::store::Status;

/// How many batched records may wait. One more is dropped and counted. At
/// tens of requests a second and a few records each, this is about a minute
/// of records, so it fills only when the disk has stalled.
pub(crate) const QUEUE_CAPACITY: usize = 4096;
/// How often the waiting batched records are written.
const BATCH_EVERY: Duration = Duration::from_secs(1);
/// Consecutive quiet [`BATCH_EVERY`] ticks (3 to 4 seconds with no queued
/// writes) before running a passive WAL checkpoint, trimming SQLite's page
/// cache, shrinking empty queues, and invoking `on_idle`.
///
/// Delays idle maintenance so active streaming bursts never contend with a
/// mid-stream checkpoint while memory reclaim still completes within seconds
/// after traffic stops.
const IDLE_QUIET_TICKS: u8 = 3;
/// How many waiting batched records start a batch before its second is up.
const BATCH_COUNT: usize = 256;
/// How many acknowledged writes may wait. They come at the speed of a person
/// typing, one at a time from the core, so this is reached only when the
/// disk has stalled, and one more is refused with [`Error::Busy`].
const JOB_CAPACITY: usize = 64;

/// One-shot callback invoked when an acknowledged write finishes.
///
/// Guaranteed to run exactly once: if dropped uncalled because the writer
/// stopped or panicked, [`Drop`] delivers [`Error::Stopped`].
pub(crate) struct AckCallback(Option<Call>);

type Call = Box<dyn FnOnce(Result<(), Error>) + Send>;

/// Optional pre-commit predicate evaluated on the writer thread immediately
/// before starting disk I/O. Returning `false` aborts with [`Error::Cancelled`].
pub(crate) type PreCommitGate = Box<dyn FnOnce() -> bool + Send>;

impl AckCallback {
    pub(crate) fn new(call: impl FnOnce(Result<(), Error>) + Send + 'static) -> AckCallback {
        AckCallback(Some(Box::new(call)))
    }

    fn resolve(mut self, result: Result<(), Error>) {
        if let Some(call) = self.0.take() {
            call(result);
        }
    }
}

impl Drop for AckCallback {
    fn drop(&mut self) {
        if let Some(call) = self.0.take() {
            call(Err(Error::Stopped));
        }
    }
}

/// An acknowledged disk write executed by the background writer thread.
pub(crate) enum WriteJob {
    Records(Vec<Record>),
    AdviceNotice(SessionId, NoticeState, Time),
    Register(Launch),
    RegisterWithRules(Launch, Vec<Record>),
    End(LaunchId, Time),
    EndWithRules(LaunchId, Time, Vec<Record>),
    Replace(AccountId, Credential),
    Remove(AccountId),
    CallbackToken(Option<CallbackToken>),
}

struct QueuedJob {
    work: WriteJob,
    before: Option<PreCommitGate>,
    done: AckCallback,
}

impl QueuedJob {
    /// Returns `true` when this job mutates domain record rows that preceding
    /// batched records must flush before so older batches cannot overwrite it.
    fn writes_records(&self) -> bool {
        match &self.work {
            WriteJob::Records(_) => true,
            WriteJob::RegisterWithRules(_, records) | WriteJob::EndWithRules(_, _, records) => {
                !records.is_empty()
            }
            WriteJob::AdviceNotice(..)
            | WriteJob::Register(_)
            | WriteJob::End(..)
            | WriteJob::Replace(..)
            | WriteJob::Remove(_)
            | WriteJob::CallbackToken(_) => false,
        }
    }
}

#[derive(Default)]
struct Queues {
    batched: VecDeque<Batched>,
    /// Recycled empty buffer swapped in on each flush to avoid steady-state reallocations.
    spare: VecDeque<Batched>,
    jobs: VecDeque<QueuedJob>,
    /// Set when the handle drops so the writer flushes remaining work and exits.
    stopping: bool,
    /// Set once the writer exits so late submissions fail immediately.
    closed: bool,
}

/// What the handle and the thread share.
#[derive(Default)]
pub(crate) struct Shared {
    queues: Mutex<Queues>,
    wake: Condvar,
    dropped: AtomicU64,
    failed: AtomicU64,
    error: Mutex<Option<Arc<Error>>>,
}

/// What the thread owns. Fields drop in order, so the database is closed
/// and the credentials file let go before the folder's lock is.
pub(crate) struct Writer {
    pub(crate) database: Database,
    pub(crate) credentials: CredentialsFile,
    pub(crate) callback: CallbackFile,
    /// Never read: the folder stays locked for as long as it lives.
    pub(crate) _lock: FolderLock,
}

/// Starts the thread that writes for `shared`, running `hooks` on the writer
/// thread at start and when writes settle into a quiet idle tick.
pub(crate) fn spawn(
    shared: Arc<Shared>,
    writer: Writer,
    hooks: crate::store::WriterHooks,
) -> Result<JoinHandle<()>, Error> {
    thread::Builder::new()
        .name("tug-store".to_owned())
        .spawn(move || {
            let crate::store::WriterHooks { on_start, on_idle } = hooks;
            if let Some(init) = on_start {
                init();
            }
            run(&shared, writer, on_idle.as_deref());
        })
        .map_err(Error::Spawn)
}

fn run(shared: &Shared, mut writer: Writer, on_idle: Option<&(dyn Fn() + Send)>) {
    let _closing = CloseOnDrop(shared);
    let mut due = Instant::now() + BATCH_EVERY;
    let mut needs_idle_trim = false;
    let mut quiet_ticks: u8 = 0;
    loop {
        let taken = shared.take(due);
        let had_jobs = !taken.jobs.is_empty();
        let (records, others): (Vec<QueuedJob>, Vec<QueuedJob>) =
            taken.jobs.into_iter().partition(QueuedJob::writes_records);
        for job in others {
            writer.handle(job);
        }
        if let Some(mut batch) = taken.batch {
            let had_items = !batch.is_empty();
            if had_items {
                let written = writer.batch(batch.make_contiguous());
                shared.batch_written(batch.len(), written);
                batch.clear();
                needs_idle_trim = true;
                quiet_ticks = 0;
            }
            shared.recycle(batch);
            if !had_items && !had_jobs && needs_idle_trim && shared.is_idle() {
                quiet_ticks = quiet_ticks.saturating_add(1);
                if quiet_ticks >= IDLE_QUIET_TICKS {
                    writer.database.checkpoint_passive();
                    writer.database.shrink_memory();
                    shared.shrink_idle();
                    if let Some(idle) = on_idle {
                        idle();
                    }
                    needs_idle_trim = false;
                    quiet_ticks = 0;
                }
            }
            due = Instant::now() + BATCH_EVERY;
        }
        for job in records {
            writer.handle(job);
        }
        if had_jobs {
            needs_idle_trim = true;
            quiet_ticks = 0;
        }
        if taken.stop {
            writer.database.checkpoint_truncate();
            return;
        }
    }
}

impl Writer {
    fn handle(&mut self, job: QueuedJob) {
        let QueuedJob { work, before, done } = job;
        if let Some(before) = before
            && !before()
        {
            done.resolve(Err(Error::Cancelled));
            return;
        }
        let result = match work {
            WriteJob::Records(records) => self.database.write_records(&records),
            WriteJob::AdviceNotice(session, state, now) => {
                self.database.write_advice_notice(&session, &state, now)
            }
            WriteJob::Register(launch) => self.database.register_launch(&launch),
            WriteJob::RegisterWithRules(launch, records) => {
                self.database.register_launch_with_rules(&launch, &records)
            }
            WriteJob::End(launch, at) => self.database.end_launch(launch, at),
            WriteJob::EndWithRules(launch, at, records) => {
                self.database.end_launch_with_rules(launch, at, &records)
            }
            WriteJob::Replace(account, credential) => self.credentials.replace(account, credential),
            WriteJob::Remove(account) => self.credentials.remove(account),
            WriteJob::CallbackToken(token) => self.callback.save(token),
        };
        done.resolve(result);
    }

    /// Writes `batch` in one transaction, retrying once on transient failure.
    fn batch(&mut self, batch: &[Batched]) -> Result<(), Error> {
        self.database
            .write_batch(batch)
            .or_else(|_| self.database.write_batch(batch))
    }
}

struct WorkBatch {
    jobs: VecDeque<QueuedJob>,
    batch: Option<VecDeque<Batched>>,
    stop: bool,
}

impl Shared {
    fn queues(&self) -> MutexGuard<'_, Queues> {
        // The queues are whole after every push and take, so a panic that
        // poisoned the lock left nothing half done.
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn error(&self) -> MutexGuard<'_, Option<Arc<Error>>> {
        self.error.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a batched item, or drops and counts it when the queue is full.
    /// It waits for nothing but the queues' lock, which no one holds for
    /// longer than a push or a swap.
    pub(crate) fn send(&self, item: Batched) {
        let mut queues = self.queues();
        if queues.closed {
            drop(queues);
            self.failed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if queues.batched.len() >= QUEUE_CAPACITY {
            drop(queues);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        queues.batched.push_back(item);
        let batch_ready = queues.batched.len() == BATCH_COUNT;
        drop(queues);
        if batch_ready {
            self.wake.notify_one();
        }
    }

    pub(crate) fn submit(&self, work: WriteJob, before: Option<PreCommitGate>, done: AckCallback) {
        let mut queues = self.queues();
        let refusal = if queues.closed {
            Error::Stopped
        } else if queues.jobs.len() >= JOB_CAPACITY {
            Error::Busy
        } else {
            queues.jobs.push_back(QueuedJob { work, before, done });
            drop(queues);
            self.wake.notify_one();
            return;
        };
        drop(queues);
        done.resolve(Err(refusal));
    }

    /// Asks the thread to write what is queued and stop.
    pub(crate) fn stop(&self) {
        self.queues().stopping = true;
        self.wake.notify_one();
    }

    pub(crate) fn status(&self) -> Status {
        Status {
            dropped: self.dropped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            error: self.error().clone(),
        }
    }

    /// Waits until an acknowledged job is queued or a batch is due, then dequeues work.
    fn take(&self, due: Instant) -> WorkBatch {
        let mut queues = self.queues();
        loop {
            let now = Instant::now();
            let batch_due = queues.stopping
                || now >= due
                || queues.batched.len() >= BATCH_COUNT
                || queues.jobs.iter().any(QueuedJob::writes_records);
            if batch_due || !queues.jobs.is_empty() {
                let batch = batch_due.then(|| {
                    let spare = mem::take(&mut queues.spare);
                    mem::replace(&mut queues.batched, spare)
                });
                return WorkBatch {
                    jobs: mem::take(&mut queues.jobs),
                    batch,
                    stop: queues.stopping,
                };
            }
            queues = self
                .wake
                .wait_timeout(queues, due - now)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
        }
    }

    /// Whether both queues are currently empty (so the writer is settling into
    /// idle and can ask SQLite to release spare page-cache memory).
    fn is_idle(&self) -> bool {
        let queues = self.queues();
        queues.batched.is_empty() && queues.jobs.is_empty()
    }

    /// Releases empty queue buffers after a burst settles into idle so
    /// high-water `VecDeque` capacity is returned to the allocator at rest.
    fn shrink_idle(&self) {
        let mut queues = self.queues();
        if queues.batched.is_empty() {
            queues.batched.shrink_to_fit();
        }
        if queues.spare.is_empty() {
            queues.spare.shrink_to_fit();
        }
        if queues.jobs.is_empty() {
            queues.jobs.shrink_to_fit();
        }
    }

    /// Keeps `emptied`, the queue of a batch that was written, as the next
    /// one to take the place of the queue the thread takes, capped at
    /// `BATCH_COUNT * 2` so burst high-water marks are not retained at rest.
    fn recycle(&self, mut emptied: VecDeque<Batched>) {
        if emptied.capacity() > BATCH_COUNT * 2 {
            emptied.shrink_to(BATCH_COUNT);
        }
        let mut queues = self.queues();
        if queues.spare.capacity() > BATCH_COUNT * 2 {
            queues.spare.shrink_to(BATCH_COUNT);
        }
        if emptied.capacity() > queues.spare.capacity() {
            queues.spare = emptied;
        }
    }

    /// Notes how a batch of `count` records went. A failed one is dropped
    /// and counted, and its error kept until a later batch succeeds.
    fn batch_written(&self, count: usize, written: Result<(), Error>) {
        let mut error = self.error();
        match written {
            Ok(()) => *error = None,
            Err(failure) => {
                let count = u64::try_from(count).unwrap_or(u64::MAX);
                self.failed.fetch_add(count, Ordering::Relaxed);
                *error = Some(Arc::new(failure));
            }
        }
    }
}

/// Guard that marks the queues closed when the writer thread exits or unwinds,
/// notifying every pending acknowledged callback with [`Error::Stopped`].
struct CloseOnDrop<'a>(&'a Shared);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        let shared = self.0;
        let (jobs, lost) = {
            let mut queues = shared.queues();
            queues.closed = true;
            let lost = mem::take(&mut queues.batched).len();
            (mem::take(&mut queues.jobs), lost)
        };
        let lost = u64::try_from(lost).unwrap_or(u64::MAX);
        shared.failed.fetch_add(lost, Ordering::Relaxed);
        for job in jobs {
            job.done.resolve(Err(Error::Stopped));
        }
        if thread::panicking() {
            *shared.error() = Some(Arc::new(Error::Stopped));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_queue_stays_compact_and_releases_empty_capacity_on_idle() {
        assert!(
            mem::size_of::<Batched>() <= 288,
            "Batched grew to {} bytes; box large variants so burst queues stay compact",
            mem::size_of::<Batched>()
        );
        assert!(
            mem::size_of::<tug_domain::Quota>() <= 304,
            "Quota grew to {} bytes; box optional sub-structs so Account and Record stay compact",
            mem::size_of::<tug_domain::Quota>()
        );
        let shared = Shared::default();
        {
            let mut queues = shared.queues();
            queues.batched.reserve(512);
            queues.spare.reserve(512);
            queues.jobs.reserve(32);
            assert!(queues.batched.capacity() >= 512);
            assert!(queues.spare.capacity() >= 512);
        }
        shared.shrink_idle();
        let queues = shared.queues();
        assert_eq!(queues.batched.capacity(), 0);
        assert_eq!(queues.spare.capacity(), 0);
        assert_eq!(queues.jobs.capacity(), 0);
    }
}
