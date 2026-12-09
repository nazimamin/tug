//! The classification of a reply's head, from the fixtures of
//! `fixtures/anthropic/` and the proxy's own test cases. Each reply goes
//! through [`wants_body`] first, as the proxy sends it, so a body the proxy
//! would not hold is not passed.

use http::HeaderName;
use serde_json::Value;
use tug_domain::{
    AccountRefusal, CreditsReason, Family, Link, Readings, RefusalCode, Text, Used, Verdict,
};

use super::*;

/// A fixture of `fixtures/anthropic/`.
fn fixture(file: &str) -> Value {
    let path = format!(
        "{}/../../fixtures/anthropic/{file}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The entry named `name` of a fixture's list `list`.
fn entry(fixture: &Value, list: &str, name: &str) -> Value {
    fixture[list]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no entry {name}"))
        .clone()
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

/// The head of a reply with `status`, `headers` and `body`, the body passed
/// only when the proxy would hold it.
fn classify(status: u16, headers: &HeaderMap, body: &str, to: ReplyTo) -> Head {
    let status = StatusCode::from_u16(status).unwrap();
    let held = wants_body(status, headers).then_some(body.as_bytes());
    classify_reply(status, headers, held, to)
}

/// The headers of a fixture's entry.
fn entry_headers(entry: &Value) -> HeaderMap {
    let mut map = HeaderMap::new();
    for pair in entry["headers"].as_array().unwrap() {
        map.append(
            HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap(),
            HeaderValue::from_str(pair[1].as_str().unwrap()).unwrap(),
        );
    }
    map
}

/// The head of a fixture's entry.
fn classify_entry(entry: &Value, to: ReplyTo) -> Head {
    let status = u16::try_from(entry["status"].as_u64().unwrap()).unwrap();
    classify(
        status,
        &entry_headers(entry),
        entry["body"].as_str().unwrap(),
        to,
    )
}

/// A reply to a POST on an account with a refresh token.
fn post() -> ReplyTo {
    ReplyTo::new(&Method::POST, &HeaderMap::new(), true)
}

/// A reply to a GET whose client sent its own bearer token.
fn client_get() -> ReplyTo {
    let client = headers(&[("authorization", "Bearer the-clients-own")]);
    ReplyTo::new(&Method::GET, &client, true)
}

fn limit(head: Head) -> RateLimit {
    let Head::RateLimited(limit) = &head else {
        panic!("not a 429: {head:?}");
    };
    limit.clone()
}

/// The `retry-after` of a 429 that is the account's limit, `None` for any
/// other kind.
fn retry_after(limit: &RateLimit) -> Option<i64> {
    match limit {
        RateLimit::Limited { retry_after, .. } => *retry_after,
        RateLimit::NotRetryable | RateLimit::Bare { .. } => None,
    }
}

/// The message of a bare 429, `None` for any other kind.
fn bare_message(limit: &RateLimit) -> Option<Text> {
    match limit {
        RateLimit::Bare { message } => message.clone(),
        RateLimit::Limited { .. } | RateLimit::NotRetryable => None,
    }
}

fn denial(head: Head) -> Denial {
    let Head::Forbidden { denial, .. } = &head else {
        panic!("not a 403: {head:?}");
    };
    denial.clone()
}

fn refusal(head: Head) -> AccountRefusal {
    if let Head::AccountRefused { refusal, .. } = &head {
        return refusal.clone();
    }
    let Head::Forbidden {
        denial: Denial::Account(refusal),
        ..
    } = &head
    else {
        panic!("not a refusal of the account: {head:?}");
    };
    refusal.clone()
}

/// The cases of `cases` whose head is not the one they name, with the head
/// they got.
fn wrong<T: PartialEq + Clone>(cases: &[(&str, T)], got: impl Fn(&str) -> T) -> Vec<(String, T)> {
    cases
        .iter()
        .filter(|(name, want)| got(name) != *want)
        .map(|(name, _)| ((*name).to_owned(), got(name)))
        .collect()
}

#[test]
fn the_four_kinds_of_429_are_told_apart() {
    // fixtures/anthropic/refusals.json: a spent window, a per-minute limit, one
    // marked not to be retried and one with no header. `retry-after` is `None`
    // when absent, not 60: `learn` puts the default in. A `retry-after` alone
    // makes a 429 the account's.
    let refusals = fixture("refusals.json");
    let kind = |name: &str| match limit(classify_entry(&entry(&refusals, "refusals", name), post()))
    {
        RateLimit::Limited {
            readings,
            retry_after,
        } => ("limited", readings.five_hour.rejected, retry_after, None),
        RateLimit::NotRetryable => ("not retryable", None, None, None),
        RateLimit::Bare { message } => ("bare", None, None, message),
    };
    let cases = [
        ("window spent", ("limited", Some(true), Some(3600), None)),
        ("per-minute limit", ("limited", None, Some(1), None)),
        ("not retryable", ("not retryable", None, None, None)),
        ("headerless", ("bare", None, None, Text::new("Error"))),
    ];
    let wrong = wrong(&cases, kind);
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_fable_only_refusal_names_the_fable_window_alone() {
    // fixtures/anthropic/quota-headers.json: the overall status says rejected
    // while both shared windows say allowed. `learn` rests nothing and stores
    // the verdict as allowed, while the classifier preserves the raw statuses.
    let quota = fixture("quota-headers.json");
    let head = classify_entry(
        &serde_json::json!({ "status": 429, "headers": quota["headers"], "body": "" }),
        post(),
    );
    let RateLimit::Limited { readings, .. } = limit(head) else {
        panic!("not the account's limit");
    };
    let statuses = [readings.five_hour, readings.weekly, readings.fable].map(|w| w.rejected);
    assert_eq!(statuses, [Some(false), Some(false), Some(true)]);
    assert_eq!(readings.verdict, Some(Verdict::Rejected));
}

#[test]
fn the_replies_that_refuse_nothing_are_answered_or_unauthorized() {
    // fixtures/anthropic/refusals.json.
    let refusals = fixture("refusals.json");
    let answered = |status| Head::Answered {
        status,
        readings: Readings::default(),
    };
    let unauthorized = Head::Unauthorized {
        readings: Readings::default(),
        renewable: true,
    };
    let cases = [
        ("overloaded", answered(529)),
        ("server error", answered(500)),
        ("unknown path", answered(404)),
        ("thread not found", answered(404)),
        ("unknown token", unauthorized.clone()),
        ("revoked token", unauthorized),
    ];
    let wrong = wrong(&cases, |name| {
        classify_entry(&entry(&refusals, "refusals", name), post())
    });
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_403_is_plain_or_names_its_denial() {
    // fixtures/anthropic/refusals.json: a POST never falls back to the
    // client's credential.
    let refusals = fixture("refusals.json");
    let entitlement =
        Text::new("OAuth authentication is currently not allowed for this organization.");
    let cases = [
        ("not allowed", Denial::Plain),
        (
            "entitlement denied",
            Denial::Entitlement {
                detail: entitlement,
            },
        ),
        (
            "scope insufficient",
            Denial::Scope {
                client_credential: false,
            },
        ),
    ];
    let wrong = wrong(&cases, |name| {
        denial(classify_entry(&entry(&refusals, "refusals", name), post()))
    });
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_refusal_of_the_account_names_its_code_its_link_and_where_to_verify() {
    // fixtures/anthropic/refusals.json: a 400 refuses the account directly,
    // while a 403 reports it as a denial and may include a verification link.
    let refusals = fixture("refusals.json");
    let read = |name: &str| {
        let head = classify_entry(&entry(&refusals, "refusals", name), post());
        let on_400 = matches!(head, Head::AccountRefused { .. });
        let refusal = refusal(head);
        let link = refusal.link().map(Link::to_string);
        let verify_at = refusal.verify_at().map(Link::to_string);
        (refusal.code(), link, verify_at, on_400)
    };
    let portal = "https://portal.anthropic.com/verify?org=test-org".to_owned();
    let appeal = "https://claude.ai/restricted".to_owned();
    let network = "https://platform.claude.com/settings/network".to_owned();
    let verify = "https://claude.ai/settings/verify".to_owned();
    use RefusalCode::*;
    let cases = [
        (
            "verification hold",
            (VerificationRequired, None, Some(portal), false),
        ),
        (
            "verification required",
            (VerificationRequired, Some(verify), None, false),
        ),
        (
            "account on hold",
            (AccountOnHold, Some(appeal), None, false),
        ),
        (
            "organization on hold",
            (OrganizationOnHold, None, None, false),
        ),
        (
            "organization disabled",
            (OrganizationDisabled, None, None, true),
        ),
        (
            "restricted regime endpoint",
            (RestrictedRegimeEndpoint, None, None, false),
        ),
        (
            "ip not in allowed range",
            (IpNotInAllowedRange, Some(network), None, false),
        ),
        (
            "organization disabled without a code",
            (OrganizationDisabled, None, None, true),
        ),
        (
            "verification required without a code",
            (VerificationRequired, None, None, true),
        ),
    ];
    let wrong = wrong(&cases, read);
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_scope_denial_on_a_get_with_the_clients_bearer_may_go_on_that_bearer() {
    // GET only, and only with the client's own `Bearer` token.
    let refusals = fixture("refusals.json");
    let scope = entry(&refusals, "refusals", "scope insufficient");
    assert_eq!(
        denial(classify_entry(&scope, client_get())),
        Denial::Scope {
            client_credential: true
        }
    );
    for (method, authorization) in [
        (Method::POST, Some("Bearer x")),
        (Method::GET, None),
        (Method::GET, Some("Basic x")),
        (Method::GET, Some("Bearer ")),
        (Method::GET, Some("Bearer  x")),
    ] {
        let client =
            authorization.map_or_else(HeaderMap::new, |value| headers(&[("authorization", value)]));
        let to = ReplyTo::new(&method, &client, true);
        assert_eq!(
            denial(classify_entry(&scope, to)),
            Denial::Scope {
                client_credential: false
            },
            "{method} {authorization:?}"
        );
    }
    let lower = headers(&[("authorization", "bearer x")]);
    assert_eq!(
        denial(classify_entry(
            &scope,
            ReplyTo::new(&Method::GET, &lower, false)
        )),
        Denial::Scope {
            client_credential: true
        },
        "the scheme is matched in any case"
    );
}

#[test]
fn credits_billing_and_the_status_are_read_in_precedence_order() {
    // fixtures/anthropic/credits-and-billing.json: credits take precedence
    // over `x-should-retry: false` and billing. A rejected window keeps a 429
    // on the quota path, and rate-limit headers prevent a 429 from being bare.
    let replies = fixture("credits-and-billing.json");
    let named = |name: &str| entry(&replies, "replies", name);
    let fable = crate::model::model("claude-fable-5-2");
    assert_eq!(
        fable.as_ref().map(tug_domain::Model::family),
        Some(Family::Fable)
    );
    let detail = Text::new("Usage credits are required for this model.").unwrap();
    let family = |forbidden, reason| Head::CreditsRequired {
        forbidden,
        scope: CreditsScope::Family {
            model: fable.clone(),
            reason,
            detail: detail.clone(),
        },
    };
    let request = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Request,
    };
    // It says `x-should-retry: false`, and a refused window keeps it the
    // account's limit all the same.
    let limited = |name: &str, retry_after| {
        Head::RateLimited(RateLimit::Limited {
            readings: read_quota(&entry_headers(&named(name))),
            retry_after,
        })
    };
    let cases = [
        (
            "family not in plan",
            family(false, CreditsReason::NotInPlan),
        ),
        (
            "family allowance spent",
            family(false, CreditsReason::AllowanceSpent),
        ),
        (
            "family not in plan, as a 403",
            family(true, CreditsReason::NotInPlan),
        ),
        ("fast mode with the code", request.clone()),
        ("the exact sentence without the code", request.clone()),
        ("another sentence without a model", request),
        // No window refused: `x-should-retry: false` makes it the request's.
        (
            "fast mode without the code",
            Head::RateLimited(RateLimit::NotRetryable),
        ),
        (
            "credits beat billing and a rejected window on a 402",
            family(false, CreditsReason::NotInPlan),
        ),
        (
            "credits on a 429 with a rejected weekly window",
            limited("credits on a 429 with a rejected weekly window", Some(300)),
        ),
        ("billing refused", Head::BillingRefused),
        ("credit balance too low", Head::BillingRefused),
        (
            "an unrelated 400",
            Head::Answered {
                status: 400,
                readings: Readings::default(),
            },
        ),
    ];
    let wrong = wrong(&cases, |name| classify_entry(&named(name), post()));
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn an_option_refused_on_a_403_takes_the_403s_path() {
    // A 403 option refusal stays on the 403 path rather than relaying raw.
    let replies = fixture("credits-and-billing.json");
    let mut fast = entry(&replies, "replies", "fast mode with the code");
    fast["status"] = 403.into();
    assert_eq!(denial(classify_entry(&fast, post())), Denial::Plain);
}

#[test]
fn only_a_json_body_is_read_for_credits_billing_and_a_400_refusal() {
    // Non-JSON 400/402 bodies are not inspected for credits, billing, or
    // account refusals.
    let replies = fixture("credits-and-billing.json");
    let refusals = fixture("refusals.json");
    let retyped = |mut entry: Value, kind: &str| {
        entry["headers"] = serde_json::json!([["content-type", kind]]);
        entry
    };
    for kind in ["text/plain", "application/jsonx", ""] {
        let billing = retyped(entry(&replies, "replies", "billing refused"), kind);
        assert_eq!(
            classify_entry(&billing, post()),
            Head::Answered {
                status: 402,
                readings: Readings::default()
            },
            "{kind}"
        );
        let disabled = retyped(entry(&refusals, "refusals", "organization disabled"), kind);
        assert!(
            matches!(
                classify_entry(&disabled, post()),
                Head::Answered { status: 400, .. }
            ),
            "{kind}"
        );
        let credits = retyped(entry(&replies, "replies", "family not in plan"), kind);
        assert!(
            matches!(classify_entry(&credits, post()), Head::RateLimited(_)),
            "{kind}"
        );
    }
    let billing = retyped(
        entry(&replies, "replies", "billing refused"),
        "Application/JSON; charset=utf-8",
    );
    assert_eq!(classify_entry(&billing, post()), Head::BillingRefused);
    // A 403's body is read whatever its type.
    let entitlement = retyped(
        entry(&refusals, "refusals", "entitlement denied"),
        "text/html",
    );
    assert!(matches!(
        denial(classify_entry(&entitlement, post())),
        Denial::Entitlement { .. }
    ));
}

#[test]
fn a_body_that_was_not_held_classifies_nothing() {
    // "A non-JSON 403 and an oversized 403 body quarantine nothing"; an
    // unrelated 400 too long to hold is relayed unchanged.
    let json = headers(&[("content-type", "application/json")]);
    let plain = Head::Forbidden {
        readings: Readings::default(),
        denial: Denial::Plain,
    };
    assert_eq!(
        classify_reply(StatusCode::FORBIDDEN, &json, None, post()),
        plain
    );
    assert_eq!(
        classify(403, &json, "<html>forbidden</html>", post()),
        plain
    );
    assert_eq!(
        classify_reply(StatusCode::BAD_REQUEST, &json, None, post()),
        Head::Answered {
            status: 400,
            readings: Readings::default()
        }
    );
    assert_eq!(ERROR_BODY_LIMIT, 65_536);
}

#[test]
fn an_error_body_that_fails_is_a_failed_call_when_json_and_no_body_otherwise() {
    // A failed read on a JSON error body surfaces as a transport failure, while
    // non-JSON bodies fall back to header-only classification.
    let json = headers(&[("content-type", "application/json; charset=utf-8")]);
    let html = headers(&[("content-type", "text/html")]);
    let failed = |status: u16, headers: &HeaderMap, cause: crate::Cause| {
        let status = StatusCode::from_u16(status).unwrap();
        assert!(wants_body(status, headers), "{status}");
        classify_failed_body(status, headers, cause, post())
    };
    for status in [400, 402, 403] {
        assert_eq!(
            failed(status, &json, crate::Cause::BodyTimeout),
            Head::TransportFailed { transient: true },
            "{status}"
        );
    }
    assert_eq!(
        failed(403, &json, crate::Cause::Other),
        Head::TransportFailed { transient: false }
    );
    assert_eq!(
        failed(403, &html, crate::Cause::ConnectionReset),
        Head::Forbidden {
            readings: Readings::default(),
            denial: Denial::Plain,
        }
    );
    assert_eq!(
        limit(failed(429, &html, crate::Cause::ConnectionReset)),
        RateLimit::Bare { message: None }
    );
}

#[test]
fn retry_after_is_parse_int_unclamped_and_absent_is_none() {
    // "negative Retry-After is clamped and still terminates": the clamp is
    // `learn`'s, so the number arrives as sent.
    let retry = |values: &[&str]| {
        let mut pairs = vec![("anthropic-ratelimit-unified-status", "allowed")];
        pairs.extend(values.iter().map(|value| ("retry-after", *value)));
        retry_after(&limit(classify(429, &headers(&pairs), "", post())))
    };
    assert_eq!(retry(&["-5"]), Some(-5));
    assert_eq!(retry(&["4000"]), Some(4000));
    assert_eq!(retry(&["30s"]), Some(30));
    assert_eq!(retry(&["1.9"]), Some(1));
    assert_eq!(retry(&["soon"]), None);
    assert_eq!(retry(&["Wed, 21 Oct 2026 07:28:00 GMT"]), None);
    assert_eq!(retry(&[]), None);
    assert_eq!(retry(&["7", "9"]), Some(7), "Node keeps the first");
    assert_eq!(retry(&[&"9".repeat(30)]), Some(i64::MAX));
}

#[test]
fn x_should_retry_is_trimmed_and_read_in_any_case() {
    // "explicit no-retry takes precedence over retry-after": the header is sent
    // as ` FALSE `.
    let no_retry = |value: &str| {
        let pairs = [("x-should-retry", value), ("retry-after", "300")];
        limit(classify(429, &headers(&pairs), "", post())) == RateLimit::NotRetryable
    };
    assert!(no_retry(" FALSE "));
    assert!(no_retry("false"));
    assert!(!no_retry("true"));
    assert!(!no_retry("no"));
    let twice = headers(&[("x-should-retry", "false"), ("x-should-retry", "false")]);
    assert_ne!(
        limit(classify(429, &twice, "", post())),
        RateLimit::NotRetryable,
        "Node joins them"
    );
    // "A quota rejection still switches accounts when it says x-should-retry:
    // false": a refused window keeps the 429 the account's limit.
    let spent = headers(&[
        ("x-should-retry", "false"),
        ("retry-after", "60"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
    ]);
    let RateLimit::Limited { readings, .. } = limit(classify(429, &spent, "", post())) else {
        panic!("a refused window lost its quota path");
    };
    assert_eq!(readings.five_hour.rejected, Some(true));
}

#[test]
fn a_429_is_bare_only_with_no_retry_after_and_no_rate_limit_header() {
    let bare = |pairs: &[(&str, &str)]| {
        let limit = limit(classify(429, &headers(pairs), "", post()));
        matches!(limit, RateLimit::Bare { .. })
    };
    assert!(bare(&[]));
    assert!(bare(&[
        ("content-type", "application/json"),
        ("x-should-retry", "true")
    ]));
    assert!(
        !bare(&[("retry-after", "")]),
        "an empty retry-after is still one"
    );
    assert!(!bare(&[(
        "anthropic-ratelimit-unified-overage-status",
        "rejected"
    )]));
    assert!(!bare(&[("anthropic-ratelimit-requests-limit", "50")]));
    assert!(!bare(&[("x-codex-primary-used-percent", "5")]));
}

#[test]
fn a_bare_429s_message_is_read_from_any_body_and_only_when_bare() {
    // "the upstream reason reaches the client".
    let body =
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"model not available"}}"#;
    let plain = headers(&[("content-type", "text/plain")]);
    assert_eq!(
        bare_message(&limit(classify(429, &plain, body, post()))),
        Text::new("model not available")
    );
    let throttle = headers(&[("content-type", "application/json"), ("retry-after", "5")]);
    assert_eq!(
        bare_message(&limit(classify(429, &throttle, body, post()))),
        None
    );
    assert_eq!(
        bare_message(&limit(classify(429, &plain, "not json", post()))),
        None
    );
}

#[test]
fn a_401_carries_whether_the_account_can_be_renewed() {
    for renewable in [true, false] {
        let to = ReplyTo::new(&Method::POST, &HeaderMap::new(), renewable);
        let quota = headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.3")]);
        let Head::Unauthorized {
            readings,
            renewable: said,
        } = classify(401, &quota, "", to)
        else {
            panic!("a 401 is unauthorized");
        };
        assert_eq!(said, renewable);
        assert_eq!(readings.five_hour.used.map(Used::value), Some(0.3));
    }
}

#[test]
fn a_served_reply_and_a_5xx_carry_their_readings() {
    // fixtures/anthropic/live-subscription-turn.json's reply is a 200.
    let live = fixture("live-subscription-turn.json");
    let mut map = HeaderMap::new();
    for (name, value) in live["messages_reply"]["headers"].as_object().unwrap() {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value.as_str().unwrap()).unwrap(),
        );
    }
    for status in [200, 201, 304, 500, 529] {
        assert_eq!(
            classify(status, &map, "", post()),
            Head::Answered {
                status,
                readings: read_quota(&map)
            },
            "{status}"
        );
    }
}

#[test]
fn the_body_is_wanted_only_where_a_rule_reads_it() {
    let json = headers(&[("content-type", "application/json")]);
    let text = headers(&[("content-type", "text/plain")]);
    let spent = headers(&[
        ("content-type", "application/json"),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
    ]);
    let throttle = headers(&[("content-type", "text/plain"), ("retry-after", "1")]);
    let wanted =
        |status: u16, map: &HeaderMap| wants_body(StatusCode::from_u16(status).unwrap(), map);
    for (status, map, want) in [
        (400, &json, true),
        (402, &json, true),
        (400, &text, false),
        (402, &text, false),
        (403, &json, true),
        (403, &text, true),
        (429, &json, true),
        (429, &text, true),
        (429, &spent, false),
        (429, &throttle, false),
        (401, &json, false),
        (404, &json, false),
        (500, &json, false),
        (200, &json, false),
    ] {
        assert_eq!(wanted(status, map), want, "{status} {map:?}");
    }
}

#[test]
fn the_header_names_and_prefixes_match_provider_wire() {
    assert_eq!(RATE_LIMIT_PREFIXES, ["anthropic-ratelimit-", "x-codex-"]);
    assert_eq!(
        (RETRY_AFTER, SHOULD_RETRY, CONTENT_TYPE, JSON),
        (
            "retry-after",
            "x-should-retry",
            "content-type",
            "application/json"
        )
    );
    assert_eq!(BEARER, b"Bearer ");
}

#[test]
fn the_rules_hold_whatever_body_the_classifier_is_handed() {
    // `wants_body` keeps these bodies from the classifier, and the rules still
    // hold when one is passed: a rejected window keeps a 429 on the quota path
    // whatever its body says about credits, a 400 is read for a refusal only
    // when its type is JSON, and billing is read on a 400 or a 402 alone.
    let replies = fixture("credits-and-billing.json");
    let refusals = fixture("refusals.json");
    let handed = |entry: &Value, kind: Option<&str>| {
        let mut map = entry_headers(entry);
        if let Some(kind) = kind {
            map.insert("content-type", HeaderValue::from_str(kind).unwrap());
        }
        let status =
            StatusCode::from_u16(u16::try_from(entry["status"].as_u64().unwrap()).unwrap())
                .unwrap();
        let body = entry["body"].as_str().unwrap().as_bytes();
        classify_reply(status, &map, Some(body), post())
    };
    let spent = entry(
        &replies,
        "replies",
        "credits on a 429 with a rejected weekly window",
    );
    assert!(matches!(handed(&spent, None), Head::RateLimited(_)));
    let disabled = entry(&refusals, "refusals", "organization disabled");
    assert!(matches!(
        handed(&disabled, Some("text/plain")),
        Head::Answered { status: 400, .. }
    ));
    let mut billing = entry(&replies, "replies", "billing refused");
    billing["status"] = 403.into();
    assert_eq!(denial(handed(&billing, None)), Denial::Plain);
}

#[test]
fn x_should_retry_is_trimmed_of_what_javascript_calls_white_space() {
    // Node trims spaces and tabs from a header; `.trim()` then also removes
    // a no-break space, which Node reads from the byte 0xA0.
    let mut map = HeaderMap::new();
    map.insert(
        "x-should-retry",
        HeaderValue::from_bytes(b"\xa0false\xa0").unwrap(),
    );
    map.insert("retry-after", HeaderValue::from_static("5"));
    assert_eq!(
        limit(classify(429, &map, "", post())),
        RateLimit::NotRetryable
    );
}

#[test]
fn read_quota_parses_split_input_and_output_token_rate_limits_with_hardening() {
    let mut map = HeaderMap::new();
    for (k, v) in [
        ("anthropic-ratelimit-tokens-limit", "96000"),
        ("anthropic-ratelimit-tokens-remaining", "60500"),
        ("anthropic-ratelimit-tokens-reset", "2026-12-03T12:00:30Z"),
        ("anthropic-ratelimit-input-tokens-limit", "80000"),
        ("anthropic-ratelimit-input-tokens-remaining", "45000"),
        (
            "anthropic-ratelimit-input-tokens-reset",
            "2026-12-03T12:00:26Z",
        ),
        ("anthropic-ratelimit-output-tokens-limit", "16000"),
        ("anthropic-ratelimit-output-tokens-remaining", "15500"),
        (
            "anthropic-ratelimit-output-tokens-reset",
            "2026-12-03T12:00:02Z",
        ),
        ("anthropic-ratelimit-requests-limit", "1000"),
        ("anthropic-ratelimit-requests-remaining", "999"),
        ("anthropic-ratelimit-requests-reset", "2026-12-03T12:00:01Z"),
    ] {
        map.insert(k, HeaderValue::from_static(v));
    }

    let api = read_quota(&map).api.expect("api readings");
    assert_eq!(
        (
            api.tokens.limit,
            api.tokens.remaining,
            api.tokens.resets_at.is_some(),
            api.input_tokens.limit,
            api.input_tokens.remaining,
            api.input_tokens.resets_at.is_some(),
            api.output_tokens.limit,
            api.output_tokens.remaining,
            api.output_tokens.resets_at.is_some(),
            api.requests.limit,
            api.requests.remaining,
            api.requests.resets_at.is_some(),
        ),
        (
            Some(96_000),
            Some(60_500),
            true,
            Some(80_000),
            Some(45_000),
            true,
            Some(16_000),
            Some(15_500),
            true,
            Some(1_000),
            Some(999),
            true,
        )
    );

    // Zero or negative ITPM limit drops the entire ITPM dimension while keeping OTPM.
    let mut bad = HeaderMap::new();
    for (k, v) in [
        ("anthropic-ratelimit-input-tokens-limit", "0"),
        ("anthropic-ratelimit-input-tokens-remaining", "10"),
        (
            "anthropic-ratelimit-input-tokens-reset",
            "2026-12-03T12:00:26Z",
        ),
        ("anthropic-ratelimit-output-tokens-limit", "16000"),
        ("anthropic-ratelimit-output-tokens-remaining", "14000"),
    ] {
        bad.insert(k, HeaderValue::from_static(v));
    }
    let hardened = read_quota(&bad).api.expect("otpm present");
    assert_eq!(
        (
            hardened.input_tokens.limit,
            hardened.input_tokens.remaining,
            hardened.input_tokens.resets_at,
            hardened.output_tokens.limit,
            hardened.output_tokens.remaining,
        ),
        (None, None, None, Some(16_000), Some(14_000))
    );
}

#[test]
fn read_response_identity_captures_valid_org_and_workspace_headers() {
    let mut map = HeaderMap::new();
    map.insert(
        "anthropic-organization-id",
        HeaderValue::from_static("org-uuid-1234"),
    );
    map.insert(
        "anthropic-workspace-id",
        HeaderValue::from_static("wrkspc_01AbCdEf"),
    );
    let (org, ws) = read_response_identity(&map).expect("identity parsed");
    assert_eq!(
        org.as_ref().map(crate::OrgUuid::as_str),
        Some("org-uuid-1234")
    );
    assert_eq!(ws.as_ref().map(Text::as_str), Some("wrkspc_01AbCdEf"));

    // Reject invalid characters and empty values cleanly.
    let mut bad = HeaderMap::new();
    bad.insert(
        "anthropic-organization-id",
        HeaderValue::from_static("bad/org id"),
    );
    bad.insert("anthropic-workspace-id", HeaderValue::from_static("   "));
    assert_eq!(read_response_identity(&bad), None);
}
