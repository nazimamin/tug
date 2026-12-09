//! The server's state: `GET /v1/server`.

use std::net::SocketAddr;

use tug_core::{AdaptiveStatRow, CurrentView, EventId, NextView, ServerView, Time};
use tug_domain::Narrowing as DomainNarrowing;
use tug_protocol::{
    API_REVISION, AdaptiveAccountStats, CallerInfo, ClientMode, CompactStatus, Counts,
    CurrentAccount, Narrowing, NextAccount, ProxyState, ServerState, SessionCounts, Text,
};

use super::account::named;
use super::{count, family, provider, timestamp};
use crate::routes::CAPABILITIES;

/// What `GET /v1/server` says of the proxy that the core's views cannot:
/// where it listens, its authority's certificate, and optional TCP control URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyFacts {
    pub(crate) address: SocketAddr,
    pub(crate) authority_certificate: String,
    pub(crate) authority_renews_from: Time,
    pub(crate) control_url: Option<String>,
}

/// `GET /v1/server`.
pub(crate) fn state(
    view: &ServerView,
    last: EventId,
    proxy: &ProxyFacts,
    caller: Option<CallerInfo>,
) -> ServerState {
    let upstream = view.upstream();
    let (known, active) = view.sessions();
    ServerState {
        version: Text::new(view.version()),
        api_revision: API_REVISION,
        capabilities: CAPABILITIES.iter().map(|&word| Text::new(word)).collect(),
        pid: view.pid(),
        started_at: timestamp(view.started_at()),
        run: Text::new(&view.run().to_string()),
        testing: view.testing(),
        proxy: ProxyState {
            address: proxy.address,
            default_client_mode: client_mode(view.client_mode()),
            hold_seconds: view.hold().as_secs(),
            authority_certificate: proxy.authority_certificate.clone(),
            authority_renews_from: timestamp(proxy.authority_renews_from),
        },
        current: view.current().iter().map(current).collect(),
        counts: Counts {
            accounts: count(view.accounts()),
            requests_in_flight: view.in_flight(),
            requests_held: count(view.held()),
            upstream_active: upstream.active(),
            upstream_queued: upstream.queued(),
            dropped_records: view.dropped_records(),
            store_dropped_records: view.store_dropped(),
            store_failed_records: view.store_failed(),
            credentials_unsaved: count(view.unsaved_credentials()),
        },
        // The full form, as in `Settings.file.fault`.
        config_fault: view.config_fault().map(Text::new),
        thresholds: super::settings::thresholds(view.thresholds()),
        next: view.next().iter().map(next).collect(),
        narrowing: view
            .narrowing()
            .iter()
            .map(|(provider, kept)| narrowing(*provider, kept))
            .collect(),
        sessions: SessionCounts {
            known: count(known),
            active: count(active),
        },
        stall_count: view.stall_count(),
        max_lag_ms: view.max_lag_ms(),
        probe: Some(super::probe::status(view.probe())),
        fleet_forecast: super::probe::fleet_forecast(view.fleet_forecast()),
        fleet_timeline: super::probe::fleet_timeline(view.fleet_timeline()),
        compact_before_switch: Some({
            let compact = view.compact_before_switch();
            CompactStatus {
                enabled: compact.enabled,
                margin: compact.margin,
                min_body_bytes: u64::try_from(compact.min_body_bytes).unwrap_or(u64::MAX),
                cooldown_seconds: compact.cooldown_seconds,
                asked: compact.asked,
            }
        }),
        distribute_mode: super::settings::distribution_mode(view.distribute_mode()),
        draining_count: count(view.draining_count()),
        adaptive: view.adaptive().iter().map(adaptive_stat).collect(),
        expiry_routing: Some(super::settings::expiry_routing(view.expiry_routing())),
        warmup: Some(super::warmup::status(view.warmup())),
        callback_sync: Some(crate::routes::callback::map_summary(view.callback_sync())),
        drain: super::clients::drain_status(view.drain()),
        drain_timeout_seconds: view.drain_timeout_seconds(),
        client_limits: view
            .client_limits()
            .iter()
            .map(super::clients::limit)
            .collect(),
        caller,
        control_url: proxy.control_url.as_deref().map(Text::new),
        starved_max: view.starved_max(),
        upstream_proxy: Some(super::settings::upstream_proxy_status(
            view.upstream_proxy(),
        )),
        sx: Some(super::settings::sx_status_out(view.sx())),
        last_event: Text::new(&last.to_string()),
    }
}

fn adaptive_stat(row: &AdaptiveStatRow) -> AdaptiveAccountStats {
    AdaptiveAccountStats {
        account: u64::from(row.account),
        provider: provider(row.provider),
        bucket: Text::new(&row.bucket),
        window: Text::new(&row.window),
        competing: row.competing,
        sessions: row.sessions,
        in_flight: row.in_flight,
        utilization: row.utilization,
        headroom: row.headroom,
        threshold: row.threshold,
        plan_weight: row.plan_weight,
        reserve: row.reserve,
        conc_cap: row.conc_cap,
        scoring: super::settings::adaptive_scoring(row.scoring),
        placement_pressure: row.placement_pressure,
        five_hour_factor: row.five_hour_factor,
        score: row.score,
        weight: row.weight,
        next: row.next,
    }
}

fn current(view: &CurrentView) -> CurrentAccount {
    CurrentAccount {
        provider: provider(view.provider()),
        account: view.account().map(|(id, name)| named(id, Some(name))),
        chosen: view.chosen(),
    }
}

/// Where the next request of one family would go.
fn next(view: &NextView) -> NextAccount {
    NextAccount {
        provider: provider(view.provider()),
        family: family(view.family()),
        account: view.account().map(|(id, name)| named(id, Some(name))),
    }
}

/// The last advisor that left accounts out.
fn narrowing(provider: tug_core::Provider, kept: &DomainNarrowing) -> Narrowing {
    Narrowing {
        provider: self::provider(provider),
        model: Text::new(kept.model().as_str()),
        eligible: kept.eligible(),
        of: kept.of(),
        at: timestamp(kept.at()),
    }
}

fn client_mode(mode: tug_core::ClientMode) -> ClientMode {
    match mode {
        tug_core::ClientMode::Mitm => ClientMode::Mitm,
        tug_core::ClientMode::BaseUrl => ClientMode::BaseUrl,
    }
}
