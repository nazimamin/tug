//! Claude Code's stored login, imported by `tug import claude-code`.
//!
//! Defines where Claude Code stores its credentials on disk, the `security`
//! CLI lookup arguments for reading the macOS Keychain, and the pure JSON
//! parser for stored credential documents. Process execution, filesystem reads,
//! and Keychain queries remain in the caller.

use serde_json::Value;
use tug_domain::Time;

use crate::error::Error;
use crate::token::{
    AccessToken, DEFAULT_LIFETIME_MS, LAPSE_AHEAD_MS, RefreshToken, expires_at, iso8601_millis,
    time,
};

/// The filename of Claude Code's stored login inside its config folder.
///
/// On Linux this file holds the live login. On macOS the live login is in the
/// Keychain, and any file on disk is a stale snapshot that Claude Code does not
/// refresh.
pub const STORED_LOGIN_FILE: &str = ".credentials.json";

/// Claude Code's config folder inside the home folder, where it keeps it
/// when `CLAUDE_CONFIG_DIR` names no other.
pub const CONFIG_IN_HOME: &str = ".claude";

/// The service of the Keychain item that holds Claude Code's login on macOS.
pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// The arguments of each `security` lookup, in the order they are tried: the
/// item of `user`, the login name, then the service alone. Claude Code has been
/// seen to leave a second item under the same service that holds no login, and
/// a lookup by the service alone may find either. With no login name, or an
/// empty one, the lookup by the service alone is the only one.
#[must_use]
pub fn keychain_lookups(user: Option<&str>) -> Vec<Vec<String>> {
    let lookup = |account: Option<&str>| {
        let mut arguments = vec!["find-generic-password", "-s", KEYCHAIN_SERVICE];
        if let Some(account) = account {
            arguments.extend(["-a", account]);
        }
        arguments.push("-w");
        arguments.into_iter().map(str::to_owned).collect()
    };
    match user.filter(|user| !user.is_empty()) {
        Some(user) => vec![lookup(Some(user)), lookup(None)],
        None => vec![lookup(None)],
    }
}

/// The login Claude Code stored. Its `Debug` prints no token: each token's
/// own type prints `[redacted]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLogin {
    access: AccessToken,
    refresh: Option<RefreshToken>,
    expires_at: Time,
    refresh_expires_at: Option<Time>,
}

impl StoredLogin {
    /// The access token.
    #[must_use]
    pub fn access(&self) -> &AccessToken {
        &self.access
    }

    /// The refresh token, when the document has one.
    #[must_use]
    pub fn refresh(&self) -> Option<&RefreshToken> {
        self.refresh.as_ref()
    }

    /// When the access token expires.
    #[must_use]
    pub fn expires_at(&self) -> Time {
        self.expires_at
    }

    /// When the refresh token lapses, when the document says so in a way
    /// that can be believed.
    #[must_use]
    pub fn refresh_expires_at(&self) -> Option<Time> {
        self.refresh_expires_at
    }
}

/// The smallest stored lapse that is epoch milliseconds. Below it is epoch
/// seconds or a count of something, which would read as 1973.
const LAPSE_FROM_MS: f64 = 1e11;

/// Reads Claude Code's stored login, nested or flat. `Ok(None)` for a
/// document with no token.
///
/// The tokens are under `claudeAiOauth`, or at the top of the document when
/// that key is missing or holds nothing. A token that is missing, empty or
/// white space is no token: that is what Claude Code leaves after a logout, and
/// the stray Keychain item holds none at all.
///
/// `expiresAt` accepts epoch milliseconds or seconds below `1e12`, encoded as
/// a non-negative number or an ASCII digit string. When absent, `null`, or `0`,
/// expiry defaults to one hour from `now`. Any other value is rejected with
/// [`Error::InvalidExpiry`].
///
/// `refreshTokenExpiresAt` is taken only when the document has it, as epoch
/// milliseconds or an RFC 3339 / ISO-8601 UTC timestamp, no earlier than `1e11`
/// ms and no further out than ten years. `subscriptionType` and `rateLimitTier`
/// are not read: the plan comes from the profile.
///
/// # Errors
///
/// [`Error::NotJson`] when `document` is not JSON,
/// [`Error::InvalidToken`] when a token is there but holds a character no
/// header can carry, and [`Error::InvalidExpiry`] when its expiry is there
/// and is neither a number nor a string of digits.
pub fn read_stored_login(document: &[u8], now: Time) -> Result<Option<StoredLogin>, Error> {
    let raw: Value = serde_json::from_slice(document).map_err(|_| Error::NotJson)?;
    let data = match raw.get("claudeAiOauth") {
        Some(nested) if truthy(nested) => nested,
        Some(_) | None => &raw,
    };
    let Some(access) = token(data, "accessToken") else {
        return Ok(None);
    };
    let millis = now.as_millis() as f64;
    let expires = match stored_expiry(data.get("expiresAt"))? {
        Some(value) if truthy(value) => expires_at(Some(value)).unwrap_or(millis),
        Some(_) | None => millis + DEFAULT_LIFETIME_MS,
    };
    let lapse = data
        .get("refreshTokenExpiresAt")
        .and_then(stored_refresh_lapse)
        .filter(|lapse| *lapse >= LAPSE_FROM_MS && *lapse <= millis + LAPSE_AHEAD_MS);
    Ok(Some(StoredLogin {
        access: AccessToken::new(access)?,
        refresh: token(data, "refreshToken")
            .map(RefreshToken::new)
            .transpose()?,
        expires_at: time(expires),
        refresh_expires_at: lapse.map(time),
    }))
}

fn stored_refresh_lapse(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => iso8601_millis(text).map(|ms| ms as f64),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

/// The stored expiry `value`, when it is there and not null: a number that
/// is not below 0, or a string of digits alone.
///
/// # Errors
///
/// [`Error::InvalidExpiry`] for any other value.
fn stored_expiry(value: Option<&Value>) -> Result<Option<&Value>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) if number.as_f64().is_some_and(|figure| figure >= 0.0) => {
            Ok(value)
        }
        Some(Value::String(text))
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Ok(value)
        }
        Some(
            Value::Number(_)
            | Value::String(_)
            | Value::Bool(_)
            | Value::Array(_)
            | Value::Object(_),
        ) => Err(Error::InvalidExpiry),
    }
}

/// The token under `key`, when it is a string with more than white space.
fn token<'v>(data: &'v Value, key: &str) -> Option<&'v str> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
}

/// Returns whether `value` is truthy (non-null, non-false, non-zero, non-empty
/// string, or any array/object).
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|figure| figure != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn fixture(name: &str) -> Value {
        let text = match name {
            "stored-logins" => include_str!("../../../fixtures/claude-code/stored-logins.json"),
            _ => include_str!("../../../fixtures/claude-code/keychain-lookups.json"),
        };
        serde_json::from_str(text).unwrap()
    }

    /// What `login` holds, in the fixture's terms.
    fn shown(login: &StoredLogin) -> Value {
        serde_json::json!({
            "access": login.access().expose(),
            "refresh": login.refresh().map(RefreshToken::expose),
            "expires_at": login.expires_at().as_millis(),
            "refresh_expires_at": login.refresh_expires_at().map(Time::as_millis),
        })
    }

    /// Each case of the fixture whose `read` is or is not null, read.
    fn read_cases(found: bool) -> Vec<(String, Option<Value>, Value)> {
        let fixture = fixture("stored-logins");
        let now = Time::from_millis(fixture["now"].as_i64().unwrap());
        let cases = fixture["cases"].as_array().unwrap();
        cases
            .iter()
            .filter(|case| case["read"].is_null() != found)
            .map(|case| {
                let document = serde_json::to_vec(&case["document"]).unwrap();
                let read = read_stored_login(&document, now).unwrap();
                let source = case["source"].as_str().unwrap().to_owned();
                (source, read.as_ref().map(shown), case["read"].clone())
            })
            .collect()
    }

    fn at(now: Time, document: &str) -> Option<StoredLogin> {
        read_stored_login(document.as_bytes(), now).unwrap()
    }

    const NOW: Time = Time::from_millis(1_754_400_000_000);
    const HOUR: i64 = 3_600_000;

    #[test]
    fn a_stored_login_is_read_nested_or_flat_with_its_lapse_date_when_it_has_one() {
        let cases = read_cases(true);
        assert_eq!(cases.len(), 3);
        for (source, read, expected) in cases {
            assert_eq!(read, Some(expected), "{source}");
        }
    }

    #[test]
    fn a_stored_login_with_no_token_or_a_blank_one_is_none() {
        let cases = read_cases(false);
        assert_eq!(cases.len(), 2);
        for (source, read, _) in cases {
            assert_eq!(read, None, "{source}");
        }
        // A whitespace or non-string token counts as absent. If `claudeAiOauth`
        // is present and truthy, only its inner fields are inspected.
        let empty = [
            r#"{"claudeAiOauth":{"accessToken":"   ","refreshToken":"fake-refresh"}}"#,
            r#"{"accessToken":7}"#,
            r#"{"claudeAiOauth":{},"accessToken":"fake-access-top"}"#,
            r#"{"claudeAiOauth":"nested","accessToken":"fake-access-top"}"#,
            r#"{"refreshToken":"fake-refresh"}"#,
            "{}",
            "[]",
            "null",
            "\"fake-access-alone\"",
        ];
        for document in empty {
            assert_eq!(at(NOW, document), None, "{document}");
        }
        // Falsy `claudeAiOauth` values fall back to top-level fields.
        for nested in ["null", "false", "0", "\"\""] {
            let document =
                format!(r#"{{"claudeAiOauth":{nested},"accessToken":"fake-access-top"}}"#);
            let read = at(NOW, &document).unwrap_or_else(|| panic!("{document}"));
            assert_eq!(read.access().expose(), "fake-access-top");
        }
    }

    /// Values below `1e12` are treated as epoch seconds, and digit-only strings
    /// are parsed as numbers. Missing, `null`, or `0` expiries default to one
    /// hour from `now`. Any other non-numeric or negative value is rejected so
    /// an unreadable expiry never triggers an immediate unintended refresh.
    #[test]
    fn a_stored_expiry_is_a_number_or_digits_and_anything_else_is_refused() {
        let expiry = |field: &str| {
            let document = format!(r#"{{"accessToken":"fake-access"{field}}}"#);
            read_stored_login(document.as_bytes(), NOW)
                .map(|read| read.unwrap().expires_at().as_millis())
        };
        let cases = [
            (r#","expiresAt":1754500000000"#, 1_754_500_000_000),
            (r#","expiresAt":1754500000"#, 1_754_500_000_000),
            (r#","expiresAt":"1754500000000""#, 1_754_500_000_000),
            (r#","expiresAt":"1754500000""#, 1_754_500_000_000),
            ("", NOW.as_millis() + HOUR),
            (r#","expiresAt":null"#, NOW.as_millis() + HOUR),
            (r#","expiresAt":0"#, NOW.as_millis() + HOUR),
        ];
        for (field, millis) in cases {
            assert_eq!(expiry(field), Ok(millis), "{field}");
        }
        let refused = [
            r#","expiresAt":-1"#,
            r#","expiresAt":"soon""#,
            r#","expiresAt":"""#,
            r#","expiresAt":" 17""#,
            r#","expiresAt":"-17""#,
            r#","expiresAt":{}"#,
            r#","expiresAt":[]"#,
            r#","expiresAt":true"#,
        ];
        for field in refused {
            assert_eq!(expiry(field), Err(Error::InvalidExpiry), "{field}");
        }
    }

    /// The lapse of the refresh token is kept only a stored one: epoch
    /// milliseconds, from 1e11, and no further out than ten years. A date long
    /// past is still a date.
    #[test]
    fn a_lapse_date_is_kept_only_when_it_can_be_believed() {
        let lapse = |value: &str| {
            let document =
                format!(r#"{{"accessToken":"fake-access","refreshTokenExpiresAt":{value}}}"#);
            at(NOW, &document)
                .unwrap()
                .refresh_expires_at()
                .map(Time::as_millis)
        };
        let ten_years = NOW.as_millis() + 10 * 365 * 24 * HOUR;
        let cases = [
            ("1760000000000".to_owned(), Some(1_760_000_000_000)),
            ("100000000000".to_owned(), Some(100_000_000_000)),
            (ten_years.to_string(), Some(ten_years)),
            ((ten_years + 1).to_string(), None),
            ("1760000000".to_owned(), None),
            ("\"1760000000000\"".to_owned(), None),
            (
                "\"2025-10-01T00:00:00Z\"".to_owned(),
                Some(1_759_276_800_000),
            ),
            (
                "\"2025-10-01T00:00:00.250Z\"".to_owned(),
                Some(1_759_276_800_250),
            ),
            (
                "\"2025-10-01T00:00:00+00:00\"".to_owned(),
                Some(1_759_276_800_000),
            ),
            ("\"1970-01-01T00:00:00Z\"".to_owned(), None),
            ("\"2099-01-01T00:00:00Z\"".to_owned(), None),
            ("\"not-a-timestamp\"".to_owned(), None),
            ("null".to_owned(), None),
        ];
        for (value, expected) in cases {
            assert_eq!(lapse(&value), expected, "{value}");
        }
    }

    /// A document that is not JSON is an error, and the error quotes none
    /// of it. A token that no header can carry is refused, not dropped: the
    /// login is there and cannot be used.
    #[test]
    fn a_document_that_is_not_json_or_holds_a_token_no_header_can_carry_is_refused() {
        let error = read_stored_login(b"{\"accessToken\":\"fake-access-cut", NOW).unwrap_err();
        assert_eq!(error, Error::NotJson);
        assert!(!error.to_string().contains("fake-access"), "{error}");
        for document in [
            r#"{"accessToken":"fake access"}"#,
            r#"{"accessToken":"fake-access","refreshToken":"fake\nrefresh"}"#,
        ] {
            let refused = read_stored_login(document.as_bytes(), NOW);
            assert_eq!(refused, Err(Error::InvalidToken), "{document}");
        }
        // The `security` program ends what it prints with a line break.
        let printed = b"{\"accessToken\":\"fake-access\"}\n";
        assert!(read_stored_login(printed, NOW).unwrap().is_some());
    }

    #[test]
    fn the_keychain_is_asked_for_the_users_item_and_then_for_the_service_alone() {
        let fixture = fixture("keychain-lookups");
        for case in fixture["cases"].as_array().unwrap() {
            let user = case["user"].as_str();
            let expected: Vec<Vec<String>> =
                serde_json::from_value(case["lookups"].clone()).unwrap();
            assert_eq!(keychain_lookups(user), expected, "{}", case["source"]);
        }
        // An empty login name is treated as None.
        assert_eq!(keychain_lookups(Some("")), keychain_lookups(None));
        assert_eq!(
            keychain_lookups(None),
            [["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"]]
        );
    }
}
