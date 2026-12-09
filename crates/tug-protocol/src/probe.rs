//! Zero-spend quota prober status, outside-proxy spend readouts, per-window
//! burn-rate forecasts, fleet outage forecasts, and week-ahead fleet timelines.

use serde::{Deserialize, Serialize};

use crate::account::AccountRef;
use crate::open::open_enum;
use crate::text::Text;
use crate::time::Timestamp;

open_enum! {
    /// Quota prober state for a single account.
    pub enum ProbeState {
        /// Eligible for probing, but not yet probed during this server run.
        Never = "never",
        /// Probe request is currently in flight.
        Running = "running",
        /// Most recent probe succeeded.
        Ok = "ok",
        /// Most recent probe failed with an HTTP, auth, or network error.
        Error = "error",
        /// Most recent probe timed out.
        Timeout = "timeout",
        /// Account lacks prerequisites for probing (for example missing
        /// credentials or Codex account ID).
        NotApplicable = "not_applicable",
    }
    /// An unrecognized probe state sent by a newer server.
    Unknown
}

/// Quota prober status for one account.
///
/// `Debug` redacts the account name through [`AccountRef`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountProbe {
    /// Account reference.
    pub account: AccountRef,
    /// Current probe state.
    pub status: ProbeState,
    /// When the last completed probe finished, if any.
    pub last_probed_at: Option<Timestamp>,
    /// When the current or last probe started, if any.
    pub started_at: Option<Timestamp>,
    /// Elapsed milliseconds of the last completed probe, if any.
    pub duration_ms: Option<u64>,
    /// Safe error summary from the last failed probe, if any.
    pub error: Option<Text>,
}

/// Snapshot of the quota prober returned by `GET /v1/server` and
/// `POST /v1/probe`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ProbeStatus {
    /// Whether periodic probing is enabled (`interval_seconds > 0`).
    pub enabled: bool,
    /// Configured periodic interval in seconds (`0` when disabled).
    pub interval_seconds: u32,
    /// Whether a probe cycle is currently running.
    pub running: bool,
    /// Start timestamp of the last (or current) probe cycle.
    pub last_run_started_at: Option<Timestamp>,
    /// Finish timestamp of the last completed probe cycle.
    pub last_run_finished_at: Option<Timestamp>,
    /// Scheduled timestamp of the next periodic probe cycle, if enabled.
    pub next_run_at: Option<Timestamp>,
    /// Per-account probe status in pool order.
    pub accounts: Vec<AccountProbe>,
}

open_enum! {
    /// Measurement state for outside-proxy weekly spend tracking.
    pub enum OutsideSpendState {
        /// At least one idle interval was observed during this weekly window.
        Measured = "measured",
        /// Fresh readings arrived, but the proxy was active across every
        /// interval so outside spend could not be isolated.
        NotMeasurable = "not_measurable",
        /// Fewer than two fresh readings arrived in this window, or the window
        /// has ended.
        NotObserved = "not_observed",
    }
    /// An unrecognized measurement state sent by a newer server.
    Unknown
}

/// Estimated weekly utilization spent outside this proxy for one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OutsideSpend {
    /// Lower-bound sum of utilization increases observed during idle intervals
    /// (`Some` when `state` is `measured`).
    pub share: Option<f64>,
    /// Measurement state.
    pub state: OutsideSpendState,
    /// When tracking for this window began, if observed.
    pub since: Option<Timestamp>,
}

/// Per-window burn-rate forecast for one weekly quota bucket.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WindowForecast {
    /// Smoothed burn rate in utilization share per hour, if enough history exists.
    pub rate_per_hour: Option<f64>,
    /// Effective switch threshold for this window.
    pub threshold: f64,
    /// Projected instant utilization reaches `threshold` (within 14 days), if any.
    pub reaches_threshold_at: Option<Timestamp>,
    /// Future window reset timestamp, if known.
    pub resets_at: Option<Timestamp>,
}

open_enum! {
    /// Quota bucket blocking the fleet or an account during timeline simulation.
    pub enum BoundBy {
        /// Shared weekly quota bucket.
        Weekly = "weekly",
        /// 5-hour session quota bucket.
        FiveHour = "five_hour",
    }
    /// An unrecognized bucket kind sent by a newer server.
    Unknown
}

/// Fleet-wide outage forecast derived from stored 15-minute quota history.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetForecast {
    /// First projected instant every eligible account is blocked simultaneously.
    pub all_out_at: Timestamp,
    /// First instant after `all_out_at` when any account becomes usable again.
    pub first_back_at: Option<Timestamp>,
    /// Bucket blocking the majority of the fleet at `all_out_at`.
    pub bound_by: BoundBy,
    /// Measured weekly burn rate in shares of an average account's week per day.
    pub rate_per_day: f64,
}

/// One projected usability transition for an account on [`FleetTimeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountTimelineState {
    /// Instant of the transition.
    pub at: Timestamp,
    /// Whether the account is usable from `at` onward.
    pub usable: bool,
    /// Blocking bucket when `usable` is `false`.
    pub bucket: Option<BoundBy>,
}

/// Projected fleet-wide outage interval during which no eligible account can
/// serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Outage {
    /// Start of the outage interval.
    pub from: Timestamp,
    /// End of the outage interval, or `None` if it extends past the timeline end.
    pub to: Option<Timestamp>,
}

/// Outage intervals simulated under a higher load multiplier (default `1.25`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BusierTimeline {
    /// Multiplier applied to measured burn rates (for example `1.25`).
    pub load_factor: f64,
    /// Projected outage intervals at `load_factor`.
    pub outages: Vec<Outage>,
}

/// One account's projected usability timeline on [`FleetTimeline`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountTimeline {
    /// Account reference (redacts name in `Debug`).
    pub account: AccountRef,
    /// Chronological usability transitions across the simulation window.
    pub states: Vec<AccountTimelineState>,
}

/// Week-ahead fleet simulation timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetTimeline {
    /// Simulation start timestamp (`now`).
    pub from: Timestamp,
    /// Simulation end timestamp (`now + 7d`).
    pub to: Timestamp,
    /// Per-account projected state transitions in pool order.
    pub accounts: Vec<AccountTimeline>,
    /// Fleet-wide outages at 1.0x measured load.
    pub outages: Vec<Outage>,
    /// Fleet-wide outages at 1.25x measured load.
    pub busier: BusierTimeline,
}
