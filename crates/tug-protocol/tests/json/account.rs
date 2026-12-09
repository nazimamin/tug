//! `GET /v1/accounts`, `POST /v1/accounts` and the actions on one account.

use std::collections::BTreeMap;

use tug_protocol::{
    Account, AccountErrorCode, AccountList, AccountRef, AccountState, AddAccount, ApiQuota,
    AuthKind, CannotServe, CreditsHold, CreditsReason, Entitlement, Family, FamilyServes, Identity,
    Login, NewCredential, NewIdentity, Plan, Provider, Quota, QuotaVerdict, QuotaWindow,
    RenameAccount, ReplaceCredential, Secret, Source, SwitchReason, Switched, ThresholdKey,
    Thresholds, Verdict,
};

use crate::{ACCESS, EMAIL, REFRESH, Reply, at, line, nest, reply, shape};

pub const WORK: u64 = 1_795_858_200_001;

/// The current account, with every field a reading or a sign-in fills.
pub fn work() -> Account {
    Account {
        id: WORK,
        name: "work".into(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::OAuth,
        priority: 0,
        disabled: false,
        current: true,
        state: AccountState::Ok,
        cannot_serve: None,
        quota: Quota {
            five_hour: QuotaWindow {
                used: Some(0.25),
                resets_at: Some(at("2026-11-28T12:46:40Z")),
                seen_at: Some(at("2026-11-28T09:28:20Z")),
            },
            weekly: QuotaWindow {
                used: Some(0.5),
                resets_at: Some(at("2026-12-04T16:00:00Z")),
                seen_at: Some(at("2026-11-28T09:28:20Z")),
            },
            fable: QuotaWindow {
                used: None,
                resets_at: Some(at("2026-12-04T16:00:00Z")),
                seen_at: None,
            },
            sonnet: QuotaWindow::default(),
            five_hour_stated: Some(true),
            weekly_stated: Some(true),
            verdict: Some(QuotaVerdict {
                value: Verdict::AllowedWarning,
                seen_at: at("2026-11-28T09:28:20Z"),
            }),
            codex_buckets: Vec::new(),
            codex_model_limits: Vec::new(),
            scoped_weekly: Vec::new(),
            spend: None,
            reset_credits: None,
            api: None,
        },
        login: Some(Login {
            expires_at: at("2026-11-28T15:33:20Z"),
            refresh_expires_at: None,
            renewed_at: Some(at("2026-11-28T07:13:20Z")),
            renewable: true,
            long_lived: false,
            held_until: None,
            unsaved: false,
        }),
        source: Some(Source::Login),
        identity: Some(Identity {
            email: Some(EMAIL.into()),
            account_uuid: Some("4f8c1d2e-0000-4000-8000-000000000001".into()),
            org_uuid: Some("9b2e4c6a-0000-4000-8000-0000000000aa".into()),
            org_name: Some("Example".into()),
            workspace_id: None,
            codex_account_id: None,
            codex_user_id: None,
        }),
        plan: Plan {
            organization_type: Some("claude_max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            seat_tier: None,
            max: Some(true),
            pro: Some(false),
            codex_plan_type: None,
        },
        switch_threshold: Some(Thresholds::from_iter([
            (ThresholdKey::Default, 0.9),
            (ThresholdKey::Unified7d, 0.95),
        ])),
        entitlement: None,
        billing_until: None,
        credential_until: None,
        credential_rejections: 0,
        credits: vec![CreditsHold {
            family: Family::Fable,
            model: "claude-fable-5".into(),
            reason: CreditsReason::NotInPlan,
            detail: Some("this plan does not include the model".into()),
            since: at("2026-11-28T08:00:00Z"),
            count: 1,
            until: Some(at("2026-11-29T08:00:00Z")),
        }],
        serves: vec![
            FamilyServes {
                family: Family::Opus,
                cannot_serve: None,
            },
            FamilyServes {
                family: Family::Fable,
                cannot_serve: Some(CannotServe::CreditsRequired),
            },
        ],
        cordoned_at: None,
        cordon_remaining: 0,
        display_order: None,
        recent_models: Vec::new(),
        model_denials: Vec::new(),
        subscription_lost: None,
        outside_spend: BTreeMap::new(),
        forecast: BTreeMap::new(),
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

pub const WORK_JSON: &str = r#"{
  "id": 1795858200001,
  "name": "work",
  "provider": "anthropic",
  "auth_kind": "oauth",
  "priority": 0,
  "disabled": false,
  "current": true,
  "state": {
    "kind": "ok"
  },
  "cannot_serve": null,
  "quota": {
    "five_hour": {
      "used": 0.25,
      "resets_at": "2026-11-28T12:46:40.000Z",
      "seen_at": "2026-11-28T09:28:20.000Z"
    },
    "weekly": {
      "used": 0.5,
      "resets_at": "2026-12-04T16:00:00.000Z",
      "seen_at": "2026-11-28T09:28:20.000Z"
    },
    "fable": {
      "used": null,
      "resets_at": "2026-12-04T16:00:00.000Z",
      "seen_at": null
    },
    "sonnet": {
      "used": null,
      "resets_at": null,
      "seen_at": null
    },
    "five_hour_stated": true,
    "weekly_stated": true,
    "verdict": {
      "value": "allowed_warning",
      "seen_at": "2026-11-28T09:28:20.000Z"
    },
    "codex_buckets": [],
    "codex_model_limits": [],
    "scoped_weekly": [],
    "spend": null,
    "reset_credits": null,
    "api": null
  },
  "login": {
    "expires_at": "2026-11-28T15:33:20.000Z",
    "refresh_expires_at": null,
    "renewed_at": "2026-11-28T07:13:20.000Z",
    "renewable": true,
    "long_lived": false,
    "held_until": null,
    "unsaved": false
  },
  "source": "login",
  "identity": {
    "email": "ada@example.com",
    "account_uuid": "4f8c1d2e-0000-4000-8000-000000000001",
    "org_uuid": "9b2e4c6a-0000-4000-8000-0000000000aa",
    "org_name": "Example",
    "workspace_id": null,
    "codex_account_id": null,
    "codex_user_id": null
  },
  "plan": {
    "organization_type": "claude_max",
    "rate_limit_tier": "default_claude_max_20x",
    "seat_tier": null,
    "max": true,
    "pro": false,
    "codex_plan_type": null
  },
  "switch_threshold": {
    "default": 0.9,
    "unified7d": 0.95
  },
  "entitlement": null,
  "billing_until": null,
  "credential_until": null,
  "credential_rejections": 0,
  "credits": [
    {
      "family": "fable",
      "model": "claude-fable-5",
      "reason": "not_in_plan",
      "detail": "this plan does not include the model",
      "since": "2026-11-28T08:00:00.000Z",
      "count": 1,
      "until": "2026-11-29T08:00:00.000Z"
    }
  ],
  "serves": [
    {
      "family": "opus",
      "cannot_serve": null
    },
    {
      "family": "fable",
      "cannot_serve": "credits_required"
    }
  ],
  "cordoned_at": null,
  "cordon_remaining": 0,
  "display_order": null,
  "recent_models": [],
  "model_denials": [],
  "subscription_lost": null,
  "outside_spend": {},
  "forecast": {},
  "ends_at": null,
  "max_usage": null,
  "max_spend": null,
  "allow_extra_usage": false,
  "prefer_extra_usage": false,
  "on_extra_usage": false,
  "fallback_tier": null,
  "auto_redeem_reset": true,
  "allowed_models": [],
  "routing": null,
  "routing_failed_until": null,
  "upstream": null,
  "is_local_upstream": false,
  "message_threads": false,
  "credit": null,
  "backend_quota": null,
  "import_from": null
}"#;

/// A resting account that was imported, whose organization's sign-ins are
/// denied for a while and whose billing was refused.
pub fn spare() -> Account {
    Account {
        id: 1_795_858_200_002,
        name: "spare".into(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::OAuth,
        priority: 1,
        disabled: false,
        current: false,
        state: AccountState::Resting {
            until: at("2026-11-28T10:00:00Z"),
        },
        cannot_serve: Some(CannotServe::Resting),
        quota: Quota::default(),
        login: Some(Login {
            expires_at: at("2026-11-28T15:33:20Z"),
            refresh_expires_at: Some(at("2027-01-27T09:30:00Z")),
            renewed_at: None,
            renewable: true,
            long_lived: false,
            held_until: Some(at("2026-11-28T09:35:00Z")),
            unsaved: true,
        }),
        source: Some(Source::Import),
        identity: None,
        plan: Plan::default(),
        switch_threshold: None,
        entitlement: Some(Entitlement {
            detail: Some("the organization may not sign in to Claude Code".into()),
            since: at("2026-11-28T09:00:00Z"),
            count: 2,
            until: Some(at("2026-11-28T11:00:00Z")),
        }),
        billing_until: Some(at("2026-11-28T12:00:00Z")),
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
        outside_spend: BTreeMap::new(),
        forecast: BTreeMap::new(),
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

const EMPTY_QUOTA: &str = r#"{
  "five_hour": {
    "used": null,
    "resets_at": null,
    "seen_at": null
  },
  "weekly": {
    "used": null,
    "resets_at": null,
    "seen_at": null
  },
  "fable": {
    "used": null,
    "resets_at": null,
    "seen_at": null
  },
  "sonnet": {
    "used": null,
    "resets_at": null,
    "seen_at": null
  },
  "five_hour_stated": null,
  "weekly_stated": null,
  "verdict": null,
  "codex_buckets": [],
  "codex_model_limits": [],
  "scoped_weekly": [],
  "spend": null,
  "reset_credits": null,
  "api": null
}"#;

const EMPTY_PLAN: &str = r#"{
  "organization_type": null,
  "rate_limit_tier": null,
  "seat_tier": null,
  "max": null,
  "pro": null,
  "codex_plan_type": null
}"#;

pub fn spare_json() -> String {
    format!(
        r#"{{
  "id": 1795858200002,
  "name": "spare",
  "provider": "anthropic",
  "auth_kind": "oauth",
  "priority": 1,
  "disabled": false,
  "current": false,
  "state": {{
    "kind": "resting",
    "until": "2026-11-28T10:00:00.000Z"
  }},
  "cannot_serve": "resting",
  "quota": {quota},
  "login": {{
    "expires_at": "2026-11-28T15:33:20.000Z",
    "refresh_expires_at": "2027-01-27T09:30:00.000Z",
    "renewed_at": null,
    "renewable": true,
    "long_lived": false,
    "held_until": "2026-11-28T09:35:00.000Z",
    "unsaved": true
  }},
  "source": "import",
  "identity": null,
  "plan": {plan},
  "switch_threshold": null,
  "entitlement": {{
    "detail": "the organization may not sign in to Claude Code",
    "since": "2026-11-28T09:00:00.000Z",
    "count": 2,
    "until": "2026-11-28T11:00:00.000Z"
  }},
  "billing_until": "2026-11-28T12:00:00.000Z",
  "credential_until": null,
  "credential_rejections": 0,
  "credits": [],
  "serves": [],
  "cordoned_at": null,
  "cordon_remaining": 0,
  "display_order": null,
  "recent_models": [],
  "model_denials": [],
  "subscription_lost": null,
  "outside_spend": {{}},
  "forecast": {{}},
  "ends_at": null,
  "max_usage": null,
  "max_spend": null,
  "allow_extra_usage": false,
  "prefer_extra_usage": false,
  "on_extra_usage": false,
  "fallback_tier": null,
  "auto_redeem_reset": true,
  "allowed_models": [],
  "routing": null,
  "routing_failed_until": null,
  "upstream": null,
  "is_local_upstream": false,
  "message_threads": false,
  "credit": null,
  "backend_quota": null,
  "import_from": null
}}"#,
        quota = nest(EMPTY_QUOTA, 2),
        plan = nest(EMPTY_PLAN, 2),
    )
}

/// A disabled account in error, with the link the provider gave and the
/// command that repairs it.
pub fn old() -> Account {
    Account {
        id: 1_795_858_200_003,
        name: "old".into(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::OAuth,
        priority: 2,
        disabled: true,
        current: false,
        state: AccountState::Error {
            code: AccountErrorCode::VerificationRequired,
            detail: "the provider asks for the account to be verified".into(),
            since: Some(at("2026-11-28T08:00:00Z")),
            link: Some("https://example.com/verify".into()),
            remedy: Some("tug login".into()),
        },
        cannot_serve: Some(CannotServe::Disabled),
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
        outside_spend: BTreeMap::new(),
        forecast: BTreeMap::new(),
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

fn old_json() -> String {
    format!(
        r#"{{
  "id": 1795858200003,
  "name": "old",
  "provider": "anthropic",
  "auth_kind": "oauth",
  "priority": 2,
  "disabled": true,
  "current": false,
  "state": {{
    "kind": "error",
    "code": "verification_required",
    "detail": "the provider asks for the account to be verified",
    "since": "2026-11-28T08:00:00.000Z",
    "link": "https://example.com/verify",
    "remedy": "tug login"
  }},
  "cannot_serve": "disabled",
  "quota": {quota},
  "login": null,
  "source": null,
  "identity": null,
  "plan": {plan},
  "switch_threshold": null,
  "entitlement": null,
  "billing_until": null,
  "credential_until": null,
  "credential_rejections": 0,
  "credits": [],
  "serves": [],
  "cordoned_at": null,
  "cordon_remaining": 0,
  "display_order": null,
  "recent_models": [],
  "model_denials": [],
  "subscription_lost": null,
  "outside_spend": {{}},
  "forecast": {{}},
  "ends_at": null,
  "max_usage": null,
  "max_spend": null,
  "allow_extra_usage": false,
  "prefer_extra_usage": false,
  "on_extra_usage": false,
  "fallback_tier": null,
  "auto_redeem_reset": true,
  "allowed_models": [],
  "routing": null,
  "routing_failed_until": null,
  "upstream": null,
  "is_local_upstream": false,
  "message_threads": false,
  "credit": null,
  "backend_quota": null,
  "import_from": null
}}"#,
        quota = nest(EMPTY_QUOTA, 2),
        plan = nest(EMPTY_PLAN, 2),
    )
}

pub fn account_list() -> AccountList {
    AccountList {
        accounts: vec![work(), spare(), old()],
        last_event: "7f3a09c2:12".into(),
    }
}

fn account_list_json() -> String {
    format!(
        "{{\n  \"accounts\": [\n    {},\n    {},\n    {}\n  ],\n  \"last_event\": \"7f3a09c2:12\"\n}}",
        nest(WORK_JSON, 4),
        nest(&spare_json(), 4),
        nest(&old_json(), 4),
    )
}

pub fn add_account() -> AddAccount {
    AddAccount {
        name: "work".to_owned(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new(ACCESS),
            refresh_token: Some(Secret::new(REFRESH)),
            expires_at: at("2026-11-28T15:33:20Z"),
            refresh_expires_at: None,
        },
        identity: Some(NewIdentity {
            account_uuid: Some("4f8c1d2e-0000-4000-8000-000000000001".to_owned()),
            org_uuid: None,
            org_name: Some("Example".to_owned()),
            email: Some(EMAIL.to_owned()),
            codex_account_id: None,
            codex_user_id: None,
            codex_plan_type: None,
        }),
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    }
}

const ADD_ACCOUNT: &str = r#"{
  "name": "work",
  "provider": "anthropic",
  "credential": {
    "access_token": "marked-access-token-0001",
    "refresh_token": "marked-refresh-token-0001",
    "expires_at": "2026-11-28T15:33:20.000Z",
    "refresh_expires_at": null
  },
  "identity": {
    "account_uuid": "4f8c1d2e-0000-4000-8000-000000000001",
    "org_uuid": null,
    "org_name": "Example",
    "email": "ada@example.com"
  }
}"#;

/// The answer to a switch to an account that cannot take traffic now.
pub fn switched() -> Switched {
    Switched {
        account: spare(),
        eligible: false,
        reason: Some(SwitchReason::Resting),
        outranked_by: Some(AccountRef {
            id: WORK,
            name: Some("work".into()),
        }),
    }
}

fn switched_json() -> String {
    format!(
        r#"{{
  "account": {},
  "eligible": false,
  "reason": "resting",
  "outranked_by": {{
    "id": 1795858200001,
    "name": "work"
  }}
}}"#,
        nest(&spare_json(), 2)
    )
}

pub fn shapes() {
    shape(&work(), WORK_JSON);
    shape(&spare(), &spare_json());
    shape(&old(), &old_json());
    shape(&account_list(), &account_list_json());
    shape(&add_account(), ADD_ACCOUNT);
    line(
        &RenameAccount {
            name: "home".to_owned(),
        },
        r#"{"name":"home"}"#,
    );
    shape(&switched(), &switched_json());
    line(
        &Switched {
            account: work(),
            eligible: true,
            reason: None,
            outranked_by: None,
        },
        &format!(
            r#"{{"account":{},"eligible":true,"reason":null,"outranked_by":null}}"#,
            serde_json::to_string(&work()).unwrap()
        ),
    );
    for (source, word) in [(Source::Login, "login"), (Source::Import, "import")] {
        line(&source, &format!("\"{word}\""));
    }
    let reasons = [
        (CreditsReason::NotInPlan, "not_in_plan"),
        (CreditsReason::AllowanceSpent, "allowance_spent"),
    ];
    for (reason, word) in reasons {
        line(&reason, &format!("\"{word}\""));
    }
    let verdicts = [
        (Verdict::Allowed, "allowed"),
        (Verdict::AllowedWarning, "allowed_warning"),
        (Verdict::Rejected, "rejected"),
        (Verdict::Unknown, "unknown"),
    ];
    for (verdict, word) in verdicts {
        line(&verdict, &format!("\"{word}\""));
    }
    for (kind, word) in [(AuthKind::OAuth, "oauth"), (AuthKind::ApiKey, "api_key")] {
        line(&kind, &format!("\"{word}\""));
    }
    line(
        &ApiQuota {
            tokens_limit: Some(100_000),
            tokens_remaining: Some(25_000),
            requests_limit: Some(50),
            requests_remaining: Some(12),
            resets_at: Some(at("2026-11-28T09:31:00Z")),
            requests_resets_at: Some(at("2026-11-28T09:30:05Z")),
            input_tokens_limit: Some(80_000),
            input_tokens_remaining: Some(45_000),
            input_tokens_resets_at: Some(at("2026-11-28T09:30:30Z")),
            output_tokens_limit: Some(16_000),
            output_tokens_remaining: Some(15_500),
            output_tokens_resets_at: Some(at("2026-11-28T09:30:02Z")),
        },
        r#"{"tokens_limit":100000,"tokens_remaining":25000,"requests_limit":50,"requests_remaining":12,"resets_at":"2026-11-28T09:31:00.000Z","requests_resets_at":"2026-11-28T09:30:05.000Z","input_tokens_limit":80000,"input_tokens_remaining":45000,"input_tokens_resets_at":"2026-11-28T09:30:30.000Z","output_tokens_limit":16000,"output_tokens_remaining":15500,"output_tokens_resets_at":"2026-11-28T09:30:02.000Z"}"#,
    );
    let replace = ReplaceCredential {
        api_key: Secret::new("sk-ant-api03-marked-0001"),
    };
    line(&replace, r#"{"api_key":"sk-ant-api03-marked-0001"}"#);
    assert_eq!(
        format!("{replace:?}"),
        "ReplaceCredential { api_key: [redacted] }"
    );
    let api_add = AddAccount {
        name: "api-1".to_owned(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::ApiKey,
        credential: NewCredential {
            access_token: Secret::new("sk-ant-api03-marked-0002"),
            refresh_token: None,
            expires_at: at("1970-01-01T00:00:00Z"),
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        priority: Some(100),
        routing: None,
        upstream: None,
    };
    line(
        &api_add,
        r#"{"name":"api-1","provider":"anthropic","auth_kind":"api_key","credential":{"access_token":"sk-ant-api03-marked-0002","refresh_token":null,"expires_at":"1970-01-01T00:00:00.000Z","refresh_expires_at":null},"identity":null,"priority":100}"#,
    );
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("account list", &account_list()),
        reply("account", &work()),
        reply("switched", &switched()),
    ]
}
