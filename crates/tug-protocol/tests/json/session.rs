//! `GET /v1/sessions`.

use tug_protocol::{
    AccountRef, CannotServe, DecisionAnswer, Family, LastDecision, PassedOver, PassedOverWhy,
    PoolReply, ServeHow, Session, SessionList, SessionModel, Tokens, WaitKind,
};

use crate::account::WORK;
use crate::{Reply, at, line, reply, shape};

fn work() -> AccountRef {
    AccountRef {
        id: WORK,
        name: Some("work".into()),
    }
}

pub fn session_list() -> SessionList {
    let busy = Session {
        id: "a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c".into(),
        launch: Some(1_795_858_200_004),
        folder: Some("/work/tug".into()),
        title: Some("Port the session list".into()),
        first_seen: at("2026-11-28T09:00:00Z"),
        last_seen: at("2026-11-28T09:29:00Z"),
        active: true,
        in_flight: 1,
        requests: 42,
        conversations: 5,
        models: vec![
            SessionModel {
                model: "claude-opus-5".into(),
                family: Family::Opus,
                account: Some(work()),
                placed_at: Some(at("2026-11-28T09:00:05Z")),
                requests: 40,
                tokens: Tokens {
                    input: 1_200,
                    output: 3_400,
                    cache_read: 250_000,
                    cache_creation: 18_000,
                },
            },
            SessionModel {
                model: "claude-haiku-5".into(),
                family: Family::Haiku,
                account: None,
                placed_at: None,
                requests: 2,
                tokens: Tokens::default(),
            },
        ],
        last_decision: Some(LastDecision {
            at: at("2026-11-28T09:29:00Z"),
            answer: DecisionAnswer::Serve {
                account: work(),
                how: ServeHow::Moved,
            },
            passed_over: vec![PassedOver {
                account: AccountRef {
                    id: 1_795_858_200_002,
                    name: Some("spare".into()),
                },
                why: PassedOverWhy::Cannot,
                reason: Some(CannotServe::Resting),
            }],
        }),
        starved: 0,
    };
    let quiet = Session {
        id: "0d1e2f3a-4b5c-4d6e-8f70-8192a3b4c5d6".into(),
        launch: None,
        folder: None,
        title: None,
        first_seen: at("2026-11-28T08:00:00Z"),
        last_seen: at("2026-11-28T08:10:00Z"),
        active: false,
        in_flight: 0,
        requests: 3,
        conversations: 1,
        models: Vec::new(),
        last_decision: Some(LastDecision {
            at: at("2026-11-28T08:10:00Z"),
            answer: DecisionAnswer::Wait {
                until: at("2026-11-28T10:00:00Z"),
                wait: WaitKind::Hold,
            },
            passed_over: Vec::new(),
        }),
        starved: 2,
    };
    SessionList {
        sessions: vec![busy, quiet],
        last_event: "7f3a09c2:12".into(),
    }
}

const SESSION_LIST: &str = r#"{
  "sessions": [
    {
      "id": "a3c9e1f0-5b6d-4e2a-9c1b-7d8e9f0a1b2c",
      "launch": 1795858200004,
      "folder": "/work/tug",
      "title": "Port the session list",
      "first_seen": "2026-11-28T09:00:00.000Z",
      "last_seen": "2026-11-28T09:29:00.000Z",
      "active": true,
      "in_flight": 1,
      "requests": 42,
      "conversations": 5,
      "models": [
        {
          "model": "claude-opus-5",
          "family": "opus",
          "account": {
            "id": 1795858200001,
            "name": "work"
          },
          "placed_at": "2026-11-28T09:00:05.000Z",
          "requests": 40,
          "tokens": {
            "input": 1200,
            "output": 3400,
            "cache_read": 250000,
            "cache_creation": 18000
          }
        },
        {
          "model": "claude-haiku-5",
          "family": "haiku",
          "account": null,
          "placed_at": null,
          "requests": 2,
          "tokens": {
            "input": 0,
            "output": 0,
            "cache_read": 0,
            "cache_creation": 0
          }
        }
      ],
      "last_decision": {
        "at": "2026-11-28T09:29:00.000Z",
        "answer": {
          "kind": "serve",
          "account": {
            "id": 1795858200001,
            "name": "work"
          },
          "how": "moved"
        },
        "passed_over": [
          {
            "account": {
              "id": 1795858200002,
              "name": "spare"
            },
            "why": "cannot",
            "reason": "resting"
          }
        ]
      },
      "starved": 0
    },
    {
      "id": "0d1e2f3a-4b5c-4d6e-8f70-8192a3b4c5d6",
      "launch": null,
      "folder": null,
      "title": null,
      "first_seen": "2026-11-28T08:00:00.000Z",
      "last_seen": "2026-11-28T08:10:00.000Z",
      "active": false,
      "in_flight": 0,
      "requests": 3,
      "conversations": 1,
      "models": [],
      "last_decision": {
        "at": "2026-11-28T08:10:00.000Z",
        "answer": {
          "kind": "wait",
          "until": "2026-11-28T10:00:00.000Z",
          "wait": "hold"
        },
        "passed_over": []
      },
      "starved": 2
    }
  ],
  "last_event": "7f3a09c2:12"
}"#;

pub fn refused() -> LastDecision {
    LastDecision {
        at: at("2026-11-28T09:31:00Z"),
        answer: DecisionAnswer::Refuse {
            reply: PoolReply::Exhausted,
        },
        passed_over: vec![PassedOver {
            account: work(),
            why: PassedOverWhy::Tried,
            reason: None,
        }],
    }
}

pub fn shapes() {
    shape(&session_list(), SESSION_LIST);
    line(
        &refused(),
        r#"{"at":"2026-11-28T09:31:00.000Z","answer":{"kind":"refuse","reply":"exhausted"},"passed_over":[{"account":{"id":1795858200001,"name":"work"},"why":"tried","reason":null}]}"#,
    );
}

/// The session list with the pool's own answer as the second session's
/// last decision.
pub fn refusing() -> SessionList {
    let mut refusing = session_list();
    refusing.sessions[1].last_decision = Some(refused());
    refusing
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("session list", &session_list()),
        reply("session list with a refusal", &refusing()),
    ]
}
