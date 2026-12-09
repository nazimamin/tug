//! The tests that kill a process: this test binary runs itself again as the
//! child. They have a binary of their own because a child started while
//! another test drops and opens a store again holds a copy of that test's
//! lock until the child's program has started, and Cargo runs one test
//! binary at a time.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "store/support.rs"]
mod support;

#[path = "store/crash.rs"]
mod crash;
