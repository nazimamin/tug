//! Mapping between core/domain prober, outside-spend, and forecast views and
//! their `tug-protocol` wire types.

use std::collections::BTreeMap;

use tug_core::{
    AccountProbeView, FleetTimelineView, ProbeState as CoreProbeState, ProbeStatusView,
};
use tug_domain::{
    AccountTimelineState as DomainTimelineState, BoundBy as DomainBoundBy,
    FleetForecast as DomainFleetForecast, Outage as DomainOutage,
    OutsideSpendState as DomainOutsideState, OutsideSpendView, ResetCredits as DomainResetCredits,
    ScopedWeekly as DomainScopedWeekly, Spend as DomainSpend,
    SubscriptionLost as DomainSubscriptionLost, WindowForecast as DomainWindowForecast,
};
use tug_protocol::{
    AccountProbe, AccountTimeline, AccountTimelineState, BoundBy, BusierTimeline, FleetForecast,
    FleetTimeline, Outage, OutsideSpend, OutsideSpendState, ProbeState, ProbeStatus, QuotaWindow,
    ResetCredits, ScopedWeekly, Spend, SubscriptionLost, Text, WindowForecast,
};

use super::account::named;
use super::{optional_timestamp, timestamp};

/// Maps [`ProbeStatusView`] onto [`ProbeStatus`].
pub(crate) fn status(view: &ProbeStatusView) -> ProbeStatus {
    ProbeStatus {
        enabled: view.enabled,
        interval_seconds: view.interval_seconds,
        running: view.running,
        last_run_started_at: optional_timestamp(view.last_run_started_at),
        last_run_finished_at: optional_timestamp(view.last_run_finished_at),
        next_run_at: optional_timestamp(view.next_run_at),
        accounts: view.accounts.iter().map(account_probe).collect(),
    }
}

fn account_probe(view: &AccountProbeView) -> AccountProbe {
    AccountProbe {
        account: named(view.account, Some(&view.name)),
        status: match view.status {
            CoreProbeState::Never => ProbeState::Never,
            CoreProbeState::Running => ProbeState::Running,
            CoreProbeState::Ok => ProbeState::Ok,
            CoreProbeState::Error => ProbeState::Error,
            CoreProbeState::Timeout => ProbeState::Timeout,
            CoreProbeState::NotApplicable => ProbeState::NotApplicable,
        },
        last_probed_at: optional_timestamp(view.last_probed_at),
        started_at: optional_timestamp(view.started_at),
        duration_ms: view.duration_ms,
        error: view.error.as_ref().map(|e| Text::new(e.as_str())),
    }
}

/// Maps domain [`DomainSpend`] onto [`Spend`].
pub(crate) fn spend(s: &DomainSpend) -> Spend {
    Spend {
        enabled: s.enabled,
        used_minor: s.used_minor,
        limit_minor: s.limit_minor,
        currency: s.currency.as_ref().map(|t| Text::new(t.as_str())),
        exponent: s.exponent,
        user_disabled: s.user_disabled,
        disabled_reason: s.disabled_reason.as_ref().map(|t| Text::new(t.as_str())),
    }
}

/// Maps domain [`DomainResetCredits`] onto [`ResetCredits`].
pub(crate) fn reset_credits(c: DomainResetCredits) -> ResetCredits {
    ResetCredits {
        available: c.available,
        applicable: c.applicable,
        expires_at: optional_timestamp(c.expires_at),
        fable: c.fable,
        fable_expires_at: optional_timestamp(c.fable_expires_at),
        seen_at: timestamp(c.seen_at),
    }
}

/// Maps domain [`DomainSubscriptionLost`] onto [`SubscriptionLost`].
pub(crate) fn subscription_lost(lost: &DomainSubscriptionLost) -> SubscriptionLost {
    SubscriptionLost {
        plan: Text::new(lost.plan().as_str()),
        since: timestamp(lost.since()),
    }
}

/// Maps domain [`DomainScopedWeekly`] onto [`ScopedWeekly`].
pub(crate) fn scoped_weekly(scoped: &DomainScopedWeekly) -> ScopedWeekly {
    let reading = scoped.window().reading();
    ScopedWeekly {
        family: Text::new(scoped.family().as_str()),
        window: QuotaWindow {
            used: reading.map(|s| s.value().value()),
            resets_at: optional_timestamp(scoped.window().resets_at()),
            seen_at: optional_timestamp(reading.map(|s| s.at())),
        },
    }
}

/// Maps outside-spend views map onto wire format.
pub(crate) fn outside_spend_map(
    map: &BTreeMap<String, OutsideSpendView>,
) -> BTreeMap<String, OutsideSpend> {
    map.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                OutsideSpend {
                    share: v.share,
                    state: match v.state {
                        DomainOutsideState::Measured => OutsideSpendState::Measured,
                        DomainOutsideState::NotMeasurable => OutsideSpendState::NotMeasurable,
                        DomainOutsideState::NotObserved => OutsideSpendState::NotObserved,
                    },
                    since: optional_timestamp(v.since),
                },
            )
        })
        .collect()
}

/// Maps per-window forecast views map onto wire format.
pub(crate) fn window_forecast_map(
    map: &BTreeMap<String, DomainWindowForecast>,
) -> BTreeMap<String, WindowForecast> {
    map.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                WindowForecast {
                    rate_per_hour: v.rate_per_hour,
                    threshold: v.threshold,
                    reaches_threshold_at: optional_timestamp(v.reaches_threshold_at),
                    resets_at: optional_timestamp(v.resets_at),
                },
            )
        })
        .collect()
}

/// Maps optional [`DomainFleetForecast`] onto [`FleetForecast`].
pub(crate) fn fleet_forecast(f: Option<DomainFleetForecast>) -> Option<FleetForecast> {
    f.map(|f| FleetForecast {
        all_out_at: timestamp(f.all_out_at),
        first_back_at: optional_timestamp(f.first_back_at),
        bound_by: bound_by(f.bound_by),
        rate_per_day: f.rate_per_day,
    })
}

/// Maps optional [`FleetTimelineView`] onto [`FleetTimeline`].
pub(crate) fn fleet_timeline(t: Option<&FleetTimelineView>) -> Option<FleetTimeline> {
    t.map(|t| FleetTimeline {
        from: timestamp(t.from),
        to: timestamp(t.to),
        accounts: t
            .accounts
            .iter()
            .map(|(id, name, states)| AccountTimeline {
                account: named(*id, Some(name)),
                states: states.iter().map(timeline_state).collect(),
            })
            .collect(),
        outages: t.outages.iter().map(outage).collect(),
        busier: BusierTimeline {
            load_factor: t.busier_load_factor,
            outages: t.busier_outages.iter().map(outage).collect(),
        },
    })
}

fn bound_by(bound: DomainBoundBy) -> BoundBy {
    match bound {
        DomainBoundBy::Weekly => BoundBy::Weekly,
        DomainBoundBy::FiveHour => BoundBy::FiveHour,
    }
}

fn timeline_state(s: &DomainTimelineState) -> AccountTimelineState {
    AccountTimelineState {
        at: timestamp(s.at),
        usable: s.usable,
        bucket: s.bucket.map(bound_by),
    }
}

fn outage(o: &DomainOutage) -> Outage {
    Outage {
        from: timestamp(o.from),
        to: optional_timestamp(o.to),
    }
}
