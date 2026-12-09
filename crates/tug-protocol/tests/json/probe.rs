//! Protocol JSON shapes: `POST /v1/probe`, outside spend, per-window forecasts,
//! fleet outage forecasts, and week-ahead fleet timelines.

use tug_protocol::{
    AccountProbe, AccountRef, AccountTimeline, AccountTimelineState, BoundBy, BusierTimeline,
    FleetForecast, FleetTimeline, Outage, OutsideSpend, OutsideSpendState, ProbeState, ProbeStatus,
    ResetCredits, ScopedWeekly, SettingsEdit, Spend, SubscriptionLost, WindowForecast,
};

use crate::account::WORK;
use crate::{Reply, at, line, reply, shape};

pub fn probe_status() -> ProbeStatus {
    ProbeStatus {
        enabled: true,
        interval_seconds: 300,
        running: false,
        last_run_started_at: Some(at("2026-11-28T09:25:00Z")),
        last_run_finished_at: Some(at("2026-11-28T09:25:01Z")),
        next_run_at: Some(at("2026-11-28T09:30:00Z")),
        accounts: vec![AccountProbe {
            account: AccountRef {
                id: WORK,
                name: Some("work".into()),
            },
            status: ProbeState::Ok,
            last_probed_at: Some(at("2026-11-28T09:25:01Z")),
            started_at: Some(at("2026-11-28T09:25:00Z")),
            duration_ms: Some(120),
            error: None,
        }],
    }
}

const PROBE_STATUS: &str = r#"{
  "enabled": true,
  "interval_seconds": 300,
  "running": false,
  "last_run_started_at": "2026-11-28T09:25:00.000Z",
  "last_run_finished_at": "2026-11-28T09:25:01.000Z",
  "next_run_at": "2026-11-28T09:30:00.000Z",
  "accounts": [
    {
      "account": {
        "id": 1795858200001,
        "name": "work"
      },
      "status": "ok",
      "last_probed_at": "2026-11-28T09:25:01.000Z",
      "started_at": "2026-11-28T09:25:00.000Z",
      "duration_ms": 120,
      "error": null
    }
  ]
}"#;

pub fn fleet_timeline() -> FleetTimeline {
    FleetTimeline {
        from: at("2026-11-28T09:30:00Z"),
        to: at("2026-12-05T09:30:00Z"),
        accounts: vec![AccountTimeline {
            account: AccountRef {
                id: WORK,
                name: Some("work".into()),
            },
            states: vec![AccountTimelineState {
                at: at("2026-11-28T09:30:00Z"),
                usable: true,
                bucket: None,
            }],
        }],
        outages: vec![Outage {
            from: at("2026-12-01T00:00:00Z"),
            to: Some(at("2026-12-01T06:00:00Z")),
        }],
        busier: BusierTimeline {
            load_factor: 1.25,
            outages: Vec::new(),
        },
    }
}

pub fn shapes() {
    shape(&probe_status(), PROBE_STATUS);
    for (state, word) in [
        (ProbeState::Never, "never"),
        (ProbeState::Running, "running"),
        (ProbeState::Ok, "ok"),
        (ProbeState::Error, "error"),
        (ProbeState::Timeout, "timeout"),
        (ProbeState::NotApplicable, "not_applicable"),
    ] {
        line(&state, &format!("\"{word}\""));
    }
    for (state, word) in [
        (OutsideSpendState::Measured, "measured"),
        (OutsideSpendState::NotMeasurable, "not_measurable"),
        (OutsideSpendState::NotObserved, "not_observed"),
    ] {
        line(&state, &format!("\"{word}\""));
    }
    for (bound, word) in [
        (BoundBy::Weekly, "weekly"),
        (BoundBy::FiveHour, "five_hour"),
    ] {
        line(&bound, &format!("\"{word}\""));
    }
    line(
        &OutsideSpend {
            share: Some(0.15),
            state: OutsideSpendState::Measured,
            since: Some(at("2026-11-28T09:00:00Z")),
        },
        r#"{"share":0.15,"state":"measured","since":"2026-11-28T09:00:00.000Z"}"#,
    );
    line(
        &WindowForecast {
            rate_per_hour: Some(0.05),
            threshold: 0.98,
            reaches_threshold_at: Some(at("2026-11-29T09:00:00Z")),
            resets_at: Some(at("2026-12-04T16:00:00Z")),
        },
        r#"{"rate_per_hour":0.05,"threshold":0.98,"reaches_threshold_at":"2026-11-29T09:00:00.000Z","resets_at":"2026-12-04T16:00:00.000Z"}"#,
    );
    line(
        &FleetForecast {
            all_out_at: at("2026-12-01T00:00:00Z"),
            first_back_at: Some(at("2026-12-01T06:00:00Z")),
            bound_by: BoundBy::Weekly,
            rate_per_day: 0.25,
        },
        r#"{"all_out_at":"2026-12-01T00:00:00.000Z","first_back_at":"2026-12-01T06:00:00.000Z","bound_by":"weekly","rate_per_day":0.25}"#,
    );
    line(
        &Spend {
            enabled: true,
            used_minor: Some(150),
            limit_minor: Some(5000),
            currency: Some("USD".into()),
            exponent: Some(2),
            user_disabled: false,
            disabled_reason: None,
        },
        r#"{"enabled":true,"used_minor":150,"limit_minor":5000,"currency":"USD","exponent":2,"user_disabled":false,"disabled_reason":null}"#,
    );
    line(
        &ResetCredits {
            available: 2,
            applicable: Some(1),
            expires_at: Some(at("2026-12-10T00:00:00Z")),
            fable: 1,
            fable_expires_at: None,
            seen_at: at("2026-11-28T09:25:01Z"),
        },
        r#"{"available":2,"applicable":1,"expires_at":"2026-12-10T00:00:00.000Z","fable":1,"fable_expires_at":null,"seen_at":"2026-11-28T09:25:01.000Z"}"#,
    );
    line(
        &SubscriptionLost {
            plan: "Max".into(),
            since: at("2026-11-28T09:25:01Z"),
        },
        r#"{"plan":"Max","since":"2026-11-28T09:25:01.000Z"}"#,
    );
    line(
        &ScopedWeekly {
            family: "sonnet".into(),
            window: tug_protocol::QuotaWindow::default(),
        },
        r#"{"family":"sonnet","window":{"used":null,"resets_at":null,"seen_at":null}}"#,
    );
    line(
        &SettingsEdit::QuotaProbeSeconds { seconds: 300 },
        r#"{"edit":"quota_probe_seconds","seconds":300}"#,
    );
    line(
        &SettingsEdit::ProbeDisabledAccounts { enabled: true },
        r#"{"edit":"probe_disabled_accounts","enabled":true}"#,
    );
    let encoded = serde_json::to_string(&fleet_timeline()).unwrap();
    assert_eq!(
        serde_json::from_str::<FleetTimeline>(&encoded).unwrap(),
        fleet_timeline()
    );
    // AccountProbe and FleetTimeline redact account names in Debug.
    let mut with_email = probe_status();
    with_email.accounts[0].account.name = Some(crate::EMAIL.into());
    let dbg = format!("{with_email:?}");
    assert!(!dbg.contains(crate::EMAIL) && dbg.contains("[redacted]"));
}

pub fn replies() -> Vec<Reply> {
    vec![reply("probe status", &probe_status())]
}
