//! A link a provider gave, kept only when it is a plain link on Anthropic's
//! own hosts.
//!
//! A link is shown to the operator as the provider's, so anything else is
//! dropped.

use tug_domain::Link;

use crate::encode::Url;

/// The hosts a link may name exactly.
const LINK_HOSTS: [&str; 3] = ["claude.ai", "platform.claude.com", "portal.anthropic.com"];
/// The domains a link's host may be or end in.
const LINK_DOMAINS: [&str; 2] = ["claude.ai", "anthropic.com"];
/// The longest link kept.
const LINK_MAX: usize = 2048;

/// Validates `candidate` as a plain `https` link on an Anthropic host, or
/// returns `None`.
///
/// Requires `https`, no userinfo, no explicit port, no fragment, and a total
/// length of at most 2,048 characters. The host must contain only ASCII
/// letters, digits, dots, and hyphens (no leading dot or `..`). Rejecting
/// characters like `\` prevents browsers from interpreting
/// `https://evil.com\.claude.ai/x` as a link to `evil.com`.
pub(crate) fn anthropic_link(candidate: &str) -> Option<Link> {
    let url = Url::parse(candidate)?;
    let authority = candidate.split_once("://")?.1;
    let authority = authority.split(['/', '?', '#']).next()?;
    let host = url.host.as_str();
    let plain_host = !host.starts_with('.')
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if !plain_host {
        return None;
    }
    let anthropic = LINK_HOSTS.contains(&host)
        || LINK_DOMAINS
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    let plain = url.scheme == "https"
        && !authority.contains('@')
        && url.port.is_none()
        && !authority.ends_with(':')
        && !candidate.contains('#');
    (anthropic && plain && candidate.len() <= LINK_MAX)
        .then(|| Link::new(candidate).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_https_link_on_an_anthropic_host_is_kept() {
        for good in [
            "https://claude.ai/restricted",
            "https://support.anthropic.com/en/articles/1",
            "https://platform.claude.com/settings",
            "https://x.claude.ai/a?b=c",
        ] {
            assert_eq!(
                anthropic_link(good).map(|link| link.to_string()).as_deref(),
                Some(good)
            );
        }
        for bad in [
            "http://claude.ai/restricted",
            "https://claude.ai.evil.com/",
            "https://evilanthropic.com/",
            "https://user@claude.ai/",
            "https://claude.ai:8443/",
            "https://claude.ai/#frag",
            "javascript:alert(1)",
            "https://claude.ai/\u{1b}[2J",
        ] {
            assert!(anthropic_link(bad).is_none(), "{bad}");
        }
        assert!(anthropic_link(&format!("https://claude.ai/{}", "a".repeat(LINK_MAX))).is_none());
    }

    #[test]
    fn a_host_with_any_byte_but_letters_digits_dots_and_hyphens_is_no_link() {
        // Browsers normalize `\` to `/` in https URLs, so `evil.com\.claude.ai`
        // would navigate to `evil.com` unless backslashes are rejected.
        for bad in [
            "https://evil.com\\.claude.ai/x",
            "https://evil.com%2f.claude.ai/x",
            "https://evil.com%2F.claude.ai/x",
            "https://evil.com\t.claude.ai/x",
            "https://evil.com .claude.ai/x",
            "https://evil.com;.claude.ai/x",
            "https://[::1].claude.ai/x",
            "https://.claude.ai/x",
            "https://a..claude.ai/x",
            "https://evil_com.claude.ai/x",
            "https://\u{0435}vil.claude.ai/x",
        ] {
            assert!(anthropic_link(bad).is_none(), "{bad:?}");
        }
        assert!(anthropic_link("https://a-1.claude.ai/x\\y").is_some());
    }
}
