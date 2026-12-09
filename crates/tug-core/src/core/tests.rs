//! Tests of the state, its lock, the start and the launch records.

use sha2::{Digest, Sha256};
use tug_domain::{
    AccountId, ErrorCode, Health, MoveWhy, Provider, Readings, Record, RestEndedHow, Text,
};

use super::*;
use crate::flight::After;
use crate::launch::LaunchId;
use crate::testing::{
    DAY, SECOND, START, Setup, ask, batched, bench, credential, fable, fresh, id, lease, ok,
    refused_until, session, spent, stated,
};

/// Every event a subscriber got so far.
fn received(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<Arc<Stamped>> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// A 200 that states the week at `used`.
fn week_at(used: f64) -> tug_domain::Head {
    ok(Readings {
        weekly: stated(used, START + 6 * DAY),
        ..Readings::default()
    })
}

/// Each event receives the next monotonic sequence number inside the pool lock,
/// so event IDs follow the exact order of state changes. A subscriber gets the
/// latest event ID at subscribe time and every subsequent event without gaps.
#[tokio::test(start_paused = true)]
async fn events_are_numbered_in_the_order_the_pool_changed() {
    let bench = bench("", vec![spent(1, START + DAY), fresh(2)]);
    let (last, mut events) = bench.core.subscribe();
    // Starting moved the pool to the account that can serve.
    assert_eq!(last.seq, 1);

    let mut flight = bench.open(ask(Some("one")));
    let sent = lease(flight.next().await);
    assert_eq!(sent.account(), id(2));
    let now = bench.now();
    let _ = flight.head(sent, refused_until(now + SECOND, now));
    tokio::time::sleep(2 * SECOND).await;
    drop(flight);
    let mut again = bench.open(ask(Some("one")));
    let _ = again.next().await;

    let got = received(&mut events);
    let seqs: Vec<u64> = got.iter().map(|stamped| stamped.id.seq).collect();
    let expected: Vec<u64> = (2..).take(got.len()).collect();
    assert_eq!(seqs, expected);
    assert!(got.iter().all(|stamped| stamped.id.run == last.run));
    let kinds: Vec<&Event> = got.iter().map(|stamped| &stamped.event).collect();
    let seen = Event::SessionSeen {
        session: session("one"),
        launch: None,
    };
    let resting = |event: &&Event| {
        matches!(
            event,
            Event::Pool(tug_domain::Event::Resting { account, .. }) if *account == id(2)
        )
    };
    let ended = |event: &&Event| {
        matches!(
            event,
            Event::Pool(tug_domain::Event::RestEnded { account, how: RestEndedHow::Expired })
                if *account == id(2)
        )
    };
    assert_eq!(kinds.first(), Some(&&seen));
    let rest = kinds.iter().position(resting);
    let end = kinds.iter().position(ended);
    assert!(rest.is_some() && rest < end, "{kinds:?}");
    let at: Vec<Time> = got.iter().map(|stamped| stamped.at).collect();
    assert!(at.windows(2).all(|pair| pair[0] <= pair[1]), "{at:?}");
}

/// Batched records for one account reach the store channel in state-change
/// order because they are enqueued while holding the pool lock.
#[tokio::test(start_paused = true)]
async fn records_of_one_account_reach_the_channel_in_order() {
    let mut bench = bench("", vec![fresh(1)]);
    let _ = batched(&mut bench.saves);
    for used in [0.3, 0.4, 0.5] {
        let mut flight = bench.open(ask(None));
        let sent = lease(flight.next().await);
        let _ = flight.head(sent, week_at(used));
    }
    let weekly: Vec<f64> = batched(&mut bench.saves)
        .into_iter()
        .filter_map(|record| match record {
            Record::Quota { account, quota } if account == id(1) => quota.weekly().reading(),
            Record::Quota { .. }
            | Record::Added(_)
            | Record::Removed(_)
            | Record::Renamed { .. }
            | Record::Disabled { .. }
            | Record::Cordoned { .. }
            | Record::RuleSaved(_)
            | Record::RuleRemoved { .. }
            | Record::Plan { .. }
            | Record::Rests { .. }
            | Record::Current { .. }
            | Record::SubscriptionLost { .. } => None,
        })
        .map(|seen| seen.value().value())
        .collect();
    assert_eq!(weekly, [0.3, 0.4, 0.5]);
}

/// When the store falls behind and its save channel fills, batched records are
/// dropped and counted without blocking the request path.
#[tokio::test(start_paused = true)]
async fn a_full_save_channel_drops_batched_records_and_counts_them() {
    let mut bench = bench("", vec![fresh(1)]);
    let _ = batched(&mut bench.saves);
    for index in 1..=SAVE_CHANNEL_CAPACITY + 76 {
        let mut flight = bench.open(ask(None));
        let out = lease(flight.next().await);
        let used = f64::from(u32::try_from(index).unwrap()) / 10_000.0;
        assert_eq!(flight.head(out, week_at(used)), After::Relay);
    }
    let dropped = bench.core.with(|state, _, _| state.dropped_records);
    // Each flight emits five batched saves: Decision, Record::Quota, BurnRate,
    // OutsideSpend, and Usage.
    assert_eq!(
        dropped,
        5 * (SAVE_CHANNEL_CAPACITY + 76) as u64 - SAVE_CHANNEL_CAPACITY as u64
    );
    let kept = std::iter::from_fn(|| bench.saves.try_recv().ok())
        .filter(|save| {
            matches!(
                save,
                Save::Batched(Record::Quota { .. })
                    | Save::Decision(_)
                    | Save::Usage(_)
                    | Save::BurnRate { .. }
                    | Save::OutsideSpend { .. }
            )
        })
        .count();
    assert_eq!(kept, SAVE_CHANNEL_CAPACITY);
}

/// An account restored without a credential on disk starts in error (even if
/// previously current) so requests never route to it, and orphaned credentials
/// for unknown accounts are ignored.
#[tokio::test(start_paused = true)]
async fn an_account_with_no_credential_starts_in_error() {
    let logins = vec![(id(1), credential(id(1))), (id(9), credential(id(9)))];
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)])
        .on(2)
        .logins(logins)
        .start();
    let (health, logins) = bench.core.with(|state, _, _| {
        let health = state
            .pool
            .account(id(2))
            .map(|found| found.health().clone());
        let mut logins: Vec<AccountId> = state.logins.keys().copied().collect();
        logins.sort();
        (health, logins)
    });
    let Some(Health::Error(reason)) = health else {
        panic!("not in error: {health:?}");
    };
    let detail = Text::new("no credential on file").unwrap();
    assert_eq!(
        (reason.code(), reason.detail(), reason.since()),
        (ErrorCode::RefreshRejected, &detail, START)
    );
    assert_eq!(logins, [id(1)]);
    let saved = batched(&mut bench.saves);
    let errored = saved.iter().any(|record| {
        matches!(
            record,
            Record::Rests { account, health: Health::Error(_), .. } if *account == id(2)
        )
    });
    assert!(errored, "{saved:?}");

    let mut flight = bench.open(ask(None));
    assert_eq!(lease(flight.next().await).account(), id(1));
}

/// A restored launch is matched by its token hash. Unknown tokens are served
/// without a launch and reported once while still in the 64-entry recent cache.
#[tokio::test(start_paused = true)]
async fn an_unknown_token_is_logged_once() {
    let kept = Launch {
        id: LaunchId::from(7),
        token_hash: Sha256::digest(b"token-seven").into(),
        started_at: START,
        body: (1, serde_json::json!({})),
    };
    let bench = Setup::new("", vec![fresh(1)]).launches(vec![kept]).start();
    let (_, mut events) = bench.core.subscribe();
    let told = |events: &mut broadcast::Receiver<Arc<Stamped>>| {
        received(events)
            .iter()
            .filter(|stamped| stamped.event == Event::UnknownLaunchToken)
            .count()
    };
    assert_eq!(bench.core.launch_of("token-seven"), Some(LaunchId::from(7)));
    assert_eq!(bench.core.launch_of("token-eight"), None);
    assert_eq!(bench.core.launch_of("token-eight"), None);
    assert_eq!(told(&mut events), 1);
    for other in 0..64 {
        let _ = bench.core.launch_of(&format!("other-{other}"));
    }
    assert_eq!(told(&mut events), 64);
    assert_eq!(bench.core.launch_of("token-eight"), None);
    assert_eq!(told(&mut events), 1);
}

/// Routine quota records with `Unblocked::NONE` and non-unblocking pool events
/// (`Moved`, `Resting`, `CreditsHeld`, `BillingRefused`, `EntitlementDenied`)
/// do not wake held pool waiters. Only explicit `Unblocked` scopes and
/// terminal, login, or reload events wake their matching pool scope, and slot
/// releases wake only that account's slot channel.
#[tokio::test(start_paused = true)]
async fn only_a_change_a_waiting_request_could_use_wakes_it() {
    let bench = bench("", vec![fresh(1)]);
    let quiet = [
        Event::Pool(tug_domain::Event::RoutedWithoutAdvisor {
            model: fable().id().clone(),
            served: false,
        }),
        Event::Pool(tug_domain::Event::RecheckSent {
            account: id(1),
            resting: false,
        }),
        Event::Pool(tug_domain::Event::Paused {
            account: id(1),
            until: START,
        }),
        Event::Pool(tug_domain::Event::Moved {
            provider: Provider::Anthropic,
            from: None,
            to: id(1),
            why: MoveWhy::Rotation,
        }),
        Event::Pool(tug_domain::Event::Resting {
            account: id(1),
            until: START,
        }),
        Event::Pool(tug_domain::Event::BillingRefused {
            account: id(1),
            until: START,
        }),
        Event::SessionSeen {
            session: session("s"),
            launch: None,
        },
    ];
    for event in quiet {
        let shared_before = *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Shared)
            .borrow();
        let fable_before = *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Fable)
            .borrow();
        bench
            .core
            .with(|_, changed, _| changed.event(event.clone()));
        assert_eq!(
            *bench
                .core
                .changes(Provider::Anthropic, WakeScope::Shared)
                .borrow(),
            shared_before,
            "{event:?}"
        );
        assert_eq!(
            *bench
                .core
                .changes(Provider::Anthropic, WakeScope::Fable)
                .borrow(),
            fable_before,
            "{event:?}"
        );
    }

    // A routine Record::Quota with Unblocked::NONE wakes neither Shared nor Fable.
    let shared_before = *bench
        .core
        .changes(Provider::Anthropic, WakeScope::Shared)
        .borrow();
    let fable_before = *bench
        .core
        .changes(Provider::Anthropic, WakeScope::Fable)
        .borrow();
    let quota = Changes {
        records: vec![Record::Quota {
            account: id(1),
            quota: tug_domain::Quota::default(),
        }],
        events: Vec::new(),
        unblocked: Unblocked::NONE,
    };
    bench.core.with(|_, changed, _| changed.absorb(quota));
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Shared)
            .borrow(),
        shared_before
    );
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Fable)
            .borrow(),
        fable_before
    );

    // Fable-only unblocking wakes ONLY Fable, not Shared.
    let fable_unblocked = Changes {
        records: Vec::new(),
        events: Vec::new(),
        unblocked: Unblocked::FABLE,
    };
    bench
        .core
        .with(|_, changed, _| changed.absorb(fable_unblocked));
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Shared)
            .borrow(),
        shared_before
    );
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Fable)
            .borrow(),
        fable_before + 1
    );

    // Shared unblocking wakes BOTH Shared and Fable.
    bench.core.with(|_, changed, _| changed.wake_shared());
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Shared)
            .borrow(),
        shared_before + 1
    );
    assert_eq!(
        *bench
            .core
            .changes(Provider::Anthropic, WakeScope::Fable)
            .borrow(),
        fable_before + 2
    );
}

/// A request about to wait marks its wake receiver seen after its own lock
/// hold finishes, so self-triggered changes never wake it while later updates do.
#[tokio::test(start_paused = true)]
async fn a_request_is_not_woken_by_its_own_change() {
    let bench = bench("", vec![fresh(1)]);
    let mut seen = bench.core.changes(Provider::Anthropic, WakeScope::Shared);
    bench
        .core
        .with_seen(&mut seen, |_, changed, _| changed.wake_shared());
    assert!(!seen.has_changed().unwrap());
    bench.core.with(|_, changed, _| changed.wake_shared());
    assert!(seen.has_changed().unwrap());
}

/// Shutdown cancels background tasks and waits for tracked tasks up to its
/// configured timeout and no longer.
#[tokio::test(start_paused = true)]
async fn a_shutdown_cancels_the_tasks_and_waits_up_to_its_limit() {
    let bench = bench("", vec![fresh(1)]);
    let inner = bench.core.inner();
    let cancel = inner.cancel.clone();
    let ended = inner.tasks.spawn(async move {
        cancel.cancelled().await;
        tokio::time::sleep(SECOND).await;
    });
    inner.tasks.spawn(std::future::pending::<()>());
    let began = tokio::time::Instant::now();
    bench.core.shutdown(5 * SECOND).await;
    assert_eq!(began.elapsed(), 5 * SECOND);
    assert!(ended.is_finished());
}

/// A started core exposes its upstream connector targeting the configured
/// origin with limits from `[proxy]`, falling back to defaults for omitted keys.
#[tokio::test(start_paused = true)]
async fn a_started_core_hands_out_a_connector_with_the_limits_its_config_states() {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use crate::net::Limits;
    use crate::testing::upstream;

    let config = "[proxy]\nupstream_max_sockets = 7\nupstream_max_queue = 0\n\
                  upstream_queue_timeout_ms = 250\nupstream_body_timeout_ms = 9000\n";
    let bench = bench(config, vec![fresh(1)]);
    let limits = Limits {
        max_sockets: NonZeroU32::new(7).unwrap(),
        max_queue: 0,
        queue_timeout: Duration::from_millis(250),
        headers_timeout: Limits::default().headers_timeout,
        body_timeout: Duration::from_secs(9),
    };
    assert_eq!(bench.core.net().origin(), &upstream());
    assert_eq!(bench.core.net().limits(), limits);
    assert_eq!(bench.core.net().status().active(), 0);

    let plain = crate::testing::bench("", vec![fresh(1)]);
    assert_eq!(plain.core.net().limits(), Limits::default());
}

/// The connector starts a task, so a core started outside a Tokio runtime
/// says so with the connector's own error, through the crate's one error
/// type.
#[test]
fn a_core_started_outside_a_runtime_says_so() {
    let started = Setup::new("", vec![fresh(1)]).try_start();
    assert!(
        matches!(started, Err(Error::Net(crate::net::Error::NoRuntime))),
        "{:?}",
        started.err()
    );
}

/// Live atomic `Core::wire_policy`: starts from the config in force and
/// reflects live reload changes immediately without taking the pool lock.
#[tokio::test(start_paused = true)]
async fn wire_policy_starts_from_config_and_updates_live_on_reload() {
    let bench = bench("", vec![fresh(1)]);
    assert_eq!(
        bench.core.wire_policy(),
        WirePolicy::pooled(false, true, true)
    );

    bench.write_config(
        "[proxy]\nforward_cookies = true\nstrip_overage_headers = false\nstrip_org_header = false\n",
    );
    let _ = bench.core.reload().await.unwrap();
    assert_eq!(
        bench.core.wire_policy(),
        WirePolicy::pooled(true, false, false)
    );

    bench.write_config("[proxy]\nforward_cookies = false\nstrip_org_header = true\n");
    let _ = bench.core.reload().await.unwrap();
    assert_eq!(
        bench.core.wire_policy(),
        WirePolicy::pooled(false, true, true)
    );
}

#[tokio::test(start_paused = true)]
async fn busy_watch_notifies_only_on_idle_and_busy_edge_transitions() {
    let bench = bench("", vec![fresh(1)]);
    let mut busy = bench.core.busy();
    assert!(!*busy.borrow_and_update());

    let first = bench.open(crate::testing::ask(None));
    assert!(busy.has_changed().unwrap());
    assert!(*busy.borrow_and_update());

    // Opening and closing a second overlapping request keeps busy true with
    // zero extra watch notifications.
    let second = bench.open(crate::testing::ask(None));
    assert!(!busy.has_changed().unwrap());
    drop(second);
    assert!(!busy.has_changed().unwrap());

    // Dropping the last in-flight request transitions busy back to false.
    drop(first);
    assert!(busy.has_changed().unwrap());
    assert!(!*busy.borrow_and_update());
}

#[tokio::test(start_paused = true)]
async fn busy_watch_tracks_transitions_even_before_a_receiver_subscribes() {
    let bench = bench("", vec![fresh(1)]);

    let first = bench.open(crate::testing::ask(None));
    let mut busy = bench.core.busy();
    assert!(*busy.borrow_and_update());

    drop(first);
    assert!(busy.has_changed().unwrap());
    assert!(!*busy.borrow_and_update());

    // Dropping the sole subscriber does not prevent future transitions from
    // updating the stored state for later subscribers.
    drop(busy);
    let second = bench.open(crate::testing::ask(None));
    let mut later = bench.core.busy();
    assert!(*later.borrow_and_update());
    drop(second);
    assert!(later.has_changed().unwrap());
    assert!(!*later.borrow_and_update());
}
