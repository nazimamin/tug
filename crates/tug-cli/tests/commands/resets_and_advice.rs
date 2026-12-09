//! Tests and snapshots CLI commands: `tug warmup`, `tug resets`, `tug advice`,
//! `tug hook stop`, and `tug statusline` advice suffix.

use tug_cli::Exit;
use tug_protocol::{
    AccountRef, AccountResetDetails, AccountResets, AccountWarmup, AdviceDeclineReply,
    AdviceReason, AdviceRecommendation, AdviceVia, AutoRedeemStanding, CodexRedeemPolicy,
    ErrorCode, Provider, ResetGrant, ResetGrantKind, ResetReadReply, ResetRedeemReply,
    ResetsSnapshot, ResolvedWarmupSchedule, SessionAdvice, SettingsChanged, StopHookAction,
    WarmupMode, WarmupSchedule, WarmupScheduleMode, WarmupState, WarmupStatus,
};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{ALT, DAY, HOUR, MINUTE, WORK, accounts, at, sessions, text};
use crate::rules::{sample_quota_summary, sample_session_detail};
use crate::snapshot::snapshot;
use crate::support::World;

fn sample_warmup_status() -> WarmupStatus {
    WarmupStatus {
        enabled: true,
        mode: WarmupMode::Rolling,
        interval_seconds: 0,
        schedule: Some(WarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            reset_time: text("14:00"),
            timezone: text("UTC"),
            anchor_reset_at: Some(text("2026-11-28T14:00:00.000Z")),
        }),
        resolved: Some(ResolvedWarmupSchedule {
            mode: WarmupScheduleMode::Rolling,
            timezone: text("UTC"),
            reset_time: text("14:00"),
            warmup_time: None,
            anchor_reset_at: Some(text("2026-11-28T14:00:00.000Z")),
            anchor_reset_time: Some(at(4 * HOUR + 30 * MINUTE)),
            cadence_seconds: Some(18_000),
            window_seconds: 18_000,
            near_reset_tolerance_seconds: Some(120),
            post_reset_buffer_seconds: Some(10),
            next_warmup_at: at(2 * HOUR),
            next_target_reset_at: at(7 * HOUR),
        }),
        running: false,
        last_run_started_at: Some(at(-3 * HOUR)),
        last_run_finished_at: Some(at(-3 * HOUR + 4_000)),
        next_run_at: Some(at(2 * HOUR)),
        accounts: vec![
            AccountWarmup {
                account: AccountRef {
                    id: WORK,
                    name: Some(text("work")),
                },
                status: WarmupState::Ok,
                last_warmed_at: Some(at(-3 * HOUR + 4_000)),
                started_at: Some(at(-3 * HOUR)),
                duration_ms: Some(3_420),
                error: None,
            },
            AccountWarmup {
                account: AccountRef {
                    id: ALT,
                    name: Some(text("alt")),
                },
                status: WarmupState::NotApplicable,
                last_warmed_at: None,
                started_at: None,
                duration_ms: None,
                error: None,
            },
        ],
    }
}

fn sample_resets_snapshot() -> ResetsSnapshot {
    ResetsSnapshot {
        auto_redeem_resets: true,
        codex_policy: CodexRedeemPolicy {
            min_days_to_reset: 2.0,
            max_share: 0.5,
            max_per_day: 2,
        },
        codex_redeemed_last_24h: 1,
        claude_fleet_hold_until: Some(at(45 * MINUTE)),
        codex_fleet_hold_until: None,
        accounts: vec![
            AccountResets {
                account: AccountRef {
                    id: WORK,
                    name: Some(text("work")),
                },
                provider: Provider::Anthropic,
                details: Some(AccountResetDetails {
                    provider: Provider::Anthropic,
                    error: None,
                    seen_at: Some(at(-5 * MINUTE)),
                    stale: false,
                    retry_at: None,
                    ineligible_reason: None,
                    at_limit: Some(true),
                    exhausted: vec![text("seven_day")],
                    cooldown_until: None,
                    weekly_resets_at: Some(at(3 * DAY)),
                    fleet_hold_until: Some(at(45 * MINUTE)),
                    grants: vec![ResetGrant {
                        id: text("grant-wk-1"),
                        kind: ResetGrantKind::Weekly,
                        label: Some(text("Weekly reset")),
                        resets_left: 2,
                        resets_total: Some(3),
                        clears: vec![text("seven_day")],
                        ends_at: Some(at(10 * DAY)),
                        next: true,
                        blocked: None,
                        warnings: vec![],
                    }],
                }),
                readable_at: None,
                standing: None,
            },
            AccountResets {
                account: AccountRef {
                    id: ALT,
                    name: Some(text("alt")),
                },
                provider: Provider::Codex,
                details: None,
                readable_at: None,
                standing: Some(AutoRedeemStanding {
                    armed: true,
                    exempt_reason: None,
                    credit_value_weeks: Some(0.6),
                    days_to_reset: Some(4.2),
                }),
            },
        ],
        last_event: text("7f3a09c2:4812"),
    }
}

fn sample_advice() -> SessionAdvice {
    SessionAdvice {
        account: Some(AccountRef {
            id: WORK,
            name: Some(text("work")),
        }),
        via: Some(AdviceVia::Affinity),
        context: Some(42_000),
        enabled: true,
        ask: true,
        recommendation: Some(AdviceRecommendation {
            to: AccountRef {
                id: ALT,
                name: Some(text("alt")),
            },
            reread: Some(42_000),
        }),
        reason: AdviceReason::OutOfBand,
        last_event: text("7f3a09c2:4812"),
    }
}

#[tokio::test]
async fn warmup_show_now_schedule_and_offline_config() {
    let world = World::new();
    let status = sample_warmup_status();
    let changed = SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: Vec::new(),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/warmup", &status)
            .json("POST /v1/warmup", &status)
            .json("PATCH /v1/settings", &changed),
    );

    let show = world.run(&["warmup"]).await;
    assert_eq!(show.exit, Exit::SUCCESS, "{show:?}");
    snapshot("warmup.txt", &show.out);

    let show_json = world.run(&["warmup", "--json"]).await;
    assert_eq!(show_json.exit, Exit::SUCCESS, "{show_json:?}");
    snapshot("warmup.json", &show_json.out);

    let now_run = world.run(&["warmup", "now"]).await;
    assert_eq!(now_run.exit, Exit::SUCCESS, "{now_run:?}");
    assert!(now_run.out.contains("work  ok"), "{}", now_run.out);

    let reset_set = world
        .run(&["warmup", "reset", "09:00", "--timezone", "UTC"])
        .await;
    assert_eq!(reset_set.exit, Exit::SUCCESS, "{reset_set:?}");
    assert!(
        reset_set.out.contains("Warm-up schedule saved"),
        "{}",
        reset_set.out
    );

    let bad = world.run(&["warmup", "30"]).await;
    assert_eq!(bad.exit, Exit::USAGE);

    assert!(fake.sent().routes.iter().any(|r| r == "POST /v1/warmup"));
    assert!(fake.sent().routes.iter().any(|r| r == "PATCH /v1/settings"));

    // Offline edit + show on config.toml.
    let offline = World::new();
    let off_set = offline.run(&["warmup", "1800"]).await;
    assert_eq!(off_set.exit, Exit::SUCCESS, "{off_set:?}");
    let off_show = offline.run(&["warmup"]).await;
    assert_eq!(off_show.exit, Exit::SUCCESS, "{off_show:?}");
    assert!(off_show.out.contains("1800s"), "{}", off_show.out);
    assert!(
        off_show.out.contains("server not running"),
        "{}",
        off_show.out
    );
}

#[tokio::test]
async fn resets_list_read_redeem_and_conflict_exit_4() {
    let world = World::new();
    let snap = sample_resets_snapshot();
    let read_reply = ResetReadReply {
        account: AccountRef {
            id: WORK,
            name: Some(text("work")),
        },
        read: true,
        details: snap.accounts[0].details.clone(),
        readable_at: Some(at(2 * MINUTE)),
    };
    let redeem_reply = ResetRedeemReply {
        account: AccountRef {
            id: WORK,
            name: Some(text("work")),
        },
        provider: Provider::Anthropic,
        redeemed: true,
        message: text("manually redeemed a Claude reset (reset)"),
        result: Some(text("reset")),
        resets_left: Some(1),
        cleared: vec![text("seven_day")],
        windows_reset: None,
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/resets", &snap)
            .json("GET /v1/accounts", &accounts())
            .json("POST /v1/resets/read", &read_reply)
            .json("POST /v1/resets/redeem", &redeem_reply),
    );

    let list = world.run(&["resets"]).await;
    assert_eq!(list.exit, Exit::SUCCESS, "{list:?}");
    snapshot("resets.txt", &list.out);

    let list_json = world.run(&["resets", "--json"]).await;
    assert_eq!(list_json.exit, Exit::SUCCESS, "{list_json:?}");
    snapshot("resets.json", &list_json.out);

    let read = world.run(&["resets", "read", "work"]).await;
    assert_eq!(read.exit, Exit::SUCCESS, "{read:?}");
    assert!(read.out.contains("grant-wk-1"), "{}", read.out);

    let redeem = world
        .run(&["resets", "redeem", "work", "grant-wk-1", "--force"])
        .await;
    assert_eq!(redeem.exit, Exit::SUCCESS, "{redeem:?}");
    assert!(redeem.out.contains("Redeemed on work"), "{}", redeem.out);

    // Held conflict maps to Exit::CONFLICT (4).
    let held_world = World::new();
    let _held = held_world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .problem(
                "POST /v1/resets/redeem",
                ErrorCode::ResetHeld,
                Some("fleet hold active for 45m"),
            ),
    );
    let refused = held_world
        .run(&["resets", "redeem", "work", "grant-wk-1"])
        .await;
    assert_eq!(refused.exit, Exit::CONFLICT, "{refused:?}");
}

#[tokio::test]
async fn advice_show_decline_stop_hook_and_statusline_suffix() {
    let sid = "4f0c2a9e-6b1d-4c3a-9e7f-2d5b8a1c0e93";
    let mut world = World::new();
    world.set("CLAUDE_CODE_SESSION_ID", sid);
    let advice = sample_advice();
    let decline = AdviceDeclineReply {
        recorded: true,
        cooldown_until: Some(at(HOUR)),
    };
    let hook_block = StopHookAction::OutOfBand {
        account: text("work"),
        to: text("alt"),
        reread: Some(42_000),
        block: true,
    };
    let quota_summary = sample_quota_summary();
    let mut detail = sample_session_detail();
    detail.id = text(sid);
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &sessions())
            .json("GET /v1/quota", &quota_summary)
            .json(&format!("GET /v1/sessions/{sid}"), &detail)
            .json(&format!("GET /v1/sessions/{sid}/advice"), &advice)
            .json(&format!("POST /v1/sessions/{sid}/advice/decline"), &decline)
            .json(
                &format!("POST /v1/sessions/{sid}/advice/stop-hook"),
                &hook_block,
            ),
    );

    let show = world.run(&["advice"]).await;
    assert_eq!(show.exit, Exit::SUCCESS, "{show:?}");
    snapshot("advice.txt", &show.out);

    let show_json = world.run(&["advice", "--json"]).await;
    assert_eq!(show_json.exit, Exit::SUCCESS, "{show_json:?}");
    snapshot("advice.json", &show_json.out);

    let declined = world.run(&["advice", "decline"]).await;
    assert_eq!(declined.exit, Exit::SUCCESS, "{declined:?}");
    assert!(
        declined.out.contains("Move advice declined"),
        "{}",
        declined.out
    );

    // `tug hook stop` prints single-line JSON decision:block on stdout.
    let hooked = world.run(&["hook", "stop"]).await;
    assert_eq!(hooked.exit, Exit::SUCCESS, "{hooked:?}");
    let parsed: serde_json::Value = serde_json::from_str(hooked.out.trim()).unwrap();
    assert_eq!(parsed["decision"], "block");
    assert!(
        parsed["reason"].as_str().unwrap().contains("tug pin . alt"),
        "{parsed}"
    );
    assert!(
        parsed["reason"]
            .as_str()
            .unwrap()
            .contains("tug advice decline ."),
        "{parsed}"
    );

    // `tug hook stop` when server is offline silently prints nothing and exits 0.
    let mut offline = World::new();
    offline.set("CLAUDE_CODE_SESSION_ID", sid);
    let silent = offline.run(&["hook", "stop"]).await;
    assert_eq!(silent.exit, Exit::SUCCESS);
    assert!(
        silent.out.is_empty(),
        "expected silent stdout: {:?}",
        silent.out
    );
    assert!(
        silent.err.is_empty(),
        "expected silent stderr: {:?}",
        silent.err
    );

    // `tug statusline` appends `| move to alt` when advice recommends a move.
    let sl = world.run(&["statusline"]).await;
    assert_eq!(sl.exit, Exit::SUCCESS, "{sl:?}");
    assert!(sl.out.contains("| move to alt"), "{}", sl.out);
}

#[tokio::test]
async fn skill_prints_embedded_switch_skill_without_a_running_server() {
    let world = World::new();
    let ran = world.run(&["skill"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(ran.err.is_empty(), "unexpected stderr: {:?}", ran.err);
    assert_eq!(ran.out, include_str!("../../../../skills/switch/SKILL.md"));
}

#[tokio::test]
async fn skill_install_and_uninstall_target_claude_codex_all_and_dir() {
    let embedded = include_str!("../../../../skills/switch/SKILL.md");
    let embedded_meta = include_str!("../../../../skills/switch/agents/openai.yaml");
    let world = World::new();

    // Default installs into $HOME/<claude>/skills/switch/SKILL.md and is idempotent.
    let first = world.run(&["skill", "--install"]).await;
    assert_eq!(first.exit, Exit::SUCCESS, "{first:?}");
    let claude_path = world
        .home
        .join(tug_providers::CONFIG_IN_HOME)
        .join("skills/switch/SKILL.md");
    assert_eq!(std::fs::read_to_string(&claude_path).unwrap(), embedded);
    assert!(
        !claude_path
            .parent()
            .unwrap()
            .join("agents/openai.yaml")
            .exists()
    );

    let repeat = world.run(&["skill", "--install"]).await;
    assert_eq!(repeat.exit, Exit::SUCCESS, "{repeat:?}");
    assert!(repeat.out.contains("already installed"), "{}", repeat.out);

    // `--all` adds Codex under $HOME/<codex>/skills/switch/SKILL.md with `agents/openai.yaml`.
    let all = world.run(&["skill", "--install", "--all"]).await;
    assert_eq!(all.exit, Exit::SUCCESS, "{all:?}");
    let codex_path = world
        .home
        .join(tug_providers::CODEX_CONFIG_DIR)
        .join("skills/switch/SKILL.md");
    let codex_meta = world
        .home
        .join(tug_providers::CODEX_CONFIG_DIR)
        .join("skills/switch/agents/openai.yaml");
    assert_eq!(std::fs::read_to_string(&codex_path).unwrap(), embedded);
    assert_eq!(std::fs::read_to_string(&codex_meta).unwrap(), embedded_meta);

    let repeat_codex = world.run(&["skill", "--install", "--codex"]).await;
    assert_eq!(repeat_codex.exit, Exit::SUCCESS, "{repeat_codex:?}");
    assert!(
        repeat_codex.out.contains("already installed"),
        "{}",
        repeat_codex.out
    );

    // `--dir` targets an explicit directory with both `SKILL.md` and `agents/openai.yaml`.
    let custom_root = world.home.join("custom-skills");
    let custom_arg = custom_root.to_str().unwrap();
    let custom = world
        .run(&["skill", "--install", "--dir", custom_arg])
        .await;
    assert_eq!(custom.exit, Exit::SUCCESS, "{custom:?}");
    assert_eq!(
        std::fs::read_to_string(custom_root.join("switch/SKILL.md")).unwrap(),
        embedded
    );
    assert_eq!(
        std::fs::read_to_string(custom_root.join("switch/agents/openai.yaml")).unwrap(),
        embedded_meta
    );

    // `--uninstall --all` removes both Claude and Codex copies cleanly.
    let removed = world.run(&["skill", "--uninstall", "--all"]).await;
    assert_eq!(removed.exit, Exit::SUCCESS, "{removed:?}");
    assert!(!claude_path.exists());
    assert!(!codex_path.exists());
    assert!(!codex_meta.exists());
    assert!(!codex_path.parent().unwrap().exists());
}

#[tokio::test]
async fn skill_codex_metadata_conflicts_refuse_partial_install_or_uninstall() {
    let embedded = include_str!("../../../../skills/switch/SKILL.md");
    let embedded_meta = include_str!("../../../../skills/switch/agents/openai.yaml");
    let mut world = World::new();
    let cfg = world.home.join("custom-codex");
    world.set("CODEX_HOME", cfg.to_str().unwrap());

    let skill_file = cfg.join("skills/switch/SKILL.md");
    let meta_file = cfg.join("skills/switch/agents/openai.yaml");
    let installed = world.run(&["skill", "--install", "--codex"]).await;
    assert_eq!(installed.exit, Exit::SUCCESS, "{installed:?}");

    std::fs::write(&meta_file, "local meta edits\n").unwrap();

    let install_conflict = world.run(&["skill", "--install", "--codex"]).await;
    assert_eq!(
        install_conflict.exit,
        Exit::CONFLICT,
        "{install_conflict:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&meta_file).unwrap(),
        "local meta edits\n"
    );

    let uninstall_conflict = world.run(&["skill", "--uninstall", "--codex"]).await;
    assert_eq!(
        uninstall_conflict.exit,
        Exit::CONFLICT,
        "{uninstall_conflict:?}"
    );
    // Refusal must leave `SKILL.md` untouched as well.
    assert_eq!(std::fs::read_to_string(&skill_file).unwrap(), embedded);

    let forced = world
        .run(&["skill", "--install", "--codex", "--force"])
        .await;
    assert_eq!(forced.exit, Exit::SUCCESS, "{forced:?}");
    assert_eq!(std::fs::read_to_string(&meta_file).unwrap(), embedded_meta);
}

#[tokio::test]
async fn skill_install_and_uninstall_refuse_modified_files_and_symlinks_without_force() {
    let embedded = include_str!("../../../../skills/switch/SKILL.md");
    let mut world = World::new();
    let cfg = world.home.join("custom-claude");
    world.set("CLAUDE_CONFIG_DIR", cfg.to_str().unwrap());

    let skill_file = cfg.join("skills/switch/SKILL.md");
    std::fs::create_dir_all(skill_file.parent().unwrap()).unwrap();
    std::fs::write(&skill_file, "local edits\n").unwrap();

    let conflict = world.run(&["skill", "--install"]).await;
    assert_eq!(conflict.exit, Exit::CONFLICT, "{conflict:?}");
    assert_eq!(
        std::fs::read_to_string(&skill_file).unwrap(),
        "local edits\n"
    );

    let uninstall_conflict = world.run(&["skill", "--uninstall"]).await;
    assert_eq!(
        uninstall_conflict.exit,
        Exit::CONFLICT,
        "{uninstall_conflict:?}"
    );

    let forced = world.run(&["skill", "--install", "--force"]).await;
    assert_eq!(forced.exit, Exit::SUCCESS, "{forced:?}");
    assert_eq!(std::fs::read_to_string(&skill_file).unwrap(), embedded);

    #[cfg(unix)]
    {
        let other = world.home.join("other-skill.md");
        std::fs::write(&other, "symlink target\n").unwrap();
        std::fs::remove_file(&skill_file).unwrap();
        std::os::unix::fs::symlink(&other, &skill_file).unwrap();

        let sym_conflict = world.run(&["skill", "--install"]).await;
        assert_eq!(sym_conflict.exit, Exit::CONFLICT, "{sym_conflict:?}");

        let sym_forced = world.run(&["skill", "--install", "--force"]).await;
        assert_eq!(sym_forced.exit, Exit::SUCCESS, "{sym_forced:?}");
        assert!(
            !std::fs::symlink_metadata(&skill_file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "symlink target\n");
    }
}

#[tokio::test]
async fn hook_print_and_install_merge_claude_and_codex_preserving_siblings() {
    let mut world = World::new();
    let claude_dir = world.home.join("claude-cfg");
    let codex_dir = world.home.join("codex-cfg");
    world.set("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap());
    world.set("CODEX_HOME", codex_dir.to_str().unwrap());

    // `tug hook print` prints valid JSON without writing files.
    let printed = world.run(&["hook", "print"]).await;
    assert_eq!(printed.exit, Exit::SUCCESS, "{printed:?}");
    let doc: serde_json::Value = serde_json::from_str(&printed.out).unwrap();
    assert_eq!(doc["statusLine"]["command"], "tug statusline");
    assert_eq!(
        doc["hooks"]["Stop"][0]["hooks"][0]["command"],
        "tug hook stop"
    );
    assert!(!claude_dir.exists());

    let bad = world
        .run(&["hook", "print", "--codex", "--statusline"])
        .await;
    assert_eq!(bad.exit, Exit::USAGE, "{bad:?}");

    // Seed Claude settings.json with unrelated keys and sibling hooks.
    let claude_file = claude_dir.join("settings.json");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        &claude_file,
        r#"{
  "theme": "dark",
  "hooks": {
    "Stop": [{ "hooks": [{ "type": "command", "command": "notify-user" }] }],
    "PreToolUse": [{ "hooks": [{ "type": "command", "command": "guard" }] }]
  }
}
"#,
    )
    .unwrap();

    let installed = world.run(&["hook", "install", "--all"]).await;
    assert_eq!(installed.exit, Exit::SUCCESS, "{installed:?}");

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_file).unwrap()).unwrap();
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["statusLine"]["command"], "tug statusline");
    assert_eq!(after["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(after["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);

    let codex_file = codex_dir.join("hooks.json");
    let codex_doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&codex_file).unwrap()).unwrap();
    assert!(codex_doc.get("statusLine").is_none());
    assert_eq!(
        codex_doc["hooks"]["Stop"][0]["hooks"][0]["command"],
        "tug hook stop"
    );

    // Repeat install is idempotent.
    let again = world.run(&["hook", "install", "--all"]).await;
    assert_eq!(again.exit, Exit::SUCCESS, "{again:?}");
    assert!(again.out.contains("already installed"), "{}", again.out);

    // Uninstall removes only Tug entries and preserves sibling hooks and keys.
    let removed = world.run(&["hook", "uninstall", "--all"]).await;
    assert_eq!(removed.exit, Exit::SUCCESS, "{removed:?}");
    let claude_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_file).unwrap()).unwrap();
    assert_eq!(claude_after["theme"], "dark");
    assert!(claude_after.get("statusLine").is_none());
    assert_eq!(claude_after["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(
        claude_after["hooks"]["Stop"][0]["hooks"][0]["command"],
        "notify-user"
    );
    let codex_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&codex_file).unwrap()).unwrap();
    assert_eq!(codex_after, serde_json::json!({}));
}

#[tokio::test]
async fn hook_install_refuses_foreign_statusline_and_malformed_json() {
    let mut world = World::new();
    let claude_dir = world.home.join("claude-guard");
    world.set("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap());
    std::fs::create_dir_all(&claude_dir).unwrap();
    let claude_file = claude_dir.join("settings.json");

    std::fs::write(
        &claude_file,
        r#"{"statusLine":{"type":"command","command":"my-custom-bar"}}"#,
    )
    .unwrap();

    // Conflict without --force, but --stop alone still succeeds.
    let conflict = world.run(&["hook", "install"]).await;
    assert_eq!(conflict.exit, Exit::CONFLICT, "{conflict:?}");

    let stop_only = world.run(&["hook", "install", "--stop"]).await;
    assert_eq!(stop_only.exit, Exit::SUCCESS, "{stop_only:?}");
    let mid: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_file).unwrap()).unwrap();
    assert_eq!(mid["statusLine"]["command"], "my-custom-bar");

    // --force replaces the foreign statusLine.
    let forced = world
        .run(&["hook", "install", "--statusline", "--force"])
        .await;
    assert_eq!(forced.exit, Exit::SUCCESS, "{forced:?}");
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_file).unwrap()).unwrap();
    assert_eq!(after["statusLine"]["command"], "tug statusline");

    // Malformed JSON fails with Exit::FAILURE without overwriting the file.
    std::fs::write(&claude_file, "{not valid json").unwrap();
    let corrupt = world.run(&["hook", "install"]).await;
    assert_eq!(corrupt.exit, Exit::FAILURE, "{corrupt:?}");
    assert_eq!(
        std::fs::read_to_string(&claude_file).unwrap(),
        "{not valid json"
    );
}

#[tokio::test]
async fn codex_thread_id_and_stdin_fallback_work_for_advice_hook_and_statusline() {
    let sid = "019c1234-5678-7000-8000-000000000001";
    let mut world = World::new();
    world.set("CODEX_THREAD_ID", sid);
    let advice = sample_advice();
    let hook_msg = StopHookAction::OutOfBand {
        account: text("work"),
        to: text("alt"),
        reread: Some(42_000),
        block: false,
    };
    let quota_summary = sample_quota_summary();
    let mut detail = sample_session_detail();
    detail.id = text(sid);
    detail.models[0].model = text("gpt-5.4");
    detail.models[0].family = tug_protocol::Family::Other;
    let mut second = detail.models[0].clone();
    second.model = text("o3");
    second.account = Some(AccountRef {
        id: ALT,
        name: Some(text("alt")),
    });
    detail.models.push(second);
    let decline = AdviceDeclineReply {
        recorded: true,
        cooldown_until: Some(at(HOUR)),
    };
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/sessions", &sessions())
            .json("GET /v1/quota", &quota_summary)
            .json(&format!("GET /v1/sessions/{sid}"), &detail)
            .json(&format!("GET /v1/sessions/{sid}/advice"), &advice)
            .json(&format!("POST /v1/sessions/{sid}/advice/decline"), &decline)
            .json(
                &format!("POST /v1/sessions/{sid}/advice/stop-hook"),
                &hook_msg,
            ),
    );

    // Implicit and explicit `.` both resolve from CODEX_THREAD_ID.
    let shown = world.run(&["advice"]).await;
    assert_eq!(shown.exit, Exit::SUCCESS, "{shown:?}");
    assert!(shown.out.contains("Move to: alt"), "{}", shown.out);

    let declined = world.run(&["advice", "decline", "."]).await;
    assert_eq!(declined.exit, Exit::SUCCESS, "{declined:?}");
    assert!(
        declined.out.contains("Move advice declined"),
        "{}",
        declined.out
    );

    // `tug hook stop` reads CODEX_THREAD_ID and emits non-blocking systemMessage.
    let hooked = world.run(&["hook", "stop"]).await;
    assert_eq!(hooked.exit, Exit::SUCCESS, "{hooked:?}");
    let parsed: serde_json::Value = serde_json::from_str(hooked.out.trim()).unwrap();
    assert!(
        parsed["systemMessage"]
            .as_str()
            .unwrap()
            .contains("tug pin . alt"),
        "{parsed}"
    );

    // `tug statusline` reads `{"thread_id":...}` from stdin when env vars are unset
    // and prints the Codex model name instead of "Other".
    let stdin_world = World::new();
    let _fake2 = stdin_world.serve(
        Replies::new()
            .json("GET /v1/quota", &quota_summary)
            .json(&format!("GET /v1/sessions/{sid}"), &detail)
            .json(&format!("GET /v1/sessions/{sid}/advice"), &advice),
    );
    let streams = crate::support::Streams::default();
    let payload = format!(r#"{{"thread_id":"{sid}"}}"#);
    let sl = stdin_world
        .run_typing(
            &["statusline"],
            std::io::BufReader::new(std::io::Cursor::new(payload.into_bytes())),
            false,
            &streams,
            false,
        )
        .await;
    assert_eq!(sl.exit, Exit::SUCCESS, "{sl:?}");
    assert!(sl.out.contains("gpt-5.4"), "{}", sl.out);
    assert!(!sl.out.contains("Other"), "{}", sl.out);
    assert!(sl.out.contains("| move to alt"), "{}", sl.out);
}
