//! `GET` and `PATCH /v1/settings`, and `POST /v1/server/reload`: the
//! settings in force, the edits of the config file, and the file read again.

use std::fs::File;
use std::time::Duration;

use tug_protocol::{
    ErrorCode, Place, Settings, SettingsChanged, SettingsEdit, SettingsPatch, Text, ThresholdKey,
    Thresholds,
};

use crate::bench::{Bench, Setup, refused, request};

/// The thresholds of a pool that sets one number for every bucket.
fn whole(ratio: f64) -> Thresholds {
    Thresholds::from_iter([(ThresholdKey::Default, ratio)])
}

/// `edits`, sent in one `PATCH /v1/settings`.
async fn patch(
    bench: &Bench,
    edits: Vec<SettingsEdit>,
) -> Result<SettingsChanged, tug_client::Error> {
    bench.client.edit_settings(&SettingsPatch { edits }).await
}

/// The priority of each account, by ID, as `GET /v1/accounts` reads.
async fn priorities(bench: &Bench) -> Vec<(u64, i32)> {
    let list = bench.client.accounts().await.unwrap();
    list.accounts
        .iter()
        .map(|account| (account.id, account.priority))
        .collect()
}

#[tokio::test]
async fn a_priority_changed_through_the_api_keeps_the_files_comments_and_is_in_force() {
    // The dashboard's prioritize button: the reply is how the caller learns the
    // number `first` wrote, and the reload after the write is what makes it
    // live.
    let file = "# The owner's own notes.\n\
        [accounts.work]\n\
        # Preferred while it lasts.\n\
        priority = 3\n\
        \n\
        [accounts.spare]\n\
        priority = 5 # the fallback\n";
    let bench = Setup::new()
        .config(file)
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;
    assert_eq!(priorities(&bench).await, [(1, 3), (2, 5)]);
    let before = bench.core.subscribe().0;

    let first = SettingsEdit::Priority {
        account: 2,
        place: Place::First,
    };
    let changed = patch(&bench, vec![first]).await.unwrap();
    // One below the lowest in the file, and the 0 of every account the file
    // does not list.
    let named: Vec<(u64, i32)> = changed
        .accounts
        .iter()
        .map(|account| (account.id, account.priority))
        .collect();
    assert_eq!(named, [(2, -1)]);
    assert!(changed.dropped.is_empty());
    assert_eq!(changed.settings, bench.client.settings().await.unwrap());
    assert_ne!(changed.settings.last_event.as_str(), before.to_string());

    // In force: the account reads its new priority, and the pool's next
    // request would go to it.
    assert_eq!(priorities(&bench).await, [(1, 3), (2, -1)]);
    let server = bench.client.server().await.unwrap();
    let next = server.next[0].account.as_ref().unwrap();
    assert_eq!(
        (next.id, next.name.as_ref().map(Text::as_str)),
        (2, Some("spare"))
    );

    // The file keeps the person's comments, and holds the number.
    let text = bench.config_text();
    for kept in [
        "# The owner's own notes.\n",
        "# Preferred while it lasts.\n",
        "priority = 3\n",
        "# the fallback",
    ] {
        assert!(text.contains(kept), "{kept:?} went: {text}");
    }
    assert!(text.contains("priority = -1"), "{text}");

    // Two edits in one write: a number, and `last` worked out on the file
    // the first edit left.
    let edits = vec![
        SettingsEdit::Priority {
            account: 1,
            place: Place::At { priority: 7 },
        },
        SettingsEdit::Priority {
            account: 2,
            place: Place::Last,
        },
    ];
    let changed = patch(&bench, edits).await.unwrap();
    let named: Vec<(u64, i32)> = changed
        .accounts
        .iter()
        .map(|account| (account.id, account.priority))
        .collect();
    assert_eq!(named, [(1, 7), (2, 8)]);
    assert_eq!(priorities(&bench).await, [(1, 7), (2, 8)]);
}

#[tokio::test]
async fn a_threshold_edit_answers_the_settings_in_force_and_what_it_dropped() {
    let file = "[pool]\n# Switch before the week is spent.\n\
        switch_threshold = { default = 0.98, unified7d = 0.8 }\n";
    let bench = Setup::new().config(file).start().await;
    let settings = bench.client.settings().await.unwrap();
    let table = Thresholds::from_iter([
        (ThresholdKey::Default, 0.98),
        (ThresholdKey::Unified7d, 0.8),
    ]);
    assert_eq!(settings.pool.switch_threshold, table);
    // The file is read fresh for each edit, so a change made on disk since the
    // server read it is kept.
    bench.write_config(&format!("{file}# Added by hand.\n"));

    // One number replaces the table and names what it dropped.
    let edit = SettingsEdit::SwitchThreshold { ratio: 0.91 };
    let changed = patch(&bench, vec![edit]).await.unwrap();
    assert_eq!(changed.settings.pool.switch_threshold, whole(0.91));
    assert_eq!(changed.dropped, [ThresholdKey::Unified7d]);
    assert!(changed.accounts.is_empty());
    assert_eq!(changed.settings, bench.client.settings().await.unwrap());
    let server = bench.client.server().await.unwrap();
    assert_eq!(server.thresholds, whole(0.91));
    let text = bench.config_text();
    assert!(text.contains("switch_threshold = 0.91"), "{text}");
    for kept in ["# Switch before the week is spent.", "# Added by hand."] {
        assert!(text.contains(kept), "{kept:?} went: {text}");
    }

    // The number is stored as given: the command line works out the tenths of a
    // percent.
    let edit = SettingsEdit::SwitchThreshold { ratio: 0.916 };
    let changed = patch(&bench, vec![edit]).await.unwrap();
    assert_eq!(changed.settings.pool.switch_threshold, whole(0.916));
    assert!(changed.dropped.is_empty());

    // One entry, and the entry taken out again.
    let edit = SettingsEdit::SwitchThresholdEntry {
        key: ThresholdKey::Unified5h,
        ratio: 0.85,
    };
    let changed = patch(&bench, vec![edit]).await.unwrap();
    let entry = Thresholds::from_iter([
        (ThresholdKey::Default, 0.916),
        (ThresholdKey::Unified5h, 0.85),
    ]);
    assert_eq!(changed.settings.pool.switch_threshold, entry);
    assert!(changed.dropped.is_empty());
    let edit = SettingsEdit::SwitchThresholdDrop {
        key: ThresholdKey::Unified5h,
    };
    let changed = patch(&bench, vec![edit]).await.unwrap();
    assert_eq!(changed.settings.pool.switch_threshold, whole(0.916));
    assert_eq!(
        bench.client.server().await.unwrap().thresholds,
        whole(0.916)
    );
}

#[tokio::test]
async fn a_ratio_out_of_range_is_a_400_and_nothing_is_written() {
    // A value out of range, and one that is no number, are refused, and the
    // file stays as it was.
    let file = "[pool]\nswitch_threshold = 0.95\n";
    let bench = Setup::new().config(file).account(1, "work").start().await;
    let before = bench.core.subscribe().0;
    let settings = bench.client.settings().await.unwrap();

    for ratio in [0.0, 1.01, -0.05, 98.0] {
        let edits = [
            SettingsEdit::SwitchThreshold { ratio },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Unified7d,
                ratio,
            },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Default,
                ratio,
            },
        ];
        for edit in edits {
            // A good edit beside it is not made either.
            let good = SettingsEdit::Priority {
                account: 1,
                place: Place::First,
            };
            let problem = refused(patch(&bench, vec![good, edit]).await);
            assert_eq!(
                (problem.status, problem.code),
                (400, ErrorCode::InvalidSetting)
            );
            assert_eq!(
                problem.title.as_str(),
                "the value is not one the setting may hold"
            );
            let detail = problem.detail.unwrap();
            assert!(
                detail.as_str().contains("above 0 and at most 1"),
                "{detail}"
            );
        }
    }
    // The default is the fallback, and cannot be dropped.
    let drop = SettingsEdit::SwitchThresholdDrop {
        key: ThresholdKey::Default,
    };
    let problem = refused(patch(&bench, vec![drop]).await);
    assert_eq!(problem.code, ErrorCode::InvalidSetting);

    // A ratio that is no number, and a patch of no edit or of more than
    // eight, are no request this route takes.
    let mut bodies: Vec<String> = ["\"0.9\"", "true", "[0.95]", "null", "{}"]
        .iter()
        .map(|ratio| format!(r#"{{"edits":[{{"edit":"switch_threshold","ratio":{ratio}}}]}}"#))
        .collect();
    bodies.push(r#"{"edits":[]}"#.to_owned());
    let nine = [r#"{"edit":"switch_threshold","ratio":0.9}"#; 9].join(",");
    bodies.push(format!(r#"{{"edits":[{nine}]}}"#));
    bodies.push(r#"{"edits":[{"edit":"hold_seconds","seconds":5}]}"#.to_owned());
    for body in &bodies {
        let reply = bench
            .raw(&request("PATCH", "/v1/settings", Some(body)))
            .await;
        assert_eq!(reply.status, 400, "{body}");
        assert_eq!(reply.problem().code, ErrorCode::BadRequest, "{body}");
    }

    assert_eq!(bench.config_text(), file);
    assert_eq!(bench.client.settings().await.unwrap(), settings);
    assert_eq!(
        bench.core.subscribe().0,
        before,
        "something was put in force"
    );
}

#[tokio::test]
async fn a_file_that_fails_its_check_is_a_409_in_the_checks_own_words() {
    // A refused change carries the reason, and nothing is written. The reason
    // is the check's own, which names the key and never repeats a string value
    // from the file.
    let bench = Setup::new()
        .config("[accounts.work]\npriority = 1\n")
        .account(1, "work")
        .start()
        .await;
    let broken = "[pool]\nadvisor_eligibility = \"MARKED-loose\"\n[accounts.work]\npriority = 1\n";
    bench.write_config(broken);

    let threshold = patch(&bench, vec![SettingsEdit::SwitchThreshold { ratio: 0.9 }]).await;
    let priority = SettingsEdit::Priority {
        account: 1,
        place: Place::Last,
    };
    let priority = patch(&bench, vec![priority]).await;
    let rename = tug_protocol::RenameAccount {
        name: "home".to_owned(),
    };
    let rename = bench.client.rename_account(1, &rename).await;
    for problem in [refused(threshold), refused(priority), refused(rename)] {
        assert_eq!(
            (problem.status, problem.code),
            (409, ErrorCode::ConfigInvalid)
        );
        assert_eq!(
            problem.title.as_str(),
            "the config file does not pass its check; the detail says why"
        );
        let detail = problem.detail.unwrap();
        assert!(
            detail.as_str().contains("`pool.advisor_eligibility`"),
            "{detail}"
        );
        assert!(!detail.as_str().contains("MARKED"), "{detail}");
    }
    assert_eq!(bench.config_text(), broken);
    let list = bench.client.accounts().await.unwrap();
    assert_eq!(list.accounts[0].name.as_str(), "work");
}

#[tokio::test]
async fn a_held_lock_is_a_423_that_names_the_lock_file() {
    let bench = Setup::new()
        .config("[accounts.work]\npriority = 1\n")
        .account(1, "work")
        .start()
        .await;
    // Another program holds the lock, as an edit of `tug` with the server
    // down would.
    let path = bench.folder.join("config.toml.lock");
    let lock = File::create(&path).unwrap();
    lock.lock().unwrap();

    let edit = SettingsEdit::SwitchThreshold { ratio: 0.9 };
    let threshold = patch(&bench, vec![edit.clone()]).await;
    let rename = tug_protocol::RenameAccount {
        name: "home".to_owned(),
    };
    let rename = bench.client.rename_account(1, &rename).await;
    for problem in [refused(threshold), refused(rename)] {
        assert_eq!(
            (problem.status, problem.code),
            (423, ErrorCode::ConfigLocked)
        );
        let lock_file = path.display().to_string();
        assert_eq!(
            problem.detail.as_ref().map(Text::as_str),
            Some(lock_file.as_str())
        );
    }
    assert_eq!(bench.config_text(), "[accounts.work]\npriority = 1\n");

    // Once the lock is let go, the same edit is made.
    drop(lock);
    let changed = patch(&bench, vec![edit]).await.unwrap();
    assert_eq!(changed.settings.pool.switch_threshold, whole(0.9));
}

#[tokio::test]
async fn a_reload_puts_the_file_in_force_and_names_the_keys_that_wait() {
    // Live-reloadable settings take effect immediately while restart-only keys
    // are reported in `file.restart_needed`.
    let bench = Setup::new()
        .config("[pool]\nhold_seconds = 30\n")
        .start()
        .await;
    bench.write_config("[pool]\nhold_seconds = 60\nswitch_threshold = 0.9\n");
    let settings: Settings = bench.client.reload().await.unwrap();
    assert_eq!(settings.pool.switch_threshold, whole(0.9));
    // The hold takes effect at a restart, and the reply says it waits.
    assert_eq!(settings.pool.hold_seconds, 30);
    let waiting: Vec<&str> = settings
        .file
        .restart_needed
        .iter()
        .map(Text::as_str)
        .collect();
    assert_eq!(waiting, ["pool.hold_seconds"]);
    assert_eq!(settings.file.fault, None);
    assert!(settings.file.exists);
    assert_eq!(
        settings.file.path.as_str(),
        bench.config().display().to_string()
    );
    assert_eq!(settings, bench.client.settings().await.unwrap());
    assert_eq!(
        settings.last_event.as_str(),
        bench.core.subscribe().0.to_string()
    );
    assert_eq!(bench.client.server().await.unwrap().thresholds, whole(0.9));

    // The hold set back: nothing waits.
    bench.write_config("[pool]\nhold_seconds = 30\n");
    let settings = bench.client.reload().await.unwrap();
    assert!(settings.file.restart_needed.is_empty());
    assert_eq!(settings.pool.switch_threshold, whole(0.98));

    // A server that is stopping takes no reload.
    bench.core.shutdown(Duration::from_secs(1)).await;
    let problem = refused(bench.client.reload().await);
    assert_eq!((problem.status, problem.code), (503, ErrorCode::Stopping));
}

#[tokio::test]
async fn a_reload_of_a_file_that_fails_its_check_is_a_409_and_the_old_settings_stay() {
    let bench = Setup::new()
        .config("[pool]\nswitch_threshold = 0.9\n")
        .start()
        .await;
    let before = bench.client.settings().await.unwrap();
    bench.write_config("[pool]\nswitch_threshold = 0.9\nadvisor_eligibility = \"MARKED-loose\"\n");

    let problem = refused(bench.client.reload().await);
    assert_eq!(
        (problem.status, problem.code),
        (409, ErrorCode::ConfigInvalid)
    );
    let detail = problem.detail.unwrap();
    assert!(
        detail.as_str().contains("`pool.advisor_eligibility`"),
        "{detail}"
    );
    assert!(!detail.as_str().contains("MARKED"), "{detail}");

    // The settings in force stay, and the fault is the file's.
    let after = bench.client.settings().await.unwrap();
    assert_eq!(after.pool, before.pool);
    assert_eq!(after.file.fault.as_ref(), Some(&detail));
    let server = bench.client.server().await.unwrap();
    assert_eq!(server.config_fault.as_ref(), Some(&detail));

    // The file mended: the fault goes and the file is in force.
    bench.write_config("[pool]\nswitch_threshold = 0.8\n");
    let mended = bench.client.reload().await.unwrap();
    assert_eq!(mended.file.fault, None);
    assert_eq!(mended.pool.switch_threshold, whole(0.8));
}

/// An account signed in with no name is named by its email address, and the
/// config file keys its table by that name. A misspelt key in the table reaches
/// no problem's detail with the address in it: each detail is the check's safe
/// form, which writes the table as `accounts.<an account>` with the line and
/// column. The owner's own screens, `GET /v1/settings` and `GET /v1/server`,
/// show the key as written.
#[tokio::test]
async fn a_config_fault_in_an_accounts_table_names_no_address_in_a_problem() {
    const ADDRESS: &str = "ada@example.com";
    let good = format!("[accounts.\"{ADDRESS}\"]\npriority = 1\n");
    let bench = Setup::new().config(&good).account(1, ADDRESS).start().await;
    let broken = format!("[accounts.\"{ADDRESS}\"]\nprioritty = 1\n");
    bench.write_config(&broken);

    let rename = tug_protocol::RenameAccount {
        name: "home".to_owned(),
    };
    let edit = SettingsEdit::SwitchThreshold { ratio: 0.9 };
    let problems = [
        refused(bench.client.reload().await),
        refused(patch(&bench, vec![edit]).await),
        refused(bench.client.rename_account(1, &rename).await),
    ];
    for problem in &problems {
        assert_eq!(
            (problem.status, problem.code),
            (409, ErrorCode::ConfigInvalid)
        );
        let detail = problem.detail.as_ref().map(Text::as_str).unwrap_or("");
        assert!(
            !detail.contains(ADDRESS) && !detail.contains('@'),
            "{detail}"
        );
        assert!(detail.contains("accounts.<an account>"), "{detail}");
        assert!(detail.contains("line 2"), "{detail}");
    }
    assert_eq!(bench.config_text(), broken);

    // The fault the owner reads names the key as the file writes it.
    let written = format!("accounts.\"{ADDRESS}\".prioritty");
    let settings = bench.client.settings().await.unwrap();
    let fault = settings.file.fault.as_ref().map(Text::as_str).unwrap_or("");
    assert!(fault.contains(&written), "{fault}");
    let server = bench.client.server().await.unwrap();
    assert_eq!(server.config_fault, settings.file.fault);
}

/// The command line prints the fault of `GET /v1/settings` for a
/// `config_invalid` refusal. A `PATCH` refused for a file that fails its check
/// leaves that fault, in full, as the settings' fault, with no reload first and
/// before the file's watcher has looked, so the settings read at once name the
/// key as the file writes it.
#[tokio::test]
async fn a_patch_refused_as_config_invalid_leaves_its_fault_in_the_settings_at_once() {
    const ADDRESS: &str = "ada@example.com";
    let good = format!("[accounts.\"{ADDRESS}\"]\npriority = 1\n");
    let bench = Setup::new().config(&good).account(1, ADDRESS).start().await;
    bench.write_config(&format!("[accounts.\"{ADDRESS}\"]\nprioritty = 1\n"));

    let edit = SettingsEdit::SwitchThreshold { ratio: 0.9 };
    let problem = refused(patch(&bench, vec![edit]).await);
    assert_eq!(
        (problem.status, problem.code),
        (409, ErrorCode::ConfigInvalid)
    );
    let settings = bench.client.settings().await.unwrap();
    let fault = settings.file.fault.as_ref().map(Text::as_str).unwrap_or("");
    let written = format!("accounts.\"{ADDRESS}\".prioritty");
    assert!(fault.contains(&written), "{fault}");
    let server = bench.client.server().await.unwrap();
    assert_eq!(server.config_fault, settings.file.fault);
}

#[tokio::test]
async fn settings_accounts_and_ends_at_edit_round_trip() {
    let file = "[pool.compact_before_switch]\n\
        enabled = true\n\
        margin = 0.05\n\
        min_body_bytes = 500000\n\
        cooldown_seconds = 900\n\
        [proxy]\n\
        pool_quota_headers = false\n\
        [accounts.work]\n\
        max_usage = { unified7d = 0.8 }\n\
        max_spend = 50.0\n\
        allow_extra_usage = true\n\
        prefer_extra_usage = false\n";
    let bench = Setup::new().config(file).account(1, "work").start().await;

    let server = bench.client.server().await.unwrap();
    let compact = server.compact_before_switch.unwrap();
    assert!((compact.margin - 0.05).abs() < 1e-12);
    assert_eq!(
        (
            compact.enabled,
            compact.min_body_bytes,
            compact.cooldown_seconds,
            compact.asked
        ),
        (true, 500_000, 900, 0)
    );
    let settings = bench.client.settings().await.unwrap();
    assert!(!settings.proxy.unwrap().pool_quota_headers);
    assert!(settings.pool.compact_before_switch.unwrap().enabled);

    let accounts = bench.client.accounts().await.unwrap();
    let work = &accounts.accounts[0];
    assert_eq!(work.max_usage.as_ref().and_then(|c| c.unified7d), Some(0.8));
    assert_eq!(work.max_spend, Some(50.0));
    assert_eq!(
        (
            work.allow_extra_usage,
            work.prefer_extra_usage,
            work.ends_at
        ),
        (true, false, None)
    );

    // Set ends_at via PATCH /v1/settings.
    let set = SettingsEdit::EndsAt {
        account: 1,
        ends_at: Some("2027-01-15T12:00:00Z".to_owned()),
    };
    let changed = patch(&bench, vec![set]).await.unwrap();
    assert!(changed.accounts[0].ends_at.is_some());
    assert!(
        bench
            .config_text()
            .contains("ends_at = \"2027-01-15T12:00:00Z\"")
    );

    // Invalid ends_at is refused 400 and leaves the file untouched.
    let before = bench.config_text();
    let bad = SettingsEdit::EndsAt {
        account: 1,
        ends_at: Some("not-a-timestamp".to_owned()),
    };
    let problem = refused(patch(&bench, vec![bad]).await);
    assert_eq!(
        (problem.status, problem.code),
        (400, ErrorCode::InvalidSetting)
    );
    assert_eq!(bench.config_text(), before);

    // Clear ends_at via PATCH /v1/settings.
    let clear = SettingsEdit::EndsAt {
        account: 1,
        ends_at: None,
    };
    let cleared = patch(&bench, vec![clear]).await.unwrap();
    assert_eq!(cleared.accounts[0].ends_at, None);
    assert!(!bench.config_text().contains("ends_at"));

    // Set allowed_models via PATCH /v1/settings and confirm serves/eligibility updates.
    let set_models = SettingsEdit::AllowedModels {
        account: 1,
        models: vec!["*fable*".to_owned()],
    };
    let restricted = patch(&bench, vec![set_models]).await.unwrap();
    assert_eq!(
        restricted.accounts[0].allowed_models,
        vec![tug_protocol::Text::new("*fable*")]
    );
    assert!(
        bench
            .config_text()
            .contains("allowed_models = [\"*fable*\"]")
    );
    let opus = restricted.accounts[0]
        .serves
        .iter()
        .find(|s| s.family == tug_protocol::Family::Opus)
        .unwrap();
    assert_eq!(opus.cannot_serve, Some(tug_protocol::CannotServe::Route));
    let fable = restricted.accounts[0]
        .serves
        .iter()
        .find(|s| s.family == tug_protocol::Family::Fable)
        .unwrap();
    assert_eq!(fable.cannot_serve, None);

    // Clear allowed_models via PATCH /v1/settings.
    let clear_models = SettingsEdit::AllowedModels {
        account: 1,
        models: Vec::new(),
    };
    let unrestricted = patch(&bench, vec![clear_models]).await.unwrap();
    assert!(unrestricted.accounts[0].allowed_models.is_empty());
    assert!(!bench.config_text().contains("allowed_models"));
}

#[tokio::test]
async fn distribute_sessions_and_persist_affinity_edit_live_and_populate_adaptive_stats() {
    let bench = Setup::new()
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;

    let before = bench.client.server().await.unwrap();
    assert_eq!(before.distribute_mode, tug_protocol::DistributionMode::Off);
    assert!(before.adaptive.is_empty());
    assert!(before.expiry_routing.is_some());

    let changed = patch(
        &bench,
        vec![
            SettingsEdit::DistributeSessions {
                mode: tug_protocol::DistributionMode::Adaptive,
            },
            SettingsEdit::PersistSessionAffinity { enabled: true },
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        changed.settings.pool.distribute_sessions,
        tug_protocol::DistributionMode::Adaptive
    );
    assert!(changed.settings.pool.persist_session_affinity);
    assert!(changed.settings.pool.adaptive_distribution.is_some());
    assert!(changed.settings.pool.expiry_routing.is_some());

    let after = bench.client.server().await.unwrap();
    assert_eq!(
        after.distribute_mode,
        tug_protocol::DistributionMode::Adaptive
    );
    assert_eq!(after.adaptive.len(), 2);
    assert_eq!(after.adaptive.iter().filter(|r| r.next).count(), 1);
    assert!(
        bench
            .config_text()
            .contains("distribute_sessions = \"adaptive\"")
    );
    assert!(
        bench
            .config_text()
            .contains("persist_session_affinity = true")
    );
}
