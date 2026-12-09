//! Server lifecycle orchestration for `tug serve`.
//!
//! Provides the embeddable [`start`] API (which reads no environment variables
//! and installs no process signal handlers) alongside the CLI entry points
//! [`run`], [`run_with_reclaim`], and [`run_with_options`].
//!
//! # Startup sequence
//!
//! [`start`] brings up every subsystem in strict dependency order:
//!
//! 1. Read and validate `config.toml`, then raise the process soft limit for
//!    open file descriptors (`files::raise`).
//! 2. Verify the state directory is owner-only (`0700`), open `tug-store` and
//!    acquire its exclusive folder lock, and remove any stale socket file.
//! 3. Populate an empty state directory from `test.seed` when configured
//!    (`seed::fill`), and adopt any orphaned import credentials left by a
//!    previous crash (`adopt::recover_imports`).
//! 4. Load or generate the local MITM certificate chain under `<state_dir>/ca`.
//! 5. Convert the store snapshot into `tug-core` startup state
//!    (`snapshot::build_start`).
//! 6. Start `tug_core::Core`.
//! 7. Spawn the persistence bridge forwarding core saves and acknowledgments to
//!    the store (`bridge::spawn`).
//! 8. Bind and start the data-plane HTTP/HTTPS proxy listener.
//! 9. Bind the control API (`tug.sock` in the state directory, plus any
//!    enabled TCP control listener). Binding the control socket last ensures
//!    clients discovering the server through `tug.sock` never connect before
//!    the proxy port is ready.
//!
//! If any step fails, every subsystem started in earlier steps is stopped and
//! the store is closed, releasing the state directory lock.
//!
//! # CLI command lifecycle
//!
//! [`run_with_options`] initializes logging from `TUG_LOG`, resolves paths and
//! overrides from the environment, registers `SIGINT`/`SIGTERM`/`SIGHUP`
//! handlers, gracefully replaces any previous `tug serve` holding the same
//! state directory, starts the server, and coordinates ordered shutdown on
//! signals.

mod activity;
mod adopt;
mod bridge;
mod crash;
mod files;
mod log;
mod replace;
mod seed;
mod signals;
mod snapshot;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod title;

use std::env;
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_config::{Config, ConfigFile, LogLevel, TestConfig};
use tug_core::{Core, Time};
use tug_protocol::Text;
use tug_proxy::{Authority, Proxy, RequestLogSettings, Settings};
use tug_store::Store;

use crate::error::Error;
use signals::Signals;

pub use seed::{Seed, SeedAccount, SeedReading};
pub use tug_core::{Now, system_time};

/// How long a stop lets the proxy's connections finish the reply in hand before
/// it cuts them: Tug's hard exit two seconds after the signal.
const GRACE: Duration = Duration::from_secs(2);
/// How long a stop waits for the core's tasks: a change already queued,
/// and one token refresh that has reached the provider, whose answer may
/// hold the only copy of a rotated refresh token, with the write of what it
/// brings. One attempt takes up to the providers crate's 30 seconds, and
/// the write is given five more. No new attempt starts once the stop has
/// begun.
const CORE_LIMIT: Duration = Duration::from_secs(tug_providers::REFRESH_TIMEOUT.as_secs() + 5);
/// The permission bits of the group and of other users, which the state
/// folder must not have.
const NOT_OWNER: u32 = 0o077;
/// The folder of the certificate chain, inside the state folder.
const CHAIN_DIR: &str = "ca";
/// Claude Code's config folder inside `HOME`, where it keeps it when
/// `CLAUDE_CONFIG_DIR` names no other: the providers crate's.
const CLAUDE_IN_HOME: &str = tug_providers::CONFIG_IN_HOME;
/// How long the pool must stay continuously idle after a burst before running
/// the allocator reclaim callback once. Placed just after the connector's 3 s
/// excess-socket trim (`SHORT_IDLE`) and `tug-store`'s 3-quiet-tick idle
/// checkpoint and queue shrink (3 to 4 s) so trimmed connection, SQLite, and
/// writer-queue buffers are all reclaimed in the same pass before the 5 s
/// post-load rest reading.
const IDLE_RECLAIM_DELAY: Duration = Duration::from_millis(4_200);

/// Callback invoked once after a burst settles into continuous idle to return
/// freed allocator pages to the system.
pub type Reclaim = Arc<dyn Fn() + Send + Sync>;

/// Lifecycle hooks passed through to `tug-store`'s background writer thread.
pub use tug_store::WriterHooks;

/// File and directory locations used by [`start`].
///
/// [`run`] resolves these from environment variables and defaults, while tests
/// supply isolated temporary paths directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Paths {
    /// Path to `config.toml` (may be absent, in which case defaults apply).
    pub config: PathBuf,
    /// Path to the state directory (created with mode `0700` if missing).
    pub state_dir: PathBuf,
    /// Path to Claude Code's configuration directory, used to read session
    /// titles.
    pub claude_config_dir: PathBuf,
}

/// Handle to a running `tug serve` instance returned by [`start`].
///
/// Owns the running `Core`, proxy listener, control API listener(s), and
/// persistence bridge. Call [`Running::stop`] for ordered graceful shutdown.
/// Dropping `Running` without calling `stop` leaves background tasks to Tokio
/// runtime teardown and leaves `tug.sock` on disk for the next startup to
/// remove.
#[derive(Debug)]
pub struct Running {
    core: Arc<Core>,
    proxy: SocketAddr,
    control: Option<SocketAddr>,
    socket: PathBuf,
    certificate: PathBuf,
    listeners: Listeners,
    api: TaskGroup,
    reclaim: TaskGroup,
    activity: TaskGroup,
    title: TaskGroup,
    bridge: TaskGroup,
    hurry: CancellationToken,
    _crash: crash::CrashGuard,
}

/// Handle that accelerates an in-progress or future [`Running::stop`].
///
/// Calling [`Hurry::now`] immediately cuts active proxy connections and skips
/// the 2-second grace wait on control API connections. Shutdown still waits
/// for `Core` so any in-flight OAuth token refresh can finish and persist its
/// rotated refresh token. `tug serve` triggers this on a second stop signal.
#[derive(Debug, Clone)]
pub struct Hurry(CancellationToken);

impl Hurry {
    /// Immediately cuts open proxy and control API connections during shutdown.
    pub fn now(&self) {
        self.0.cancel();
    }
}

/// Tracks the proxy accept loop and active client connections.
///
/// Cancelling `stop` stops accepting new connections while letting in-flight
/// responses finish. Cancelling `cut` drops remaining open connections.
#[derive(Debug, Default)]
struct Listeners {
    tasks: TaskTracker,
    stop: CancellationToken,
    cut: CancellationToken,
}

/// Tracks one or more background tasks together with their cancellation signal.
#[derive(Debug, Default)]
pub(crate) struct TaskGroup {
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
}

impl TaskGroup {
    /// Signals cancellation, stops accepting new tasks, and waits for all
    /// tracked tasks to exit.
    pub(crate) async fn stop(self) {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// CLI options passed from `tug serve` flags into [`run_with_options`].
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Append sanitized timestamped activity lines (`0600`) to this file.
    pub activity_log: Option<PathBuf>,
    /// Override `proxy.log_dir` for per-request file logging (`--log-to DIR`).
    pub log_to: Option<PathBuf>,
    /// Enable and bind the optional TCP control listener (`--control [HOST:PORT]`).
    pub control: Option<String>,
}

/// Starts a complete Tug server using `paths` and clock `now`.
///
/// Must be called from within a Tokio runtime with I/O and time drivers
/// enabled. Returns once both the proxy listener and the control API are bound
/// and ready to accept connections.
///
/// # Errors
///
/// Returns an [`Error`] describing the startup stage that failed:
///
/// - [`Error::Config`] if `config.toml` cannot be read or fails validation.
/// - [`Error::FolderOpen`] if `paths.state_dir` allows non-owner access.
/// - [`Error::Locked`] if another server already holds the state directory.
/// - [`Error::Store`], [`Error::StaleSocket`], or [`Error::Seed`] for store or
///   seed failures.
/// - [`Error::Proxy`] for CA certificate chain or proxy port bind failures.
/// - [`Error::Upstream`] or [`Error::Core`] if the routing core fails to start.
/// - [`Error::Api`] if the Unix or TCP control listener cannot bind.
/// - [`Error::Unfinished`] if a blocking startup task does not complete.
pub async fn start(paths: Paths, now: Now) -> Result<Running, Error> {
    let prepared = prepare_start(paths, None, None, None, None).await?;
    finish_start(prepared, now, None, WriterHooks::default(), false, false).await
}

/// Config, paths and optional activity log opened before taking the state
/// folder's lock, so a bad config or activity log fails before touching any
/// already-running `tug serve`.
struct PreparedStart {
    file: ConfigFile,
    state_dir: PathBuf,
    claude_config_dir: PathBuf,
    socket: PathBuf,
    activity_file: Option<std::fs::File>,
    host_override: Option<IpAddr>,
    log_to: Option<PathBuf>,
    control_override: Option<SocketAddr>,
}

async fn prepare_start(
    paths: Paths,
    activity_log: Option<PathBuf>,
    host_override: Option<IpAddr>,
    log_to: Option<PathBuf>,
    control_override: Option<SocketAddr>,
) -> Result<PreparedStart, Error> {
    let Paths {
        config,
        state_dir,
        claude_config_dir,
    } = paths;
    let activity_file = open_activity_log(activity_log).await?;
    let file = run_blocking("reading the config file", move || ConfigFile::read(&config)).await??;
    log::starting(&file, &state_dir);
    files::raise();
    let socket = state_dir.join(tug_client::SOCKET_NAME);
    Ok(PreparedStart {
        file,
        state_dir,
        claude_config_dir,
        socket,
        activity_file,
        host_override,
        log_to,
        control_override,
    })
}

async fn finish_start(
    prepared: PreparedStart,
    now: Now,
    reclaim: Option<Reclaim>,
    writer_hooks: WriterHooks,
    enable_title: bool,
    probe_on_start: bool,
) -> Result<Running, Error> {
    let PreparedStart {
        file,
        state_dir,
        claude_config_dir,
        socket,
        activity_file,
        host_override,
        log_to,
        control_override,
    } = prepared;
    let (snapshot, store) = open_store(
        file.config().clone(),
        state_dir.clone(),
        socket.clone(),
        writer_hooks,
    )
    .await?;
    // Installed strictly after `verify_owner_only_dir` and `Store::open`
    // acquire the folder lock, and cleared automatically if startup fails or
    // on shutdown.
    let crash_guard = crash::install(&state_dir);
    let config = file.config();
    let proxy_settings = proxy_settings(config, host_override, log_to.as_deref());
    let control_listen = control_override.or_else(|| {
        let ctl = config.control();
        ctl.enabled().then(|| ctl.listen())
    });
    let chain = state_dir.join(CHAIN_DIR);
    let at = to_system_time(now());
    let prepared_core = prepare_core_start(
        &store,
        file,
        snapshot,
        claude_config_dir,
        chain,
        at,
        now.clone(),
        probe_on_start,
    )
    .await;
    let (authority, reader, launches, tug_core::Running { core, saves }) = match prepared_core {
        Ok(started) => started,
        Err(error) => {
            close_store(store).await;
            return Err(error);
        }
    };
    // Wiring handle to `Core`, referenced weakly by the bridge via
    // `bridge::report_losses_to`.
    let core = Arc::new(core);
    let bridge = TaskGroup::default();
    let losses = bridge::report_losses_to(&core);
    bridge::spawn(store, saves, &bridge.tasks, bridge.stop.clone(), losses);
    // Synchronize any `[accounts.<name>] import_from` entries before binding
    // listeners so configured external credentials are ready for the first
    // request. No-op (<1us) when no account configures `import_from`.
    core.sync_import_from_now().await;
    let certificate = authority.certificate_path().to_owned();
    let renews_from = authority.renews_from();
    let (address, control, listeners, api) = match bind_listeners(
        &core,
        reader,
        proxy_settings,
        authority,
        &socket,
        &certificate,
        renews_from,
        control_listen,
    )
    .await
    {
        Ok(bound) => bound,
        Err(error) => {
            wind_down(core, bridge).await;
            return Err(error);
        }
    };
    let reclaim = spawn_reclaim(&core, reclaim);
    let activity =
        activity_file.map_or_else(TaskGroup::default, |file| activity::spawn(&core, file));
    let title = if enable_title {
        title::spawn(&core)
    } else {
        TaskGroup::default()
    };
    let running = Running {
        core,
        proxy: address,
        control,
        socket,
        certificate,
        listeners,
        api,
        reclaim,
        activity,
        title,
        bridge,
        hurry: CancellationToken::new(),
        _crash: crash_guard,
    };
    log_started(&running, launches, renews_from, now());
    Ok(running)
}

fn log_started(running: &Running, launches: usize, renews_from: SystemTime, at: Time) {
    let (server, _) = running.core.server();
    let current = server
        .current()
        .iter()
        .find_map(|current| current.account())
        .map(|(account, _)| account);
    let facts = log::Started {
        proxy: running.proxy,
        socket: &running.socket,
        control: running.control,
        accounts: server.accounts(),
        current,
        launches,
        renews_from,
    };
    log::started(&facts, to_system_time(at));
}

impl Running {
    /// Returns the shared [`Core`] handle for tests driving the pool alongside
    /// live listeners.
    #[must_use]
    pub fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// Returns the bound proxy listener address, including the OS-assigned port
    /// when configured with port `0`.
    #[must_use]
    pub fn proxy(&self) -> SocketAddr {
        self.proxy
    }

    /// Returns the bound TCP control listener address, when enabled.
    #[must_use]
    pub fn control(&self) -> Option<SocketAddr> {
        self.control
    }

    /// Returns the Unix control socket path (`<state_dir>/tug.sock`).
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Returns the path to the local MITM CA certificate (`ca.pem`).
    #[must_use]
    pub fn authority_certificate(&self) -> &Path {
        &self.certificate
    }

    /// Returns a [`Hurry`] handle that cuts open connections immediately during
    /// shutdown.
    #[must_use]
    pub fn hurry(&self) -> Hurry {
        Hurry(self.hurry.clone())
    }

    /// Gracefully stops every subsystem and waits until the store is closed.
    ///
    /// Shutdown runs in four stages:
    ///
    /// 1. Stop accepting connections on the proxy and control API listeners.
    ///    In-flight replies finish within their grace window (or configured
    ///    drain timeout), and the Unix socket file is removed immediately when
    ///    the control accept loop exits.
    /// 2. After two seconds (or configured `proxy.drain_timeout_seconds`), or
    ///    immediately if [`Hurry::now`] is called, drop any remaining open
    ///    proxy connections.
    /// 3. Shut down `Core` and wait up to 35 seconds for queued mutations and
    ///    any in-flight OAuth token refresh (plus persisting its rotated
    ///    tokens) to finish.
    /// 4. Drain all pending saves through the persistence bridge and close
    ///    `Store`, flushing the final WAL batch and releasing the state
    ///    directory lock.
    ///
    /// # Errors
    ///
    /// Currently always returns `Ok(())`. Socket removal errors are logged and
    /// stale socket files are cleaned up on the next startup.
    pub async fn stop(self) -> Result<(), Error> {
        let Running {
            core,
            listeners,
            api,
            reclaim,
            activity,
            title,
            bridge,
            hurry,
            _crash,
            ..
        } = self;
        stop_listeners(&core, listeners, api, reclaim, &hurry).await;
        activity.stop().await;
        title.stop().await;
        wind_down(core, bridge).await;
        drop(_crash);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_core_start(
    store: &Store,
    file: ConfigFile,
    snapshot: tug_store::Snapshot,
    claude_config_dir: PathBuf,
    chain: PathBuf,
    at: SystemTime,
    now: Now,
    probe_on_start: bool,
) -> Result<
    (
        Authority,
        Arc<tug_store::StoreReader>,
        usize,
        tug_core::Running,
    ),
    Error,
> {
    let extra_host = file
        .config()
        .proxy()
        .upstream()
        .map(|u| u.host().to_owned())
        .filter(|h| !tug_providers::is_never_intercepted(h) && h.parse::<IpAddr>().is_err());
    let authority = run_blocking("loading the certificate chain", move || {
        let mut hosts: Vec<&str> = tug_providers::CERTIFICATE_HOSTS.to_vec();
        if let Some(ref extra) = extra_host {
            hosts.push(extra.as_str());
        }
        Authority::ensure(&chain, &hosts, at)
    })
    .await?
    .map_err(Error::Proxy)?;
    let reader = Arc::new(store.reader().map_err(Error::Store)?);
    let (week_start, week_end) = tug_core::current_week_bounds(now());
    let reader_for_spend = Arc::clone(&reader);
    let weekly_client_spend = run_blocking("reading weekly client spend", move || {
        reader_for_spend.weekly_client_spend(week_start, week_end)
    })
    .await?
    .map_err(Error::Store)?;
    let mut start =
        snapshot::build_start(file, snapshot, weekly_client_spend, claude_config_dir, now)?;
    start.probe_on_start = probe_on_start;
    let launches = start.launches.len();
    let running = Core::start(start)?;
    Ok((authority, reader, launches, running))
}

async fn wait_proxy_stop(listeners: &Listeners, timeout: Duration, hurry: &CancellationToken) {
    let ended = tokio::select! {
        ended = tokio::time::timeout(timeout, listeners.tasks.wait()) => ended.is_ok(),
        () = hurry.cancelled() => false,
    };
    if !ended {
        tracing::info!(?timeout, "the connections still open are cut");
        listeners.cut.cancel();
        listeners.tasks.wait().await;
    }
}

async fn stop_listeners(
    core: &Core,
    listeners: Listeners,
    api: TaskGroup,
    reclaim: TaskGroup,
    hurry: &CancellationToken,
) {
    reclaim.stop.cancel();
    reclaim.tasks.close();
    listeners.stop.cancel();
    listeners.tasks.close();
    let api_wait = |api: TaskGroup| async move {
        tokio::select! {
            () = api.tasks.wait() => {}
            () = hurry.cancelled() => {}
        }
    };
    if let Some(drain_timeout) = core.drain_timeout() {
        // Graceful signal drain: reject new requests on already-open sockets
        // with 503 while letting in-flight requests finish up to
        // `drain_timeout`, keeping the control API readable until drain
        // completes or a second signal hurries stop.
        let (status, _) = core.start_drain();
        tracing::info!(
            in_flight = status.in_flight,
            timeout = ?drain_timeout,
            "draining in-flight proxy requests before stopping"
        );
        wait_proxy_stop(&listeners, drain_timeout, hurry).await;
        api.stop.cancel();
        api.tasks.close();
        tokio::join!(api_wait(api), reclaim.tasks.wait());
        return;
    }
    api.stop.cancel();
    api.tasks.close();
    tokio::join!(
        wait_proxy_stop(&listeners, GRACE, hurry),
        api_wait(api),
        reclaim.tasks.wait(),
    );
}

/// Runs the `tug serve` command with default options and no allocator hooks.
///
/// Configures logging from `TUG_LOG`, resolves paths from the environment,
/// starts the server, and waits for `SIGINT`, `SIGTERM`, or `SIGHUP`:
///
/// - First signal: starts graceful shutdown.
/// - Second signal: cuts all open proxy and control connections immediately
///   while continuing to wait for in-flight token refreshes to persist.
/// - Third signal: terminates the process immediately with exit code `0`.
///
/// Startup failures print one sanitized error line to stderr and return exit
/// code `1`.
pub async fn run() -> ExitCode {
    run_with_reclaim(None, WriterHooks::default()).await
}

/// Runs `tug serve` with optional idle memory reclamation and store-writer
/// thread hooks.
///
/// Invokes `reclaim` on the blocking pool once after each traffic burst
/// settles into continuous idle, and forwards `writer_hooks` to `tug-store`'s
/// background writer thread.
pub async fn run_with_reclaim(reclaim: Option<Reclaim>, writer_hooks: WriterHooks) -> ExitCode {
    run_with_options(reclaim, writer_hooks, Options::default()).await
}

/// Runs `tug serve` with allocator hooks and CLI [`Options`].
///
/// Applies `--activity-log`, `--log-to`, and `--control` overrides, runs an
/// immediate zero-spend startup quota probe (unless `TUG_NO_STARTUP_PROBE` is
/// set), and updates the terminal title when stderr is a TTY (unless
/// `TUG_NO_TITLE` is set).
pub async fn run_with_options(
    reclaim: Option<Reclaim>,
    writer_hooks: WriterHooks,
    options: Options,
) -> ExitCode {
    match run_server(reclaim, writer_hooks, options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Sanitize error output because file paths may contain control characters.
            eprintln!("{}", Text::new(&format!("tug serve: {error}")));
            ExitCode::FAILURE
        }
    }
}

async fn run_server(
    reclaim: Option<Reclaim>,
    writer_hooks: WriterHooks,
    options: Options,
) -> Result<(), Error> {
    log::install(log::parse_level(env::var_os("TUG_LOG").as_deref())?)?;
    let host_override = bind_host_from_env(env::var_os("TUG_HOST").as_deref())?;
    let control_override = control_addr_from_flag(options.control.as_deref())?;
    let paths = paths_from_env()?;
    // Register signal handlers before opening the store so signals arriving
    // during startup trigger a clean stop rather than interrupting a write.
    let mut signals = Signals::take()?;
    let prepared = prepare_start(
        paths,
        options.activity_log,
        host_override,
        options.log_to,
        control_override,
    )
    .await?;
    let configured_drain = prepared.file.config().proxy().drain_timeout();
    if let replace::Previous::Cancelled(signal) = replace::stop_previous(
        &prepared.state_dir,
        &prepared.socket,
        &mut signals,
        configured_drain,
    )
    .await?
    {
        tracing::info!(signal, "stopping while waiting for previous tug serve");
        return Ok(());
    }
    let running = finish_start(
        prepared,
        system_time(),
        reclaim,
        writer_hooks,
        true,
        startup_probe_enabled(),
    )
    .await?;
    stop_at_signals(running, &mut signals).await
}

fn bind_host_from_env(raw: Option<&OsStr>) -> Result<Option<IpAddr>, Error> {
    let Some(val) = raw.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let text = val.to_str().ok_or(Error::BindHost)?.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<IpAddr>()
        .map(Some)
        .map_err(|_| Error::BindHost)
}

fn control_addr_from_flag(raw: Option<&str>) -> Result<Option<SocketAddr>, Error> {
    let Some(val) = raw else {
        return Ok(None);
    };
    val.trim()
        .parse::<SocketAddr>()
        .map(Some)
        .map_err(|_| Error::ControlAddress)
}

fn startup_probe_enabled() -> bool {
    match env::var_os("TUG_NO_STARTUP_PROBE")
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        None | Some("") | Some("0") | Some("false") => true,
        Some(_) => false,
    }
}

/// Waits for the first stop signal and stops `running`: a second signal
/// cuts every connection and the stop goes on waiting for the core, and a
/// third ends the process at once.
async fn stop_at_signals(running: Running, signals: &mut Signals) -> Result<(), Error> {
    let hurry = running.hurry();
    let first = signals.next().await;
    tracing::info!(
        signal = first,
        "stopping; a second signal cuts the connections still open"
    );
    // The stop is raced by reference, so the first race leaves it whole for
    // the second.
    let mut stopping = std::pin::pin!(running.stop());
    let second = tokio::select! {
        stopped = stopping.as_mut() => return stopped,
        second = signals.next() => second,
    };
    hurry.now();
    tracing::warn!(
        signal = second,
        "a second signal: every connection is cut; waiting at most {} seconds for a token \
         refresh already sent and the write of its tokens; a third signal exits now",
        CORE_LIMIT.as_secs()
    );
    finish_unless_signalled(stopping, signals).await
}

/// Lets `stopping` finish, unless another signal comes first, which ends
/// the process at once.
async fn finish_unless_signalled(
    stopping: Pin<&mut impl Future<Output = Result<(), Error>>>,
    signals: &mut Signals,
) -> Result<(), Error> {
    tokio::select! {
        stopped = stopping => stopped,
        // Leaving the stop half done is what a third signal asks for: the
        // process ends here, and the store's files are as their last
        // finished write left them.
        third = signals.next() => {
            tracing::warn!(signal = third, "a third signal: exiting at once");
            std::process::exit(0)
        }
    }
}

/// The paths of [`run`], from this process's environment: the config file
/// and the state folder as `tug-config` finds them, and Claude Code's config
/// folder, `CLAUDE_CONFIG_DIR`, else `.claude` in `HOME`.
fn paths_from_env() -> Result<Paths, Error> {
    Ok(Paths {
        config: tug_config::config_path_from_env().map_err(Error::Paths)?,
        state_dir: tug_config::state_dir_from_env().map_err(Error::Paths)?,
        claude_config_dir: claude_config_dir(
            env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
            env::var_os("HOME").as_deref(),
        )?,
    })
}

/// Claude Code's config folder from the values of `CLAUDE_CONFIG_DIR` and
/// `HOME`. An empty value counts as unset.
fn claude_config_dir(own: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf, Error> {
    let set = |value: Option<&OsStr>| value.filter(|value| !value.is_empty()).map(PathBuf::from);
    set(own)
        .or_else(|| set(home).map(|home| home.join(CLAUDE_IN_HOME)))
        .ok_or(Error::NoClaudeConfigDir)
}

/// The proxy's settings, from the config (with optional `TUG_HOST` and
/// `--log-to DIR` CLI overrides): where it listens, the body limit, HTTP/1.1
/// alone inside a tunnel, request logging, and the test allowance.
fn proxy_settings(
    config: &Config,
    host_override: Option<IpAddr>,
    log_to: Option<&Path>,
) -> Settings {
    let proxy = config.proxy();
    let listen = match host_override {
        Some(ip) => SocketAddr::new(ip, proxy.listen().port()),
        None => proxy.listen(),
    };
    let dir = log_to
        .map(Path::to_path_buf)
        .or_else(|| proxy.log_dir().map(Path::to_path_buf));
    let level = if log_to.is_some() && proxy.log_level() == LogLevel::Off {
        LogLevel::Body
    } else {
        proxy.log_level()
    };
    Settings {
        listen,
        http1_only: proxy.http1_only(),
        max_body_bytes: proxy.max_body_bytes(),
        allow_loopback: config.testing().is_some_and(TestConfig::allow_loopback),
        loopback_only: config.testing().is_some(),
        request_log: RequestLogSettings {
            dir,
            level,
            max_body_bytes: usize::try_from(proxy.log_max_body_bytes()).unwrap_or(usize::MAX),
            retention_hours: proxy.log_retention_hours(),
        },
    }
}

/// Runs `work` on Tokio's blocking pool and maps join failure to
/// [`Error::Unfinished`].
async fn run_blocking<T: Send + 'static>(
    step: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::Unfinished(step))
}

/// Verifies that an existing state directory disallows group and world access.
///
/// Missing directories pass because `Store::open` creates them with mode
/// `0700`. Unreadable paths are deferred to `Store::open`.
///
/// # Errors
///
/// Returns [`Error::FolderOpen`] with the directory path and mode bits.
fn verify_owner_only_dir(dir: &Path) -> Result<(), Error> {
    let Ok(metadata) = std::fs::metadata(dir) else {
        return Ok(());
    };
    let mode = metadata.permissions().mode() & 0o777;
    if mode & NOT_OWNER == 0 {
        return Ok(());
    }
    Err(Error::FolderOpen {
        path: dir.to_owned(),
        mode,
    })
}

/// Removes a stale Unix socket file left behind by an earlier server.
///
/// Called on the blocking pool only after acquiring the state directory lock.
///
/// # Errors
///
/// Returns [`Error::StaleSocket`] if the file exists and cannot be removed.
fn remove_stale_socket(path: &Path) -> Result<(), Error> {
    match std::fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(?path, "removed the socket file a stopped server left");
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::StaleSocket {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Drops an unbridged [`Store`] on the blocking pool so queued writes flush
/// and the state directory lock is released cleanly.
async fn close_store(store: Store) {
    if run_blocking("closing the state folder", move || drop(store))
        .await
        .is_err()
    {
        tracing::warn!("the store did not close cleanly");
    }
}

/// Shuts down `Core` and then closes the persistence bridge and store.
///
/// The bridge stays open until `Core::shutdown` completes so in-flight token
/// refreshes can still save rotated credentials. `core` is dropped last so the
/// bridge's final store-loss report can still update core counters.
async fn wind_down(core: Arc<Core>, bridge: TaskGroup) {
    core.shutdown(CORE_LIMIT).await;
    bridge.stop().await;
    drop(core);
}

/// Converts a core [`Time`] timestamp into [`SystemTime`] for certificate
/// validation and startup logging.
fn to_system_time(at: Time) -> SystemTime {
    let millis = u64::try_from(at.as_millis()).unwrap_or(0);
    UNIX_EPOCH + Duration::from_millis(millis)
}

#[allow(clippy::too_many_arguments)]
async fn bind_listeners(
    core: &Arc<Core>,
    reader: Arc<tug_store::StoreReader>,
    proxy_settings: Settings,
    authority: Authority,
    socket: &Path,
    certificate: &Path,
    renews_from: SystemTime,
    control_listen: Option<SocketAddr>,
) -> Result<(SocketAddr, Option<SocketAddr>, Listeners, TaskGroup), Error> {
    let listeners = Listeners::default();
    let proxy = match Proxy::bind(
        Core::clone(core),
        proxy_settings,
        authority,
        listeners.tasks.clone(),
        listeners.stop.clone(),
        listeners.cut.clone(),
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(error) => {
            drop(reader);
            return Err(Error::Proxy(error));
        }
    };
    let address = proxy.local_addr();
    core.set_proxy_addr(address);
    listeners.tasks.spawn(proxy.run());
    let api = TaskGroup::default();
    let control = match control_listen {
        Some(listen) => {
            let tcp_facts = tug_api::Facts {
                proxy: address,
                authority_certificate: certificate.to_owned(),
                authority_renews_from: renews_from,
                control_url: None,
            };
            match tug_api::start_tcp(
                Core::clone(core),
                Some(Arc::clone(&reader)),
                tcp_facts,
                tug_api::TcpConfig::new(listen),
                api.tasks.clone(),
                api.stop.clone(),
            )
            .await
            {
                Ok(bound) => Some(bound),
                Err(error) => {
                    stop_failed_bind(listeners, api).await;
                    return Err(Error::Api(error));
                }
            }
        }
        None => None,
    };
    let facts = tug_api::Facts {
        proxy: address,
        authority_certificate: certificate.to_owned(),
        authority_renews_from: renews_from,
        control_url: control.map(|bound| format!("http://{bound}")),
    };
    if let Err(error) = tug_api::start_with_reader(
        Core::clone(core),
        Some(reader),
        facts,
        socket,
        api.tasks.clone(),
        api.stop.clone(),
    )
    .await
    {
        stop_failed_bind(listeners, api).await;
        return Err(Error::Api(error));
    }
    Ok((address, control, listeners, api))
}

async fn stop_failed_bind(listeners: Listeners, api: TaskGroup) {
    listeners.stop.cancel();
    listeners.cut.cancel();
    listeners.tasks.close();
    tokio::join!(api.stop(), listeners.tasks.wait());
}

async fn open_store(
    settings: Config,
    dir: PathBuf,
    stale: PathBuf,
    writer_hooks: WriterHooks,
) -> Result<(tug_store::Snapshot, Store), Error> {
    run_blocking("opening the state folder", move || {
        verify_owner_only_dir(&dir)?;
        let (snapshot, store, backfilled) = Store::open_with_hooks_and_pricing(
            &dir,
            writer_hooks,
            Some(tug_providers::price_tokens_micro),
        )?;
        if backfilled > 0 {
            tracing::info!(
                rows = backfilled,
                "backfilled estimated costs on historical usage rows"
            );
        }
        remove_stale_socket(&stale)?;
        let opened = seed::fill(&settings, &dir, (snapshot, store))?;
        adopt::recover_imports(&dir, opened)
    })
    .await?
}

async fn open_activity_log(activity_log: Option<PathBuf>) -> Result<Option<std::fs::File>, Error> {
    match activity_log {
        Some(path) => Ok(Some(
            run_blocking("opening the activity log", move || activity::open(&path)).await??,
        )),
        None => Ok(None),
    }
}

/// Spawns the tracked idle-reclaim task when `reclaim` is configured.
fn spawn_reclaim(core: &Core, reclaim: Option<Reclaim>) -> TaskGroup {
    let task = TaskGroup::default();
    if let Some(reclaim) = reclaim {
        task.tasks.spawn(reclaim_when_idle(
            core.busy(),
            IDLE_RECLAIM_DELAY,
            task.stop.clone(),
            reclaim,
        ));
    }
    task
}

/// State of the debounced idle-reclaim task.
enum ReclaimPhase {
    /// Quiet since startup or the last reclaim, sleeping on `busy` with zero
    /// timer ticks.
    Idle,
    /// Requests are in flight, waiting for `busy` to transition to `false`.
    Busy,
    /// A burst just ended, waiting `delay` with no new activity before
    /// reclaiming once.
    Debouncing,
}

/// Runs `reclaim` off the async threads once after each burst stays idle for
/// `delay`. Exits cleanly when `stop` fires or `busy`'s sender drops.
async fn reclaim_when_idle(
    mut busy: watch::Receiver<bool>,
    delay: Duration,
    stop: CancellationToken,
    reclaim: Reclaim,
) {
    let mut phase = if *busy.borrow_and_update() {
        ReclaimPhase::Busy
    } else {
        ReclaimPhase::Idle
    };
    loop {
        phase = match phase {
            ReclaimPhase::Idle | ReclaimPhase::Busy => {
                match wait_for_busy_change(&mut busy, &stop).await {
                    Some(true) => ReclaimPhase::Busy,
                    Some(false) => ReclaimPhase::Debouncing,
                    None => return,
                }
            }
            ReclaimPhase::Debouncing => {
                match wait_idle_reclaim(&mut busy, delay, &stop, &reclaim).await {
                    Some(next) => next,
                    None => return,
                }
            }
        };
    }
}

/// Waits for `busy` to change or `stop` to cancel, returning the updated busy
/// flag or `None` when stopping or closed.
async fn wait_for_busy_change(
    busy: &mut watch::Receiver<bool>,
    stop: &CancellationToken,
) -> Option<bool> {
    tokio::select! {
        biased;
        () = stop.cancelled() => None,
        changed = busy.changed() => {
            changed.ok()?;
            Some(*busy.borrow_and_update())
        }
    }
}

/// Waits for `delay` of continuous idle before invoking `reclaim` on the
/// blocking pool.
///
/// Returns the next phase immediately if `busy` changes before `delay`
/// elapses. Running `reclaim` via `spawn_blocking` prevents allocator purges
/// from stalling async worker threads.
async fn wait_idle_reclaim(
    busy: &mut watch::Receiver<bool>,
    delay: Duration,
    stop: &CancellationToken,
    reclaim: &Reclaim,
) -> Option<ReclaimPhase> {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = stop.cancelled() => None,
        () = &mut sleep => {
            let run = Arc::clone(reclaim);
            let _ = tokio::task::spawn_blocking(move || run()).await;
            Some(next_phase_after_reclaim(busy))
        }
        changed = busy.changed() => {
            changed.ok()?;
            Some(if *busy.borrow_and_update() {
                ReclaimPhase::Busy
            } else {
                ReclaimPhase::Debouncing
            })
        }
    }
}

/// Picks the phase after `reclaim` finishes, catching any burst that started
/// (or finished) while `spawn_blocking` was running.
fn next_phase_after_reclaim(busy: &mut watch::Receiver<bool>) -> ReclaimPhase {
    match busy.has_changed() {
        Ok(true) if *busy.borrow_and_update() => ReclaimPhase::Busy,
        Ok(true) => ReclaimPhase::Debouncing,
        Ok(false) | Err(_) => ReclaimPhase::Idle,
    }
}
