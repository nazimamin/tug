//! Command tests and snapshots: `quota`, `events`, `config`, `doctor`,
//! `service`, `alias`, `completions`, `login --codex`, `import codex`,
//! `env --codex`, `rules add --color`, and mixed Claude + Codex `status` /
//! `accounts`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;

use tug_cli::Exit;
use tug_protocol::{
    API_REVISION, Account, AccountList, AccountQuota, AccountSort, AdvisorEligibility, Bucket,
    BucketSource, Buckets, ClientMode, CodexBucket, CurrentAccount, DisplaySettings, Event,
    EventKind, EventLogging, Hello, Identity, ModelDenial, NewSignIn, Plan, PoolBucket, PoolQuota,
    PoolSettings, Provider, ProxySettings, Quota, QuotaSummary, RuleColor, Secret, ServerState,
    SessionList, SessionTitleSettings, Settings, SettingsChanged, SettingsEdit, SettingsFile,
    SettingsPatch, SignIn, SignInMethod, SignInOutcome, SignInStarted, SignInState, Source,
    ThresholdKey, Thresholds, Tier, Tokens, ValueSource,
};

use crate::fake::{Answer, Replies};
use crate::replies::{
    DAY, HOUR, MINUTE, WORK, at, plain, plain_quota, reference, server, text, work,
};
use crate::snapshot::snapshot;
use crate::support::World;

const GPT: u64 = 1_795_858_200_010;

fn codex_account() -> Account {
    Account {
        current: true,
        provider: Provider::Codex,
        priority: 1,
        source: Some(Source::Import),
        identity: Some(Identity {
            email: Some(text("gpt@example.test")),
            account_uuid: None,
            org_uuid: None,
            org_name: None,
            workspace_id: None,
            codex_account_id: Some(text("codex-acct-1")),
            codex_user_id: Some(text("codex-user-1")),
        }),
        plan: Plan {
            codex_plan_type: Some(text("plus")),
            ..Plan::default()
        },
        quota: Quota {
            five_hour: tug_protocol::QuotaWindow {
                used: Some(0.25),
                resets_at: Some(at(3 * HOUR)),
                seen_at: Some(at(-MINUTE)),
            },
            weekly: tug_protocol::QuotaWindow {
                used: Some(0.40),
                resets_at: Some(at(5 * DAY)),
                seen_at: Some(at(-MINUTE)),
            },
            codex_buckets: vec![CodexBucket {
                slug: text("gpt_5_3_codex_spark"),
                name: text("GPT-5.3-Codex-Spark"),
                used: 0.62,
                resets_at: Some(at(4 * DAY)),
                seen_at: at(-MINUTE),
            }],
            ..Quota::default()
        },
        model_denials: vec![ModelDenial {
            model: text("gpt-5.3-codex-pro"),
            detail: Some(text("not included in plan")),
            since: at(-10 * MINUTE),
            count: 2,
            until: Some(at(20 * MINUTE)),
        }],
        ..plain(GPT, "gpt", 1)
    }
}

fn sample_quota_summary() -> QuotaSummary {
    QuotaSummary {
        accounts: vec![
            AccountQuota {
                tier: Tier {
                    rate_limit_tier: Some(text("default_claude_max_20x")),
                    seat_tier: None,
                    weight: Some(20),
                },
                buckets: Buckets {
                    five_hour: Some(Bucket {
                        used: 0.52,
                        remaining: 0.48,
                        resets_at: Some(at(2 * HOUR + 13 * MINUTE)),
                        seen_at: Some(at(-MINUTE)),
                        source: BucketSource::Own,
                    }),
                    weekly: Some(Bucket {
                        used: 0.885,
                        remaining: 0.115,
                        resets_at: Some(at(3 * DAY + 4 * HOUR)),
                        seen_at: Some(at(-MINUTE)),
                        source: BucketSource::Own,
                    }),
                    sonnet: None,
                    fable: Some(Bucket {
                        used: 1.0,
                        remaining: 0.0,
                        resets_at: Some(at(3 * DAY + 4 * HOUR)),
                        seen_at: Some(at(-MINUTE)),
                        source: BucketSource::Own,
                    }),
                },
                ..plain_quota(WORK, "work")
            },
            AccountQuota {
                buckets: Buckets {
                    five_hour: Some(Bucket {
                        used: 0.25,
                        remaining: 0.75,
                        resets_at: Some(at(3 * HOUR)),
                        seen_at: Some(at(-MINUTE)),
                        source: BucketSource::Own,
                    }),
                    weekly: Some(Bucket {
                        used: 0.40,
                        remaining: 0.60,
                        resets_at: Some(at(5 * DAY)),
                        seen_at: Some(at(-MINUTE)),
                        source: BucketSource::Own,
                    }),
                    sonnet: None,
                    fable: None,
                },
                provider: Provider::Codex,
                codex_plan_type: Some(text("plus")),
                codex_buckets: vec![CodexBucket {
                    slug: text("gpt_5_3_codex_spark"),
                    name: text("GPT-5.3-Codex-Spark"),
                    used: 0.62,
                    resets_at: Some(at(4 * DAY)),
                    seen_at: at(-MINUTE),
                }],
                ..plain_quota(GPT, "gpt")
            },
        ],
        pool: PoolQuota {
            five_hour: Some(PoolBucket {
                capacity_weight: 20.0,
                used_weight: 10.4,
                remaining_weight: 9.6,
                used: 0.52,
                remaining: 0.48,
                known_accounts: 1,
                next_reset_at: Some(at(2 * HOUR + 13 * MINUTE)),
                exempt_accounts: Some(0),
                exempt_weight: Some(0.0),
            }),
            weekly: Some(PoolBucket {
                capacity_weight: 20.0,
                used_weight: 17.7,
                remaining_weight: 2.3,
                used: 0.885,
                remaining: 0.115,
                known_accounts: 1,
                next_reset_at: Some(at(3 * DAY + 4 * HOUR)),
                exempt_accounts: None,
                exempt_weight: None,
            }),
            sonnet: None,
            fable: None,
        },
        unknown_tiers: Vec::new(),
        fleet_forecast: None,
        fleet_timeline: None,
        last_event: text("7f3a09c2:4812"),
    }
}

fn sample_settings() -> Settings {
    let mut sources = BTreeMap::new();
    sources.insert("pool.switch_threshold".to_owned(), ValueSource::File);
    sources.insert("pool.hold_seconds".to_owned(), ValueSource::Default);
    sources.insert(
        "pool.prefer_soonest_weekly_reset".to_owned(),
        ValueSource::Default,
    );
    sources.insert(
        "pool.switch_on_session_reset".to_owned(),
        ValueSource::Default,
    );
    sources.insert("pool.advisor_eligibility".to_owned(), ValueSource::Default);
    sources.insert("pool.max_held".to_owned(), ValueSource::Default);
    sources.insert("proxy.port".to_owned(), ValueSource::File);
    sources.insert("proxy.default_client_mode".to_owned(), ValueSource::Default);
    sources.insert("proxy.terminal_only".to_owned(), ValueSource::File);
    sources.insert("proxy.event_logging".to_owned(), ValueSource::Default);
    sources.insert(
        "proxy.session_titles.enabled".to_owned(),
        ValueSource::Default,
    );
    sources.insert(
        "proxy.session_titles.width".to_owned(),
        ValueSource::Default,
    );
    sources.insert("display.quota_bar_percent".to_owned(), ValueSource::File);
    sources.insert("display.quota_bar_stretch".to_owned(), ValueSource::Default);
    sources.insert("display.account_sort".to_owned(), ValueSource::Default);

    Settings {
        file: SettingsFile {
            path: text("/Users/ada/.config/tug/config.toml"),
            exists: true,
            fault: None,
            restart_needed: Vec::new(),
        },
        pool: PoolSettings {
            switch_threshold: Thresholds::from_iter([(ThresholdKey::Default, 0.95)]),
            hold_seconds: 0,
            prefer_soonest_weekly_reset: false,
            switch_on_session_reset: true,
            advisor_eligibility: AdvisorEligibility::Strict,
            quota_probe_seconds: 0,
            probe_disabled_accounts: false,
            max_held: 256,
            compact_before_switch: None,
            distribute_sessions: tug_protocol::DistributionMode::Off,
            persist_session_affinity: false,
            adaptive_distribution: None,
            expiry_routing: None,
            warmup_seconds: 0,
            warmup_schedule: None,
            auto_redeem_resets: false,
            codex_redeem_policy: None,
            session_advice: None,
        },
        proxy: Some(ProxySettings {
            host: text("127.0.0.1"),
            port: 3457,
            default_client_mode: ClientMode::Mitm,
            terminal_only: true,
            http1_only: false,
            max_body_bytes: 67_108_864,
            event_logging: EventLogging::Hide,
            forward_cookies: false,
            strip_overage_headers: true,
            strip_org_header: true,
            pool_quota_headers: true,
            upstream_headers_timeout_ms: 120_000,
            upstream_body_timeout_ms: 120_000,
            upstream_max_sockets: 256,
            upstream_max_queue: 64,
            upstream_queue_timeout_ms: 5_000,
            session_titles: SessionTitleSettings {
                enabled: true,
                width: 18,
                projects_dir: None,
            },
            drain_timeout_seconds: None,
            api_key_configured: false,
            trust_loopback: true,
            client_keys: Vec::new(),
            usage_dimensions: Vec::new(),
            log_dir: None,
            log_level: tug_protocol::LogLevel::Off,
            log_max_body_bytes: 262_144,
            log_retention_hours: 72,
            cliproxy_api: tug_protocol::CliProxyApiMode::Off,
            upstream_proxy: None,
            upstream_proxy_disabled: false,
            no_proxy: None,
            active_upstream_proxy: None,
            upstream: None,
            message_threads: false,
            synthesize_quota_headers: false,
        }),
        sx: None,
        control: None,
        display: Some(DisplaySettings {
            quota_bar_percent: true,
            quota_bar_stretch: true,
            account_sort: AccountSort::Arranged,
        }),
        sources,
        last_event: text("7f3a09c2:4812"),
    }
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = bytes.get(i + 1).copied().unwrap_or(0);
        let b2 = bytes.get(i + 2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(n & 63) as usize] as char);
        }
        i += 3;
    }
    out
}

fn fake_jwt(payload: &serde_json::Value) -> String {
    let header = base64url(br#"{"alg":"none"}"#);
    let body = base64url(&serde_json::to_vec(payload).unwrap());
    format!("{header}.{body}.sig")
}

#[tokio::test]
async fn quota_text_and_json_snapshots() {
    let world = World::new();
    let summary = sample_quota_summary();
    let _fake = world.serve(Replies::new().json("GET /v1/quota", &summary));

    let text_ran = world.run(&["quota"]).await;
    assert_eq!(text_ran.exit, Exit::SUCCESS);
    snapshot("quota.txt", &text_ran.out);

    let json_ran = world.run(&["quota", "--json"]).await;
    assert_eq!(json_ran.exit, Exit::SUCCESS);
    snapshot("quota.json", &json_ran.out);
    let parsed: QuotaSummary = serde_json::from_str(&json_ran.out).unwrap();
    assert_eq!(parsed, summary);
}

#[tokio::test]
async fn events_text_and_ndjson_snapshots() {
    let world = World::new();
    let hello = Hello {
        run: text("7f3a09c2"),
        last_event: text("7f3a09c2:3"),
        api_revision: API_REVISION,
    };
    let ev1 = Event {
        id: text("7f3a09c2:2"),
        at: at(-10_000),
        kind: EventKind::RequestStarted {
            flight_id: 41,
            provider: Provider::Codex,
            account: GPT,
            session: Some(text("s1")),
            model: Some(text("gpt-5.3-codex")),
            effort: None,
            method: Some(text("POST")),
            path: Some(text("/responses")),
            pinned: false,
        },
    };
    let ev2 = Event {
        id: text("7f3a09c2:3"),
        at: at(-8_000),
        kind: EventKind::RequestFinished {
            flight_id: 41,
            provider: Provider::Codex,
            account: Some(GPT),
            session: Some(text("s1")),
            model: Some(text("gpt-5.3-codex")),
            effort: None,
            method: Some(text("POST")),
            path: Some(text("/responses")),
            pinned: false,
            status: 200,
            error_type: None,
            tokens: Tokens {
                input: 120,
                output: 45,
                cache_read: 0,
                cache_creation: 0,
            },
            duration_ms: 1840,
        },
    };
    let sse_body = format!(
        "event: hello\ndata: {}\n\nid: 7f3a09c2:2\nevent: request.started\ndata: {}\n\nid: 7f3a09c2:3\nevent: request.finished\ndata: {}\n\n",
        serde_json::to_string(&hello).unwrap(),
        serde_json::to_string(&ev1).unwrap(),
        serde_json::to_string(&ev2).unwrap(),
    );
    let _fake = world.serve(Replies::new().sse("GET /v1/events", &sse_body));

    let text_ran = world.run(&["events", "--after", "7f3a09c2:1"]).await;
    assert_eq!(text_ran.exit, Exit::SUCCESS, "{:?}", text_ran.err);
    snapshot("events.txt", &text_ran.out);

    let json_ran = world
        .run(&["events", "--after", "7f3a09c2:1", "--json"])
        .await;
    assert_eq!(json_ran.exit, Exit::SUCCESS, "{:?}", json_ran.err);
    snapshot("events.json", &json_ran.out);
    let lines: Vec<serde_json::Value> = json_ran
        .out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["frame"], "hello");
    assert_eq!(lines[1]["frame"], "event");
    assert_eq!(lines[1]["type"], "request.started");
    assert_eq!(lines[2]["type"], "request.finished");
}

#[tokio::test]
async fn config_path_show_check_and_schema() {
    let world = World::new();
    let settings = sample_settings();

    // 1. Online `tug config show` and `--json`.
    let _fake = world.serve(Replies::new().json("GET /v1/settings", &settings));
    let show = world.run(&["config", "show"]).await;
    assert_eq!(show.exit, Exit::SUCCESS);
    snapshot("config-show.txt", &show.out);

    let show_json = world.run(&["config", "show", "--json"]).await;
    assert_eq!(show_json.exit, Exit::SUCCESS);
    snapshot("config-show.json", &show_json.out);

    // 2. `tug config path`.
    let path_ran = world.run(&["config", "path"]).await;
    assert_eq!(path_ran.exit, Exit::SUCCESS);
    assert_eq!(path_ran.out.trim(), world.config.display().to_string());

    // 3. `tug config check` valid & invalid.
    fs::write(&world.config, "[pool]\nswitch_threshold = 0.95\n").unwrap();
    let ok_check = world.run(&["config", "check"]).await;
    assert_eq!(ok_check.exit, Exit::SUCCESS);
    assert!(ok_check.out.contains("Config OK:"));

    let ok_json = world.run(&["config", "check", "--json"]).await;
    assert_eq!(ok_json.exit, Exit::SUCCESS);
    let parsed: serde_json::Value = serde_json::from_str(&ok_json.out).unwrap();
    assert_eq!(parsed["ok"], true);

    fs::write(&world.config, "[pool]\nnot_a_real_key = 1\n").unwrap();
    let bad_check = world.run(&["config", "check"]).await;
    assert_eq!(bad_check.exit, Exit::FAILURE);

    // 4. `tug config schema` matches `tug_config::json_schema()`.
    let schema = world.run(&["config", "schema"]).await;
    assert_eq!(schema.exit, Exit::SUCCESS);
    let parsed_schema: serde_json::Value = serde_json::from_str(&schema.out).unwrap();
    assert!(parsed_schema.get("properties").is_some());

    // 5. Offline `tug config show` reads from disk when server is down.
    let offline = World::new();
    fs::write(&offline.config, "[proxy]\nterminal_only = true\n").unwrap();
    let off_show = offline.run(&["config", "show"]).await;
    assert_eq!(off_show.exit, Exit::SUCCESS);
    assert!(off_show.out.contains("Server: not running"));
    assert!(off_show.out.contains("proxy.terminal_only = true  (file)"));
}

#[tokio::test]
async fn doctor_ok_and_trouble_checks() {
    // Healthy run: 0700 state dir, valid config, existing CA file, running server, healthy accounts.
    let world = World::new();
    fs::set_permissions(&world.state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&world.config, "[pool]\nswitch_threshold = 0.95\n").unwrap();
    let ca_file = world.state.join("ca.pem");
    fs::write(&ca_file, "-----BEGIN CERTIFICATE-----\n").unwrap();
    let mut srv = server();
    srv.proxy.authority_certificate = ca_file.display().to_string();
    let healthy_accounts = AccountList {
        accounts: vec![work()],
        last_event: text("7f3a09c2:4812"),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &healthy_accounts),
    );

    let ok = world.run(&["doctor"]).await;
    assert_eq!(ok.exit, Exit::SUCCESS, "{}", ok.out);
    assert!(ok.out.contains("[ok  ] config:"));
    assert!(ok.out.contains("[ok  ] state_dir:"));
    assert!(ok.out.contains("[ok  ] server:"));
    assert!(ok.out.contains("[ok  ] ca_certificate:"));
    assert!(ok.out.contains("[ok  ] accounts: 1 account(s) healthy"));

    let ok_json = world.run(&["doctor", "--json"]).await;
    assert_eq!(ok_json.exit, Exit::SUCCESS);
    let parsed: serde_json::Value = serde_json::from_str(&ok_json.out).unwrap();
    assert_eq!(parsed["ok"], true);

    // Trouble run: loose 0755 state dir and server down -> exit 1.
    let bad = World::new();
    fs::set_permissions(&bad.state, fs::Permissions::from_mode(0o755)).unwrap();
    let fail = bad.run(&["doctor"]).await;
    assert_eq!(fail.exit, Exit::FAILURE);
    assert!(fail.out.contains("[fail] state_dir:"));
    assert!(fail.out.contains("[fail] server: not running"));
}

#[tokio::test]
async fn service_print_alias_and_completions() {
    let world = World::new();

    // `tug service print --platform macos|linux`.
    let macos = world
        .run(&["service", "print", "--platform", "macos"])
        .await;
    assert_eq!(macos.exit, Exit::SUCCESS, "{:?}", macos.err);
    assert!(macos.out.contains("<string>dev.tug.serve</string>"));
    assert!(macos.out.contains("<string>Standard</string>"));

    let linux = world
        .run(&["service", "print", "--platform", "linux"])
        .await;
    assert_eq!(linux.exit, Exit::SUCCESS, "{:?}", linux.err);
    assert!(linux.out.contains("Restart=always"));
    assert!(linux.out.contains("serve"));

    // `tug alias` default (claude), `--codex`, `--all`, and `--install`/`--uninstall`.
    let claude_only = world.run(&["alias", "--shell", "zsh"]).await;
    assert_eq!(claude_only.exit, Exit::SUCCESS);
    assert!(claude_only.out.contains("alias claude="));
    assert!(claude_only.out.contains("claude --"));
    assert!(!claude_only.out.contains("alias codex="));

    let all_alias = world.run(&["alias", "--all", "--shell", "zsh"]).await;
    assert_eq!(all_alias.exit, Exit::SUCCESS);
    assert!(all_alias.out.contains("alias claude="));
    assert!(all_alias.out.contains("alias codex="));

    let install = world
        .run(&["alias", "--install", "--all", "--shell", "zsh"])
        .await;
    assert_eq!(install.exit, Exit::SUCCESS, "{:?}", install.err);
    let zshrc = fs::read_to_string(world.home.join(".zshrc")).unwrap();
    assert!(zshrc.contains("# tug alias"));
    assert!(zshrc.contains("alias codex="));

    let uninstall = world.run(&["alias", "--uninstall", "--shell", "zsh"]).await;
    assert_eq!(uninstall.exit, Exit::SUCCESS);
    let zshrc_after = fs::read_to_string(world.home.join(".zshrc")).unwrap();
    assert!(!zshrc_after.contains("# tug alias"));

    // `tug completions bash|zsh|fish`.
    for shell in ["bash", "zsh", "fish"] {
        let comp = world.run(&["completions", shell]).await;
        assert_eq!(comp.exit, Exit::SUCCESS, "{shell}: {:?}", comp.err);
        assert!(comp.out.contains("tug"), "{shell} output missing tug");
        assert!(comp.out.contains("claude"), "{shell} output missing claude");
        assert!(comp.out.contains("codex"), "{shell} output missing codex");
    }
}

#[tokio::test]
async fn login_codex_no_browser_and_import_codex() {
    let world = World::new();
    let gpt = codex_account();
    let done = SignIn {
        id: 42,
        renewed: false,
        state: SignInState::SignedIn {
            account: Box::new(gpt.clone()),
            outcome: SignInOutcome::Added,
            unidentified: None,
        },
    };
    let started = SignInStarted {
        sign_in: SignIn {
            id: 42,
            renewed: false,
            state: SignInState::Waiting {
                gives_up_at: at(5 * MINUTE),
            },
        },
        url: Some(Secret::new(
            "https://sign-in.example/oauth/authorize?client_id=made-up",
        )),
        browser_url: Some(Secret::new(
            "https://sign-in.example/oauth/authorize?port=1455",
        )),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .status("POST /v1/logins", 201, &started)
            .in_turn("GET /v1/logins/42", vec![Answer::json(200, &done)]),
    );

    // 1. `tug login --codex --no-browser --name gpt --json`.
    let login_ran = world
        .run(&[
            "login",
            "--codex",
            "--no-browser",
            "--name",
            "gpt",
            "--json",
        ])
        .await;
    assert_eq!(login_ran.exit, Exit::SUCCESS, "{:?}", login_ran.err);
    let posted: Vec<NewSignIn> = fake.sent().bodies("POST /v1/logins");
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].provider, Some(Provider::Codex));
    assert_eq!(posted[0].name.as_deref(), Some("gpt"));
    assert_eq!(posted[0].method, SignInMethod::Browser);
    // Notice `--no-browser` did not print a browser launch failure despite no `open` on PATH.
    assert!(
        !login_ran
            .err
            .iter()
            .any(|l| l.contains("Could not open the browser")),
        "{:?}",
        login_ran.err
    );

    // 2. `tug import codex --from <file> --name gpt --json`.
    let jwt = fake_jwt(&serde_json::json!({
        "email": "gpt@example.test",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "codex-acct-1",
            "user_id": "codex-user-1",
            "chatgpt_plan_type": "plus"
        }
    }));
    let auth_path = world.home.join("codex-auth.json");
    let doc = serde_json::json!({
        "tokens": {
            "access_token": "tok-access-synthetic",
            "refresh_token": "tok-refresh-synthetic",
            "account_id": "codex-acct-1",
            "id_token": jwt
        }
    });
    fs::write(&auth_path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let import_ran = world
        .run(&[
            "import",
            "codex",
            "--from",
            auth_path.to_str().unwrap(),
            "--name",
            "gpt",
            "--json",
        ])
        .await;
    assert_eq!(import_ran.exit, Exit::SUCCESS, "{:?}", import_ran.err);
    let posted: Vec<NewSignIn> = fake.sent().bodies("POST /v1/logins");
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[1].provider, Some(Provider::Codex));
    let SignInMethod::Credential {
        credential,
        identity,
    } = &posted[1].method
    else {
        panic!("expected Credential sign-in, got {:?}", posted[1].method);
    };
    assert_eq!(credential.access_token.expose(), "tok-access-synthetic");
    let id = identity.as_ref().expect("codex identity");
    assert_eq!(id.codex_account_id.as_deref(), Some("codex-acct-1"));
    assert_eq!(id.codex_plan_type.as_deref(), Some("plus"));
}

#[tokio::test]
async fn env_codex_and_rules_add_color() {
    let world = World::new();
    let ca_file = world.state.join("ca.pem");
    fs::write(&ca_file, "-----BEGIN CERTIFICATE-----\n").unwrap();
    let mut srv = server();
    srv.proxy.authority_certificate = ca_file.display().to_string();
    let changed = SettingsChanged {
        settings: sample_settings(),
        accounts: vec![work()],
        dropped: Vec::new(),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json(
                "GET /v1/accounts",
                &AccountList {
                    accounts: vec![work()],
                    last_event: text("7f3a09c2:4812"),
                },
            )
            .json("PATCH /v1/settings", &changed),
    );

    let env_mitm = world.run(&["env", "--codex", "--mitm"]).await;
    assert_eq!(env_mitm.exit, Exit::SUCCESS, "{:?}", env_mitm.err);
    assert!(env_mitm.out.contains("export SSL_CERT_FILE="));
    assert!(env_mitm.out.contains("ca-bundle.pem"));
    assert!(env_mitm.out.contains("export CODEX_CA_CERTIFICATE="));
    assert!(env_mitm.out.contains("unset OPENAI_BASE_URL"));
    assert!(env_mitm.out.contains("unset CHATGPT_BASE_URL"));

    let env_base = world.run(&["env", "--codex", "--no-mitm"]).await;
    assert_eq!(env_base.exit, Exit::SUCCESS, "{:?}", env_base.err);
    let expected_suffix = format!("127.0.0.1:3457{}", tug_providers::CODEX_PREFIX);
    assert!(
        env_base
            .out
            .contains(&format!("export OPENAI_BASE_URL=http://{expected_suffix}"))
    );
    assert!(
        env_base
            .out
            .contains(&format!("export CHATGPT_BASE_URL=http://{expected_suffix}"))
    );

    let rule_add = world
        .run(&[
            "rules",
            "add",
            "fable-route",
            "--match",
            "fable",
            "--prefer",
            "work",
            "--color",
            "cyan",
        ])
        .await;
    assert_eq!(rule_add.exit, Exit::SUCCESS, "{:?}", rule_add.err);
    let patches: Vec<SettingsPatch> = fake.sent().bodies("PATCH /v1/settings");
    assert_eq!(patches.len(), 1);
    let SettingsEdit::UpsertStandingRule { name, color, .. } = &patches[0].edits[0] else {
        panic!("expected UpsertStandingRule, got {:?}", patches[0].edits[0]);
    };
    assert_eq!(name, "fable-route");
    assert_eq!(*color, Some(RuleColor::Cyan));
}

#[tokio::test]
async fn status_and_accounts_render_mixed_claude_and_codex_pool() {
    let world = World::new();
    let mut srv: ServerState = server();
    srv.current.push(CurrentAccount {
        provider: Provider::Codex,
        account: Some(reference(GPT, "gpt")),
        chosen: false,
    });
    let list = AccountList {
        accounts: vec![work(), codex_account()],
        last_event: text("7f3a09c2:4812"),
    };
    let sessions = SessionList {
        sessions: Vec::new(),
        last_event: text("7f3a09c2:4812"),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &list)
            .json("GET /v1/sessions", &sessions),
    );

    let st = world.run(&["status"]).await;
    assert_eq!(st.exit, Exit::SUCCESS, "{:?}", st.err);
    snapshot("status-mixed.txt", &st.out);
    assert!(st.out.contains("anthropic: work, codex: gpt"));
    assert!(st.out.contains("Codex plus"));
    assert!(st.out.contains("GPT-5.3-Codex-Spark"));
    assert!(st.out.contains("gpt-5.3-codex-pro"));

    let accts = world.run(&["accounts", "--verbose"]).await;
    assert_eq!(accts.exit, Exit::SUCCESS);
    assert!(accts.out.contains("gpt (Codex plus, import)"));
    assert!(accts.out.contains("Codex: codex-acct-1"));
    assert!(!accts.out.contains("unidentified"));
}
