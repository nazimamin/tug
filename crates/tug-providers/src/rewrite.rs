//! Per-account request-body rewrites and message-thread refusal for custom
//! Anthropic-compatible upstreams.

use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode, Uri};
use memchr::memmem;
use serde_json::{Map, Value};
use tug_domain::Provider;

use crate::host::INTERCEPTED_HOSTS;
use crate::path::is_messages_path;

/// Marker searched before parsing JSON for `cache_control` sanitization.
const CACHE_CONTROL_MARKER: &[u8] = b"\"cache_control\"";
/// Markers searched before parsing JSON for `thread.type == "continue"`.
const THREAD_MARKER: &[u8] = b"\"thread\"";
const CONTINUE_MARKER: &[u8] = b"\"continue\"";

const CONTENT_PREFIX: &str = "content.";
const CACHE_CONTROL_PREFIX: &str = "cache_control.";
const MESSAGES_PATH_SUBSTR: &str = "/v1/messages";

const X_SHOULD_RETRY: HeaderName = HeaderName::from_static("x-should-retry");
const THREAD_UNSUPPORTED_BODY: &[u8] = br#"{"type":"error","error":{"type":"invalid_request_error","message":"thread: this upstream does not keep thread state; resend the conversation","details":{"error_code":"thread_unsupported_request"}}}"#;

/// Per-account request body rewrite rules (`accounts.<name>.model_map` and
/// `accounts.<name>.strip_request_fields`).
#[derive(Debug, Clone, Copy)]
pub struct RewriteConfig<'a> {
    /// Exact model ID replacements applied to the top-level `"model"` field.
    pub model_map: &'a BTreeMap<String, String>,
    /// Fields to strip: `content.<block_type>`, `cache_control.<subfield>`,
    /// or top-level keys (entries without `.`).
    pub strip_request_fields: &'a [String],
}

impl RewriteConfig<'_> {
    /// True when neither `model_map` nor `strip_request_fields` has any entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.model_map.is_empty() && self.strip_request_fields.is_empty()
    }
}

/// Applies per-account request body rewrites in exact order:
///
/// 1. Anthropic only: removes `content.<block_type>` blocks from
///    `messages[].content[]`, rescuing any `cache_control` onto the last kept
///    block and dropping empty messages.
/// 2. Anthropic only: strips `cache_control.<subfield>` at documented
///    breakpoint positions (root, `system[]`, `tools[]`,
///    `messages[].content[]`, and `tool_result.content[]`), dropping empty
///    `{}` objects.
/// 3. All providers: applies exact `model_map` replacements to the top-level
///    `model` field.
/// 4. All providers: deletes top-level fields named without a `.`.
///
/// Non-JSON and unchanged bodies are returned verbatim without
/// re-serialization.
#[must_use]
pub fn rewrite_body(
    provider: Provider,
    body: Bytes,
    target: &str,
    content_type: Option<&str>,
    config: &RewriteConfig<'_>,
) -> Bytes {
    if config.is_empty() || body.is_empty() {
        return body;
    }
    let messages = provider == Provider::Anthropic && is_messages_request(target, content_type);
    let block_types = if messages {
        prefixed_entries(config.strip_request_fields, CONTENT_PREFIX)
    } else {
        HashSet::new()
    };
    let cc_subfields = if messages {
        prefixed_entries(config.strip_request_fields, CACHE_CONTROL_PREFIX)
    } else {
        HashSet::new()
    };
    let top_level: Vec<&str> = config
        .strip_request_fields
        .iter()
        .map(String::as_str)
        .filter(|field| !field.contains('.'))
        .collect();
    let run_content = !block_types.is_empty() && has_content_marker(&body, &block_types);
    let has_cc_marker =
        !cc_subfields.is_empty() && memmem::find(&body, CACHE_CONTROL_MARKER).is_some();
    if !run_content && !has_cc_marker && config.model_map.is_empty() && top_level.is_empty() {
        return body;
    }
    let Ok(mut payload) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let changed = apply_rewrites(
        &mut payload,
        run_content.then_some(&block_types),
        (!cc_subfields.is_empty()).then_some(&cc_subfields),
        has_cc_marker,
        config.model_map,
        &top_level,
    );
    if !changed {
        return body;
    }
    serde_json::to_vec(&payload).map_or(body, Bytes::from)
}

fn has_content_marker(body: &[u8], drop: &HashSet<&str>) -> bool {
    drop.iter().any(|kind| {
        let quoted = serde_json::to_string(kind).unwrap_or_default();
        !quoted.is_empty() && memmem::find(body, quoted.as_bytes()).is_some()
    })
}

fn apply_rewrites(
    payload: &mut Value,
    block_types: Option<&HashSet<&str>>,
    cc_subfields: Option<&HashSet<&str>>,
    has_cc_marker: bool,
    model_map: &BTreeMap<String, String>,
    top_level: &[&str],
) -> bool {
    let mut changed = block_types.is_some_and(|drop| drop_from_messages(payload, drop));
    let Some(root) = payload.as_object_mut() else {
        return changed;
    };
    if let Some(drop) = cc_subfields
        && (has_cc_marker || changed)
    {
        changed |= strip_at_documented_positions(root, drop) > 0;
    }
    if !model_map.is_empty() {
        changed |= apply_model_map(root, model_map);
    }
    if !top_level.is_empty() {
        changed |= strip_top_level(root, top_level);
    }
    changed
}

/// The model ID sent upstream after applying `model_map`, or `requested` when
/// unmapped.
#[must_use]
pub fn mapped_model<'a>(requested: &'a str, model_map: &'a BTreeMap<String, String>) -> &'a str {
    model_map.get(requested).map_or(requested, String::as_str)
}

/// Whether `target` and `content_type` describe a JSON `/v1/messages` (or
/// `/v1/messages/count_tokens`) request.
fn is_messages_request(target: &str, content_type: Option<&str>) -> bool {
    if !target.contains(MESSAGES_PATH_SUBSTR) {
        return false;
    }
    content_type.is_none_or(|ct| ct.to_ascii_lowercase().contains("json"))
}

fn prefixed_entries<'a>(fields: &'a [String], prefix: &str) -> HashSet<&'a str> {
    fields
        .iter()
        .filter_map(|f| f.strip_prefix(prefix))
        .filter(|rest| !rest.is_empty())
        .collect()
}

fn drop_from_messages(payload: &mut Value, drop: &HashSet<&str>) -> bool {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    messages.retain_mut(|message| filter_message_content(message, drop, &mut changed));
    changed
}

fn filter_message_content(message: &mut Value, drop: &HashSet<&str>, changed: &mut bool) -> bool {
    let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return true;
    };
    let orig_len = content.len();
    let mut orphaned_breakpoint: Option<Value> = None;
    let mut kept = Vec::with_capacity(orig_len);
    for block in content.drain(..) {
        if block_matches_type(&block, drop) {
            if let Some(cc) = block.get("cache_control").filter(|v| is_truthy_json(v)) {
                orphaned_breakpoint = Some(cc.clone());
            }
        } else {
            kept.push(block);
        }
    }
    if kept.len() == orig_len {
        *content = kept;
        return true;
    }
    *changed = true;
    rescue_breakpoint(&mut kept, orphaned_breakpoint);
    let non_empty = !kept.is_empty();
    *content = kept;
    non_empty
}

fn block_matches_type(block: &Value, drop: &HashSet<&str>) -> bool {
    block
        .as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| drop.contains(kind))
}

fn is_truthy_json(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn rescue_breakpoint(kept: &mut [Value], orphaned: Option<Value>) {
    let Some(bp) = orphaned else {
        return;
    };
    if let Some(last) = kept.last_mut().and_then(Value::as_object_mut)
        && last.get("cache_control").is_none_or(|v| !is_truthy_json(v))
    {
        last.insert("cache_control".to_owned(), bp);
    }
}

fn strip_on(holder: &mut Map<String, Value>, drop: &HashSet<&str>) -> usize {
    let Some(cc) = holder
        .get_mut("cache_control")
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    let before = cc.len();
    cc.retain(|k, _| !drop.contains(k.as_str()));
    let mut removed = before - cc.len();
    if cc.is_empty() {
        holder.remove("cache_control");
        removed += 1;
    }
    removed
}

fn strip_on_array(values: Option<&mut Value>, drop: &HashSet<&str>) -> usize {
    let Some(items) = values.and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut removed = 0;
    for item in items {
        if let Some(obj) = item.as_object_mut() {
            removed += strip_on(obj, drop);
        }
    }
    removed
}

fn strip_at_documented_positions(root: &mut Map<String, Value>, drop: &HashSet<&str>) -> usize {
    let mut removed = strip_on(root, drop);
    removed += strip_on_array(root.get_mut("system"), drop);
    removed += strip_on_array(root.get_mut("tools"), drop);
    if let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            removed += strip_on_message(message, drop);
        }
    }
    removed
}

fn strip_on_message(message: &mut Value, drop: &HashSet<&str>) -> usize {
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut removed = 0;
    for block in blocks {
        let Some(obj) = block.as_object_mut() else {
            continue;
        };
        removed += strip_on(obj, drop);
        if obj.get("type").and_then(Value::as_str) == Some("tool_result") {
            removed += strip_on_array(obj.get_mut("content"), drop);
        }
    }
    removed
}

/// Rewrites the top-level `"model"` string via exact match in `model_map`.
fn apply_model_map(obj: &mut Map<String, Value>, model_map: &BTreeMap<String, String>) -> bool {
    let Some(replacement) = obj
        .get("model")
        .and_then(Value::as_str)
        .and_then(|current| model_map.get(current))
    else {
        return false;
    };
    obj.insert("model".to_owned(), Value::String(replacement.clone()));
    true
}

/// Drops top-level JSON fields named in `fields`.
fn strip_top_level(obj: &mut Map<String, Value>, fields: &[&str]) -> bool {
    let mut changed = false;
    for field in fields {
        if obj.remove(*field).is_some() {
            changed = true;
        }
    }
    changed
}

/// Extracts the lowercase hostname (with IPv6 brackets stripped) from an
/// `http://` or `https://` URL.
#[must_use]
pub fn upstream_host(upstream: &str) -> Option<String> {
    let uri: Uri = upstream.trim().parse().ok()?;
    let host = uri.host()?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    (!bare.is_empty()).then(|| bare.to_ascii_lowercase())
}

/// Whether `upstream` names Anthropic's default API host.
#[must_use]
pub fn is_anthropic_default_host(upstream: &str) -> bool {
    upstream_host(upstream).is_some_and(|host| host == INTERCEPTED_HOSTS[0])
}

/// Whether `upstream` resolves to loopback (`localhost`, `::1`, or `127.*`).
#[must_use]
pub fn is_local_upstream(upstream: &str) -> bool {
    upstream_host(upstream)
        .is_some_and(|host| host == "localhost" || host == "::1" || host.starts_with("127."))
}

/// Whether an Anthropic completion request continuing a message thread must be
/// refused before forwarding because the effective upstream keeps no thread
/// state.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn refuses_thread_continue(
    provider: Provider,
    body: &[u8],
    target: &str,
    effective_upstream: &str,
    account_has_upstream: bool,
    account_message_threads: bool,
    fleet_message_threads: bool,
) -> bool {
    if provider != Provider::Anthropic || account_message_threads {
        return false;
    }
    if !account_has_upstream && fleet_message_threads {
        return false;
    }
    if body.is_empty() || !is_messages_path(target) {
        return false;
    }
    if memmem::find(body, THREAD_MARKER).is_none() || memmem::find(body, CONTINUE_MARKER).is_none()
    {
        return false;
    }
    if is_anthropic_default_host(effective_upstream) {
        return false;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("thread")?.get("type")?.as_str().map(str::to_owned))
        .is_some_and(|kind| kind == "continue")
}

/// The `400 Bad Request` refusal returned when [`refuses_thread_continue`] is
/// true.
#[must_use]
pub fn thread_unsupported_reply() -> crate::OwnReply {
    let mut headers = HeaderMap::with_capacity(2);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(X_SHOULD_RETRY, HeaderValue::from_static("false"));
    crate::OwnReply::from_parts(
        StatusCode::BAD_REQUEST,
        headers,
        Bytes::from_static(THREAD_UNSUPPORTED_BODY),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_block_strip_rescues_cache_control_and_drops_empty_messages() {
        let body = Bytes::from(
            json!({
                "model": "claude-sonnet-4-6",
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": "hello" },
                            { "type": "tool_addition", "name": "x", "cache_control": { "type": "ephemeral", "scope": "global" } }
                        ]
                    },
                    {
                        "role": "user",
                        "content": [
                            { "type": "tool_removal", "name": "y" }
                        ]
                    }
                ]
            })
            .to_string(),
        );
        let strip = vec![
            "content.tool_addition".to_owned(),
            "content.tool_removal".to_owned(),
            "cache_control.scope".to_owned(),
        ];
        let cfg = RewriteConfig {
            model_map: &BTreeMap::new(),
            strip_request_fields: &strip,
        };
        let out = rewrite_body(
            Provider::Anthropic,
            body,
            "/v1/messages",
            Some("application/json"),
            &cfg,
        );
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        let msgs = parsed["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        let content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "hello");
        // Breakpoint rescued before cache_control.scope ran, then scope stripped!
        assert_eq!(content[0]["cache_control"], json!({ "type": "ephemeral" }));
    }

    #[test]
    fn cache_control_strip_ignores_tool_use_input_and_drops_empty_cc() {
        let body = Bytes::from(
            json!({
                "cache_control": { "scope": "global" },
                "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral", "scope": "turn" } }],
                "tools": [{ "name": "t", "cache_control": { "scope": "global" } }],
                "messages": [{
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "input": { "cache_control": { "scope": "keep_me" } } },
                        { "type": "tool_result", "content": [{ "type": "text", "text": "ok", "cache_control": { "type": "ephemeral", "scope": "drop_me" } }] }
                    ]
                }]
            })
            .to_string(),
        );
        let strip = vec!["cache_control.scope".to_owned()];
        let cfg = RewriteConfig {
            model_map: &BTreeMap::new(),
            strip_request_fields: &strip,
        };
        let out = rewrite_body(
            Provider::Anthropic,
            body,
            "/v1/messages",
            Some("application/json"),
            &cfg,
        );
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert!(parsed.get("cache_control").is_none());
        assert_eq!(
            parsed["system"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert!(parsed["tools"][0].get("cache_control").is_none());
        assert_eq!(
            parsed["messages"][0]["content"][0]["input"]["cache_control"]["scope"],
            "keep_me"
        );
        assert_eq!(
            parsed["messages"][0]["content"][1]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
    }

    #[test]
    fn model_map_and_top_level_strip_run_on_all_providers() {
        let mut map = BTreeMap::new();
        map.insert("claude-sonnet-4-6".to_owned(), "deepseek-v4-pro".to_owned());
        let strip = vec!["context_management".to_owned(), "ignored.other".to_owned()];
        let body = Bytes::from(
            json!({
                "model": "claude-sonnet-4-6",
                "context_management": { "edits": [] },
                "ignored": { "other": 1 },
                "max_tokens": 16
            })
            .to_string(),
        );
        let cfg = RewriteConfig {
            model_map: &map,
            strip_request_fields: &strip,
        };
        let out = rewrite_body(
            Provider::Codex,
            body,
            "/backend-api/codex/responses",
            Some("application/json"),
            &cfg,
        );
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["model"], "deepseek-v4-pro");
        assert!(parsed.get("context_management").is_none());
        assert_eq!(parsed["ignored"]["other"], 1);
        assert_eq!(parsed["max_tokens"], 16);
    }

    #[test]
    fn refuses_thread_continue_enforces_gates() {
        let cont = br#"{"model":"claude-sonnet-4-6","thread":{"type":"continue","previous_message_id":"m1"}}"#;
        let create = br#"{"model":"claude-sonnet-4-6","thread":{"type":"create"}}"#;
        assert!(refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages",
            "https://api.deepseek.com/anthropic",
            true,
            false,
            false
        ));
        assert!(!refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages/count_tokens",
            "https://api.deepseek.com/anthropic",
            true,
            false,
            false
        ));
        assert!(!refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages",
            "https://api.anthropic.com",
            true,
            false,
            false
        ));
        assert!(!refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages",
            "https://api.deepseek.com/anthropic",
            true,
            true,
            false
        ));
        assert!(!refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages",
            "https://gateway.example",
            false,
            false,
            true
        ));
        // Per-account upstream ignores fleet_message_threads!
        assert!(refuses_thread_continue(
            Provider::Anthropic,
            cont,
            "/v1/messages",
            "https://api.deepseek.com/anthropic",
            true,
            false,
            true
        ));
        assert!(!refuses_thread_continue(
            Provider::Anthropic,
            create,
            "/v1/messages",
            "https://api.deepseek.com/anthropic",
            true,
            false,
            false
        ));
    }

    #[test]
    fn local_upstream_detection() {
        assert!(is_local_upstream("http://localhost:8080"));
        assert!(is_local_upstream("http://127.0.0.1:4000/anthropic"));
        assert!(is_local_upstream("http://[::1]:4000"));
        assert!(!is_local_upstream("https://api.deepseek.com/anthropic"));
    }
}
