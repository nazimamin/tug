//! Every answer the fake gave in the twelve runs the recorded table played,
//! read by the quota reader and the reply classifier, against what the recorded
//! table did next with that reply: served it, sent the request to another
//! account, sent it to the same account again, or answered the client.
//!
//! `fixtures/runs/*.json` records, for each call, the status, the
//! `retry-after` and the quota headers the fake sent, with resets as seconds
//! from the run's start (`tests/src/fixture.rs`). It records no body, so a
//! 403 reads as a plain 403 here, and no other header. Calls to the token
//! endpoint are a token refresh's replies, which `read_token_reply` reads,
//! and are skipped.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::path::PathBuf;

use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::Value;
use tug_domain::{
    AccountName, Denial, Exhausted, ExhaustedCode, Head, Named, RateLimit, Readings,
    RefusedAccount, RefusedHow, Reply, Time, Verdict,
};
use tug_providers::{ReplyTo, classify_reply, read_quota, render};

/// The moment the walk takes as each run's start, in epoch seconds.
const BASE: i64 = 1_800_000_000;

/// What the recorded table did with one reply.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Did {
    /// The client got this reply, and it was a success.
    Served,
    /// The client got an answer with this status and, when its body had
    /// one, this `error.details.error_code`.
    Answered(u16, Option<String>),
    /// The request went to another account.
    Other,
    /// The request went to the same account again.
    Same,
}

fn runs() -> Vec<(String, Value)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/runs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).unwrap();
            (name, serde_json::from_str(&text).unwrap())
        })
        .collect()
}

/// The headers the fake sent with `answer`.
fn headers(answer: &Value) -> HeaderMap {
    let mut map = HeaderMap::new();
    let mut put = |name: String, value: String| {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(&value).unwrap(),
        );
    };
    for window in answer["windows"].as_array().into_iter().flatten() {
        let prefix = format!(
            "anthropic-ratelimit-unified-{}",
            window["window"].as_str().unwrap()
        );
        put(
            format!("{prefix}-status"),
            window["status"].as_str().unwrap().to_owned(),
        );
        if let Some(used) = window["utilization"].as_f64() {
            put(format!("{prefix}-utilization"), used.to_string());
        }
        if let Some(reset) = window["resets_in"].as_i64() {
            put(format!("{prefix}-reset"), (BASE + reset).to_string());
        }
    }
    if let Some(overall) = answer["overall"].as_str() {
        put(
            "anthropic-ratelimit-unified-status".to_owned(),
            overall.to_owned(),
        );
    }
    if let Some(wait) = answer["retry_after"].as_u64() {
        put("retry-after".to_owned(), wait.to_string());
    }
    map
}

/// What the recorded table did after call `at` of `request`.
fn did(request: &Value, at: usize) -> Did {
    let calls = request["calls"].as_array().unwrap();
    let call = &calls[at];
    let later = calls
        .iter()
        .skip(at + 1)
        .find(|later| later["endpoint"] == "messages");
    match later {
        Some(later) if later["account"] == call["account"] => Did::Same,
        Some(_) => Did::Other,
        None => {
            let status = u16::try_from(request["status"].as_u64().unwrap()).unwrap();
            let code = request["error"]["details"]["error_code"]
                .as_str()
                .map(str::to_owned);
            if (200..300).contains(&status) && Some(u64::from(status)) == call["status"].as_u64() {
                Did::Served
            } else {
                Did::Answered(status, code)
            }
        }
    }
}

/// Whether the recorded table doing `did` with a reply is consistent with
/// `head`.
fn consistent(head: &Head, did: &Did) -> bool {
    match head {
        Head::Answered { status, .. } => answered(*status, did),
        Head::RateLimited(limit) => limited(limit, did),
        // A forced refresh sends it to the same account; a second 401 skips
        // it. The client never gets a 401.
        Head::Unauthorized { .. } => {
            matches!(did, Did::Same | Did::Other | Did::Answered(502 | 503, _))
        }
        // Never a 403 to the client: another account, or the pool's 502.
        Head::Forbidden { .. } | Head::AccountRefused { .. } => {
            matches!(did, Did::Other | Did::Answered(502, _))
        }
        Head::CreditsRequired { .. }
        | Head::ModelUnsupported { .. }
        | Head::BillingRefused
        | Head::StreamFailed { .. }
        | Head::TransportFailed { .. }
        | Head::RoutingFailed => false,
    }
}

/// A success is served. A 5xx may detour around the account once. Any other
/// status reaches the client as it came.
fn answered(status: u16, did: &Did) -> bool {
    match did {
        Did::Served => status < 300,
        Did::Answered(answered, _) => *answered == status && status >= 300,
        Did::Other => status >= 500,
        Did::Same => false,
    }
}

/// A 429 that refused a window or may be retried is resent or ends in the
/// pool's 429. One marked not to be retried reaches the client.
fn limited(limit: &RateLimit, did: &Did) -> bool {
    let resent = match limit {
        RateLimit::Limited { .. } | RateLimit::Bare { .. } => true,
        RateLimit::NotRetryable => false,
    };
    match did {
        Did::Answered(status, _) => *status == 429,
        Did::Other | Did::Same => resent,
        Did::Served => false,
    }
}

/// Each window the answer names reads back as the fake stated it.
fn check_readings(answer: &Value, readings: &Readings, place: &str) {
    for window in answer["windows"].as_array().into_iter().flatten() {
        let stated = match window["window"].as_str().unwrap() {
            "5h" => readings.five_hour,
            "7d" => readings.weekly,
            "7d_oi" => readings.fable,
            other => panic!("{place}: window {other}"),
        };
        assert_eq!(
            stated.used.map(tug_domain::Used::value),
            window["utilization"].as_f64(),
            "{place}"
        );
        let reset = window["resets_in"]
            .as_i64()
            .map(|reset| Time::from_millis((BASE + reset) * 1000));
        assert_eq!(stated.resets_at, reset, "{place}");
        assert_eq!(
            stated.rejected,
            Some(window["status"] == "rejected"),
            "{place}"
        );
    }
    let verdict = answer["overall"].as_str().map(|overall| match overall {
        "allowed" => Verdict::Allowed,
        "rejected" => Verdict::Rejected,
        other => panic!("{place}: overall {other}"),
    });
    assert_eq!(readings.verdict, verdict, "{place}");
}

/// What the walk counted: the answers classified, the token endpoint's skipped,
/// and each status with what the recorded table did after it.
#[derive(Debug, Default)]
struct Walk {
    classified: usize,
    skipped: usize,
    kinds: std::collections::BTreeSet<String>,
}

impl Walk {
    /// Classifies each answer of one request's `line` and checks it against
    /// what the recorded table did next.
    fn line(&mut self, place: &str, line: &Value) {
        let Some(request) = line["row"].get("request") else {
            return;
        };
        let calls = request["calls"].as_array().unwrap();
        let answers = line["answers"].as_array().unwrap();
        assert_eq!(calls.len(), answers.len(), "{place}");
        let to = ReplyTo::new(&Method::POST, &HeaderMap::new(), true);
        for (at, (call, answer)) in calls.iter().zip(answers).enumerate() {
            if call["endpoint"] != "messages" {
                self.skipped += 1;
                continue;
            }
            let place = format!("{place} request {} call {at}", request["number"]);
            let status = u16::try_from(answer["status"].as_u64().unwrap()).unwrap();
            let headers = headers(answer);
            let head = classify_reply(StatusCode::from_u16(status).unwrap(), &headers, None, to);
            check_readings(answer, &read_quota(&headers), &place);
            let did = did(request, at);
            assert!(consistent(&head, &did), "{place}: {head:?} then {did:?}");
            self.kinds.insert(format!("{status} {did:?}"));
            self.classified += 1;
        }
    }
}

#[test]
fn every_recorded_answer_is_classified_consistently_with_next_call() {
    let mut walk = Walk::default();
    for (run, fixture) in runs() {
        for part in fixture["parts"].as_array().unwrap() {
            let place = format!("{run} part {}", part["label"]);
            for line in part["lines"].as_array().unwrap() {
                walk.line(&place, line);
            }
        }
    }
    // Twelve runs: 95 answers of the messages endpoint, and the three of the
    // token endpoint in run 8. Every kind of answer they hold is here.
    assert_eq!((walk.classified, walk.skipped), (95, 3));
    let missing: Vec<&str> = [
        "200 Served",
        "429 Other",
        "429 Same",
        "429 Answered(429, None)",
        "429 Answered(429, Some(\"pool_exhausted\"))",
        "401 Same",
        "401 Other",
        "403 Other",
        "403 Answered(502, None)",
        "404 Answered(404, Some(\"thread_not_found\"))",
    ]
    .into_iter()
    .filter(|kind| !walk.kinds.contains(*kind))
    .collect();
    assert!(missing.is_empty(), "{missing:?} not among {:?}", walk.kinds);
}

/// The line of `run`'s part `label` whose request has `number`.
fn line(run: &str, label: &str, number: u64) -> Value {
    let (_, fixture) = runs().into_iter().find(|(name, _)| name == run).unwrap();
    let part = fixture["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["label"] == label)
        .unwrap()
        .clone();
    part["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["row"]["request"]["number"] == number)
        .unwrap()
        .clone()
}

/// The client's error as the harness records it (`tests/src/table.rs`): the
/// body's `error.type`, and `error.details` without `retry_after_seconds`,
/// with `resets_at` as seconds from the start.
fn recorded(reply: &Reply) -> Value {
    let own = render(reply).unwrap();
    let body: Value = serde_json::from_slice(own.body()).unwrap();
    let mut details = body["error"]["details"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    details.remove("retry_after_seconds");
    if let Some(at) = details.remove("resets_at") {
        let seconds = at.as_str().map(|at| iso_seconds(at) - BASE);
        details.insert("resets_in".to_owned(), seconds.into());
    }
    serde_json::json!({ "kind": body["error"]["type"], "details": details })
}

/// The epoch seconds of `2027-01-15T09:00:00.000Z`, as the harness reads a
/// date.
fn iso_seconds(date: &str) -> i64 {
    let field = |range: std::ops::Range<usize>| date[range].parse::<i64>().unwrap();
    let (year, month, day) = (field(0..4), field(5..7), field(8..10));
    let (hour, minute, second) = (field(11..13), field(14..16), field(17..19));
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    ((days * 24 + hour) * 60 + minute) * 60 + second
}

#[test]
fn the_pools_answers_in_the_runs_match_the_recorded_bodies() {
    // Run 7: every account spent and the hold used up, so the pool's 429
    // with the reset an hour away.
    let spent = line("run-07-every-account-spent", "hold-runs-out", 1);
    let exhausted = Reply::Exhausted(Exhausted {
        model: tug_domain::ModelId::new("claude-opus-5"),
        code: ExhaustedCode::PoolExhausted,
        retry_after: 3600,
        resets_at: Some(Time::from_millis((BASE + 3600) * 1000)),
        eligible: 2,
        disabled: 0,
        cordoned: 0,
        need_login: Named::default(),
        refused: Named::default(),
        routing_down: Named::default(),
    });
    assert_eq!(recorded(&exhausted), spent["row"]["request"]["error"]);

    // Run 3: both accounts at a per-minute limit with a five-minute wait,
    // which is too long to absorb, so the 429 goes to the client.
    let limited = line("run-03-per-minute-limit", "fleet-wide-limit", 1);
    let reply = Reply::RateLimited { retry_after: 300 };
    assert_eq!(recorded(&reply), limited["row"]["request"]["error"]);
    assert_eq!(render(&reply).unwrap().headers()["retry-after"], "300");

    // Run 8: both accounts answered a plain 403, so the pool's 502.
    let refused = line("run-08-token-refresh", "403", 2);
    let accounts = ["b", "a"]
        .map(|name| RefusedAccount {
            name: AccountName::new(name).unwrap(),
            how: RefusedHow::Status403,
            refused: None,
            renewal: None,
        })
        .to_vec();
    let reply = Reply::Refused { accounts };
    assert_eq!(recorded(&reply), refused["row"]["request"]["error"]);
    let to = ReplyTo::new(&Method::POST, &HeaderMap::new(), true);
    for answer in refused["answers"].as_array().unwrap() {
        let head = classify_reply(StatusCode::FORBIDDEN, &headers(answer), None, to);
        assert!(matches!(
            head,
            Head::Forbidden {
                denial: Denial::Plain,
                ..
            }
        ));
    }
}
