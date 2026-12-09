//! Proxy integration tests for routing rules: model hold enforcement (main vs
//! subagent under `only`, and main, subagent, and advisor under `never`),
//! exclusive vs overflow reservation under live streaming, `on_unavailable =
//! wait` waking early when a blocking rule ends, and `output_config.effort`
//! plus cache-token event recording.

use std::time::Duration;

use http::StatusCode;
use tug_core::{
    AccountChoice, AccountId, Event, LaunchRuleEnd, ModelChoice, ModelPattern, NewRule,
    OnUnavailable, Reservation, ReserveOthers, RuleScope, SessionId, When,
};
use tug_testkit::{AGENT_HEADER, Reply, Rule, SESSION_HEADER};

use crate::bench::{PATIENCE, Setup, sse};

fn session(s: &str) -> SessionId {
    SessionId::try_from(s).unwrap()
}

fn pat(s: &str) -> ModelPattern {
    ModelPattern::new(s).unwrap()
}

fn ok_stream_reply() -> Reply {
    Reply::Frames {
        frames: vec![
            sse(
                "message_start",
                r#"{"type":"message_start","message":{"id":"msg_s2","usage":{"input_tokens":120,"cache_read_input_tokens":500,"cache_creation_input_tokens":40,"output_tokens":1}}}"#,
            ),
            sse(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":80}}"#,
            ),
            sse("message_stop", r#"{"type":"message_stop"}"#),
        ],
        content_type: true,
    }
}

fn script_ok(fake: &tug_testkit::FakeAnthropic) {
    for _ in 0..10 {
        fake.script(Rule::next(ok_stream_reply()));
    }
}

/// Model hold `only` refuses non-matching main-task requests (`400`) while
/// allowing subagent requests (carrying the subagent header), and `never`
/// refuses main, subagent, and advisor requests (`400`).
#[tokio::test]
async fn model_hold_only_permits_subagent_while_never_blocks_all_roles_and_advisor() {
    let bench = Setup::new(&["a"]).pool("hold_seconds = 10").start().await;
    script_ok(&bench.fake);

    // Hold session `s-only` to Fable models only (`e1`, `e7`).
    bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("s-only")),
            when: When::default(),
            accounts: None,
            model: Some(ModelChoice::Only(vec![pat("*fable*")])),
            reserve: None,
            on_unavailable: None,
            ends: LaunchRuleEnd::Cleared,
        })
        .await
        .unwrap();

    // Main-task Opus request is refused with 400 invalid_request_error.
    let main_opus = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "s-only")],
            r#"{"model":"claude-opus-5-5","max_tokens":1,"messages":[]}"#,
        )
        .await;
    assert_eq!(main_opus.status, StatusCode::BAD_REQUEST);
    let body = String::from_utf8_lossy(&main_opus.body);
    assert!(body.contains("invalid_request_error"), "{body}");

    // Subagent Opus request is allowed (`e7`).
    let sub_opus = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "s-only"), (AGENT_HEADER, "agent-1")],
            r#"{"model":"claude-opus-5-5","max_tokens":1,"messages":[]}"#,
        )
        .await;
    assert_eq!(sub_opus.status, StatusCode::OK);

    // `never` rule blocks main, subagent, and advisor (`e2`).
    bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("s-never")),
            when: When::default(),
            accounts: None,
            model: Some(ModelChoice::Never(vec![pat("*opus*")])),
            reserve: None,
            on_unavailable: None,
            ends: LaunchRuleEnd::Cleared,
        })
        .await
        .unwrap();

    let sub_blocked = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "s-never"), (AGENT_HEADER, "agent-2")],
            r#"{"model":"claude-opus-5-5","max_tokens":1,"messages":[]}"#,
        )
        .await;
    assert_eq!(sub_blocked.status, StatusCode::BAD_REQUEST);

    let advisor_blocked = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "s-never")],
            r#"{"model":"claude-fable-5-5","tools":[{"type":"advisor_20260301","name":"advisor","model":"claude-opus-5-5"}],"messages":[]}"#,
        )
        .await;
    assert_eq!(advisor_blocked.status, StatusCode::BAD_REQUEST);
}

/// Exclusive reservation serves the holder's Fable requests and immediately
/// refuses an outsider's Fable with `429` (no `Retry-After`), while overflow
/// lets an outsider onto the reserved account when no other account is free.
#[tokio::test]
async fn exclusive_and_overflow_reservations_enforce_under_live_proxy() {
    let bench = Setup::new(&["a"]).pool("hold_seconds = 10").start().await;
    script_ok(&bench.fake);

    // Account 1 exclusively reserved for holder's Fable (`c1`).
    let added = bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("holder")),
            when: When::default(),
            accounts: None,
            model: None,
            reserve: Some(Reservation {
                account: AccountId::from(1),
                models: vec![pat("*fable*")],
                others: ReserveOthers::Never,
                permanent: false,
            }),
            on_unavailable: None,
            ends: LaunchRuleEnd::Cleared,
        })
        .await
        .unwrap();

    let holder_fable = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "holder")],
            r#"{"model":"claude-fable-5-5","stream":true,"messages":[]}"#,
        )
        .await;
    assert_eq!(holder_fable.status, StatusCode::OK);

    // Outsider's Opus is unaffected; outsider's Fable is refused 429 with no Retry-After.
    let outsider_opus = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "outsider")],
            r#"{"model":"claude-opus-5-5","stream":true,"messages":[]}"#,
        )
        .await;
    assert_eq!(outsider_opus.status, StatusCode::OK);

    let outsider_fable = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "outsider")],
            r#"{"model":"claude-fable-5-5","stream":true,"messages":[]}"#,
        )
        .await;
    assert_eq!(outsider_fable.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!outsider_fable.headers.contains_key("retry-after"));

    // Replace with overflow reservation: outsider's Fable now succeeds on account 1.
    bench.core.remove_rule(added.rule.id).await.unwrap();
    bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("holder")),
            when: When::default(),
            accounts: None,
            model: None,
            reserve: Some(Reservation {
                account: AccountId::from(1),
                models: vec![pat("*fable*")],
                others: ReserveOthers::Overflow,
                permanent: false,
            }),
            on_unavailable: None,
            ends: LaunchRuleEnd::Cleared,
        })
        .await
        .unwrap();

    let overflow_fable = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "outsider")],
            r#"{"model":"claude-fable-5-5","stream":true,"messages":[]}"#,
        )
        .await;
    assert_eq!(overflow_fable.status, StatusCode::OK);
}

/// A pin with `on_unavailable = wait` blocked by another holder's time-limited
/// reservation wakes immediately when that reservation is removed.
#[tokio::test]
async fn on_unavailable_wait_wakes_immediately_when_blocking_rule_removed() {
    let bench = Setup::new(&["a"]).pool("hold_seconds = 10").start().await;
    script_ok(&bench.fake);

    // Holder reserves account 1 exclusively for 30s (`c6`).
    let res = bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("holder")),
            when: When::default(),
            accounts: None,
            model: None,
            reserve: Some(Reservation {
                account: AccountId::from(1),
                models: Vec::new(),
                others: ReserveOthers::Never,
                permanent: false,
            }),
            on_unavailable: None,
            ends: LaunchRuleEnd::For(Duration::from_secs(30)),
        })
        .await
        .unwrap();

    // Waiter has a soft pin + `on_unavailable = wait` on account 1.
    bench
        .core
        .add_rule(NewRule {
            scope: RuleScope::Session(session("waiter")),
            when: When::default(),
            accounts: Some(AccountChoice::Prefer(vec![AccountId::from(1)])),
            model: None,
            reserve: None,
            on_unavailable: Some(OnUnavailable::Wait),
            ends: LaunchRuleEnd::Cleared,
        })
        .await
        .unwrap();

    let core = bench.core.clone();
    let rule_id = res.rule.id.clone();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        core.remove_rule(rule_id).await.unwrap();
    });

    let answer = tokio::time::timeout(
        PATIENCE,
        bench.client.post(
            "/v1/messages",
            &[(SESSION_HEADER, "waiter")],
            r#"{"model":"claude-opus-5-5","stream":true,"messages":[]}"#,
        ),
    )
    .await
    .expect("waiter woke promptly when blocking rule was removed");
    releaser.await.unwrap();
    assert_eq!(answer.status, StatusCode::OK);
}

/// Reasoning effort (`output_config.effort`) and prompt-cache token counts
/// flow from the proxy request/reply into `Event::UsageRecorded`.
#[tokio::test]
async fn proxy_records_effort_and_cache_tokens_in_usage_event() {
    let bench = Setup::new(&["a"]).pool("hold_seconds = 10").start().await;
    script_ok(&bench.fake);
    let mut events = bench.events();

    let answer = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, "effort-s")],
            r#"{"model":"claude-opus-5-5","stream":true,"output_config":{"effort":"max"},"messages":[]}"#,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);

    let recorded = collect_usage_event(&mut events).await;
    assert_eq!(recorded.0.as_deref(), Some("max"));
    assert_eq!(recorded.1, (120, 80, 500, 40));
    assert!(recorded.2.is_some());
}

async fn collect_usage_event(
    events: &mut tokio::sync::broadcast::Receiver<std::sync::Arc<tug_core::Stamped>>,
) -> (Option<String>, (u64, u64, u64, u64), Option<u64>) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let stamped = events.recv().await.unwrap();
            if let Event::UsageRecorded {
                effort,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cost_micro,
                ..
            } = &stamped.event
            {
                return (
                    effort.as_ref().map(|e| e.as_str().to_owned()),
                    (
                        *input_tokens,
                        *output_tokens,
                        *cache_read_tokens,
                        *cache_write_tokens,
                    ),
                    *cost_micro,
                );
            }
        }
    })
    .await
    .expect("UsageRecorded event arrived")
}
