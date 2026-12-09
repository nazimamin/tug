//! Schema V6 tests: V5 -> V6 migration with `state.db.v5.bak`, `client_key` and
//! `capped` columns on `usage_ledger`, `weekly_client_spend` aggregation, and
//! `client_usage_state` round-trip.

use tug_domain::{AccountId, Provider, Time};
use tug_store::{Body, UsageEntry};

use crate::support::{NOW, assert_migrated_from, database, folder, open, seed_schema_at, wait};

#[test]
fn a_v5_database_is_backed_up_to_v5_bak_and_migrated_to_v6() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 5);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled, auth_kind)
        VALUES (10, 'anthropic', 'work', 0, 'oauth');",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 5);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].id(), AccountId::from(10));
    assert_eq!(snapshot.client_usage, None);
    drop(store);
}

#[test]
fn client_usage_state_and_weekly_client_spend_round_trip() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    let week_start = NOW.as_millis();
    let week_end = week_start + 604_800_000;
    let prev_week = Time::from_millis(week_start - 1_000);
    let in_week = Time::from_millis(week_start + 5_000);
    let in_week_2 = Time::from_millis(week_start + 10_000);

    // Previous week row: excluded from [week_start, week_end).
    store.send_usage(UsageEntry {
        ts: prev_week,
        request_id: Some("r-prev".to_owned()),
        session_id: None,
        account_id: Some(AccountId::from(1)),
        provider: Provider::Anthropic,
        client: "claude-code".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        effort: None,
        status: 200,
        input_tokens: 100,
        output_tokens: 50,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        tokens: 150,
        cost_micro: Some(9_000_000),
        client_key: Some("alice".to_owned()),
        capped: false,
    });
    // Two served rows for alice, one for bob, one capped row for alice (excluded).
    for (req, ts, key, cost, capped, status) in [
        ("r1", in_week, Some("alice"), Some(1_250_000), false, 200),
        ("r2", in_week_2, Some("alice"), Some(750_000), false, 200),
        ("r3", in_week, Some("bob"), Some(500_000), false, 200),
        ("r4", in_week_2, Some("alice"), Some(999_999), true, 403),
        ("r5", in_week_2, None, Some(400_000), false, 200),
    ] {
        store.send_usage(UsageEntry {
            ts,
            request_id: Some(req.to_owned()),
            session_id: None,
            account_id: (!capped).then_some(AccountId::from(1)),
            provider: Provider::Anthropic,
            client: "claude-code".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            effort: None,
            status,
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            tokens: 15,
            cost_micro: cost,
            client_key: key.map(str::to_owned),
            capped,
        });
    }

    let body = Body::new(
        1,
        serde_json::json!({
            "clients": { "alice": { "requests": 2, "inputTokens": 20, "outputTokens": 10 } },
            "dimensions": {}
        }),
    );
    store.send_client_usage(Some(body.clone()));
    wait(|done| store.save(Vec::new(), done)).unwrap();

    let spend = reader.weekly_client_spend(week_start, week_end).unwrap();
    assert_eq!(
        spend,
        vec![("alice".to_owned(), 2_000_000), ("bob".to_owned(), 500_000)]
    );

    drop(reader);
    drop(store);

    let (snapshot, store2) = open(dir.path());
    assert_eq!(snapshot.client_usage, Some(body));

    // Clearing client_usage deletes the persisted row.
    store2.send_client_usage(None);
    drop(store2);

    let (snapshot2, _store3) = open(dir.path());
    assert_eq!(snapshot2.client_usage, None);
}
