//! Persistent storage for Tug: the SQLite state database (`state.db`),
//! owner-only credentials (`credentials.json`), and sync session tokens
//! (`callback.json`).
//!
//! # Write classes
//!
//! At startup, [`Store::open`] loads a full [`Snapshot`] of persisted state
//! from disk. Thereafter, the caller submits domain change records through the
//! [`Store`] handle using one of two durability classes:
//!
//! - **Batched writes** (`Store::send*`): enqueued into a bounded in-memory
//!   queue and flushed in a single SQLite transaction roughly once per second.
//!   Callers never wait on disk. If the queue fills during a disk stall, new
//!   batched items are dropped and counted in [`Status::dropped`]. A crash can
//!   lose at most the in-flight or still-queued batch.
//! - **Acknowledged writes** ([`Store::save`], launch registration, and
//!   credential or sync-token updates): prioritized ahead of later batches,
//!   synced durably to disk, and reported to the caller through a completion
//!   callback. Acknowledged record writes flush any preceding batched records
//!   first so older batched updates cannot overwrite newer committed state.
//!
//! # Durability and security invariants
//!
//! - The store is a pure persistence layer. It makes no routing, quota, or
//!   rotation decisions, depends only on `tug-domain`, and requires no async
//!   runtime.
//! - One active server holds a state directory at a time via an advisory file
//!   lock ([`lock_state`]).
//! - State directories are created with mode `0700`, and database, credential,
//!   and sync-token files use mode `0600`.
//! - Secrets stay isolated in `credentials.json` and `callback.json`. Launch
//!   tokens are stored only as SHA-256 digests ([`TokenHash`]). Errors and
//!   `Debug` representations never expose tokens, credential bodies, or
//!   account names.
//!
//! # Example
//!
//! ```
//! use std::sync::mpsc;
//! use tug_domain::{AccountId, AccountName, AccountSettings, NewAccount, Plan, Provider, Record};
//! use tug_store::Store;
//!
//! let folder = tempfile::tempdir()?;
//! let (snapshot, store) = Store::open(folder.path())?;
//! assert!(snapshot.accounts.is_empty());
//!
//! let name = AccountName::new("work")?;
//! let settings = AccountSettings::default();
//! let work = NewAccount::new(AccountId::from(1), Provider::Anthropic, name, settings.clone(), Plan::default());
//! let (on_disk, acknowledged) = mpsc::channel();
//! store.save(vec![Record::Added(work)], move |result| drop(on_disk.send(result)));
//! acknowledged.recv()??;
//!
//! drop(store);
//! let (snapshot, _store) = Store::open(folder.path())?;
//! let account = snapshot.accounts.into_iter().next().map(|kept| kept.restore(settings));
//! assert_eq!(account.map(|account| account.id()), Some(AccountId::from(1)));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod audit;
mod body;
mod callback;
mod codec;
mod credentials;
mod database;
mod error;
mod history;
mod launch;
mod lock;
mod reader;
mod restore;
mod rule_codec;
mod save;
mod schema;
mod secret;
mod snapshot;
mod store;
mod writer;

pub use audit::{StateDirAudit, audit_state_dir};
pub use body::Body;
pub use callback::CallbackToken;
pub use credentials::Credential;
pub use error::Error;
pub use history::{
    AccountUsageRow, DecisionEntry, DecisionRow, MAX_DISTINCT_MODELS, MAX_LABEL_CHARS,
    ModelUsageRow, OTHER_MODEL_LABEL, PassedOverRow, PruneCutoff, SessionEntry, TimelinePage,
    UNKNOWN_MODEL_LABEL, UsageBucketRow, UsageEntry, UsageGroupBy, UsagePage, UsageQuery,
    UsageTotals, normalize_label,
};
pub use launch::{Launch, LaunchId, TokenHash};
pub use lock::{LockState, lock_state};
pub use reader::StoreReader;
pub use secret::Secret;
pub use snapshot::{Snapshot, StoredAccount};
pub use store::{PriceTokensFn, Status, Store, WriterHooks};
