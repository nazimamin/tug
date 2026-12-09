//! Launch registration and exit reporting (`POST /v1/launches` and
//! `POST /v1/launches/{id}/end`).

use serde::{Deserialize, Serialize};

use crate::common::{Client, ClientMode};
use crate::rules::LaunchRule;
use crate::text::Secret;

/// Request body of `POST /v1/launches` for registering a coding-agent launch.
///
/// Never carries CLI arguments, which can contain user prompts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewLaunch {
    /// Coding-agent program being launched.
    pub client: Client,
    /// Working directory the client starts in.
    pub cwd: String,
    /// Process ID of the parent launcher (`tug claude` or `tug codex`).
    pub pid: u32,
    /// Proxy connection mode configured for this launch.
    pub mode: ClientMode,
    /// `CLAUDE_CONFIG_DIR` value passed to the child process, when set.
    pub claude_config_dir: Option<String>,
    /// Optional named routing profile (`--profile <name>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional launch-scoped rule (`--account`, `--prefer`, `--reserve`,
    /// `--hold-model`, or `TC_ACCT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<LaunchRule>,
}

/// Response body of `POST /v1/launches` (`201 Created`).
///
/// The launch `token` is returned once here and passed only to the launched
/// client process so the proxy can attribute requests back to this launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Launch {
    /// Server-assigned launch ID, passed later to `POST /v1/launches/{id}/end`.
    pub id: u64,
    /// One-time bearer token identifying this launch to the proxy. Redacted in
    /// `Debug`.
    pub token: Secret,
}

/// Request body of `POST /v1/launches/{id}/end` (`204 No Content`).
///
/// Both fields are `None` if the child process failed to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LaunchEnd {
    /// Child process exit status, when it exited normally.
    pub exit_code: Option<i32>,
    /// Terminating signal number, when the child process was killed by a signal.
    pub signal: Option<i32>,
}
