//! Tests of the upkeep job, one for each of its steps, on Tokio's paused clock
//! with no socket. The job runs on its own: a test moves the clock and reads
//! what the pass left.

use std::sync::Arc;

use serde_json::json;
use tokio::sync::broadcast;
use tug_domain::{
    Account, AccountName, AccountSettings, ErrorCode, ErrorReason, Health, NewAccount, Plan,
    Provider, Record, Saved, Text,
};

use super::*;
use crate::event::Stamped;
use crate::login::Credential;
use crate::testing::{
    DAY, HOUR, Kept, SECOND, START, Setup, a_week, ask, batched, bench, credential, fresh, id,
    session, settle, spent,
};

/// Every event a subscriber got so far.
fn received(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<Arc<Stamped>> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// The accounts a `LoginLapsing` named, with when each lapses, in order.
fn warned(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<(u64, Time)> {
    received(events)
        .iter()
        .filter_map(|stamped| {
            if let Event::LoginLapsing { account, lapses_at } = stamped.event {
                Some((u64::from(account), lapses_at))
            } else {
                None
            }
        })
        .collect()
}

/// Account `number`'s tokens, a day from expiring, whose refresh token
/// lapses at `lapses_at` when it is known.
fn lapsing(number: u64, lapses_at: Option<Time>) -> Credential {
    let uuid = format!("00000000-0000-0000-0000-{number:012}");
    let body = json!({
        "refresh_expires_at": lapses_at.map(Time::as_millis),
        "account_uuid": uuid,
    });
    let refresh = format!("refresh-{number}");
    Credential::from_stored("access", Some(&refresh), START + DAY, 1, &body).unwrap()
}

/// Account `number`, disabled or in error as asked.
fn account(number: u64, disabled: bool, in_error: bool) -> Account {
    let name = AccountName::new(&format!("account-{number}")).unwrap();
    let new = NewAccount::new(
        id(number),
        Provider::Anthropic,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    let health = if in_error {
        let detail = Text::new("upstream rejected its refresh token (400)").unwrap();
        Health::Error(ErrorReason::new(
            ErrorCode::RefreshRejected,
            detail,
            START,
            None,
        ))
    } else {
        Health::Ok
    };
    let saved = Saved::new(a_week(), health, None, None, Vec::new());
    Account::restore(new, disabled, saved)
}

/// Step 1: with no request running, the pass after a window's reset brings
/// the pool up to the time. The reset reaches the event stream and the
/// store, at the upkeep's tick, and raises the change counter that held
/// requests wait on.
#[tokio::test(start_paused = true)]
async fn a_window_reset_reaches_the_event_stream_with_no_request_running() {
    let reset = START + 610 * SECOND;
    let mut bench = bench("", vec![spent(1, reset)]);
    let (_, mut events) = bench.core.subscribe();
    settle().await;
    let _ = batched(&mut bench.saves);
    tokio::time::sleep(600 * SECOND).await;
    let counter = *bench
        .core
        .changes(Provider::Anthropic, crate::core::WakeScope::Shared)
        .borrow();
    let before: Vec<_> = received(&mut events);
    assert!(
        before.iter().all(|stamped| !matches!(
            stamped.event,
            Event::Pool(tug_domain::Event::WindowReset { .. })
        )),
        "{before:?}"
    );

    // The tick 30 seconds on is the first after the reset. The test looks a
    // second after it, so the pass has run.
    tokio::time::sleep(31 * SECOND).await;
    let reset_at: Vec<Time> = received(&mut events)
        .iter()
        .filter(|stamped| {
            matches!(
                stamped.event,
                Event::Pool(tug_domain::Event::WindowReset { account, .. }) if account == id(1)
            )
        })
        .map(|stamped| stamped.at)
        .collect();
    assert_eq!(reset_at, [START + 630 * SECOND]);
    assert!(
        *bench
            .core
            .changes(Provider::Anthropic, crate::core::WakeScope::Shared)
            .borrow()
            > counter,
        "held requests are woken"
    );
    let quota = batched(&mut bench.saves)
        .into_iter()
        .any(|record| matches!(record, Record::Quota { account, .. } if account == id(1)));
    assert!(quota, "the reset is saved");
}

/// An account whose refresh token lapses within five days (or has already
/// lapsed) emits `LoginLapsing` at startup and at most once per day after.
/// Accounts further out, without a known expiry, disabled, or in error are
/// skipped. Restarting warns again.
#[tokio::test(start_paused = true)]
async fn a_login_five_days_from_its_lapse_is_warned_once_a_day() {
    let soon = START + 3 * DAY + HOUR;
    let lapsed = START - 2 * DAY;
    let accounts = || {
        vec![
            account(1, false, false),
            account(2, false, false),
            account(3, false, false),
            account(4, true, false),
            account(5, false, true),
            account(6, false, false),
        ]
    };
    let logins = || {
        vec![
            (id(1), lapsing(1, Some(soon))),
            (id(2), lapsing(2, Some(START + 20 * DAY))),
            (id(3), lapsing(3, None)),
            (id(4), lapsing(4, Some(START + DAY))),
            (id(5), lapsing(5, Some(START + DAY))),
            (id(6), lapsing(6, Some(lapsed))),
        ]
    };
    let bench = Setup::new("", accounts()).logins(logins()).start();
    let (_, mut events) = bench.core.subscribe();
    settle().await;
    assert_eq!(warned(&mut events), [(1, soon), (6, lapsed)]);

    // The pass runs every 30 seconds; the warning does not. The clock then
    // jumps to the last pass before the day is out, and the pass at the day
    // warns again.
    tokio::time::sleep(HOUR).await;
    assert_eq!(warned(&mut events), []);
    tokio::time::advance(DAY - HOUR - 30 * SECOND).await;
    settle().await;
    assert_eq!(warned(&mut events), []);
    tokio::time::sleep(31 * SECOND).await;
    assert_eq!(warned(&mut events), [(1, soon), (6, lapsed)]);

    // Five days at most, to the millisecond.
    let edge = START + 5 * DAY;
    let restarted = Setup::new("", vec![account(1, false, false), account(2, false, false)])
        .logins(vec![
            (id(1), lapsing(1, Some(edge))),
            (id(2), lapsing(2, Some(edge + Duration::from_millis(1)))),
        ])
        .start();
    let (_, mut events) = restarted.core.subscribe();
    settle().await;
    assert_eq!(warned(&mut events), [(1, edge)]);
}

/// Upkeep forgets sessions idle for more than an hour with no request in
/// flight, while retaining sessions that still have an active flight.
#[tokio::test(start_paused = true)]
async fn the_upkeep_forgets_a_session_idle_for_an_hour_with_nothing_in_flight() {
    let bench = bench("", vec![fresh(1)]);
    drop(bench.open(ask(Some("idle"))));
    let _busy = bench.open(ask(Some("busy")));
    let kept = |name: &str| {
        bench
            .core
            .with(|state, _, _| state.sessions.requests(&session(name)).is_some())
    };
    // The pass at the hour keeps it: an hour idle is not more than an hour.
    // The test looks a second after each pass.
    tokio::time::sleep(HOUR + SECOND).await;
    assert!(kept("idle") && kept("busy"));
    tokio::time::sleep(30 * SECOND).await;
    assert!(!kept("idle"));
    assert!(kept("busy"));
}

/// Step 4: tokens whose write failed after a refresh are written again by
/// the next pass, and again by each one after while the store refuses them,
/// until one is saved.
#[tokio::test(start_paused = true)]
async fn the_upkeep_writes_again_tokens_whose_write_failed() {
    let mut bench = bench("", vec![fresh(1), fresh(2)]);
    let disk = bench.disk();
    settle().await;
    bench.core.with(|state, _, _| {
        state.logins.get_mut(&id(1)).unwrap().mark_unsaved();
    });
    disk.fail(true);
    // Each look comes a second after a pass.
    tokio::time::sleep(31 * SECOND).await;
    tokio::time::sleep(30 * SECOND).await;
    let tried = disk
        .kept()
        .into_iter()
        .filter(|(kept, _)| matches!(kept, crate::testing::Kept::Credential(account, _) if *account == id(1)))
        .count();
    assert_eq!(tried, 2);
    assert_eq!(bench.core.server().0.unsaved_credentials(), 1);

    disk.fail(false);
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(disk.credentials(id(1)), [credential(id(1))]);
    assert!(
        disk.credentials(id(2)).is_empty(),
        "a saved login is not written"
    );
    assert_eq!(bench.core.server().0.unsaved_credentials(), 0);
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(disk.credentials(id(1)).len(), 1, "nothing left to write");
}

/// A launch with `id` whose record names the process `pid`.
fn launch_of(id: u64, pid: u32) -> crate::launch::Launch {
    crate::launch::Launch {
        id: crate::launch::LaunchId::from(id),
        token_hash: [u8::try_from(id).unwrap(); 32],
        started_at: START,
        body: (
            1,
            json!({ "client": "claude-code", "cwd": "/work", "pid": pid, "mode": "mitm" }),
        ),
    }
}

/// Upkeep checks recorded launch PIDs with signal 0 on every pass and ends
/// launches whose process has exited (with no exit code) while keeping live
/// launches intact.
#[tokio::test(start_paused = true)]
async fn a_launch_whose_tug_run_is_gone_is_ended_and_one_that_runs_stays() {
    let mut done = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let gone = done.id();
    done.wait().unwrap();
    let launches = vec![launch_of(1, gone), launch_of(2, std::process::id())];
    let mut bench = Setup::new("", vec![fresh(1)]).launches(launches).start();
    let (_, mut events) = bench.core.subscribe();
    let disk = bench.disk();
    for _ in 0..20 {
        crate::testing::real_pause().await;
        settle().await;
    }
    let ended: Vec<_> = disk
        .kept()
        .into_iter()
        .filter_map(|(kept, _)| match kept {
            Kept::LaunchEnded(launch, _) => Some(u64::from(launch)),
            Kept::Batched(_)
            | Kept::Records(_)
            | Kept::Credential(..)
            | Kept::RemoveCredential(_)
            | Kept::Launch(..) => None,
        })
        .collect();
    assert_eq!(ended, [1]);
    let known = bench
        .core
        .with(|state, _, _| [1, 2].map(|id| state.launches.has(crate::launch::LaunchId::from(id))));
    assert_eq!(known, [false, true]);
    let told = received(&mut events).iter().any(|stamped| {
        matches!(
            stamped.event,
            Event::LaunchEnded { launch, exit } if u64::from(launch) == 1
                && exit == crate::launch::Exit { code: None, signal: None }
        )
    });
    assert!(told, "no LaunchEnded");
}

/// Unidentified, enabled, healthy accounts have their profile backfilled at
/// most once every 10 minutes: disabled and errored accounts are skipped, a
/// transient outage waits 10 minutes before retrying, and a recovered profile
/// updates both memory and the credentials store.
#[tokio::test(start_paused = true)]
async fn upkeep_backfills_unidentified_profiles_with_ten_minute_cooldown() {
    use tug_testkit::{Account as FakeAccount, FakeAnthropic, Profile, ProfileReply};

    let _frozen = crate::testing::freeze();
    let fake_ok = FakeAccount {
        access_token: "access-ok".to_owned(),
        ..FakeAccount::new("ok")
    };
    let fake_dis = FakeAccount {
        access_token: "access-dis".to_owned(),
        ..FakeAccount::new("dis")
    };
    let fake_err = FakeAccount {
        access_token: "access-err".to_owned(),
        ..FakeAccount::new("err")
    };
    let fake = FakeAnthropic::start(vec![fake_ok, fake_dis, fake_err])
        .await
        .unwrap();
    let resolved_uuid = "11111111-2222-3333-4444-555555555555";
    fake.set_profile(
        &"ok".into(),
        Profile::new(
            resolved_uuid,
            "ok@example.com",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "Acme",
        )
        .unwrap(),
    )
    .unwrap();
    // First attempt meets a 503 outage.
    fake.script_profile(&"ok".into(), ProfileReply::ServerError { status: 503 })
        .unwrap();

    let unidentified = |access: &str| {
        Credential::from_stored(access, Some("refresh-x"), START + DAY, 1, &json!({})).unwrap()
    };
    let profile_url = tug_providers::profile_url(&fake.base_url().parse().unwrap());
    let mut bench = Setup::new(
        "",
        vec![
            account(1, false, false),
            account(2, true, false),
            account(3, false, true),
        ],
    )
    .logins(vec![
        (id(1), unidentified("access-ok")),
        (id(2), unidentified("access-dis")),
        (id(3), unidentified("access-err")),
    ])
    .profile_url(profile_url)
    .start();
    let disk = bench.disk();

    let profile_hits = || {
        fake.requests()
            .iter()
            .filter(|req| req.path == "/api/oauth/profile")
            .count()
    };

    // Startup pass at t = 0 does not fire unsolicited outbound profile traffic.
    crate::testing::real_pause().await;
    assert_eq!(profile_hits(), 0, "boot pass stays quiet on the network");

    // First periodic upkeep tick (30 s) tries account 1 once (503).
    tokio::time::advance(Duration::from_secs(30)).await;
    crate::testing::advance_until(Duration::from_millis(50), || profile_hits() >= 1).await;
    crate::testing::real_pause().await;
    assert_eq!(
        profile_hits(),
        1,
        "disabled and errored accounts are skipped"
    );
    let got_before = bench.core.with(|state, _, _| {
        state.logins[&id(1)]
            .credential()
            .identity()
            .account()
            .cloned()
    });
    assert_eq!(got_before, None);

    // 5 minutes later (under the 10-minute cooldown): neither the periodic
    // upkeep tick nor an explicit pass retries yet.
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    crate::testing::within(bench.core.upkeep()).await;
    crate::testing::real_pause().await;
    assert_eq!(profile_hits(), 1, "cooldown prevents hammering before 10 m");

    // Past the 10-minute cooldown: upkeep retries, succeeds, updates memory
    // and persists the backfilled credential to disk.
    tokio::time::advance(Duration::from_secs(6 * 60)).await;
    crate::testing::advance_until(Duration::from_millis(50), || {
        !disk.credentials(id(1)).is_empty()
    })
    .await;
    assert_eq!(profile_hits(), 2);
    let got_after = bench.core.with(|state, _, _| {
        state.logins[&id(1)]
            .credential()
            .identity()
            .account()
            .map(|u| u.as_str().to_owned())
    });
    assert_eq!(got_after.as_deref(), Some(resolved_uuid));
    let saved = disk.credentials(id(1));
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].identity().account().map(|u| u.as_str()),
        Some(resolved_uuid)
    );

    // Once identified, subsequent passes past another cooldown do not poll again.
    tokio::time::advance(Duration::from_secs(11 * 60)).await;
    crate::testing::within(bench.core.upkeep()).await;
    crate::testing::real_pause().await;
    assert_eq!(profile_hits(), 2);
}

/// A timed-out backfill `Save::Credential` remains queued in the FIFO save
/// channel and can still land on disk. Concurrent token rotation or account
/// removal must therefore queue a reconciling `Save::Credential` or
/// `Save::RemoveCredential` behind it.
#[tokio::test(start_paused = true)]
async fn timed_out_backfill_still_reconciles_rotated_or_removed_accounts() {
    use tug_testkit::{Account as FakeAccount, FakeAnthropic, Profile};

    let _frozen = crate::testing::freeze();
    let fake_rot = FakeAccount {
        access_token: "access-rot".to_owned(),
        ..FakeAccount::new("rot")
    };
    let fake_rm = FakeAccount {
        access_token: "access-rm".to_owned(),
        ..FakeAccount::new("rm")
    };
    let fake = FakeAnthropic::start(vec![fake_rot, fake_rm]).await.unwrap();
    fake.set_profile(
        &"rot".into(),
        Profile::new(
            "11111111-2222-3333-4444-555555555555",
            "rot@example.com",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "Acme",
        )
        .unwrap(),
    )
    .unwrap();
    fake.set_profile(
        &"rm".into(),
        Profile::new(
            "22222222-3333-4444-5555-666666666666",
            "rm@example.com",
            "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
            "Beta",
        )
        .unwrap(),
    )
    .unwrap();

    let cred = |access: &str, refresh: &str| {
        Credential::from_stored(access, Some(refresh), START + DAY, 1, &json!({})).unwrap()
    };
    let profile_url = tug_providers::profile_url(&fake.base_url().parse().unwrap());
    let mut bench = Setup::new("", vec![account(1, false, false), account(2, false, false)])
        .logins(vec![
            (id(1), cred("access-rot", "refresh-old")),
            (id(2), cred("access-rm", "refresh-rm")),
        ])
        .profile_url(profile_url)
        .start();

    async fn next_non_batched(
        saves: &mut tokio::sync::mpsc::Receiver<crate::save::Save>,
    ) -> crate::save::Save {
        loop {
            let next = saves.recv().await.unwrap();
            if !matches!(next, crate::save::Save::Batched(_)) {
                return next;
            }
        }
    }

    // Case 1: account 1's backfill write hangs past WRITE_LIMIT while its
    // refresh token rotates (even keeping the same access token).
    let core = bench.core.clone();
    let task = tokio::spawn(async move {
        core.backfill_one(
            id(1),
            tug_providers::AccessToken::new("access-rot").unwrap(),
        )
        .await
    });
    let first = crate::testing::within(next_non_batched(&mut bench.saves)).await;
    let crate::save::Save::Credential {
        account,
        credential,
        done: _held_done,
    } = first
    else {
        panic!("expected backfill Save::Credential, got {first:?}");
    };
    assert_eq!(account, id(1));
    assert_eq!(
        credential.refresh().map(|r| r.expose()),
        Some("refresh-old")
    );
    let rotated = cred("access-rot", "refresh-rotated");
    bench.core.with(|state, _, _| {
        state
            .logins
            .get_mut(&id(1))
            .unwrap()
            .update_credential(rotated.clone());
    });
    // Let WRITE_LIMIT expire so save_within times out.
    tokio::time::advance(WRITE_LIMIT + Duration::from_secs(1)).await;
    let second = crate::testing::within(next_non_batched(&mut bench.saves)).await;
    let crate::save::Save::Credential {
        account,
        credential,
        done,
    } = second
    else {
        panic!("expected reconciling Save::Credential, got {second:?}");
    };
    assert_eq!(account, id(1));
    assert_eq!(
        credential.refresh().map(|r| r.expose()),
        Some("refresh-rotated")
    );
    let _ = done.send(Ok(()));
    assert!(crate::testing::within(task).await.unwrap());

    // Case 2: account 2 is removed while its backfill write hangs past WRITE_LIMIT.
    let core = bench.core.clone();
    let task = tokio::spawn(async move {
        core.backfill_one(id(2), tug_providers::AccessToken::new("access-rm").unwrap())
            .await
    });
    let first = crate::testing::within(next_non_batched(&mut bench.saves)).await;
    let crate::save::Save::Credential {
        account,
        done: _held_done2,
        ..
    } = first
    else {
        panic!("expected backfill Save::Credential, got {first:?}");
    };
    assert_eq!(account, id(2));
    bench.core.with(|state, _, _| {
        state.logins.remove(&id(2));
    });
    tokio::time::advance(WRITE_LIMIT + Duration::from_secs(1)).await;
    let second = crate::testing::within(next_non_batched(&mut bench.saves)).await;
    let crate::save::Save::RemoveCredential { account, done } = second else {
        panic!("expected reconciling Save::RemoveCredential, got {second:?}");
    };
    assert_eq!(account, id(2));
    let _ = done.send(Ok(()));
    assert!(crate::testing::within(task).await.unwrap());
}
