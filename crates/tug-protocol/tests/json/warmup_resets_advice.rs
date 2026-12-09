//! Wire shapes: keep-warm, banked resets, and session move advice + Stop-hook
//! responses.

use tug_protocol::{
    AccountResetDetails, AccountResets, AccountWarmup, AdviceDeclineReply, AdviceReason,
    AdviceRecommendation, AdviceVia, AutoRedeemStanding, CodexRedeemPolicy, Provider, ResetGrant,
    ResetGrantKind, ResetReadReply, ResetReadRequest, ResetRedeemReply, ResetRedeemRequest,
    ResetsSnapshot, ResolvedWarmupSchedule, SessionAdvice, SessionAdviceSettings, SettingsEdit,
    StopHookAction, WarmupMode, WarmupSchedule, WarmupScheduleMode, WarmupScheduleSpec,
    WarmupState, WarmupStatus,
};

use crate::{EMAIL, Reply, at, line, reply};

pub fn warmup_status() -> WarmupStatus {
    WarmupStatus {
        enabled: true,
        mode: WarmupMode::Rolling,
        interval_seconds: 0,
        schedule: Some(WarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            reset_time: "09:00".into(),
            timezone: "America/New_York".into(),
            anchor_reset_at: Some("2026-11-28T14:00:00.000Z".into()),
        }),
        resolved: Some(ResolvedWarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            timezone: "America/New_York".into(),
            reset_time: "09:00".into(),
            warmup_time: None,
            anchor_reset_at: Some("2026-11-28T14:00:00.000Z".into()),
            anchor_reset_time: Some(at("2026-11-28T14:00:00Z")),
            cadence_seconds: Some(18_000),
            window_seconds: 18_000,
            near_reset_tolerance_seconds: Some(120),
            post_reset_buffer_seconds: Some(10),
            next_warmup_at: at("2026-11-28T14:00:00Z"),
            next_target_reset_at: at("2026-11-28T19:00:00Z"),
        }),
        running: false,
        last_run_started_at: Some(at("2026-11-28T09:00:00Z")),
        last_run_finished_at: Some(at("2026-11-28T09:00:04Z")),
        next_run_at: Some(at("2026-11-28T14:00:00Z")),
        accounts: vec![AccountWarmup {
            account: tug_protocol::AccountRef {
                id: 1_795_858_200_001,
                name: Some("work".into()),
            },
            status: WarmupState::Ok,
            last_warmed_at: Some(at("2026-11-28T09:00:04Z")),
            started_at: Some(at("2026-11-28T09:00:00Z")),
            duration_ms: Some(4_000),
            error: None,
        }],
    }
}

pub fn resets_snapshot() -> ResetsSnapshot {
    ResetsSnapshot {
        auto_redeem_resets: true,
        codex_policy: CodexRedeemPolicy {
            min_days_to_reset: 2.5,
            max_share: 0.5,
            max_per_day: 2,
        },
        codex_redeemed_last_24h: 1,
        claude_fleet_hold_until: Some(at("2026-11-28T10:30:00Z")),
        codex_fleet_hold_until: None,
        accounts: vec![AccountResets {
            account: tug_protocol::AccountRef {
                id: 1_795_858_200_001,
                name: Some("work".into()),
            },
            provider: Provider::Anthropic,
            details: Some(AccountResetDetails {
                provider: Provider::Anthropic,
                error: None,
                seen_at: Some(at("2026-11-28T09:20:00Z")),
                stale: false,
                retry_at: None,
                ineligible_reason: None,
                at_limit: Some(true),
                exhausted: vec!["seven_day".into()],
                cooldown_until: None,
                weekly_resets_at: Some(at("2026-12-04T16:00:00Z")),
                fleet_hold_until: Some(at("2026-11-28T10:30:00Z")),
                grants: vec![ResetGrant {
                    id: "grant-wk-1".into(),
                    kind: ResetGrantKind::Weekly,
                    label: Some("Weekly reset".into()),
                    resets_left: 2,
                    resets_total: Some(3),
                    clears: vec!["seven_day".into()],
                    ends_at: Some(at("2026-12-15T00:00:00Z")),
                    next: true,
                    blocked: None,
                    warnings: vec!["already under threshold".into()],
                }],
            }),
            readable_at: Some(at("2026-11-28T09:22:00Z")),
            standing: Some(AutoRedeemStanding {
                armed: true,
                exempt_reason: None,
                credit_value_weeks: Some(0.65),
                days_to_reset: Some(4.5),
            }),
        }],
        last_event: "7f3a09c2:12".into(),
    }
}

pub fn reset_read_reply() -> ResetReadReply {
    ResetReadReply {
        account: tug_protocol::AccountRef {
            id: 1_795_858_200_001,
            name: Some("work".into()),
        },
        read: true,
        details: resets_snapshot().accounts[0].details.clone(),
        readable_at: Some(at("2026-11-28T09:22:00Z")),
    }
}

pub fn reset_redeem_reply() -> ResetRedeemReply {
    ResetRedeemReply {
        account: tug_protocol::AccountRef {
            id: 1_795_858_200_001,
            name: Some("work".into()),
        },
        provider: Provider::Anthropic,
        redeemed: true,
        message: "reset landed (2 left)".into(),
        result: Some("reset".into()),
        resets_left: Some(2),
        cleared: vec!["seven_day".into()],
        windows_reset: None,
    }
}

pub fn session_advice() -> SessionAdvice {
    SessionAdvice {
        account: Some(tug_protocol::AccountRef {
            id: 1_795_858_200_001,
            name: Some("work".into()),
        }),
        via: Some(AdviceVia::Affinity),
        context: Some(42_000),
        enabled: true,
        ask: true,
        recommendation: Some(AdviceRecommendation {
            to: tug_protocol::AccountRef {
                id: 1_795_858_200_002,
                name: Some("spare".into()),
            },
            reread: Some(42_000),
        }),
        reason: AdviceReason::OutOfBand,
        last_event: "7f3a09c2:12".into(),
    }
}

pub fn stop_hook_out_of_band() -> StopHookAction {
    StopHookAction::OutOfBand {
        account: "work".into(),
        to: "spare".into(),
        reread: Some(42_000),
        block: true,
    }
}

pub fn shapes() {
    enum_shapes();
    struct_and_edit_shapes();
}

fn enum_shapes() {
    for (mode, word) in [
        (WarmupMode::Off, "off"),
        (WarmupMode::Interval, "interval"),
        (WarmupMode::Reset, "reset"),
        (WarmupMode::Rolling, "rolling"),
    ] {
        line(&mode, &format!("\"{word}\""));
    }
    assert_eq!(
        serde_json::from_str::<WarmupMode>("\"future\"").unwrap(),
        WarmupMode::Unknown
    );
    for (state, word) in [
        (WarmupState::Never, "never"),
        (WarmupState::Running, "running"),
        (WarmupState::Ok, "ok"),
        (WarmupState::Error, "error"),
        (WarmupState::NotApplicable, "not_applicable"),
    ] {
        line(&state, &format!("\"{word}\""));
    }
    for (kind, word) in [
        (ResetGrantKind::Fable, "fable"),
        (ResetGrantKind::Session, "session"),
        (ResetGrantKind::Weekly, "weekly"),
        (ResetGrantKind::Codex, "codex"),
    ] {
        line(&kind, &format!("\"{word}\""));
    }
    for (reason, word) in [
        (AdviceReason::Disabled, "disabled"),
        (AdviceReason::UnknownSession, "unknown_session"),
        (AdviceReason::PinnedUnavailable, "pinned_unavailable"),
        (AdviceReason::ExpiryRoutingOff, "expiry_routing_off"),
        (AdviceReason::Cooldown, "cooldown"),
        (AdviceReason::ContextOverCeiling, "context_over_ceiling"),
        (AdviceReason::CurrentUnavailable, "current_unavailable"),
        (AdviceReason::RouterMoves, "router_moves"),
        (AdviceReason::InBand, "in_band"),
        (AdviceReason::OutOfBand, "out_of_band"),
        (AdviceReason::NoDestination, "no_destination"),
    ] {
        line(&reason, &format!("\"{word}\""));
    }
    assert_eq!(
        serde_json::from_str::<AdviceReason>("\"future\"").unwrap(),
        AdviceReason::Unknown
    );
}

fn struct_and_edit_shapes() {
    // Round-trip complex structs.
    let w = warmup_status();
    assert_eq!(
        serde_json::from_str::<WarmupStatus>(&serde_json::to_string(&w).unwrap()).unwrap(),
        w
    );
    let r = resets_snapshot();
    assert_eq!(
        serde_json::from_str::<ResetsSnapshot>(&serde_json::to_string(&r).unwrap()).unwrap(),
        r
    );
    let a = session_advice();
    assert_eq!(
        serde_json::from_str::<SessionAdvice>(&serde_json::to_string(&a).unwrap()).unwrap(),
        a
    );

    line(&ResetReadRequest { account: 7 }, r#"{"account":7}"#);
    line(
        &ResetRedeemRequest {
            account: 7,
            grant_id: "g-1".to_owned(),
            force: true,
        },
        r#"{"account":7,"grant_id":"g-1","force":true}"#,
    );
    line(
        &AdviceDeclineReply {
            recorded: true,
            cooldown_until: Some(at("2026-11-28T10:30:00Z")),
        },
        r#"{"recorded":true,"cooldown_until":"2026-11-28T10:30:00.000Z"}"#,
    );
    line(&StopHookAction::None, r#"{"kind":"none"}"#);
    line(
        &stop_hook_out_of_band(),
        r#"{"kind":"out_of_band","account":"work","to":"spare","reread":42000,"block":true}"#,
    );
    assert_eq!(
        serde_json::from_str::<StopHookAction>(r#"{"kind":"future","x":1}"#).unwrap(),
        StopHookAction::Unknown
    );

    // SettingsEdit shapes.
    line(
        &SettingsEdit::WarmupSeconds { seconds: 1800 },
        r#"{"edit":"warmup_seconds","seconds":1800}"#,
    );
    line(
        &SettingsEdit::WarmupSchedule {
            schedule: Some(WarmupScheduleSpec {
                mode: WarmupScheduleMode::Reset,
                reset_time: "09:00".to_owned(),
                timezone: "UTC".to_owned(),
                anchor_reset_at: None,
            }),
        },
        r#"{"edit":"warmup_schedule","schedule":{"mode":"reset","reset_time":"09:00","timezone":"UTC"}}"#,
    );
    line(
        &SettingsEdit::AutoRedeemResets { enabled: true },
        r#"{"edit":"auto_redeem_resets","enabled":true}"#,
    );
    line(
        &SettingsEdit::SessionAdvice {
            enabled: true,
            max_context_tokens: 150_000,
            cooldown_minutes: 60,
            ask: false,
        },
        r#"{"edit":"session_advice","enabled":true,"max_context_tokens":150000,"cooldown_minutes":60,"ask":false}"#,
    );
    line(
        &SettingsEdit::AccountAutoRedeemReset {
            account: 7,
            enabled: false,
        },
        r#"{"edit":"account_auto_redeem_reset","account":7,"enabled":false}"#,
    );
    line(
        &SessionAdviceSettings {
            enabled: true,
            max_context_tokens: 150_000,
            cooldown_minutes: 60,
            ask: true,
        },
        r#"{"enabled":true,"max_context_tokens":150000,"cooldown_minutes":60,"ask":true}"#,
    );

    // StopHookAction redacts account names in Debug.
    let redacted = format!(
        "{:?}",
        StopHookAction::OutOfBand {
            account: EMAIL.into(),
            to: EMAIL.into(),
            reread: Some(1_000),
            block: false,
        }
    );
    assert!(
        !redacted.contains(EMAIL) && !redacted.contains('@') && redacted.contains("[redacted]")
    );
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("warmup status", &warmup_status()),
        reply("resets snapshot", &resets_snapshot()),
        reply("reset read reply", &reset_read_reply()),
        reply("reset redeem reply", &reset_redeem_reply()),
        reply("session advice", &session_advice()),
        reply("stop hook action", &stop_hook_out_of_band()),
    ]
}
