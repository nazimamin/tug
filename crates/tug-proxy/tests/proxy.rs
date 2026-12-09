//! The proxy end to end: the fake provider, a core started through
//! `Core::start`, a `Proxy`, and hyper's client in base-URL mode or in MITM
//! mode through `CONNECT` and TLS, all on loopback.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "proxy/bench.rs"]
mod bench;

#[path = "proxy/body.rs"]
mod body;

#[path = "proxy/capture.rs"]
mod capture;

#[path = "proxy/correlation.rs"]
mod correlation;

#[path = "proxy/forward.rs"]
mod forward;

#[path = "proxy/limits.rs"]
mod limits;

#[path = "proxy/mitm.rs"]
mod mitm;

#[path = "proxy/headers_and_compaction.rs"]
mod headers_and_compaction;

#[path = "proxy/refusals.rs"]
mod refusals;

#[path = "proxy/reuse.rs"]
mod reuse;

#[path = "proxy/rules.rs"]
mod rules;

#[path = "proxy/shutdown.rs"]
mod shutdown;

#[path = "proxy/streams.rs"]
mod streams;

#[path = "proxy/drain_and_auth.rs"]
mod drain_and_auth;

#[path = "proxy/telemetry.rs"]
mod telemetry;

#[path = "proxy/through.rs"]
mod through;

#[path = "proxy/tunnels.rs"]
mod tunnels;

#[path = "proxy/unpooled.rs"]
mod unpooled;

#[path = "proxy/upgrade.rs"]
mod upgrade;

#[path = "proxy/upstream.rs"]
mod upstream;
