//! CLI tests and snapshots: API-key accounts (`tug login --api-key`, `tug
//! accounts set-key`, `tug threshold --tokens/--requests`, `tug status` API-key
//! rows, and secret non-leakage).

use std::io::Cursor;

use clap::Parser;
use tug_cli::Exit;
use tug_protocol::{
    Account, AccountList, AddAccount, ApiQuota, AuthKind, CannotServe, Login, Provider, Quota,
    ReplaceCredential, SettingsChanged, SettingsEdit, SettingsPatch, ThresholdKey, Thresholds,
    Timestamp,
};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{
    MINUTE, NOW, WORK, account_list, accounts, at, no_sessions, plain, server, text, work,
};
use crate::snapshot::snapshot;
use crate::support::{Streams, World};

const API_ID: u64 = 1_795_858_200_050;
const API_KEY_SECRET: &str = "sk-ant-api03-MARKED-SECRET-KEY-9876543210";
const API_KEY_ROTATED: &str = "sk-ant-api03-MARKED-ROTATED-KEY-0123456789";

fn api_key_account(name: &str, priority: i32) -> Account {
    Account {
        id: API_ID,
        name: text(name),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::ApiKey,
        priority,
        login: Some(Login {
            expires_at: Timestamp::from_unix_millis(0).unwrap(),
            refresh_expires_at: None,
            renewed_at: None,
            renewable: false,
            long_lived: false,
            held_until: None,
            unsaved: false,
        }),
        ..plain(API_ID, name, priority)
    }
}

#[tokio::test]
async fn login_api_key_auto_names_sets_default_priority_and_never_echoes_secret() {
    let world = World::new();
    let existing = AccountList {
        accounts: vec![work(), api_key_account("api-1", 100)],
        last_event: text("7f3a09c2:20"),
    };
    let created = api_key_account("api-2", 100);
    let fake = world.serve(Replies::new().json("GET /v1/accounts", &existing).status(
        "POST /v1/accounts",
        201,
        &created,
    ));

    let streams = Streams::default();
    let ran = world
        .run_typing(
            &["login", "--api-key"],
            Cursor::new(format!("{API_KEY_SECRET}\n")),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{:?}", ran.err);
    assert!(ran.err.is_empty(), "{:?}", ran.err);
    assert!(!ran.out.contains("MARKED-SECRET"));
    assert!(!ran.out.contains("sk-ant-"));
    snapshot("login-api-key.txt", &ran.out);

    let sent: Vec<AddAccount> = fake.sent().bodies("POST /v1/accounts");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].name, "api-2");
    assert_eq!(sent[0].provider, Provider::Anthropic);
    assert_eq!(sent[0].auth_kind, AuthKind::ApiKey);
    assert_eq!(sent[0].priority, Some(100));
    assert_eq!(sent[0].credential.access_token.expose(), API_KEY_SECRET);
    assert!(sent[0].credential.refresh_token.is_none());
    drop(fake);

    // `--api` alias with explicit `--name`, `--priority`, and `--json`.
    let world_json = World::new();
    let custom = api_key_account("prod-key", 10);
    let fake_json = world_json.serve(Replies::new().json("GET /v1/accounts", &existing).status(
        "POST /v1/accounts",
        201,
        &custom,
    ));
    let streams = Streams::default();
    let ran_json = world_json
        .run_typing(
            &[
                "login",
                "--api",
                "--name",
                "prod-key",
                "--priority",
                "10",
                "--json",
            ],
            Cursor::new(format!("{API_KEY_SECRET}\n")),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran_json.exit, Exit::SUCCESS, "{:?}", ran_json.err);
    assert!(!ran_json.out.contains("MARKED-SECRET"));
    snapshot("login-api-key.json", &ran_json.out);
    let sent_json: Vec<AddAccount> = fake_json.sent().bodies("POST /v1/accounts");
    assert_eq!(sent_json[0].name, "prod-key");
    assert_eq!(sent_json[0].priority, Some(10));
    drop(fake_json);

    // Empty stdin fails cleanly without sending POST /v1/accounts.
    let world_empty = World::new();
    let fake_empty = world_empty.serve(Replies::new().json("GET /v1/accounts", &existing));
    let streams = Streams::default();
    let empty = world_empty
        .run_typing(
            &["login", "--api-key"],
            Cursor::new(b"\n".to_vec()),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(empty.exit, Exit::FAILURE);
    assert_eq!(empty.err, ["tug: no API key was entered."]);
    assert_eq!(fake_empty.sent().routes, ["GET /v1/accounts"]);
}

#[tokio::test]
async fn accounts_set_key_rotates_api_key_and_refuses_oauth_with_conflict() {
    let world = World::new();
    let api = api_key_account("api-1", 100);
    let list = AccountList {
        accounts: vec![work(), api.clone()],
        last_event: text("7f3a09c2:21"),
    };
    let put_route = format!("PUT /v1/accounts/{API_ID}/credential");
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &list)
            .json(&put_route, &api),
    );

    // OAuth account is refused with Exit::CONFLICT (4) before prompting.
    let streams = Streams::default();
    let oauth_err = world
        .run_typing(
            &["accounts", "set-key", "work"],
            Cursor::new(format!("{API_KEY_ROTATED}\n")),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(oauth_err.exit, Exit::CONFLICT);
    assert!(oauth_err.err[0].contains("uses OAuth, not an API key"));

    // API-key account succeeds, prints confirmation without key, sends PUT.
    let streams = Streams::default();
    let rotated = world
        .run_typing(
            &["accounts", "set-key", "api-1"],
            Cursor::new(format!("{API_KEY_ROTATED}\n")),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(rotated.exit, Exit::SUCCESS, "{:?}", rotated.err);
    assert!(!rotated.out.contains("MARKED-ROTATED"));
    assert!(!rotated.out.contains("sk-ant-"));
    snapshot("accounts-set-key.txt", &rotated.out);

    let bodies: Vec<ReplaceCredential> = fake.sent().bodies(&put_route);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0].api_key.expose(), API_KEY_ROTATED);

    // `--json` prints the updated account verbatim.
    let streams = Streams::default();
    let rotated_json = world
        .run_typing(
            &["accounts", "set-key", "api-1", "--json"],
            Cursor::new(format!("{API_KEY_ROTATED}\n")),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(rotated_json.exit, Exit::SUCCESS, "{:?}", rotated_json.err);
    assert!(!rotated_json.out.contains("MARKED-ROTATED"));
    snapshot("accounts-set-key.json", &rotated_json.out);
}

#[tokio::test]
async fn threshold_tokens_and_requests_flags_edit_settings() {
    let world = World::new();
    let mut after = settings();
    after.pool.switch_threshold = Thresholds::from_iter([
        (ThresholdKey::Default, 0.98),
        (ThresholdKey::Tokens, 0.9),
        (ThresholdKey::Requests, 0.85),
    ]);
    let reply = SettingsChanged {
        settings: after,
        dropped: Vec::new(),
        accounts: Vec::new(),
    };
    let fake = world.serve(Replies::new().json("PATCH /v1/settings", &reply));

    let ran = world
        .run(&["threshold", "--tokens", "90", "--requests", "85"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{:?}", ran.err);
    snapshot("threshold-api.txt", &ran.out);

    let patches: Vec<SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert_eq!(
        patches[0].edits,
        [
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Tokens,
                ratio: 0.9,
            },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Requests,
                ratio: 0.85,
            },
        ]
    );
}

#[tokio::test]
async fn status_and_accounts_render_api_key_limits_and_401_cooldown() {
    let world = World::new();
    let mut api_active = api_key_account("api-1", 100);
    api_active.quota = Quota {
        api: Some(ApiQuota {
            tokens_limit: Some(100_000),
            tokens_remaining: Some(25_000),
            requests_limit: Some(50),
            requests_remaining: Some(40),
            resets_at: Some(at(45_000)),
            ..ApiQuota::default()
        }),
        ..Quota::default()
    };
    let mut api_rejected = api_key_account("api-bad", 101);
    api_rejected.id = API_ID + 1;
    api_rejected.credential_until = Some(at(5 * MINUTE));
    api_rejected.credential_rejections = 2;
    api_rejected.cannot_serve = Some(CannotServe::Credential);

    let accounts = AccountList {
        accounts: vec![work(), api_active, api_rejected],
        last_event: text("7f3a09c2:22"),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &accounts)
            .json("GET /v1/sessions", &no_sessions()),
    );

    let status_out = world.run(&["status", "--color", "never"]).await;
    assert_eq!(status_out.exit, Exit::SUCCESS, "{:?}", status_out.err);
    assert!(
        status_out
            .out
            .contains("api-1 (anthropic, api_key, prio 100)")
    );
    assert!(status_out.out.contains("Tokens"));
    assert!(status_out.out.contains("Requests"));
    assert!(
        status_out
            .out
            .contains("API key rejected (401), retry in 5m")
    );
    assert!(!status_out.out.contains("waiting for profile backfill"));
    snapshot("status-api-key.txt", &status_out.out);

    let list_out = world.run(&["accounts", "-v"]).await;
    assert_eq!(list_out.exit, Exit::SUCCESS, "{:?}", list_out.err);
    assert!(
        list_out
            .out
            .contains("api-1 (anthropic, api_key)  prio 100")
    );
    assert!(list_out.out.contains("Auth:  API key"));
    assert!(!list_out.out.contains("unidentified"));
    let _ = account_list();
}

#[tokio::test]
async fn accounts_models_sets_clears_renders_and_edits_offline() {
    let mut restricted = api_key_account("fable-api", 100);
    restricted.allowed_models = vec![text("*fable*")];
    let cleared = api_key_account("fable-api", 100);
    let accounts = AccountList {
        accounts: vec![work(), restricted.clone()],
        last_event: text("7f3a09c2:22"),
    };
    let changed_set = SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: vec![restricted.clone()],
    };
    let changed_clear = SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: vec![cleared.clone()],
    };

    let world = World::new();
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &accounts)
            .json("GET /v1/sessions", &no_sessions())
            .json("PATCH /v1/settings", &changed_set),
    );
    let set_out = world
        .run(&["accounts", "models", "fable-api", "fable"])
        .await;
    assert_eq!(set_out.exit, Exit::SUCCESS, "{:?}", set_out.err);
    assert_eq!(
        set_out.out,
        "Restricted account \"fable-api\" to models: *fable*.\n"
    );
    snapshot("accounts-models.txt", &set_out.out);
    let set_json = world
        .run(&["accounts", "models", "fable-api", "fable", "--json"])
        .await;
    assert_eq!(set_json.exit, Exit::SUCCESS, "{:?}", set_json.err);
    snapshot("accounts-models.json", &set_json.out);
    let patches: Vec<SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert_eq!(
        patches[0].edits,
        vec![SettingsEdit::AllowedModels {
            account: restricted.id,
            models: vec!["*fable*".to_owned()],
        }]
    );

    let status_out = world.run(&["status", "--color", "never"]).await;
    assert_eq!(status_out.exit, Exit::SUCCESS, "{:?}", status_out.err);
    assert!(
        status_out.out.contains("Allowed  *fable*"),
        "{}",
        status_out.out
    );

    let list_out = world.run(&["accounts"]).await;
    assert_eq!(list_out.exit, Exit::SUCCESS, "{:?}", list_out.err);
    assert!(list_out.out.contains("Models: *fable*"), "{}", list_out.out);

    let world2 = World::new();
    let _fake2 = world2.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts)
            .json("PATCH /v1/settings", &changed_clear),
    );
    let clear_out = world2
        .run(&["accounts", "models", "fable-api", "--clear"])
        .await;
    assert_eq!(clear_out.exit, Exit::SUCCESS, "{:?}", clear_out.err);
    assert_eq!(
        clear_out.out,
        "Cleared the model restriction on \"fable-api\".\n"
    );

    // Offline edit writes and clears `allowed_models` directly in config.toml.
    let offline = World::new();
    let set_off = offline
        .run(&["accounts", "models", "fable-api", "fable"])
        .await;
    assert_eq!(set_off.exit, Exit::SUCCESS, "{:?}", set_off.err);
    let written = std::fs::read_to_string(&offline.config).unwrap();
    assert!(
        written.contains("allowed_models = [\"*fable*\"]"),
        "{written}"
    );
    let clear_off = offline
        .run(&["accounts", "models", "fable-api", "--clear"])
        .await;
    assert_eq!(clear_off.exit, Exit::SUCCESS, "{:?}", clear_off.err);
    let after = std::fs::read_to_string(&offline.config).unwrap();
    assert!(!after.contains("allowed_models"), "{after}");
}

#[test]
fn now_anchor_is_fixed() {
    assert_eq!(NOW, 1_795_858_200_000);
}

#[tokio::test]
async fn api_command_prints_headers_to_stderr_and_pretty_json_to_stdout() {
    let world = World::new();
    let api_reply = tug_protocol::ApiCallResponse {
        account: work().id,
        provider: Provider::Anthropic,
        status: 200,
        reason: text("OK"),
        headers: vec![
            tug_protocol::ApiHeader {
                name: text("content-type"),
                value: text("application/json"),
            },
            tug_protocol::ApiHeader {
                name: text("request-id"),
                value: text("req_01"),
            },
        ],
        body: r#"{"data":[{"id":"claude-opus-5"}]}"#.to_owned(),
        routing: None,
    };
    let fake = world.serve(Replies::new().json("POST /v1/api", &api_reply));

    let ran = world.run(&["api", "/v1/models"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{:?}", ran.err);
    assert_eq!(
        ran.err,
        [
            "200 OK",
            "  content-type: application/json",
            "  request-id: req_01",
            "",
        ]
    );
    snapshot("api-get.txt", &ran.out);

    let sent: Vec<tug_protocol::ApiCallRequest> = fake.sent().bodies("POST /v1/api");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/models");
    assert_eq!(sent[0].method.as_deref(), Some("GET"));
    assert_eq!(sent[0].account, None);
    drop(fake);

    // `--json`, `--account`, `--method`, `--data`, and upstream 4xx still exits 0.
    let world_json = World::new();
    let accounts = AccountList {
        accounts: vec![work()],
        last_event: text("7f3a09c2:23"),
    };
    let err_reply = tug_protocol::ApiCallResponse {
        account: work().id,
        provider: Provider::Anthropic,
        status: 404,
        reason: text("Not Found"),
        headers: vec![tug_protocol::ApiHeader {
            name: text("content-type"),
            value: text("application/json"),
        }],
        body: r#"{"error":"not_found"}"#.to_owned(),
        routing: None,
    };
    let fake_json = world_json.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts)
            .json("POST /v1/api", &err_reply),
    );
    let ran_json = world_json
        .run(&[
            "api",
            "/v1/missing",
            "--account",
            "work",
            "--method",
            "post",
            "--data",
            r#"{"k":1}"#,
            "--json",
        ])
        .await;
    assert_eq!(ran_json.exit, Exit::SUCCESS, "{:?}", ran_json.err);
    assert!(ran_json.err.is_empty());
    snapshot("api-get.json", &ran_json.out);

    let sent_json: Vec<tug_protocol::ApiCallRequest> = fake_json.sent().bodies("POST /v1/api");
    assert_eq!(sent_json[0].account, Some(work().id));
    assert_eq!(sent_json[0].method.as_deref(), Some("POST"));
    assert_eq!(sent_json[0].data.as_deref(), Some(r#"{"k":1}"#));
}

#[tokio::test]
async fn api_command_exits_one_on_host_refusal_and_two_on_bad_usage() {
    let world = World::new();
    let problem = tug_protocol::Problem::new(
        tug_protocol::ErrorCode::InvalidApiTarget,
        Some(text("host is not an allowed provider host")),
    );
    let _fake = world.serve(Replies::new().status("POST /v1/api", 400, &problem));

    let refused = world.run(&["api", "https://evil.example/v1/models"]).await;
    assert_eq!(refused.exit, Exit::FAILURE);
    assert_eq!(refused.err, ["tug: host is not an allowed provider host"]);

    let bad = tug_cli::Cli::try_parse_from(["tug", "api", "/v1/models", "--org", "acme"]);
    assert_eq!(bad.unwrap_err().exit_code(), 2);
}

#[tokio::test]
async fn callback_status_sync_login_and_logout_snapshots() {
    use tug_protocol::{
        CallbackLogin, CallbackLoginRequest, CallbackLoginState, CallbackLogoutReply,
        CallbackStatus, CallbackSyncReply, CallbackSyncSummary, CallbackUser, Secret,
    };

    let user = CallbackUser {
        id: Some(text("usr_42")),
        email: Some(text("ada@example.com")),
        name: Some(text("Ada Lovelace")),
    };
    let summary = CallbackSyncSummary {
        signed_in: true,
        last_sync_at: Some(at(-5 * MINUTE)),
        last_error: None,
        rows: 3,
        tombstones: 1,
        sign_in_needed: 0,
        pending_removals: 0,
    };
    let status_reply = CallbackStatus {
        signed_in: true,
        expired: false,
        user: Some(user.clone()),
        error: None,
        sync: summary.clone(),
    };
    let sync_reply = CallbackSyncReply {
        signed_in: true,
        adopted: 1,
        pushed: 1,
        created: 0,
        added: 0,
        evicted: 0,
        expired: 0,
        emptied: 0,
        rows: 3,
        last_sync_at: Some(at(0)),
        last_error: None,
    };
    let logout_reply = CallbackLogoutReply {
        was_signed_in: true,
        revoked: true,
    };
    let login_waiting = CallbackLogin {
        id: 11,
        state: CallbackLoginState::Waiting,
        url: Some(Secret::new("https://xox.example/ApproveMe")),
        expires_at: Some(at(15 * MINUTE)),
        user: None,
        error: None,
    };
    let login_done = CallbackLogin {
        id: 11,
        state: CallbackLoginState::Succeeded,
        url: None,
        expires_at: None,
        user: Some(user.clone()),
        error: None,
    };

    let world = World::new();
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/callback", &status_reply)
            .json("POST /v1/callback/sync", &sync_reply)
            .json("POST /v1/callback/logout", &logout_reply)
            .json("POST /v1/callback/login", &login_waiting)
            .json("GET /v1/callback/login/11", &login_done),
    );

    let status_txt = world.run(&["callback"]).await;
    assert_eq!(status_txt.exit, Exit::SUCCESS, "{:?}", status_txt.err);
    assert!(status_txt.err.is_empty(), "{:?}", status_txt.err);
    snapshot("callback-status.txt", &status_txt.out);

    let status_json = world.run(&["callback", "--json"]).await;
    assert_eq!(status_json.exit, Exit::SUCCESS, "{:?}", status_json.err);
    snapshot("callback-status.json", &status_json.out);

    let sync_txt = world.run(&["callback", "sync"]).await;
    assert_eq!(sync_txt.exit, Exit::SUCCESS, "{:?}", sync_txt.err);
    snapshot("callback-sync.txt", &sync_txt.out);

    let sync_json = world.run(&["callback", "sync", "--json"]).await;
    assert_eq!(sync_json.exit, Exit::SUCCESS, "{:?}", sync_json.err);
    snapshot("callback-sync.json", &sync_json.out);

    let logout_txt = world.run(&["callback", "logout"]).await;
    assert_eq!(logout_txt.exit, Exit::SUCCESS, "{:?}", logout_txt.err);
    snapshot("callback-logout.txt", &logout_txt.out);

    let login_txt = world
        .run(&["callback", "login", "--no-browser", "--force"])
        .await;
    assert_eq!(login_txt.exit, Exit::SUCCESS, "{:?}", login_txt.err);
    assert!(
        login_txt
            .err
            .iter()
            .any(|line| line.contains("https://xox.example/ApproveMe")),
        "{:?}",
        login_txt.err
    );
    snapshot("callback-login.txt", &login_txt.both);

    let sent: Vec<CallbackLoginRequest> = fake.sent().bodies("POST /v1/callback/login");
    assert_eq!(sent, [CallbackLoginRequest { force: true }]);
    drop(fake);

    // `tug status` shows the `Sync` head line when `callback_sync.signed_in` is true.
    let mut srv = server();
    srv.callback_sync = Some(summary);
    let world_status = World::new();
    let _fake_status = world_status.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &account_list())
            .json("GET /v1/sessions", &no_sessions()),
    );
    let status_out = world_status.run(&["status", "--color", "never"]).await;
    assert_eq!(status_out.exit, Exit::SUCCESS, "{:?}", status_out.err);
    assert!(
        status_out
            .out
            .contains("Sync         callback.net (3 accounts, last 5m ago)"),
        "{}",
        status_out.out
    );
    snapshot("status-callback-sync.txt", &status_out.out);
}

#[tokio::test]
async fn callback_error_and_signed_out_paths() {
    use tug_protocol::{
        CallbackLogin, CallbackLoginState, CallbackLogoutReply, CallbackStatus, CallbackSyncReply,
        CallbackSyncSummary, CallbackUser,
    };

    // Signed out status exits 0 cleanly; sync while signed out exits 1.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json(
                "GET /v1/callback",
                &CallbackStatus {
                    signed_in: false,
                    expired: false,
                    user: None,
                    error: None,
                    sync: CallbackSyncSummary::default(),
                },
            )
            .json(
                "POST /v1/callback/sync",
                &CallbackSyncReply {
                    signed_in: false,
                    ..CallbackSyncReply::default()
                },
            )
            .json(
                "POST /v1/callback/logout",
                &CallbackLogoutReply {
                    was_signed_in: false,
                    revoked: false,
                },
            )
            .json(
                "POST /v1/callback/login",
                &CallbackLogin {
                    id: 0,
                    state: CallbackLoginState::AlreadySignedIn,
                    url: None,
                    expires_at: None,
                    user: Some(CallbackUser {
                        id: Some(text("usr_42")),
                        email: Some(text("ada@example.com")),
                        name: None,
                    }),
                    error: None,
                },
            ),
    );
    let out = world.run(&["callback", "status"]).await;
    assert_eq!(out.exit, Exit::SUCCESS);
    assert!(out.out.contains("Not signed in to callback.net."));

    let sync_err = world.run(&["callback", "sync"]).await;
    assert_eq!(sync_err.exit, Exit::FAILURE);
    assert_eq!(
        sync_err.err,
        ["tug: not signed in to callback.net. Run: tug callback login"]
    );

    let logout_out = world.run(&["callback", "logout"]).await;
    assert_eq!(logout_out.exit, Exit::SUCCESS);
    assert_eq!(logout_out.out, "Not signed in to callback.net.\n");

    let already = world.run(&["callback", "login"]).await;
    assert_eq!(already.exit, Exit::SUCCESS);
    assert!(
        already
            .out
            .contains("Already signed in to callback.net as ada@example.com.")
    );
    drop(_fake);

    // Expired status exits 1.
    let world_exp = World::new();
    let _fake_exp = world_exp.serve(Replies::new().json(
        "GET /v1/callback",
        &CallbackStatus {
            signed_in: false,
            expired: true,
            user: None,
            error: None,
            sync: CallbackSyncSummary::default(),
        },
    ));
    let exp = world_exp.run(&["callback"]).await;
    assert_eq!(exp.exit, Exit::FAILURE);
    assert_eq!(
        exp.err,
        ["tug: the callback.net session has expired. Run: tug callback login"]
    );
}

#[tokio::test]
async fn accounts_routing_set_show_clear_and_masking() {
    let world = World::new();
    let mut routed = work();
    routed.routing = Some(text("socks5h://alice:***@10.0.0.5:1080"));
    let check_ok = tug_protocol::CheckRoutingReply {
        ok: true,
        host: text("upstream.example"),
        ms: Some(42),
        error: None,
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json("POST /v1/routing/check", &check_ok)
            .json(&format!("PUT /v1/accounts/{WORK}/routing"), &routed),
    );

    let set_out = world
        .run(&[
            "accounts",
            "routing",
            "work",
            "socks5h://alice:s3cret@10.0.0.5:1080",
        ])
        .await;
    assert_eq!(set_out.exit, Exit::SUCCESS, "{:?}", set_out.err);
    assert!(!set_out.out.contains("s3cret"), "{}", set_out.out);
    snapshot("accounts-routing.txt", &set_out.out);

    let set_json = world
        .run(&[
            "accounts",
            "routing",
            "work",
            "socks5h://alice:s3cret@10.0.0.5:1080",
            "--no-check",
            "--json",
        ])
        .await;
    assert_eq!(set_json.exit, Exit::SUCCESS, "{:?}", set_json.err);
    assert!(!set_json.out.contains("s3cret"), "{}", set_json.out);
    snapshot("accounts-routing.json", &set_json.out);

    {
        let sent = fake.sent();
        assert!(sent.routes.contains(&"POST /v1/routing/check".to_owned()));
        assert!(
            sent.routes
                .contains(&format!("PUT /v1/accounts/{WORK}/routing"))
        );
    }
    drop(fake);

    // Clear with `none` skips the probe and clears routing.
    let world_clear = World::new();
    let _fake_clear = world_clear.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json(&format!("PUT /v1/accounts/{WORK}/routing"), &work()),
    );
    let cleared = world_clear
        .run(&["accounts", "routing", "work", "none"])
        .await;
    assert_eq!(cleared.exit, Exit::SUCCESS, "{:?}", cleared.err);
    assert_eq!(cleared.out, "Cleared routing for \"work\".\n");
}

#[tokio::test]
async fn login_api_key_with_backend_and_status_credit_backend_quota_render() {
    use crate::replies::{DAY, HOUR, no_sessions};

    let mut custom = api_key_account("gw-1", 10);
    custom.upstream = Some(text("https://gateway.example/anthropic"));
    custom.backend_quota = Some(tug_protocol::BackendQuota {
        label: text("Balance"),
        text: text("$42.50 USD"),
        utilization: None,
        windows: None,
        at: at(-MINUTE),
    });

    let mut credit_acct = api_key_account("prepaid-1", 20);
    credit_acct.credit = Some(tug_protocol::AccountCredit {
        source: tug_protocol::CreditSource::Admin,
        estimate: false,
        upper_bound: false,
        currency: text("USD"),
        exponent: 2,
        amount_minor: Some(20_000),
        spent_minor: Some(2_345),
        remaining_minor: Some(17_655),
        exceeded_minor: Some(0),
        used_fraction: Some(0.11725),
        workspace_id: None,
        cycle_start: at(-4 * DAY),
        cycle_end: at(26 * DAY + HOUR),
        as_of: Some(at(-4 * MINUTE)),
        tracked_since: None,
        last_reply_at: None,
        replies: None,
        next_refresh_at: None,
        incomplete: None,
        error: None,
    });

    let world = World::new();
    let empty_list = AccountList {
        accounts: vec![],
        last_event: text("7f3a09c2:1"),
    };
    let fake = world.serve(Replies::new().json("GET /v1/accounts", &empty_list).status(
        "POST /v1/accounts",
        201,
        &custom,
    ));
    let streams = Streams::default();
    let out = world
        .run_typing(
            &[
                "login",
                "--api-key",
                "--name",
                "gw-1",
                "--priority",
                "10",
                "--backend",
                "https://gateway.example/anthropic",
            ],
            Cursor::new("sk-gw-secret-key\n"),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(out.exit, Exit::SUCCESS, "{:?}", out.err);
    assert!(
        out.out
            .contains("upstream https://gateway.example/anthropic"),
        "{}",
        out.out
    );
    assert!(!out.out.contains("sk-gw-secret-key"));
    let sent: Vec<AddAccount> = fake.sent().bodies("POST /v1/accounts");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].upstream.as_deref(),
        Some("https://gateway.example/anthropic")
    );
    drop(fake);

    let list = AccountList {
        accounts: vec![custom.clone(), credit_acct.clone()],
        last_event: text("7f3a09c2:2"),
    };
    let world2 = World::new();
    let _fake2 = world2.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &list)
            .json("GET /v1/sessions", &no_sessions()),
    );
    let status_out = world2.run(&["status"]).await;
    assert_eq!(status_out.exit, Exit::SUCCESS, "{:?}", status_out.err);
    assert!(
        status_out
            .out
            .contains("Upstream https://gateway.example/anthropic"),
        "{}",
        status_out.out
    );
    assert!(
        status_out.out.contains("Balance  $42.50 USD"),
        "{}",
        status_out.out
    );
    assert!(
        status_out
            .out
            .contains("Credit   $176.55 of $200.00 left ($23.45 spent)"),
        "{}",
        status_out.out
    );
    assert!(
        !status_out.out.contains("no account UUID yet"),
        "{}",
        status_out.out
    );

    let accounts_out = world2.run(&["accounts"]).await;
    assert_eq!(accounts_out.exit, Exit::SUCCESS, "{:?}", accounts_out.err);
    assert!(
        accounts_out
            .out
            .contains("Up:    https://gateway.example/anthropic"),
        "{}",
        accounts_out.out
    );
}
