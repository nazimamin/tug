//! Request path classification for Anthropic and Codex endpoints.
//!
//! Determines whether a request is a pooled completion, another pooled API
//! call, client telemetry, a client token refresh, or a client-credential
//! identity/control-plane call.

use std::borrow::Cow;
use std::fmt;

use http::Method;

use crate::error::Error;

/// How a request goes up, by its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathClass {
    /// A completion, `/v1/messages`: pooled, and the one kind of request a
    /// session waits on, so its outcome counts for the session.
    Completion,
    /// Any other path on the provider's host, such as `count_tokens`, settings
    /// and metrics: pooled like a completion, with no model when the body names
    /// none.
    Pooled,
    /// Claude Code's telemetry batch, `/api/event_logging/...`. Pooled under
    /// `proxy.event_logging` `hide` and `show`, or answered locally under `block`.
    Telemetry,
    /// A path below an entry of the client's own paths: the identity plane and
    /// the control plane. It goes up on the client's own credential, with no
    /// account chosen.
    ClientCredential,
    /// The client's own token refresh, `POST /v1/oauth/token`: relayed with
    /// three headers and its body, with no account chosen.
    ClientTokenRefresh,
}

/// The identity plane, organization/directory endpoints, artifacts, the
/// connector list and Remote Control: always on the client's own credential. A
/// pooled token there makes Claude Code take on the pooled account's identity,
/// and the connectors it lists are that account's.
///
/// Adds `/v1/session_ingress/` (Remote Control v1 beside
/// `/v2/session_ingress/`) and the org/directory paths `/api/organizations/`,
/// `/api/organization/` and `/api/directory/` observed in
/// `fixtures/anthropic/live-roles.json` so org-scoped identity lookups never
/// leak or fail on a pooled credential.
const CLIENT_CREDENTIAL_PATHS: [&str; 13] = [
    "/api/auth/trusted_devices/",
    "/v1/code/",
    "/api/oauth/",
    "/api/frame/",
    "/v1/mcp_servers/",
    "/v1/environments/",
    "/v1/sessions/",
    "/v1/session_ingress/",
    "/v2/session_ingress/",
    "/v2/ccr-sessions/",
    "/api/organizations/",
    "/api/organization/",
    "/api/directory/",
];

/// Bootstrap, policy, settings, feature flags, and registry endpoints kept on
/// the client's own credential because their responses depend on the caller's
/// account or organization.
///
/// Includes `/api/claude_code/organizations/` and `/api/claude_code/settings/`
/// so org-scoped Claude Code settings and feature flags never inherit a pooled
/// account's settings.
const CONTROL_PLANE_PATHS: [&str; 10] = [
    "/api/claude_cli/",
    "/api/claude_code/policy_limits/",
    "/api/claude_code/organizations/",
    "/api/claude_code/settings/",
    "/api/claude_code_grove/",
    "/api/claude_code_penguin_mode/",
    "/api/eval/",
    "/api/eval-authed/",
    "/mcp-registry/v0/servers/",
    "/api/web/domain_info/",
];

/// Telemetry is told by this prefix on the target as received, before any
/// decoding.
const TELEMETRY_PREFIX: &str = "/api/event_logging";

/// The client's refresh is told by this exact target.
const CLIENT_REFRESH_TARGET: &str = "/v1/oauth/token";

/// A completion's path ends with this on Anthropic.
const COMPLETION_SUFFIX: &str = "/v1/messages";

/// Codex's path prefix.
pub const CODEX_PREFIX: &str = "/backend-api/codex";

/// A Codex completion's path ends with this.
const CODEX_COMPLETION_SUFFIX: &str = "/responses";

/// Which provider a request target belongs to.
///
/// Read on the slash-merged classification form so an encoded separator, a
/// backslash, or a repeated slash cannot misroute a Codex request onto
/// Anthropic's pool.
#[must_use]
pub fn provider_for_path(target: &str) -> tug_domain::Provider {
    let path = classification_form(target);
    if is_codex_path(&path) {
        tug_domain::Provider::Codex
    } else {
        tug_domain::Provider::Anthropic
    }
}

/// Whether a WebSocket `Upgrade` request for `target` must be refused with `501
/// Not Implemented`.
///
/// Anthropic paths and Codex `/responses` completions allow WebSocket upgrades
/// (client-credential paths relay directly; Codex `/responses` runs through the
/// pooled WebSocket switchboard). Other Codex paths cannot be upgraded.
#[must_use]
pub fn rejects_upgrade(target: &str) -> bool {
    if provider_for_path(target) == tug_domain::Provider::Anthropic {
        return false;
    }
    !matches!(
        classify_codex_path(&Method::GET, target),
        Ok(PathClass::Completion)
    )
}

/// Whether `(provider, class)` uses Tug's pooled WebSocket switchboard rather
/// than the client-credential byte relay.
#[must_use]
pub fn is_pooled_websocket(provider: tug_domain::Provider, class: PathClass) -> bool {
    provider == tug_domain::Provider::Codex && class == PathClass::Completion
}

/// Whether `target` is a safe origin-form path for a base-URL WebSocket
/// upgrade: must start with a single `/`, never `//` or `/\`, and contain no
/// ASCII control characters or whitespace.
#[must_use]
pub fn is_valid_upgrade_target(target: &str) -> bool {
    target.starts_with('/')
        && !target.starts_with("//")
        && !target.starts_with("/\\")
        && !target.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn is_codex_path(path: &str) -> bool {
    path == CODEX_PREFIX || path.starts_with("/backend-api/codex/")
}

/// Classifies a Codex request target.
///
/// Non-`/backend-api/codex` paths on `chatgpt.com` stay on the client's own
/// credential. `/backend-api/codex/.../responses` classifies as
/// [`PathClass::Completion`], and other Codex paths (such as
/// `/backend-api/codex/models`) classify as [`PathClass::Pooled`].
///
/// # Errors
///
/// [`Error::NotAPath`] when `target` does not start with `/`, or
/// [`Error::DotSegment`] when the decoded path contains a `.` or `..` segment.
pub fn classify_codex_path(_method: &Method, target: &str) -> Result<PathClass, Error> {
    if !target.starts_with('/') {
        return Err(Error::NotAPath);
    }
    let path = classification_path(target);
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(Error::DotSegment);
    }
    let merged = merge_slashes(&path);
    if !is_codex_path(&merged) {
        return Ok(PathClass::ClientCredential);
    }
    let raw_path = target.split('?').next().unwrap_or_default();
    if raw_path.ends_with(CODEX_COMPLETION_SUFFIX) {
        return Ok(PathClass::Completion);
    }
    Ok(PathClass::Pooled)
}

/// Classifies an Anthropic request target (path and query as sent by the
/// client).
///
/// Checks run in order: path validation and dot-segment rejection, telemetry,
/// client token refresh, client-credential and control-plane prefix lists,
/// completion suffix, and finally pooled fallback. Prefix lists are matched
/// against the classification path (query and fragment dropped, percent-decoded
/// once, backslashes folded to slashes, and consecutive slashes collapsed) so
/// encoded spellings like `/%61pi/oauth/profile` or `//api/oauth/profile` still
/// stay on the client's own credential, while double-encoded segments remain
/// literal.
///
/// # Errors
///
/// [`Error::NotAPath`] when `target` does not start with `/` (for example an
/// absolute URL, `*`, or empty string). Rejecting non-origin-form targets
/// prevents an absolute URL naming an identity endpoint from being routed to
/// the pool.
///
/// [`Error::DotSegment`] when the decoded path contains a `.` or `..` segment.
/// Because classification uses prefix checks while the original target is
/// forwarded upstream, a path such as `/v1/messages/../../api/oauth/profile`
/// would otherwise reach an identity endpoint with a pooled token. Tug rejects
/// it with `400 invalid_request_error`.
pub fn classify_path(method: &Method, target: &str) -> Result<PathClass, Error> {
    if !target.starts_with('/') {
        return Err(Error::NotAPath);
    }
    let path = classification_path(target);
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(Error::DotSegment);
    }
    if target.starts_with(TELEMETRY_PREFIX) {
        return Ok(PathClass::Telemetry);
    }
    if method == Method::POST && target == CLIENT_REFRESH_TARGET {
        return Ok(PathClass::ClientTokenRefresh);
    }
    let merged = merge_slashes(&path);
    if under(&merged, &CLIENT_CREDENTIAL_PATHS) || under(&merged, &CONTROL_PLANE_PATHS) {
        return Ok(PathClass::ClientCredential);
    }
    let raw_path = target.split('?').next().unwrap_or_default();
    if raw_path.ends_with(COMPLETION_SUFFIX) {
        return Ok(PathClass::Completion);
    }
    Ok(PathClass::Pooled)
}

/// Whether `target`'s path (ignoring query string) is Anthropic's
/// `/v1/messages` completion endpoint.
#[must_use]
pub fn is_messages_path(target: &str) -> bool {
    let path = classification_path(target);
    path.ends_with(COMPLETION_SUFFIX)
}

/// The path of `target` as the classification reads it: the query cut off,
/// decoded once, a backslash read as a slash and each run of slashes made
/// one. A server that decodes and merges as the classification assumes
/// reaches this path, so a prefix the proxy keeps for itself is tested on
/// this form and not on the target as written.
#[must_use]
pub fn classification_form(target: &str) -> String {
    merge_slashes(&classification_path(target)).into_owned()
}

/// Whether `path` is below an entry of `list`, or is the collection the entry
/// names: each entry ends in `/`, so `/v1/sessions` and `/v1/sessions/x` match
/// and `/v1/sessionsX` does not.
fn under(path: &str, list: &[&str]) -> bool {
    list.iter().any(|entry| {
        path.starts_with(entry) || entry.strip_suffix('/').is_some_and(|bare| path == bare)
    })
}

/// `path` with each run of slashes made one.
fn merge_slashes(path: &str) -> Cow<'_, str> {
    if !path.contains("//") {
        return Cow::Borrowed(path);
    }
    let mut merged = String::with_capacity(path.len());
    for c in path.chars() {
        if !(c == '/' && merged.ends_with('/')) {
            merged.push(c);
        }
    }
    Cow::Owned(merged)
}

/// Strips query and fragment, percent-decodes once (falling back per segment
/// on stray `%`), and folds backslashes to forward slashes.
fn classification_path(target: &str) -> String {
    let path = target.split('?').next().unwrap_or_default();
    let path = path.split('#').next().unwrap_or_default();
    let decoded = decode_once(path).unwrap_or_else(|| decode_by_segment(path));
    decoded.replace('\\', "/")
}

/// A malformed escape makes the whole path undecodable, while only its segment
/// is at fault, so the segments are then decoded one by one and a stray `%`
/// shields only its own.
fn decode_by_segment(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(at) = rest.find(['/', '\\']) {
        let (segment, tail) = rest.split_at(at);
        out.push_str(&decode_once(segment).unwrap_or_else(|| segment.to_owned()));
        out.push_str(tail.get(..1).unwrap_or_default());
        rest = tail.get(1..).unwrap_or_default();
    }
    out.push_str(&decode_once(rest).unwrap_or_else(|| rest.to_owned()));
    out
}

/// The shape of a request's path, as the proxy's debug line for a request logs
/// it: a segment of lower-case letters and underscores, such as `count_tokens`,
/// or of `v` and digits, such as `v1`, as it is, and any other as `*`, so that
/// a key or an ID inside a path never reaches the log. `/api/eval/sdk-<key>` is
/// logged as `/api/eval/*`. The query and the fragment are left out.
///
/// A segment longer than 32 characters is rendered as `*` regardless of its
/// characters, so a secret made solely of lowercase letters never reaches logs.
///
/// The shape is worked out when it is printed, so a log line at a level that
/// is off costs nothing.
#[must_use]
pub fn path_shape(target: &str) -> PathShape<'_> {
    PathShape(target)
}

/// A request's path as [`path_shape`] prints it. Its `Debug` prints the same
/// shape, never the path.
#[derive(Clone, Copy)]
pub struct PathShape<'t>(&'t str);

impl fmt::Display for PathShape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.0.split(['?', '#']).next().unwrap_or_default();
        for (index, segment) in path.split('/').enumerate() {
            if index > 0 {
                f.write_str("/")?;
            }
            f.write_str(if is_word(segment) { segment } else { "*" })?;
        }
        Ok(())
    }
}

impl fmt::Debug for PathShape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathShape(\"{self}\")")
    }
}

/// The longest segment [`path_shape`] writes as it is.
const WORD_MAX: usize = 32;

/// Whether a path segment shows nothing of the request: at most
/// [`WORD_MAX`] characters, of lower-case letters and underscores or of `v`
/// and digits.
fn is_word(segment: &str) -> bool {
    if segment.len() > WORD_MAX {
        return false;
    }
    let word = segment
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte == b'_');
    let version = segment
        .strip_prefix('v')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    word || version
}

/// Percent-decodes every `%XX` escape once, returning `None` on malformed
/// escapes or invalid UTF-8.
fn decode_once(text: &str) -> Option<String> {
    if !text.contains('%') {
        return Some(text.to_owned());
    }
    let raw = text.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while let Some(&byte) = raw.get(i) {
        if byte == b'%' {
            let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            bytes.push(byte);
            i += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(method: Method, target: &str) -> Result<PathClass, Error> {
        classify_path(&method, target)
    }

    #[test]
    fn a_path_is_logged_by_its_shape_and_a_key_in_it_is_a_star() {
        let cases = [
            ("/api/eval/sdk-AbC123xyz", "/api/eval/*"),
            ("/v1/messages?beta=true", "/v1/messages"),
            ("/v1/messages/count_tokens", "/v1/messages/count_tokens"),
            ("/api/claude_code/settings#top", "/api/claude_code/settings"),
            ("/v1/sessions/session_01AbC/events", "/v1/sessions/*/events"),
            (
                "/api/organizations/4c39e915-eb47-450d-9bf4-4cbbcd049a08/usage",
                "/api/organizations/*/usage",
            ),
            ("/v2/files/123/content", "/v2/files/*/content"),
            ("/v/v1a/V1/Messages", "/v/*/*/*"),
            ("/a%2Fb/.well-known/favicon.ico", "/*/*/*"),
            ("/v1//messages/", "/v1//messages/"),
            ("*", "*"),
            ("", ""),
        ];
        // A segment of 32 characters keeps its word; one of 33 is a star
        // whatever it is made of, so a key of lower-case letters alone, or
        // a `v` with a long run of digits, never reaches the log.
        let word = "abcdefghijklmnopqrstuvwxyz_abcde";
        let key = format!("{word}f");
        let digits = format!("v{}", "1".repeat(32));
        let lengths = [
            (format!("/api/eval/{word}"), format!("/api/eval/{word}")),
            (format!("/api/eval/{key}/x"), "/api/eval/*/x".to_owned()),
            (format!("/{digits}/messages"), "/*/messages".to_owned()),
        ];
        assert_eq!((word.len(), key.len(), digits.len()), (32, 33, 33));
        let lengths = lengths.iter().map(|(t, s)| (t.as_str(), s.as_str()));
        for (target, shape) in cases.into_iter().chain(lengths) {
            assert_eq!(path_shape(target).to_string(), shape, "{target}");
            assert_eq!(
                format!("{:?}", path_shape(target)),
                format!("PathShape({shape:?})"),
                "{target}"
            );
        }
    }

    #[test]
    fn the_classification_form_decodes_once_and_merges_slashes() {
        for (target, form) in [
            ("/v1/messages?beta=true", "/v1/messages"),
            ("//a//b", "/a/b"),
            ("/%74ug/x", "/tug/x"),
            ("/a%2Fb", "/a/b"),
            ("/%2Fa/b", "/a/b"),
            ("/a\\b", "/a/b"),
            ("/a%252Fb", "/a%2Fb"),
            ("/a%zz/b", "/a%zz/b"),
            ("/UPPER/case", "/UPPER/case"),
        ] {
            assert_eq!(classification_form(target), form, "{target}");
        }
    }

    #[test]
    fn the_lists_hold_expected_entries_and_each_ends_at_a_segment() {
        // Verify every prefix in both tables ends at a slash segment boundary.
        assert_eq!(CLIENT_CREDENTIAL_PATHS.len(), 13);
        assert_eq!(CONTROL_PLANE_PATHS.len(), 10);
        for entry in CLIENT_CREDENTIAL_PATHS.iter().chain(&CONTROL_PLANE_PATHS) {
            assert!(entry.starts_with('/') && entry.ends_with('/'), "{entry}");
        }
    }

    #[test]
    fn each_start_up_path_of_the_live_capture_classifies_as_the_map_says() {
        // Verify startup request classifications from
        // fixtures/anthropic/live-subscription-turn.json.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/live-subscription-turn.json"
        ))
        .unwrap();
        let want = [
            PathClass::ClientCredential,
            PathClass::ClientCredential,
            PathClass::ClientCredential,
            PathClass::ClientCredential,
            PathClass::ClientCredential,
            PathClass::ClientCredential,
            PathClass::Completion,
            PathClass::Pooled,
            PathClass::Telemetry,
        ];
        let requests = fixture["startup_requests"].as_array().unwrap();
        assert_eq!(requests.len(), want.len());
        for (request, want) in requests.iter().zip(want) {
            let method =
                Method::from_bytes(request["method"].as_str().unwrap().as_bytes()).unwrap();
            let path = request["path"].as_str().unwrap();
            assert_eq!(classify_path(&method, path), Ok(want), "{path}");
        }
        // The real client's own capture asks for the completion with a query.
        assert_eq!(
            class(Method::POST, "/v1/messages?beta=true"),
            Ok(PathClass::Completion)
        );
    }

    #[test]
    fn live_roles_capture_org_and_settings_paths_keep_the_clients_credential() {
        // fixtures/anthropic/live-roles.json captured five org/directory/settings
        // endpoints originally recorded as `pooled`; Tug keeps all five on
        // `ClientCredential` while keeping `/api/claude_code/metrics` pooled.
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/anthropic/live-roles.json"))
                .unwrap();
        let promoted = [
            "/api/claude_code/organizations/metrics_enabled",
            "/api/claude_code/settings",
            "/api/directory/*",
            "/api/organization/claude_code_first_token_date",
            "/api/organizations/*/model_selector/cc",
        ];
        let mut promoted_seen = 0;
        for request in fixture["requests"].as_array().unwrap() {
            let method =
                Method::from_bytes(request["method"].as_str().unwrap().as_bytes()).unwrap();
            let path = request["path"].as_str().unwrap();
            let recorded = request["class"].as_str().unwrap();
            let want = if promoted.contains(&path) {
                assert_eq!(recorded, "pooled", "{path}");
                promoted_seen += 1;
                PathClass::ClientCredential
            } else {
                match recorded {
                    "client_credential" => PathClass::ClientCredential,
                    "completion" => PathClass::Completion,
                    "pooled" => PathClass::Pooled,
                    "telemetry" => PathClass::Telemetry,
                    other => panic!("unexpected recorded class {other} for {path}"),
                }
            };
            assert_eq!(classify_path(&method, path), Ok(want), "{path}");
        }
        assert_eq!(promoted_seen, promoted.len());
    }

    #[test]
    fn identity_and_bootstrap_paths_keep_the_clients_credential() {
        // The first loops and the encoded and backslash spellings, plus Tug's
        // org/settings/directory and Remote Control v1 additions.
        for path in [
            "/api/oauth/profile",
            "/api/oauth/usage",
            "/api/oauth/claude_cli/roles",
            "/api/oauth/files/abc",
            "/api/oauth/file_upload",
            "/api/claude_cli/bootstrap?entrypoint=cli",
            "/api/claude_code/policy_limits",
            "/api/claude_code/organizations",
            "/api/claude_code/organizations/metrics_enabled",
            "/api/claude_code/settings",
            "/api/claude_code/settings?scope=org",
            "/api/claude_code_grove",
            "/api/claude_code_penguin_mode",
            "/mcp-registry/v0/servers?limit=100",
            "/api/web/domain_info?domain=example.com",
            "/api/eval/sdk-test",
            "/api/eval-authed/sdk-test",
            "/v1/mcp_servers?limit=1000",
            "/v1/code/sessions/abc/worker/events/stream",
            "/api/frame/deploy/direct",
            "/v1/sessions",
            "/v1/session_ingress",
            "/v1/session_ingress/sess_123/events",
            "/api/organizations",
            "/api/organizations/4c39e915-eb47-450d-9bf4-4cbbcd049a08/model_selector/cc",
            "/api/organization",
            "/api/organization/claude_code_first_token_date",
            "/api/directory",
            "/api/directory/users",
            "/api/auth/trusted_devices",
            "/%61pi/oauth/profile",
            "/api/oauth%2fprofile",
            "/api/oauth%2Fprofile",
            "/%76%31/code/sessions/abc/worker/events/stream",
            "/%61pi/frame/deploy/prepare",
            "/api/eval-authed%2fsdk-test",
            "/api/claude_code%2fpolicy_limits",
            "/api/claude_code%2fsettings",
            "/api/organizations%2Fabc/usage",
            "/api\\oauth\\profile",
            "/v1\\code/sessions/abc/worker/events/stream",
            "/v1\\session_ingress/abc",
            "//api/claude_code/settings",
        ] {
            assert_eq!(
                class(Method::GET, path),
                Ok(PathClass::ClientCredential),
                "{path}"
            );
        }
    }

    #[test]
    fn near_misses_and_a_double_encoded_separator_are_pooled() {
        // Paths outside client-credential prefixes and double-encoded
        // separators remain pooled.
        for path in [
            "/api/eval-other/sdk-test",
            "/api/claude_code/policy_limits_extra",
            "/api/claude_code/organizations_extra",
            "/api/claude_code/settings_extra",
            "/api/claude_code/metrics",
            "/api/claude_code_inference",
            "/api/web/domain_info_other",
            "/api/oauth%252fprofile",
            "/v1/sessionsX",
            "/v1/session_ingressX",
            "/api/organizationsX",
            "/api/organizationX",
            "/api/directoryX",
            "/v1/messages/count_tokens",
        ] {
            assert_eq!(class(Method::GET, path), Ok(PathClass::Pooled), "{path}");
        }
    }

    #[test]
    fn only_the_exact_refresh_target_is_the_clients_refresh() {
        assert_eq!(
            class(Method::POST, "/v1/oauth/token"),
            Ok(PathClass::ClientTokenRefresh)
        );
        assert_eq!(class(Method::GET, "/v1/oauth/token"), Ok(PathClass::Pooled));
        assert_eq!(
            class(Method::POST, "/v1/oauth/token?x=1"),
            Ok(PathClass::Pooled)
        );
        assert_eq!(
            class(Method::POST, "/v1/oauth%2ftoken"),
            Ok(PathClass::Pooled)
        );
    }

    #[test]
    fn telemetry_is_told_on_the_raw_target_before_the_lists() {
        assert_eq!(
            class(Method::POST, "/api/event_logging/v2/batch"),
            Ok(PathClass::Telemetry)
        );
        assert_eq!(
            class(Method::POST, "/api/event_loggingX"),
            Ok(PathClass::Telemetry)
        );
        // An encoded spelling does not match the raw telemetry prefix and is pooled.
        assert_eq!(
            class(Method::POST, "/api/%65vent_logging/v2/batch"),
            Ok(PathClass::Pooled)
        );
    }

    #[test]
    fn every_spelling_of_a_dot_segment_is_refused() {
        for path in [
            "/backend-api/codex/../conversations",
            "/backend-api/codex/%2e%2e/conversations",
            "/backend-api/codex/%2E%2E/conversations",
            "/v1/messages/../../api/oauth/profile",
            "/v1/messages/./count_tokens",
            "/v1/messages/%2e/count_tokens",
            "/backend-api/codex\\..\\conversations",
            "/tc-acct/a/../v1/messages",
            "/v1/..",
            "/v1/messages/..%2f..%2fapi/oauth/profile",
            "/v1/messages/..%2F..%2Fapi/oauth/profile",
            "/v1/messages/.%2fcount_tokens",
            "/a/%2e%2e%2fb",
            "/v1/..%2f",
            "/tc-acct/%zz/..%2fapi/oauth/profile",
            "/tc-acct/%/a/%2e%2e/b",
            "/backend-api/codex/..%5cconversations",
            "/v1/messages%5c..%5c..%5capi/oauth/profile",
            "/a/%5c..%5cb",
            "/api/event_logging/../oauth/profile",
        ] {
            assert_eq!(class(Method::GET, path), Err(Error::DotSegment), "{path}");
        }
        for path in [
            "/v1/messages",
            "/v1/messages?x=..",
            "/api/oauth/files/a.b.c",
            "/tc-acct/%/v1/messages",
            "/a/...",
            "/a/%252e%252e/b",
            "/v1/messages/..%252f..%252fapi/oauth/profile",
            "/a/%255c..%255cb",
        ] {
            assert!(class(Method::GET, path).is_ok(), "{path}");
        }
    }

    #[test]
    fn a_target_that_is_not_a_path_is_refused() {
        // Reject non-origin-form targets so absolute URLs naming identity
        // endpoints can never be misrouted onto the pool.
        for target in [
            "http://api.anthropic.com/api/oauth/profile",
            "https://evil.example/v1/messages",
            "api/oauth/profile",
            "*",
            "",
            "?x=/api/oauth/profile",
            "\\api\\oauth\\profile",
        ] {
            assert_eq!(class(Method::GET, target), Err(Error::NotAPath), "{target}");
            assert_eq!(
                class(Method::POST, target),
                Err(Error::NotAPath),
                "{target}"
            );
        }
    }

    #[test]
    fn an_empty_segment_cannot_take_a_listed_path_out_of_the_clients_credential() {
        // Whether Anthropic's edge merges slashes is unknown. Read as merged,
        // a listed path keeps the client's credential however many slashes
        // it is spelled with; read as written, an added slash would have put
        // a pooled token on it.
        for path in [
            "//api/oauth/profile",
            "/api//oauth/profile",
            "/api/oauth//profile",
            "///v1/sessions",
            "/v1//code/sessions/abc",
            "/%2fapi/oauth/profile",
            "/\\api/oauth/profile",
            "//api/claude_cli/bootstrap",
            "/api//claude_code/policy_limits",
        ] {
            assert_eq!(
                class(Method::GET, path),
                Ok(PathClass::ClientCredential),
                "{path}"
            );
        }
        // Merging never moves a path the other way.
        assert_eq!(class(Method::POST, "/v1//messages"), Ok(PathClass::Pooled));
        assert_eq!(
            class(Method::POST, "//v1/messages"),
            Ok(PathClass::Completion)
        );
    }

    #[test]
    fn the_classification_path_decodes_exactly_once() {
        // "classificationPath decodes exactly once" and "folds a backslash
        // separator after decoding".
        for (target, path) in [
            ("/%61pi/oauth/profile", "/api/oauth/profile"),
            ("/api/oauth%2fprofile", "/api/oauth/profile"),
            ("/v1/messages?model=%2e%2e", "/v1/messages"),
            ("/v1/messages#%2e%2e", "/v1/messages"),
            ("/a/%252e%252e/b", "/a/%2e%2e/b"),
            ("/tc-acct/%/v1/messages", "/tc-acct/%/v1/messages"),
            ("/tc-acct/%/%61pi", "/tc-acct/%/api"),
            ("", ""),
            ("/api\\oauth\\profile", "/api/oauth/profile"),
            ("/%61pi%5coauth/profile", "/api/oauth/profile"),
            (
                "/backend-api%5Ccodex/responses",
                "/backend-api/codex/responses",
            ),
            ("/api/%255coauth/profile", "/api/%5coauth/profile"),
        ] {
            assert_eq!(classification_path(target), path, "{target}");
        }
    }
}
