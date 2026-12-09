//! Folders, stores, records and pools for the tests, built through the
//! public surfaces of the store and the domain alone.

// Both test binaries use this module, and each uses a part of it.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AccountThresholds, Admit, Attempt, Command,
    CreditsKey, CreditsReason, Entitlement, Family, Head, Health, Model, ModelId, NewAccount,
    NotRenewed, Outcome, Plan, Pool, Provider, Quota, Record, Request, Restored, Settings, Text,
    Time, admit, advance, apply, decide, learn, prepare,
};
use tug_store::{Body, Credential, Error, Launch, LaunchId, Secret, Snapshot, Store, TokenHash};

/// The moment every test starts at.
pub const NOW: Time = Time::from_millis(1_800_000_000_000);
pub const MINUTE: Duration = Duration::from_secs(60);
pub const HOUR: Duration = Duration::from_secs(60 * 60);
pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Longer than the writer takes to write a batch it has had for a second.
pub const BATCH_WRITTEN: Duration = Duration::from_millis(1_600);

/// What a test hands the store to hear about an acknowledged write.
pub type Done = Box<dyn FnOnce(Result<(), Error>) + Send>;

pub fn folder() -> TempDir {
    tempfile::tempdir().unwrap()
}

pub fn open(dir: &Path) -> (Snapshot, Store) {
    Store::open(dir).unwrap()
}

/// Makes one acknowledged write with `submit` and waits for its answer. The
/// answer is sent as the core will send it, ignoring a waiter that has gone:
/// the writer may call it while a failed test unwinds.
pub fn wait(submit: impl FnOnce(Done)) -> Result<(), Error> {
    let (tell, hear) = mpsc::channel();
    submit(Box::new(move |result| drop(tell.send(result))));
    hear.recv_timeout(Duration::from_secs(30)).unwrap()
}

/// A record of change, and whether `prepare` returned it, which makes it
/// acknowledged.
pub type Kept = (Record, bool);

/// Sends `records` as the core does: an acknowledged record, one `prepare`
/// returned, is saved and waited for before the next is sent; a batched one
/// is queued.
pub fn send_all(store: &Store, records: Vec<Kept>) {
    for (record, acknowledged) in records {
        if acknowledged {
            wait(|done| store.save(vec![record], done)).unwrap();
        } else {
            store.send(record);
        }
    }
}

/// A connection of the test's own to the store's database, as `sqlite3`
/// would open it.
pub fn database(dir: &Path) -> Connection {
    Connection::open(dir.join("state.db")).unwrap()
}

pub fn id(number: u64) -> AccountId {
    AccountId::from(number)
}

pub fn text(raw: &str) -> Text {
    Text::new(raw).unwrap()
}

pub fn model(family: Family) -> Model {
    let id = match family {
        Family::Fable => "claude-fable-5",
        Family::Sonnet => "claude-sonnet-5",
        Family::Opus => "claude-opus-5",
        Family::Haiku => "claude-haiku-5",
        Family::Other => "claude-new-family-1",
    };
    Model::new(ModelId::new(id).unwrap(), family)
}

/// Account `number` named `name`, with nothing else set.
pub fn new_account(number: u64, name: &str) -> NewAccount {
    NewAccount::new(
        id(number),
        Provider::Anthropic,
        AccountName::new(name).unwrap(),
        AccountSettings::default(),
        Plan::default(),
    )
}

/// A credential whose tokens name `number`.
pub fn credential(number: u64) -> Credential {
    Credential::new(
        Secret::from(format!("access-token-{number}")),
        Some(Secret::from(format!("refresh-token-{number}"))),
        NOW + HOUR,
        Body::new(1, json!({ "number": number })),
    )
}

/// Launch `number`, whose token is `launch-token-<number>`.
pub fn launch(number: u64) -> Launch {
    Launch::new(
        LaunchId::from(number),
        TokenHash::of(&format!("launch-token-{number}")),
        NOW,
        Body::new(1, json!({ "folder": format!("/work/{number}") })),
    )
}

/// A pool driven through the domain's own functions, at a time the test
/// moves, keeping every record those functions return in order.
#[derive(Debug)]
pub struct Driver {
    pub pool: Pool,
    pub now: Time,
    records: Vec<Kept>,
}

impl Driver {
    /// An empty pool started at `NOW`.
    pub fn new() -> Driver {
        let (pool, changes) = Pool::new(
            Settings::default(),
            Vec::new(),
            [Restored::default(); Provider::COUNT],
            NOW,
        )
        .unwrap();
        let mut driver = Driver {
            pool,
            now: NOW,
            records: Vec::new(),
        };
        driver.keep(changes.records);
        driver
    }

    /// Runs `command` as the core does: `prepare`'s records first, which
    /// are acknowledged, then `apply`'s.
    pub fn command(&mut self, command: &Command) {
        let acknowledged = prepare(&self.pool, command).unwrap();
        self.records
            .extend(acknowledged.into_iter().map(|record| (record, true)));
        let changes = apply(&mut self.pool, command, self.now).unwrap();
        self.keep(changes.records);
    }

    /// Keeps `records`, which are batched.
    fn keep(&mut self, records: Vec<Record>) {
        self.records
            .extend(records.into_iter().map(|record| (record, false)));
    }

    /// A request for `family` sent to account `number`, answered by `head`.
    pub fn hear(&mut self, number: u64, family: Family, head: Head) {
        let request = request(family);
        let mut attempt = Attempt::new(self.pool.settings());
        let (admitted, changes) =
            admit(&mut self.pool, &request, &mut attempt, id(number), self.now);
        self.keep(changes.records);
        let Admit::Go(sent) = admitted else {
            panic!("account {number} did not admit the request: {admitted:?}");
        };
        let outcome = Outcome::Head { sent, head };
        let (_, changes) = learn(&mut self.pool, &request, &mut attempt, outcome, self.now);
        self.keep(changes.records);
    }

    /// Account `number`'s expired token could not be renewed, for `cause`.
    pub fn not_renewed(&mut self, number: u64, cause: NotRenewed) {
        let request = request(Family::Opus);
        let mut attempt = Attempt::new(self.pool.settings());
        let outcome = Outcome::NotRenewed {
            account: id(number),
            cause,
        };
        let (_, changes) = learn(&mut self.pool, &request, &mut attempt, outcome, self.now);
        self.keep(changes.records);
    }

    /// Where a request for `family` goes.
    pub fn decide(&mut self, family: Family) {
        let mut attempt = Attempt::new(self.pool.settings());
        let (_, changes) = decide(&mut self.pool, &request(family), &mut attempt, self.now);
        self.keep(changes.records);
    }

    /// Moves the time on by `length`, and lets lapse what lapses.
    pub fn wait(&mut self, length: Duration) {
        self.now = self.now + length;
        let changes = advance(&mut self.pool, self.now);
        self.keep(changes.records);
    }

    /// The records kept since the last call.
    pub fn take(&mut self) -> Vec<Kept> {
        std::mem::take(&mut self.records)
    }
}

pub fn request(family: Family) -> Request {
    Request {
        provider: Provider::Anthropic,
        model: Some(model(family)),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: tug_domain::Role::Main,
        completion: true,
    }
}

/// Everything about an account that the domain's "Persisted" columns name,
/// and the thresholds the core gives back. A usage-credits hold's epoch is
/// left out: the domain starts it at 0 after a restart on purpose.
#[derive(Debug, PartialEq)]
pub struct Persisted {
    id: AccountId,
    provider: Provider,
    name: AccountName,
    priority: i32,
    disabled: bool,
    thresholds: AccountThresholds,
    plan: Plan,
    quota: Quota,
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
    credits: Vec<Hold>,
}

/// A usage-credits hold as it is saved.
#[derive(Debug, PartialEq)]
pub struct Hold {
    key: CreditsKey,
    model: ModelId,
    reason: CreditsReason,
    detail: Option<Text>,
    since: Time,
    count: u32,
    until: Option<Time>,
    order: u64,
}

pub fn persisted(account: &Account) -> Persisted {
    Persisted {
        id: account.id(),
        provider: account.provider(),
        name: account.name().clone(),
        priority: account.priority(),
        disabled: account.disabled(),
        thresholds: account.thresholds(),
        plan: account.plan().clone(),
        quota: account.quota().clone(),
        health: account.health().clone(),
        entitlement: account.entitlement().cloned(),
        billing_until: account.billing_until(),
        credits: account
            .credits()
            .iter()
            .map(|hold| Hold {
                key: hold.key().clone(),
                model: hold.model().clone(),
                reason: hold.reason(),
                detail: hold.detail().cloned(),
                since: hold.since(),
                count: hold.count(),
                until: hold.until(),
                order: hold.order(),
            })
            .collect(),
    }
}

/// Incremental historical schema steps (`1..=7`) used to seed older
/// databases for migration tests without repeating full-database DDL blobs.
const SCHEMA_STEPS: [&str; 7] = [
    // V1
    "CREATE TABLE accounts (
        position INTEGER PRIMARY KEY, id INTEGER NOT NULL UNIQUE, provider TEXT NOT NULL,
        name TEXT NOT NULL UNIQUE, disabled INTEGER NOT NULL, plan_organization_type TEXT,
        plan_rate_limit_tier TEXT, plan_seat_tier TEXT, plan_max INTEGER, plan_pro INTEGER
    ) STRICT;
    CREATE TABLE quotas (
        account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
        five_hour_used REAL, five_hour_seen_at INTEGER, five_hour_resets_at INTEGER,
        weekly_used REAL, weekly_seen_at INTEGER, weekly_resets_at INTEGER,
        fable_used REAL, fable_seen_at INTEGER, fable_resets_at INTEGER,
        verdict TEXT, verdict_at INTEGER, five_hour_stated INTEGER, weekly_stated INTEGER
    ) STRICT;
    CREATE TABLE rests (
        account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
        health TEXT NOT NULL, resting_until INTEGER, resting_since INTEGER,
        error_code TEXT, error_detail TEXT, error_since INTEGER, error_link TEXT,
        entitlement_until INTEGER, entitlement_detail TEXT, entitlement_since INTEGER,
        entitlement_count INTEGER, billing_until INTEGER
    ) STRICT;
    CREATE TABLE holds (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        place INTEGER NOT NULL, family TEXT NOT NULL, model TEXT NOT NULL,
        reason TEXT NOT NULL, detail TEXT, since INTEGER NOT NULL, count INTEGER NOT NULL,
        until INTEGER, recheck_order INTEGER NOT NULL, PRIMARY KEY (account, place)
    ) STRICT;
    CREATE TABLE currents (provider TEXT PRIMARY KEY, account INTEGER, chosen INTEGER NOT NULL) STRICT;
    CREATE TABLE launches (
        id INTEGER PRIMARY KEY, token_hash BLOB NOT NULL, started_at INTEGER NOT NULL,
        ended_at INTEGER, body_version INTEGER NOT NULL, body TEXT NOT NULL
    ) STRICT;
    PRAGMA user_version = 1;",
    // V2
    "ALTER TABLE accounts ADD COLUMN cordoned_at INTEGER;
    CREATE TABLE sessions (
        id TEXT PRIMARY KEY, client TEXT NOT NULL, launch_id TEXT, folder TEXT,
        pid INTEGER, pid_started_at INTEGER, title TEXT,
        first_seen_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE rules (
        id TEXT PRIMARY KEY, scope_kind TEXT NOT NULL, scope_key TEXT NOT NULL,
        body_version INTEGER NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL,
        last_seen_at INTEGER NOT NULL, ends_at INTEGER, ended_at INTEGER, end_reason TEXT
    ) STRICT;
    CREATE TABLE decisions (
        id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, request_id TEXT,
        session_id TEXT, launch_id TEXT, provider TEXT NOT NULL, model TEXT,
        advisor_model TEXT, role TEXT NOT NULL, account_id TEXT, outcome_kind TEXT NOT NULL,
        how TEXT, reason TEXT, moved INTEGER NOT NULL, from_account_id TEXT,
        passed_over_json TEXT NOT NULL, rule_ids_json TEXT NOT NULL
    ) STRICT;
    CREATE TABLE usage_ledger (
        id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, request_id TEXT,
        session_id TEXT, account_id TEXT, provider TEXT NOT NULL, client TEXT NOT NULL,
        model TEXT NOT NULL, effort TEXT, status INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
        output_tokens INTEGER NOT NULL, cache_read_tokens INTEGER NOT NULL,
        cache_write_tokens INTEGER NOT NULL, tokens INTEGER NOT NULL, cost_micro INTEGER
    ) STRICT;
    PRAGMA user_version = 2;",
    // V3
    "ALTER TABLE accounts ADD COLUMN plan_codex_type TEXT;
    CREATE TABLE codex_buckets (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        place INTEGER NOT NULL, slug TEXT NOT NULL, name TEXT NOT NULL,
        used REAL NOT NULL, resets_at INTEGER, seen_at INTEGER NOT NULL,
        PRIMARY KEY (account, place)
    ) STRICT;
    CREATE TABLE codex_model_limits (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        place INTEGER NOT NULL, model TEXT NOT NULL, limit_name TEXT NOT NULL,
        PRIMARY KEY (account, place)
    ) STRICT;
    CREATE TABLE model_denials (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        place INTEGER NOT NULL, model TEXT NOT NULL, until INTEGER,
        detail TEXT, since INTEGER NOT NULL, count INTEGER NOT NULL,
        PRIMARY KEY (account, place)
    ) STRICT;
    PRAGMA user_version = 3;",
    // V4
    "ALTER TABLE accounts ADD COLUMN subscription_lost_plan TEXT;
    ALTER TABLE accounts ADD COLUMN subscription_lost_since INTEGER;
    ALTER TABLE quotas ADD COLUMN sonnet_used REAL;
    ALTER TABLE quotas ADD COLUMN sonnet_seen_at INTEGER;
    ALTER TABLE quotas ADD COLUMN sonnet_resets_at INTEGER;
    ALTER TABLE quotas ADD COLUMN spend_json TEXT;
    ALTER TABLE quotas ADD COLUMN reset_credits_json TEXT;
    ALTER TABLE quotas ADD COLUMN claude_reset_hold_until INTEGER;
    CREATE TABLE scoped_weekly (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        place INTEGER NOT NULL, family TEXT NOT NULL, used REAL, seen_at INTEGER,
        resets_at INTEGER, PRIMARY KEY (account, place)
    ) STRICT;
    CREATE TABLE burn_rates (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        bucket TEXT NOT NULL, burn_rate REAL, last_u REAL, last_at INTEGER,
        burn_anchor_u REAL, burn_anchor_at INTEGER, PRIMARY KEY (account, bucket)
    ) STRICT;
    CREATE TABLE outside_spend (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        bucket TEXT NOT NULL, last_u REAL NOT NULL, peak_u REAL NOT NULL,
        last_at INTEGER NOT NULL, resets_at INTEGER, share REAL NOT NULL,
        idle_intervals INTEGER NOT NULL, intervals INTEGER NOT NULL, since INTEGER NOT NULL,
        PRIMARY KEY (account, bucket)
    ) STRICT;
    CREATE TABLE quota_series (
        account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
        at_ms INTEGER NOT NULL, weekly REAL, weekly_resets_at INTEGER,
        five_hour REAL, five_hour_resets_at INTEGER, PRIMARY KEY (account, at_ms)
    ) STRICT;
    CREATE TABLE conc_caps (
        account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
        cap REAL NOT NULL
    ) STRICT;
    CREATE TABLE session_affinity (
        id INTEGER PRIMARY KEY CHECK (id = 1), body_version INTEGER NOT NULL, body TEXT NOT NULL
    ) STRICT;
    CREATE TABLE advice_notices (
        session_id TEXT PRIMARY KEY, out_of_band INTEGER NOT NULL,
        pinned_announced TEXT, updated_at INTEGER NOT NULL
    ) STRICT;
    PRAGMA user_version = 4;",
    // V5
    "ALTER TABLE accounts ADD COLUMN auth_kind TEXT NOT NULL DEFAULT 'oauth';
    ALTER TABLE quotas ADD COLUMN tokens_limit INTEGER;
    ALTER TABLE quotas ADD COLUMN tokens_remaining INTEGER;
    ALTER TABLE quotas ADD COLUMN requests_limit INTEGER;
    ALTER TABLE quotas ADD COLUMN requests_remaining INTEGER;
    ALTER TABLE quotas ADD COLUMN api_resets_at INTEGER;
    PRAGMA user_version = 5;",
    // V6
    "ALTER TABLE usage_ledger ADD COLUMN client_key TEXT;
    ALTER TABLE usage_ledger ADD COLUMN capped INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE client_usage_state (
        id INTEGER PRIMARY KEY CHECK (id = 1), body_version INTEGER NOT NULL, body TEXT NOT NULL
    ) STRICT;
    PRAGMA user_version = 6;",
    // V7
    "CREATE TABLE credit_ledgers (
        account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
        body_version INTEGER NOT NULL, body TEXT NOT NULL
    ) STRICT;
    PRAGMA user_version = 7;",
];

/// Seeds `conn` with the exact historical schema at `version` (`1..=7`) and
/// sets `PRAGMA user_version`.
pub fn seed_schema_at(conn: &Connection, version: usize) {
    assert!((1..=SCHEMA_STEPS.len()).contains(&version));
    for step in &SCHEMA_STEPS[..version] {
        conn.execute_batch(step).unwrap();
    }
}

/// Verifies that opening `path` backed up the pre-migration database to
/// `state.db.v{from_version}.bak` with mode `0o600` and upgraded
/// `PRAGMA user_version` to the latest schema version (`8`).
pub fn assert_migrated_from(path: &Path, from_version: u32) {
    let backup_name = format!("state.db.v{from_version}.bak");
    let backup = path.join(&backup_name);
    assert!(backup.exists(), "expected {backup_name}");
    let mode = fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let version: i64 = database(path)
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 8);
}
