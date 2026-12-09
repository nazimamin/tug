//! What the core's tests share: a core started on Tokio's paused clock with
//! no socket, accounts as the store would restore them, requests as the
//! proxy would open them, and the heads a fake upstream would give. For the
//! tests that refresh tokens: a token endpoint on loopback, a stand-in for
//! the store, and a clock that real sockets cannot move.

mod disk;
mod endpoint;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

pub(crate) use disk::{Disk, Kept};
pub(crate) use endpoint::{Endpoint, Scripted};

use http::Uri;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tug_config::ConfigFile;
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, Current, Entitlement, Family, Head, Health,
    Model, ModelId, NewAccount, Plan, Provider, Quota, RateLimit, Readings, Record, Restored,
    Saved, Seen, SessionId, Stated, Thread, Time, Used, Verdict, Window,
};

use crate::core::{Core, Running, Start};
use crate::error::Error;
use crate::flight::{Flight, Lease, Opening, Step};
use crate::launch::Launch;
use crate::login::Credential;
use crate::net::Origin;
use crate::save::Save;
use crate::time::{Now, tokio_time};

/// Where the paused clock starts.
pub(crate) const START: Time = Time::from_millis(1_800_000_000_000);
pub(crate) const SECOND: Duration = Duration::from_secs(1);
pub(crate) const MINUTE: Duration = Duration::from_secs(60);
pub(crate) const HOUR: Duration = Duration::from_secs(3600);
pub(crate) const DAY: Duration = Duration::from_secs(24 * 3600);

/// A started core, the saves it sends, its clock, and the folder its config
/// is in.
pub(crate) struct Bench {
    pub(crate) core: Core,
    pub(crate) saves: mpsc::Receiver<Save>,
    pub(crate) now: Now,
    folder: TempDir,
}

impl Bench {
    /// The time on the core's clock.
    pub(crate) fn now(&self) -> Time {
        (self.now)()
    }

    /// The test's own folder: the config file is `config.toml` in it, and
    /// it is Claude Code's config folder, where session titles are read.
    pub(crate) fn folder(&self) -> &Path {
        self.folder.path()
    }

    /// Writes `text` over the config file.
    pub(crate) fn write_config(&self, text: &str) {
        std::fs::write(self.folder().join("config.toml"), text).unwrap();
    }

    /// Hands the saves to a stand-in for the store, which answers each.
    pub(crate) fn disk(&mut self) -> Disk {
        let (_, none) = mpsc::channel(1);
        Disk::start(std::mem::replace(&mut self.saves, none))
    }

    /// Opens a request.
    pub(crate) fn open(&self, opening: Opening) -> Flight {
        self.core.open_with(opening, None)
    }
}

/// What a test starts a core from.
pub(crate) struct Setup {
    config: String,
    accounts: Vec<Account>,
    logins: Option<Vec<(AccountId, Credential)>>,
    current: Option<u64>,
    launches: Vec<Launch>,
    token_endpoint: Option<Uri>,
    codex_token_endpoint: Option<Uri>,
    profile_url: Option<Uri>,
    usage_url: Option<Uri>,
    codex_usage_url: Option<Uri>,
    upstream: Option<Origin>,
    codex_upstream: Option<Origin>,
    warmup_runner: Option<crate::WarmupRunner>,
    callback_token: Option<crate::CallbackToken>,
    callback_by: Option<String>,
    sync_timings: crate::SyncTimings,
    probe_on_start: bool,
    /// Whether the config file is written at all.
    no_file: bool,
}

impl Setup {
    /// `accounts`, under the settings `config` holds as TOML, on Tokio's
    /// clock. By default each has a login whose token has a day left, and
    /// the pool picks its current account by rank.
    pub(crate) fn new(config: &str, accounts: Vec<Account>) -> Setup {
        Setup {
            config: config.to_owned(),
            accounts,
            logins: None,
            current: None,
            launches: Vec::new(),
            token_endpoint: None,
            codex_token_endpoint: None,
            profile_url: None,
            usage_url: None,
            codex_usage_url: None,
            upstream: None,
            codex_upstream: None,
            warmup_runner: None,
            callback_token: None,
            callback_by: None,
            sync_timings: crate::SyncTimings::default(),
            probe_on_start: false,
            no_file: false,
        }
    }

    pub(crate) fn callback_token(mut self, token: crate::CallbackToken) -> Setup {
        self.callback_token = Some(token);
        self
    }

    pub(crate) fn callback_by(mut self, by: impl Into<String>) -> Setup {
        self.callback_by = Some(by.into());
        self
    }

    pub(crate) fn sync_timings(mut self, timings: crate::SyncTimings) -> Setup {
        self.sync_timings = timings;
        self
    }

    pub(crate) fn warmup_runner(mut self, runner: crate::WarmupRunner) -> Setup {
        self.warmup_runner = Some(runner);
        self
    }

    /// No config file: the core starts from the defaults.
    pub(crate) fn no_config_file(mut self) -> Setup {
        self.no_file = true;
        self
    }

    /// Tokens are refreshed at `endpoint`.
    pub(crate) fn token_endpoint(mut self, endpoint: Uri) -> Setup {
        self.token_endpoint = Some(endpoint);
        self
    }

    /// Codex tokens are exchanged and refreshed at `endpoint`.
    pub(crate) fn codex_token_endpoint(mut self, endpoint: Uri) -> Setup {
        self.codex_token_endpoint = Some(endpoint);
        self
    }

    /// Profiles are read at `url`.
    pub(crate) fn profile_url(mut self, url: Uri) -> Setup {
        self.profile_url = Some(url);
        self
    }

    /// Anthropic usage probes are read at `url`.
    pub(crate) fn usage_url(mut self, url: Uri) -> Setup {
        self.usage_url = Some(url);
        self
    }

    /// Codex usage probes are read at `url`.
    pub(crate) fn codex_usage_url(mut self, url: Uri) -> Setup {
        self.codex_usage_url = Some(url);
        self
    }

    /// Runs an immediate background probe cycle at startup even when
    /// `pool.quota_probe_seconds` is 0.
    pub(crate) fn probe_on_start(mut self, enabled: bool) -> Setup {
        self.probe_on_start = enabled;
        self
    }

    /// Pooled requests go to `origin`.
    pub(crate) fn upstream(mut self, origin: Origin) -> Setup {
        self.upstream = Some(origin);
        self
    }

    /// Pooled Codex requests go to `origin`.
    pub(crate) fn codex_upstream(mut self, origin: Origin) -> Setup {
        self.codex_upstream = Some(origin);
        self
    }

    pub(crate) fn logins(mut self, logins: Vec<(AccountId, Credential)>) -> Setup {
        self.logins = Some(logins);
        self
    }

    /// The store kept account `number` as the current one.
    pub(crate) fn on(mut self, number: u64) -> Setup {
        self.current = Some(number);
        self
    }

    pub(crate) fn launches(mut self, launches: Vec<Launch>) -> Setup {
        self.launches = launches;
        self
    }

    pub(crate) fn start(self) -> Bench {
        self.try_start().unwrap()
    }

    /// Starts the core, or says why it cannot start. Unless the test names
    /// them, its upstream and its profile are a port nothing listens on: no
    /// test of the flight sends anything.
    pub(crate) fn try_start(self) -> Result<Bench, Error> {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        if !self.no_file {
            std::fs::write(&path, &self.config).unwrap();
        }
        let logins = self.logins.unwrap_or_else(|| {
            self.accounts
                .iter()
                .map(|account| (account.id(), credential(account.id())))
                .collect()
        });
        let current = self
            .current
            .map_or(Current::None, |number| Current::Auto(id(number)));
        let now = tokio_time(START);
        let start = Start {
            config: ConfigFile::read(&path).unwrap(),
            accounts: self.accounts,
            standings: [Restored::new(current), Restored::default()],
            logins,
            launches: self.launches,
            rules: Vec::new(),
            sessions: Vec::new(),
            burn_rates: Vec::new(),
            outside_spend: Vec::new(),
            quota_series: Vec::new(),
            conc_caps: Vec::new(),
            session_affinity: None,
            advice_notices: Vec::new(),
            client_usage: None,
            credit_ledgers: Vec::new(),
            weekly_client_spend: Vec::new(),
            warmup_runner: self.warmup_runner,
            upstream: self.upstream.unwrap_or_else(upstream),
            codex_upstream: self.codex_upstream.unwrap_or_else(upstream),
            token_endpoint: self
                .token_endpoint
                .unwrap_or_else(|| "http://127.0.0.1:9/v1/oauth/token".parse().unwrap()),
            codex_token_endpoint: self
                .codex_token_endpoint
                .unwrap_or_else(|| "http://127.0.0.1:9/oauth/token".parse().unwrap()),
            profile_url: self.profile_url.unwrap_or_else(|| {
                tug_providers::profile_url(&"http://127.0.0.1:9".parse().unwrap())
            }),
            usage_url: self.usage_url.unwrap_or_else(|| {
                tug_providers::usage_url(&"http://127.0.0.1:9".parse().unwrap())
            }),
            codex_usage_url: self.codex_usage_url.unwrap_or_else(|| {
                tug_providers::codex_usage_url(&"http://127.0.0.1:9".parse().unwrap())
            }),
            claude_config_dir: PathBuf::from(folder.path()),
            callback_token: self.callback_token,
            callback_by: self.callback_by,
            sync_timings: self.sync_timings,
            probe_on_start: self.probe_on_start,
            now: Arc::clone(&now),
        };
        let Running { core, saves } = Core::start(start)?;
        Ok(Bench {
            core,
            saves,
            now,
            folder,
        })
    }
}

/// The upstream every test core is given.
pub(crate) fn upstream() -> Origin {
    Origin::try_from(&"http://127.0.0.1:9".parse().unwrap()).unwrap()
}

/// A core of `accounts` under the settings `config` holds, as
/// [`Setup::new`] starts it.
pub(crate) fn bench(config: &str, accounts: Vec<Account>) -> Bench {
    Setup::new(config, accounts).start()
}

/// Account `number`'s tokens: made up, with a day left.
pub(crate) fn credential(number: AccountId) -> Credential {
    credential_until(number, START + DAY)
}

/// Account `number`'s tokens, made up, expiring at `expires_at`.
pub(crate) fn credential_until(number: AccountId, expires_at: Time) -> Credential {
    let access = format!("access-{number}");
    let refresh = format!("refresh-{number}");
    let uuid = format!("00000000-0000-0000-0000-{:012}", u64::from(number));
    let body = json!({ "account_uuid": uuid });
    Credential::from_stored(&access, Some(&refresh), expires_at, 1, &body).unwrap()
}

pub(crate) fn id(number: u64) -> AccountId {
    AccountId::from(number)
}

pub(crate) fn session(text: &str) -> SessionId {
    SessionId::try_from(text).unwrap()
}

/// Account `number`, named after it, with `quota` and `entitlement` kept
/// for it.
pub(crate) fn restored(number: u64, quota: Quota, entitlement: Option<Entitlement>) -> Account {
    let name = AccountName::new(&format!("account-{number}")).unwrap();
    let new = NewAccount::new(
        id(number),
        Provider::Anthropic,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    let saved = Saved::new(quota, Health::Ok, entitlement, None, Vec::new());
    Account::restore(new, false, saved)
}

/// A window `used` of the way through, resetting at `reset`.
pub(crate) fn window(used: f64, reset: Time) -> Window {
    Window::new(
        Some(Seen::new(Used::new(used).unwrap(), START)),
        Some(reset),
    )
}

/// A fifth of the week used, resetting in six days.
pub(crate) fn a_week() -> Quota {
    Quota::default().with_weekly(window(0.2, START + 6 * DAY))
}

/// Account `number` with a fifth of its week used, so a reply that states
/// no weekly window moves nothing.
pub(crate) fn fresh(number: u64) -> Account {
    restored(number, a_week(), None)
}

/// Account `number` with its 5-hour window over the threshold until `reset`.
pub(crate) fn spent(number: u64, reset: Time) -> Account {
    restored(number, a_week().with_five_hour(window(0.99, reset)), None)
}

pub(crate) fn opus() -> Model {
    Model::new(ModelId::new("claude-opus-5").unwrap(), Family::Opus)
}

pub(crate) fn fable() -> Model {
    Model::new(ModelId::new("claude-fable-5").unwrap(), Family::Fable)
}

/// A completion for Opus in `session`, which names no thread.
pub(crate) fn ask(session: Option<&str>) -> Opening {
    Opening {
        provider: Provider::Anthropic,
        session: session.map(self::session),
        thread: Thread::None,
        follows: None,
        digest: None,
        model: Some(opus()),
        advisor: None,
        role: tug_domain::Role::Main,
        effort: None,
        request_id: None,
        method: None,
        path: None,
        completion: true,
        telemetry: false,
    }
}

/// A 200 that states `readings`.
pub(crate) fn ok(readings: Readings) -> Head {
    Head::Answered {
        status: 200,
        readings,
    }
}

/// A 200 that states the week at a tenth, resetting in six days.
pub(crate) fn served() -> Head {
    ok(Readings {
        weekly: stated(0.1, START + 6 * DAY),
        ..Readings::default()
    })
}

/// A 200 that states the 5-hour window at a tenth, resetting at `reset`.
pub(crate) fn five_hour_free(reset: Time) -> Head {
    ok(Readings {
        five_hour: stated(0.1, reset),
        ..Readings::default()
    })
}

/// A window stated `used` of the way through, resetting at `reset`.
pub(crate) fn stated(used: f64, reset: Time) -> Stated {
    Stated {
        used: Some(Used::new(used).unwrap()),
        resets_at: Some(reset),
        rejected: Some(false),
    }
}

/// A 429 that refuses the 5-hour window until `reset`, sent at `now`, with
/// the seconds to the reset as its `retry-after`, as the fake gives it.
pub(crate) fn refused_until(reset: Time, now: Time) -> Head {
    let seconds = (reset - now).as_millis().div_ceil(1000);
    let readings = Readings {
        five_hour: Stated {
            used: Some(Used::new(1.0).unwrap()),
            resets_at: Some(reset),
            rejected: Some(true),
        },
        verdict: Some(Verdict::Rejected),
        ..Readings::default()
    };
    Head::RateLimited(RateLimit::Limited {
        readings,
        retry_after: Some(i64::try_from(seconds).unwrap()),
    })
}

/// The lease of a step that must be a send.
pub(crate) fn lease(step: Step) -> Lease {
    match step {
        Step::Send(lease) => lease,
        Step::Answer(_) | Step::HeldFull { .. } => panic!("not sent: {step:?}"),
    }
}

/// What a flight run in a task hands back: the flight, its step and the
/// moment the step came.
pub(crate) type Stepped = (Flight, Step, tokio::time::Instant);

/// Runs `flight.next()` in a task.
pub(crate) fn spawn_next(mut flight: Flight) -> tokio::task::JoinHandle<Stepped> {
    tokio::spawn(async move {
        let step = flight.next().await;
        (flight, step, tokio::time::Instant::now())
    })
}

/// Runs `flight.next()` in a task that sends what it got to `to`.
pub(crate) fn spawn_into(mut flight: Flight, to: mpsc::UnboundedSender<Stepped>) {
    tokio::spawn(async move {
        let step = flight.next().await;
        let _ = to.send((flight, step, tokio::time::Instant::now()));
    });
}

/// Lets every task that can run, run, without moving the paused clock.
pub(crate) async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// Every record batched so far.
pub(crate) fn batched(saves: &mut mpsc::Receiver<Save>) -> Vec<Record> {
    let mut found = Vec::new();
    while let Ok(save) = saves.try_recv() {
        if let Save::Batched(record) = save {
            found.push(record);
        }
    }
    found
}

/// Keeps Tokio's paused clock where it is, until dropped: a blocking task
/// that runs stops the clock moving by itself (`tokio::time::pause`,
/// "Preventing auto-advance"). A test that uses real sockets needs it, or
/// the clock jumps to the next timer whenever the runtime waits for one, and
/// a deadline fires while a reply is on its way. The test moves the clock
/// with `tokio::time::advance`.
pub(crate) struct Frozen(Option<std::sync::mpsc::Sender<()>>);

pub(crate) fn freeze() -> Frozen {
    let (thaw, frozen) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = frozen.recv();
    });
    Frozen(Some(thaw))
}

impl Drop for Frozen {
    fn drop(&mut self) {
        self.0.take();
    }
}

/// `work`, or a failed test when it takes ten seconds of real time: a test
/// whose clock is frozen would otherwise wait for good.
pub(crate) async fn within<F: Future>(work: F) -> F::Output {
    let (done, watching) = std::sync::mpsc::channel::<()>();
    let watchdog = tokio::task::spawn_blocking(move || {
        matches!(
            watching.recv_timeout(Duration::from_secs(10)),
            Err(RecvTimeoutError::Timeout)
        )
    });
    tokio::select! {
        out = work => {
            drop(done);
            out
        }
        _ = watchdog => panic!("not done in ten seconds of real time"),
    }
}

/// Lets real sockets work for a few milliseconds of real time, while the
/// clock stays where it is.
pub(crate) async fn real_pause() {
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(3)))
        .await
        .unwrap();
}

/// Moves the frozen clock on by `step` at a time, with a pause of real time
/// between, until `done` holds. Panics after 400 steps.
pub(crate) async fn advance_until(step: Duration, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        real_pause().await;
        if done() {
            return;
        }
        tokio::time::advance(step).await;
    }
    panic!("never came to pass");
}

/// A log collector that counts the lines written, and those written while the
/// core's lock was held, on the thread it is set for. A log write is I/O, and
/// none may happen under the lock.
pub(crate) struct LockWatch {
    core: Core,
    lines: Arc<std::sync::atomic::AtomicUsize>,
    under_lock: Arc<std::sync::Mutex<Vec<String>>>,
}

/// What a [`LockWatch`] saw.
#[derive(Clone)]
pub(crate) struct Watched {
    lines: Arc<std::sync::atomic::AtomicUsize>,
    under_lock: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Watched {
    /// How many lines were written.
    pub(crate) fn lines(&self) -> usize {
        self.lines.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Where each line written under the lock came from.
    pub(crate) fn under_lock(&self) -> Vec<String> {
        self.under_lock.lock().unwrap().clone()
    }
}

impl LockWatch {
    /// Watches the lines written on this thread until the capture is
    /// dropped. The capture keeps every line on for this thread, whichever
    /// thread reached it first.
    pub(crate) fn set(core: &Core) -> (tug_testkit::LogCapture, Watched) {
        let watched = Watched {
            lines: Arc::default(),
            under_lock: Arc::default(),
        };
        let watch = LockWatch {
            core: core.clone(),
            lines: Arc::clone(&watched.lines),
            under_lock: Arc::clone(&watched.under_lock),
        };
        (tug_testkit::LogCapture::of(watch), watched)
    }
}

impl tracing::Subscriber for LockWatch {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        self.lines.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.core.lock_is_held() {
            let at = event.metadata();
            let place = format!("{}:{}", at.file().unwrap_or("?"), at.line().unwrap_or(0));
            self.under_lock.lock().unwrap().push(place);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}
