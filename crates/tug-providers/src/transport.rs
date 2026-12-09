//! Transport failure classification for upstream calls that fail before a
//! reply head arrives.
//!
//! A transient failure reflects the socket or upstream host rather than the
//! selected account, so the proxy closes the attempt and lets the client retry
//! cleanly. Non-transient failures fail over to another eligible account
//! without blaming the account's credentials.
//!
//! Rust I/O, HTTP client, and TLS errors map into [`Cause`] (with
//! [`Cause::from`] handling [`io::ErrorKind`]). Client disconnects are not
//! represented here (the caller simply releases the slot), and local admission
//! queue saturation is answered with `503` via
//! [`ProxyRefusal::QueueFull`](crate::ProxyRefusal::QueueFull).

use std::fmt;
use std::io;

use tug_domain::Head;

/// Why an upstream call failed before its reply head arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// `ECONNRESET` or premature EOF: the connection was reset or closed
    /// before the reply head arrived.
    ConnectionReset,
    /// `ECONNREFUSED`: the upstream host refused the connection.
    ConnectionRefused,
    /// `ETIMEDOUT`: the operating system timed out the connection.
    TimedOut,
    /// `EPIPE`: writing the request hit a closed connection.
    BrokenPipe,
    /// The proxy's own connect deadline elapsed.
    ConnectTimeout,
    /// The proxy's own deadline for receiving the reply head elapsed.
    HeadersTimeout,
    /// The error response body stalled past the proxy's read deadline.
    BodyTimeout,
    /// The proxy aborted or timed out the call internally for a reason other
    /// than client disconnect.
    Aborted,
    /// DNS lookup failed (`ENOTFOUND` or `EAI_AGAIN`).
    ///
    /// Both permanent and temporary resolver errors map here and are treated
    /// as host-scoped transient failures.
    NameNotFound,
    /// `EHOSTUNREACH`: no route to the upstream host.
    HostUnreachable,
    /// `ENETUNREACH`: no route to the upstream host's network.
    NetworkUnreachable,
    /// `ENETDOWN`: the local network interface is down.
    NetworkDown,
    /// Per-account routing failure: the account's configured routing proxy
    /// failed to establish the tunnel or complete TLS over it. Never
    /// transient: fails over to another account and arms a 30-second routing
    /// cooldown.
    RoutingFailed,
    /// Any other transport error, such as a TLS verification failure,
    /// malformed HTTP response, or `ECONNABORTED`.
    Other,
}

impl Cause {
    /// Whether this failure is a host-scoped error: name resolution or routing
    /// to a host, which is transient unless another untried eligible account
    /// targets a different upstream host.
    #[must_use]
    pub fn is_host_transient(self) -> bool {
        matches!(
            self,
            Cause::NameNotFound
                | Cause::HostUnreachable
                | Cause::NetworkUnreachable
                | Cause::NetworkDown
        )
    }

    /// Returns whether another account on the same host would hit the same
    /// failure, so the client should retry instead of failing over.
    ///
    /// Pass `other_host_available = true` when an untried eligible account
    /// targets a different upstream host. Host-scoped failures then return
    /// `false` so the request fails over to that other host instead.
    #[must_use]
    pub fn is_transient_with(self, other_host_available: bool) -> bool {
        match self {
            Cause::ConnectionReset
            | Cause::ConnectionRefused
            | Cause::TimedOut
            | Cause::BrokenPipe
            | Cause::ConnectTimeout
            | Cause::HeadersTimeout
            | Cause::BodyTimeout
            | Cause::Aborted => true,
            Cause::NameNotFound
            | Cause::HostUnreachable
            | Cause::NetworkUnreachable
            | Cause::NetworkDown => !other_host_available,
            Cause::RoutingFailed | Cause::Other => false,
        }
    }

    /// Shorthand for [`Self::is_transient_with`]`(false)`.
    #[must_use]
    pub fn is_transient(self) -> bool {
        self.is_transient_with(false)
    }

    /// What `learn` is told of the failure, accounting for whether another
    /// untried eligible account targets a different upstream host.
    #[must_use]
    pub fn head_with(self, other_host_available: bool) -> Head {
        match self {
            Cause::RoutingFailed => Head::RoutingFailed,
            Cause::ConnectionReset
            | Cause::ConnectionRefused
            | Cause::TimedOut
            | Cause::BrokenPipe
            | Cause::ConnectTimeout
            | Cause::HeadersTimeout
            | Cause::BodyTimeout
            | Cause::Aborted
            | Cause::NameNotFound
            | Cause::HostUnreachable
            | Cause::NetworkUnreachable
            | Cause::NetworkDown
            | Cause::Other => Head::TransportFailed {
                transient: self.is_transient_with(other_host_available),
            },
        }
    }

    /// What `learn` is told of the failure when every account shares one host.
    #[must_use]
    pub fn head(self) -> Head {
        self.head_with(false)
    }
}

/// A fixed sentence for each cause, which a log line or an error can carry:
/// it holds nothing from outside, no address, header or body.
impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Cause::ConnectionReset => "the upstream connection was reset or closed",
            Cause::ConnectionRefused => "the upstream refused the connection",
            Cause::TimedOut => "the upstream connection timed out",
            Cause::BrokenPipe => "the upstream connection closed while the request was written",
            Cause::ConnectTimeout => "the upstream did not connect in time",
            Cause::HeadersTimeout => "the upstream sent no reply head in time",
            Cause::BodyTimeout => "the upstream body went silent past its deadline",
            Cause::Aborted => "the upstream call was abandoned",
            Cause::NameNotFound => "the upstream host's name does not resolve",
            Cause::HostUnreachable => "the upstream host is unreachable",
            Cause::NetworkUnreachable => "the upstream host's network is unreachable",
            Cause::NetworkDown => "the network is down",
            Cause::RoutingFailed => "the account's routing proxy could not be reached",
            Cause::Other => "the upstream call failed",
        })
    }
}

impl std::error::Error for Cause {}

/// Maps an [`io::ErrorKind`] to its transport [`Cause`]. An unexpected EOF
/// before the reply head arrives maps to [`Cause::ConnectionReset`].
impl From<io::ErrorKind> for Cause {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "io::ErrorKind is non-exhaustive, and every kind it adds is a failure no set names"
    )]
    fn from(kind: io::ErrorKind) -> Cause {
        match kind {
            io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof => Cause::ConnectionReset,
            io::ErrorKind::ConnectionRefused => Cause::ConnectionRefused,
            io::ErrorKind::TimedOut => Cause::TimedOut,
            io::ErrorKind::BrokenPipe => Cause::BrokenPipe,
            io::ErrorKind::HostUnreachable => Cause::HostUnreachable,
            io::ErrorKind::NetworkUnreachable => Cause::NetworkUnreachable,
            io::ErrorKind::NetworkDown => Cause::NetworkDown,
            _ => Cause::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERROR_CODES: [(Cause, &str); 14] = [
        (Cause::ConnectionReset, "ECONNRESET"),
        (Cause::ConnectionRefused, "ECONNREFUSED"),
        (Cause::TimedOut, "ETIMEDOUT"),
        (Cause::BrokenPipe, "EPIPE"),
        (Cause::ConnectTimeout, "CONNECT_TIMEOUT"),
        (Cause::HeadersTimeout, "HEADERS_TIMEOUT"),
        (Cause::BodyTimeout, "BODY_TIMEOUT"),
        (Cause::Aborted, "AbortError, TimeoutError"),
        (Cause::NameNotFound, "ENOTFOUND"),
        (Cause::NameNotFound, "EAI_AGAIN"),
        (Cause::HostUnreachable, "EHOSTUNREACH"),
        (Cause::NetworkUnreachable, "ENETUNREACH"),
        (Cause::NetworkDown, "ENETDOWN"),
        (
            Cause::Other,
            "any other code, such as a TLS error or ECONNABORTED",
        ),
    ];

    const SOCKET_TRANSIENT: [&str; 7] = [
        "ECONNRESET",
        "ECONNREFUSED",
        "ETIMEDOUT",
        "EPIPE",
        "CONNECT_TIMEOUT",
        "HEADERS_TIMEOUT",
        "BODY_TIMEOUT",
    ];
    const HOST_TRANSIENT: [&str; 5] = [
        "ENOTFOUND",
        "EAI_AGAIN",
        "EHOSTUNREACH",
        "ENETUNREACH",
        "ENETDOWN",
    ];

    fn cause_of(code: &str) -> Cause {
        ERROR_CODES
            .iter()
            .find(|(_, named)| *named == code)
            .map_or(Cause::Other, |&(cause, _)| cause)
    }

    #[test]
    fn socket_and_host_error_sets_are_transient_and_nothing_else_is() {
        // Every code of both sets is transient with one upstream host, the two
        // error names are, and `EACCES` or an error with no code is not.
        let not_transient: Vec<&str> = SOCKET_TRANSIENT
            .iter()
            .chain(&HOST_TRANSIENT)
            .copied()
            .filter(|code| cause_of(code).head() != Head::TransportFailed { transient: true })
            .collect();
        assert!(not_transient.is_empty(), "{not_transient:?}");
        assert!(Cause::Aborted.is_transient());
        let named: Vec<&str> = [
            "EACCES",
            "ECONNABORTED",
            "ERR_TLS_CERT_ALTNAME_INVALID",
            "ERR_SOCKET_CLOSED",
        ]
        .into_iter()
        .filter(|code| cause_of(code) != Cause::Other)
        .collect();
        assert!(named.is_empty(), "{named:?}");
        assert_eq!(
            Cause::Other.head(),
            Head::TransportFailed { transient: false }
        );
        assert!(!Cause::RoutingFailed.is_transient());
        assert_eq!(Cause::RoutingFailed.head(), Head::RoutingFailed);
        let transient = ERROR_CODES
            .iter()
            .filter(|(cause, _)| cause.is_transient())
            .count();
        assert_eq!(transient, SOCKET_TRANSIENT.len() + HOST_TRANSIENT.len() + 1);
    }

    #[test]
    fn each_cause_reads_as_a_fixed_sentence_that_fits_inside_another_message() {
        fn shared<T: std::error::Error + Send + Sync + 'static>() {}
        shared::<Cause>();
        let mut seen = std::collections::BTreeSet::new();
        for (cause, _) in ERROR_CODES {
            let text = cause.to_string();
            // A sentence of our own: lower case first, no full stop, plain
            // ASCII, and the same for every value of the kind. A cause holds
            // no field, so nothing from outside can reach it.
            assert!(text.starts_with(|c: char| c.is_ascii_lowercase()), "{text}");
            assert!(!text.ends_with('.'), "{text}");
            assert!(
                text.is_ascii() && !text.contains(char::is_control),
                "{text}"
            );
            assert_eq!(text, cause.to_string());
            seen.insert(text);
        }
        // `NameNotFound` stands for two DNS error codes in the table, and
        // every other cause has a sentence of its own.
        assert_eq!(seen.len(), ERROR_CODES.len() - 1);
    }

    #[test]
    fn an_io_error_maps_to_the_cause_node_would_report() {
        for (kind, cause) in [
            (io::ErrorKind::ConnectionReset, Cause::ConnectionReset),
            (io::ErrorKind::UnexpectedEof, Cause::ConnectionReset),
            (io::ErrorKind::ConnectionRefused, Cause::ConnectionRefused),
            (io::ErrorKind::TimedOut, Cause::TimedOut),
            (io::ErrorKind::BrokenPipe, Cause::BrokenPipe),
            (io::ErrorKind::HostUnreachable, Cause::HostUnreachable),
            (io::ErrorKind::NetworkUnreachable, Cause::NetworkUnreachable),
            (io::ErrorKind::NetworkDown, Cause::NetworkDown),
            (io::ErrorKind::ConnectionAborted, Cause::Other),
            (io::ErrorKind::PermissionDenied, Cause::Other),
            (io::ErrorKind::InvalidData, Cause::Other),
        ] {
            assert_eq!(Cause::from(kind), cause, "{kind:?}");
        }
    }
}
