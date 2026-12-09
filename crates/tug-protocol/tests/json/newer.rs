//! What a reader makes of a newer server's reply: a word that a later revision
//! adds to any enum a reply or an event carries reads as that enum's `Unknown`,
//! and the rest of the reply still reads. The first twenty-one cases are those
//! of the review (`r3_compat.rs`, finding M1), on the replies of this crate's
//! own snapshots.

use std::fmt::Debug;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tug_protocol::{
    AccountChoiceKind, AccountErrorCode, AdaptiveScoring, AdvisorEligibility, AuthKind, BucketName,
    BucketSource, CannotServe, ClientMode, CreditsReason, DistributionMode, ErrorCode, Event,
    Family, ModelChoiceKind, MoveReason, OnUnavailable, PassedOverWhy, PoolReply, Problem,
    Provider, ReserveOthers, RestEnd, Role, RuleEndReason, ServeHow, SignInEnd, SignInFailure,
    SignInOutcome, SignInStep, Source, SwitchReason, ThresholdKey, UsageGroupBy, UsageWindow,
    Verdict, WaitKind,
};

use crate::{account, quota, server, session, settings, sign_in};

/// A word no revision of the API has.
const NEWER: &str = "from_a_newer_server";

/// One case: the reply as this side writes it, the place in it that a
/// newer server fills with a word or an object this side does not know,
/// and what it fills it with.
struct Case {
    name: &'static str,
    reread: fn(&Value) -> Result<Value, String>,
    reply: Value,
    at: &'static str,
    newer: Value,
    /// What the place reads back as: `"unknown"`, or an unknown case
    /// without its fields.
    reads_as: Value,
}

fn case<T: Serialize + DeserializeOwned + Debug>(
    name: &'static str,
    value: &T,
    at: &'static str,
    newer: Value,
    reads_as: Value,
) -> Case {
    Case {
        name,
        reread: |json| {
            serde_json::from_value::<T>(json.clone())
                .map_err(|error| error.to_string())
                .and_then(|read| serde_json::to_value(read).map_err(|error| error.to_string()))
        },
        reply: serde_json::to_value(value).unwrap(),
        at,
        newer,
        reads_as,
    }
}

/// `case` with a word in place of a word.
fn word<T: Serialize + DeserializeOwned + Debug>(
    name: &'static str,
    value: &T,
    at: &'static str,
) -> Case {
    case(name, value, at, json!(NEWER), json!("unknown"))
}

fn event_of(kind: &str, fields: Value) -> Event {
    let mut json = json!({"id": "7f3a09c2:4813", "at": "2026-11-28T09:30:00.000Z", "type": kind});
    json.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(json).unwrap()
}

/// The cases of the review, by its names, then one for each open enum and
/// each code the review's cases leave out.
fn cases() -> Vec<Case> {
    let accounts = account::account_list();
    let sessions = session::session_list();
    let state = server::server_state();
    let settings_now = settings::settings();
    let changed = settings::settings_changed();
    let summary = quota::quota_summary();
    vec![
        word(
            "Account.provider = openai",
            &accounts,
            "/accounts/0/provider",
        ),
        word(
            "Account.auth_kind = device_key",
            &accounts,
            "/accounts/0/auth_kind",
        ),
        case(
            "Account.state.kind = cordoned",
            &accounts,
            "/accounts/0/state",
            json!({"kind": "cordoned", "until": "2026-11-28T10:00:00.000Z"}),
            json!({"kind": "unknown"}),
        ),
        word("Account.source = api_key", &accounts, "/accounts/0/source"),
        word(
            "Account.serves[].family = mythos",
            &accounts,
            "/accounts/0/serves/0/family",
        ),
        word(
            "Account.quota.verdict.value = throttled",
            &accounts,
            "/accounts/0/quota/verdict/value",
        ),
        word(
            "Account.credits[].reason = trial_over",
            &accounts,
            "/accounts/0/credits/0/reason",
        ),
        word(
            "Session.models[].family = mythos",
            &sessions,
            "/sessions/0/models/0/family",
        ),
        case(
            "Session.last_decision.answer.kind = pinned",
            &sessions,
            "/sessions/0/last_decision/answer",
            json!({"kind": "pinned", "rule": 4}),
            json!({"kind": "unknown"}),
        ),
        word(
            "ServerState.proxy.default_client_mode = socks",
            &state,
            "/proxy/default_client_mode",
        ),
        word(
            "ServerState.current[].provider = openai",
            &state,
            "/current/0/provider",
        ),
        word(
            "ServerState.next[].family = mythos",
            &state,
            "/next/0/family",
        ),
        word(
            "Settings.pool.advisor_eligibility = lenient",
            &settings_now,
            "/pool/advisor_eligibility",
        ),
        case(
            "ServerState.thresholds gains unified30d",
            &state,
            "/thresholds",
            json!({"default": 0.98, "unified7d": 0.95, "unified7d_fable": 0.9, "unified30d": 0.8}),
            json!({"default": 0.98, "unified7d": 0.95, "unified7d_fable": 0.9, "unknown": 0.8}),
        ),
        word(
            "SettingsChanged.dropped[] = unified7d_opus",
            &changed,
            "/dropped/0",
        ),
        word(
            "QuotaSummary bucket.source = probe",
            &summary,
            "/accounts/0/buckets/weekly/source",
        ),
        case(
            "SignIn.state = needs_code",
            &sign_in::cancelled(),
            "",
            json!({"id": 7, "renewed": false, "state": "needs_code", "code_length": 8}),
            json!({"id": 7, "renewed": false, "state": "unknown"}),
        ),
        word(
            "SignIn failed reason = org_blocked",
            &sign_in::failed(),
            "/reason",
        ),
        word(
            "SignIn finishing step = verifying",
            &sign_in::finishing(),
            "/step",
        ),
        case(
            "Event.type = budget.exceeded",
            &event_of("account.added", json!({"account": 1})),
            "",
            json!({"id": "7f3a09c2:4813", "at": "2026-11-28T09:30:00.000Z", "type": "budget.exceeded",
                "limit": 4, "account": 1}),
            json!({"id": "7f3a09c2:4813", "at": "2026-11-28T09:30:00.000Z", "type": "unknown"}),
        ),
        word(
            "Event pool.moved provider = openai",
            &event_of(
                "pool.moved",
                json!({"provider": "anthropic", "from": null, "to": 1, "why": "rotation"}),
            ),
            "/provider",
        ),
        word(
            "Event account.credits_held family = mythos",
            &event_of(
                "account.credits_held",
                json!({"account": 1, "family": "fable", "until": "2026-11-28T10:00:00.000Z"}),
            ),
            "/family",
        ),
        word(
            "Problem.code = rule_conflict",
            &Problem::new(ErrorCode::NameTaken, None),
            "/code",
        ),
        // The codes that were strings, and the enums the review's cases
        // leave out.
        word(
            "Account.cannot_serve = cordoned",
            &accounts,
            "/accounts/1/cannot_serve",
        ),
        word(
            "Account.serves[].cannot_serve = cordoned",
            &accounts,
            "/accounts/0/serves/1/cannot_serve",
        ),
        word(
            "Account.state.code = account_banned",
            &accounts,
            "/accounts/2/state/code",
        ),
        word(
            "Switched.reason = outranked_by_rule",
            &account::switched(),
            "/reason",
        ),
        word(
            "Session.last_decision.answer.how = pinned",
            &sessions,
            "/sessions/0/last_decision/answer/how",
        ),
        word(
            "Session.last_decision.answer.wait = queued",
            &sessions,
            "/sessions/1/last_decision/answer/wait",
        ),
        word(
            "Session.last_decision.answer.reply = over_budget",
            &session::refusing(),
            "/sessions/1/last_decision/answer/reply",
        ),
        word(
            "Session.last_decision.passed_over[].why = pinned_elsewhere",
            &sessions,
            "/sessions/0/last_decision/passed_over/0/why",
        ),
        word(
            "Session.last_decision.passed_over[].reason = cordoned",
            &sessions,
            "/sessions/0/last_decision/passed_over/0/reason",
        ),
        word(
            "SignIn signed in outcome = merged",
            &sign_in::signed_in(),
            "/outcome",
        ),
        word(
            "Event window.reset bucket = monthly",
            &event_of("window.reset", json!({"account": 1, "bucket": "five_hour"})),
            "/bucket",
        ),
        word(
            "Event account.rest_ended how = evicted",
            &event_of(
                "account.rest_ended",
                json!({"account": 1, "how": "expired"}),
            ),
            "/how",
        ),
        word(
            "Event account.errored code = account_banned",
            &event_of(
                "account.errored",
                json!({"account": 1, "code": "refresh_rejected"}),
            ),
            "/code",
        ),
        word(
            "Event pool.moved why = rule",
            &event_of(
                "pool.moved",
                json!({"provider": "anthropic", "from": null, "to": 1, "why": "rotation"}),
            ),
            "/why",
        ),
        word(
            "Event sign_in.ended outcome = abandoned",
            &event_of("sign_in.ended", json!({"sign_in": 7, "outcome": "failed"})),
            "/outcome",
        ),
    ]
}

#[test]
fn a_reply_with_a_word_a_newer_server_adds_still_reads() {
    let mut failed = Vec::new();
    for case in cases() {
        // The reply as written reads, so the case is a true one.
        assert_eq!(
            (case.reread)(&case.reply).unwrap(),
            case.reply,
            "{}",
            case.name
        );
        let mut newer = case.reply.clone();
        *newer.pointer_mut(case.at).unwrap() = case.newer.clone();
        // The place reads as `unknown`, a case this side does not know
        // drops its own fields, and the rest of the reply is as it was.
        let mut expected = case.reply.clone();
        *expected.pointer_mut(case.at).unwrap() = case.reads_as.clone();
        match (case.reread)(&newer) {
            Ok(read) if read == expected => {}
            Ok(read) => failed.push(format!("{}: read as {read}", case.name)),
            Err(error) => failed.push(format!("{}: {error}", case.name)),
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// `known` are written as their words, read back as themselves, and any
/// other word reads as `unknown`, which is written `"unknown"`.
fn open<T>(known: &[T], unknown: T, word: fn(T) -> &'static str)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug + Copy,
{
    assert!(!known.is_empty());
    for &case in known {
        let json = serde_json::to_string(&case).unwrap();
        assert_eq!(json, format!("\"{}\"", word(case)), "{case:?}");
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), case);
        assert_ne!(case, unknown);
    }
    let newer: T = serde_json::from_str(&format!("\"{NEWER}\"")).unwrap();
    assert_eq!(newer, unknown);
    assert_eq!(serde_json::to_string(&unknown).unwrap(), "\"unknown\"");
    assert_eq!(word(unknown), "unknown");
}

#[test]
fn each_open_enum_writes_its_words_and_reads_any_other_as_unknown() {
    macro_rules! check_open {
        ($($ty:ty),+ $(,)?) => {
            $(open(<$ty>::KNOWN, <$ty>::Unknown, <$ty>::as_str);)+
        };
    }
    check_open!(
        Provider,
        ClientMode,
        Family,
        Source,
        CreditsReason,
        CannotServe,
        SwitchReason,
        AccountErrorCode,
        ServeHow,
        WaitKind,
        PoolReply,
        PassedOverWhy,
        AdvisorEligibility,
        AuthKind,
        DistributionMode,
        AdaptiveScoring,
        ThresholdKey,
        BucketSource,
        SignInStep,
        SignInOutcome,
        SignInFailure,
        BucketName,
        RestEnd,
        MoveReason,
        SignInEnd,
        ErrorCode,
        AccountChoiceKind,
        ModelChoiceKind,
        ReserveOthers,
        OnUnavailable,
        Role,
        RuleEndReason,
        UsageGroupBy,
        UsageWindow,
    );
    // The provider's own word for a verdict the server does not know is
    // `unknown` too, and reads as the same case.
    open(
        &[Verdict::Allowed, Verdict::AllowedWarning, Verdict::Rejected],
        Verdict::Unknown,
        Verdict::as_str,
    );
}

/// The reason of a switch shares its first words with the reasons an
/// account cannot serve, so that a consumer reads either the same way.
#[test]
fn the_reason_of_a_switch_has_every_word_of_a_reason_an_account_cannot_serve() {
    let reasons: Vec<&str> = SwitchReason::KNOWN
        .iter()
        .map(|reason| reason.as_str())
        .collect();
    let cannot: Vec<&str> = CannotServe::KNOWN
        .iter()
        .map(|reason| reason.as_str())
        .collect();
    assert_eq!(reasons[..cannot.len()], cannot[..]);
    assert_eq!(
        reasons[cannot.len()..],
        ["outranked_by_priority", "outranked_by_reset"]
    );
}
