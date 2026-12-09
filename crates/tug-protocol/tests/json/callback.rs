//! `/v1/callback` wire shapes, open-enum handling, and redaction checks.

use tug_protocol::{
    CallbackLogin, CallbackLoginRequest, CallbackLoginState, CallbackLogoutReply, CallbackStatus,
    CallbackSyncReply, CallbackSyncSummary, CallbackUser, Secret,
};

use crate::{Reply, at, line, reply};

pub fn status() -> CallbackStatus {
    CallbackStatus {
        signed_in: true,
        expired: false,
        user: Some(CallbackUser {
            id: Some("user-1".into()),
            email: Some("owner@example.com".into()),
            name: Some("Owner".into()),
        }),
        error: None,
        sync: CallbackSyncSummary {
            signed_in: true,
            last_sync_at: Some(at("2026-11-28T09:30:00Z")),
            last_error: None,
            rows: 3,
            tombstones: 1,
            sign_in_needed: 0,
            pending_removals: 0,
        },
    }
}

pub fn login_waiting() -> CallbackLogin {
    CallbackLogin {
        id: 1795858200007,
        state: CallbackLoginState::Waiting,
        url: Some(Secret::new("https://oid.jp/TEST01")),
        expires_at: Some(at("2026-11-28T09:45:00Z")),
        user: None,
        error: None,
    }
}

pub fn sync_reply() -> CallbackSyncReply {
    CallbackSyncReply {
        signed_in: true,
        adopted: 1,
        pushed: 0,
        created: 1,
        added: 0,
        evicted: 0,
        expired: 1,
        emptied: 0,
        rows: 2,
        last_sync_at: Some(at("2026-11-28T09:31:00Z")),
        last_error: Some("temporary error".into()),
    }
}

pub fn logout_reply() -> CallbackLogoutReply {
    CallbackLogoutReply {
        was_signed_in: true,
        revoked: true,
    }
}

pub fn shapes() {
    line(&CallbackLoginRequest { force: true }, r#"{"force":true}"#);
    line(&logout_reply(), r#"{"was_signed_in":true,"revoked":true}"#);
    let states = [
        (CallbackLoginState::Waiting, "waiting"),
        (CallbackLoginState::Succeeded, "succeeded"),
        (CallbackLoginState::Failed, "failed"),
        (CallbackLoginState::Cancelled, "cancelled"),
        (CallbackLoginState::AlreadySignedIn, "already_signed_in"),
    ];
    for (state, word) in states {
        line(&state, &format!("\"{word}\""));
    }
    let unknown: CallbackLoginState = serde_json::from_str("\"future_state\"").unwrap();
    assert_eq!(unknown, CallbackLoginState::Unknown);

    let st_dbg = format!("{:?}", status());
    assert!(!st_dbg.contains("owner@example.com"));
    assert!(st_dbg.contains("[redacted]"));

    let login_dbg = format!("{:?}", login_waiting());
    assert!(!login_dbg.contains("TEST01"));
    assert!(login_dbg.contains("[redacted]"));
}

pub fn replies() -> Vec<Reply> {
    vec![
        reply("callback status", &status()),
        reply("callback login", &login_waiting()),
        reply("callback sync", &sync_reply()),
    ]
}
