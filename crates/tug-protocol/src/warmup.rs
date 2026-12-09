//! Keep-warm scheduler status and schedule configuration (`GET /v1/warmup`,
//! `POST /v1/warmup`, [`ServerState::warmup`](crate::ServerState::warmup), and
//! [`PoolSettings::warmup_schedule`](crate::PoolSettings::warmup_schedule)).

use serde::{Deserialize, Serialize};

use crate::account::AccountRef;
use crate::open::open_enum;
use crate::text::Text;
use crate::time::Timestamp;

open_enum! {
    /// Active keep-warm scheduling mode.
    pub enum WarmupMode {
        /// Keep-warm is disabled.
        Off = "off",
        /// Periodic interval (`pool.warmup_seconds >= 60`).
        Interval = "interval",
        /// Daily target reset wall time (`pool.warmup_schedule.mode = "reset"`).
        Reset = "reset",
        /// Fixed 5-hour rolling cadence (`pool.warmup_schedule.mode = "rolling"`).
        Rolling = "rolling",
    }
    /// An unrecognized keep-warm mode sent by a newer server.
    Unknown
}

open_enum! {
    /// Per-account keep-warm execution state.
    pub enum WarmupState {
        /// Eligible, not yet warmed during this server run.
        Never = "never",
        /// Warm-up is currently running for this account.
        Running = "running",
        /// Most recent warm-up succeeded.
        Ok = "ok",
        /// Most recent warm-up failed, timed out, or exited non-zero.
        Error = "error",
        /// Account is not a subscription account metering a 5-hour window.
        NotApplicable = "not_applicable",
    }
    /// An unrecognized warm-up state sent by a newer server.
    Unknown
}

open_enum! {
    /// Schedule mode for `pool.warmup_schedule.mode`.
    pub enum WarmupScheduleMode {
        /// Daily target reset wall time (`reset_time` in `timezone`).
        Reset = "reset",
        /// Fixed 5-hour cadence anchored to `anchor_reset_at`.
        Rolling = "rolling",
    }
    /// An unrecognized schedule mode sent by a newer server.
    Unknown
}

/// Configured keep-warm schedule returned in `GET /v1/settings` and
/// `GET /v1/warmup`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WarmupSchedule {
    /// Daily `reset` or 5-hour `rolling` mode.
    pub mode: WarmupScheduleMode,
    /// Target reset wall time formatted as `HH:MM` (`00:00`..=`23:59`).
    pub reset_time: Text,
    /// Canonical IANA timezone name (such as `"America/New_York"` or `"UTC"`).
    pub timezone: Text,
    /// RFC 3339 UTC anchor reset timestamp (present in `rolling` mode).
    pub anchor_reset_at: Option<Text>,
}

/// Schedule configuration payload for
/// [`SettingsEdit::WarmupSchedule`](crate::SettingsEdit::WarmupSchedule).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WarmupScheduleSpec {
    /// Daily `reset` or 5-hour `rolling` mode.
    pub mode: WarmupScheduleMode,
    /// Target reset wall time formatted as `HH:MM` (`00:00`..=`23:59`).
    pub reset_time: String,
    /// IANA timezone name (such as `"America/New_York"` or `"UTC"`).
    pub timezone: String,
    /// RFC 3339 UTC anchor reset timestamp. Required when `mode` is `rolling`
    /// and omitted when `mode` is `reset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_reset_at: Option<String>,
}

/// Resolved next occurrence of an active keep-warm schedule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResolvedWarmupSchedule {
    /// Daily `reset` or 5-hour `rolling` mode.
    pub mode: WarmupScheduleMode,
    /// Canonical IANA timezone name.
    pub timezone: Text,
    /// Target reset wall time (`HH:MM`).
    pub reset_time: Text,
    /// Local wall time of the warm-up (`HH:MM`), set in `reset` mode.
    pub warmup_time: Option<Text>,
    /// Anchor reset UTC timestamp string, set in `rolling` mode.
    pub anchor_reset_at: Option<Text>,
    /// Parsed anchor reset instant, set in `rolling` mode.
    pub anchor_reset_time: Option<Timestamp>,
    /// Fixed cadence in seconds (`18000`), set in `rolling` mode.
    pub cadence_seconds: Option<u32>,
    /// Five-hour quota window length in seconds (`18000`).
    pub window_seconds: u32,
    /// Near-reset deferral tolerance in seconds (`120`), set in `rolling` mode.
    pub near_reset_tolerance_seconds: Option<u32>,
    /// Post-reset delay buffer in seconds (`10`), set in `rolling` mode.
    pub post_reset_buffer_seconds: Option<u32>,
    /// Next scheduled warm-up instant.
    pub next_warmup_at: Timestamp,
    /// Expected 5-hour reset instant following that warm-up.
    pub next_target_reset_at: Timestamp,
}

/// Keep-warm status for one account.
///
/// `Debug` redacts the account name through [`AccountRef`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountWarmup {
    /// Account reference.
    pub account: AccountRef,
    /// Current keep-warm state.
    pub status: WarmupState,
    /// When the last completed warm-up finished, if any.
    pub last_warmed_at: Option<Timestamp>,
    /// When the current or last warm-up started, if any.
    pub started_at: Option<Timestamp>,
    /// Elapsed milliseconds of the last completed warm-up, if any.
    pub duration_ms: Option<u64>,
    /// Safe error summary from the last failed warm-up, if any.
    pub error: Option<Text>,
}

/// Snapshot of the keep-warm scheduler returned by `GET /v1/warmup`,
/// `POST /v1/warmup`, and `GET /v1/server`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WarmupStatus {
    /// Whether periodic or scheduled keep-warm is enabled.
    pub enabled: bool,
    /// Active scheduling mode (`off`, `interval`, `reset`, or `rolling`).
    pub mode: WarmupMode,
    /// Configured periodic interval in seconds (`0` when off or scheduled).
    pub interval_seconds: u32,
    /// Configured reset or rolling schedule, if any.
    pub schedule: Option<WarmupSchedule>,
    /// Resolved next warm-up and target reset timestamps when a schedule is active.
    pub resolved: Option<ResolvedWarmupSchedule>,
    /// Whether a warm-up sweep is currently running.
    pub running: bool,
    /// Start timestamp of the last (or current) sweep.
    pub last_run_started_at: Option<Timestamp>,
    /// Finish timestamp of the last completed sweep.
    pub last_run_finished_at: Option<Timestamp>,
    /// Timestamp of the next scheduled sweep, if enabled.
    pub next_run_at: Option<Timestamp>,
    /// Per-account warm-up status in pool order.
    pub accounts: Vec<AccountWarmup>,
}
