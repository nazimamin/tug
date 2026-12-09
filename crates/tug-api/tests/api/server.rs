//! `GET /v1/server`.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};
use serde_json::json;
use tug_core::Step;
use tug_domain::{
    AccountSettings, AccountThresholds, CreditsHold, CreditsReason, Entitlement,
    ErrorCode as DomainCode, ErrorReason, Family as DomainFamily, Health, Link, Model, ModelId,
    Overrides, Plan, Quota, Ratio, RefusalCode, Saved, Seen, Text as DomainText, Used, Verdict,
    Window,
};
use tug_protocol::{
    API_REVISION, AccountErrorCode, AccountState, CannotServe, ClientMode, Counts,
    CreditsHold as WireCreditsHold, CreditsReason as WireCreditsReason,
    Entitlement as WireEntitlement, Family, Identity, Narrowing, Plan as WirePlan, Provider,
    QuotaVerdict, SessionCounts, Source, Text, ThresholdKey, Thresholds, Timestamp,
    Verdict as WireVerdict,
};
use tug_providers::{PathClass, read_request};

use crate::bench::{NOW, PATIENCE, PROXY, RENEWS_FROM, Setup, kept, wire};

#[tokio::test]
async fn the_server_state_names_the_proxy_the_certificate_and_the_hold() {
    // Tug's status names the version of the process that answers and its
    // process ID; `tug claude` reads the proxy's address, the mode, the hold and
    // the certificate.
    let bench = Setup::new()
        .config(
            "testing = true\n\
             [pool]\nhold_seconds = 90\n\
             [proxy]\ndefault_client_mode = \"base-url\"\n",
        )
        .account(7, "work")
        .current(7)
        .start()
        .await;
    // Two requests the proxy has opened and not finished.
    let facts = read_request(&HeaderMap::new(), br#"{"model":"claude-opus-5"}"#).unwrap();
    let flights = [
        bench.core.open(&facts, PathClass::Completion, None),
        bench.core.open(&facts, PathClass::Completion, None),
    ];
    let state = bench.client.server().await.unwrap();
    let (_, last) = bench.core.server();
    drop(flights);

    assert_eq!(state.version.as_str(), env!("CARGO_PKG_VERSION"));
    assert_eq!(state.api_revision, API_REVISION);
    assert_eq!(state.api_revision, 15);
    assert_eq!(state.stall_count, 0);
    assert_eq!(state.max_lag_ms, 0);
    let capabilities: Vec<&str> = state.capabilities.iter().map(Text::as_str).collect();
    assert_eq!(&capabilities[..2], ["accounts.add", "launches"]);
    assert_eq!(state.pid, std::process::id());
    assert_eq!(state.started_at, wire(NOW));
    assert!(state.testing);
    assert_eq!(state.config_fault, None);

    assert_eq!(state.proxy.address, PROXY.parse().unwrap());
    assert_eq!(state.proxy.default_client_mode, ClientMode::BaseUrl);
    assert_eq!(state.proxy.hold_seconds, 90);
    let certificate = bench.folder.join("ca").join("ca.pem");
    assert_eq!(
        state.proxy.authority_certificate,
        certificate.to_str().unwrap()
    );
    assert_eq!(
        state.proxy.authority_renews_from,
        Timestamp::from_unix_millis(i64::try_from(RENEWS_FROM).unwrap() * 1000).unwrap()
    );

    assert_eq!(state.current.len(), 1);
    let current = &state.current[0];
    assert_eq!(current.provider, Provider::Anthropic);
    let account = current.account.as_ref().unwrap();
    assert_eq!(
        (account.id, account.name.as_ref().map(Text::as_str)),
        (7, Some("work"))
    );
    assert!(!current.chosen);
    assert_eq!(
        state.counts,
        Counts {
            accounts: 1,
            requests_in_flight: 2,
            ..Counts::default()
        }
    );

    // The run and the last event are the core's: the run is the first half
    // of every event ID.
    assert_eq!(state.last_event.as_str(), last.to_string());
    assert_eq!(state.run.as_str(), last.run.to_string());
}

#[tokio::test]
async fn the_server_state_follows_the_settings_by_default() {
    let bench = Setup::new().start().await;
    let state = bench.client.server().await.unwrap();
    assert!(!state.testing);
    assert_eq!(state.proxy.default_client_mode, ClientMode::Mitm);
    assert_eq!(state.proxy.hold_seconds, 0);
    assert_eq!(state.current[0].account, None);
    assert_eq!(state.counts.accounts, 0);
}

#[tokio::test]
async fn the_server_state_counts_a_request_held_for_an_account() {
    // The one account rests for 30 seconds, inside the 90 a request may be
    // held, so a request waits for it.
    let health = Health::Resting {
        until: NOW + Duration::from_secs(30),
        since: NOW,
    };
    let bench = Setup::new()
        .config("[pool]\nhold_seconds = 90\n")
        .account(1, "resting")
        .health(health)
        .start()
        .await;
    let facts = read_request(&HeaderMap::new(), br#"{"model":"claude-opus-5"}"#).unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let held = tokio::spawn(async move { flight.next().await });

    let started = Instant::now();
    let state = loop {
        let state = bench.client.server().await.unwrap();
        if state.counts.requests_held > 0 {
            break state;
        }
        assert!(started.elapsed() < PATIENCE, "the request was not held");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    held.abort();
    assert_eq!(
        state.counts,
        Counts {
            accounts: 1,
            requests_in_flight: 1,
            requests_held: 1,
            ..Counts::default()
        }
    );
}

/// Store-reported dropped and failed batched record counts are exposed on
/// `GET /v1/server` alongside the core's own dropped counter.
#[tokio::test]
async fn the_server_state_counts_the_stores_own_losses() {
    let bench = Setup::new().start().await;
    bench.core.store_losses(4, 20);
    let state = bench.client.server().await.unwrap();
    assert_eq!(
        (
            state.counts.dropped_records,
            state.counts.store_dropped_records,
            state.counts.store_failed_records
        ),
        (0, 4, 20)
    );
}

#[tokio::test]
async fn the_server_and_account_replies_carry_every_field_of_revision_3() {
    // Revision 3's fields, each read from the core's views: an account
    // resting, one in error with its remedy, one the provider denied, one
    // held for credits, and one with thresholds of its own. Account 4 is
    // current and can serve Opus and not Fable, so a Fable advisor leaves
    // it out of the two that can serve Opus.
    let minute = Duration::from_secs(60);
    let hour = 60 * minute;
    let since = NOW - 10 * minute;
    let text = |words: &str| DomainText::new(words).unwrap();
    let read = |used: f64| {
        let seen = Seen::new(Used::new(used).unwrap(), NOW - minute);
        Window::new(Some(seen), Some(NOW + hour))
    };
    let resting_quota = Quota::default()
        .with_five_hour(read(0.5))
        .with_weekly(read(0.25))
        .with_fable(read(0.125))
        .with_verdict(Some(Seen::new(Verdict::AllowedWarning, NOW - minute)))
        .with_five_hour_stated(Some(false))
        .with_weekly_stated(Some(true));
    let max = Plan::new(
        Some(text("claude_max")),
        Some(text("default_claude_max_20x")),
        None,
        Some(true),
        Some(false),
    );
    let resting = Saved::new(
        resting_quota,
        Health::Resting {
            until: NOW + hour,
            since,
        },
        None,
        None,
        Vec::new(),
    );
    let link = Link::new("https://example.com/verify").unwrap();
    let refusal = ErrorReason::new(
        DomainCode::Refused(RefusalCode::VerificationRequired),
        text("verify the account"),
        since,
        Some(link),
    );
    let broken = Saved::new(
        Quota::default(),
        Health::Error(refusal),
        None,
        None,
        Vec::new(),
    );
    let entitlement = Entitlement::new(
        Some(NOW + hour),
        Some(text("not entitled")),
        since,
        NonZeroU32::new(2).unwrap(),
    );
    let denied = Saved::new(
        Quota::default(),
        Health::Ok,
        Some(entitlement),
        Some(NOW + 2 * hour),
        Vec::new(),
    );
    // Held for Sonnet: a hold for the advisor's family would leave the account
    // out of the advisor's count altogether.
    let sonnet = Model::new(
        ModelId::new("claude-sonnet-5").unwrap(),
        DomainFamily::Sonnet,
    );
    let hold = CreditsHold::new(
        &sonnet,
        CreditsReason::NotInPlan,
        Some(text("credits required")),
        since,
        NonZeroU32::new(1).unwrap(),
        Some(NOW + 24 * hour),
        1,
    );
    // Its Fable bucket is spent too, so an advisor of Fable leaves it out.
    let fable_spent = Quota::default().with_fable(read(0.99));
    let credits = Saved::new(fable_spent, Health::Ok, None, None, vec![hold]);
    let ratio = |value: f64| Ratio::new(value).unwrap();
    let table = Overrides::new(Some(ratio(0.9)), None, Some(ratio(0.8)), None, None);
    let own = AccountSettings::new(0, AccountThresholds::Some(table));
    let plain = AccountSettings::default;
    let identity = json!({
        "account_uuid": "00000000-0000-0000-0000-000000000001",
        "org_uuid": "00000000-0000-0000-0000-0000000000a1",
        "org_name": "Made-up Org",
        "email": "ada@example.com",
        "source": "login",
    });
    let file = "[pool]\nswitch_threshold = { default = 0.95, unified7d = 0.85 }\n\
        [pool.storm_ramp]\nenabled = false\n\
        [accounts.own]\nswitch_threshold = { default = 0.9, unified7d = 0.8 }\n";
    let bench = Setup::new()
        .config(file)
        .restore(kept(1, "resting", plain(), max, false, resting), identity)
        .restore(
            kept(2, "broken", plain(), Plan::default(), false, broken),
            json!({}),
        )
        .restore(
            kept(3, "denied", plain(), Plan::default(), false, denied),
            json!({}),
        )
        .restore(
            kept(4, "credits", plain(), Plan::default(), false, credits),
            json!({}),
        )
        .restore(
            kept(5, "own", own, Plan::default(), false, Saved::default()),
            json!({}),
        )
        .current(4)
        .start()
        .await;
    // An Opus request of a session with Fable as its advisor, open while
    // the replies are read.
    let mut headers = HeaderMap::new();
    headers.insert(tug_testkit::SESSION_HEADER, HeaderValue::from_static("s-1"));
    let body = br#"{"model":"claude-opus-5","tools":[{"type":"advisor_20260301","name":"advisor","model":"claude-fable-5"}],"messages":[]}"#;
    let facts = read_request(&headers, body).unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(lease) = flight.next().await else {
        panic!("the request was not sent");
    };
    assert_eq!(u64::from(lease.account()), 5);

    let state = bench.client.server().await.unwrap();
    assert_eq!(
        state.thresholds,
        Thresholds::from_iter([
            (ThresholdKey::Default, 0.95),
            (ThresholdKey::Unified7d, 0.85)
        ])
    );
    let next: Vec<(Family, Option<u64>)> = state
        .next
        .iter()
        .map(|next| (next.family, next.account.as_ref().map(|account| account.id)))
        .collect();
    // The request went around account 4, which stays current for Opus.
    assert_eq!(
        state.current[0].account.as_ref().map(|account| account.id),
        Some(4)
    );
    assert_eq!(next, [(Family::Opus, Some(4)), (Family::Fable, Some(5))]);
    assert_eq!(
        state.narrowing,
        [Narrowing {
            provider: Provider::Anthropic,
            model: "claude-fable-5".into(),
            eligible: 1,
            of: 2,
            at: wire(NOW),
        }]
    );
    assert_eq!(
        state.sessions,
        SessionCounts {
            known: 1,
            active: 1
        }
    );
    let capabilities: Vec<&str> = state.capabilities.iter().map(Text::as_str).collect();
    assert_eq!(
        capabilities,
        [
            "accounts.add",
            "launches",
            "accounts.change",
            "accounts.switch",
            "sessions",
            "quota",
            "settings",
            "settings.edit",
            "events",
            "server.reload",
            "sign_in",
            "accounts.cordon",
            "accounts.release",
            "rules",
            "reservations",
            "sessions.detail",
            "sessions.timeline",
            "usage",
            "routes.preview",
            "codex",
            "events.replay",
            "settings.full",
            "probe",
            "warmup",
            "resets",
            "sessions.advice",
            "accounts.api_key",
            "accounts.credential",
            "api",
            "callback",
            "server.drain",
            "clients.usage",
            "accounts.routing",
            "sx",
            "accounts.upstream",
            "sign_ins.long_lived",
            "accounts.import_from",
            "accounts.api_details",
        ]
    );

    let list = bench.client.accounts().await.unwrap();
    let [resting, broken, denied, credits, own] = &list.accounts[..] else {
        panic!("{list:?}");
    };
    assert_eq!(resting.source, Some(Source::Login));
    assert_eq!(
        resting.identity,
        Some(Identity {
            email: Some("ada@example.com".into()),
            account_uuid: Some("00000000-0000-0000-0000-000000000001".into()),
            org_uuid: Some("00000000-0000-0000-0000-0000000000a1".into()),
            org_name: Some("Made-up Org".into()),
            workspace_id: None,
            codex_account_id: None,
            codex_user_id: None,
        })
    );
    assert_eq!(
        resting.plan,
        WirePlan {
            organization_type: Some("claude_max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            seat_tier: None,
            max: Some(true),
            pro: Some(false),
            codex_plan_type: None,
        }
    );
    assert_eq!(resting.quota.five_hour_stated, Some(false));
    assert_eq!(resting.quota.weekly_stated, Some(true));
    assert_eq!(
        resting.quota.verdict,
        Some(QuotaVerdict {
            value: WireVerdict::AllowedWarning,
            seen_at: wire(NOW - minute),
        })
    );
    let serves: Vec<(Family, Option<&str>)> = resting
        .serves
        .iter()
        .map(|serves| (serves.family, serves.cannot_serve.map(CannotServe::as_str)))
        .collect();
    assert_eq!(
        serves,
        [
            (Family::Opus, Some("resting")),
            (Family::Fable, Some("resting"))
        ]
    );
    assert_eq!(
        broken.state,
        AccountState::Error {
            code: AccountErrorCode::VerificationRequired,
            detail: "verify the account".into(),
            since: Some(wire(since)),
            link: Some("https://example.com/verify".into()),
            remedy: Some("tug login".into()),
        }
    );
    assert_eq!(broken.identity, Some(Identity::default()));
    assert_eq!(broken.source, None);
    assert_eq!(
        denied.entitlement,
        Some(WireEntitlement {
            detail: Some("not entitled".into()),
            since: wire(since),
            count: 2,
            until: Some(wire(NOW + hour)),
        })
    );
    assert_eq!(denied.billing_until, Some(wire(NOW + 2 * hour)));
    assert_eq!(
        credits.credits,
        [WireCreditsHold {
            family: Family::Sonnet,
            model: "claude-sonnet-5".into(),
            reason: WireCreditsReason::NotInPlan,
            detail: Some("credits required".into()),
            since: wire(since),
            count: 1,
            until: Some(wire(NOW + 24 * hour)),
        }]
    );
    assert_eq!(
        own.switch_threshold,
        Some(Thresholds::from_iter([
            (ThresholdKey::Default, 0.9),
            (ThresholdKey::Unified7d, 0.8)
        ]))
    );
    assert_eq!(resting.switch_threshold, None);
    let login = own.login.unwrap();
    assert_eq!((login.held_until, login.unsaved), (None, false));
    drop(flight);
}
