//! `GET /v1/server`, and the stream's `hello`.

use tug_protocol::{
    AccountRef, CallerInfo, CallerKind, ClientKeyScope, ClientMode, Counts, CurrentAccount, Family,
    Hello, Narrowing, NextAccount, Provider, ProxyState, ServerState, SessionCounts, ThresholdKey,
    Thresholds,
};

use crate::{Reply, at, line, reply, shape};

pub fn server_state() -> ServerState {
    ServerState {
        version: "0.1.0".into(),
        api_revision: tug_protocol::API_REVISION,
        capabilities: vec!["accounts.add".into(), "launches".into()],
        pid: 4242,
        started_at: at("2026-11-28T09:30:00Z"),
        run: "7f3a09c2".into(),
        testing: false,
        proxy: ProxyState {
            address: "127.0.0.1:3457".parse().unwrap(),
            default_client_mode: ClientMode::Mitm,
            hold_seconds: 3600,
            authority_certificate: "/home/me/.local/state/tug/ca/ca.pem".to_owned(),
            authority_renews_from: at("2029-02-05T15:33:20Z"),
        },
        current: vec![CurrentAccount {
            provider: Provider::Anthropic,
            account: Some(AccountRef {
                id: 1_795_858_200_001,
                name: Some("work".into()),
            }),
            chosen: false,
        }],
        counts: Counts {
            accounts: 2,
            requests_in_flight: 1,
            requests_held: 0,
            upstream_active: 1,
            upstream_queued: 0,
            dropped_records: 3,
            store_dropped_records: 4,
            store_failed_records: 20,
            credentials_unsaved: 0,
        },
        config_fault: Some("unknown key `pool.hold_second`".into()),
        thresholds: Thresholds::from_iter([
            (ThresholdKey::Default, 0.98),
            (ThresholdKey::Unified7d, 0.95),
            (ThresholdKey::Unified7dFable, 0.9),
        ]),
        next: vec![
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Opus,
                account: Some(AccountRef {
                    id: 1_795_858_200_001,
                    name: Some("work".into()),
                }),
            },
            NextAccount {
                provider: Provider::Anthropic,
                family: Family::Fable,
                account: None,
            },
        ],
        narrowing: vec![Narrowing {
            provider: Provider::Anthropic,
            model: "claude-opus-5".into(),
            eligible: 1,
            of: 3,
            at: at("2026-11-28T09:29:00Z"),
        }],
        sessions: SessionCounts {
            known: 4,
            active: 1,
        },
        last_event: "7f3a09c2:12".into(),
        stall_count: 2,
        max_lag_ms: 45,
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
    }
}

pub fn server_state_with_caller() -> ServerState {
    let mut state = server_state();
    state.caller = Some(CallerInfo {
        kind: CallerKind::Client,
        client: Some("ci-bot".into()),
        scope: Some(ClientKeyScope::Read),
        refused: vec!["threshold".into(), "drain".into()],
    });
    state.control_url = Some("http://127.0.0.1:3458".into());
    state.starved_max = 6;
    state
}

const SERVER_STATE: &str = r#"{
  "version": "0.1.0",
  "api_revision": 15,
  "capabilities": [
    "accounts.add",
    "launches"
  ],
  "pid": 4242,
  "started_at": "2026-11-28T09:30:00.000Z",
  "run": "7f3a09c2",
  "testing": false,
  "proxy": {
    "address": "127.0.0.1:3457",
    "default_client_mode": "mitm",
    "hold_seconds": 3600,
    "authority_certificate": "/home/me/.local/state/tug/ca/ca.pem",
    "authority_renews_from": "2029-02-05T15:33:20.000Z"
  },
  "current": [
    {
      "provider": "anthropic",
      "account": {
        "id": 1795858200001,
        "name": "work"
      },
      "chosen": false
    }
  ],
  "counts": {
    "accounts": 2,
    "requests_in_flight": 1,
    "requests_held": 0,
    "upstream_active": 1,
    "upstream_queued": 0,
    "dropped_records": 3,
    "store_dropped_records": 4,
    "store_failed_records": 20,
    "credentials_unsaved": 0
  },
  "config_fault": "unknown key `pool.hold_second`",
  "thresholds": {
    "default": 0.98,
    "unified7d": 0.95,
    "unified7d_fable": 0.9
  },
  "next": [
    {
      "provider": "anthropic",
      "family": "opus",
      "account": {
        "id": 1795858200001,
        "name": "work"
      }
    },
    {
      "provider": "anthropic",
      "family": "fable",
      "account": null
    }
  ],
  "narrowing": [
    {
      "provider": "anthropic",
      "model": "claude-opus-5",
      "eligible": 1,
      "of": 3,
      "at": "2026-11-28T09:29:00.000Z"
    }
  ],
  "sessions": {
    "known": 4,
    "active": 1
  },
  "last_event": "7f3a09c2:12",
  "stall_count": 2,
  "max_lag_ms": 45,
  "probe": null,
  "fleet_forecast": null,
  "fleet_timeline": null,
  "compact_before_switch": null,
  "distribute_mode": "off",
  "draining_count": 0,
  "adaptive": [],
  "expiry_routing": null,
  "warmup": null,
  "callback_sync": null,
  "drain": {
    "draining": false,
    "since": null,
    "in_flight": 0
  },
  "drain_timeout_seconds": null,
  "client_limits": [],
  "caller": null,
  "control_url": null,
  "starved_max": 0,
  "upstream_proxy": null,
  "sx": null
}"#;

/// Canonical payload of the event stream's `hello` frame.
pub fn hello() -> Hello {
    Hello {
        run: "7f3a09c2".into(),
        last_event: "7f3a09c2:4812".into(),
        api_revision: 3,
    }
}

pub fn shapes() {
    shape(&server_state(), SERVER_STATE);
    line(
        &hello(),
        r#"{"run":"7f3a09c2","last_event":"7f3a09c2:4812","api_revision":3}"#,
    );
    let families = [
        (Family::Fable, "fable"),
        (Family::Sonnet, "sonnet"),
        (Family::Opus, "opus"),
        (Family::Haiku, "haiku"),
        (Family::Other, "other"),
    ];
    for (family, word) in families {
        line(&family, &format!("\"{word}\""));
    }
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("server state", &server_state()),
        reply("server state with caller", &server_state_with_caller()),
        reply("hello", &hello()),
    ]
}

/// Revision 4 added `stall_count` and `max_lag_ms` with `#[serde(default)]`,
/// so a revision 3 server's reply that omits both fields still reads with
/// zeros.
#[test]
fn a_revision_3_server_state_without_watchdog_fields_reads_with_zeros() {
    let mut payload: serde_json::Value = serde_json::from_str(SERVER_STATE).unwrap();
    let fields = payload.as_object_mut().unwrap();
    fields.insert("api_revision".to_owned(), serde_json::json!(3));
    assert!(fields.remove("stall_count").is_some());
    assert!(fields.remove("max_lag_ms").is_some());

    let wire = serde_json::to_string(&payload).unwrap();
    let read: ServerState = serde_json::from_str(&wire).unwrap();
    let mut expected = server_state();
    expected.api_revision = 3;
    expected.stall_count = 0;
    expected.max_lag_ms = 0;
    assert_eq!(read, expected);
}
