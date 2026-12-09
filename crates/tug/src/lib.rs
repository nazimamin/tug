//! Composition root for the `tug` binary, exposed as a library with a thin
//! `main` entry point.
//!
//! The [`serve`] module wires together every runtime subsystem for `tug serve`:
//!
//! - Reads and validates `config.toml`, then raises the process file-descriptor
//!   limit.
//! - Verifies owner-only permissions on the state directory, acquires its
//!   exclusive lock, applies any test seed, and adopts orphaned import tokens.
//! - Restores persisted state from `tug-store` into a `tug-core` pool and
//!   spawns the persistence bridge that forwards saves and acknowledgments.
//! - Ensures the local MITM CA certificate chain exists, binds the data-plane
//!   proxy, and then binds the control API (`tug.sock` plus any optional TCP
//!   control listener).
//! - Coordinates graceful shutdown on `SIGINT`, `SIGTERM`, and `SIGHUP`.
//!
//! All other subcommands delegate to `tug-cli` or `tug-tui`. Every command
//! executes through [`runtime::run`] (or [`runtime::run_with_hooks`]), which
//! bounds blocking-pool shutdown time so hung DNS lookups never stall exit.
//!
//! # Crate boundaries and redaction guarantees
//!
//! This is the only crate that depends on both `tug-core` and `tug-store`,
//! keeping the core storage-agnostic. It does not make routing or domain
//! decisions, never persists tokens outside the values passed between core and
//! store, and never writes tokens, keys, email addresses, or prompt/reply text
//! into logs or errors.
//!
//! # Starting a server in tests
//!
//! Tests can embed a complete server on isolated temporary paths via
//! [`serve::start`] and shut it down cleanly with [`serve::Running::stop`]:
//!
//! ```no_run
//! # async fn example(folder: &std::path::Path) -> Result<(), tug::Error> {
//! use tug::serve::{self, Paths};
//!
//! let paths = Paths {
//!     config: folder.join("config.toml"),
//!     state_dir: folder.join("state"),
//!     claude_config_dir: folder.join("claude"),
//! };
//! let running = serve::start(paths, serve::system_time()).await?;
//! println!("the proxy listens on {}", running.proxy());
//! println!("the control API listens on {}", running.socket().display());
//! running.stop().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Seeding accounts for tests
//!
//! Under `testing = true`, `tug serve` populates an empty state directory from
//! a JSON [`serve::Seed`] file referenced by `test.seed`:
//!
//! ```
//! use tug::serve::{Seed, SeedAccount, SeedReading};
//!
//! let seed = Seed {
//!     version: Seed::VERSION,
//!     accounts: vec![SeedAccount {
//!         id: 1,
//!         name: "work".to_owned(),
//!         provider: None,
//!         codex_account_id: None,
//!         codex_plan_type: None,
//!         access_token: "made-up-access-1".to_owned(),
//!         refresh_token: Some("made-up-refresh-1".to_owned()),
//!         expires_at: 1_800_003_600_000,
//!         five_hour: Some(SeedReading { used: 0.25, resets_at: Some(1_800_010_000_000), seen_at: 1_800_000_000_000 }),
//!         weekly: None,
//!         fable: None,
//!     }],
//! };
//! let json = serde_json::to_string(&seed)?;
//! assert!(!format!("{seed:?}").contains("made-up-access-1"));
//! assert_eq!(serde_json::from_str::<Seed>(&json)?, seed);
//! # Ok::<(), serde_json::Error>(())
//! ```

mod error;
pub mod runtime;
pub mod serve;

pub use error::{Error, SeedFault};
