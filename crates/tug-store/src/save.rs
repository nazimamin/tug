//! Persisting domain records and batched history rows inside a SQLite transaction.
//!
//! See the module documentation in `schema.rs` for the full record-to-row mapping.

use std::collections::HashSet;

use rusqlite::{Transaction, params};
use tug_domain::{
    AccountId, AffinitySnapshot, BurnRateSlot, CodexModelBucket, CodexModelLimit, CreditsHold,
    Current, Entitlement, Health, ModelDenial, NewAccount, NoticeState, OutsideSpendSlot, Plan,
    Provider, Quota, QuotaSample, Record, Rule, RuleEndReason, RuleId, SERIES_MAX_SAMPLES,
    ScopedWeekly, SessionId, SubscriptionLost, Time, Window,
};

use crate::body::Body;
use crate::codec::{self, AFFINITY_BODY_VERSION, account_id};
use crate::history::{
    DecisionEntry, MAX_DISTINCT_MODELS, OTHER_MODEL_LABEL, PruneCutoff, SessionEntry,
    UNKNOWN_MODEL_LABEL, UsageEntry, normalize_label,
};
use crate::rule_codec;
use crate::schema::{
    DELETE_ACCOUNT, DELETE_CLIENT_USAGE_STATE, DELETE_CODEX_BUCKETS, DELETE_CODEX_MODEL_LIMITS,
    DELETE_CREDIT_LEDGER, DELETE_HOLDS, DELETE_MODEL_DENIALS, DELETE_SCOPED_WEEKLY,
    DELETE_SESSION_AFFINITY, END_RULE, INSERT_ACCOUNT, INSERT_CODEX_BUCKET,
    INSERT_CODEX_MODEL_LIMIT, INSERT_DECISION, INSERT_HOLD, INSERT_MODEL_DENIAL,
    INSERT_SCOPED_WEEKLY, INSERT_USAGE, PRUNE_ADVICE_NOTICES, PRUNE_DECISIONS, PRUNE_ENDED_RULES,
    PRUNE_QUOTA_SERIES_AGE, PRUNE_QUOTA_SERIES_CAP, PRUNE_SESSIONS, PRUNE_USAGE, RENAME_ACCOUNT,
    REPLACE_CURRENT, REPLACE_QUOTA, REPLACE_RESTS, SET_CORDONED, SET_DISABLED, SET_PLAN,
    SET_SUBSCRIPTION_LOST, UPSERT_ADVICE_NOTICE, UPSERT_BURN_RATE, UPSERT_CLIENT_USAGE_STATE,
    UPSERT_CONC_CAP, UPSERT_CREDIT_LEDGER, UPSERT_OUTSIDE_SPEND, UPSERT_QUOTA_SAMPLE, UPSERT_RULE,
    UPSERT_SESSION, UPSERT_SESSION_AFFINITY,
};

/// Writes `record` inside `tx`.
pub(crate) fn record(tx: &Transaction<'_>, record: &Record) -> rusqlite::Result<()> {
    match record {
        Record::Added(new) => added(tx, new),
        Record::Removed(account) => execute(tx, DELETE_ACCOUNT, params![account_id(*account)]),
        Record::Renamed { account, name } => execute(
            tx,
            RENAME_ACCOUNT,
            params![account_id(*account), name.as_str()],
        ),
        Record::Disabled { account, disabled } => {
            execute(tx, SET_DISABLED, params![account_id(*account), disabled])
        }
        Record::Cordoned { account, since } => execute(
            tx,
            SET_CORDONED,
            params![account_id(*account), since.map(Time::as_millis)],
        ),
        Record::Plan { account, plan } => self::plan(tx, *account, plan),
        Record::SubscriptionLost { account, lost } => {
            subscription_lost(tx, *account, lost.as_ref())
        }
        Record::Quota { account, quota } => self::quota(tx, *account, quota),
        Record::Rests {
            account,
            health,
            entitlement,
            billing_until,
            credits,
            model_denials,
        } => {
            rests(tx, *account, health, entitlement.as_ref(), *billing_until)?;
            holds(tx, *account, credits)?;
            self::model_denials(tx, *account, model_denials)
        }
        Record::Current { provider, current } => self::current(tx, *provider, *current),
        Record::RuleSaved(rule) => save_rule(tx, rule),
        Record::RuleRemoved {
            id,
            ended_at,
            reason,
        } => end_rule(tx, id, *ended_at, *reason),
    }
}

fn save_rule(tx: &Transaction<'_>, rule: &Rule) -> rusqlite::Result<()> {
    let encoded = rule_codec::encode_rule(rule)?;
    execute(
        tx,
        UPSERT_RULE,
        params![
            rule.id.as_str(),
            encoded.scope_kind,
            encoded.scope_key,
            encoded.body_version,
            encoded.body,
            rule.created_at.as_millis(),
            rule.last_seen_at.as_millis(),
            encoded.ends_at,
        ],
    )
}

fn end_rule(
    tx: &Transaction<'_>,
    id: &RuleId,
    ended_at: Time,
    reason: RuleEndReason,
) -> rusqlite::Result<()> {
    execute(
        tx,
        END_RULE,
        params![
            id.as_str(),
            ended_at.as_millis(),
            rule_codec::end_reason(reason),
        ],
    )
}

pub(crate) fn session(tx: &Transaction<'_>, entry: &SessionEntry) -> rusqlite::Result<()> {
    let client = normalize_label(&entry.client);
    execute(
        tx,
        UPSERT_SESSION,
        params![
            entry.id.as_str(),
            if client.is_empty() {
                "unknown"
            } else {
                &client
            },
            entry.launch_id.map(|id| u64::from(id).to_string()),
            entry.folder.as_ref().map(tug_domain::Text::as_str),
            entry.pid.map(i64::from),
            entry.pid_started_at.map(Time::as_millis),
            entry.title.as_ref().map(tug_domain::Text::as_str),
            entry.first_seen_at.as_millis(),
            entry.last_seen_at.as_millis(),
        ],
    )
}

pub(crate) fn decision(tx: &Transaction<'_>, entry: &DecisionEntry) -> rusqlite::Result<()> {
    let passed_over_json = serde_json::to_string(&entry.passed_over)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    let rule_ids: Vec<&str> = entry.rule_ids.iter().map(RuleId::as_str).collect();
    let rule_ids_json = serde_json::to_string(&rule_ids)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    let model = entry.model.as_deref().map(normalize_label);
    let advisor_model = entry.advisor_model.as_deref().map(normalize_label);
    execute(
        tx,
        INSERT_DECISION,
        params![
            entry.ts.as_millis(),
            entry.request_id.as_deref(),
            entry.session_id.as_ref().map(tug_domain::SessionId::as_str),
            entry.launch_id.map(|id| u64::from(id).to_string()),
            codec::provider(entry.provider),
            model.as_deref(),
            advisor_model.as_deref(),
            rule_codec::role(entry.role),
            entry.account_id.map(|id| u64::from(id).to_string()),
            entry.outcome_kind.as_str(),
            entry.how.as_deref(),
            entry.reason.as_deref(),
            i64::from(entry.moved),
            entry.from_account_id.map(|id| u64::from(id).to_string()),
            passed_over_json,
            rule_ids_json,
        ],
    )
}

pub(crate) fn usage(
    tx: &Transaction<'_>,
    entry: &UsageEntry,
    distinct_models: &mut HashSet<String>,
) -> rusqlite::Result<()> {
    let client = normalize_label(&entry.client);
    let raw_model = normalize_label(&entry.model);
    let model = if raw_model.is_empty() {
        UNKNOWN_MODEL_LABEL.to_owned()
    } else if distinct_models.contains(&raw_model) {
        raw_model
    } else if distinct_models.len() < MAX_DISTINCT_MODELS {
        distinct_models.insert(raw_model.clone());
        raw_model
    } else {
        OTHER_MODEL_LABEL.to_owned()
    };
    let effort = entry
        .effort
        .as_deref()
        .map(normalize_label)
        .filter(|s| !s.is_empty());
    let client_key = entry
        .client_key
        .as_deref()
        .map(normalize_label)
        .filter(|s| !s.is_empty());
    execute(
        tx,
        INSERT_USAGE,
        params![
            entry.ts.as_millis(),
            entry.request_id.as_deref(),
            entry.session_id.as_ref().map(tug_domain::SessionId::as_str),
            entry.account_id.map(|id| u64::from(id).to_string()),
            codec::provider(entry.provider),
            if client.is_empty() {
                "unknown"
            } else {
                &client
            },
            model,
            effort.as_deref(),
            i64::from(entry.status),
            clamp_i64(entry.input_tokens),
            clamp_i64(entry.output_tokens),
            clamp_i64(entry.cache_read_tokens),
            clamp_i64(entry.cache_write_tokens),
            clamp_i64(entry.tokens),
            entry.cost_micro.map(clamp_i64),
            client_key.as_deref(),
            i64::from(entry.capped),
        ],
    )
}

pub(crate) fn client_usage(tx: &Transaction<'_>, body: Option<&Body>) -> rusqlite::Result<()> {
    match body {
        Some(body) => execute(
            tx,
            UPSERT_CLIENT_USAGE_STATE,
            params![i64::from(body.version()), body.value().to_string()],
        ),
        None => execute(tx, DELETE_CLIENT_USAGE_STATE, params![]),
    }
}

pub(crate) fn credit_ledger(
    tx: &Transaction<'_>,
    account: AccountId,
    body: Option<&Body>,
) -> rusqlite::Result<()> {
    match body {
        Some(body) => execute(
            tx,
            UPSERT_CREDIT_LEDGER,
            params![
                account_id(account),
                i64::from(body.version()),
                body.value().to_string(),
            ],
        ),
        None => execute(tx, DELETE_CREDIT_LEDGER, params![account_id(account)]),
    }
}

fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

pub(crate) fn prune(tx: &Transaction<'_>, cutoff: PruneCutoff) -> rusqlite::Result<()> {
    execute(
        tx,
        PRUNE_DECISIONS,
        params![cutoff.decisions_before.as_millis()],
    )?;
    execute(tx, PRUNE_USAGE, params![cutoff.usage_before.as_millis()])?;
    execute(
        tx,
        PRUNE_ENDED_RULES,
        params![cutoff.ended_rules_before.as_millis()],
    )?;
    execute(
        tx,
        PRUNE_SESSIONS,
        params![cutoff.sessions_before.as_millis()],
    )?;
    execute(
        tx,
        PRUNE_ADVICE_NOTICES,
        params![cutoff.sessions_before.as_millis()],
    )
}

pub(crate) fn advice_notice(
    tx: &Transaction<'_>,
    session: &SessionId,
    state: &NoticeState,
    now: Time,
) -> rusqlite::Result<()> {
    execute(
        tx,
        UPSERT_ADVICE_NOTICE,
        params![
            session.as_str(),
            i64::from(state.out_of_band),
            state
                .pinned_announced
                .as_ref()
                .map(tug_domain::Text::as_str),
            now.as_millis(),
        ],
    )
}

fn execute(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<()> {
    tx.execute(sql, params).map(|_| ())
}

fn added(tx: &Transaction<'_>, new: &NewAccount) -> rusqlite::Result<()> {
    let plan = new.plan();
    execute(
        tx,
        INSERT_ACCOUNT,
        params![
            account_id(new.id()),
            codec::provider(new.provider()),
            codec::auth_kind(new.auth_kind()),
            new.name().as_str(),
            plan.organization_type().map(|text| text.as_str()),
            plan.rate_limit_tier().map(|text| text.as_str()),
            plan.seat_tier().map(|text| text.as_str()),
            plan.max(),
            plan.pro(),
            plan.codex_plan_type().map(|text| text.as_str()),
        ],
    )
}

fn plan(tx: &Transaction<'_>, account: AccountId, plan: &Plan) -> rusqlite::Result<()> {
    execute(
        tx,
        SET_PLAN,
        params![
            account_id(account),
            plan.organization_type().map(|text| text.as_str()),
            plan.rate_limit_tier().map(|text| text.as_str()),
            plan.seat_tier().map(|text| text.as_str()),
            plan.max(),
            plan.pro(),
            plan.codex_plan_type().map(|text| text.as_str()),
        ],
    )
}

fn subscription_lost(
    tx: &Transaction<'_>,
    account: AccountId,
    lost: Option<&SubscriptionLost>,
) -> rusqlite::Result<()> {
    execute(
        tx,
        SET_SUBSCRIPTION_LOST,
        params![
            account_id(account),
            lost.map(|l| l.plan().as_str()),
            lost.map(|l| l.since().as_millis()),
        ],
    )
}

/// A window as three columns: the reading, when it was stated, and the
/// reset.
fn window(window: &Window) -> (Option<f64>, Option<i64>, Option<i64>) {
    let reading = window.reading();
    (
        reading.map(|seen| seen.value().value()),
        reading.map(|seen| seen.at().as_millis()),
        window.resets_at().map(Time::as_millis),
    )
}

fn quota(tx: &Transaction<'_>, account: AccountId, quota: &Quota) -> rusqlite::Result<()> {
    let (five_used, five_at, five_resets) = window(quota.five_hour());
    let (weekly_used, weekly_at, weekly_resets) = window(quota.weekly());
    let (sonnet_used, sonnet_at, sonnet_resets) = window(quota.sonnet());
    let (fable_used, fable_at, fable_resets) = window(quota.fable());
    let verdict = quota.verdict();
    let spend_json = quota.spend().map(codec::encode_spend).transpose()?;
    let reset_credits_json = quota
        .reset_credits()
        .map(codec::encode_reset_credits)
        .transpose()?;
    let api = quota.api();
    execute(
        tx,
        REPLACE_QUOTA,
        params![
            account_id(account),
            five_used,
            five_at,
            five_resets,
            weekly_used,
            weekly_at,
            weekly_resets,
            sonnet_used,
            sonnet_at,
            sonnet_resets,
            fable_used,
            fable_at,
            fable_resets,
            verdict.map(|seen| codec::verdict(seen.value())),
            verdict.map(|seen| seen.at().as_millis()),
            quota.five_hour_stated(),
            quota.weekly_stated(),
            spend_json,
            reset_credits_json,
            quota.claude_reset_hold_until().map(Time::as_millis),
            api.and_then(|a| a.tokens_limit()).map(clamp_i64),
            api.and_then(|a| a.tokens_remaining()),
            api.and_then(|a| a.requests_limit()).map(clamp_i64),
            api.and_then(|a| a.requests_remaining()),
            api.and_then(|a| a.tokens_resets_at()).map(Time::as_millis),
            api.and_then(|a| a.input_tokens_limit()).map(clamp_i64),
            api.and_then(|a| a.input_tokens_remaining()),
            api.and_then(|a| a.output_tokens_limit()).map(clamp_i64),
            api.and_then(|a| a.output_tokens_remaining()),
            api.and_then(|a| a.requests_resets_at())
                .map(Time::as_millis),
            api.and_then(|a| a.input_tokens_resets_at())
                .map(Time::as_millis),
            api.and_then(|a| a.output_tokens_resets_at())
                .map(Time::as_millis),
        ],
    )?;
    scoped_weekly(tx, account, quota.scoped_weekly())?;
    codex_buckets(tx, account, quota.codex_buckets())?;
    codex_model_limits(tx, account, quota.codex_model_limits())
}

fn scoped_weekly(
    tx: &Transaction<'_>,
    account: AccountId,
    entries: &[ScopedWeekly],
) -> rusqlite::Result<()> {
    execute(tx, DELETE_SCOPED_WEEKLY, params![account_id(account)])?;
    for (place, entry) in (0_i64..).zip(entries) {
        let (used, seen_at, resets_at) = window(entry.window());
        execute(
            tx,
            INSERT_SCOPED_WEEKLY,
            params![
                account_id(account),
                place,
                entry.family().as_str(),
                used,
                seen_at,
                resets_at,
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn burn_rate(
    tx: &Transaction<'_>,
    account: AccountId,
    bucket: &str,
    slot: BurnRateSlot,
) -> rusqlite::Result<()> {
    execute(
        tx,
        UPSERT_BURN_RATE,
        params![
            account_id(account),
            bucket,
            slot.burn_rate,
            slot.last_u,
            slot.last_at.map(Time::as_millis),
            slot.burn_anchor_u,
            slot.burn_anchor_at.map(Time::as_millis),
        ],
    )
}

pub(crate) fn outside_spend(
    tx: &Transaction<'_>,
    account: AccountId,
    bucket: &str,
    slot: OutsideSpendSlot,
) -> rusqlite::Result<()> {
    execute(
        tx,
        UPSERT_OUTSIDE_SPEND,
        params![
            account_id(account),
            bucket,
            slot.last_u,
            slot.peak_u,
            slot.last_at.as_millis(),
            slot.resets_at.map(Time::as_millis),
            slot.share,
            i64::from(slot.idle_intervals),
            i64::from(slot.intervals),
            slot.since.as_millis(),
        ],
    )
}

pub(crate) fn quota_sample(
    tx: &Transaction<'_>,
    account: AccountId,
    sample: QuotaSample,
) -> rusqlite::Result<()> {
    execute(
        tx,
        UPSERT_QUOTA_SAMPLE,
        params![
            account_id(account),
            sample.at.as_millis(),
            sample.weekly,
            sample.weekly_resets_at.map(Time::as_millis),
            sample.five_hour,
            sample.five_hour_resets_at.map(Time::as_millis),
        ],
    )
}

pub(crate) fn prune_series(
    tx: &Transaction<'_>,
    min_at: Time,
    max_at: Time,
) -> rusqlite::Result<()> {
    execute(
        tx,
        PRUNE_QUOTA_SERIES_AGE,
        params![min_at.as_millis(), max_at.as_millis()],
    )?;
    execute(
        tx,
        PRUNE_QUOTA_SERIES_CAP,
        params![i64::try_from(SERIES_MAX_SAMPLES).unwrap_or(800)],
    )
}

pub(crate) fn conc_cap(tx: &Transaction<'_>, account: AccountId, cap: f64) -> rusqlite::Result<()> {
    execute(tx, UPSERT_CONC_CAP, params![account_id(account), cap])
}

pub(crate) fn session_affinity(
    tx: &Transaction<'_>,
    snapshot: Option<&AffinitySnapshot>,
) -> rusqlite::Result<()> {
    match snapshot {
        Some(snap) => {
            let body = codec::encode_affinity(snap)?;
            execute(
                tx,
                UPSERT_SESSION_AFFINITY,
                params![AFFINITY_BODY_VERSION, body],
            )
        }
        None => execute(tx, DELETE_SESSION_AFFINITY, params![]),
    }
}

fn codex_buckets(
    tx: &Transaction<'_>,
    account: AccountId,
    buckets: &[CodexModelBucket],
) -> rusqlite::Result<()> {
    execute(tx, DELETE_CODEX_BUCKETS, params![account_id(account)])?;
    for (place, bucket) in (0_i64..).zip(buckets) {
        execute(
            tx,
            INSERT_CODEX_BUCKET,
            params![
                account_id(account),
                place,
                bucket.slug().as_str(),
                bucket.name().as_str(),
                bucket.used().value(),
                bucket.resets_at().map(Time::as_millis),
                bucket.seen_at().as_millis(),
            ],
        )?;
    }
    Ok(())
}

fn codex_model_limits(
    tx: &Transaction<'_>,
    account: AccountId,
    limits: &[CodexModelLimit],
) -> rusqlite::Result<()> {
    execute(tx, DELETE_CODEX_MODEL_LIMITS, params![account_id(account)])?;
    for (place, entry) in (0_i64..).zip(limits) {
        execute(
            tx,
            INSERT_CODEX_MODEL_LIMIT,
            params![
                account_id(account),
                place,
                entry.model().as_str(),
                entry.limit().as_str(),
            ],
        )?;
    }
    Ok(())
}

fn rests(
    tx: &Transaction<'_>,
    account: AccountId,
    health: &Health,
    entitlement: Option<&Entitlement>,
    billing_until: Option<Time>,
) -> rusqlite::Result<()> {
    let (kind, resting, error) = match health {
        Health::Ok => (codec::HEALTH_OK, None, None),
        Health::Resting { until, since } => (codec::HEALTH_RESTING, Some((*until, *since)), None),
        Health::Error(reason) => (codec::HEALTH_ERROR, None, Some(reason)),
    };
    execute(
        tx,
        REPLACE_RESTS,
        params![
            account_id(account),
            kind,
            resting.map(|(until, _)| until.as_millis()),
            resting.map(|(_, since)| since.as_millis()),
            error.map(|reason| codec::error_code(reason.code())),
            error.map(|reason| reason.detail().as_str()),
            error.map(|reason| reason.since().as_millis()),
            error
                .and_then(|reason| reason.link())
                .map(|link| link.as_str()),
            entitlement
                .and_then(Entitlement::until)
                .map(Time::as_millis),
            entitlement
                .and_then(Entitlement::detail)
                .map(|text| text.as_str()),
            entitlement.map(|denied| denied.since().as_millis()),
            entitlement.map(Entitlement::count),
            billing_until.map(Time::as_millis),
        ],
    )
}

/// The account's holds, replacing the ones it had, in their order: the
/// domain keeps the first of two holds under one key, and finds the oldest
/// by its place on a tie.
fn holds(
    tx: &Transaction<'_>,
    account: AccountId,
    credits: &[CreditsHold],
) -> rusqlite::Result<()> {
    execute(tx, DELETE_HOLDS, params![account_id(account)])?;
    for (place, hold) in (0_i64..).zip(credits) {
        execute(
            tx,
            INSERT_HOLD,
            params![
                account_id(account),
                place,
                codec::family(hold.key().family()),
                hold.model().as_str(),
                codec::credits_reason(hold.reason()),
                hold.detail().map(|text| text.as_str()),
                hold.since().as_millis(),
                hold.count(),
                hold.until().map(Time::as_millis),
                hold.order().cast_signed(),
            ],
        )?;
    }
    Ok(())
}

fn model_denials(
    tx: &Transaction<'_>,
    account: AccountId,
    denials: &[ModelDenial],
) -> rusqlite::Result<()> {
    execute(tx, DELETE_MODEL_DENIALS, params![account_id(account)])?;
    for (place, denial) in (0_i64..).zip(denials) {
        execute(
            tx,
            INSERT_MODEL_DENIAL,
            params![
                account_id(account),
                place,
                denial.model().as_str(),
                denial.until().map(Time::as_millis),
                denial.detail().map(|text| text.as_str()),
                denial.since().as_millis(),
                denial.count(),
            ],
        )?;
    }
    Ok(())
}

fn current(tx: &Transaction<'_>, provider: Provider, current: Current) -> rusqlite::Result<()> {
    let (account, chosen) = match current {
        Current::None => (None, false),
        Current::Auto(id) => (Some(account_id(id)), false),
        Current::Chosen(id) => (Some(account_id(id)), true),
    };
    execute(
        tx,
        REPLACE_CURRENT,
        params![codec::provider(provider), account, chosen],
    )
}
