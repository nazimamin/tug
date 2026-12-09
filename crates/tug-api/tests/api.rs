//! The control API end to end: a core started through `Core::start`, the
//! API on a socket in a temporary folder, and `tug-client`, or a raw
//! HTTP/1.1 exchange for what the client never sends.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "api/bench.rs"]
mod bench;

#[path = "api/accounts.rs"]
mod accounts;

#[path = "api/api_call.rs"]
mod api_call;

#[path = "api/callback.rs"]
mod callback;

#[path = "api/events.rs"]
mod events;

#[path = "api/launches.rs"]
mod launches;

#[path = "api/logins.rs"]
mod logins;

#[path = "api/openapi.rs"]
mod openapi;

#[path = "api/resets_and_advice.rs"]
mod resets_and_advice;

#[path = "api/probe.rs"]
mod probe;

#[path = "api/quota.rs"]
mod quota;

#[path = "api/router.rs"]
mod router;

#[path = "api/rules.rs"]
mod rules;

#[path = "api/secrets.rs"]
mod secrets;

#[path = "api/server.rs"]
mod server;

#[path = "api/sessions.rs"]
mod sessions;

#[path = "api/settings.rs"]
mod settings;

#[path = "api/socket.rs"]
mod socket;

#[path = "api/drain_and_clients.rs"]
mod drain_and_clients;

#[path = "api/tcp.rs"]
mod tcp;

#[path = "api/text.rs"]
mod text;
