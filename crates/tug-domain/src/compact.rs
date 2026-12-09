//! `compact_before_switch`: prompt Claude Code to compact a long conversation
//! on the account that still holds its prompt cache, shortly before rotation
//! moves it to another account.

use std::collections::VecDeque;
use std::time::Duration;

use crate::error::Error;
use crate::model::Bucket;
use crate::time::Time;

/// Default margin below a switch threshold at which compaction is asked.
pub const DEFAULT_COMPACT_MARGIN: f64 = 0.04;

/// Default minimum request body size in bytes to consider compaction.
pub const DEFAULT_COMPACT_MIN_BODY_BYTES: usize = 400_000;

/// Default per-conversation cooldown in seconds after asking to compact.
pub const DEFAULT_COMPACT_COOLDOWN_SECONDS: u64 = 1_800;

/// Minimum gap between asks for the same client session, covering the retry
/// immediately after compaction.
pub const COMPACT_SESSION_GAP: Duration = Duration::from_secs(120);

/// Maximum entries retained in each cooldown map.
pub const MAX_COMPACT_ASKS: usize = 5_000;

/// Settings for `pool.compact_before_switch`.
#[derive(Debug, Clone, Copy)]
pub struct CompactSettings {
    enabled: bool,
    margin: f64,
    min_body_bytes: usize,
    cooldown_seconds: u64,
}

impl Default for CompactSettings {
    fn default() -> CompactSettings {
        CompactSettings {
            enabled: false,
            margin: DEFAULT_COMPACT_MARGIN,
            min_body_bytes: DEFAULT_COMPACT_MIN_BODY_BYTES,
            cooldown_seconds: DEFAULT_COMPACT_COOLDOWN_SECONDS,
        }
    }
}

impl PartialEq for CompactSettings {
    fn eq(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.margin.to_bits() == other.margin.to_bits()
            && self.min_body_bytes == other.min_body_bytes
            && self.cooldown_seconds == other.cooldown_seconds
    }
}

impl Eq for CompactSettings {}

impl CompactSettings {
    /// Disabled with default parameters.
    #[must_use]
    pub fn disabled() -> CompactSettings {
        CompactSettings::default()
    }

    /// Enabled with default parameters (`compact_before_switch = true`).
    #[must_use]
    pub fn enabled_defaults() -> CompactSettings {
        CompactSettings {
            enabled: true,
            ..CompactSettings::default()
        }
    }

    /// Builds validated compaction settings.
    ///
    /// `margin` must lie strictly inside `(0, 1)`, and both `min_body_bytes`
    /// and `cooldown_seconds` must be positive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidCompactSettings`] when any parameter is out of range.
    pub fn new(
        enabled: bool,
        margin: f64,
        min_body_bytes: usize,
        cooldown_seconds: u64,
    ) -> Result<CompactSettings, Error> {
        if !margin.is_finite() || margin <= 0.0 || margin >= 1.0 {
            return Err(Error::InvalidCompactSettings);
        }
        if min_body_bytes == 0 || cooldown_seconds == 0 {
            return Err(Error::InvalidCompactSettings);
        }
        Ok(CompactSettings {
            enabled,
            margin,
            min_body_bytes,
            cooldown_seconds,
        })
    }

    /// Whether `compact_before_switch` is active.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Margin below the switch threshold in `(0, 1)`.
    #[must_use]
    pub fn margin(&self) -> f64 {
        self.margin
    }

    /// Minimum request body length in bytes.
    #[must_use]
    pub fn min_body_bytes(&self) -> usize {
        self.min_body_bytes
    }

    /// Cooldown duration between asks.
    #[must_use]
    pub fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_seconds)
    }

    /// Cooldown in whole seconds.
    #[must_use]
    pub fn cooldown_seconds(&self) -> u64 {
        self.cooldown_seconds
    }
}

/// One switch window evaluated for compaction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwitchWindow {
    /// Quota bucket (`FiveHour`, `Weekly`, `Sonnet`, `Fable`).
    pub bucket: Bucket,
    /// Current utilization in `0..=1+`, or `None` when unknown.
    pub utilization: Option<f64>,
    /// Effective switch threshold for this bucket on the serving account.
    pub threshold: f64,
}

/// Why an ask was suppressed by the cooldown record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactBlock {
    /// This conversation was already asked within `cooldown`.
    ConversationCooldown,
    /// This client session was asked within [`COMPACT_SESSION_GAP`] (2 minutes).
    SessionGap,
    /// This client session was asked within `cooldown` with a body at least as
    /// large as this request's.
    SessionSmaller,
}

/// Why [`decide_compact_before_switch`] answered as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactDecisionReason {
    /// Feature is disabled.
    Off,
    /// Request carried no session or conversation key.
    NoSession,
    /// Request body was smaller than `min_body_bytes`.
    SmallBody,
    /// No eligible subscription host holds this conversation.
    NoAccount,
    /// At least one known window is already at or above its switch threshold.
    AtThreshold,
    /// No known window is inside `[threshold - margin, threshold)`.
    NotNear,
    /// Suppressed by cooldown record.
    Blocked(CompactBlock),
    /// A window is inside `[threshold - margin, threshold)` and cooldown allows.
    NearThreshold,
}

/// Result of [`decide_compact_before_switch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactDecision {
    /// True when the proxy should reply with a synthetic `400 prompt is too long`.
    pub ask: bool,
    /// Why it asked or declined.
    pub reason: CompactDecisionReason,
    /// The triggering window, when `ask` is true.
    pub window: Option<SwitchWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AskRecord {
    at: Time,
    bytes: usize,
}

/// In-memory cooldown tracker shared across base-URL and MITM listeners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactAsks {
    conversations: VecDeque<(String, AskRecord)>,
    sessions: VecDeque<(String, AskRecord)>,
    max_entries: usize,
    asked: u64,
}

impl Default for CompactAsks {
    fn default() -> CompactAsks {
        CompactAsks::new(MAX_COMPACT_ASKS)
    }
}

impl CompactAsks {
    /// Creates an empty tracker bounded to `max_entries` per map.
    #[must_use]
    pub fn new(max_entries: usize) -> CompactAsks {
        CompactAsks {
            conversations: VecDeque::new(),
            sessions: VecDeque::new(),
            max_entries: max_entries.max(1),
            asked: 0,
        }
    }

    /// Number of requests answered with a compaction 400 since start.
    #[must_use]
    pub fn asked(&self) -> u64 {
        self.asked
    }

    /// Number of tracked conversations (for tests/diagnostics).
    #[must_use]
    pub fn conversation_count(&self) -> usize {
        self.conversations.len()
    }

    /// Number of tracked sessions (for tests/diagnostics).
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Checks whether the cooldown record blocks asking `(pin_key,
    /// session_id)`.
    #[must_use]
    pub fn blocks(
        &self,
        pin_key: &str,
        session_id: &str,
        body_bytes: usize,
        cooldown: Duration,
        now: Time,
    ) -> Option<CompactBlock> {
        if let Some((_, conv)) = self.conversations.iter().find(|(k, _)| k == pin_key)
            && now >= conv.at
            && now - conv.at < cooldown
        {
            return Some(CompactBlock::ConversationCooldown);
        }
        if let Some((_, sess)) = self.sessions.iter().find(|(k, _)| k == session_id)
            && now >= sess.at
            && now - sess.at < cooldown
        {
            if now - sess.at < COMPACT_SESSION_GAP {
                return Some(CompactBlock::SessionGap);
            }
            if body_bytes < sess.bytes {
                return Some(CompactBlock::SessionSmaller);
            }
        }
        None
    }

    /// Records that `(pin_key, session_id)` was answered with a compaction 400.
    pub fn record(
        &mut self,
        pin_key: String,
        session_id: String,
        body_bytes: usize,
        cooldown: Duration,
        now: Time,
    ) {
        self.sweep(cooldown, now);
        let bytes = self
            .sessions
            .iter()
            .find(|(k, _)| k == &session_id)
            .filter(|(_, prior)| now >= prior.at && now - prior.at < cooldown)
            .map_or(body_bytes, |(_, prior)| prior.bytes.max(body_bytes));
        let max = self.max_entries;
        put_lru(
            &mut self.conversations,
            max,
            pin_key,
            AskRecord {
                at: now,
                bytes: body_bytes,
            },
        );
        put_lru(
            &mut self.sessions,
            max,
            session_id,
            AskRecord { at: now, bytes },
        );
        self.asked = self.asked.saturating_add(1);
    }

    /// Drops entries older than `cooldown`.
    pub fn sweep(&mut self, cooldown: Duration, now: Time) {
        self.conversations
            .retain(|(_, rec)| now < rec.at || now - rec.at < cooldown);
        self.sessions
            .retain(|(_, rec)| now < rec.at || now - rec.at < cooldown);
    }
}

fn put_lru(map: &mut VecDeque<(String, AskRecord)>, max: usize, key: String, rec: AskRecord) {
    if let Some(pos) = map.iter().position(|(k, _)| k == &key) {
        let _ = map.remove(pos);
    }
    while map.len() >= max {
        let _ = map.pop_front();
    }
    map.push_back((key, rec));
}

/// Pure decision function for `compact_before_switch`.
#[must_use]
pub fn decide_compact_before_switch(
    settings: &CompactSettings,
    body_bytes: usize,
    pin_key: Option<&str>,
    session_id: Option<&str>,
    windows: &[SwitchWindow],
    asks: &CompactAsks,
    now: Time,
) -> CompactDecision {
    let decline = |reason| CompactDecision {
        ask: false,
        reason,
        window: None,
    };
    if !settings.enabled() {
        return decline(CompactDecisionReason::Off);
    }
    let (Some(pin_key), Some(session_id)) = (pin_key, session_id) else {
        return decline(CompactDecisionReason::NoSession);
    };
    if body_bytes < settings.min_body_bytes() {
        return decline(CompactDecisionReason::SmallBody);
    }
    if windows.is_empty() {
        return decline(CompactDecisionReason::NoAccount);
    }
    let known = |w: &SwitchWindow| w.utilization.filter(|u| u.is_finite());
    if windows
        .iter()
        .any(|w| known(w).is_some_and(|u| u >= w.threshold))
    {
        return decline(CompactDecisionReason::AtThreshold);
    }
    let Some(&near) = windows
        .iter()
        .find(|w| known(w).is_some_and(|u| u >= w.threshold - settings.margin()))
    else {
        return decline(CompactDecisionReason::NotNear);
    };
    if let Some(block) = asks.blocks(pin_key, session_id, body_bytes, settings.cooldown(), now) {
        return decline(CompactDecisionReason::Blocked(block));
    }
    CompactDecision {
        ask: true,
        reason: CompactDecisionReason::NearThreshold,
        window: Some(near),
    }
}

/// Synthetic token estimate and ceiling for the `400 prompt is too long` error
/// message.
#[must_use]
pub fn prompt_too_long_counts(body_bytes: usize) -> (u64, u64) {
    let tokens = (body_bytes as u64).div_ceil(4).max(2);
    let maximum = (((tokens - 1) / 1_000) * 1_000).max(1);
    (tokens, maximum)
}
