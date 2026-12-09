//! Loading persisted pool state from `state.db`.
//!
//! Every row is reconstructed through `tug-domain` constructors so values that
//! violate domain invariants are rejected immediately as [`Error::Corrupt`].

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::Path;

use rusqlite::types::FromSql;
use rusqlite::{Connection, Row};
use tug_domain::{
    AccountId, AccountName, AffinitySnapshot, ApiDimensionReading, ApiRateLimit, ApiReadings,
    BurnRateSlot, CodexModelBucket, CodexModelLimit, CreditsHold, Current, Entitlement,
    ErrorReason, Health, Link, Model, ModelDenial, ModelId, NoticeState, OutsideSpendSlot, Plan,
    Provider, Quota, QuotaSample, Restored, Rule, Saved, ScopedWeekly, Seen, SessionId,
    SubscriptionLost, Text, Time, Used, Window,
};

use crate::body::Body;
use crate::codec::{self, account_id_from, require_known};
use crate::error::Error;
use crate::history::SessionEntry;
use crate::launch::{Launch, LaunchId, TokenHash};
use crate::rule_codec::{self, RawRuleRow};
use crate::schema::{
    SELECT_ACCOUNTS, SELECT_ACTIVE_RULES, SELECT_ADVICE_NOTICES, SELECT_BURN_RATES,
    SELECT_CLIENT_USAGE_STATE, SELECT_CODEX_BUCKETS, SELECT_CODEX_MODEL_LIMITS, SELECT_CONC_CAPS,
    SELECT_CREDIT_LEDGERS, SELECT_CURRENTS, SELECT_HOLDS, SELECT_MODEL_DENIALS,
    SELECT_OPEN_LAUNCHES, SELECT_OUTSIDE_SPEND, SELECT_QUOTA_SERIES, SELECT_QUOTAS, SELECT_RESTS,
    SELECT_SCOPED_WEEKLY, SELECT_SESSION_AFFINITY, SELECT_SESSIONS,
};
use crate::snapshot::StoredAccount;

/// Full database state loaded at startup before combining with credentials.
#[derive(Debug)]
pub(crate) struct LoadedState {
    pub(crate) accounts: Vec<StoredAccount>,
    pub(crate) standings: [Restored; Provider::COUNT],
    pub(crate) launches: Vec<Launch>,
    pub(crate) rules: Vec<Rule>,
    pub(crate) sessions: Vec<SessionEntry>,
    pub(crate) burn_rates: Vec<(AccountId, String, BurnRateSlot)>,
    pub(crate) outside_spend: Vec<(AccountId, String, OutsideSpendSlot)>,
    pub(crate) quota_series: Vec<(AccountId, QuotaSample)>,
    pub(crate) conc_caps: Vec<(AccountId, f64)>,
    pub(crate) session_affinity: Option<AffinitySnapshot>,
    pub(crate) advice_notices: Vec<(SessionId, NoticeState)>,
    pub(crate) client_usage: Option<Body>,
    pub(crate) credit_ledgers: Vec<(AccountId, Body)>,
}

pub(crate) fn load_state(connection: &Connection, path: &Path) -> Result<LoadedState, Error> {
    let tables = DbReader { connection, path };
    let accounts = read_accounts(&tables)?;
    let standings = read_standings(&tables)?;
    let mut launches = Vec::new();
    tables.each(SELECT_OPEN_LAUNCHES, "launches", |cells| {
        launches.push(launch(cells)?);
        Ok(())
    })?;
    let mut rules = Vec::new();
    tables.each(SELECT_ACTIVE_RULES, "rules", |cells| {
        rules.push(rule(cells)?);
        Ok(())
    })?;
    let mut sessions = Vec::new();
    tables.each(SELECT_SESSIONS, "sessions", |cells| {
        sessions.push(session(cells)?);
        Ok(())
    })?;
    let burn_rates = read_burn_rates(&tables)?;
    let outside_spend = read_outside_spend(&tables)?;
    let quota_series = read_quota_series(&tables)?;
    let conc_caps = read_conc_caps(&tables)?;
    let session_affinity = read_session_affinity(&tables)?;
    let advice_notices = read_advice_notices(&tables)?;
    let client_usage = read_client_usage(&tables)?;
    let credit_ledgers = read_credit_ledgers(&tables)?;
    Ok(LoadedState {
        accounts,
        standings,
        launches,
        rules,
        sessions,
        burn_rates,
        outside_spend,
        quota_series,
        conc_caps,
        session_affinity,
        advice_notices,
        client_usage,
        credit_ledgers,
    })
}

fn read_accounts(tables: &DbReader<'_>) -> Result<Vec<StoredAccount>, Error> {
    let mut quotas = read_quotas(tables)?;
    let mut rests = HashMap::new();
    tables.each(SELECT_RESTS, "rests", |cells| {
        rests.insert(cells.account()?, Rests::read(cells)?);
        Ok(())
    })?;
    let mut holds: HashMap<AccountId, Vec<CreditsHold>> = HashMap::new();
    tables.each(SELECT_HOLDS, "holds", |cells| {
        holds
            .entry(cells.account()?)
            .or_default()
            .push(hold(cells)?);
        Ok(())
    })?;
    let mut denials: HashMap<AccountId, Vec<ModelDenial>> = HashMap::new();
    tables.each(SELECT_MODEL_DENIALS, "model_denials", |cells| {
        denials
            .entry(cells.account()?)
            .or_default()
            .push(model_denial(cells)?);
        Ok(())
    })?;
    let mut accounts = Vec::new();
    tables.each(SELECT_ACCOUNTS, "accounts", |cells| {
        let (mut account, cordoned_at, subscription_lost) = identity(cells)?;
        let id = account.id();
        let rest = rests.remove(&id).unwrap_or_default();
        account.saved = Saved::new(
            quotas.remove(&id).unwrap_or_default(),
            rest.health,
            rest.entitlement,
            rest.billing_until,
            holds.remove(&id).unwrap_or_default(),
        )
        .with_cordoned_at(cordoned_at)
        .with_model_denials(denials.remove(&id).unwrap_or_default())
        .with_subscription_lost(subscription_lost);
        accounts.push(account);
        Ok(())
    })?;
    Ok(accounts)
}

fn read_quotas(tables: &DbReader<'_>) -> Result<HashMap<AccountId, Quota>, Error> {
    let mut quotas = HashMap::new();
    tables.each(SELECT_QUOTAS, "quotas", |cells| {
        quotas.insert(cells.account()?, quota(cells)?);
        Ok(())
    })?;
    let mut scoped: HashMap<AccountId, Vec<ScopedWeekly>> = HashMap::new();
    tables.each(SELECT_SCOPED_WEEKLY, "scoped_weekly", |cells| {
        scoped
            .entry(cells.account()?)
            .or_default()
            .push(scoped_weekly_row(cells)?);
        Ok(())
    })?;
    let mut buckets: HashMap<AccountId, Vec<CodexModelBucket>> = HashMap::new();
    tables.each(SELECT_CODEX_BUCKETS, "codex_buckets", |cells| {
        buckets
            .entry(cells.account()?)
            .or_default()
            .push(codex_bucket(cells)?);
        Ok(())
    })?;
    let mut limits: HashMap<AccountId, Vec<CodexModelLimit>> = HashMap::new();
    tables.each(SELECT_CODEX_MODEL_LIMITS, "codex_model_limits", |cells| {
        limits
            .entry(cells.account()?)
            .or_default()
            .push(codex_model_limit(cells)?);
        Ok(())
    })?;
    for (id, list) in scoped {
        let q = quotas.remove(&id).unwrap_or_default();
        quotas.insert(id, q.with_scoped_weekly(list));
    }
    for (id, list) in buckets {
        let q = quotas.remove(&id).unwrap_or_default();
        quotas.insert(id, q.with_codex_buckets(list));
    }
    for (id, list) in limits {
        let q = quotas.remove(&id).unwrap_or_default();
        quotas.insert(id, q.with_codex_model_limits(list));
    }
    Ok(quotas)
}

fn read_burn_rates(tables: &DbReader<'_>) -> Result<Vec<(AccountId, String, BurnRateSlot)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_BURN_RATES, "burn_rates", |cells| {
        let account = cells.account()?;
        let bucket: String = cells.get("bucket")?;
        let slot = BurnRateSlot {
            burn_rate: cells.get("burn_rate")?,
            last_u: cells.get("last_u")?,
            last_at: cells.maybe_time("last_at")?,
            burn_anchor_u: cells.get("burn_anchor_u")?,
            burn_anchor_at: cells.maybe_time("burn_anchor_at")?,
        };
        out.push((account, bucket, slot));
        Ok(())
    })?;
    Ok(out)
}

fn read_outside_spend(
    tables: &DbReader<'_>,
) -> Result<Vec<(AccountId, String, OutsideSpendSlot)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_OUTSIDE_SPEND, "outside_spend", |cells| {
        let account = cells.account()?;
        let bucket: String = cells.get("bucket")?;
        let idle_intervals = u32::try_from(cells.get::<i64>("idle_intervals")?)
            .map_err(|_| cells.corrupt("idle_intervals"))?;
        let intervals = u32::try_from(cells.get::<i64>("intervals")?)
            .map_err(|_| cells.corrupt("intervals"))?;
        let slot = OutsideSpendSlot {
            last_u: cells.get("last_u")?,
            peak_u: cells.get("peak_u")?,
            last_at: cells.time("last_at")?,
            resets_at: cells.maybe_time("resets_at")?,
            share: cells.get("share")?,
            idle_intervals,
            intervals,
            since: cells.time("since")?,
        };
        out.push((account, bucket, slot));
        Ok(())
    })?;
    Ok(out)
}

fn read_quota_series(tables: &DbReader<'_>) -> Result<Vec<(AccountId, QuotaSample)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_QUOTA_SERIES, "quota_series", |cells| {
        let account = cells.account()?;
        let sample = QuotaSample {
            at: cells.time("at_ms")?,
            weekly: cells.get("weekly")?,
            weekly_resets_at: cells.maybe_time("weekly_resets_at")?,
            five_hour: cells.get("five_hour")?,
            five_hour_resets_at: cells.maybe_time("five_hour_resets_at")?,
        };
        out.push((account, sample));
        Ok(())
    })?;
    Ok(out)
}

fn read_conc_caps(tables: &DbReader<'_>) -> Result<Vec<(AccountId, f64)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_CONC_CAPS, "conc_caps", |cells| {
        let account = cells.account()?;
        let cap: f64 = cells.get("cap")?;
        if !cap.is_finite() || cap <= 0.0 {
            return Err(cells.corrupt("cap"));
        }
        out.push((account, cap));
        Ok(())
    })?;
    Ok(out)
}

fn read_session_affinity(tables: &DbReader<'_>) -> Result<Option<AffinitySnapshot>, Error> {
    let mut found = None;
    tables.each(SELECT_SESSION_AFFINITY, "session_affinity", |cells| {
        let version: i64 = cells.get("body_version")?;
        let raw: String = cells.get("body")?;
        let decoded = require_known(codec::decode_affinity(version, &raw), cells.table, "body")?;
        found = Some(decoded);
        Ok(())
    })?;
    Ok(found)
}

fn read_client_usage(tables: &DbReader<'_>) -> Result<Option<Body>, Error> {
    let mut found = None;
    tables.each(SELECT_CLIENT_USAGE_STATE, "client_usage_state", |cells| {
        let version = u32::try_from(cells.get::<i64>("body_version")?)
            .map_err(|_| cells.corrupt("body_version"))?;
        let raw: String = cells.get("body")?;
        let value = serde_json::from_str(&raw).map_err(|_| cells.corrupt("body"))?;
        found = Some(Body::new(version, value));
        Ok(())
    })?;
    Ok(found)
}

fn read_credit_ledgers(tables: &DbReader<'_>) -> Result<Vec<(AccountId, Body)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_CREDIT_LEDGERS, "credit_ledgers", |cells| {
        let account = cells.account()?;
        let version = u32::try_from(cells.get::<i64>("body_version")?)
            .map_err(|_| cells.corrupt("body_version"))?;
        let raw: String = cells.get("body")?;
        let value = serde_json::from_str(&raw).map_err(|_| cells.corrupt("body"))?;
        out.push((account, Body::new(version, value)));
        Ok(())
    })?;
    Ok(out)
}

fn read_advice_notices(tables: &DbReader<'_>) -> Result<Vec<(SessionId, NoticeState)>, Error> {
    let mut out = Vec::new();
    tables.each(SELECT_ADVICE_NOTICES, "advice_notices", |cells| {
        let raw_id: String = cells.get("session_id")?;
        let session =
            SessionId::try_from(raw_id.as_str()).map_err(|_| cells.corrupt("session_id"))?;
        let out_of_band = match cells.get::<i64>("out_of_band")? {
            0 => false,
            1 => true,
            _ => return Err(cells.corrupt("out_of_band")),
        };
        let pinned_announced = cells.text("pinned_announced")?;
        out.push((
            session,
            NoticeState {
                out_of_band,
                pinned_announced,
            },
        ));
        Ok(())
    })?;
    Ok(out)
}

fn read_standings(tables: &DbReader<'_>) -> Result<[Restored; Provider::COUNT], Error> {
    let mut currents = HashMap::new();
    tables.each(SELECT_CURRENTS, "currents", |cells| {
        let (provider, kept) = current(cells)?;
        currents.insert(provider, kept);
        Ok(())
    })?;
    Ok(Provider::ALL
        .map(|provider| Restored::new(currents.get(&provider).copied().unwrap_or(Current::None))))
}

struct DbReader<'c> {
    connection: &'c Connection,
    path: &'c Path,
}

impl DbReader<'_> {
    fn each(
        &self,
        sql: &str,
        table: &'static str,
        mut read: impl FnMut(&RowReader<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let failed = |source| Error::Database {
            path: self.path.to_owned(),
            source,
        };
        let mut statement = self.connection.prepare(sql).map_err(failed)?;
        let mut rows = statement.query([]).map_err(failed)?;
        while let Some(row) = rows.next().map_err(failed)? {
            read(&RowReader { row, table })?;
        }
        Ok(())
    }
}

/// Row wrapper carrying its source table name so corrupt-column errors identify both.
struct RowReader<'r> {
    row: &'r Row<'r>,
    table: &'static str,
}

impl RowReader<'_> {
    fn corrupt(&self, column: &'static str) -> Error {
        Error::Corrupt {
            table: self.table,
            column,
        }
    }

    // Strict tables enforce column types, so a conversion failure indicates
    // external modification or corruption.
    fn get<T: FromSql>(&self, column: &'static str) -> Result<T, Error> {
        self.row.get(column).map_err(|_| self.corrupt(column))
    }

    fn time(&self, column: &'static str) -> Result<Time, Error> {
        self.get(column).map(Time::from_millis)
    }

    fn maybe_time(&self, column: &'static str) -> Result<Option<Time>, Error> {
        Ok(self.get::<Option<i64>>(column)?.map(Time::from_millis))
    }

    fn text(&self, column: &'static str) -> Result<Option<Text>, Error> {
        self.get::<Option<String>>(column)?
            .map(|raw| require_known(Text::new(&raw), self.table, column))
            .transpose()
    }

    fn count(&self, column: &'static str) -> Result<NonZeroU32, Error> {
        require_known(NonZeroU32::new(self.get(column)?), self.table, column)
    }

    fn account(&self) -> Result<AccountId, Error> {
        self.get("account").map(account_id_from)
    }
}

fn identity(
    cells: &RowReader<'_>,
) -> Result<(StoredAccount, Option<Time>, Option<SubscriptionLost>), Error> {
    let provider: String = cells.get("provider")?;
    let auth_kind: String = cells.get("auth_kind")?;
    let name: String = cells.get("name")?;
    let plan = Plan::new(
        cells.text("plan_organization_type")?,
        cells.text("plan_rate_limit_tier")?,
        cells.text("plan_seat_tier")?,
        cells.get("plan_max")?,
        cells.get("plan_pro")?,
    )
    .with_codex_plan_type(cells.text("plan_codex_type")?);
    let cordoned_at = cells.maybe_time("cordoned_at")?;
    let subscription_lost = match (
        cells.text("subscription_lost_plan")?,
        cells.maybe_time("subscription_lost_since")?,
    ) {
        (Some(plan), Some(since)) => Some(SubscriptionLost::new(plan, since)),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => return Err(cells.corrupt("subscription_lost_since")),
    };
    Ok((
        StoredAccount {
            id: account_id_from(cells.get("id")?),
            provider: require_known(codec::provider_from(&provider), cells.table, "provider")?,
            auth_kind: require_known(codec::auth_kind_from(&auth_kind), cells.table, "auth_kind")?,
            // Accept legacy account names saved under older naming rules.
            name: AccountName::on_file(&name).map_err(|_| cells.corrupt("name"))?,
            disabled: cells.get("disabled")?,
            plan,
            saved: Saved::default(),
        },
        cordoned_at,
        subscription_lost,
    ))
}

/// Decodes a quota window from its three columns, rejecting half-populated readings.
fn window(
    cells: &RowReader<'_>,
    used: &'static str,
    seen_at: &'static str,
    resets_at: &'static str,
) -> Result<Window, Error> {
    let reading = match (cells.get::<Option<f64>>(used)?, cells.maybe_time(seen_at)?) {
        (Some(value), Some(at)) => {
            let value = Used::new(value).map_err(|_| cells.corrupt(used))?;
            Some(Seen::new(value, at))
        }
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => return Err(cells.corrupt(seen_at)),
    };
    Ok(Window::new(reading, cells.maybe_time(resets_at)?))
}

fn quota(cells: &RowReader<'_>) -> Result<Quota, Error> {
    let verdict = match (
        cells.get::<Option<String>>("verdict")?,
        cells.maybe_time("verdict_at")?,
    ) {
        (Some(code), Some(at)) => {
            let verdict = require_known(codec::verdict_from(&code), cells.table, "verdict")?;
            Some(Seen::new(verdict, at))
        }
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => return Err(cells.corrupt("verdict_at")),
    };
    let five_hour = window(
        cells,
        "five_hour_used",
        "five_hour_seen_at",
        "five_hour_resets_at",
    )?;
    let spend = cells
        .get::<Option<String>>("spend_json")?
        .map(|raw| require_known(codec::decode_spend(&raw), cells.table, "spend_json"))
        .transpose()?;
    let reset_credits = cells
        .get::<Option<String>>("reset_credits_json")?
        .map(|raw| {
            require_known(
                codec::decode_reset_credits(&raw),
                cells.table,
                "reset_credits_json",
            )
        })
        .transpose()?;
    // Restore hardening: drop non-positive `(limit, remaining)` pairs while
    // keeping reset timestamps.
    let api = ApiRateLimit::from_readings(ApiReadings {
        tokens: api_dim(cells, "tokens_limit", "tokens_remaining", "api_resets_at")?,
        requests: api_dim(
            cells,
            "requests_limit",
            "requests_remaining",
            "requests_resets_at",
        )?,
        input_tokens: api_dim(
            cells,
            "input_tokens_limit",
            "input_tokens_remaining",
            "input_tokens_resets_at",
        )?,
        output_tokens: api_dim(
            cells,
            "output_tokens_limit",
            "output_tokens_remaining",
            "output_tokens_resets_at",
        )?,
    });
    Ok(Quota::default()
        .with_five_hour(five_hour)
        .with_weekly(window(
            cells,
            "weekly_used",
            "weekly_seen_at",
            "weekly_resets_at",
        )?)
        .with_sonnet(window(
            cells,
            "sonnet_used",
            "sonnet_seen_at",
            "sonnet_resets_at",
        )?)
        .with_fable(window(
            cells,
            "fable_used",
            "fable_seen_at",
            "fable_resets_at",
        )?)
        .with_verdict(verdict)
        .with_five_hour_stated(cells.get("five_hour_stated")?)
        .with_weekly_stated(cells.get("weekly_stated")?)
        .with_spend(spend)
        .with_reset_credits(reset_credits)
        .with_claude_reset_hold_until(cells.maybe_time("claude_reset_hold_until")?)
        .with_api(Some(api)))
}

fn api_dim(
    cells: &RowReader<'_>,
    limit_col: &'static str,
    remaining_col: &'static str,
    reset_col: &'static str,
) -> Result<ApiDimensionReading, Error> {
    let raw_limit: Option<i64> = cells.get(limit_col)?;
    let raw_remaining: Option<i64> = cells.get(remaining_col)?;
    let (limit, remaining) = match raw_limit {
        Some(n) if n > 0 => (Some(n.cast_unsigned()), raw_remaining),
        Some(_) => (None, None),
        None => (None, raw_remaining),
    };
    Ok(ApiDimensionReading {
        limit,
        remaining,
        resets_at: cells.maybe_time(reset_col)?,
    })
}

fn scoped_weekly_row(cells: &RowReader<'_>) -> Result<ScopedWeekly, Error> {
    let family = require_known(cells.text("family")?, cells.table, "family")?;
    let win = window(cells, "used", "seen_at", "resets_at")?;
    Ok(ScopedWeekly::new(family, win))
}

#[derive(Default)]
struct Rests {
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
}

impl Rests {
    fn read(cells: &RowReader<'_>) -> Result<Rests, Error> {
        Ok(Rests {
            health: health(cells)?,
            entitlement: entitlement(cells)?,
            billing_until: cells.maybe_time("billing_until")?,
        })
    }
}

fn health(cells: &RowReader<'_>) -> Result<Health, Error> {
    let kind: String = cells.get("health")?;
    match kind.as_str() {
        codec::HEALTH_OK => Ok(Health::Ok),
        codec::HEALTH_RESTING => Ok(Health::Resting {
            until: cells.time("resting_until")?,
            since: cells.time("resting_since")?,
        }),
        codec::HEALTH_ERROR => {
            let code: String = cells.get("error_code")?;
            let link = cells
                .get::<Option<String>>("error_link")?
                .map(|raw| Link::new(&raw).map_err(|_| cells.corrupt("error_link")))
                .transpose()?;
            Ok(Health::Error(ErrorReason::new(
                require_known(codec::error_code_from(&code), cells.table, "error_code")?,
                require_known(cells.text("error_detail")?, cells.table, "error_detail")?,
                cells.time("error_since")?,
                link,
            )))
        }
        _ => Err(cells.corrupt("health")),
    }
}

fn entitlement(cells: &RowReader<'_>) -> Result<Option<Entitlement>, Error> {
    let Some(since) = cells.maybe_time("entitlement_since")? else {
        return Ok(None);
    };
    Ok(Some(Entitlement::new(
        cells.maybe_time("entitlement_until")?,
        cells.text("entitlement_detail")?,
        since,
        cells.count("entitlement_count")?,
    )))
}

fn hold(cells: &RowReader<'_>) -> Result<CreditsHold, Error> {
    let family: String = cells.get("family")?;
    let model: String = cells.get("model")?;
    let reason: String = cells.get("reason")?;
    let model = Model::new(
        require_known(ModelId::new(&model), cells.table, "model")?,
        require_known(codec::family_from(&family), cells.table, "family")?,
    );
    Ok(CreditsHold::new(
        &model,
        require_known(codec::credits_reason_from(&reason), cells.table, "reason")?,
        cells.text("detail")?,
        cells.time("since")?,
        cells.count("count")?,
        cells.maybe_time("until")?,
        cells.get::<i64>("recheck_order")?.cast_unsigned(),
    ))
}

fn codex_bucket(cells: &RowReader<'_>) -> Result<CodexModelBucket, Error> {
    let slug = require_known(cells.text("slug")?, cells.table, "slug")?;
    let name = require_known(cells.text("name")?, cells.table, "name")?;
    let used = Used::new(cells.get("used")?).map_err(|_| cells.corrupt("used"))?;
    Ok(CodexModelBucket::new(
        slug,
        name,
        used,
        cells.maybe_time("resets_at")?,
        cells.time("seen_at")?,
    ))
}

fn codex_model_limit(cells: &RowReader<'_>) -> Result<CodexModelLimit, Error> {
    let model = require_known(cells.text("model")?, cells.table, "model")?;
    let limit = require_known(cells.text("limit_name")?, cells.table, "limit_name")?;
    Ok(CodexModelLimit::new(model, limit))
}

fn model_denial(cells: &RowReader<'_>) -> Result<ModelDenial, Error> {
    let raw_model: String = cells.get("model")?;
    let model = require_known(ModelId::new(&raw_model), cells.table, "model")?;
    Ok(ModelDenial::new(
        model,
        cells.maybe_time("until")?,
        cells.text("detail")?,
        cells.time("since")?,
        cells.count("count")?,
    ))
}

fn current(cells: &RowReader<'_>) -> Result<(Provider, Current), Error> {
    let provider: String = cells.get("provider")?;
    let provider = require_known(codec::provider_from(&provider), cells.table, "provider")?;
    let account = cells.get::<Option<i64>>("account")?.map(account_id_from);
    let current = match (account, cells.get::<bool>("chosen")?) {
        (None, false) => Current::None,
        (Some(id), false) => Current::Auto(id),
        (Some(id), true) => Current::Chosen(id),
        (None, true) => return Err(cells.corrupt("chosen")),
    };
    Ok((provider, current))
}

fn launch(cells: &RowReader<'_>) -> Result<Launch, Error> {
    let hash: Vec<u8> = cells.get("token_hash")?;
    let body: String = cells.get("body")?;
    let value = serde_json::from_str(&body).map_err(|_| cells.corrupt("body"))?;
    Ok(Launch::new(
        LaunchId::from(cells.get::<i64>("id")?.cast_unsigned()),
        require_known(TokenHash::from_bytes(&hash), cells.table, "token_hash")?,
        cells.time("started_at")?,
        Body::new(cells.get("body_version")?, value),
    ))
}

fn rule(cells: &RowReader<'_>) -> Result<Rule, Error> {
    let id: String = cells.get("id")?;
    let scope_kind: String = cells.get("scope_kind")?;
    let scope_key: String = cells.get("scope_key")?;
    let body_version: i64 = cells.get("body_version")?;
    let body: String = cells.get("body")?;
    rule_codec::decode_rule(RawRuleRow {
        id: &id,
        scope_kind: &scope_kind,
        scope_key: &scope_key,
        body_version,
        body: &body,
        created_at: cells.time("created_at")?,
        last_seen_at: cells.time("last_seen_at")?,
        ends_at: cells.maybe_time("ends_at")?,
    })
}

fn session(cells: &RowReader<'_>) -> Result<SessionEntry, Error> {
    let raw_id: String = cells.get("id")?;
    let id = SessionId::try_from(raw_id.as_str()).map_err(|_| cells.corrupt("id"))?;
    let client: String = cells.get("client")?;
    let launch_id = cells
        .get::<Option<String>>("launch_id")?
        .map(|raw| {
            raw.parse::<u64>()
                .map(LaunchId::from)
                .map_err(|_| cells.corrupt("launch_id"))
        })
        .transpose()?;
    let pid = cells
        .get::<Option<i64>>("pid")?
        .map(|n| u32::try_from(n).map_err(|_| cells.corrupt("pid")))
        .transpose()?;
    Ok(SessionEntry {
        id,
        client,
        launch_id,
        folder: cells.text("folder")?,
        pid,
        pid_started_at: cells.maybe_time("pid_started_at")?,
        title: cells.text("title")?,
        first_seen_at: cells.time("first_seen_at")?,
        last_seen_at: cells.time("last_seen_at")?,
    })
}
