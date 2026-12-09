//! Structured JSON error body inspection for upstream Anthropic replies.
//!
//! Classifies usage-credits refusals, billing errors, account refusals, `403`
//! denials, remediation links, and bare `429` messages using the crate's
//! byte-range JSON reader without building a DOM tree. Non-JSON bodies return
//! no match from every classifier.

use std::borrow::Cow;
use std::ops::Range;

use tug_domain::{AccountRefusal, CreditsReason, CreditsScope, Denial, Link, RefusalCode, Text};

use super::js;
use crate::json::{self, Kind};
use crate::link::anthropic_link;
use crate::model::model;

/// `error.details.error_code` of an organization whose policy forbids OAuth
/// sign-ins.
const ENTITLEMENT_CODE: &str = "oauth_not_allowed_for_organization";
/// `error.details.error_code` of a token whose scopes do not reach the
/// endpoint.
const SCOPE_CODE: &str = "oauth_scope_insufficient";
/// `error.details.error_code` of a plan that wants usage credits.
const CREDITS_CODE: &str = "credits_required";

/// The codes that refuse the account itself.
/// `oauth_not_allowed_for_organization` is not one: it has a cooldown of its
/// own.
const REFUSAL_CODES: [(&str, RefusalCode); 6] = [
    ("verification_required", RefusalCode::VerificationRequired),
    ("account_on_hold", RefusalCode::AccountOnHold),
    ("organization_on_hold", RefusalCode::OrganizationOnHold),
    ("organization_disabled", RefusalCode::OrganizationDisabled),
    (
        "restricted_regime_endpoint",
        RefusalCode::RestrictedRegimeEndpoint,
    ),
    ("ip_not_in_allowed_range", RefusalCode::IpNotInAllowedRange),
];

/// "Older answers carried no code, only a 400 with one of these messages": each
/// is matched at the start of the trimmed message, in any ASCII case, up to a
/// word boundary.
const LEGACY_MESSAGES: [(&str, RefusalCode); 2] = [
    (
        "This organization has been disabled",
        RefusalCode::OrganizationDisabled,
    ),
    (
        "Identity verification is required",
        RefusalCode::VerificationRequired,
    ),
];

/// HTTP statuses inspected for a usage-credits refusal.
const CREDITS_STATUSES: [u16; 4] = [400, 402, 403, 429];
/// The sentence of a plan refusal, which counts as one about the request when
/// it comes with no code.
const CREDITS_REQUIRED_MESSAGE: &str = "Usage credits are required for this model.";
/// What a coded refusal's message must say, in any ASCII case, to be about the
/// model's family: "a named model alone does not distinguish a plan refusal
/// from a paid option" such as fast mode.
const FAMILY_WORDS: &str = "required for this model";

/// The top-level `type` of an error body.
const ERROR: &str = "error";
/// `error.type` of a billing refusal.
const BILLING_ERROR: &str = "billing_error";
/// `error.type` of an API key's billing refusal, with [`LOW_CREDIT`].
const INVALID_REQUEST_ERROR: &str = "invalid_request_error";
/// How an API key's billing refusal starts.
const LOW_CREDIT: &str = "Your credit balance is too low to access the Anthropic API.";

/// Where a body names each field the rules read, as `body?.error?.message`
/// walks to it.
const BODY_TYPE: [&str; 1] = ["type"];
const ERROR_TYPE: [&str; 2] = ["error", "type"];
const MESSAGE: [&str; 2] = ["error", "message"];
const ERROR_CODE: [&str; 3] = ["error", "details", "error_code"];
const MODEL: [&str; 3] = ["error", "details", "model"];
const ALLOWANCE_SPENT: [&str; 3] = ["error", "details", "exhausted_included_allowance"];
const REMEDIATION_URL: [&str; 3] = ["error", "details", "remediation_url"];
/// The top-level reason a body may give in place of `error.message`.
const DETAIL: [&str; 1] = ["detail"];

/// What ends a link inside a refusal message: JavaScript white space, quotes
/// and angle brackets.
const LINK_STOPS: [char; 4] = ['"', '\'', '<', '>'];
/// What is stripped from the end of a link found in a message.
const LINK_TRAILERS: [char; 9] = ['.', ',', ';', ':', '!', '?', ')', ']', '}'];

/// A body that parsed as JSON.
#[derive(Debug)]
pub(crate) struct ErrorBody<'b> {
    bytes: &'b [u8],
    root: Range<usize>,
}

impl<'b> ErrorBody<'b> {
    /// Parses `bytes` as a single JSON value, returning `None` for invalid JSON.
    pub(crate) fn parse(bytes: &'b [u8]) -> Option<ErrorBody<'b>> {
        json::is_valid(bytes).then(|| ErrorBody {
            bytes,
            root: json::root(bytes),
        })
    }

    /// The usage-credits refusal of a reply with `status`: about a model family
    /// when the code and the family's wording are both there, about the request
    /// when only one is, and `None` for any other body.
    pub(crate) fn credits(&self, status: u16) -> Option<CreditsScope> {
        if !CREDITS_STATUSES.contains(&status) {
            return None;
        }
        let message = self.string(&MESSAGE).unwrap_or_default();
        if self.string(&ERROR_CODE).as_deref() != Some(CREDITS_CODE) {
            return (message == CREDITS_REQUIRED_MESSAGE).then_some(CreditsScope::Request);
        }
        if !contains_ignoring_case(&message, FAMILY_WORDS) {
            return Some(CreditsScope::Request);
        }
        let named = self
            .string(&MODEL)
            .filter(|named| !js::trim(named).is_empty());
        let reason = if self.is_true(&ALLOWANCE_SPENT) {
            CreditsReason::AllowanceSpent
        } else {
            CreditsReason::NotInPlan
        };
        // `safeLine(message, 200) || CREDITS_REQUIRED_MESSAGE`. The message
        // holds the family's wording, so it is never empty once cleaned.
        let detail = Text::new(&message).or_else(|| Text::new(CREDITS_REQUIRED_MESSAGE))?;
        Some(CreditsScope::Family {
            model: named.and_then(|named| model(&named)),
            reason,
            detail,
        })
    }

    /// Whether the body refuses the account's billing: `billing_error`, or an
    /// API key's low credit balance, in a body whose top-level type is `error`.
    pub(crate) fn is_billing(&self) -> bool {
        if self.string(&BODY_TYPE).as_deref() != Some(ERROR) {
            return false;
        }
        match self.string(&ERROR_TYPE).as_deref() {
            Some(BILLING_ERROR) => true,
            Some(INVALID_REQUEST_ERROR) => self
                .string(&MESSAGE)
                .is_some_and(|message| message.starts_with(LOW_CREDIT)),
            Some(_) | None => false,
        }
    }

    /// What a 403 with this body is about. The codes exclude each other. A
    /// scope denial on a request that cannot go on the client's own credential
    /// is skipped like a plain 403.
    pub(crate) fn denial(&self, client_credential: bool) -> Denial {
        match self.error_code().as_deref() {
            Some(SCOPE_CODE) => Denial::Scope { client_credential },
            Some(ENTITLEMENT_CODE) => Denial::Entitlement {
                detail: self.message(),
            },
            Some(_) | None => self
                .refusal(403, self.verification_link())
                .map_or(Denial::Plain, Denial::Account),
        }
    }

    /// The refusal of the account itself in a 400 or a 403: a structured code
    /// of the six, or, for a 400 with no code at all, one of the two older
    /// messages. `verify_at` is the verification hold's address, which only a
    /// 403 reads.
    pub(crate) fn refusal(&self, status: u16, verify_at: Option<Link>) -> Option<AccountRefusal> {
        let said = self.string(&MESSAGE).unwrap_or_default();
        let message = js::trim(&said);
        let structured = self.at(&ERROR_CODE).filter(|value| !self.is_null(value));
        let code = match &structured {
            Some(value) => json::text(self.bytes, value).and_then(|code| refusal_code(&code)),
            None if status == 400 => legacy_code(message),
            None => None,
        }?;
        // `sanitizeText(message) || code`.
        let text = Text::new(message).or_else(|| Text::new(code_name(code)))?;
        Some(AccountRefusal::new(
            code,
            text,
            message_link(message),
            verify_at,
        ))
    }

    /// `String(error.message || '')`, as a 429 with no header reads its reason,
    /// made safe as [`Text`], or `None` when it is empty or the field is
    /// missing or false.
    pub(crate) fn bare_message(&self) -> Option<Text> {
        let value = self.at(&MESSAGE)?;
        let said = truthy_string(self.bytes, &value)?;
        Text::new(&said)
    }

    /// Returns the raw unbounded `error.message` string, falling back to
    /// top-level `detail` when `error.message` is missing or null.
    pub(crate) fn raw_message(&self) -> Option<Cow<'b, str>> {
        match self.at(&MESSAGE).filter(|value| !self.is_null(value)) {
            Some(value) => json::text(self.bytes, &value),
            None => self.string(&DETAIL),
        }
    }

    /// Structured `error.details.error_code` else `error.type`, keeping only
    /// `[A-Za-z0-9_.-]+` capped to 32 bytes.
    pub(crate) fn error_type(&self) -> Option<Text> {
        const MAX_LEN: usize = 32;
        for candidate in [self.error_code(), self.string(&ERROR_TYPE)]
            .into_iter()
            .flatten()
        {
            if !candidate.is_empty()
                && candidate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            {
                let cut = candidate.get(..MAX_LEN).unwrap_or(candidate.as_ref());
                return Text::new(cut);
            }
        }
        None
    }

    /// `error.details.error_code`, when it is a string.
    fn error_code(&self) -> Option<Cow<'b, str>> {
        self.string(&ERROR_CODE)
    }

    /// Extracts `error.message` (or top-level `detail` when missing or null),
    /// sanitized and capped to 200 characters.
    pub(crate) fn message(&self) -> Option<Text> {
        let said = self.raw_message()?;
        Text::new(&said)
    }

    /// Returns the remediation URL of a verification hold, accepted only when
    /// [`anthropic_link`] validates it as a plain `https` URL on an Anthropic
    /// host (no userinfo, explicit port, or fragment).
    ///
    /// Restricting to the Anthropic host allowlist prevents an arbitrary URL
    /// such as `https://evil.example/verify` from being presented to the
    /// operator as a provider link.
    fn verification_link(&self) -> Option<Link> {
        if self.error_code().as_deref() != Some(code_name(RefusalCode::VerificationRequired)) {
            return None;
        }
        let address = self.string(&REMEDIATION_URL)?;
        anthropic_link(&address)
    }

    /// The value at `path`, as `body?.a?.b` finds it, JSON `null` included.
    fn at(&self, path: &[&str]) -> Option<Range<usize>> {
        path.iter().try_fold(self.root.clone(), |at, key| {
            json::member(self.bytes, &at, key)
        })
    }

    /// The string at `path`, or `None` when it is missing or not a string.
    fn string(&self, path: &[&str]) -> Option<Cow<'b, str>> {
        let value = self.at(path)?;
        json::text(self.bytes, &value)
    }

    /// Whether the value at `path` is the literal `true`.
    fn is_true(&self, path: &[&str]) -> bool {
        self.at(path)
            .is_some_and(|value| self.bytes.get(value) == Some(b"true".as_slice()))
    }

    fn is_null(&self, value: &Range<usize>) -> bool {
        self.bytes.get(value.clone()) == Some(b"null".as_slice())
    }
}

/// The refusal a structured code names.
fn refusal_code(code: &str) -> Option<RefusalCode> {
    REFUSAL_CODES
        .iter()
        .find(|(name, _)| *name == code)
        .map(|&(_, refusal)| refusal)
}

/// The wire name of `code`.
fn code_name(code: RefusalCode) -> &'static str {
    REFUSAL_CODES
        .iter()
        .find(|(_, refusal)| *refusal == code)
        .map_or("", |&(name, _)| name)
}

/// The refusal an older message names: one of [`LEGACY_MESSAGES`] at its
/// start, followed by the end or a character that is not a word character
/// (the `\b` of `/^This organization has been disabled\b/i`).
fn legacy_code(message: &str) -> Option<RefusalCode> {
    LEGACY_MESSAGES.iter().find_map(|&(start, code)| {
        let head = message.get(..start.len())?;
        let next = message.as_bytes().get(start.len());
        let bounded = next.is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
        (head.eq_ignore_ascii_case(start) && bounded).then_some(code)
    })
}

/// The first link in `message` that is a plain link on an Anthropic host.
fn message_link(message: &str) -> Option<Link> {
    let mut rest = message;
    while let Some(at) = rest.find("https://") {
        let candidate = rest.get(at..)?;
        let end = candidate
            .find(|c: char| js::is_space(c) || LINK_STOPS.contains(&c))
            .unwrap_or(candidate.len());
        let found = candidate.get(..end)?;
        if let Some(link) = anthropic_link(found.trim_end_matches(LINK_TRAILERS)) {
            return Some(link);
        }
        rest = candidate.get(end.max(1)..)?;
    }
    None
}

/// Whether `text` holds `words`, in any ASCII case, as `/words/i` finds it.
fn contains_ignoring_case(text: &str, words: &str) -> bool {
    text.as_bytes()
        .windows(words.len())
        .any(|window| window.eq_ignore_ascii_case(words.as_bytes()))
}

/// `String(value || '')` for the JSON value at `value`, or `None` when the
/// value is false in JavaScript: `false`, `null`, `0` or the empty string.
fn truthy_string(bytes: &[u8], value: &Range<usize>) -> Option<String> {
    let raw = bytes.get(value.clone())?;
    let falsy = matches!(raw, b"false" | b"null")
        || (json::kind(bytes, value) == Kind::Scalar
            && std::str::from_utf8(raw)
                .ok()
                .and_then(|number| number.parse::<f64>().ok())
                .is_some_and(|number| number == 0.0));
    if falsy {
        return None;
    }
    Some(js_string(bytes, value))
}

/// `String(value)` for a JSON value: a string as it is, an object as
/// `[object Object]`, an array as its elements joined with commas (an
/// element that is `null` as nothing), and a number or `true` as written.
fn js_string(bytes: &[u8], value: &Range<usize>) -> String {
    match json::kind(bytes, value) {
        Kind::String => json::text(bytes, value).unwrap_or_default().into_owned(),
        Kind::Object => "[object Object]".to_owned(),
        Kind::Array => json::elements(bytes, value)
            .map(|element| match bytes.get(element.clone()) {
                Some(b"null") => String::new(),
                Some(_) | None => js_string(bytes, &element),
            })
            .collect::<Vec<_>>()
            .join(","),
        Kind::Scalar => {
            let raw = String::from_utf8_lossy(bytes.get(value.clone()).unwrap_or_default());
            raw.parse::<f64>()
                .map_or(raw.clone().into_owned(), |number| number.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn body(text: &str) -> ErrorBody<'_> {
        ErrorBody::parse(text.as_bytes()).unwrap()
    }

    /// Builds an Anthropic JSON error envelope fixture.
    fn error_body(kind: &str, message: &str, code: Option<&str>) -> String {
        let mut error = serde_json::json!({ "type": kind, "message": message });
        if let Some(code) = code {
            error["details"] = serde_json::json!({ "error_code": code });
        }
        serde_json::json!({ "type": "error", "error": error, "request_id": "req_test" }).to_string()
    }

    /// A status, a body, and the refusal's code, message and link, if any.
    type Case = (
        u16,
        String,
        Option<(RefusalCode, &'static str, Option<&'static str>)>,
    );

    const KYC: &str = "Identity verification is required to keep using Claude. Verify at https://claude.ai/settings/verify.";
    const HOLD: &str = "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";

    #[test]
    fn the_refusal_codes_cover_all_six_known_codes() {
        let names: Vec<&str> = REFUSAL_CODES.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "verification_required",
                "account_on_hold",
                "organization_on_hold",
                "organization_disabled",
                "restricted_regime_endpoint",
                "ip_not_in_allowed_range",
            ]
        );
        for (name, code) in REFUSAL_CODES {
            assert_eq!(code_name(code), name);
            assert_eq!(refusal_code(name), Some(code));
        }
        assert_eq!(refusal_code(ENTITLEMENT_CODE), None);
        assert_eq!(LEGACY_MESSAGES.len(), 2);
    }

    #[test]
    fn account_refusal_classifies_account_level_refusals_and_nothing_else() {
        // "accountRefusal classifies account-level refusals and nothing else",
        // case by case.
        use RefusalCode::*;
        let cases: [Case; 21] = [
            (
                403,
                error_body("permission_error", KYC, Some("verification_required")),
                Some((
                    VerificationRequired,
                    KYC,
                    Some("https://claude.ai/settings/verify"),
                )),
            ),
            (
                403,
                error_body("permission_error", HOLD, Some("account_on_hold")),
                Some((AccountOnHold, HOLD, Some("https://claude.ai/restricted"))),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "This organization is on hold.",
                    Some("organization_on_hold"),
                ),
                Some((OrganizationOnHold, "This organization is on hold.", None)),
            ),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "This organization has been disabled.",
                    Some("organization_disabled"),
                ),
                Some((
                    OrganizationDisabled,
                    "This organization has been disabled.",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Not available from this endpoint.",
                    Some("restricted_regime_endpoint"),
                ),
                Some((
                    RestrictedRegimeEndpoint,
                    "Not available from this endpoint.",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Your IP is not allowed. See https://platform.claude.com/settings/network",
                    Some("ip_not_in_allowed_range"),
                ),
                Some((
                    IpNotInAllowedRange,
                    "Your IP is not allowed. See https://platform.claude.com/settings/network",
                    Some("https://platform.claude.com/settings/network"),
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Verify (https://portal.anthropic.com/verify)",
                    Some("verification_required"),
                ),
                Some((
                    VerificationRequired,
                    "Verify (https://portal.anthropic.com/verify)",
                    Some("https://portal.anthropic.com/verify"),
                )),
            ),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "This organization has been disabled.",
                    None,
                ),
                Some((
                    OrganizationDisabled,
                    "This organization has been disabled.",
                    None,
                )),
            ),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "Identity verification is required to continue.",
                    None,
                ),
                Some((
                    VerificationRequired,
                    "Identity verification is required to continue.",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Verify at https://claude.ai.example.com/verify",
                    Some("verification_required"),
                ),
                Some((
                    VerificationRequired,
                    "Verify at https://claude.ai.example.com/verify",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Verify at https://example.com/claude.ai",
                    Some("verification_required"),
                ),
                Some((
                    VerificationRequired,
                    "Verify at https://example.com/claude.ai",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "Verify at http://claude.ai/verify",
                    Some("verification_required"),
                ),
                Some((
                    VerificationRequired,
                    "Verify at http://claude.ai/verify",
                    None,
                )),
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "OAuth authentication is currently not allowed for this organization.",
                    Some(ENTITLEMENT_CODE),
                ),
                None,
            ),
            (
                403,
                error_body("permission_error", "Request not allowed", None),
                None,
            ),
            (
                403,
                error_body(
                    "permission_error",
                    "This organization has been disabled.",
                    None,
                ),
                None,
            ),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "Identity verification is required to continue.",
                    Some(ENTITLEMENT_CODE),
                ),
                None,
            ),
            (
                401,
                error_body("authentication_error", KYC, Some("verification_required")),
                None,
            ),
            (
                400,
                error_body("invalid_request_error", "messages: Field required", None),
                None,
            ),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "messages.0.content: unexpected text 'This organization has been disabled.'",
                    None,
                ),
                None,
            ),
            (400, "\"<html>Bad Request</html>\"".to_owned(), None),
            (
                400,
                error_body(
                    "invalid_request_error",
                    "This organization has been disabledness",
                    None,
                ),
                None,
            ),
        ];
        for (status, text, want) in cases {
            // Only `400` and `403` replies are inspected for account refusals.
            let got = if status == 401 {
                None
            } else {
                body(&text).refusal(status, None)
            };
            let got = got.map(|refusal| {
                (
                    refusal.code(),
                    refusal.message().as_str().to_owned(),
                    refusal.link().map(ToString::to_string),
                )
            });
            let want = want
                .map(|(code, message, link)| (code, message.to_owned(), link.map(str::to_owned)));
            assert_eq!(got, want, "{status} {text}");
        }
        assert!(ErrorBody::parse(b"<html>Bad Request</html>").is_none());
    }

    #[test]
    fn a_long_refusal_keeps_its_link_and_is_cut_to_the_domains_length() {
        // Links are extracted from the full message before `Text` caps the
        // displayed message to 200 characters.
        let message = format!(
            "{}Verify at https://claude.ai/settings/verify",
            "Your account needs attention. ".repeat(12)
        );
        let refusal = body(&error_body(
            "permission_error",
            &message,
            Some("account_on_hold"),
        ))
        .refusal(403, None)
        .unwrap();
        assert_eq!(
            refusal.link().unwrap().as_str(),
            "https://claude.ai/settings/verify"
        );
        assert_eq!(refusal.message().as_str().len(), 200);
        assert!(message.starts_with(refusal.message().as_str()));
    }

    #[test]
    fn an_empty_refusal_message_is_its_code() {
        let refusal = body(&error_body(
            "permission_error",
            " \u{7} ",
            Some("account_on_hold"),
        ))
        .refusal(403, None)
        .unwrap();
        assert_eq!(refusal.message().as_str(), "account_on_hold");
    }

    #[test]
    fn a_403_is_one_of_four_kinds() {
        // Verify each 403 denial category from fixtures/anthropic/refusals.json.
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../fixtures/anthropic/refusals.json"))
                .unwrap();
        let named = |name: &str| -> String {
            fixture["refusals"]
                .as_array()
                .unwrap()
                .iter()
                .find(|refusal| refusal["name"] == name)
                .unwrap()["body"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(body(&named("not allowed")).denial(true), Denial::Plain);
        assert_eq!(
            body(&named("scope insufficient")).denial(true),
            Denial::Scope {
                client_credential: true
            }
        );
        assert_eq!(
            body(&named("scope insufficient")).denial(false),
            Denial::Scope {
                client_credential: false
            }
        );
        assert_eq!(
            body(&named("entitlement denied")).denial(false),
            Denial::Entitlement {
                detail: Text::new(
                    "OAuth authentication is currently not allowed for this organization."
                )
            }
        );
        let Denial::Account(hold) = body(&named("verification hold")).denial(false) else {
            panic!("a verification hold is a refusal of the account");
        };
        assert_eq!(hold.code(), RefusalCode::VerificationRequired);
        assert_eq!(
            hold.verify_at().map(Link::as_str),
            Some("https://portal.anthropic.com/verify?org=test-org")
        );
        assert_eq!(hold.link(), None);
        let Denial::Account(on_hold) = body(&named("account on hold")).denial(false) else {
            panic!("an account on hold is a refusal of the account");
        };
        assert_eq!(on_hold.code(), RefusalCode::AccountOnHold);
        assert_eq!(on_hold.verify_at(), None);
    }

    #[test]
    fn the_body_fields_parse_expected_shapes() {
        let paths: Vec<String> = [
            &BODY_TYPE[..],
            &ERROR_TYPE,
            &MESSAGE,
            &ERROR_CODE,
            &MODEL,
            &ALLOWANCE_SPENT,
            &REMEDIATION_URL,
            &DETAIL,
        ]
        .iter()
        .map(|path| path.join("."))
        .collect();
        assert_eq!(
            paths,
            [
                "type",
                "error.type",
                "error.message",
                "error.details.error_code",
                "error.details.model",
                "error.details.exhausted_included_allowance",
                "error.details.remediation_url",
                "detail",
            ]
        );
    }

    #[test]
    fn a_verification_hold_keeps_only_an_anthropic_https_link() {
        // `verification_link` enforces `anthropic_link`'s host allowlist,
        // blocking arbitrary https hosts like `https://evil.example/verify`.
        let with = |address: &str| {
            let text = serde_json::json!({ "type": "error", "error": {
                "type": "permission_error", "message": "Verify.",
                "details": { "error_code": "verification_required", "remediation_url": address } } })
            .to_string();
            body(&text).verification_link().map(|link| link.to_string())
        };
        for good in [
            "https://portal.anthropic.com/verify?org=test",
            "https://claude.ai/settings/verify",
        ] {
            assert_eq!(with(good).as_deref(), Some(good), "{good}");
        }
        for bad in [
            "https://evil.example/verify",
            "https://verify.example.com/x",
            "https://claude.ai.evil.example/verify",
            "https://portal.anthropic.com:8443/verify",
            "http://portal.anthropic.com/verify",
            "javascript:alert(1)",
            "not a url",
            "https://portal.anthropic.com:port/verify",
        ] {
            assert_eq!(with(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_entitlement_detail_falls_back_to_a_top_level_detail() {
        // `error.message ?? detail`: a missing or null message gives way, a
        // message of another type does not.
        let detail = |text: &str| body(text).message().map(|text| text.to_string());
        assert_eq!(
            detail(r#"{"error":{"message":null},"detail":"from detail"}"#).as_deref(),
            Some("from detail")
        );
        assert_eq!(detail(r#"{"detail":"bare"}"#).as_deref(), Some("bare"));
        assert_eq!(detail(r#"{"error":{"message":5},"detail":"x"}"#), None);
        assert_eq!(
            detail(r#"{"error":{"message":"a\u001b[2Jb"}}"#).as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn a_bare_429s_message_is_whatever_javascript_would_print() {
        // `String(error.message || '')`, then made safe.
        let cases = [
            (
                r#"{"error":{"message":"not available"}}"#,
                Some("not available"),
            ),
            (r#"{"error":{"message":""}}"#, None),
            (r#"{"error":{"message":false}}"#, None),
            (r#"{"error":{"message":0}}"#, None),
            (r#"{"error":{}}"#, None),
            (r#"{"error":{"message":12}}"#, Some("12")),
            (r#"{"error":{"message":true}}"#, Some("true")),
            (r#"{"error":{"message":{"a":1}}}"#, Some("[object Object]")),
            (r#"{"error":{"message":["a",null,2]}}"#, Some("a,,2")),
            (r#"{"error":{"message":[]}}"#, None),
        ];
        let wrong: Vec<_> = cases
            .iter()
            .map(|&(text, want)| {
                let said = body(text).bare_message().map(|said| said.to_string());
                (text, said, want)
            })
            .filter(|(_, said, want)| said.as_deref() != *want)
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_link_ends_at_white_space_quotes_or_brackets_and_loses_its_trailers() {
        let link = |message: &str| message_link(message).map(|link| link.to_string());
        assert_eq!(
            link("see https://claude.ai/a?b=c).").as_deref(),
            Some("https://claude.ai/a?b=c")
        );
        assert_eq!(
            link("first https://evil.example/x then https://claude.ai/y\u{a0}z").as_deref(),
            Some("https://claude.ai/y")
        );
        assert_eq!(
            link("<https://claude.ai/q>").as_deref(),
            Some("https://claude.ai/q")
        );
        assert_eq!(link("https:// claude.ai"), None);
        assert_eq!(link("HTTPS://claude.ai/x"), None);
    }
}
