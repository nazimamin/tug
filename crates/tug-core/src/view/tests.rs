//! Tests of the reads the API server makes.

use std::num::NonZeroU32;
use std::time::Duration;

use tug_domain::{
    AccountSettings, CreditsHold, CreditsReason, Event as PoolEvent, Health, NewAccount, Overrides,
    Plan, Quota, Ratio, Saved,
};

use super::*;
use crate::flight::Opening;
use crate::login::Credential;
use crate::testing::{
    DAY, HOUR, MINUTE, START, Setup, a_week, ask, bench, credential, fable, fresh, id, lease,
    restored, settle, spawn_next, spent, window,
};

/// The server view counts accounts, open and held requests, and unsaved
/// logins, names the current account, and exposes the run ID, startup time,
/// active hold, and default client mode.
#[tokio::test(start_paused = true)]
async fn the_server_view_counts_what_is_open_and_held() {
    let config = "[pool]\nhold_seconds = 600\n[proxy]\ndefault_client_mode = \"base-url\"\n";
    let bench = bench(config, vec![spent(1, START + 2 * HOUR)]);
    let (last, _) = bench.core.subscribe();
    let mut recheck = bench.open(ask(None));
    let _out = lease(recheck.next().await);
    let held = spawn_next(bench.open(ask(None)));
    settle().await;

    let (view, _) = bench.core.server();
    assert_eq!(view.version(), env!("CARGO_PKG_VERSION"));
    assert_eq!(
        (view.started_at(), view.pid(), view.run()),
        (START, std::process::id(), last.run)
    );
    assert_eq!((view.accounts(), view.in_flight(), view.held()), (1, 2, 1));
    let current = &view.current()[0];
    assert_eq!(current.provider(), Provider::Anthropic);
    let (account, name) = current.account().unwrap();
    assert_eq!(
        (account, name.as_str(), current.chosen()),
        (id(1), "account-1", false)
    );
    assert_eq!((view.upstream().active(), view.upstream().queued()), (0, 0));
    assert_eq!((view.dropped_records(), view.unsaved_credentials()), (0, 0));
    assert_eq!((view.config_fault(), view.testing()), (None, false));
    assert_eq!(view.hold(), Duration::from_secs(600));
    assert_eq!(view.client_mode(), ClientMode::BaseUrl);

    held.abort();
    let _ = held.await;
    drop(recheck);
    let (view, _) = bench.core.server();
    assert_eq!((view.in_flight(), view.held()), (0, 0));
}

/// An account view exposes its account state, current flag, blocking reason,
/// and login timestamps while redacting tokens and account names from `Debug`.
#[tokio::test(start_paused = true)]
async fn an_account_view_holds_its_login_times_and_never_a_token() {
    let bench = Setup::new("", vec![fresh(1), spent(2, START + HOUR)])
        .on(1)
        .start();
    let (views, _) = bench.core.accounts();
    let found: Vec<(AccountId, bool, Option<Reason>)> = views
        .iter()
        .map(|view| (view.account().id(), view.current(), view.cannot_serve()))
        .collect();
    assert_eq!(
        found,
        [(id(1), true, None), (id(2), false, Some(Reason::Quota))]
    );
    let login = views[0].login().unwrap();
    assert_eq!(login.expires_at(), START + DAY);
    assert_eq!(
        (
            login.refresh_expires_at(),
            login.renewed_at(),
            login.held_until()
        ),
        (None, None, None)
    );
    assert!(login.renewable() && !login.unsaved());
    let printed = format!("{views:?}");
    for secret in ["access-1", "refresh-1"] {
        assert!(!printed.contains(secret), "{printed}");
    }
    // Account names (which may be email addresses) print as `[redacted]`,
    // leaving the numeric account ID for diagnostics.
    assert!(!printed.contains("account-1"), "{printed}");
    assert!(printed.contains("AccountName([redacted])"), "{printed}");
    assert!(printed.contains("AccountId(1)"), "{printed}");
}

/// Reading a view advances the pool to `now` so expired windows read as reset
/// and returns the latest event ID (including the reset event) for stream
/// deduplication.
#[tokio::test(start_paused = true)]
async fn a_read_counts_a_reset_that_has_passed_and_names_the_last_event() {
    let bench = Setup::new("", vec![fresh(1), spent(2, START + MINUTE)])
        .on(1)
        .start();
    let (_, mut events) = bench.core.subscribe();
    tokio::time::sleep(2 * MINUTE).await;
    let (views, last) = bench.core.accounts();
    assert_eq!(views[1].cannot_serve(), None);
    let seen: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let reset = seen.iter().any(|stamped| {
        matches!(stamped.event, crate::Event::Pool(PoolEvent::WindowReset { account, .. }) if account == id(2))
    });
    assert!(reset, "{seen:?}");
    assert_eq!(seen.last().map(|stamped| stamped.id), Some(last));
    let (_, again) = bench.core.server();
    assert_eq!(again, last, "nothing changed since");
}

/// Store-reported dropped and failed batched-record counters are surfaced on
/// [`ServerView`] alongside the core's own dropped count.
#[tokio::test(start_paused = true)]
async fn the_stores_own_losses_reach_the_server_view() {
    let bench = bench("", vec![fresh(1)]);
    let (view, _) = bench.core.server();
    assert_eq!((view.store_dropped(), view.store_failed()), (0, 0));
    bench.core.store_losses(3, 20);
    let (view, _) = bench.core.server();
    assert_eq!(
        (
            view.dropped_records(),
            view.store_dropped(),
            view.store_failed()
        ),
        (0, 3, 20)
    );
    bench.core.store_losses(4, 20);
    assert_eq!(bench.core.server().0.store_dropped(), 4);
}

/// A ramp that never holds a request back.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// Where the next request of a family goes: the provider, the family, and
/// the account's ID and name.
type Next<'v> = (Provider, Family, Option<(u64, &'v str)>);

/// The next account of each family in `view`.
fn next_of(view: &ServerView) -> Vec<Next<'_>> {
    view.next()
        .iter()
        .map(|next| {
            let account = next
                .account()
                .map(|(id, name)| (u64::from(id), name.as_str()));
            (next.provider(), next.family(), account)
        })
        .collect()
}

/// The server view reports the next target account per shown family (Opus
/// always, plus Fable once metered), records advisor narrowing, and exposes
/// active pool thresholds and config path.
#[tokio::test(start_paused = true)]
async fn the_server_view_names_the_next_account_of_each_family_and_a_narrowing() {
    let bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    let (view, _) = bench.core.server();
    let opus_on_1 = (Provider::Anthropic, Family::Opus, Some((1, "account-1")));
    assert_eq!(next_of(&view), [opus_on_1]);
    assert!(view.narrowing().is_empty());
    assert_eq!(view.thresholds(), &tug_domain::Thresholds::default());
    assert_eq!(view.config_path(), bench.folder().join("config.toml"));
    assert!(view.restart_needed().is_empty());

    // Account 1 is current and its Fable bucket is spent: an Opus request
    // stays on it, and a Fable one would go to account 2.
    let fable_spent = a_week().with_fable(window(0.99, START + 3 * DAY));
    let bench = Setup::new(NO_RAMP, vec![restored(1, fable_spent, None), fresh(2)])
        .on(1)
        .start();
    let (view, _) = bench.core.server();
    let fable_on_2 = (Provider::Anthropic, Family::Fable, Some((2, "account-2")));
    assert_eq!(next_of(&view), [opus_on_1, fable_on_2]);
    assert!(view.narrowing().is_empty());

    // An Opus request with Fable as its advisor: account 1 can serve Opus
    // and not the advisor, so the advisor leaves one account of two.
    tokio::time::sleep(MINUTE).await;
    let mut flight = bench.open(Opening {
        advisor: Some(fable()),
        ..ask(None)
    });
    assert_eq!(lease(flight.next().await).account(), id(2));
    let (view, _) = bench.core.server();
    let [(provider, narrowing)] = view.narrowing() else {
        panic!("no narrowing: {view:?}");
    };
    assert_eq!(*provider, Provider::Anthropic);
    assert_eq!(
        (
            narrowing.model().as_str(),
            narrowing.eligible(),
            narrowing.of(),
            narrowing.at()
        ),
        ("claude-fable-5", 1, 2, START + MINUTE)
    );
}

/// An account `number` with no model reading over its thresholds of its
/// own, `own`, and quota `quota`.
fn with_thresholds(number: u64, own: AccountThresholds, quota: Quota) -> Account {
    let name = AccountName::new(&format!("account-{number}")).unwrap();
    let settings = AccountSettings::new(0, own);
    let new = NewAccount::new(
        id(number),
        Provider::Anthropic,
        name,
        settings,
        Plan::default(),
    );
    Account::restore(
        new,
        false,
        Saved::new(quota, Health::Ok, None, None, Vec::new()),
    )
}

/// Reports per-family serving eligibility (Opus, plus Fable when metered,
/// evaluated against per-account thresholds and usage-credits holds), account
/// identity, source, and redacted email formatting.
#[tokio::test(start_paused = true)]
async fn an_account_view_says_which_families_it_serves_and_why_not() {
    let quota = Quota::default()
        .with_five_hour(window(0.2, START + MINUTE))
        .with_weekly(window(0.3, START + 10 * MINUTE));
    let spent_fable = quota.clone().with_fable(window(1.0, START + DAY));
    let own_fable = Overrides::new(None, None, None, Some(Ratio::new(0.5).unwrap()), None);
    let held = CreditsHold::new(
        &fable(),
        CreditsReason::NotInPlan,
        None,
        START,
        NonZeroU32::MIN,
        Some(START + HOUR),
        0,
    );
    let credits = Account::restore(
        NewAccount::new(
            id(3),
            Provider::Anthropic,
            AccountName::new("account-3").unwrap(),
            AccountSettings::default(),
            Plan::default(),
        ),
        false,
        Saved::new(
            quota.clone().with_fable(window(0.1, START + DAY)),
            Health::Ok,
            None,
            None,
            vec![held],
        ),
    );
    let accounts = vec![
        restored(1, spent_fable, None),
        restored(2, quota.clone(), None),
        credits,
        with_thresholds(
            4,
            AccountThresholds::Some(own_fable),
            quota.with_fable(window(0.6, START + DAY)),
        ),
        fresh(5),
    ];
    let body = serde_json::json!({
        "account_uuid": "00000000-0000-0000-0000-000000000001",
        "org_name": "Acme",
        "email": "ada@example.com",
        "source": "login",
    });
    let named = Credential::from_stored("access-1", Some("refresh-1"), START + DAY, 1, &body);
    let logins = vec![
        (id(1), named.unwrap()),
        (id(2), credential(id(2))),
        (id(3), credential(id(3))),
        (id(4), credential(id(4))),
    ];
    let bench = Setup::new("", accounts).logins(logins).on(1).start();
    let (views, _) = bench.core.accounts();
    let serves: Vec<&[(Family, Option<Reason>)]> = views.iter().map(AccountView::serves).collect();
    assert_eq!(
        serves,
        [
            &[(Family::Opus, None), (Family::Fable, Some(Reason::Quota))][..],
            &[(Family::Opus, None)][..],
            &[
                (Family::Opus, None),
                (Family::Fable, Some(Reason::CreditsRequired))
            ][..],
            &[(Family::Opus, None), (Family::Fable, Some(Reason::Quota))][..],
            &[(Family::Opus, Some(Reason::Error))][..],
        ]
    );
    assert_eq!(views[3].thresholds(), AccountThresholds::Some(own_fable));

    let (one, last) = bench.core.account(id(1)).unwrap();
    assert_eq!((&one, last), (&views[0], bench.core.subscribe().0));
    let (identity, email) = one.identity().unwrap();
    assert_eq!(
        identity.account().map(tug_providers::AccountUuid::as_str),
        Some("00000000-0000-0000-0000-000000000001")
    );
    assert_eq!(identity.org_name().map(Text::as_str), Some("Acme"));
    assert_eq!(email.map(Text::as_str), Some("ada@example.com"));
    assert_eq!(one.source(), Some(Source::Login));
    let printed = format!("{one:?}");
    assert!(!printed.contains("ada@example.com"), "{printed}");
    assert_eq!(views[1].identity().map(|(_, email)| email), Some(None));
    assert_eq!(views[1].source(), None);
    // Account 5 has no credential on file, so no identity, and it is in
    // error.
    assert_eq!(views[4].identity(), None);
    assert!(bench.core.account(id(9)).is_none());
}

/// The settings view reports active pool settings, startup `max_held`, config
/// file status, and restart-only keys whose values changed on disk.
#[tokio::test(start_paused = true)]
async fn the_settings_view_holds_the_settings_in_force_and_what_waits() {
    let bench = bench(
        "[pool]\nswitch_threshold = 0.9\nhold_seconds = 60\nmax_held = 8\n",
        vec![fresh(1)],
    );
    let (view, last) = bench.core.settings();
    assert_eq!(last, bench.core.subscribe().0);
    assert_eq!(view.path(), bench.folder().join("config.toml"));
    assert!(view.exists());
    assert_eq!((view.fault(), view.restart_needed()), (None, &[][..]));
    let pool = view.pool();
    assert_eq!(pool.thresholds().default_ratio(), Ratio::new(0.9).unwrap());
    assert_eq!((pool.hold(), view.max_held()), (Duration::from_secs(60), 8));

    bench.write_config("[pool]\nswitch_threshold = 0.8\nhold_seconds = 600\nmax_held = 8\n");
    bench.core.reload().await.unwrap();
    let (view, _) = bench.core.settings();
    let pool = view.pool();
    assert_eq!(pool.thresholds().default_ratio(), Ratio::new(0.8).unwrap());
    assert_eq!(pool.hold(), Duration::from_secs(60));
    assert_eq!(view.restart_needed(), ["pool.hold_seconds"]);
    assert_eq!(
        bench.core.server().0.restart_needed(),
        ["pool.hold_seconds"]
    );

    bench.write_config("[pool]\nhold_seconds = -5\n");
    bench.core.reload().await.unwrap();
    let (view, _) = bench.core.settings();
    assert!(view.fault().unwrap().contains("pool.hold_seconds"));
    assert_eq!(
        view.restart_needed(),
        ["pool.hold_seconds"],
        "the file in force is the last that passed"
    );
}
