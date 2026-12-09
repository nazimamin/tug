//! Raises the process soft limit for open file descriptors (`RLIMIT_NOFILE`).
//!
//! macOS defaults to a soft limit of 256 descriptors (roughly 120 concurrent
//! proxied connections, each using one client socket and one upstream socket),
//! which sits below Tug's default 256 upstream-socket and 256 held-request
//! limits.
//!
//! `tug serve` raises the soft limit to the hard limit before binding any
//! listeners, capping at [`CEILING`] when the hard limit is unlimited. If
//! raising the limit fails, a warning is logged and startup continues with the
//! current limit.

use nix::sys::resource::{RLIM_INFINITY, Resource, getrlimit, rlim_t, setrlimit};

/// The soft limit asked for when the hard limit is unlimited. It is far
/// above what Tug's own limits can use, and within the most macOS lets one
/// process open (`kern.maxfilesperproc`, 245,760 on a current Mac). Where
/// a system allows less, the ask is halved until it is taken.
const CEILING: rlim_t = 65_536;

/// Raises this process's soft file-descriptor limit and logs the before and
/// after values.
///
/// Called once during startup after reading `config.toml` and before binding
/// any listeners. Subsequent calls in the same process are no-ops.
pub(super) fn raise() {
    let (soft, hard) = match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok(limits) => limits,
        Err(error) => {
            tracing::warn!(%error, "the limit of open files cannot be read, and stays as it is");
            return;
        }
    };
    let wanted = wanted(soft, hard);
    if wanted == soft {
        tracing::info!(before = soft, after = soft, "the limit of open files");
        return;
    }
    match settle(soft, wanted, |asked| {
        setrlimit(Resource::RLIMIT_NOFILE, asked, hard)
    }) {
        Ok(after) => tracing::info!(before = soft, after, "the limit of open files"),
        Err(error) => tracing::warn!(
            before = soft,
            wanted,
            %error,
            "the limit of open files cannot be raised, and stays as it is"
        ),
    }
}

/// The soft limit to ask for, given the `soft` and `hard` limits: the hard
/// one, or [`CEILING`] when that is unlimited, and never less than the
/// soft one already is.
fn wanted(soft: rlim_t, hard: rlim_t) -> rlim_t {
    let most = if hard == RLIM_INFINITY { CEILING } else { hard };
    most.max(soft)
}

/// Asks `set` for `wanted`, and for half as much each time it refuses,
/// while that is still above `soft`. Gives the value taken, or the last
/// refusal.
fn settle<E>(
    soft: rlim_t,
    wanted: rlim_t,
    mut set: impl FnMut(rlim_t) -> Result<(), E>,
) -> Result<rlim_t, E> {
    let mut asked = wanted;
    loop {
        match set(asked) {
            Ok(()) => return Ok(asked),
            Err(error) if asked / 2 <= soft => return Err(error),
            Err(_) => asked /= 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hard limit when it has one, the ceiling when it has none, and
    /// never a limit lower than the one in force.
    #[test]
    fn the_soft_limit_is_raised_to_the_hard_one_or_the_ceiling() {
        assert_eq!(wanted(256, 10_240), 10_240);
        assert_eq!(wanted(256, RLIM_INFINITY), CEILING);
        assert_eq!(wanted(200_000, RLIM_INFINITY), 200_000);
        assert_eq!(wanted(1_024, 1_024), 1_024);
        assert_eq!(wanted(RLIM_INFINITY, RLIM_INFINITY), RLIM_INFINITY);
    }

    /// A system that allows less than the ask takes the first half that
    /// fits, and one that allows nothing above the soft limit leaves it.
    #[test]
    fn a_refused_ask_is_halved_until_it_is_taken_or_reaches_the_soft_limit() {
        let mut asked = Vec::new();
        let taken = settle(256, 65_536, |value| {
            asked.push(value);
            if value <= 10_240 {
                Ok(())
            } else {
                Err("refused")
            }
        });
        assert_eq!(taken, Ok(8_192));
        assert_eq!(asked, [65_536, 32_768, 16_384, 8_192]);

        let mut asked = Vec::new();
        let none = settle(256, 1_024, |value| {
            asked.push(value);
            Err::<(), _>("refused")
        });
        assert_eq!(none, Err("refused"));
        assert_eq!(asked, [1_024, 512]);
    }
}
