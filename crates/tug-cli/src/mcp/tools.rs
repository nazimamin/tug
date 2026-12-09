//! Tool handlers for `tug mcp`, calling the running Tug server solely through
//! `tug-client`.

use serde_json::{Map, Value, json};
use tug_client::Client;
use tug_domain::{RuleName, Time};
use tug_protocol::{
    AccountChoiceKind, ClearModelHoldRequest, ClientMode, DistributionMode, ModelChoiceKind,
    NewRule, OnUnavailable, Place, ReserveOthers, RuleAccountsSpec, RuleColor, RuleEndSpec,
    RuleModelSpec, RuleReservationSpec, RuleScopeSpec, RuleWhenSpec, Secret, SetAccountRouting,
    SettingsEdit, ThresholdKey, UnpinRequest, UnreserveRequest, UsageGroupBy, UsageWindow,
    WarmupScheduleMode, WarmupScheduleSpec,
};

use crate::account;
use crate::execute::Context;
use crate::exit::Error;
use crate::session_ref;
use crate::settings;

pub(super) async fn execute(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, String> {
    dispatch(name, args, client, context)
        .await
        .map_err(|ToolErr(msg)| msg)
}

async fn dispatch(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    if let Some(res) = execute_read(name, args, client).await {
        return res;
    }
    if let Some(res) = execute_server_ops(name, args, client).await {
        return res;
    }
    if let Some(res) = execute_account(name, args, client).await {
        return res;
    }
    if let Some(res) = execute_settings(name, args, client, context).await {
        return res;
    }
    if let Some(res) = execute_session_rule(name, args, client, context).await {
        return res;
    }
    Err(format!("Unknown tool: {name}").into())
}

async fn execute_read(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
) -> Option<Result<Value, ToolErr>> {
    match name {
        "get_status" => Some(get_status(client).await),
        "get_quota" => Some(get_quota(client).await),
        "get_settings" => Some(get_settings(client).await),
        "list_sessions" => Some(list_sessions(args, client).await),
        "list_rules" => Some(list_rules(client).await),
        "get_usage" => Some(get_usage(args, client).await),
        _ => None,
    }
}

async fn execute_server_ops(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
) -> Option<Result<Value, ToolErr>> {
    match name {
        "switch_account" => Some(switch_account(args, client).await),
        "reload_config" => Some(reload_config(client).await),
        "probe_quota" => Some(probe_quota(client).await),
        _ => None,
    }
}

async fn execute_account(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
) -> Option<Result<Value, ToolErr>> {
    match name {
        "set_account_enabled" => Some(set_account_enabled(args, client).await),
        "set_account_cordoned" => Some(set_account_cordoned(args, client).await),
        "release_account_pins" => Some(release_account_pins(args, client).await),
        "set_account_priority" => Some(set_account_priority(args, client).await),
        "set_account_routing" => Some(set_account_routing(args, client).await),
        "remove_account" => Some(remove_account(args, client).await),
        _ => None,
    }
}

async fn execute_settings(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Option<Result<Value, ToolErr>> {
    match name {
        "set_threshold" => Some(set_threshold(args, client).await),
        "set_distribution" => Some(set_distribution(args, client).await),
        "set_probe_interval" => Some(set_probe_interval(args, client).await),
        "set_warmup" => Some(set_warmup(args, client, context).await),
        "set_route" => Some(set_route(args, client).await),
        "remove_route" => Some(remove_route(args, client).await),
        "set_blocked_models" => Some(set_blocked_models(args, client).await),
        "set_client_mode" => Some(set_client_mode(args, client).await),
        _ => None,
    }
}

async fn execute_session_rule(
    name: &str,
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Option<Result<Value, ToolErr>> {
    match name {
        "pin_session" => Some(pin_session(args, client, context).await),
        "unpin_session" => Some(unpin_session(args, client, context).await),
        "reserve_account" => Some(reserve_account(args, client, context).await),
        "unreserve_account" => Some(unreserve_account(args, client, context).await),
        "hold_model" => Some(hold_model(args, client, context).await),
        _ => None,
    }
}

struct ToolErr(String);

impl From<Error> for ToolErr {
    fn from(error: Error) -> Self {
        Self(err_text(error))
    }
}

impl From<tug_client::Error> for ToolErr {
    fn from(error: tug_client::Error) -> Self {
        Self(err_text(error.into()))
    }
}

impl From<serde_json::Error> for ToolErr {
    fn from(error: serde_json::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<String> for ToolErr {
    fn from(msg: String) -> Self {
        Self(msg)
    }
}

impl From<&str> for ToolErr {
    fn from(msg: &str) -> Self {
        Self(msg.to_owned())
    }
}

fn ok_json(value: impl serde::Serialize) -> Result<Value, ToolErr> {
    Ok(serde_json::to_value(value)?)
}

fn err_text(error: Error) -> String {
    error
        .lines()
        .into_iter()
        .map(|l| l.render(false))
        .collect::<Vec<_>>()
        .join(" ")
}

fn str_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn bool_arg(args: &Map<String, Value>, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn str_array_arg(args: &Map<String, Value>, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

async fn get_status(client: &Client) -> Result<Value, ToolErr> {
    let server = client.server().await?;
    let accounts = client.accounts().await?;
    let acct_rows: Vec<Value> = accounts
        .accounts
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "name": a.name,
                "provider": a.provider,
                "auth_kind": a.auth_kind,
                "priority": a.priority,
                "disabled": a.disabled,
                "current": a.current,
                "cordoned": a.cordoned_at.is_some(),
                "cordon_remaining": a.cordon_remaining,
                "state": a.state,
                "cannot_serve": a.cannot_serve,
                "routing": a.routing,
                "routing_failed_until": a.routing_failed_until,
                "quota": a.quota,
            })
        })
        .collect();
    Ok(json!({
        "server": {
            "version": server.version,
            "proxy": server.proxy.address.to_string(),
            "drain": server.drain,
            "starved_max": server.starved_max,
            "counts": server.counts,
        },
        "current": server.current,
        "sessions": {
            "known": server.sessions.known,
            "active": server.sessions.active,
            "draining": server.draining_count,
            "mode": server.distribute_mode,
        },
        "accounts": acct_rows,
        "probe": server.probe,
        "warmup": server.warmup,
    }))
}

async fn get_quota(client: &Client) -> Result<Value, ToolErr> {
    ok_json(client.quota().await?)
}

async fn get_settings(client: &Client) -> Result<Value, ToolErr> {
    let s = client.settings().await?;
    let rules = client.rules().await?;
    let routes: Vec<&tug_protocol::Rule> = rules
        .rules
        .iter()
        .filter(|r| matches!(r.scope, tug_protocol::RuleScope::Standing { .. }))
        .collect();
    Ok(json!({
        "switch_threshold": s.pool.switch_threshold,
        "distribute_sessions": s.pool.distribute_sessions,
        "quota_probe_seconds": s.pool.quota_probe_seconds,
        "warmup_seconds": s.pool.warmup_seconds,
        "warmup_schedule": s.pool.warmup_schedule,
        "default_client_mode": s.proxy.as_ref().map(|p| p.default_client_mode),
        "standing_rules": routes,
    }))
}

async fn list_sessions(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let filter_id = match str_arg(args, "account") {
        Some(query) => Some(account::find(client, query, str_arg(args, "org")).await?.id),
        None => None,
    };
    ok_json(client.sessions(filter_id).await?)
}

async fn list_rules(client: &Client) -> Result<Value, ToolErr> {
    let rules = client.rules().await?;
    let reservations = client.reservations().await?;
    Ok(json!({
        "rules": rules.rules,
        "reservations": reservations.reservations,
    }))
}

async fn get_usage(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let by = match str_arg(args, "by").unwrap_or("session") {
        "account" => UsageGroupBy::Account,
        "model" => UsageGroupBy::Model,
        "client" => UsageGroupBy::Client,
        _ => UsageGroupBy::Session,
    };
    let window = match str_arg(args, "window").unwrap_or("7d") {
        "5h" => UsageWindow::FiveHour,
        "30d" => UsageWindow::ThirtyDay,
        "all" => UsageWindow::All,
        _ => UsageWindow::SevenDay,
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0);
    ok_json(client.usage(by, window, None, limit).await?)
}

async fn switch_account(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    ok_json(client.switch_account(acct.id).await?)
}

async fn reload_config(client: &Client) -> Result<Value, ToolErr> {
    let s = client.reload().await?;
    Ok(json!({
        "ok": true,
        "restart_needed": s.file.restart_needed,
    }))
}

async fn probe_quota(client: &Client) -> Result<Value, ToolErr> {
    ok_json(client.probe().await?)
}

async fn set_account_enabled(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    let enabled = bool_arg(args, "enabled").unwrap_or(true);
    let updated = if enabled {
        client.enable_account(acct.id).await?
    } else {
        client.disable_account(acct.id).await?
    };
    Ok(json!({
        "account": updated.name,
        "id": updated.id,
        "enabled": !updated.disabled,
    }))
}

async fn set_account_cordoned(
    args: &Map<String, Value>,
    client: &Client,
) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    let cordoned = bool_arg(args, "cordoned").unwrap_or(true);
    let reply = if cordoned {
        client.cordon_account(acct.id).await?
    } else {
        client.uncordon_account(acct.id).await?
    };
    ok_json(reply)
}

async fn release_account_pins(
    args: &Map<String, Value>,
    client: &Client,
) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    ok_json(client.release_account(acct.id).await?)
}

async fn set_account_priority(
    args: &Map<String, Value>,
    client: &Client,
) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    let raw = args.get("priority").and_then(Value::as_i64).unwrap_or(0);
    let priority = i32::try_from(raw).map_err(|_| "priority is out of 32-bit range")?;
    let edit = SettingsEdit::Priority {
        account: acct.id,
        place: Place::At { priority },
    };
    let changed = settings::on_server(client, &[edit]).await?;
    Ok(json!({
        "account": acct.name,
        "id": acct.id,
        "priority": priority,
        "updated": changed.accounts.len(),
    }))
}

/// Sets or clears one account's per-account egress routing proxy without
/// running a live network probe.
async fn set_account_routing(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let raw = str_arg(args, "routing").unwrap_or_default().trim();
    let routing = if raw.is_empty() || tug_config::is_clear_word(raw) {
        None
    } else {
        tug_config::RoutingUrl::parse(raw).map_err(|err| err.to_string())?;
        Some(Secret::new(raw))
    };
    let acct = find_account(args, client).await?;
    let body = SetAccountRouting { routing };
    let updated =
        settings::asking_again(client, || client.set_account_routing(acct.id, &body)).await?;
    Ok(json!({
        "account": updated.name,
        "id": updated.id,
        "routing": updated.routing,
    }))
}

async fn remove_account(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    ok_json(client.remove_account(acct.id).await?)
}

async fn set_threshold(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let percent = args.get("percent").and_then(Value::as_f64);
    let buckets = args.get("buckets").and_then(Value::as_object);
    if percent.is_some() == buckets.is_some() {
        return Err("give either percent or buckets".into());
    }
    let edits = if let Some(p) = percent {
        vec![SettingsEdit::SwitchThreshold {
            ratio: percent_to_ratio(p)?,
        }]
    } else if let Some(map) = buckets {
        bucket_threshold_edits(map)?
    } else {
        Vec::new()
    };
    let changed = settings::on_server(client, &edits).await?;
    Ok(json!({
        "switch_threshold": changed.settings.pool.switch_threshold,
        "dropped": changed.dropped,
    }))
}

fn percent_to_ratio(p: f64) -> Result<f64, String> {
    if !p.is_finite() || p <= 0.0 || p > 100.0 {
        return Err("percent must be > 0 and <= 100".to_owned());
    }
    Ok(p / 100.0)
}

fn bucket_threshold_edits(map: &Map<String, Value>) -> Result<Vec<SettingsEdit>, String> {
    if map.is_empty() {
        return Err("buckets must name at least one bucket".to_owned());
    }
    let mut edits = Vec::with_capacity(map.len());
    for (k, v) in map {
        let key = parse_threshold_key(k)?;
        if v.is_null() {
            edits.push(SettingsEdit::SwitchThresholdDrop { key });
        } else if let Some(p) = v.as_f64() {
            edits.push(SettingsEdit::SwitchThresholdEntry {
                key,
                ratio: percent_to_ratio(p)?,
            });
        } else {
            return Err(format!("bucket \"{k}\" must be a number (1-100) or null"));
        }
    }
    Ok(edits)
}

fn parse_threshold_key(raw: &str) -> Result<ThresholdKey, String> {
    match raw {
        "default" => Ok(ThresholdKey::Default),
        "unified5h" => Ok(ThresholdKey::Unified5h),
        "unified7d" => Ok(ThresholdKey::Unified7d),
        "unified7d_sonnet" | "unified7dSonnet" => Ok(ThresholdKey::Unified7dSonnet),
        "unified7d_fable" | "unified7dFable" => Ok(ThresholdKey::Unified7dFable),
        "tokens" => Ok(ThresholdKey::Tokens),
        "requests" => Ok(ThresholdKey::Requests),
        other => Err(format!("unknown threshold bucket \"{other}\"")),
    }
}

async fn set_distribution(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let mode = match str_arg(args, "mode").unwrap_or("off") {
        "even" => DistributionMode::Even,
        "adaptive" => DistributionMode::Adaptive,
        "load" => DistributionMode::Load,
        _ => DistributionMode::Off,
    };
    let changed = settings::on_server(client, &[SettingsEdit::DistributeSessions { mode }]).await?;
    Ok(json!({ "distribute_sessions": changed.settings.pool.distribute_sessions }))
}

async fn set_probe_interval(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let raw = args.get("seconds").and_then(Value::as_i64).unwrap_or(-1);
    let seconds = u32::try_from(raw).map_err(|_| "seconds must be >= 0")?;
    let changed =
        settings::on_server(client, &[SettingsEdit::QuotaProbeSeconds { seconds }]).await?;
    Ok(json!({ "quota_probe_seconds": changed.settings.pool.quota_probe_seconds }))
}

async fn set_warmup(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let seconds = args.get("seconds").and_then(Value::as_i64);
    let mode = str_arg(args, "mode");
    let time = str_arg(args, "time");
    let tz = str_arg(args, "timezone");
    let scheduled = mode.is_some() || time.is_some() || tz.is_some();
    if seconds.is_some() == scheduled {
        return Err("give either seconds or a schedule (mode, time, timezone)".into());
    }
    let edit = if let Some(raw) = seconds {
        let secs = u32::try_from(raw).map_err(|_| "seconds must be >= 0")?;
        SettingsEdit::WarmupSeconds { seconds: secs }
    } else {
        build_warmup_schedule_edit(mode, time, tz, context)?
    };
    let changed = settings::on_server(client, &[edit]).await?;
    Ok(json!({
        "warmup_seconds": changed.settings.pool.warmup_seconds,
        "warmup_schedule": changed.settings.pool.warmup_schedule,
    }))
}

fn build_warmup_schedule_edit(
    mode: Option<&str>,
    time: Option<&str>,
    tz: Option<&str>,
    context: &Context,
) -> Result<SettingsEdit, String> {
    let (Some(mode), Some(time), Some(tz)) = (mode, time, tz) else {
        return Err("a schedule needs mode, time, and timezone".to_owned());
    };
    let now = Time::from_millis(crate::format::millis(context.now()));
    let spec = match mode {
        "rolling" => {
            let created = tug_config::create_rolling_warmup_schedule(time, tz, now)
                .map_err(|e| e.to_string())?;
            WarmupScheduleSpec {
                mode: WarmupScheduleMode::Rolling,
                reset_time: created.reset_time,
                timezone: created.timezone,
                anchor_reset_at: created.anchor_reset_at,
            }
        }
        _ => {
            let valid = tug_config::validate_warmup_schedule(&tug_config::WarmupSchedule {
                mode: tug_config::WarmupScheduleMode::Reset,
                reset_time: time.to_owned(),
                timezone: tz.to_owned(),
                anchor_reset_at: None,
            })?;
            WarmupScheduleSpec {
                mode: WarmupScheduleMode::Reset,
                reset_time: valid.reset_time,
                timezone: valid.timezone,
                anchor_reset_at: None,
            }
        }
    };
    Ok(SettingsEdit::WarmupSchedule {
        schedule: Some(spec),
    })
}

async fn set_route(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let name = str_arg(args, "name").unwrap_or_default();
    if RuleName::new(name).is_err() {
        return Err(format!("\"{name}\" is not a valid standing rule name").into());
    }
    let patterns = session_ref::model_patterns(&str_array_arg(args, "match"))?;
    let acct_queries = str_array_arg(args, "accounts");
    let accounts = if acct_queries.is_empty() {
        None
    } else {
        let list = client.accounts().await?;
        let mut ids = Vec::with_capacity(acct_queries.len());
        for q in &acct_queries {
            ids.push(account::resolve(&list.accounts, q, None)?.id);
        }
        Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Prefer,
            accounts: ids,
        })
    };
    let bucket = match str_arg(args, "bucket") {
        Some(b) => Some(parse_threshold_key(b)?),
        None => None,
    };
    let color = str_arg(args, "color").and_then(parse_rule_color);
    let edit = SettingsEdit::UpsertStandingRule {
        name: name.to_owned(),
        when: RuleWhenSpec {
            provider: None,
            models: patterns,
        },
        accounts,
        model: None,
        bucket,
        on_unavailable: None,
        provider: None,
        color,
    };
    let _ = settings::on_server(client, &[edit]).await?;
    Ok(json!({ "ok": true, "route": name }))
}

fn parse_rule_color(raw: &str) -> Option<RuleColor> {
    match raw {
        "red" => Some(RuleColor::Red),
        "green" => Some(RuleColor::Green),
        "yellow" => Some(RuleColor::Yellow),
        "blue" => Some(RuleColor::Blue),
        "magenta" => Some(RuleColor::Magenta),
        "cyan" => Some(RuleColor::Cyan),
        _ => None,
    }
}

async fn remove_route(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let name = str_arg(args, "name").unwrap_or_default().to_owned();
    let edit = SettingsEdit::RemoveStandingRule { name: name.clone() };
    let _ = settings::on_server(client, &[edit]).await?;
    Ok(json!({ "removed": name }))
}

async fn set_blocked_models(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let raw_patterns = str_array_arg(args, "patterns");
    let edit = if raw_patterns.is_empty() {
        SettingsEdit::RemoveStandingRule {
            name: "blocked-models".to_owned(),
        }
    } else {
        let patterns = session_ref::model_patterns(&raw_patterns)?;
        SettingsEdit::UpsertStandingRule {
            name: "blocked-models".to_owned(),
            when: RuleWhenSpec::default(),
            accounts: None,
            model: Some(RuleModelSpec {
                kind: ModelChoiceKind::Never,
                patterns,
            }),
            bucket: None,
            on_unavailable: None,
            provider: None,
            color: None,
        }
    };
    let _ = settings::on_server(client, &[edit]).await?;
    Ok(json!({ "blocked_models": raw_patterns }))
}

async fn set_client_mode(args: &Map<String, Value>, client: &Client) -> Result<Value, ToolErr> {
    let mode = match str_arg(args, "mode").unwrap_or("mitm") {
        "base-url" => ClientMode::BaseUrl,
        _ => ClientMode::Mitm,
    };
    let changed = settings::on_server(client, &[SettingsEdit::ClientMode { mode }]).await?;
    Ok(json!({
        "default_client_mode": changed.settings.proxy.map(|p| p.default_client_mode),
    }))
}

async fn pin_session(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let session_query = str_arg(args, "session").unwrap_or(".");
    let session = session_ref::resolve(client, session_query, context).await?;
    let acct_queries = str_array_arg(args, "accounts");
    if acct_queries.is_empty() {
        return Err("accounts must name at least one account".into());
    }
    let list = client.accounts().await?;
    let org = str_arg(args, "org");
    let mut ids = Vec::with_capacity(acct_queries.len());
    for q in &acct_queries {
        ids.push(account::resolve(&list.accounts, q, org)?.id);
    }
    let models = session_ref::model_patterns(&str_array_arg(args, "models"))?;
    let ends = session_ref::rule_end(str_arg(args, "for_duration"), None, RuleEndSpec::Cleared)?;
    let kind = if bool_arg(args, "soft").unwrap_or(false) {
        AccountChoiceKind::Prefer
    } else {
        AccountChoiceKind::Only
    };
    let on_unavailable = str_arg(args, "on_unavailable").map(|s| match s {
        "fail" => OnUnavailable::Fail,
        "pool" => OnUnavailable::Pool,
        _ => OnUnavailable::Wait,
    });
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id,
        },
        when: RuleWhenSpec {
            provider: None,
            models,
        },
        accounts: Some(RuleAccountsSpec {
            kind,
            accounts: ids,
        }),
        model: None,
        reserve: None,
        on_unavailable,
        ends,
    };
    ok_json(client.add_rule(&req).await?)
}

async fn unpin_session(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let session_query = str_arg(args, "session").unwrap_or(".");
    let session = session_ref::resolve(client, session_query, context).await?;
    let models = session_ref::model_patterns(&str_array_arg(args, "models"))?;
    let changed = client
        .unpin(&UnpinRequest {
            session: session.id,
            launch: session.launch,
            models,
        })
        .await?;
    ok_json(changed)
}

async fn reserve_account(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    let session_query = str_arg(args, "session").unwrap_or(".");
    let session = session_ref::resolve(client, session_query, context).await?;
    let models = session_ref::model_patterns(&str_array_arg(args, "models"))?;
    let permanent = bool_arg(args, "permanent").unwrap_or(false);
    let duration = str_arg(args, "for_duration");
    if permanent && duration.is_some() {
        return Err("permanent cannot be combined with for_duration".into());
    }
    let default_end = if permanent {
        RuleEndSpec::Cleared
    } else {
        RuleEndSpec::SessionEnd
    };
    let ends = session_ref::rule_end(duration, None, default_end)?;
    let others = if bool_arg(args, "overflow").unwrap_or(false) {
        ReserveOthers::Overflow
    } else {
        ReserveOthers::Never
    };
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id,
        },
        when: RuleWhenSpec {
            provider: None,
            models: models.clone(),
        },
        accounts: None,
        model: None,
        reserve: Some(RuleReservationSpec {
            account: acct.id,
            models,
            others,
            permanent,
        }),
        on_unavailable: None,
        ends,
    };
    ok_json(client.add_rule(&req).await?)
}

async fn unreserve_account(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let acct = find_account(args, client).await?;
    let session = match str_arg(args, "session") {
        Some(q) => Some(session_ref::resolve(client, q, context).await?.id),
        None => None,
    };
    let models = session_ref::model_patterns(&str_array_arg(args, "models"))?;
    let changed = client
        .unreserve(&UnreserveRequest {
            account: acct.id,
            session,
            models,
        })
        .await?;
    ok_json(changed)
}

async fn hold_model(
    args: &Map<String, Value>,
    client: &Client,
    context: &Context,
) -> Result<Value, ToolErr> {
    let session_query = str_arg(args, "session").unwrap_or(".");
    let session = session_ref::resolve(client, session_query, context).await?;
    if bool_arg(args, "clear").unwrap_or(false) {
        let changed = client
            .clear_model_hold(&ClearModelHoldRequest {
                session: session.id,
            })
            .await?;
        return ok_json(changed);
    }
    let raw_models = str_array_arg(args, "models");
    if raw_models.is_empty() {
        return Err("models must name at least one model pattern, or pass clear: true".into());
    }
    let patterns = session_ref::model_patterns(&raw_models)?;
    let ends = session_ref::rule_end(str_arg(args, "for_duration"), None, RuleEndSpec::Cleared)?;
    let kind = if bool_arg(args, "never").unwrap_or(false) {
        ModelChoiceKind::Never
    } else {
        ModelChoiceKind::Only
    };
    let req = NewRule {
        scope: RuleScopeSpec::Session {
            session: session.id,
        },
        when: RuleWhenSpec::default(),
        accounts: None,
        model: Some(RuleModelSpec { kind, patterns }),
        reserve: None,
        on_unavailable: None,
        ends,
    };
    ok_json(client.add_rule(&req).await?)
}

async fn find_account(
    args: &Map<String, Value>,
    client: &Client,
) -> Result<tug_protocol::Account, ToolErr> {
    let query = str_arg(args, "account").unwrap_or_default();
    Ok(account::find(client, query, str_arg(args, "org")).await?)
}
