//! In-process Tug proxy driver built on `tug-testkit`'s [`Server`].
//!
//! Renders a typed [`Config`] via [`Config::tug_toml`] and [`Config::tug_seed`]
//! into an isolated temporary directory so tests never touch host state.
//! Clients connect in either [`Mode::BaseUrl`] or [`Mode::Mitm`], discovering
//! the bound listener port and local CA certificate through `GET /v1/server`.
//!
//! Listens only on `127.0.0.1` with an ephemeral port and forwards only to the
//! test bench.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tempfile::TempDir;
use tug_testkit::{AccountId, Clock, Options, Server};

use crate::bench::Bench;
use crate::client::{Authority, Mitm, Protocol, Route};
use crate::config::Config;
use crate::error::{Error, io};
use crate::fixture::PartRecord;
use crate::plan::{Part, Plan};
use crate::proxy::{self, Proxy};
use crate::script::Step;
use crate::table::Table;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How a client reaches Tug: the two ways Claude Code reaches a proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Plain HTTP/1.1 to the proxy's address, as `ANTHROPIC_BASE_URL` names
    /// it.
    BaseUrl,
    /// A `CONNECT` tunnel through the proxy, TLS inside it that trusts the
    /// authority the server names, and `Protocol` over the TLS, as
    /// `HTTPS_PROXY` and `NODE_EXTRA_CA_CERTS` set it up.
    Mitm(Protocol),
}

/// A running Tug. Stop it with [`Tug::stop`], so that its store is closed
/// before its folder is removed.
#[derive(Debug)]
pub struct Tug {
    /// `None` only after a restart whose start failed.
    server: Option<Server>,
    /// How a client reaches the proxy, kept through a failed restart so
    /// that a client then finds nothing there rather than no route.
    route: Route,
    mode: Mode,
    options: Options,
    // Declared last, so that it is removed after the server is dropped.
    _folder: TempDir,
}

impl Tug {
    /// Starts Tug from `config`, with the seed written now, reached in
    /// base-URL mode.
    pub async fn start(config: &Config) -> Result<Tug, Error> {
        Tug::start_in(config, Mode::BaseUrl).await
    }

    /// Starts Tug from `config`, with the seed written now, reached in MITM
    /// mode with `protocol` inside each tunnel.
    pub async fn start_mitm(config: &Config, protocol: Protocol) -> Result<Tug, Error> {
        Tug::start_in(config, Mode::Mitm(protocol)).await
    }

    /// Starts Tug from `config`, with the seed written now, reached in
    /// `mode`.
    pub async fn start_in(config: &Config, mode: Mode) -> Result<Tug, Error> {
        let folder = tempfile::Builder::new()
            .prefix("tug-under-test-")
            .tempdir()
            .map_err(io("create Tug's temporary folder"))?;
        let seed = config.tug_seed(now_ms())?;
        let text = config.tug_toml(Some(&Server::seed_path(folder.path())))?;
        let options = Options {
            folder: folder.path().to_owned(),
            config: text,
            seed: Some(seed),
        };
        let server = Server::start(options.clone()).await.map_err(Error::Tug)?;
        let route = match route(&server, mode).await {
            Ok(route) => route,
            Err(error) => {
                // The store is closed before the folder goes.
                drop(server.stop().await);
                return Err(error);
            }
        };
        Ok(Tug {
            server: Some(server),
            route,
            mode,
            options,
            _folder: folder,
        })
    }

    /// The address the proxy listens on: what `ANTHROPIC_BASE_URL` or
    /// `HTTPS_PROXY` would name.
    pub fn addr(&self) -> SocketAddr {
        match &self.route {
            Route::BaseUrl(proxy) => *proxy,
            Route::Mitm(mitm) => mitm.proxy(),
        }
    }

    /// Plays `script` through this Tug from start to end, taking the steps
    /// only it can take: a restart, and a read of its current account.
    pub async fn play(&mut self, bench: &Bench, script: &[Step]) -> Result<Table, Error> {
        proxy::play(self, bench, script).await
    }

    /// Stops Tug as a first signal would, and waits until its store is
    /// closed.
    pub async fn stop(mut self) -> Result<(), Error> {
        match self.server.take() {
            Some(server) => server.stop().await.map_err(Error::Tug),
            None => Ok(()),
        }
    }

    fn running(&self) -> Result<&Server, Error> {
        self.server.as_ref().ok_or_else(|| Error::Script {
            detail: "Tug did not start again after a restart".to_owned(),
        })
    }
}

/// How a client reaches `server` in `mode`, from what its control API says:
/// where the proxy listens and, in MITM mode, the certificate a client is
/// told to trust, which is the only authority the client trusts.
async fn route(server: &Server, mode: Mode) -> Result<Route, Error> {
    let state = server.state().await.map_err(Error::Tug)?;
    let proxy = state.proxy.address;
    match mode {
        Mode::BaseUrl => Ok(Route::BaseUrl(proxy)),
        Mode::Mitm(protocol) => {
            let certificate = Path::new(&state.proxy.authority_certificate);
            let authority = Authority::from_pem_file(certificate)?;
            Ok(Route::Mitm(Mitm::new(proxy, &authority, protocol)?))
        }
    }
}

impl Proxy for Tug {
    fn route(&self) -> Route {
        self.route.clone()
    }

    async fn restart(&mut self) -> Result<(), Error> {
        if let Some(server) = self.server.take() {
            server.stop().await.map_err(Error::Tug)?;
        }
        let server = Server::start(self.options.clone())
            .await
            .map_err(Error::Tug)?;
        let route = route(&server, self.mode).await;
        self.server = Some(server);
        self.route = route?;
        Ok(())
    }

    /// The current account's name, which is the bench's name for it: the
    /// seed names each account as the bench does.
    async fn current_account(&self) -> Result<Option<AccountId>, Error> {
        let current = self
            .running()?
            .current_account()
            .await
            .map_err(Error::Tug)?;
        Ok(current.map(AccountId::new))
    }
}

/// Plays every part of `plan` through Tug in base-URL mode on fresh benches and servers.
///
/// Each part gets its own [`Bench`] and [`Tug`] instance anchored at the same
/// starting timestamp so relative reset offsets align with the script.
pub async fn play_plan(plan: &Plan) -> Result<Vec<PartRecord>, Error> {
    play_plan_in(plan, Mode::BaseUrl).await
}

/// Plays every part of `plan` through Tug using `mode` for all client requests.
pub async fn play_plan_in(plan: &Plan, mode: Mode) -> Result<Vec<PartRecord>, Error> {
    let mut parts = Vec::with_capacity(plan.parts().len());
    for part in plan.parts() {
        parts.push(play_part(part, mode).await?);
    }
    Ok(parts)
}

async fn play_part(part: &Part, mode: Mode) -> Result<PartRecord, Error> {
    let base = now_ms() / 1000;
    let bench = Bench::start_with_clock(part.bench_accounts(base), Clock::System).await?;
    let config = part.config(&bench, base)?;
    let mut tug = Tug::start_in(&config, mode).await?;
    let played = tug.play(&bench, &part.script(base)).await;
    let stopped = tug.stop().await;
    let table = played?;
    stopped?;
    Ok(PartRecord::new(part.label(), base, table, &bench))
}
