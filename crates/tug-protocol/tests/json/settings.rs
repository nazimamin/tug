//! `GET /v1/settings`, `PATCH /v1/settings` and `POST /v1/server/reload`.

use std::collections::BTreeMap;

use tug_protocol::{
    AccountSort, AdvisorEligibility, ClientMode, DisplaySettings, EventLogging, Place,
    PoolSettings, ProxySettings, SessionTitleSettings, Settings, SettingsChanged, SettingsEdit,
    SettingsFile, SettingsPatch, ThresholdKey, Thresholds, ValueSource,
};

use crate::account::{self, WORK};
use crate::{Reply, line, nest, reply, shape};

pub fn settings() -> Settings {
    Settings {
        file: SettingsFile {
            path: "/home/me/.config/tug/config.toml".into(),
            exists: true,
            fault: None,
            restart_needed: vec!["pool.hold_seconds".into()],
        },
        pool: PoolSettings {
            switch_threshold: Thresholds::from_iter([
                (ThresholdKey::Default, 0.98),
                (ThresholdKey::Unified7d, 0.95),
            ]),
            hold_seconds: 3600,
            prefer_soonest_weekly_reset: true,
            switch_on_session_reset: false,
            advisor_eligibility: AdvisorEligibility::Strict,
            max_held: 64,
            quota_probe_seconds: 0,
            probe_disabled_accounts: false,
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
        control: None,
        display: None,
        sx: None,
        sources: BTreeMap::new(),
        last_event: "7f3a09c2:12".into(),
    }
}

const SETTINGS: &str = r#"{
  "file": {
    "path": "/home/me/.config/tug/config.toml",
    "exists": true,
    "fault": null,
    "restart_needed": [
      "pool.hold_seconds"
    ]
  },
  "pool": {
    "switch_threshold": {
      "default": 0.98,
      "unified7d": 0.95
    },
    "hold_seconds": 3600,
    "prefer_soonest_weekly_reset": true,
    "switch_on_session_reset": false,
    "advisor_eligibility": "strict",
    "max_held": 64,
    "quota_probe_seconds": 0,
    "probe_disabled_accounts": false,
    "compact_before_switch": null,
    "distribute_sessions": "off",
    "persist_session_affinity": false,
    "adaptive_distribution": null,
    "expiry_routing": null,
    "warmup_seconds": 0,
    "warmup_schedule": null,
    "auto_redeem_resets": false,
    "codex_redeem_policy": null,
    "session_advice": null
  },
  "proxy": null,
  "control": null,
  "display": null,
  "sx": null,
  "sources": {},
  "last_event": "7f3a09c2:12"
}"#;

/// Priority edit setting account `WORK` to priority 3.
pub fn priority_at() -> SettingsEdit {
    SettingsEdit::Priority {
        account: WORK,
        place: Place::At { priority: 3 },
    }
}

/// One edit of each kind, and a priority in each place.
pub fn settings_patch() -> SettingsPatch {
    SettingsPatch {
        edits: vec![
            SettingsEdit::SwitchThreshold { ratio: 0.9 },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Unified7d,
                ratio: 0.95,
            },
            SettingsEdit::SwitchThresholdDrop {
                key: ThresholdKey::Unified5h,
            },
            priority_at(),
            SettingsEdit::Priority {
                account: 1_795_858_200_002,
                place: Place::First,
            },
            SettingsEdit::Priority {
                account: 1_795_858_200_003,
                place: Place::Last,
            },
        ],
    }
}

const SETTINGS_PATCH: &str = r#"{
  "edits": [
    {
      "edit": "switch_threshold",
      "ratio": 0.9
    },
    {
      "edit": "switch_threshold_entry",
      "key": "unified7d",
      "ratio": 0.95
    },
    {
      "edit": "switch_threshold_drop",
      "key": "unified5h"
    },
    {
      "edit": "priority",
      "account": 1795858200001,
      "place": "at",
      "priority": 3
    },
    {
      "edit": "priority",
      "account": 1795858200002,
      "place": "first"
    },
    {
      "edit": "priority",
      "account": 1795858200003,
      "place": "last"
    }
  ]
}"#;

pub fn settings_changed() -> SettingsChanged {
    SettingsChanged {
        settings: settings(),
        dropped: vec![ThresholdKey::Unified5h, ThresholdKey::Unified7dFable],
        accounts: vec![account::spare()],
    }
}

fn settings_changed_json() -> String {
    format!(
        "{{\n  \"settings\": {},\n  \"dropped\": [\n    \"unified5h\",\n    \"unified7d_fable\"\n  ],\n  \"accounts\": [\n    {}\n  ]\n}}",
        nest(SETTINGS, 2),
        nest(&account::spare_json(), 4),
    )
}

pub fn shapes() {
    shape(&settings(), SETTINGS);
    shape(&settings_patch(), SETTINGS_PATCH);
    shape(&settings_changed(), &settings_changed_json());
    let keys = [
        (ThresholdKey::Default, "default"),
        (ThresholdKey::Unified5h, "unified5h"),
        (ThresholdKey::Unified7d, "unified7d"),
        (ThresholdKey::Unified7dSonnet, "unified7d_sonnet"),
        (ThresholdKey::Unified7dFable, "unified7d_fable"),
    ];
    for (key, word) in keys {
        line(&key, &format!("\"{word}\""));
    }
    // A table holds the entries it has, in the config file's order however
    // it was built, and none it does not.
    let table: Thresholds = keys
        .into_iter()
        .rev()
        .zip([0.9, 0.95, 0.96, 0.97, 0.98])
        .map(|((key, _), ratio)| (key, ratio))
        .collect();
    line(
        &table,
        r#"{"default":0.98,"unified5h":0.97,"unified7d":0.96,"unified7d_sonnet":0.95,"unified7d_fable":0.9}"#,
    );
    assert_eq!(table.get(ThresholdKey::Unified7d), Some(0.96));
    line(&Thresholds::default(), "{}");
    assert!(Thresholds::default().is_empty());
    let eligibility = [
        (AdvisorEligibility::Strict, "strict"),
        (AdvisorEligibility::Prefer, "prefer"),
    ];
    for (value, word) in eligibility {
        line(&value, &format!("\"{word}\""));
    }
    // A place needs its own fields and no others: `at` without a priority
    // is no edit.
    let wrong = r#"{"edit":"priority","account":1795858200001,"place":"at"}"#;
    assert!(serde_json::from_str::<SettingsEdit>(wrong).is_err());

    // `RemoveProfileReservation` carries optional `models` and defaults it when omitted.
    line(
        &SettingsEdit::RemoveProfileReservation {
            profile: "main".to_owned(),
            models: vec!["*fable*".to_owned()],
        },
        r#"{"edit":"remove_profile_reservation","profile":"main","models":["*fable*"]}"#,
    );
    let old_wire: SettingsEdit =
        serde_json::from_str(r#"{"edit":"remove_profile_reservation","profile":"main"}"#).unwrap();
    assert_eq!(
        old_wire,
        SettingsEdit::RemoveProfileReservation {
            profile: "main".to_owned(),
            models: Vec::new(),
        }
    );

    // Revision 7 full settings & edits round-trip cleanly.
    let mut full = settings();
    full.proxy = Some(ProxySettings {
        host: "127.0.0.1".into(),
        port: 3457,
        default_client_mode: ClientMode::Mitm,
        terminal_only: true,
        http1_only: false,
        max_body_bytes: 67_108_864,
        event_logging: EventLogging::Hide,
        forward_cookies: false,
        strip_overage_headers: true,
        strip_org_header: true,
        pool_quota_headers: false,
        upstream_headers_timeout_ms: 120_000,
        upstream_body_timeout_ms: 120_000,
        upstream_max_sockets: 256,
        upstream_max_queue: 64,
        upstream_queue_timeout_ms: 5_000,
        session_titles: SessionTitleSettings {
            enabled: true,
            width: 18,
            projects_dir: None,
        },
        drain_timeout_seconds: None,
        api_key_configured: false,
        trust_loopback: true,
        client_keys: Vec::new(),
        usage_dimensions: Vec::new(),
        log_dir: None,
        log_level: tug_protocol::LogLevel::Off,
        log_max_body_bytes: 262_144,
        log_retention_hours: 72,
        cliproxy_api: tug_protocol::CliProxyApiMode::Off,
        upstream_proxy: None,
        upstream_proxy_disabled: false,
        no_proxy: None,
        active_upstream_proxy: None,
        upstream: None,
        message_threads: false,
        synthesize_quota_headers: false,
    });
    full.control = Some(tug_protocol::ControlSettings {
        enabled: false,
        host: "127.0.0.1".into(),
        port: 3458,
    });
    full.display = Some(DisplaySettings {
        quota_bar_percent: true,
        quota_bar_stretch: false,
        account_sort: AccountSort::WeeklyReset,
    });
    full.sources
        .insert("proxy.terminal_only".to_owned(), ValueSource::File);
    let encoded = serde_json::to_string(&full).unwrap();
    assert_eq!(serde_json::from_str::<Settings>(&encoded).unwrap(), full);
    line(
        &SettingsEdit::TerminalOnly { enabled: true },
        r#"{"edit":"terminal_only","enabled":true}"#,
    );
    line(
        &SettingsEdit::AccountSort {
            sort: AccountSort::SessionReset,
        },
        r#"{"edit":"account_sort","sort":"session-reset"}"#,
    );
    line(
        &SettingsEdit::DisplayOrder {
            account: WORK,
            order: Some(2),
        },
        r#"{"edit":"display_order","account":1795858200001,"order":2}"#,
    );
    line(
        &SettingsEdit::EndsAt {
            account: WORK,
            ends_at: Some("2026-12-31".to_owned()),
        },
        r#"{"edit":"ends_at","account":1795858200001,"ends_at":"2026-12-31"}"#,
    );
    line(
        &SettingsEdit::EndsAt {
            account: WORK,
            ends_at: None,
        },
        r#"{"edit":"ends_at","account":1795858200001,"ends_at":null}"#,
    );
    line(
        &SettingsEdit::AllowedModels {
            account: WORK,
            models: vec!["*fable*".to_owned()],
        },
        r#"{"edit":"allowed_models","account":1795858200001,"models":["*fable*"]}"#,
    );
    line(
        &SettingsEdit::AllowedModels {
            account: WORK,
            models: Vec::new(),
        },
        r#"{"edit":"allowed_models","account":1795858200001,"models":[]}"#,
    );
    line(
        &SettingsEdit::DistributeSessions {
            mode: tug_protocol::DistributionMode::Adaptive,
        },
        r#"{"edit":"distribute_sessions","mode":"adaptive"}"#,
    );
    line(
        &SettingsEdit::PersistSessionAffinity { enabled: true },
        r#"{"edit":"persist_session_affinity","enabled":true}"#,
    );
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("settings", &settings()),
        reply("settings changed", &settings_changed()),
    ]
}
