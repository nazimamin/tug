//! Schema V5 tests: V4 -> V5 migration with `state.db.v4.bak`, `AuthKind`
//! persistence, `ApiRateLimit` round-trip, and restore hardening for
//! non-positive per-minute limits.

use tug_domain::{
    AccountId, AccountName, AccountSettings, ApiRateLimit, AuthKind, NewAccount, Plan, Provider,
    Quota, Record, Time,
};
use tug_store::{Error, Store};

use crate::support::{NOW, assert_migrated_from, database, folder, open, seed_schema_at, wait};

#[test]
fn a_v4_database_is_backed_up_to_v4_bak_and_migrated_to_v5() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 4);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled) VALUES (42, 'anthropic', 'work', 0);",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 4);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].id(), AccountId::from(42));
    assert_eq!(snapshot.accounts[0].auth_kind(), AuthKind::OAuth);
    drop(store);
}

#[test]
fn api_key_account_and_per_minute_quota_round_trip_and_sanitize_bad_limits() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let id = AccountId::from(77);
    let new = NewAccount::new(
        id,
        Provider::Anthropic,
        AccountName::new("api-1").unwrap(),
        AccountSettings::default(),
        Plan::default(),
    )
    .with_auth_kind(AuthKind::ApiKey);
    let resets = Time::from_millis(NOW.as_millis() + 60_000);
    let api = ApiRateLimit::new(
        Some(100_000),
        Some(20_000),
        Some(500),
        Some(120),
        Some(resets),
    );
    let quota = Quota::default().with_api(Some(api));

    wait(|done| {
        store.save(
            vec![
                Record::Added(new),
                Record::Quota {
                    account: id,
                    quota: quota.clone(),
                },
            ],
            done,
        );
    })
    .unwrap();
    drop(store);

    let (snapshot, store) = open(dir.path());
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].auth_kind(), AuthKind::ApiKey);
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    assert_eq!(restored.auth_kind(), AuthKind::ApiKey);
    assert_eq!(restored.quota(), &quota);
    drop(store);

    assert_poisoned_limits_and_corrupt_auth_kind(dir.path(), resets);
}

fn assert_poisoned_limits_and_corrupt_auth_kind(dir: &std::path::Path, resets: Time) {
    // Poison tokens_limit = 0 and requests_limit = -10 directly in SQLite:
    // restore must drop both (limit, remaining) pairs while preserving api_resets_at.
    let conn = database(dir);
    conn.execute(
        "UPDATE quotas SET tokens_limit = 0, tokens_remaining = 500, \
         requests_limit = -10, requests_remaining = 5 WHERE account = 77",
        [],
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(dir);
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    let api = restored.quota().api().expect("api_resets_at kept");
    assert_eq!(api.tokens_limit(), None);
    assert_eq!(api.tokens_remaining(), None);
    assert_eq!(api.requests_limit(), None);
    assert_eq!(api.requests_remaining(), None);
    assert_eq!(api.resets_at(), Some(resets));
    drop(store);

    // Unknown auth_kind string is refused as corrupt.
    let conn = database(dir);
    conn.execute("UPDATE accounts SET auth_kind = 'bogus' WHERE id = 77", [])
        .unwrap();
    drop(conn);

    let err = Store::open(dir).unwrap_err();
    assert!(
        matches!(
            err,
            Error::Corrupt {
                table: "accounts",
                column: "auth_kind",
            }
        ),
        "expected Corrupt auth_kind, got {err:?}"
    );
}
