//! Typed HTTP/1.1 client for Tug's `/v1` control API.
//!
//! Used by the `tug` CLI, the `tug-tui` terminal dashboard, and end-to-end
//! tests. Connects either to the local Unix socket ([`SOCKET_NAME`] in Tug's
//! state directory) or to an optional TCP control API listener with Bearer
//! token authentication.
//!
//! ## Connection and timeout model
//!
//! Each control call opens a fresh connection, sends one JSON request, and
//! reads the complete response under per-step deadlines so an unresponsive
//! server cannot hang its caller. Long-running operations (such as quota
//! probes, keep-warm sweeps, upstream API calls, and `callback.net` sync)
//! automatically apply higher minimum exchange deadlines.
//!
//! The SSE event stream ([`Client::events`] and [`Client::event_stream`]) is
//! the one streaming exception: its response head enforces the standard
//! exchange deadline, after which [`Events::next`] reads frames indefinitely
//! until the server closes the stream.
//!
//! ## Boundaries and safety
//!
//! This crate depends only on `tug-protocol` among workspace crates. Request
//! credentials are never retained past the call that submits them, TCP Bearer
//! keys are redacted in `Debug`, and error messages never echo raw response
//! bodies.
//!
//! ## Examples
//!
//! Querying the server before launching a coding client:
//!
//! ```no_run
//! use tug_client::{Client, Error, SOCKET_NAME};
//!
//! # async fn find(state_dir: &std::path::Path) -> Result<(), Error> {
//! let client = Client::new(state_dir.join(SOCKET_NAME));
//! match client.server().await {
//!     Ok(server) => println!("the proxy listens on {}", server.proxy.address),
//!     Err(Error::NotRunning) => println!("start it with: tug serve"),
//!     Err(error) => return Err(error),
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Following live pool events over the SSE stream:
//!
//! ```no_run
//! use tug_client::{Client, Error, Frame};
//!
//! # async fn follow(client: &Client) -> Result<(), Error> {
//! let mut events = client.events(None).await?;
//! while let Some(frame) = events.next().await? {
//!     match frame {
//!         Frame::Hello(hello) => println!("from {}", hello.last_event),
//!         Frame::Reset => println!("load the lists again"),
//!         Frame::Event(event) => println!("event {}", event.id),
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```

mod client;
mod error;
mod events;

pub use client::Client;
pub use error::Error;
pub use events::{EventStream, Events, Frame, StreamItem};

/// Filename of the control API Unix domain socket inside Tug's state directory.
pub const SOCKET_NAME: &str = "tug.sock";
