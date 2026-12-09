//! Schema V3 tests: V2 -> V3 migration with `state.db.v2.bak`, Codex quota /
//! plan / model-denials / rule-color / per-provider-current round-trip, and
//! read-only `audit_state_dir` inspection.

use std::num::NonZeroU32;

use tug_domain::{
    AccountChoice, AccountId, AccountName, AccountSettings, CodexModelBucket, CodexModelLimit,
    Current, Health, ModelDenial, ModelId, NewAccount, Plan, Provider, Quota, Record, Restored,
    Rule, RuleColor, RuleEnd, RuleId, RuleName, RuleScope, Seen, Text, Time, Used, When, Window,
};
use tug_store::{Body, Credential, Secret, audit_state_dir};

use crate::support::{
    NOW, assert_migrated_from, database, folder, new_account, open, seed_schema_at, wait,
};

fn text(s: &str) -> Text {
    Text::new(s).unwrap()
}

#[test]
fn a_v2_database_is_backed_up_to_v2_bak_and_migrated_to_v3() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 2);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled, cordoned_at)
        VALUES (7, 'anthropic', 'work', 0, 1700000000000);",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 2);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].id(), AccountId::from(7));
    assert_eq!(snapshot.accounts[0].plan().codex_plan_type(), None);
    drop(store);
}

#[test]
fn codex_plan_quota_denials_rule_color_and_dual_provider_currents_round_trip() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let codex_id = AccountId::from(2);
    let codex_account = NewAccount::new(
        codex_id,
        Provider::Codex,
        AccountName::new("codex-pro").unwrap(),
        AccountSettings::default(),
        Plan::codex(Some(text("pro"))),
    );
    let quota = Quota::default()
        .with_five_hour(Window::new(
            Some(Seen::new(Used::new(0.4).unwrap(), NOW)),
            Some(Time::from_millis(NOW.as_millis() + 3_600_000)),
        ))
        .with_codex_buckets(vec![CodexModelBucket::new(
            text("codex_bengalfox"),
            text("GPT-5.3-Codex-Spark"),
            Used::new(0.75).unwrap(),
            Some(Time::from_millis(NOW.as_millis() + 86_400_000)),
            NOW,
        )])
        .with_codex_model_limits(vec![CodexModelLimit::new(
            text("gpt-5.3-codex-spark"),
            text("gpt-5.3-codex-spark"),
        )]);
    let denial = ModelDenial::new(
        ModelId::new("gpt-5.3-codex").unwrap(),
        Some(Time::from_millis(NOW.as_millis() + 300_000)),
        Some(text("not supported on free plan")),
        NOW,
        NonZeroU32::new(1).unwrap(),
    );
    let rule = Rule {
        id: RuleId::try_from("standing-codex").unwrap(),
        scope: RuleScope::Standing(RuleName::new("codex-fast").unwrap()),
        when: When {
            provider: Some(Provider::Codex),
            models: Vec::new(),
        },
        accounts: Some(AccountChoice::Prefer(vec![codex_id])),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: None,
        color: Some(RuleColor::Cyan),
        ends: RuleEnd::Cleared,
        created_at: NOW,
        last_seen_at: NOW,
        order: 1,
    };

    wait(|done| {
        store.save(
            vec![
                Record::Added(new_account(1, "claude-work")),
                Record::Added(codex_account),
                Record::Quota {
                    account: codex_id,
                    quota: quota.clone(),
                },
                Record::Rests {
                    account: codex_id,
                    health: Health::Ok,
                    entitlement: None,
                    billing_until: None,
                    credits: Vec::new(),
                    model_denials: vec![denial.clone()],
                },
                Record::Current {
                    provider: Provider::Anthropic,
                    current: Current::Auto(AccountId::from(1)),
                },
                Record::Current {
                    provider: Provider::Codex,
                    current: Current::Chosen(codex_id),
                },
                Record::RuleSaved(rule.clone()),
            ],
            done,
        );
    })
    .unwrap();
    drop(store);

    let (snapshot, _store) = open(dir.path());
    assert_eq!(
        snapshot.standings,
        [
            Restored::new(Current::Auto(AccountId::from(1))),
            Restored::new(Current::Chosen(codex_id)),
        ]
    );
    assert_eq!(snapshot.rules, [rule]);
    let restored = snapshot
        .accounts
        .into_iter()
        .find(|a| a.id() == codex_id)
        .unwrap()
        .restore(AccountSettings::default());
    assert_eq!(restored.provider(), Provider::Codex);
    assert_eq!(
        restored.plan().codex_plan_type().map(Text::as_str),
        Some("pro")
    );
    assert_eq!(restored.quota(), &quota);
    assert_eq!(restored.model_denials(), &[denial]);
}

#[test]
fn audit_state_dir_reports_orphans_missing_credentials_and_modes_without_locking() {
    let dir = folder();
    let (_, store) = open(dir.path());
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    let cred = Credential::new(
        Secret::from("access-1"),
        Some(Secret::from("refresh-1")),
        NOW,
        Body::new(1, serde_json::json!({})),
    );
    wait(|done| store.replace_credential(AccountId::from(99), cred, done)).unwrap();

    // Runs while `store` holds the folder lock!
    let audit = audit_state_dir(dir.path()).unwrap();
    assert_eq!(audit.schema_version, Some(8));
    assert_eq!(audit.latest_schema_version, 8);
    assert_eq!(audit.account_count, 1);
    assert_eq!(audit.credential_count, 1);
    assert_eq!(audit.without_credential, [AccountId::from(1)]);
    assert_eq!(audit.without_account, [AccountId::from(99)]);
    assert_eq!(audit.db_mode, Some(0o600));
    assert_eq!(audit.credentials_mode, Some(0o600));
    drop(store);
}
