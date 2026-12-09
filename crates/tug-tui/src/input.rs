//! Pure keyboard and bracketed-paste input state machine for `tug-tui`.
//!
//! Translates `crossterm::event::KeyEvent` and pasted text into [`State`]
//! updates and [`Effect`] commands without performing I/O, keeping every key
//! binding testable without a terminal. Keys act on whichever row sits under
//! the active pool or feed cursor.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tug_protocol::{
    AccountChoiceKind, AdvisorEligibility, AuthKind, ClientMode, EventLogging, ModelChoiceKind,
    Provider, RoutePreview, Rule, RuleAccountsSpec, RuleColor, RuleModelSpec, RuleScope,
    RuleWhenSpec, SettingsEdit,
};

use crate::activity::NoticeLevel;
use crate::pool::{SendTarget, can_cordon, send_choices};
use crate::state::{
    Confirm, Focus, ListUi, Mode, PromptKind, PromptReturn, PromptUi, ResetsUi, SETTINGS_ITEMS,
    SendUi, SettingItem, SettingsUi, State, View, is_blocklist_rule, next_account_sort,
    next_rule_color, parse_rule_color,
};
use crate::text::sanitize_line;

/// Side effect requested by the input handler for the async runtime to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Exit the TUI cleanly (leaving `tug serve` running).
    Quit,
    /// `POST /v1/accounts/{id}/switch`.
    SwitchAccount(u64),
    /// `POST /v1/accounts/{id}/enable` or `disable`.
    SetAccountDisabled {
        /// Account ID.
        account: u64,
        /// `true` to disable, `false` to enable.
        disabled: bool,
    },
    /// `POST /v1/accounts/{id}/cordon` or `uncordon`.
    SetAccountCordoned {
        /// Account ID.
        account: u64,
        /// `true` to cordon, `false` to uncordon.
        cordoned: bool,
    },
    /// `DELETE /v1/accounts/{id}`.
    RemoveAccount(u64),
    /// `DELETE /v1/rules/{id}`, for a session or launch rule.
    RemoveRule(String),
    /// `POST /v1/server/reload`.
    ReloadConfig,
    /// `POST /v1/probe` (spawned in background so the TUI stays responsive).
    ProbeNow,
    /// `POST /v1/warmup` (spawned in background so the TUI stays responsive).
    WarmupNow,
    /// `POST /v1/resets/read` for one account (spawned in background).
    ReadResets(u64),
    /// `POST /v1/resets/redeem` for one account grant (spawned in background).
    RedeemReset {
        /// Target account ID.
        account: u64,
        /// Upstream grant or credit ID.
        grant_id: String,
        /// Override an active fleet hold when `true`.
        force: bool,
    },
    /// `PATCH /v1/settings` with one or more edits (at most 8 per call).
    PatchSettings(Vec<SettingsEdit>),
    /// `POST /v1/logins` for browser OAuth (`Anthropic` or `Codex`).
    StartBrowserSignIn(Provider),
    /// Invoke the injected Codex stored-login importer and send `POST /v1/logins`.
    ImportCodexStoredLogin,
    /// `POST /v1/logins/{id}/code`.
    SubmitSignInCode {
        /// Active sign-in ID.
        sign_in_id: u64,
        /// Pasted authorization code or redirect URL.
        code: String,
    },
    /// `DELETE /v1/logins/{id}`.
    CancelSignIn(u64),
    /// Copy the active sign-in URL to the terminal clipboard via OSC-52.
    CopySignInUrl(String),
}

/// Normalized key subset acted on by `tug-tui`, avoiding repeated exhaustive
/// matches over every `crossterm::event::KeyCode` variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    Tab,
    Enter,
    Esc,
    Backspace,
    Char(char),
    Ignored,
}

fn classify_key(code: KeyCode) -> Key {
    match code {
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Tab | KeyCode::BackTab => Key::Tab,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Delete
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Insert
        | KeyCode::F(_)
        | KeyCode::Null
        | KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => Key::Ignored,
    }
}

/// Handles one key press against `state`, returning any side effects to run.
pub fn handle_key(state: &mut State, key: KeyEvent, now_ms: i64) -> Vec<Effect> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        return quit_effects(state);
    }
    let normalized = classify_key(key.code);
    match state.mode.clone() {
        Mode::Dashboard => handle_dashboard_key(state, normalized, now_ms),
        Mode::Send(ui) => handle_send_key(state, ui, normalized, now_ms),
        Mode::Resets(ui) => handle_resets_key(state, ui, normalized, now_ms),
        Mode::Confirm(what) => handle_confirm_key(state, what, normalized),
        Mode::Help => {
            if matches!(normalized, Key::Esc | Key::Char('?' | 'q')) {
                state.mode = Mode::Dashboard;
            }
            Vec::new()
        }
        Mode::Settings(ui) => handle_settings_key(state, ui, normalized),
        Mode::AddAccount(ui) => handle_add_account_key(state, ui, normalized),
        Mode::SignIn(ui) => handle_sign_in_key(state, ui, normalized),
        Mode::Prompt(ui) => handle_prompt_key(state, ui, normalized),
    }
}

/// Handles a bracketed-paste text chunk (used in `Prompt` and `SignIn` views).
pub fn handle_paste(state: &mut State, text: &str) {
    let clean = sanitize_line(text, 2048);
    match &mut state.mode {
        Mode::Prompt(prompt) => {
            prompt.buffer.push_str(&clean);
            prompt.error = None;
        }
        Mode::SignIn(sign_in) => {
            // A fresh paste replaces the field so a mistaken paste is easy to fix.
            sign_in.input = clean;
            sign_in.notice = None;
        }
        Mode::Dashboard
        | Mode::Send(_)
        | Mode::Resets(_)
        | Mode::Confirm(_)
        | Mode::Help
        | Mode::Settings(_)
        | Mode::AddAccount(_) => {}
    }
}

fn quit_effects(state: &mut State) -> Vec<Effect> {
    let mut effects = Vec::new();
    if let Mode::SignIn(sign_in) = &state.mode {
        effects.push(Effect::CancelSignIn(sign_in.sign_in_id));
    }
    effects.push(Effect::Quit);
    effects
}

fn handle_dashboard_key(state: &mut State, key: Key, now_ms: i64) -> Vec<Effect> {
    if let Some(effects) = handle_global_key(state, key, now_ms) {
        return effects;
    }
    if !state.connected {
        return Vec::new();
    }
    match state.focus {
        Focus::Pool => handle_pool_key(state, key, now_ms),
        Focus::Feed if state.view == View::Rules => handle_rules_key(state, key),
        Focus::Feed => Vec::new(),
    }
}

/// Keys that work in either pane. `None` passes the key on to the pane.
fn handle_global_key(state: &mut State, key: Key, now_ms: i64) -> Option<Vec<Effect>> {
    match key {
        Key::Char('q') => return Some(quit_effects(state)),
        Key::Char('?') => state.mode = Mode::Help,
        Key::Tab => {
            state.grabbed = false;
            state.focus = match state.focus {
                Focus::Pool => Focus::Feed,
                Focus::Feed => Focus::Pool,
            };
        }
        Key::Char(c @ '1'..='3') => {
            state.grabbed = false;
            state.view = View::ALL[usize::from(c as u8 - b'1')];
            state.focus = Focus::Feed;
        }
        Key::Esc => {
            state.grabbed = false;
            state.focus = Focus::Pool;
        }
        Key::Up | Key::Char('k') => move_cursor(state, -1, now_ms),
        Key::Down | Key::Char('j') => move_cursor(state, 1, now_ms),
        Key::Char('g') if state.connected => state.mode = Mode::Settings(SettingsUi::default()),
        Key::Char('R') if state.connected => return Some(vec![Effect::ReloadConfig]),
        Key::Char('p') if state.connected => {
            return Some(trigger_background(state, BackgroundTask::Probe, now_ms));
        }
        Key::Char('w') if state.connected => {
            return Some(trigger_background(state, BackgroundTask::Warmup, now_ms));
        }
        Key::Enter | Key::Backspace | Key::Char(_) | Key::Ignored => return None,
    }
    Some(Vec::new())
}

enum BackgroundTask {
    Probe,
    Warmup,
}

fn trigger_background(state: &mut State, task: BackgroundTask, now_ms: i64) -> Vec<Effect> {
    let (server_running, flag, already_msg, start_msg, effect) = match task {
        BackgroundTask::Probe => (
            state
                .server
                .as_ref()
                .and_then(|s| s.probe.as_ref())
                .is_some_and(|p| p.running),
            &mut state.probe_running,
            "quota probe is already running",
            "probing accounts…",
            Effect::ProbeNow,
        ),
        BackgroundTask::Warmup => (
            state
                .server
                .as_ref()
                .and_then(|s| s.warmup.as_ref())
                .is_some_and(|w| w.running),
            &mut state.warmup_running,
            "warm-up is already running",
            "warming idle accounts…",
            Effect::WarmupNow,
        ),
    };
    if *flag || server_running {
        state
            .activity
            .push_notice(now_ms, NoticeLevel::Info, already_msg.to_owned(), None);
        return Vec::new();
    }
    *flag = true;
    state
        .activity
        .push_notice(now_ms, NoticeLevel::Info, start_msg.to_owned(), None);
    vec![effect]
}

fn move_cursor(state: &mut State, delta: isize, now_ms: i64) {
    match state.focus {
        Focus::Pool if state.grabbed => {
            state.move_selected_account(delta, now_ms);
        }
        Focus::Pool => state.move_pool_cursor(delta, now_ms),
        Focus::Feed => state.move_feed_cursor(delta),
    }
}

fn handle_pool_key(state: &mut State, key: Key, now_ms: i64) -> Vec<Effect> {
    if key == Key::Char('a') {
        state.grabbed = false;
        state.mode = Mode::AddAccount(ListUi::default());
        return Vec::new();
    }
    let Some(account) = state.cursor_account(now_ms).cloned() else {
        return Vec::new();
    };
    state.selected_account = Some(account.id);
    match key {
        Key::Enter | Key::Char('s') => {
            state.grabbed = false;
            let choice = send_choices(state, &account, now_ms)
                .iter()
                .position(|c| c.blocked.is_none())
                .unwrap_or(0);
            state.mode = Mode::Send(SendUi {
                account: account.id,
                choice,
            });
            Vec::new()
        }
        Key::Char('d') => vec![Effect::SetAccountDisabled {
            account: account.id,
            disabled: !account.disabled,
        }],
        Key::Char('c') if can_cordon(&account) => vec![Effect::SetAccountCordoned {
            account: account.id,
            cordoned: account.cordoned_at.is_none(),
        }],
        Key::Char('x') => {
            state.grabbed = false;
            state.mode = Mode::Confirm(Confirm::RemoveAccount(account.id));
            Vec::new()
        }
        Key::Char(' ') => {
            state.grabbed = !state.grabbed;
            Vec::new()
        }
        Key::Char('l') => relogin_account(state, &account, now_ms),
        Key::Char('r') => open_resets_sheet(state, &account, now_ms),
        Key::Up
        | Key::Down
        | Key::Tab
        | Key::Esc
        | Key::Backspace
        | Key::Char(_)
        | Key::Ignored => Vec::new(),
    }
}

/// Re-authenticates the account under the pool cursor, refusing non-OAuth,
/// `import_from`, and `long_lived` accounts with an activity notice instead of
/// opening a flow that would overwrite or fail to persist.
fn relogin_account(state: &mut State, account: &tug_protocol::Account, now_ms: i64) -> Vec<Effect> {
    let name = sanitize_line(account.name.as_str(), 64);
    if account.auth_kind != AuthKind::OAuth {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!("\"{name}\" uses an API key · nothing to sign in to"),
            None,
        );
        return Vec::new();
    }
    if let Some(path) = account.import_from.as_ref() {
        let shown = sanitize_line(path.as_str(), 128);
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!("\"{name}\" syncs its login from {shown} · sign in there"),
            None,
        );
        return Vec::new();
    }
    if account.login.as_ref().is_some_and(|login| login.long_lived) {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!(
                "\"{name}\" holds a long-lived token; renew it from a shell: tug login \
                 --long-lived --name \"{name}\""
            ),
            None,
        );
        return Vec::new();
    }
    state.grabbed = false;
    vec![Effect::StartBrowserSignIn(account.provider)]
}

fn handle_rules_key(state: &mut State, key: Key) -> Vec<Effect> {
    match key {
        Key::Char('a') => {
            state.mode = Mode::Prompt(new_prompt(
                "New route name: ",
                PromptKind::NewRouteName,
                PromptReturn::Dashboard,
            ));
            Vec::new()
        }
        Key::Char('b') => {
            state.mode = Mode::Prompt(new_prompt(
                "Block model pattern (e.g. *haiku*): ",
                PromptKind::NewBlockedModel,
                PromptReturn::Dashboard,
            ));
            Vec::new()
        }
        Key::Char('x') => {
            if let Some(rule) = state.cursor_rule().filter(|r| rule_removal(r).is_some()) {
                state.mode = Mode::Confirm(Confirm::RemoveRule(rule.id.as_str().to_owned()));
            }
            Vec::new()
        }
        Key::Char('c') => state
            .cursor_rule()
            .and_then(recolor_edit)
            .map(|edit| vec![Effect::PatchSettings(vec![edit])])
            .unwrap_or_default(),
        Key::Up
        | Key::Down
        | Key::Tab
        | Key::Enter
        | Key::Esc
        | Key::Backspace
        | Key::Char(_)
        | Key::Ignored => Vec::new(),
    }
}

fn new_prompt(label: &str, kind: PromptKind, return_to: PromptReturn) -> PromptUi {
    PromptUi {
        label: label.to_owned(),
        buffer: String::new(),
        error: None,
        kind,
        return_to,
    }
}

/// Returns the removal effect for `rule`, or `None` for profile-scoped rules.
///
/// Standing rules are removed via `PATCH /v1/settings`, while session and
/// launch rules are removed via `DELETE /v1/rules/{id}`. Profile rules live in
/// their profile definition and cannot be deleted from the TUI.
#[must_use]
pub fn rule_removal(rule: &Rule) -> Option<Effect> {
    match &rule.scope {
        RuleScope::Standing { name } => Some(Effect::PatchSettings(vec![
            SettingsEdit::RemoveStandingRule {
                name: name.as_str().to_owned(),
            },
        ])),
        RuleScope::Session { .. } | RuleScope::Launch { .. } => {
            Some(Effect::RemoveRule(rule.id.as_str().to_owned()))
        }
        RuleScope::Profile { .. } | RuleScope::Unknown | _ => None,
    }
}

/// The edit that gives a standing route the next color, or `None` for a
/// rule that has no color to cycle.
#[must_use]
pub fn recolor_edit(rule: &Rule) -> Option<SettingsEdit> {
    let RuleScope::Standing { name } = &rule.scope else {
        return None;
    };
    if is_blocklist_rule(rule) {
        return None;
    }
    Some(SettingsEdit::UpsertStandingRule {
        name: name.as_str().to_owned(),
        when: RuleWhenSpec {
            provider: rule.when.provider,
            models: rule
                .when
                .models
                .iter()
                .map(|m| m.as_str().to_owned())
                .collect(),
        },
        accounts: rule.accounts.as_ref().map(|a| RuleAccountsSpec {
            kind: a.kind,
            accounts: a.accounts.iter().map(|acc| acc.id).collect(),
        }),
        model: rule.model.as_ref().map(|m| RuleModelSpec {
            kind: m.kind,
            patterns: m.patterns.iter().map(|p| p.as_str().to_owned()).collect(),
        }),
        bucket: rule.bucket,
        on_unavailable: rule.on_unavailable,
        provider: rule.when.provider,
        color: next_rule_color(rule.color),
    })
}

fn handle_send_key(state: &mut State, mut ui: SendUi, key: Key, now_ms: i64) -> Vec<Effect> {
    let Some(account) = state.account(ui.account).cloned() else {
        state.mode = Mode::Dashboard;
        return Vec::new();
    };
    let choices = send_choices(state, &account, now_ms);
    match key {
        Key::Esc | Key::Char('q') => state.mode = Mode::Dashboard,
        Key::Up | Key::Char('k') => {
            ui.choice = ui.choice.saturating_sub(1);
            state.mode = Mode::Send(ui);
        }
        Key::Down | Key::Char('j') => {
            ui.choice = (ui.choice + 1).min(choices.len().saturating_sub(1));
            state.mode = Mode::Send(ui);
        }
        Key::Enter => {
            let Some(choice) = choices.get(ui.choice).filter(|c| c.blocked.is_none()) else {
                return Vec::new();
            };
            state.mode = Mode::Dashboard;
            return match choice.target {
                SendTarget::All => vec![Effect::SwitchAccount(account.id)],
                SendTarget::Route(idx) => match state.routes.get(idx).cloned() {
                    Some(route) => {
                        route_pin_effect(state, &route, account.id, account.provider, now_ms)
                    }
                    None => Vec::new(),
                },
            };
        }
        Key::Tab | Key::Backspace | Key::Char(_) | Key::Ignored => {}
    }
    Vec::new()
}

fn open_resets_sheet(
    state: &mut State,
    account: &tug_protocol::Account,
    now_ms: i64,
) -> Vec<Effect> {
    if account.auth_kind != AuthKind::OAuth {
        let name = sanitize_line(account.name.as_str(), 64);
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!("\"{name}\" uses an API key · no banked resets"),
            None,
        );
        return Vec::new();
    }
    state.grabbed = false;
    let choice = state
        .account_resets(account.id)
        .and_then(|entry| entry.details.as_ref())
        .and_then(|details| {
            details
                .grants
                .iter()
                .position(|g| g.blocked.is_none() && g.resets_left > 0)
        })
        .unwrap_or(0);
    state.mode = Mode::Resets(ResetsUi {
        account: account.id,
        choice,
    });
    Vec::new()
}

fn handle_resets_key(state: &mut State, mut ui: ResetsUi, key: Key, now_ms: i64) -> Vec<Effect> {
    let grant_count = state
        .account_resets(ui.account)
        .and_then(|entry| entry.details.as_ref())
        .map_or(0, |d| d.grants.len());
    match key {
        Key::Esc | Key::Char('q') => {
            state.mode = Mode::Dashboard;
        }
        Key::Up | Key::Char('k') => {
            ui.choice = ui.choice.saturating_sub(1);
            state.mode = Mode::Resets(ui);
        }
        Key::Down | Key::Char('j') => {
            if ui.choice + 1 < grant_count {
                ui.choice += 1;
            }
            state.mode = Mode::Resets(ui);
        }
        Key::Char('r') => return trigger_resets_read(state, ui.account, now_ms),
        Key::Enter => return select_reset_grant(state, ui, now_ms),
        Key::Tab | Key::Backspace | Key::Char(_) | Key::Ignored => {}
    }
    Vec::new()
}

fn trigger_resets_read(state: &mut State, account: u64, now_ms: i64) -> Vec<Effect> {
    if state.resets_reading == Some(account) {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Info,
            "already reading banked resets…".to_owned(),
            None,
        );
        return Vec::new();
    }
    state.resets_reading = Some(account);
    vec![Effect::ReadResets(account)]
}

fn select_reset_grant(state: &mut State, ui: ResetsUi, now_ms: i64) -> Vec<Effect> {
    let grant = state
        .account_resets(ui.account)
        .and_then(|entry| entry.details.as_ref())
        .and_then(|d| d.grants.get(ui.choice))
        .cloned();
    let Some(grant) = grant else {
        return trigger_resets_read(state, ui.account, now_ms);
    };
    if let Some(reason) = grant.blocked.as_ref() {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!("grant blocked: {}", sanitize_line(reason.as_str(), 80)),
            None,
        );
        return Vec::new();
    }
    if grant.resets_left == 0 {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            "grant has 0 resets remaining".to_owned(),
            None,
        );
        return Vec::new();
    }
    let provider = state
        .account(ui.account)
        .map_or(Provider::Anthropic, |a| a.provider);
    let force = state.active_fleet_hold(provider, now_ms).is_some();
    let label = grant.label.as_ref().map_or_else(
        || grant.id.as_str().to_owned(),
        |l| sanitize_line(l.as_str(), 40),
    );
    state.mode = Mode::Confirm(Confirm::RedeemReset {
        account: ui.account,
        grant_id: grant.id.as_str().to_owned(),
        label,
        force,
    });
    Vec::new()
}

fn handle_confirm_key(state: &mut State, what: Confirm, key: Key) -> Vec<Effect> {
    match key {
        Key::Enter | Key::Char('y') => match what {
            Confirm::RemoveAccount(id) => {
                state.mode = Mode::Dashboard;
                state.selected_account = None;
                vec![Effect::RemoveAccount(id)]
            }
            Confirm::RemoveRule(id) => {
                state.mode = Mode::Dashboard;
                let effect = state
                    .rules
                    .iter()
                    .find(|r| r.id.as_str() == id)
                    .and_then(rule_removal);
                state.selected_rule = None;
                effect.into_iter().collect()
            }
            Confirm::RedeemReset {
                account,
                grant_id,
                force,
                ..
            } => {
                state.mode = Mode::Resets(ResetsUi { account, choice: 0 });
                state.resets_redeeming = Some(account);
                vec![Effect::RedeemReset {
                    account,
                    grant_id,
                    force,
                }]
            }
        },
        Key::Esc | Key::Char('n' | 'q') => {
            state.mode = match what {
                Confirm::RedeemReset { account, .. } => {
                    Mode::Resets(ResetsUi { account, choice: 0 })
                }
                Confirm::RemoveAccount(_) | Confirm::RemoveRule(_) => Mode::Dashboard,
            };
            Vec::new()
        }
        Key::Up | Key::Down | Key::Tab | Key::Backspace | Key::Char(_) | Key::Ignored => Vec::new(),
    }
}

/// Builds the `PATCH /v1/settings` edit to toggle a per-route pin on `route`
/// for `account_id`.
///
/// Pinning an auto-detected `fable` or `sonnet` family materializes a matching
/// standing `[[rules]]` entry in `config.toml` (`prefer = [account]`).
fn route_pin_effect(
    state: &mut State,
    route: &RoutePreview,
    account_id: u64,
    account_provider: Provider,
    now_ms: i64,
) -> Vec<Effect> {
    if route.provider != account_provider {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            format!(
                "can't pin route `{}` to another provider's account",
                route.name
            ),
            None,
        );
        return Vec::new();
    }
    let already_pinned = route.pinned.as_ref().is_some_and(|p| p.id == account_id);
    let existing = state.rules.iter().find(|r| {
        matches!(
            &r.scope,
            RuleScope::Standing { name } if name.as_str() == route.name.as_str()
        )
    });
    let existing_model = existing.and_then(|r| {
        r.model.as_ref().map(|m| RuleModelSpec {
            kind: m.kind,
            patterns: m.patterns.iter().map(|p| p.as_str().to_owned()).collect(),
        })
    });
    let existing_on_unavail = existing.and_then(|r| r.on_unavailable);
    let accounts = if already_pinned {
        None
    } else {
        Some(RuleAccountsSpec {
            kind: AccountChoiceKind::Prefer,
            accounts: vec![account_id],
        })
    };
    let edit = SettingsEdit::UpsertStandingRule {
        name: route.name.as_str().to_owned(),
        when: RuleWhenSpec {
            provider: Some(route.provider),
            models: route
                .patterns
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
        },
        accounts,
        model: existing_model,
        bucket: route.bucket,
        on_unavailable: existing_on_unavail,
        provider: Some(route.provider),
        color: route.color,
    };
    vec![Effect::PatchSettings(vec![edit])]
}

fn handle_settings_key(state: &mut State, mut ui: SettingsUi, key: Key) -> Vec<Effect> {
    match key {
        Key::Esc | Key::Char('q' | 'g') => {
            state.mode = Mode::Dashboard;
            Vec::new()
        }
        Key::Up | Key::Char('k') => {
            ui.cursor = ui.cursor.saturating_sub(1);
            state.mode = Mode::Settings(ui);
            Vec::new()
        }
        Key::Down | Key::Char('j') => {
            ui.cursor = (ui.cursor + 1).min(SETTINGS_ITEMS.len() - 1);
            state.mode = Mode::Settings(ui);
            Vec::new()
        }
        Key::Enter | Key::Char(' ') => activate_setting(state, SETTINGS_ITEMS[ui.cursor]),
        Key::Tab | Key::Backspace | Key::Char(_) | Key::Ignored => Vec::new(),
    }
}

fn patch_setting(edit: SettingsEdit) -> Vec<Effect> {
    vec![Effect::PatchSettings(vec![edit])]
}

fn activate_setting(state: &mut State, item: SettingItem) -> Vec<Effect> {
    let pool = state.settings.as_ref().map(|s| &s.pool);
    let proxy = state.settings.as_ref().and_then(|s| s.proxy.as_ref());
    match item {
        SettingItem::SwitchThreshold => {
            state.mode = Mode::Prompt(new_prompt(
                "Switch threshold % (1-100): ",
                PromptKind::SwitchThreshold,
                PromptReturn::Settings,
            ));
            Vec::new()
        }
        SettingItem::AccountSort => patch_setting(SettingsEdit::AccountSort {
            sort: next_account_sort(state.account_sort()),
        }),
        SettingItem::PreferSoonestWeeklyReset => {
            patch_setting(SettingsEdit::PreferSoonestWeeklyReset {
                enabled: !pool.is_none_or(|p| p.prefer_soonest_weekly_reset),
            })
        }
        SettingItem::SwitchOnSessionReset => patch_setting(SettingsEdit::SwitchOnSessionReset {
            enabled: !pool.is_some_and(|p| p.switch_on_session_reset),
        }),
        SettingItem::AdvisorEligibility => {
            let next = match pool.map_or(AdvisorEligibility::Strict, |p| p.advisor_eligibility) {
                AdvisorEligibility::Strict => AdvisorEligibility::Prefer,
                AdvisorEligibility::Prefer | AdvisorEligibility::Unknown | _ => {
                    AdvisorEligibility::Strict
                }
            };
            patch_setting(SettingsEdit::AdvisorEligibility { mode: next })
        }
        SettingItem::DefaultClientMode => {
            let next = match proxy.map_or(ClientMode::BaseUrl, |p| p.default_client_mode) {
                ClientMode::Mitm => ClientMode::BaseUrl,
                ClientMode::BaseUrl | ClientMode::Unknown | _ => ClientMode::Mitm,
            };
            patch_setting(SettingsEdit::ClientMode { mode: next })
        }
        SettingItem::TerminalOnly => patch_setting(SettingsEdit::TerminalOnly {
            enabled: !proxy.is_some_and(|p| p.terminal_only),
        }),
        SettingItem::EventLogging => {
            let next = match proxy.map_or(EventLogging::Hide, |p| p.event_logging) {
                EventLogging::Hide => EventLogging::Block,
                EventLogging::Block => EventLogging::Show,
                EventLogging::Show | EventLogging::Unknown | _ => EventLogging::Hide,
            };
            patch_setting(SettingsEdit::EventLogging { mode: next })
        }
        SettingItem::SessionTitlesEnabled => patch_setting(SettingsEdit::SessionTitlesEnabled {
            enabled: !state.session_titles_enabled(),
        }),
        SettingItem::SessionTitlesWidth => {
            let mut ui = new_prompt(
                "Session title width (6-64): ",
                PromptKind::SessionTitlesWidth,
                PromptReturn::Settings,
            );
            ui.buffer = state.session_tag_width().to_string();
            state.mode = Mode::Prompt(ui);
            Vec::new()
        }
        SettingItem::UpstreamProxy | SettingItem::NoProxy => Vec::new(),
        SettingItem::SxMode => {
            let sx = state
                .settings
                .as_ref()
                .and_then(|s| s.sx.as_ref())
                .or_else(|| state.server.as_ref().and_then(|s| s.sx.as_ref()));
            let Some(sx) = sx.filter(|s| s.configured) else {
                return Vec::new();
            };
            let next = match sx.mode {
                tug_protocol::SxMode::Off => tug_protocol::SxMode::On429,
                tug_protocol::SxMode::On429 => tug_protocol::SxMode::Always,
                tug_protocol::SxMode::Always | tug_protocol::SxMode::Unknown | _ => {
                    tug_protocol::SxMode::Off
                }
            };
            patch_setting(SettingsEdit::SxMode { mode: next })
        }
        SettingItem::AddAccount => {
            state.mode = Mode::AddAccount(ListUi::default());
            Vec::new()
        }
    }
}

fn handle_add_account_key(state: &mut State, mut ui: ListUi, key: Key) -> Vec<Effect> {
    match key {
        Key::Esc | Key::Char('q') => {
            state.mode = Mode::Dashboard;
            Vec::new()
        }
        Key::Up | Key::Char('k') => {
            ui.cursor = ui.cursor.saturating_sub(1);
            state.mode = Mode::AddAccount(ui);
            Vec::new()
        }
        Key::Down | Key::Char('j') => {
            ui.cursor = (ui.cursor + 1).min(2);
            state.mode = Mode::AddAccount(ui);
            Vec::new()
        }
        Key::Enter => match ui.cursor {
            0 => vec![Effect::StartBrowserSignIn(Provider::Anthropic)],
            1 => vec![Effect::StartBrowserSignIn(Provider::Codex)],
            _ => {
                state.mode = Mode::Dashboard;
                vec![Effect::ImportCodexStoredLogin]
            }
        },
        Key::Tab | Key::Backspace | Key::Char(_) | Key::Ignored => Vec::new(),
    }
}

fn handle_sign_in_key(state: &mut State, mut ui: crate::state::SignInUi, key: Key) -> Vec<Effect> {
    match key {
        Key::Esc => {
            let id = ui.sign_in_id;
            state.mode = Mode::Dashboard;
            vec![Effect::CancelSignIn(id)]
        }
        Key::Backspace => {
            ui.input.pop();
            ui.notice = None;
            state.mode = Mode::SignIn(ui);
            Vec::new()
        }
        Key::Char('c') if ui.input.is_empty() && !ui.url.is_empty() => {
            let url = ui.url.clone();
            ui.notice = Some("Copied sign-in URL to clipboard".to_owned());
            state.mode = Mode::SignIn(ui);
            vec![Effect::CopySignInUrl(url)]
        }
        Key::Char(c) if !c.is_control() => {
            ui.input.push(c);
            ui.notice = None;
            state.mode = Mode::SignIn(ui);
            Vec::new()
        }
        Key::Enter => {
            let trimmed = ui.input.trim().to_owned();
            if trimmed.is_empty() {
                ui.notice = Some("Paste the authorization code or redirect URL first".to_owned());
                state.mode = Mode::SignIn(ui);
                return Vec::new();
            }
            let id = ui.sign_in_id;
            ui.notice = Some("Submitting code…".to_owned());
            state.mode = Mode::SignIn(ui);
            vec![Effect::SubmitSignInCode {
                sign_in_id: id,
                code: trimmed,
            }]
        }
        Key::Up | Key::Down | Key::Tab | Key::Char(_) | Key::Ignored => Vec::new(),
    }
}

fn handle_prompt_key(state: &mut State, mut ui: PromptUi, key: Key) -> Vec<Effect> {
    match key {
        Key::Esc => {
            restore_prompt_parent(state, ui.return_to);
            Vec::new()
        }
        Key::Backspace => {
            ui.buffer.pop();
            ui.error = None;
            state.mode = Mode::Prompt(ui);
            Vec::new()
        }
        Key::Char(c) if !c.is_control() => {
            ui.buffer.push(c);
            ui.error = None;
            state.mode = Mode::Prompt(ui);
            Vec::new()
        }
        Key::Enter => submit_prompt(state, ui),
        Key::Up | Key::Down | Key::Tab | Key::Char(_) | Key::Ignored => Vec::new(),
    }
}

fn reject_prompt(state: &mut State, mut ui: PromptUi, error: &str) -> Vec<Effect> {
    ui.error = Some(error.to_owned());
    state.mode = Mode::Prompt(ui);
    Vec::new()
}

fn submit_prompt(state: &mut State, ui: PromptUi) -> Vec<Effect> {
    let raw = ui.buffer.trim().to_owned();
    match ui.kind.clone() {
        PromptKind::SwitchThreshold => {
            let Ok(pct) = raw.trim_end_matches('%').parse::<f64>() else {
                return reject_prompt(state, ui, "Enter a number between 1 and 100");
            };
            if !pct.is_finite() || !(1.0..=100.0).contains(&pct) {
                return reject_prompt(state, ui, "Threshold must be between 1 and 100");
            }
            restore_prompt_parent(state, ui.return_to);
            patch_setting(SettingsEdit::SwitchThreshold { ratio: pct / 100.0 })
        }
        PromptKind::SessionTitlesWidth => {
            let Ok(width) = raw.parse::<u16>() else {
                return reject_prompt(state, ui, "Enter a whole number between 6 and 64");
            };
            if !(6..=64).contains(&width) {
                return reject_prompt(state, ui, "Width must be between 6 and 64");
            }
            restore_prompt_parent(state, ui.return_to);
            patch_setting(SettingsEdit::SessionTitlesWidth { width })
        }
        PromptKind::NewRouteName => {
            if raw.is_empty() {
                return reject_prompt(state, ui, "Route name cannot be empty");
            }
            state.mode = Mode::Prompt(new_prompt(
                "Model patterns (comma-separated, e.g. *fable*): ",
                PromptKind::NewRoutePatterns { name: raw },
                ui.return_to,
            ));
            Vec::new()
        }
        PromptKind::NewRoutePatterns { name } => {
            let patterns: Vec<String> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if patterns.is_empty() {
                return reject_prompt(state, ui, "Provide at least one model pattern");
            }
            state.mode = Mode::Prompt(new_prompt(
                "Color (red/green/yellow/blue/magenta/cyan, blank=none): ",
                PromptKind::NewRouteColor { name, patterns },
                ui.return_to,
            ));
            Vec::new()
        }
        PromptKind::NewRouteColor { name, patterns } => {
            let color = if raw.is_empty() {
                None
            } else if let Some(c) = parse_rule_color(&raw) {
                Some(c)
            } else {
                return reject_prompt(
                    state,
                    ui,
                    "Choose red, green, yellow, blue, magenta, cyan, or blank",
                );
            };
            restore_prompt_parent(state, ui.return_to);
            patch_setting(SettingsEdit::UpsertStandingRule {
                name,
                when: RuleWhenSpec {
                    provider: None,
                    models: patterns,
                },
                accounts: None,
                model: None,
                bucket: None,
                on_unavailable: None,
                provider: None,
                color,
            })
        }
        PromptKind::NewBlockedModel => {
            if raw.is_empty() {
                return reject_prompt(state, ui, "Pattern cannot be empty");
            }
            restore_prompt_parent(state, ui.return_to);
            patch_setting(block_edit(raw))
        }
    }
}

fn block_edit(pattern: String) -> SettingsEdit {
    let slug: String = pattern
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed_slug = slug.trim_matches('-');
    let name = if trimmed_slug.is_empty() {
        "block-model".to_owned()
    } else {
        format!("block-{trimmed_slug}")
    };
    SettingsEdit::UpsertStandingRule {
        name,
        when: RuleWhenSpec {
            provider: None,
            models: vec![pattern.clone()],
        },
        accounts: None,
        model: Some(RuleModelSpec {
            kind: ModelChoiceKind::Never,
            patterns: vec![pattern],
        }),
        bucket: None,
        on_unavailable: None,
        provider: None,
        color: Some(RuleColor::Red),
    }
}

fn restore_prompt_parent(state: &mut State, parent: PromptReturn) {
    state.mode = match parent {
        PromptReturn::Settings => Mode::Settings(SettingsUi::default()),
        PromptReturn::Dashboard => Mode::Dashboard,
    };
}
