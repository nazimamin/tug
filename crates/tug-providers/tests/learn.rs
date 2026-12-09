//! End-to-end tests pairing `tug-providers` reply classification with
//! `tug-domain` learning across the four kinds of `429` responses and
//! Fable-only refusals from `fixtures/anthropic/`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::Value;
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, Admit, Answer, Attempt, Health, NewAccount,
    Next, Outcome, Plan, Pool, Provider, Request, Restored, Saved, Settings, Time, Verdict, admit,
    decide, learn,
};
use tug_providers::{ReplyTo, classify_reply, read_request, wants_body};

/// A day before the resets the fixtures state, at 1,800,000,000 seconds.
const NOW: Time = Time::from_millis(1_799_913_600_000);

fn pool() -> Pool {
    let accounts = ["a", "b"]
        .iter()
        .zip(1..)
        .map(|(name, id)| {
            let new = NewAccount::new(
                AccountId::from(id),
                Provider::Anthropic,
                AccountName::new(name).unwrap(),
                AccountSettings::default(),
                Plan::default(),
            );
            Account::restore(new, false, Saved::default())
        })
        .collect();
    let (pool, _) = Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(), Restored::default()],
        NOW,
    )
    .unwrap();
    pool
}

/// The request the core makes of a body that names `model_id`.
fn request(model_id: &str) -> Request {
    let body = serde_json::json!({ "model": model_id }).to_string();
    let facts = read_request(&HeaderMap::new(), body.as_bytes()).unwrap();
    Request {
        provider: Provider::Anthropic,
        model: facts.model().cloned(),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: tug_domain::Role::Main,
        completion: true,
    }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

/// Sends `request` once, gets a 429 with `pairs` and `body` back, and has
/// the pool learn it: the account it went to and the next step.
fn refused(
    pool: &mut Pool,
    request: &Request,
    pairs: &[(&str, &str)],
    body: &str,
) -> (AccountId, Next) {
    let mut attempt = Attempt::new(pool.settings());
    let (decision, _) = decide(pool, request, &mut attempt, NOW);
    let Answer::Serve(serve) = decision.answer else {
        panic!("an account serves");
    };
    let (Admit::Go(sent), _) = admit(pool, request, &mut attempt, serve.account, NOW) else {
        panic!("the slot is free");
    };
    let headers = headers(pairs);
    let status = StatusCode::TOO_MANY_REQUESTS;
    let held = wants_body(status, &headers).then_some(body.as_bytes());
    let to = ReplyTo::new(&Method::POST, &HeaderMap::new(), true);
    let head = classify_reply(status, &headers, held, to);
    let outcome = Outcome::Head { sent, head };
    let (next, _) = learn(pool, request, &mut attempt, outcome, NOW);
    (serve.account, next)
}

fn account(pool: &Pool, id: AccountId) -> &Account {
    pool.account(id).unwrap()
}

#[test]
fn a_fable_only_refusal_does_not_park_the_account() {
    // With fixtures/anthropic/quota-headers.json: the overall status says
    // rejected and both shared windows allowed. The account sets no rest, its
    // verdict is stored as allowed, and the Fable reading keeps Fable off it.
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/anthropic/quota-headers.json"
    ))
    .unwrap();
    let pairs: Vec<(String, String)> = fixture["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_owned(),
                pair[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let pairs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    let mut pool = pool();
    let (refusing, next) = refused(&mut pool, &request("claude-fable-5"), &pairs, "");
    assert_eq!(next, Next::Choose { after: None }, "sent elsewhere");
    let refusing = account(&pool, refusing);
    assert_eq!(
        *refusing.health(),
        Health::Ok,
        "no rest for a family's window"
    );
    let quota = refusing.quota();
    assert_eq!(
        quota.verdict().map(|seen| seen.value()),
        Some(Verdict::Allowed)
    );
    assert_eq!(
        quota.fable().reading().map(|seen| seen.value().value()),
        Some(1.01)
    );
}

#[test]
fn a_spent_shared_window_rests_the_account_for_its_retry_after() {
    // "a quota-rejection 429 rotates to the next account", and
    // fixtures/anthropic/refusals.json's "window spent".
    let mut pool = pool();
    let pairs = [
        ("content-type", "application/json"),
        ("retry-after", "3600"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-reset", "1800000000"),
        ("anthropic-ratelimit-unified-5h-utilization", "1"),
    ];
    let (refusing, next) = refused(&mut pool, &request("claude-opus-5"), &pairs, "");
    assert_eq!(next, Next::Choose { after: None });
    assert_eq!(
        *account(&pool, refusing).health(),
        Health::Resting {
            until: NOW + Duration::from_secs(3600),
            since: NOW
        }
    );
}

#[test]
fn a_per_minute_limit_pauses_the_account_and_detours_once() {
    // "one hop to an idle sibling on a 429": a 429 with `retry-after` and no
    // rejected window pauses the account, leaves its health alone, and sends
    // the request to the other account.
    let mut pool = pool();
    let pairs = [
        ("retry-after", "30"),
        ("anthropic-ratelimit-unified-status", "allowed"),
    ];
    let (limited, next) = refused(&mut pool, &request("claude-opus-5"), &pairs, "");
    assert_eq!(next, Next::Choose { after: None });
    let limited = account(&pool, limited);
    assert_eq!(*limited.health(), Health::Ok);
    assert_eq!(
        limited.pace().paused_until(),
        Some(NOW + Duration::from_secs(30))
    );
}

#[test]
fn a_429_marked_not_to_be_retried_is_relayed_and_teaches_nothing() {
    // "an explicit no-retry 429 relays untouched and does not pause unrelated
    // traffic": its incidental quota header is not stored.
    let mut pool = pool();
    let pairs = [
        ("x-should-retry", "false"),
        ("retry-after", "300"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.9"),
    ];
    let (refusing, next) = refused(&mut pool, &request("claude-opus-5"), &pairs, "");
    assert!(matches!(next, Next::Relay(_)), "{next:?}");
    let refusing = account(&pool, refusing);
    assert_eq!(refusing.quota().five_hour().reading(), None);
    assert_eq!(refusing.pace().paused_until(), None);
}

#[test]
fn a_bare_429_pauses_nothing() {
    // "a request-scoped 429 is never paused"; it goes around the account once.
    let mut pool = pool();
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#;
    let pairs = [("content-type", "application/json")];
    let (refusing, next) = refused(&mut pool, &request("claude-opus-5"), &pairs, body);
    assert_eq!(next, Next::Choose { after: None });
    assert_eq!(account(&pool, refusing).pace().paused_until(), None);
}
