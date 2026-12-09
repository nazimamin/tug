//! Core error to RFC 9457 `Problem` mappings.
//!
//! Problem details always identify accounts by numeric ID rather than name,
//! because account names are often email addresses.

use tug_protocol::{ErrorCode, Text};

use crate::reply::Refused;

/// The refusal of a credential the core cannot read. Its detail names the
/// field, never its value.
pub(crate) fn invalid_credential(error: tug_core::Error) -> Refused {
    let detail = if let tug_core::Error::Credential(field) = error {
        Some(Text::new(&format!("its {field} cannot be used")))
    } else {
        None
    };
    Refused::new(ErrorCode::InvalidCredential, detail)
}

/// The core's refusal of a change, as the problem its reply carries. An
/// error inside the server is logged with its cause, for `what`, and its
/// reply says nothing more than `internal`.
pub(crate) fn refusal(what: &str, error: tug_core::Error) -> Refused {
    let code = match &error {
        tug_core::Error::Domain(tug_domain::Error::NameTaken) => ErrorCode::NameTaken,
        tug_core::Error::Domain(tug_domain::Error::InvalidName) => ErrorCode::InvalidName,
        // The ID came from the caller, so repeating it adds no information,
        // and account names are never enumerated in error details.
        tug_core::Error::Domain(tug_domain::Error::UnknownAccount(_)) => ErrorCode::UnknownAccount,
        tug_core::Error::Credential(_) => return invalid_credential(error),
        tug_core::Error::UnknownLaunch(launch) => {
            let detail = format!("launch {launch} has ended or was never registered");
            return Refused::new(ErrorCode::UnknownLaunch, Some(Text::new(&detail)));
        }
        tug_core::Error::UnknownProfile(profile) => {
            let detail = format!("profile {profile}");
            return Refused::new(ErrorCode::UnknownProfile, Some(Text::new(&detail)));
        }
        tug_core::Error::Domain(tug_domain::Error::AccountCordoned(account)) => {
            let detail = format!("account {account} is cordoned");
            return Refused::new(ErrorCode::AccountCordoned, Some(Text::new(&detail)));
        }
        tug_core::Error::Domain(tug_domain::Error::RuleOverlap {
            account,
            holder,
            models,
        }) => {
            let detail = overlap_detail(*account, holder, models);
            return Refused::new(ErrorCode::RuleOverlap, Some(Text::new(&detail)));
        }
        tug_core::Error::Domain(tug_domain::Error::UnknownRule(rule)) => {
            let detail = format!("rule {rule}");
            return Refused::new(ErrorCode::UnknownRule, Some(Text::new(&detail)));
        }
        tug_core::Error::Domain(tug_domain::Error::IncompatibleRule(why)) => {
            return Refused::new(ErrorCode::IncompatibleRule, Some(Text::new(why)));
        }
        tug_core::Error::Domain(
            tug_domain::Error::InvalidSessionId
            | tug_domain::Error::InvalidRuleId
            | tug_domain::Error::InvalidRuleName
            | tug_domain::Error::InvalidProfileName
            | tug_domain::Error::InvalidModelPattern,
        ) => {
            return Refused::new(ErrorCode::InvalidRule, Some(Text::new(&error.to_string())));
        }
        tug_core::Error::AccountExists(account) => {
            let detail = format!("account {account} is signed in as this account");
            return Refused::new(ErrorCode::AccountExists, Some(Text::new(&detail)));
        }
        tug_core::Error::ApiKeyProviderUnsupported => ErrorCode::ApiKeyProviderUnsupported,
        tug_core::Error::NotApiKeyAccount(account) => {
            let detail = format!("account {account}");
            return Refused::new(ErrorCode::NotApiKeyAccount, Some(Text::new(&detail)));
        }
        tug_core::Error::InvalidApiTarget(reason) => {
            return Refused::new(ErrorCode::InvalidApiTarget, Some(Text::new(reason)));
        }
        tug_core::Error::ProviderMismatch(reason) => {
            return Refused::new(ErrorCode::ProviderMismatch, Some(Text::new(reason)));
        }
        tug_core::Error::UpstreamFailed(reason) => {
            return Refused::new(ErrorCode::UpstreamFailed, Some(Text::new(reason)));
        }
        tug_core::Error::Callback(reason) => {
            return Refused::new(ErrorCode::CallbackError, Some(Text::new(reason)));
        }
        tug_core::Error::UnknownCallbackLogin(_) => ErrorCode::UnknownCallbackLogin,
        tug_core::Error::InvalidRouting(reason) => {
            return Refused::new(ErrorCode::InvalidRouting, Some(Text::new(reason)));
        }
        tug_core::Error::InvalidSignIn(reason) => {
            return Refused::new(ErrorCode::BadRequest, Some(Text::new(reason)));
        }
        // A table a removal left blocks a rename onto its name. The file passes
        // its check, so this is no `config_invalid`, and the detail would name
        // the table, which is a name.
        tug_core::Error::TableLeft => ErrorCode::ConfigTableExists,
        tug_core::Error::Stopping => ErrorCode::Stopping,
        tug_core::Error::NotSaved(not) => {
            tracing::error!(what, %not, "a change was not saved");
            ErrorCode::NotSaved
        }
        tug_core::Error::Config(config) => return config_refusal(what, config),
        tug_core::Error::UnknownSignIn(_) => ErrorCode::UnknownSignIn,
        tug_core::Error::SignInNotWaiting => ErrorCode::SignInNotWaiting,
        tug_core::Error::TooManySignIns => ErrorCode::TooManySignIns,
        tug_core::Error::Paste(refusal) => {
            let detail = Text::new(&refusal.to_string());
            return Refused::new(ErrorCode::PasteRefused, Some(detail));
        }
        tug_core::Error::CodexPaste(refusal) => {
            let detail = Text::new(&refusal.to_string());
            return Refused::new(ErrorCode::PasteRefused, Some(detail));
        }
        tug_core::Error::Domain(
            tug_domain::Error::DuplicateAccount(_)
            | tug_domain::Error::MissingSettings(_)
            | tug_domain::Error::DuplicateRule(_)
            | tug_domain::Error::InvalidDigest
            | tug_domain::Error::InvalidMessageId
            | tug_domain::Error::InvalidLink
            | tug_domain::Error::InvalidRatio
            | tug_domain::Error::InvalidCap
            | tug_domain::Error::InvalidMaxSpend
            | tug_domain::Error::InvalidCompactSettings
            | tug_domain::Error::InvalidAdaptiveConfig(_)
            | tug_domain::Error::InvalidExpiryRouting(_)
            | tug_domain::Error::InvalidRedeemPolicy(_)
            | tug_domain::Error::InvalidSessionAdvice(_)
            | tug_domain::Error::InvalidReading
            | tug_domain::Error::InvalidRamp,
        )
        | tug_core::Error::Net(_)
        | tug_core::Error::Random
        // A sign-in's port that cannot be bound is the server's own trouble:
        // the log names its kind, and the reply says no more.
        | tug_core::Error::Listen(_)
        | tug_core::Error::NoCredential => return Refused::internal(what, &error),
    };
    Refused::new(code, None)
}

/// Formats a `RuleOverlap` detail naming the account by its ID (never its
/// name), the holder, and the reserved model patterns.
fn overlap_detail(
    account: tug_core::AccountId,
    holder: &tug_core::RuleHolder,
    models: &[tug_core::ModelPattern],
) -> String {
    let who = match holder {
        tug_core::RuleHolder::Session(s) => format!("session {s}"),
        tug_core::RuleHolder::Launch(l) => format!("launch {l}"),
        tug_core::RuleHolder::Profile(p) => format!("profile {p}"),
    };
    if models.is_empty() {
        format!("account {account} is reserved by {who}")
    } else {
        let joined: Vec<&str> = models.iter().map(tug_core::ModelPattern::as_str).collect();
        format!(
            "account {account} ({}) is reserved by {who}",
            joined.join(", ")
        )
    }
}

/// The config file's refusal of an edit, as the problem its reply carries. The
/// detail of `config_invalid` is the check's error in its safe form, and the
/// detail of `config_locked` is the lock file's path. A failure of the disk is
/// logged in the safe form too, for `what`.
fn config_refusal(what: &str, error: &tug_core::ConfigError) -> Refused {
    use tug_core::ConfigError;
    let code = match error {
        ConfigError::Changed { .. } => ErrorCode::ConfigChanged,
        ConfigError::LockHeld { path, .. } => {
            let detail = Text::new(&path.display().to_string());
            return Refused::new(ErrorCode::ConfigLocked, Some(detail));
        }
        ConfigError::Syntax { .. }
        | ConfigError::UnknownKey { .. }
        | ConfigError::Invalid { .. }
        | ConfigError::Refused { .. }
        | ConfigError::SpacedName { .. }
        | ConfigError::RuleInvalid { .. }
        | ConfigError::NotLoopback { .. }
        | ConfigError::TestingOff { .. }
        | ConfigError::AccountExists { .. }
        | ConfigError::NotText { .. } => return config_invalid(&error.safe().to_string()),
        ConfigError::Lock { .. } | ConfigError::Read { .. } | ConfigError::Write { .. } => {
            tracing::error!(what, error = %error.safe(), "the config file was not written");
            ErrorCode::ConfigNotWritten
        }
        ConfigError::NoPath | ConfigError::NoStateDir => {
            return Refused::internal(what, error);
        }
    };
    Refused::new(code, None)
}

/// A config file that fails its check. `fault` is the check's error in its safe
/// form (`tug_config:Error:safe`), which names a key and what the key may hold,
/// writes an account's table as `accounts.<an account>` with the line and the
/// column of the fault, and never repeats a string value from the file: an
/// account's name is often an email address, and the full form keys its table
/// by it. The edit's refusal above makes it, and the reload hands on the one
/// the core made (`Reloaded:Refused`).
pub(crate) fn config_invalid(fault: &str) -> Refused {
    Refused::new(ErrorCode::ConfigInvalid, Some(Text::new(fault)))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    use super::*;

    /// Adding a credential that matches an existing account returns
    /// `409 account_exists` identifying the existing account by ID.
    #[test]
    fn a_sign_in_the_pool_holds_is_a_409_that_names_its_account() {
        let refused = refusal(
            "POST /v1/accounts",
            tug_core::Error::AccountExists(tug_core::AccountId::from(7)),
        );
        let detail = Text::new("account 7 is signed in as this account");
        assert_eq!(
            refused,
            Refused::new(ErrorCode::AccountExists, Some(detail))
        );
        assert_eq!(refused.into_response().status(), StatusCode::CONFLICT);
    }

    /// Sign-in startup failures (unavailable callback port or RNG error)
    /// return `500 internal` with no detail, logging the cause server-side.
    #[test]
    fn a_sign_in_the_server_cannot_start_is_a_500_internal() {
        let causes = [
            tug_core::Error::Listen(std::io::ErrorKind::AddrInUse),
            tug_core::Error::Random,
        ];
        for cause in causes {
            let refused = refusal("POST /v1/logins", cause);
            assert_eq!(refused, Refused::new(ErrorCode::Internal, None));
        }
    }

    /// The core gives up an edit of a file that changed under each of its
    /// three tries with the change as its error
    /// (`an_edit_gives_up_after_three_changes_and_writes_nothing` in
    /// `tug-core`), and the reply is `config_changed`, with no detail.
    #[test]
    fn a_file_that_kept_changing_under_an_edit_is_config_changed() {
        let changed = tug_core::ConfigError::Changed {
            path: std::path::PathBuf::from("/home/me/.config/tug/config.toml"),
        };
        let refused = refusal("an edit of the settings", tug_core::Error::Config(changed));
        assert_eq!(refused, Refused::new(ErrorCode::ConfigChanged, None));
        assert_eq!(refused.into_response().status(), StatusCode::CONFLICT);
    }
}
