//! `GET /v1/clients`, `POST /v1/server/drain`, and `POST /v1/server/undrain`.

use tug_protocol::{
    CliProxyApiMode, ClientKeyScope, ClientKeySummary, ClientLimitStatus, ClientUsageCounters,
    ClientUsageRow, ClientUsageWindows, ClientsUsage, ControlSettings, DrainReply, DrainStatus,
    LogLevel, UsageDimensionTable, UsageDimensionView,
};

use crate::{Reply, at, line, reply, shape};

pub fn drain_reply() -> DrainReply {
    DrainReply {
        drain: DrainStatus {
            draining: true,
            since: Some(at("2026-11-28T09:30:00Z")),
            in_flight: 2,
        },
        last_event: "7f3a09c2:14".into(),
    }
}

const DRAIN_REPLY: &str = r#"{
  "drain": {
    "draining": true,
    "since": "2026-11-28T09:30:00.000Z",
    "in_flight": 2
  },
  "last_event": "7f3a09c2:14"
}"#;

pub fn clients_usage() -> ClientsUsage {
    ClientsUsage {
        clients: vec![ClientUsageRow {
            name: "alice".into(),
            total: ClientUsageCounters {
                requests: 12,
                connections: 1,
                input_tokens: 4000,
                output_tokens: 1500,
            },
            last_used: Some(at("2026-11-28T09:30:00Z")),
            windows: Some(ClientUsageWindows {
                five_hour: ClientUsageCounters {
                    requests: 3,
                    connections: 1,
                    input_tokens: 900,
                    output_tokens: 300,
                },
                twenty_four_hour: ClientUsageCounters {
                    requests: 12,
                    connections: 1,
                    input_tokens: 4000,
                    output_tokens: 1500,
                },
            }),
        }],
        dimensions: vec![UsageDimensionTable {
            name: "project".into(),
            rows: vec![ClientUsageRow {
                name: "tug".into(),
                total: ClientUsageCounters {
                    requests: 5,
                    connections: 0,
                    input_tokens: 1200,
                    output_tokens: 600,
                },
                last_used: Some(at("2026-11-28T09:25:00Z")),
                windows: None,
            }],
        }],
        limits: vec![ClientLimitStatus {
            name: "alice".into(),
            weekly_usd: 25.0,
            spent_usd: 4.5,
            remaining_usd: 20.5,
            resets_at: at("2026-11-30T00:00:00Z"),
        }],
        last_event: "7f3a09c2:15".into(),
    }
}

const CLIENTS_USAGE: &str = r#"{
  "clients": [
    {
      "name": "alice",
      "total": {
        "requests": 12,
        "connections": 1,
        "input_tokens": 4000,
        "output_tokens": 1500
      },
      "last_used": "2026-11-28T09:30:00.000Z",
      "windows": {
        "five_hour": {
          "requests": 3,
          "connections": 1,
          "input_tokens": 900,
          "output_tokens": 300
        },
        "twenty_four_hour": {
          "requests": 12,
          "connections": 1,
          "input_tokens": 4000,
          "output_tokens": 1500
        }
      }
    }
  ],
  "dimensions": [
    {
      "name": "project",
      "rows": [
        {
          "name": "tug",
          "total": {
            "requests": 5,
            "connections": 0,
            "input_tokens": 1200,
            "output_tokens": 600
          },
          "last_used": "2026-11-28T09:25:00.000Z",
          "windows": null
        }
      ]
    }
  ],
  "limits": [
    {
      "name": "alice",
      "weekly_usd": 25.0,
      "spent_usd": 4.5,
      "remaining_usd": 20.5,
      "resets_at": "2026-11-30T00:00:00.000Z"
    }
  ],
  "last_event": "7f3a09c2:15"
}"#;

pub fn shapes() {
    shape(&drain_reply(), DRAIN_REPLY);
    shape(&clients_usage(), CLIENTS_USAGE);
    for (scope, word) in [
        (ClientKeyScope::Full, "full"),
        (ClientKeyScope::Read, "read"),
        (ClientKeyScope::Inference, "inference"),
    ] {
        line(&scope, &format!("\"{word}\""));
    }
    for (level, word) in [
        (LogLevel::Off, "off"),
        (LogLevel::Headers, "headers"),
        (LogLevel::Body, "body"),
    ] {
        line(&level, &format!("\"{word}\""));
    }
    for (mode, word) in [
        (CliProxyApiMode::Off, "off"),
        (CliProxyApiMode::Read, "read"),
    ] {
        line(&mode, &format!("\"{word}\""));
    }
    line(
        &ClientKeySummary {
            name: "alice".into(),
            scope: ClientKeyScope::Read,
            weekly_usd: Some(10.0),
        },
        r#"{"name":"alice","scope":"read","weekly_usd":10.0}"#,
    );
    line(
        &UsageDimensionView {
            name: "project".into(),
            header: "x-project".into(),
        },
        r#"{"name":"project","header":"x-project"}"#,
    );
    line(
        &ControlSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 3458,
        },
        r#"{"enabled":true,"host":"127.0.0.1","port":3458}"#,
    );
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("drain reply", &drain_reply()),
        reply("clients usage", &clients_usage()),
    ]
}
