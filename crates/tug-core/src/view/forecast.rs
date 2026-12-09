//! Per-account window forecasts and 60-second-cached fleet outage forecast and
//! week-ahead timeline views.

use std::collections::BTreeMap;

use tug_domain::{
    Account, AccountId, AccountName, AccountTimelineState, BUSIER_LOAD_FACTOR, Bucket,
    BucketThresholds, FleetAccount, FleetForecast, Outage, Provider, Time, WindowForecast,
    WindowForecastInput, fleet_timeline, forecast_fleet, forecast_window, outside_spend_key,
};
use tug_providers::plan_weight;

use crate::core::State;

/// Week-ahead fleet simulation timeline keyed by account, including the 1.25x
/// busier scenario.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetTimelineView {
    /// Simulation start (`now`).
    pub from: Time,
    /// Simulation end (`now + 7d`).
    pub to: Time,
    /// Per-account state transitions in pool order.
    pub accounts: Vec<(AccountId, AccountName, Vec<AccountTimelineState>)>,
    /// Fleet-wide outages at 1.0x measured load.
    pub outages: Vec<Outage>,
    /// Multiplier for the busier scenario (`1.25`).
    pub busier_load_factor: f64,
    /// Fleet-wide outages at `busier_load_factor`.
    pub busier_outages: Vec<Outage>,
}

/// Cached fleet forecast and week-ahead timeline, refreshed at most once per
/// minute per [`QuotaSeries`](tug_domain::QuotaSeries) revision.
#[derive(Debug, Clone)]
pub(crate) struct FleetCache {
    revision: u64,
    minute_bucket: i64,
    forecast: Option<FleetForecast>,
    timeline: Option<FleetTimelineView>,
}

/// Computes per-window forecasts for `account` at `now`.
pub(crate) fn account_forecasts(
    state: &State,
    account: &Account,
    now: Time,
) -> BTreeMap<String, WindowForecast> {
    if !account.is_subscription() {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    let quota = account.quota();
    push_dedicated(
        state,
        account,
        quota.weekly(),
        Bucket::Weekly,
        "unified7d",
        &["unified7d"],
        now,
        &mut out,
    );
    push_dedicated(
        state,
        account,
        quota.fable(),
        Bucket::Fable,
        "unified7dFable",
        &["unified7dFable", "scoped:fable"],
        now,
        &mut out,
    );
    push_dedicated(
        state,
        account,
        quota.sonnet(),
        Bucket::Sonnet,
        "unified7dSonnet",
        &["unified7dSonnet", "scoped:sonnet"],
        now,
        &mut out,
    );
    push_scoped_forecasts(state, account, now, &mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn push_dedicated(
    state: &State,
    account: &Account,
    window: &tug_domain::Window,
    bucket: Bucket,
    key: &str,
    learner_keys: &[&str],
    now: Time,
    out: &mut BTreeMap<String, WindowForecast>,
) {
    let Some(seen) = window.reading() else {
        return;
    };
    let rate = learner_keys
        .iter()
        .find_map(|k| state.pool.burn_rates().learned_rate(account.id(), k));
    out.insert(
        key.to_owned(),
        forecast_window(WindowForecastInput {
            utilization: Some(seen.value().value()),
            threshold: effective_threshold(state, account, bucket),
            rate_per_ms: rate,
            resets_at: window.resets_at(),
            seen_at: Some(seen.at()),
            now,
        }),
    );
}

fn push_scoped_forecasts(
    state: &State,
    account: &Account,
    now: Time,
    out: &mut BTreeMap<String, WindowForecast>,
) {
    let th = effective_threshold(state, account, Bucket::Weekly);
    for scoped in account.quota().scoped_weekly() {
        let raw_key = format!("scoped:{}", scoped.family().as_str());
        let key = outside_spend_key(&raw_key).to_owned();
        if out.contains_key(&key) {
            continue;
        }
        let Some(seen) = scoped.window().reading() else {
            continue;
        };
        let burn = state.pool.burn_rates();
        let rate = burn
            .learned_rate(account.id(), &key)
            .or_else(|| burn.learned_rate(account.id(), &raw_key));
        let seen_at = Some(seen.at())
            .or_else(|| burn.last_reading_at(account.id(), &key))
            .or_else(|| burn.last_reading_at(account.id(), &raw_key));
        out.insert(
            key,
            forecast_window(WindowForecastInput {
                utilization: Some(seen.value().value()),
                threshold: th,
                rate_per_ms: rate,
                resets_at: scoped.window().resets_at(),
                seen_at,
                now,
            }),
        );
    }
}

/// Returns `(fleet_forecast, fleet_timeline)` for `state` at `now`, refreshing
/// the 60-second cache when the series revision or minute bucket advances.
pub(crate) fn fleet_forecasts(
    state: &mut State,
    now: Time,
) -> (Option<FleetForecast>, Option<FleetTimelineView>) {
    let revision = state.quota_series.revision();
    let minute_bucket = now.as_millis().div_euclid(60_000);
    if let Some(cached) = &state.fleet_cache
        && cached.revision == revision
        && cached.minute_bucket == minute_bucket
    {
        return (cached.forecast, cached.timeline.clone());
    }
    let (fleet_accounts, thresholds, names) = build_fleet_inputs(state);
    let series = state.quota_series.all();
    let forecast = forecast_fleet(series, &fleet_accounts, &thresholds, now);
    let timeline = fleet_timeline(series, &fleet_accounts, &thresholds, now, 1.0).map(|base| {
        let busier_outages = fleet_timeline(
            series,
            &fleet_accounts,
            &thresholds,
            now,
            BUSIER_LOAD_FACTOR,
        )
        .map_or_else(Vec::new, |b| b.outages);
        let accounts = base
            .accounts
            .into_iter()
            .filter_map(|(id, states)| Some((id, names.get(&id)?.clone(), states)))
            .collect();
        FleetTimelineView {
            from: base.from,
            to: base.to,
            accounts,
            outages: base.outages,
            busier_load_factor: BUSIER_LOAD_FACTOR,
            busier_outages,
        }
    });
    state.fleet_cache = Some(FleetCache {
        revision,
        minute_bucket,
        forecast,
        timeline: timeline.clone(),
    });
    (forecast, timeline)
}

fn build_fleet_inputs(
    state: &State,
) -> (
    Vec<FleetAccount>,
    BTreeMap<AccountId, BucketThresholds>,
    BTreeMap<AccountId, AccountName>,
) {
    let mut fleet_accounts = Vec::new();
    let mut thresholds = BTreeMap::new();
    let mut names = BTreeMap::new();
    for account in state.pool.accounts() {
        if account.provider() != Provider::Anthropic
            || !account.is_subscription()
            || account.disabled()
        {
            continue;
        }
        if state.quota_series.samples(account.id()).is_empty() {
            continue;
        }
        let quota = account.quota();
        fleet_accounts.push(FleetAccount {
            id: account.id(),
            weekly: quota.weekly().reading().map(|r| r.value().value()),
            weekly_resets_at: quota.weekly().resets_at(),
            five_hour: quota.five_hour().reading().map(|r| r.value().value()),
            five_hour_resets_at: quota.five_hour().resets_at(),
            weight: plan_weight(account.plan()),
        });
        thresholds.insert(
            account.id(),
            BucketThresholds {
                weekly: effective_threshold(state, account, Bucket::Weekly),
                five_hour: effective_threshold(state, account, Bucket::FiveHour),
            },
        );
        names.insert(account.id(), account.name().clone());
    }
    (fleet_accounts, thresholds, names)
}

fn effective_threshold(state: &State, account: &Account, bucket: Bucket) -> f64 {
    account
        .thresholds()
        .resolve(bucket, state.pool.settings().thresholds())
        .value()
}
