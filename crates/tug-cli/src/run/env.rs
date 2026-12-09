//! The environment `claude` gets: the parent's, pointed at the proxy in the
//! launch's mode, with a timeout that outlasts the hold.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use tug_protocol::{ClientMode, ProxyState, Secret};

use crate::exit::Error;

/// An environment, by variable.
pub(crate) type Vars = BTreeMap<OsString, OsString>;

/// The variables that send a client's traffic through a proxy, in both
/// spellings, as `run` sets them.
const PROXY: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"];
/// The variables that list the hosts a client reaches without the proxy.
const NO_PROXY: [&str; 2] = ["NO_PROXY", "no_proxy"];
/// The hosts every launched client reaches directly, first in its `NO_PROXY`:
/// its own traffic to this machine stays out of the proxy, which refuses a
/// forward to loopback.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
/// The entry that would send every host around the proxy.
const ALL_HOSTS: &str = "*";
/// The certificate file Node adds to the authorities it trusts.
const EXTRA_CA: &str = "NODE_EXTRA_CA_CERTS";
/// The certificate bundle Rust / OpenSSL clients (such as Codex CLI) trust.
const SSL_CERT_FILE: &str = "SSL_CERT_FILE";
/// Codex CLI's dedicated custom CA bundle variable (`codex_http_client::custom_ca`).
const CODEX_CA_CERTIFICATE: &str = "CODEX_CA_CERTIFICATE";
/// Combined CA bundle filename (system roots plus `ca.pem`) written by `tug serve`.
pub(crate) const CA_BUNDLE_FILE: &str = "ca-bundle.pem";
/// Where Claude Code sends its API requests.
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
/// Where Codex CLI / OpenAI SDKs send API requests in base-URL mode.
const OPENAI_BASE_URL: &str = "OPENAI_BASE_URL";
/// Alternate ChatGPT base URL variable honored by Codex CLI.
const CHATGPT_BASE_URL: &str = "CHATGPT_BASE_URL";
/// Tug's launch-pin variable, stripped after Tug turns it into a launch rule.
const TC_ACCT: &str = "TC_ACCT";
/// How long Claude Code waits for an API reply, in milliseconds.
const TIMEOUT: &str = "API_TIMEOUT_MS";
/// Claude Code's own wait when `API_TIMEOUT_MS` is unset.
const CLAUDE_TIMEOUT_MS: i128 = 600_000;
/// What a held request's client waits beyond the hold, one more recheck.
const HOLD_MARGIN_MS: u64 = 60_000;
/// The user name of the proxy address in MITM mode. The token is its
/// password.
const USER: &str = "tug";
/// The path prefix that carries the token in base-URL mode.
const LAUNCH_PREFIX: &str = "/tug-launch/";

/// The child's environment and what building it noticed. It has no
/// `Debug`, because its proxy variables hold the launch's token.
pub(crate) struct ChildEnv {
    pub(crate) vars: Vars,
    /// The parent's `NO_PROXY` or `no_proxy` held `*`, which was dropped.
    pub(crate) dropped_all_hosts: bool,
}

/// Which CLI client `tug claude` / `tug codex` is preparing an environment for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetClient {
    /// Claude Code (`claude`).
    Claude,
    /// Codex CLI (`codex`).
    Codex,
}

/// The parent's environment `parent` with a launch's changes for Claude Code.
#[cfg(test)]
pub(crate) fn through_pool(
    parent: &Vars,
    mode: ClientMode,
    proxy: &ProxyState,
    token: &Secret,
) -> Result<ChildEnv, Error> {
    through_pool_for(TargetClient::Claude, parent, mode, proxy, token)
}

/// The parent's environment `parent` with a launch's changes for `target`.
///
/// In MITM mode the proxy variables carry `http://tug:<token>@<address>`,
/// `NO_PROXY` puts loopback first, the CA cert is passed through
/// `NODE_EXTRA_CA_CERTS` (plus `SSL_CERT_FILE` for Codex), and stale base-URL
/// variables are removed. In base-URL mode the client's base-URL points at
/// `http://<address>/tug-launch/<token>` (plus Codex's prefix for Codex) and
/// `NO_PROXY` keeps loopback first.
pub(crate) fn through_pool_for(
    target: TargetClient,
    parent: &Vars,
    mode: ClientMode,
    proxy: &ProxyState,
    token: &Secret,
) -> Result<ChildEnv, Error> {
    let token = token.expose();
    // The token goes into an address as it is, so it has to be one that
    // needs no escaping. The server's is hexadecimal.
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._~".contains(c);
    if token.is_empty() || !token.chars().all(plain) {
        return Err(super::Failure::Token.into());
    }
    let address = crate::server::connect_address(proxy.address);
    let mut vars = parent.clone();
    vars.remove(OsStr::new(TC_ACCT));
    let mut dropped_all_hosts = false;
    match mode {
        ClientMode::Mitm => {
            let url = OsString::from(format!("http://{USER}:{token}@{address}"));
            for name in PROXY {
                vars.insert(name.into(), url.clone());
            }
            let (merged, dropped) = no_proxy(&NO_PROXY.map(|name| parent.get(OsStr::new(name))));
            for name in NO_PROXY {
                vars.insert(name.into(), merged.clone().into());
            }
            dropped_all_hosts = dropped;
            vars.insert(EXTRA_CA.into(), proxy.authority_certificate.clone().into());
            match target {
                TargetClient::Claude => {
                    // A base address left from elsewhere would send the client
                    // around the tunnel.
                    vars.remove(OsStr::new(BASE_URL));
                }
                TargetClient::Codex => {
                    let bundle = ca_bundle_path(&proxy.authority_certificate);
                    vars.insert(SSL_CERT_FILE.into(), bundle.clone().into());
                    vars.insert(CODEX_CA_CERTIFICATE.into(), bundle.into());
                    vars.remove(OsStr::new(OPENAI_BASE_URL));
                    vars.remove(OsStr::new(CHATGPT_BASE_URL));
                }
            }
        }
        ClientMode::BaseUrl => {
            match target {
                TargetClient::Claude => {
                    let url = format!("http://{address}{LAUNCH_PREFIX}{token}");
                    vars.insert(BASE_URL.into(), url.into());
                }
                TargetClient::Codex => {
                    let prefix = tug_providers::CODEX_PREFIX;
                    let url = format!("http://{address}{LAUNCH_PREFIX}{token}{prefix}");
                    vars.insert(OPENAI_BASE_URL.into(), url.clone().into());
                    vars.insert(CHATGPT_BASE_URL.into(), url.into());
                }
            }
            // Tug sets the address and nothing else, so a proxy variable in the
            // parent's shell takes the client's requests, the launch's token in
            // their path, to that proxy first. The parent's proxies stay for
            // other hosts, and the loopback three come first in `NO_PROXY`, as
            // in MITM mode. A `*` stays too: with the address on this machine
            // it sends nothing around the pool.
            let (merged, all_hosts) = no_proxy(&NO_PROXY.map(|name| parent.get(OsStr::new(name))));
            let merged = if all_hosts {
                format!("{merged},{ALL_HOSTS}")
            } else {
                merged
            };
            for name in NO_PROXY {
                vars.insert(name.into(), merged.clone().into());
            }
        }
        ClientMode::Unknown | _ => return Err(Error::Mode),
    }
    if target == TargetClient::Claude {
        raise_timeout(&mut vars, proxy.hold_seconds);
    }
    Ok(ChildEnv {
        vars,
        dropped_all_hosts,
    })
}

/// Derives the combined CA bundle path (`ca-bundle.pem`) alongside `ca.pem`.
pub(crate) fn ca_bundle_path(authority_certificate: &str) -> String {
    let path = std::path::Path::new(authority_certificate);
    path.with_file_name(CA_BUNDLE_FILE)
        .to_string_lossy()
        .into_owned()
}

/// The `NO_PROXY` a launched client gets, from the values the parent has for
/// its spellings, and whether one of them held `*`. The loopback hosts come
/// first, then the parent's entries: split on commas, trimmed, the empty ones
/// and `*` dropped, and each kept once whatever its case, the first spelling of
/// it winning. `*` would send every host around the proxy, the provider's among
/// them, which silently turns the launch into one without the pool.
pub(crate) fn no_proxy(inherited: &[Option<&OsString>]) -> (String, bool) {
    let parent: Vec<String> = inherited
        .iter()
        .flatten()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    let entries = parent.iter().flat_map(|value| value.split(','));
    let mut seen: Vec<String> = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped = false;
    for entry in LOOPBACK.into_iter().chain(entries) {
        let host = entry.trim();
        dropped |= host == ALL_HOSTS;
        let folded = host.to_lowercase();
        if host.is_empty() || host == ALL_HOSTS || seen.contains(&folded) {
            continue;
        }
        seen.push(folded);
        kept.push(host);
    }
    (kept.join(","), dropped)
}

/// Raises `API_TIMEOUT_MS` so the child client outlasts a hold of
/// `hold_seconds`.
///
/// When holding is enabled, the child needs `hold_seconds + 60s`. If the
/// existing `API_TIMEOUT_MS` parses to a smaller value, it is raised. Unset,
/// zero, or non-numeric values are treated as Claude Code's 600,000 ms default.
pub(crate) fn raise_timeout(vars: &mut Vars, hold_seconds: u64) {
    if hold_seconds == 0 {
        return;
    }
    let needed = hold_seconds
        .saturating_mul(1_000)
        .saturating_add(HOLD_MARGIN_MS);
    let current = vars
        .get(OsStr::new(TIMEOUT))
        .and_then(|value| parse_leading_int(&value.to_string_lossy()))
        .filter(|millis| *millis != 0)
        .unwrap_or(CLAUDE_TIMEOUT_MS);
    if current < i128::from(needed) {
        vars.insert(TIMEOUT.into(), needed.to_string().into());
    }
}

/// Parses a leading signed base-10 integer, skipping leading whitespace and
/// stopping at the first non-digit character.
///
/// Returns `None` if no digits follow the optional sign, and saturates at
/// `i128` bounds on overflow.
fn parse_leading_int(text: &str) -> Option<i128> {
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let digits: Vec<i128> = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .map(|digit| i128::from(digit - b'0'))
        .collect();
    if digits.is_empty() {
        return None;
    }
    let value = digits.iter().fold(0_i128, |value, digit| {
        value.saturating_mul(10).saturating_add(*digit)
    });
    Some(if negative { -value } else { value })
}

/// Returns `true` when the environment supplies Claude Code with its own
/// non-empty API key or OAuth token, bypassing its stored login.
pub(crate) fn names_own_login(vars: &Vars) -> bool {
    ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"]
        .iter()
        .any(|name| {
            vars.get(OsStr::new(name))
                .is_some_and(|value| !value.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(values: &[Option<&str>]) -> (String, bool) {
        let values: Vec<Option<OsString>> = values
            .iter()
            .map(|value| value.map(OsString::from))
            .collect();
        let values: Vec<Option<&OsString>> = values.iter().map(Option::as_ref).collect();
        no_proxy(&values)
    }

    fn vars(pairs: &[(&str, &str)]) -> Vars {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    fn proxy(hold_seconds: u64) -> ProxyState {
        ProxyState {
            address: "127.0.0.1:3457".parse().unwrap(),
            default_client_mode: ClientMode::Mitm,
            hold_seconds,
            authority_certificate: "/state/tug/ca/ca.pem".to_owned(),
            authority_renews_from: tug_protocol::Timestamp::from_unix_millis(0).unwrap(),
        }
    }

    fn timeout_after(parent: Option<&str>, hold_seconds: u64) -> Option<String> {
        let mut env = Vars::new();
        if let Some(value) = parent {
            env.insert(TIMEOUT.into(), value.into());
        }
        raise_timeout(&mut env, hold_seconds);
        env.get(OsStr::new(TIMEOUT))
            .map(|value| value.to_string_lossy().into_owned())
    }

    /// The parent's `NO_PROXY` and `no_proxy`, what the child gets after
    /// the loopback three, and whether a `*` was dropped.
    const NO_PROXY_CASES: [(Option<&str>, Option<&str>, &str, bool); 10] = [
        (None, None, "", false),
        (Some(""), None, "", false),
        (Some("  .test ,, 127.0.0.1 "), None, ",.test", false),
        (
            Some("LOCALHOST,Dev.Test,dev.test"),
            None,
            ",Dev.Test",
            false,
        ),
        // Both spellings of the variable are read; overlap collapses.
        (
            Some(".test"),
            Some(".test,.example"),
            ",.test,.example",
            false,
        ),
        // Wildcard `*` is dropped and flagged while keeping other entries.
        (Some("*"), None, "", true),
        (Some(" * , .test"), None, ",.test", true),
        (None, Some(".test, *"), ",.test", true),
        (Some(".test,*.example"), None, ",.test,*.example", false),
        // A leading dot and a port are the operator's to mean, and kept.
        (
            Some(".test,dev.internal:8080"),
            None,
            ",.test,dev.internal:8080",
            false,
        ),
    ];

    #[test]
    fn no_proxy_has_the_loopback_three_and_each_entry_once() {
        // Always emits the loopback trio first, trims entries, and deduplicates
        // case-insensitively.
        for (upper, lower, after_trio, dropped) in NO_PROXY_CASES {
            let expected = (format!("localhost,127.0.0.1,::1{after_trio}"), dropped);
            assert_eq!(merged(&[upper, lower]), expected, "{upper:?} {lower:?}");
        }
    }

    /// The parent's `API_TIMEOUT_MS`, the hold in seconds, and the child's.
    const TIMEOUT_CASES: [(Option<&str>, u64, Option<&str>); 15] = [
        (None, 3600, Some("3660000")),
        (Some("1000"), 120, Some("180000")),
        // Unset counts as Claude Code's own 600,000, which outlasts 120 s
        // and a hold of 540 s with its minute, but not one of 541.
        (None, 120, None),
        (None, 540, None),
        (None, 541, Some("601000")),
        (Some("0"), 120, Some("0")),
        (Some("7200000"), 3600, Some("7200000")),
        // Leading digits are parsed while trailing units are ignored.
        (Some("0"), 3600, Some("3660000")),
        (Some("soon"), 120, Some("soon")),
        (Some("soon"), 3600, Some("3660000")),
        (Some(" 5000000ms"), 3600, Some(" 5000000ms")),
        (Some("-5"), 120, Some("180000")),
        // When `hold_seconds` is 0, `API_TIMEOUT_MS` is left untouched.
        (None, 0, None),
        (Some("1000"), 0, Some("1000")),
        (Some("1"), u64::MAX, Some("18446744073709551615")),
    ];

    #[test]
    fn a_hold_raises_the_timeout_to_the_hold_plus_a_minute() {
        // When holding is enabled, `API_TIMEOUT_MS` is raised to at least
        // `hold_seconds + 60s` in both client modes while preserving longer timeouts.
        for (parent, hold_seconds, child) in TIMEOUT_CASES {
            assert_eq!(
                timeout_after(parent, hold_seconds).as_deref(),
                child,
                "{parent:?} {hold_seconds}"
            );
        }
        let token = Secret::new("ab12");
        for mode in [ClientMode::Mitm, ClientMode::BaseUrl] {
            let env = through_pool(&Vars::new(), mode, &proxy(3600), &token).unwrap();
            let timeout = env.vars.get(OsStr::new(TIMEOUT));
            assert_eq!(timeout, Some(&OsString::from("3660000")), "{mode:?}");
        }
    }

    #[test]
    fn parse_leading_int_reads_base_ten_prefix() {
        let cases = [
            ("42", Some(42)),
            ("  42", Some(42)),
            ("+42", Some(42)),
            ("-42", Some(-42)),
            ("42.9", Some(42)),
            ("1e6", Some(1)),
            ("0x10", Some(0)),
            ("", None),
            ("-", None),
            ("abc", None),
            (
                "99999999999999999999999999999999999999999999",
                Some(i128::MAX),
            ),
        ];
        for (text, value) in cases {
            assert_eq!(parse_leading_int(text), value, "{text:?}");
        }
    }

    #[test]
    fn mitm_names_the_proxy_with_the_token_and_base_url_carries_it_in_the_path() {
        let parent = vars(&[
            ("ANTHROPIC_BASE_URL", "http://elsewhere:1"),
            ("HTTPS_PROXY", "http://corp.example:8080"),
            ("NO_PROXY", ".test"),
            ("PATH", "/usr/bin"),
        ]);
        let token = Secret::new("ab12");
        let mitm = through_pool(&parent, ClientMode::Mitm, &proxy(0), &token).unwrap();
        let expected = vars(&[
            ("HTTPS_PROXY", "http://tug:ab12@127.0.0.1:3457"),
            ("HTTP_PROXY", "http://tug:ab12@127.0.0.1:3457"),
            ("NODE_EXTRA_CA_CERTS", "/state/tug/ca/ca.pem"),
            ("NO_PROXY", "localhost,127.0.0.1,::1,.test"),
            ("PATH", "/usr/bin"),
            ("http_proxy", "http://tug:ab12@127.0.0.1:3457"),
            ("https_proxy", "http://tug:ab12@127.0.0.1:3457"),
            ("no_proxy", "localhost,127.0.0.1,::1,.test"),
        ]);
        assert_eq!(mitm.vars, expected);
        assert!(!mitm.dropped_all_hosts);

        // Base-URL mode keeps the parent's proxy for other hosts and puts the
        // loopback three first in both spellings of `NO_PROXY`, so the request
        // with the token in its path goes to the pool alone. Tug sets the
        // address and nothing else.
        let base = through_pool(&parent, ClientMode::BaseUrl, &proxy(0), &token).unwrap();
        let expected = vars(&[
            (
                "ANTHROPIC_BASE_URL",
                "http://127.0.0.1:3457/tug-launch/ab12",
            ),
            ("HTTPS_PROXY", "http://corp.example:8080"),
            ("NO_PROXY", "localhost,127.0.0.1,::1,.test"),
            ("PATH", "/usr/bin"),
            ("no_proxy", "localhost,127.0.0.1,::1,.test"),
        ]);
        assert_eq!(base.vars, expected);
        assert!(!base.dropped_all_hosts);

        // A `*` the parent has is kept there: it sends nothing around the
        // pool when the address is on this machine.
        let everything = vars(&[
            ("http_proxy", "http://corp.example:8080"),
            ("no_proxy", "*"),
        ]);
        let base = through_pool(&everything, ClientMode::BaseUrl, &proxy(0), &token).unwrap();
        for name in ["NO_PROXY", "no_proxy"] {
            let value = base.vars.get(OsStr::new(name));
            assert_eq!(
                value,
                Some(&OsString::from("localhost,127.0.0.1,::1,*")),
                "{name}"
            );
        }
        assert!(!base.dropped_all_hosts);

        let v6 = ProxyState {
            address: "[::1]:3457".parse().unwrap(),
            ..proxy(0)
        };
        let base = through_pool(&Vars::new(), ClientMode::BaseUrl, &v6, &token).unwrap();
        assert_eq!(
            base.vars.get(OsStr::new(BASE_URL)),
            Some(&OsString::from("http://[::1]:3457/tug-launch/ab12"))
        );
    }

    #[test]
    fn a_token_that_an_address_cannot_carry_as_it_is_is_refused() {
        for token in ["", "a b", "a@b", "a/b", "a:b", "a%b", "ä"] {
            let built = through_pool(
                &Vars::new(),
                ClientMode::Mitm,
                &proxy(0),
                &Secret::new(token),
            );
            assert!(
                matches!(built, Err(Error::Run(super::super::Failure::Token))),
                "{token:?}"
            );
        }
    }

    #[test]
    fn a_key_or_a_token_in_the_environment_is_a_login_of_its_own() {
        assert!(!names_own_login(&vars(&[("PATH", "/bin")])));
        assert!(!names_own_login(&vars(&[("ANTHROPIC_API_KEY", "")])));
        assert!(names_own_login(&vars(&[("ANTHROPIC_API_KEY", "k")])));
        assert!(names_own_login(&vars(&[("CLAUDE_CODE_OAUTH_TOKEN", "t")])));
    }
}
