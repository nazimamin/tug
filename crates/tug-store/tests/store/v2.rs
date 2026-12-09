//! Store tests: `accounts.cordoned_at`, durable `rules`, `sessions`,
//! `decisions`, `usage_ledger`, label/cardinality bounds, pruning, and
//! concurrent read-only `StoreReader` queries.

use tug_domain::{
    AccountChoice, AccountId, LaunchId, ModelChoice, ModelPattern, OnUnavailable, Provider, Record,
    Reservation, ReserveOthers, Role, Rule, RuleEnd, RuleEndReason, RuleId, RuleScope, SessionId,
    Text, Time, When,
};
use tug_store::{
    DecisionEntry, MAX_DISTINCT_MODELS, MAX_LABEL_CHARS, OTHER_MODEL_LABEL, PassedOverRow,
    PruneCutoff, SessionEntry, UsageEntry, UsageGroupBy, UsageQuery,
};

use crate::support::{NOW, folder, new_account, open, wait};

fn sid(raw: &str) -> SessionId {
    SessionId::try_from(raw).unwrap()
}

fn rid(raw: &str) -> RuleId {
    RuleId::try_from(raw).unwrap()
}

fn pat(raw: &str) -> ModelPattern {
    ModelPattern::new(raw).unwrap()
}

fn flush(store: &tug_store::Store) {
    // An acknowledged no-op record write flushes all batched entries queued before it.
    wait(|done| store.save(Vec::new(), done)).unwrap();
}

#[test]
fn cordoned_at_and_rules_round_trip_across_restart() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let cordon_at = Time::from_millis(NOW.as_millis() + 5_000);
    let rule = Rule {
        id: rid("rule-perm-1"),
        scope: RuleScope::Session(sid("s1")),
        when: When {
            provider: Some(Provider::Anthropic),
            models: vec![pat("*fable*")],
        },
        accounts: Some(AccountChoice::Prefer(vec![AccountId::from(1)])),
        model: Some(ModelChoice::Only(vec![pat("*fable*")])),
        reserve: Some(Reservation {
            account: AccountId::from(1),
            models: vec![pat("*fable*")],
            others: ReserveOthers::Overflow,
            permanent: true,
        }),
        bucket: None,
        on_unavailable: Some(OnUnavailable::Wait),
        color: None,
        ends: RuleEnd::At(Time::from_millis(NOW.as_millis() + 3_600_000)),
        created_at: NOW,
        last_seen_at: cordon_at,
        order: 7,
    };
    let ended_rule = Rule {
        id: rid("rule-ended"),
        scope: RuleScope::Launch(LaunchId::from(9)),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![AccountId::from(1)])),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: Some(OnUnavailable::Fail),
        color: None,
        ends: RuleEnd::SessionEnd,
        created_at: NOW,
        last_seen_at: NOW,
        order: 8,
    };
    wait(|done| {
        store.save(
            vec![
                Record::Added(new_account(1, "work")),
                Record::Cordoned {
                    account: AccountId::from(1),
                    since: Some(cordon_at),
                },
                Record::RuleSaved(rule.clone()),
                Record::RuleSaved(ended_rule),
                Record::RuleRemoved {
                    id: rid("rule-ended"),
                    ended_at: cordon_at,
                    reason: RuleEndReason::SessionEnded,
                },
            ],
            done,
        )
    })
    .unwrap();
    drop(store);

    let (snap, store2) = open(dir.path());
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].cordoned_at(), Some(cordon_at));
    assert_eq!(snap.rules, vec![rule]);

    // Uncordoning clears `cordoned_at`.
    wait(|done| {
        store2.save(
            vec![Record::Cordoned {
                account: AccountId::from(1),
                since: None,
            }],
            done,
        )
    })
    .unwrap();
    drop(store2);

    let (snap2, _store3) = open(dir.path());
    assert_eq!(snap2.accounts[0].cordoned_at(), None);
}

#[test]
fn session_upsert_preserves_existing_metadata() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    store.send_session(SessionEntry {
        id: sid("s1"),
        client: "claude-code".to_owned(),
        launch_id: Some(LaunchId::from(3)),
        folder: Text::new("/Users/dev/proj"),
        pid: Some(1234),
        pid_started_at: Some(NOW),
        title: None,
        first_seen_at: NOW,
        last_seen_at: NOW,
    });
    store.send_session(SessionEntry {
        id: sid("s1"),
        client: "claude-code".to_owned(),
        launch_id: None,
        folder: None,
        pid: None,
        pid_started_at: None,
        title: Text::new("Fix billing bug"),
        first_seen_at: Time::from_millis(NOW.as_millis() + 2_000),
        last_seen_at: Time::from_millis(NOW.as_millis() + 5_000),
    });
    flush(&store);

    let sess = reader.session_record(&sid("s1")).unwrap().unwrap();
    assert_eq!(
        sess.folder.as_ref().map(Text::as_str),
        Some("/Users/dev/proj")
    );
    assert_eq!(
        sess.title.as_ref().map(Text::as_str),
        Some("Fix billing bug")
    );
    assert_eq!(sess.pid, Some(1234));
    assert_eq!(sess.first_seen_at, NOW);

    drop(reader);
    drop(store);
}

fn decision_entry(idx: i64) -> DecisionEntry {
    DecisionEntry {
        ts: Time::from_millis(NOW.as_millis() + idx * 1_000),
        request_id: Some(format!("req-{idx}")),
        session_id: Some(sid("s1")),
        launch_id: Some(LaunchId::from(3)),
        provider: Provider::Anthropic,
        model: Some("claude-opus-5-5".to_owned()),
        advisor_model: None,
        role: Role::Main,
        account_id: Some(AccountId::from(1)),
        outcome_kind: "serve".to_owned(),
        how: Some("pinned".to_owned()),
        reason: None,
        moved: idx == 1,
        from_account_id: (idx == 1).then_some(AccountId::from(2)),
        passed_over: vec![PassedOverRow {
            account_id: 2,
            reason: "quota".to_owned(),
        }],
        rule_ids: vec![rid("r1")],
    }
}

#[test]
fn decision_timeline_paginates_newest_first() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    for idx in 0..3_i64 {
        store.send_decision(decision_entry(idx));
    }
    flush(&store);

    let last = reader.last_decision(&sid("s1")).unwrap().unwrap();
    assert_eq!(last.entry.request_id.as_deref(), Some("req-2"));
    assert_eq!(last.entry.rule_ids, vec![rid("r1")]);

    let page1 = reader.session_timeline(&sid("s1"), None, 2).unwrap();
    let ids1: Vec<_> = page1
        .rows
        .iter()
        .map(|r| (r.entry.request_id.as_deref(), r.entry.moved))
        .collect();
    assert_eq!(ids1, vec![(Some("req-2"), false), (Some("req-1"), true)]);
    assert!(page1.next_cursor.is_some());

    let page2 = reader
        .session_timeline(&sid("s1"), page1.next_cursor, 2)
        .unwrap();
    assert_eq!(page2.rows.len(), 1);
    assert_eq!(page2.rows[0].entry.request_id.as_deref(), Some("req-0"));
    assert_eq!(page2.next_cursor, None);

    drop(reader);
    drop(store);
}

#[test]
fn usage_ledger_queries_by_model_account_and_session() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    let t1 = Time::from_millis(NOW.as_millis() + 1_000);
    let t2 = Time::from_millis(NOW.as_millis() + 10_000);
    store.send_usage(UsageEntry {
        ts: t1,
        request_id: Some("u1".to_owned()),
        session_id: Some(sid("s1")),
        account_id: Some(AccountId::from(1)),
        provider: Provider::Anthropic,
        client: "claude-code".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        effort: Some("high".to_owned()),
        status: 200,
        input_tokens: 1_000,
        output_tokens: 500,
        cache_read_tokens: 10_000,
        cache_write_tokens: 2_000,
        tokens: 13_500,
        cost_micro: Some(26_000),
        client_key: None,
        capped: false,
    });
    store.send_usage(UsageEntry {
        ts: t2,
        request_id: Some("u2".to_owned()),
        session_id: Some(sid("s1")),
        account_id: Some(AccountId::from(2)),
        provider: Provider::Anthropic,
        client: "claude-code".to_owned(),
        model: "m".repeat(200),
        effort: None,
        status: 200,
        input_tokens: 200,
        output_tokens: 100,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        tokens: 300,
        cost_micro: None,
        client_key: None,
        capped: false,
    });
    flush(&store);

    let by_model = reader
        .usage_summary(&UsageQuery {
            since: Some(NOW),
            until: None,
            group_by: UsageGroupBy::Model,
            cursor: None,
            limit: 10,
        })
        .unwrap();
    assert_eq!(by_model.totals.requests, 2);
    assert_eq!(by_model.totals.tokens, 13_800);
    assert_eq!(by_model.totals.cost_micro, 26_000);
    assert_eq!(by_model.totals.unpriced_requests, 1);
    assert_eq!(by_model.rows[0].key, "claude-opus-5-5");
    assert_eq!(by_model.rows[1].key.len(), MAX_LABEL_CHARS);

    let acc_totals = reader.account_usage_totals(Some(NOW)).unwrap();
    assert_eq!(acc_totals.len(), 2);
    assert_eq!(acc_totals[0].account_id, AccountId::from(1));

    let sess_models = reader.session_usage_totals(&sid("s1")).unwrap();
    assert_eq!(sess_models.len(), 2);

    drop(reader);
    drop(store);
}

#[test]
fn usage_ledger_cardinality_cap_and_pruning() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    let t2 = Time::from_millis(NOW.as_millis() + 10_000);
    for i in 0..(MAX_DISTINCT_MODELS + 5) {
        store.send_usage(UsageEntry {
            ts: t2,
            request_id: None,
            session_id: None,
            account_id: Some(AccountId::from(1)),
            provider: Provider::Anthropic,
            client: "claude-code".to_owned(),
            model: format!("custom-model-{i}"),
            effort: None,
            status: 200,
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            tokens: 2,
            cost_micro: None,
            client_key: None,
            capped: false,
        });
    }
    flush(&store);
    let capped = reader
        .usage_summary(&UsageQuery {
            since: Some(NOW),
            until: None,
            group_by: UsageGroupBy::Model,
            cursor: None,
            limit: 500,
        })
        .unwrap();
    assert!(capped.rows.iter().any(|r| r.key == OTHER_MODEL_LABEL));

    let future = Time::from_millis(t2.as_millis() + 1_000);
    store.send_prune(PruneCutoff {
        decisions_before: future,
        usage_before: future,
        ended_rules_before: future,
        sessions_before: future,
    });
    flush(&store);
    let after_prune = reader
        .usage_summary(&UsageQuery {
            since: None,
            until: None,
            group_by: UsageGroupBy::Model,
            cursor: None,
            limit: 10,
        })
        .unwrap();
    assert_eq!(after_prune.totals.requests, 0);

    drop(reader);
    drop(store);
}

#[test]
fn review_regressions_atomic_launch_rules_distinct_models_and_negative_version() {
    let dir = folder();
    let (_, store) = open(dir.path());
    let reader = store.reader().unwrap();

    // Single-transaction launch + rule registration and ending.
    let lid = LaunchId::from(55);
    let launch_rule = Rule {
        id: rid("r-launch-55"),
        scope: RuleScope::Launch(lid),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![AccountId::from(1)])),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: None,
        color: None,
        ends: RuleEnd::SessionEnd,
        created_at: NOW,
        last_seen_at: NOW,
        order: 1,
    };
    let launch = tug_store::Launch::new(
        lid,
        tug_store::TokenHash::of("launch-token-55"),
        NOW,
        tug_store::Body::new(
            1,
            serde_json::json!({"client":"claude-code","cwd":"/tmp","pid":0,"mode":"mitm"}),
        ),
    );
    wait(|done| {
        store.register_launch_with_rules(launch, vec![Record::RuleSaved(launch_rule)], done);
    })
    .unwrap();

    // Two decisions at the exact same timestamp: last_decision must match top of timeline.
    for i in 0..2 {
        store.send_decision(DecisionEntry {
            ts: NOW,
            request_id: Some(format!("same-ts-{i}")),
            session_id: Some(sid("s-tie")),
            launch_id: Some(lid),
            provider: Provider::Anthropic,
            model: Some("claude-opus-5".to_owned()),
            advisor_model: None,
            role: Role::Main,
            account_id: Some(AccountId::from(1)),
            outcome_kind: "serve".to_owned(),
            how: Some("current".to_owned()),
            reason: None,
            moved: false,
            from_account_id: None,
            passed_over: Vec::new(),
            rule_ids: Vec::new(),
        });
    }

    // Sentinel '(unknown)' and '(other)' usage rows must not consume distinct_models slots.
    for model in ["(unknown)", "(other)"] {
        store.send_usage(UsageEntry {
            ts: NOW,
            request_id: None,
            session_id: None,
            account_id: Some(AccountId::from(1)),
            provider: Provider::Anthropic,
            client: "claude-code".to_owned(),
            model: model.to_owned(),
            effort: None,
            status: 200,
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            tokens: 2,
            cost_micro: None,
            client_key: None,
            capped: false,
        });
    }
    flush(&store);

    let timeline = reader.session_timeline(&sid("s-tie"), None, 10).unwrap();
    let last = reader.last_decision(&sid("s-tie")).unwrap().unwrap();
    assert_eq!(last.id, timeline.rows[0].id);
    assert_eq!(last.entry.request_id.as_deref(), Some("same-ts-1"));

    // Atomic end_launch_with_rules removes the rule and ends the launch together.
    let removal = Record::RuleRemoved {
        id: rid("r-launch-55"),
        ended_at: NOW,
        reason: RuleEndReason::SessionEnded,
    };
    wait(|done| store.end_launch_with_rules(lid, NOW, vec![removal], done)).unwrap();
    drop(reader);
    drop(store);

    let (restored, store2) = open(dir.path());
    assert!(restored.launches.is_empty());
    assert!(restored.rules.is_empty());
    drop(store2);

    // Negative PRAGMA user_version is rejected as Corrupt rather than silently accepted.
    let bad_dir = folder();
    let bad_path = bad_dir.path().join("state.db");
    {
        let conn = rusqlite::Connection::open(&bad_path).unwrap();
        conn.execute_batch("PRAGMA user_version = -1;").unwrap();
    }
    let err = tug_store::Store::open(bad_dir.path()).unwrap_err();
    assert!(
        matches!(err, tug_store::Error::Corrupt { .. }),
        "expected Corrupt, got {err:?}"
    );
}

#[test]
fn usage_cost_backfill_prices_newly_known_models_once() {
    fn fake_price(
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> Option<u64> {
        if model == "claude-fable-5-2" {
            Some(input * 8 + output * 40 + cache_read / 5 + cache_write * 10)
        } else {
            None
        }
    }

    let dir = folder();
    let (_, store) = open(dir.path());
    store.send_usage(UsageEntry {
        ts: NOW,
        request_id: Some("bf-1".to_owned()),
        session_id: Some(sid("s-bf")),
        account_id: Some(AccountId::from(1)),
        provider: Provider::Anthropic,
        client: "claude-code".to_owned(),
        model: "claude-fable-5-2".to_owned(),
        effort: None,
        status: 200,
        input_tokens: 1_000,
        output_tokens: 500,
        cache_read_tokens: 10_000,
        cache_write_tokens: 2_000,
        tokens: 13_500,
        cost_micro: None,
        client_key: None,
        capped: false,
    });
    store.send_usage(UsageEntry {
        ts: NOW,
        request_id: Some("bf-2".to_owned()),
        session_id: Some(sid("s-bf")),
        account_id: Some(AccountId::from(1)),
        provider: Provider::Anthropic,
        client: "claude-code".to_owned(),
        model: "claude-future-9".to_owned(),
        effort: None,
        status: 200,
        input_tokens: 500,
        output_tokens: 100,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        tokens: 600,
        cost_micro: None,
        client_key: None,
        capped: false,
    });
    flush(&store);
    drop(store);

    let (_, store2, updated) = tug_store::Store::open_with_hooks_and_pricing(
        dir.path(),
        tug_store::WriterHooks::default(),
        Some(fake_price),
    )
    .unwrap();
    assert_eq!(updated, 1);
    let reader = store2.reader().unwrap();
    let summary = reader
        .usage_summary(&UsageQuery {
            since: Some(NOW),
            until: None,
            group_by: UsageGroupBy::Model,
            cursor: None,
            limit: 10,
        })
        .unwrap();
    assert_eq!(summary.totals.cost_micro, 50_000);
    assert_eq!(summary.totals.unpriced_requests, 1);
    drop(reader);
    drop(store2);

    // Reopening again finds nothing left to backfill.
    let (_, store3, updated_again) = tug_store::Store::open_with_hooks_and_pricing(
        dir.path(),
        tug_store::WriterHooks::default(),
        Some(fake_price),
    )
    .unwrap();
    assert_eq!(updated_again, 0);
    drop(store3);
}
