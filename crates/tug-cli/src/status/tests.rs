//! The rules of the status screen, each on a reply made for it. The whole
//! screen is held as a snapshot in `tests/commands/status.rs`.

use tug_protocol::{
    AccountRef, ClientMode, Counts, CreditsHold, CurrentAccount, FamilyServes, Identity, Login,
    Plan, Provider, ProxyState, Quota, SessionCounts, Timestamp,
};

use super::*;
use crate::account::stub_account as account;

/// 2026-11-28T09:30:00.000Z.
const NOW: i64 = 1_795_858_200_000;
const HOUR: i64 = 3_600_000;

fn at(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(millis).unwrap()
}

fn window(used: f64, resets_in: i64) -> QuotaWindow {
    QuotaWindow {
        used: Some(used),
        resets_at: Some(at(NOW + resets_in)),
        seen_at: Some(at(NOW - 60_000)),
    }
}

fn server() -> ServerState {
    ServerState {
        version: Text::new("0.1.0"),
        api_revision: tug_protocol::API_REVISION,
        capabilities: Vec::new(),
        pid: 4242,
        started_at: at(NOW - HOUR),
        run: Text::new("7f3a09c2"),
        testing: false,
        proxy: ProxyState {
            address: "127.0.0.1:3457".parse().unwrap(),
            default_client_mode: ClientMode::Mitm,
            hold_seconds: 0,
            authority_certificate: "/Users/ada/.local/state/tug/ca/ca.pem".to_owned(),
            authority_renews_from: at(NOW + 300 * DAY),
        },
        current: vec![CurrentAccount {
            provider: Provider::Anthropic,
            account: None,
            chosen: false,
        }],
        counts: Counts::default(),
        config_fault: None,
        thresholds: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
        next: Vec::new(),
        narrowing: Vec::new(),
        sessions: SessionCounts::default(),
        stall_count: 0,
        max_lag_ms: 0,
        probe: None,
        fleet_forecast: None,
        fleet_timeline: None,
        compact_before_switch: None,
        distribute_mode: DistributionMode::Off,
        draining_count: 0,
        adaptive: Vec::new(),
        expiry_routing: None,
        warmup: None,
        callback_sync: None,
        drain: tug_protocol::DrainStatus::default(),
        drain_timeout_seconds: None,
        client_limits: Vec::new(),
        caller: None,
        control_url: None,
        starved_max: 0,
        upstream_proxy: None,
        sx: None,
        last_event: Text::new("7f3a09c2:1"),
    }
}

fn no_sessions() -> SessionList {
    SessionList {
        sessions: Vec::new(),
        last_event: Text::new("7f3a09c2:1"),
    }
}

/// The screen for `accounts`, without color.
fn screen(server: &ServerState, accounts: Vec<Account>) -> String {
    let list = AccountList {
        accounts,
        last_event: Text::new("7f3a09c2:1"),
    };
    let lines = render(server, &list, &no_sessions(), NOW);
    let lines: Vec<String> = lines.iter().map(|line| line.render(false)).collect();
    lines.join("\n")
}

/// The rows of one account, without color.
fn rows_of(account: Account) -> Vec<String> {
    let lines = rows(&account, &server().thresholds, &no_sessions(), None, NOW);
    lines.iter().map(|line| line.render(false)).collect()
}

fn has_row(rows: &[String], label: &str) -> bool {
    rows.iter().any(|row| row.trim_start().starts_with(label))
}

#[test]
fn the_session_and_weekly_rows_follow_what_the_plan_states() {
    // A plan that meters no 5-hour window and has no reading omits the Session row.
    let mut plan_without_session = account(1, "a", 0);
    plan_without_session.quota = Quota {
        weekly: window(0.4, DAY),
        five_hour_stated: Some(false),
        ..Quota::default()
    };
    let rows = rows_of(plan_without_session);
    assert!(!has_row(&rows, "Session"), "{rows:?}");
    assert!(has_row(&rows, "Weekly   ["), "{rows:?}");

    // An explicit reading is still drawn even when the plan flag says absent.
    let mut reading_anyway = account(1, "a", 0);
    reading_anyway.quota = Quota {
        five_hour: window(0.99, HOUR),
        weekly: window(0.1, DAY),
        five_hour_stated: Some(false),
        ..Quota::default()
    };
    let rows = rows_of(reading_anyway);
    assert_eq!(rows[0], "  Session  [██████████████████] 99% reset 1h");

    // The same two rules apply to the weekly window (absent on Team seats).
    let mut plan_without_weekly = account(1, "a", 0);
    plan_without_weekly.quota = Quota {
        five_hour: window(0.38, HOUR),
        weekly_stated: Some(false),
        ..Quota::default()
    };
    let rows = rows_of(plan_without_weekly.clone());
    assert_eq!(rows, ["  Session  [███████░░░░░░░░░░░] 38% reset 1h"]);
    plan_without_weekly.quota.weekly = window(0.25, DAY);
    let rows = rows_of(plan_without_weekly);
    // 0.25 * 18 is 4.5 cells; exact halves round away from zero to 5 cells.
    assert_eq!(rows[1], "  Weekly   [█████░░░░░░░░░░░░░] 25% reset 1d");

    // A plan that has said nothing yet keeps both rows, the unknown one as
    // a bar of question marks.
    let mut only_weekly = account(1, "a", 0);
    only_weekly.quota.weekly = window(0.5, DAY);
    let rows = rows_of(only_weekly);
    assert_eq!(rows[0], "  Session  [??????????????????] -");

    // No reading at all is `Quota unknown`, and a reset in the past is not
    // shown.
    assert_eq!(rows_of(account(1, "a", 0)), ["  Quota    unknown"]);
    let mut past = account(1, "a", 0);
    past.quota.five_hour = window(0.5, -60_000);
    assert_eq!(
        rows_of(past),
        [
            "  Session  [█████████░░░░░░░░░] 50%",
            "  Weekly   [??????????????????] -",
        ]
    );
}

#[test]
fn the_models_row_is_shown_with_a_fable_reading_and_marks_each_family() {
    // Without a Fable quota reading, no Models row is rendered.
    let mut account_ = account(1, "a", 0);
    account_.quota.five_hour = window(0.2, HOUR);
    account_.serves = vec![FamilyServes {
        family: Family::Opus,
        cannot_serve: None,
    }];
    assert!(!has_row(&rows_of(account_.clone()), "Models"));

    // With Fable spent and Opus still serving, both families appear on Models.
    account_.quota.fable = window(1.0, DAY);
    let serves = |opus: Option<CannotServe>, fable: Option<CannotServe>| {
        vec![
            FamilyServes {
                family: Family::Opus,
                cannot_serve: opus,
            },
            FamilyServes {
                family: Family::Fable,
                cannot_serve: fable,
            },
        ]
    };
    let models = |account: Account| {
        rows_of(account)
            .into_iter()
            .find(|row| row.trim_start().starts_with("Models"))
            .unwrap()
    };
    account_.serves = serves(None, Some(CannotServe::Quota));
    assert_eq!(models(account_.clone()), "  Models   Opus ✓   Fable ✗");
    // The three marks: serves, held for usage credits, and any other reason.
    account_.serves = serves(Some(CannotServe::Error), Some(CannotServe::CreditsRequired));
    assert_eq!(
        models(account_.clone()),
        "  Models   Opus ✗   Fable ⊘ needs credits"
    );
    // A server that names no answer for a family.
    account_.serves = Vec::new();
    assert_eq!(models(account_), "  Models   Opus ?   Fable ?");
}

#[test]
fn an_own_threshold_has_a_line_only_where_it_differs_from_the_pools() {
    let switch = |own: &Thresholds, pool: &Thresholds| {
        switch_row(Some(own), pool).map(|line| line.render(false))
    };
    let table = |entries: &[(ThresholdKey, f64)]| entries.iter().copied().collect::<Thresholds>();
    let pool = server().thresholds;
    // An account-specific override that differs from the pool gets its own row.
    let at_100 = table(&[(ThresholdKey::Default, 1.0)]);
    assert_eq!(
        switch(&at_100, &pool).as_deref(),
        Some("  Switch   switch at 100%")
    );
    // An override matching the pool default is omitted, like having no override.
    let at_98 = table(&[(ThresholdKey::Default, 0.98)]);
    assert_eq!(switch(&at_98, &pool), None);
    assert_eq!(switch_row(None, &pool), None);
    // Per-bucket tables list only entries that differ from the pool.
    let own = table(&[
        (ThresholdKey::Unified7d, 0.9),
        (ThresholdKey::Unified7dFable, 0.8),
    ]);
    assert_eq!(
        switch(&own, &pool).as_deref(),
        Some("  Switch   switch unified7d 90%, unified7d_fable 80%")
    );
    // Entries equal to the pool's entry for the same bucket are omitted.
    let pool_table = table(&[
        (ThresholdKey::Default, 0.98),
        (ThresholdKey::Unified7d, 0.9),
    ]);
    let own = table(&[
        (ThresholdKey::Unified7d, 0.9),
        (ThresholdKey::Unified7dFable, 0.7),
    ]);
    assert_eq!(
        switch(&own, &pool_table).as_deref(),
        Some("  Switch   switch unified7d_fable 70%")
    );
    // An own default equal to the pool's still governs a bucket the pool gives
    // its own entry.
    assert_eq!(
        switch(&at_98, &pool_table).as_deref(),
        Some("  Switch   switch unified7d 98%")
    );
}

#[test]
fn accounts_are_shown_by_priority() {
    // Accounts are sorted by ascending priority, preserving pool order on ties.
    let screen = screen(
        &server(),
        vec![
            account(1, "first", -1),
            account(2, "last-resort", 300),
            account(3, "fallback", 100),
            account(4, "fallback-too", 100),
        ],
    );
    let order: Vec<&str> = screen
        .lines()
        .filter(|line| line.contains("(anthropic, prio"))
        .map(|line| line[2..].split(' ').next().unwrap())
        .collect();
    assert_eq!(order, ["first", "fallback", "fallback-too", "last-resort"]);
}

#[test]
fn each_reason_an_account_cannot_serve_is_in_words_and_an_unknown_one_says_so() {
    let blocked_words = |account: &Account| blocked(account).map(|line| line.render(false));
    let mut account_ = account(1, "a", 0);
    assert_eq!(blocked_words(&account_), None);
    let table = [
        (CannotServe::Disabled, "disabled by the operator"),
        (
            CannotServe::Entitlement,
            "the provider refused this account for its organization (cooldown)",
        ),
        (
            CannotServe::CreditsRequired,
            "the plan needs usage credits for this model family (held, then checked again)",
        ),
        (
            CannotServe::Billing,
            "the provider refused billing (cooldown); check billing or buy credits",
        ),
        (
            CannotServe::Resting,
            "resting after a 429 from the provider",
        ),
        (CannotServe::Quota, "at its switch threshold"),
        (
            CannotServe::UpstreamRejected,
            "the provider reports its quota as rejected",
        ),
        (
            CannotServe::AdvisorQuota,
            "the advisor model's weekly bucket is spent",
        ),
        (CannotServe::Unknown, "a reason this tug does not know"),
    ];
    for (reason, words) in table {
        account_.cannot_serve = Some(reason);
        assert_eq!(
            blocked_words(&account_).as_deref(),
            Some(words),
            "{reason:?}"
        );
    }

    // An error that needs a new sign-in, with the server's remedy or the
    // one Tug knows.
    account_.cannot_serve = Some(CannotServe::Error);
    account_.state = AccountState::Error {
        code: AccountErrorCode::RefreshRejected,
        detail: Text::new("the provider refused its refresh token (400)"),
        since: None,
        link: None,
        remedy: None,
    };
    assert_eq!(
        blocked_words(&account_).as_deref(),
        Some("needs a new sign-in: the provider refused its refresh token (400); run: tug login")
    );
    // A refusal by the provider is named whatever the first reason is, short of
    // a disable, with its link when its words do not hold it.
    account_.state = AccountState::Error {
        code: AccountErrorCode::OrganizationDisabled,
        detail: Text::new("This organization has been disabled."),
        since: None,
        link: Some(Text::new("https://example.com/appeal")),
        remedy: Some(Text::new("tug login")),
    };
    account_.cannot_serve = Some(CannotServe::Resting);
    assert_eq!(
        blocked_words(&account_).as_deref(),
        Some(
            "refused by the provider: This organization has been disabled. \
             https://example.com/appeal; once resolved, run: tug login"
        )
    );
    account_.cannot_serve = Some(CannotServe::Disabled);
    assert_eq!(
        blocked_words(&account_).as_deref(),
        Some("disabled by the operator")
    );
}

#[test]
fn a_disabled_account_reads_disabled_and_a_second_word_only_when_it_adds_something() {
    // `disabled` stands alone when the underlying account state is `Ok`,
    // avoiding a contradictory `disabled / active` label.
    let state_of = |state: AccountState| {
        let mut disabled = account(1, "a", 0);
        disabled.disabled = true;
        disabled.state = state;
        disabled.billing_until = Some(at(NOW + 3 * 60_000));
        let plain = header(&disabled, NOW).render(false);
        disabled.billing_until = None;
        (header(&disabled, NOW).render(false), plain)
    };
    let error = AccountState::Error {
        code: AccountErrorCode::RefreshRejected,
        detail: Text::new("refused"),
        since: None,
        link: None,
        remedy: None,
    };
    let cases = [
        (
            AccountState::Ok,
            "  a (anthropic, prio 0) disabled",
            "  a (anthropic, prio 0) disabled / billing cooldown 3m",
        ),
        (
            error,
            "  a (anthropic, prio 0) disabled / error",
            "  a (anthropic, prio 0) disabled / error / billing cooldown 3m",
        ),
        (
            AccountState::Resting {
                until: at(NOW + HOUR),
            },
            "  a (anthropic, prio 0) disabled / resting 1h",
            "  a (anthropic, prio 0) disabled / resting 1h / billing cooldown 3m",
        ),
    ];
    for (state, alone, with_cooldown) in cases {
        assert_eq!(
            state_of(state),
            (alone.to_owned(), with_cooldown.to_owned())
        );
    }
    // An account that is not disabled says `active` as before.
    assert_eq!(
        header(&account(1, "a", 0), NOW).render(false),
        "  a (anthropic, prio 0) active"
    );
}

#[test]
fn an_account_chosen_with_tug_switch_that_cannot_serve_says_so_on_the_active_line() {
    // After `tug switch` to a disabled account the line read `c (chosen with
    // tug switch)`, while the guide calls `Active` the account requests go to
    // now.
    let active_line = |chosen: bool, cannot_serve: Option<CannotServe>| {
        let mut server_ = server();
        server_.current[0].account = Some(AccountRef {
            id: 3,
            name: Some(Text::new("c")),
        });
        server_.current[0].chosen = chosen;
        let mut c = account(3, "c", 2);
        c.current = true;
        c.cannot_serve = cannot_serve;
        let screen = screen(&server_, vec![account(1, "a", 0), c]);
        screen.lines().nth(1).unwrap().to_owned()
    };
    let cases = [
        (
            true,
            Some(CannotServe::Disabled),
            "Active       c (chosen with tug switch; cannot serve: disabled)",
        ),
        (
            true,
            Some(CannotServe::Quota),
            "Active       c (chosen with tug switch; cannot serve: at its switch threshold)",
        ),
        (true, None, "Active       c (chosen with tug switch)"),
        (false, None, "Active       c"),
    ];
    for (chosen, cannot_serve, line) in cases {
        assert_eq!(active_line(chosen, cannot_serve), line, "{cannot_serve:?}");
    }
}

#[test]
fn the_login_row_counts_whole_days_and_warns_inside_five() {
    // `refreshTokenExpiryView`.
    let login_in = |left: i64, state: AccountState| {
        let mut account_ = account(1, "a", 0);
        account_.state = state;
        account_.login = Some(Login {
            expires_at: at(NOW + HOUR),
            refresh_expires_at: Some(at(NOW + left)),
            renewed_at: None,
            renewable: true,
            long_lived: false,
            held_until: None,
            unsaved: false,
        });
        login_row(&account_, NOW).map(|line| line.render(false))
    };
    let cases = [
        (12 * DAY + HOUR, "refresh token expires in 12 days"),
        (5 * DAY + 1, "refresh token expires in 5 days"),
        (5 * DAY, "refresh token expires in 5 days; run: tug login"),
        (DAY, "refresh token expires in 1 day; run: tug login"),
        (
            DAY - 1,
            "refresh token expires in less than a day; run: tug login",
        ),
        (0, "refresh token expired; run: tug login"),
    ];
    for (left, words) in cases {
        assert_eq!(
            login_in(left, AccountState::Ok).as_deref(),
            Some(format!("  Login    {words}").as_str()),
            "{left}"
        );
    }
    // An account in error says what happened on its Blocked row instead.
    let error = AccountState::Error {
        code: AccountErrorCode::RefreshRejected,
        detail: Text::new("refused"),
        since: None,
        link: None,
        remedy: None,
    };
    assert_eq!(login_in(DAY, error), None);
}

#[test]
fn the_head_names_the_current_account_and_the_next_one_of_each_family() {
    let mut server_ = server();
    server_.current[0].account = Some(AccountRef {
        id: 1,
        name: Some(Text::new("work")),
    });
    server_.current[0].chosen = true;
    server_.next = vec![tug_protocol::NextAccount {
        provider: Provider::Anthropic,
        family: Family::Opus,
        account: None,
    }];
    let mut held = account(1, "work", 0);
    held.current = true;
    held.credits = vec![CreditsHold {
        family: Family::Fable,
        model: Text::new("claude-fable-5"),
        reason: CreditsReason::NotInPlan,
        detail: None,
        since: at(NOW - HOUR),
        count: 1,
        until: None,
    }];
    held.identity = Some(Identity {
        org_name: Some(Text::new("Acme")),
        ..Identity::default()
    });
    let screen = screen(&server_, vec![held]);
    assert!(
        screen.contains("\nActive       work (chosen with tug switch)\n"),
        "{screen}"
    );
    assert!(
        screen.contains("\nNext         Opus on no account\n"),
        "{screen}"
    );
    assert!(
        screen.contains("\n> work (anthropic, prio 0) active  Acme\n"),
        "{screen}"
    );
    assert!(
        screen.contains(
            "\n  Credits  Fable not in plan (usage credits required; checked again on the next request)"
        ),
        "{screen}"
    );
    assert!(
        screen.ends_with("checked again on the next request)"),
        "{screen}"
    );
}

#[test]
fn unidentified_accounts_and_runtime_stalls_appear_as_warnings() {
    let sample_login = || {
        Some(Login {
            expires_at: at(NOW + HOUR),
            refresh_expires_at: None,
            renewed_at: None,
            renewable: true,
            long_lived: false,
            held_until: None,
            unsaved: false,
        })
    };

    // Disabled, in-error, login-less, and identified accounts do not trigger
    // the unidentified warning.
    let mut identified = account(1, "identified", 0);
    identified.login = sample_login();
    identified.identity = Some(Identity {
        account_uuid: Some(Text::new("uuid-1")),
        ..Identity::default()
    });
    let mut disabled = account(2, "disabled", 1);
    disabled.disabled = true;
    disabled.login = sample_login();
    let mut errored = account(3, "errored", 2);
    errored.login = sample_login();
    errored.state = AccountState::Error {
        code: AccountErrorCode::RefreshRejected,
        detail: Text::new("refused"),
        since: None,
        link: None,
        remedy: None,
    };
    let no_login = account(4, "stub", 3);

    let clean = screen(
        &server(),
        vec![identified.clone(), disabled, errored, no_login],
    );
    assert!(!clean.contains("no account UUID"), "{clean}");
    assert!(!clean.contains("runtime stalled"), "{clean}");

    // One unidentified account (no identity) and one runtime stall.
    let mut unid_one = account(5, "account-1", 4);
    unid_one.login = sample_login();
    let mut stalled = server();
    stalled.stall_count = 1;
    stalled.max_lag_ms = 750;
    let one_screen = screen(&stalled, vec![identified.clone(), unid_one.clone()]);
    assert!(
        one_screen.contains(
            "\nWarning      1 account has no account UUID yet (waiting for profile backfill)\n"
        ),
        "{one_screen}"
    );
    assert!(
        one_screen.contains("\nWarning      runtime stalled 1 time (max lag 750 ms)\n"),
        "{one_screen}"
    );

    // Two unidentified accounts (second has Identity with account_uuid: None)
    // and multiple runtime stalls use plural wording.
    let mut unid_two = account(6, "account-2", 5);
    unid_two.login = sample_login();
    unid_two.identity = Some(Identity {
        email: Some(Text::new("ada@example.com")),
        ..Identity::default()
    });
    stalled.stall_count = 3;
    stalled.max_lag_ms = 1420;
    let two_screen = screen(&stalled, vec![identified, unid_one, unid_two]);
    assert!(
        two_screen.contains(
            "\nWarning      2 accounts have no account UUID yet (waiting for profile backfill)\n"
        ),
        "{two_screen}"
    );
    assert!(
        two_screen.contains("\nWarning      runtime stalled 3 times (max lag 1420 ms)\n"),
        "{two_screen}"
    );
}

#[test]
fn compact_ends_caps_and_extra_usage_render_in_status() {
    let mut srv = server();
    srv.compact_before_switch = Some(tug_protocol::CompactStatus {
        enabled: true,
        margin: 0.04,
        min_body_bytes: 400_000,
        cooldown_seconds: 1_800,
        asked: 2,
    });
    let mut acct = account(1, "work", 0);
    acct.ends_at = Some(at(NOW + 7 * DAY));
    acct.max_usage = Some(tug_protocol::UsageCap {
        unified7d: Some(0.8),
        ..tug_protocol::UsageCap::default()
    });
    acct.max_spend = Some(50.0);
    acct.allow_extra_usage = true;
    acct.on_extra_usage = true;
    acct.fallback_tier = Some(tug_protocol::FallbackTier::Paid);
    acct.cannot_serve = Some(CannotServe::SpendCapped);

    let out = screen(&srv, vec![acct]);
    for expected in [
        "Compact      on (margin 4%, min 400.0kB, cooldown 30m, 2 asked)",
        "active / extra usage",
        "Ends     2026-12-05 09:30 (in 7 days)",
        "Caps     usage 7d 80%; spend $50.00",
        "Extra    active (paid)",
        "Blocked  at its monthly extra-usage spend cap",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
}

#[test]
fn distribute_draining_and_expiry_render_in_status() {
    let mut srv = server();
    srv.distribute_mode = DistributionMode::Adaptive;
    srv.draining_count = 2;
    srv.expiry_routing = Some(tug_protocol::ExpiryRoutingSettings {
        enabled: true,
        tolerance: 1.3,
        preempt: true,
        reclaim_hours: 24.0,
        reclaim_across_organizations: true,
    });
    let out = screen(&srv, vec![account(1, "work", 0)]);
    assert!(
        out.contains("Distribute   adaptive (draining 2 sessions)"),
        "missing Distribute line in:\n{out}"
    );
    assert!(
        out.contains("Expiry       on (tolerance 1.3x, preempt, reclaim 24h cross-org)"),
        "missing Expiry line in:\n{out}"
    );
}

#[test]
fn scoped_weekly_does_not_duplicate_dedicated_sonnet_or_fable_rows() {
    let srv = server();
    let mut acct = account(1, "work", 0);
    acct.quota.weekly = tug_protocol::QuotaWindow {
        used: Some(0.75),
        resets_at: Some(at(NOW + 2 * 24 * HOUR)),
        seen_at: Some(at(NOW)),
    };
    acct.quota.fable = tug_protocol::QuotaWindow {
        used: Some(1.0),
        resets_at: Some(at(NOW + 2 * 24 * HOUR)),
        seen_at: Some(at(NOW)),
    };
    acct.quota.sonnet = tug_protocol::QuotaWindow {
        used: Some(0.30),
        resets_at: Some(at(NOW + 2 * 24 * HOUR)),
        seen_at: Some(at(NOW)),
    };
    acct.quota.scoped_weekly = vec![
        tug_protocol::ScopedWeekly {
            family: Text::new("fable"),
            window: acct.quota.fable,
        },
        tug_protocol::ScopedWeekly {
            family: Text::new("sonnet"),
            window: acct.quota.sonnet,
        },
        tug_protocol::ScopedWeekly {
            family: Text::new("haiku"),
            window: tug_protocol::QuotaWindow {
                used: Some(0.15),
                resets_at: Some(at(NOW + 2 * 24 * HOUR)),
                seen_at: Some(at(NOW)),
            },
        },
    ];
    let out = screen(&srv, vec![acct]);
    assert!(out.contains("  Fable    ["), "missing Fable row:\n{out}");
    assert!(out.contains("  Sonnet   ["), "missing Sonnet row:\n{out}");
    assert!(
        !out.contains("Scoped   fable"),
        "duplicate Scoped fable row:\n{out}"
    );
    assert!(
        !out.contains("Scoped   sonnet"),
        "duplicate Scoped sonnet row:\n{out}"
    );
    assert!(
        out.contains("  Scoped   haiku ["),
        "missing dynamic Scoped haiku row:\n{out}"
    );
}

#[test]
fn long_lived_and_import_from_render_token_import_and_fourteen_day_warning() {
    let srv = server();

    // Long-lived token far from expiry: shows Token row, Login row without warning,
    // and is NOT flagged as unidentified.
    let mut ll = account(1, "ll-work", 0);
    ll.login = Some(Login {
        expires_at: at(NOW + 200 * DAY),
        refresh_expires_at: None,
        renewed_at: None,
        renewable: false,
        long_lived: true,
        held_until: None,
        unsaved: false,
    });
    assert!(!is_unidentified(&ll));
    let out = screen(&srv, vec![ll.clone()]);
    assert!(
        out.contains(
            "  Token    long-lived, inference only: plan and usage are not read, quota is taken \
             from response headers"
        ),
        "missing Token row:\n{out}"
    );
    assert!(
        out.contains("  Login    long-lived token expires in 200 days\n")
            || out.ends_with("  Login    long-lived token expires in 200 days"),
        "unexpected Login row:\n{out}"
    );
    assert!(!out.contains("run: tug login --long-lived"), "{out}");
    assert!(!out.contains("no account UUID yet"), "{out}");

    // Within 14 days: warns with `--long-lived --name`.
    ll.login.as_mut().unwrap().expires_at = at(NOW + 10 * DAY);
    ll.import_from = Some(Text::new("~/.claude/.credentials.json"));
    let out = screen(&srv, vec![ll]);
    assert!(
        out.contains("  Import   ~/.claude/.credentials.json"),
        "missing Import row:\n{out}"
    );
    assert!(
        out.contains(
            "  Login    long-lived token expires in 10 days; run: tug login --long-lived --name \
             ll-work"
        ),
        "missing 14-day warning:\n{out}"
    );
}

#[test]
fn api_key_renders_itpm_otpm_org_uuid_workspace_and_payg_spend() {
    let srv = server();
    let mut api = account(1, "rmh-fable-api", 10);
    api.auth_kind = AuthKind::ApiKey;
    api.plan = Plan::default();
    api.quota = Quota {
        api: Some(tug_protocol::ApiQuota {
            tokens_limit: Some(96_000),
            tokens_remaining: Some(96_000),
            requests_limit: Some(1_000),
            requests_remaining: Some(1_000),
            resets_at: None,
            requests_resets_at: None,
            input_tokens_limit: Some(80_000),
            input_tokens_remaining: Some(45_000),
            input_tokens_resets_at: Some(at(NOW + 25_000)),
            output_tokens_limit: Some(16_000),
            output_tokens_remaining: Some(15_200),
            output_tokens_resets_at: Some(at(NOW + 5_000)),
        }),
        ..Quota::default()
    };
    api.identity = Some(Identity {
        org_uuid: Some(Text::new("org-uuid-fable")),
        workspace_id: Some(Text::new("wrkspc_fable01")),
        ..Identity::default()
    });
    api.credit = Some(tug_protocol::AccountCredit {
        source: tug_protocol::CreditSource::Admin,
        estimate: false,
        upper_bound: false,
        currency: Text::new("USD"),
        exponent: 2,
        amount_minor: None,
        spent_minor: Some(2_345),
        remaining_minor: None,
        exceeded_minor: None,
        used_fraction: None,
        workspace_id: Some(Text::new("wrkspc_fable01")),
        cycle_start: at(NOW - 3 * DAY),
        cycle_end: at(NOW + 28 * DAY),
        as_of: Some(at(NOW - 4 * 60_000)),
        tracked_since: None,
        last_reply_at: None,
        replies: None,
        next_refresh_at: None,
        incomplete: None,
        error: None,
    });

    let out = screen(&srv, vec![api]);
    assert!(out.contains("org-uuid-fable"), "missing org UUID:\n{out}");
    assert!(
        out.contains("  Tokens   [░░░░░░░░░░░░░░░░░░] 0% (96.0k/96.0k left)"),
        "missing persistent Tokens ceiling:\n{out}"
    );
    assert!(
        out.contains("  Input tok [████████░░░░░░░░░░] 43.8% (45.0k/80.0k left) reset 25s"),
        "missing Input tok row:\n{out}"
    );
    assert!(
        out.contains("  Output tok [█░░░░░░░░░░░░░░░░░] 5% (15.2k/16.0k left) reset 5s"),
        "missing Output tok row:\n{out}"
    );
    assert!(
        out.contains("  Requests [░░░░░░░░░░░░░░░░░░] 0% (1.0k/1.0k left)"),
        "missing persistent Requests ceiling:\n{out}"
    );
    assert!(
        out.contains("  Spend    $23.45 spent this cycle · renews in 28d"),
        "missing payg Spend row:\n{out}"
    );
    assert!(
        out.contains("Admin API cost report (workspace wrkspc_fable01)"),
        "missing workspace scope in Spend row:\n{out}"
    );
    assert!(
        out.contains("  Workspace wrkspc_fable01"),
        "missing Workspace row:\n{out}"
    );
}
