//! Graceful replacement of an existing `tug serve` process holding the same
//! state directory.
//!
//! Invoked only by the CLI entry point (`run_with_options`). The embeddable
//! [`super::start`] fails immediately with `Error::Locked` so in-process tests
//! never signal themselves.

use std::path::Path;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::time::Instant;
use tug_store::LockState;

use super::signals::Signals;
use super::{CORE_LIMIT, GRACE, run_blocking, verify_owner_only_dir};
use crate::error::Error;

/// How often we re-check the folder lock while waiting for the previous
/// server to drain and exit.
const POLL: Duration = Duration::from_millis(50);

/// Maximum wait for a previous `tug serve` to finish its graceful shutdown:
/// max(`GRACE`, configured `drain_timeout`) + core refresh/flush limit
/// (`CORE_LIMIT`, 35 s) + 3 s for SQLite WAL close and process exit.
fn wait_limit(drain_timeout: Option<Duration>) -> Duration {
    let proxy_wait = drain_timeout.map_or(GRACE, |d| d.max(GRACE));
    proxy_wait + CORE_LIMIT + Duration::from_secs(3)
}

/// How long we wait for a lock holder that just acquired the lock to finish
/// writing its PID before falling back to the control socket or giving up.
const PID_WAIT: Duration = Duration::from_millis(500);

/// Result of checking for and stopping any previous `tug serve`.
pub(super) enum Previous {
    /// The state folder is free (either idle or released by the previous
    /// server after `SIGTERM`).
    Proceed,
    /// A stop signal arrived on this process while waiting for the previous
    /// server to exit.
    Cancelled(&'static str),
}

/// If another `tug serve` holds `dir`'s lock, sends it one `SIGTERM` and
/// waits up to [`wait_limit`] for it to flush and release the lock. Never sends
/// `SIGKILL` or a second signal so an in-flight OAuth token refresh is never
/// cut short.
pub(super) async fn stop_previous(
    dir: &Path,
    socket: &Path,
    signals: &mut Signals,
    configured_drain_timeout: Option<Duration>,
) -> Result<Previous, Error> {
    match initial_probe(dir).await? {
        LockState::Free => Ok(Previous::Proceed),
        LockState::Held(initial_pid) => {
            let prev_drain = server_drain_timeout(socket).await;
            let effective = match (configured_drain_timeout, prev_drain) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            wait_for_previous(dir, socket, initial_pid, signals, wait_limit(effective)).await
        }
    }
}

async fn wait_for_previous(
    dir: &Path,
    socket: &Path,
    initial_pid: Option<u32>,
    signals: &mut Signals,
    limit: Duration,
) -> Result<Previous, Error> {
    let started = Instant::now();
    let deadline = started + limit;
    let mut signalled: Option<u32> = None;
    let mut holder = initial_pid;
    loop {
        if signalled.is_none() {
            signalled = maybe_signal(dir, socket, holder, started).await?;
        }
        if let Some(signal) = wait_step(signals).await {
            return Ok(Previous::Cancelled(signal));
        }
        match probe_lock(dir).await? {
            LockState::Free => {
                tracing::info!(pid = signalled, "previous tug serve stopped; starting");
                return Ok(Previous::Proceed);
            }
            LockState::Held(next) => {
                ensure_same_holder(dir, signalled, next)?;
                if Instant::now() >= deadline {
                    return Err(Error::Locked {
                        dir: dir.to_owned(),
                        pid: next.or(signalled),
                    });
                }
                holder = next;
            }
        }
    }
}

async fn maybe_signal(
    dir: &Path,
    socket: &Path,
    holder: Option<u32>,
    started: Instant,
) -> Result<Option<u32>, Error> {
    let timed_out = started.elapsed() >= PID_WAIT;
    let pid = match holder {
        Some(pid) => Some(pid),
        None if timed_out => pid_from_socket(socket).await,
        None => None,
    };
    if let Some(pid) = pid {
        signal_holder(dir, pid)?;
        return Ok(Some(pid));
    }
    if timed_out {
        return Err(Error::Locked {
            dir: dir.to_owned(),
            pid: None,
        });
    }
    Ok(None)
}

fn signal_holder(dir: &Path, pid: u32) -> Result<(), Error> {
    let Some(target) = valid_pid(pid) else {
        return Err(Error::Locked {
            dir: dir.to_owned(),
            pid: Some(pid),
        });
    };
    match kill(target, Signal::SIGTERM) {
        Ok(()) => {
            tracing::info!(pid, "stopping previous tug serve before starting");
            Ok(())
        }
        Err(Errno::ESRCH) => Ok(()),
        Err(error) => {
            tracing::warn!(pid, %error, "cannot signal previous tug serve");
            Err(Error::Locked {
                dir: dir.to_owned(),
                pid: Some(pid),
            })
        }
    }
}

/// Never signal PID 0 (our process group), PID 1 (init/launchd), ourselves,
/// or a value outside `pid_t`.
fn valid_pid(pid: u32) -> Option<Pid> {
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    i32::try_from(pid).ok().map(Pid::from_raw)
}

fn ensure_same_holder(dir: &Path, signalled: Option<u32>, next: Option<u32>) -> Result<(), Error> {
    if let (Some(sent), Some(other)) = (signalled, next)
        && other != sent
    {
        return Err(Error::Locked {
            dir: dir.to_owned(),
            pid: Some(other),
        });
    }
    Ok(())
}

async fn wait_step(signals: &mut Signals) -> Option<&'static str> {
    tokio::select! {
        biased;
        signal = signals.next() => Some(signal),
        () = tokio::time::sleep(POLL) => None,
    }
}

async fn pid_from_socket(socket: &Path) -> Option<u32> {
    tug_client::Client::new(socket)
        .server()
        .await
        .ok()
        .map(|server| server.pid)
}

async fn server_drain_timeout(socket: &Path) -> Option<Duration> {
    let secs = tug_client::Client::new(socket)
        .server()
        .await
        .ok()?
        .drain_timeout_seconds?;
    (secs.is_finite() && secs > 0.0).then(|| Duration::from_secs_f64(secs))
}

async fn initial_probe(dir: &Path) -> Result<LockState, Error> {
    let owned = dir.to_owned();
    run_blocking("checking the state folder's lock", move || {
        verify_owner_only_dir(&owned)?;
        tug_store::lock_state(&owned).map_err(Error::from)
    })
    .await?
}

async fn probe_lock(dir: &Path) -> Result<LockState, Error> {
    let owned = dir.to_owned();
    run_blocking("checking the state folder's lock", move || {
        tug_store::lock_state(&owned).map_err(Error::from)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_pid_refuses_special_and_self_pids() {
        assert_eq!(valid_pid(0), None);
        assert_eq!(valid_pid(1), None);
        assert_eq!(valid_pid(std::process::id()), None);
        assert_eq!(valid_pid(u32::MAX), None);
        let other = if std::process::id() == 42 { 43 } else { 42 };
        assert_eq!(valid_pid(other), Some(Pid::from_raw(other as i32)));
    }

    #[test]
    fn ensure_same_holder_refuses_a_different_concurrent_server() {
        let dir = Path::new("/tmp/state");
        assert!(ensure_same_holder(dir, Some(100), Some(100)).is_ok());
        assert!(ensure_same_holder(dir, Some(100), None).is_ok());
        assert!(ensure_same_holder(dir, None, Some(200)).is_ok());
        let err = ensure_same_holder(dir, Some(100), Some(200)).unwrap_err();
        assert!(matches!(err, Error::Locked { pid: Some(200), .. }));
    }

    #[test]
    fn wait_limit_extends_with_drain_timeout_and_never_shrinks_below_grace() {
        let base = GRACE + CORE_LIMIT + Duration::from_secs(3);
        assert_eq!(wait_limit(None), base);
        assert_eq!(wait_limit(Some(Duration::from_secs(1))), base);
        assert_eq!(
            wait_limit(Some(Duration::from_secs(30))),
            Duration::from_secs(30) + CORE_LIMIT + Duration::from_secs(3)
        );
    }
}
