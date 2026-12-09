use std::time::Duration;

use serde_json::json;
use tug_domain::{
    Account, AccountName, AuthKind, Command, Health, NewAccount, Plan, Provider, Saved, Time,
};
use tug_providers::{AccessToken, AccountUuid, Identity, OrgUuid};
use tug_testkit::{FakeAnthropic, FakeCallback};

use crate::queue::AddAccount;
use crate::sync::blob::{decode_blob, tombstone_json, tombstone_of};
use crate::sync::{CALLBACK_CLIENT_ID, CallbackLoginState, CallbackToken, SyncTimings};
use crate::testing::{Bench, START, Setup, ask, id, real_pause};
use crate::{Credential, Step};

const FAST_TIMINGS: SyncTimings = SyncTimings {
    poll_pause: Duration::from_millis(15),
    locked_recheck: Duration::from_millis(20),
    locked_wait: Duration::from_millis(80),
    removal_lock_wait: Duration::from_millis(100),
    removal_retries: [
        Duration::from_millis(30),
        Duration::from_millis(30),
        Duration::from_millis(30),
        Duration::from_millis(30),
    ],
    sync_interval: Duration::from_secs(3600),
};

fn test_config(callback_url: &str) -> String {
    format!("testing = true\n[test]\ncallback_upstream = \"{callback_url}\"\n")
}

fn sample_cb_token(access: &str, refresh: &str) -> CallbackToken {
    CallbackToken {
        access_token: access.to_owned(),
        refresh_token: Some(refresh.to_owned()),
        token_type: Some("Bearer".to_owned()),
        expires_in: Some(3600),
        client_id: CALLBACK_CLIENT_ID.to_owned(),
        obtained_at: START,
        signed_in_at: Some(START),
    }
}

fn oauth_account(n: u64, name: &str) -> Account {
    Account::restore(
        NewAccount::new(
            id(n),
            Provider::Anthropic,
            AccountName::new(name).unwrap(),
            tug_domain::AccountSettings::default(),
            Plan::default(),
        ),
        false,
        Saved::default(),
    )
}

fn oauth_cred(access: &str, refresh: &str, expires_at: Time, uuid: &str, org: &str) -> Credential {
    let body = json!({
        "account_uuid": uuid,
        "org_uuid": org,
    });
    Credential::from_stored(access, Some(refresh), expires_at, 1, &body).unwrap()
}

fn seeded_blob(
    name: &str,
    uuid: &str,
    org: &str,
    access: &str,
    refresh: &str,
    expires_at: Time,
    by: &str,
) -> String {
    json!({
        "v": 1,
        "provider": "anthropic",
        "name": name,
        "accountUuid": uuid,
        "orgUuid": org,
        "accessToken": access,
        "refreshToken": refresh,
        "expiresAt": expires_at.as_millis(),
        "updatedAt": START.as_millis(),
        "by": by,
    })
    .to_string()
}

async fn start_bench(setup: Setup) -> (Bench, crate::testing::Disk) {
    let mut bench = setup.start();
    let disk = bench.disk();
    // Let the background startup task yield once before tests drive calls.
    real_pause().await;
    (bench, disk)
}

#[tokio::test]
async fn poll_login_persists_token_and_logout_revokes_it() {
    let fake = FakeCallback::start().await.unwrap();
    fake.set_auto_approve(false, 0);
    let (bench, _disk) = start_bench(
        Setup::new(&test_config(&fake.base_url()), vec![])
            .callback_by("host-a")
            .sync_timings(FAST_TIMINGS),
    )
    .await;

    let started = bench.core.start_callback_login(false).await.unwrap();
    assert_eq!(started.state, CallbackLoginState::Waiting);
    assert_eq!(
        started.url.as_ref().map(tug_domain::Text::as_str),
        Some("https://oid.jp/TEST01")
    );

    fake.approve_all_polls();
    let mut final_state = started.state;
    for _ in 0..50 {
        let view = bench.core.callback_login(started.id).unwrap();
        final_state = view.state;
        if final_state != CallbackLoginState::Waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(final_state, CallbackLoginState::Succeeded);

    let status = bench.core.callback_status().await;
    assert!(status.signed_in && !status.expired);
    assert_eq!(
        status
            .user
            .as_ref()
            .and_then(|u| u.email.as_ref())
            .map(tug_domain::Text::as_str),
        Some("owner@example.com")
    );

    let already = bench.core.start_callback_login(false).await.unwrap();
    assert_eq!(already.state, CallbackLoginState::AlreadySignedIn);

    let out = bench.core.callback_logout().await.unwrap();
    assert!(out.was_signed_in && out.revoked);
    assert!(!bench.core.callback_status().await.signed_in);
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn reactive_token_expired_renews_and_4xx_refresh_marks_expired() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc-1", Some("cb-ref-1"));
    let (bench, _disk) = start_bench(
        Setup::new(&test_config(&fake.base_url()), vec![])
            .callback_token(sample_cb_token("cb-acc-1", "cb-ref-1"))
            .sync_timings(FAST_TIMINGS),
    )
    .await;

    fake.expire_access_token("cb-acc-1");
    let status = bench.core.callback_status().await;
    assert!(status.signed_in && !status.expired);

    // Expire every valid access token and fail the next refresh with 401.
    let current_tok = bench
        .core
        .inner()
        .sync
        .lock()
        .token
        .as_ref()
        .unwrap()
        .access_token
        .clone();
    fake.expire_access_token(&current_tok);
    fake.set_fail_next_refresh(Some(401));
    let expired_status = bench.core.callback_status().await;
    assert!(!expired_status.signed_in && expired_status.expired);
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn sync_reconciles_minted_freshness_adopts_newer_and_skips_api_keys() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc", Some("cb-ref"));

    let key_adopt = "teamrouter.anthropic.u-adopt.o-1";
    let key_remote = "teamrouter.anthropic.u-remote.o-1";
    fake.seed_row(
        key_adopt,
        &seeded_blob(
            "adopt-me",
            "u-adopt",
            "o-1",
            "acc-newer",
            "ref-newer",
            START + Duration::from_secs(7200),
            "host-b",
        ),
    );
    fake.seed_row(
        key_remote,
        &seeded_blob(
            "from-other",
            "u-remote",
            "o-1",
            "acc-rem",
            "ref-rem",
            START + Duration::from_secs(7200),
            "host-b",
        ),
    );

    let api_acct = Account::restore(
        NewAccount::new(
            id(3),
            Provider::Anthropic,
            AccountName::new("api-1").unwrap(),
            tug_domain::AccountSettings::default(),
            Plan::default(),
        )
        .with_auth_kind(AuthKind::ApiKey),
        false,
        Saved::default(),
    );
    let (bench, _disk) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![
                oauth_account(1, "adopt-me"),
                oauth_account(2, "disk-only"),
                api_acct,
            ],
        )
        .logins(vec![
            (
                id(1),
                oauth_cred(
                    "acc-old",
                    "ref-old",
                    START + Duration::from_secs(600),
                    "u-adopt",
                    "o-1",
                ),
            ),
            (
                id(2),
                oauth_cred(
                    "acc-disk",
                    "ref-disk",
                    START + Duration::from_secs(9000),
                    "u-disk",
                    "o-1",
                ),
            ),
            (
                id(3),
                Credential::api_key(AccessToken::new("api-key-val").unwrap()),
            ),
        ])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;

    let report = bench.core.callback_sync("test").await.unwrap();
    assert!(report.signed_in);
    // Startup pass may have already reconciled; check final converged state.
    let adopted_tok = bench.core.with(|state, _, _| {
        state.logins[&id(1)]
            .credential()
            .access()
            .expose()
            .to_owned()
    });
    assert_eq!(adopted_tok, "acc-newer");
    // Unmatched remote row was admitted locally.
    let names: Vec<String> = bench.core.with(|state, _, _| {
        state
            .pool
            .accounts()
            .iter()
            .map(|a| a.name().as_str().to_owned())
            .collect()
    });
    assert!(names.iter().any(|n| n == "from-other"), "names={names:?}");
    // Disk-loaded (unminted) account and API-key account were NOT pushed to store.
    assert!(fake.row_by_key("teamrouter.anthropic.u-disk.o-1").is_none());
    assert_eq!(fake.rows().len(), 2);
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn tombstone_evicts_without_pending_removal_and_expires_old_tombstones() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc", Some("cb-ref"));
    let key_evict = "teamrouter.anthropic.u-evict.o-1";
    let key_old = "teamrouter.anthropic.u-old.o-1";
    fake.seed_row(key_evict, &tombstone_json(START - Duration::from_secs(60)));
    fake.seed_row(
        key_old,
        &tombstone_json(START - Duration::from_secs(10 * 86_400)),
    );

    let (bench, _disk) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![oauth_account(1, "evict-me")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(
                "acc-1",
                "ref-1",
                START + Duration::from_secs(3600),
                "u-evict",
                "o-1",
            ),
        )])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;

    let _ = bench.core.callback_sync("test").await.unwrap();
    assert_eq!(bench.core.accounts().0.len(), 0);
    assert_eq!(bench.core.callback_sync_summary().pending_removals, 0);
    assert!(
        fake.row_by_key(key_old).is_none(),
        "10-day tombstone must be GC'd"
    );
    assert!(
        fake.row_by_key(key_evict).is_some(),
        "recent tombstone stays"
    );
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn local_removal_writes_tombstone_and_fresh_add_overwrites_it() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc", Some("cb-ref"));
    let key = "teamrouter.anthropic.u-rm.o-1";
    fake.seed_row(
        key,
        &seeded_blob(
            "gone",
            "u-rm",
            "o-1",
            "acc-1",
            "ref-1",
            START + Duration::from_secs(3600),
            "host-a",
        ),
    );

    let (bench, _disk) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![oauth_account(1, "gone")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(
                "acc-1",
                "ref-1",
                START + Duration::from_secs(3600),
                "u-rm",
                "o-1",
            ),
        )])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;

    let _ = bench.core.callback_sync("initial").await.unwrap();
    bench
        .core
        .command(Command::Remove { account: id(1) })
        .await
        .unwrap();

    // Wait briefly for the spawned tombstone write to land.
    let mut tombstoned = false;
    for _ in 0..40 {
        if fake
            .row_by_key(key)
            .is_some_and(|r| tombstone_of(&r.data).is_some())
        {
            tombstoned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        tombstoned,
        "local removal must write tombstone to callback.net"
    );

    // Re-adding the account with fresh tokens overwrites the tombstone.
    let cred = Credential::from_sync(
        AccessToken::new("acc-reborn").unwrap(),
        Some(tug_providers::RefreshToken::new("ref-reborn").unwrap()),
        START + Duration::from_secs(7200),
        None,
        Identity::new(
            Some(AccountUuid::try_from("u-rm").unwrap()),
            Some(OrgUuid::try_from("o-1").unwrap()),
            None,
        ),
    );
    bench
        .core
        .add_account(AddAccount {
            name: AccountName::new("reborn").unwrap(),
            provider: Provider::Anthropic,
            auth_kind: AuthKind::OAuth,
            credential: cred,
            plan: Plan::default(),
            priority: None,
            upstream: None,
        })
        .await
        .unwrap();

    let mut overwritten = false;
    for _ in 0..40 {
        if fake
            .row_by_key(key)
            .and_then(|r| decode_blob(&r.data))
            .is_some_and(|b| b.refresh_token == "ref-reborn")
        {
            overwritten = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(overwritten, "fresh sign-in must overwrite tombstone");
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn error_account_empties_rejected_row_and_revives_on_fresh_row() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc", Some("cb-ref"));
    let key = "teamrouter.anthropic.u-err.o-1";
    let row_id = fake.seed_row(
        key,
        &seeded_blob(
            "broken",
            "u-err",
            "o-1",
            "acc-old",
            "ref-dead",
            START + Duration::from_secs(3600),
            "host-b",
        ),
    );

    let (bench, _disk) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![oauth_account(1, "broken")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(
                "acc-old",
                "ref-dead",
                START + Duration::from_secs(3600),
                "u-err",
                "o-1",
            ),
        )])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;

    // Wait for initial startup sync to finish before forcing error state.
    let _ = bench.core.callback_sync("pre").await.unwrap();

    // Put account 1 into error with dead refresh token "ref-dead".
    bench.core.with(|state, changed, now| {
        let cause = tug_domain::NotRenewed::GrantRefused {
            detail: tug_domain::Text::new("rejected").unwrap(),
        };
        changed.absorb(tug_domain::login_lost(&mut state.pool, id(1), &cause, now));
        let login = state.logins.get_mut(&id(1)).unwrap();
        login.mark_dead_for_test("ref-dead", cause);
    });

    let rep = bench.core.callback_sync("empty").await.unwrap();
    assert_eq!(rep.emptied, 1);
    let emptied = decode_blob(&fake.row_by_key(key).unwrap().data).unwrap();
    assert!(
        emptied.needs_sign_in(),
        "row must be emptied to refreshToken=''"
    );

    // Another machine signs in with a fresh refresh token; sync revives account 1.
    let fresh = seeded_blob(
        "broken",
        "u-err",
        "o-1",
        "acc-revived",
        "ref-revived",
        START + Duration::from_secs(9000),
        "host-b",
    );
    fake.update_row_data(&row_id, &fresh);

    let rep2 = bench.core.callback_sync("revive").await.unwrap();
    assert_eq!(rep2.adopted, 1);
    let (health_ok, access) = bench.core.with(|state, _, _| {
        let ok = matches!(state.pool.account(id(1)).unwrap().health(), Health::Ok);
        let acc = state.logins[&id(1)]
            .credential()
            .access()
            .expose()
            .to_owned();
        (ok, acc)
    });
    assert!(health_ok && access == "acc-revived");
    bench.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn locked_row_keeps_unexpired_token_and_fails_expired_transiently_never_error() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("cb-acc", Some("cb-ref"));
    let key = "teamrouter.anthropic.u-lock.o-1";
    fake.seed_row(
        key,
        &seeded_blob(
            "locked",
            "u-lock",
            "o-1",
            "acc-1",
            "ref-1",
            START + Duration::from_secs(120),
            "host-b",
        ),
    );
    fake.set_force_locked(key, true);

    // Case 1: expiring soon (2m left, unexpired) -> KeepCurrent, serves with acc-1.
    let (bench1, _disk1) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![oauth_account(1, "locked")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(
                "acc-1",
                "ref-1",
                START + Duration::from_secs(120),
                "u-lock",
                "o-1",
            ),
        )])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;
    let mut flight = bench1.open(ask(None));
    match flight.next().await {
        Step::Send(lease) => assert_eq!(lease.token().expose(), "acc-1"),
        other @ (Step::Answer(_) | Step::HeldFull { .. }) => {
            panic!("expected KeepCurrent send, got {other:?}")
        }
    }
    drop(flight);
    bench1.core.shutdown(Duration::from_secs(2)).await;

    // Case 2: already expired -> LockUnavailable, fails request transiently, health stays Ok.
    let (bench2, _disk2) = start_bench(
        Setup::new(
            &test_config(&fake.base_url()),
            vec![oauth_account(1, "locked")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(
                "acc-1",
                "ref-1",
                START - Duration::from_secs(60),
                "u-lock",
                "o-1",
            ),
        )])
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;
    let mut flight2 = bench2.open(ask(None));
    let step = flight2.next().await;
    assert!(
        matches!(step, Step::Answer(_)),
        "expected 503 answer, got {step:?}"
    );
    let health = bench2
        .core
        .with(|s, _, _| s.pool.account(id(1)).unwrap().health().clone());
    assert!(
        matches!(health, Health::Ok),
        "LockUnavailable must never put account in Health::Error: {health:?}"
    );
    bench2.core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn two_cores_coordinate_refresh_under_lock_calling_provider_once() {
    let fake_cb = FakeCallback::start().await.unwrap();
    fake_cb.register_token("cb-acc", Some("cb-ref"));
    let fake_anthro = FakeAnthropic::start(vec![tug_testkit::Account::new("race")])
        .await
        .unwrap();
    let initial = fake_anthro
        .tokens(&tug_testkit::AccountId::new("race"))
        .unwrap();
    let token_url: http::Uri = format!("{}/v1/oauth/token", fake_anthro.base_url())
        .parse()
        .unwrap();

    let key = "teamrouter.anthropic.u-race.o-1";
    let soon = START + Duration::from_secs(60);
    fake_cb.seed_row(
        key,
        &seeded_blob(
            "race",
            "u-race",
            "o-1",
            &initial.access,
            &initial.refresh,
            soon,
            "host-a",
        ),
    );

    let (bench_a, _disk_a) = start_bench(
        Setup::new(
            &test_config(&fake_cb.base_url()),
            vec![oauth_account(1, "race")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(&initial.access, &initial.refresh, soon, "u-race", "o-1"),
        )])
        .token_endpoint(token_url.clone())
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-a")
        .sync_timings(FAST_TIMINGS),
    )
    .await;
    let (bench_b, _disk_b) = start_bench(
        Setup::new(
            &test_config(&fake_cb.base_url()),
            vec![oauth_account(1, "race")],
        )
        .logins(vec![(
            id(1),
            oauth_cred(&initial.access, &initial.refresh, soon, "u-race", "o-1"),
        )])
        .token_endpoint(token_url)
        .callback_token(sample_cb_token("cb-acc", "cb-ref"))
        .callback_by("host-b")
        .sync_timings(FAST_TIMINGS),
    )
    .await;

    // Refresh on host A first, then trigger refresh on host B: host B acquires
    // lock, sees host A's new token in the locked row, adopts it without calling
    // the provider token endpoint a second time.
    let mut fa = bench_a.open(ask(None));
    let lease_a = match fa.next().await {
        Step::Send(lease) => lease,
        other @ (Step::Answer(_) | Step::HeldFull { .. }) => {
            panic!("host A expected send, got {other:?}")
        }
    };
    let tok_a = lease_a.token().expose().to_owned();
    assert_ne!(tok_a, initial.access);
    drop(fa);

    let mut fb = bench_b.open(ask(None));
    let lease_b = match fb.next().await {
        Step::Send(lease) => lease,
        other @ (Step::Answer(_) | Step::HeldFull { .. }) => {
            panic!("host B expected adopted send, got {other:?}")
        }
    };
    let tok_b = lease_b.token().expose().to_owned();
    drop(fb);

    assert_eq!(tok_b, tok_a, "host B must adopt host A's renewed token");
    assert_eq!(
        fake_anthro.requests().len(),
        1,
        "provider token endpoint must be called once"
    );

    bench_a.core.shutdown(Duration::from_secs(2)).await;
    bench_b.core.shutdown(Duration::from_secs(2)).await;
}
