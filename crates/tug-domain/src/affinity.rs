//! Persistable session-affinity snapshot data (`pool.persist_session_affinity`).
//!
//! Holds routing knowledge only: conversation bucket pins, their rollover
//! readings, thread message IDs, and 10-minute per-account/per-minute routed
//! request counts. Live in-flight counts, titles, tokens, and held rollover
//! chains never cross a restart.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::id::{AccountId, ConversationDigest, MessageId, SessionId};
use crate::model::{Bucket, Provider};
use crate::time::Time;

/// Sliding window for `distribute_sessions = "load"`.
pub const LOAD_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Maximum entries kept in the routed-request ring.
pub const MAX_ROUTED: usize = 50_000;
/// Maximum bucket pins persisted per conversation.
pub const MAX_AFFINITY_PINS: usize = 64;
/// Maximum rollover reading windows persisted per pin.
pub const MAX_READING_WINDOWS: usize = 64;
/// Milliseconds per minute for routed-request bucket aggregation.
pub const MINUTE_MS: i64 = 60_000;

/// Rollover reading persisted alongside a pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityReading {
    /// Window key -> reset timestamp as last observed on the pinned account.
    pub windows: BTreeMap<String, Time>,
    /// Handed-back window snapshot, if active.
    pub handed_back: Option<BTreeMap<String, Time>>,
    /// Provider fleet whose reading this is.
    pub provider: Option<Provider>,
}

/// One bucket pin of a persisted conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityPin {
    /// Weekly quota bucket (`Weekly`, `Fable`, or `Sonnet`).
    pub bucket: Bucket,
    /// Pinned account ID.
    pub account: AccountId,
    /// Provider of `account` (verified on restore so cross-provider mismatches
    /// are dropped).
    pub provider: Provider,
    /// When this pin was last touched.
    pub at: Time,
    /// Optional rollover reading taken on `account`.
    pub reading: Option<AffinityReading>,
}

/// One persisted conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityConversation {
    /// Client session ID.
    pub session: SessionId,
    /// Opening-message conversation digest, if present.
    pub digest: Option<ConversationDigest>,
    /// Last seen timestamp (clamped to `<= now` on restore).
    pub last_seen: Time,
    /// Per-bucket account pins.
    pub pins: Vec<AffinityPin>,
    /// Recent thread message IDs (oldest first, at most `MAX_THREADS`).
    pub threads: Vec<MessageId>,
}

/// One per-account per-minute routed request count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffinityRoutedBucket {
    /// Account that served the requests.
    pub account: AccountId,
    /// Provider of `account`.
    pub provider: Provider,
    /// Whole epoch minute (`floor(at_ms / 60_000)`).
    pub minute: i64,
    /// Positive number of requests routed in that minute.
    pub count: u32,
}

/// Whole session-affinity snapshot stored in SQLite `session_affinity` when
/// `pool.persist_session_affinity = true`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AffinitySnapshot {
    /// Format version (`1`).
    pub version: u32,
    /// Persisted live conversations, newest `last_seen` first (capped at `MAX_CONVERSATIONS`).
    pub conversations: Vec<AffinityConversation>,
    /// 10-minute per-account per-minute routed counts.
    pub routed: Vec<AffinityRoutedBucket>,
}
