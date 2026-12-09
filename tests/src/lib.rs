//! End-to-end test harness, scenario replay, and load benchmarks for Tug.
//!
//! Nothing in this crate accesses the network, real provider accounts, or
//! `~/.claude`.
//!
//! # Modules
//!
//! - [`Bench`]: wraps `tug-testkit`'s fake Anthropic server behind a recording
//!   proxy that logs every upstream call and response status.
//! - [`Config`]: typed pool settings, account overrides, and [`Seed`] quota
//!   readings rendered into Tug's TOML config and seed file.
//! - [`script`]: executes a sequence of [`script::Step`]s against a proxy
//!   [`Route`] and returns a [`Table`] pairing exact [`Row`]s with [`Timing`].
//! - [`proxy`]: abstracts restart and current-account inspection through
//!   [`proxy::Proxy`] and [`proxy::play`].
//! - [`tug`](mod@tug): runs an in-process Tug server configured from [`Config`].
//! - [`plan`] and [`runs`]: data-driven routing scenarios and golden
//!   [`Fixture`]s stored under `fixtures/runs/`.
//! - [`replay`]: replays saved fixtures directly through `tug-domain`.
//! - [`load`]: drives the compiled `tug serve` binary under MITM load to
//!   measure latency, memory, and startup targets.

mod bench;
pub mod client;
mod config;
mod error;
mod fixture;
mod guard;
pub mod load;
pub mod plan;
pub mod proxy;
pub mod replay;
pub mod runs;
pub mod script;
mod seed;
mod table;
pub mod tug;

pub use bench::Bench;
pub use client::{Authority, Mitm, Protocol, Route};
pub use config::{
    AccountSettings, AdvisorEligibility, Bucket, Config, InvalidHost, Ramp, Settings, StormRamp,
    Threshold, Upstream,
};
pub use error::Error;
pub use fixture::{
    BatchBound, FakeAnswer, Fixture, PartRecord, SavedLine, SavedPart, WindowHeader,
    part_differences,
};
pub use plan::{Plan, RunName};
pub use seed::{Reading, Seed, SeededAccount};
pub use table::{
    Call, CallTiming, Endpoint, ErrorReply, Exchange, FakeReply, Line, Row, Shape, Table, Timing,
};
