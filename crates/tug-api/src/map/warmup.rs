//! Mapping between core keep-warm views and `tug-protocol` wire types.

use tug_core::{
    AccountWarmupView, ResolvedWarmupSchedule as CoreResolvedSchedule, WarmupMode as CoreMode,
    WarmupSchedule as CoreSchedule, WarmupScheduleMode as CoreScheduleMode,
    WarmupState as CoreState, WarmupStatusView,
};
use tug_protocol::{
    AccountWarmup, ResolvedWarmupSchedule, Text, WarmupMode, WarmupSchedule, WarmupScheduleMode,
    WarmupState, WarmupStatus,
};

use super::account::named;
use super::{optional_timestamp, timestamp};

/// Maps [`WarmupStatusView`] onto [`WarmupStatus`].
pub(crate) fn status(view: &WarmupStatusView) -> WarmupStatus {
    WarmupStatus {
        enabled: view.enabled,
        mode: mode(view.mode),
        interval_seconds: view.interval_seconds,
        schedule: view.schedule.as_ref().map(schedule),
        resolved: view.resolved.as_ref().map(resolved),
        running: view.running,
        last_run_started_at: optional_timestamp(view.last_run_started_at),
        last_run_finished_at: optional_timestamp(view.last_run_finished_at),
        next_run_at: optional_timestamp(view.next_run_at),
        accounts: view.accounts.iter().map(account_warmup).collect(),
    }
}

/// Maps [`CoreSchedule`] onto [`WarmupSchedule`].
pub(crate) fn schedule(sched: &CoreSchedule) -> WarmupSchedule {
    WarmupSchedule {
        mode: schedule_mode(sched.mode),
        reset_time: Text::new(&sched.reset_time),
        timezone: Text::new(&sched.timezone),
        anchor_reset_at: sched.anchor_reset_at.as_deref().map(Text::new),
    }
}

fn schedule_mode(mode: CoreScheduleMode) -> WarmupScheduleMode {
    match mode {
        CoreScheduleMode::Reset => WarmupScheduleMode::Reset,
        CoreScheduleMode::Rolling => WarmupScheduleMode::Rolling,
    }
}

fn mode(mode: CoreMode) -> WarmupMode {
    match mode {
        CoreMode::Off => WarmupMode::Off,
        CoreMode::Interval => WarmupMode::Interval,
        CoreMode::Reset => WarmupMode::Reset,
        CoreMode::Rolling => WarmupMode::Rolling,
    }
}

fn resolved(r: &CoreResolvedSchedule) -> ResolvedWarmupSchedule {
    ResolvedWarmupSchedule {
        mode: schedule_mode(r.mode),
        timezone: Text::new(&r.timezone),
        reset_time: Text::new(&r.reset_time),
        warmup_time: r.warmup_time.as_deref().map(Text::new),
        anchor_reset_at: r.anchor_reset_at.as_deref().map(Text::new),
        anchor_reset_time: optional_timestamp(r.anchor_reset_time),
        cadence_seconds: r.cadence_seconds,
        window_seconds: r.window_seconds,
        near_reset_tolerance_seconds: r.near_reset_tolerance_seconds,
        post_reset_buffer_seconds: r.post_reset_buffer_seconds,
        next_warmup_at: timestamp(r.next_warmup_at),
        next_target_reset_at: timestamp(r.next_target_reset_at),
    }
}

fn account_warmup(view: &AccountWarmupView) -> AccountWarmup {
    AccountWarmup {
        account: named(view.account, Some(&view.name)),
        status: match view.status {
            CoreState::Never => WarmupState::Never,
            CoreState::Running => WarmupState::Running,
            CoreState::Ok => WarmupState::Ok,
            CoreState::Error => WarmupState::Error,
            CoreState::NotApplicable => WarmupState::NotApplicable,
        },
        last_warmed_at: optional_timestamp(view.last_warmed_at),
        started_at: optional_timestamp(view.started_at),
        duration_ms: view.duration_ms,
        error: view.error.as_ref().map(|e| Text::new(e.as_str())),
    }
}
