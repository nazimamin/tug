//! Schema V8 tests: V7 -> V8 migration with `state.db.v7.bak`, split per-minute
//! API-key ITPM/OTPM columns, and per-dimension reset timestamps.

use tug_domain::{
    AccountId, AccountName, AccountSettings, ApiDimensionReading, ApiRateLimit, ApiReadings,
    AuthKind, NewAccount, Plan, Provider, Quota, Record, Time,
};

use crate::support::{NOW, assert_migrated_from, database, folder, open, seed_schema_at, wait};

#[test]
fn migrating_v7_backs_up_db_to_v7_bak_and_adds_split_api_rate_limit_columns() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 7);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled, auth_kind)
        VALUES (10, 'anthropic', 'api-acct', 0, 'api_key');
        INSERT INTO quotas (account, tokens_limit, tokens_remaining, requests_limit, requests_remaining, api_resets_at)
        VALUES (10, 96000, 60000, 1000, 999, 1762041660000);",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 7);
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    let api = restored.quota().api().unwrap();
    assert_eq!(api.tokens_limit(), Some(96_000));
    assert_eq!(api.requests_limit(), Some(1_000));
    assert_eq!(api.input_tokens_limit(), None);
    assert_eq!(api.output_tokens_limit(), None);
    drop(store);
}

#[test]
fn split_api_rate_limits_and_per_dimension_resets_round_trip() {
    let dir = folder();
    let id = AccountId::from(88);
    let tok_reset = Time::from_millis(NOW.as_millis() + 30_000);
    let req_reset = Time::from_millis(NOW.as_millis() + 5_000);
    let in_reset = Time::from_millis(NOW.as_millis() + 26_000);
    let out_reset = Time::from_millis(NOW.as_millis() + 2_000);
    let api = ApiRateLimit::from_readings(ApiReadings {
        tokens: ApiDimensionReading {
            limit: Some(96_000),
            remaining: Some(60_500),
            resets_at: Some(tok_reset),
        },
        requests: ApiDimensionReading {
            limit: Some(1_000),
            remaining: Some(999),
            resets_at: Some(req_reset),
        },
        input_tokens: ApiDimensionReading {
            limit: Some(80_000),
            remaining: Some(45_000),
            resets_at: Some(in_reset),
        },
        output_tokens: ApiDimensionReading {
            limit: Some(16_000),
            remaining: Some(15_500),
            resets_at: Some(out_reset),
        },
    });
    let quota = Quota::default().with_api(Some(api));

    {
        let (_, store) = open(dir.path());
        wait(|done| {
            store.save(
                vec![
                    Record::Added(
                        NewAccount::new(
                            id,
                            Provider::Anthropic,
                            AccountName::new("split-api").unwrap(),
                            AccountSettings::default(),
                            Plan::default(),
                        )
                        .with_auth_kind(AuthKind::ApiKey),
                    ),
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
    }

    let (snapshot, store) = open(dir.path());
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    assert_eq!(restored.quota(), &quota);
    drop(store);
}
