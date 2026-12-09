//! `POST /v1/logins` and the routes of one sign-in.

use tug_protocol::{
    NewCredential, NewSignIn, PastedCode, Secret, SignIn, SignInFailure, SignInMethod,
    SignInOutcome, SignInStarted, SignInState, SignInStep,
};

use crate::account::{self, WORK_JSON};
use crate::{BROWSER_LINK, CODE, LINK, Reply, at, line, nest, reply, shape};

/// A browser sign-in that names the account it adds.
pub fn new_browser() -> NewSignIn {
    NewSignIn {
        provider: None,
        name: Some("work".to_owned()),
        method: SignInMethod::Browser,
        routing: None,
    }
}

/// An import: the tokens are in hand, and the profile names the account.
pub fn new_credential() -> NewSignIn {
    NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Credential {
            credential: NewCredential {
                access_token: Secret::new("marked-access-token-0002"),
                refresh_token: None,
                expires_at: at("2026-11-28T15:33:20Z"),
                refresh_expires_at: None,
            },
            identity: None,
        },
        routing: None,
    }
}

pub fn waiting() -> SignIn {
    SignIn {
        id: 7,
        renewed: false,
        state: SignInState::Waiting {
            gives_up_at: at("2026-11-28T09:32:00Z"),
        },
    }
}

pub fn started() -> SignInStarted {
    SignInStarted {
        sign_in: waiting(),
        url: Some(Secret::new(LINK)),
        browser_url: Some(Secret::new(BROWSER_LINK)),
    }
}

const STARTED: &str = r#"{
  "sign_in": {
    "id": 7,
    "renewed": false,
    "state": "waiting",
    "gives_up_at": "2026-11-28T09:32:00.000Z"
  },
  "url": "marked-sign-in-link-0001",
  "browser_url": "marked-sign-in-link-0002"
}"#;

pub fn finishing() -> SignIn {
    SignIn {
        id: 7,
        renewed: false,
        state: SignInState::Finishing {
            step: SignInStep::Exchanging,
        },
    }
}

pub fn signed_in() -> SignIn {
    SignIn {
        id: 7,
        renewed: true,
        state: SignInState::SignedIn {
            account: Box::new(account::work()),
            outcome: SignInOutcome::Added,
            unidentified: None,
        },
    }
}

fn signed_in_json() -> String {
    format!(
        "{{\n  \"id\": 7,\n  \"renewed\": true,\n  \"state\": \"signed_in\",\n  \"account\": {},\n  \"outcome\": \"added\",\n  \"unidentified\": null\n}}",
        nest(WORK_JSON, 2)
    )
}

pub fn failed() -> SignIn {
    SignIn {
        id: 8,
        renewed: true,
        state: SignInState::Failed {
            reason: SignInFailure::NotIdentified,
            detail: Some("the profile answered 500".into()),
        },
    }
}

pub fn cancelled() -> SignIn {
    SignIn {
        id: 9,
        renewed: false,
        state: SignInState::Cancelled,
    }
}

pub fn shapes() {
    line(&new_browser(), r#"{"name":"work","method":"browser"}"#);
    line(
        &NewSignIn {
            provider: None,
            name: None,
            method: SignInMethod::Browser,
            routing: None,
        },
        r#"{"method":"browser"}"#,
    );
    line(
        &NewSignIn {
            provider: Some(tug_protocol::Provider::Codex),
            name: Some("codex-work".to_owned()),
            method: SignInMethod::Browser,
            routing: None,
        },
        r#"{"provider":"codex","name":"codex-work","method":"browser"}"#,
    );
    line(
        &NewSignIn {
            provider: None,
            name: Some("work".to_owned()),
            method: SignInMethod::Paste,
            routing: None,
        },
        r#"{"name":"work","method":"paste"}"#,
    );
    line(
        &NewSignIn {
            provider: None,
            name: Some("long".to_owned()),
            method: SignInMethod::LongLived,
            routing: None,
        },
        r#"{"name":"long","method":"long_lived"}"#,
    );
    line(
        &new_credential(),
        r#"{"method":"credential","credential":{"access_token":"marked-access-token-0002","refresh_token":null,"expires_at":"2026-11-28T15:33:20.000Z","refresh_expires_at":null}}"#,
    );
    shape(&started(), STARTED);
    line(
        &SignInStarted {
            sign_in: waiting(),
            url: None,
            browser_url: None,
        },
        r#"{"sign_in":{"id":7,"renewed":false,"state":"waiting","gives_up_at":"2026-11-28T09:32:00.000Z"},"url":null,"browser_url":null}"#,
    );
    line(
        &waiting(),
        r#"{"id":7,"renewed":false,"state":"waiting","gives_up_at":"2026-11-28T09:32:00.000Z"}"#,
    );
    line(
        &finishing(),
        r#"{"id":7,"renewed":false,"state":"finishing","step":"exchanging"}"#,
    );
    shape(&signed_in(), &signed_in_json());
    line(
        &failed(),
        r#"{"id":8,"renewed":true,"state":"failed","reason":"not_identified","detail":"the profile answered 500"}"#,
    );
    line(
        &cancelled(),
        r#"{"id":9,"renewed":false,"state":"cancelled"}"#,
    );
    line(
        &PastedCode {
            text: Secret::new(CODE),
        },
        r#"{"text":"marked-pasted-code-0001"}"#,
    );
    let steps = [
        (SignInStep::Exchanging, "exchanging"),
        (SignInStep::Identifying, "identifying"),
        (SignInStep::Saving, "saving"),
    ];
    for (step, word) in steps {
        line(&step, &format!("\"{word}\""));
    }
    let outcomes = [
        (SignInOutcome::Added, "added"),
        (SignInOutcome::Updated, "updated"),
    ];
    for (outcome, word) in outcomes {
        line(&outcome, &format!("\"{word}\""));
    }
    let failures = [
        (SignInFailure::TimedOut, "timed_out"),
        (SignInFailure::RefusedByProvider, "refused_by_provider"),
        (SignInFailure::CodeRefused, "code_refused"),
        (
            SignInFailure::TokenEndpointUnreachable,
            "token_endpoint_unreachable",
        ),
        (SignInFailure::NoToken, "no_token"),
        (SignInFailure::TokenRejected, "token_rejected"),
        (SignInFailure::NotIdentified, "not_identified"),
        (SignInFailure::NameTaken, "name_taken"),
        (SignInFailure::NotSaved, "not_saved"),
        (SignInFailure::Stopped, "stopped"),
        (SignInFailure::ShortLivedGrant, "short_lived_grant"),
    ];
    for (failure, word) in failures {
        line(&failure, &format!("\"{word}\""));
    }
}

/// The sign-ins that carry text. One that waits, finishes or was cancelled
/// holds words and times alone.
pub fn replies() -> Vec<Reply> {
    vec![
        reply("sign-in started", &started()),
        reply("sign-in signed in", &signed_in()),
        reply("sign-in failed", &failed()),
    ]
}
