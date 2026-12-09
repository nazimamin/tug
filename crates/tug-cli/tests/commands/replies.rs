//! Synthetic control-API reply fixtures for CLI snapshot and command tests.
//!
//! All names, IDs, folders, and titles are invented test data.

use tug_protocol::{
    Account, AccountList, AccountQuota, AccountRef, AccountState, Buckets, ClientMode, Counts,
    CreditsHold, CreditsReason, CurrentAccount, DecisionAnswer, Entitlement, Family, FamilyServes,
    Identity, LastDecision, Login, Narrowing, NextAccount, PassedOver, Plan, Provider, ProxyState,
    Quota, QuotaVerdict, QuotaWindow, ServerState, Session, SessionCounts, SessionList,
    SessionModel, Text, ThresholdKey, Thresholds, Tier, Timestamp, Tokens, Verdict,
};

/// The clock of every command here: 2026-11-28T09:30:00.000Z.
pub const NOW: i64 = 1_795_858_200_000;
pub const MINUTE: i64 = 60_000;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

pub const WORK: u64 = 1_795_858_200_001;
pub const SPARE: u64 = 1_795_858_200_002;
pub const ALT: u64 = 1_795_858_200_003;
pub const TEAM: u64 = 1_795_858_200_004;
pub const BUSY: u64 = 1_795_858_200_005;
pub const OLD: u64 = 1_795_858_200_006;
pub const LAUNCH: u64 = 1_795_858_200_009;

/// The moment `offset` milliseconds from now.
pub fn at(offset: i64) -> Timestamp {
    Timestamp::from_unix_millis(NOW + offset).unwrap()
}

pub fn text(value: &str) -> Text {
    Text::new(value)
}

/// A code of the wire by its word, as a reply carries it: a word this side
/// does not know reads as its enum's `Unknown`.
pub fn code<T: serde::de::DeserializeOwned>(word: &str) -> T {
    serde_json::from_value(serde_json::Value::String(word.to_owned())).unwrap()
}

pub fn reference(id: u64, name: &str) -> AccountRef {
    AccountRef {
        id,
        name: Some(text(name)),
    }
}

fn window(used: f64, resets_in: i64) -> QuotaWindow {
    QuotaWindow {
        used: Some(used),
        resets_at: Some(at(resets_in)),
        seen_at: Some(at(-MINUTE)),
    }
}

fn identity(email: Option<&str>, uuid: &str, org: &str, org_uuid: &str) -> Option<Identity> {
    Some(Identity {
        email: email.map(text),
        account_uuid: Some(text(uuid)),
        org_uuid: Some(text(org_uuid)),
        org_name: Some(text(org)),
        workspace_id: None,
        codex_account_id: None,
        codex_user_id: None,
    })
}

fn max_plan() -> Plan {
    Plan {
        organization_type: Some(text("claude_max")),
        rate_limit_tier: Some(text("default_claude_max_20x")),
        seat_tier: None,
        max: Some(true),
        pro: Some(false),
        codex_plan_type: None,
    }
}

fn pro_plan() -> Plan {
    Plan {
        organization_type: Some(text("claude_pro")),
        rate_limit_tier: Some(text("default_claude_ai")),
        seat_tier: None,
        max: Some(false),
        pro: Some(true),
        codex_plan_type: None,
    }
}

fn login(expires_in: i64, lapses_in: Option<i64>) -> Option<Login> {
    Some(Login {
        expires_at: at(expires_in),
        refresh_expires_at: lapses_in.map(at),
        renewed_at: Some(at(-20 * MINUTE)),
        renewable: true,
        long_lived: false,
        held_until: None,
        unsaved: false,
    })
}

fn serves(opus: Option<&str>, fable: Option<&str>) -> Vec<FamilyServes> {
    vec![
        FamilyServes {
            family: Family::Opus,
            cannot_serve: opus.map(code),
        },
        FamilyServes {
            family: Family::Fable,
            cannot_serve: fable.map(code),
        },
    ]
}

/// A plain active OAuth [`AccountQuota`] row with no readings or add-ons.
pub fn plain_quota(id: u64, name: &str) -> AccountQuota {
    AccountQuota {
        account: reference(id, name),
        disabled: false,
        state: AccountState::Ok,
        tier: Tier {
            rate_limit_tier: None,
            seat_tier: None,
            weight: None,
        },
        five_hour_window: Some(true),
        weekly_window: Some(true),
        buckets: Buckets {
            five_hour: None,
            weekly: None,
            sonnet: None,
            fable: None,
        },
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        codex_plan_type: None,
        codex_buckets: Vec::new(),
        spend: None,
        reset_credits: None,
        subscription_lost: None,
        outside_spend: std::collections::BTreeMap::new(),
        forecast: std::collections::BTreeMap::new(),
        api: None,
        upstream: None,
        is_local_upstream: false,
        credit: None,
        backend_quota: None,
    }
}

/// An account with nothing to say: active, priority 0, no reading.
pub fn plain(id: u64, name: &str, priority: i32) -> Account {
    Account {
        id,
        name: text(name),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        priority,
        disabled: false,
        current: false,
        state: AccountState::Ok,
        cannot_serve: None,
        quota: Quota::default(),
        login: None,
        source: None,
        identity: None,
        plan: Plan::default(),
        switch_threshold: None,
        entitlement: None,
        billing_until: None,
        credential_until: None,
        credential_rejections: 0,
        credits: Vec::new(),
        serves: Vec::new(),
        cordoned_at: None,
        cordon_remaining: 0,
        display_order: None,
        recent_models: Vec::new(),
        model_denials: Vec::new(),
        subscription_lost: None,
        outside_spend: std::collections::BTreeMap::new(),
        forecast: std::collections::BTreeMap::new(),
        ends_at: None,
        max_usage: None,
        max_spend: None,
        allow_extra_usage: false,
        prefer_extra_usage: false,
        on_extra_usage: false,
        fallback_tier: None,
        auto_redeem_reset: true,
        allowed_models: Vec::new(),
        routing: None,
        routing_failed_until: None,
        upstream: None,
        is_local_upstream: false,
        message_threads: false,
        credit: None,
        backend_quota: None,
        import_from: None,
    }
}

/// `work`, the current account of every example: a Max plan, its five-hour
/// window half used, its weekly window near the threshold and Fable's spent.
pub fn work() -> Account {
    Account {
        current: true,
        quota: Quota {
            five_hour: window(0.52, 2 * HOUR + 13 * MINUTE),
            weekly: window(0.885, 3 * DAY + 4 * HOUR),
            fable: window(1.0, 3 * DAY + 4 * HOUR),
            sonnet: QuotaWindow::default(),
            five_hour_stated: Some(true),
            weekly_stated: Some(true),
            verdict: Some(QuotaVerdict {
                value: Verdict::Allowed,
                seen_at: at(-MINUTE),
            }),
            codex_buckets: Vec::new(),
            codex_model_limits: Vec::new(),
            scoped_weekly: Vec::new(),
            spend: None,
            reset_credits: None,
            api: None,
        },
        login: login(5 * HOUR + 40 * MINUTE, Some(12 * DAY + 3 * HOUR)),
        source: Some(tug_protocol::Source::Login),
        identity: identity(
            Some("ada@example.com"),
            "0d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6",
            "Acme",
            "6a7b8c9d-0e1f-4a2b-9c3d-4e5f6a7b8c9d",
        ),
        plan: max_plan(),
        serves: serves(None, Some("quota")),
        ..plain(WORK, "work", 0)
    }
}

/// `alt`, an account whose refresh token the provider refused.
fn alt() -> Account {
    Account {
        state: AccountState::Error {
            code: code("refresh_rejected"),
            detail: text("the provider refused its refresh token (400)"),
            since: Some(at(-2 * HOUR)),
            link: None,
            remedy: Some(text("tug login")),
        },
        cannot_serve: Some(code("error")),
        login: login(-HOUR, None),
        source: Some(tug_protocol::Source::Import),
        identity: identity(
            None,
            "1e2f3a4b-5c6d-4e7f-9081-92b3c4d5e6f7",
            "Personal",
            "7b8c9d0e-1f2a-4b3c-8d4e-5f6a7b8c9d0e",
        ),
        ..plain(ALT, "alt", 1)
    }
}

/// `spare`, a Pro account taken out of rotation.
fn spare() -> Account {
    Account {
        disabled: true,
        cannot_serve: Some(code("disabled")),
        login: login(3 * HOUR + 12 * MINUTE, None),
        source: Some(tug_protocol::Source::Import),
        plan: pro_plan(),
        ..plain(SPARE, "spare", 5)
    }
}

fn proxy(renews_in: i64) -> ProxyState {
    ProxyState {
        address: "127.0.0.1:3457".parse().unwrap(),
        default_client_mode: ClientMode::Mitm,
        hold_seconds: 0,
        authority_certificate: "/Users/ada/.local/state/tug/ca/ca.pem".to_owned(),
        authority_renews_from: at(renews_in),
    }
}

/// Synthetic server state fixture used by status tests.
pub fn server() -> ServerState {
    ServerState {
        version: text("0.1.0"),
        api_revision: tug_protocol::API_REVISION,
        capabilities: ["accounts.add", "launches", "sessions", "settings"]
            .map(text)
            .to_vec(),
        pid: 4242,
        started_at: at(-(3 * HOUR + 12 * MINUTE)),
        run: text("7f3a09c2"),
        testing: false,
        proxy: proxy(300 * DAY),
        current: vec![CurrentAccount {
            provider: Provider::Anthropic,
            account: Some(reference(WORK, "work")),
            chosen: false,
        }],
        counts: Counts {
            accounts: 2,
            ..Counts::default()
        },
        config_fault: None,
        thresholds: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
        next: vec![
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Opus,
                account: Some(reference(WORK, "work")),
            },
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Fable,
                account: Some(reference(ALT, "alt")),
            },
        ],
        narrowing: Vec::new(),
        sessions: SessionCounts {
            known: 3,
            active: 2,
        },
        stall_count: 0,
        max_lag_ms: 0,
        probe: None,
        fleet_forecast: None,
        fleet_timeline: None,
        compact_before_switch: None,
        distribute_mode: tug_protocol::DistributionMode::Off,
        draining_count: 0,
        adaptive: Vec::new(),
        expiry_routing: None,
        warmup: None,
        callback_sync: None,
        drain: tug_protocol::DrainStatus::default(),
        drain_timeout_seconds: None,
        client_limits: Vec::new(),
        caller: None,
        control_url: None,
        starved_max: 0,
        upstream_proxy: None,
        sx: None,
        last_event: text("7f3a09c2:4812"),
    }
}

/// Synthetic account list fixture (`work` and `alt`) used by status tests.
pub fn accounts() -> AccountList {
    AccountList {
        accounts: vec![work(), alt()],
        last_event: text("7f3a09c2:4812"),
    }
}

/// Synthetic account list fixture (`work` and `spare`) used by listing tests.
pub fn account_list() -> AccountList {
    AccountList {
        accounts: vec![work(), spare()],
        last_event: text("7f3a09c2:4812"),
    }
}

fn model(name: &str, family: Family, on: Option<AccountRef>, tokens: [u64; 4]) -> SessionModel {
    SessionModel {
        model: text(name),
        family,
        placed_at: on.as_ref().map(|_| at(-40 * MINUTE)),
        account: on,
        requests: 2,
        tokens: Tokens {
            input: tokens[0],
            output: tokens[1],
            cache_read: tokens[2],
            cache_creation: tokens[3],
        },
    }
}

fn session(id: &str, title: Option<&str>, models: Vec<SessionModel>) -> Session {
    Session {
        id: text(id),
        launch: None,
        folder: None,
        title: title.map(text),
        first_seen: at(-10 * MINUTE),
        last_seen: at(-4 * MINUTE),
        active: false,
        in_flight: 0,
        requests: 2,
        conversations: 1,
        models,
        last_decision: None,
        starved: 0,
    }
}

/// The first session of every example, `fix the login page`, from a launch
/// in `/Users/ada/work/site`, on Opus and Haiku on `work`.
fn login_page() -> Session {
    Session {
        launch: Some(LAUNCH),
        folder: Some(text("/Users/ada/work/site")),
        first_seen: at(-40 * MINUTE),
        last_seen: at(-30_000),
        active: true,
        in_flight: 1,
        requests: 14,
        conversations: 3,
        last_decision: Some(LastDecision {
            at: at(-30_000),
            answer: DecisionAnswer::Serve {
                account: reference(WORK, "work"),
                how: code("current"),
            },
            passed_over: Vec::new(),
        }),
        ..session(
            "4f0c2a9e-1b7d-4c55-9e2a-6d0f3b8a1c47",
            Some("fix the login page"),
            vec![
                model(
                    "claude-opus-5-5",
                    Family::Opus,
                    Some(reference(WORK, "work")),
                    [41_200, 1_800, 310_400, 12_000],
                ),
                model(
                    "claude-haiku-4-5",
                    Family::Haiku,
                    Some(reference(WORK, "work")),
                    [1_200, 96, 0, 0],
                ),
            ],
        )
    }
}

/// Synthetic session list fixture: one session on `work` and one whose Fable
/// request no account could serve.
pub fn sessions() -> SessionList {
    let refused = Session {
        last_decision: Some(LastDecision {
            at: at(-4 * MINUTE),
            answer: DecisionAnswer::Refuse {
                reply: code("exhausted"),
            },
            passed_over: vec![
                PassedOver {
                    account: reference(WORK, "work"),
                    why: code("cannot"),
                    reason: Some(code("quota")),
                },
                PassedOver {
                    account: reference(ALT, "alt"),
                    why: code("cannot"),
                    reason: Some(code("error")),
                },
            ],
        }),
        ..session(
            "9a7e3b10-5c2d-4e8f-a1b3-7d9e0f2c4b65",
            None,
            vec![model("claude-fable-5", Family::Fable, None, [0; 4])],
        )
    };
    SessionList {
        sessions: vec![login_page(), refused],
        last_event: text("7f3a09c2:4812"),
    }
}

/// Synthetic session list fixture for `tug status`: two on `work`, and one on
/// no account.
pub fn status_sessions() -> SessionList {
    let untitled = session(
        "9a7e3b10-5c2d-4e8f-a1b3-7d9e0f2c4b65",
        None,
        vec![model(
            "claude-haiku-4-5",
            Family::Haiku,
            Some(reference(WORK, "work")),
            [1_200, 96, 0, 0],
        )],
    );
    let nowhere = session(
        "c2d4e6f8-0a1b-4c3d-8e5f-6a7b8c9d0e1f",
        Some("draft the release notes"),
        vec![model("claude-fable-5", Family::Fable, None, [0; 4])],
    );
    SessionList {
        sessions: vec![login_page(), untitled, nowhere],
        last_event: text("7f3a09c2:4812"),
    }
}

/// A server in trouble: a config file that is not in force, test settings,
/// records lost, a renewed token not on disk, and a certificate chain that
/// a restart in ten days renews.
pub fn troubled_server() -> ServerState {
    ServerState {
        testing: true,
        counts: Counts {
            accounts: 6,
            dropped_records: 2,
            store_failed_records: 1,
            credentials_unsaved: 1,
            ..Counts::default()
        },
        config_fault: Some(text(
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not -5",
        )),
        proxy: proxy(10 * DAY),
        thresholds: Thresholds::from_iter([
            (ThresholdKey::Default, 0.95),
            (ThresholdKey::Unified7d, 0.9),
        ]),
        current: vec![CurrentAccount {
            provider: Provider::Anthropic,
            account: Some(reference(WORK, "work")),
            chosen: true,
        }],
        next: vec![
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Opus,
                account: Some(reference(TEAM, "team")),
            },
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Fable,
                account: None,
            },
        ],
        narrowing: vec![Narrowing {
            provider: Provider::Anthropic,
            model: text("claude-fable-5"),
            eligible: 1,
            of: 6,
            at: at(-5 * MINUTE),
        }],
        sessions: SessionCounts::default(),
        ..server()
    }
}

/// The accounts of a pool in trouble: one denied for its organization, one
/// in a billing cooldown, one held for usage credits, one resting, one the
/// provider refused, and one in error that the operator disabled.
pub fn troubled_accounts() -> AccountList {
    let denied = Account {
        cannot_serve: Some(code("entitlement")),
        entitlement: Some(Entitlement {
            detail: Some(text(
                "OAuth authentication is currently not allowed for this organization.",
            )),
            since: at(-2 * HOUR),
            count: 3,
            until: Some(at(40 * MINUTE)),
        }),
        quota: Quota {
            five_hour: window(0.3, HOUR),
            weekly: window(0.6, 2 * DAY),
            ..Quota::default()
        },
        login: Some(Login {
            held_until: Some(at(4 * MINUTE)),
            unsaved: true,
            ..login(HOUR, Some(3 * DAY + HOUR)).unwrap()
        }),
        switch_threshold: Some(Thresholds::from_iter([(ThresholdKey::Default, 1.0)])),
        serves: serves(Some("entitlement"), Some("entitlement")),
        ..work()
    };
    let billing = Account {
        cannot_serve: Some(code("billing")),
        billing_until: Some(at(3 * MINUTE)),
        ..plain(TEAM, "team", 1)
    };
    let held = Account {
        quota: Quota {
            weekly: window(0.2, 5 * DAY),
            fable: window(0.1, 5 * DAY),
            ..Quota::default()
        },
        credits: vec![CreditsHold {
            family: Family::Fable,
            model: text("claude-fable-5"),
            reason: CreditsReason::NotInPlan,
            detail: None,
            since: at(-4 * HOUR),
            count: 1,
            until: Some(at(20 * HOUR)),
        }],
        plan: pro_plan(),
        serves: serves(None, Some("credits_required")),
        ..plain(SPARE, "spare", 2)
    };
    let resting = Account {
        state: AccountState::Resting {
            until: at(4 * MINUTE),
        },
        cannot_serve: Some(code("resting")),
        quota: Quota {
            five_hour: window(1.0, 4 * MINUTE),
            ..Quota::default()
        },
        ..plain(BUSY, "busy", 3)
    };
    let refused = Account {
        state: AccountState::Error {
            code: code("organization_disabled"),
            detail: text("This organization has been disabled."),
            since: Some(at(-DAY)),
            link: None,
            remedy: Some(text("tug login")),
        },
        cannot_serve: Some(code("error")),
        priority: 4,
        ..alt()
    };
    let old = Account {
        disabled: true,
        state: alt().state,
        cannot_serve: Some(code("disabled")),
        ..plain(OLD, "old", 5)
    };
    AccountList {
        accounts: vec![denied, billing, held, resting, refused, old],
        last_event: text("7f3a09c2:4812"),
    }
}

/// No session at all.
pub fn no_sessions() -> SessionList {
    SessionList {
        sessions: Vec::new(),
        last_event: text("7f3a09c2:4812"),
    }
}
