//! Deterministic `TestBackend` render and interaction tests for `tug-tui`.
//!
//! Covers the `40x8` minimum size, all three width tiers, quota line bars with
//! clock ticks, status glyphs and tags, error rows, the detail pane, the send
//! sheet (including blocked choices and auto-detected family pins), cordon and
//! confirmation prompts, rules-view bindings, dual-pane focus and cursors, key
//! bar truncation, disconnect recovery, `NO_COLOR`, hostile terminal text,
//! settings, add-account flows, debounced reordering, account sorting, and
//! activity-feed pairing and deduplication.
//!
//! Set `TUG_TUI_SHOW=1` and pass `--nocapture` to print rendered frames.

#![cfg(test)]

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use tug_protocol::{
    Account, AccountChoiceKind, AccountErrorCode, AccountRef, AccountResetDetails, AccountResets,
    AccountSort, AccountState, AdvisorEligibility, AuthKind, Bucket, BucketSource, Buckets,
    CannotServe, ClientMode, CodexRedeemPolicy, Counts, CurrentAccount, DisplaySettings, Event,
    EventKind, EventLogging, Family, Identity, Login, ModelChoiceKind, OnUnavailable, Plan,
    PoolBucket, PoolQuota, PoolSettings, Provider, ProxySettings, ProxyState, Quota, QuotaSummary,
    QuotaWindow, RecentModel, ResetCredits, ResetGrant, ResetGrantKind, ResetsSnapshot,
    RouteAccountPreview, RoutePreview, Rule, RuleAccounts, RuleColor, RuleEnd, RuleModel,
    RuleScope, RuleWhen, ServerState, Session, SessionCounts, SessionModel, SessionTitleSettings,
    Settings, SettingsEdit, SettingsFile, ThresholdKey, Thresholds, Timestamp, Tokens,
};
use tug_tui::activity::{ActiveFlight, Kind, NoticeLevel, RequestRow};
use tug_tui::state::{Confirm, Focus, View};
use tug_tui::{Effect, Mode, Snapshot, State, draw, handle_key, handle_paste};

const NOW_MS: i64 = 1_795_858_200_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;

fn ts(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms).unwrap()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn terminal(state: &State, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| draw(f, state, NOW_MS)).unwrap();
    terminal
}

fn render_text(state: &State, width: u16, height: u16) -> String {
    use unicode_width::UnicodeWidthStr;
    let terminal = terminal(state, width, height);
    let buf = terminal.backend().buffer();
    let mut lines = Vec::new();
    for y in 0..height {
        let mut row = String::new();
        let mut skip = 0_usize;
        for x in 0..width {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let sym = buf[(x, y)].symbol();
            row.push_str(sym);
            let w = UnicodeWidthStr::width(sym);
            if w > 1 {
                skip = w - 1;
            }
        }
        lines.push(row.trim_end().to_owned());
    }
    let text = lines.join("\n");
    if std::env::var_os("TUG_TUI_SHOW").is_some() {
        eprintln!("--- {width}x{height}\n{text}");
    }
    text
}

/// The foreground color of the first cell that starts `needle` on a line
/// containing `line_has`.
fn fg_of(state: &State, width: u16, height: u16, line_has: &str, needle: &str) -> Color {
    let text = render_text(state, width, height);
    let terminal = terminal(state, width, height);
    let buf = terminal.backend().buffer();
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains(line_has))
        .unwrap_or_else(|| panic!("no line with {line_has:?} in:\n{text}"));
    let at = line
        .find(needle)
        .unwrap_or_else(|| panic!("no {needle:?} in {line:?}"));
    let x = unicode_width::UnicodeWidthStr::width(&line[..at]);
    buf[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())].fg
}

fn has(text: &str, want: &str) {
    assert!(text.contains(want), "missing {want:?} in:\n{text}");
}

fn lacks(text: &str, unwanted: &str) {
    assert!(
        !text.contains(unwanted),
        "unwanted {unwanted:?} in:\n{text}"
    );
}

fn starts(text: &str, prefix: &str) {
    assert!(
        text.starts_with(prefix),
        "{text:?} does not start with {prefix:?}"
    );
}

fn ends(text: &str, suffix: &str) {
    assert!(
        text.ends_with(suffix),
        "{text:?} does not end with {suffix:?}"
    );
}

fn line_has(text: &str, line: &str, want: &str) {
    has(line_with(text, line), want);
}

fn line_starts(text: &str, line: &str, prefix: &str) {
    let found = line_with(text, line);
    assert!(
        found.starts_with(prefix),
        "{found:?} does not start with {prefix:?}"
    );
}

fn line_ends(text: &str, line: &str, suffix: &str) {
    let found = line_with(text, line);
    assert!(
        found.ends_with(suffix),
        "{found:?} does not end with {suffix:?}"
    );
}

fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"))
}

fn window(used: Option<f64>, resets_in: Option<i64>) -> QuotaWindow {
    QuotaWindow {
        used,
        resets_at: resets_in.map(|d| ts(NOW_MS + d)),
        seen_at: Some(ts(NOW_MS - 12_000)),
    }
}

fn sample_account(id: u64, name: &str, provider: Provider, current: bool) -> Account {
    Account {
        id,
        name: name.into(),
        provider,
        auth_kind: tug_protocol::AuthKind::OAuth,
        priority: 0,
        disabled: false,
        current,
        state: AccountState::Ok,
        cannot_serve: None,
        quota: Quota {
            five_hour: QuotaWindow {
                used: Some(0.45),
                resets_at: Some(ts(NOW_MS + 150 * MIN)),
                seen_at: Some(ts(NOW_MS)),
            },
            weekly: QuotaWindow {
                used: Some(0.60),
                resets_at: Some(ts(NOW_MS + 3 * DAY)),
                seen_at: Some(ts(NOW_MS)),
            },
            fable: QuotaWindow::default(),
            sonnet: QuotaWindow::default(),
            five_hour_stated: Some(true),
            weekly_stated: Some(true),
            verdict: None,
            codex_buckets: Vec::new(),
            codex_model_limits: Vec::new(),
            scoped_weekly: Vec::new(),
            spend: None,
            reset_credits: None,
            api: None,
        },
        login: None,
        source: None,
        identity: None,
        plan: Plan::default(),
        switch_threshold: None,
        entitlement: None,
        billing_until: None,
        credential_until: None,
        credential_rejections: 0,
        credits: Vec::new(),
        serves: Vec::new(),
        cordoned_at: None,
        cordon_remaining: 0,
        display_order: None,
        recent_models: Vec::new(),
        model_denials: Vec::new(),
        subscription_lost: None,
        outside_spend: BTreeMap::new(),
        forecast: BTreeMap::new(),
        ends_at: None,
        max_usage: None,
        max_spend: None,
        allow_extra_usage: false,
        prefer_extra_usage: false,
        on_extra_usage: false,
        fallback_tier: None,
        auto_redeem_reset: true,
        allowed_models: Vec::new(),
        routing: None,
        routing_failed_until: None,
        upstream: None,
        is_local_upstream: false,
        message_threads: false,
        credit: None,
        backend_quota: None,
        import_from: None,
    }
}

fn sample_settings() -> Settings {
    Settings {
        file: SettingsFile {
            path: "/home/me/.config/tug/config.toml".into(),
            exists: true,
            fault: None,
            restart_needed: Vec::new(),
        },
        pool: PoolSettings {
            switch_threshold: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
            hold_seconds: 3600,
            prefer_soonest_weekly_reset: true,
            switch_on_session_reset: false,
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
            host: "127.0.0.1".into(),
            port: 3457,
            default_client_mode: ClientMode::Mitm,
            terminal_only: false,
            http1_only: false,
            max_body_bytes: 0,
            event_logging: EventLogging::Hide,
            forward_cookies: false,
            strip_overage_headers: false,
            strip_org_header: false,
            pool_quota_headers: true,
            upstream_headers_timeout_ms: 120_000,
            upstream_body_timeout_ms: 0,
            upstream_max_sockets: 64,
            upstream_max_queue: 256,
            upstream_queue_timeout_ms: 30_000,
            session_titles: SessionTitleSettings {
                enabled: true,
                width: 28,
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
            quota_bar_percent: false,
            quota_bar_stretch: true,
            account_sort: AccountSort::Arranged,
        }),
        sources: BTreeMap::new(),
        last_event: "run1:10".into(),
    }
}

fn sample_snapshot(accounts: Vec<Account>, routes: Vec<RoutePreview>) -> Snapshot {
    let current = accounts
        .iter()
        .filter(|a| a.current)
        .map(|a| CurrentAccount {
            provider: a.provider,
            account: Some(AccountRef {
                id: a.id,
                name: Some(a.name.clone()),
            }),
            chosen: false,
        })
        .collect();
    Snapshot {
        server: ServerState {
            version: "0.1.0".into(),
            api_revision: 7,
            capabilities: vec!["codex".into(), "routes.preview".into()],
            pid: 42,
            started_at: ts(NOW_MS - 60_000),
            run: "run1".into(),
            testing: false,
            proxy: ProxyState {
                address: "127.0.0.1:3457".parse().unwrap(),
                default_client_mode: ClientMode::Mitm,
                hold_seconds: 3600,
                authority_certificate: "/state/ca.pem".to_owned(),
                authority_renews_from: ts(NOW_MS + DAY),
            },
            current,
            counts: Counts::default(),
            config_fault: None,
            thresholds: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
            next: Vec::new(),
            narrowing: Vec::new(),
            sessions: SessionCounts {
                active: 2,
                known: 2,
            },
            stall_count: 0,
            max_lag_ms: 0,
            probe: None,
            fleet_forecast: None,
            fleet_timeline: None,
            compact_before_switch: None,
            distribute_mode: tug_protocol::DistributionMode::Off,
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
            last_event: "run1:10".into(),
        },
        accounts,
        sessions: vec![Session {
            id: "sess-abc12345".into(),
            launch: None,
            folder: None,
            title: Some("Refactor TUI".into()),
            first_seen: ts(NOW_MS - 5_000),
            last_seen: ts(NOW_MS),
            active: true,
            in_flight: 0,
            requests: 1,
            conversations: 1,
            models: Vec::new(),
            last_decision: None,
            starved: 0,
        }],
        rules: Vec::new(),
        routes,
        settings: sample_settings(),
        quota: QuotaSummary {
            accounts: Vec::new(),
            pool: PoolQuota::default(),
            unknown_tiers: Vec::new(),
            fleet_forecast: None,
            fleet_timeline: None,
            last_event: "run1:10".into(),
        },
        account_usage: std::collections::HashMap::new(),
        resets: None,
        last_event: "run1:10".into(),
    }
}

fn press_all(state: &mut State, codes: &[KeyCode]) -> Vec<Effect> {
    let mut last = Vec::new();
    for &code in codes {
        last = handle_key(state, key(code), NOW_MS);
    }
    last
}

fn aref(id: u64, name: &str) -> AccountRef {
    AccountRef {
        id,
        name: Some(name.into()),
    }
}

// ------------------------------------------------------------ scenarios

fn claude(id: u64, name: &str, current: bool, windows: [(Option<f64>, Option<i64>); 3]) -> Account {
    let mut a = sample_account(id, name, Provider::Anthropic, current);
    a.quota.five_hour = window(windows[0].0, windows[0].1);
    a.quota.weekly = window(windows[1].0, windows[1].1);
    a.quota.fable = window(windows[2].0, windows[2].1);
    a.plan.seat_tier = Some("team".into());
    a.login = Some(Login {
        expires_at: ts(NOW_MS + 8 * HOUR),
        refresh_expires_at: Some(ts(NOW_MS + 17 * DAY + HOUR)),
        renewed_at: None,
        renewable: true,
        long_lived: false,
        held_until: None,
        unsaved: false,
    });
    a.identity = Some(Identity {
        org_name: Some("Example Org".into()),
        ..Identity::default()
    });
    a
}

fn max5(mut a: Account) -> Account {
    a.plan.seat_tier = None;
    a.plan.max = Some(true);
    a
}

fn weight(id: u64, name: &str, w: u32) -> tug_protocol::AccountQuota {
    tug_protocol::AccountQuota {
        account: aref(id, name),
        disabled: false,
        state: AccountState::Ok,
        tier: tug_protocol::Tier {
            rate_limit_tier: None,
            seat_tier: None,
            weight: Some(w),
        },
        five_hour_window: Some(true),
        weekly_window: Some(true),
        buckets: Buckets {
            five_hour: None,
            weekly: None,
            sonnet: None,
            fable: None,
        },
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        codex_plan_type: None,
        codex_buckets: Vec::new(),
        spend: None,
        reset_credits: None,
        subscription_lost: None,
        outside_spend: BTreeMap::new(),
        forecast: BTreeMap::new(),
        api: None,
        upstream: None,
        is_local_upstream: false,
        credit: None,
        backend_quota: None,
    }
}

fn pool_bucket(used: f64) -> PoolBucket {
    PoolBucket {
        capacity_weight: 31.0,
        used_weight: used * 31.0,
        remaining_weight: (1.0 - used) * 31.0,
        used,
        remaining: 1.0 - used,
        known_accounts: 5,
        next_reset_at: None,
        exempt_accounts: None,
        exempt_weight: None,
    }
}

fn codex(
    id: u64,
    name: &str,
    current: bool,
    plan: &str,
    five: Option<f64>,
    week: (f64, i64),
) -> Account {
    let mut a = sample_account(id, name, Provider::Codex, current);
    a.quota.five_hour = window(five, five.map(|_| 3 * HOUR + 20 * MIN));
    a.quota.weekly = window(Some(week.0), Some(week.1));
    a.plan.codex_plan_type = Some(plan.into());
    a
}

fn route(
    name: &str,
    patterns: &[&str],
    target: (u64, &str),
    color: RuleColor,
    members: &[(u64, &str, bool)],
) -> RoutePreview {
    RoutePreview {
        name: name.into(),
        provider: Provider::Anthropic,
        patterns: patterns.iter().map(|&p| p.into()).collect(),
        bucket: (name == "fable").then_some(ThresholdKey::Unified7dFable),
        color: Some(color),
        auto_created: true,
        pinned: None,
        accounts: members
            .iter()
            .map(|&(id, n, eligible)| RouteAccountPreview {
                account: aref(id, n),
                eligible,
            })
            .collect(),
        target: Some(aref(target.0, target.1)),
        shadowed: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn session(
    id: &str,
    title: &str,
    model: &str,
    family: Family,
    on: (u64, &str),
    requests: u64,
    in_flight: u32,
    ago: i64,
) -> Session {
    Session {
        id: id.into(),
        launch: None,
        folder: None,
        title: Some(title.into()),
        first_seen: ts(NOW_MS - 2 * HOUR),
        last_seen: ts(NOW_MS - ago),
        active: true,
        in_flight,
        requests,
        conversations: 1,
        models: vec![SessionModel {
            model: model.into(),
            family,
            account: Some(aref(on.0, on.1)),
            placed_at: Some(ts(NOW_MS - HOUR)),
            requests,
            tokens: Tokens {
                input: 1_000,
                output: 500,
                cache_read: 9_000,
                cache_creation: 0,
            },
        }],
        last_decision: None,
        starved: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn finished(
    state: &mut State,
    id: u64,
    ago: i64,
    sid: &str,
    model: &str,
    effort: Option<&str>,
    on: (u64, &str),
    status: u16,
    took: u64,
    cache: (u64, u64, u64),
) {
    state.activity.start_flight(ActiveFlight {
        flight_id: id,
        started_seq: None,
        started_ms: NOW_MS - ago - i64::try_from(took).unwrap(),
        provider: Provider::Anthropic,
        account_id: Some(on.0),
        account_name: Some(on.1.to_owned()),
        session_id: Some(sid.to_owned()),
        model: Some(model.to_owned()),
        effort: effort.map(str::to_owned),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        pinned: false,
    });
    state.activity.finish_flight(
        id,
        NOW_MS - ago,
        RequestRow {
            provider: Provider::Anthropic,
            account_id: Some(on.0),
            account_name: Some(on.1.to_owned()),
            session_id: Some(sid.to_owned()),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            model: Some(model.to_owned()),
            effort: effort.map(str::to_owned),
            pinned: false,
            status,
            error_type: (status >= 400).then(|| "rate_limit_error".to_owned()),
            duration_ms: took,
            cache_read_tokens: cache.0,
            cache_write_tokens: cache.1,
            input_tokens: cache.2,
        },
    );
}

fn in_flight(state: &mut State, id: u64, sid: &str, model: &str, on: (u64, &str)) {
    state.activity.start_flight(ActiveFlight {
        flight_id: id,
        started_seq: None,
        started_ms: NOW_MS - 1_800,
        provider: Provider::Anthropic,
        account_id: Some(on.0),
        account_name: Some(on.1.to_owned()),
        session_id: Some(sid.to_owned()),
        model: Some(model.to_owned()),
        effort: Some("high".to_owned()),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        pinned: false,
    });
}

const S1: &str = "a1b2c3d4e5";
const S2: &str = "f6e5d4c3b2";
const S3: &str = "0c9d8e7f6a";

/// Five Claude accounts and one Codex account, on a calm day.
fn normal_state(no_color: bool) -> State {
    let accounts = vec![
        {
            let mut a = claude(
                1,
                "work",
                true,
                [
                    (Some(0.42), Some(2 * HOUR + 14 * MIN)),
                    (Some(0.61), Some(3 * DAY + 4 * HOUR)),
                    (Some(0.18), Some(3 * DAY + 4 * HOUR)),
                ],
            );
            a.recent_models = vec![
                RecentModel {
                    model: "opus-5".into(),
                    at: ts(NOW_MS - 2 * MIN),
                },
                RecentModel {
                    model: "fable-5".into(),
                    at: ts(NOW_MS - 3 * MIN),
                },
            ];
            a
        },
        max5(claude(
            2,
            "spare",
            false,
            [
                (Some(0.15), Some(4 * HOUR + 2 * MIN)),
                (Some(0.31), Some(4 * DAY + 11 * HOUR)),
                (Some(0.99), Some(DAY + 8 * HOUR)),
            ],
        )),
        max5(claude(
            3,
            "backup",
            false,
            [
                (Some(0.0), None),
                (Some(0.12), Some(6 * DAY + HOUR)),
                (Some(0.0), Some(6 * DAY + HOUR)),
            ],
        )),
        claude(
            4,
            "night",
            false,
            [
                (Some(0.0), None),
                (Some(0.12), Some(4 * DAY + 22 * HOUR)),
                (Some(0.0), Some(4 * DAY + 22 * HOUR)),
            ],
        ),
        claude(
            5,
            "team-two",
            false,
            [(Some(0.0), None), (Some(0.0), None), (Some(0.0), None)],
        ),
        codex(
            6,
            "codex-main",
            true,
            "pro",
            None,
            (0.04, 6 * DAY + 16 * HOUR),
        ),
    ];
    let members = [
        (1, "work", true),
        (2, "spare", false),
        (3, "backup", true),
        (4, "night", true),
        (5, "team-two", true),
    ];
    let routes = vec![
        route(
            "fable",
            &["*fable*"],
            (1, "work"),
            RuleColor::Cyan,
            &members,
        ),
        route(
            "sonnet",
            &["*sonnet*"],
            (1, "work"),
            RuleColor::Magenta,
            &[(1, "work", true), (2, "spare", true)],
        ),
    ];
    let mut snap = sample_snapshot(accounts, routes);
    snap.server.sessions.active = 3;
    snap.server.counts.requests_in_flight = 1;
    snap.quota.accounts = vec![
        weight(1, "work", 1),
        weight(2, "spare", 5),
        weight(3, "backup", 5),
    ];
    snap.quota.pool = PoolQuota {
        five_hour: Some(pool_bucket(0.09)),
        weekly: Some(pool_bucket(0.22)),
        sonnet: None,
        fable: Some(pool_bucket(0.39)),
    };
    snap.sessions = vec![
        session(
            S1,
            "refactor parser",
            "opus-5",
            Family::Opus,
            (1, "work"),
            148,
            1,
            0,
        ),
        session(
            S2,
            "loader",
            "fable-5",
            Family::Fable,
            (1, "work"),
            62,
            0,
            31_000,
        ),
        session(
            S3,
            "lint pass",
            "gpt-6",
            Family::Unknown,
            (6, "codex-main"),
            17,
            0,
            17_000,
        ),
    ];
    let mut state = State::new(None, no_color);
    state.apply_snapshot(snap);
    state.read_at_ms = Some(NOW_MS - 12_000);
    finished(
        &mut state,
        10,
        9 * MIN,
        S1,
        "opus-5",
        Some("high"),
        (1, "work"),
        200,
        9_700,
        (8_800, 0, 1_200),
    );
    finished(
        &mut state,
        11,
        8 * MIN,
        S3,
        "gpt-6",
        Some("low"),
        (6, "codex-main"),
        200,
        2_200,
        (0, 0, 1_000),
    );
    finished(
        &mut state,
        12,
        7 * MIN,
        S1,
        "haiku-5",
        None,
        (1, "work"),
        200,
        400,
        (0, 0, 0),
    );
    finished(
        &mut state,
        13,
        6 * MIN,
        S2,
        "fable-5",
        Some("medium"),
        (2, "spare"),
        200,
        8_900,
        (9_300, 0, 700),
    );
    finished(
        &mut state,
        14,
        5 * MIN,
        S2,
        "fable-5",
        Some("medium"),
        (2, "spare"),
        429,
        300,
        (0, 0, 0),
    );
    state.activity.push_notice(
        NOW_MS - 5 * MIN,
        NoticeLevel::Move,
        "Claude moved to work".to_owned(),
        None,
    );
    finished(
        &mut state,
        15,
        4 * MIN,
        S1,
        "opus-5",
        Some("high"),
        (1, "work"),
        200,
        11_400,
        (8_900, 0, 1_100),
    );
    finished(
        &mut state,
        16,
        3 * MIN,
        S2,
        "fable-5",
        Some("medium"),
        (1, "work"),
        200,
        6_200,
        (9_100, 0, 900),
    );
    finished(
        &mut state,
        17,
        2 * MIN,
        S3,
        "gpt-6",
        Some("low"),
        (6, "codex-main"),
        200,
        1_400,
        (450, 0, 550),
    );
    in_flight(&mut state, 18, S1, "opus-5", (1, "work"));
    state
}

/// The same pool on a bad day: full, resting, in error, off, draining.
fn trouble_state(no_color: bool) -> State {
    let mut state = normal_state(no_color);
    let mut snap_accounts = state.accounts.clone();
    for a in &mut snap_accounts {
        match a.id {
            1 => {
                a.quota.five_hour.used = Some(0.91);
                a.quota.fable.used = Some(0.99);
            }
            2 => {
                a.cannot_serve = Some(CannotServe::Quota);
                a.quota.weekly.used = Some(0.99);
            }
            3 => {
                a.state = AccountState::Resting {
                    until: ts(NOW_MS + 41 * MIN),
                };
                a.cannot_serve = Some(CannotServe::Resting);
                a.quota.five_hour = window(Some(0.88), Some(41 * MIN));
            }
            4 => {
                a.state = AccountState::Error {
                    code: AccountErrorCode::RefreshRejected,
                    detail: "the provider rejected the sign-in".into(),
                    since: Some(ts(NOW_MS - 13 * MIN)),
                    link: None,
                    remedy: Some("tug login night".into()),
                };
                a.cannot_serve = Some(CannotServe::Error);
            }
            5 => a.disabled = true,
            6 => {
                a.current = false;
                a.cordoned_at = Some(ts(NOW_MS - 5 * MIN));
                a.cordon_remaining = 2;
            }
            _ => {}
        }
    }
    snap_accounts.push(codex(
        7,
        "codex-spare",
        true,
        "plus",
        Some(0.22),
        (0.09, 5 * DAY + 13 * HOUR),
    ));
    let mut snap = sample_snapshot(snap_accounts, state.routes.clone());
    snap.server.sessions.active = 3;
    snap.server.counts.requests_in_flight = 1;
    snap.server.counts.requests_held = 2;
    snap.quota = state.quota.clone().unwrap();
    snap.sessions = state.sessions.clone();
    state.apply_snapshot(snap);
    state.selected_account = Some(4);
    state.activity.push_notice(
        NOW_MS - 2 * MIN,
        NoticeLevel::Full,
        "work refused fable-5".to_owned(),
        None,
    );
    state.activity.push_notice(
        NOW_MS - MIN,
        NoticeLevel::Rest,
        "backup rate limited until 10:11 UTC".to_owned(),
        None,
    );
    state.activity.push_notice(
        NOW_MS - 30_000,
        NoticeLevel::Error,
        "night sign-in rejected".to_owned(),
        None,
    );
    state
}

fn rule(
    id: &str,
    scope: RuleScope,
    models: &[&str],
    accounts: Option<(AccountChoiceKind, &[(u64, &str)])>,
    never: bool,
    target: Option<(u64, &str)>,
) -> Rule {
    Rule {
        id: id.into(),
        scope,
        when: RuleWhen {
            provider: Some(Provider::Anthropic),
            models: if never {
                Vec::new()
            } else {
                models.iter().map(|&m| m.into()).collect()
            },
        },
        accounts: accounts.map(|(kind, list)| RuleAccounts {
            kind,
            accounts: list.iter().map(|&(i, n)| aref(i, n)).collect(),
        }),
        model: never.then(|| RuleModel {
            kind: ModelChoiceKind::Never,
            patterns: models.iter().map(|&m| m.into()).collect(),
        }),
        reserve: None,
        bucket: None,
        on_unavailable: None,
        ends: RuleEnd::Cleared,
        created_at: ts(NOW_MS - DAY),
        last_seen_at: ts(NOW_MS),
        shadowed: false,
        target: target.map(|(i, n)| aref(i, n)),
        color: Some(RuleColor::Cyan),
    }
}

fn with_rules(mut state: State) -> State {
    let mut batch = rule(
        "standing:cheap",
        RuleScope::Standing {
            name: "cheap".into(),
        },
        &["haiku-*"],
        Some((AccountChoiceKind::Only, &[(5, "team-two"), (3, "backup")])),
        false,
        Some((5, "team-two")),
    );
    batch.on_unavailable = Some(OnUnavailable::Fail);
    let mut session_rule = rule(
        "session:1",
        RuleScope::Session { session: S1.into() },
        &[],
        Some((AccountChoiceKind::Only, &[(1, "work")])),
        false,
        Some((1, "work")),
    );
    session_rule.ends = RuleEnd::SessionEnd;
    state.rules = vec![
        rule(
            "standing:fable",
            RuleScope::Standing {
                name: "fable".into(),
            },
            &["fable-*"],
            Some((AccountChoiceKind::Prefer, &[(2, "spare")])),
            false,
            Some((1, "work")),
        ),
        batch,
        rule(
            "standing:no-beta",
            RuleScope::Standing {
                name: "no-beta".into(),
            },
            &["*-beta"],
            None,
            true,
            None,
        ),
        session_rule,
    ];
    state
}

/// Names of 24 to 29 columns, the length the design was drawn for.
const LONG: [(&str, &str); 7] = [
    ("codex-spare", "codex-spare-plus-account"),
    ("codex-main", "codex-main-personal-account"),
    ("team-two", "second-team-seat-account"),
    ("backup", "backup-max-account-fieldnotes"),
    ("night", "night-shift-team-account"),
    ("spare", "spare-max-account-fieldnotes"),
    ("work", "primary-work-account-studio"),
];

fn rename_text(text: &mut String) {
    // Through markers, so `spare` does not rename inside `codex-spare`.
    for (i, (short, _)) in LONG.iter().enumerate() {
        *text = text.replace(short, &format!("\u{1}{i}\u{1}"));
    }
    for (i, (_, long)) in LONG.iter().enumerate() {
        *text = text.replace(&format!("\u{1}{i}\u{1}"), long);
    }
}

fn rename_ref(account: &mut AccountRef) {
    if let Some(name) = account.name.as_mut() {
        let mut text = name.as_str().to_owned();
        rename_text(&mut text);
        *name = text.as_str().into();
    }
}

/// Gives one account its long name, in its name and its remedy.
fn rename_account(account: &mut Account) {
    let mut text = account.name.as_str().to_owned();
    rename_text(&mut text);
    account.name = text.as_str().into();
    if let AccountState::Error {
        remedy: Some(remedy),
        ..
    } = &mut account.state
    {
        let mut text = remedy.as_str().to_owned();
        rename_text(&mut text);
        *remedy = text.as_str().into();
    }
}

/// Gives every account in `state` its long name, wherever a name appears.
fn long_names(mut state: State) -> State {
    state.accounts.iter_mut().for_each(rename_account);
    for route in &mut state.routes {
        route.target.iter_mut().for_each(rename_ref);
        route
            .accounts
            .iter_mut()
            .for_each(|m| rename_ref(&mut m.account));
    }
    for rule in &mut state.rules {
        rule.target.iter_mut().for_each(rename_ref);
        if let Some(accounts) = rule.accounts.as_mut() {
            accounts.accounts.iter_mut().for_each(rename_ref);
        }
    }
    for session in &mut state.sessions {
        for model in &mut session.models {
            model.account.iter_mut().for_each(rename_ref);
        }
    }
    for flight in state.activity.active.values_mut() {
        flight.account_name.iter_mut().for_each(rename_text);
    }
    for entry in &mut state.activity.entries {
        match &mut entry.kind {
            Kind::Request(row) => row.account_name.iter_mut().for_each(rename_text),
            Kind::Notice { message, .. } => rename_text(message),
        }
    }
    state
}

/// The first column of each account row's first bar, which must be the
/// same on every row of the pool.
fn bar_columns(text: &str) -> Vec<usize> {
    text.lines()
        .filter(|l| l.contains('%') && (l.contains('━') || l.contains('─')))
        .filter_map(|l| {
            let at = l.find(['━', '─', '┬', '┯'])?;
            Some(unicode_width::UnicodeWidthStr::width(&l[..at]))
        })
        .collect()
}

// ------------------------------------------------------------ frames

#[test]
fn viewport_below_40x8_renders_too_small_message() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));
    let small = render_text(&state, 39, 10);
    has(&small, "Terminal too small (need 40x8+)");
    let short = render_text(&state, 80, 7);
    has(&short, "Terminal too small (need 40x8+)");
}

#[test]
fn wide_tier_shows_plan_tags_pool_totals_bars_with_ticks_and_two_column_detail() {
    let state = normal_state(false);
    let out = render_text(&state, 120, 31);
    let status = out.lines().next().unwrap();
    has(status, "tug ● 127.0.0.1:3457   3 sessions · 1 in flight");
    ends(status, "quota read 12s ago · v0.1.0");
    let head = line_with(&out, "Claude  5 accounts");
    has(head, "5h · pool 9%");
    has(head, "week · pool 22%");
    has(head, "fable · pool 39%");
    let work = line_with(&out, "work ");
    starts(work, "▌● work");
    has(work, "Team");
    // Short names leave the bars 16 wide. 42% used with 2h14m of 5h left:
    // 7 of 16 filled, the tick at 8.
    has(work, "━━━━━━━─┬───────  42%  2h14m");
    // A rule sends fable here: the lead slot shows its mark.
    has(work, "▸━━━─────┬───────  18%");
    let spare = line_with(&out, " spare ");
    has(spare, "Max 5x");
    has(spare, "⊘━━━━━━━━━━━━━━━━  99%  1d8h");
    let codex = line_with(&out, "codex-main");
    has(codex, "● codex-main");
    has(codex, "Pro");
    has(codex, "    –");
    line_has(&out, "Codex  1 account", "5h");
    let title = line_with(&out, "─ work ─");
    ends(title, "Example Org · Team · priority 0 ─");
    let now = line_with(&out, "  now ");
    has(now, "serving 2 sessions · a1b2c3 opus-5 · f6e5d4 fable-5");
    has(now, "sign-in  good for 17 days");
    line_has(
        &out,
        "  routes ",
        "all Claude traffic · ▸ fable · ▸ sonnet reqs",
    );
    line_has(&out, "  resets ", "switch   at 98% used");
    line_has(&out, "recent", "opus-5 2m · fable-5 3m");
    let feed = line_with(&out, "─ Activity ─");
    ends(feed, "1 activity   2 sessions 3   3 rules 0 ─");
    let header = line_with(&out, "  time ");
    has(header, "session  model");
    ends(header.trim_end(), "took  cache");
    let flight = out
        .lines()
        .find(|l| l.contains("opus-5 high") && l.contains("1.8s"))
        .unwrap();
    has(flight, "a1b2c3   opus-5 high");
    line_has(&out, "gpt-6 low  ", "45%");
    line_has(&out, "429", "rate_limit_error");
    line_has(&out, "2.2s", "miss");
    line_starts(&out, "⇄ Claude moved to work", "  ");
    let keys = out.lines().last().unwrap();
    assert_eq!(
        keys,
        " ⏎ send traffic here   d disable   c cordon   a add account  │   tab feed   1-3 view  │   g settings   ? keys   q quit"
    );
}

#[test]
fn medium_tier_drops_tags_and_totals_and_keeps_bars() {
    let state = normal_state(false);
    let out = render_text(&state, 80, 24);
    let status = out.lines().next().unwrap();
    ends(status, "quota read 12s ago");
    lacks(status, "v0.1.0");
    let head = line_with(&out, "Claude  5 accounts");
    lacks(head, "pool");
    let work = line_with(&out, "● work");
    lacks(work, "Team");
    has(work, "━━━┬───  42% 2h14m");
    line_ends(&out, "─ work ─", "Example Org · Team ─");
    lacks(&out, "sign-in");
    let error = line_with(&out, "429");
    has(error, "rate_limit_err");
    for line in out.lines() {
        assert!(unicode_width::UnicodeWidthStr::width(line) <= 80, "{line}");
    }
}

#[test]
fn narrow_tier_shows_one_number_per_window_and_draws_bars_in_the_detail_pane() {
    let state = normal_state(false);
    let out = render_text(&state, 50, 30);
    assert!(
        out.lines()
            .next()
            .unwrap()
            .contains("tug ● :3457 · 3 sessions · 1 in flight")
    );
    let head = line_with(&out, "Claude  5");
    assert!(
        head.contains("5h") && head.contains("week") && head.contains("fable"),
        "{head}"
    );
    let work = line_with(&out, "● work");
    assert!(work.contains("42%") && !work.contains('━'), "{work}");
    line_has(&out, " spare ", "⊘ 99%");
    let bars = out.lines().find(|l| l.starts_with("  5h ")).unwrap();
    has(bars, "━━━━━━━━───┬────────  42%  2h14m");
    line_ends(&out, "─ work ─", "Team ─");
    line_has(&out, "─ Activity ─", "1 activity  2 sessions  3 rules");
    let keys = out.lines().last().unwrap();
    assert_eq!(keys, " ⏎ send here   d disable   c cordon   ? keys");
}

#[test]
fn ahead_of_the_clock_is_yellow_and_hot_is_red() {
    let state = trouble_state(false);
    // 91% of 5h with 2h14m left: more than 15 points ahead of the clock.
    assert_eq!(fg_of(&state, 120, 33, "● work", "91%"), Color::Red);
    assert_eq!(fg_of(&state, 120, 33, "● work", "61%"), Color::Yellow);
    assert_eq!(fg_of(&state, 120, 33, "● work", "●"), Color::Green);
    let calm = normal_state(false);
    assert_eq!(fg_of(&calm, 120, 31, " spare ", "15%"), Color::Reset);
}

#[test]
fn each_state_shows_its_glyph_and_word_and_an_error_row_gives_its_cells_to_the_fix() {
    let state = trouble_state(false);
    let out = render_text(&state, 120, 33);
    assert!(
        out.lines()
            .nth(1)
            .unwrap()
            .contains("▲ 2 requests held, each for up to 1h")
    );
    assert!(out.lines().next().unwrap().contains("· 2 held"));
    for (name, want) in [
        ("● work", "Team"),
        ("⊘ spare", "full"),
        ("◷ backup", "rest 41m"),
        ("✗ night", "error"),
        ("– team-two", "off"),
        ("▽ codex-main", "drain 2"),
        ("● codex-spare", "Plus"),
    ] {
        let line = line_with(&out, name);
        assert!(line.contains(want), "{name}: {line}");
    }
    let error = line_with(&out, "✗ night");
    has(error, "sign-in rejected · fix: tug login night");
    assert!(!error.contains('━') && !error.contains('%'), "{error}");
    line_has(
        &out,
        "  now ",
        "error since 09:17 UTC · the provider rejected the sign-in",
    );
    line_has(&out, "  fix ", "tug login night");
    line_has(&out, "  last ", "quota read");
    line_has(&out, "sign-in  ", "sign-in  rejected 13m ago");
    let keys = out.lines().last().unwrap();
    starts(keys, " d disable   x remove   space move   a add account");
    assert!(!keys.contains("send") && !keys.contains("cordon"), "{keys}");
}

// ------------------------------------------------------------ send sheet

#[test]
fn send_sheet_offers_all_traffic_and_routes_and_shows_why_a_choice_cannot_work() {
    let mut state = normal_state(false);
    press_all(
        &mut state,
        &[
            KeyCode::Char('2'),
            KeyCode::Esc,
            KeyCode::Down,
            KeyCode::Enter,
        ],
    );
    assert!(matches!(state.mode, Mode::Send(ref ui) if ui.account == 2 && ui.choice == 0));
    let out = render_text(&state, 120, 24);
    line_ends(
        &out,
        "Send traffic to spare",
        "nothing moves until you apply ─",
    );
    line_starts(&out, " spare ", "▌○ spare");
    line_has(&out, "▸ all Claude traffic", "moves off work");
    let blocked = line_with(&out, "fable only");
    has(blocked, "⊘ fable is full here until Sun 17:30");
    line_has(
        &out,
        "sonnet only",
        "adds rule sonnet to config.toml, preferring this account",
    );
    line_has(&out, "─ Sessions ─", "2 sessions 3");
    line_has(&out, "a1b2c3d4", "refactor parser");
    assert_eq!(
        out.lines().last().unwrap(),
        " ↑↓ choose what moves   ⏎ apply   esc cancel"
    );
}

#[test]
fn send_sheet_moves_over_blocked_lines_without_acting_and_applies_a_switch() {
    let mut state = normal_state(false);
    press_all(&mut state, &[KeyCode::Down, KeyCode::Enter]);
    // The blocked line can be chosen and does nothing.
    assert!(press_all(&mut state, &[KeyCode::Down, KeyCode::Enter]).is_empty());
    assert!(matches!(state.mode, Mode::Send(_)));
    assert!(press_all(&mut state, &[KeyCode::Up, KeyCode::Up]).is_empty());
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::SwitchAccount(2)]
    );
    assert_eq!(state.mode, Mode::Dashboard);
    press_all(&mut state, &[KeyCode::Enter, KeyCode::Esc]);
    assert_eq!(state.mode, Mode::Dashboard);
}

/// The server records a switch whatever the account's state
/// (`Switched` in `tug-protocol`), so the sheet applies one to an account
/// that cannot serve and says requests will wait, and refuses only the
/// switch to the account that is already the operator's choice.
#[test]
fn send_sheet_applies_a_switch_the_server_records_and_refuses_only_a_repeat() {
    let mut state = normal_state(false);
    let mut snap_accounts = state.accounts.clone();
    for a in &mut snap_accounts {
        if a.id == 2 {
            a.cannot_serve = Some(CannotServe::Billing);
        }
    }
    let mut snap = sample_snapshot(snap_accounts, state.routes.clone());
    snap.quota = state.quota.clone().unwrap();
    snap.sessions = state.sessions.clone();
    snap.server.current = vec![CurrentAccount {
        provider: Provider::Anthropic,
        account: Some(aref(1, "work")),
        chosen: true,
    }];
    state.apply_snapshot(snap);

    // `work` is already the operator's choice: nothing to record.
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    let out = render_text(&state, 120, 24);
    line_has(&out, "all Claude traffic", "⊘ already your pick for Claude");
    press_all(&mut state, &[KeyCode::Up, KeyCode::Up]);
    assert!(handle_key(&mut state, key(KeyCode::Enter), NOW_MS).is_empty());
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);

    // `spare` is in a billing cooldown. Its row has no glyph for that, so
    // the detail pane says it.
    handle_key(&mut state, key(KeyCode::Down), NOW_MS);
    line_has(
        &render_text(&state, 120, 31),
        "  now ",
        "can't serve · billing refused, cooling down",
    );

    // The switch is still made, with a warning.
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    assert!(matches!(state.mode, Mode::Send(ref ui) if ui.account == 2 && ui.choice == 0));
    line_has(
        &render_text(&state, 120, 24),
        "▸ all Claude traffic",
        "▲ billing refused, cooling down · gets no requests until that clears",
    );
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::SwitchAccount(2)]
    );
}

/// The sign-in line says what the login's fields say and no more.
#[test]
fn sign_in_line_follows_the_login_the_api_states() {
    let sign_in = |login: Option<Login>| {
        let mut state = normal_state(false);
        let mut accounts = state.accounts.clone();
        accounts[0].login = login;
        let mut snap = sample_snapshot(accounts, state.routes.clone());
        snap.quota = state.quota.clone().unwrap();
        state.apply_snapshot(snap);
        let out = render_text(&state, 120, 31);
        line_with(&out, "sign-in  ").to_owned()
    };
    let login = |renewable: bool, refresh: Option<i64>| Login {
        expires_at: ts(NOW_MS + 5 * HOUR),
        refresh_expires_at: refresh.map(|left| ts(NOW_MS + left)),
        renewed_at: None,
        renewable,
        long_lived: false,
        held_until: None,
        unsaved: false,
    };
    has(&sign_in(None), "sign-in  no sign-in on file");
    has(
        &sign_in(Some(login(true, Some(17 * DAY + HOUR)))),
        "sign-in  good for 17 days",
    );
    // A renewable login with no stated end is not "good for" its access
    // token's five hours.
    let renews = sign_in(Some(login(true, None)));
    has(&renews, "sign-in  renews itself");
    lacks(&renews, "5h");
    has(
        &sign_in(Some(login(false, None))),
        "sign-in  expires in 5h · no renewal",
    );
}

/// Notices come from the server's events, each with the glyph of its kind,
/// and a time on the clock names its zone.
#[test]
fn events_become_notices_with_a_glyph_and_a_labelled_clock() {
    let mut state = normal_state(false);
    state.activity.entries.clear();
    let events = [
        EventKind::Moved {
            provider: Provider::Anthropic,
            from: Some(2),
            to: 1,
            why: tug_protocol::MoveReason::Rotation,
        },
        EventKind::Resting {
            account: 2,
            until: ts(NOW_MS + 41 * MIN),
        },
        EventKind::ModelDenied {
            account: 1,
            model: "fable-5".into(),
            until: ts(NOW_MS + HOUR),
            count: 1,
        },
        EventKind::Errored {
            account: 2,
            code: AccountErrorCode::RefreshRejected,
        },
    ];
    for (i, kind) in events.into_iter().enumerate() {
        let event = Event {
            id: format!("run1:{}", 100 + i).as_str().into(),
            at: ts(NOW_MS),
            kind,
        };
        state.apply_event(&event, NOW_MS);
    }
    let out = render_text(&state, 120, 31);
    has(&out, "⇄ Claude moved to work");
    has(&out, "◷ spare rate limited until 10:11 UTC");
    has(&out, "⊘ work refused fable-5");
    has(&out, "✗ spare sign-in rejected");
    // The feed's times are UTC too, and its column says so.
    has(&out, "  time UTC  session");
    has(&render_text(&state, 50, 30), " UTC   sess ");
}

#[test]
fn send_sheet_pin_of_auto_detected_family_materializes_a_standing_rule() {
    let a1 = sample_account(1, "work", Provider::Anthropic, true);
    let a2 = sample_account(2, "spare", Provider::Anthropic, false);
    let auto_fable = RoutePreview {
        name: "fable".into(),
        provider: Provider::Anthropic,
        patterns: vec!["*fable*".into()],
        bucket: Some(ThresholdKey::Unified7dFable),
        color: Some(RuleColor::Cyan),
        auto_created: true,
        pinned: None,
        accounts: vec![
            RouteAccountPreview {
                account: aref(1, "work"),
                eligible: true,
            },
            RouteAccountPreview {
                account: aref(2, "spare"),
                eligible: true,
            },
        ],
        target: Some(aref(1, "work")),
        shadowed: false,
    };
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(vec![a1, a2], vec![auto_fable]));

    // The pool put `work` where it is, so a switch to it still has a job:
    // it keeps the provider's traffic there.
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    assert!(matches!(state.mode, Mode::Send(ref ui) if ui.account == 1 && ui.choice == 0));
    line_has(
        &render_text(&state, 100, 16),
        "▸ all Claude traffic",
        "keeps Claude here while it can serve",
    );
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);

    press_all(
        &mut state,
        &[KeyCode::Down, KeyCode::Char('s'), KeyCode::Down],
    );
    assert!(render_text(&state, 100, 16).contains("▸ fable only"));
    let eff = handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    let [Effect::PatchSettings(edits)] = eff.as_slice() else {
        panic!("expected PatchSettings, got {eff:?}");
    };
    let [
        SettingsEdit::UpsertStandingRule {
            name,
            when,
            accounts,
            color,
            ..
        },
    ] = edits.as_slice()
    else {
        panic!("unexpected edits: {edits:?}");
    };
    assert_eq!(name, "fable");
    assert_eq!(when.models, vec!["*fable*"]);
    assert_eq!(*color, Some(RuleColor::Cyan));
    let choice = accounts.as_ref().unwrap();
    assert_eq!(
        (choice.kind, choice.accounts.as_slice()),
        (AccountChoiceKind::Prefer, &[2][..])
    );
}

// ------------------------------------------------------------ pool keys

#[test]
fn cordon_toggles_and_disable_toggles_on_the_row_under_the_cursor() {
    let mut state = trouble_state(false);
    state.selected_account = Some(1);
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('c')), NOW_MS),
        vec![Effect::SetAccountCordoned {
            account: 1,
            cordoned: true
        }]
    );
    state.selected_account = Some(6);
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('c')), NOW_MS),
        vec![Effect::SetAccountCordoned {
            account: 6,
            cordoned: false
        }]
    );
    assert!(
        render_text(&state, 120, 33)
            .lines()
            .last()
            .unwrap()
            .contains("c uncordon")
    );
    state.selected_account = Some(5);
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('d')), NOW_MS),
        vec![Effect::SetAccountDisabled {
            account: 5,
            disabled: false
        }]
    );
    assert!(
        render_text(&state, 120, 33)
            .lines()
            .last()
            .unwrap()
            .contains("d enable")
    );
}

#[test]
fn remove_asks_first_and_esc_keeps_the_account() {
    let mut state = normal_state(false);
    press_all(&mut state, &[KeyCode::Down, KeyCode::Char('x')]);
    assert_eq!(state.mode, Mode::Confirm(Confirm::RemoveAccount(2)));
    let out = render_text(&state, 120, 31);
    has(&out, "─ Remove spare? ─");
    assert!(out.contains("⏎ removes it · esc keeps it"));
    assert_eq!(out.lines().last().unwrap(), " ⏎ remove   esc keep");
    assert!(handle_key(&mut state, key(KeyCode::Esc), NOW_MS).is_empty());
    assert_eq!(state.mode, Mode::Dashboard);
    handle_key(&mut state, key(KeyCode::Char('x')), NOW_MS);
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::RemoveAccount(2)]
    );
    assert_eq!(state.mode, Mode::Dashboard);
}

// ------------------------------------------------------------ focus, rules

#[test]
fn tab_moves_the_keys_and_each_pane_keeps_its_own_cursor() {
    let mut state = with_rules(normal_state(false));
    press_all(
        &mut state,
        &[KeyCode::Down, KeyCode::Char('3'), KeyCode::Down],
    );
    assert_eq!((state.focus, state.view), (Focus::Feed, View::Rules));
    let out = render_text(&state, 120, 25);
    line_starts(&out, " spare ", "▏ ");
    line_starts(&out, "▸ cheap", "▌  ▸ cheap");
    line_ends(&out, "─ rule cheap ─", "standing · config.toml ─");
    line_has(&out, "  when ", "model matches haiku-*");
    line_has(
        &out,
        "  then ",
        "only team-two, backup · if none can serve, the request is refused",
    );
    line_has(&out, "  now ", "goes to team-two");
    line_has(&out, "no-beta", "⊘ no-beta");
    line_has(&out, "no-beta", "refused");
    let session = line_with(&out, "a1b2c3d4");
    has(session, "this session");
    has(session, "exit");
    assert!(
        out.lines()
            .last()
            .unwrap()
            .starts_with(" a add rule   b block model   x remove   c color")
    );

    handle_key(&mut state, key(KeyCode::Tab), NOW_MS);
    assert_eq!(state.focus, Focus::Pool);
    let back = render_text(&state, 120, 25);
    line_starts(&back, " spare ", "▌ ");
    line_starts(&back, "▸ cheap", "▏  ▸ cheap");
    line_has(&back, "─ spare ─", "Max 5x");
    handle_key(&mut state, key(KeyCode::Tab), NOW_MS);
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    assert_eq!(state.focus, Focus::Pool);
    assert_eq!(state.selected_account, Some(2));
    assert_eq!(state.selected_rule.as_deref(), Some("standing:cheap"));
}

#[test]
fn rules_view_adds_routes_blocks_models_and_recolors() {
    let mut state = with_rules(normal_state(false));
    handle_key(&mut state, key(KeyCode::Char('3')), NOW_MS);

    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('c')), NOW_MS),
        vec![Effect::PatchSettings(vec![tug_input_recolor(
            &state,
            "standing:fable"
        )])]
    );

    handle_key(&mut state, key(KeyCode::Char('b')), NOW_MS);
    assert!(matches!(state.mode, Mode::Prompt(_)));
    handle_paste(&mut state, "*-beta");
    let eff = handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    let [Effect::PatchSettings(edits)] = eff.as_slice() else {
        panic!("{eff:?}");
    };
    let [SettingsEdit::UpsertStandingRule { model, .. }] = edits.as_slice() else {
        panic!("{edits:?}");
    };
    assert_eq!(model.as_ref().map(|m| m.kind), Some(ModelChoiceKind::Never));
    assert_eq!((&state.mode, state.focus), (&Mode::Dashboard, Focus::Feed));

    handle_key(&mut state, key(KeyCode::Char('a')), NOW_MS);
    let bar = render_text(&state, 120, 25);
    starts(bar.lines().last().unwrap(), " New route name: ▌");
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    assert_eq!(state.mode, Mode::Dashboard);
}

#[test]
fn rules_view_removes_a_standing_rule_by_settings_and_a_session_rule_by_id() {
    let mut state = with_rules(normal_state(false));
    handle_key(&mut state, key(KeyCode::Char('3')), NOW_MS);
    handle_key(&mut state, key(KeyCode::Char('x')), NOW_MS);
    assert_eq!(
        state.mode,
        Mode::Confirm(Confirm::RemoveRule("standing:fable".to_owned()))
    );
    assert!(render_text(&state, 120, 25).contains("removes it from config.toml"));
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::PatchSettings(vec![
            SettingsEdit::RemoveStandingRule {
                name: "fable".to_owned()
            }
        ])]
    );

    press_all(
        &mut state,
        &[
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Char('x'),
        ],
    );
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::RemoveRule("session:1".to_owned())]
    );
}

fn tug_input_recolor(state: &State, id: &str) -> SettingsEdit {
    let rule = state.rules.iter().find(|r| r.id.as_str() == id).unwrap();
    let edit = tug_tui::input::recolor_edit(rule).unwrap();
    let SettingsEdit::UpsertStandingRule { color, .. } = &edit else {
        panic!("{edit:?}");
    };
    assert_eq!(
        *color,
        tug_tui::state::next_rule_color(Some(RuleColor::Cyan))
    );
    assert_ne!(*color, Some(RuleColor::Cyan));
    edit
}

// ------------------------------------------------------------ key bar

#[test]
fn key_bar_drops_keys_by_priority_as_the_terminal_narrows() {
    let state = normal_state(false);
    let at = |cols: u16| {
        render_text(&state, cols, 30)
            .lines()
            .last()
            .unwrap()
            .to_owned()
    };
    let wide = at(160);
    has(&wide, "x remove");
    has(&wide, "space move");
    let normal = at(120);
    assert!(
        !normal.contains("x remove") && normal.contains("a add account"),
        "{normal}"
    );
    let medium = at(80);
    assert_eq!(
        medium,
        " ⏎ send traffic here   d disable   c cordon  │   tab feed  │   ? keys   q quit"
    );
    assert_eq!(at(50), " ⏎ send here   d disable   c cordon   ? keys");
    assert_eq!(at(40), " ⏎ send here   d disable   ? keys");
    for cols in [40_u16, 50, 64, 80, 100, 120] {
        assert!(unicode_width::UnicodeWidthStr::width(at(cols).as_str()) < usize::from(cols));
    }
}

// ------------------------------------------------------------ server down

#[test]
fn server_down_keeps_the_last_readings_dimmed_and_says_so() {
    let mut state = normal_state(false);
    state.read_at_ms = Some(NOW_MS - 4_000);
    state.mark_disconnected(NOW_MS);
    let out = render_text(&state, 80, 15);
    let status = out.lines().next().unwrap();
    has(status, "tug ○ server not responding · retrying");
    ends(status, "last reading 09:29:56 UTC");
    line_has(&out, "● work", "42%");
    assert!(out.contains("✗ lost the server · retrying"));
    assert_eq!(out.lines().last().unwrap(), " ? keys   q quit");
    assert_eq!(fg_of(&state, 80, 15, "● work", "●"), Color::DarkGray);
    assert_eq!(fg_of(&state, 80, 15, "● work", "42%"), Color::DarkGray);
    assert!(
        press_all(
            &mut state,
            &[KeyCode::Char('d'), KeyCode::Enter, KeyCode::Char('g')]
        )
        .is_empty()
    );
    assert_eq!(state.mode, Mode::Dashboard);
}

#[test]
fn disconnect_and_reconnect_log_once_per_transition_and_flip_the_status_line() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    state.mark_disconnected(NOW_MS);
    state.mark_disconnected(NOW_MS + 1_000);
    assert!(!state.connected && state.activity.entries.len() == 1);
    assert!(render_text(&state, 90, 16).contains("○ server not responding"));

    state.mark_reconnected(NOW_MS + 2_000);
    state.mark_reconnected(NOW_MS + 3_000);
    assert!(state.connected && state.activity.entries.len() == 2);
    let up = render_text(&state, 90, 16);
    assert!(up.contains("tug ● 127.0.0.1:3457") && up.contains("● server is back"));
}

// ------------------------------------------------------------ no color

#[test]
fn no_color_styles_nothing_and_every_state_reads_from_text() {
    let state = trouble_state(true);
    let out = render_text(&state, 80, 27);
    for want in [
        "● work",
        "⊘ spare",
        "◷ backup",
        "✗ night",
        "– team-two",
        "▽ codex-main",
        "sign-in rejected · fix: tug login night",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
    // Full windows carry ⊘ in their lead slot; the cursor is a glyph.
    line_has(&out, "● work", "⊘━━━━━━━  99%");
    assert!(line_with(&out, "✗ night").starts_with('▌'));
    let terminal = terminal(&state, 80, 27);
    for cell in terminal.backend().buffer().content() {
        assert_eq!(
            (cell.fg, cell.bg, cell.modifier),
            (Color::Reset, Color::Reset, Modifier::empty())
        );
    }
    let narrow = render_text(&state, 50, 30);
    assert!(
        line_with(&narrow, "● work").contains("▲ 91%"),
        "ahead shows ▲ without color"
    );
}

#[test]
fn hostile_unicode_and_no_color_render_clean_unstyled_cells() {
    let mut acct = sample_account(1, "東京\x1b[2J\x07evil", Provider::Anthropic, true);
    acct.cannot_serve = Some(CannotServe::Quota);
    let mut state = State::new(None, true);
    state.apply_snapshot(sample_snapshot(vec![acct], Vec::new()));

    let out = render_text(&state, 90, 16);
    assert!(out.contains("東京") && !out.contains('\x1b') && !out.contains('\x07'));
    assert!(line_with(&render_text(&state, 120, 16), "東京").contains("full"));

    let terminal = terminal(&state, 90, 16);
    for cell in terminal.backend().buffer().content() {
        assert_eq!(
            (cell.fg, cell.bg, cell.modifier),
            (Color::Reset, Color::Reset, Modifier::empty())
        );
    }
}

// ------------------------------------------------------------ screens

#[test]
fn settings_toggles_and_threshold_prompt_emit_expected_effects() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('R')), NOW_MS),
        vec![Effect::ReloadConfig]
    );
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('d')), NOW_MS),
        vec![Effect::SetAccountDisabled {
            account: 1,
            disabled: true,
        }]
    );

    handle_key(&mut state, key(KeyCode::Char('g')), NOW_MS);
    let screen = render_text(&state, 90, 24);
    has(&screen, "Account sort");
    for gone in [
        "Quota bar",
        "Standing route",
        "Blocked model",
        "Reorder",
        "Remove",
    ] {
        lacks(&screen, gone);
    }
    assert_eq!(
        press_all(&mut state, &[KeyCode::Down, KeyCode::Enter]),
        vec![Effect::PatchSettings(vec![SettingsEdit::AccountSort {
            sort: tug_tui::state::next_account_sort(AccountSort::Arranged),
        }])]
    );

    press_all(&mut state, &[KeyCode::Up, KeyCode::Enter]);
    handle_paste(&mut state, "150");
    assert!(handle_key(&mut state, key(KeyCode::Enter), NOW_MS).is_empty());
    assert!(matches!(state.mode, Mode::Prompt(ref p) if p.error.is_some()));
    press_all(&mut state, &[KeyCode::Esc, KeyCode::Enter]);
    handle_paste(&mut state, "92");
    assert_eq!(
        handle_key(&mut state, key(KeyCode::Enter), NOW_MS),
        vec![Effect::PatchSettings(vec![SettingsEdit::SwitchThreshold {
            ratio: 0.92,
        }])]
    );
}

#[test]
fn add_account_menu_and_ctrl_c_quit_work() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));
    handle_key(&mut state, key(KeyCode::Char('g')), NOW_MS);
    let settings_view = render_text(&state, 90, 20);
    assert!(settings_view.contains("Upstream proxy"), "{settings_view}");
    assert!(settings_view.contains("No proxy bypass"), "{settings_view}");
    assert!(
        settings_view.contains("sx.org residential proxy"),
        "{settings_view}"
    );
    press_all(&mut state, &[KeyCode::Down; 13]);
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    assert!(render_text(&state, 90, 16).contains("Codex  — import stored login"));
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    assert_eq!(state.mode, Mode::Dashboard);
    handle_key(&mut state, key(KeyCode::Char('a')), NOW_MS);
    assert_eq!(
        press_all(&mut state, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter]),
        vec![Effect::ImportCodexStoredLogin]
    );
    assert_eq!(
        handle_key(&mut state, ctrl('c'), NOW_MS),
        vec![Effect::Quit]
    );
}

#[test]
fn help_lists_the_keys_of_the_pane_in_focus() {
    let mut state = with_rules(normal_state(false));
    handle_key(&mut state, key(KeyCode::Char('?')), NOW_MS);
    let pool = render_text(&state, 100, 30);
    has(&pool, "Keys · pool");
    has(&pool, "cordon the account");
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    press_all(&mut state, &[KeyCode::Char('3'), KeyCode::Char('?')]);
    let rules = render_text(&state, 100, 30);
    has(&rules, "Keys · rules");
    has(&rules, "block a model");
}

// ------------------------------------------------------------ reorder, sort

#[test]
fn reorder_stays_within_provider_debounces_400ms_and_chunks_at_most_8() {
    let mut accounts: Vec<_> = (1..=9_u64)
        .map(|i| sample_account(i, &format!("c{i}"), Provider::Anthropic, i == 1))
        .collect();
    accounts.push(sample_account(10, "x1", Provider::Codex, true));

    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(accounts, Vec::new()));

    press_all(&mut state, &[KeyCode::Down; 8]);
    press_all(&mut state, &[KeyCode::Char(' ')]);
    assert!(state.grabbed);
    assert!(
        render_text(&state, 120, 30)
            .lines()
            .last()
            .unwrap()
            .starts_with(" ↑↓ move   space drop")
    );
    assert!(line_with(&render_text(&state, 120, 30), " c9 ").starts_with('↕'));
    handle_key(&mut state, key(KeyCode::Down), NOW_MS);
    assert!(
        !state.has_pending_reorder(),
        "c9 cannot move into the Codex group"
    );

    handle_key(&mut state, key(KeyCode::Up), NOW_MS);
    assert!(state.has_pending_reorder());
    assert!(state.take_reorder_batches(NOW_MS + 399, false).is_empty());
    let batches = state.take_reorder_batches(NOW_MS + 400, false);
    assert_eq!(
        (batches.len(), batches[0].len(), batches[1].len()),
        (2, 8, 1)
    );
    assert!(!state.has_pending_reorder());
    handle_key(&mut state, key(KeyCode::Char(' ')), NOW_MS);
    assert!(!state.grabbed);
}

#[test]
fn account_sort_orders_by_soonest_reset_and_sonnet_falls_back_to_weekly() {
    let mut snap = sample_snapshot(
        vec![
            sample_account(1, "late", Provider::Anthropic, true),
            sample_account(2, "soon", Provider::Anthropic, false),
        ],
        Vec::new(),
    );
    snap.accounts[0].quota.weekly.resets_at = Some(ts(NOW_MS + 5 * DAY));
    snap.accounts[1].quota.weekly.resets_at = Some(ts(NOW_MS + DAY));
    snap.settings.display.as_mut().unwrap().account_sort = AccountSort::WeeklyReset;
    let mut late = weight(1, "late", 20);
    late.buckets.sonnet = Some(Bucket {
        used: 0.2,
        remaining: 0.8,
        resets_at: Some(ts(NOW_MS + HOUR)),
        seen_at: Some(ts(NOW_MS)),
        source: BucketSource::Own,
    });
    snap.quota.accounts = vec![late];
    let mut sorted = State::new(None, false);
    sorted.apply_snapshot(snap);
    assert_eq!(sorted.display_order(false, NOW_MS), vec![1, 0]);
    let out = render_text(&sorted, 120, 20);
    assert!(
        line_with(&out, "Claude  2 accounts").contains("sonnet"),
        "{out}"
    );
    assert!(
        out.find(" soon ").unwrap() < out.find(" late ").unwrap(),
        "{out}"
    );
    sorted
        .settings
        .as_mut()
        .unwrap()
        .display
        .as_mut()
        .unwrap()
        .account_sort = AccountSort::SonnetReset;
    assert_eq!(sorted.display_order(false, NOW_MS), vec![0, 1]);
}

// ------------------------------------------------------------ activity

#[test]
fn activity_feed_pairs_flights_deduplicates_events_and_shows_cache_and_errors() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    let stale = Event {
        id: "run1:10".into(),
        at: ts(NOW_MS),
        kind: EventKind::Reloaded,
    };
    assert!(state.apply_event(&stale, NOW_MS).skipped);
    assert!(state.activity.entries.is_empty());

    let started = Event {
        id: "run1:11".into(),
        at: ts(NOW_MS - 1_200),
        kind: EventKind::RequestStarted {
            flight_id: 99,
            provider: Provider::Anthropic,
            account: 1,
            session: Some("sess-abc12345".into()),
            model: Some("opus-5".into()),
            effort: Some("high".into()),
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: true,
        },
    };
    state.apply_event(&started, NOW_MS);
    let mid = render_text(&state, 120, 18);
    let row = line_with(&mid, "opus-5 high");
    assert!(
        row.contains("sess-a") && row.contains("▸ work") && row.contains("1.2s"),
        "{row}"
    );

    let finished = Event {
        id: "run1:12".into(),
        at: ts(NOW_MS),
        kind: EventKind::RequestFinished {
            flight_id: 99,
            provider: Provider::Anthropic,
            account: Some(1),
            session: Some("sess-abc12345".into()),
            model: Some("opus-5".into()),
            effort: Some("high".into()),
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: true,
            status: 529,
            error_type: Some("overloaded_error".into()),
            tokens: Tokens {
                input: 1_000,
                output: 200,
                cache_read: 1_000,
                cache_creation: 8_000,
            },
            duration_ms: 1_250,
        },
    };
    state.apply_event(&finished, NOW_MS);
    assert!(state.activity.active.is_empty());
    let done = render_text(&state, 132, 18);
    let row = line_with(&done, "opus-5 high");
    assert!(
        row.contains("529") && row.contains("1.2s") && row.contains("overloaded_error"),
        "{row}"
    );

    let ok = Event {
        id: "run1:13".into(),
        at: ts(NOW_MS),
        kind: EventKind::RequestFinished {
            flight_id: 100,
            provider: Provider::Anthropic,
            account: Some(1),
            session: None,
            model: None,
            effort: None,
            method: Some("GET".into()),
            path: Some("/v1/models".into()),
            pinned: false,
            status: 200,
            error_type: None,
            tokens: Tokens {
                input: 1_000,
                output: 200,
                cache_read: 1_000,
                cache_creation: 8_000,
            },
            duration_ms: 90,
        },
    };
    state.apply_event(&ok, NOW_MS);
    let both = render_text(&state, 132, 18);
    let row = line_with(&both, "GET /v1/models");
    has(row, "200");
    has(row, "10%");
    assert_eq!(
        fg_of(&state, 132, 18, "GET /v1/models", "10%"),
        Color::Yellow
    );
}

// ------------------------------------------------------------ long names

#[test]
fn long_names_keep_every_bar_in_its_column_and_cut_names_with_an_ellipsis() {
    let normal = long_names(normal_state(false));
    let wide = render_text(&normal, 120, 31);
    let cols = bar_columns(&wide);
    assert!(
        cols.len() >= 6 && cols.windows(2).all(|w| w[0] == w[1]),
        "{cols:?}\n{wide}"
    );
    line_has(&wide, "● primary-work", "━━━━━─┬─────  42%  2h14m");
    let medium = render_text(&normal, 80, 24);
    let cols = bar_columns(&medium);
    assert!(cols.windows(2).all(|w| w[0] == w[1]), "{cols:?}\n{medium}");
    has(&medium, "…");
    line_has(&medium, "● primary-work", "━━━┬──  42% 2h14m");
    let narrow = render_text(&normal, 50, 30);
    line_has(&narrow, "● primary-work", "42% ▲ 61%   18%");
}

/// The eight scenarios of the design, with names of the design's length.
/// `TUG_TUI_SHOW=1` prints them.
#[test]
fn design_scenarios_render_at_their_sizes() {
    let normal = long_names(normal_state(false));
    has(
        &render_text(&normal, 120, 31),
        "Example Org · Team · priority 0",
    );
    has(&render_text(&normal, 80, 24), "─ Activity ─");
    has(&render_text(&normal, 50, 30), "  5h ");

    let mut send = long_names(normal_state(false));
    press_all(
        &mut send,
        &[
            KeyCode::Char('2'),
            KeyCode::Esc,
            KeyCode::Down,
            KeyCode::Enter,
        ],
    );
    has(
        &render_text(&send, 120, 24),
        "Send traffic to spare-max-account-fieldnotes",
    );

    let trouble = long_names(trouble_state(false));
    has(
        &render_text(&trouble, 120, 33),
        "sign-in rejected · fix: tug login night-shift-team-account",
    );

    let mut rules = long_names(with_rules(normal_state(false)));
    press_all(&mut rules, &[KeyCode::Char('3'), KeyCode::Down]);
    has(&render_text(&rules, 120, 25), "─ rule cheap ─");

    let mut down = long_names(normal_state(false));
    down.read_at_ms = Some(NOW_MS - 4_000);
    down.mark_disconnected(NOW_MS);
    has(&render_text(&down, 80, 15), "server not responding");

    let nc = long_names(trouble_state(true));
    has(&render_text(&nc, 80, 27), "✗ night-shift-team-account");
}

// ------------------------------------------------------------ sheet room

#[test]
fn a_sheet_or_question_stays_on_screen_when_the_terminal_is_short() {
    let mut state = normal_state(false);
    press_all(&mut state, &[KeyCode::Down, KeyCode::Char('x')]);
    for (w, h) in [(80, 15), (50, 12)] {
        let out = render_text(&state, w, h);
        has(&out, "Remove spare?");
        has(&out, "esc keeps it");
    }
    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    for (w, h) in [(80, 15), (50, 12)] {
        let out = render_text(&state, w, h);
        has(&out, "Send traffic to spare");
        has(&out, "▸ all Claude traffic");
    }
}

#[test]
fn a_long_sheet_scrolls_to_keep_the_highlighted_choice() {
    let mut state = normal_state(false);
    let members = [(1, "work", true), (2, "spare", true)];
    for name in ["alpha", "beta", "gamma", "delta", "epsilon"] {
        state.routes.push(route(
            name,
            &["*x*"],
            (1, "work"),
            RuleColor::Green,
            &members,
        ));
    }
    press_all(&mut state, &[KeyCode::Down, KeyCode::Enter]);
    press_all(&mut state, &[KeyCode::Down; 7]);
    let out = render_text(&state, 80, 18);
    has(&out, "▸ epsilon only");
    has(&out, "─ Activity ─");
}

#[test]
fn losing_the_server_closes_a_sheet_so_enter_cannot_apply_it() {
    let mut state = normal_state(false);
    press_all(&mut state, &[KeyCode::Down, KeyCode::Enter]);
    state.mark_disconnected(NOW_MS);
    assert_eq!(state.mode, Mode::Dashboard);
    assert!(handle_key(&mut state, key(KeyCode::Enter), NOW_MS).is_empty());
}

#[test]
fn cordon_does_nothing_on_a_row_in_error_or_off() {
    let mut state = trouble_state(false);
    for id in [4, 5] {
        state.selected_account = Some(id);
        assert!(handle_key(&mut state, key(KeyCode::Char('c')), NOW_MS).is_empty());
    }
}

#[test]
fn four_windows_on_a_medium_terminal_fall_to_numbers_and_the_detail_pane_draws_the_bars() {
    let mut state = normal_state(false);
    let mut quota = state.quota.clone().unwrap();
    let mut own = weight(1, "work", 1);
    own.buckets.sonnet = Some(Bucket {
        used: 0.3,
        remaining: 0.7,
        resets_at: Some(ts(NOW_MS + 2 * DAY)),
        seen_at: Some(ts(NOW_MS)),
        source: BucketSource::Own,
    });
    quota.accounts[0] = own;
    state.quota = Some(quota);
    let out = render_text(&state, 80, 30);
    // The narrow cell is five columns: the label is cut.
    line_has(&out, "Claude  5", "sonn…");
    let work = line_with(&out, "● work");
    has(work, "30%");
    lacks(work, "━");
    has(&out, "  sonnet  ");
}

#[test]
fn fable_column_stays_visible_when_all_fable_readings_are_cleared_and_omits_weekly_fallback_total()
{
    let mut a1 = sample_account(1, "work", Provider::Anthropic, true);
    a1.quota.weekly = window(Some(0.91), Some(DAY + 4 * HOUR));
    a1.quota.fable = QuotaWindow::default();
    let mut a2 = sample_account(2, "spare", Provider::Anthropic, false);
    a2.quota.weekly = window(Some(0.85), Some(DAY + 7 * HOUR));
    a2.quota.fable = QuotaWindow::default();

    let mut snap = sample_snapshot(vec![a1, a2], Vec::new());
    // `/v1/quota` falls back `pool.fable` to the shared weekly total when no
    // account holds an own Fable reading; the TUI must not show that fallback
    // as a Fable pool total.
    snap.quota.pool = PoolQuota {
        five_hour: Some(pool_bucket(0.05)),
        weekly: Some(pool_bucket(0.88)),
        sonnet: Some(pool_bucket(0.88)),
        fable: Some(pool_bucket(0.88)),
    };

    let mut state = State::new(None, false);
    state.apply_snapshot(snap);
    let out = render_text(&state, 120, 20);
    let head = line_with(&out, "Claude  2 accounts");
    has(head, "5h · pool 5%");
    has(head, "week · pool 88%");
    has(head, "fable");
    lacks(head, "fable · pool");
    line_has(&out, "● work", "    –");
    line_has(&out, "  spare", "    –");

    // Once at least one account holds an own Fable reading (even 100% spent),
    // the Fable pool total renders again.
    state.accounts[0].quota.fable = window(Some(1.0), Some(DAY + 4 * HOUR));
    let with_spent = render_text(&state, 120, 20);
    let head = line_with(&with_spent, "Claude  2 accounts");
    has(head, "fable · pool 88%");
    line_has(&with_spent, "● work", "100%");

    // A pure API-key Anthropic pool has no Fable subscription bucket.
    let mut api = sample_account(3, "api-1", Provider::Anthropic, true);
    api.auth_kind = tug_protocol::AuthKind::ApiKey;
    api.quota.five_hour = QuotaWindow::default();
    api.quota.weekly = QuotaWindow::default();
    api.quota.fable = QuotaWindow::default();
    api.quota.five_hour_stated = Some(false);
    api.quota.weekly_stated = Some(false);
    let mut api_state = State::new(None, false);
    api_state.apply_snapshot(sample_snapshot(vec![api], Vec::new()));
    let api_out = render_text(&api_state, 120, 20);
    lacks(line_with(&api_out, "Claude  1 account"), "fable");
}

#[test]
fn snapshot_refresh_does_not_skip_queued_request_finished_or_leave_stuck_spinners() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    let started = Event {
        id: "run1:11".into(),
        at: ts(NOW_MS - 5_000),
        kind: EventKind::RequestStarted {
            flight_id: 77,
            provider: Provider::Anthropic,
            account: 1,
            session: Some("sess-fable-1".into()),
            model: Some("claude-fable-5-2".into()),
            effort: Some("xhigh".into()),
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: false,
        },
    };
    let start_out = state.apply_event(&started, NOW_MS);
    assert!(!start_out.skipped);
    assert!(state.activity.active.contains_key(&77));

    // A refresh-triggering event arrives right before `RequestFinished` in the
    // same server burst; `fetch_snapshot` reads `last_event = run1:14`, past
    // the queued `run1:13` (`RequestFinished`).
    let routed = Event {
        id: "run1:12".into(),
        at: ts(NOW_MS),
        kind: EventKind::RoutedWithoutAdvisor {
            model: "claude-fable-5-2".into(),
            served: false,
        },
    };
    let routed_out = state.apply_event(&routed, NOW_MS);
    assert!(!routed_out.skipped && routed_out.needs_refresh);

    let mut refreshed = sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    );
    refreshed.last_event = "run1:14".into();
    refreshed.server.last_event = "run1:14".into();
    refreshed.server.counts.requests_in_flight = 0;
    state.apply_snapshot(refreshed);
    // Still waiting for the queued `run1:13` event before pruning.
    assert!(state.activity.active.contains_key(&77));

    let finished = Event {
        id: "run1:13".into(),
        at: ts(NOW_MS),
        kind: EventKind::RequestFinished {
            flight_id: 77,
            provider: Provider::Anthropic,
            account: None,
            session: Some("sess-fable-1".into()),
            model: Some("claude-fable-5-2".into()),
            effort: Some("xhigh".into()),
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: false,
            status: 429,
            error_type: Some("pool_exhausted".into()),
            tokens: Tokens::default(),
            duration_ms: 5_000,
        },
    };
    let finish_out = state.apply_event(&finished, NOW_MS);
    assert!(
        !finish_out.skipped,
        "queued RequestFinished must not be skipped"
    );
    assert!(
        state.activity.active.is_empty(),
        "completed flight must leave active map"
    );
    assert!(matches!(
        state.activity.entries.front().map(|e| &e.kind),
        Some(Kind::Request(row)) if row.status == 429
    ));
}

#[test]
fn snapshot_from_new_server_run_clears_active_flights_and_resets_cursor() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    let started = Event {
        id: "run1:11".into(),
        at: ts(NOW_MS),
        kind: EventKind::RequestStarted {
            flight_id: 78,
            provider: Provider::Anthropic,
            account: 1,
            session: None,
            model: Some("claude-opus-5-5".into()),
            effort: None,
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: false,
        },
    };
    state.apply_event(&started, NOW_MS);
    assert!(state.activity.active.contains_key(&78));

    let mut restarted = sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    );
    restarted.last_event = "run2:3".into();
    restarted.server.last_event = "run2:3".into();
    state.apply_snapshot(restarted);
    assert!(state.activity.active.is_empty());

    let old_run2 = Event {
        id: "run2:3".into(),
        at: ts(NOW_MS),
        kind: EventKind::Reloaded,
    };
    assert!(state.apply_event(&old_run2, NOW_MS).skipped);
}

#[test]
fn server_zero_in_flight_prunes_orphaned_flight_once_stream_catches_up() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    ));

    let started = Event {
        id: "run1:11".into(),
        at: ts(NOW_MS - 1_000),
        kind: EventKind::RequestStarted {
            flight_id: 42,
            provider: Provider::Anthropic,
            account: 1,
            session: None,
            model: Some("claude-opus-5-5".into()),
            effort: None,
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: false,
        },
    };
    state.apply_event(&started, NOW_MS);
    assert!(state.activity.active.contains_key(&42));

    // Server reports 0 in flight as of seq 12, while the client has only seen
    // seq 11 so far: keep the flight until seq 12 is consumed.
    let mut zero_snap = sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    );
    zero_snap.last_event = "run1:12".into();
    zero_snap.server.last_event = "run1:12".into();
    zero_snap.server.counts.requests_in_flight = 0;
    state.apply_snapshot(zero_snap);
    assert!(state.activity.active.contains_key(&42));

    // Seq 12 arrives without RequestFinished for flight 42: now cursor >= 12,
    // so the orphaned flight is pruned.
    let other = Event {
        id: "run1:12".into(),
        at: ts(NOW_MS),
        kind: EventKind::Reloaded,
    };
    state.apply_event(&other, NOW_MS);
    assert!(state.activity.active.is_empty());

    // If a flight was started at seq 13 and the server already reports 0 in
    // flight at seq 13 (cursor == 13), pruning happens immediately on snapshot.
    let started2 = Event {
        id: "run1:13".into(),
        at: ts(NOW_MS),
        kind: EventKind::RequestStarted {
            flight_id: 43,
            provider: Provider::Anthropic,
            account: 1,
            session: None,
            model: Some("claude-opus-5-5".into()),
            effort: None,
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            pinned: false,
        },
    };
    state.apply_event(&started2, NOW_MS);
    assert!(state.activity.active.contains_key(&43));
    let mut zero_at_13 = sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    );
    zero_at_13.last_event = "run1:13".into();
    zero_at_13.server.last_event = "run1:13".into();
    zero_at_13.server.counts.requests_in_flight = 0;
    state.apply_snapshot(zero_at_13);
    assert!(state.activity.active.is_empty());
}

#[test]
fn draining_state_shows_badge_and_banner_and_clears_when_undrained() {
    let mut snap = sample_snapshot(
        vec![sample_account(1, "work", Provider::Anthropic, true)],
        Vec::new(),
    );
    let mut state = State::new(None, false);
    state.apply_snapshot(snap.clone());
    let normal = render_text(&state, 100, 24);
    lacks(&normal, "DRAINING");
    lacks(&normal, "draining ·");

    snap.server.drain = tug_protocol::DrainStatus {
        draining: true,
        since: Some(ts(NOW_MS - 15_000)),
        in_flight: 2,
    };
    state.apply_snapshot(snap.clone());
    let draining = render_text(&state, 100, 24);
    line_has(&draining, "tug ●", "DRAINING");
    has(
        &draining,
        "draining · 2 requests in flight · new requests get 503",
    );

    snap.server.drain = tug_protocol::DrainStatus::default();
    state.apply_snapshot(snap);
    let cleared = render_text(&state, 100, 24);
    lacks(&cleared, "DRAINING");
    lacks(&cleared, "draining ·");
}

#[test]
fn credit_tags_and_custom_upstream_rows_render_and_sort_local_last() {
    use tug_protocol::{AccountCredit, BackendQuota, CreditError, CreditIncomplete, CreditSource};
    use tug_tui::pool::credit_tag;

    let base_credit = AccountCredit {
        source: CreditSource::Admin,
        estimate: false,
        upper_bound: false,
        currency: "USD".into(),
        exponent: 2,
        amount_minor: Some(20_000),
        spent_minor: Some(2_345),
        remaining_minor: Some(17_655),
        exceeded_minor: Some(0),
        used_fraction: Some(0.11725),
        workspace_id: None,
        cycle_start: ts(NOW_MS - 10 * DAY),
        cycle_end: ts(NOW_MS + 20 * DAY),
        as_of: Some(ts(NOW_MS - 60_000)),
        tracked_since: None,
        last_reply_at: None,
        replies: None,
        next_refresh_at: None,
        incomplete: None,
        error: None,
    };
    assert_eq!(credit_tag(&base_credit), "$176.55 left");
    let mut local_inc = base_credit.clone();
    local_inc.source = CreditSource::Local;
    local_inc.incomplete = Some(CreditIncomplete {
        replies: 1,
        models: Vec::new(),
    });
    assert_eq!(credit_tag(&local_inc), "~$176.55 left?");
    let mut over = base_credit.clone();
    over.remaining_minor = Some(0);
    over.exceeded_minor = Some(1_234_567);
    assert_eq!(credit_tag(&over), "$12,345.67 over");
    let mut unread_cred = base_credit.clone();
    unread_cred.remaining_minor = None;
    unread_cred.error = Some(CreditError {
        kind: "credential".into(),
        status: Some(401),
        message: "bad key".into(),
        at: ts(NOW_MS),
    });
    assert_eq!(credit_tag(&unread_cred), "admin key rejected");

    // Hostile ANSI in currency/error is stripped.
    let mut hostile = base_credit.clone();
    hostile.currency = "\x1b]0;owned\x07EUR".into();
    assert!(!credit_tag(&hostile).contains('\x1b'));

    // Local-upstream account sorts after cloud accounts even with earlier index.
    let mut local_acct = sample_account(1, "local-llm", Provider::Anthropic, false);
    local_acct.auth_kind = tug_protocol::AuthKind::ApiKey;
    local_acct.quota = Quota::default();
    local_acct.upstream = Some("http://127.0.0.1:11434".into());
    local_acct.is_local_upstream = true;

    let mut credit_acct = sample_account(2, "prepaid-api", Provider::Anthropic, true);
    credit_acct.auth_kind = tug_protocol::AuthKind::ApiKey;
    credit_acct.quota = Quota::default();
    credit_acct.credit = Some(base_credit);

    let mut gw_acct = sample_account(3, "gateway-api", Provider::Anthropic, false);
    gw_acct.auth_kind = tug_protocol::AuthKind::ApiKey;
    gw_acct.quota = Quota::default();
    gw_acct.upstream = Some("https://gateway.example/anthropic".into());
    gw_acct.backend_quota = Some(BackendQuota {
        label: "Balance".into(),
        text: "$42.50 USD".into(),
        utilization: None,
        windows: None,
        at: ts(NOW_MS - 60_000),
    });

    let snap = sample_snapshot(vec![local_acct, credit_acct, gw_acct], Vec::new());
    let mut state = State::new(None, false);
    state.apply_snapshot(snap);
    let order = state.display_order(false, NOW_MS);
    assert_eq!(
        order
            .iter()
            .map(|&i| state.accounts[i].name.as_str())
            .collect::<Vec<_>>(),
        vec!["prepaid-api", "gateway-api", "local-llm"]
    );

    let wide = render_text(&state, 130, 24);
    let prepaid = line_with(&wide, "prepaid-api");
    has(prepaid, "API       credit ━━");
    has(prepaid, " 12%  20d    $176.55 left");
    has(&wide, "Balance $42.50 USD");
    has(&wide, "Local");

    // On the narrow tier the money stays and the bar goes.
    let narrow = render_text(&state, 60, 24);
    has(&narrow, "$176.55 left");
    lacks(&narrow, "credit ");
}

#[test]
fn relogin_key_refuses_long_lived_and_import_from_and_sign_in_copies_url() {
    let mut regular = sample_account(1, "work", Provider::Anthropic, true);
    regular.login = Some(Login {
        expires_at: ts(NOW_MS + 8 * HOUR),
        refresh_expires_at: None,
        renewed_at: None,
        renewable: true,
        long_lived: false,
        held_until: None,
        unsaved: false,
    });

    let mut long_lived = sample_account(2, "ll-acct", Provider::Anthropic, false);
    long_lived.priority = 1;
    long_lived.login = Some(Login {
        expires_at: ts(NOW_MS + 300 * DAY),
        refresh_expires_at: None,
        renewed_at: None,
        renewable: false,
        long_lived: true,
        held_until: None,
        unsaved: false,
    });

    let mut imported = sample_account(3, "synced", Provider::Anthropic, false);
    imported.priority = 2;
    imported.import_from = Some("~/.claude/.credentials.json".into());

    let snap = sample_snapshot(vec![regular, long_lived, imported], Vec::new());
    let mut state = State::new(None, false);
    state.apply_snapshot(snap);

    // Regular OAuth account allows `l`.
    let effects = handle_key(&mut state, KeyEvent::from(KeyCode::Char('l')), NOW_MS);
    assert_eq!(
        effects,
        vec![Effect::StartBrowserSignIn(Provider::Anthropic)]
    );

    // Move to long-lived account: `l` is refused and detail shows long-lived.
    handle_key(&mut state, KeyEvent::from(KeyCode::Down), NOW_MS);
    let detail = render_text(&state, 130, 24);
    has(&detail, "long-lived · expires in 300 days");
    let effects = handle_key(&mut state, KeyEvent::from(KeyCode::Char('l')), NOW_MS);
    assert!(effects.is_empty());
    assert!(state.activity.entries.iter().any(|e| matches!(
        &e.kind,
        tug_tui::activity::Kind::Notice { message, .. }
            if message.contains("tug login --long-lived --name \"ll-acct\"")
    )));

    // Move to import_from account: `l` is refused and detail shows import path.
    handle_key(&mut state, KeyEvent::from(KeyCode::Down), NOW_MS);
    let detail = render_text(&state, 130, 24);
    has(&detail, "import   ~/.claude/.credentials.json");
    let effects = handle_key(&mut state, KeyEvent::from(KeyCode::Char('l')), NOW_MS);
    assert!(effects.is_empty());
    assert!(state.activity.entries.iter().any(|e| matches!(
        &e.kind,
        tug_tui::activity::Kind::Notice { message, .. }
            if message.contains("syncs its login from ~/.claude/.credentials.json")
    )));

    // SignIn mode: `c` on empty input copies URL; `c` on non-empty input types.
    state.mode = Mode::SignIn(tug_tui::state::SignInUi {
        sign_in_id: 42,
        provider: Provider::Codex,
        url: "https://auth.example.test/oauth".to_owned(),
        input: String::new(),
        notice: None,
    });
    let screen = render_text(&state, 100, 20);
    has(&screen, "ssh -L 1455:localhost:1455");
    has(&screen, "c copy URL");
    let effects = handle_key(&mut state, KeyEvent::from(KeyCode::Char('c')), NOW_MS);
    assert_eq!(
        effects,
        vec![Effect::CopySignInUrl(
            "https://auth.example.test/oauth".to_owned()
        )]
    );
    handle_key(&mut state, KeyEvent::from(KeyCode::Char('x')), NOW_MS);
    let effects = handle_key(&mut state, KeyEvent::from(KeyCode::Char('c')), NOW_MS);
    assert!(effects.is_empty());
    if let Mode::SignIn(ui) = &state.mode {
        assert_eq!(ui.input, "xc");
    } else {
        panic!("expected SignIn mode");
    }
}

#[test]
fn payg_api_key_shows_cycle_spend_and_org_uuid_fallback() {
    use tug_protocol::{AccountCredit, AuthKind, CreditSource};

    let mut payg = sample_account(1, "payg-api", Provider::Anthropic, true);
    payg.auth_kind = AuthKind::ApiKey;
    payg.plan = Plan::default();
    payg.quota = Quota::default();
    payg.identity = Some(Identity {
        org_uuid: Some("org-uuid-fable".into()),
        ..Identity::default()
    });
    payg.credit = Some(AccountCredit {
        source: CreditSource::Admin,
        estimate: false,
        upper_bound: false,
        currency: "USD".into(),
        exponent: 2,
        amount_minor: None,
        spent_minor: Some(1_420),
        remaining_minor: None,
        exceeded_minor: None,
        used_fraction: None,
        workspace_id: Some("wrkspc_payg".into()),
        cycle_start: ts(NOW_MS - 3 * DAY),
        cycle_end: ts(NOW_MS + 28 * DAY),
        as_of: Some(ts(NOW_MS - 60_000)),
        tracked_since: None,
        last_reply_at: None,
        replies: None,
        next_refresh_at: None,
        incomplete: None,
        error: None,
    });

    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(vec![payg], Vec::new()));
    let screen = render_text(&state, 130, 30);

    line_has(&screen, "payg-api", "API       $14.20 since Nov 25");
    has(&screen, "org-uuid-fable");
    has(&screen, "spend    $14.20 since Nov 25 · ws wrkspc_payg");
}

// ------------------------------------------------------------ metered

/// A pool whose subscriptions have used up Fable, with an API key that only
/// gets Fable requests behind them, and a Codex account.
fn metered_snapshot() -> Snapshot {
    use tug_protocol::{ApiQuota, AuthKind, UsageTotals};

    let mut studio = claude(
        1,
        "studio",
        false,
        [
            (Some(0.0), None),
            (Some(0.99), Some(3 * HOUR + 29 * MIN)),
            (Some(1.0), Some(3 * HOUR + 29 * MIN)),
        ],
    );
    studio.cannot_serve = Some(CannotServe::Quota);
    let work = claude(
        2,
        "work",
        true,
        [
            (Some(0.01), Some(2 * HOUR + 9 * MIN)),
            (Some(0.86), Some(6 * HOUR + 29 * MIN)),
            (Some(1.0), Some(6 * HOUR + 29 * MIN)),
        ],
    );
    let spare = claude(
        3,
        "spare",
        false,
        [
            (Some(0.0), None),
            (Some(0.52), Some(3 * DAY + 17 * HOUR)),
            (Some(1.0), Some(3 * DAY + 17 * HOUR)),
        ],
    );
    let mut key = sample_account(4, "fable-key", Provider::Anthropic, false);
    key.auth_kind = AuthKind::ApiKey;
    key.priority = 100;
    key.plan = Plan::default();
    key.allowed_models = vec!["*fable*".into()];
    key.quota = Quota {
        api: Some(ApiQuota {
            tokens_limit: Some(96_000),
            tokens_remaining: Some(96_000),
            requests_limit: Some(1_000),
            requests_remaining: Some(1_000),
            resets_at: None,
            requests_resets_at: None,
            input_tokens_limit: Some(80_000),
            input_tokens_remaining: Some(45_000),
            input_tokens_resets_at: Some(ts(NOW_MS + 25_000)),
            output_tokens_limit: Some(16_000),
            output_tokens_remaining: Some(16_000),
            output_tokens_resets_at: None,
        }),
        ..Quota::default()
    };
    key.identity = Some(Identity {
        org_name: Some("Example Org".into()),
        workspace_id: Some("wrkspc_example".into()),
        ..Identity::default()
    });
    // Epoch-0 login object (how API keys are stored) must never render "expired · no renewal".
    key.login = Some(tug_protocol::Login {
        expires_at: ts(0),
        refresh_expires_at: None,
        renewed_at: None,
        renewable: false,
        long_lived: false,
        held_until: None,
        unsaved: false,
    });
    let assistant = codex(
        5,
        "assistant",
        true,
        "pro",
        None,
        (0.04, 6 * DAY + 19 * HOUR),
    );

    let members = [
        (1, "studio", false),
        (2, "work", false),
        (3, "spare", false),
        (4, "fable-key", true),
    ];
    let fable = route(
        "fable",
        &["*fable*"],
        (4, "fable-key"),
        RuleColor::Blue,
        &members,
    );
    let mut snap = sample_snapshot(vec![studio, work, spare, key, assistant], vec![fable]);
    snap.account_usage.insert(
        1,
        UsageTotals {
            requests: 640,
            tokens: 33_900_000,
            input: 3_000_000,
            output: 900_000,
            cache_read: 28_000_000,
            cache_creation: 2_000_000,
            cost_micro: 22_270_000,
            unpriced_requests: 0,
        },
    );
    snap.account_usage.insert(
        4,
        UsageTotals {
            requests: 37,
            tokens: 12_700_000,
            input: 1_200_000,
            output: 300_000,
            cache_read: 10_000_000,
            cache_creation: 1_200_000,
            cost_micro: 13_500_000,
            unpriced_requests: 0,
        },
    );
    snap
}

fn metered_state() -> State {
    let mut state = State::new(None, false);
    state.apply_snapshot(metered_snapshot());
    state
}

#[test]
fn an_api_key_row_says_what_it_spent_and_what_is_routed_to_it() {
    let column = |line: &str, needle: &str| {
        let at = line
            .rfind(needle)
            .unwrap_or_else(|| panic!("no {needle:?} in {line:?}"));
        unicode_width::UnicodeWidthStr::width(&line[..at])
    };
    let mut state = metered_state();

    // A key has no quota window. Where the bars start, its row says what it
    // spent, the money first and marked as Tug's own estimate.
    let wide = render_text(&state, 150, 30);
    let key = line_with(&wide, "fable-key");
    has(key, "API       ~$13.50 in 7d · 37 req · 12.7M tok");
    let bars = bar_columns(&wide);
    assert_eq!(column(key, "~$13.50"), bars[0], "{wide}");

    // Every subscription's fable cell is full, so the mark of the fable
    // route has no bar to stand before. It stands on the key's row, in the
    // same column, in the rule's color, with the words a bar would replace.
    has(key, "▸ routes fable reqs");
    assert_eq!(
        column(key, "▸"),
        column(line_with(&wide, "⊘ studio"), "⊘"),
        "{wide}"
    );
    assert_eq!(fg_of(&state, 150, 30, "fable-key", "▸"), Color::Blue);

    // A subscription paid nothing for its traffic: the line prices it last,
    // and says by whose prices.
    line_has(
        &wide,
        "  usage ",
        "640 req · 33.9M tok in 7d · ~$22.27 at API prices",
    );
    line_has(&wide, "  now ", "full · week and fable hit the limit");
    line_has(&wide, "  routes ", "nothing right now");

    let medium = render_text(&state, 100, 30);
    let key = line_with(&medium, "fable-key");
    has(key, "~$13.50 in 7d · 37 req · 12.7M tok");
    assert_eq!(
        column(key, "▸ routes fable reqs"),
        column(line_with(&medium, "⊘ studio"), "⊘"),
        "{medium}"
    );

    // The narrow tier keeps the money and drops the rest.
    let narrow = render_text(&state, 60, 30);
    let key = line_with(&narrow, "fable-key");
    has(key, "~$13.50 in 7d");
    lacks(key, "req");
    lacks(key, "routes");

    // The key's own detail: what is routed to it, what it spent, the provider's
    // per-minute limits in words, and the models it is kept to.
    press_all(&mut state, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
    let on_key = render_text(&state, 150, 30);
    ends(
        line_with(&on_key, "─ fable-key ─"),
        "Example Org · API · priority 100 ─",
    );
    line_has(&on_key, "  now ", "ready");
    line_has(&on_key, "  now ", "sign-in  API key");
    lacks(&on_key, "expired · no renewal");
    has(&on_key, "ws       wrkspc_example");
    line_has(&on_key, "  routes ", "▸ fable reqs");
    line_has(
        &on_key,
        "  routes ",
        "switch   at 98% of a per-minute limit",
    );
    line_has(&on_key, "  usage ", "~$13.50 in 7d · 37 req · 12.7M tok");
    line_has(&on_key, "  usage ", "models   only *fable*");
    line_has(
        &on_key,
        "  limits ",
        "80k in (44% used) · 16k out · 1k req per min",
    );

    // The key's per-minute limits stay out of its row while there is room in
    // them. Once half of the tightest one is used the row names the share,
    // yellow from three quarters, and a reading whose minute has ended does
    // not count.
    lacks(line_with(&on_key, "▌  fable-key"), "rate limit");
    let with_input_left = |left: i64, resets_in: i64| {
        let mut snap = metered_snapshot();
        let api = snap.accounts[3].quota.api.as_mut().unwrap();
        api.input_tokens_remaining = Some(left);
        api.input_tokens_resets_at = Some(ts(NOW_MS + resets_in));
        let mut state = State::new(None, false);
        state.apply_snapshot(snap);
        state
    };
    let warm = with_input_left(8_000, 25_000);
    has(
        line_with(&render_text(&warm, 150, 30), "fable-key"),
        "12.7M tok · 90% of rate limit",
    );
    assert_eq!(fg_of(&warm, 150, 30, "fable-key", "90% of"), Color::Yellow);
    let over = with_input_left(0, 25_000);
    assert_eq!(fg_of(&over, 150, 30, "fable-key", "100% of"), Color::Red);
    let ended = with_input_left(8_000, -1_000);
    lacks(
        line_with(&render_text(&ended, 150, 30), "fable-key"),
        "rate limit",
    );

    // A session the route placed on the key shows there, though the key is
    // not its provider's current account.
    let mut snap = metered_snapshot();
    snap.sessions.push(session(
        "b0b70a11",
        "",
        "fable-5",
        Family::Fable,
        (4, "fable-key"),
        3,
        0,
        MIN,
    ));
    state.apply_snapshot(snap);
    line_has(
        &render_text(&state, 150, 30),
        "  now ",
        "serving 1 session · b0b70a fable-5",
    );
}

#[test]
fn a_state_line_says_it_the_way_a_person_would() {
    let rested = |mut a: Account| {
        a.state = AccountState::Resting {
            until: ts(NOW_MS + 41 * MIN),
        };
        a
    };
    let mut off = sample_account(2, "off-duty", Provider::Anthropic, false);
    off.disabled = true;
    let mut draining = sample_account(3, "leaving", Provider::Anthropic, false);
    draining.cordoned_at = Some(ts(NOW_MS - MIN));
    draining.cordon_remaining = 1;
    let mut capped = sample_account(4, "capped", Provider::Anthropic, false);
    capped.cannot_serve = Some(CannotServe::SpendCapped);
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![
            rested(sample_account(1, "tired", Provider::Anthropic, false)),
            off,
            draining,
            capped,
            sample_account(5, "idle", Provider::Anthropic, false),
        ],
        Vec::new(),
    ));
    let mut now = || {
        let out = render_text(&state, 120, 30);
        let line = line_with(&out, "  now ").to_owned();
        handle_key(&mut state, key(KeyCode::Down), NOW_MS);
        line
    };
    has(&now(), "rate limited · back at 10:11 UTC");
    has(&now(), "off · d turns it on");
    has(&now(), "cordoned · 1 conversation left · c uncordons");
    has(&now(), "can't serve · monthly spend cap reached");
    has(&now(), "now      ready  ");
}

#[test]
fn probe_and_warmup_keys_trigger_background_runs_and_render_status() {
    let mut state = State::new(None, false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "alpha", Provider::Anthropic, true)],
        Vec::new(),
    ));

    // Pressing `p` starts a quota probe, shows `probing…` in the status line,
    // and rejects duplicate presses while running.
    let effects = handle_key(&mut state, key(KeyCode::Char('p')), NOW_MS);
    assert_eq!(effects, vec![Effect::ProbeNow]);
    assert!(state.probe_running);
    let out = render_text(&state, 120, 24);
    has(&out, "probing…");
    has(&out, "probing accounts…");

    let dup = handle_key(&mut state, key(KeyCode::Char('p')), NOW_MS + 100);
    assert!(dup.is_empty());
    let out = render_text(&state, 120, 24);
    has(&out, "probe is already running");

    // Pressing `w` starts a warm-up independently, shows `warming…`, and
    // rejects duplicate presses while running.
    let effects = handle_key(&mut state, key(KeyCode::Char('w')), NOW_MS + 200);
    assert_eq!(effects, vec![Effect::WarmupNow]);
    assert!(state.warmup_running);
    let out = render_text(&state, 120, 24);
    has(&out, "warming…");
    has(&out, "warming idle accounts…");

    let dup = handle_key(&mut state, key(KeyCode::Char('w')), NOW_MS + 300);
    assert!(dup.is_empty());
    let out = render_text(&state, 120, 24);
    has(&out, "warm-up is already running");

    // Help (`?`) lists the new actions.
    handle_key(&mut state, key(KeyCode::Char('?')), NOW_MS + 400);
    let help = render_text(&state, 120, 30);
    has(&help, "probe quota now");
    has(&help, "warm idle accounts now");
    has(&help, "inspect or redeem banked resets");
}

fn sample_resets_snapshot(hold_until: Option<Timestamp>) -> ResetsSnapshot {
    ResetsSnapshot {
        auto_redeem_resets: false,
        codex_policy: CodexRedeemPolicy {
            min_days_to_reset: 2.0,
            max_share: 0.5,
            max_per_day: 2,
        },
        codex_redeemed_last_24h: 0,
        claude_fleet_hold_until: hold_until,
        codex_fleet_hold_until: None,
        accounts: vec![AccountResets {
            account: AccountRef {
                id: 1,
                name: Some("alpha".into()),
            },
            provider: Provider::Anthropic,
            details: Some(AccountResetDetails {
                provider: Provider::Anthropic,
                error: None,
                seen_at: Some(ts(NOW_MS - 30_000)),
                stale: false,
                retry_at: None,
                ineligible_reason: None,
                at_limit: Some(true),
                exhausted: vec!["weekly".into()],
                cooldown_until: None,
                weekly_resets_at: Some(ts(NOW_MS + 3 * DAY)),
                fleet_hold_until: hold_until,
                grants: vec![
                    ResetGrant {
                        id: "grant-blocked".into(),
                        kind: ResetGrantKind::Fable,
                        label: Some("Fable bonus".into()),
                        resets_left: 1,
                        resets_total: Some(1),
                        clears: vec!["fable".into()],
                        ends_at: Some(ts(NOW_MS + 5 * DAY)),
                        next: false,
                        blocked: Some("cooldown active".into()),
                        warnings: Vec::new(),
                    },
                    ResetGrant {
                        id: "grant-weekly".into(),
                        kind: ResetGrantKind::Weekly,
                        label: Some("Weekly reset".into()),
                        resets_left: 2,
                        resets_total: Some(3),
                        clears: vec!["weekly".into()],
                        ends_at: Some(ts(NOW_MS + 10 * DAY)),
                        next: true,
                        blocked: None,
                        warnings: vec!["not at weekly limit".into()],
                    },
                ],
            }),
            readable_at: None,
            standing: None,
        }],
        last_event: "1".into(),
    }
}

fn resets_test_state(hold_until: Option<Timestamp>) -> State {
    let mut alpha = sample_account(1, "alpha", Provider::Anthropic, true);
    alpha.quota.reset_credits = Some(ResetCredits {
        available: 3,
        applicable: Some(2),
        expires_at: Some(ts(NOW_MS + 10 * DAY)),
        fable: 1,
        fable_expires_at: Some(ts(NOW_MS + 5 * DAY)),
        seen_at: ts(NOW_MS - 30_000),
    });
    let mut api_key = sample_account(2, "api-key", Provider::Anthropic, false);
    api_key.auth_kind = AuthKind::ApiKey;

    let mut snap = sample_snapshot(vec![alpha, api_key], Vec::new());
    snap.resets = Some(sample_resets_snapshot(hold_until));
    let mut state = State::new(None, false);
    state.apply_snapshot(snap);
    state
}

#[test]
fn resets_sheet_inspects_reads_and_refuses_blocked_or_api_key() {
    let mut state = resets_test_state(None);

    let dash = render_text(&state, 120, 28);
    has(&dash, "banked");
    has(&dash, "3 left (1 fable)");

    assert!(handle_key(&mut state, key(KeyCode::Char('r')), NOW_MS).is_empty());
    let sheet = render_text(&state, 120, 28);
    has(&sheet, "Banked resets · alpha");
    has(&sheet, "Weekly reset");
    has(&sheet, "2/3 left");
    has(&sheet, "cooldown active");
    has(&sheet, "not at weekly limit");

    assert_eq!(
        handle_key(&mut state, key(KeyCode::Char('r')), NOW_MS),
        vec![Effect::ReadResets(1)]
    );
    has(&render_text(&state, 120, 28), "reading…");
    assert!(handle_key(&mut state, key(KeyCode::Char('r')), NOW_MS).is_empty());
    state.resets_reading = None;

    handle_key(&mut state, key(KeyCode::Up), NOW_MS);
    assert!(handle_key(&mut state, key(KeyCode::Enter), NOW_MS).is_empty());
    has(
        &render_text(&state, 120, 28),
        "grant blocked: cooldown active",
    );

    handle_key(&mut state, key(KeyCode::Esc), NOW_MS);
    handle_key(&mut state, key(KeyCode::Down), NOW_MS);
    assert!(handle_key(&mut state, key(KeyCode::Char('r')), NOW_MS).is_empty());
    assert_eq!(state.mode, Mode::Dashboard);
    has(
        &render_text(&state, 120, 28),
        "\"api-key\" uses an API key · no banked resets",
    );
}

#[test]
fn resets_sheet_confirms_redeem_overrides_fleet_hold_and_closes_on_disconnect() {
    let mut state = resets_test_state(None);
    handle_key(&mut state, key(KeyCode::Char('r')), NOW_MS);

    assert!(handle_key(&mut state, key(KeyCode::Enter), NOW_MS).is_empty());
    assert_eq!(
        state.mode,
        Mode::Confirm(Confirm::RedeemReset {
            account: 1,
            grant_id: "grant-weekly".to_owned(),
            label: "Weekly reset".to_owned(),
            force: false,
        })
    );
    let confirm = render_text(&state, 120, 28);
    has(&confirm, "Redeem Weekly reset on alpha?");
    has(&confirm, "cannot be undone");

    assert!(handle_key(&mut state, key(KeyCode::Esc), NOW_MS).is_empty());

    state.resets = Some(sample_resets_snapshot(Some(ts(NOW_MS + 2 * HOUR))));
    let held = render_text(&state, 120, 28);
    has(&held, "fleet hold until");
    has(&held, "asks to force");

    handle_key(&mut state, key(KeyCode::Down), NOW_MS);
    handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    assert_eq!(
        state.mode,
        Mode::Confirm(Confirm::RedeemReset {
            account: 1,
            grant_id: "grant-weekly".to_owned(),
            label: "Weekly reset".to_owned(),
            force: true,
        })
    );
    has(
        &render_text(&state, 120, 28),
        "overrides the active fleet hold",
    );

    let redeem = handle_key(&mut state, key(KeyCode::Enter), NOW_MS);
    assert_eq!(
        redeem,
        vec![Effect::RedeemReset {
            account: 1,
            grant_id: "grant-weekly".to_owned(),
            force: true,
        }]
    );
    assert_eq!(state.resets_redeeming, Some(1));

    state.mark_disconnected(NOW_MS + 1_000);
    assert_eq!(state.mode, Mode::Dashboard);
    assert_eq!(state.resets_redeeming, None);
}

#[test]
fn probe_warmup_and_reset_events_append_activity_notices() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("activity.log");
    let log = tug_tui::activity::LogFile::open(&log_path).unwrap();
    let mut state = State::new(Some(log), false);
    state.apply_snapshot(sample_snapshot(
        vec![sample_account(1, "work-codex", Provider::Codex, true)],
        Vec::new(),
    ));

    let ev = |id: &str, kind: EventKind| Event {
        id: id.into(),
        at: ts(NOW_MS + 1_000),
        kind,
    };

    state.apply_event(
        &ev("10", EventKind::ProbeFinished { ok: 3, failed: 1 }),
        NOW_MS + 1_000,
    );
    state.apply_event(
        &ev(
            "11",
            EventKind::WarmupFinished {
                warmed: 2,
                failed: 0,
                skipped: 1,
            },
        ),
        NOW_MS + 2_000,
    );
    state.apply_event(
        &ev(
            "12",
            EventKind::ResetRedeemed {
                account: 1,
                provider: Provider::Codex,
                manual: true,
            },
        ),
        NOW_MS + 3_000,
    );

    let out = render_text(&state, 120, 28);
    has(&out, "quota probe finished (3 ok, 1 failed)");
    has(&out, "warm-up finished (2 warmed, 0 failed, 1 skipped)");
    has(&out, "work-codex redeemed banked reset (manual)");

    let written = std::fs::read_to_string(&log_path).unwrap();
    has(&written, "acct#1 (codex) redeemed banked reset (manual)");
    lacks(&written, "work-codex");
}
