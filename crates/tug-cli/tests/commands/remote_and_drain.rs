//! CLI tests and snapshots: `tug drain`, `tug undrain`, `tug usage --clients`,
//! `tug status` draining & weekly limits header lines, and `tug serve --log-to`
//! parsing.

use clap::Parser;
use tug_cli::{Cli, Command, Exit};
use tug_protocol::{
    ClientLimitStatus, ClientUsageCounters, ClientUsageRow, ClientUsageWindows, ClientsUsage,
    DrainReply, DrainStatus, UsageDimensionTable,
};

use crate::fake::Replies;
use crate::replies::{DAY, MINUTE, accounts, at, no_sessions, server, text};
use crate::snapshot::snapshot;
use crate::support::World;

#[tokio::test]
async fn drain_and_undrain_render_text_and_json_snapshots() {
    let world = World::new();
    let drained = DrainReply {
        drain: DrainStatus {
            draining: true,
            since: Some(at(-2 * MINUTE)),
            in_flight: 2,
        },
        last_event: text("7f3a09c2:4820"),
    };
    let undrained = DrainReply {
        drain: DrainStatus {
            draining: false,
            since: None,
            in_flight: 0,
        },
        last_event: text("7f3a09c2:4821"),
    };
    let fake = world.serve(
        Replies::new()
            .json("POST /v1/server/drain", &drained)
            .json("POST /v1/server/undrain", &undrained),
    );

    let out = world.run(&["drain"]).await;
    assert_eq!(out.exit, Exit::SUCCESS, "{:?}", out.err);
    assert!(out.err.is_empty());
    snapshot("drain.txt", &out.out);

    let out_json = world.run(&["drain", "--json"]).await;
    assert_eq!(out_json.exit, Exit::SUCCESS, "{:?}", out_json.err);
    snapshot("drain.json", &out_json.out);

    let lifted = world.run(&["undrain"]).await;
    assert_eq!(lifted.exit, Exit::SUCCESS, "{:?}", lifted.err);
    assert!(lifted.err.is_empty());
    snapshot("undrain.txt", &lifted.out);

    let lifted_json = world.run(&["undrain", "--json"]).await;
    assert_eq!(lifted_json.exit, Exit::SUCCESS, "{:?}", lifted_json.err);
    snapshot("undrain.json", &lifted_json.out);

    assert_eq!(
        fake.sent().routes,
        [
            "POST /v1/server/drain",
            "POST /v1/server/drain",
            "POST /v1/server/undrain",
            "POST /v1/server/undrain",
        ]
    );
}

#[tokio::test]
async fn usage_clients_renders_clients_dimensions_and_weekly_limits() {
    let world = World::new();
    let clients = ClientsUsage {
        clients: vec![ClientUsageRow {
            name: text("alice"),
            total: ClientUsageCounters {
                requests: 12,
                connections: 1,
                input_tokens: 4_000,
                output_tokens: 1_500,
            },
            last_used: Some(at(-MINUTE)),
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
                    input_tokens: 4_000,
                    output_tokens: 1_500,
                },
            }),
        }],
        dimensions: vec![UsageDimensionTable {
            name: text("project"),
            rows: vec![ClientUsageRow {
                name: text("tug"),
                total: ClientUsageCounters {
                    requests: 5,
                    connections: 0,
                    input_tokens: 1_200,
                    output_tokens: 600,
                },
                last_used: Some(at(-2 * MINUTE)),
                windows: None,
            }],
        }],
        limits: vec![ClientLimitStatus {
            name: text("alice"),
            weekly_usd: 25.0,
            spent_usd: 4.5,
            remaining_usd: 20.5,
            resets_at: at(3 * DAY),
        }],
        last_event: text("7f3a09c2:4822"),
    };
    let fake = world.serve(Replies::new().json("GET /v1/clients", &clients));

    let out = world.run(&["usage", "--clients"]).await;
    assert_eq!(out.exit, Exit::SUCCESS, "{:?}", out.err);
    snapshot("usage-clients.txt", &out.out);

    let out_json = world.run(&["usage", "--clients", "--json"]).await;
    assert_eq!(out_json.exit, Exit::SUCCESS, "{:?}", out_json.err);
    snapshot("usage-clients.json", &out_json.out);

    assert_eq!(fake.sent().routes, ["GET /v1/clients", "GET /v1/clients"]);
}

#[tokio::test]
async fn status_shows_drain_and_weekly_limits_when_active() {
    let world = World::new();
    let mut srv = server();
    srv.drain = DrainStatus {
        draining: true,
        since: Some(at(-2 * MINUTE)),
        in_flight: 1,
    };
    srv.client_limits = vec![ClientLimitStatus {
        name: text("alice"),
        weekly_usd: 25.0,
        spent_usd: 4.5,
        remaining_usd: 20.5,
        resets_at: at(3 * DAY),
    }];
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/sessions", &no_sessions()),
    );
    let out = world.run(&["status"]).await;
    assert_eq!(out.exit, Exit::SUCCESS, "{:?}", out.err);
    assert!(out.out.contains("Drain"), "{}", out.out);
    assert!(
        out.out.contains("draining (1 in flight, started 2m ago)"),
        "{}",
        out.out
    );
    assert!(out.out.contains("Limits"), "{}", out.out);
    assert!(out.out.contains("alice $4.50/$25.00"), "{}", out.out);
}

#[test]
fn serve_log_to_and_control_flags_parse() {
    let cli = Cli::try_parse_from([
        "tug",
        "serve",
        "--log-to",
        "/tmp/tug-logs",
        "--control",
        "127.0.0.1:4567",
    ])
    .unwrap();
    let Command::Serve(args) = cli.into_command() else {
        panic!("expected Serve");
    };
    assert_eq!(
        args.log_to.as_deref(),
        Some(std::path::Path::new("/tmp/tug-logs"))
    );
    assert_eq!(args.control.as_deref(), Some("127.0.0.1:4567"));

    let bare = Cli::try_parse_from(["tug", "serve", "--control"]).unwrap();
    let Command::Serve(bare_args) = bare.into_command() else {
        panic!("expected Serve");
    };
    assert_eq!(bare_args.control.as_deref(), Some("127.0.0.1:3458"));
}

#[tokio::test]
async fn dashboard_prints_url_and_fails_cleanly_when_control_disabled() {
    let world = World::new();
    let mut enabled_srv = server();
    enabled_srv.control_url = Some(text("http://0.0.0.0:3458"));
    let _fake = world.serve(Replies::new().json("GET /v1/server", &enabled_srv));

    let out = world.run(&["dashboard", "--no-open"]).await;
    assert_eq!(out.exit, Exit::SUCCESS, "{:?}", out.err);
    assert!(out.err.is_empty());
    snapshot("dashboard.txt", &out.out);

    let out_json = world.run(&["dashboard", "--json"]).await;
    assert_eq!(out_json.exit, Exit::SUCCESS, "{:?}", out_json.err);
    snapshot("dashboard.json", &out_json.out);

    let world_off = World::new();
    let _fake_off = world_off.serve(Replies::new().json("GET /v1/server", &server()));
    let off = world_off.run(&["dashboard", "--no-open"]).await;
    assert_eq!(off.exit, Exit::FAILURE);
    assert!(
        off.err
            .iter()
            .any(|line| line.contains("TCP control listener is not enabled")),
        "{:?}",
        off.err
    );
}
