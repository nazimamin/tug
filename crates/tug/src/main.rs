//! Binary entry point for `tug`.
//!
//! Parses CLI arguments using `tug-cli`, runs `tug serve` and `tug tui`
//! directly, and delegates every other subcommand to `tug_cli::execute`.
//! Execution runs on [`tug::runtime`] so hung blocking-pool tasks (such as
//! stalled DNS lookups) delay exit by at most one second.
//!
//! The binary installs jemalloc as its global allocator. For `tug serve`,
//! arenas are tuned before starting Tokio worker threads and flushed cleanly
//! after traffic bursts settle into idle without spawning extra threads or
//! using `unsafe`.

use std::cell::Cell;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use clap::Parser;
use tikv_jemalloc_ctl::{Access, AsName, Mib};
use tug::runtime::Hooks;
use tug_cli::{Cli, Command};
use tug_protocol::Text;

// Named here alone: the library `tug` and every test keep the system's
// allocator.
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Immediate arena decay returns freed 1 MiB request bodies right away (keeping
/// Wave 1..6 flat without mid-wave batch-decay pauses), while per-worker
/// `tcache` keeps small/medium allocations (headers, TLS records, SSE chunks)
/// lock-free until [`idle_reclaim`] flushes every worker's `tcache` on idle.
const DIRTY_DECAY_MS: isize = 0;

/// Cap active arenas to two instead of jemalloc's default `4 * ncpus` (64 on
/// a 16-core host) so waves reuse warm dirty pages with minimal cross-arena
/// fragmentation while per-worker `tcache` keeps small/medium allocations
/// lock-free.
const ARENA_COUNT: u32 = 2;

/// Round-robin counter assigning each Tokio runtime thread to `0..ARENA_COUNT`.
static NEXT_THREAD_ARENA: AtomicU32 = AtomicU32::new(0);

/// Monotonic generation bumped when the server settles into idle.
///
/// Each Tokio worker flushes its thread-local `tcache` once per epoch.
static RECLAIM_EPOCH: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static SEEN_RECLAIM_EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// Configures jemalloc's default and active arena decay timers once before
/// the async runtime starts worker threads for `tug serve`. On Linux, also
/// disables kernel transparent huge pages for `tug serve` (never for `tug claude`
/// children) so small extents and thread stacks do not fault 2 MiB pages.
fn configure_allocator() {
    #[cfg(target_os = "linux")]
    let _ = nix::sys::prctl::set_thp_disable(true);
    let _ = b"arenas.dirty_decay_ms\0".name().write(DIRTY_DECAY_MS);
    let _ = b"arenas.muzzy_decay_ms\0".name().write(0_isize);
    let Ok(narenas) = Access::<u32>::read(b"arenas.narenas\0".name()) else {
        return;
    };
    let count = ARENA_COUNT.min(narenas.max(1));
    let Ok(mut dirty): tikv_jemalloc_ctl::Result<Mib<[usize; 3]>> =
        b"arena.0.dirty_decay_ms\0".name().mib()
    else {
        return;
    };
    let Ok(mut muzzy): tikv_jemalloc_ctl::Result<Mib<[usize; 3]>> =
        b"arena.0.muzzy_decay_ms\0".name().mib()
    else {
        return;
    };
    for arena in 0..count {
        let Ok(index) = usize::try_from(arena) else {
            break;
        };
        dirty[1] = index;
        let _ = dirty.write(DIRTY_DECAY_MS);
        muzzy[1] = index;
        let _ = muzzy.write(0_isize);
    }
}

/// Pins a newly spawned Tokio runtime thread to one of the [`ARENA_COUNT`]
/// shared arenas and syncs its local reclaim epoch.
fn pin_thread_arena() {
    SEEN_RECLAIM_EPOCH.with(|seen| seen.set(RECLAIM_EPOCH.load(Ordering::Relaxed)));
    let Ok(narenas) = Access::<u32>::read(b"arenas.narenas\0".name()) else {
        return;
    };
    let count = ARENA_COUNT.min(narenas.max(1));
    let arena = NEXT_THREAD_ARENA.fetch_add(1, Ordering::Relaxed) % count;
    let _ = b"thread.arena\0".name().write(arena);
}

/// Flushes this thread's jemalloc `tcache` once per reclaim epoch, returning
/// `true` if a flush ran on this thread.
fn flush_this_thread_tcache() -> bool {
    let epoch = RECLAIM_EPOCH.load(Ordering::Acquire);
    let due = SEEN_RECLAIM_EPOCH.with(|seen| {
        if seen.get() == epoch {
            return false;
        }
        seen.set(epoch);
        true
    });
    if !due {
        return false;
    }
    let _ = b"thread.tcache.enabled\0".name().write(false);
    let _ = b"thread.tcache.enabled\0".name().write(true);
    true
}

/// Safely purges dirty and muzzy pages across every jemalloc arena after a
/// burst settles into idle, restoring each arena's prior decay setting so
/// normal arenas stay warm while oversize arenas keep `0`.
fn purge_all_arenas() {
    let _ = flush_this_thread_tcache();
    let Ok(narenas) = Access::<u32>::read(b"arenas.narenas\0".name()) else {
        return;
    };
    let Ok(mut dirty): tikv_jemalloc_ctl::Result<Mib<[usize; 3]>> =
        b"arena.0.dirty_decay_ms\0".name().mib()
    else {
        return;
    };
    let Ok(mut muzzy): tikv_jemalloc_ctl::Result<Mib<[usize; 3]>> =
        b"arena.0.muzzy_decay_ms\0".name().mib()
    else {
        return;
    };
    for arena in 0..narenas {
        let Ok(index) = usize::try_from(arena) else {
            break;
        };
        dirty[1] = index;
        if let Ok(previous) = dirty.update(0_isize) {
            if previous != 0 {
                let _ = dirty.write(previous);
            }
            muzzy[1] = index;
            let _ = muzzy.write(0_isize);
        }
    }
}

/// Maximum time a flushed worker waits for sibling workers to wake and flush
/// their own `tcache` during an idle reclaim pass.
const WORKER_FLUSH_CAP: Duration = Duration::from_millis(25);

/// Coordinates all Tokio worker threads to flush their `tcache` in parallel.
///
/// Once every worker has flushed, the last worker wakes the rest immediately.
/// If a worker was busy during the first pass, a second pass catches stragglers.
fn flush_workers(handle: &tokio::runtime::Handle) {
    let workers = handle.metrics().num_workers();
    if workers == 0 {
        return;
    }
    let gate = Arc::new((Mutex::new(0_usize), Condvar::new()));
    for _pass in 0..2 {
        let already = *gate.0.lock().unwrap_or_else(PoisonError::into_inner);
        if already >= workers {
            break;
        }
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let gate = Arc::clone(&gate);
            handles.push(handle.spawn(async move {
                if flush_this_thread_tcache() && workers > 1 {
                    hold_for_siblings(&gate, workers);
                }
            }));
        }
        handle.block_on(async {
            for task in handles {
                let _ = task.await;
            }
        });
    }
}

/// Hooks for `tug-store`'s background writer thread: pin it to arena 0 at
/// startup while keeping its `tcache` enabled during active batches (so writes
/// do not contend on arena locks during bursts or streaming), then flush its
/// `tcache` once writes settle into a quiet idle tick.
fn store_writer_hooks() -> tug::serve::WriterHooks {
    tug::serve::WriterHooks {
        on_start: Some(Box::new(|| {
            let _ = b"thread.arena\0".name().write(0_u32);
        })),
        on_idle: Some(Box::new(|| {
            let _ = b"thread.tcache.enabled\0".name().write(false);
            let _ = b"thread.tcache.enabled\0".name().write(true);
        })),
    }
}

/// Holds a flushed idle worker until all `workers` have flushed or
/// [`WORKER_FLUSH_CAP`] elapses, so Tokio wakes parked siblings in parallel.
fn hold_for_siblings(gate: &(Mutex<usize>, Condvar), workers: usize) {
    let (lock, ready) = gate;
    let mut flushed = lock.lock().unwrap_or_else(PoisonError::into_inner);
    *flushed += 1;
    if *flushed >= workers {
        ready.notify_all();
        return;
    }
    let deadline = Instant::now() + WORKER_FLUSH_CAP;
    while *flushed < workers {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, timed_out) = ready
            .wait_timeout(flushed, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        flushed = guard;
        if timed_out.timed_out() {
            break;
        }
    }
}

/// Reclaims freed memory once the server settles into idle: flushes every
/// Tokio worker thread's `tcache` without spawning new OS threads, then
/// purges dirty and muzzy pages across all arenas off the async threads.
fn idle_reclaim() -> tug::serve::Reclaim {
    Arc::new(|| {
        RECLAIM_EPOCH.fetch_add(1, Ordering::Release);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            flush_workers(&handle);
        }
        purge_all_arenas();
    })
}

fn main() -> ExitCode {
    // Wrong usage exits with code 2 inside `parse`, as clap does.
    let command = Cli::parse().into_command();
    let hooks = if matches!(command, Command::Serve(_)) {
        configure_allocator();
        Hooks {
            on_thread_start: Some(Arc::new(pin_thread_arena)),
        }
    } else {
        Hooks::default()
    };
    let ran = tug::runtime::run_with_hooks(hooks, async move {
        match command {
            Command::Serve(args) => {
                tug::serve::run_with_options(
                    Some(idle_reclaim()),
                    store_writer_hooks(),
                    tug::serve::Options {
                        activity_log: args.activity_log,
                        log_to: args.log_to,
                        control: args.control,
                    },
                )
                .await
            }
            Command::Tui(args) => run_tui(args).await,
            command @ (Command::Setup(_)
            | Command::Dashboard(_)
            | Command::Mcp(_)
            | Command::Claude(_)
            | Command::Codex(_)
            | Command::Status(_)
            | Command::Quota(_)
            | Command::Probe(_)
            | Command::Warmup(_)
            | Command::Resets(_)
            | Command::Advice(_)
            | Command::Distribute(_)
            | Command::Accounts(_)
            | Command::Switch(_)
            | Command::Threshold(_)
            | Command::Sessions(_)
            | Command::Pin(_)
            | Command::Unpin(_)
            | Command::Reserve(_)
            | Command::Unreserve(_)
            | Command::HoldModel(_)
            | Command::Rules(_)
            | Command::Why(_)
            | Command::Usage(_)
            | Command::Events(_)
            | Command::Statusline
            | Command::Hook(_)
            | Command::Env(_)
            | Command::Config(_)
            | Command::Doctor(_)
            | Command::Service(_)
            | Command::Alias(_)
            | Command::Completions(_)
            | Command::Reload(_)
            | Command::Drain(_)
            | Command::Undrain(_)
            | Command::Login(_)
            | Command::Import(_)
            | Command::Api(_)
            | Command::Callback(_)
            | Command::Skill(_)
            | Command::Version) => tug_cli::execute(command).await,
        }
    });
    ran.unwrap_or_else(|error| {
        eprintln!("{}", Text::new(&format!("tug: {error}")));
        ExitCode::FAILURE
    })
}

async fn run_tui(args: tug_cli::TuiArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_default();
    let state_dir = match tug_config::state_dir(
        std::env::var_os("TUG_STATE_DIR").as_deref(),
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ) {
        Ok(dir) => tug_config::absolute(dir, &cwd),
        Err(err) => {
            eprintln!("{}", Text::new(&format!("tug: {err}")));
            return ExitCode::FAILURE;
        }
    };
    let no_color = args.no_color || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let options = tug_tui::Options {
        socket: state_dir.join(tug_client::SOCKET_NAME),
        activity_log: args.activity_log,
        no_title: args.no_title,
        no_color,
        codex_importer: Some(Arc::new(read_default_codex_login)),
    };
    match tug_tui::run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", Text::new(&format!("tug: {err}")));
            if err.is_not_running() {
                eprintln!("Start it with: tug serve");
                ExitCode::from(3)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn read_default_codex_login() -> Result<tug_tui::ImportedCodex, String> {
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME is not set".to_owned())?;
    let path = std::path::PathBuf::from(home)
        .join(tug_providers::CODEX_CONFIG_DIR)
        .join(tug_providers::CODEX_STORED_LOGIN_FILE);
    let bytes =
        std::fs::read(&path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let stored = tug_providers::read_codex_stored_login(&bytes)
        .map_err(|e| format!("invalid Codex stored login: {e}"))?
        .ok_or_else(|| "no stored Codex OAuth login found".to_owned())?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let expires_ms = i64::try_from(now_ms).unwrap_or(0).saturating_add(3_600_000);
    let expires_at = tug_protocol::Timestamp::from_unix_millis(expires_ms)
        .map_err(|e| format!("invalid expiry timestamp: {e}"))?;
    let profile = stored.profile();
    Ok(tug_tui::ImportedCodex {
        credential: tug_protocol::NewCredential {
            access_token: tug_protocol::Secret::new(stored.access().expose()),
            refresh_token: stored
                .refresh()
                .map(|r| tug_protocol::Secret::new(r.expose())),
            expires_at,
            refresh_expires_at: None,
        },
        identity: Some(tug_protocol::NewIdentity {
            email: profile.email().map(|e| e.as_str().to_owned()),
            account_uuid: None,
            org_uuid: None,
            org_name: None,
            codex_account_id: profile
                .identity()
                .codex_account_id()
                .map(|id| id.as_str().to_owned()),
            codex_user_id: profile
                .identity()
                .codex_user_id()
                .map(|id| id.as_str().to_owned()),
            codex_plan_type: profile
                .plan()
                .codex_plan_type()
                .map(|p| p.as_str().to_owned()),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Configuring and purging jemalloc through `tikv-jemalloc-ctl` applies
    /// the expected decay timers and restores arena 0 cleanly after purging.
    #[test]
    fn configure_and_purge_apply_decay_timers_cleanly() {
        configure_allocator();
        let default_dirty: isize = b"arenas.dirty_decay_ms\0".name().read().unwrap();
        let default_muzzy: isize = b"arenas.muzzy_decay_ms\0".name().read().unwrap();
        let arena0_dirty: isize = b"arena.0.dirty_decay_ms\0".name().read().unwrap();
        let arena0_muzzy: isize = b"arena.0.muzzy_decay_ms\0".name().read().unwrap();
        assert_eq!(default_dirty, DIRTY_DECAY_MS);
        assert_eq!(default_muzzy, 0);
        assert_eq!(arena0_dirty, DIRTY_DECAY_MS);
        assert_eq!(arena0_muzzy, 0);

        let worker = std::thread::spawn(|| {
            let buf = vec![0xA5_u8; 4 * 1024 * 1024];
            let huge = vec![0x5A_u8; 9 * 1024 * 1024];
            std::hint::black_box((&buf, &huge));
        });
        worker.join().unwrap();

        let mut dirty: Mib<[usize; 3]> = b"arena.0.dirty_decay_ms\0".name().mib().unwrap();
        let narenas: u32 = Access::<u32>::read(b"arenas.narenas\0".name()).unwrap();
        let zero_before: Vec<usize> = (0..narenas)
            .filter_map(|arena| {
                let index = usize::try_from(arena).ok()?;
                dirty[1] = index;
                (Access::<isize>::read(&dirty).ok()? == 0).then_some(index)
            })
            .collect();

        purge_all_arenas();
        let after_dirty: isize = b"arena.0.dirty_decay_ms\0".name().read().unwrap();
        let after_muzzy: isize = b"arena.0.muzzy_decay_ms\0".name().read().unwrap();
        assert_eq!(after_dirty, DIRTY_DECAY_MS);
        assert_eq!(after_muzzy, 0);
        for index in zero_before {
            dirty[1] = index;
            assert_eq!(Access::<isize>::read(&dirty).unwrap(), 0);
        }
    }

    #[test]
    fn idle_reclaim_flushes_runtime_workers_and_advances_epoch() {
        let before = RECLAIM_EPOCH.load(Ordering::Acquire);
        let reclaim = idle_reclaim();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::task::spawn_blocking(move || reclaim())
                .await
                .unwrap();
        });
        assert!(RECLAIM_EPOCH.load(Ordering::Acquire) > before);
    }

    #[test]
    fn store_writer_hooks_pin_arena_zero_and_keep_tcache_enabled() {
        let hooks = store_writer_hooks();
        let (arena, tcache_after_start, tcache_after_idle) = std::thread::spawn(move || {
            (hooks.on_start.unwrap())();
            let arena: u32 = Access::<u32>::read(b"thread.arena\0".name()).unwrap();
            let after_start: bool =
                Access::<bool>::read(b"thread.tcache.enabled\0".name()).unwrap();
            (hooks.on_idle.unwrap())();
            let after_idle: bool = Access::<bool>::read(b"thread.tcache.enabled\0".name()).unwrap();
            (arena, after_start, after_idle)
        })
        .join()
        .unwrap();
        assert_eq!(arena, 0);
        assert!(tcache_after_start);
        assert!(tcache_after_idle);
    }
}
