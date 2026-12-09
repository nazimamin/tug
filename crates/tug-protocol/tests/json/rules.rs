//! `/v1/rules`, `/v1/reservations`, and session detail / timeline wire shapes.

use tug_protocol::{
    AccountChoiceKind, AccountRef, AddedRule, Cordoned, DecisionPassedOver, DecisionRecord,
    ModelChoiceKind, ModelUsage, NewRule, OnUnavailable, Provider, Released, Reservation,
    ReservationList, ReserveOthers, Role, RouteAccountPreview, RoutePreview, RoutePreviewList,
    Rule, RuleAccounts, RuleAccountsSpec, RuleColor, RuleEnd, RuleEndSpec, RuleHolder, RuleList,
    RuleModel, RuleReservation, RuleScope, RuleScopeSpec, RuleWhen, RuleWhenSpec, SessionDetail,
    SessionTimeline, ThresholdKey, UsageTotals,
};

use crate::{Reply, account, at, reply, shape};

pub fn sample_rule() -> Rule {
    Rule {
        id: "r-1".into(),
        scope: RuleScope::Session {
            session: "sess-1".into(),
        },
        when: RuleWhen {
            provider: Some(Provider::Anthropic),
            models: vec!["*fable*".into()],
        },
        accounts: Some(RuleAccounts {
            kind: AccountChoiceKind::Only,
            accounts: vec![AccountRef {
                id: account::WORK,
                name: Some("work".into()),
            }],
        }),
        model: Some(RuleModel {
            kind: ModelChoiceKind::Only,
            patterns: vec!["*fable*".into()],
        }),
        reserve: Some(RuleReservation {
            account: AccountRef {
                id: account::WORK,
                name: Some("work".into()),
            },
            models: vec!["*fable*".into()],
            others: ReserveOthers::Never,
            permanent: false,
        }),
        bucket: Some(ThresholdKey::Unified7dFable),
        on_unavailable: Some(OnUnavailable::Wait),
        ends: RuleEnd::At {
            at: at("2026-11-28T11:30:00Z"),
        },
        created_at: at("2026-11-28T09:30:00Z"),
        last_seen_at: at("2026-11-28T09:31:00Z"),
        shadowed: false,
        target: Some(AccountRef {
            id: account::WORK,
            name: Some("work".into()),
        }),
        color: Some(RuleColor::Cyan),
    }
}

pub fn sample_reservation() -> Reservation {
    Reservation {
        rule: "r-1".into(),
        holder: RuleHolder::Session {
            session: "sess-1".into(),
        },
        account: AccountRef {
            id: account::WORK,
            name: Some("work".into()),
        },
        models: vec!["*fable*".into()],
        others: ReserveOthers::Overflow,
        permanent: true,
        ends: RuleEnd::Cleared,
        created_at: at("2026-11-28T09:30:00Z"),
        last_seen_at: at("2026-11-28T09:31:00Z"),
    }
}

pub fn sample_decision() -> DecisionRecord {
    DecisionRecord {
        id: Some(42),
        at: at("2026-11-28T09:30:00Z"),
        request_id: Some("req-1".into()),
        launch: Some(10),
        provider: Provider::Anthropic,
        model: Some("claude-opus-5".into()),
        advisor_model: None,
        role: Role::Main,
        account: Some(AccountRef {
            id: account::WORK,
            name: Some("work".into()),
        }),
        outcome: "serve".into(),
        how: Some("pinned".into()),
        reason: None,
        moved: true,
        from_account: Some(AccountRef {
            id: 1_795_858_200_002,
            name: Some("spare".into()),
        }),
        passed_over: vec![DecisionPassedOver {
            account: AccountRef {
                id: 1_795_858_200_002,
                name: Some("spare".into()),
            },
            reason: "reserved".into(),
        }],
        rule_ids: vec!["r-1".into()],
    }
}

pub fn sample_detail() -> SessionDetail {
    SessionDetail {
        id: "sess-1".into(),
        client: "claude-code".into(),
        launch: Some(10),
        folder: Some("/work/tug".into()),
        pid: Some(4242),
        title: Some("Fix parser".into()),
        first_seen: at("2026-11-28T09:00:00Z"),
        last_seen: at("2026-11-28T09:30:00Z"),
        active: true,
        in_flight: 0,
        requests: 3,
        conversations: 1,
        models: Vec::new(),
        persisted_usage: vec![ModelUsage {
            model: "claude-opus-5".into(),
            totals: UsageTotals {
                requests: 3,
                tokens: 1500,
                input: 1000,
                output: 500,
                cache_read: 0,
                cache_creation: 0,
                cost_micro: 12_500,
                unpriced_requests: 0,
            },
        }],
        rules: vec![sample_rule()],
        last_decision: Some(sample_decision()),
        last_event: "7f3a09c2:20".into(),
    }
}

pub fn shapes() {
    shape(
        &NewRule {
            scope: RuleScopeSpec::Session {
                session: "sess-1".to_owned(),
            },
            when: RuleWhenSpec {
                provider: Some(Provider::Anthropic),
                models: vec!["*fable*".to_owned()],
            },
            accounts: Some(RuleAccountsSpec {
                kind: AccountChoiceKind::Only,
                accounts: vec![account::WORK],
            }),
            model: None,
            reserve: None,
            on_unavailable: Some(OnUnavailable::Wait),
            ends: RuleEndSpec::For { seconds: 3600 },
        },
        r#"{
  "scope": {
    "kind": "session",
    "session": "sess-1"
  },
  "when": {
    "provider": "anthropic",
    "models": [
      "*fable*"
    ]
  },
  "accounts": {
    "kind": "only",
    "accounts": [
      1795858200001
    ]
  },
  "model": null,
  "reserve": null,
  "on_unavailable": "wait",
  "ends": {
    "kind": "for",
    "seconds": 3600
  }
}"#,
    );

    // Revision 3/4 account JSON lacking `cordoned_at` and `cordon_remaining` still reads.
    let mut old_account: serde_json::Value = serde_json::from_str(account::WORK_JSON).unwrap();
    old_account.as_object_mut().unwrap().remove("cordoned_at");
    old_account
        .as_object_mut()
        .unwrap()
        .remove("cordon_remaining");
    let decoded: tug_protocol::Account = serde_json::from_value(old_account).unwrap();
    assert_eq!(decoded.cordoned_at, None);
    assert_eq!(decoded.cordon_remaining, 0);

    // Newer unknown tagged variants on RuleScope, RuleEnd, and RuleHolder decode cleanly.
    let scope: RuleScope = serde_json::from_str(r#"{"kind":"org","org":"acme"}"#).unwrap();
    assert_eq!(scope, RuleScope::Unknown);
    let end: RuleEnd = serde_json::from_str(r#"{"kind":"cron","expr":"0 * * * *"}"#).unwrap();
    assert_eq!(end, RuleEnd::Unknown);
    let holder: RuleHolder = serde_json::from_str(r#"{"kind":"team","team":"core"}"#).unwrap();
    assert_eq!(holder, RuleHolder::Unknown);

    // Revision 7 route preview list & RuleColor round-trip cleanly.
    let previews = RoutePreviewList {
        routes: vec![RoutePreview {
            name: "fable".into(),
            provider: Provider::Anthropic,
            patterns: vec!["*fable*".into()],
            bucket: Some(ThresholdKey::Unified7dFable),
            color: Some(RuleColor::Magenta),
            auto_created: true,
            pinned: None,
            accounts: vec![RouteAccountPreview {
                account: AccountRef {
                    id: account::WORK,
                    name: Some("work".into()),
                },
                eligible: true,
            }],
            target: Some(AccountRef {
                id: account::WORK,
                name: Some("work".into()),
            }),
            shadowed: false,
        }],
        last_event: "7f3a09c2:20".into(),
    };
    let encoded = serde_json::to_string(&previews).unwrap();
    assert_eq!(
        serde_json::from_str::<RoutePreviewList>(&encoded).unwrap(),
        previews
    );
    assert_eq!(
        serde_json::from_str::<RuleColor>(r#""purple""#).unwrap(),
        RuleColor::Unknown
    );
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply(
            "rule_list",
            &RuleList {
                rules: vec![sample_rule()],
                last_event: "7f3a09c2:20".into(),
            },
        ),
        reply(
            "added_rule",
            &AddedRule {
                rule: sample_rule(),
                session_seen: Some(true),
            },
        ),
        reply(
            "reservation_list",
            &ReservationList {
                reservations: vec![sample_reservation()],
                last_event: "7f3a09c2:20".into(),
            },
        ),
        reply(
            "cordoned",
            &Cordoned {
                account: account::work(),
                cordoned: true,
                remaining: 2,
                in_service: 1,
            },
        ),
        reply(
            "released",
            &Released {
                account: account::work(),
                released: 2,
                still_current: true,
            },
        ),
        reply("session_detail", &sample_detail()),
        reply(
            "session_timeline",
            &SessionTimeline {
                session: "sess-1".into(),
                entries: vec![sample_decision()],
                next_cursor: Some(41),
            },
        ),
    ]
}
