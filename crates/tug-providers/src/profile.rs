//! The profile of the account a token belongs to: who it is and its plan.

use std::fmt;

use http::{StatusCode, Uri};
use serde_json::Value;
use tug_domain::{Plan, Text};

use crate::identity::{AccountUuid, Identity, OrgUuid};
use crate::token::{AccessToken, AuthRequest, get_with, url_at};

/// Where a token's profile is read.
pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// The path of [`PROFILE_URL`].
const PROFILE_PATH: &str = "/api/oauth/profile";

/// Where a token's profile is read at `origin`, which stands in for the
/// provider's API under `test.upstream`, so that the code that wires a test
/// names no path of the provider. At the provider's own origin it is
/// [`PROFILE_URL`].
#[must_use]
pub fn profile_url(origin: &Uri) -> Uri {
    url_at(origin, PROFILE_PATH)
}

/// Who an account is and what plan it has, as its profile says. Its `Debug`
/// leaves the email address out.
#[derive(Clone, PartialEq, Eq)]
pub struct Profile {
    identity: Identity,
    email: Option<Text>,
    plan: Plan,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("identity", &self.identity)
            .field("email", &self.email.as_ref().map(|_| "[redacted]"))
            .field("plan", &self.plan)
            .finish()
    }
}

impl Profile {
    /// Builds a profile from its parts (used by both Anthropic profile reads
    /// and Codex `id_token` decoding).
    #[must_use]
    pub fn from_parts(identity: Identity, email: Option<Text>, plan: Plan) -> Profile {
        Profile {
            identity,
            email,
            plan,
        }
    }

    /// The account's UUID and its organization.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The account's email address, cleaned: an account is named after it
    /// unless the operator names it.
    #[must_use]
    pub fn email(&self) -> Option<&Text> {
        self.email.as_ref()
    }

    /// The plan.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Whether the profile identifies the account well enough to name it with
    /// no name given: it has the account's UUID or its email.
    #[must_use]
    pub fn identifies(&self) -> bool {
        self.identity.account().is_some() || self.email.is_some()
    }
}

/// What the profile endpoint answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileReply {
    /// The profile.
    Profile(Profile),
    /// Any other answer.
    Refused {
        /// The reply's status.
        status: StatusCode,
        /// The body's `error.message`, else its first 200 characters, cleaned.
        detail: Option<Text>,
    },
}

impl ProfileReply {
    /// Whether the answer proves the token is dead: a 401 and nothing else. A
    /// 403 comes for a good token from an unexpected region or under an
    /// organization's policy, and a new token would meet it too.
    #[must_use]
    pub fn rejects_token(&self) -> bool {
        match self {
            ProfileReply::Refused { status, .. } => *status == StatusCode::UNAUTHORIZED,
            ProfileReply::Profile(_) => false,
        }
    }
}

/// The request for `token`'s profile at `url`, normally [`PROFILE_URL`]: a
/// `GET` with the bearer and no other header.
#[must_use]
pub fn profile_request(token: &AccessToken, url: &Uri) -> AuthRequest {
    get_with(token, url)
}

/// What the profile endpoint's reply with `status` and `body` says.
#[must_use]
pub fn read_profile(status: StatusCode, body: &[u8]) -> ProfileReply {
    let data = serde_json::from_slice::<Value>(body).ok();
    match data {
        Some(data) if status.is_success() => ProfileReply::Profile(profile(&data)),
        Some(_) | None if status.is_success() => ProfileReply::Refused {
            status,
            detail: Text::new("the profile is not JSON"),
        },
        data => ProfileReply::Refused {
            status,
            detail: data
                .as_ref()
                .and_then(|data| data.pointer("/error/message"))
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .and_then(Text::new)
                .or_else(|| Text::new(&String::from_utf8_lossy(body))),
        },
    }
}

/// Extracts identity, email, and plan fields from an Anthropic profile JSON
/// object, treating fields of the wrong JSON type as absent.
fn profile(data: &Value) -> Profile {
    let text = |pointer: &str| {
        data.pointer(pointer)
            .and_then(Value::as_str)
            .and_then(Text::new)
    };
    let flag = |pointer: &str| data.pointer(pointer).and_then(Value::as_bool);
    let id = |pointer: &str| data.pointer(pointer).and_then(Value::as_str);
    Profile {
        identity: Identity::new(
            id("/account/uuid").and_then(|raw| AccountUuid::try_from(raw).ok()),
            id("/organization/uuid").and_then(|raw| OrgUuid::try_from(raw).ok()),
            text("/organization/name"),
        ),
        email: text("/account/email"),
        plan: Plan::new(
            text("/organization/organization_type"),
            text("/organization/rate_limit_tier"),
            text("/organization/seat_tier"),
            flag("/account/has_claude_max"),
            flag("/account/has_claude_pro"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../../fixtures/anthropic/sign-in.json")).unwrap()
    }

    #[test]
    fn the_fixtures_profile_reads_into_identity_email_and_plan() {
        // fixtures/anthropic/sign-in.json "profile" fixture covers every
        // profile field Tug reads.
        let fixture = fixture();
        let ProfileReply::Profile(profile) = read_profile(
            StatusCode::OK,
            fixture["profile"]["body"].as_str().unwrap().as_bytes(),
        ) else {
            panic!("no profile");
        };
        let identity = profile.identity();
        let read = [
            identity.account().map(AccountUuid::as_str),
            identity.org().map(OrgUuid::as_str),
            identity.org_name().map(Text::as_str),
            profile.email().map(Text::as_str),
            profile.plan().organization_type().map(Text::as_str),
            profile.plan().rate_limit_tier().map(Text::as_str),
            profile.plan().seat_tier().map(Text::as_str),
        ];
        let want = [
            "account-ada",
            "org-1",
            "Acme",
            "ada@example.com",
            "claude_team",
            "default_raven",
            "team_standard",
        ];
        assert_eq!(read, want.map(Some));
        assert_eq!(
            (profile.plan().max(), profile.plan().pro()),
            (Some(true), Some(false))
        );
        assert!(profile.identifies());
        let shown = format!("{profile:?} {profile:#?}");
        assert!(!shown.contains("ada@example.com"), "{shown}");
    }

    #[test]
    fn a_refused_profile_keeps_its_status_and_a_clean_detail() {
        let fixture = fixture();
        let body = fixture["profile_refused"]["body"].as_str().unwrap();
        let reply = read_profile(StatusCode::UNAUTHORIZED, body.as_bytes());
        assert!(reply.rejects_token());
        assert_eq!(
            reply,
            ProfileReply::Refused {
                status: StatusCode::UNAUTHORIZED,
                detail: Text::new("invalid bearer token")
            }
        );
        let forbidden = read_profile(StatusCode::FORBIDDEN, b"Request not allowed\x1b[2J");
        assert!(!forbidden.rejects_token());
        assert_eq!(
            forbidden,
            ProfileReply::Refused {
                status: StatusCode::FORBIDDEN,
                detail: Text::new("Request not allowed")
            }
        );
    }

    #[test]
    fn hostile_fields_are_cleaned_or_dropped() {
        let body = r#"{"account":{"uuid":"a/../b","email":"ada@example.com~u001b[2J~n","has_claude_max":"yes"},"organization":{"uuid":7,"name":"Acme~u202e"}}"#
            .replace('~', "\\");
        let body = body.as_bytes();
        let ProfileReply::Profile(profile) = read_profile(StatusCode::OK, body) else {
            panic!("no profile");
        };
        assert_eq!(profile.identity().account(), None);
        assert_eq!(profile.identity().org(), None);
        assert_eq!(
            profile.identity().org_name().map(Text::as_str),
            Some("Acme")
        );
        assert_eq!(profile.email().map(Text::as_str), Some("ada@example.com"));
        assert_eq!(profile.plan().max(), None);
        assert!(profile.identifies());
        let nobody = read_profile(StatusCode::OK, b"{}");
        assert!(matches!(nobody, ProfileReply::Profile(ref profile) if !profile.identifies()));
    }

    /// The profile is read on the origin a test names in place of the
    /// provider's, at the provider's path. `test.upstream` is an origin with
    /// a path of `/` at most, and either form gives the same address.
    #[test]
    fn the_profile_is_read_at_the_origin_a_test_names() {
        let own = Uri::from_static(crate::API_ORIGIN);
        assert_eq!(profile_url(&own), Uri::from_static(PROFILE_URL));
        for origin in ["http://127.0.0.1:8080", "http://127.0.0.1:8080/"] {
            assert_eq!(
                profile_url(&origin.parse().unwrap()),
                "http://127.0.0.1:8080/api/oauth/profile",
                "{origin}"
            );
        }
    }

    #[test]
    fn the_request_carries_the_bearer_alone() {
        let token = AccessToken::new("fake-access-c-1").unwrap();
        let request = profile_request(&token, &Uri::from_static(PROFILE_URL)).into_http();
        assert_eq!(request.method(), http::Method::GET);
        assert_eq!(request.headers().len(), 1);
        assert_eq!(request.headers()["authorization"], "Bearer fake-access-c-1");
    }
}
