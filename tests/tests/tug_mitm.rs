//! Integration test for reaching Tug in MITM mode through `Tug::start_mitm`.
//!
//! Verifies that the route constructed from `GET /v1/server` works over an
//! HTTP/2 `CONNECT` tunnel both before and after a server restart.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use tug_testkit::Clock;
use tug_tests::proxy::Proxy;
use tug_tests::script::Step;
use tug_tests::tug::Tug;
use tug_tests::{Bench, Protocol, Route, runs};

/// The proxy a route reaches through a tunnel with HTTP/2 inside it. Any
/// other route fails the test.
fn tunnel(tug: &Tug) -> SocketAddr {
    match tug.route() {
        Route::Mitm(mitm) => {
            assert_eq!(mitm.protocol(), Protocol::Http2);
            mitm.proxy()
        }
        Route::BaseUrl(proxy) => panic!("Tug in MITM mode is reached at {proxy} in base-URL mode"),
    }
}

/// A Tug started in MITM mode is reached through a `CONNECT` tunnel to the
/// address its proxy listens on, with HTTP/2 inside and the authority its
/// API names as the one trusted, and a request sent so is served on the
/// pool. A restart may move the proxy to another port, and the route then
/// leads to the new one, still through a tunnel, and its request is served
/// too.
#[tokio::test]
async fn a_tug_in_mitm_mode_is_reached_through_a_tunnel_before_and_after_a_restart() {
    let plan = runs::run_01_rotation().unwrap();
    let part = &plan.parts()[0];
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let bench = Bench::start_with_clock(part.bench_accounts(base), Clock::System)
        .await
        .unwrap();
    let sends: Vec<Step> = part
        .script(base)
        .into_iter()
        .filter(|step| matches!(step, Step::Send(_)))
        .take(2)
        .collect();
    let script = [sends[0].clone(), Step::Restart, sends[1].clone()];
    let config = part.config(&bench, base).unwrap();
    let mut tug = Tug::start_mitm(&config, Protocol::Http2).await.unwrap();
    assert_eq!(tunnel(&tug), tug.addr());

    let table = tug.play(&bench, &script).await.unwrap();

    assert_eq!(tunnel(&tug), tug.addr());
    tug.stop().await.unwrap();
    print!("{table}");
    let served: Vec<(u16, bool)> = table
        .exchanges()
        .map(|row| (row.status(), row.account().is_some()))
        .collect();
    assert_eq!(served, [(200, true), (200, true)], "{table}");
}
