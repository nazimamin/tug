//! A sign-in: the body of `POST /v1/logins` as the core's new sign-in, and
//! the core's `Started`, `SignInView`, `Stage` and `Failure` as the
//! protocol's types.
//!
//! The two links of a browser sign-in are in the reply that starts it and
//! in no other, and nothing here logs them. A failure's detail is built
//! from text the core has already made safe.

use tug_core::{
    Failure, Imported, Method, RoutingUrl, SignInRouting, SignInStep, SignInView, Stage, Started,
};
use tug_protocol::{
    ErrorCode, NewSignIn, Secret, SignIn, SignInFailure, SignInMethod, SignInOutcome,
    SignInStarted, SignInState, Text,
};

use super::account::name as account_name;
use super::problem::invalid_credential;
use super::{timestamp, unsupported};
use crate::reply::Refused;

/// `POST /v1/logins`: the sign-in to start. A name the core refuses is a
/// 400 `invalid_name`, and a credential it refuses a 400
/// `invalid_credential` that names the token.
pub(crate) fn new_sign_in(new: NewSignIn) -> Result<(tug_core::NewSignIn, SignInRouting), Refused> {
    let NewSignIn {
        provider,
        name,
        method,
        routing,
    } = new;
    let routing = match routing {
        None => SignInRouting::Keep,
        Some(secret) => match RoutingUrl::parse(secret.expose()) {
            Ok(Some(url)) => SignInRouting::Set(url),
            Ok(None) => SignInRouting::Clear,
            Err(err) => {
                return Err(Refused::new(
                    ErrorCode::InvalidRouting,
                    Some(Text::new(&err)),
                ));
            }
        },
    };
    let provider = match provider {
        None | Some(tug_protocol::Provider::Anthropic) => tug_domain::Provider::Anthropic,
        Some(tug_protocol::Provider::Codex) => tug_domain::Provider::Codex,
        Some(_) => return Err(unsupported("this server does not serve that provider")),
    };
    let name = name.as_deref().map(account_name).transpose()?;
    let method = match method {
        SignInMethod::Browser => Method::Browser,
        SignInMethod::Paste => Method::Paste,
        SignInMethod::LongLived => Method::LongLived,
        SignInMethod::Credential {
            credential,
            identity,
        } => {
            let millis =
                |at: tug_protocol::Timestamp| tug_core::Time::from_millis(at.unix_millis());
            let mut imported = Imported::new(
                credential.access_token.expose(),
                credential.refresh_token.as_ref().map(Secret::expose),
                millis(credential.expires_at),
                credential.refresh_expires_at.map(millis),
            )
            .map_err(invalid_credential)?;
            if provider == tug_domain::Provider::Codex
                && let Some(id) = identity
            {
                imported = imported
                    .with_codex_identity(
                        id.codex_account_id.as_deref(),
                        id.codex_user_id.as_deref(),
                        id.email.as_deref(),
                        id.codex_plan_type.as_deref(),
                    )
                    .map_err(invalid_credential)?;
            }
            Method::Tokens(imported)
        }
        _ => return Err(unsupported("this server does not know that method")),
    };
    Ok((
        tug_core::NewSignIn {
            provider,
            name,
            method,
        },
        routing,
    ))
}

/// The reply of `POST /v1/logins`: the sign-in and, for a browser sign-in,
/// its two links, given this once.
pub(crate) fn started(started: &Started) -> SignInStarted {
    let links = started.links.as_ref();
    SignInStarted {
        sign_in: one(&started.view),
        url: links.map(|links| Secret::new(links.manual())),
        browser_url: links.and_then(|links| links.browser()).map(Secret::new),
    }
}

/// A sign-in as it stands, the reply of `GET /v1/logins/{id}` and of
/// `POST /v1/logins/{id}/code`.
pub(crate) fn one(view: &SignInView) -> SignIn {
    SignIn {
        id: u64::from(view.id),
        renewed: view.renewed,
        state: state(&view.stage),
    }
}

fn state(stage: &Stage) -> SignInState {
    match stage {
        Stage::Waiting { gives_up_at } => SignInState::Waiting {
            gives_up_at: timestamp(*gives_up_at),
        },
        Stage::Finishing(step) => SignInState::Finishing {
            step: self::step(*step),
        },
        Stage::SignedIn(signed) => SignInState::SignedIn {
            account: Box::new(super::account::one(&signed.account)),
            outcome: if signed.added {
                SignInOutcome::Added
            } else {
                SignInOutcome::Updated
            },
            unidentified: signed.unidentified.as_ref().map(text),
        },
        Stage::Failed(failure) => SignInState::Failed {
            reason: reason(failure),
            detail: detail(failure),
        },
        Stage::Cancelled => SignInState::Cancelled,
    }
}

fn step(step: SignInStep) -> tug_protocol::SignInStep {
    match step {
        SignInStep::Exchanging => tug_protocol::SignInStep::Exchanging,
        SignInStep::Identifying => tug_protocol::SignInStep::Identifying,
        SignInStep::Saving => tug_protocol::SignInStep::Saving,
    }
}

fn reason(failure: &Failure) -> SignInFailure {
    match failure {
        Failure::TimedOut => SignInFailure::TimedOut,
        Failure::RefusedByProvider { .. } => SignInFailure::RefusedByProvider,
        Failure::CodeRefused { .. } => SignInFailure::CodeRefused,
        Failure::TokenEndpointUnreachable(_) => SignInFailure::TokenEndpointUnreachable,
        Failure::NoToken => SignInFailure::NoToken,
        Failure::ShortLivedGrant { .. } => SignInFailure::ShortLivedGrant,
        Failure::TokenRejected => SignInFailure::TokenRejected,
        Failure::NotIdentified { .. } => SignInFailure::NotIdentified,
        Failure::NameTaken => SignInFailure::NameTaken,
        Failure::NotSaved => SignInFailure::NotSaved,
        Failure::OlderThanOnFile => SignInFailure::OlderThanOnFile,
        Failure::Stopped => SignInFailure::Stopped,
    }
}

/// A failure's one `detail`, which the command line prints inside a sentence of
/// its own (`failed` in `crates/tug-cli/src/login.rs`): the token endpoint's
/// status, the provider's error and its description, the fixed sentence of why
/// the token endpoint could not be reached, or the profile endpoint's status
/// and message. Nothing of the token endpoint's reply but its status is ever
/// kept.
fn detail(failure: &Failure) -> Option<Text> {
    match failure {
        Failure::CodeRefused { status } => Some(Text::new(&format!("HTTP {status}"))),
        Failure::RefusedByProvider { error, description } => {
            let joined = match (error, description) {
                (Some(error), Some(description)) => format!("{error} ({description})"),
                (Some(error), None) => error.to_string(),
                (None, Some(description)) => format!("({description})"),
                (None, None) => return None,
            };
            Some(Text::new(&joined))
        }
        Failure::TokenEndpointUnreachable(cause) => Some(Text::new(&cause.to_string())),
        Failure::NotIdentified { detail } => detail.as_ref().map(text),
        Failure::ShortLivedGrant { detail } => Some(text(detail)),
        Failure::TimedOut
        | Failure::NoToken
        | Failure::TokenRejected
        | Failure::NameTaken
        | Failure::OlderThanOnFile
        | Failure::NotSaved
        | Failure::Stopped => None,
    }
}

/// The core's text, made safe where it entered, as the protocol's.
fn text(text: &tug_domain::Text) -> Text {
    Text::new(text.as_str())
}

#[cfg(test)]
mod tests {
    use tug_providers::Cause;

    use super::*;

    /// The core's text: `None` for an empty one.
    fn safe(text: &str) -> Option<tug_domain::Text> {
        tug_domain::Text::new(text)
    }

    /// The command line frames each detail in a sentence of its own:
    /// `the token endpoint did not accept the code (HTTP <status>)`, `the
    /// sign-in was refused: <error> (<description>)`, `the token endpoint
    /// could not be reached (<cause>)` and `could not identify the account
    /// (<detail>)`. Every other failure has none.
    #[test]
    fn a_failures_detail_is_the_one_the_command_line_frames() {
        let refused = |error: &str, description: &str| Failure::RefusedByProvider {
            error: safe(error),
            description: safe(description),
        };
        let cases = [
            (Failure::CodeRefused { status: 400 }, Some("HTTP 400")),
            (
                refused("access_denied", "the person said no"),
                Some("access_denied (the person said no)"),
            ),
            (refused("access_denied", ""), Some("access_denied")),
            (
                refused("", "the person said no"),
                Some("(the person said no)"),
            ),
            (refused("", ""), None),
            (
                Failure::TokenEndpointUnreachable(Cause::ConnectionRefused),
                Some("the upstream refused the connection"),
            ),
            (
                Failure::NotIdentified {
                    detail: safe("HTTP 503: {}"),
                },
                Some("HTTP 503: {}"),
            ),
            (Failure::NotIdentified { detail: None }, None),
            (Failure::TimedOut, None),
            (Failure::NoToken, None),
            (Failure::TokenRejected, None),
            (Failure::NameTaken, None),
            (Failure::NotSaved, None),
            (Failure::OlderThanOnFile, None),
            (Failure::Stopped, None),
        ];
        for (failure, expected) in cases {
            let detail = detail(&failure);
            assert_eq!(detail.as_ref().map(Text::as_str), expected, "{failure:?}");
        }
    }
}
