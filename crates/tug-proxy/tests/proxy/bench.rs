//! What every test shares: a fake provider with accounts, a core started
//! from them through `Core::start` on the wall clock, a proxy bound to
//! `127.0.0.1:0`, and a client that sends with hyper over plain TCP, as a
//! client in base-URL mode does.

use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_config::ConfigFile;
use tug_core::net::Origin;
use tug_core::{
    Core, Credential, Event, Launch, LaunchId, Running, Save, Stamped, Start, Time, system_time,
};
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, Current, Entitlement, Health, NewAccount,
    Plan, Provider, Quota, Restored, Saved, Seen, Used, Window,
};
use tug_providers::CERTIFICATE_HOSTS;
use tug_proxy::{Authority, Proxy, Settings};
/// The test kit's hold on the paused clock, which the tests that time a
/// wait across a socket run each exchange under.
pub(crate) use tug_testkit::clock_held;
use tug_testkit::{Account as Fake, FakeAnthropic};

pub(crate) const DAY: Duration = Duration::from_secs(24 * 3600);

/// The longest any one exchange in a test may take before it fails.
pub(crate) const PATIENCE: Duration = Duration::from_secs(30);

/// How finely [`Bench::tasks_fall_to`] reads the paused clock.
pub(crate) const STEP: Duration = Duration::from_millis(10);

/// A completion that asks for a stream, as Claude Code sends one.
pub(crate) const STREAM: &str = r#"{"model":"claude-opus-5","max_tokens":1,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

/// A completion that asks for a whole JSON reply.
pub(crate) const WHOLE: &str =
    r#"{"model":"claude-opus-5","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}"#;

/// A fake, a core and a proxy, started together. Dropping it stops all three.
pub(crate) struct Bench {
    pub(crate) fake: FakeAnthropic,
    pub(crate) core: Core,
    pub(crate) client: Client,
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
    pub(crate) cut: CancellationToken,
    /// The local authority's certificate, which a client in MITM mode trusts
    /// alone.
    pub(crate) ca: PathBuf,
    /// The settings file the core reads and reloads from.
    pub(crate) config: PathBuf,
    _saving: JoinHandle<()>,
    _folder: TempDir,
}

/// What a test starts a bench with.
pub(crate) struct Setup {
    names: Vec<&'static str>,
    pool: String,
    proxy: String,
    max_body_bytes: Option<NonZeroU64>,
    no_refresh: Vec<&'static str>,
    launches: Vec<(u64, &'static str)>,
    http1_only: bool,
    allow_loopback: bool,
    expired: Vec<&'static str>,
    lapsed: Vec<&'static str>,
    upstream: Option<String>,
    request_log: tug_proxy::RequestLogSettings,
}

impl Setup {
    /// Accounts named `names`, in that order, each a fifth of the way through
    /// its week and with a token good for a day. The storm ramp is off, so
    /// requests on one account are admitted at once, and nothing is held.
    pub(crate) fn new(names: &[&'static str]) -> Setup {
        Setup {
            names: names.to_vec(),
            pool: String::new(),
            proxy: String::new(),
            max_body_bytes: NonZeroU64::new(64 * 1024 * 1024),
            no_refresh: Vec::new(),
            launches: Vec::new(),
            http1_only: false,
            allow_loopback: false,
            expired: Vec::new(),
            lapsed: Vec::new(),
            upstream: None,
            request_log: tug_proxy::RequestLogSettings::default(),
        }
    }

    pub(crate) fn request_log(mut self, request_log: tug_proxy::RequestLogSettings) -> Setup {
        self.request_log = request_log;
        self
    }

    /// Account `name`'s access token expired an hour ago, so the core renews
    /// it at the fake's token endpoint before it sends a request on it.
    pub(crate) fn expired(mut self, name: &'static str) -> Setup {
        self.expired.push(name);
        self
    }

    /// Account `name` holds an entitlement denial that has lapsed, which a
    /// completion delivered whole on it clears, and says so with
    /// `EntitlementCleared`: a way to see that a request ended as delivered.
    pub(crate) fn lapsed(mut self, name: &'static str) -> Setup {
        self.lapsed.push(name);
        self
    }

    /// Pooled requests go to `origin`, a server of the test's, in place of
    /// the fake. The fake still answers the token endpoint.
    pub(crate) fn upstream(mut self, origin: &str) -> Setup {
        self.upstream = Some(origin.to_owned());
        self
    }

    /// `proxy.http1_only`: an intercepted tunnel offers HTTP/1.1 alone.
    pub(crate) fn http1_only(mut self) -> Setup {
        self.http1_only = true;
        self
    }

    /// `test.allow_loopback`: a tunnel may reach a server the test starts on
    /// loopback.
    pub(crate) fn allow_loopback(mut self) -> Setup {
        self.allow_loopback = true;
        self
    }

    /// Lines for the settings file's `[pool]` table.
    pub(crate) fn pool(mut self, lines: &str) -> Setup {
        self.pool = lines.to_owned();
        self
    }

    /// Lines for the settings file's `[proxy]` table.
    pub(crate) fn proxy(mut self, lines: &str) -> Setup {
        self.proxy = lines.to_owned();
        self
    }

    /// The proxy's limit on a request body.
    pub(crate) fn max_body_bytes(mut self, bytes: u64) -> Setup {
        self.max_body_bytes = NonZeroU64::new(bytes);
        self
    }

    /// Account `name` holds no refresh token, so a 401 retires it with no
    /// renewal, whichever core serves.
    pub(crate) fn no_refresh(mut self, name: &'static str) -> Setup {
        self.no_refresh.push(name);
        self
    }

    /// A launch with this ID whose client presents `token`.
    pub(crate) fn launch(mut self, id: u64, token: &'static str) -> Setup {
        self.launches.push((id, token));
        self
    }

    pub(crate) async fn start(self) -> Bench {
        let fakes: Vec<Fake> = self.names.iter().map(|name| Fake::new(name)).collect();
        let fake = FakeAnthropic::start(fakes.clone()).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("config.toml");
        let text = format!(
            "[pool]\n{}\n[pool.storm_ramp]\nenabled = false\n[proxy]\n{}\n",
            self.pool, self.proxy
        );
        std::fs::write(&config, text).unwrap();
        let now = system_time();
        let at = now();
        let accounts = fakes
            .iter()
            .enumerate()
            .map(|(index, fake)| account(index, at, self.lapsed.contains(&fake.id.as_str())))
            .collect();
        let logins = fakes
            .iter()
            .enumerate()
            .map(|(index, fake)| {
                let renewable = !self.no_refresh.contains(&fake.id.as_str());
                let expires = if self.expired.contains(&fake.id.as_str()) {
                    at - Duration::from_secs(3600)
                } else {
                    at + DAY
                };
                (id(index), credential(index, fake, renewable, expires))
            })
            .collect();
        let launches = self
            .launches
            .iter()
            .map(|&(id, token)| Launch {
                id: LaunchId::from(id),
                token_hash: Sha256::digest(token.as_bytes()).into(),
                started_at: at,
                body: (1, json!({})),
            })
            .collect();
        let base = fake.base_url();
        let origin =
            Origin::try_from(&self.upstream.as_deref().unwrap_or(&base).parse().unwrap()).unwrap();
        let start = Start {
            config: ConfigFile::read(&config).unwrap(),
            accounts,
            standings: [Restored::new(Current::None); 2],
            logins,
            launches,
            rules: Vec::new(),
            sessions: Vec::new(),
            burn_rates: Vec::new(),
            conc_caps: Vec::new(),
            outside_spend: Vec::new(),
            quota_series: Vec::new(),
            session_affinity: None,
            advice_notices: Vec::new(),
            client_usage: None,
            credit_ledgers: Vec::new(),
            weekly_client_spend: Vec::new(),
            warmup_runner: None,
            upstream: origin.clone(),
            codex_upstream: origin,
            token_endpoint: format!("{base}/v1/oauth/token").parse().unwrap(),
            codex_token_endpoint: format!("{base}/oauth/token").parse().unwrap(),
            profile_url: tug_providers::profile_url(&base.parse().unwrap()),
            usage_url: tug_providers::usage_url(&base.parse().unwrap()),
            codex_usage_url: tug_providers::codex_usage_url(&base.parse().unwrap()),
            claude_config_dir: folder.path().to_path_buf(),
            callback_token: None,
            callback_by: None,
            sync_timings: tug_core::SyncTimings::default(),
            probe_on_start: false,
            now: Arc::clone(&now),
        };
        let Running { core, saves } = Core::start(start).unwrap();
        let authority = Authority::ensure(
            &folder.path().join("ca"),
            CERTIFICATE_HOSTS,
            SystemTime::now(),
        )
        .unwrap();
        let ca = authority.certificate_path().to_owned();
        let settings = Settings {
            listen: "127.0.0.1:0".parse().unwrap(),
            http1_only: self.http1_only,
            max_body_bytes: self.max_body_bytes,
            allow_loopback: self.allow_loopback,
            loopback_only: true,
            request_log: self.request_log,
        };
        let (tasks, stop, cut) = (
            TaskTracker::new(),
            CancellationToken::new(),
            CancellationToken::new(),
        );
        let proxy = Proxy::bind(
            core.clone(),
            settings,
            authority,
            tasks.clone(),
            stop.clone(),
            cut.clone(),
        )
        .await
        .unwrap();
        let address = proxy.local_addr();
        tasks.spawn(proxy.run());
        Bench {
            fake,
            core,
            client: Client { address },
            tasks,
            stop,
            cut,
            ca,
            config,
            _saving: tokio::spawn(saved(saves)),
            _folder: folder,
        }
    }
}

fn id(index: usize) -> AccountId {
    AccountId::from(u64::try_from(index).unwrap() + 1)
}

/// The account UUID the core holds for the account at `index`.
pub(crate) fn uuid(index: usize) -> String {
    format!("00000000-0000-4000-8000-{:012}", index + 1)
}

fn account(index: usize, now: Time, lapsed: bool) -> Account {
    let new = NewAccount::new(
        id(index),
        Provider::Anthropic,
        AccountName::new(&format!("account-{index}")).unwrap(),
        AccountSettings::default(),
        Plan::default(),
    );
    let week = Window::new(
        Some(Seen::new(Used::new(0.2).unwrap(), now)),
        Some(now + 6 * DAY),
    );
    let denied = lapsed.then(|| Entitlement::new(None, None, now - DAY, NonZeroU32::MIN));
    let saved = Saved::new(
        Quota::default().with_weekly(week),
        Health::Ok,
        denied,
        None,
        Vec::new(),
    );
    Account::restore(new, false, saved)
}

fn credential(index: usize, fake: &Fake, renewable: bool, expires: Time) -> Credential {
    let refresh = renewable.then_some(fake.refresh_token.as_str());
    let body = json!({ "account_uuid": uuid(index) });
    Credential::from_stored(&fake.access_token, refresh, expires, 1, &body).unwrap()
}

/// Answers every save the core waits for, as a store that writes at once
/// would: a renewed token goes out only once it is saved.
async fn saved(mut saves: mpsc::Receiver<Save>) {
    while let Some(save) = saves.recv().await {
        let done = match save {
            Save::Batched(_)
            | Save::Session(_)
            | Save::Decision(_)
            | Save::Usage(_)
            | Save::Prune(_)
            | Save::BurnRate { .. }
            | Save::ConcCap { .. }
            | Save::OutsideSpend { .. }
            | Save::QuotaSample { .. }
            | Save::PruneSeries { .. }
            | Save::SessionAffinity(_)
            | Save::ClientUsage(_)
            | Save::CreditLedger { .. } => continue,
            Save::Records { done, .. }
            | Save::Credential { done, .. }
            | Save::RemoveCredential { done, .. }
            | Save::Launch { done, .. }
            | Save::LaunchEnded { done, .. }
            | Save::AdviceNotice { done, .. }
            | Save::CallbackToken { done, .. } => done,
        };
        let _ = done.send(Ok(()));
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.stop.cancel();
        self.cut.cancel();
    }
}

/// A reply read whole.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Answer {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

/// A client of the proxy in base-URL mode. Each call opens a connection of
/// its own.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Client {
    pub(crate) address: SocketAddr,
}

impl Client {
    /// A request to the proxy for `path`, with the `host` a client in
    /// base-URL mode sends.
    pub(crate) fn to(&self, path: &str) -> http::request::Builder {
        Request::post(path).header("host", self.address.to_string())
    }

    /// A request to the proxy with `method`, `target` and `headers`, and an
    /// empty body.
    pub(crate) fn request(
        &self,
        method: http::Method,
        target: &str,
        headers: &[(&str, &str)],
    ) -> Request<Full<Bytes>> {
        let mut built = Request::builder()
            .method(method)
            .uri(target)
            .header("host", self.address.to_string());
        for &(name, value) in headers {
            built = built.header(name, value);
        }
        built.body(Full::new(Bytes::new())).unwrap()
    }

    /// Sends `request` on a connection of its own and returns at the
    /// reply's head.
    pub(crate) async fn open<B>(
        &self,
        request: Request<B>,
    ) -> Result<Response<Incoming>, hyper::Error>
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.held(request).await.0
    }

    /// [`Client::open`], with the task that drives the connection: aborting
    /// it closes the connection, as a client that leaves does.
    pub(crate) async fn held<B>(
        &self,
        request: Request<B>,
    ) -> (Result<Response<Incoming>, hyper::Error>, JoinHandle<()>)
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let tcp = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = tokio::time::timeout(PATIENCE, sender.send_request(request))
            .await
            .expect("the reply's head never came");
        (response, driver)
    }

    /// Sends `request` and reads the reply whole.
    pub(crate) async fn call(&self, request: Request<Full<Bytes>>) -> Result<Answer, hyper::Error> {
        let response = self.open(request).await?;
        whole(response).await
    }

    /// POSTs `body` to `path` with `headers`, and reads the reply whole.
    pub(crate) async fn post(&self, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let mut request = self.to(path);
        for &(name, value) in headers {
            request = request.header(name, value);
        }
        let request = request
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_owned())))
            .unwrap();
        self.call(request).await.unwrap()
    }

    /// POSTs a completion that asks for a stream.
    pub(crate) async fn stream(&self) -> Answer {
        self.post("/v1/messages", &[], STREAM).await
    }
}

impl Bench {
    /// The accounts the fake saw completions for, in order, by the fake's
    /// names.
    pub(crate) fn served(&self) -> Vec<String> {
        self.fake
            .requests()
            .iter()
            .filter(|request| request.path.starts_with("/v1/messages"))
            .map(|request| {
                request
                    .account
                    .as_ref()
                    .map_or_else(|| "?".to_owned(), ToString::to_string)
            })
            .collect()
    }

    /// Every event the core sends from now on.
    pub(crate) fn events(&self) -> broadcast::Receiver<Arc<Stamped>> {
        self.core.subscribe().1
    }

    /// Waits on the paused clock, in steps of [`STEP`], until the proxy runs
    /// `count` tasks or fewer, for 300 seconds at most. The proxy runs each
    /// connection and each tunnel as one task on its tracker, so the count
    /// falls the moment it closes one, with no socket between that moment and
    /// the test.
    pub(crate) async fn tasks_fall_to(&self, count: usize) {
        let started = tokio::time::Instant::now();
        while self.tasks.len() > count {
            assert!(
                started.elapsed() < Duration::from_secs(300),
                "the proxy still ran {} tasks after 300 seconds",
                self.tasks.len()
            );
            tokio::time::sleep(STEP).await;
        }
    }
}

/// The body of `response`, read whole.
pub(crate) async fn whole(response: Response<Incoming>) -> Result<Answer, hyper::Error> {
    let (parts, body) = response.into_parts();
    let body = tokio::time::timeout(PATIENCE, body.collect())
        .await
        .expect("the reply's body never ended")?
        .to_bytes();
    Ok(Answer {
        status: parts.status,
        headers: parts.headers,
        body,
    })
}

/// Waits up to [`PATIENCE`] for `done`.
pub(crate) async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The events sent so far on `events`, without waiting.
pub(crate) fn sent(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<Event> {
    let mut found = Vec::new();
    while let Ok(stamped) = events.try_recv() {
        found.push(stamped.event.clone());
    }
    found
}

/// Whether an event says an account was blamed: put in error, set resting,
/// denied, refused for billing or held for credits. A pause is not blame: it
/// holds an account back for a minute at most.
pub(crate) fn blames(event: &Event) -> bool {
    use tug_domain::Event as Pool;
    matches!(
        event,
        Event::Pool(
            Pool::Errored { .. }
                | Pool::Resting { .. }
                | Pool::EntitlementDenied { .. }
                | Pool::BillingRefused { .. }
                | Pool::CreditsHeld { .. }
        )
    )
}

/// One server-sent event, as the fake writes it.
pub(crate) fn sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// The count once it has stopped growing for 200 ms.
pub(crate) async fn settled(count: impl Fn() -> u64) -> u64 {
    let mut last = count();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let now = count();
        if now == last {
            return now;
        }
        last = now;
    }
    panic!("the count never settled: {last}");
}
