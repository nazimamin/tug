//! `tug mcp` stdio JSON-RPC 2.0 tests: framing, read-scope default, full-scope
//! write tools, strict schema validation, audit logging, and D3/G6 session
//! rules.

use std::io::Cursor;

use serde_json::{Value, json};
use tug_cli::Exit;
use tug_protocol::{
    AccountChoiceKind, AddedRule, ModelChoiceKind, OnUnavailable, ReservationList, ReserveOthers,
    Rule, RuleAccounts, RuleEnd, RuleList, RuleModel, RuleReservation, RuleScope, RuleWhen,
    RulesChanged, SettingsChanged, Switched, UsageGroupBy, UsageSummary, UsageTotals, UsageWindow,
};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{
    ALT, HOUR, MINUTE, WORK, accounts, at, no_sessions, plain, reference, server, status_sessions,
    text,
};
use crate::rules::sample_quota_summary;
use crate::support::{Streams, World};

const SESSION_ID: &str = "3f2a1b9c-0000-4000-8000-000000000001";

async fn run_mcp(world: &World, args: &[&str], lines: &[&str]) -> (Exit, Vec<Value>, Vec<String>) {
    let mut payload = String::new();
    for line in lines {
        payload.push_str(line);
        payload.push('\n');
    }
    let streams = Streams::default();
    let ran = world
        .run_typing(
            args,
            Cursor::new(payload.into_bytes()),
            false,
            &streams,
            false,
        )
        .await;
    let replies = ran
        .out
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    (ran.exit, replies, ran.err)
}

fn sample_usage() -> UsageSummary {
    UsageSummary {
        window: UsageWindow::SevenDay,
        group_by: UsageGroupBy::Session,
        totals: UsageTotals {
            requests: 0,
            tokens: 0,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_creation: 0,
            cost_micro: 0,
            unpriced_requests: 0,
        },
        rows: Vec::new(),
        next_cursor: None,
    }
}

fn sample_rule(id: &str) -> Rule {
    Rule {
        id: text(id),
        scope: RuleScope::Session {
            session: text(SESSION_ID),
        },
        when: RuleWhen {
            provider: None,
            models: vec![text("*opus*")],
        },
        accounts: Some(RuleAccounts {
            kind: AccountChoiceKind::Only,
            accounts: vec![reference(WORK, "work")],
        }),
        model: Some(RuleModel {
            kind: ModelChoiceKind::Only,
            patterns: vec![text("*opus*")],
        }),
        reserve: Some(RuleReservation {
            account: reference(WORK, "work"),
            models: Vec::new(),
            others: ReserveOthers::Never,
            permanent: false,
        }),
        bucket: None,
        on_unavailable: Some(OnUnavailable::Wait),
        ends: RuleEnd::At { at: at(HOUR) },
        created_at: at(-MINUTE),
        last_seen_at: at(-MINUTE),
        shadowed: false,
        target: None,
        color: None,
    }
}

#[tokio::test]
async fn mcp_framing_and_read_scope_defaults() {
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/quota", &sample_quota_summary())
            .json("GET /v1/settings", &settings())
            .json("GET /v1/sessions", &no_sessions())
            .json(
                "GET /v1/rules",
                &RuleList {
                    rules: Vec::new(),
                    last_event: text("7f3a09c2:4800"),
                },
            )
            .json(
                "GET /v1/reservations",
                &ReservationList {
                    reservations: Vec::new(),
                    last_event: text("7f3a09c2:4800"),
                },
            )
            .json("GET /v1/usage?by=session&window=7d", &sample_usage()),
    );

    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        r#"not json"#,
        r#"{"jsonrpc":"1.0","id":3,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"no/such"}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"switch_account","arguments":{"account":"work"}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"pin_session","arguments":{"session":".","accounts":["work"]}}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_status"}}"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"get_quota"}}"#,
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"get_settings"}}"#,
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"list_sessions"}}"#,
        r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"list_rules"}}"#,
        r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"get_usage","arguments":{"by":"session","window":"7d"}}}"#,
    ];
    let (exit, replies, err) = run_mcp(&world, &["mcp"], &input).await;
    assert_eq!(exit, Exit::SUCCESS, "{err:?}");
    // 15 input lines minus 1 silent notification = 14 replies.
    assert_eq!(replies.len(), 14);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "tug");
    assert_eq!(replies[1]["result"], json!({}));
    assert_eq!(replies[2]["error"]["code"], -32700);
    assert_eq!(replies[3]["error"]["code"], -32600);
    assert_eq!(replies[4]["error"]["code"], -32601);

    let tools = replies[5]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "get_status",
            "get_quota",
            "get_settings",
            "list_sessions",
            "list_rules",
            "get_usage",
        ]
    );
    assert!(tools.iter().all(|t| {
        t["annotations"]["readOnlyHint"] == json!(true)
            && t["inputSchema"]["additionalProperties"] == json!(false)
    }));

    // Write tools refused under default read scope.
    assert_eq!(replies[6]["error"]["code"], -32602);
    assert_eq!(replies[7]["error"]["code"], -32602);

    // All 6 read tools succeed with structuredContent.
    for reply in &replies[8..14] {
        assert!(reply["error"].is_null(), "{reply}");
        assert!(reply["result"]["isError"].is_null(), "{reply}");
        assert!(reply["result"]["structuredContent"].is_object(), "{reply}");
    }
    assert!(err.is_empty(), "read tools must not audit-log: {err:?}");
}

#[tokio::test]
async fn mcp_full_scope_validates_audits_and_runs_d3_g6_session_rules() {
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", SESSION_ID);
    let mut routed_work = plain(WORK, "work", 0);
    routed_work.routing = Some(text("socks5h://alice:***@10.0.0.5:1080"));
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/sessions", &status_sessions())
            .json(&format!("PUT /v1/accounts/{WORK}/routing"), &routed_work)
            .json(
                &format!("POST /v1/accounts/{ALT}/switch"),
                &Switched {
                    account: plain(ALT, "alt", 1),
                    eligible: true,
                    reason: None,
                    outranked_by: None,
                },
            )
            .json(
                "PATCH /v1/settings",
                &SettingsChanged {
                    settings: settings(),
                    accounts: Vec::new(),
                    dropped: Vec::new(),
                },
            )
            .status(
                "POST /v1/rules",
                201,
                &AddedRule {
                    rule: sample_rule("r-200"),
                    session_seen: Some(true),
                },
            )
            .json("POST /v1/rules/unpin", &RulesChanged { changed: 1 })
            .json("POST /v1/rules/unreserve", &RulesChanged { changed: 1 })
            .json(
                "POST /v1/rules/clear-model-hold",
                &RulesChanged { changed: 1 },
            ),
    );

    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        // Invalid args -> tool-level isError (self-correctable).
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"switch_account","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"switch_account","arguments":{"account":"spare","extra":true}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"set_distribution","arguments":{"mode":"chaos"}}}"#,
        // Operational writes + D3/G6 session rule tools using "." via CLAUDE_CODE_SESSION_ID.
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"switch_account","arguments":{"account":"alt"}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"set_blocked_models","arguments":{"patterns":["*haiku*"]}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"pin_session","arguments":{"session":".","accounts":["work"],"models":["*opus*"],"for_duration":"1h"}}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"hold_model","arguments":{"session":".","models":["*opus*"]}}}"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"reserve_account","arguments":{"account":"work","session":".","overflow":true}}}"#,
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"unreserve_account","arguments":{"account":"work","session":"."}}}"#,
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"unpin_session","arguments":{"session":"."}}}"#,
        r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"hold_model","arguments":{"session":".","clear":true}}}"#,
        // Per-account routing write + malformed password audit-redaction check.
        r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"set_account_routing","arguments":{"account":"work","routing":"socks5h://alice:SUPERSECRET@10.0.0.5:1080"}}}"#,
        r#"{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"set_account_routing","arguments":{"account":"work","routing":"https://alice:BAD@PASS@10.0.0.5:443"}}}"#,
    ];
    let (exit, replies, err) = run_mcp(&world, &["mcp", "--scope", "full"], &input).await;
    assert_eq!(exit, Exit::SUCCESS, "{err:?}");
    assert_eq!(replies.len(), 14);

    let tools = replies[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 28);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"set_account_routing"));
    for forbidden in [
        "add_account",
        "get_credentials",
        "set_client_keys",
        "set_scope",
    ] {
        assert!(!names.contains(&forbidden), "must not expose {forbidden}");
    }

    // Argument validation returns tool-level isError: true.
    for reply in &replies[1..4] {
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
    }
    // Every valid write tool call succeeded (including set_account_routing #13).
    for reply in &replies[4..13] {
        assert!(reply["error"].is_null(), "{reply}");
        assert!(reply["result"]["isError"].is_null(), "{reply}");
        assert!(reply["result"]["structuredContent"].is_object(), "{reply}");
    }
    // Malformed scheme `https://` returned tool-level isError without leaking password.
    assert_eq!(
        replies[13]["result"]["isError"],
        json!(true),
        "{}",
        replies[13]
    );
    let all_replies = serde_json::to_string(&replies).unwrap();
    assert!(!all_replies.contains("SUPERSECRET"), "{all_replies}");
    assert!(!all_replies.contains("BAD@PASS"), "{all_replies}");

    // Audit lines logged to stderr for all 10 write calls; passwords always masked.
    assert_eq!(err.len(), 10, "{err:?}");
    assert!(err[0].starts_with("tug mcp: switch_account "), "{err:?}");
    assert!(err[2].starts_with("tug mcp: pin_session "), "{err:?}");
    assert!(err[4].starts_with("tug mcp: reserve_account "), "{err:?}");
    assert!(
        err[8].starts_with("tug mcp: set_account_routing "),
        "{err:?}"
    );
    assert!(
        err[8].contains("socks5h://alice:***@10.0.0.5:1080"),
        "{err:?}"
    );
    assert!(
        err[9].starts_with("tug mcp: set_account_routing refused"),
        "{err:?}"
    );
    for line in &err {
        assert!(
            !line.contains("SUPERSECRET"),
            "password leaked in audit: {line}"
        );
        assert!(
            !line.contains("BAD@PASS"),
            "malformed password leaked in audit: {line}"
        );
    }

    let sent = fake.sent();
    let routes = &sent.routes;
    assert!(routes.contains(&format!("POST /v1/accounts/{ALT}/switch")));
    assert!(routes.contains(&format!("PUT /v1/accounts/{WORK}/routing")));
    assert!(routes.contains(&"PATCH /v1/settings".to_owned()));
    assert!(routes.contains(&"POST /v1/rules".to_owned()));
    assert!(routes.contains(&"POST /v1/rules/unpin".to_owned()));
    assert!(routes.contains(&"POST /v1/rules/unreserve".to_owned()));
    assert!(routes.contains(&"POST /v1/rules/clear-model-hold".to_owned()));
}
