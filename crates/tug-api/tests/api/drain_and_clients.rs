//! Control API routes: `POST /v1/server/drain`, `POST /v1/server/undrain`, `GET
//! /v1/clients`, `GET /v1/server` drain & client limits, and `GET /v1/settings`
//! non-secret proxy/control projection.

use tug_protocol::{CliProxyApiMode, ClientKeyScope, EventKind, LogLevel};

use crate::bench::{PATIENCE, Setup};

#[tokio::test]
async fn drain_undrain_emits_events_and_updates_server_state() {
    let bench = Setup::new()
        .config(
            "[proxy]\n\
             drain_timeout_seconds = 30\n\
             api_key = \"super-secret-operator-key\"\n\
             trust_loopback = false\n\
             log_level = \"headers\"\n\
             cliproxy_api = \"read\"\n\
             [[proxy.client_keys]]\n\
             name = \"alice\"\n\
             key = \"alice-secret-key\"\n\
             scope = \"read\"\n\
             weekly_usd = 12.5\n\
             [[proxy.usage_dimensions]]\n\
             name = \"project\"\n\
             header = \"x-project\"\n\
             [control]\n\
             enabled = true\n\
             host = \"127.0.0.1\"\n\
             port = 3458\n",
        )
        .start()
        .await;
    let client = &bench.client;

    let mut stream = client.events(None).await.unwrap();
    let _hello = tokio::time::timeout(PATIENCE, stream.next())
        .await
        .unwrap()
        .unwrap();

    // Initial state: not draining, timeout present, alice limit present.
    let initial = client.server().await.unwrap();
    assert!(!initial.drain.draining);
    assert!(initial.drain.since.is_none());
    assert_eq!(initial.drain.in_flight, 0);
    assert_eq!(initial.drain_timeout_seconds, Some(30.0));
    assert_eq!(initial.client_limits.len(), 1);
    assert_eq!(initial.client_limits[0].name.as_str(), "alice");
    assert_eq!(initial.client_limits[0].weekly_usd, 12.5);
    assert_eq!(initial.client_limits[0].spent_usd, 0.0);
    assert!(
        initial
            .capabilities
            .iter()
            .any(|c| c.as_str() == "server.drain")
    );
    assert!(
        initial
            .capabilities
            .iter()
            .any(|c| c.as_str() == "clients.usage")
    );

    // Settings exposes non-secret summaries and never returns keys.
    let settings = client.settings().await.unwrap();
    let proxy = settings.proxy.unwrap();
    assert!(proxy.api_key_configured);
    assert!(!proxy.trust_loopback);
    assert_eq!(proxy.drain_timeout_seconds, Some(30.0));
    assert_eq!(proxy.log_level, LogLevel::Headers);
    assert_eq!(proxy.cliproxy_api, CliProxyApiMode::Read);
    assert_eq!(proxy.client_keys.len(), 1);
    assert_eq!(proxy.client_keys[0].name.as_str(), "alice");
    assert_eq!(proxy.client_keys[0].scope, ClientKeyScope::Read);
    assert_eq!(proxy.client_keys[0].weekly_usd, Some(12.5));
    assert_eq!(proxy.usage_dimensions.len(), 1);
    assert_eq!(proxy.usage_dimensions[0].name.as_str(), "project");
    assert_eq!(proxy.usage_dimensions[0].header.as_str(), "x-project");
    let control = settings.control.unwrap();
    assert!(control.enabled);
    assert_eq!(control.host.as_str(), "127.0.0.1");
    assert_eq!(control.port, 3458);

    // POST /v1/server/drain enters drain mode and emits server.draining.
    let drained = client.drain().await.unwrap();
    assert!(drained.drain.draining);
    assert!(drained.drain.since.is_some());
    assert_eq!(drained.drain.in_flight, 0);

    let after_drain = client.server().await.unwrap();
    assert!(after_drain.drain.draining);
    assert_eq!(after_drain.drain.since, drained.drain.since);

    // Idempotent second drain preserves `since`.
    let drained_again = client.drain().await.unwrap();
    assert_eq!(drained_again.drain.since, drained.drain.since);

    // POST /v1/server/undrain lifts drain mode and emits server.drain_lifted.
    let undrained = client.undrain().await.unwrap();
    assert!(!undrained.drain.draining);
    assert!(undrained.drain.since.is_none());

    // Verify both SSE events arrived in order.
    let tug_client::Frame::Event(ev1) = tokio::time::timeout(PATIENCE, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected event frame");
    };
    assert_eq!(ev1.kind, EventKind::ServerDraining { in_flight: 0 });
    let tug_client::Frame::Event(ev2) = tokio::time::timeout(PATIENCE, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected event frame");
    };
    assert_eq!(ev2.kind, EventKind::ServerDrainLifted);

    // GET /v1/clients returns configured weekly limit and empty usage tables.
    let clients = client.clients_usage().await.unwrap();
    assert!(clients.clients.is_empty());
    assert_eq!(clients.limits.len(), 1);
    assert_eq!(clients.limits[0].name.as_str(), "alice");
}
