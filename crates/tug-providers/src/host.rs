//! Provider origins, MITM interception host rules, and local TLS certificate
//! subject names.

use tug_domain::Provider;

use crate::path::provider_for_path;

/// Anthropic's API, where every pooled Anthropic request goes when no test
/// upstream is set.
pub const API_ORIGIN: &str = "https://api.anthropic.com";

/// OpenAI's ChatGPT backend, where every pooled Codex subscription request goes
/// when no test upstream is set.
pub const CODEX_ORIGIN: &str = "https://chatgpt.com";

/// The hosts intercepted for Anthropic alone. Use [`intercept_hosts`] when the
/// pool may also hold Codex accounts.
pub const INTERCEPTED_HOSTS: &[&str] = &["api.anthropic.com"];

/// Both providers' hosts, intercepted when at least one Codex account exists
/// and `proxy.terminal_only` is false.
const ALL_INTERCEPTED_HOSTS: &[&str] = &["api.anthropic.com", "chatgpt.com"];

/// Hosts adjacent to a provider that the proxy deliberately refuses to
/// intercept.
pub const NEVER_INTERCEPTED_HOSTS: &[&str] = &["ab.chatgpt.com"];

/// The hosts the proxy's certificate names. Both providers' hosts are named
/// from the first run, so adding a Codex account later needs no new authority
/// and no restart of running sessions.
pub const CERTIFICATE_HOSTS: &[&str] = &["api.anthropic.com", "chatgpt.com"];

/// The provider reached on `host`, or `None` when `host` is not a provider host
/// or is in [`NEVER_INTERCEPTED_HOSTS`]. Exact match after lowercasing and
/// stripping a trailing root dot.
#[must_use]
pub fn provider_for_host(host: &str) -> Option<Provider> {
    let clean = normalize_host(host)?;
    if NEVER_INTERCEPTED_HOSTS.contains(&clean.as_str()) {
        return None;
    }
    match clean.as_str() {
        "api.anthropic.com" => Some(Provider::Anthropic),
        "chatgpt.com" => Some(Provider::Codex),
        _ => None,
    }
}

/// Whether `host` is one the proxy deliberately refuses to intercept.
#[must_use]
pub fn is_never_intercepted(host: &str) -> bool {
    normalize_host(host).is_some_and(|clean| NEVER_INTERCEPTED_HOSTS.contains(&clean.as_str()))
}

/// Hosts to intercept in MITM mode for the configured pool.
///
/// Anthropic is always intercepted. `chatgpt.com` is intercepted only when the
/// pool has at least one Codex account and `terminal_only` is false.
#[must_use]
pub fn intercept_hosts(has_codex: bool, terminal_only: bool) -> &'static [&'static str] {
    if has_codex && !terminal_only {
        ALL_INTERCEPTED_HOSTS
    } else {
        INTERCEPTED_HOSTS
    }
}

/// Origin to relay a non-inference request on an intercepted non-default
/// provider host (e.g. ChatGPT workspace/plugin/settings calls on
/// `chatgpt.com`) using the client's own credentials, or `None` when the
/// request belongs to Tug's pool.
#[must_use]
pub fn client_passthrough_origin<'a>(
    authority: &str,
    target: &str,
    has_codex: bool,
    terminal_only: bool,
    codex_origin: Option<&'a str>,
) -> Option<&'a str> {
    let host = host_of_authority(authority)?;
    let provider = provider_for_host(&host)?;
    if provider == Provider::Anthropic {
        return None;
    }
    if !intercept_hosts(has_codex, terminal_only).contains(&host.as_str()) {
        return None;
    }
    if provider_for_path(target) == provider {
        return None;
    }
    Some(codex_origin.unwrap_or(CODEX_ORIGIN))
}

fn normalize_host(host: &str) -> Option<String> {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn host_of_authority(authority: &str) -> Option<String> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host = if trimmed.starts_with('[') {
        let close = trimmed.find(']')?;
        trimmed.get(..=close)?
    } else {
        trimmed
            .rsplit_once(':')
            .map_or(trimmed, |(host, _port)| host)
    };
    normalize_host(host)
}

#[cfg(test)]
mod tests {
    use http::Uri;

    use super::*;

    #[test]
    fn the_origins_are_named_by_the_certificate_and_interception_respects_flags() {
        for origin_str in [API_ORIGIN, CODEX_ORIGIN] {
            let origin: Uri = origin_str.parse().unwrap();
            assert_eq!(origin.scheme_str(), Some("https"));
            assert_eq!(origin.port_u16(), None, "the default port");
            let host = origin.host().unwrap();
            assert!(CERTIFICATE_HOSTS.contains(&host), "{host}");
        }
        assert_eq!(CERTIFICATE_HOSTS, ["api.anthropic.com", "chatgpt.com"]);
        assert_eq!(INTERCEPTED_HOSTS, ["api.anthropic.com"]);
        assert_eq!(intercept_hosts(false, false), ["api.anthropic.com"]);
        assert_eq!(
            intercept_hosts(true, false),
            ["api.anthropic.com", "chatgpt.com"]
        );
        assert_eq!(intercept_hosts(true, true), ["api.anthropic.com"]);
    }

    #[test]
    fn provider_host_matching_is_exact_and_never_intercepts_ab_chatgpt() {
        assert_eq!(
            provider_for_host("api.anthropic.com"),
            Some(Provider::Anthropic)
        );
        assert_eq!(provider_for_host("CHATGPT.COM."), Some(Provider::Codex));
        assert_eq!(provider_for_host("ab.chatgpt.com"), None);
        assert_eq!(provider_for_host("sub.chatgpt.com"), None);
        assert_eq!(provider_for_host("example.com"), None);
        assert!(is_never_intercepted("ab.chatgpt.com"));
        assert!(is_never_intercepted("AB.CHATGPT.COM."));
        assert!(!is_never_intercepted("chatgpt.com"));
    }

    #[test]
    fn non_codex_paths_on_chatgpt_pass_through_on_client_credentials() {
        assert_eq!(
            client_passthrough_origin(
                "chatgpt.com:443",
                "/backend-api/wham/accounts/check",
                true,
                false,
                None,
            ),
            Some(CODEX_ORIGIN)
        );
        assert_eq!(
            client_passthrough_origin(
                "chatgpt.com",
                "/backend-api/codex/responses",
                true,
                false,
                None,
            ),
            None
        );
        assert_eq!(
            client_passthrough_origin(
                "chatgpt.com",
                "/backend-api/wham/accounts/check",
                false,
                false,
                None,
            ),
            None
        );
        assert_eq!(
            client_passthrough_origin(
                "chatgpt.com",
                "/backend-api/wham/accounts/check",
                true,
                true,
                None,
            ),
            None
        );
        assert_eq!(
            client_passthrough_origin("api.anthropic.com", "/v1/messages", true, false, None,),
            None
        );
        assert_eq!(
            client_passthrough_origin(
                "chatgpt.com",
                "/backend-api/settings",
                true,
                false,
                Some("http://127.0.0.1:9999"),
            ),
            Some("http://127.0.0.1:9999")
        );
    }
}
