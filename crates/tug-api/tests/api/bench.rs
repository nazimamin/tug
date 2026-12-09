//! What every test shares: a core started through `Core::start` on a clock
//! that stands still at [`NOW`], a stand-in for the store that answers its
//! saves, the API on `tug.sock` in a temporary folder, `tug-client` for its
//! calls, and a raw HTTP/1.1 exchange for what the client never sends.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_api::Facts;
use tug_client::{Client, SOCKET_NAME};
use tug_config::ConfigFile;
use tug_core::net::Origin;
use tug_core::{Core, Credential, NotSaved, Now, Running, Save, Start, Time, WarmupRunner};
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, Current, Health, NewAccount, Plan, Provider,
    Quota, Restored, Saved,
};
use tug_protocol::{
    AddAccount, NewCredential, NewIdentity, Problem, Provider as WireProvider, Secret, Timestamp,
};

pub(crate) const DAY: Duration = Duration::from_secs(24 * 3600);
/// The moment the core's clock reads in every test, 2026-11-28T09:30:00Z.
/// Every time in the tests' data is set from it, so no test depends on the
/// wall clock. The tests about time passing are about the server's own
/// waits, which run on Tokio's clock, real or paused, and never on this
/// one.
pub(crate) const NOW: Time = Time::from_millis(1_795_858_200_000);
/// The longest any one exchange in a test may take before it fails.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);
/// How finely [`Bench::tasks_fall_to`] reads the paused clock.
pub(crate) const STEP: Duration = Duration::from_millis(10);
/// The proxy's address and the authority's renewal day, as the wiring
/// would pass them.
pub(crate) const PROXY: &str = "127.0.0.1:3457";
pub(crate) const RENEWS_FROM: u64 = 1_865_000_000;

/// A core, a stand-in for its store and the API, started together.
pub(crate) struct Bench {
    pub(crate) core: Core,
    pub(crate) client: Client,
    pub(crate) socket: PathBuf,
    pub(crate) folder: PathBuf,
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
    pub(crate) disk: Disk,
    _folder: TempDir,
}

/// What a test starts a bench with.
pub(crate) struct Setup {
    config: String,
    accounts: Vec<(u64, &'static str)>,
    restored: Vec<(Account, serde_json::Value)>,
    current: Option<u64>,
    health: Health,
    quota: Quota,
    disabled: bool,
    upstream: Option<String>,
    codex_upstream: Option<String>,
    warmup_runner: Option<WarmupRunner>,
    callback_token: Option<tug_core::CallbackToken>,
    sync_timings: tug_core::SyncTimings,
}

impl Setup {
    /// No account, and the settings file's defaults.
    pub(crate) fn new() -> Setup {
        Setup {
            config: String::new(),
            accounts: Vec::new(),
            restored: Vec::new(),
            current: None,
            health: Health::Ok,
            quota: Quota::default(),
            disabled: false,
            upstream: None,
            codex_upstream: None,
            warmup_runner: None,
            callback_token: None,
            sync_timings: tug_core::SyncTimings::default(),
        }
    }

    /// Seeds a `callback.net` session token at startup.
    pub(crate) fn callback_token(mut self, token: tug_core::CallbackToken) -> Setup {
        self.callback_token = Some(token);
        self
    }

    /// Overrides `callback.net` sync timings for fast tests.
    pub(crate) fn sync_timings(mut self, timings: tug_core::SyncTimings) -> Setup {
        self.sync_timings = timings;
        self
    }

    /// Injects a mock keep-warm runner for testing `POST /v1/warmup`.
    pub(crate) fn warmup_runner(mut self, runner: WarmupRunner) -> Setup {
        self.warmup_runner = Some(runner);
        self
    }

    /// An account the store kept whole, as [`kept`] builds one, after those
    /// of [`Setup::account`], with `body` as its credential's body: who it
    /// is and how it came.
    pub(crate) fn restore(mut self, account: Account, body: serde_json::Value) -> Setup {
        self.restored.push((account, body));
        self
    }

    /// Pooled requests, refreshes and profile reads go to `base`, a fake
    /// provider's address, and not to a port where nothing listens.
    pub(crate) fn upstream(mut self, base: &str) -> Setup {
        self.upstream = Some(base.to_owned());
        self
    }

    /// Codex requests go to `base`, a separate fake provider address.
    pub(crate) fn codex_upstream(mut self, base: &str) -> Setup {
        self.codex_upstream = Some(base.to_owned());
        self
    }

    /// The settings file's text.
    pub(crate) fn config(mut self, text: &str) -> Setup {
        text.clone_into(&mut self.config);
        self
    }

    /// An account the store kept, with tokens good for a day.
    pub(crate) fn account(mut self, id: u64, name: &'static str) -> Setup {
        self.accounts.push((id, name));
        self
    }

    /// The store kept account `id` as the current one.
    pub(crate) fn current(mut self, id: u64) -> Setup {
        self.current = Some(id);
        self
    }

    /// Every account the store kept has this health.
    pub(crate) fn health(mut self, health: Health) -> Setup {
        self.health = health;
        self
    }

    /// Every account the store kept has this quota.
    pub(crate) fn quota(mut self, quota: Quota) -> Setup {
        self.quota = quota;
        self
    }

    /// Every account the store kept is disabled.
    pub(crate) fn disabled(mut self) -> Setup {
        self.disabled = true;
        self
    }

    pub(crate) async fn start(self) -> Bench {
        let folder = private_folder();
        let config = folder.path().join("config.toml");
        std::fs::write(&config, &self.config).unwrap();
        let now: Now = Arc::new(|| NOW);
        let at = now();
        let file = ConfigFile::read(&config).unwrap();
        let mut accounts: Vec<Account> = self
            .accounts
            .iter()
            .map(|&(id, name)| {
                let saved = Saved::new(
                    self.quota.clone(),
                    self.health.clone(),
                    None,
                    None,
                    Vec::new(),
                );
                // Its settings are the settings file's, as the wiring gives
                // them.
                let own = file.config().account(&AccountName::new(name).unwrap());
                let settings = own.to_domain_settings();
                kept(id, name, settings, Plan::default(), self.disabled, saved)
            })
            .collect();
        let mut logins: Vec<(AccountId, Credential)> = self
            .accounts
            .iter()
            .map(|&(id, _)| (AccountId::from(id), credential(id, at + DAY, &json!({}))))
            .collect();
        for (account, body) in self.restored {
            let id = u64::from(account.id());
            logins.push((account.id(), credential(id, at + DAY, &body)));
            accounts.push(account);
        }
        let current = self
            .current
            .map_or(Current::None, |id| Current::Auto(AccountId::from(id)));
        // Nothing is sent upstream unless a test names a fake: a flight in
        // these tests stops at its lease.
        let base = self
            .upstream
            .unwrap_or_else(|| "http://127.0.0.1:9".to_owned());
        let codex_base = self.codex_upstream.unwrap_or_else(|| base.clone());
        let origin = Origin::try_from(&base.parse().unwrap()).unwrap();
        let codex_origin = Origin::try_from(&codex_base.parse().unwrap()).unwrap();
        let start = Start {
            config: file,
            accounts,
            standings: [Restored::new(current), Restored::default()],
            logins,
            launches: Vec::new(),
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
            upstream: origin,
            codex_upstream: codex_origin,
            token_endpoint: format!("{base}/v1/oauth/token").parse().unwrap(),
            codex_token_endpoint: format!("{codex_base}/oauth/token").parse().unwrap(),
            profile_url: tug_providers::profile_url(&base.parse().unwrap()),
            usage_url: tug_providers::usage_url(&base.parse().unwrap()),
            codex_usage_url: tug_providers::codex_usage_url(&codex_base.parse().unwrap()),
            claude_config_dir: folder.path().to_owned(),
            callback_token: self.callback_token,
            callback_by: None,
            sync_timings: self.sync_timings,
            probe_on_start: false,
            now,
        };
        let Running { core, saves } = Core::start(start).unwrap();
        let disk = Disk::start(saves);
        let socket = folder.path().join(SOCKET_NAME);
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        tug_api::start(
            core.clone(),
            facts(folder.path()),
            &socket,
            tasks.clone(),
            stop.clone(),
        )
        .await
        .unwrap();
        Bench {
            core,
            client: Client::new(&socket),
            socket,
            folder: folder.path().to_owned(),
            tasks,
            stop,
            disk,
            _folder: folder,
        }
    }
}

impl Bench {
    /// A raw exchange on the API's socket.
    pub(crate) async fn raw(&self, request: &[u8]) -> Raw {
        raw(&self.socket, request).await
    }

    /// The settings file the core reads.
    pub(crate) fn config(&self) -> PathBuf {
        self.folder.join("config.toml")
    }

    /// The settings file's text now.
    pub(crate) fn config_text(&self) -> String {
        std::fs::read_to_string(self.config()).unwrap()
    }

    /// Writes `text` as the settings file, as a person's editor would.
    pub(crate) fn write_config(&self, text: &str) {
        std::fs::write(self.config(), text).unwrap();
    }

    /// Waits on the paused clock, in steps of [`STEP`], until the API runs
    /// `count` tasks or fewer, for 300 seconds at most. The API runs each
    /// connection as one task on its tracker, so the count falls the
    /// moment it closes one, with no socket between that moment and the
    /// test.
    pub(crate) async fn tasks_fall_to(&self, count: usize) {
        let started = tokio::time::Instant::now();
        while self.tasks.len() > count {
            assert!(
                started.elapsed() < Duration::from_secs(300),
                "the API still ran {} tasks after 300 seconds",
                self.tasks.len()
            );
            tokio::time::sleep(STEP).await;
        }
    }

    /// Waits, without moving the clock, until the API runs more than
    /// `count` tasks: it has taken a connection, whose waits start then.
    pub(crate) async fn tasks_rise_above(&self, count: usize) {
        let taking = std::time::Instant::now();
        while self.tasks.len() <= count {
            assert!(taking.elapsed() < PATIENCE, "the API never took it");
            tokio::task::yield_now().await;
        }
    }

    /// Stops the API and waits for every task it spawned.
    pub(crate) async fn stop(&self) {
        self.stop.cancel();
        self.tasks.close();
        tokio::time::timeout(PATIENCE, self.tasks.wait())
            .await
            .expect("an API task outlived the stop");
    }
}

/// A temporary folder only its owner can open, as `Store::open` makes the
/// state folder. A temporary folder is made as the umask says, which on
/// macOS lets other users in.
pub(crate) fn private_folder() -> TempDir {
    let folder = tempfile::tempdir().unwrap();
    std::fs::set_permissions(folder.path(), Permissions::from_mode(0o700)).unwrap();
    folder
}

/// The facts the wiring gives the API, for a state folder `folder`.
pub(crate) fn facts(folder: &Path) -> Facts {
    Facts {
        proxy: PROXY.parse().unwrap(),
        authority_certificate: folder.join("ca").join("ca.pem"),
        authority_renews_from: SystemTime::UNIX_EPOCH + Duration::from_secs(RENEWS_FROM),
        control_url: None,
    }
}

/// Account `id`, named `name`, with its own `settings` and `plan`, as the
/// store would restore it with what it `saved`.
pub(crate) fn kept(
    id: u64,
    name: &str,
    settings: AccountSettings,
    plan: Plan,
    disabled: bool,
    saved: Saved,
) -> Account {
    let new = NewAccount::new(
        AccountId::from(id),
        Provider::Anthropic,
        AccountName::new(name).unwrap(),
        settings,
        plan,
    );
    Account::restore(new, disabled, saved)
}

/// Account `id`'s made-up tokens, which expire at `expires_at`, with `body`
/// beside them.
fn credential(id: u64, expires_at: Time, body: &serde_json::Value) -> Credential {
    let access = format!("access-{id}");
    let refresh = format!("refresh-{id}");
    Credential::from_stored(&access, Some(&refresh), expires_at, 1, body).unwrap()
}

/// The frames of an event stream until `found` holds for one, which is the
/// last of them. Each frame must come within [`PATIENCE`].
pub(crate) async fn frames_until(
    events: &mut tug_client::Events,
    found: impl Fn(&tug_client::Frame) -> bool,
) -> Vec<tug_client::Frame> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(PATIENCE, events.next())
            .await
            .expect("no frame came")
            .unwrap()
            .expect("the stream ended");
        let last = found(&frame);
        frames.push(frame);
        if last {
            return frames;
        }
    }
}

/// `time` on the wire.
pub(crate) fn wire(time: Time) -> Timestamp {
    Timestamp::from_unix_millis(time.as_millis()).unwrap()
}

/// The body of `POST /v1/accounts` for `name`, with the tokens `access`
/// and `refresh`, good for a day from [`NOW`].
pub(crate) fn new_account(name: &str, access: &str, refresh: &str) -> AddAccount {
    let expires = NOW + DAY;
    // Each name its own sign-in: the core refuses a second account signed
    // in as the same account UUID.
    let digits = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    }) & 0xffff_ffff_ffff;
    AddAccount {
        name: name.to_owned(),
        provider: WireProvider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new(access),
            refresh_token: Some(Secret::new(refresh)),
            expires_at: wire(expires),
            refresh_expires_at: Some(wire(expires + 30 * DAY)),
        },
        identity: Some(NewIdentity {
            account_uuid: Some(format!("00000000-0000-0000-0000-{digits:012x}")),
            org_uuid: Some("00000000-0000-0000-0000-0000000000a1".to_owned()),
            org_name: Some("Made-up Org".to_owned()),
            email: Some("someone@example.com".to_owned()),
            codex_account_id: None,
            codex_user_id: None,
            codex_plan_type: None,
        }),
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    }
}

/// What the stand-in for the store has been sent, by kind, and whether it
/// refuses, holds or answers each save that waits for it.
#[derive(Clone)]
pub(crate) struct Disk {
    state: Arc<Mutex<DiskState>>,
    /// Raised each time a save that waits arrives.
    pub(crate) arrived: Arc<Notify>,
    /// Lets held saves go.
    released: Arc<Notify>,
}

#[derive(Default)]
struct DiskState {
    saved: Vec<&'static str>,
    /// The body each credential and each launch was sent with.
    bodies: Vec<serde_json::Value>,
    refuse: bool,
    hold: bool,
}

impl Disk {
    fn start(mut saves: mpsc::Receiver<Save>) -> Disk {
        let disk = Disk {
            state: Arc::default(),
            arrived: Arc::new(Notify::new()),
            released: Arc::new(Notify::new()),
        };
        let kept = disk.clone();
        tokio::spawn(async move {
            while let Some(save) = saves.recv().await {
                let (kind, done) = match save {
                    Save::Batched(_)
                    | Save::Session(_)
                    | Save::Decision(_)
                    | Save::Usage(_)
                    | Save::Prune(_)
                    | Save::BurnRate { .. }
                    | Save::OutsideSpend { .. }
                    | Save::QuotaSample { .. }
                    | Save::PruneSeries { .. }
                    | Save::ConcCap { .. }
                    | Save::SessionAffinity(_)
                    | Save::ClientUsage(_)
                    | Save::CreditLedger { .. } => continue,
                    Save::Records { done, .. } => ("records", done),
                    Save::Credential {
                        credential, done, ..
                    } => {
                        kept.state.lock().unwrap().bodies.push(credential.body().1);
                        ("credential", done)
                    }
                    Save::RemoveCredential { done, .. } => ("remove credential", done),
                    Save::Launch { launch, done, .. } => {
                        kept.state.lock().unwrap().bodies.push(launch.body.1);
                        ("launch", done)
                    }
                    Save::LaunchEnded { done, .. } => ("launch ended", done),
                    Save::AdviceNotice { done, .. } => ("advice notice", done),
                    Save::CallbackToken { done, .. } => ("callback token", done),
                };
                kept.arrived.notify_one();
                if kept.state.lock().unwrap().hold {
                    kept.released.notified().await;
                }
                let refuse = kept.state.lock().unwrap().refuse;
                let answer = if refuse {
                    Err(NotSaved {
                        reason: "the disk is full".to_owned(),
                    })
                } else {
                    kept.state.lock().unwrap().saved.push(kind);
                    Ok(())
                };
                let _ = done.send(answer);
            }
        });
        disk
    }

    /// Every save answered as saved, by kind, in order.
    pub(crate) fn saved(&self) -> Vec<&'static str> {
        self.state.lock().unwrap().saved.clone()
    }

    /// The body of each credential and each launch sent, in order, whether
    /// or not it was saved.
    pub(crate) fn bodies(&self) -> Vec<serde_json::Value> {
        self.state.lock().unwrap().bodies.clone()
    }

    /// From now on every save that waits is answered as not saved.
    pub(crate) fn refuse(&self) {
        self.state.lock().unwrap().refuse = true;
    }

    /// From now on every save that waits is held until [`Disk::release`].
    pub(crate) fn hold(&self) {
        self.state.lock().unwrap().hold = true;
    }

    /// Lets the save held now go, and answers the rest at once.
    pub(crate) fn release(&self) {
        self.state.lock().unwrap().hold = false;
        self.released.notify_one();
    }
}

/// The problem a call of the client was refused with.
pub(crate) fn refused<T: std::fmt::Debug>(result: Result<T, tug_client::Error>) -> Problem {
    match result {
        Err(tug_client::Error::Refused(problem)) => problem,
        other => panic!("not refused: {other:?}"),
    }
}

/// A reply read off the socket as bytes: its status, its headers in lower
/// case and its body.
#[derive(Debug)]
pub(crate) struct Raw {
    pub(crate) bytes: Vec<u8>,
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Raw {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The problem the reply carries, checked against its status and its
    /// content type.
    pub(crate) fn problem(&self) -> Problem {
        assert_eq!(self.header("content-type"), Some(Problem::CONTENT_TYPE));
        let problem: Problem = serde_json::from_slice(&self.body).unwrap();
        assert_eq!(problem.status, self.status);
        problem
    }
}

/// Sends `request` on the socket at `socket`, written whole beside the
/// reading of the reply, and reads the reply until the server closes. A
/// request should say `connection: close`. A write the server cuts short,
/// as it does when it refuses a body it has not read, is no failure.
pub(crate) async fn raw(socket: &Path, request: &[u8]) -> Raw {
    raw_within(socket, request, PATIENCE).await
}

/// [`raw`], with `patience` for the whole reply.
pub(crate) async fn raw_within(socket: &Path, request: &[u8], patience: Duration) -> Raw {
    let stream = UnixStream::connect(socket).await.unwrap();
    let (mut reading, mut writing) = stream.into_split();
    let request = request.to_vec();
    let writer = tokio::spawn(async move {
        let _ = writing.write_all(&request).await;
        writing
    });
    let mut bytes = Vec::new();
    tokio::time::timeout(patience, reading.read_to_end(&mut bytes))
        .await
        .expect("no whole reply")
        .unwrap();
    drop(writer.await);
    parse(bytes)
}

/// The status, the headers and the body of a whole reply.
pub(crate) fn parse(bytes: Vec<u8>) -> Raw {
    let end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("no head in the reply");
    let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.trim().to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    let body = bytes[end + 4..].to_vec();
    Raw {
        bytes,
        status,
        headers,
        body,
    }
}

/// A request with `method` on `path`, with `body` when there is one.
pub(crate) fn request(method: &str, path: &str, body: Option<&str>) -> Vec<u8> {
    let mut text = format!("{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n");
    if let Some(body) = body {
        text.push_str(&format!(
            "content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ));
    } else {
        text.push_str("\r\n");
    }
    text.into_bytes()
}
