//! Terminal lifecycle management and async event loop for `tug tui`.
//!
//! Before entering the alternate screen, the runtime verifies that stdin and
//! stdout are interactive terminals and loads an initial snapshot over the
//! local Unix control socket. Terminal raw mode, alternate screen, bracketed
//! paste, and the xterm title stack are restored via RAII drop guards, and any
//! pending debounced `display_order` edits are flushed on exit.

use std::io::{self, IsTerminal, Stdout, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tug_client::{Client, Frame, StreamItem};
use tug_protocol::{
    NewSignIn, PastedCode, ProbeStatus, Provider, ResetReadReply, ResetRedeemReply, Secret,
    SettingsPatch, SignInMethod, SignInState, UsageGroupBy, UsageWindow, WarmupStatus,
};

use crate::Options;
use crate::activity::{self, NoticeLevel};
use crate::error::Error;
use crate::input::{Effect, handle_key, handle_paste};
use crate::render::draw;
use crate::state::{Mode, REORDER_DEBOUNCE_MS, SignInUi, Snapshot, State, provider_label};
use crate::text::sanitize_line;
use crate::title::{TitleGuard, enabled as title_enabled, title_for_snapshot};

const SPIN_INTERVAL: Duration = Duration::from_millis(500);
const IDLE_INTERVAL: Duration = Duration::from_secs(5);
const FORCE_REPAINT_INTERVAL: Duration = Duration::from_secs(60);
const INPUT_POLL_STEP: Duration = Duration::from_millis(50);

/// Runs the interactive terminal dashboard until the user presses `q` or
/// `Ctrl-C`, leaving `tug serve` running on exit.
///
/// # Errors
///
/// - [`Error::NotTty`] if stdin or stdout is not an interactive terminal.
/// - [`Error::Client`] if the initial snapshot cannot be loaded from `tug serve`.
/// - [`Error::ActivityLog`] if `--activity-log` cannot be opened with `0600` permissions.
/// - [`Error::Terminal`] if setting up or drawing to the terminal fails.
pub async fn run(options: Options) -> Result<(), Error> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Error::NotTty);
    }
    let log_file = match options.activity_log.as_deref() {
        Some(path) => Some(activity::LogFile::open(path)?),
        None => None,
    };

    let client = Client::new(&options.socket);
    // Open the SSE stream first so no events between snapshot reads and live
    // updates can slip through, then verify connectivity by loading snapshots
    // before touching the terminal's alternate screen.
    let mut stream = client.event_stream(None);
    let initial = fetch_snapshot(&client).await?;
    // An empty ID (when the 7 initial GETs spanned a server restart) sends an
    // empty `Last-Event-ID`, which triggers `Frame::Reset` and a clean reload.
    stream.set_last_event(initial.last_event.clone());

    let mut state = State::new(log_file, options.no_color);
    state.apply_snapshot(initial);
    state.read_at_ms = Some(now_millis());

    let title_on = title_enabled(options.no_title);
    let initial_title = title_for_snapshot(state.server.as_ref(), &state.accounts);
    let mut title = TitleGuard::start(title_on, initial_title);
    let mut guard = TerminalGuard::enter()?;
    let mut input = InputReader::spawn();

    let result = event_loop(
        &client,
        &options,
        &mut stream,
        &mut state,
        &mut title,
        &mut guard.terminal,
        &mut input.rx,
    )
    .await;

    // Flush any pending debounced reorder edits before exiting cleanly.
    flush_pending_reorder(&client, &mut state, now_millis(), true).await;
    input.stop();
    drop(guard);
    drop(title);
    result
}

enum BackgroundResult {
    Probe(Result<ProbeStatus, tug_client::Error>),
    Warmup(Result<WarmupStatus, tug_client::Error>),
    ResetsRead {
        account: u64,
        result: Result<ResetReadReply, tug_client::Error>,
    },
    ResetsRedeem {
        account: u64,
        result: Result<ResetRedeemReply, tug_client::Error>,
    },
}

enum LoopEvent {
    Term(Option<TermEvent>),
    Background(Option<Box<BackgroundResult>>),
    Stream(StreamItem),
    Tick,
}

async fn next_loop_event(
    input_rx: &mut mpsc::UnboundedReceiver<TermEvent>,
    background_rx: &mut mpsc::UnboundedReceiver<BackgroundResult>,
    stream: &mut tug_client::EventStream,
    delay: Duration,
) -> LoopEvent {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    tokio::select! {
        event = input_rx.recv() => LoopEvent::Term(event),
        result = background_rx.recv() => LoopEvent::Background(result.map(Box::new)),
        item = stream.next() => LoopEvent::Stream(item),
        () = &mut sleep => LoopEvent::Tick,
    }
}

async fn event_loop(
    client: &Client,
    options: &Options,
    stream: &mut tug_client::EventStream,
    state: &mut State,
    title: &mut TitleGuard,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    input_rx: &mut mpsc::UnboundedReceiver<TermEvent>,
) -> Result<(), Error> {
    let (background_tx, mut background_rx) = mpsc::unbounded_channel::<BackgroundResult>();
    let mut last_force_repaint = Instant::now();
    render_once(terminal, state, false)?;

    loop {
        let delay = next_tick_delay(state, now_millis());
        match next_loop_event(input_rx, &mut background_rx, stream, delay).await {
            LoopEvent::Term(None) => break,
            LoopEvent::Term(Some(event)) => {
                if handle_term_event(
                    event,
                    client,
                    options,
                    state,
                    title,
                    terminal,
                    &background_tx,
                )
                .await?
                {
                    break;
                }
            }
            LoopEvent::Background(Some(result)) => {
                handle_background_result(*result, client, state, title).await;
                render_once(terminal, state, false)?;
            }
            LoopEvent::Background(None) => {}
            LoopEvent::Stream(item) => {
                handle_stream_item(item, client, state, title).await;
                render_once(terminal, state, false)?;
            }
            LoopEvent::Tick => {
                handle_tick(client, state, terminal, &mut last_force_repaint).await?;
            }
        }
    }
    Ok(())
}

async fn handle_tick(
    client: &Client,
    state: &mut State,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    last_force_repaint: &mut Instant,
) -> Result<(), Error> {
    let now_ms = now_millis();
    if !state.activity.active.is_empty() {
        state.tick_spinner();
    }
    flush_pending_reorder(client, state, now_ms, false).await;
    let force = last_force_repaint.elapsed() >= FORCE_REPAINT_INTERVAL;
    if force {
        *last_force_repaint = Instant::now();
    }
    render_once(terminal, state, force)
}

async fn handle_term_event(
    event: TermEvent,
    client: &Client,
    options: &Options,
    state: &mut State,
    title: &mut TitleGuard,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    background_tx: &mpsc::UnboundedSender<BackgroundResult>,
) -> Result<bool, Error> {
    let now_ms = now_millis();
    match event {
        TermEvent::Key(key) => {
            let effects = handle_key(state, key, now_ms);
            for effect in effects {
                if matches!(effect, Effect::Quit) {
                    return Ok(true);
                }
                run_effect(effect, client, options, state, now_ms, background_tx).await;
            }
            title.update(title_for_snapshot(state.server.as_ref(), &state.accounts));
            render_once(terminal, state, false)?;
        }
        TermEvent::Paste(text) => {
            handle_paste(state, &text);
            render_once(terminal, state, false)?;
        }
        TermEvent::Resize(_, _) => {
            render_once(terminal, state, true)?;
        }
        TermEvent::FocusGained | TermEvent::FocusLost | TermEvent::Mouse(_) => {}
    }
    Ok(false)
}

async fn handle_stream_item(
    item: StreamItem,
    client: &Client,
    state: &mut State,
    title: &mut TitleGuard,
) {
    let now_ms = now_millis();
    match item {
        StreamItem::Disconnected => {
            state.mark_disconnected(now_ms);
        }
        StreamItem::Reconnected => {
            state.mark_reconnected(now_ms);
            refresh_snapshots(client, state, title).await;
        }
        StreamItem::Frame(frame) => match *frame {
            Frame::Reset => {
                state.handle_reset(now_ms);
                refresh_snapshots(client, state, title).await;
            }
            Frame::Hello(_) => {
                state.mark_reconnected(now_ms);
            }
            Frame::Event(event) => {
                let outcome = state.apply_event(&event, now_ms);
                if let Some(sign_in_id) = outcome.sign_in_ended {
                    check_sign_in_completion(client, state, sign_in_id, now_ms).await;
                }
                if outcome.needs_refresh {
                    refresh_snapshots(client, state, title).await;
                }
            }
            _ => {}
        },
        _ => {}
    }
}

async fn run_effect(
    effect: Effect,
    client: &Client,
    options: &Options,
    state: &mut State,
    now_ms: i64,
    background_tx: &mpsc::UnboundedSender<BackgroundResult>,
) {
    match effect {
        Effect::Quit => {}
        Effect::SwitchAccount(id) => run_switch(client, state, id, now_ms).await,
        Effect::SetAccountDisabled { account, disabled } => {
            run_set_disabled(client, state, account, disabled, now_ms).await;
        }
        Effect::SetAccountCordoned { account, cordoned } => {
            run_set_cordoned(client, state, account, cordoned, now_ms).await;
        }
        Effect::RemoveAccount(id) => run_remove(client, state, id, now_ms).await,
        Effect::RemoveRule(id) => run_remove_rule(client, state, &id, now_ms).await,
        Effect::ReloadConfig => run_reload(client, state, now_ms).await,
        Effect::ProbeNow => spawn_probe(client, background_tx),
        Effect::WarmupNow => spawn_warmup(client, background_tx),
        Effect::ReadResets(account) => spawn_resets_read(client, account, background_tx),
        Effect::RedeemReset {
            account,
            grant_id,
            force,
        } => spawn_resets_redeem(client, account, grant_id, force, background_tx),
        Effect::PatchSettings(edits) => run_patch_settings(client, state, edits, now_ms).await,
        other @ (Effect::StartBrowserSignIn(_)
        | Effect::ImportCodexStoredLogin
        | Effect::SubmitSignInCode { .. }
        | Effect::CancelSignIn(_)
        | Effect::CopySignInUrl(_)) => {
            run_sign_in_effect(other, client, options, state, now_ms).await;
        }
    }
}

fn spawn_probe(client: &Client, background_tx: &mpsc::UnboundedSender<BackgroundResult>) {
    let client = client.clone();
    let tx = background_tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(BackgroundResult::Probe(client.probe().await));
    });
}

fn spawn_warmup(client: &Client, background_tx: &mpsc::UnboundedSender<BackgroundResult>) {
    let client = client.clone();
    let tx = background_tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(BackgroundResult::Warmup(client.warmup_now().await));
    });
}

fn spawn_resets_read(
    client: &Client,
    account: u64,
    background_tx: &mpsc::UnboundedSender<BackgroundResult>,
) {
    let client = client.clone();
    let tx = background_tx.clone();
    tokio::spawn(async move {
        let result = client.resets_read(account).await;
        let _ = tx.send(BackgroundResult::ResetsRead { account, result });
    });
}

fn spawn_resets_redeem(
    client: &Client,
    account: u64,
    grant_id: String,
    force: bool,
    background_tx: &mpsc::UnboundedSender<BackgroundResult>,
) {
    let client = client.clone();
    let tx = background_tx.clone();
    tokio::spawn(async move {
        let result = client.resets_redeem(account, &grant_id, force).await;
        let _ = tx.send(BackgroundResult::ResetsRedeem { account, result });
    });
}

async fn handle_background_result(
    result: BackgroundResult,
    client: &Client,
    state: &mut State,
    title: &mut TitleGuard,
) {
    let now_ms = now_millis();
    match result {
        BackgroundResult::Probe(res) => {
            state.probe_running = false;
            match res {
                Ok(_) => refresh_snapshots(client, state, title).await,
                Err(err) => push_client_error(state, now_ms, "probe failed", &err),
            }
        }
        BackgroundResult::Warmup(res) => {
            state.warmup_running = false;
            match res {
                Ok(_) => refresh_snapshots(client, state, title).await,
                Err(err) => push_client_error(state, now_ms, "warm-up failed", &err),
            }
        }
        BackgroundResult::ResetsRead { account, result } => {
            handle_resets_read_done(account, result, client, state, title, now_ms).await;
        }
        BackgroundResult::ResetsRedeem { account, result } => {
            handle_resets_redeem_done(account, result, client, state, title, now_ms).await;
        }
    }
}

async fn handle_resets_read_done(
    account: u64,
    result: Result<ResetReadReply, tug_client::Error>,
    client: &Client,
    state: &mut State,
    title: &mut TitleGuard,
    now_ms: i64,
) {
    if state.resets_reading == Some(account) {
        state.resets_reading = None;
    }
    match result {
        Ok(reply) => {
            let name = reply.account.name.as_ref().map_or_else(
                || format!("acct#{account}"),
                |n| sanitize_line(n.as_str(), 64),
            );
            let screen = if reply.read {
                format!("read banked resets for {name}")
            } else {
                format!("banked resets for {name} served from cache")
            };
            state.set_account_reset_details(account, reply.details, reply.readable_at);
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Info,
                screen,
                Some(&format!("read banked resets for acct#{account}")),
            );
            refresh_snapshots(client, state, title).await;
        }
        Err(err) => push_client_error(state, now_ms, "read resets failed", &err),
    }
}

async fn handle_resets_redeem_done(
    account: u64,
    result: Result<ResetRedeemReply, tug_client::Error>,
    client: &Client,
    state: &mut State,
    title: &mut TitleGuard,
    now_ms: i64,
) {
    if state.resets_redeeming == Some(account) {
        state.resets_redeeming = None;
    }
    match result {
        Ok(reply) => {
            let level = if reply.redeemed {
                NoticeLevel::Good
            } else {
                NoticeLevel::Warn
            };
            let msg = sanitize_line(reply.message.as_str(), 120);
            state.activity.push_notice(
                now_ms,
                level,
                msg,
                Some(&format!(
                    "redeem banked reset on acct#{account} (redeemed={})",
                    reply.redeemed
                )),
            );
            refresh_snapshots(client, state, title).await;
        }
        Err(err) => push_client_error(state, now_ms, "redeem failed", &err),
    }
}

async fn run_sign_in_effect(
    effect: Effect,
    client: &Client,
    options: &Options,
    state: &mut State,
    now_ms: i64,
) {
    match effect {
        Effect::StartBrowserSignIn(provider) => {
            run_start_sign_in(client, state, provider, now_ms).await;
        }
        Effect::ImportCodexStoredLogin => run_codex_import(client, options, state, now_ms).await,
        Effect::SubmitSignInCode { sign_in_id, code } => {
            run_submit_code(client, state, sign_in_id, code, now_ms).await;
        }
        Effect::CancelSignIn(sign_in_id) => {
            let _ = client.cancel_sign_in(sign_in_id).await;
        }
        Effect::CopySignInUrl(url) => {
            write_clipboard(&url);
        }
        Effect::Quit
        | Effect::SwitchAccount(_)
        | Effect::SetAccountDisabled { .. }
        | Effect::SetAccountCordoned { .. }
        | Effect::RemoveAccount(_)
        | Effect::RemoveRule(_)
        | Effect::ReloadConfig
        | Effect::ProbeNow
        | Effect::WarmupNow
        | Effect::ReadResets(_)
        | Effect::RedeemReset { .. }
        | Effect::PatchSettings(_) => {}
    }
}

async fn run_switch(client: &Client, state: &mut State, id: u64, now_ms: i64) {
    match client.switch_account(id).await {
        Ok(sw) => {
            let msg = if sw.eligible {
                format!("switched to {}", sw.account.name)
            } else {
                format!("switched to {} · it can't serve yet", sw.account.name)
            };
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                msg,
                Some(&format!("switched to acct#{id}")),
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "switch failed", &err),
    }
}

async fn run_set_disabled(
    client: &Client,
    state: &mut State,
    account: u64,
    disabled: bool,
    now_ms: i64,
) {
    let res = if disabled {
        client.disable_account(account).await
    } else {
        client.enable_account(account).await
    };
    match res {
        Ok(acct) => {
            let verb = if disabled { "Disabled" } else { "Enabled" };
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                format!("{verb} {}", acct.name),
                Some(&format!("{} acct#{account}", verb.to_ascii_lowercase())),
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "update failed", &err),
    }
}

async fn run_set_cordoned(
    client: &Client,
    state: &mut State,
    account: u64,
    cordoned: bool,
    now_ms: i64,
) {
    let res = if cordoned {
        client.cordon_account(account).await
    } else {
        client.uncordon_account(account).await
    };
    match res {
        Ok(done) => {
            let name = sanitize_line(done.account.name.as_str(), 64);
            let (screen, log) = if done.cordoned {
                (
                    format!("cordoned {name} · {} conversations left", done.remaining),
                    format!("cordoned acct#{account}"),
                )
            } else {
                (
                    format!("uncordoned {name}"),
                    format!("uncordoned acct#{account}"),
                )
            };
            state
                .activity
                .push_notice(now_ms, NoticeLevel::Good, screen, Some(&log));
            if done.cordoned && done.in_service == 0 {
                state.activity.push_notice(
                    now_ms,
                    NoticeLevel::Warn,
                    format!(
                        "no {} account left for new conversations",
                        provider_label(done.account.provider)
                    ),
                    None,
                );
            }
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "cordon failed", &err),
    }
}

async fn run_remove_rule(client: &Client, state: &mut State, id: &str, now_ms: i64) {
    match client.remove_rule(id).await {
        Ok(()) => {
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                "removed the rule".to_owned(),
                None,
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "remove failed", &err),
    }
}

async fn run_remove(client: &Client, state: &mut State, id: u64, now_ms: i64) {
    match client.remove_account(id).await {
        Ok(rem) => {
            let label = rem
                .account
                .name
                .as_ref()
                .map_or_else(|| format!("acct#{id}"), |n| n.as_str().to_owned());
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                format!("Removed {label}"),
                Some(&format!("removed acct#{id}")),
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "remove failed", &err),
    }
}

async fn run_reload(client: &Client, state: &mut State, now_ms: i64) {
    match client.reload().await {
        Ok(_) => {
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                "config reloaded".to_owned(),
                Some("config reloaded"),
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "reload failed", &err),
    }
}

async fn run_patch_settings(
    client: &Client,
    state: &mut State,
    edits: Vec<tug_protocol::SettingsEdit>,
    now_ms: i64,
) {
    if let Err(err) = client.edit_settings(&SettingsPatch { edits }).await {
        push_client_error(state, now_ms, "couldn't save the setting", &err);
    } else {
        let _ = apply_fresh_snapshot(client, state).await;
    }
}

async fn run_start_sign_in(client: &Client, state: &mut State, provider: Provider, now_ms: i64) {
    let req = NewSignIn {
        provider: Some(provider),
        name: None,
        method: SignInMethod::Browser,
        routing: None,
    };
    match client.start_sign_in(&req).await {
        Ok(started) => {
            // Prefer `started.url` over `started.browser_url`: the manual link
            // works from any device, including over SSH.
            let url = started
                .url
                .or(started.browser_url)
                .map_or_else(String::new, |s| s.expose().to_owned());
            let notice = if !url.is_empty() && write_clipboard(&url) {
                Some("URL copied to clipboard (press c to copy again)".to_owned())
            } else {
                None
            };
            state.mode = Mode::SignIn(SignInUi {
                sign_in_id: started.sign_in.id,
                provider,
                url,
                input: String::new(),
                notice,
            });
        }
        Err(err) => push_client_error(state, now_ms, "couldn't start the sign-in", &err),
    }
}

fn write_clipboard(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let seq = crate::osc::clipboard_sequence(url, in_tmux);
    let mut out = io::stdout();
    out.write_all(seq.as_bytes()).is_ok() && out.flush().is_ok()
}

async fn run_submit_code(
    client: &Client,
    state: &mut State,
    sign_in_id: u64,
    code: String,
    now_ms: i64,
) {
    let body = PastedCode {
        text: Secret::new(code),
    };
    match client.submit_code(sign_in_id, &body).await {
        Ok(_) => {
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => {
            if let Mode::SignIn(ref mut ui) = state.mode {
                ui.notice = Some(err.to_string());
            } else {
                push_client_error(state, now_ms, "couldn't submit the code", &err);
            }
        }
    }
}

async fn run_codex_import(client: &Client, options: &Options, state: &mut State, now_ms: i64) {
    let Some(importer) = options.codex_importer.as_ref() else {
        state.activity.push_notice(
            now_ms,
            NoticeLevel::Warn,
            "can't import the Codex login from here · run `tug import codex`".to_owned(),
            None,
        );
        return;
    };
    let imported = match importer() {
        Ok(pair) => pair,
        Err(msg) => {
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Error,
                format!("Codex import failed: {msg}"),
                Some("import codex failed"),
            );
            return;
        }
    };
    let req = NewSignIn {
        provider: Some(Provider::Codex),
        name: None,
        method: SignInMethod::Credential {
            credential: imported.credential,
            identity: imported.identity.map(Box::new),
        },
        routing: None,
    };
    match client.start_sign_in(&req).await {
        Ok(started) => {
            state.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                format!("started the Codex import (sign-in #{})", started.sign_in.id),
                Some("started codex import"),
            );
            let _ = apply_fresh_snapshot(client, state).await;
        }
        Err(err) => push_client_error(state, now_ms, "Codex import failed", &err),
    }
}

async fn check_sign_in_completion(
    client: &Client,
    state: &mut State,
    sign_in_id: u64,
    now_ms: i64,
) {
    let matching = matches!(&state.mode, Mode::SignIn(ui) if ui.sign_in_id == sign_in_id);
    if !matching {
        return;
    }
    match client.sign_in(sign_in_id).await {
        Ok(si) => match si.state {
            SignInState::SignedIn { account, .. } => {
                state.mode = Mode::Dashboard;
                state.activity.push_notice(
                    now_ms,
                    NoticeLevel::Good,
                    format!("signed in {}", account.name),
                    Some(&format!("signed in acct#{}", account.id)),
                );
            }
            SignInState::Failed { detail, .. } => {
                if let Mode::SignIn(ref mut ui) = state.mode {
                    ui.notice = Some(
                        detail
                            .as_ref()
                            .map_or_else(|| "sign-in failed".to_owned(), |d| d.as_str().to_owned()),
                    );
                }
            }
            SignInState::Cancelled => {
                state.mode = Mode::Dashboard;
            }
            SignInState::Waiting { .. }
            | SignInState::Finishing { .. }
            | SignInState::Unknown
            | _ => {}
        },
        Err(_) => {
            state.mode = Mode::Dashboard;
        }
    }
}

async fn flush_pending_reorder(client: &Client, state: &mut State, now_ms: i64, force: bool) {
    let batches = state.take_reorder_batches(now_ms, force);
    for edits in batches {
        if let Err(err) = client.edit_settings(&SettingsPatch { edits }).await {
            push_client_error(state, now_ms, "couldn't save the new order", &err);
            break;
        }
    }
}

async fn refresh_snapshots(client: &Client, state: &mut State, title: &mut TitleGuard) {
    if apply_fresh_snapshot(client, state).await.is_ok() {
        title.update(title_for_snapshot(state.server.as_ref(), &state.accounts));
    }
}

async fn apply_fresh_snapshot(client: &Client, state: &mut State) -> Result<(), Error> {
    let snap = fetch_snapshot(client).await?;
    state.apply_snapshot(snap);
    state.read_at_ms = Some(now_millis());
    Ok(())
}

/// Fetches all 7 control-plane snapshots (plus best-effort 7d per-account
/// usage) for the dashboard.
async fn fetch_snapshot(client: &Client) -> Result<Snapshot, Error> {
    let usage_fut = async {
        client
            .usage(
                UsageGroupBy::Account,
                UsageWindow::SevenDay,
                None,
                Some(100),
            )
            .await
            .ok()
    };
    let resets_fut = async { client.resets().await.ok() };
    let (core_res, usage_opt, resets) = tokio::join!(
        async {
            tokio::try_join!(
                client.server(),
                client.accounts(),
                client.sessions(None),
                client.rules(),
                client.routes_preview(),
                client.settings(),
                client.quota(),
            )
        },
        usage_fut,
        resets_fut,
    );
    let (server, accounts, sessions, rules, routes, settings, quota) = core_res?;
    let mut account_usage = std::collections::HashMap::new();
    if let Some(summary) = usage_opt {
        for row in summary.rows {
            if let Ok(id) = row.key.as_str().parse::<u64>() {
                account_usage.insert(id, row.totals);
            }
        }
    }
    let last_event = snapshot_event_id(&[
        server.last_event.as_str(),
        accounts.last_event.as_str(),
        sessions.last_event.as_str(),
        rules.last_event.as_str(),
        routes.last_event.as_str(),
        settings.last_event.as_str(),
        quota.last_event.as_str(),
    ]);
    Ok(Snapshot {
        server,
        accounts: accounts.accounts,
        sessions: sessions.sessions,
        rules: rules.rules,
        routes: routes.routes,
        settings,
        quota,
        account_usage,
        resets,
        last_event,
    })
}

/// Earliest event ID across the concurrent snapshot replies when all belong to
/// one server run, or empty if replies span a server restart or carry no valid
/// ID. Using the minimum ensures startup SSE replay delivers any event that
/// landed between the first and last snapshot GET.
fn snapshot_event_id(ids: &[&str]) -> String {
    let mut run: Option<&str> = None;
    let mut earliest: Option<(u64, &str)> = None;
    for &id in ids {
        let Some((r, seq)) = crate::state::parse_event_id(id) else {
            continue;
        };
        match run {
            None => run = Some(r),
            Some(prev) if prev != r => return String::new(),
            Some(_) => {}
        }
        if earliest.is_none_or(|(best, _)| seq < best) {
            earliest = Some((seq, id));
        }
    }
    earliest.map_or_else(String::new, |(_, id)| id.to_owned())
}

fn next_tick_delay(state: &State, now_ms: i64) -> Duration {
    if let Some(pending) = state.pending_reorder.as_ref() {
        let elapsed = now_ms.saturating_sub(pending.dirty_at_ms);
        let rem = REORDER_DEBOUNCE_MS.saturating_sub(elapsed).max(10) as u64;
        return Duration::from_millis(rem);
    }
    let bg_busy = state.probe_running
        || state.warmup_running
        || state.resets_reading.is_some()
        || state.resets_redeeming.is_some();
    if !state.activity.active.is_empty() || bg_busy {
        SPIN_INTERVAL
    } else {
        IDLE_INTERVAL
    }
}

fn push_client_error(state: &mut State, now_ms: i64, prefix: &str, err: &tug_client::Error) {
    state.activity.push_notice(
        now_ms,
        NoticeLevel::Error,
        format!("{prefix}: {err}"),
        Some(&prefix.to_ascii_lowercase()),
    );
}

fn render_once(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    state: &State,
    clear_first: bool,
) -> Result<(), Error> {
    if clear_first {
        terminal.clear().map_err(Error::Terminal)?;
    }
    let now_ms = now_millis();
    terminal
        .draw(|frame| draw(frame, state, now_ms))
        .map_err(Error::Terminal)?;
    Ok(())
}

fn now_millis() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

/// RAII terminal guard that always restores raw mode, alternate screen,
/// bracketed paste, and cursor visibility on drop.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self, Error> {
        enable_raw_mode().map_err(Error::Terminal)?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(Error::Terminal(err));
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let mut out = io::stdout();
                let _ = execute!(out, DisableBracketedPaste, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                return Err(Error::Terminal(err));
            }
        };
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

/// Background blocking stdin event reader shut down cleanly via [`AtomicBool`].
struct InputReader {
    rx: mpsc::UnboundedReceiver<TermEvent>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl InputReader {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match event::poll(INPUT_POLL_STEP) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            rx,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::snapshot_event_id;

    #[test]
    fn snapshot_event_id_picks_earliest_in_run_and_clears_on_mixed_runs() {
        assert_eq!(snapshot_event_id(&["r1:12", "r1:10", "r1:11"]), "r1:10");
        assert_eq!(snapshot_event_id(&["", "r1:5", "bad"]), "r1:5");
        assert_eq!(snapshot_event_id(&["r1:99", "r2:1"]), "");
        assert_eq!(snapshot_event_id(&["", "bad"]), "");
    }
}
