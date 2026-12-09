//! Platform Unix domain socket path length check shared by server and client.

use std::fmt;
use std::path::{Path, PathBuf};

/// Maximum Unix domain socket path length in bytes on this platform.
///
/// `sun_path` holds 104 bytes on macOS and iOS and 108 bytes on Linux,
/// including the trailing NUL byte. Checking this limit up front yields a
/// clearer diagnostic than the OS `SUN_LEN` error.
pub const SOCKET_PATH_MAX: usize = if cfg!(any(target_os = "macos", target_os = "ios")) {
    103
} else {
    107
};

/// Error returned when a Unix socket path exceeds the platform byte limit.
///
/// The `Display` implementation formats `path` with `Debug` quoting so control
/// characters are escaped safely.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SocketPathTooLong {
    /// Path that exceeded the platform limit.
    pub path: PathBuf,
    /// Platform maximum in bytes ([`SOCKET_PATH_MAX`]).
    pub max: usize,
}

impl SocketPathTooLong {
    /// Actionable remediation printed after the error by the server and CLI.
    pub const ADVICE: &'static str = "set TUG_STATE_DIR to a shorter path";

    /// Checks whether `path` fits within [`SOCKET_PATH_MAX`] bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SocketPathTooLong`] if `path` is longer than
    /// [`SOCKET_PATH_MAX`] bytes.
    pub fn check(path: &Path) -> Result<(), SocketPathTooLong> {
        if path.as_os_str().len() > SOCKET_PATH_MAX {
            return Err(SocketPathTooLong {
                path: path.to_owned(),
                max: SOCKET_PATH_MAX,
            });
        }
        Ok(())
    }
}

impl fmt::Display for SocketPathTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the socket's path {:?} is {} bytes, too long for a Unix socket on this system, \
             which takes at most {}",
            self.path,
            self.path.as_os_str().len(),
            self.max
        )
    }
}

impl std::error::Error for SocketPathTooLong {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_of_the_limit_fits_and_one_byte_more_does_not() {
        let at = |length: usize| PathBuf::from(format!("/{}", "s".repeat(length - 1)));
        assert_eq!(SocketPathTooLong::check(&at(SOCKET_PATH_MAX)), Ok(()));
        let over = at(SOCKET_PATH_MAX + 1);
        assert_eq!(
            SocketPathTooLong::check(&over),
            Err(SocketPathTooLong {
                path: over,
                max: SOCKET_PATH_MAX
            })
        );
    }

    #[test]
    fn the_advice_names_the_variable_and_reads_inside_a_sentence() {
        let advice = SocketPathTooLong::ADVICE;
        assert_eq!(advice, "set TUG_STATE_DIR to a shorter path");
        assert!(advice.starts_with(char::is_lowercase) && !advice.ends_with('.'));
    }

    #[test]
    fn the_sentence_names_the_path_its_length_and_the_limit() {
        fn holds<T: std::error::Error + Send + Sync + 'static>() {}
        holds::<SocketPathTooLong>();
        let too_long = SocketPathTooLong {
            path: PathBuf::from("/state/\u{1b}[2Jtug.sock"),
            max: 103,
        };
        assert_eq!(
            too_long.to_string(),
            "the socket's path \"/state/\\u{1b}[2Jtug.sock\" is 19 bytes, too long for a Unix \
             socket on this system, which takes at most 103"
        );
    }
}
