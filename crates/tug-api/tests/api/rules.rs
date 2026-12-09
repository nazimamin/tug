//! Control API routes end to end: cordon / uncordon / release, rules &
//! reservations CRUD, unpin / unreserve / clear-model-hold, launch v2,
//! standing-rule & profile-reservation settings edits, and `StoreReader`-backed
//! session detail, cursor-paged timeline, and usage summaries.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_client::Client;
use tug_config::ConfigFile;
use tug_core::{Core, Running, Start};
use tug_domain::{AccountId, Provider as DomainProvider, Role as DomainRole, SessionId, Time};
use tug_protocol::{
    AccountChoiceKind, ClearModelHoldRequest, Client as WireClient, ClientMode, ErrorCode,
    LaunchRule, ModelChoiceKind, NewLaunch, NewRule, OnUnavailable, Provider, ReserveOthers,
    RuleAccountsSpec, RuleEndSpec, RuleModelSpec, RuleReservationSpec, RuleScopeSpec, RuleWhenSpec,
    SettingsEdit, SettingsPatch, ThresholdKey, UnpinRequest, UnreserveRequest, UsageGroupBy,
    UsageWindow,
};
use tug_store::{DecisionEntry, PassedOverRow, SessionEntry, Store, UsageEntry};

use crate::bench::{NOW, Setup, facts, refused};

#[tokio::test]
async fn cordon_uncordon_release_and_cordoned_pin_refusal_keep_names_out_of_problems() {
    let bench = Setup::new()
        .account(1, "ada@example.com")
        .account(2, "spare")
        .current(1)
        .start()
        .await;

    let cordoned = bench.client.cordon_account(1).await.unwrap();
    assert!(cordoned.cordoned);
    assert_eq!(cordoned.in_service, 1);
    assert!(cordoned.account.cordoned_at.is_some());

    // Pinning to cordoned account 1 returns 409 account_cordoned naming ID 1
    // and never the email address.
    let err = bench
        .client
        .add_rule(&NewRule {
            scope: RuleScopeSpec::Session {
                session: "sess-cordon".to_owned(),
            },
            when: RuleWhenSpec::default(),
            accounts: Some(RuleAccountsSpec {
                kind: AccountChoiceKind::Only,
                accounts: vec![1],
            }),
            model: None,
            reserve: None,
            on_unavailable: None,
            ends: RuleEndSpec::Cleared,
        })
        .await;
    let problem = refused(err);
    assert_eq!(problem.status, 409);
    assert_eq!(problem.code, ErrorCode::AccountCordoned);
    let detail = problem.detail.unwrap();
    assert!(detail.as_str().contains("account 1"), "{detail}");
    assert!(!detail.as_str().contains("ada@example.com"), "{detail}");

    let released = bench.client.release_account(1).await.unwrap();
    assert_eq!(released.released, 0);

    let uncordoned = bench.client.uncordon_account(1).await.unwrap();
    assert!(!uncordoned.cordoned);
    assert_eq!(uncordoned.in_service, 2);
    assert!(uncordoned.account.cordoned_at.is_none());
}

#[tokio::test]
async fn rules_reservations_unpin_unreserve_and_clear_model_hold_work_end_to_end() {
    let bench = Setup::new()
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;

    // Create combined pin + reservation + model hold on session s1.
    let added = bench
        .client
        .add_rule(&NewRule {
            scope: RuleScopeSpec::Session {
                session: "s1".to_owned(),
            },
            when: RuleWhenSpec {
                provider: Some(Provider::Anthropic),
                models: vec!["*fable*".to_owned()],
            },
            accounts: Some(RuleAccountsSpec {
                kind: AccountChoiceKind::Only,
                accounts: vec![1],
            }),
            model: Some(RuleModelSpec {
                kind: ModelChoiceKind::Only,
                patterns: vec!["*fable*".to_owned()],
            }),
            reserve: Some(RuleReservationSpec {
                account: 1,
                models: vec!["*fable*".to_owned()],
                others: ReserveOthers::Never,
                permanent: false,
            }),
            on_unavailable: Some(OnUnavailable::Wait),
            ends: RuleEndSpec::For { seconds: 3600 },
        })
        .await
        .unwrap();
    assert_eq!(added.session_seen, Some(false));
    let id = added.rule.id.as_str().to_owned();

    // GET /v1/rules, GET /v1/rules/{id}, and GET /v1/reservations see it.
    let list = bench.client.rules().await.unwrap();
    assert_eq!(list.rules.len(), 1);
    let fetched = bench.client.rule(&id).await.unwrap();
    assert_eq!(fetched.id.as_str(), id);
    let res = bench.client.reservations().await.unwrap();
    assert_eq!(res.reservations.len(), 1);
    assert_eq!(res.reservations[0].account.id, 1);

    // Overlapping reservation from s2 gets 409 rule_overlap naming account 1 by ID.
    let overlap = bench
        .client
        .add_rule(&NewRule {
            scope: RuleScopeSpec::Session {
                session: "s2".to_owned(),
            },
            when: RuleWhenSpec::default(),
            accounts: None,
            model: None,
            reserve: Some(RuleReservationSpec {
                account: 1,
                models: vec!["*fable*".to_owned()],
                others: ReserveOthers::Never,
                permanent: false,
            }),
            on_unavailable: None,
            ends: RuleEndSpec::Cleared,
        })
        .await;
    let problem = refused(overlap);
    assert_eq!(problem.status, 409);
    assert_eq!(problem.code, ErrorCode::RuleOverlap);
    assert!(problem.detail.unwrap().as_str().contains("account 1"));

    // Unreserve keeps the pin & model hold intact; clear-model-hold keeps the pin; unpin removes the rule.
    let changed = bench
        .client
        .unreserve(&UnreserveRequest {
            account: 1,
            session: Some("s1".to_owned()),
            models: vec!["*fable*".to_owned()],
        })
        .await
        .unwrap();
    assert_eq!(changed.changed, 1);
    assert!(
        bench
            .client
            .reservations()
            .await
            .unwrap()
            .reservations
            .is_empty()
    );
    let still = bench.client.rule(&id).await.unwrap();
    assert!(still.reserve.is_none());
    assert!(still.accounts.is_some());
    assert!(still.model.is_some());

    let cleared = bench
        .client
        .clear_model_hold(&ClearModelHoldRequest {
            session: "s1".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(cleared.changed, 1);
    let still = bench.client.rule(&id).await.unwrap();
    assert!(still.model.is_none());
    assert!(still.accounts.is_some());

    let unpinned = bench
        .client
        .unpin(&UnpinRequest {
            session: "s1".to_owned(),
            launch: None,
            models: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(unpinned.changed, 1);
    assert!(bench.client.rules().await.unwrap().rules.is_empty());
}

#[tokio::test]
async fn launch_v2_and_settings_standing_rule_and_profile_edits_work() {
    let bench = Setup::new()
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .config("[profiles.main]\naccounts = { only = [\"work\"] }\n")
        .start()
        .await;

    // Register a launch referencing profile `main` and an extra launch model hold.
    let launch = bench
        .client
        .register_launch(&NewLaunch {
            client: WireClient::ClaudeCode,
            cwd: "/work/tug".to_owned(),
            pid: std::process::id(),
            mode: ClientMode::Mitm,
            claude_config_dir: None,
            profile: Some("main".to_owned()),
            rule: Some(LaunchRule {
                model: Some(RuleModelSpec {
                    kind: ModelChoiceKind::Only,
                    patterns: vec!["*fable*".to_owned()],
                }),
                ends: RuleEndSpec::SessionEnd,
                ..LaunchRule::default()
            }),
        })
        .await
        .unwrap();
    assert!(launch.id > 0);
    assert!(!bench.client.rules().await.unwrap().rules.is_empty());

    // Edit config via PATCH /v1/settings to add a standing rule and profile reservation.
    let patch = SettingsPatch {
        edits: vec![
            SettingsEdit::UpsertStandingRule {
                name: "fable-route".to_owned(),
                when: RuleWhenSpec {
                    provider: Some(Provider::Anthropic),
                    models: vec!["*fable*".to_owned()],
                },
                accounts: Some(RuleAccountsSpec {
                    kind: AccountChoiceKind::Only,
                    accounts: vec![2],
                }),
                model: None,
                bucket: Some(ThresholdKey::Unified7d),
                on_unavailable: None,
                provider: None,
                color: None,
            },
            SettingsEdit::UpsertProfileReservation {
                profile: "main".to_owned(),
                account: 1,
                models: vec!["*opus*".to_owned()],
                others: ReserveOthers::Never,
                permanent: true,
            },
        ],
    };
    bench.client.edit_settings(&patch).await.unwrap();
    let rules = bench.client.rules().await.unwrap().rules;
    assert!(rules.iter().any(|r| matches!(
        &r.scope,
        tug_protocol::RuleScope::Standing { name } if name.as_str() == "fable-route"
    )));
    let reservations = bench.client.reservations().await.unwrap().reservations;
    assert_eq!(reservations.len(), 1);
    assert!(reservations[0].permanent);

    // Cleanly remove both via PATCH /v1/settings.
    bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![
                SettingsEdit::RemoveStandingRule {
                    name: "fable-route".to_owned(),
                },
                SettingsEdit::RemoveProfileReservation {
                    profile: "main".to_owned(),
                    models: Vec::new(),
                },
            ],
        })
        .await
        .unwrap();
    assert!(
        !bench
            .client
            .rules()
            .await
            .unwrap()
            .rules
            .iter()
            .any(|r| matches!(
                &r.scope,
                tug_protocol::RuleScope::Standing { name } if name.as_str() == "fable-route"
            ))
    );
    assert!(
        bench
            .client
            .reservations()
            .await
            .unwrap()
            .reservations
            .is_empty()
    );
}

#[tokio::test]
async fn store_reader_backed_session_detail_timeline_and_usage_paginate() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, "").unwrap();
    let state_dir = dir.path().join("state");
    let (_, store) = Store::open(&state_dir).unwrap();
    let sid = SessionId::try_from("sess-hist-1").unwrap();

    store.send_session(SessionEntry {
        id: sid.clone(),
        client: "claude-code".to_owned(),
        launch_id: None,
        folder: tug_domain::Text::new("/work/tug"),
        pid: Some(4242),
        pid_started_at: None,
        title: tug_domain::Text::new("Rule test"),
        first_seen_at: Time::from_millis(NOW.as_millis() - 10_000),
        last_seen_at: Time::from_millis(NOW.as_millis() - 1_000),
    });
    for i in 0..3_i64 {
        store.send_decision(DecisionEntry {
            ts: Time::from_millis(NOW.as_millis() - (3 - i) * 1000),
            request_id: Some(format!("req-{i}")),
            session_id: Some(sid.clone()),
            launch_id: None,
            provider: DomainProvider::Anthropic,
            model: Some("claude-opus-5".to_owned()),
            advisor_model: None,
            role: DomainRole::Main,
            account_id: Some(AccountId::from(1)),
            outcome_kind: "serve".to_owned(),
            how: Some("current".to_owned()),
            reason: None,
            moved: i > 0,
            from_account_id: (i > 0).then_some(AccountId::from(2)),
            passed_over: vec![PassedOverRow {
                account_id: 2,
                reason: "ranked".to_owned(),
            }],
            rule_ids: Vec::new(),
        });
        store.send_usage(UsageEntry {
            ts: Time::from_millis(NOW.as_millis() - (3 - i) * 1000),
            request_id: Some(format!("req-{i}")),
            session_id: Some(sid.clone()),
            account_id: Some(AccountId::from(1)),
            provider: DomainProvider::Anthropic,
            client: "claude-code".to_owned(),
            model: "claude-opus-5".to_owned(),
            effort: Some("high".to_owned()),
            status: 200,
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 20,
            cache_write_tokens: 10,
            tokens: 180,
            cost_micro: Some(5_000),
            client_key: None,
            capped: false,
        });
    }
    // Flush batched rows so StoreReader sees them immediately.
    let (tx, rx) = tokio::sync::oneshot::channel();
    store.save(Vec::new(), move |res| {
        let _ = tx.send(res);
    });
    rx.await.unwrap().unwrap();

    let reader = Arc::new(store.reader().unwrap());
    let origin = tug_core::net::Origin::try_from(&"http://127.0.0.1:9".parse().unwrap()).unwrap();
    let start = Start {
        config: ConfigFile::read(&config_path).unwrap(),
        accounts: Vec::new(),
        standings: [tug_domain::Restored::new(tug_domain::Current::None); 2],
        logins: Vec::new(),
        launches: Vec::new(),
        rules: Vec::new(),
        sessions: Vec::new(),
        burn_rates: Vec::new(),
        outside_spend: Vec::new(),
        quota_series: Vec::new(),
        conc_caps: Vec::new(),
        session_affinity: None,
        advice_notices: Vec::new(),
        client_usage: None,
        credit_ledgers: Vec::new(),
        weekly_client_spend: Vec::new(),
        warmup_runner: None,
        upstream: origin.clone(),
        codex_upstream: origin,
        token_endpoint: "http://127.0.0.1:9/v1/oauth/token".parse().unwrap(),
        codex_token_endpoint: "http://127.0.0.1:9/oauth/token".parse().unwrap(),
        profile_url: tug_providers::profile_url(&"http://127.0.0.1:9".parse().unwrap()),
        usage_url: tug_providers::usage_url(&"http://127.0.0.1:9".parse().unwrap()),
        codex_usage_url: tug_providers::codex_usage_url(&"http://127.0.0.1:9".parse().unwrap()),
        claude_config_dir: dir.path().to_owned(),
        callback_token: None,
        callback_by: None,
        sync_timings: tug_core::SyncTimings::default(),
        probe_on_start: false,
        now: Arc::new(|| NOW),
    };
    let Running { core, saves: _ } = Core::start(start).unwrap();
    let socket = state_dir.join(tug_client::SOCKET_NAME);
    let tasks = TaskTracker::new();
    let stop = CancellationToken::new();
    tug_api::start_with_reader(
        core.clone(),
        Some(reader),
        facts(dir.path()),
        &socket,
        tasks.clone(),
        stop.clone(),
    )
    .await
    .unwrap();
    let client = Client::new(&socket);

    // GET /v1/sessions/{id} returns persisted metadata, usage, and last decision.
    let detail = client.session_detail("sess-hist-1").await.unwrap();
    assert_eq!(detail.id.as_str(), "sess-hist-1");
    assert_eq!(
        detail.title.as_ref().map(tug_protocol::Text::as_str),
        Some("Rule test")
    );
    assert_eq!(detail.persisted_usage.len(), 1);
    assert_eq!(detail.persisted_usage[0].totals.requests, 3);
    assert_eq!(detail.persisted_usage[0].totals.cost_micro, 15_000);
    assert_eq!(
        detail
            .last_decision
            .as_ref()
            .and_then(|d| d.request_id.as_ref())
            .map(tug_protocol::Text::as_str),
        Some("req-2")
    );

    // GET /v1/sessions/{id}/timeline paginates newest-first with cursor.
    let page1 = client
        .session_timeline("sess-hist-1", None, Some(2))
        .await
        .unwrap();
    assert_eq!(page1.entries.len(), 2);
    assert!(page1.next_cursor.is_some());
    let page2 = client
        .session_timeline("sess-hist-1", page1.next_cursor, Some(2))
        .await
        .unwrap();
    assert_eq!(page2.entries.len(), 1);
    assert_eq!(page2.next_cursor, None);

    // GET /v1/usage groups by model, session, account, client.
    let usage = client
        .usage(UsageGroupBy::Model, UsageWindow::SevenDay, None, Some(10))
        .await
        .unwrap();
    assert_eq!(usage.totals.requests, 3);
    assert_eq!(usage.totals.tokens, 540);
    assert_eq!(usage.totals.cost_micro, 15_000);
    assert_eq!(usage.rows.len(), 1);
    assert_eq!(usage.rows[0].key.as_str(), "claude-opus-5");

    // Clean drop order: stop API router (dropping StoreReader) before closing Store.
    stop.cancel();
    tasks.close();
    tasks.wait().await;
    core.shutdown(std::time::Duration::from_secs(5)).await;
    drop(store);
}

#[tokio::test]
async fn review_regressions_profile_unreserve_models_and_timeline_before_validation() {
    let bench = Setup::new()
        .account(1, "work")
        .account(2, "alt")
        .current(1)
        .start()
        .await;
    let accounts = bench.client.accounts().await.unwrap().accounts;
    let work = accounts.iter().find(|a| a.name.as_str() == "work").unwrap();

    // Reserve *fable* for profile `main`.
    bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::UpsertProfileReservation {
                profile: "main".to_owned(),
                account: work.id,
                models: vec!["*fable*".to_owned()],
                others: ReserveOthers::Never,
                permanent: true,
            }],
        })
        .await
        .unwrap();
    assert_eq!(
        bench
            .client
            .reservations()
            .await
            .unwrap()
            .reservations
            .len(),
        1
    );

    // Removing with non-matching `--model *opus*` leaves `*fable*` intact.
    bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::RemoveProfileReservation {
                profile: "main".to_owned(),
                models: vec!["*opus*".to_owned()],
            }],
        })
        .await
        .unwrap();
    assert_eq!(
        bench
            .client
            .reservations()
            .await
            .unwrap()
            .reservations
            .len(),
        1
    );

    // Removing with matching `*fable*` clears it.
    bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::RemoveProfileReservation {
                profile: "main".to_owned(),
                models: vec!["*fable*".to_owned()],
            }],
        })
        .await
        .unwrap();
    assert!(
        bench
            .client
            .reservations()
            .await
            .unwrap()
            .reservations
            .is_empty()
    );

    // `?before=0` on timeline returns 400 `bad_request`.
    let err = bench
        .client
        .session_timeline("sess-hist-1", Some(0), Some(10))
        .await
        .unwrap_err();
    let tug_client::Error::Refused(problem) = err else {
        panic!("expected 400 bad_request, got {err:?}");
    };
    assert_eq!(problem.status, 400);
    assert_eq!(problem.code, ErrorCode::BadRequest);
}

#[tokio::test]
async fn routes_preview_settings_and_codex_api_work() {
    use tug_protocol::{
        AccountSort, AddAccount, AdvisorEligibility, EventLogging, NewCredential, NewIdentity,
        RuleColor, Secret, Timestamp, ValueSource,
    };

    let bench = Setup::new()
        .account(1, "claude-main")
        .account(2, "claude-spare")
        .current(1)
        .start()
        .await;

    // Add a Codex account with Codex identity + plan type through POST /v1/accounts.
    let added = bench
        .client
        .add_account(&AddAccount {
            name: "codex-work".to_owned(),
            provider: Provider::Codex,
            auth_kind: tug_protocol::AuthKind::OAuth,
            credential: NewCredential {
                access_token: Secret::new("marked-codex-access-token"),
                refresh_token: Some(Secret::new("marked-codex-refresh-token")),
                expires_at: Timestamp::from_unix_millis(NOW.as_millis() + 3_600_000).unwrap(),
                refresh_expires_at: None,
            },
            identity: Some(NewIdentity {
                email: Some("codex@example.com".to_owned()),
                account_uuid: None,
                org_uuid: None,
                org_name: None,
                codex_account_id: Some("acct-codex-1".to_owned()),
                codex_user_id: Some("user-codex-1".to_owned()),
                codex_plan_type: Some("pro".to_owned()),
            }),
            plan: None,
            priority: None,
            routing: None,
            upstream: None,
        })
        .await
        .unwrap();
    assert_eq!(added.provider, Provider::Codex);
    assert_eq!(
        added
            .identity
            .as_ref()
            .and_then(|i| i.codex_account_id.as_ref())
            .map(tug_protocol::Text::as_str),
        Some("acct-codex-1")
    );
    assert_eq!(
        added
            .plan
            .codex_plan_type
            .as_ref()
            .map(tug_protocol::Text::as_str),
        Some("pro")
    );

    // Register a Codex launch through POST /v1/launches.
    let launch = bench
        .client
        .register_launch(&NewLaunch {
            client: WireClient::Codex,
            cwd: "/work/tug".to_owned(),
            pid: std::process::id(),
            mode: ClientMode::BaseUrl,
            claude_config_dir: None,
            profile: None,
            rule: None,
        })
        .await
        .unwrap();
    assert!(launch.id > 0);

    // GET /v1/quota exposes the Codex account's provider and plan type.
    let quota = bench.client.quota().await.unwrap();
    let codex_q = quota
        .accounts
        .iter()
        .find(|a| a.account.id == added.id)
        .unwrap();
    assert_eq!(codex_q.provider, Provider::Codex);
    assert_eq!(
        codex_q
            .codex_plan_type
            .as_ref()
            .map(tug_protocol::Text::as_str),
        Some("pro")
    );

    // PATCH /v1/settings supports settings + colored standing rules + display
    // order.
    let changed = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![
                SettingsEdit::UpsertStandingRule {
                    name: "fable".to_owned(),
                    when: RuleWhenSpec {
                        provider: Some(Provider::Anthropic),
                        models: vec!["*fable*".to_owned()],
                    },
                    accounts: Some(RuleAccountsSpec {
                        kind: AccountChoiceKind::Prefer,
                        accounts: vec![2],
                    }),
                    model: None,
                    bucket: None,
                    on_unavailable: None,
                    provider: None,
                    color: Some(RuleColor::Cyan),
                },
                SettingsEdit::SessionTitlesWidth { width: 20 },
                SettingsEdit::QuotaBarPercent { enabled: true },
                SettingsEdit::QuotaBarStretch { enabled: true },
                SettingsEdit::AccountSort {
                    sort: AccountSort::WeeklyReset,
                },
                SettingsEdit::EventLogging {
                    mode: EventLogging::Block,
                },
                SettingsEdit::AdvisorEligibility {
                    mode: AdvisorEligibility::Prefer,
                },
                SettingsEdit::DisplayOrder {
                    account: 2,
                    order: Some(1),
                },
            ],
        })
        .await
        .unwrap();
    let display = changed.settings.display.as_ref().unwrap();
    let proxy = changed.settings.proxy.as_ref().unwrap();
    assert_eq!(proxy.session_titles.width, 20);
    assert!(display.quota_bar_percent);
    assert!(display.quota_bar_stretch);
    assert_eq!(display.account_sort, AccountSort::WeeklyReset);
    assert_eq!(proxy.event_logging, EventLogging::Block);
    assert_eq!(
        changed.settings.pool.advisor_eligibility,
        AdvisorEligibility::Prefer
    );
    assert_eq!(
        changed.settings.sources.get("display.account_sort"),
        Some(&ValueSource::File)
    );
    assert_eq!(
        changed
            .accounts
            .iter()
            .find(|a| a.id == 2)
            .and_then(|a| a.display_order),
        Some(1)
    );

    // Out-of-range session_titles_width is rejected with 400 invalid_setting.
    let err = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::SessionTitlesWidth { width: 99 }],
        })
        .await;
    let problem = refused(err);
    assert_eq!(problem.status, 400);
    assert_eq!(problem.code, ErrorCode::InvalidSetting);

    // GET /v1/routes/preview returns the colored standing rule with target & pin account 2.
    let preview = bench.client.routes_preview().await.unwrap();
    let fable = preview
        .routes
        .iter()
        .find(|r| r.name.as_str() == "fable")
        .unwrap();
    assert_eq!(fable.color, Some(RuleColor::Cyan));
    assert_eq!(fable.pinned.as_ref().map(|w| w.id), Some(2));
    assert_eq!(fable.target.as_ref().map(|w| w.id), Some(2));
    assert!(!fable.accounts.is_empty());
}
