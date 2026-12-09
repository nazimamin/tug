//! In-process `tug serve` runner for integration tests (enabled by the `server` feature).
//!
//! All server files (config, seed, SQLite state, and synthetic Claude Code
//! config) live inside a caller-provided directory so tests never read
//! `~/.claude` or host state. Starting a second [`Server`] on the same
//! directory restores persisted state, and status queries go through the
//! control API via `tug-client`.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use tug::serve::{self, Paths, Running, Seed};
use tug_client::Client;
use tug_protocol::{Provider, ServerState};

use crate::error::Error;

/// The config file, in the server's folder.
const CONFIG_FILE: &str = "config.toml";
/// The seed, in the server's folder.
const SEED_FILE: &str = "seed.json";
/// The state folder, in the server's folder.
const STATE_DIR: &str = "state";
/// Claude Code's config folder, in the server's folder. Nothing makes it:
/// a server reads titles from it only where a session's files are.
const CLAUDE_DIR: &str = "claude";

/// Configuration inputs for starting an in-process [`Server`].
#[derive(Debug, Clone)]
pub struct Options {
    /// Directory holding the server's config, seed, state, and Claude config.
    pub folder: PathBuf,
    /// TOML text written to `config.toml` inside `folder`.
    ///
    /// When `seed` is `Some`, set `test.seed` under `testing = true` to
    /// [`Server::seed_path`].
    pub config: String,
    /// Optional initial account seed written to [`Server::seed_path`].
    ///
    /// Ignored on restart when the state directory already holds accounts.
    pub seed: Option<Seed>,
}

/// In-process `tug serve` instance running on the test's Tokio runtime.
///
/// ```no_run
/// # async fn example(folder: std::path::PathBuf) -> Result<(), tug_testkit::Error> {
/// use tug_testkit::{Options, Server};
///
/// let config = "testing = true\n[proxy]\nport = 0\n".to_owned();
/// let server = Server::start(Options { folder, config, seed: None }).await?;
/// println!("send to {}", server.proxy());
/// server.stop().await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Server {
    running: Running,
}

impl Server {
    /// Returns the seed file path inside `folder` expected by `test.seed`.
    #[must_use]
    pub fn seed_path(folder: &Path) -> PathBuf {
        folder.join(SEED_FILE)
    }

    /// Writes config and optional seed files into `folder` and starts `tug serve`.
    ///
    /// Resolves once the proxy listener is bound and accepting connections.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Write`] if config or seed files cannot be written, or
    /// [`Error::Serve`] if `tug serve` fails to start.
    pub async fn start(options: Options) -> Result<Server, Error> {
        let Options {
            folder,
            config,
            seed,
        } = options;
        write(&folder.join(CONFIG_FILE), config.as_bytes())?;
        if let Some(seed) = seed {
            let path = Server::seed_path(&folder);
            let json = serde_json::to_vec(&seed).map_err(|error| Error::Write {
                path: path.clone(),
                source: error.into(),
            })?;
            write(&path, &json)?;
        }
        let paths = Paths {
            config: folder.join(CONFIG_FILE),
            state_dir: folder.join(STATE_DIR),
            claude_config_dir: folder.join(CLAUDE_DIR),
        };
        let running = serve::start(paths, serve::system_time())
            .await
            .map_err(Error::Serve)?;
        Ok(Server { running })
    }

    /// Returns the socket address the proxy listens on.
    #[must_use]
    pub fn proxy(&self) -> SocketAddr {
        self.running.proxy()
    }

    /// Returns the Unix domain socket path for the control API.
    #[must_use]
    pub fn socket(&self) -> &Path {
        self.running.socket()
    }

    /// Returns the PEM certificate path of the proxy's local MITM CA.
    #[must_use]
    pub fn authority_certificate(&self) -> &Path {
        self.running.authority_certificate()
    }

    /// Queries `GET /v1/server` through the control API.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Api`] when the control API request fails.
    pub async fn state(&self) -> Result<ServerState, Error> {
        Client::new(self.socket())
            .server()
            .await
            .map_err(Error::Api)
    }

    /// Returns the active Anthropic account name from `GET /v1/server`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Api`] when the control API request fails.
    pub async fn current_account(&self) -> Result<Option<String>, Error> {
        let state = self.state().await?;
        Ok(state
            .current
            .into_iter()
            .find(|current| current.provider == Provider::Anthropic)
            .and_then(|current| current.account)
            .and_then(|account| account.name)
            .map(|name| name.as_str().to_owned()))
    }

    /// Shuts down the server gracefully and waits until its store closes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Serve`] if graceful shutdown fails.
    pub async fn stop(self) -> Result<(), Error> {
        self.running.stop().await.map_err(Error::Serve)
    }
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    fs::write(path, bytes).map_err(|source| Error::Write {
        path: path.to_owned(),
        source,
    })
}
