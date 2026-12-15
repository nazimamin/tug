//! CLI command tests run in isolated test contexts against the small fake
//! server of `run/fake.rs`, which answers with the replies each test gives
//! it. What a command prints is held as a snapshot under `tests/snapshots/`.
//! The signals that cancel a sign-in are tested alone, in
//! `sign_in_signals.rs`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "commands/actions.rs"]
mod actions;
#[path = "commands/api_keys_and_sync.rs"]
mod api_keys_and_sync;
#[path = "commands/codex_and_ops.rs"]
mod codex_and_ops;
#[path = "commands/distribute.rs"]
mod distribute;
#[path = "commands/env.rs"]
mod env;
#[path = "commands/failures.rs"]
mod failures;
#[path = "run/fake.rs"]
mod fake;
#[path = "commands/import.rs"]
mod import;
#[path = "commands/lists.rs"]
mod lists;
#[path = "commands/login.rs"]
mod login;
#[path = "commands/mcp.rs"]
mod mcp;
#[path = "commands/newer.rs"]
mod newer;
#[path = "commands/probe.rs"]
mod probe;
#[path = "commands/remote_and_drain.rs"]
mod remote_and_drain;
#[path = "commands/replies.rs"]
mod replies;
#[path = "commands/resets_and_advice.rs"]
mod resets_and_advice;
#[path = "commands/rules.rs"]
mod rules;
#[path = "commands/settings.rs"]
mod settings;
#[path = "commands/setup.rs"]
mod setup;
#[path = "support/snapshot.rs"]
mod snapshot;
#[path = "commands/status.rs"]
mod status;
#[path = "commands/support.rs"]
mod support;
