//! `tug mcp`: zero-dependency newline-delimited JSON-RPC 2.0 Model Context
//! Protocol server over stdin and stdout.
//!
//! Talks to the local `tug serve` instance exclusively through `tug-client`
//! over the `0600` Unix control socket. Defaults to `--scope read` (read-only
//! inspection tools). Write tools require explicit `--scope full` and are
//! serialized and audit-logged to stderr.

mod schema;
mod tools;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tug_protocol::Text;

use crate::cli::{McpArgs, McpScope};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

const SUPPORTED_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const INSTRUCTIONS: &str = "Manages a running Tug proxy: the fleet of upstream accounts it \
    rotates across, their quota, active sessions, rules, and rotation settings. Call \
    get_status before changing anything that names an account.";

pub(crate) async fn run(args: &McpArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let full = matches!(args.scope, McpScope::Full);
    let mut input = context.take_input();
    let (tx, mut rx) = mpsc::channel::<String>(16);
    let reader = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        loop {
            line.clear();
            match input.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && tx.blocking_send(trimmed.to_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    while let Some(raw_line) = rx.recv().await {
        if let Some(reply) = handle_line(&raw_line, &client, full, context).await {
            let mut bytes = serde_json::to_vec(&reply).unwrap_or_else(|_| b"{}".to_vec());
            bytes.push(b'\n');
            context.write_raw(&bytes);
        }
    }

    let _ = reader.await;
    Ok(Exit::SUCCESS)
}

async fn handle_line(
    raw: &str,
    client: &tug_client::Client,
    full: bool,
    context: &mut Context,
) -> Option<Value> {
    let message: Value = match serde_json::from_str(raw) {
        Ok(val) => val,
        Err(_) => return Some(rpc_error(Value::Null, PARSE_ERROR, "Parse error")),
    };
    let Some(obj) = message.as_object() else {
        return Some(rpc_error(Value::Null, INVALID_REQUEST, "Invalid Request"));
    };
    let id = obj.get("id").cloned();
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !obj.get("method").is_some_and(Value::is_string)
    {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "Invalid Request",
        ));
    }
    let Some(id) = id.filter(|v| !v.is_null()) else {
        // Notification (such as `notifications/initialized`): never send a reply.
        return None;
    };
    let method = obj
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = obj
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let reply = match dispatch(method, &params, client, full, context).await {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, msg)) => rpc_error(id, code, &msg),
    };
    Some(reply)
}

async fn dispatch(
    method: &str,
    params: &Map<String, Value>,
    client: &tug_client::Client,
    full: bool,
    context: &mut Context,
) -> Result<Value, (i64, String)> {
    match method {
        "ping" => Ok(json!({})),
        "initialize" => Ok(initialize_reply(params)),
        "tools/list" => Ok(json!({ "tools": schema::list(full) })),
        "tools/call" => call_tool(params, client, full, context).await,
        _ => Err((METHOD_NOT_FOUND, format!("Method not found: {method}"))),
    }
}

fn initialize_reply(params: &Map<String, Value>) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .unwrap_or(SUPPORTED_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "tug",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

async fn call_tool(
    params: &Map<String, Value>,
    client: &tug_client::Client,
    full: bool,
    context: &mut Context,
) -> Result<Value, (i64, String)> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((
            INVALID_PARAMS,
            "tools/call needs a tool name and, when given, an object of arguments".to_owned(),
        ));
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err((
                INVALID_PARAMS,
                "tools/call needs a tool name and, when given, an object of arguments".to_owned(),
            ));
        }
    };
    let Some(spec) = schema::find(name, full) else {
        return Err((INVALID_PARAMS, format!("Unknown tool: {name}")));
    };
    if let Some(problem) = schema::validate_args(spec, &args) {
        return Ok(tool_error(&problem));
    }
    match tools::execute(spec.name, &args, client, context).await {
        Ok(value) => {
            if spec.write {
                audit_write(context, spec.name, &args, None);
            }
            let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": value,
            }))
        }
        Err(message) => {
            if spec.write {
                audit_write(context, spec.name, &args, Some(&message));
            }
            Ok(tool_error(&message))
        }
    }
}

fn audit_write(
    context: &mut Context,
    tool: &'static str,
    args: &Map<String, Value>,
    error: Option<&str>,
) {
    // Mask any proxy password in `routing` before serializing, even on
    // malformed URLs.
    let raw_args = if args.contains_key("routing") {
        let mut scrubbed = args.clone();
        if let Some(Value::String(raw)) = scrubbed.get("routing").cloned() {
            scrubbed.insert(
                "routing".to_owned(),
                Value::String(tug_config::mask_routing_url(&raw)),
            );
        }
        serde_json::to_string(&scrubbed).unwrap_or_else(|_| "{}".to_owned())
    } else {
        serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned())
    };
    let summary = Text::new(&raw_args);
    let line = match error {
        None => Line::of("tug mcp: ").word(tool).word(" ").text(&summary),
        Some(err) => Line::of("tug mcp: ")
            .word(tool)
            .word(" refused (")
            .text(&Text::new(err))
            .word("): ")
            .text(&summary),
    };
    context.say(&line);
}

fn tool_error(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}
