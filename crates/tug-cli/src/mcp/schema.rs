//! Tool definitions and strict argument validation for `tug mcp`.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy)]
pub(super) enum ArgKind {
    String,
    Integer,
    Number,
    Boolean,
    StringArray,
    Object,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PropSpec {
    pub(super) name: &'static str,
    pub(super) kind: ArgKind,
    pub(super) description: &'static str,
    pub(super) allowed: &'static [&'static str],
    pub(super) required: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ToolSpec {
    pub(super) name: &'static str,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    pub(super) write: bool,
    pub(super) props: &'static [PropSpec],
}

const fn prop(
    name: &'static str,
    kind: ArgKind,
    description: &'static str,
    required: bool,
) -> PropSpec {
    PropSpec {
        name,
        kind,
        description,
        allowed: &[],
        required,
    }
}

const fn enum_prop(
    name: &'static str,
    description: &'static str,
    allowed: &'static [&'static str],
    required: bool,
) -> PropSpec {
    PropSpec {
        name,
        kind: ArgKind::String,
        description,
        allowed,
        required,
    }
}

const EMPTY_PROPS: &[PropSpec] = &[];

const ACCOUNT_PROPS: &[PropSpec] = &[
    prop(
        "account",
        ArgKind::String,
        "Account display name, email, or numeric ID as get_status lists it",
        true,
    ),
    prop(
        "org",
        ArgKind::String,
        "Organization name or UUID to disambiguate accounts sharing a name",
        false,
    ),
];

const LIST_SESSIONS_PROPS: &[PropSpec] = &[
    prop(
        "account",
        ArgKind::String,
        "Optional account name or ID to filter sessions",
        false,
    ),
    prop(
        "org",
        ArgKind::String,
        "Optional organization filter",
        false,
    ),
];

const GET_USAGE_PROPS: &[PropSpec] = &[
    enum_prop(
        "by",
        "Grouping key",
        &["session", "account", "model", "client"],
        false,
    ),
    enum_prop("window", "Time window", &["5h", "7d", "30d", "all"], false),
    prop("limit", ArgKind::Integer, "Maximum rows to return", false),
];

const ENABLED_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "enabled",
        ArgKind::Boolean,
        "True to enable, false to disable",
        true,
    ),
];

const CORDONED_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "cordoned",
        ArgKind::Boolean,
        "True to cordon, false to uncordon",
        true,
    ),
];

const PRIORITY_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "priority",
        ArgKind::Integer,
        "Rotation priority (lower is preferred, default 0)",
        true,
    ),
];

const ROUTING_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "routing",
        ArgKind::String,
        "Proxy URL (`http`, `socks4`, `socks4a`, `socks5`, `socks5h`) or empty/`none`/`off`/`-` to clear",
        true,
    ),
];

const THRESHOLD_PROPS: &[PropSpec] = &[
    prop(
        "percent",
        ArgKind::Number,
        "Single threshold percentage (1-100) governing every bucket",
        false,
    ),
    prop(
        "buckets",
        ArgKind::Object,
        "Per-bucket percentage map (e.g. {\"unified7d\": 90, \"unified5h\": null})",
        false,
    ),
];

const DISTRIBUTION_PROPS: &[PropSpec] = &[enum_prop(
    "mode",
    "Session distribution mode",
    &["off", "even", "adaptive", "load"],
    true,
)];

const PROBE_INTERVAL_PROPS: &[PropSpec] = &[prop(
    "seconds",
    ArgKind::Integer,
    "Background quota probe interval in seconds (0 turns it off)",
    true,
)];

const WARMUP_PROPS: &[PropSpec] = &[
    prop(
        "seconds",
        ArgKind::Integer,
        "Periodic keep-warm interval in seconds (0 turns it off)",
        false,
    ),
    enum_prop(
        "mode",
        "Scheduled keep-warm mode",
        &["reset", "rolling"],
        false,
    ),
    prop("time", ArgKind::String, "Target wall time HH:MM", false),
    prop("timezone", ArgKind::String, "IANA timezone name", false),
];

const SET_ROUTE_PROPS: &[PropSpec] = &[
    prop("name", ArgKind::String, "Standing route name", true),
    prop(
        "match",
        ArgKind::StringArray,
        "Model ID glob patterns (e.g. [\"*opus*\"])",
        true,
    ),
    prop(
        "accounts",
        ArgKind::StringArray,
        "Preferred account names or IDs",
        false,
    ),
    enum_prop(
        "bucket",
        "Weekly bucket override",
        &["unified7d", "unified7d_sonnet", "unified7d_fable"],
        false,
    ),
    enum_prop(
        "color",
        "Optional TUI marker color",
        &["red", "green", "yellow", "blue", "magenta", "cyan"],
        false,
    ),
];

const REMOVE_ROUTE_PROPS: &[PropSpec] = &[prop(
    "name",
    ArgKind::String,
    "Standing route name to delete",
    true,
)];

const BLOCKED_MODELS_PROPS: &[PropSpec] = &[prop(
    "patterns",
    ArgKind::StringArray,
    "Model ID glob patterns to block across all roles (empty clears)",
    true,
)];

const CLIENT_MODE_PROPS: &[PropSpec] = &[enum_prop(
    "mode",
    "Default client mode",
    &["mitm", "base-url"],
    true,
)];

const PIN_SESSION_PROPS: &[PropSpec] = &[
    prop(
        "session",
        ArgKind::String,
        "Session ID, title substring, or \".\" for $CLAUDE_CODE_SESSION_ID / $CODEX_THREAD_ID",
        true,
    ),
    prop(
        "accounts",
        ArgKind::StringArray,
        "One or more account names or IDs to pin the session to",
        true,
    ),
    prop(
        "org",
        ArgKind::String,
        "Optional organization filter",
        false,
    ),
    prop(
        "soft",
        ArgKind::Boolean,
        "Soft preference (fallback allowed) instead of hard exclusive pin",
        false,
    ),
    prop(
        "models",
        ArgKind::StringArray,
        "Optional model glob patterns narrowing the pin",
        false,
    ),
    prop(
        "for_duration",
        ArgKind::String,
        "Optional TTL duration such as \"30m\" or \"2h\"",
        false,
    ),
    enum_prop(
        "on_unavailable",
        "Policy when pinned accounts cannot serve",
        &["wait", "fail", "pool"],
        false,
    ),
];

const UNPIN_SESSION_PROPS: &[PropSpec] = &[
    prop(
        "session",
        ArgKind::String,
        "Session ID, title substring, or \".\" for $CLAUDE_CODE_SESSION_ID / $CODEX_THREAD_ID",
        true,
    ),
    prop(
        "models",
        ArgKind::StringArray,
        "Optional model glob patterns to unpin",
        false,
    ),
];

const RESERVE_ACCOUNT_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "session",
        ArgKind::String,
        "Session ID, title, or \".\" (default \".\")",
        false,
    ),
    prop(
        "models",
        ArgKind::StringArray,
        "Optional model glob patterns to reserve on the account",
        false,
    ),
    prop(
        "overflow",
        ArgKind::Boolean,
        "Allow other sessions to overflow onto the reserved account when idle",
        false,
    ),
    prop(
        "permanent",
        ArgKind::Boolean,
        "Keep the reservation until explicitly cleared",
        false,
    ),
    prop(
        "for_duration",
        ArgKind::String,
        "Optional TTL duration such as \"2h\"",
        false,
    ),
];

const UNRESERVE_ACCOUNT_PROPS: &[PropSpec] = &[
    ACCOUNT_PROPS[0],
    ACCOUNT_PROPS[1],
    prop(
        "session",
        ArgKind::String,
        "Optional session ID or \".\" narrowing which reservation to clear",
        false,
    ),
    prop(
        "models",
        ArgKind::StringArray,
        "Optional model glob patterns narrowing which reservation to clear",
        false,
    ),
];

const HOLD_MODEL_PROPS: &[PropSpec] = &[
    prop(
        "session",
        ArgKind::String,
        "Session ID, title substring, or \".\" for $CLAUDE_CODE_SESSION_ID / $CODEX_THREAD_ID",
        true,
    ),
    prop(
        "models",
        ArgKind::StringArray,
        "Model glob patterns to hold (main task) or block (with never: true)",
        false,
    ),
    prop(
        "never",
        ArgKind::Boolean,
        "Block the listed models across all roles including subagents",
        false,
    ),
    prop(
        "clear",
        ArgKind::Boolean,
        "Clear any existing model hold on this session",
        false,
    ),
    prop(
        "for_duration",
        ArgKind::String,
        "Optional TTL duration such as \"1h\"",
        false,
    ),
];

pub(super) const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "get_status",
        title: "Fleet status",
        description: "Running proxy overview: server version, proxy address, drain state, active \
            sessions, and each account's priority, health, cordon state, and quota windows.",
        write: false,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "get_quota",
        title: "Fleet quota",
        description: "Per-account quota utilization, reset times, and weighted pool totals from \
            observed readings without contacting upstream.",
        write: false,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "get_settings",
        title: "Rotation settings",
        description: "Safe rotation settings in force (switch thresholds, distribution mode, \
            probe and keep-warm settings, default client mode, and standing routes). Never \
            returns credentials or API keys.",
        write: false,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "list_sessions",
        title: "List sessions",
        description: "Active and recent client sessions tracked by the proxy, optionally filtered \
            to one account.",
        write: false,
        props: LIST_SESSIONS_PROPS,
    },
    ToolSpec {
        name: "list_rules",
        title: "List rules and reservations",
        description: "Active session, launch, profile, and standing routing rules plus account \
            reservations.",
        write: false,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "get_usage",
        title: "Persisted usage summary",
        description: "Persisted request, token, prompt-cache, and estimated USD cost totals \
            grouped by session, account, model, or client.",
        write: false,
        props: GET_USAGE_PROPS,
    },
    ToolSpec {
        name: "switch_account",
        title: "Switch account",
        description: "Make one account the current preferred account for its provider.",
        write: true,
        props: ACCOUNT_PROPS,
    },
    ToolSpec {
        name: "reload_config",
        title: "Reload config",
        description: "Re-read config.toml and apply hot-reloadable settings live.",
        write: true,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "probe_quota",
        title: "Probe quota",
        description: "Run an immediate zero-spend quota probe across accounts.",
        write: true,
        props: EMPTY_PROPS,
    },
    ToolSpec {
        name: "set_account_enabled",
        title: "Enable or disable account",
        description: "Take an account out of rotation or put it back (clearing errors).",
        write: true,
        props: ENABLED_PROPS,
    },
    ToolSpec {
        name: "set_account_cordoned",
        title: "Cordon or uncordon account",
        description: "Stop sending new conversations to an account while existing ones finish, or \
            uncordon it.",
        write: true,
        props: CORDONED_PROPS,
    },
    ToolSpec {
        name: "release_account_pins",
        title: "Release account conversation pins",
        description: "Release conversation placements pinned to an account so they re-balance on \
            their next request.",
        write: true,
        props: ACCOUNT_PROPS,
    },
    ToolSpec {
        name: "set_account_priority",
        title: "Set account priority",
        description: "Set an account's rotation priority (lower is preferred) in config.toml.",
        write: true,
        props: PRIORITY_PROPS,
    },
    ToolSpec {
        name: "set_account_routing",
        title: "Set or clear account routing",
        description: "Pin one account's egress to its own proxy (`http`, `socks4`, `socks4a`, \
            `socks5`, `socks5h`) so every connection for it tunnels through that proxy and \
            bypasses the fleet upstream proxy and sx.org. Pass an empty string, `none`, `off`, \
            or `-` to clear it back to fleet egress.",
        write: true,
        props: ROUTING_PROPS,
    },
    ToolSpec {
        name: "remove_account",
        title: "Remove account",
        description: "Remove an account and its stored credentials from the pool.",
        write: true,
        props: ACCOUNT_PROPS,
    },
    ToolSpec {
        name: "set_threshold",
        title: "Set switch threshold",
        description: "Set the pool switch threshold as a single percent (1-100) or per-bucket map.",
        write: true,
        props: THRESHOLD_PROPS,
    },
    ToolSpec {
        name: "set_distribution",
        title: "Set session distribution",
        description: "Set pool.distribute_sessions (off, even, adaptive, or load).",
        write: true,
        props: DISTRIBUTION_PROPS,
    },
    ToolSpec {
        name: "set_probe_interval",
        title: "Set quota probe interval",
        description: "Set pool.quota_probe_seconds (0 turns periodic probing off).",
        write: true,
        props: PROBE_INTERVAL_PROPS,
    },
    ToolSpec {
        name: "set_warmup",
        title: "Set keep-warm",
        description: "Set periodic keep-warm interval in seconds or a reset/rolling schedule.",
        write: true,
        props: WARMUP_PROPS,
    },
    ToolSpec {
        name: "set_route",
        title: "Add or replace standing route",
        description: "Upsert a named standing route matching model globs to preferred accounts.",
        write: true,
        props: SET_ROUTE_PROPS,
    },
    ToolSpec {
        name: "remove_route",
        title: "Remove standing route",
        description: "Delete a named standing route from config.toml.",
        write: true,
        props: REMOVE_ROUTE_PROPS,
    },
    ToolSpec {
        name: "set_blocked_models",
        title: "Set blocked models",
        description: "Replace the standing blocked-models rule refusing matching model patterns.",
        write: true,
        props: BLOCKED_MODELS_PROPS,
    },
    ToolSpec {
        name: "set_client_mode",
        title: "Set default client mode",
        description: "Set proxy.default_client_mode to mitm or base-url.",
        write: true,
        props: CLIENT_MODE_PROPS,
    },
    ToolSpec {
        name: "pin_session",
        title: "Pin session to account(s)",
        description: "Pin a session (including \".\" via $CLAUDE_CODE_SESSION_ID or \
                      $CODEX_THREAD_ID) to one or more \
            accounts, hard or soft, optionally scoped by model patterns and duration.",
        write: true,
        props: PIN_SESSION_PROPS,
    },
    ToolSpec {
        name: "unpin_session",
        title: "Unpin session",
        description: "Remove pin constraints from a session (including \".\").",
        write: true,
        props: UNPIN_SESSION_PROPS,
    },
    ToolSpec {
        name: "reserve_account",
        title: "Reserve account for session",
        description: "Reserve an account (or specific models on it) exclusively or with overflow \
            for a session (default \".\" via $CLAUDE_CODE_SESSION_ID or $CODEX_THREAD_ID).",
        write: true,
        props: RESERVE_ACCOUNT_PROPS,
    },
    ToolSpec {
        name: "unreserve_account",
        title: "Clear account reservation",
        description: "Remove a reservation from an account.",
        write: true,
        props: UNRESERVE_ACCOUNT_PROPS,
    },
    ToolSpec {
        name: "hold_model",
        title: "Hold or block models for a session",
        description: "Hold a session's main task to specific model patterns, block models across \
            all roles (never: true), or clear the session's model hold (clear: true).",
        write: true,
        props: HOLD_MODEL_PROPS,
    },
];

pub(super) fn list(full: bool) -> Vec<Value> {
    TOOLS
        .iter()
        .filter(|tool| full || !tool.write)
        .map(describe)
        .collect()
}

pub(super) fn find(name: &str, full: bool) -> Option<&'static ToolSpec> {
    TOOLS
        .iter()
        .find(|tool| tool.name == name && (full || !tool.write))
}

fn describe(tool: &ToolSpec) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for p in tool.props {
        properties.insert(p.name.to_owned(), prop_schema(p));
        if p.required {
            required.push(Value::String(p.name.to_owned()));
        }
    }
    let mut input_schema = Map::new();
    input_schema.insert("type".to_owned(), Value::String("object".to_owned()));
    input_schema.insert("properties".to_owned(), Value::Object(properties));
    if !required.is_empty() {
        input_schema.insert("required".to_owned(), Value::Array(required));
    }
    input_schema.insert("additionalProperties".to_owned(), Value::Bool(false));
    json!({
        "name": tool.name,
        "title": tool.title,
        "description": tool.description,
        "inputSchema": Value::Object(input_schema),
        "annotations": {
            "readOnlyHint": !tool.write,
        },
    })
}

fn prop_schema(p: &PropSpec) -> Value {
    let mut obj = Map::new();
    match p.kind {
        ArgKind::String => {
            obj.insert("type".to_owned(), Value::String("string".to_owned()));
        }
        ArgKind::Integer => {
            obj.insert("type".to_owned(), Value::String("integer".to_owned()));
        }
        ArgKind::Number => {
            obj.insert("type".to_owned(), Value::String("number".to_owned()));
        }
        ArgKind::Boolean => {
            obj.insert("type".to_owned(), Value::String("boolean".to_owned()));
        }
        ArgKind::StringArray => {
            obj.insert("type".to_owned(), Value::String("array".to_owned()));
            obj.insert("items".to_owned(), json!({ "type": "string" }));
        }
        ArgKind::Object => {
            obj.insert("type".to_owned(), Value::String("object".to_owned()));
        }
    }
    obj.insert(
        "description".to_owned(),
        Value::String(p.description.to_owned()),
    );
    if !p.allowed.is_empty() {
        obj.insert(
            "enum".to_owned(),
            Value::Array(
                p.allowed
                    .iter()
                    .map(|s| Value::String((*s).to_owned()))
                    .collect(),
            ),
        );
    }
    Value::Object(obj)
}

/// Validates `args` against `tool`'s declared properties.
pub(super) fn validate_args(tool: &ToolSpec, args: &Map<String, Value>) -> Option<String> {
    for key in args.keys() {
        if !tool.props.iter().any(|p| p.name == key) {
            return Some(format!("{} takes no argument \"{key}\"", tool.name));
        }
    }
    for p in tool.props {
        let Some(value) = args.get(p.name) else {
            if p.required {
                return Some(format!("{} needs \"{}\"", tool.name, p.name));
            }
            continue;
        };
        if let Some(err) = check_prop_value(p, value) {
            return Some(err);
        }
    }
    None
}

fn check_prop_value(p: &PropSpec, value: &Value) -> Option<String> {
    let ok = match p.kind {
        ArgKind::String => value.is_string(),
        ArgKind::Integer => value.as_i64().is_some(),
        ArgKind::Number => value.as_f64().is_some(),
        ArgKind::Boolean => value.is_boolean(),
        ArgKind::StringArray => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string)),
        ArgKind::Object => value.is_object(),
    };
    if !ok {
        let expected = match p.kind {
            ArgKind::String => "of type string",
            ArgKind::Integer => "of type integer",
            ArgKind::Number => "of type number",
            ArgKind::Boolean => "of type boolean",
            ArgKind::StringArray => "a list of strings",
            ArgKind::Object => "of type object",
        };
        return Some(format!("\"{}\" must be {expected}", p.name));
    }
    if !p.allowed.is_empty()
        && let Some(s) = value.as_str()
        && !p.allowed.contains(&s)
    {
        return Some(format!(
            "\"{}\" must be one of: {}",
            p.name,
            p.allowed.join(", ")
        ));
    }
    None
}
