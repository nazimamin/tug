//! Thread-safe handle to an open Tug state directory and its background writer.

use std::fmt;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use tug_domain::{
    AccountId, AffinitySnapshot, BurnRateSlot, NoticeState, OutsideSpendSlot, QuotaSample, Record,
    SessionId, Time,
};

use crate::body::Body;
use crate::callback::{CallbackFile, CallbackToken};
use crate::credentials::{Credential, CredentialsFile};
use crate::database::{Batched, Database};
use crate::error::Error;
use crate::history::{DecisionEntry, PruneCutoff, SessionEntry, UsageEntry};
use crate::launch::{Launch, LaunchId};
use crate::lock::FolderLock;
use crate::reader::StoreReader;
use crate::snapshot::Snapshot;
use crate::writer::{self, AckCallback, Shared, WriteJob, Writer};

/// The folder's mode when the store creates it: the owner's alone.
const FOLDER_MODE: u32 = 0o700;

/// Thread-safe handle to an open Tug state directory.
///
/// One dedicated background thread performs all SQLite and file writes so
/// callers never block on disk I/O:
///
/// - **Batched writes** (`send*`) enter a bounded queue (up to
///   [`Store::QUEUE_CAPACITY`] items) and flush roughly once per second.
/// - **Acknowledged writes** (`save*`, launch lifecycle, credential, and
///   sync-token updates) run ahead of later batches, flush preceding batched
///   records when mutating shared state, and report completion via callback.
///
/// # Shutdown
///
/// Dropping a `Store` flushes all queued writes, runs a truncating WAL
/// checkpoint, joins the background writer thread, and releases the folder
/// lock. Because `Drop` waits on the final disk sync, async callers should
/// drop `Store` off async executor threads.
pub struct Store {
    shared: Arc<Shared>,
    writer: Option<JoinHandle<()>>,
    db_path: PathBuf,
}

/// Callback that computes an estimated integer microdollar (`1e-6` USD) cost
/// for one historical `usage_ledger` row `(model, input, output, cache_read,
/// cache_write)`, or `None` when the model has no price.
pub type PriceTokensFn = fn(&str, u64, u64, u64, u64) -> Option<u64>;

/// Optional lifecycle hooks invoked on `tug-store`'s background writer thread.
#[derive(Default)]
pub struct WriterHooks {
    /// Called once on the writer thread before it processes any writes.
    pub on_start: Option<Box<dyn FnOnce() + Send>>,
    /// Called on the writer thread after a batch or write settles into a quiet
    /// idle tick and SQLite trims its page cache.
    pub on_idle: Option<Box<dyn Fn() + Send>>,
}

impl fmt::Debug for WriterHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriterHooks")
            .field("on_start", &self.on_start.is_some())
            .field("on_idle", &self.on_idle.is_some())
            .finish()
    }
}

impl Store {
    /// Maximum number of batched items held in memory before new ones are
    /// dropped and counted in [`Status::dropped`].
    pub const QUEUE_CAPACITY: usize = writer::QUEUE_CAPACITY;

    /// Opens the state directory `dir`, creating it with mode `0700` if absent,
    /// and returns its loaded [`Snapshot`] alongside a live [`Store`] handle.
    ///
    /// Opening acquires the exclusive folder lock, loads `credentials.json`
    /// and `callback.json`, opens and migrates `state.db`, reads the initial
    /// snapshot, and spawns the background writer thread.
    ///
    /// # Errors
    ///
    /// - [`Error::Locked`] if another process or handle holds the folder lock.
    /// - [`Error::NewerDatabase`] or [`Error::NewerCredentials`] if a newer
    ///   version of Tug wrote the on-disk files (files are left untouched).
    /// - [`Error::Corrupt`] or [`Error::CredentialsUnreadable`] if persisted
    ///   data fails validation or parsing.
    /// - [`Error::File`], [`Error::Database`], or [`Error::Spawn`] on I/O,
    ///   SQLite, or thread-creation failure.
    pub fn open(dir: &Path) -> Result<(Snapshot, Store), Error> {
        Self::open_with_hooks(dir, WriterHooks::default())
    }

    /// Opens the state directory like [`Store::open`], additionally installing
    /// [`WriterHooks`] on the background writer thread.
    ///
    /// Useful for allocator arena pinning on thread start and cache purging
    /// once writes settle into idle.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Store::open`].
    pub fn open_with_hooks(dir: &Path, hooks: WriterHooks) -> Result<(Snapshot, Store), Error> {
        let (snapshot, store, _) = Self::open_with_hooks_and_pricing(dir, hooks, None)?;
        Ok((snapshot, store))
    }

    /// Opens the state directory like [`Store::open_with_hooks`], additionally
    /// backfilling `cost_micro` on historical `usage_ledger` rows whose model
    /// now has a price under `price_tokens`.
    ///
    /// Returns `(snapshot, store, backfilled_rows)`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Store::open`].
    pub fn open_with_hooks_and_pricing(
        dir: &Path,
        hooks: WriterHooks,
        price_tokens: Option<PriceTokensFn>,
    ) -> Result<(Snapshot, Store, usize), Error> {
        DirBuilder::new()
            .recursive(true)
            .mode(FOLDER_MODE)
            .create(dir)
            .map_err(|source| Error::File {
                path: dir.to_owned(),
                source,
            })?;
        let lock = FolderLock::take(dir)?;
        let credentials = CredentialsFile::open(dir)?;
        let callback = CallbackFile::open(dir)?;
        let mut database = Database::open(dir)?;
        let backfilled = match price_tokens {
            Some(price) => database.backfill_usage_costs(price)?,
            None => 0,
        };
        let db_path = database.path().to_owned();
        let kept = database.load_state()?;
        let snapshot = Snapshot::new(
            kept.accounts,
            kept.standings,
            kept.launches,
            kept.rules,
            kept.sessions,
            credentials.entries().clone(),
            kept.burn_rates,
            kept.outside_spend,
            kept.quota_series,
            kept.conc_caps,
            kept.session_affinity,
            kept.advice_notices,
            callback.token(),
            kept.client_usage,
            kept.credit_ledgers,
        );
        let shared = Arc::new(Shared::default());
        let writer = writer::spawn(
            Arc::clone(&shared),
            Writer {
                database,
                credentials,
                callback,
                _lock: lock,
            },
            hooks,
        )?;
        let store = Store {
            shared,
            writer: Some(writer),
            db_path,
        };
        Ok((snapshot, store, backfilled))
    }

    /// Opens a read-only [`StoreReader`] bound to the same `state.db` in WAL
    /// mode (`PRAGMA query_only = ON`, 2-second busy timeout).
    ///
    /// Callers must drop every `StoreReader` before dropping this [`Store`] so
    /// the closing truncating WAL checkpoint succeeds cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite cannot open the file read-only.
    pub fn reader(&self) -> Result<StoreReader, Error> {
        StoreReader::open(&self.db_path)
    }

    /// Enqueues `record` for the next periodic batch without blocking.
    ///
    /// If the queue is full, the record is dropped and counted in
    /// [`Status::dropped`]. A crash loses at most the in-flight batch and
    /// queued items. Use [`Store::save`] for changes that must be acknowledged
    /// on disk before proceeding.
    pub fn send(&self, record: Record) {
        self.shared.send(Batched::Record(Box::new(record)));
    }

    /// Queues a session metadata upsert for the next batch.
    pub fn send_session(&self, entry: SessionEntry) {
        self.shared.send(Batched::Session(entry));
    }

    /// Queues a decision trail row for the next batch.
    pub fn send_decision(&self, entry: DecisionEntry) {
        self.shared.send(Batched::Decision(entry));
    }

    /// Queues a usage ledger row for the next batch.
    pub fn send_usage(&self, entry: UsageEntry) {
        self.shared.send(Batched::Usage(entry));
    }

    /// Queues a retention pruning pass and passive WAL checkpoint for the next
    /// batch.
    pub fn send_prune(&self, cutoff: PruneCutoff) {
        self.shared.send(Batched::Prune(cutoff));
    }

    /// Queues a burn-rate learner slot upsert for the next batch.
    pub fn send_burn_rate(&self, account: AccountId, bucket: String, slot: BurnRateSlot) {
        self.shared.send(Batched::BurnRate {
            account,
            bucket,
            slot,
        });
    }

    /// Queues an outside-spend slot upsert for the next batch.
    pub fn send_outside_spend(&self, account: AccountId, bucket: String, slot: OutsideSpendSlot) {
        self.shared.send(Batched::OutsideSpend {
            account,
            bucket,
            slot,
        });
    }

    /// Queues a 15-minute quota series sample upsert for the next batch.
    pub fn send_quota_sample(&self, account: AccountId, sample: QuotaSample) {
        self.shared.send(Batched::QuotaSample { account, sample });
    }

    /// Queues a quota series age + cap prune for the next batch.
    pub fn send_prune_series(&self, min_at: Time, max_at: Time) {
        self.shared.send(Batched::PruneSeries { min_at, max_at });
    }

    /// Queues a concurrency-cap upsert for the next batch.
    pub fn send_concurrency_cap(&self, account: AccountId, cap: f64) {
        self.shared.send(Batched::ConcCap { account, cap });
    }

    /// Queues a session-affinity snapshot upsert (or deletion when `None`) for
    /// the next batch.
    pub fn send_session_affinity(&self, snapshot: Option<AffinitySnapshot>) {
        self.shared
            .send(Batched::SessionAffinity(snapshot.map(Box::new)));
    }

    /// Queues a client/dimension sliding-usage state upsert (or deletion when
    /// `None`) for the next batch.
    pub fn send_client_usage(&self, body: Option<Body>) {
        self.shared.send(Batched::ClientUsage(body.map(Box::new)));
    }

    /// Queues a per-account local prepaid credit ledger upsert (or deletion
    /// when `None`) for the next batch.
    pub fn send_credit_ledger(&self, account: AccountId, body: Option<Body>) {
        self.shared.send(Batched::CreditLedger {
            account,
            body: body.map(Box::new),
        });
    }

    /// Writes `records` atomically in a single synced transaction and invokes
    /// `done` on the writer thread once the commit is durable or fails.
    ///
    /// Preceding batched records are flushed first so older batched updates
    /// cannot overwrite these records. Later batched items wait until this
    /// write completes.
    ///
    /// Using a completion closure lets callers bridge into any async channel
    /// (such as a Tokio oneshot) without pulling an async runtime into
    /// `tug-store`. `done` is called exactly once and must not panic (a panic
    /// terminates the writer thread, causing subsequent writes to receive
    /// [`Error::Stopped`]). If too many acknowledged writes are already queued,
    /// `done` receives [`Error::Busy`] immediately.
    pub fn save(
        &self,
        records: Vec<Record>,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared
            .submit(WriteJob::Records(records), None, AckCallback::new(done));
    }

    /// Saves `records` like [`Store::save`], gated by `before` on the writer thread.
    ///
    /// Immediately before beginning the SQLite transaction, the writer calls
    /// `before` once. If it returns `false`, nothing is written and `done`
    /// receives [`Error::Cancelled`].
    pub fn save_if(
        &self,
        records: Vec<Record>,
        before: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::Records(records),
            Some(Box::new(before)),
            AckCallback::new(done),
        );
    }

    /// Persists one session's Stop-hook once-only notice state in an
    /// acknowledged transaction before `tug hook stop` replies.
    pub fn save_advice_notice(
        &self,
        session: SessionId,
        state: NoticeState,
        now: Time,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::AdviceNotice(session, state, now),
            None,
            AckCallback::new(done),
        );
    }

    /// Registers `launch` in an acknowledged transaction and invokes `done`.
    ///
    /// Delivers [`Error::LaunchExists`] if a launch with the same ID is
    /// already registered.
    pub fn register_launch(
        &self,
        launch: Launch,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared
            .submit(WriteJob::Register(launch), None, AckCallback::new(done));
    }

    /// Registers `launch` like [`Store::register_launch`], gated by `before`
    /// as in [`Store::save_if`].
    pub fn register_launch_if(
        &self,
        launch: Launch,
        before: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::Register(launch),
            Some(Box::new(before)),
            AckCallback::new(done),
        );
    }

    /// Atomically registers `launch` and writes `records` in a single SQLite
    /// transaction.
    pub fn register_launch_with_rules(
        &self,
        launch: Launch,
        records: Vec<Record>,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::RegisterWithRules(launch, records),
            None,
            AckCallback::new(done),
        );
    }

    /// Atomically registers `launch` and writes `records` like
    /// [`Store::register_launch_with_rules`], gated by `before`.
    pub fn register_launch_with_rules_if(
        &self,
        launch: Launch,
        records: Vec<Record>,
        before: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::RegisterWithRules(launch, records),
            Some(Box::new(before)),
            AckCallback::new(done),
        );
    }

    /// Marks `launch` as ended at `at` in an acknowledged transaction.
    ///
    /// Ending an already-ended launch preserves its original end timestamp.
    /// Delivers [`Error::UnknownLaunch`] if no launch matches `launch`.
    pub fn end_launch(
        &self,
        launch: LaunchId,
        at: Time,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared
            .submit(WriteJob::End(launch, at), None, AckCallback::new(done));
    }

    /// Marks `launch` as ended like [`Store::end_launch`], gated by `before`
    /// as in [`Store::save_if`].
    pub fn end_launch_if(
        &self,
        launch: LaunchId,
        at: Time,
        before: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::End(launch, at),
            Some(Box::new(before)),
            AckCallback::new(done),
        );
    }

    /// Atomically marks `launch` as ended at `at` and writes `records` in one
    /// SQLite transaction.
    pub fn end_launch_with_rules(
        &self,
        launch: LaunchId,
        at: Time,
        records: Vec<Record>,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::EndWithRules(launch, at, records),
            None,
            AckCallback::new(done),
        );
    }

    /// Atomically marks `launch` as ended and writes `records` like
    /// [`Store::end_launch_with_rules`], gated by `before`.
    pub fn end_launch_with_rules_if(
        &self,
        launch: LaunchId,
        at: Time,
        records: Vec<Record>,
        before: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared.submit(
            WriteJob::EndWithRules(launch, at, records),
            Some(Box::new(before)),
            AckCallback::new(done),
        );
    }

    /// Replaces `account`'s credential and atomically rewrites `credentials.json`,
    /// invoking `done` once the file is synced to disk.
    ///
    /// If the write fails, both the on-disk file and the writer's in-memory
    /// map remain unchanged.
    pub fn replace_credential(
        &self,
        account: AccountId,
        credential: Credential,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        let work = WriteJob::Replace(account, credential);
        self.shared.submit(work, None, AckCallback::new(done));
    }

    /// Removes `account`'s credential and atomically rewrites `credentials.json`.
    pub fn remove_credential(
        &self,
        account: AccountId,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared
            .submit(WriteJob::Remove(account), None, AckCallback::new(done));
    }

    /// Atomically saves `Some(token)` to `callback.json` (`0600`), or removes
    /// the file when `None`, invoking `done` once synced to disk.
    pub fn save_callback_token(
        &self,
        token: Option<CallbackToken>,
        done: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        self.shared
            .submit(WriteJob::CallbackToken(token), None, AckCallback::new(done));
    }

    /// Returns cumulative drop and failure counters for the batched writer queue.
    #[must_use]
    pub fn status(&self) -> Status {
        self.shared.status()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(writer) = self.writer.take() {
            // A panicked writer already notified every waiting callback via CloseOnDrop.
            let _ = writer.join();
        }
    }
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

/// Cumulative health counters for the background batched writer.
///
/// Acknowledged writes are not counted here because each caller receives its
/// own `Result<(), Error>` directly.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub(crate) dropped: u64,
    pub(crate) failed: u64,
    pub(crate) error: Option<Arc<Error>>,
}

impl Status {
    /// Returns the number of batched items dropped because the queue was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Returns the number of batched items lost after a batch failed twice or
    /// because the writer had stopped.
    #[must_use]
    pub fn failed(&self) -> u64 {
        self.failed
    }

    /// Returns the error from the most recent failed batch, cleared once a
    /// subsequent batch succeeds.
    #[must_use]
    pub fn error(&self) -> Option<&Error> {
        self.error.as_deref()
    }
}
