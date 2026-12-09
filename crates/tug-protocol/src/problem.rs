//! Structured RFC 9457 error responses returned on every non-2xx reply.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::open::open_enum;
use crate::text::Text;

/// Structured RFC 9457 error body returned for every non-2xx control API
/// response (`application/problem+json`).
///
/// Example payload:
/// `{"status":409,"code":"name_taken","title":"an account has this name","detail":"account 1795858200000"}`.
///
/// Clients match programmatically on `code`. `title` carries the fixed
/// human-readable summary for that code. Accounts are referenced in `detail`
/// by numeric ID and never by account name. Internal server causes stay in the
/// server log and never appear in API responses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Problem {
    /// HTTP status code of the response.
    pub status: u16,
    /// Machine-readable error code for programmatic handling.
    pub code: ErrorCode,
    /// Fixed human-readable summary for `code`.
    pub title: Text,
    /// Optional request-specific context. Never contains secrets, keys,
    /// email addresses, or prompt/reply text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Text>,
}

impl Problem {
    /// HTTP `Content-Type` media type for problem responses.
    pub const CONTENT_TYPE: &'static str = "application/problem+json";

    /// Constructs a [`Problem`] from `code`, filling `status` and `title`
    /// automatically, with an optional `detail`.
    #[must_use]
    pub fn new(code: ErrorCode, detail: Option<Text>) -> Problem {
        Problem {
            status: code.status(),
            code,
            title: Text::new(code.title()),
            detail,
        }
    }
}

open_enum! {
    /// Machine-readable error code carried in [`Problem::code`].
    ///
    /// Each variant maps to one HTTP status code and one fixed `title`
    /// message.
    pub enum ErrorCode {
        /// 400: request body is malformed JSON for this route or exceeds 64 KiB.
        BadRequest = "bad_request",
        /// 404: no control API route matches the requested path.
        NotFound = "not_found",
        /// 405: route exists but does not accept this HTTP method. The `Allow`
        /// header lists accepted methods.
        MethodNotAllowed = "method_not_allowed",
        /// 400: account name violates naming rules.
        InvalidName = "invalid_name",
        /// 400: supplied credential cannot be accepted by the server.
        InvalidCredential = "invalid_credential",
        /// 409: another account in the pool already uses this name.
        NameTaken = "name_taken",
        /// 409: an account with the same provider identity UUID already exists
        /// in the pool. Duplicate sign-ins invalidate each other on refresh.
        AccountExists = "account_exists",
        /// 404: no registered launch matches this ID.
        UnknownLaunch = "unknown_launch",
        /// 500: the change could not be persisted to disk and was not applied.
        NotSaved = "not_saved",
        /// 503: the server is shutting down and rejects state changes.
        Stopping = "stopping",
        /// 500: unexpected internal server error (details are logged on the server).
        Internal = "internal",
        /// 404: no account matches the requested ID.
        UnknownAccount = "unknown_account",
        /// 404: no sign-in matches this ID. Completed sign-ins expire after
        /// ten minutes.
        UnknownSignIn = "unknown_sign_in",
        /// 409: the sign-in is no longer waiting, so it cannot accept a code or
        /// be cancelled.
        SignInNotWaiting = "sign_in_not_waiting",
        /// 409: the maximum of four concurrent sign-ins is already in progress.
        TooManySignIns = "too_many_sign_ins",
        /// 422: pasted text did not contain a usable authorization code. The
        /// sign-in remains waiting.
        PasteRefused = "paste_refused",
        /// 400: a settings patch supplied an invalid value for its target key.
        InvalidSetting = "invalid_setting",
        /// 409: `config.toml` failed validation, so edits were aborted or a
        /// reload kept the prior settings. `detail` carries the validation error.
        ConfigInvalid = "config_invalid",
        /// 409: `config.toml` changed concurrently while being edited and no
        /// write occurred.
        ConfigChanged = "config_changed",
        /// 423: another process holds the config lock file. `detail` names the
        /// lock file path.
        ConfigLocked = "config_locked",
        /// 500: `config.toml` could not be written to disk.
        ConfigNotWritten = "config_not_written",
        /// 409: renaming would collide with an orphaned table in `config.toml`
        /// left behind by a previously removed account.
        ConfigTableExists = "config_table_exists",
        /// 409: the target account is cordoned and refuses new pins or
        /// reservations.
        AccountCordoned = "account_cordoned",
        /// 409: another holder's reservation already claims this account or
        /// overlapping models.
        RuleOverlap = "rule_overlap",
        /// 404: no active rule matches this ID.
        UnknownRule = "unknown_rule",
        /// 409: the rule combines incompatible fields (such as `only` with
        /// `on_unavailable = pool`, or a second reservation on a reserving
        /// profile).
        IncompatibleRule = "incompatible_rule",
        /// 404: no profile in `config.toml` matches this name.
        UnknownProfile = "unknown_profile",
        /// 404: no live or persisted session matches this ID.
        UnknownSession = "unknown_session",
        /// 400: a rule field (session ID, model pattern, rule name, or
        /// duration) is malformed.
        InvalidRule = "invalid_rule",
        /// 409: a fleet reset hold is active and `force` was not set.
        ResetHeld = "reset_held",
        /// 409: a manual reset redemption was refused locally or declined
        /// upstream with a definitive verdict.
        ResetDeclined = "reset_declined",
        /// 502: a manual reset claim failed before a JSON verdict could be
        /// read. A fleet hold was armed to prevent double-spending.
        ResetUncertain = "reset_uncertain",
        /// 400: API-key authentication was requested for a provider that does
        /// not support API-key accounts.
        ApiKeyProviderUnsupported = "api_key_provider_unsupported",
        /// 409: API-key rotation was requested on an OAuth account.
        NotApiKeyAccount = "not_api_key_account",
        /// 400: a `POST /v1/api` request specified a disallowed HTTP method,
        /// path, or host.
        InvalidApiTarget = "invalid_api_target",
        /// 409: a `POST /v1/api` request found no account matching the target
        /// provider host, or the requested account belongs to a different
        /// provider.
        ProviderMismatch = "provider_mismatch",
        /// 502: a `POST /v1/api` request failed before receiving an upstream
        /// HTTP response.
        UpstreamFailed = "upstream_failed",
        /// 502: a `callback.net` credential store request failed or was
        /// refused.
        CallbackError = "callback_error",
        /// 404: no `callback.net` sign-in matches this ID.
        UnknownCallbackLogin = "unknown_callback_login",
        /// 401: the caller did not present a valid proxy or control API key.
        Unauthorized = "unauthorized",
        /// 403: the caller's key scope or request origin is not permitted for
        /// this route.
        Forbidden = "forbidden",
        /// 503: the TCP control listener reached its concurrent SSE stream
        /// limit.
        TooManyStreams = "too_many_streams",
        /// 400: a per-account or fleet routing proxy URL is invalid or points
        /// at Tug's own listener.
        InvalidRouting = "invalid_routing",
    }
    /// An unrecognized error code sent by a newer server. Never emitted by a
    /// server.
    Unknown
}

impl ErrorCode {
    /// Returns the HTTP status code paired with this error code.
    #[must_use]
    pub fn status(self) -> u16 {
        self.status_and_title().0
    }

    /// Returns the fixed human-readable summary sentence for [`Problem::title`].
    #[must_use]
    pub fn title(self) -> &'static str {
        self.status_and_title().1
    }

    fn status_and_title(self) -> (u16, &'static str) {
        match self {
            ErrorCode::BadRequest => (400, "the request is not one this route takes"),
            ErrorCode::NotFound => (404, "no such route; check the path"),
            ErrorCode::MethodNotAllowed => (
                405,
                "the path does not take this method; the Allow header names those it takes",
            ),
            ErrorCode::InvalidName => (400, "the name is not one an account may have"),
            ErrorCode::InvalidCredential => (400, "the credential is not one the server can use"),
            ErrorCode::NameTaken => (409, "an account has this name"),
            ErrorCode::AccountExists => (409, "an account is signed in as this account already"),
            ErrorCode::UnknownLaunch => (404, "no launch has this ID"),
            ErrorCode::NotSaved => (
                500,
                "the change could not be saved, so it was not made; the server's log says why",
            ),
            ErrorCode::Stopping => (503, "the server is stopping"),
            ErrorCode::Internal => (500, "the server failed; its log says why"),
            ErrorCode::UnknownAccount => (404, "no account has this ID"),
            ErrorCode::UnknownSignIn => (
                404,
                "no sign-in has this ID; one that ended more than ten minutes ago is forgotten",
            ),
            ErrorCode::SignInNotWaiting => (409, "the sign-in is not waiting for a code"),
            ErrorCode::TooManySignIns => (409, "four sign-ins are under way already"),
            ErrorCode::PasteRefused => (422, "the pasted text cannot be used; the detail says why"),
            ErrorCode::InvalidSetting => (400, "the value is not one the setting may hold"),
            ErrorCode::ConfigInvalid => (
                409,
                "the config file does not pass its check; the detail says why",
            ),
            ErrorCode::ConfigChanged => (
                409,
                "the config file kept changing while it was edited; nothing was written",
            ),
            ErrorCode::ConfigLocked => (
                423,
                "another program holds the config file's lock; the detail names the lock file",
            ),
            ErrorCode::ConfigNotWritten => (
                500,
                "the config file could not be written; the server's log says why",
            ),
            ErrorCode::ConfigTableExists => (
                409,
                "the config file has a table under that name already; take it out of the file \
                 or choose another name",
            ),
            ErrorCode::AccountCordoned => (
                409,
                "the account is cordoned and takes no new pins or reservations",
            ),
            ErrorCode::RuleOverlap => (409, "another reservation already claims this account"),
            ErrorCode::UnknownRule => (404, "no rule has this ID"),
            ErrorCode::IncompatibleRule => {
                (409, "the rule combines settings that cannot go together")
            }
            ErrorCode::UnknownProfile => (404, "no profile has this name"),
            ErrorCode::UnknownSession => (404, "no session has this ID"),
            ErrorCode::InvalidRule => (400, "the rule is not valid"),
            ErrorCode::ResetHeld => (409, "a reset fleet hold is active; pass force to override"),
            ErrorCode::ResetDeclined => (409, "the reset redemption was declined"),
            ErrorCode::ResetUncertain => (
                502,
                "the reset claim gave no verdict and a fleet hold was armed",
            ),
            ErrorCode::ApiKeyProviderUnsupported => {
                (400, "api-key accounts are supported for anthropic only")
            }
            ErrorCode::NotApiKeyAccount => (409, "the account does not use an api key"),
            ErrorCode::InvalidApiTarget => {
                (400, "the api request path, host, or method is not allowed")
            }
            ErrorCode::ProviderMismatch => (
                409,
                "no matching provider account is available for that host",
            ),
            ErrorCode::UpstreamFailed => (
                502,
                "the upstream api request failed before a reply was received",
            ),
            ErrorCode::CallbackError => (502, "the callback.net credential store request failed"),
            ErrorCode::UnknownCallbackLogin => (
                404,
                "no callback.net sign-in has this ID; one that ended more than ten minutes ago is forgotten",
            ),
            ErrorCode::Unauthorized => (401, "a valid API key is required for this request"),
            ErrorCode::Forbidden => (403, "this caller is not allowed to perform this action"),
            ErrorCode::TooManyStreams => (503, "too many event streams are open already"),
            ErrorCode::InvalidRouting => (
                400,
                "the routing proxy URL is not valid or points at Tug itself",
            ),
            ErrorCode::Unknown => (500, "the server gave an error this program does not know"),
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_code_is_written_as_its_word_with_an_error_status_and_a_sentence() {
        let codes: Vec<ErrorCode> = ErrorCode::KNOWN
            .iter()
            .copied()
            .chain([ErrorCode::Unknown])
            .collect();
        for &code in &codes {
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{code}\""));
            assert_eq!(serde_json::from_str::<ErrorCode>(&json).unwrap(), code);
            assert!((400..600).contains(&code.status()), "{code}");
            let title = code.title();
            assert!(
                title.starts_with(char::is_lowercase) && !title.ends_with('.'),
                "{title}"
            );
        }
        let statuses: Vec<u16> = codes.iter().map(|code| code.status()).collect();
        assert_eq!(
            statuses,
            [
                400, 404, 405, 400, 400, 409, 409, 404, 500, 503, 500, 404, 404, 409, 409, 422,
                400, 409, 409, 423, 500, 409, 409, 409, 404, 409, 404, 404, 400, 409, 409, 502,
                400, 409, 400, 409, 502, 502, 404, 401, 403, 503, 400, 500
            ]
        );
        assert_eq!(ErrorCode::AccountExists.as_str(), "account_exists");
    }

    /// Verifies the wire string, HTTP status, and fixed title for the base
    /// revision 3 error codes.
    #[test]
    fn base_revision_error_codes_match_wire_contract() {
        let table = [
            (
                ErrorCode::UnknownAccount,
                "unknown_account",
                404,
                "no account has this ID",
            ),
            (
                ErrorCode::UnknownSignIn,
                "unknown_sign_in",
                404,
                "no sign-in has this ID; one that ended more than ten minutes ago is forgotten",
            ),
            (
                ErrorCode::SignInNotWaiting,
                "sign_in_not_waiting",
                409,
                "the sign-in is not waiting for a code",
            ),
            (
                ErrorCode::TooManySignIns,
                "too_many_sign_ins",
                409,
                "four sign-ins are under way already",
            ),
            (
                ErrorCode::PasteRefused,
                "paste_refused",
                422,
                "the pasted text cannot be used; the detail says why",
            ),
            (
                ErrorCode::InvalidSetting,
                "invalid_setting",
                400,
                "the value is not one the setting may hold",
            ),
            (
                ErrorCode::ConfigInvalid,
                "config_invalid",
                409,
                "the config file does not pass its check; the detail says why",
            ),
            (
                ErrorCode::ConfigChanged,
                "config_changed",
                409,
                "the config file kept changing while it was edited; nothing was written",
            ),
            (
                ErrorCode::ConfigLocked,
                "config_locked",
                423,
                "another program holds the config file's lock; the detail names the lock file",
            ),
            (
                ErrorCode::ConfigNotWritten,
                "config_not_written",
                500,
                "the config file could not be written; the server's log says why",
            ),
        ];
        for (code, word, status, sentence) in table {
            assert_eq!(
                (code.as_str(), code.status(), code.title()),
                (word, status, sentence)
            );
        }
    }
}
