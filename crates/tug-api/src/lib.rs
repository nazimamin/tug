//! Local HTTP/1.1 JSON control API for Tug.
//!
//! This crate serves the `/v1/*` control routes on an owner-only Unix domain
//! socket (`tug.sock` inside the state directory) via [`start`] and
//! [`start_with_reader`]. It also provides an opt-in TCP control listener via
//! [`start_tcp`] (enabled with `tug serve --control` or `[proxy.control]` in
//! config) that serves `/v1/*`, the embedded web dashboard, and optional
//! read-only CLIProxyAPI endpoints under `/v0/management/*`. The data-plane
//! proxy port never serves control routes.
//!
//! # Architecture
//!
//! Each route reads a view from `tug_core::Core` or executes one command
//! through it, then converts between core and `tug_protocol` wire types in the
//! internal `map` module. History queries (`GET /v1/sessions/{id}`,
//! `/timeline`, and `/v1/usage`) read SQLite strictly through a read-only
//! `StoreReader`.
//!
//! - Non-2xx replies return RFC 9457 `application/problem+json` documents with
//!   stable `ErrorCode` values.
//! - `GET /v1/events` streams core events as Server-Sent Events (SSE), one
//!   frame at a time, until the client lags behind the broadcast buffer or the
//!   listener stops.
//! - Connections run on hyper's HTTP/1.1 server with an `axum` router inside
//!   tasks tracked on the caller's `TaskTracker`.
//! - [`openapi()`] emits the OpenAPI 3.1 schema for `/v1/*` used to generate
//!   `schemas/openapi.json`.
//!
//! # Security and redaction guarantees
//!
//! - Stored credential tokens are never copied into API replies or logs.
//! - One-time secrets appear only in the creation response that mints them: a
//!   launch token in `POST /v1/launches`, and OAuth sign-in URLs in
//!   `POST /v1/logins` and `POST /v1/callback/login`. None are logged.
//! - External text is sanitized through `tug_protocol::Text` before entering a
//!   problem detail or log line.
//! - Problem details identify accounts by numeric ID and never by account name
//!   (which is often an email address).
//! - The Unix socket refuses parent directories accessible to non-owners. The
//!   optional TCP listener requires API keys for non-loopback binds and
//!   enforces bearer/key authentication, same-origin CSRF checks,
//!   DNS-rebinding `Host` validation, client-key scopes, and a concurrent SSE
//!   stream cap.
//!
//! # Lifecycle
//!
//! `tug serve` binds the proxy listener first and then starts the control API:
//!
//! ```no_run
//! # async fn example(core: tug_core::Core, state_dir: &std::path::Path) -> Result<(), tug_api::Error> {
//! use std::time::SystemTime;
//!
//! use tokio_util::sync::CancellationToken;
//! use tokio_util::task::TaskTracker;
//! use tug_api::Facts;
//!
//! let (tasks, stop) = (TaskTracker::new(), CancellationToken::new());
//! let facts = Facts {
//!     proxy: std::net::SocketAddr::from(([127, 0, 0, 1], 3457)),
//!     authority_certificate: state_dir.join("ca/ca.pem"),
//!     authority_renews_from: SystemTime::now(),
//!     control_url: None,
//! };
//! tug_api::start(core, facts, &state_dir.join("tug.sock"), tasks.clone(), stop.clone()).await?;
//! // Cancelling `stop` stops accepting connections, gives in-flight replies
//! // up to two seconds to finish, and removes the Unix socket file.
//! stop.cancel();
//! tasks.close();
//! tasks.wait().await;
//! # Ok(())
//! # }
//! ```

mod cliproxy;
mod dashboard;
mod error;
mod map;
mod openapi;
mod reply;
mod routes;
mod serve;
mod socket;
mod stream;
mod tcp;

pub use error::Error;
pub use openapi::openapi;
pub use serve::{Facts, start, start_with_reader};
pub use tcp::{DEFAULT_MAX_SSE_STREAMS, TcpConfig, start_tcp};
