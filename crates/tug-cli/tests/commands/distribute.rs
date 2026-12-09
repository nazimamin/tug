//! Tests and snapshots for `tug distribute`.

use tug_cli::Exit;
use tug_protocol::{
    AdaptiveAccountStats, AdaptiveScoring, DistributionMode, ExpiryRoutingSettings, Provider,
    SettingsChanged,
};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{ALT, WORK, accounts, server, text};
use crate::snapshot::snapshot;
use crate::support::World;

fn sample_adaptive_server() -> tug_protocol::ServerState {
    let mut srv = server();
    srv.distribute_mode = DistributionMode::Adaptive;
    srv.expiry_routing = Some(ExpiryRoutingSettings {
        enabled: true,
        tolerance: 1.5,
        preempt: true,
        reclaim_hours: 24.0,
        reclaim_across_organizations: false,
    });
    srv.adaptive = vec![
        AdaptiveAccountStats {
            account: WORK,
            provider: Provider::Anthropic,
            bucket: text("unified7d"),
            window: text("unified7d"),
            competing: true,
            sessions: 1,
            in_flight: 0,
            utilization: Some(0.62),
            headroom: 0.36,
            threshold: 0.98,
            plan_weight: Some(20),
            reserve: 0.08,
            conc_cap: 3.0,
            scoring: AdaptiveScoring::Pressure,
            placement_pressure: Some(0.0000042),
            five_hour_factor: Some(0.9),
            score: 1.89,
            weight: Some(0.63),
            next: true,
        },
        AdaptiveAccountStats {
            account: ALT,
            provider: Provider::Anthropic,
            bucket: text("unified7d"),
            window: text("unified7d"),
            competing: true,
            sessions: 2,
            in_flight: 1,
            utilization: Some(0.35),
            headroom: 0.63,
            threshold: 0.98,
            plan_weight: Some(20),
            reserve: 0.08,
            conc_cap: 3.0,
            scoring: AdaptiveScoring::Pressure,
            placement_pressure: Some(0.0000025),
            five_hour_factor: Some(1.0),
            score: 1.11,
            weight: Some(0.37),
            next: false,
        },
    ];
    srv
}

#[tokio::test]
async fn distribute_show_set_and_usage_errors() {
    let world = World::new();
    let srv = sample_adaptive_server();
    let mut edited = settings();
    edited.pool.distribute_sessions = DistributionMode::Adaptive;
    let changed = SettingsChanged {
        settings: edited,
        dropped: Vec::new(),
        accounts: Vec::new(),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &accounts())
            .json("PATCH /v1/settings", &changed),
    );

    let show = world.run(&["distribute"]).await;
    assert_eq!(show.exit, Exit::SUCCESS, "{show:?}");
    snapshot("distribute.txt", &show.out);

    let show_json = world.run(&["distribute", "--json"]).await;
    assert_eq!(show_json.exit, Exit::SUCCESS, "{show_json:?}");
    snapshot("distribute.json", &show_json.out);

    for (arg, needle) in [
        ("adaptive", "adaptive"),
        ("on", "even"),
        ("even", "even"),
        ("load", "by load"),
        ("off", "off"),
    ] {
        let ran = world.run(&["distribute", arg]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{arg}: {ran:?}");
        assert!(ran.out.contains(needle), "{arg}: {}", ran.out);
    }

    let bad = world.run(&["distribute", "random"]).await;
    assert_eq!(bad.exit, Exit::USAGE);
    assert!(
        bad.err
            .iter()
            .any(|l| l.contains("not a valid distribution mode")),
        "{:?}",
        bad.err
    );

    assert!(fake.sent().routes.iter().any(|r| r == "PATCH /v1/settings"));
}

#[tokio::test]
async fn distribute_set_and_show_work_offline_on_config_file() {
    let world = World::new();
    let set = world.run(&["distribute", "adaptive"]).await;
    assert_eq!(set.exit, Exit::SUCCESS, "{set:?}");
    assert!(set.out.contains("adaptive"), "{}", set.out);

    let show = world.run(&["distribute"]).await;
    assert_eq!(show.exit, Exit::SUCCESS, "{show:?}");
    assert!(
        show.out.contains("Session distribution: adaptive"),
        "{}",
        show.out
    );
    assert!(show.out.contains("server not running"), "{}", show.out);

    let off = world.run(&["distribute", "off"]).await;
    assert_eq!(off.exit, Exit::SUCCESS, "{off:?}");
    let show_off = world.run(&["distribute"]).await;
    assert!(
        show_off.out.contains("Session distribution: off"),
        "{}",
        show_off.out
    );
}
