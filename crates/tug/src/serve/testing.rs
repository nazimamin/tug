//! What the tests of the wiring share: a temporary folder with a config and
//! a state folder in it, a store written as the core would write it, a core
//! started from what the store kept, and the log lines written meanwhile.
//! Every path is inside the temporary folder, every token is made up, and
//! nothing reaches the network.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use tracing::Dispatch;
use tracing::dispatcher::DefaultGuard;
use tracing::subscriber::NoSubscriber;
use tracing_subscriber::filter::LevelFilter;
use tug_config::ConfigFile;
use tug_core::{Core, Credential, Now, Start, Step, tokio_time};
use tug_domain::{
    AccountId, AccountName, AccountSettings, NewAccount, Plan, Provider, Quota, Record, Seen, Time,
    Used, Window,
};
use tug_providers::{PathClass, RequestFacts, read_request};
use tug_store::{Body, Launch, LaunchId, Snapshot, Store, TokenHash};

use crate::serve::{bridge, log, snapshot};

/// The moment the tests' clocks start at.
pub(crate) const START: Time = Time::from_millis(1_800_000_000_000);
pub(crate) const HOUR: Duration = Duration::from_secs(60 * 60);
pub(crate) const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A temporary folder that holds a config file, a state folder, Claude
/// Code's config folder and whatever else a test writes.
pub(crate) struct Folder {
    dir: TempDir,
}

impl Folder {
    pub(crate) fn new() -> Folder {
        Folder {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// `name` inside the folder.
    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The state folder, which the store makes on its first open.
    pub(crate) fn state(&self) -> PathBuf {
        self.path("state")
    }

    pub(crate) fn claude(&self) -> PathBuf {
        self.path("claude")
    }

    /// The config file holding `text`, as a start reads it.
    pub(crate) fn config(&self, text: &str) -> ConfigFile {
        let path = self.path("config.toml");
        std::fs::write(&path, text).unwrap();
        ConfigFile::read(&path).unwrap()
    }

    /// The store of the state folder, and what it kept.
    pub(crate) fn open(&self) -> (Snapshot, Store) {
        Store::open(&self.state()).unwrap()
    }
}

/// Makes one acknowledged write with `submit` and waits on this thread for
/// the store's answer.
pub(crate) fn wait(
    submit: impl FnOnce(Box<dyn FnOnce(Result<(), tug_store::Error>) + Send>),
) -> Result<(), tug_store::Error> {
    let (tell, hear) = mpsc::channel();
    submit(Box::new(move |result| drop(tell.send(result))));
    hear.recv_timeout(Duration::from_secs(30)).unwrap()
}

pub(crate) fn id(number: u64) -> AccountId {
    AccountId::from(number)
}

/// Account `number` named `name`, as `tug login` would add it.
pub(crate) fn new_account(number: u64, name: &str) -> NewAccount {
    NewAccount::new(
        id(number),
        Provider::Anthropic,
        AccountName::new(name).unwrap(),
        AccountSettings::default(),
        Plan::default(),
    )
}

/// Adds account `number`, named `name`, after those the store has.
pub(crate) fn add(store: &Store, number: u64, name: &str) {
    let added = vec![Record::Added(new_account(number, name))];
    wait(|done| store.save(added, done)).unwrap();
}

/// Account `number`'s tokens as the core keeps them: made up, with an hour
/// left from [`START`], a UUID and an address at `example.com`.
pub(crate) fn credential(number: u64) -> Credential {
    let body = json!({
        "account_uuid": format!("00000000-0000-0000-0000-{number:012}"),
        "email": format!("account-{number}@example.com"),
    });
    Credential::from_stored(
        &format!("access-token-{number}"),
        Some(&format!("refresh-token-{number}")),
        START + HOUR,
        1,
        &body,
    )
    .unwrap()
}

/// Puts account `number`'s tokens in the credentials file.
pub(crate) fn keep(store: &Store, number: u64) {
    let stored = bridge::stored(&credential(number));
    wait(|done| store.replace_credential(id(number), stored, done)).unwrap();
}

/// The token of launch `number`.
pub(crate) fn launch_token(number: u64) -> String {
    format!("launch-token-{number}")
}

/// Registers launch `number`, whose client holds [`launch_token`].
pub(crate) fn register(store: &Store, number: u64) {
    let launch = Launch::new(
        LaunchId::from(number),
        TokenHash::of(&launch_token(number)),
        START,
        Body::new(1, json!({ "client": "claude-code", "pid": number })),
    );
    wait(|done| store.register_launch(launch, done)).unwrap();
}

/// A window `used` of the way through as read at [`START`], resetting a day
/// later.
pub(crate) fn window(used: f64) -> Window {
    Window::new(
        Some(Seen::new(Used::new(used).unwrap(), START)),
        Some(START + DAY),
    )
}

/// Account `number`'s weekly window read at `used`.
pub(crate) fn weekly(store: &Store, number: u64, used: f64) {
    let quota = Quota::default().with_weekly(window(used));
    let record = vec![Record::Quota {
        account: id(number),
        quota,
    }];
    wait(|done| store.save(record, done)).unwrap();
}

/// The clock every started core reads: Tokio's, from [`START`].
pub(crate) fn clock() -> Now {
    tokio_time(START)
}

/// What the wiring gives the core, from what the folder's store kept under
/// the config `text`. The store stays open, as it does in a running server.
pub(crate) fn start_from(folder: &Folder, text: &str) -> (Start, Store) {
    let config = folder.config(text);
    let (snapshot, store) = folder.open();
    let start =
        snapshot::build_start(config, snapshot, Vec::new(), folder.claude(), clock()).unwrap();
    (start, store)
}

/// An Opus completion with no session, as the proxy reads it.
pub(crate) fn facts() -> RequestFacts {
    read_request(
        &http::HeaderMap::new(),
        br#"{"model":"claude-opus-5","max_tokens":1}"#,
    )
    .unwrap()
}

/// The account a request is sent on, with the token it goes out with, or
/// `None` when the pool answers it itself.
pub(crate) async fn served(core: &Core) -> Option<(AccountId, String)> {
    let mut flight = core.open(&facts(), PathClass::Completion, None);
    match flight.next().await {
        Step::Send(lease) => {
            let sent = (lease.account(), lease.token().expose().to_owned());
            flight.unsent(lease);
            Some(sent)
        }
        Step::Answer(_) | Step::HeldFull { .. } => None,
    }
}

/// The IDs of `accounts`, in order.
pub(crate) fn ids<'a>(accounts: impl IntoIterator<Item = &'a AccountId>) -> Vec<u64> {
    accounts.into_iter().map(|id| u64::from(*id)).collect()
}

/// Every log line written on this thread while it is held, at `trace`.
///
/// It keeps a second dispatcher registered beside its own. With a single
/// one registered, `tracing-core` 0.1.36 works out whether a line is wanted
/// from the default of whichever thread first reaches it
/// (`Dispatchers::rebuilder`), and keeps the answer for every thread: a test
/// on another thread with no log of its own that reaches a line first would
/// switch it off here. With two, it asks every registered dispatcher.
pub(crate) struct Captured {
    text: Arc<Mutex<Vec<u8>>>,
    _guard: DefaultGuard,
    _second: Dispatch,
}

impl Captured {
    pub(crate) fn new() -> Captured {
        Captured::at(LevelFilter::TRACE)
    }

    /// Every line at `level` and above.
    pub(crate) fn at(level: LevelFilter) -> Captured {
        let text = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer(Arc::clone(&text));
        let own = Dispatch::new(log::subscriber(level, move || writer.clone()));
        let second = Dispatch::new(NoSubscriber::default());
        Captured {
            text,
            _guard: tracing::dispatcher::set_default(&own),
            _second: second,
        }
    }

    /// What was written so far.
    pub(crate) fn text(&self) -> String {
        let bytes = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).unwrap()
    }

    /// The lines that hold `needle`.
    pub(crate) fn lines(&self, needle: &str) -> Vec<String> {
        self.text()
            .lines()
            .filter(|line| line.contains(needle))
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Clone)]
struct Writer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
