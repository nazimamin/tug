//! Interactive terminal dashboard for `tug`.
//!
//! `tug-tui` attaches to a running `tug serve` instance over its local Unix
//! control socket using `tug-client` and `tug-protocol`. It renders the account
//! pool grouped by provider with per-window quota bars, a context-sensitive
//! detail pane, a switchable feed (activity, sessions, or rules), and a dynamic
//! key bar.
//!
//! This crate is a pure API consumer and must never depend on `tug-core`,
//! `tug-proxy`, `tug-store`, `tug-providers`, or `tug-config`.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use tug_protocol::{NewCredential, NewIdentity};

pub mod activity;
pub mod error;
pub mod input;
pub mod layout;
pub mod osc;
pub mod pool;
pub mod render;
pub mod runtime;
pub mod state;
pub mod text;
pub mod title;

pub use error::Error;
pub use input::{Effect, handle_key, handle_paste};
pub use render::draw;
pub use runtime::run;
pub use state::{Mode, Snapshot, State};

/// Decoded credentials returned by an injected Codex stored-login importer.
#[derive(Debug, Clone)]
pub struct ImportedCodex {
    /// Access and refresh tokens along with their expiry.
    pub credential: NewCredential,
    /// Optional decoded Codex identity and plan claims.
    pub identity: Option<NewIdentity>,
}

/// Callback injected by the `tug` binary to import a stored Codex login.
///
/// Keeping the reader behind this callback lets "Add account -> Import Codex"
/// work in the TUI without `tug-tui` depending on `tug-providers`.
pub type CodexImporter = Arc<dyn Fn() -> Result<ImportedCodex, String> + Send + Sync>;

/// Launch options for [`run`].
#[derive(Clone)]
pub struct Options {
    /// Path to `tug serve`'s Unix control socket.
    pub socket: PathBuf,
    /// Optional `--activity-log FILE` path for the `0600` append-only plain log.
    pub activity_log: Option<PathBuf>,
    /// Disables terminal title updates (also disabled by `TUG_NO_TITLE`).
    pub no_title: bool,
    /// Disables all ANSI styling (also disabled by `NO_COLOR`).
    pub no_color: bool,
    /// Optional stored Codex login reader injected by the `tug` binary.
    pub codex_importer: Option<CodexImporter>,
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("socket", &self.socket)
            .field("activity_log", &self.activity_log)
            .field("no_title", &self.no_title)
            .field("no_color", &self.no_color)
            .field("codex_importer", &self.codex_importer.is_some())
            .finish()
    }
}
