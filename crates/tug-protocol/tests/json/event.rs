//! `GET /v1/events`: the `data` of each frame.

use std::collections::BTreeSet;

use tug_protocol::{
    AccountErrorCode, BucketName, Event, EventKind, Family, MoveReason, Provider, RestEnd,
    SignInEnd,
};

use crate::account::WORK;
use crate::{Reply, at, line, reply};

const SPARE: u64 = 1_795_858_200_002;
const SESSION: &str = "a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c";
/// What every event of the table starts with.
const HEAD: &str = r#"{"id":"7f3a09c2:4813","at":"2026-11-28T09:30:00.000Z","#;

fn event(kind: EventKind) -> Event {
    Event {
        id: "7f3a09c2:4813".into(),
        at: at("2026-11-28T09:30:00Z"),
        kind,
    }
}

/// One event of each known event type and the remainder of its JSON after
/// [`HEAD`].
fn table() -> Vec<(EventKind, &'static str)> {
    use EventKind as K;
    vec![
        (
            K::WindowReset {
                account: WORK,
                bucket: BucketName::FiveHour,
            },
            r#""type":"window.reset","account":1795858200001,"bucket":"five_hour"}"#,
        ),
        (
            K::ReadingStale {
                account: WORK,
                bucket: BucketName::Weekly,
            },
            r#""type":"reading.stale","account":1795858200001,"bucket":"weekly"}"#,
        ),
        (
            K::VerdictStale { account: WORK },
            r#""type":"verdict.stale","account":1795858200001}"#,
        ),
        // Canonical `account.resting` payload example.
        (
            K::Resting {
                account: WORK,
                until: at("2026-11-28T14:00:00Z"),
            },
            r#""type":"account.resting","account":1795858200001,"until":"2026-11-28T14:00:00.000Z"}"#,
        ),
        (
            K::Paused {
                account: WORK,
                until: at("2026-11-28T09:31:00Z"),
            },
            r#""type":"account.paused","account":1795858200001,"until":"2026-11-28T09:31:00.000Z"}"#,
        ),
        (
            K::RestEnded {
                account: WORK,
                how: RestEnd::Expired,
            },
            r#""type":"account.rest_ended","account":1795858200001,"how":"expired"}"#,
        ),
        (
            K::EntitlementDenied {
                account: WORK,
                until: at("2026-11-28T10:30:00Z"),
                count: 2,
            },
            r#""type":"account.entitlement_denied","account":1795858200001,"until":"2026-11-28T10:30:00.000Z","count":2}"#,
        ),
        (
            K::EntitlementCleared { account: WORK },
            r#""type":"account.entitlement_cleared","account":1795858200001}"#,
        ),
        (
            K::BillingRefused {
                account: WORK,
                until: at("2026-11-28T12:00:00Z"),
            },
            r#""type":"account.billing_refused","account":1795858200001,"until":"2026-11-28T12:00:00.000Z"}"#,
        ),
        (
            K::CredentialRejected {
                account: WORK,
                until: at("2026-11-28T09:31:00Z"),
                count: 1,
            },
            r#""type":"account.credential_rejected","account":1795858200001,"until":"2026-11-28T09:31:00.000Z","count":1}"#,
        ),
        (
            K::CreditsHeld {
                account: WORK,
                family: Family::Fable,
                until: at("2026-11-29T09:30:00Z"),
            },
            r#""type":"account.credits_held","account":1795858200001,"family":"fable","until":"2026-11-29T09:30:00.000Z"}"#,
        ),
        (
            K::CreditsHoldEnded {
                account: WORK,
                family: Family::Fable,
                removed: true,
            },
            r#""type":"account.credits_hold_ended","account":1795858200001,"family":"fable","removed":true}"#,
        ),
        (
            K::Errored {
                account: WORK,
                code: AccountErrorCode::RefreshRejected,
            },
            r#""type":"account.errored","account":1795858200001,"code":"refresh_rejected"}"#,
        ),
        (
            K::Recovered { account: WORK },
            r#""type":"account.recovered","account":1795858200001}"#,
        ),
        (
            K::Added { account: WORK },
            r#""type":"account.added","account":1795858200001}"#,
        ),
        (
            K::Removed { account: WORK },
            r#""type":"account.removed","account":1795858200001}"#,
        ),
        (
            K::Renamed { account: WORK },
            r#""type":"account.renamed","account":1795858200001}"#,
        ),
        (
            K::Enabled { account: WORK },
            r#""type":"account.enabled","account":1795858200001}"#,
        ),
        (
            K::Disabled { account: WORK },
            r#""type":"account.disabled","account":1795858200001}"#,
        ),
        (
            K::PriorityChanged { account: WORK },
            r#""type":"account.priority_changed","account":1795858200001}"#,
        ),
        (
            K::Switched { account: WORK },
            r#""type":"account.switched","account":1795858200001}"#,
        ),
        (
            K::ChoiceReleased { account: WORK },
            r#""type":"account.choice_released","account":1795858200001}"#,
        ),
        (
            K::Moved {
                provider: Provider::Anthropic,
                from: Some(WORK),
                to: SPARE,
                why: MoveReason::Rotation,
            },
            r#""type":"pool.moved","provider":"anthropic","from":1795858200001,"to":1795858200002,"why":"rotation"}"#,
        ),
        (
            K::Moved {
                provider: Provider::Anthropic,
                from: None,
                to: WORK,
                why: MoveReason::Start,
            },
            r#""type":"pool.moved","provider":"anthropic","from":null,"to":1795858200001,"why":"start"}"#,
        ),
        (
            K::Diverted {
                family: Family::Fable,
                to: SPARE,
                around: WORK,
            },
            r#""type":"pool.diverted","family":"fable","to":1795858200002,"around":1795858200001}"#,
        ),
        (
            K::RecheckSent {
                account: SPARE,
                resting: true,
            },
            r#""type":"pool.recheck_sent","account":1795858200002,"resting":true}"#,
        ),
        (
            K::RoutedWithoutAdvisor {
                model: "claude-opus-5".into(),
                served: true,
            },
            r#""type":"pool.routed_without_advisor","model":"claude-opus-5","served":true}"#,
        ),
        (
            K::NarrowingChanged {
                provider: Provider::Anthropic,
            },
            r#""type":"pool.narrowing_changed","provider":"anthropic"}"#,
        ),
        (K::Reloaded, r#""type":"settings.reloaded"}"#),
        (K::ReloadRefused, r#""type":"settings.reload_refused"}"#),
        (
            K::RestartNeeded {
                key: "pool.hold_seconds".into(),
            },
            r#""type":"settings.restart_needed","key":"pool.hold_seconds"}"#,
        ),
        (
            K::SessionSeen {
                session: SESSION.into(),
                launch: Some(1_795_858_200_004),
            },
            r#""type":"session.seen","session":"a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c","launch":1795858200004}"#,
        ),
        (
            K::SessionTitled {
                session: SESSION.into(),
            },
            r#""type":"session.titled","session":"a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c"}"#,
        ),
        (
            K::LaunchRegistered {
                launch: 1_795_858_200_004,
            },
            r#""type":"launch.registered","launch":1795858200004}"#,
        ),
        (
            K::LaunchEnded {
                launch: 1_795_858_200_004,
                exit_code: Some(0),
                signal: None,
            },
            r#""type":"launch.ended","launch":1795858200004,"exit_code":0,"signal":null}"#,
        ),
        (K::UnknownLaunchToken, r#""type":"launch.unknown_token"}"#),
        (
            K::LoginRenewed { account: WORK },
            r#""type":"login.renewed","account":1795858200001}"#,
        ),
        (
            K::CredentialNotSaved { account: WORK },
            r#""type":"login.not_saved","account":1795858200001}"#,
        ),
        (
            K::LoginReplaced { account: WORK },
            r#""type":"login.replaced","account":1795858200001}"#,
        ),
        (
            K::RenewalHeld {
                account: WORK,
                until: at("2026-11-28T09:35:00Z"),
            },
            r#""type":"login.renewal_held","account":1795858200001,"until":"2026-11-28T09:35:00.000Z"}"#,
        ),
        (
            K::LoginLapsing {
                account: WORK,
                lapses_at: at("2026-12-01T09:30:00Z"),
            },
            r#""type":"login.lapsing","account":1795858200001,"lapses_at":"2026-12-01T09:30:00.000Z"}"#,
        ),
        (
            K::SignInStarted { sign_in: 7 },
            r#""type":"sign_in.started","sign_in":7}"#,
        ),
        (
            K::SignInEnded {
                sign_in: 7,
                outcome: SignInEnd::SignedIn,
            },
            r#""type":"sign_in.ended","sign_in":7,"outcome":"signed_in"}"#,
        ),
        (
            K::ModelDenied {
                account: WORK,
                model: "gpt-5.4".into(),
                until: at("2026-11-28T09:35:00Z"),
                count: 1,
            },
            r#""type":"account.model_denied","account":1795858200001,"model":"gpt-5.4","until":"2026-11-28T09:35:00.000Z","count":1}"#,
        ),
        (
            K::ModelDenialCleared {
                account: WORK,
                model: "gpt-5.4".into(),
            },
            r#""type":"account.model_denial_cleared","account":1795858200001,"model":"gpt-5.4"}"#,
        ),
        (
            K::ModelDenialsCleared { account: WORK },
            r#""type":"account.model_denials_cleared","account":1795858200001}"#,
        ),
        (
            K::RequestStarted {
                flight_id: 9,
                provider: Provider::Codex,
                account: WORK,
                session: Some(SESSION.into()),
                model: Some("gpt-5.4".into()),
                effort: Some("high".into()),
                method: Some("POST".into()),
                path: Some("/responses".into()),
                pinned: false,
            },
            r#""type":"request.started","flight_id":9,"provider":"codex","account":1795858200001,"session":"a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c","model":"gpt-5.4","effort":"high","method":"POST","path":"/responses","pinned":false}"#,
        ),
        (
            K::RequestFinished {
                flight_id: 9,
                provider: Provider::Codex,
                account: Some(WORK),
                session: Some(SESSION.into()),
                model: Some("gpt-5.4".into()),
                effort: Some("high".into()),
                method: Some("POST".into()),
                path: Some("/responses".into()),
                pinned: false,
                status: 200,
                error_type: None,
                tokens: tug_protocol::Tokens {
                    input: 100,
                    output: 50,
                    cache_read: 20,
                    cache_creation: 0,
                },
                duration_ms: 420,
            },
            r#""type":"request.finished","flight_id":9,"provider":"codex","account":1795858200001,"session":"a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c","model":"gpt-5.4","effort":"high","method":"POST","path":"/responses","pinned":false,"status":200,"error_type":null,"tokens":{"input":100,"output":50,"cache_read":20,"cache_creation":0},"duration_ms":420}"#,
        ),
        (
            K::ExtraUsageEntered {
                account: WORK,
                tier: tug_protocol::FallbackTier::Paid,
                hop: false,
                model: Some("claude-opus-4-6".into()),
            },
            r#""type":"pool.extra_usage_entered","account":1795858200001,"tier":"paid","hop":false,"model":"claude-opus-4-6"}"#,
        ),
        (
            K::ExtraUsageLeft {
                account: WORK,
                tier: tug_protocol::FallbackTier::Paid,
                model: None,
            },
            r#""type":"pool.extra_usage_left","account":1795858200001,"tier":"paid","model":null}"#,
        ),
        (
            K::ServerDraining { in_flight: 3 },
            r#""type":"server.draining","in_flight":3}"#,
        ),
        (K::ServerDrainLifted, r#""type":"server.drain_lifted"}"#),
    ]
}

pub fn shapes() {
    let mut types = BTreeSet::new();
    for (kind, rest) in table() {
        line(&event(kind), &format!("{HEAD}{rest}"));
        let (word, _) = rest
            .trim_start_matches(r#""type":""#)
            .split_once('"')
            .unwrap();
        types.insert(word);
    }
    // Every type in the table (41 + 5 + 2 B + 1 + 2), each once.
    assert_eq!(types.len(), 51, "{types:?}");
}

#[test]
fn an_event_type_this_side_does_not_know_reads_as_unknown() {
    // A newer server's event, with fields this side has never seen. Its ID
    // and time still read, so a consumer still knows where it stands.
    let newer: Event = serde_json::from_str(
        r#"{"id":"7f3a09c2:4814","at":"2026-11-28T09:30:00.000Z","type":"rule.matched","rule":4,"account":1795858200001}"#,
    )
    .unwrap();
    assert_eq!(
        newer,
        Event {
            id: "7f3a09c2:4814".into(),
            at: at("2026-11-28T09:30:00Z"),
            kind: EventKind::Unknown,
        }
    );
    let bare: Event = serde_json::from_str(
        r#"{"id":"7f3a09c2:4815","at":"2026-11-28T09:30:00.000Z","type":"server.paused"}"#,
    )
    .unwrap();
    assert_eq!(bare.kind, EventKind::Unknown);
    assert_eq!(bare.id.as_str(), "7f3a09c2:4815");
    // A type this side knows still reads as itself.
    let known: Event = serde_json::from_str(&format!(
        r#"{HEAD}"type":"account.added","account":1795858200001}}"#
    ))
    .unwrap();
    assert_eq!(known.kind, EventKind::Added { account: WORK });
}

pub fn replies() -> Vec<Reply> {
    table()
        .into_iter()
        .map(|(kind, _)| reply("event", &event(kind)))
        .collect()
}
