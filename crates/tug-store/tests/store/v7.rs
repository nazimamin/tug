//! Schema V7 tests: V6 -> V7 migration with `state.db.v6.bak`, persisted local
//! prepaid credit ledgers (`credit_ledgers`), delete, and `ON DELETE CASCADE`.

use serde_json::json;
use tug_domain::{
    AccountId, AccountName, AccountSettings, AuthKind, NewAccount, Plan, Provider, Record,
};
use tug_store::Body;

use crate::support::{assert_migrated_from, database, folder, open, seed_schema_at, wait};

#[test]
fn migrating_v6_backs_up_db_to_v6_bak_and_creates_credit_ledgers_table() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 6);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled, auth_kind)
        VALUES (10, 'anthropic', 'api-acct', 0, 'api_key');",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 6);
    assert_eq!(snapshot.accounts.len(), 1);
    assert!(snapshot.credit_ledgers.is_empty());
    drop(store);
}

#[test]
fn credit_ledger_round_trips_and_cascades_on_account_removal() {
    let dir = folder();
    let id = AccountId::from(100);
    {
        let (_, store) = open(dir.path());
        wait(|done| {
            store.save(
                vec![Record::Added(
                    NewAccount::new(
                        id,
                        Provider::Anthropic,
                        AccountName::new("credit-acct").unwrap(),
                        AccountSettings::default(),
                        Plan::default(),
                    )
                    .with_auth_kind(AuthKind::ApiKey),
                )],
                done,
            )
        })
        .unwrap();
        let body = Body::new(
            1,
            json!({
                "cycle_start": 1_762_041_600_000_i64,
                "cycle_end": 1_764_633_600_000_i64,
                "since": 1_762_041_600_000_i64,
                "spent_minor": 125.75,
                "replies": 3,
                "unpriced_replies": 0,
                "unpriced": {},
                "last_at": 1_762_050_000_000_i64
            }),
        );
        store.send_credit_ledger(id, Some(body));
        drop(store);
    }

    {
        let (snapshot, store) = open(dir.path());
        assert_eq!(snapshot.credit_ledgers.len(), 1);
        assert_eq!(snapshot.credit_ledgers[0].0, id);
        assert_eq!(snapshot.credit_ledgers[0].1.version(), 1);
        assert_eq!(snapshot.credit_ledgers[0].1.value()["replies"], json!(3));

        // Removing the account cascades the ledger row automatically.
        wait(|done| store.save(vec![Record::Removed(id)], done)).unwrap();
        drop(store);
    }

    let (snapshot, store) = open(dir.path());
    assert!(snapshot.credit_ledgers.is_empty());
    drop(store);
}
