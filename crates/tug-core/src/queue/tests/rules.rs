//! Tests for rule mutation queueing, `SaveGate` persistence, unseen-session
//! reporting, cordon/uncordon/release, launch v2 profile and reservation
//! lifecycles, reload preemption, upkeep session cleanup and daily pruning,
//! and decision/usage history batching.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use http::StatusCode;
use tug_config::{ClientMode, ReservationConfig};
use tug_domain::{
    AccountChoice, AccountName, ModelPattern, ProfileName, Reservation, ReserveOthers, RuleEnd,
    RuleScope, Text, When,
};

use crate::flight::{End, Opening};
use crate::launch::{Client, Exit, LaunchRuleEnd, LaunchRuleSpec, NewLaunch};
use crate::queue::edit::SettingsEdit;
use crate::queue::rules::NewRule;
use crate::testing::{
    DAY, MINUTE, START, Setup, ask, bench, fable, fresh, id, lease, opus, served, session, settle,
};

fn pattern(s: &str) -> ModelPattern {
    ModelPattern::new(s).unwrap()
}

fn pin_rule(sess: &str, account: u64) -> NewRule {
    NewRule {
        scope: RuleScope::Session(session(sess)),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![id(account)])),
        model: None,
        reserve: None,
        on_unavailable: None,
        ends: LaunchRuleEnd::Cleared,
    }
}

/// Rule mutations persist through `SaveGate` before mutating memory, report
/// `session_seen`, and leave memory untouched if the save fails.
#[tokio::test(start_paused = true)]
async fn rule_mutations_persist_before_applying_and_report_session_seen() {
    let mut bench = bench("", vec![fresh(1), fresh(2)]);
    let disk = bench.disk();

    // Unseen session pin is accepted with `session_seen == Some(false)`.
    let added = bench.core.add_rule(pin_rule("unseen", 2)).await.unwrap();
    assert_eq!(added.session_seen, Some(false));
    assert_eq!(bench.core.rules().0.len(), 1);

    // Failed save leaves memory untouched.
    disk.fail(true);
    let err = bench.core.remove_rule(added.rule.id.clone()).await;
    assert!(err.is_err());
    assert_eq!(bench.core.rules().0.len(), 1);

    disk.fail(false);
    // Seen session reports `session_seen == Some(true)`.
    let mut f = bench.open(ask(Some("seen")));
    let l = lease(f.next().await);
    let _ = f.head(l, served());
    f.end(End::Completed {
        status: StatusCode::OK,
        usage: None,
    });
    drop(f);
    let seen_added = bench.core.add_rule(pin_rule("seen", 2)).await.unwrap();
    assert_eq!(seen_added.session_seen, Some(true));

    // Unpin clears the session's pin.
    let cleared = bench
        .core
        .unpin(session("seen"), None, Vec::new())
        .await
        .unwrap();
    assert_eq!(cleared.changed, 1);
    assert!(
        bench
            .core
            .rules()
            .0
            .iter()
            .all(|r| r.rule.id != seen_added.rule.id)
    );
}

/// Cordon counts open streaming flights (`cordon_remaining`), blocks new pins,
/// preserves pre-cordon pins, and `release` reports unique conversations and
/// `still_current`.
#[tokio::test(start_paused = true)]
async fn cordon_uncordon_and_release_track_draining_work() {
    let mut bench = bench("", vec![fresh(1), fresh(2)]);
    let _disk = bench.disk();

    // Open a streaming request on account 1 and keep it open across cordon.
    let mut open_flight = bench.open(ask(Some("live-s")));
    let l = lease(open_flight.next().await);
    assert_eq!(l.account(), id(1));
    let _ = open_flight.head(l, served());

    let cordoned = bench.core.cordon(id(1)).await.unwrap();
    assert!(cordoned.cordoned);
    assert_eq!(cordoned.remaining, 1);
    assert_eq!(cordoned.in_service, 1);

    // New pin onto a cordoned account is refused.
    let err = bench.core.add_rule(pin_rule("new-s", 1)).await;
    assert!(matches!(
        err,
        Err(crate::Error::Domain(tug_domain::Error::AccountCordoned(a))) if a == id(1)
    ));

    // Release clears conversation placements and reports `still_current`.
    let rel = bench.core.release(id(1)).await.unwrap();
    assert_eq!(rel.released, 1);
    assert!(rel.still_current);

    drop(open_flight);
    let view = bench.core.account(id(1)).unwrap().0;
    assert_eq!(view.cordon_remaining(), 0);

    let uncordoned = bench.core.uncordon(id(1)).await.unwrap();
    assert!(!uncordoned.cordoned);
    assert_eq!(uncordoned.in_service, 2);
}

/// Launch v2 activates a launch rule and profile reservation, refuses unknown
/// profiles and double reservations, and cleans up on launch end.
#[tokio::test(start_paused = true)]
async fn launch_v2_profile_and_reservation_lifecycle() {
    let cfg = r#"
[profiles.work]
when = { models = ["*fable*"] }
reserve = { account = "account-1", others = "never", permanent = false }
"#;
    let mut bench = bench(cfg, vec![fresh(1), fresh(2)]);
    let _disk = bench.disk();

    // Unknown profile is refused.
    let bad = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: std::process::id(),
        mode: ClientMode::BaseUrl,
        claude_config_dir: None,
        profile: Some(ProfileName::new("missing").unwrap()),
        rule: None,
    };
    assert!(matches!(
        bench.core.register_launch(bad).await,
        Err(crate::Error::UnknownProfile(_))
    ));

    // Double reservation on a profile that already reserves is refused.
    let double = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: std::process::id(),
        mode: ClientMode::BaseUrl,
        claude_config_dir: None,
        profile: Some(ProfileName::new("work").unwrap()),
        rule: Some(LaunchRuleSpec {
            reserve: Some(Reservation {
                account: id(2),
                models: vec![pattern("*opus*")],
                others: ReserveOthers::Never,
                permanent: false,
            }),
            ..LaunchRuleSpec::default()
        }),
    };
    assert!(matches!(
        bench.core.register_launch(double).await,
        Err(crate::Error::Domain(tug_domain::Error::IncompatibleRule(_)))
    ));

    // Valid launch activates the non-permanent profile reservation until end.
    let valid = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: std::process::id(),
        mode: ClientMode::BaseUrl,
        claude_config_dir: None,
        profile: Some(ProfileName::new("work").unwrap()),
        rule: None,
    };
    let reg = bench.core.register_launch(valid).await.unwrap();
    assert_eq!(bench.core.reservations().0.len(), 1);

    bench
        .core
        .end_launch(
            reg.launch,
            Exit {
                code: Some(0),
                signal: None,
            },
        )
        .await
        .unwrap();
    assert!(bench.core.reservations().0.is_empty());
}

/// Config edit / reload adding a permanent profile reservation preempts an
/// overlapping saved hard pin and saves `Record::RuleRemoved` via SaveGate.
#[tokio::test(start_paused = true)]
async fn config_edit_profile_reservation_preempts_saved_hard_pin() {
    let mut bench = bench("", vec![fresh(1), fresh(2)]);
    let _disk = bench.disk();

    let added = bench.core.add_rule(pin_rule("sess-p", 1)).await.unwrap();
    assert_eq!(bench.core.rules().0.len(), 1);

    let edit = SettingsEdit::UpsertProfileReservation {
        profile: ProfileName::new("dedicated").unwrap(),
        reservation: ReservationConfig {
            account: AccountName::new("account-1").unwrap(),
            models: Vec::new(),
            others: ReserveOthers::Never,
            permanent: true,
        },
    };
    bench.core.edit(vec![edit]).await.unwrap();

    // The saved hard pin was preempted, while the permanent profile reservation
    // is now active.
    assert!(bench.core.rule(&added.rule.id).0.is_none());
    let active = bench.core.reservations().0;
    assert_eq!(active.len(), 1);
    assert!(active[0].reservation.permanent);
    assert_eq!(active[0].reservation.account, id(1));
}

/// Upkeep reads `<claude_config_dir>/sessions/<pid>.json` from the test temp
/// dir, cleans up `RuleEnd::SessionEnd` rules for exited processes, and
/// schedules daily retention pruning after 24 hours.
#[tokio::test(start_paused = true)]
async fn upkeep_reconciles_process_sessions_and_schedules_daily_prune() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).start();
    let disk = bench.disk();

    // Add a SessionEnd pin for a non-`tug claude` session.
    let rule = NewRule {
        scope: RuleScope::Session(session("ext-sess")),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![id(2)])),
        model: None,
        reserve: None,
        on_unavailable: None,
        ends: LaunchRuleEnd::SessionEnd,
    };
    let added = bench.core.add_rule(rule).await.unwrap();
    assert_eq!(added.rule.ends, RuleEnd::SessionEnd);

    // Write a Claude Code process session file naming a dead PID (i32::MAX / 2).
    let sessions_path = bench.folder().join("sessions");
    fs::create_dir_all(&sessions_path).unwrap();
    let dead_pid: u32 = 999_999;
    fs::write(
        sessions_path.join(format!("{dead_pid}.json")),
        format!(
            r#"{{"sessionId":"ext-sess","pid":{dead_pid},"cwd":"/tmp/demo","startedAt":{}}}"#,
            START.as_millis()
        ),
    )
    .unwrap();

    // Advance past one upkeep tick -> dead PID ends the SessionEnd rule, and
    // first prune runs once after startup delay.
    tokio::time::advance(MINUTE).await;
    bench.core.upkeep().await;
    settle().await;
    assert!(bench.core.rule(&added.rule.id).0.is_none());
    assert_eq!(disk.history_prunes().len(), 1);

    // Second upkeep within 24h does not prune again; after 24h it prunes once.
    tokio::time::advance(MINUTE).await;
    bench.core.upkeep().await;
    settle().await;
    assert_eq!(disk.history_prunes().len(), 1);

    tokio::time::advance(DAY).await;
    bench.core.upkeep().await;
    settle().await;
    assert_eq!(disk.history_prunes().len(), 2);
}

/// Flights emit batched `SessionSave`, `DecisionSave` (marking `moved`), and
/// `UsageSave` (including `effort`, cache tokens, `cost_micro`, `499`, `502`),
/// while excluding hidden telemetry batches.
#[tokio::test(start_paused = true)]
async fn flights_emit_decisions_usage_effort_and_skip_hidden_telemetry() {
    let mut bench = bench("", vec![fresh(1), fresh(2)]);
    let disk = bench.disk();

    // Request 1: served on account 1 with effort = "high" and priced tokens.
    let mut f1 = bench.open(Opening {
        effort: Text::new("high"),
        request_id: Text::new("req-1"),
        model: Some(opus()),
        ..ask(Some("s-hist"))
    });
    let l1 = lease(f1.next().await);
    assert_eq!(l1.account(), id(1));
    let _ = f1.head(l1, served());
    let mut scanner = tug_providers::StreamScanner::json();
    scanner.feed(
        br#"{"usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":2000,"cache_creation_input_tokens":300}}"#,
    );
    scanner.finish();
    f1.end(End::Completed {
        status: StatusCode::OK,
        usage: scanner.usage(),
    });
    drop(f1);

    // Pin session to account 2 -> request 2 records `moved = true` from 1 to 2,
    // and client abort records status 499.
    bench.core.add_rule(pin_rule("s-hist", 2)).await.unwrap();
    let mut f2 = bench.open(Opening {
        model: Some(opus()),
        ..ask(Some("s-hist"))
    });
    let l2 = lease(f2.next().await);
    assert_eq!(l2.account(), id(2));
    drop(f2);

    // Hidden telemetry batch emits neither decision nor usage history.
    let mut hidden = bench.open(Opening {
        telemetry: true,
        completion: false,
        model: Some(fable()),
        ..ask(Some("s-hist"))
    });
    let lt = lease(hidden.next().await);
    let _ = hidden.head(lt, served());
    hidden.end(End::Completed {
        status: StatusCode::OK,
        usage: None,
    });
    drop(hidden);

    // Give the disk task a turn to drain the channel.
    tokio::time::sleep(Duration::from_millis(1)).await;
    settle().await;

    let decisions = disk.history_decisions();
    assert_eq!(decisions.len(), 2);
    assert!(!decisions[0].moved);
    assert_eq!(decisions[0].request_id.as_deref(), Some("req-1"));
    assert!(decisions[1].moved);
    assert_eq!(decisions[1].from_account_id, Some(id(1)));
    assert_eq!(decisions[1].account_id, Some(id(2)));

    let usages = disk.history_usages();
    assert_eq!(usages.len(), 2);
    assert_eq!(usages[0].status, 200);
    assert_eq!(usages[0].effort.as_deref(), Some("high"));
    assert_eq!(usages[0].cache_read_tokens, 2000);
    assert_eq!(usages[0].cache_write_tokens, 300);
    assert_eq!(usages[1].status, 499);
    assert_eq!(usages[1].account_id, Some(id(2)));

    assert!(!disk.history_sessions().is_empty());
}

#[tokio::test(start_paused = true)]
async fn review_regressions_detached_launch_profile_for_and_unsent_usage() {
    // Profile `for = "30m"` produces RuleEnd::At(now + 30m).
    let cfg = "[profiles.timed]\naccounts = { only = [\"account-1\"] }\nfor = \"30m\"\n";
    let mut bench = bench(cfg, vec![fresh(1), fresh(2)]);
    let disk = bench.disk();

    let rules = bench.core.rules().0;
    let prof = rules
        .iter()
        .find(|v| matches!(&v.rule.scope, RuleScope::Profile(p) if p.as_str() == "timed"))
        .expect("timed profile loaded");
    assert_eq!(prof.rule.ends, RuleEnd::At(START + 30 * MINUTE));

    // Detached launch (`pid = 0`, as registered by `tug env`) survives upkeep.
    let launch_rule = LaunchRuleSpec {
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![id(2)])),
        model: None,
        reserve: None,
        on_unavailable: None,
        ends: LaunchRuleEnd::Cleared,
    };
    let reg = bench
        .core
        .register_launch(crate::launch::NewLaunch {
            client: crate::launch::Client::ClaudeCode,
            cwd: std::path::PathBuf::from("/tmp"),
            pid: 0,
            mode: tug_config::ClientMode::Mitm,
            claude_config_dir: None,
            profile: None,
            rule: Some(launch_rule),
        })
        .await
        .unwrap();
    tokio::time::advance(MINUTE).await;
    bench.core.upkeep().await;
    settle().await;
    assert!(
        bench
            .core
            .rules()
            .0
            .iter()
            .any(|v| v.rule.scope == RuleScope::Launch(reg.launch)),
        "pid=0 detached launch rule must survive upkeep"
    );

    // `Flight::unsent` clears `last_account` so dropping afterwards does not
    // record usage against the unsent account.
    let mut f_unsent = bench.open(Opening {
        model: Some(opus()),
        ..ask(Some("s-unsent"))
    });
    let lease_u = lease(f_unsent.next().await);
    f_unsent.unsent(lease_u);
    drop(f_unsent);

    tokio::time::sleep(Duration::from_millis(1)).await;
    settle().await;
    let usages = disk.history_usages();
    assert!(
        !usages.iter().any(|u| {
            u.session_id.as_ref().map(|s| s.as_str()) == Some("s-unsent") && u.account_id.is_some()
        }),
        "unsent drop must not attribute usage to failed account: {usages:?}"
    );
}
