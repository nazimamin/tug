//! Read-only CLIProxyAPI-compatible usage endpoints, answered purely from
//! in-memory pool state without ever contacting upstream or exposing
//! credentials.

use serde_json::{Map, Value, json};
use tug_domain::{Account, AuthKind, Health, Provider, Time};
use tug_providers::{
    CliProxyUrlTarget, classify_cliproxy_url, claude_usage_payload, codex_usage_payload,
    format_iso_utc,
};

use crate::core::{Core, State};

/// Default page size for `GET /v0/management/auth-files` when `page` is set
/// without `page_size`.
const DEFAULT_PAGE_SIZE: usize = 50;

/// Query parameters for `GET /v0/management/auth-files`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliProxyAuthFilesQuery {
    /// Filter by account ID or name.
    pub name: Option<String>,
    /// Filter by exact `auth_index` (account ID string).
    pub auth_index: Option<String>,
    /// Optional raw `page` parameter (must be a positive integer if present).
    pub page: Option<String>,
    /// Optional raw `page_size` parameter (must be a positive integer if present).
    pub page_size: Option<String>,
}

/// HTTP status code and JSON body returned by CLIProxyAPI handlers.
#[derive(Debug, Clone, PartialEq)]
pub struct CliProxyReply {
    /// Outer HTTP status code.
    pub status: u16,
    /// JSON response body.
    pub body: Value,
}

impl CliProxyReply {
    fn new(status: u16, body: Value) -> CliProxyReply {
        CliProxyReply { status, body }
    }

    fn provider_envelope(status_code: u16, payload: &Value) -> CliProxyReply {
        let body = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
        CliProxyReply {
            status: 200,
            body: json!({
                "status_code": status_code,
                "header": { "Content-Type": ["application/json"] },
                "body": body,
            }),
        }
    }
}

impl Core {
    /// `GET /v0/management/auth-files`: lists OAuth Claude and Codex accounts
    /// without credentials or UUIDs.
    #[must_use]
    pub fn cliproxy_auth_files(&self, query: &CliProxyAuthFilesQuery) -> CliProxyReply {
        let page = match parse_positive_param(query.page.as_deref()) {
            Ok(val) => val,
            Err(()) => {
                return CliProxyReply::new(
                    400,
                    json!({ "error": "page must be a positive integer" }),
                );
            }
        };
        let page_size = match parse_positive_param(query.page_size.as_deref()) {
            Ok(val) => val,
            Err(()) => {
                return CliProxyReply::new(
                    400,
                    json!({ "error": "page_size must be a positive integer" }),
                );
            }
        };
        let name_filter = query
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let index_filter = query
            .auth_index
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let ((files, now), _) = self.read(|state, now| {
            let mut out = Vec::new();
            for account in state.pool.accounts() {
                let Some(provider_word) = cliproxy_provider(account) else {
                    continue;
                };
                let auth_idx = u64::from(account.id()).to_string();
                if let Some(wanted) = name_filter
                    && auth_idx != wanted
                    && account.name().as_str() != wanted
                {
                    continue;
                }
                if let Some(wanted) = index_filter
                    && auth_idx != wanted
                {
                    continue;
                }
                out.push(auth_file_entry(
                    state,
                    account,
                    provider_word,
                    &auth_idx,
                    now,
                ));
            }
            (out, now)
        });

        let observed_at = format_iso_utc(now);
        if page.is_none() && page_size.is_none() {
            return CliProxyReply::new(200, json!({ "observed_at": observed_at, "files": files }));
        }
        let size = page_size.unwrap_or(DEFAULT_PAGE_SIZE);
        let page_no = page.unwrap_or(1);
        let total = files.len();
        let start = page_no.saturating_sub(1).saturating_mul(size).min(total);
        let end = start.saturating_add(size).min(total);
        CliProxyReply::new(
            200,
            json!({
                "observed_at": observed_at,
                "files": &files[start..end],
                "total": total,
                "page": page_no,
                "page_size": size,
                "has_more": end < total,
            }),
        )
    }

    /// `POST /v0/management/api-call`: answers allowlisted provider usage URLs
    /// purely from in-memory quota state. Never contacts upstream and ignores
    /// caller `header` and `data`.
    #[must_use]
    pub fn cliproxy_api_call(&self, request: &Value) -> CliProxyReply {
        let Some(obj) = request.as_object() else {
            return CliProxyReply::new(400, json!({ "error": "invalid body" }));
        };
        let index = obj
            .get("auth_index")
            .or_else(|| obj.get("authIndex"))
            .or_else(|| obj.get("AuthIndex"))
            .and_then(json_value_to_index);
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        if method.is_empty() {
            return CliProxyReply::new(400, json!({ "error": "missing method" }));
        }
        let Some(raw_url) = obj.get("url").and_then(Value::as_str) else {
            return CliProxyReply::new(400, json!({ "error": "invalid url" }));
        };
        let target = classify_cliproxy_url(raw_url);
        let target_provider = match target {
            CliProxyUrlTarget::Invalid => {
                return CliProxyReply::new(400, json!({ "error": "invalid url" }));
            }
            CliProxyUrlTarget::CodexResetCredits => {
                return CliProxyReply::new(
                    501,
                    json!({ "error": "reset credits are not offered through this API" }),
                );
            }
            CliProxyUrlTarget::Disallowed => {
                return CliProxyReply::new(
                    403,
                    json!({
                        "error": "only GET of a provider usage endpoint is answered; nothing is relayed upstream"
                    }),
                );
            }
            CliProxyUrlTarget::ClaudeUsage => Provider::Anthropic,
            CliProxyUrlTarget::CodexUsage => Provider::Codex,
        };
        if method != "GET" {
            return CliProxyReply::new(
                403,
                json!({
                    "error": "only GET of a provider usage endpoint is answered; nothing is relayed upstream"
                }),
            );
        }
        let Some(wanted_idx) = index else {
            return CliProxyReply::new(404, json!({ "error": "no account with that auth_index" }));
        };

        // `self.read` runs `advance(&mut state.pool, now)`, sweeping expired
        // windows without moving traffic.
        let (reply, _) = self.read(|state, _now| {
            let Some(account) = state.pool.accounts().iter().find(|a| {
                cliproxy_provider(a).is_some() && u64::from(a.id()).to_string() == wanted_idx
            }) else {
                return CliProxyReply::new(
                    404,
                    json!({ "error": "no account with that auth_index" }),
                );
            };
            let acct_word = cliproxy_provider(account).unwrap_or("claude");
            if account.provider() != target_provider {
                return CliProxyReply::new(
                    403,
                    json!({ "error": format!("that URL is not a {acct_word} usage endpoint") }),
                );
            }
            if matches!(account.health(), Health::Error(_)) {
                return CliProxyReply::provider_envelope(
                    401,
                    &json!({ "error": "this account's login was rejected; log it in again" }),
                );
            }
            if !has_quota_reading(account) {
                return CliProxyReply::provider_envelope(
                    503,
                    &json!({ "error": "no usage reading for this account yet" }),
                );
            }
            let payload = match account.provider() {
                Provider::Anthropic => claude_usage_payload(account.quota()),
                Provider::Codex => {
                    let plan = account
                        .plan()
                        .codex_plan_type()
                        .map(tug_domain::Text::as_str);
                    codex_usage_payload(account.quota(), plan)
                }
            };
            CliProxyReply::provider_envelope(200, &payload)
        });
        reply
    }
}

fn cliproxy_provider(account: &Account) -> Option<&'static str> {
    if account.auth_kind() != AuthKind::OAuth || account.has_custom_upstream() {
        return None;
    }
    match account.provider() {
        Provider::Anthropic => Some("claude"),
        Provider::Codex => Some("codex"),
    }
}

fn has_quota_reading(account: &Account) -> bool {
    let q = account.quota();
    let stated = match account.provider() {
        Provider::Anthropic => q.weekly_stated(),
        Provider::Codex => q.five_hour_stated(),
    };
    stated.is_some() || q.five_hour().reading().is_some() || q.weekly().reading().is_some()
}

fn account_status(account: &Account, now: Time) -> &'static str {
    if account.disabled() {
        return "disabled";
    }
    match account.health() {
        Health::Error(_) => "error",
        Health::Resting { until, .. } if *until > now => "rate_limited",
        Health::Ok | Health::Resting { .. } => "ready",
    }
}

fn auth_file_entry(
    state: &State,
    account: &Account,
    provider_word: &'static str,
    auth_idx: &str,
    now: Time,
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_owned(), Value::String(auth_idx.to_owned()));
    obj.insert("auth_index".to_owned(), Value::String(auth_idx.to_owned()));
    obj.insert(
        "name".to_owned(),
        Value::String(account.name().as_str().to_owned()),
    );
    obj.insert("type".to_owned(), Value::String(provider_word.to_owned()));
    obj.insert(
        "provider".to_owned(),
        Value::String(provider_word.to_owned()),
    );
    obj.insert(
        "label".to_owned(),
        Value::String(account.name().as_str().to_owned()),
    );
    if let Some(login) = state.logins.get(&account.id())
        && let Some(email) = login.credential().email()
        && email.as_str().contains('@')
    {
        obj.insert("email".to_owned(), Value::String(email.as_str().to_owned()));
    }
    if account.provider() == Provider::Codex
        && let Some(plan) = account.plan().codex_plan_type()
        && !plan.as_str().is_empty()
    {
        obj.insert("id_token".to_owned(), json!({ "plan_type": plan.as_str() }));
    }
    obj.insert(
        "status".to_owned(),
        Value::String(account_status(account, now).to_owned()),
    );
    obj.insert("disabled".to_owned(), Value::Bool(account.disabled()));
    Value::Object(obj)
}

fn parse_positive_param(raw: Option<&str>) -> Result<Option<usize>, ()> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let val = trimmed.parse::<usize>().map_err(|_| ())?;
    if val == 0 {
        return Err(());
    }
    Ok(Some(val))
}

fn json_value_to_index(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use tug_domain::{
        AccountId, AccountName, AccountSettings, AuthKind, Health, NewAccount, Plan, Provider,
        Quota, Saved, Seen, Used, Window,
    };
    use tug_providers::{CODEX_RESET_CREDITS_URL, CODEX_USAGE_URL, USAGE_URL};

    use super::*;
    use crate::testing::{START, Setup};

    fn oauth_account(id: u64, name: &str, provider: Provider, with_reading: bool) -> Account {
        let mut quota = Quota::default();
        if with_reading {
            let win = Window::new(Some(Seen::new(Used::new(0.4).unwrap(), START)), None);
            quota = quota
                .with_five_hour(win)
                .with_weekly(win)
                .with_five_hour_stated(Some(true))
                .with_weekly_stated(Some(true));
        }
        Account::restore(
            NewAccount::new(
                AccountId::from(id),
                provider,
                AccountName::new(name).unwrap(),
                AccountSettings::default(),
                Plan::default(),
            ),
            false,
            Saved::new(quota, Health::default(), None, None, Vec::new()),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn auth_files_filters_pages_and_excludes_api_keys() {
        let a1 = oauth_account(1, "claude-one", Provider::Anthropic, true);
        let a2 = oauth_account(2, "codex-one", Provider::Codex, false);
        let api = Account::restore(
            NewAccount::new(
                AccountId::from(3),
                Provider::Anthropic,
                AccountName::new("api-one").unwrap(),
                AccountSettings::default(),
                Plan::default(),
            )
            .with_auth_kind(AuthKind::ApiKey),
            false,
            Saved::new(Quota::default(), Health::default(), None, None, Vec::new()),
        );
        let bench = Setup::new("", vec![a1, a2, api]).start();

        let all = bench
            .core
            .cliproxy_auth_files(&CliProxyAuthFilesQuery::default());
        assert_eq!(all.status, 200);
        let files = all.body["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(
            (&files[0]["provider"], &files[1]["provider"]),
            (&json!("claude"), &json!("codex"))
        );

        let paged = bench.core.cliproxy_auth_files(&CliProxyAuthFilesQuery {
            page: Some("1".to_owned()),
            page_size: Some("1".to_owned()),
            ..CliProxyAuthFilesQuery::default()
        });
        assert_eq!(
            (
                &paged.body["total"],
                &paged.body["has_more"],
                paged.body["files"].as_array().unwrap().len(),
            ),
            (&json!(2), &json!(true), 1)
        );

        let bad = bench.core.cliproxy_auth_files(&CliProxyAuthFilesQuery {
            page: Some("0".to_owned()),
            ..CliProxyAuthFilesQuery::default()
        });
        assert_eq!(bad.status, 400);
    }

    #[tokio::test(start_paused = true)]
    async fn api_call_synthesizes_usage_and_refuses_disallowed_or_reset_credits() {
        let a1 = oauth_account(1, "claude-one", Provider::Anthropic, true);
        let a2 = oauth_account(2, "codex-one", Provider::Codex, false);
        let bench = Setup::new("", vec![a1, a2]).start();

        let ok = bench.core.cliproxy_api_call(&json!({
            "auth_index": "1",
            "method": "GET",
            "url": USAGE_URL,
        }));
        assert_eq!((ok.status, &ok.body["status_code"]), (200, &json!(200)));
        let inner: Value = serde_json::from_str(ok.body["body"].as_str().unwrap()).unwrap();
        assert_eq!(inner["five_hour"]["utilization"], 40.0);

        let unread = bench.core.cliproxy_api_call(&json!({
            "authIndex": 2,
            "method": "get",
            "url": CODEX_USAGE_URL,
        }));
        assert_eq!(
            (unread.status, &unread.body["status_code"]),
            (200, &json!(503))
        );

        assert_eq!(
            bench
                .core
                .cliproxy_api_call(&json!({
                    "auth_index": "1",
                    "method": "GET",
                    "url": CODEX_USAGE_URL,
                }))
                .status,
            403
        );
        assert_eq!(
            bench
                .core
                .cliproxy_api_call(&json!({
                    "auth_index": "2",
                    "method": "GET",
                    "url": CODEX_RESET_CREDITS_URL,
                }))
                .status,
            501
        );
        assert_eq!(
            bench
                .core
                .cliproxy_api_call(&json!({
                    "auth_index": "1",
                    "method": "POST",
                    "url": USAGE_URL,
                }))
                .status,
            403
        );
    }
}
