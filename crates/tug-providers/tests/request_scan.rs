//! Scans 500 truncated and malformed request bodies from
//! `fixtures/anthropic/request-scan.json` and verifies model, stream flag,
//! advisor, thread, conversation digest, and UUID splicing behavior.
//!
//! Tug enforces three stricter invariants when scanning requests: JSON escapes
//! are decoded, duplicate routed keys are rejected, and account UUIDs are
//! spliced only over complete 36-byte UUIDs. The 34 truncated-UUID cases
//! listed below stay unmodified because of the third invariant.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Value;
use tug_domain::MessageId;
use tug_domain::Model;
use tug_providers::{
    AccessToken, AccountUuid, OutgoingBody, RequestFacts, Thread, WirePolicy, prepare, read_request,
};

const NEW_UUID: &str = "11111111-2222-3333-4444-555555555555";

/// The cases whose body ends inside the account UUID, fewer than 36 bytes after
/// `account_uuid\":\"`: the case's index in the fixture, and the bytes its body
/// ends with. Tug splices only over a whole UUID, so each goes up as it came.
/// This is the deliberate difference of `upstream/uuid.rs`, and these are all
/// the cases where the two now differ.
const CUT_INSIDE_THE_UUID: [(usize, &str); 34] = [
    (3, "4c39"),
    (19, "4c39e915-eb47-45"),
    (26, "4c39e915-eb47"),
    (27, "4c39e915-eb47-450d-9bf4-"),
    (45, "4c39e915-eb47-450d-9"),
    (67, "4c39e915-eb47-450d-9bf4-4"),
    (97, "4c39e915-eb4"),
    (115, "4c3"),
    (119, "4c39e915-eb47-450d"),
    (142, "4c39e915"),
    (147, "4c"),
    (175, "4c39e915-eb47-"),
    (181, "4"),
    (190, "4c39e915-eb47-450d-9"),
    (198, "4c39e915-eb47-450d-9bf"),
    (278, "4c"),
    (294, "4c39e915-"),
    (295, "4c39e91"),
    (297, "4c39e915-e"),
    (327, "4c39e915-eb47-450d-9bf4-4cbbcd"),
    (333, "4c3"),
    (335, "4c39e915-eb47-450d-9"),
    (362, "4c39e915-eb47-450d-9bf4-4cbbcd"),
    (378, "4c39e915"),
    (385, "4c39e915-eb47-450d-9bf4-4cbb"),
    (398, "4c39e"),
    (403, "4c39e915-eb47-450d-9bf4"),
    (406, "4c39e915-eb47-450d"),
    (417, "4c39e915-eb47-450d-9bf4-4c"),
    (426, "4c39e915-eb47-450d-9"),
    (445, "4c39e915-eb47-"),
    (474, "4c3"),
    (477, "4c39e915-eb47-450d-9bf4-4cbbcd049"),
    (487, "4c39e915-eb47-450d-9bf4-4cbbc"),
];

fn cases() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/anthropic/request-scan.json"
    ))
    .unwrap();
    fixture["cases"].as_array().unwrap().clone()
}

fn thread_of(case: &Value) -> Thread {
    match &case["thread"] {
        Value::Null => Thread::None,
        Value::String(_) => Thread::Create,
        other @ (Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            match other["continues"].as_str().unwrap() {
                // An empty ID is falsy.
                "" => Thread::Create,
                id => Thread::Continue(MessageId::try_from(id).ok()),
            }
        }
    }
}

/// The model a body that names `raw` and nothing else is read as: how the
/// scanner reads a model Tug found, its ID cleaned and its family told.
fn model(raw: &str) -> Option<Model> {
    let body = serde_json::json!({ "model": raw }).to_string();
    read_request(&HeaderMap::new(), body.as_bytes())
        .unwrap()
        .model()
        .cloned()
}

fn facts(body: &str) -> RequestFacts {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static("0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b"),
    );
    read_request(&headers, body.as_bytes()).unwrap()
}

#[test]
fn each_body_reads_as_expected() {
    let cases = cases();
    assert_eq!(cases.len(), 500);
    for case in &cases {
        let body = case["body"].as_str().unwrap();
        let facts = facts(body);
        let want_model = case["model"].as_str().and_then(model);
        let want_advisor = case["advisor"].as_str().and_then(model);
        assert_eq!(facts.model(), want_model.as_ref(), "model of {body:?}");
        assert_eq!(
            facts.streams(),
            case["stream"].as_bool().unwrap(),
            "stream of {body:?}"
        );
        assert_eq!(
            facts.advisor(),
            want_advisor.as_ref(),
            "advisor of {body:?}"
        );
        assert_eq!(facts.thread(), &thread_of(case), "thread of {body:?}");
        let digest = facts.digest().map(|digest| digest.to_string());
        assert_eq!(
            digest.as_deref(),
            case["digest"].as_str(),
            "digest of {body:?}"
        );
    }
}

#[test]
fn each_body_gets_the_uuid_in_place_unless_cut_short() {
    let token = AccessToken::new("token").unwrap();
    let account = AccountUuid::try_from(NEW_UUID).unwrap();
    for (index, case) in cases().iter().enumerate() {
        let body = case["body"].as_str().unwrap();
        // Not a messages path, so the repair leaves the body alone.
        let outgoing = OutgoingBody::new(
            "/v1/x",
            &HeaderMap::new(),
            Bytes::copy_from_slice(body.as_bytes()),
        );
        let upstream = prepare(
            &Method::POST,
            &HeaderMap::new(),
            &outgoing,
            &token,
            Some(&account),
            WirePolicy::default(),
        );
        let sent: Vec<u8> = upstream
            .into_parts()
            .1
            .into_chunks()
            .flat_map(|chunk| chunk.to_vec())
            .collect();
        let expected = case["patched"].as_str().unwrap_or(body);
        let cut = CUT_INSIDE_THE_UUID.iter().find(|(at, _)| *at == index);
        let want = match cut {
            Some((_, tail)) => {
                assert!(
                    body.ends_with(&format!(r#"account_uuid\":\"{tail}"#)),
                    "{index}"
                );
                assert_ne!(expected, body, "{index}");
                body
            }
            None => expected,
        };
        assert_eq!(sent, want.as_bytes(), "patch of case {index}, {body:?}");
    }
}
