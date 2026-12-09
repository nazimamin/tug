//! Tests of settings-file reloads using a temporary config directory.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use tug_config::ClientMode;
use tug_domain::{AccountThresholds, AdvisorEligibility, Bucket, RestartSetting};

use super::*;
use crate::EventLogging;
use crate::event::Stamped;
use crate::flight::Step;
use crate::net::Limits;
use crate::queue::restart::{DOMAIN_REPORTS, RESTART_KEYS};
use crate::testing::{
    Bench, HOUR, SECOND, START, ask, bench, fresh, lease, settle, spawn_next, spent,
};

/// No storm control, so a request is let out as soon as it is chosen.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// Every non-prober event a subscriber got so far (reloads schedule an
/// asynchronous background probe whose `ProbeFinished` event can arrive
/// independently of the synchronous reload events).
fn received(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<Event> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|stamped| stamped.event.clone())
        .filter(|event| !matches!(event, Event::ProbeFinished { .. }))
        .collect()
}

/// The keys the core's `RestartNeeded` events named.
fn restart_events(events: &[Event]) -> Vec<&'static str> {
    events
        .iter()
        .filter_map(|event| {
            if let Event::RestartNeeded { key } = event {
                Some(*key)
            } else {
                None
            }
        })
        .collect()
}

/// The settings the domain said wait for a restart.
fn domain_restarts(events: &[Event]) -> Vec<RestartSetting> {
    events
        .iter()
        .filter_map(|event| {
            if let Event::Pool(tug_domain::Event::RestartNeeded { setting }) = event {
                Some(*setting)
            } else {
                None
            }
        })
        .collect()
}

/// The pool's threshold for the weekly bucket.
fn weekly_threshold(bench: &Bench) -> f64 {
    bench.core.with(|state, _, _| {
        state
            .pool
            .settings()
            .thresholds()
            .for_bucket(Bucket::Weekly)
            .value()
    })
}

/// Lets the watcher take its first look at the file, which comes at once,
/// so that what a test writes after it is a change the watcher sees, and
/// reloads only once it has held still, after the test's own reload.
async fn first_look() {
    tokio::time::sleep(SECOND).await;
}

/// A reload applies threshold and event-logging changes immediately while
/// reporting restart-only keys (like `pool.hold_seconds`) once without
/// duplicating the domain event. Restoring the startup value clears the
/// restart warning.
#[tokio::test(start_paused = true)]
async fn a_changed_threshold_applies_on_reload_and_a_changed_hold_says_restart() {
    let bench = bench("", vec![fresh(1)]);
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    bench.write_config(
        "[pool]\nswitch_threshold = 0.9\nhold_seconds = 600\n[proxy]\nevent_logging = \"block\"\n",
    );
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: vec!["pool.hold_seconds"]
        }
    );
    assert!((weekly_threshold(&bench) - 0.9).abs() < f64::EPSILON);
    assert_eq!(bench.core.event_logging(), EventLogging::Block);
    assert_eq!(bench.core.server().0.hold(), Duration::ZERO);
    let told = received(&mut events);
    assert_eq!(domain_restarts(&told), [RestartSetting::Hold]);
    assert_eq!(restart_events(&told), [""; 0]);
    assert_eq!(told.last(), Some(&Event::Reloaded));

    bench.write_config("[pool]\nswitch_threshold = 0.9\n[proxy]\nevent_logging = \"show\"\n");
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    assert_eq!(bench.core.event_logging(), EventLogging::Show);
    let told = received(&mut events);
    assert_eq!(domain_restarts(&told), []);
    assert_eq!(told.last(), Some(&Event::Reloaded));
}

/// Every restart-only setting is reported in `tug-config`'s table order and
/// stays at its startup value, while live-reloaded pool, account, proxy, and
/// display settings take effect immediately.
#[tokio::test(start_paused = true)]
async fn each_kind_of_key_takes_effect_as_its_table_says() {
    let bench = bench("", vec![fresh(1)]);
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    bench.write_config(
        r#"testing = true

[pool]
switch_threshold = 0.9
hold_seconds = 600
prefer_soonest_weekly_reset = true
switch_on_session_reset = false
advisor_eligibility = "prefer"
distribute_sessions = "adaptive"
persist_session_affinity = true
max_held = 8

[pool.storm_ramp]
enabled = false
start = 2
step = 2
step_ms = 500
window_ms = 1000

[pool.adaptive_distribution]
max_sample_age_ms = 3600000
lookahead_ms = 7200000
burn_window_ms = 900000
burn_alpha = 0.25
min_reserve = 0.04
max_reserve = 0.25
initial_burn_rate = 0.0000002
initial_conc_cap = 5.0
min_conc_cap = 2.0
max_conc_cap = 12.0
conc_backoff = 0.4
conc_backoff_to = 0.7
conc_growth = 0.1
max_burn_boost = 3.5
scoring = "pressure"
pressure_five_hour = true
five_hour_soft_margin = 0.1

[pool.expiry_routing]
enabled = true
tolerance = 1.6
preempt = true
reclaim_hours = 18.0
reclaim_across_organizations = true

[proxy]
port = 4000
host = "::1"
default_client_mode = "base-url"
terminal_only = true
http1_only = true
max_body_bytes = 1024
event_logging = "show"
upstream_headers_timeout_ms = 1000
upstream_body_timeout_ms = 1000
upstream_max_sockets = 8
upstream_max_queue = 8
upstream_queue_timeout_ms = 1000
drain_timeout_seconds = 15
trust_loopback = false
log_dir = "/tmp/tug-test-logs"
log_level = "headers"
log_max_body_bytes = 4096
log_retention_hours = 24
upstream = "https://gateway.example/anthropic"

[control]
enabled = true
host = "::1"
port = 3459

[proxy.session_titles]
enabled = false
width = 24

[display]
quota_bar_percent = true
quota_bar_stretch = true
account_sort = "weekly-reset"

[accounts.account-1]
priority = 3
switch_threshold = 0.5
display_order = 2

[test]
upstream = "http://127.0.0.1:8080"
codex_upstream = "http://127.0.0.1:8081"
callback_upstream = "http://127.0.0.1:8082"
sx_api_base = "http://127.0.0.1:8083"
cost_report_upstream = "http://127.0.0.1:8084"
allow_loopback = true
token_endpoint = "http://127.0.0.1:8080/v1/oauth/token"
codex_token_endpoint = "http://127.0.0.1:8081/oauth/token"
seed = "/seed.json"
keychain_binary = "/bin/true"
"#,
    );
    let Reloaded::InForce { restart } = bench.core.reload().await.unwrap() else {
        panic!("refused");
    };
    assert_eq!(restart, RESTART_KEYS);
    let told = received(&mut events);
    let core_says: Vec<&str> = RESTART_KEYS
        .into_iter()
        .filter(|key| !DOMAIN_REPORTS.contains(key))
        .collect();
    assert_eq!(restart_events(&told), core_says);
    assert_eq!(
        domain_restarts(&told),
        [
            RestartSetting::Hold,
            RestartSetting::Ramp,
            RestartSetting::Adaptive,
        ]
    );

    // What waits for a restart.
    let (view, _) = bench.core.server();
    assert_eq!((view.hold(), view.testing()), (Duration::ZERO, false));
    assert_eq!(bench.core.net().limits(), Limits::default());
    assert_eq!(bench.core.inner().max_held, 256);
    let ramp = bench
        .core
        .with(|state, _, _| state.pool.settings().ramp().enabled());
    assert!(ramp);

    // What applies at once.
    assert!((weekly_threshold(&bench) - 0.9).abs() < f64::EPSILON);
    let settings = bench.core.with(|state, _, _| *state.pool.settings());
    assert!(settings.prefer_soonest_weekly_reset());
    assert!(!settings.switch_on_session_reset());
    assert_eq!(settings.advisor(), AdvisorEligibility::Prefer);
    let (priority, thresholds) = bench.core.with(|state, _, _| {
        let account = state.pool.account(id(1)).unwrap();
        (account.priority(), account.thresholds())
    });
    assert_eq!(priority, 3);
    assert_ne!(thresholds, AccountThresholds::Inherit);
    assert!(
        told.contains(&Event::Pool(tug_domain::Event::PriorityChanged {
            account: id(1)
        }))
    );
    assert_eq!(view.client_mode(), ClientMode::BaseUrl);
    assert_eq!(bench.core.event_logging(), EventLogging::Show);
    let titles = bench
        .core
        .with(|state, _, _| state.file.config().proxy().session_titles_enabled());
    assert!(!titles);
    assert_eq!(told.last(), Some(&Event::Reloaded));

    // Read again with nothing changed, the keys that wait are named again.
    let again = bench.core.reload().await.unwrap();
    assert_eq!(
        again,
        Reloaded::InForce {
            restart: RESTART_KEYS.to_vec()
        }
    );
}

/// A config file that fails validation leaves active settings unchanged,
/// records the fault, and emits `ReloadRefused` without echoing raw string
/// values. A subsequent valid file clears the fault.
#[tokio::test(start_paused = true)]
async fn a_file_that_fails_its_check_leaves_the_settings_in_force() {
    let bench = bench("[pool]\nswitch_threshold = 0.9\n", vec![fresh(1)]);
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    for broken in [
        "[pool]\nswitch_threshold = 0.5\nhold_seconds = -5\n",
        "[pool]\nswitch_threshold = 0.5\nhold_secnds = 5\n",
        "[pool\nswitch_threshold = 0.5\n",
    ] {
        bench.write_config(broken);
        let reloaded = bench.core.reload().await.unwrap();
        let Reloaded::Refused { fault } = reloaded else {
            panic!("taken: {broken}");
        };
        assert_eq!(bench.core.server().0.config_fault(), Some(fault.as_str()));
        assert!((weekly_threshold(&bench) - 0.9).abs() < f64::EPSILON);
        assert_eq!(received(&mut events), [Event::ReloadRefused]);
    }
    bench.write_config("[pool]\nhold_seconds = -5\n");
    let Reloaded::Refused { fault } = bench.core.reload().await.unwrap() else {
        panic!("taken");
    };
    assert_eq!(
        fault,
        "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not -5"
    );

    bench.write_config("[pool]\nswitch_threshold = 0.5\n");
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    assert_eq!(bench.core.server().0.config_fault(), None);
    assert!((weekly_threshold(&bench) - 0.5).abs() < f64::EPSILON);
    assert_eq!(received(&mut events).last(), Some(&Event::Reloaded));
}

/// A reload wakes held requests immediately: raising the switch threshold lets
/// a request held on a spent account proceed at once without waiting for the
/// recheck timer.
#[tokio::test(start_paused = true)]
async fn a_reload_while_requests_are_held_lets_them_out_under_the_new_settings() {
    let config = format!("[pool]\nhold_seconds = 600\n{NO_RAMP}");
    let bench = bench(&config, vec![spent(1, START + 2 * HOUR)]);
    first_look().await;
    let mut recheck = bench.open(ask(None));
    let _out = lease(recheck.next().await);
    let held = spawn_next(bench.open(ask(None)));
    settle().await;
    assert_eq!(bench.core.server().0.held(), 1);
    assert!(!held.is_finished());

    let raised = format!("[pool]\nhold_seconds = 600\nswitch_threshold = 1.0\n{NO_RAMP}");
    bench.write_config(&raised);
    let began = tokio::time::Instant::now();
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    let (_flight, step, at) = held.await.unwrap();
    assert_eq!(lease(step).account(), id(1));
    assert_eq!(at, began);
    assert_eq!(bench.core.server().0.held(), 0);
}

/// `pool.max_held` bounds the requests held at once, read at start: with a
/// limit of 2, a third request that would be held is refused with the
/// seconds to its next look. A reload that raises the limit says it waits
/// for a restart, and the limit stays.
#[tokio::test(start_paused = true)]
async fn the_limit_on_held_requests_follows_its_setting_and_waits_for_a_restart() {
    let config = format!("[pool]\nhold_seconds = 600\nmax_held = 2\n{NO_RAMP}");
    let bench = bench(&config, vec![spent(1, START + 2 * HOUR)]);
    first_look().await;
    let mut recheck = bench.open(ask(None));
    let _out = lease(recheck.next().await);
    let _held: Vec<_> = (0..2).map(|_| spawn_next(bench.open(ask(None)))).collect();
    settle().await;
    assert_eq!(bench.core.server().0.held(), 2);
    let mut refused = bench.open(ask(None));
    let step = refused.next().await;
    assert!(
        matches!(step, Step::HeldFull { retry_after: 60 }),
        "{step:?}"
    );

    bench.write_config(&format!(
        "[pool]\nhold_seconds = 600\nmax_held = 3\n{NO_RAMP}"
    ));
    let reloaded = bench.core.reload().await.unwrap();
    assert_eq!(
        reloaded,
        Reloaded::InForce {
            restart: vec!["pool.max_held"]
        }
    );
    let mut still = bench.open(ask(None));
    let step = still.next().await;
    assert!(matches!(step, Step::HeldFull { .. }), "{step:?}");
    assert_eq!(bench.core.server().0.held(), 2);
}
