//! The store's behavior through its public surface, in temporary folders.
//! The tests that kill a process are in `kill.rs`, a binary of their own.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "store/support.rs"]
mod support;

#[path = "store/round_trip.rs"]
mod round_trip;

#[path = "store/lock.rs"]
mod lock;

#[path = "store/queue.rs"]
mod queue;

#[path = "store/files.rs"]
mod files;

#[path = "store/migration.rs"]
mod migration;

#[path = "store/launches.rs"]
mod launches;

#[path = "store/v2.rs"]
mod v2;

#[path = "store/v3.rs"]
mod v3;

#[path = "store/v4.rs"]
mod v4;

#[path = "store/v5.rs"]
mod v5;

#[path = "store/v6.rs"]
mod v6;

#[path = "store/v7.rs"]
mod v7;

#[path = "store/v8.rs"]
mod v8;
