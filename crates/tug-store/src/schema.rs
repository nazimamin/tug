//! SQLite schema, numbered migrations, and prepared SQL statements for `state.db`.
//!
//! # Record-to-row mapping
//!
//! Each domain [`Record`](tug_domain::Record) carries the complete replacement
//! state for the entity it names. The store writes those fields verbatim and
//! interprets nothing beyond schema serialization.
//!
//! | Record | Write class | Affected rows |
//! | --- | --- | --- |
//! | `Added(NewAccount)` | acknowledged | Inserts an `accounts` row with ID, provider, auth kind, name, plan, and `disabled = 0`. Config-owned settings (priority, thresholds) are restored from `config.toml` on load. |
//! | `Removed(id)` | acknowledged | Deletes the `accounts` row, cascading to `quotas`, `rests`, `holds`, and other per-account tables. |
//! | `Renamed { account, name }` | acknowledged | Updates `accounts.name`. |
//! | `Disabled { account, disabled }` | acknowledged | Updates `accounts.disabled`. |
//! | `Cordoned { account, since }` | acknowledged | Updates `accounts.cordoned_at`. |
//! | `Plan { account, plan }` | batched or acknowledged | Updates the six `plan_*` columns of `accounts`. |
//! | `SubscriptionLost { account, lost }` | batched or acknowledged | Updates `accounts.subscription_lost_*`. |
//! | `Quota { account, quota }` | batched | Replaces the account's `quotas` row along with `scoped_weekly`, `codex_buckets`, and `codex_model_limits`. |
//! | `Rests { account, .. }` | batched or acknowledged | Replaces the account's `rests` row, `holds` rows, and `model_denials` rows in order. |
//! | `Current { provider, current }` | batched or acknowledged | Replaces the provider's `currents` row. |
//! | `RuleSaved(rule)` | acknowledged | Upserts the rule in `rules`. |
//! | `RuleRemoved { id, .. }` | acknowledged | Marks `rules.ended_at` and `rules.end_reason`. |
//!
//! Records naming a nonexistent account write nothing. Acknowledged record
//! writes flush any preceding batched records first so older batched updates
//! cannot overwrite newer committed state.
//!
//! No secret material is stored in SQLite: OAuth tokens and API keys live in
//! `credentials.json`, and `launches` stores only the SHA-256 hash of each
//! launch token.

/// The migrations, in order. Migration `n` takes the schema from version
/// `n` to `n + 1` and sets `user_version` to `n + 1` in its own text, so the
/// version moves in the same transaction as the tables.
pub(crate) const MIGRATIONS: [&str; 8] = [V1, V2, V3, V4, V5, V6, V7, V8];

/// The newest schema version this Tug knows.
pub(crate) const LATEST: i64 = MIGRATIONS.len() as i64;

/// Version 1: core account, quota, rest, hold, current-account, and launch tables.
///
/// `accounts.position` preserves pool insertion order explicitly rather than
/// relying on SQLite's internal `rowid`.
const V1: &str = "
CREATE TABLE accounts (
    position INTEGER PRIMARY KEY,
    id INTEGER NOT NULL UNIQUE,
    provider TEXT NOT NULL,
    name TEXT NOT NULL UNIQUE,
    disabled INTEGER NOT NULL,
    plan_organization_type TEXT,
    plan_rate_limit_tier TEXT,
    plan_seat_tier TEXT,
    plan_max INTEGER,
    plan_pro INTEGER
) STRICT;

CREATE TABLE quotas (
    account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    five_hour_used REAL,
    five_hour_seen_at INTEGER,
    five_hour_resets_at INTEGER,
    weekly_used REAL,
    weekly_seen_at INTEGER,
    weekly_resets_at INTEGER,
    fable_used REAL,
    fable_seen_at INTEGER,
    fable_resets_at INTEGER,
    verdict TEXT,
    verdict_at INTEGER,
    five_hour_stated INTEGER,
    weekly_stated INTEGER
) STRICT;

CREATE TABLE rests (
    account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    health TEXT NOT NULL,
    resting_until INTEGER,
    resting_since INTEGER,
    error_code TEXT,
    error_detail TEXT,
    error_since INTEGER,
    error_link TEXT,
    entitlement_until INTEGER,
    entitlement_detail TEXT,
    entitlement_since INTEGER,
    entitlement_count INTEGER,
    billing_until INTEGER
) STRICT;

CREATE TABLE holds (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    family TEXT NOT NULL,
    model TEXT NOT NULL,
    reason TEXT NOT NULL,
    detail TEXT,
    since INTEGER NOT NULL,
    count INTEGER NOT NULL,
    until INTEGER,
    recheck_order INTEGER NOT NULL,
    PRIMARY KEY (account, place)
) STRICT;

CREATE TABLE currents (
    provider TEXT PRIMARY KEY,
    account INTEGER,
    chosen INTEGER NOT NULL
) STRICT;

CREATE TABLE launches (
    id INTEGER PRIMARY KEY,
    token_hash BLOB NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    body_version INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;

PRAGMA user_version = 1;
";

/// Version 2: account cordoning (`accounts.cordoned_at`), persisted `sessions`,
/// durable `rules`, `decisions` trail, and `usage_ledger`.
const V2: &str = "
ALTER TABLE accounts ADD COLUMN cordoned_at INTEGER;

CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    client TEXT NOT NULL,
    launch_id TEXT,
    folder TEXT,
    pid INTEGER,
    pid_started_at INTEGER,
    title TEXT,
    first_seen_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
) STRICT;

CREATE TABLE rules (
    id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    body_version INTEGER NOT NULL,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    ends_at INTEGER,
    ended_at INTEGER,
    end_reason TEXT
) STRICT;

CREATE INDEX rules_active_idx ON rules (ended_at, created_at);

CREATE TABLE decisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    request_id TEXT,
    session_id TEXT,
    launch_id TEXT,
    provider TEXT NOT NULL,
    model TEXT,
    advisor_model TEXT,
    role TEXT NOT NULL,
    account_id TEXT,
    outcome_kind TEXT NOT NULL,
    how TEXT,
    reason TEXT,
    moved INTEGER NOT NULL,
    from_account_id TEXT,
    passed_over_json TEXT NOT NULL,
    rule_ids_json TEXT NOT NULL
) STRICT;

CREATE INDEX decisions_session_ts_idx ON decisions (session_id, ts DESC, id DESC);
CREATE INDEX decisions_session_id_idx ON decisions (session_id, id DESC);
CREATE INDEX decisions_ts_idx ON decisions (ts);

CREATE TABLE usage_ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    request_id TEXT,
    session_id TEXT,
    account_id TEXT,
    provider TEXT NOT NULL,
    client TEXT NOT NULL,
    model TEXT NOT NULL,
    effort TEXT,
    status INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    tokens INTEGER NOT NULL,
    cost_micro INTEGER
) STRICT;

CREATE INDEX usage_ts_idx ON usage_ledger (ts);
CREATE INDEX usage_session_ts_idx ON usage_ledger (session_id, ts);
CREATE INDEX usage_account_ts_idx ON usage_ledger (account_id, ts);
CREATE INDEX usage_model_ts_idx ON usage_ledger (model, ts);

PRAGMA user_version = 2;
";

/// Version 3: Codex plan tier (`accounts.plan_codex_type`), Codex named
/// model-family buckets (`codex_buckets`), model-to-active-limit mapping
/// (`codex_model_limits`), and per-model unsupported denials (`model_denials`).
const V3: &str = "
ALTER TABLE accounts ADD COLUMN plan_codex_type TEXT;

CREATE TABLE codex_buckets (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    slug TEXT NOT NULL,
    name TEXT NOT NULL,
    used REAL NOT NULL,
    resets_at INTEGER,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (account, place)
) STRICT;

CREATE TABLE codex_model_limits (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    model TEXT NOT NULL,
    limit_name TEXT NOT NULL,
    PRIMARY KEY (account, place)
) STRICT;

CREATE TABLE model_denials (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    model TEXT NOT NULL,
    until INTEGER,
    detail TEXT,
    since INTEGER NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY (account, place)
) STRICT;

PRAGMA user_version = 3;
";

/// Version 4: plan-lapse notices (`accounts.subscription_lost_*`), Sonnet
/// weekly bucket, extra-usage `spend_json`, banked `reset_credits_json`,
/// persisted `claude_reset_hold_until`, dynamic `scoped_weekly` buckets,
/// burn-rate learner slots (`burn_rates`), `outside_spend` floors, 15-minute
/// `quota_series` history, concurrency caps (`conc_caps`), `session_affinity`
/// snapshots, and Stop-hook `advice_notices`.
const V4: &str = "
ALTER TABLE accounts ADD COLUMN subscription_lost_plan TEXT;
ALTER TABLE accounts ADD COLUMN subscription_lost_since INTEGER;

ALTER TABLE quotas ADD COLUMN sonnet_used REAL;
ALTER TABLE quotas ADD COLUMN sonnet_seen_at INTEGER;
ALTER TABLE quotas ADD COLUMN sonnet_resets_at INTEGER;
ALTER TABLE quotas ADD COLUMN spend_json TEXT;
ALTER TABLE quotas ADD COLUMN reset_credits_json TEXT;
ALTER TABLE quotas ADD COLUMN claude_reset_hold_until INTEGER;

CREATE TABLE scoped_weekly (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    family TEXT NOT NULL,
    used REAL,
    seen_at INTEGER,
    resets_at INTEGER,
    PRIMARY KEY (account, place)
) STRICT;

CREATE TABLE burn_rates (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    bucket TEXT NOT NULL,
    burn_rate REAL,
    last_u REAL,
    last_at INTEGER,
    burn_anchor_u REAL,
    burn_anchor_at INTEGER,
    PRIMARY KEY (account, bucket)
) STRICT;

CREATE TABLE outside_spend (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    bucket TEXT NOT NULL,
    last_u REAL NOT NULL,
    peak_u REAL NOT NULL,
    last_at INTEGER NOT NULL,
    resets_at INTEGER,
    share REAL NOT NULL,
    idle_intervals INTEGER NOT NULL,
    intervals INTEGER NOT NULL,
    since INTEGER NOT NULL,
    PRIMARY KEY (account, bucket)
) STRICT;

CREATE TABLE quota_series (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    at_ms INTEGER NOT NULL,
    weekly REAL,
    weekly_resets_at INTEGER,
    five_hour REAL,
    five_hour_resets_at INTEGER,
    PRIMARY KEY (account, at_ms)
) STRICT;

CREATE TABLE conc_caps (
    account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    cap REAL NOT NULL
) STRICT;

CREATE TABLE session_affinity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    body_version INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;

CREATE TABLE advice_notices (
    session_id TEXT PRIMARY KEY,
    out_of_band INTEGER NOT NULL,
    pinned_announced TEXT,
    updated_at INTEGER NOT NULL
) STRICT;

PRAGMA user_version = 4;
";

/// Version 5: account credential kind (`accounts.auth_kind`) and standard
/// per-minute API-key rate-limit columns on `quotas`.
const V5: &str = "
ALTER TABLE accounts ADD COLUMN auth_kind TEXT NOT NULL DEFAULT 'oauth';

ALTER TABLE quotas ADD COLUMN tokens_limit INTEGER;
ALTER TABLE quotas ADD COLUMN tokens_remaining INTEGER;
ALTER TABLE quotas ADD COLUMN requests_limit INTEGER;
ALTER TABLE quotas ADD COLUMN requests_remaining INTEGER;
ALTER TABLE quotas ADD COLUMN api_resets_at INTEGER;

PRAGMA user_version = 5;
";

/// Version 6: client-key attribution (`usage_ledger.client_key`), weekly-limit
/// cap marker (`usage_ledger.capped`), and persisted sliding client/dimension
/// usage state (`client_usage_state`).
const V6: &str = "
ALTER TABLE usage_ledger ADD COLUMN client_key TEXT;
ALTER TABLE usage_ledger ADD COLUMN capped INTEGER NOT NULL DEFAULT 0;

CREATE INDEX usage_client_key_ts_idx ON usage_ledger (client_key, ts);

CREATE TABLE client_usage_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    body_version INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;

PRAGMA user_version = 6;
";

/// Version 7: persisted local prepaid API credit ledgers (`credit_ledgers`),
/// storing non-secret per-account cycle spend state.
const V7: &str = "
CREATE TABLE credit_ledgers (
    account INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    body_version INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;

PRAGMA user_version = 7;
";

/// Version 8: split per-minute API-key rate-limit dimensions (input and output
/// tokens per minute) and independent per-dimension reset timestamps on
/// `quotas` so observed ceilings survive token-bucket resets.
const V8: &str = "
ALTER TABLE quotas ADD COLUMN input_tokens_limit INTEGER;
ALTER TABLE quotas ADD COLUMN input_tokens_remaining INTEGER;
ALTER TABLE quotas ADD COLUMN output_tokens_limit INTEGER;
ALTER TABLE quotas ADD COLUMN output_tokens_remaining INTEGER;
ALTER TABLE quotas ADD COLUMN requests_resets_at INTEGER;
ALTER TABLE quotas ADD COLUMN input_tokens_resets_at INTEGER;
ALTER TABLE quotas ADD COLUMN output_tokens_resets_at INTEGER;

PRAGMA user_version = 8;
";

/// Connection pragmas applied on open.
///
/// - `journal_mode = WAL`: atomic commits that survive crashes while allowing
///   concurrent read-only queries.
/// - `synchronous = FULL` and `fullfsync = ON`: acknowledged writes reach
///   persistent storage before notifying callers.
/// - `cache_size = -128`: bounds the page cache to 128 KiB so SQLite does not
///   retain megabytes of idle pages at rest.
/// - `foreign_keys = ON`: deleting an account cascades to its dependent rows.
pub(crate) const PRAGMAS: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA fullfsync = ON;
PRAGMA cache_size = -128;
PRAGMA foreign_keys = ON;
";
pub(crate) const PRAGMA_SYNC_NORMAL: &str = "PRAGMA synchronous = NORMAL";
pub(crate) const PRAGMA_SYNC_FULL: &str = "PRAGMA synchronous = FULL";
pub(crate) const PRAGMA_SHRINK_MEMORY: &str = "PRAGMA shrink_memory";

pub(crate) const READ_VERSION: &str = "PRAGMA user_version";
pub(crate) const COUNT_TABLES: &str = "SELECT count(*) FROM sqlite_schema";
pub(crate) const COPY_INTO: &str = "VACUUM INTO ?1";

pub(crate) const INSERT_ACCOUNT: &str = "
INSERT INTO accounts (id, provider, auth_kind, name, disabled, plan_organization_type,
    plan_rate_limit_tier, plan_seat_tier, plan_max, plan_pro, plan_codex_type)
VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10)";
pub(crate) const DELETE_ACCOUNT: &str = "DELETE FROM accounts WHERE id = ?1";
pub(crate) const RENAME_ACCOUNT: &str = "UPDATE accounts SET name = ?2 WHERE id = ?1";
pub(crate) const SET_DISABLED: &str = "UPDATE accounts SET disabled = ?2 WHERE id = ?1";
pub(crate) const SET_CORDONED: &str = "UPDATE accounts SET cordoned_at = ?2 WHERE id = ?1";
pub(crate) const SET_PLAN: &str = "
UPDATE accounts SET plan_organization_type = ?2, plan_rate_limit_tier = ?3,
    plan_seat_tier = ?4, plan_max = ?5, plan_pro = ?6, plan_codex_type = ?7
WHERE id = ?1";
pub(crate) const SET_SUBSCRIPTION_LOST: &str = "
UPDATE accounts SET subscription_lost_plan = ?2, subscription_lost_since = ?3
WHERE id = ?1";
pub(crate) const REPLACE_QUOTA: &str = "
INSERT OR REPLACE INTO quotas (account, five_hour_used, five_hour_seen_at, five_hour_resets_at,
    weekly_used, weekly_seen_at, weekly_resets_at, sonnet_used, sonnet_seen_at, sonnet_resets_at,
    fable_used, fable_seen_at, fable_resets_at, verdict, verdict_at, five_hour_stated,
    weekly_stated, spend_json, reset_credits_json, claude_reset_hold_until,
    tokens_limit, tokens_remaining, requests_limit, requests_remaining, api_resets_at,
    input_tokens_limit, input_tokens_remaining, output_tokens_limit, output_tokens_remaining,
    requests_resets_at, input_tokens_resets_at, output_tokens_resets_at)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
    ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const DELETE_SCOPED_WEEKLY: &str = "DELETE FROM scoped_weekly WHERE account = ?1";
pub(crate) const INSERT_SCOPED_WEEKLY: &str = "
INSERT INTO scoped_weekly (account, place, family, used, seen_at, resets_at)
SELECT ?1, ?2, ?3, ?4, ?5, ?6
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const UPSERT_BURN_RATE: &str = "
INSERT OR REPLACE INTO burn_rates (account, bucket, burn_rate, last_u, last_at,
    burn_anchor_u, burn_anchor_at)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const UPSERT_OUTSIDE_SPEND: &str = "
INSERT OR REPLACE INTO outside_spend (account, bucket, last_u, peak_u, last_at,
    resets_at, share, idle_intervals, intervals, since)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const UPSERT_QUOTA_SAMPLE: &str = "
INSERT OR REPLACE INTO quota_series (account, at_ms, weekly, weekly_resets_at,
    five_hour, five_hour_resets_at)
SELECT ?1, ?2, ?3, ?4, ?5, ?6
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const PRUNE_QUOTA_SERIES_AGE: &str =
    "DELETE FROM quota_series WHERE at_ms < ?1 OR at_ms > ?2";
pub(crate) const PRUNE_QUOTA_SERIES_CAP: &str = "
DELETE FROM quota_series
WHERE rowid IN (
    SELECT rowid FROM (
        SELECT rowid,
               ROW_NUMBER() OVER (PARTITION BY account ORDER BY at_ms DESC) AS rn
        FROM quota_series
    ) WHERE rn > ?1
)";
pub(crate) const UPSERT_CONC_CAP: &str = "
INSERT OR REPLACE INTO conc_caps (account, cap)
SELECT ?1, ?2
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const UPSERT_SESSION_AFFINITY: &str = "
INSERT OR REPLACE INTO session_affinity (id, body_version, body)
VALUES (1, ?1, ?2)";
pub(crate) const DELETE_SESSION_AFFINITY: &str = "DELETE FROM session_affinity WHERE id = 1";
pub(crate) const UPSERT_CLIENT_USAGE_STATE: &str = "
INSERT OR REPLACE INTO client_usage_state (id, body_version, body)
VALUES (1, ?1, ?2)";
pub(crate) const DELETE_CLIENT_USAGE_STATE: &str = "DELETE FROM client_usage_state WHERE id = 1";
pub(crate) const UPSERT_CREDIT_LEDGER: &str = "
INSERT OR REPLACE INTO credit_ledgers (account, body_version, body)
SELECT ?1, ?2, ?3
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const DELETE_CREDIT_LEDGER: &str = "DELETE FROM credit_ledgers WHERE account = ?1";
pub(crate) const UPSERT_ADVICE_NOTICE: &str = "
INSERT OR REPLACE INTO advice_notices (session_id, out_of_band, pinned_announced, updated_at)
VALUES (?1, ?2, ?3, ?4)";
pub(crate) const DELETE_CODEX_BUCKETS: &str = "DELETE FROM codex_buckets WHERE account = ?1";
pub(crate) const INSERT_CODEX_BUCKET: &str = "
INSERT INTO codex_buckets (account, place, slug, name, used, resets_at, seen_at)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const DELETE_CODEX_MODEL_LIMITS: &str =
    "DELETE FROM codex_model_limits WHERE account = ?1";
pub(crate) const INSERT_CODEX_MODEL_LIMIT: &str = "
INSERT INTO codex_model_limits (account, place, model, limit_name)
SELECT ?1, ?2, ?3, ?4
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const REPLACE_RESTS: &str = "
INSERT OR REPLACE INTO rests (account, health, resting_until, resting_since, error_code,
    error_detail, error_since, error_link, entitlement_until, entitlement_detail,
    entitlement_since, entitlement_count, billing_until)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const DELETE_HOLDS: &str = "DELETE FROM holds WHERE account = ?1";
pub(crate) const INSERT_HOLD: &str = "
INSERT INTO holds (account, place, family, model, reason, detail, since, count, until,
    recheck_order)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const DELETE_MODEL_DENIALS: &str = "DELETE FROM model_denials WHERE account = ?1";
pub(crate) const INSERT_MODEL_DENIAL: &str = "
INSERT INTO model_denials (account, place, model, until, detail, since, count)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1)";
pub(crate) const REPLACE_CURRENT: &str =
    "INSERT OR REPLACE INTO currents (provider, account, chosen) VALUES (?1, ?2, ?3)";
pub(crate) const INSERT_LAUNCH: &str = "
INSERT INTO launches (id, token_hash, started_at, body_version, body)
VALUES (?1, ?2, ?3, ?4, ?5)
ON CONFLICT (id) DO NOTHING";
pub(crate) const END_LAUNCH: &str =
    "UPDATE launches SET ended_at = coalesce(ended_at, ?2) WHERE id = ?1";

pub(crate) const SELECT_ACCOUNTS: &str = "
SELECT id, provider, auth_kind, name, disabled, cordoned_at, plan_organization_type,
    plan_rate_limit_tier, plan_seat_tier, plan_max, plan_pro, plan_codex_type,
    subscription_lost_plan, subscription_lost_since
FROM accounts ORDER BY position";
pub(crate) const SELECT_QUOTAS: &str = "
SELECT account, five_hour_used, five_hour_seen_at, five_hour_resets_at, weekly_used,
    weekly_seen_at, weekly_resets_at, sonnet_used, sonnet_seen_at, sonnet_resets_at,
    fable_used, fable_seen_at, fable_resets_at, verdict, verdict_at, five_hour_stated,
    weekly_stated, spend_json, reset_credits_json, claude_reset_hold_until,
    tokens_limit, tokens_remaining, requests_limit, requests_remaining, api_resets_at,
    input_tokens_limit, input_tokens_remaining, output_tokens_limit, output_tokens_remaining,
    requests_resets_at, input_tokens_resets_at, output_tokens_resets_at
FROM quotas";
pub(crate) const SELECT_SCOPED_WEEKLY: &str = "
SELECT account, family, used, seen_at, resets_at
FROM scoped_weekly ORDER BY account, place";
pub(crate) const SELECT_BURN_RATES: &str = "
SELECT account, bucket, burn_rate, last_u, last_at, burn_anchor_u, burn_anchor_at
FROM burn_rates";
pub(crate) const SELECT_OUTSIDE_SPEND: &str = "
SELECT account, bucket, last_u, peak_u, last_at, resets_at, share, idle_intervals, intervals, since
FROM outside_spend";
pub(crate) const SELECT_QUOTA_SERIES: &str = "
SELECT account, at_ms, weekly, weekly_resets_at, five_hour, five_hour_resets_at
FROM quota_series ORDER BY account, at_ms";
pub(crate) const SELECT_CONC_CAPS: &str = "SELECT account, cap FROM conc_caps";
pub(crate) const SELECT_SESSION_AFFINITY: &str =
    "SELECT body_version, body FROM session_affinity WHERE id = 1";
pub(crate) const SELECT_CLIENT_USAGE_STATE: &str =
    "SELECT body_version, body FROM client_usage_state WHERE id = 1";
pub(crate) const SELECT_CREDIT_LEDGERS: &str =
    "SELECT account, body_version, body FROM credit_ledgers ORDER BY account";
pub(crate) const SELECT_ADVICE_NOTICES: &str =
    "SELECT session_id, out_of_band, pinned_announced FROM advice_notices";
pub(crate) const SELECT_CODEX_BUCKETS: &str = "
SELECT account, slug, name, used, resets_at, seen_at
FROM codex_buckets ORDER BY account, place";
pub(crate) const SELECT_CODEX_MODEL_LIMITS: &str = "
SELECT account, model, limit_name
FROM codex_model_limits ORDER BY account, place";
pub(crate) const SELECT_RESTS: &str = "
SELECT account, health, resting_until, resting_since, error_code, error_detail, error_since,
    error_link, entitlement_until, entitlement_detail, entitlement_since, entitlement_count,
    billing_until
FROM rests";
pub(crate) const SELECT_HOLDS: &str = "
SELECT account, family, model, reason, detail, since, count, until, recheck_order
FROM holds ORDER BY account, place";
pub(crate) const SELECT_MODEL_DENIALS: &str = "
SELECT account, model, until, detail, since, count
FROM model_denials ORDER BY account, place";
pub(crate) const SELECT_CURRENTS: &str = "SELECT provider, account, chosen FROM currents";
pub(crate) const SELECT_OPEN_LAUNCHES: &str = "
SELECT id, token_hash, started_at, body_version, body
FROM launches WHERE ended_at IS NULL ORDER BY started_at, id";

pub(crate) const UPSERT_RULE: &str = "
INSERT INTO rules (id, scope_kind, scope_key, body_version, body, created_at, last_seen_at,
    ends_at, ended_at, end_reason)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL)
ON CONFLICT (id) DO UPDATE SET
    scope_kind = excluded.scope_kind,
    scope_key = excluded.scope_key,
    body_version = excluded.body_version,
    body = excluded.body,
    last_seen_at = excluded.last_seen_at,
    ends_at = excluded.ends_at,
    ended_at = NULL,
    end_reason = NULL";
pub(crate) const END_RULE: &str = "
UPDATE rules SET ended_at = coalesce(ended_at, ?2), end_reason = coalesce(end_reason, ?3)
WHERE id = ?1";
pub(crate) const SELECT_ACTIVE_RULES: &str = "
SELECT id, scope_kind, scope_key, body_version, body, created_at, last_seen_at, ends_at
FROM rules WHERE ended_at IS NULL ORDER BY created_at, rowid";

pub(crate) const UPSERT_SESSION: &str = "
INSERT INTO sessions (id, client, launch_id, folder, pid, pid_started_at, title,
    first_seen_at, last_seen_at)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT (id) DO UPDATE SET
    client = excluded.client,
    launch_id = coalesce(excluded.launch_id, sessions.launch_id),
    folder = coalesce(excluded.folder, sessions.folder),
    pid = coalesce(excluded.pid, sessions.pid),
    pid_started_at = coalesce(excluded.pid_started_at, sessions.pid_started_at),
    title = coalesce(excluded.title, sessions.title),
    first_seen_at = min(sessions.first_seen_at, excluded.first_seen_at),
    last_seen_at = max(sessions.last_seen_at, excluded.last_seen_at)";
pub(crate) const SELECT_SESSIONS: &str = "
SELECT id, client, launch_id, folder, pid, pid_started_at, title, first_seen_at, last_seen_at
FROM sessions ORDER BY last_seen_at DESC";

pub(crate) const INSERT_DECISION: &str = "
INSERT INTO decisions (ts, request_id, session_id, launch_id, provider, model, advisor_model,
    role, account_id, outcome_kind, how, reason, moved, from_account_id, passed_over_json,
    rule_ids_json)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)";

pub(crate) const INSERT_USAGE: &str = "
INSERT INTO usage_ledger (ts, request_id, session_id, account_id, provider, client, model,
    effort, status, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
    tokens, cost_micro, client_key, capped)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)";
pub(crate) const SELECT_UNPRICED_USAGE: &str = "
SELECT id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
FROM usage_ledger
WHERE cost_micro IS NULL";
pub(crate) const UPDATE_USAGE_COST: &str = "
UPDATE usage_ledger SET cost_micro = ?2 WHERE id = ?1 AND cost_micro IS NULL";

pub(crate) const SELECT_DISTINCT_MODELS: &str = "
SELECT DISTINCT model FROM usage_ledger
WHERE model NOT IN ('(unknown)', '(other)')
ORDER BY model
LIMIT 256";
pub(crate) const PRUNE_DECISIONS: &str = "DELETE FROM decisions WHERE ts < ?1";
pub(crate) const PRUNE_USAGE: &str = "DELETE FROM usage_ledger WHERE ts < ?1";
pub(crate) const PRUNE_ENDED_RULES: &str =
    "DELETE FROM rules WHERE ended_at IS NOT NULL AND ended_at < ?1";
pub(crate) const PRUNE_SESSIONS: &str = "DELETE FROM sessions WHERE last_seen_at < ?1";
pub(crate) const PRUNE_ADVICE_NOTICES: &str = "DELETE FROM advice_notices WHERE updated_at < ?1";
pub(crate) const WAL_PASSIVE_CHECKPOINT: &str = "PRAGMA wal_checkpoint(PASSIVE)";
pub(crate) const WAL_TRUNCATE_CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    /// Every statement the crate runs, apart from the migrations and the
    /// pragmas, which the tests below run whole.
    const STATEMENTS: [&str; 71] = [
        READ_VERSION,
        COUNT_TABLES,
        COPY_INTO,
        INSERT_ACCOUNT,
        DELETE_ACCOUNT,
        RENAME_ACCOUNT,
        SET_DISABLED,
        SET_CORDONED,
        SET_PLAN,
        SET_SUBSCRIPTION_LOST,
        REPLACE_QUOTA,
        DELETE_SCOPED_WEEKLY,
        INSERT_SCOPED_WEEKLY,
        UPSERT_BURN_RATE,
        UPSERT_OUTSIDE_SPEND,
        UPSERT_QUOTA_SAMPLE,
        PRUNE_QUOTA_SERIES_AGE,
        PRUNE_QUOTA_SERIES_CAP,
        UPSERT_CONC_CAP,
        UPSERT_SESSION_AFFINITY,
        DELETE_SESSION_AFFINITY,
        UPSERT_CLIENT_USAGE_STATE,
        DELETE_CLIENT_USAGE_STATE,
        UPSERT_ADVICE_NOTICE,
        DELETE_CODEX_BUCKETS,
        INSERT_CODEX_BUCKET,
        DELETE_CODEX_MODEL_LIMITS,
        INSERT_CODEX_MODEL_LIMIT,
        REPLACE_RESTS,
        DELETE_HOLDS,
        INSERT_HOLD,
        DELETE_MODEL_DENIALS,
        INSERT_MODEL_DENIAL,
        REPLACE_CURRENT,
        INSERT_LAUNCH,
        END_LAUNCH,
        SELECT_ACCOUNTS,
        SELECT_QUOTAS,
        SELECT_SCOPED_WEEKLY,
        SELECT_BURN_RATES,
        SELECT_OUTSIDE_SPEND,
        SELECT_QUOTA_SERIES,
        SELECT_CONC_CAPS,
        SELECT_SESSION_AFFINITY,
        SELECT_CLIENT_USAGE_STATE,
        SELECT_ADVICE_NOTICES,
        SELECT_CODEX_BUCKETS,
        SELECT_CODEX_MODEL_LIMITS,
        SELECT_RESTS,
        SELECT_HOLDS,
        SELECT_MODEL_DENIALS,
        SELECT_CURRENTS,
        SELECT_OPEN_LAUNCHES,
        UPSERT_RULE,
        END_RULE,
        SELECT_ACTIVE_RULES,
        UPSERT_SESSION,
        SELECT_SESSIONS,
        INSERT_DECISION,
        INSERT_USAGE,
        SELECT_UNPRICED_USAGE,
        UPDATE_USAGE_COST,
        SELECT_DISTINCT_MODELS,
        PRUNE_DECISIONS,
        PRUNE_USAGE,
        PRUNE_ENDED_RULES,
        PRUNE_SESSIONS,
        PRUNE_ADVICE_NOTICES,
        WAL_PASSIVE_CHECKPOINT,
        WAL_TRUNCATE_CHECKPOINT,
        PRAGMAS,
    ];

    fn migrated() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            connection.execute_batch(migration).unwrap();
            let version: i64 = connection
                .query_row(READ_VERSION, [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, i64::try_from(index).unwrap() + 1);
        }
        connection
    }

    #[test]
    fn every_statement_prepares_against_the_schema() {
        let connection = migrated();
        for sql in &STATEMENTS[..STATEMENTS.len() - 1] {
            connection
                .prepare(sql)
                .unwrap_or_else(|error| panic!("{error}: {sql}"));
        }
    }

    #[test]
    fn the_pragmas_run_and_the_log_is_the_write_ahead_log() {
        let folder = tempfile::tempdir().unwrap();
        let connection = Connection::open(folder.path().join("state.db")).unwrap();
        connection.execute_batch(PRAGMAS).unwrap();
        let mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let keys: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(keys, 1);
    }
}
