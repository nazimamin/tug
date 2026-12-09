//! Loopback proxy environment variable filtering for `xtask` child processes.
//!
//! Proxy variables pointing to loopback target a locally running proxy (such
//! as Tug itself). Build and CI commands must not depend on or tunnel through
//! a local Tug instance, so loopback proxy variables are stripped while
//! external proxy settings are preserved.

use std::net::IpAddr;

/// Dropped when their value names this machine.
const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// Dropped along with them, because they only make sense next to the dropped
/// proxy: its exceptions, and the certificate authority a local proxy that
/// reads TLS would ask Node to trust.
const DROPPED_ALONG: [&str; 3] = ["NO_PROXY", "no_proxy", "NODE_EXTRA_CA_CERTS"];

/// Returns sorted names of loopback proxy variables (and paired exception/CA
/// variables) that should be removed from a child environment.
pub fn to_drop(vars: &[(String, String)]) -> Vec<String> {
    let mut dropped: Vec<String> = vars
        .iter()
        .filter(|(name, value)| PROXY_VARS.contains(&name.as_str()) && names_this_machine(value))
        .map(|(name, _)| name.clone())
        .collect();
    if !dropped.is_empty() {
        let along = vars
            .iter()
            .filter(|(name, _)| DROPPED_ALONG.contains(&name.as_str()));
        dropped.extend(along.map(|(name, _)| name.clone()));
    }
    dropped.sort();
    dropped
}

/// Whether a proxy URL's host is this machine: `localhost`, or an address in
/// `127.0.0.0/8` or `::1`. Takes the forms curl accepts: with or without a
/// scheme, with credentials, a port, a path, and an IPv6 address in brackets.
fn names_this_machine(url: &str) -> bool {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host_and_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match host_and_port.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed),
        None => host_and_port.split(':').next().unwrap_or(host_and_port),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_loopback_proxy_by_ip_is_dropped_with_no_proxy_and_the_node_certificates() {
        let vars = env(&[
            ("HTTPS_PROXY", "http://127.0.0.1:3456"),
            ("http_proxy", "http://127.0.0.2:3456"),
            ("NO_PROXY", "localhost,127.0.0.1"),
            ("NODE_EXTRA_CA_CERTS", "/tmp/ca.pem"),
            ("PATH", "/usr/bin"),
        ]);
        assert_eq!(
            to_drop(&vars),
            [
                "HTTPS_PROXY",
                "NODE_EXTRA_CA_CERTS",
                "NO_PROXY",
                "http_proxy"
            ]
        );
    }

    #[test]
    fn a_loopback_proxy_by_name_is_dropped() {
        let vars = env(&[("ALL_PROXY", "socks5://LocalHost:1080")]);
        assert_eq!(to_drop(&vars), ["ALL_PROXY"]);
    }

    #[test]
    fn a_loopback_proxy_with_a_path_is_dropped() {
        let vars = env(&[("https_proxy", "http://127.0.0.1:3456/some/path?x=1")]);
        assert_eq!(to_drop(&vars), ["https_proxy"]);
    }

    #[test]
    fn a_loopback_proxy_with_credentials_in_the_url_is_dropped() {
        let vars = env(&[("HTTP_PROXY", "http://user:p%40ss@localhost:3456")]);
        assert_eq!(to_drop(&vars), ["HTTP_PROXY"]);
    }

    #[test]
    fn an_ipv6_loopback_proxy_in_brackets_is_dropped() {
        let vars = env(&[("HTTPS_PROXY", "http://[::1]:3456"), ("all_proxy", "[::1]")]);
        assert_eq!(to_drop(&vars), ["HTTPS_PROXY", "all_proxy"]);
    }

    #[test]
    fn a_proxy_on_another_machine_is_left_alone() {
        let vars = env(&[
            ("HTTPS_PROXY", "http://proxy.example.com:8080"),
            ("HTTP_PROXY", "http://10.0.0.1:3128"),
            ("ALL_PROXY", "http://127.0.0.1.example.com:3128"),
            ("NO_PROXY", "localhost"),
            ("NODE_EXTRA_CA_CERTS", "/etc/ca.pem"),
        ]);
        assert_eq!(to_drop(&vars), Vec::<String>::new());
    }

    #[test]
    fn no_proxy_at_all_drops_nothing() {
        let vars = env(&[("PATH", "/usr/bin"), ("NO_PROXY", "localhost")]);
        assert_eq!(to_drop(&vars), Vec::<String>::new());
    }
}
