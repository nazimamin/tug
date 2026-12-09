//! CLI commands: `pin`, `unpin`, `reserve`, `unreserve`, `hold-model`, `rules`,
//! `accounts cordon|uncordon|release`, `sessions show|timeline`, `why`,
//! `usage`, `status` sections, `env` pin flags / `TC_ACCT`, and `statusline`
//! safety bounds.

use std::fs;
use std::io::{self, BufReader, Cursor, Read};
use std::time::{Duration, Instant};

use tug_cli::Exit;
use tug_protocol::{
    Account, AccountChoiceKind, AccountQuota, AddedRule, Bucket, BucketSource, Buckets, Cordoned,
    DecisionPassedOver, DecisionRecord, ErrorCode, Family, Launch, LaunchRule, ModelChoiceKind,
    ModelUsage, NewLaunch, NewRule, OnUnavailable, PoolBucket, PoolQuota, Provider, QuotaSummary,
    Released, Reservation, ReservationList, ReserveOthers, Role, Rule, RuleAccounts, RuleEnd,
    RuleHolder, RuleList, RuleModel, RuleReservation, RuleScope, RuleWhen, RulesChanged, Secret,
    SessionDetail, SessionModel, SessionTimeline, Settings, SettingsChanged, SettingsFile,
    SettingsPatch, ThresholdKey, Tier, Tokens, UnpinRequest, UnreserveRequest, UsageGroupBy,
    UsageRow, UsageSummary, UsageTotals, UsageWindow,
};

use crate::fake::{Replies, TOKEN};
use crate::replies::{
    HOUR, LAUNCH, MINUTE, SPARE, WORK, account_list, accounts, at, no_sessions, plain_quota,
    reference, server, status_sessions, text, work,
};
use crate::snapshot::snapshot;
use crate::support::{Streams, World};

const SESSION_ID: &str = "3f2a1b9c-0000-4000-8000-000000000001";

fn sample_pin_rule() -> Rule {
    Rule {
        id: text("r-101"),
        scope: RuleScope::Session {
            session: text(SESSION_ID),
        },
        when: RuleWhen {
            provider: None,
            models: vec![text("*fable*")],
        },
        accounts: Some(RuleAccounts {
            kind: AccountChoiceKind::Only,
            accounts: vec![reference(WORK, "work")],
        }),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: Some(OnUnavailable::Wait),
        ends: RuleEnd::At { at: at(2 * HOUR) },
        created_at: at(-10 * MINUTE),
        last_seen_at: at(-MINUTE),
        shadowed: false,
        target: None,
        color: None,
    }
}

fn sample_reserve_rule() -> Rule {
    Rule {
        id: text("r-102"),
        scope: RuleScope::Session {
            session: text(SESSION_ID),
        },
        when: RuleWhen {
            provider: None,
            models: vec![text("*fable*")],
        },
        accounts: None,
        model: None,
        reserve: Some(RuleReservation {
            account: reference(WORK, "work"),
            models: vec![text("*fable*")],
            others: ReserveOthers::Never,
            permanent: true,
        }),
        bucket: None,
        on_unavailable: None,
        ends: RuleEnd::Cleared,
        created_at: at(-15 * MINUTE),
        last_seen_at: at(-MINUTE),
        shadowed: false,
        target: None,
        color: None,
    }
}

fn sample_standing_rules() -> Vec<Rule> {
    vec![
        Rule {
            id: text("standing:fable-pool"),
            scope: RuleScope::Standing {
                name: text("fable-pool"),
            },
            when: RuleWhen {
                provider: Some(Provider::Anthropic),
                models: vec![text("*fable*")],
            },
            accounts: Some(RuleAccounts {
                kind: AccountChoiceKind::Only,
                accounts: vec![reference(WORK, "work")],
            }),
            model: None,
            reserve: None,
            bucket: Some(ThresholdKey::Unified7dFable),
            on_unavailable: None,
            ends: RuleEnd::Cleared,
            created_at: at(-HOUR),
            last_seen_at: at(-HOUR),
            shadowed: false,
            target: Some(reference(WORK, "work")),
            color: None,
        },
        Rule {
            id: text("standing:block-haiku"),
            scope: RuleScope::Standing {
                name: text("block-haiku"),
            },
            when: RuleWhen::default(),
            accounts: None,
            model: Some(RuleModel {
                kind: ModelChoiceKind::Never,
                patterns: vec![text("*haiku*")],
            }),
            reserve: None,
            bucket: None,
            on_unavailable: None,
            ends: RuleEnd::Cleared,
            created_at: at(-HOUR),
            last_seen_at: at(-HOUR),
            shadowed: false,
            target: None,
            color: None,
        },
        Rule {
            id: text("standing:haiku-route"),
            scope: RuleScope::Standing {
                name: text("haiku-route"),
            },
            when: RuleWhen {
                provider: None,
                models: vec![text("*haiku*")],
            },
            accounts: Some(RuleAccounts {
                kind: AccountChoiceKind::Only,
                accounts: vec![reference(SPARE, "spare")],
            }),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            ends: RuleEnd::Cleared,
            created_at: at(-HOUR),
            last_seen_at: at(-HOUR),
            shadowed: true,
            target: None,
            color: None,
        },
    ]
}

fn sample_rule_list() -> RuleList {
    let mut rules = vec![sample_pin_rule(), sample_reserve_rule()];
    rules.extend(sample_standing_rules());
    RuleList {
        rules,
        last_event: text("7f3a09c2:4820"),
    }
}

fn sample_reservations() -> ReservationList {
    ReservationList {
        reservations: vec![Reservation {
            rule: text("r-102"),
            holder: RuleHolder::Session {
                session: text(SESSION_ID),
            },
            account: reference(WORK, "work"),
            models: vec![text("*fable*")],
            others: ReserveOthers::Never,
            permanent: true,
            ends: RuleEnd::Cleared,
            created_at: at(-15 * MINUTE),
            last_seen_at: at(-MINUTE),
        }],
        last_event: text("7f3a09c2:4820"),
    }
}

fn sample_decision(id: i64, offset_min: i64, moved: bool) -> DecisionRecord {
    DecisionRecord {
        id: Some(id),
        at: at(-offset_min * MINUTE),
        request_id: Some(text("req-42")),
        launch: Some(LAUNCH),
        provider: Provider::Anthropic,
        model: Some(text("claude-fable-4-5")),
        advisor_model: None,
        role: Role::Main,
        account: Some(reference(WORK, "work")),
        outcome: text("serve"),
        how: Some(text("pinned")),
        reason: moved.then(|| text("session pinned to work")),
        moved,
        from_account: moved.then(|| reference(SPARE, "spare")),
        passed_over: vec![DecisionPassedOver {
            account: reference(SPARE, "spare"),
            reason: text("excluded by rule r-101"),
        }],
        rule_ids: vec![text("r-101")],
    }
}

pub(crate) fn sample_session_detail() -> SessionDetail {
    SessionDetail {
        id: text(SESSION_ID),
        client: text("claude-code"),
        launch: Some(LAUNCH),
        folder: Some(text("/home/ada/app")),
        pid: Some(4219),
        title: Some(text("fix auth")),
        first_seen: at(-20 * MINUTE),
        last_seen: at(-MINUTE),
        active: true,
        in_flight: 1,
        requests: 14,
        conversations: 2,
        models: vec![SessionModel {
            model: text("claude-fable-4-5"),
            family: Family::Fable,
            account: Some(reference(WORK, "work")),
            placed_at: Some(at(-5 * MINUTE)),
            requests: 14,
            tokens: Tokens {
                input: 12_000,
                output: 3_000,
                cache_read: 40_000,
                cache_creation: 2_500,
            },
        }],
        persisted_usage: vec![ModelUsage {
            model: text("claude-fable-4-5"),
            totals: UsageTotals {
                requests: 14,
                tokens: 57_500,
                input: 12_000,
                output: 3_000,
                cache_read: 40_000,
                cache_creation: 2_500,
                cost_micro: 1_250_000,
                unpriced_requests: 0,
            },
        }],
        rules: vec![sample_pin_rule()],
        last_decision: Some(sample_decision(91, 1, true)),
        last_event: text("7f3a09c2:4820"),
    }
}

fn sample_usage_summary() -> UsageSummary {
    UsageSummary {
        group_by: UsageGroupBy::Account,
        window: UsageWindow::SevenDay,
        totals: UsageTotals {
            requests: 20,
            tokens: 80_000,
            input: 18_000,
            output: 5_000,
            cache_read: 52_000,
            cache_creation: 5_000,
            cost_micro: 1_820_000,
            unpriced_requests: 0,
        },
        rows: vec![
            UsageRow {
                key: text(&WORK.to_string()),
                label: Some(text("work")),
                totals: UsageTotals {
                    requests: 14,
                    tokens: 57_500,
                    input: 12_000,
                    output: 3_000,
                    cache_read: 40_000,
                    cache_creation: 2_500,
                    cost_micro: 1_250_000,
                    unpriced_requests: 0,
                },
            },
            UsageRow {
                key: text(&SPARE.to_string()),
                label: Some(text("spare")),
                totals: UsageTotals {
                    requests: 6,
                    tokens: 22_500,
                    input: 6_000,
                    output: 2_000,
                    cache_read: 12_000,
                    cache_creation: 2_500,
                    cost_micro: 570_000,
                    unpriced_requests: 0,
                },
            },
        ],
        next_cursor: None,
    }
}

fn sample_settings_changed() -> SettingsChanged {
    SettingsChanged {
        settings: Settings {
            file: SettingsFile {
                path: text("/home/ada/.config/tug/config.toml"),
                exists: true,
                fault: None,
                restart_needed: Vec::new(),
            },
            pool: tug_protocol::PoolSettings {
                switch_threshold: server().thresholds,
                hold_seconds: 0,
                prefer_soonest_weekly_reset: false,
                switch_on_session_reset: true,
                advisor_eligibility: tug_protocol::AdvisorEligibility::Strict,
                quota_probe_seconds: 0,
                probe_disabled_accounts: false,
                max_held: 64,
                compact_before_switch: None,
                distribute_sessions: tug_protocol::DistributionMode::Off,
                persist_session_affinity: false,
                adaptive_distribution: None,
                expiry_routing: None,
                warmup_seconds: 0,
                warmup_schedule: None,
                auto_redeem_resets: false,
                codex_redeem_policy: None,
                session_advice: None,
            },
            proxy: None,
            sx: None,
            control: None,
            display: None,
            sources: std::collections::BTreeMap::new(),
            last_event: text("7f3a09c2:4820"),
        },
        dropped: Vec::new(),
        accounts: Vec::new(),
    }
}

pub(crate) fn sample_quota_summary() -> QuotaSummary {
    let bucket = |used| Bucket {
        used,
        remaining: (1.0 - used).max(0.0),
        resets_at: Some(at(24 * HOUR)),
        seen_at: Some(at(-MINUTE)),
        source: BucketSource::Own,
    };
    QuotaSummary {
        accounts: vec![
            AccountQuota {
                tier: Tier {
                    rate_limit_tier: Some(text("default_claude_max_20x")),
                    seat_tier: None,
                    weight: Some(20),
                },
                buckets: Buckets {
                    five_hour: Some(bucket(0.52)),
                    weekly: Some(bucket(0.885)),
                    sonnet: None,
                    fable: Some(bucket(1.0)),
                },
                ..plain_quota(WORK, "work")
            },
            AccountQuota {
                tier: Tier {
                    rate_limit_tier: Some(text("default_claude_pro")),
                    seat_tier: None,
                    weight: Some(1),
                },
                buckets: Buckets {
                    five_hour: Some(bucket(0.10)),
                    weekly: Some(bucket(0.24)),
                    sonnet: None,
                    fable: None,
                },
                ..plain_quota(SPARE, "spare")
            },
        ],
        pool: PoolQuota {
            five_hour: None,
            weekly: Some(PoolBucket {
                capacity_weight: 21.0,
                used_weight: 17.94,
                remaining_weight: 3.06,
                used: 0.854,
                remaining: 0.146,
                known_accounts: 2,
                next_reset_at: Some(at(24 * HOUR)),
                exempt_accounts: None,
                exempt_weight: None,
            }),
            sonnet: None,
            fable: None,
        },
        unknown_tiers: Vec::new(),
        fleet_forecast: None,
        fleet_timeline: None,
        last_event: text("7f3a09c2:4820"),
    }
}

#[tokio::test]
async fn pin_unpin_unseen_warning_and_conflict_exit_4() {
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let added = AddedRule {
        rule: sample_pin_rule(),
        session_seen: Some(true),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &status_sessions())
            .json("GET /v1/accounts", &account_list())
            .status("POST /v1/rules", 201, &added)
            .json("POST /v1/rules/unpin", &RulesChanged { changed: 1 }),
    );
    let ran = world
        .run(&[
            "pin",
            ".",
            "work",
            "--model",
            "fable",
            "--for",
            "2h",
            "--on-unavailable",
            "wait",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.err, [""; 0]);
    snapshot("pin.txt", &ran.out);

    let sent: Vec<NewRule> = fake.sent().bodies("POST /v1/rules");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].when.models, ["*fable*"]);
    assert_eq!(sent[0].on_unavailable, Some(OnUnavailable::Wait));

    let ran = world
        .run(&["pin", ".", "work", "--model", "fable", "--json"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("pin.json", &ran.out);

    let ran = world.run(&["unpin", ".", "--model", "fable"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.out.contains("Unpinned session"), "{}", ran.out);
    let unpins: Vec<UnpinRequest> = fake.sent().bodies("POST /v1/rules/unpin");
    assert_eq!(unpins[0].models, ["*fable*"]);

    // Pinning an unseen session prints a warning on stderr.
    let world = World::new();
    let unseen_added = AddedRule {
        rule: Rule {
            scope: RuleScope::Session {
                session: text("pre-pinned-session-1"),
            },
            ..sample_pin_rule()
        },
        session_seen: Some(false),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &no_sessions())
            .json("GET /v1/accounts", &account_list())
            .status("POST /v1/rules", 201, &unseen_added),
    );
    let ran = world.run(&["pin", "pre-pinned-session-1", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.err,
        [
            "tug: warning: session \"pre-pinned-session-1\" has not sent traffic recently; pin saved anyway"
        ]
    );

    // Cordoned account or overlapping reservation exits 4 (CONFLICT).
    for code in [ErrorCode::AccountCordoned, ErrorCode::RuleOverlap] {
        let world = World::new();
        let _fake = world.serve(
            Replies::new()
                .json("GET /v1/sessions", &status_sessions())
                .json("GET /v1/accounts", &account_list())
                .problem("POST /v1/rules", code, Some("account 1795858200001")),
        );
        let ran = world.run(&["pin", SESSION_ID, "work"]).await;
        assert_eq!(ran.exit, Exit::CONFLICT, "{code:?}");
    }
}

#[tokio::test]
async fn reserve_unreserve_session_and_profile_online_and_offline() {
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let added = AddedRule {
        rule: sample_reserve_rule(),
        session_seen: Some(true),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &status_sessions())
            .json("GET /v1/accounts", &account_list())
            .status("POST /v1/rules", 201, &added)
            .json("POST /v1/rules/unreserve", &RulesChanged { changed: 1 })
            .json("PATCH /v1/settings", &sample_settings_changed()),
    );
    let ran = world
        .run(&["reserve", "work", "--model", "fable", "--permanent"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("reserve.txt", &ran.out);
    let new_rules: Vec<NewRule> = fake.sent().bodies("POST /v1/rules");
    assert!(
        new_rules[0].accounts.is_none(),
        "standalone reserve must not attach a hard only pin"
    );

    // `--permanent` + `--for` is usage error (exit 2).
    let bad = world
        .run(&["reserve", "work", "--permanent", "--for", "2h"])
        .await;
    assert_eq!(bad.exit, Exit::USAGE, "{bad:?}");

    let ran = world
        .run(&[
            "reserve",
            "work",
            "--model",
            "fable",
            "--permanent",
            "--json",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("reserve.json", &ran.out);

    let ran = world.run(&["unreserve", "work", "--model", "fable"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let unres: Vec<UnreserveRequest> = fake.sent().bodies("POST /v1/rules/unreserve");
    assert_eq!(unres[0].account, WORK);
    assert_eq!(unres[0].models, ["*fable*"]);

    // Online profile reservation sends PATCH /v1/settings.
    let ran = world
        .run(&[
            "reserve",
            "work",
            "--profile",
            "main",
            "--model",
            "fable",
            "--overflow",
            "--permanent",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.out.contains("for profile main"), "{}", ran.out);
    let patches: Vec<SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert_eq!(patches.len(), 1);

    // Online `unreserve --profile main --model fable` forwards `models` in PATCH /v1/settings.
    let ran = world
        .run(&["unreserve", "--profile", "main", "--model", "fable"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let patches: Vec<SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert_eq!(
        patches[1].edits,
        vec![tug_protocol::SettingsEdit::RemoveProfileReservation {
            profile: "main".to_owned(),
            models: vec!["*fable*".to_owned()],
        }]
    );

    // Offline profile reservation and unreserve edit config.toml preserving comments.
    let offline = World::new();
    fs::write(&offline.config, "# Keep my comment.\n[pool]\n").unwrap();
    let ran = offline
        .run(&[
            "reserve",
            "work",
            "--profile",
            "main",
            "--model",
            "fable",
            "--permanent",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let text = fs::read_to_string(&offline.config).unwrap();
    assert!(text.contains("# Keep my comment."), "{text}");
    assert!(text.contains("[profiles.main"), "{text}");
    assert!(text.contains("permanent = true"), "{text}");

    let ran = offline.run(&["unreserve", "--profile", "main"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let after = fs::read_to_string(&offline.config).unwrap();
    assert!(after.contains("# Keep my comment."), "{after}");
    assert!(!after.contains("permanent = true"), "{after}");
}

#[tokio::test]
async fn hold_model_only_never_clear_and_conflicts() {
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let held_rule = Rule {
        id: text("r-103"),
        scope: RuleScope::Session {
            session: text(SESSION_ID),
        },
        when: RuleWhen::default(),
        accounts: None,
        model: Some(RuleModel {
            kind: ModelChoiceKind::Only,
            patterns: vec![text("*fable*")],
        }),
        reserve: None,
        bucket: None,
        on_unavailable: None,
        ends: RuleEnd::Cleared,
        created_at: at(-5 * MINUTE),
        last_seen_at: at(-MINUTE),
        shadowed: false,
        target: None,
        color: None,
    };
    let added = AddedRule {
        rule: held_rule,
        session_seen: Some(true),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &status_sessions())
            .status("POST /v1/rules", 201, &added)
            .json(
                "POST /v1/rules/clear-model-hold",
                &RulesChanged { changed: 1 },
            ),
    );
    let ran = world.run(&["hold-model", ".", "fable"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("hold-model.txt", &ran.out);

    let ran = world.run(&["hold-model", ".", "fable", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("hold-model.json", &ran.out);

    let ran = world.run(&["hold-model", ".", "opus", "--never"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.out.contains("Blocked models"), "{}", ran.out);

    let ran = world.run(&["hold-model", ".", "--clear"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.out.contains("Cleared model hold"), "{}", ran.out);

    let conflict = world.run(&["hold-model", ".", "fable", "--clear"]).await;
    assert_eq!(conflict.exit, Exit::USAGE);
}

#[tokio::test]
async fn rules_list_show_add_and_rm_snapshots() {
    let world = World::new();
    let list = sample_rule_list();
    let detail = sample_pin_rule();
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/rules", &list)
            .json("GET /v1/rules/r-101", &detail)
            .json("GET /v1/accounts", &account_list())
            .json("PATCH /v1/settings", &sample_settings_changed())
            .empty("DELETE /v1/rules/r-101"),
    );
    let ran = world.run(&["rules"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("rules-list.txt", &ran.out);

    let ran = world.run(&["rules", "list", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("rules-list.json", &ran.out);

    let ran = world.run(&["rules", "show", "r-101"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("rules-show.txt", &ran.out);

    let ran = world.run(&["rules", "show", "r-101", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("rules-show.json", &ran.out);

    let ran = world
        .run(&[
            "rules",
            "add",
            "fable-pool",
            "--provider",
            "anthropic",
            "--match",
            "fable",
            "--accounts",
            "work",
            "--bucket",
            "unified7d_fable",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Saved standing rule \"fable-pool\".\n");
    let patches: Vec<tug_protocol::SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert!(
        matches!(
            patches.last().and_then(|p| p.edits.first()),
            Some(tug_protocol::SettingsEdit::UpsertStandingRule { when, .. })
                if when.provider == Some(Provider::Anthropic)
        ),
        "expected provider=anthropic in PATCH edit: {patches:?}"
    );

    let ran = world.run(&["rules", "rm", "r-101"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Removed rule r-101.\n");

    let ran = world.run(&["rules", "rm", "fable-pool"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Removed standing rule \"fable-pool\".\n");

    let ran = world.run(&["rules", "rm", "standing:fable-pool"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Removed standing rule \"fable-pool\".\n");
    assert!(
        fake.sent()
            .routes
            .contains(&"DELETE /v1/rules/r-101".to_owned())
    );
}

#[tokio::test]
async fn accounts_cordon_uncordon_release_and_warnings() {
    let world = World::new();
    let cordoned_acct = Account {
        cordoned_at: Some(at(-5 * MINUTE)),
        cordon_remaining: 2,
        ..work()
    };
    let cordon_reply = Cordoned {
        account: cordoned_acct.clone(),
        cordoned: true,
        remaining: 2,
        in_service: 0,
    };
    let uncordon_reply = Cordoned {
        account: work(),
        cordoned: false,
        remaining: 0,
        in_service: 1,
    };
    let release_reply = Released {
        account: cordoned_acct,
        released: 2,
        still_current: true,
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(&format!("POST /v1/accounts/{WORK}/cordon"), &cordon_reply)
            .json(
                &format!("POST /v1/accounts/{WORK}/uncordon"),
                &uncordon_reply,
            )
            .json(&format!("POST /v1/accounts/{WORK}/release"), &release_reply),
    );
    let ran = world.run(&["accounts", "cordon", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("cordon.txt", &ran.out);
    assert_eq!(
        ran.err,
        [
            "tug: warning: no accounts remain in service for this provider; new work will be \
             refused until one is uncordoned."
        ]
    );

    let ran = world.run(&["accounts", "cordon", "work", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("cordon.json", &ran.out);

    let ran = world.run(&["accounts", "release", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Released 2 conversations from \"work\".\n");
    assert_eq!(
        ran.err,
        [
            "tug: note: \"work\" is still the current account, so new requests will return to it \
             until you switch or cordon it."
        ]
    );

    let ran = world.run(&["accounts", "uncordon", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Uncordoned account \"work\".\n");
}

#[tokio::test]
async fn sessions_show_timeline_why_and_usage_snapshots() {
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let detail = sample_session_detail();
    let timeline = SessionTimeline {
        session: text(SESSION_ID),
        entries: vec![sample_decision(91, 1, true), sample_decision(90, 12, false)],
        next_cursor: Some(90),
    };
    let usage = sample_usage_summary();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &status_sessions())
            .json(&format!("GET /v1/sessions/{SESSION_ID}"), &detail)
            .json(
                &format!("GET /v1/sessions/{SESSION_ID}/timeline"),
                &timeline,
            )
            .json("GET /v1/usage?by=account&window=7d", &usage),
    );

    let ran = world.run(&["sessions", "show", "."]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions-show.txt", &ran.out);

    let ran = world.run(&["sessions", "show", ".", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions-show.json", &ran.out);

    let ran = world.run(&["sessions", "timeline", "."]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions-timeline.txt", &ran.out);

    let ran = world.run(&["sessions", "timeline", ".", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions-timeline.json", &ran.out);

    let ran = world.run(&["why"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("why.txt", &ran.out);

    let ran = world.run(&["why", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("why.json", &ran.out);

    let ran = world
        .run(&["usage", "--by", "account", "--window", "7d"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("usage.txt", &ran.out);

    let ran = world
        .run(&["usage", "--by", "account", "--window", "7d", "--json"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("usage.json", &ran.out);
}

#[tokio::test]
async fn status_renders_routing_sections_when_capabilities_are_announced() {
    let world = World::new();
    let mut rev5_server = server();
    rev5_server.capabilities.extend([
        text("accounts.cordon"),
        text("accounts.release"),
        text("rules"),
        text("reservations"),
        text("sessions.detail"),
        text("sessions.timeline"),
        text("usage"),
    ]);
    let mut accts = accounts();
    accts.accounts[1].cordoned_at = Some(at(-10 * MINUTE));
    accts.accounts[1].cordon_remaining = 0;
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &rev5_server)
            .json("GET /v1/accounts", &accts)
            .json("GET /v1/sessions", &status_sessions())
            .json("GET /v1/rules", &sample_rule_list())
            .json("GET /v1/reservations", &sample_reservations())
            .json(
                "GET /v1/usage?by=account&window=7d&limit=256",
                &sample_usage_summary(),
            ),
    );
    let ran = world.run(&["status"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("status-rules.txt", &ran.out);
}

#[tokio::test]
async fn statusline_handles_offline_unknown_pinned_multimodel_tty_and_bounds() {
    // 1. Offline always exits 0 with `tug offline`.
    let world = World::new();
    let ran = world.run(&["statusline"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(ran.out, "tug offline\n");

    // 2. Hanging server respects TUG_SURFACE_TIMEOUT_MS and exits 0.
    let mut world = World::new();
    world.set("TUG_SURFACE_TIMEOUT_MS", "100");
    let _fake = world.serve(Replies::new().hang("GET /v1/quota"));
    let started = Instant::now();
    let ran = world.run(&["statusline"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(ran.out, "tug offline\n");
    assert!(started.elapsed() < Duration::from_secs(2));

    // 3. TTY stdin does not block; unknown session shows fleet + per-account weekly %.
    let world = World::new();
    let _fake = world.serve(Replies::new().json("GET /v1/quota", &sample_quota_summary()));
    let streams = Streams::default();
    let started = Instant::now();
    let ran = world
        .run_typing(&["statusline"], io::empty(), true, &streams, false)
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(
        ran.out,
        "session unknown | fleet 85.4% | work 88.5% · spare 24%\n"
    );

    // 4. Stdin JSON session_id with single pinned account.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/quota", &sample_quota_summary())
            .json(
                &format!("GET /v1/sessions/{SESSION_ID}"),
                &sample_session_detail(),
            ),
    );
    let payload = format!("{{\"session_id\":\"{SESSION_ID}\"}}\n");
    let streams = Streams::default();
    let ran = world
        .run_typing(
            &["statusline"],
            BufReader::new(Cursor::new(payload.into_bytes())),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(ran.out, "on work (pinned) | work 88.5% · spare 24%\n");
    assert!(!ran.out.contains('\x1b'));

    // 5. Multi-model session across two accounts prints `<Family> on <acct>, ...`.
    let mut multi = sample_session_detail();
    multi.rules.clear();
    multi.models.push(SessionModel {
        model: text("claude-opus-5-5"),
        family: Family::Opus,
        account: Some(reference(SPARE, "spare")),
        placed_at: Some(at(-2 * MINUTE)),
        requests: 3,
        tokens: Tokens::default(),
    });
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/quota", &sample_quota_summary())
            .json(&format!("GET /v1/sessions/{SESSION_ID}"), &multi),
    );
    let ran = world.run(&["statusline"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(
        ran.out,
        "Fable on work, Opus on spare | work 88.5% · spare 24%\n"
    );

    // 6. Oversized stdin (>256 KiB) is bounded and never hangs or fails.
    struct InfiniteZeroes;
    impl Read for InfiniteZeroes {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b' ');
            Ok(buf.len())
        }
    }
    let world = World::new();
    let _fake = world.serve(Replies::new().json("GET /v1/quota", &sample_quota_summary()));
    let streams = Streams::default();
    let ran = world
        .run_typing(
            &["statusline"],
            BufReader::new(InfiniteZeroes),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert!(ran.out.starts_with("session unknown | fleet "));

    // 7. Pre-traffic reservation-only session shows `on work (reserved)`, and
    // two models of the same family on different accounts are both displayed.
    let mut res_only = sample_session_detail();
    res_only.models.clear();
    res_only.last_decision = None;
    res_only.rules = vec![sample_reserve_rule()];
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/quota", &sample_quota_summary())
            .json(&format!("GET /v1/sessions/{SESSION_ID}"), &res_only),
    );
    let ran = world.run(&["statusline"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(ran.out, "on work (reserved) | work 88.5% · spare 24%\n");

    let mut same_family = sample_session_detail();
    same_family.rules.clear();
    same_family.models = vec![
        SessionModel {
            model: text("claude-sonnet-4-5"),
            family: Family::Sonnet,
            account: Some(reference(WORK, "work")),
            placed_at: Some(at(-2 * MINUTE)),
            requests: 2,
            tokens: Tokens::default(),
        },
        SessionModel {
            model: text("claude-sonnet-4-6"),
            family: Family::Sonnet,
            account: Some(reference(SPARE, "spare")),
            placed_at: Some(at(-MINUTE)),
            requests: 1,
            tokens: Tokens::default(),
        },
    ];
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/quota", &sample_quota_summary())
            .json(&format!("GET /v1/sessions/{SESSION_ID}"), &same_family),
    );
    let ran = world.run(&["statusline"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(
        ran.out,
        "claude-sonnet-4-5 on work, claude-sonnet-4-6 on spare | work 88.5% · spare 24%\n"
    );
}

#[tokio::test]
async fn env_supports_pin_flags_and_tc_acct_with_unset_and_safe_warnings() {
    let mut world = World::new();
    world.set("TC_ACCT", "work");
    let launch = Launch {
        id: LAUNCH,
        token: Secret::new(TOKEN),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &account_list())
            .status("POST /v1/launches", 201, &launch),
    );
    let ran = world.run(&["env", "--mitm"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let launches: Vec<tug_protocol::NewLaunch> = fake.sent().bodies("POST /v1/launches");
    assert_eq!(launches[0].pid, 0, "tug env must register detached pid=0");
    assert!(
        ran.out.contains(&format!(
            "export HTTPS_PROXY=http://tug:{TOKEN}@127.0.0.1:3457"
        )),
        "{}",
        ran.out
    );
    assert!(ran.out.contains("unset TC_ACCT\n"), "{}", ran.out);
    let launches: Vec<NewLaunch> = fake.sent().bodies("POST /v1/launches");
    assert_eq!(launches.len(), 1);
    let rule: &LaunchRule = launches[0].rule.as_ref().unwrap();
    assert_eq!(rule.accounts.as_ref().unwrap().accounts, [WORK]);

    // Unknown TC_ACCT warns safely without printing the full raw secret-like value.
    let mut world = World::new();
    world.set("TC_ACCT", "sk-secret-unknown-pin-token-999");
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &account_list()),
    );
    let ran = world.run(&["env", "--no-mitm"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.out.contains("unset TC_ACCT\n"));
    let joined_err = ran.err.join("\n");
    assert!(joined_err.contains("starts with \"sk\""), "{joined_err}");
    assert!(
        !joined_err.contains("secret-unknown-pin-token-999"),
        "{joined_err}"
    );

    // Cordoned account in TC_ACCT warns and leaves shell unpinned.
    let mut world = World::new();
    world.set("TC_ACCT", "spare");
    let mut accts = account_list();
    accts.accounts[1].cordoned_at = Some(at(-5 * MINUTE));
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &accts),
    );
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.err.iter().any(|l| l.contains("cordoned account")));

    // Explicit --account fails exit 3 when server is down.
    let offline = World::new();
    fs::write(&offline.config, "[proxy]\nport = 4567\n").unwrap();
    let ran = offline.run(&["env", "--account", "work"]).await;
    assert_eq!(ran.exit, Exit::NOT_RUNNING);
}
