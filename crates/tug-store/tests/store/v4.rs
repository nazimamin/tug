//! Schema V4 tests: V3 -> V4 migration with `state.db.v3.bak` and full
//! round-trip of `SubscriptionLost`, `sonnet`, `scoped_weekly`, `spend`,
//! `reset_credits`, `burn_rates`, `outside_spend`, and `quota_series`.

use std::collections::BTreeMap;

use tug_domain::{
    AccountId, AccountSettings, AffinityConversation, AffinityPin, AffinityReading,
    AffinityRoutedBucket, AffinitySnapshot, Bucket, BurnRateSlot, ConversationDigest, MessageId,
    NoticeState, OutsideSpendSlot, Provider, Quota, QuotaSample, Record, ResetCredits,
    ScopedWeekly, Seen, SessionId, Spend, SubscriptionLost, Text, Time, Used, Window,
};

use crate::support::{
    NOW, assert_migrated_from, database, folder, new_account, open, seed_schema_at, wait,
};

fn text(s: &str) -> Text {
    Text::new(s).unwrap()
}

#[test]
fn a_v3_database_is_backed_up_to_v3_bak_and_migrated_to_v4() {
    let dir = folder();
    let path = dir.path();
    let conn = database(path);
    seed_schema_at(&conn, 3);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, name, disabled) VALUES (42, 'anthropic', 'work', 0);",
    )
    .unwrap();
    drop(conn);

    let (snapshot, store) = open(path);
    assert_migrated_from(path, 3);
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].id(), AccountId::from(42));
    drop(store);
}

#[test]
fn quota_learners_and_series_round_trip() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let id = AccountId::from(1);
    let quota = Quota::default()
        .with_sonnet(Window::new(
            Some(Seen::new(Used::new(0.35).unwrap(), NOW)),
            Some(Time::from_millis(NOW.as_millis() + 86_400_000)),
        ))
        .with_scoped_weekly(vec![ScopedWeekly::new(
            text("opus"),
            Window::new(
                Some(Seen::new(Used::new(0.6).unwrap(), NOW)),
                Some(Time::from_millis(NOW.as_millis() + 172_800_000)),
            ),
        )])
        .with_spend(Some(Spend {
            enabled: true,
            used_minor: Some(4237),
            limit_minor: Some(10_000),
            currency: Some(text("USD")),
            exponent: Some(2),
            user_disabled: false,
            disabled_reason: None,
        }))
        .with_reset_credits(Some(ResetCredits {
            available: 2,
            applicable: Some(1),
            expires_at: Some(Time::from_millis(NOW.as_millis() + 864_000_000)),
            fable: 1,
            fable_expires_at: Some(Time::from_millis(NOW.as_millis() + 1_728_000_000)),
            seen_at: NOW,
        }));
    let lost = SubscriptionLost::new(text("Max"), NOW);
    wait(|done| {
        store.save(
            vec![
                Record::Added(new_account(1, "work")),
                Record::Quota {
                    account: id,
                    quota: quota.clone(),
                },
                Record::SubscriptionLost {
                    account: id,
                    lost: Some(lost.clone()),
                },
            ],
            done,
        );
    })
    .unwrap();
    let burn_slot = BurnRateSlot {
        burn_rate: Some(1e-7),
        last_u: Some(0.4),
        last_at: Some(NOW),
        burn_anchor_u: Some(0.35),
        burn_anchor_at: Some(Time::from_millis(NOW.as_millis() - 300_000)),
    };
    let out_slot = OutsideSpendSlot {
        last_u: 0.4,
        peak_u: 0.42,
        last_at: NOW,
        resets_at: Some(Time::from_millis(NOW.as_millis() + 86_400_000)),
        share: 0.05,
        idle_intervals: 3,
        intervals: 4,
        since: Time::from_millis(NOW.as_millis() - 3_600_000),
    };
    let sample = QuotaSample {
        at: NOW,
        weekly: Some(0.4),
        weekly_resets_at: Some(Time::from_millis(NOW.as_millis() + 86_400_000)),
        five_hour: Some(0.2),
        five_hour_resets_at: Some(Time::from_millis(NOW.as_millis() + 14_400_000)),
    };
    store.send_burn_rate(id, "unified7d".to_owned(), burn_slot);
    store.send_outside_spend(id, "unified7d".to_owned(), out_slot);
    store.send_quota_sample(id, sample);
    drop(store);

    let (snapshot, store) = open(dir.path());
    assert_eq!(snapshot.accounts.len(), 1);
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    assert_eq!(restored.quota(), &quota);
    assert_eq!(restored.subscription_lost(), Some(&lost));
    assert_eq!(
        snapshot.burn_rates,
        vec![(id, "unified7d".to_owned(), burn_slot)]
    );
    assert_eq!(
        snapshot.outside_spend,
        vec![(id, "unified7d".to_owned(), out_slot)]
    );
    assert_eq!(snapshot.quota_series, vec![(id, sample)]);
    drop(store);
}

#[test]
fn conc_caps_and_session_affinity_round_trip_and_clear() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let id = AccountId::from(7);
    wait(|done| {
        store.save(vec![Record::Added(new_account(7, "work"))], done);
    })
    .unwrap();

    let mut windows = BTreeMap::new();
    windows.insert(
        "unified7d".to_owned(),
        Time::from_millis(NOW.as_millis() + 86_400_000),
    );
    let mut handed_back = BTreeMap::new();
    handed_back.insert(
        "unified7d".to_owned(),
        Time::from_millis(NOW.as_millis() + 43_200_000),
    );
    let affinity = AffinitySnapshot {
        version: 1,
        conversations: vec![AffinityConversation {
            session: SessionId::try_from("sess-1").unwrap(),
            digest: Some(ConversationDigest::try_from("ABCDEFGHIJKLMNOPQRSTUV").unwrap()),
            last_seen: NOW,
            pins: vec![AffinityPin {
                bucket: Bucket::Weekly,
                account: id,
                provider: Provider::Anthropic,
                at: NOW,
                reading: Some(AffinityReading {
                    windows,
                    handed_back: Some(handed_back),
                    provider: Some(Provider::Anthropic),
                }),
            }],
            threads: vec![MessageId::try_from("msg_01").unwrap()],
        }],
        routed: vec![AffinityRoutedBucket {
            account: id,
            provider: Provider::Anthropic,
            minute: NOW.as_millis() / 60_000,
            count: 5,
        }],
    };
    store.send_concurrency_cap(id, 4.5);
    store.send_session_affinity(Some(affinity.clone()));
    drop(store);

    let (snapshot, store) = open(dir.path());
    assert_eq!(snapshot.concurrency_caps, vec![(id, 4.5)]);
    assert_eq!(snapshot.session_affinity, Some(affinity));

    // Clearing affinity deletes the persisted row.
    store.send_session_affinity(None);
    drop(store);

    let (snapshot, store) = open(dir.path());
    assert_eq!(snapshot.session_affinity, None);
    drop(store);
}

#[test]
fn claude_reset_hold_and_advice_notices_round_trip() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let id = AccountId::from(9);
    let hold_until = Time::from_millis(NOW.as_millis() + 3_600_000);
    let quota = Quota::default().with_claude_reset_hold_until(Some(hold_until));
    wait(|done| {
        store.save(
            vec![
                Record::Added(new_account(9, "work")),
                Record::Quota {
                    account: id,
                    quota: quota.clone(),
                },
            ],
            done,
        );
    })
    .unwrap();

    let s1 = SessionId::try_from("sess-oob").unwrap();
    let n1 = NoticeState {
        out_of_band: true,
        pinned_announced: None,
    };
    let s2 = SessionId::try_from("sess-pin").unwrap();
    let n2 = NoticeState {
        out_of_band: false,
        pinned_announced: Some(text("work")),
    };
    wait(|done| store.save_advice_notice(s1.clone(), n1.clone(), NOW, done)).unwrap();
    wait(|done| store.save_advice_notice(s2.clone(), n2.clone(), NOW, done)).unwrap();
    drop(store);

    let (snapshot, store) = open(dir.path());
    let restored = snapshot
        .accounts
        .into_iter()
        .next()
        .unwrap()
        .restore(AccountSettings::default());
    assert_eq!(restored.quota().claude_reset_hold_until(), Some(hold_until));
    let mut notices = snapshot.advice_notices;
    notices.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    assert_eq!(notices, vec![(s1, n1), (s2, n2)]);
    drop(store);
}
