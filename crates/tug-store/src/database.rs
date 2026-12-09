//! SQLite state database (`state.db`): opening, schema migrations, and write transactions.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior, params};
use tug_domain::{
    AccountId, AffinitySnapshot, BurnRateSlot, NoticeState, OutsideSpendSlot, QuotaSample, Record,
    SessionId, Time,
};

use crate::body::Body;
use crate::credentials::OWNER_ONLY;
use crate::error::Error;
use crate::history::{DecisionEntry, PruneCutoff, SessionEntry, UsageEntry};
use crate::launch::{Launch, LaunchId};
use crate::restore::{self, LoadedState};
use crate::save;
use crate::schema::{
    COPY_INTO, COUNT_TABLES, END_LAUNCH, INSERT_LAUNCH, LATEST, MIGRATIONS, PRAGMA_SHRINK_MEMORY,
    PRAGMA_SYNC_FULL, PRAGMA_SYNC_NORMAL, PRAGMAS, READ_VERSION, SELECT_DISTINCT_MODELS,
    SELECT_UNPRICED_USAGE, UPDATE_USAGE_COST, WAL_PASSIVE_CHECKPOINT, WAL_TRUNCATE_CHECKPOINT,
};
use crate::store::PriceTokensFn;

/// One item in the batched queue written together once a second. Large variants
/// are boxed so the queue's ring buffers stay compact during request bursts.
pub(crate) enum Batched {
    Record(Box<Record>),
    Session(SessionEntry),
    Decision(DecisionEntry),
    Usage(UsageEntry),
    Prune(PruneCutoff),
    BurnRate {
        account: AccountId,
        bucket: String,
        slot: BurnRateSlot,
    },
    OutsideSpend {
        account: AccountId,
        bucket: String,
        slot: OutsideSpendSlot,
    },
    QuotaSample {
        account: AccountId,
        sample: QuotaSample,
    },
    PruneSeries {
        min_at: Time,
        max_at: Time,
    },
    ConcCap {
        account: AccountId,
        cap: f64,
    },
    SessionAffinity(Option<Box<AffinitySnapshot>>),
    ClientUsage(Option<Box<Body>>),
    CreditLedger {
        account: AccountId,
        body: Option<Box<Body>>,
    },
}

/// Database filename inside the state directory.
pub(crate) const FILE: &str = "state.db";
/// SQLite WAL companion suffixes narrowed alongside `state.db`.
const WAL_COMPANION_SUFFIXES: [&str; 2] = ["-wal", "-shm"];

/// Maximum time a write waits for another SQLite connection to release a lock.
///
/// Tug uses a single writer connection. This timeout covers an external reader
/// inspecting `state.db` with `sqlite3` at the same time.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) struct Database {
    connection: Connection,
    path: PathBuf,
    distinct_models: HashSet<String>,
}

impl Database {
    /// Opens `state.db` in `dir`, or creates it, readable by the user alone.
    /// A database written by a newer Tug is refused before anything is
    /// written to it. An older one is copied beside itself, then migrated.
    pub(crate) fn open(dir: &Path) -> Result<Database, Error> {
        let path = dir.join(FILE);
        owner_only(&path)?;
        let connection = Connection::open(&path).map_err(|source| Error::Database {
            path: path.clone(),
            source,
        })?;
        let mut database = Database {
            connection,
            path,
            distinct_models: HashSet::new(),
        };
        database.sql(|connection| connection.busy_timeout(BUSY_TIMEOUT))?;
        let found = database.version()?;
        if found < 0 {
            return Err(Error::Corrupt {
                table: "sqlite_schema",
                column: "user_version",
            });
        }
        if found > LATEST {
            return Err(Error::NewerDatabase {
                path: database.path,
                found,
                known: LATEST,
            });
        }
        database.sql(|connection| connection.execute_batch(PRAGMAS))?;
        database.migrate(found)?;
        database.reload_distinct_models()?;
        Ok(database)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Loads all persisted state from `state.db`.
    pub(crate) fn load_state(&self) -> Result<LoadedState, Error> {
        restore::load_state(&self.connection, &self.path)
    }

    /// Backfills `cost_micro` on historical `usage_ledger` rows whose model
    /// gained a price since the row was recorded. Returns how many rows were
    /// updated, and performs no write transaction when nothing changes.
    pub(crate) fn backfill_usage_costs(&mut self, price: PriceTokensFn) -> Result<usize, Error> {
        let updates = self.sql(|connection| {
            let mut stmt = connection.prepare(SELECT_UNPRICED_USAGE)?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let model: String = row.get(1)?;
                let input = u64::try_from(row.get::<_, i64>(2)?).ok();
                let output = u64::try_from(row.get::<_, i64>(3)?).ok();
                let cache_read = u64::try_from(row.get::<_, i64>(4)?).ok();
                let cache_write = u64::try_from(row.get::<_, i64>(5)?).ok();
                if let (Some(i), Some(o), Some(r), Some(w)) =
                    (input, output, cache_read, cache_write)
                    && let Some(micro) = price(&model, i, o, r, w)
                    && let Ok(cost) = i64::try_from(micro)
                {
                    out.push((id, cost));
                }
            }
            Ok(out)
        })?;
        if updates.is_empty() {
            return Ok(0);
        }
        self.transaction(|tx| {
            let mut stmt = tx.prepare(UPDATE_USAGE_COST)?;
            for &(id, cost) in &updates {
                stmt.execute(params![id, cost])?;
            }
            Ok(updates.len())
        })
    }

    /// Writes `records` atomically in a single `IMMEDIATE` transaction.
    pub(crate) fn write_records(&mut self, records: &[Record]) -> Result<(), Error> {
        self.transaction(|tx| {
            records
                .iter()
                .try_for_each(|record| save::record(tx, record))
        })
    }

    /// Writes one Stop-hook advice notice row in an acknowledged transaction.
    pub(crate) fn write_advice_notice(
        &mut self,
        session: &SessionId,
        state: &NoticeState,
        now: Time,
    ) -> Result<(), Error> {
        self.transaction(|tx| save::advice_notice(tx, session, state, now))
    }

    /// Writes a mixed batch of records, sessions, decisions, usage entries,
    /// and pruning requests in one transaction.
    ///
    /// Temporarily switches to `PRAGMA synchronous = NORMAL` for crash-atomic
    /// WAL commits without `F_FULLFSYNC` stalls during streaming bursts, then
    /// restores `PRAGMA synchronous = FULL` so subsequent acknowledged writes
    /// flush the WAL including preceding frames.
    pub(crate) fn write_batch(&mut self, items: &[Batched]) -> Result<(), Error> {
        let mut pruned = false;
        let has_usage = items.iter().any(|item| matches!(item, Batched::Usage(_)));
        let mut distinct = if has_usage {
            Some(self.distinct_models.clone())
        } else {
            None
        };
        let _ = self.connection.execute_batch(PRAGMA_SYNC_NORMAL);
        let outcome = self.transaction(|tx| {
            for item in items {
                match item {
                    Batched::Record(rec) => save::record(tx, rec)?,
                    Batched::Session(sess) => save::session(tx, sess)?,
                    Batched::Decision(dec) => save::decision(tx, dec)?,
                    Batched::Usage(usage) => {
                        if let Some(set) = distinct.as_mut() {
                            save::usage(tx, usage, set)?;
                        }
                    }
                    Batched::Prune(cutoff) => {
                        save::prune(tx, *cutoff)?;
                        pruned = true;
                    }
                    Batched::BurnRate {
                        account,
                        bucket,
                        slot,
                    } => save::burn_rate(tx, *account, bucket, *slot)?,
                    Batched::OutsideSpend {
                        account,
                        bucket,
                        slot,
                    } => save::outside_spend(tx, *account, bucket, *slot)?,
                    Batched::QuotaSample { account, sample } => {
                        save::quota_sample(tx, *account, *sample)?;
                    }
                    Batched::PruneSeries { min_at, max_at } => {
                        save::prune_series(tx, *min_at, *max_at)?;
                    }
                    Batched::ConcCap { account, cap } => {
                        save::conc_cap(tx, *account, *cap)?;
                    }
                    Batched::SessionAffinity(snapshot) => {
                        save::session_affinity(tx, snapshot.as_deref())?;
                    }
                    Batched::ClientUsage(body) => {
                        save::client_usage(tx, body.as_deref())?;
                    }
                    Batched::CreditLedger { account, body } => {
                        save::credit_ledger(tx, *account, body.as_deref())?;
                    }
                }
            }
            Ok(())
        });
        let _ = self.connection.execute_batch(PRAGMA_SYNC_FULL);
        outcome?;
        if let Some(set) = distinct {
            self.distinct_models = set;
        }
        if pruned {
            let _ = self.reload_distinct_models();
            let _ = self.connection.execute_batch(WAL_PASSIVE_CHECKPOINT);
            self.shrink_memory();
        }
        Ok(())
    }

    /// Runs a non-blocking passive WAL checkpoint when the writer settles idle.
    pub(crate) fn checkpoint_passive(&mut self) {
        let _ = self.connection.execute_batch(WAL_PASSIVE_CHECKPOINT);
    }

    /// Asks SQLite to release idle page-cache memory allocated outside Rust's
    /// global allocator.
    pub(crate) fn shrink_memory(&mut self) {
        let _ = self.connection.execute_batch(PRAGMA_SHRINK_MEMORY);
    }

    /// Runs a truncating WAL checkpoint on clean close so `state.db-wal` is
    /// reclaimed once every [`StoreReader`](crate::StoreReader) has closed.
    pub(crate) fn checkpoint_truncate(&mut self) {
        let _ = self.connection.execute_batch(WAL_TRUNCATE_CHECKPOINT);
    }

    fn reload_distinct_models(&mut self) -> Result<(), Error> {
        let models = self.sql(|connection| {
            let mut stmt = connection.prepare(SELECT_DISTINCT_MODELS)?;
            let mut rows = stmt.query([])?;
            let mut set = HashSet::new();
            while let Some(row) = rows.next()? {
                let model: String = row.get(0)?;
                set.insert(model);
            }
            Ok(set)
        })?;
        self.distinct_models = models;
        Ok(())
    }

    /// Registers `launch` and writes `records` atomically in one transaction.
    pub(crate) fn register_launch_with_rules(
        &mut self,
        launch: &Launch,
        records: &[Record],
    ) -> Result<(), Error> {
        let body = launch.body();
        let inserted = self.transaction(|tx| {
            let n = tx.execute(
                INSERT_LAUNCH,
                params![
                    u64::from(launch.id()).cast_signed(),
                    launch.token().as_bytes(),
                    launch.started_at().as_millis(),
                    body.version(),
                    body.value().to_string(),
                ],
            )?;
            if n > 0 {
                for record in records {
                    save::record(tx, record)?;
                }
            }
            Ok(n)
        })?;
        match inserted {
            0 => Err(Error::LaunchExists(launch.id())),
            _ => Ok(()),
        }
    }

    pub(crate) fn register_launch(&mut self, launch: &Launch) -> Result<(), Error> {
        self.register_launch_with_rules(launch, &[])
    }

    /// Records that launch `id` ended at `at` and writes `records` atomically
    /// in one transaction. A launch that had already ended keeps its first end.
    pub(crate) fn end_launch_with_rules(
        &mut self,
        id: LaunchId,
        at: Time,
        records: &[Record],
    ) -> Result<(), Error> {
        let raw = u64::from(id).cast_signed();
        let updated = self.transaction(|tx| {
            let n = tx.execute(END_LAUNCH, params![raw, at.as_millis()])?;
            if n > 0 {
                for record in records {
                    save::record(tx, record)?;
                }
            }
            Ok(n)
        })?;
        match updated {
            0 => Err(Error::UnknownLaunch(id)),
            _ => Ok(()),
        }
    }

    pub(crate) fn end_launch(&mut self, id: LaunchId, at: Time) -> Result<(), Error> {
        self.end_launch_with_rules(id, at, &[])
    }

    /// Runs `work` in a transaction that takes the write lock at once, and
    /// commits it.
    fn transaction<T>(
        &mut self,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        self.sql(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let done = work(&tx)?;
            tx.commit()?;
            Ok(done)
        })
    }

    fn sql<T>(
        &mut self,
        work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        work(&mut self.connection).map_err(|source| Error::Database {
            path: self.path.clone(),
            source,
        })
    }

    fn version(&mut self) -> Result<i64, Error> {
        self.sql(|connection| connection.query_row(READ_VERSION, [], |row| row.get(0)))
    }

    /// Runs each migration from version `found` on, each in its own
    /// transaction. A database that holds anything is copied first.
    fn migrate(&mut self, found: i64) -> Result<(), Error> {
        if found == LATEST {
            return Ok(());
        }
        let tables: i64 =
            self.sql(|connection| connection.query_row(COUNT_TABLES, [], |row| row.get(0)))?;
        if found > 0 || tables > 0 {
            self.backup_before_migration(found)?;
        }
        let from = usize::try_from(found).unwrap_or_default();
        for migration in MIGRATIONS.iter().skip(from) {
            self.sql(|connection| {
                let tx = connection.transaction()?;
                tx.execute_batch(migration)?;
                tx.commit()
            })?;
        }
        Ok(())
    }

    /// Creates a synced `0600` backup `state.db.v<found>.bak` via `VACUUM INTO`
    /// before migrating an existing database.
    fn backup_before_migration(&mut self, found: i64) -> Result<(), Error> {
        let copy = self.path.with_file_name(format!("{FILE}.v{found}.bak"));
        let failed = |source| Error::File {
            path: copy.clone(),
            source,
        };
        match fs::remove_file(&copy) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(error)),
            Ok(()) | Err(_) => {}
        }
        // SQLite keeps the mode of a file that exists and is empty.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(OWNER_ONLY)
            .open(&copy)
            .and_then(|file| file.set_permissions(Permissions::from_mode(OWNER_ONLY)))
            .map_err(failed)?;
        let target = copy.to_str().ok_or_else(|| {
            failed(std::io::Error::new(
                ErrorKind::InvalidInput,
                "the path is not UTF-8, which SQLite needs to write a copy",
            ))
        })?;
        self.sql(|connection| connection.execute(COPY_INTO, [target]))?;
        File::open(&copy)
            .and_then(|file| file.sync_all())
            .map_err(failed)
    }
}

/// Ensures `path` and any existing SQLite WAL companion files have mode `0600`.
///
/// Creates `path` empty with mode `0600` if absent so SQLite inherits
/// owner-only permissions for new WAL and shared-memory files.
fn owner_only(path: &Path) -> Result<(), Error> {
    let failed = |path: &Path, source| Error::File {
        path: path.to_owned(),
        source,
    };
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(OWNER_ONLY)
        .open(path);
    match created {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(failed(path, error)),
        Ok(_) | Err(_) => {}
    }
    let mut files = vec![path.to_owned()];
    for suffix in WAL_COMPANION_SUFFIXES {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        files.push(PathBuf::from(name));
    }
    for file in files {
        match fs::set_permissions(&file, Permissions::from_mode(OWNER_ONLY)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(&file, error)),
            Ok(()) | Err(_) => {}
        }
    }
    Ok(())
}
