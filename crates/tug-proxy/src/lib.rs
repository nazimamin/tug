//! Local HTTP/1.1 and HTTPS MITM proxy listener for routing coding-agent
//! sessions through Tug's account pool.
//!
//! # Request modes
//!
//! - **MITM `CONNECT` tunnels**: Intercepted provider hosts terminate TLS with
//!   a local leaf certificate managed by [`Authority`] and serve HTTP/1.1 or
//!   HTTP/2 inside the tunnel. Non-intercepted hosts pass through as raw TCP
//!   tunnels after SSRF destination checks.
//! - **Base-URL requests**: Direct HTTP/1.1 requests on the listener pass
//!   browser-origin and local-`Host` guards (unless authenticated by a
//!   configured proxy key), extract any `/tug-launch/<token>/` prefix, and
//!   enter the request path.
//! - **Plain HTTP/HTTPS forwarding**: Absolute-URI requests from tools using
//!   `HTTP_PROXY` forward directly to their target host after the same
//!   destination checks and never use pooled accounts.
//!
//! # Request lifecycle and boundaries
//!
//! Pooled requests buffer bodies up to [`Settings::max_body_bytes`], delegate
//! account selection and retry policy to `tug_core::Core`, and stream
//! upstream responses directly through hyper's body polling. Slow clients
//! naturally apply backpressure to the upstream socket, and client disconnects
//! drop the upstream body immediately.
//!
//! The proxy never selects accounts or mutates pool state directly, does not
//! read `tug-domain`, `tug-config`, or `tug-store` directly, and relies on
//! `tug-providers` for all provider wire rules.
//!
//! # Security and redaction
//!
//! Tokens, API keys, launch tokens, and prompt or reply text are never written
//! to logs or errors. At `debug` level, one sanitized summary line logs header
//! names and body lengths without header values or payloads.
//!
//! # Example
//!
//! ```no_run
//! # async fn example(core: tug_core::Core) -> Result<(), Box<dyn std::error::Error>> {
//! use std::time::SystemTime;
//! use tokio_util::sync::CancellationToken;
//! use tokio_util::task::TaskTracker;
//! use tug_proxy::{Authority, Proxy, Settings};
//!
//! let state = tempfile::tempdir()?;
//! let ca = state.path().join("ca");
//! let authority = Authority::ensure(&ca, tug_providers::CERTIFICATE_HOSTS, SystemTime::now())?;
//! assert_eq!(authority.certificate_path(), ca.join("ca.pem"));
//! let settings = Settings {
//!     listen: "127.0.0.1:0".parse()?,
//!     http1_only: false,
//!     max_body_bytes: std::num::NonZeroU64::new(64 * 1024 * 1024),
//!     allow_loopback: false,
//!     loopback_only: false,
//!     request_log: tug_proxy::RequestLogSettings::default(),
//! };
//! let (tasks, stop, cut) = (TaskTracker::new(), CancellationToken::new(), CancellationToken::new());
//! let proxy = Proxy::bind(core, settings, authority, tasks.clone(), stop.clone(), cut).await?;
//! let address = proxy.local_addr();
//! tasks.spawn(proxy.run());
//! # Ok(())
//! # }
//! ```

mod authority;
mod conn;
mod connect;
mod error;
mod forward;
mod guard;
mod launch;
mod path;
mod policy;
mod proxy;
mod reply;
mod request_log;
mod tunnel;

pub use authority::Authority;
pub use error::Error;
pub use proxy::{Proxy, Settings};
pub use request_log::RequestLogSettings;
