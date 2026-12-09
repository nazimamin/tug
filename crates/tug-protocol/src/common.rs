//! Shared enums referenced across multiple control API resources.

use serde::{Deserialize, Serialize};

use crate::open::open_enum;

open_enum! {
    /// Upstream AI provider an account belongs to.
    ///
    /// Wire traffic details stay isolated in `tug-providers`. The protocol
    /// identifies providers by this enum value alone.
    pub enum Provider {
        /// Anthropic Claude accounts (OAuth subscriptions, API keys, or custom
        /// Anthropic-compatible backends).
        Anthropic = "anthropic",
        /// OpenAI Codex subscription accounts.
        Codex = "codex",
    }
    /// An unrecognized provider sent by a newer server. Rejected if submitted
    /// in a request.
    Unknown
}

open_enum! {
    /// Transport mode a launched coding client uses to reach the local proxy.
    pub enum ClientMode {
        /// Routes all client requests through the proxy using a local
        /// certificate authority. This is the default when `config.toml` sets
        /// no explicit mode.
        Mitm = "mitm",
        /// Points only the client's API base URL at the local proxy without
        /// TLS interception.
        BaseUrl = "base-url",
    }
    /// An unrecognized client mode sent by a newer server. Rejected if
    /// submitted in a request.
    Unknown
}

/// Coding-agent program started by a launch request.
///
/// Closed enum because it appears only in requests. The server rejects any
/// unrecognized program name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Client {
    /// Claude Code CLI, serialized as `"claude-code"`.
    ClaudeCode,
    /// OpenAI Codex CLI, serialized as `"codex"`.
    Codex,
}

open_enum! {
    /// A family of models, as the pool meters and routes them.
    pub enum Family {
        /// Fable models, metered in their own weekly bucket as well as the
        /// shared weekly bucket.
        Fable = "fable",
        /// Sonnet models, metered in their own weekly bucket when reported or
        /// under the shared weekly bucket.
        Sonnet = "sonnet",
        /// Opus models.
        Opus = "opus",
        /// Haiku models.
        Haiku = "haiku",
        /// Any model outside the named families above.
        Other = "other",
    }
    /// An unrecognized model family sent by a newer server.
    Unknown
}
