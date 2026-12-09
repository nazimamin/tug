//! Verifies proxy-generated error replies against recorded fixtures in
//! `fixtures/anthropic/pool-replies.json` and expected wire formats.

use serde_json::Value;
use tug_domain::{
    AccountName, Link, ModelId, Named, RefusedAccount, RefusedHow, RenewalFailed, Text,
    UnrenewedAccount,
};

use super::*;

fn fixture() -> Value {
    let path = format!(
        "{}/../../fixtures/anthropic/pool-replies.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn name(name: &str) -> AccountName {
    AccountName::new(name).unwrap()
}

/// The accounts of a fixture case named, the first three of them, and the
/// count of the rest.
fn named(names: &[String]) -> Named {
    Named {
        first: names.iter().take(3).map(|n| name(n)).collect(),
        more: u32::try_from(names.len().saturating_sub(3)).unwrap(),
    }
}

/// Builds [`Exhausted`] domain facts from one fixture case.
///
/// Accounts that are not disabled are eligible. Accounts in error with
/// `credential_rejected` need sign-in, and accounts with other errors were
/// refused.
fn exhausted(case: &Value) -> Exhausted {
    let accounts = case["accounts"].as_array().unwrap();
    let eligible: Vec<&Value> = accounts.iter().filter(|a| a["disabled"] == false).collect();
    let in_error = |code: &dyn Fn(&str) -> bool| -> Vec<String> {
        eligible
            .iter()
            .filter(|a| a["error"].as_str().is_some_and(code))
            .map(|a| a["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let details = &case["details"];
    let code = match details["error_code"].as_str().unwrap() {
        "pool_exhausted" => ExhaustedCode::PoolExhausted,
        _ => ExhaustedCode::NoEligibleAccount,
    };
    let resets_at = details["resets_at"]
        .as_str()
        .map(|_| Time::from_millis(1_800_003_600_000));
    Exhausted {
        model: case["model"].as_str().and_then(ModelId::new),
        code,
        retry_after: u32::try_from(case["retry_after"].as_u64().unwrap()).unwrap(),
        resets_at,
        eligible: u32::try_from(eligible.len()).unwrap(),
        disabled: u32::try_from(accounts.len() - eligible.len()).unwrap(),
        cordoned: 0,
        need_login: named(&in_error(&|code| code == "credential_rejected")),
        refused: named(&in_error(&|code| code != "credential_rejected")),
        routing_down: Named::default(),
    }
}

/// Serializes an Anthropic error envelope with no `details` field.
fn stringify(kind: &str, message: &str) -> String {
    format!(
        r#"{{"type":"error","error":{{"type":"{kind}","message":{}}}}}"#,
        Value::from(message)
    )
}

fn body(reply: &OwnReply) -> &str {
    std::str::from_utf8(reply.body()).unwrap()
}

fn retry_after(reply: &OwnReply) -> Option<&str> {
    reply
        .headers()
        .get(RETRY_AFTER)
        .map(|value| value.to_str().unwrap())
}

#[test]
fn the_pools_429_matches_the_recorded_replies_byte_for_byte() {
    for case in fixture()["exhausted"].as_array().unwrap() {
        let label = case["name"].as_str().unwrap();
        let facts = exhausted(case);
        let reply = render(&Reply::Exhausted(facts.clone())).unwrap();
        assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS, "{label}");
        assert_eq!(
            reply.headers()["content-type"],
            "application/json",
            "{label}"
        );
        assert_eq!(
            retry_after(&reply),
            Some(facts.retry_after.to_string().as_str()),
            "{label}: the header and the body name the same wait"
        );
        let message = case["message"].as_str().unwrap();
        let details = &case["details"];
        let expected = format!(
            r#"{{"type":"error","error":{{"type":"rate_limit_error","message":{},"details":{{"error_code":{},"retry_after_seconds":{},"resets_at":{}}}}}}}"#,
            Value::from(message),
            details["error_code"],
            details["retry_after_seconds"],
            details["resets_at"],
        );
        assert_eq!(body(&reply), expected, "{label}");
    }
}

#[test]
fn a_reset_is_written_as_to_iso_string_writes_it() {
    for (millis, written) in [
        (1_800_003_600_000, "2027-01-15T09:00:00.000Z"),
        (0, "1970-01-01T00:00:00.000Z"),
        (1_700_000_000_123, "2023-11-14T22:13:20.123Z"),
        (951_782_400_000, "2000-02-29T00:00:00.000Z"),
        (-1, "1969-12-31T23:59:59.999Z"),
        (253_402_300_800_000, "+010000-01-01T00:00:00.000Z"),
        (-62_198_755_200_000, "-000001-01-01T00:00:00.000Z"),
    ] {
        assert_eq!(iso_date(Time::from_millis(millis)), written, "{millis}");
    }
}

#[test]
fn a_per_minute_limit_and_a_bare_429_have_expected_bodies() {
    let limited = render(&Reply::RateLimited { retry_after: 300 }).unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry_after(&limited), Some("300"));
    assert_eq!(
        body(&limited),
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited; retry in 300s."}}"#
    );
    let bare = render(&Reply::BareRateLimit { message: None }).unwrap();
    assert_eq!(bare.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry_after(&bare), None, "no retry-after is invented");
    assert_eq!(
        body(&bare),
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"Upstream refused this request (429) without rate-limit headers."}}"#
    );
    // The provider's reason is JSON-escaped in the error envelope.
    let said = render(&Reply::BareRateLimit {
        message: Text::new(r#"model "x\y" é not available"#),
    })
    .unwrap();
    assert_eq!(
        body(&said),
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"model \"x\\y\" é not available"}}"#
    );
}

#[test]
fn the_503_names_why_each_renewal_failed() {
    let held = |account: &str, status| UnrenewedAccount {
        name: name(account),
        failed: RenewalFailed::Held { status },
    };
    let unrenewed = render(&Reply::Unrenewed {
        retry_after: 30,
        accounts: vec![held("a", Some(403)), held("b", None)],
    })
    .unwrap();
    // "token of "a", "b" has expired and could not be renewed.*Retry shortly",
    // as a 503, and "a renewal answered by a page in front of the token
    // endpoint": "could not be renewed.*\(403\).*Retry shortly".
    assert_eq!(unrenewed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after(&unrenewed), Some("30"));
    assert_eq!(
        body(&unrenewed),
        stringify(
            "overloaded_error",
            r#"No account served this request: the token of "a", "b" has expired and could not be renewed (Token refresh failed (403); Token refresh failed). Retry shortly."#
        )
    );
    // "a renewal the token endpoint refused on the last retry: the client is
    // told to re-login".
    let dead = render(&Reply::Unrenewed {
        retry_after: 30,
        accounts: vec![UnrenewedAccount {
            name: name("a"),
            failed: RenewalFailed::SignIn {
                detail: Text::new("invalid_grant: Refresh token not found or invalid").unwrap(),
            },
        }],
    })
    .unwrap();
    assert_eq!(
        body(&dead),
        stringify(
            "overloaded_error",
            r#"No account served this request: the token of "a" has expired and could not be renewed (invalid_grant: Refresh token not found or invalid). Re-add it with: tug login"#
        )
    );
}

#[test]
fn the_pools_other_answers_have_expected_status_type_and_headers() {
    let billing = render(&Reply::Billing).unwrap();
    assert_eq!(billing.status(), StatusCode::PAYMENT_REQUIRED);
    assert_eq!(retry_after(&billing), None);
    assert_eq!(
        body(&billing),
        stringify(
            "billing_error",
            "Upstream billing refused every eligible account. Check billing or purchase credits; Tug retries after the billing cooldown."
        )
    );

    let failed = render(&Reply::UpstreamFailed).unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body(&failed),
        stringify("proxy_error", "Upstream error; see the proxy log")
    );

    assert_eq!(render(&Reply::KeptCreditsRefusal), None);
}

#[test]
fn prompt_too_long_reply_matches_anthropic_shape_and_disables_retries() {
    let rep = prompt_too_long_reply(400_000);
    assert_eq!(rep.status(), StatusCode::BAD_REQUEST);
    assert_eq!(rep.headers()["content-type"], "application/json");
    assert_eq!(rep.headers()["x-should-retry"], "false");
    assert_eq!(
        body(&rep),
        stringify(
            "invalid_request_error",
            "prompt is too long: 100000 tokens > 99000 maximum"
        )
    );
}

#[test]
fn every_account_refused_is_a_502_that_names_each() {
    // "with every account refused the error names all of them", never a 401 or
    // a 403; and run 8 of fixtures/runs, where two plain 403s ended in a
    // `proxy_error`.
    let refused = |account: &str, how| RefusedAccount {
        name: name(account),
        how,
        refused: None,
        renewal: None,
    };
    let plain = render(&Reply::Refused {
        accounts: vec![
            refused("b", RefusedHow::Status403),
            refused("a", RefusedHow::Status403),
        ],
    })
    .unwrap();
    assert_eq!(plain.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(retry_after(&plain), None);
    assert_eq!(
        body(&plain),
        stringify(
            "proxy_error",
            r#"Upstream refused the credential for account "b" (403). Check the account, then re-add it with: tug login; upstream refused the credential for account "a" (403). Check the account, then re-add it with: tug login"#
        )
    );
    let hold = render(&Reply::Refused {
        accounts: vec![refused(
            "a",
            RefusedHow::Account {
                verify_at: Link::new("https://portal.anthropic.com/verify").ok(),
                verification: true,
            },
        )],
    })
    .unwrap();
    let said: Value = serde_json::from_slice(hold.body()).unwrap();
    assert_eq!(said["error"]["type"], "proxy_error");
    assert!(said["error"]["message"].as_str().unwrap().ends_with(
        "so re-adding it will not help \u{2014} complete it at https://portal.anthropic.com/verify"
    ));

    // "a 401 whose forced renewal meets a page in front of the token
    // endpoint: the client is told the renewal failed, not to re-login".
    let renewal = render(&Reply::Refused {
        accounts: vec![RefusedAccount {
            renewal: Some(RenewalFailed::Held { status: Some(401) }),
            ..refused("a", RefusedHow::Status401)
        }],
    })
    .unwrap();
    assert_eq!(
        body(&renewal),
        stringify(
            "proxy_error",
            r#"The token of "a" could not be renewed: Token refresh failed (401)"#
        )
    );
}

#[test]
fn the_refusals_of_the_proxy_itself_have_expected_bodies() {
    let cases: [(ProxyRefusal, u16, &str, &str, Option<&str>); 11] = [
        (
            ProxyRefusal::DotSegment,
            400,
            "invalid_request_error",
            "Request path must not contain dot-segments",
            None,
        ),
        (
            ProxyRefusal::CrossOrigin,
            403,
            "permission_error",
            "cross-origin request refused: a web page cannot use the proxy without a key",
            None,
        ),
        (
            ProxyRefusal::ForeignHost,
            403,
            "permission_error",
            "request refused: the Host header does not name this proxy",
            None,
        ),
        (
            ProxyRefusal::BodyTooLarge,
            413,
            "invalid_request_error",
            "Request body too large",
            None,
        ),
        (
            ProxyRefusal::QueueFull,
            503,
            "overloaded_error",
            "Proxy upstream queue is full; retry shortly.",
            Some("1"),
        ),
        (
            ProxyRefusal::Unreachable,
            502,
            "proxy_error",
            "Upstream unreachable",
            None,
        ),
        (
            ProxyRefusal::Internal,
            502,
            "proxy_error",
            "Internal proxy error",
            None,
        ),
        (
            ProxyRefusal::MalformedForward,
            400,
            "invalid_request_error",
            "Malformed forward-proxy URL",
            None,
        ),
        (
            ProxyRefusal::forward_refused("127.0.0.1:9", "127.0.0.1 is a loopback address"),
            403,
            "permission_error",
            "Forward to 127.0.0.1:9 refused: 127.0.0.1 is a loopback address",
            None,
        ),
        (
            ProxyRefusal::LaunchPrefix,
            404,
            "not_found_error",
            "Not found: a launch prefix must be followed by the request's path",
            None,
        ),
        (
            ProxyRefusal::HeldFull { retry_after: 7 },
            503,
            "overloaded_error",
            "Too many requests are held waiting for an account; retry in 7s.",
            Some("7"),
        ),
    ];
    for (refusal, status, kind, message, wait) in cases {
        let reply = refusal.reply();
        assert_eq!(reply.status().as_u16(), status, "{refusal:?}");
        assert_eq!(body(&reply), stringify(kind, message), "{refusal:?}");
        assert_eq!(reply.headers()["content-type"], "application/json");
        assert_eq!(retry_after(&reply), wait, "{refusal:?}");
        assert_eq!(reply.headers().len(), 1 + usize::from(wait.is_some()));
        assert_eq!(OwnReply::from(refusal), reply);
    }
}

#[test]
fn an_upgrade_is_refused_with_a_bare_status_line() {
    // `HTTP/1.1 501 Not Implemented`, `Connection: close`, and nothing else.
    let reply = ProxyRefusal::Upgrade.reply();
    assert_eq!(reply.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(reply.headers().len(), 1);
    assert_eq!(reply.headers()["connection"], "close");
    assert!(reply.body().is_empty());
}

#[test]
fn a_refused_forward_says_where_it_was_going_made_safe() {
    // Forward-proxy policy refusals: IPv6 hosts keep brackets in the target
    // and omit them in the reason.
    for (target, why, message) in [
        (
            "localhost",
            "localhost is a loopback name",
            "Forward to localhost refused: localhost is a loopback name",
        ),
        (
            "[::1]:8080",
            "::1 is a loopback address",
            "Forward to [::1]:8080 refused: ::1 is a loopback address",
        ),
        (
            "169.254.169.254",
            "169.254.169.254 is a link-local address",
            "Forward to 169.254.169.254 refused: 169.254.169.254 is a link-local address",
        ),
        (
            "0.0.0.0",
            "0.0.0.0 is an unspecified address",
            "Forward to 0.0.0.0 refused: 0.0.0.0 is an unspecified address",
        ),
    ] {
        let reply = ProxyRefusal::forward_refused(target, why).reply();
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        assert_eq!(body(&reply), stringify("permission_error", message));
    }
    // A control character from outside cannot forge a line, and a long
    // name is cut, as every text from outside is.
    let forged = ProxyRefusal::forward_refused("evil\r\nx-injected: 1", "a reason");
    let ProxyRefusal::ForwardRefused(sentence) = &forged else {
        panic!("not a refused forward: {forged:?}");
    };
    assert_eq!(
        sentence.as_str(),
        "Forward to evil x-injected: 1 refused: a reason"
    );
    let long = ProxyRefusal::forward_refused(&"a".repeat(300), "a reason");
    let ProxyRefusal::ForwardRefused(sentence) = &long else {
        panic!("not a refused forward: {long:?}");
    };
    assert_eq!(sentence.as_str().chars().count(), 200);
}

#[test]
fn a_target_that_is_no_path_and_a_repeated_key_are_400s_that_say_why() {
    // Non-path targets and duplicate routed keys return `400 invalid_request_error`.
    let cases = [
        (
            ProxyRefusal::from(crate::Error::NotAPath),
            "Request target must be a path that starts with /",
        ),
        (
            ProxyRefusal::from(crate::Error::RepeatedKey(crate::RoutedKey::Model)),
            "Request body names \"model\" more than once; send it once",
        ),
        (
            ProxyRefusal::from(crate::Error::RepeatedKey(crate::RoutedKey::ToolType)),
            "Request body names \"tools[].type\" more than once; send it once",
        ),
    ];
    for (refusal, message) in cases {
        let reply = refusal.reply();
        assert_eq!(reply.status().as_u16(), 400);
        assert_eq!(body(&reply), stringify("invalid_request_error", message));
        assert_eq!(retry_after(&reply), None);
    }
    assert_eq!(
        ProxyRefusal::from(crate::Error::DotSegment),
        ProxyRefusal::DotSegment
    );
    assert_eq!(
        ProxyRefusal::from(crate::Error::InvalidToken),
        ProxyRefusal::Internal
    );
}

#[test]
fn the_error_types_and_codes_match_expected_strings() {
    assert_eq!(
        [
            RATE_LIMIT_ERROR,
            OVERLOADED_ERROR,
            PROXY_ERROR,
            BILLING_ERROR,
            INVALID_REQUEST_ERROR,
            PERMISSION_ERROR,
        ],
        [
            "rate_limit_error",
            "overloaded_error",
            "proxy_error",
            "billing_error",
            "invalid_request_error",
            "permission_error",
        ]
    );
    assert_eq!(
        (POOL_EXHAUSTED, NO_ELIGIBLE_ACCOUNT),
        ("pool_exhausted", "no_eligible_account")
    );
}

#[test]
fn no_eligible_account_names_no_reset_whatever_the_facts_say() {
    // `NoEligibleAccount` is a configuration problem and always reports `resets_at: null`.
    let reply = render(&Reply::Exhausted(Exhausted {
        model: None,
        code: ExhaustedCode::NoEligibleAccount,
        retry_after: 60,
        resets_at: Some(Time::from_millis(1_800_003_600_000)),
        eligible: 0,
        disabled: 2,
        cordoned: 0,
        need_login: Named::default(),
        refused: Named::default(),
        routing_down: Named::default(),
    }))
    .unwrap();
    let said: Value = serde_json::from_slice(reply.body()).unwrap();
    assert_eq!(
        said["error"]["details"]["error_code"],
        "no_eligible_account"
    );
    assert_eq!(said["error"]["details"]["resets_at"], Value::Null);
    assert_eq!(said["error"]["details"]["retry_after_seconds"], 60);
}

#[test]
fn rule_refusals_use_expected_status_never_401_or_403_and_no_retry_after() {
    use tug_domain::{AccountId, AccountName, ErrorCode, ModelPattern, RuleHolder, RuleId};

    let rule = RuleId::try_from("rule-1").unwrap();
    let model = ModelId::new("claude-fable-5").unwrap();
    let pat = ModelPattern::new("*fable*").unwrap();
    let acc_name = AccountName::new("work").unwrap();
    let cases = [
        (
            Reply::ModelBlocked {
                model: model.clone(),
                pattern: pat.clone(),
                rule: rule.clone(),
            },
            StatusCode::BAD_REQUEST,
            INVALID_REQUEST_ERROR,
        ),
        (
            Reply::ModelHeld {
                model: model.clone(),
                allowed: vec![ModelPattern::new("*opus*").unwrap()],
                rule: rule.clone(),
            },
            StatusCode::BAD_REQUEST,
            INVALID_REQUEST_ERROR,
        ),
        (
            Reply::PinnedAccountGone { rule: rule.clone() },
            StatusCode::NOT_FOUND,
            NOT_FOUND_ERROR,
        ),
        (
            Reply::Reserved {
                account: AccountId::from(1),
                account_name: acc_name.clone(),
                holder: RuleHolder::Session(tug_domain::SessionId::try_from("s1").unwrap()),
                rule: rule.clone(),
                until: None,
                model: Some(model),
            },
            StatusCode::TOO_MANY_REQUESTS,
            RATE_LIMIT_ERROR,
        ),
        (
            Reply::RuleUnavailable {
                rule,
                accounts: vec![acc_name.clone()],
                model: None,
            },
            StatusCode::TOO_MANY_REQUESTS,
            RATE_LIMIT_ERROR,
        ),
        (
            Reply::PinnedAccountError {
                account: AccountId::from(1),
                account_name: acc_name,
                code: ErrorCode::RefreshRejected,
                detail: Text::new("token revoked").unwrap(),
                link: None,
            },
            StatusCode::BAD_GATEWAY,
            PROXY_ERROR,
        ),
    ];
    for (reply, want_status, want_type) in cases {
        let rendered = render(&reply).expect("rendered");
        assert_eq!(rendered.status(), want_status);
        assert_ne!(rendered.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(rendered.status(), StatusCode::FORBIDDEN);
        assert!(rendered.headers().get(RETRY_AFTER).is_none());
        let json: Value = serde_json::from_slice(rendered.body()).unwrap();
        assert_eq!(json["error"]["type"], want_type);
        assert!(!json["error"]["message"].as_str().unwrap().is_empty());
    }
}

#[test]
fn local_policy_429_sets_x_should_retry_false_while_transient_429_does_not() {
    use tug_domain::{AccountId, RuleHolder, RuleId};

    let rule = RuleId::try_from("r-policy").unwrap();
    let acc_name = name("work");
    let reserved = render(&Reply::Reserved {
        account: AccountId::from(1),
        account_name: acc_name.clone(),
        holder: RuleHolder::Session(tug_domain::SessionId::try_from("s1").unwrap()),
        rule: rule.clone(),
        until: None,
        model: None,
    })
    .unwrap();
    assert_eq!(
        reserved
            .headers()
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );

    let unavail = render(&Reply::RuleUnavailable {
        rule,
        accounts: vec![acc_name],
        model: None,
    })
    .unwrap();
    assert_eq!(
        unavail
            .headers()
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );

    let exhausted = render(&Reply::Exhausted(Exhausted {
        model: None,
        code: ExhaustedCode::PoolExhausted,
        retry_after: 30,
        resets_at: None,
        eligible: 2,
        disabled: 0,
        cordoned: 0,
        need_login: Named::default(),
        refused: Named::default(),
        routing_down: Named::default(),
    }))
    .unwrap();
    assert!(exhausted.headers().get("x-should-retry").is_none());
}

#[test]
fn draining_reply_matches_wire_shape() {
    let h1 = ProxyRefusal::Draining { http1: true }.reply();
    assert_eq!(h1.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after(&h1), Some("5"));
    assert_eq!(h1.headers()[CONNECTION], "close");
    assert_eq!(
        body(&h1),
        r#"{"type":"error","error":{"type":"overloaded_error","message":"The proxy is draining (shutting down or in maintenance). Retry shortly.","details":{"error_code":"draining"}}}"#
    );

    let h2 = ProxyRefusal::Draining { http1: false }.reply();
    assert_eq!(h2.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(h2.headers().get(CONNECTION).is_none());
}

#[test]
fn invalid_key_and_weekly_limit_replies_match_wire_shapes() {
    let unauth = ProxyRefusal::InvalidProxyKey.reply();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body(&unauth),
        r#"{"type":"error","error":{"type":"authentication_error","message":"Invalid proxy API key"}}"#
    );

    let capped = ProxyRefusal::WeeklyLimit(
        Text::new("weekly spending limit of $10.00 reached (spent $10.25); it resets at 2026-12-07T00:00:00.000Z").unwrap(),
    )
    .reply();
    assert_eq!(capped.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body(&capped),
        r#"{"type":"error","error":{"type":"permission_error","message":"weekly spending limit of $10.00 reached (spent $10.25); it resets at 2026-12-07T00:00:00.000Z"}}"#
    );
}
