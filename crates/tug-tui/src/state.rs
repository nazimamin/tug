//! Client-side dashboard state for `tug-tui`.
//!
//! Manages API snapshots, SSE replay deduplication and event application,
//! account sorting and debounced reordering, pool and feed cursors, and modal
//! screen state.

use std::collections::HashMap;

use tug_protocol::{
    Account, AccountErrorCode, AccountResetDetails, AccountResets, AccountSort, AdvisorEligibility,
    ClientMode, Event, EventKind, EventLogging, Provider, QuotaSummary, ResetsSnapshot,
    RoutePreview, Rule, RuleColor, RuleScope, ServerState, Session, Settings, SettingsEdit, SxMode,
    ThresholdKey, Timestamp, UsageTotals,
};

use crate::activity::{self, ActiveFlight, NoticeLevel, RequestRow};
use crate::text::{format_clock_utc, sanitize_line};

/// Debounce delay before flushing `display_order` edits.
pub const REORDER_DEBOUNCE_MS: i64 = 400;
/// Maximum edits per `PATCH /v1/settings` batch (`MOST_EDITS` in `tug-api`).
pub const MAX_PATCH_EDITS: usize = 8;

/// All snapshots fetched together on startup, `Frame::Reset`, or reconnect.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// `GET /v1/server`.
    pub server: ServerState,
    /// `GET /v1/accounts`.
    pub accounts: Vec<Account>,
    /// `GET /v1/sessions`.
    pub sessions: Vec<Session>,
    /// `GET /v1/rules`.
    pub rules: Vec<Rule>,
    /// `GET /v1/routes/preview`.
    pub routes: Vec<RoutePreview>,
    /// `GET /v1/settings`.
    pub settings: Settings,
    /// `GET /v1/quota`.
    pub quota: QuotaSummary,
    /// Per-account 7-day usage totals from `GET /v1/usage?by=account&window=7d`.
    pub account_usage: HashMap<u64, UsageTotals>,
    /// Cached banked resets snapshot from `GET /v1/resets`, when supported.
    pub resets: Option<ResetsSnapshot>,
    /// Latest `last_event` observed across the snapshot calls.
    pub last_event: String,
}

/// Which pane holds the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The pool of accounts.
    #[default]
    Pool,
    /// The feed under the detail pane.
    Feed,
}

/// What the feed shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    /// Requests and notices, newest first (`1`).
    #[default]
    Activity,
    /// The sessions the server knows (`2`).
    Sessions,
    /// Every rule that can decide a request (`3`).
    Rules,
}

impl View {
    /// All views, in the order of their keys.
    pub const ALL: [View; 3] = [View::Activity, View::Sessions, View::Rules];

    /// The view's name as the feed's title names it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Sessions => "sessions",
            Self::Rules => "rules",
        }
    }
}

/// Screen or sheet over the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The dashboard, keys acting on the row under the cursor.
    Dashboard,
    /// The send sheet for one account, in the detail pane.
    Send(SendUi),
    /// The banked resets inspect/redeem sheet for one account, in the detail pane.
    Resets(ResetsUi),
    /// A confirmation question, in the detail pane.
    Confirm(Confirm),
    /// The keys of the pane in focus.
    Help,
    /// The settings screen (`g`).
    Settings(SettingsUi),
    /// Add-account provider/method chooser.
    AddAccount(ListUi),
    /// Active browser OAuth sign-in panel (URL + paste input).
    SignIn(SignInUi),
    /// Footer text prompt over its parent screen.
    Prompt(PromptUi),
}

/// State of the send sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendUi {
    /// The account traffic would move to.
    pub account: u64,
    /// The highlighted choice.
    pub choice: usize,
}

/// State of the banked resets sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetsUi {
    /// The account whose banked resets are shown.
    pub account: u64,
    /// Highlighted grant row index.
    pub choice: usize,
}

/// What a confirmation acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    /// Remove an account, by ID.
    RemoveAccount(u64),
    /// Remove a rule, by its ID in `GET /v1/rules`.
    RemoveRule(String),
    /// Redeem one banked reset grant or Codex reset credit.
    RedeemReset {
        /// Target account ID.
        account: u64,
        /// Upstream grant or credit ID.
        grant_id: String,
        /// Human-readable grant label for the prompt.
        label: String,
        /// Override an active fleet hold when `true`.
        force: bool,
    },
}

/// State of the settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SettingsUi {
    /// Focused row index in [`SETTINGS_ITEMS`].
    pub cursor: usize,
}

/// Cursor state for the add-account chooser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListUi {
    /// Focused row index.
    pub cursor: usize,
}

/// State while a browser OAuth sign-in is in progress inside the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInUi {
    /// Server-assigned sign-in ID.
    pub sign_in_id: u64,
    /// Provider being signed in.
    pub provider: Provider,
    /// Sign-in authorization URL to open or copy.
    pub url: String,
    /// Pasted code or redirect URL typed by the user.
    pub input: String,
    /// Optional status or refusal message.
    pub notice: Option<String>,
}

/// Which setting or wizard field a footer prompt is collecting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// Whole pool switch threshold percentage (`1..=100`).
    SwitchThreshold,
    /// Width of the sessions view's title column (`6..=64`).
    SessionTitlesWidth,
    /// Step 1 of adding a standing route: rule name.
    NewRouteName,
    /// Step 2 of adding a standing route: comma-separated model globs.
    NewRoutePatterns {
        /// Rule name from step 1.
        name: String,
    },
    /// Step 3 of adding a standing route: optional color name.
    NewRouteColor {
        /// Rule name from step 1.
        name: String,
        /// Model patterns from step 2.
        patterns: Vec<String>,
    },
    /// Adding a standing `model.never` blocked pattern.
    NewBlockedModel,
}

/// Which screen returns to view when a footer prompt closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptReturn {
    /// Return to Settings.
    Settings,
    /// Return to the dashboard (the rules view).
    Dashboard,
}

/// Footer text prompt state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptUi {
    /// Prompt label shown before the input buffer.
    pub label: String,
    /// Current user input.
    pub buffer: String,
    /// Optional validation error message.
    pub error: Option<String>,
    /// What confirming this prompt submits.
    pub kind: PromptKind,
    /// Screen rendered behind the prompt and restored on close.
    pub return_to: PromptReturn,
}

/// Pending debounced `display_order` edits (`400 ms` debounce).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReorder {
    /// Timestamp of the latest move (Unix ms).
    pub dirty_at_ms: i64,
    /// `(account_id, display_order)` pairs to write.
    pub edits: Vec<(u64, i32)>,
}

/// One row on the settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingItem {
    /// Pool default switch threshold (%).
    SwitchThreshold,
    /// Account sort order (`display.account_sort`).
    AccountSort,
    /// Prefer soonest weekly reset (`pool.prefer_soonest_weekly_reset`).
    PreferSoonestWeeklyReset,
    /// Switch on 5-hour session reset (`pool.switch_on_session_reset`).
    SwitchOnSessionReset,
    /// Advisor eligibility (`pool.advisor_eligibility`).
    AdvisorEligibility,
    /// Default launch client mode (`proxy.default_client_mode`).
    DefaultClientMode,
    /// Leave desktop traffic tunnelled untouched (`proxy.terminal_only`).
    TerminalOnly,
    /// Telemetry event logging policy (`proxy.event_logging`).
    EventLogging,
    /// Enable reading session titles (`proxy.session_titles.enabled`).
    SessionTitlesEnabled,
    /// Width of the sessions view's title column (`proxy.session_titles.width`).
    SessionTitlesWidth,
    /// Active fleet upstream HTTP proxy (`proxy.upstream_proxy`, masked).
    UpstreamProxy,
    /// Active fleet upstream proxy bypass list (`proxy.no_proxy`).
    NoProxy,
    /// `sx.org` residential proxy mode (`sx.mode`).
    SxMode,
    /// Add a Claude or Codex account.
    AddAccount,
}

/// Ordered items displayed on the settings screen.
pub const SETTINGS_ITEMS: [SettingItem; 14] = [
    SettingItem::SwitchThreshold,
    SettingItem::AccountSort,
    SettingItem::PreferSoonestWeeklyReset,
    SettingItem::SwitchOnSessionReset,
    SettingItem::AdvisorEligibility,
    SettingItem::DefaultClientMode,
    SettingItem::TerminalOnly,
    SettingItem::EventLogging,
    SettingItem::SessionTitlesEnabled,
    SettingItem::SessionTitlesWidth,
    SettingItem::UpstreamProxy,
    SettingItem::NoProxy,
    SettingItem::SxMode,
    SettingItem::AddAccount,
];

/// Outcome of applying one SSE event to [`State`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventOutcome {
    /// Event was already reflected by the current snapshot cursor and skipped.
    pub skipped: bool,
    /// Caller should refresh snapshots from the control API.
    pub needs_refresh: bool,
    /// Active sign-in finished. Callers should inspect this sign-in ID.
    pub sign_in_ended: Option<u64>,
}

/// Complete client-side dashboard state.
#[derive(Debug)]
pub struct State {
    /// Latest `GET /v1/server` snapshot.
    pub server: Option<ServerState>,
    /// Latest `GET /v1/accounts` snapshot.
    pub accounts: Vec<Account>,
    /// Latest `GET /v1/sessions` snapshot.
    pub sessions: Vec<Session>,
    /// Latest `GET /v1/rules` snapshot.
    pub rules: Vec<Rule>,
    /// Latest `GET /v1/routes/preview` snapshot.
    pub routes: Vec<RoutePreview>,
    /// Latest `GET /v1/settings` snapshot.
    pub settings: Option<Settings>,
    /// Latest `GET /v1/quota` snapshot.
    pub quota: Option<QuotaSummary>,
    /// Latest per-account 7-day usage totals keyed by account ID.
    pub account_usage: HashMap<u64, UsageTotals>,
    /// Latest `GET /v1/resets` snapshot, when supported by the server.
    pub resets: Option<ResetsSnapshot>,
    /// When the latest snapshot was read (Unix ms), set by the runtime.
    pub read_at_ms: Option<i64>,
    /// Whether the SSE connection to `tug serve` is currently live.
    pub connected: bool,
    /// Whether the current disconnect outage was already logged once.
    disconnected_logged: bool,
    /// Run ID from the latest applied snapshot or event ID.
    cursor_run: Option<String>,
    /// Monotonic sequence number from the latest applied snapshot or event ID.
    cursor_seq: u64,
    /// Highest `server.last_event` sequence in `cursor_run` observed with
    /// `server.counts.requests_in_flight == 0`. Once `cursor_seq` catches up
    /// to this sequence, any active flight started at or before it is pruned.
    zero_in_flight_seq: Option<u64>,
    /// Live activity feed and optional `--activity-log` file writer.
    pub activity: activity::Feed,
    /// Spinner animation frame index (`0..10`).
    pub spinner_frame: usize,
    /// Whether color styling is disabled (`NO_COLOR` or `--no-color`).
    pub no_color: bool,
    /// Active screen / sheet.
    pub mode: Mode,
    /// Which pane holds the keys.
    pub focus: Focus,
    /// What the feed shows.
    pub view: View,
    /// The account under the pool's cursor, by ID.
    pub selected_account: Option<u64>,
    /// The session under the sessions view's cursor, by ID.
    pub selected_session: Option<String>,
    /// The rule under the rules view's cursor, by ID.
    pub selected_rule: Option<String>,
    /// Whether the account under the cursor is grabbed to move.
    pub grabbed: bool,
    /// Debounced account reorder edits waiting to flush.
    pub pending_reorder: Option<PendingReorder>,
    /// Whether an on-demand `POST /v1/probe` task is running in the background.
    pub probe_running: bool,
    /// Whether an on-demand `POST /v1/warmup` task is running in the background.
    pub warmup_running: bool,
    /// Account currently undergoing `POST /v1/resets/read`, if any.
    pub resets_reading: Option<u64>,
    /// Account currently undergoing `POST /v1/resets/redeem`, if any.
    pub resets_redeeming: Option<u64>,
}

impl State {
    /// Builds an empty dashboard state before the first snapshot arrives.
    #[must_use]
    pub fn new(activity_log: Option<activity::LogFile>, no_color: bool) -> Self {
        Self {
            server: None,
            accounts: Vec::new(),
            sessions: Vec::new(),
            rules: Vec::new(),
            routes: Vec::new(),
            settings: None,
            quota: None,
            account_usage: HashMap::new(),
            resets: None,
            read_at_ms: None,
            connected: true,
            disconnected_logged: false,
            cursor_run: None,
            cursor_seq: 0,
            zero_in_flight_seq: None,
            activity: activity::Feed::new(activity_log),
            spinner_frame: 0,
            no_color,
            mode: Mode::Dashboard,
            focus: Focus::Pool,
            view: View::Activity,
            selected_account: None,
            selected_session: None,
            selected_rule: None,
            grabbed: false,
            pending_reorder: None,
            probe_running: false,
            warmup_running: false,
            resets_reading: None,
            resets_redeeming: None,
        }
    }

    /// Replaces snapshots with freshly fetched API state.
    ///
    /// Initializes the deduplication cursor on the first snapshot, after
    /// `Frame::Reset`, or when the server run changes. Never advances
    /// `cursor_seq` within the same run so queued SSE events (such as
    /// `RequestFinished` and notices) are not skipped.
    pub fn apply_snapshot(&mut self, snap: Snapshot) {
        self.sync_cursor_to_snapshot(&snap.last_event);
        self.note_server_in_flight(&snap.server);
        self.server = Some(snap.server);
        self.accounts = snap.accounts;
        self.sessions = snap.sessions;
        self.rules = snap.rules;
        self.routes = snap.routes;
        self.settings = Some(snap.settings);
        self.quota = Some(snap.quota);
        self.account_usage = snap.account_usage;
        if snap.resets.is_some() {
            self.resets = snap.resets;
        }
        self.prune_stale_flights();
        self.settle_cursors();
    }

    /// Cached banked-reset entry for `account_id`, if present in [`Self::resets`].
    #[must_use]
    pub fn account_resets(&self, account_id: u64) -> Option<&AccountResets> {
        self.resets
            .as_ref()?
            .accounts
            .iter()
            .find(|entry| entry.account.id == account_id)
    }

    /// Active fleet-hold deadline (Unix ms) for `provider` at `now_ms`, if any.
    #[must_use]
    pub fn active_fleet_hold(&self, provider: Provider, now_ms: i64) -> Option<i64> {
        let snap = self.resets.as_ref()?;
        let ts = match provider {
            Provider::Anthropic => snap.claude_fleet_hold_until,
            Provider::Codex => snap.codex_fleet_hold_until,
            Provider::Unknown | _ => None,
        }?;
        let ms = ts.unix_millis();
        (ms > now_ms).then_some(ms)
    }

    /// Updates the cached reset details for `account_id` immediately after a
    /// `POST /v1/resets/read` reply.
    pub fn set_account_reset_details(
        &mut self,
        account_id: u64,
        details: Option<AccountResetDetails>,
        readable_at: Option<Timestamp>,
    ) {
        let Some(snap) = self.resets.as_mut() else {
            return;
        };
        if let Some(entry) = snap
            .accounts
            .iter_mut()
            .find(|entry| entry.account.id == account_id)
        {
            entry.details = details;
            entry.readable_at = readable_at;
        }
    }

    /// Marks the SSE link down, logging a disconnect notice at most once per
    /// outage while retaining the last snapshot.
    pub fn mark_disconnected(&mut self, now_ms: i64) {
        self.connected = false;
        self.grabbed = false;
        self.probe_running = false;
        self.warmup_running = false;
        self.resets_reading = None;
        self.resets_redeeming = None;
        // A sheet or a question cannot be applied while the server is away.
        if matches!(
            self.mode,
            Mode::Send(_) | Mode::Resets(_) | Mode::Confirm(_)
        ) {
            self.mode = Mode::Dashboard;
        }
        if !self.disconnected_logged {
            self.disconnected_logged = true;
            self.activity.push_notice(
                now_ms,
                NoticeLevel::Error,
                "lost the server · retrying".to_owned(),
                Some("disconnected from tug serve"),
            );
        }
    }

    /// Marks the SSE link restored, logging a reconnect notice once on return.
    pub fn mark_reconnected(&mut self, now_ms: i64) {
        let was_down = !self.connected || self.disconnected_logged;
        self.connected = true;
        self.disconnected_logged = false;
        if was_down {
            self.activity.push_notice(
                now_ms,
                NoticeLevel::Good,
                "server is back".to_owned(),
                Some("reconnected to tug serve"),
            );
        }
    }

    /// Clears stale active spinners and resets the deduplication cursor when a
    /// `Frame::Reset` arrives (server restarted or event ring wrapped).
    pub fn handle_reset(&mut self, now_ms: i64) {
        self.cursor_run = None;
        self.cursor_seq = 0;
        self.zero_in_flight_seq = None;
        self.activity.clear_active();
        self.activity.push_notice(
            now_ms,
            NoticeLevel::Info,
            "event stream restarted · reloading the pool".to_owned(),
            Some("stream reset"),
        );
    }

    /// Advances the spinner frame by one tick.
    pub fn tick_spinner(&mut self) {
        self.spinner_frame = (self.spinner_frame + 1) % 10;
    }

    /// Applies one SSE [`Event`] if its ID is newer than the snapshot cursor.
    pub fn apply_event(&mut self, event: &Event, _now_ms: i64) -> EventOutcome {
        if self.is_already_seen(event.id.as_str()) {
            return EventOutcome {
                skipped: true,
                needs_refresh: false,
                sign_in_ended: None,
            };
        }
        self.advance_cursor(event.id.as_str());
        let event_seq = parse_event_id(event.id.as_str()).map(|(_, seq)| seq);
        let at_ms = event.at.unix_millis();
        if self.start_flight(&event.kind, at_ms, event_seq) {
            self.prune_stale_flights();
            return EventOutcome::default();
        }
        let sign_in_ended = if let EventKind::SignInEnded { sign_in, .. } = &event.kind {
            Some(*sign_in)
        } else {
            None
        };
        let finished = self.finish_flight(&event.kind, at_ms);
        let noticed = self.notice_for(&event.kind, at_ms);
        self.prune_stale_flights();
        EventOutcome {
            skipped: false,
            needs_refresh: finished || noticed || refreshes(&event.kind),
            sign_in_ended,
        }
    }

    fn start_flight(&mut self, kind: &EventKind, at_ms: i64, started_seq: Option<u64>) -> bool {
        let EventKind::RequestStarted {
            flight_id,
            provider,
            account,
            session,
            model,
            effort,
            method,
            path,
            pinned,
        } = kind
        else {
            return false;
        };
        self.activity.start_flight(ActiveFlight {
            flight_id: *flight_id,
            started_seq,
            started_ms: at_ms,
            provider: *provider,
            account_id: Some(*account),
            account_name: self.account_name(*account).map(str::to_owned),
            session_id: session.as_ref().map(|s| s.as_str().to_owned()),
            model: model.as_ref().map(|m| m.as_str().to_owned()),
            effort: effort.as_ref().map(|e| e.as_str().to_owned()),
            method: method
                .as_ref()
                .map_or_else(|| "POST".to_owned(), |m| m.as_str().to_owned()),
            path: path
                .as_ref()
                .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned()),
            pinned: *pinned,
        });
        true
    }

    fn finish_flight(&mut self, kind: &EventKind, at_ms: i64) -> bool {
        let EventKind::RequestFinished {
            flight_id,
            provider,
            account,
            session,
            model,
            effort,
            method,
            path,
            pinned,
            status,
            error_type,
            tokens,
            duration_ms,
        } = kind
        else {
            return false;
        };
        let name = account.and_then(|id| self.account_name(id).map(str::to_owned));
        self.activity.finish_flight(
            *flight_id,
            at_ms,
            RequestRow {
                provider: *provider,
                account_id: *account,
                account_name: name,
                session_id: session.as_ref().map(|s| s.as_str().to_owned()),
                method: method
                    .as_ref()
                    .map_or_else(|| "POST".to_owned(), |m| m.as_str().to_owned()),
                path: path
                    .as_ref()
                    .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned()),
                model: model.as_ref().map(|m| m.as_str().to_owned()),
                effort: effort.as_ref().map(|e| e.as_str().to_owned()),
                pinned: *pinned,
                status: *status,
                error_type: error_type.as_ref().map(|e| e.as_str().to_owned()),
                duration_ms: *duration_ms,
                cache_read_tokens: tokens.cache_read,
                cache_write_tokens: tokens.cache_creation,
                input_tokens: tokens.input,
            },
        );
        true
    }

    /// Pushes the notice an event earns in the feed, if any, and says
    /// whether it pushed one.
    fn notice_for(&mut self, kind: &EventKind, at_ms: i64) -> bool {
        let Some((level, screen, log)) = self.notice_text(kind, at_ms) else {
            return false;
        };
        self.activity.push_notice(at_ms, level, screen, Some(&log));
        true
    }

    fn notice_text(&self, kind: &EventKind, at_ms: i64) -> Option<(NoticeLevel, String, String)> {
        match kind {
            EventKind::Moved {
                provider, from, to, ..
            } => Some(self.moved_notice(*provider, *from, *to)),
            EventKind::Switched { account } => Some((
                NoticeLevel::Move,
                format!("you chose {}", self.display_account_name(*account)),
                format!("switched to acct#{account}"),
            )),
            EventKind::Errored { account, code } => Some((
                NoticeLevel::Error,
                format!(
                    "{} {}",
                    self.display_account_name(*account),
                    error_words(*code)
                ),
                format!("acct#{account} errored ({code:?})"),
            )),
            EventKind::Recovered { account } => Some((
                NoticeLevel::Good,
                format!("{} recovered", self.display_account_name(*account)),
                format!("acct#{account} recovered"),
            )),
            EventKind::Resting { account, until } => Some((
                NoticeLevel::Rest,
                format!(
                    "{} rate limited until {}",
                    self.display_account_name(*account),
                    format_clock_utc(until.unix_millis(), at_ms)
                ),
                format!("acct#{account} resting"),
            )),
            EventKind::Reloaded => Some((
                NoticeLevel::Good,
                "config reloaded".to_owned(),
                "config reloaded".to_owned(),
            )),
            EventKind::ReloadRefused => Some((
                NoticeLevel::Warn,
                "config reload refused · keeping the current settings".to_owned(),
                "config reload refused".to_owned(),
            )),
            EventKind::ModelDenied { account, model, .. } => {
                let clean_model = sanitize_line(model.as_str(), 64);
                Some((
                    NoticeLevel::Full,
                    format!(
                        "{} refused {clean_model}",
                        self.display_account_name(*account)
                    ),
                    format!("acct#{account} denied model {clean_model}"),
                ))
            }
            EventKind::RoutingFailed { account, .. } => Some((
                NoticeLevel::Warn,
                format!(
                    "{} can't reach its proxy · retry in 30s",
                    self.display_account_name(*account)
                ),
                format!("acct#{account} routing proxy unreachable"),
            )),
            EventKind::ProbeFinished { ok, failed } => Some(probe_finished_notice(*ok, *failed)),
            EventKind::WarmupFinished {
                warmed,
                failed,
                skipped,
            } => Some(warmup_finished_notice(*warmed, *failed, *skipped)),
            EventKind::ResetRedeemed {
                account,
                provider,
                manual,
            } => {
                let how = if *manual { "manual" } else { "auto" };
                let tag = provider_short(*provider);
                Some((
                    NoticeLevel::Good,
                    format!(
                        "{} redeemed banked reset ({how})",
                        self.display_account_name(*account)
                    ),
                    format!("acct#{account} ({tag}) redeemed banked reset ({how})"),
                ))
            }
            EventKind::WindowReset { .. }
            | EventKind::ReadingStale { .. }
            | EventKind::VerdictStale { .. }
            | EventKind::Paused { .. }
            | EventKind::RestEnded { .. }
            | EventKind::EntitlementDenied { .. }
            | EventKind::EntitlementCleared { .. }
            | EventKind::BillingRefused { .. }
            | EventKind::CreditsHeld { .. }
            | EventKind::CreditsHoldEnded { .. }
            | EventKind::Added { .. }
            | EventKind::Removed { .. }
            | EventKind::Renamed { .. }
            | EventKind::Enabled { .. }
            | EventKind::Disabled { .. }
            | EventKind::PriorityChanged { .. }
            | EventKind::ChoiceReleased { .. }
            | EventKind::Diverted { .. }
            | EventKind::RecheckSent { .. }
            | EventKind::RoutedWithoutAdvisor { .. }
            | EventKind::NarrowingChanged { .. }
            | EventKind::RestartNeeded { .. }
            | EventKind::SessionSeen { .. }
            | EventKind::SessionTitled { .. }
            | EventKind::LaunchRegistered { .. }
            | EventKind::LaunchEnded { .. }
            | EventKind::LoginRenewed { .. }
            | EventKind::CredentialNotSaved { .. }
            | EventKind::LoginReplaced { .. }
            | EventKind::RenewalHeld { .. }
            | EventKind::LoginLapsing { .. }
            | EventKind::Cordoned { .. }
            | EventKind::Uncordoned { .. }
            | EventKind::Released { .. }
            | EventKind::RuleAdded { .. }
            | EventKind::RuleUpdated { .. }
            | EventKind::RuleEnded { .. }
            | EventKind::ReservationReleased { .. }
            | EventKind::ModelDenialCleared { .. }
            | EventKind::ModelDenialsCleared { .. }
            | EventKind::UnknownLaunchToken
            | EventKind::SignInStarted { .. }
            | EventKind::SignInEnded { .. }
            | EventKind::UsageRecorded { .. }
            | EventKind::RequestStarted { .. }
            | EventKind::RequestFinished { .. }
            | EventKind::Unknown
            | _ => None,
        }
    }

    fn moved_notice(
        &self,
        provider: Provider,
        from: Option<u64>,
        to: u64,
    ) -> (NoticeLevel, String, String) {
        let tag = provider_short(provider);
        let screen = format!(
            "{} moved to {}",
            provider_label(provider),
            self.display_account_name(to)
        );
        let log = match from {
            Some(prev) => format!("[{tag}] rotated acct#{prev} -> acct#{to}"),
            None => format!("[{tag}] active acct#{to}"),
        };
        (NoticeLevel::Move, screen, log)
    }

    /// Account display name by ID, when present in the latest snapshot.
    #[must_use]
    pub fn account_name(&self, id: u64) -> Option<&str> {
        self.accounts
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.as_str())
    }

    /// The account with `id`, when present.
    #[must_use]
    pub fn account(&self, id: u64) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    fn display_account_name(&self, id: u64) -> String {
        self.account_name(id)
            .map_or_else(|| format!("acct#{id}"), |name| sanitize_line(name, 64))
    }

    /// Indices into `self.accounts` in display order: grouped by provider
    /// (`Anthropic` before `Codex`), then sorted by `display.account_sort`
    /// (unless `arranged_only` or an account is grabbed), with `display_order`
    /// and original index breaking ties.
    #[must_use]
    pub fn display_order(&self, arranged_only: bool, now_ms: i64) -> Vec<usize> {
        let sort = if arranged_only || self.grabbed {
            AccountSort::Arranged
        } else {
            self.account_sort()
        };
        let mut indices: Vec<usize> = (0..self.accounts.len()).collect();
        indices.sort_by(|&x, &y| {
            let ax = &self.accounts[x];
            let ay = &self.accounts[y];
            compare_accounts(
                (ax, x, self.sonnet_window(ax.id).and_then(|(_, r)| r)),
                (ay, y, self.sonnet_window(ay.id).and_then(|(_, r)| r)),
                sort,
                now_ms,
            )
        });
        indices
    }

    /// Whether the account with `id` is its provider's current account.
    #[must_use]
    pub fn is_current(&self, id: u64) -> bool {
        match self.server.as_ref().filter(|s| !s.current.is_empty()) {
            Some(server) => server
                .current
                .iter()
                .any(|cur| cur.account.as_ref().is_some_and(|a| a.id == id)),
            None => self.account(id).is_some_and(|a| a.current),
        }
    }

    /// Whether a switch chose `id` as its provider's current account, as
    /// opposed to the pool's rules.
    #[must_use]
    pub fn is_chosen(&self, id: u64) -> bool {
        self.server.as_ref().is_some_and(|server| {
            server
                .current
                .iter()
                .any(|cur| cur.chosen && cur.account.as_ref().is_some_and(|a| a.id == id))
        })
    }

    /// The current account of `provider`, when it has one.
    #[must_use]
    pub fn current_of(&self, provider: Provider) -> Option<&Account> {
        self.accounts
            .iter()
            .filter(|a| a.provider == provider)
            .find(|a| self.is_current(a.id))
    }

    /// Effective account sort setting (`display.account_sort`).
    #[must_use]
    pub fn account_sort(&self) -> AccountSort {
        self.settings
            .as_ref()
            .and_then(|s| s.display.as_ref())
            .map_or(AccountSort::Arranged, |d| d.account_sort)
    }

    /// Configured width of the sessions view's title column
    /// (`proxy.session_titles.width`, default 18, clamped to `6..=64`).
    #[must_use]
    pub fn session_tag_width(&self) -> usize {
        self.settings
            .as_ref()
            .and_then(|s| s.proxy.as_ref())
            .map_or(18, |p| usize::from(p.session_titles.width.clamp(6, 64)))
    }

    /// Whether reading session titles is enabled (`proxy.session_titles.enabled`).
    #[must_use]
    pub fn session_titles_enabled(&self) -> bool {
        self.settings
            .as_ref()
            .and_then(|s| s.proxy.as_ref())
            .is_none_or(|p| p.session_titles.enabled)
    }

    /// Account's own Sonnet weekly `(used, resets_at_ms)` from `/v1/quota`,
    /// when the server reported a distinct Sonnet bucket.
    #[must_use]
    pub fn sonnet_window(&self, account_id: u64) -> Option<(f64, Option<i64>)> {
        let summary = self.quota.as_ref()?;
        let row = summary
            .accounts
            .iter()
            .find(|a| a.account.id == account_id)?;
        let bucket = row.buckets.sonnet.as_ref()?;
        if bucket.source != tug_protocol::BucketSource::Own {
            return None;
        }
        Some((bucket.used, bucket.resets_at.map(|t| t.unix_millis())))
    }

    /// The plan's weight from `/v1/quota` (1, 5 or 20), when known.
    #[must_use]
    pub fn plan_weight(&self, account_id: u64) -> Option<u32> {
        self.quota
            .as_ref()?
            .accounts
            .iter()
            .find(|a| a.account.id == account_id)?
            .tier
            .weight
    }

    /// Effective switch threshold for `(account, key)`.
    #[must_use]
    pub fn threshold_for(&self, account: &Account, key: ThresholdKey) -> f64 {
        let pool_thresholds = self
            .settings
            .as_ref()
            .map(|s| &s.pool.switch_threshold)
            .or_else(|| self.server.as_ref().map(|s| &s.thresholds));
        let own = account
            .switch_threshold
            .as_ref()
            .and_then(|own| own.get(key).or_else(|| own.get(ThresholdKey::Default)));
        let pool = pool_thresholds
            .and_then(|pool| pool.get(key).or_else(|| pool.get(ThresholdKey::Default)));
        own.or(pool).unwrap_or(0.98)
    }

    /// The rules view's rows: standing routes, standing blocks, then the
    /// rules of profiles, launches and sessions, each in the server's order.
    #[must_use]
    pub fn rule_rows(&self) -> Vec<&Rule> {
        let rank = |rule: &Rule| match &rule.scope {
            RuleScope::Standing { .. } if is_blocklist_rule(rule) => 1,
            RuleScope::Standing { .. } => 0,
            RuleScope::Profile { .. } => 2,
            RuleScope::Launch { .. } => 3,
            RuleScope::Session { .. } => 4,
            RuleScope::Unknown | _ => 5,
        };
        let mut rows: Vec<&Rule> = self.rules.iter().collect();
        rows.sort_by_key(|rule| rank(rule));
        rows
    }

    /// The account under the pool's cursor: the selected one, or the first
    /// in display order.
    #[must_use]
    pub fn cursor_account(&self, now_ms: i64) -> Option<&Account> {
        self.selected_account
            .and_then(|id| self.account(id))
            .or_else(|| {
                self.display_order(false, now_ms)
                    .first()
                    .and_then(|&i| self.accounts.get(i))
            })
    }

    /// The session under the sessions view's cursor.
    #[must_use]
    pub fn cursor_session(&self) -> Option<&Session> {
        self.selected_session
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|s| s.id.as_str() == id))
            .or_else(|| self.sessions.first())
    }

    /// The rule under the rules view's cursor.
    #[must_use]
    pub fn cursor_rule(&self) -> Option<&Rule> {
        let rows = self.rule_rows();
        self.selected_rule
            .as_deref()
            .and_then(|id| rows.iter().copied().find(|r| r.id.as_str() == id))
            .or_else(|| rows.first().copied())
    }

    /// Moves the pool's cursor by `delta` rows in display order.
    pub fn move_pool_cursor(&mut self, delta: isize, now_ms: i64) {
        let order = self.display_order(false, now_ms);
        let ids: Vec<u64> = order.iter().map(|&i| self.accounts[i].id).collect();
        let current = self.cursor_account(now_ms).map(|a| a.id);
        self.selected_account = step_selection(&ids, current, delta);
    }

    /// Moves the cursor of the feed's view by `delta` rows.
    pub fn move_feed_cursor(&mut self, delta: isize) {
        match self.view {
            View::Activity => {}
            View::Sessions => {
                let ids: Vec<String> = self
                    .sessions
                    .iter()
                    .map(|s| s.id.as_str().to_owned())
                    .collect();
                let current = self.cursor_session().map(|s| s.id.as_str().to_owned());
                self.selected_session = step_selection(&ids, current, delta);
            }
            View::Rules => {
                let ids: Vec<String> = self
                    .rule_rows()
                    .iter()
                    .map(|r| r.id.as_str().to_owned())
                    .collect();
                let current = self.cursor_rule().map(|r| r.id.as_str().to_owned());
                self.selected_rule = step_selection(&ids, current, delta);
            }
        }
    }

    /// Moves the grabbed account up (`delta = -1`) or down (`delta = 1`)
    /// inside its own provider group, updating local `display_order` at once
    /// and scheduling a debounced `400 ms` `PATCH /v1/settings` batch.
    pub fn move_selected_account(&mut self, delta: isize, now_ms: i64) -> bool {
        if !self.grabbed {
            return false;
        }
        let order = self.display_order(true, now_ms);
        let Some(acct_id) = self.cursor_account(now_ms).map(|a| a.id) else {
            return false;
        };
        let Some(cursor) = order.iter().position(|&i| self.accounts[i].id == acct_id) else {
            return false;
        };
        let Some(&swap_idx) = cursor.checked_add_signed(delta).and_then(|n| order.get(n)) else {
            return false;
        };
        let acct_idx = order[cursor];
        // Never cross provider boundaries.
        let provider = self.accounts[acct_idx].provider;
        if provider != self.accounts[swap_idx].provider {
            return false;
        }
        let mut group: Vec<usize> = order
            .into_iter()
            .filter(|&i| self.accounts[i].provider == provider)
            .collect();
        let (Some(pos_a), Some(pos_b)) = (
            group.iter().position(|&i| i == acct_idx),
            group.iter().position(|&i| i == swap_idx),
        ) else {
            return false;
        };
        group.swap(pos_a, pos_b);
        let mut edits = Vec::with_capacity(group.len());
        for (pos, idx) in group.into_iter().enumerate() {
            let ord = i32::try_from(pos + 1).unwrap_or(i32::MAX);
            self.accounts[idx].display_order = Some(ord);
            edits.push((self.accounts[idx].id, ord));
        }
        self.selected_account = Some(acct_id);
        self.pending_reorder = Some(PendingReorder {
            dirty_at_ms: now_ms,
            edits,
        });
        true
    }

    /// Takes pending debounced reorder edits as `SettingsEdit` chunks of at
    /// most [`MAX_PATCH_EDITS`] (`MOST_EDITS = 8`) when the `400 ms` debounce
    /// elapsed or `force` is true (such as on exit).
    pub fn take_reorder_batches(&mut self, now_ms: i64, force: bool) -> Vec<Vec<SettingsEdit>> {
        let due = self
            .pending_reorder
            .as_ref()
            .is_some_and(|p| force || now_ms.saturating_sub(p.dirty_at_ms) >= REORDER_DEBOUNCE_MS);
        if !due {
            return Vec::new();
        }
        let Some(pending) = self.pending_reorder.take() else {
            return Vec::new();
        };
        pending
            .edits
            .chunks(MAX_PATCH_EDITS)
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|&(account, order)| SettingsEdit::DisplayOrder {
                        account,
                        order: Some(order),
                    })
                    .collect()
            })
            .collect()
    }

    /// Whether a debounced reorder flush is pending.
    #[must_use]
    pub fn has_pending_reorder(&self) -> bool {
        self.pending_reorder.is_some()
    }

    /// Current settings summary value for a [`SettingItem`] row.
    #[must_use]
    pub fn setting_value_label(&self, item: SettingItem) -> String {
        let proxy = self.settings.as_ref().and_then(|s| s.proxy.as_ref());
        let pool = self.settings.as_ref().map(|s| &s.pool);
        match item {
            SettingItem::SwitchThreshold => {
                let pct = pool
                    .and_then(|p| p.switch_threshold.get(ThresholdKey::Default))
                    .unwrap_or(0.98)
                    * 100.0;
                format!("{pct:.0}%")
            }
            SettingItem::AccountSort => account_sort_label(self.account_sort()).to_owned(),
            SettingItem::PreferSoonestWeeklyReset => {
                on_off(pool.is_none_or(|p| p.prefer_soonest_weekly_reset))
            }
            SettingItem::SwitchOnSessionReset => {
                on_off(pool.is_some_and(|p| p.switch_on_session_reset))
            }
            SettingItem::AdvisorEligibility => {
                advisor_label(pool.map_or(AdvisorEligibility::Strict, |p| p.advisor_eligibility))
                    .to_owned()
            }
            SettingItem::DefaultClientMode => {
                client_mode_label(proxy.map_or(ClientMode::BaseUrl, |p| p.default_client_mode))
                    .to_owned()
            }
            SettingItem::TerminalOnly => on_off(proxy.is_some_and(|p| p.terminal_only)),
            SettingItem::EventLogging => {
                event_logging_label(proxy.map_or(EventLogging::Hide, |p| p.event_logging))
                    .to_owned()
            }
            SettingItem::SessionTitlesEnabled => on_off(self.session_titles_enabled()),
            SettingItem::SessionTitlesWidth => format!("{} cols", self.session_tag_width()),
            SettingItem::UpstreamProxy => self.upstream_proxy_label(),
            SettingItem::NoProxy => self.no_proxy_label(),
            SettingItem::SxMode => self.sx_mode_label(),
            SettingItem::AddAccount => "Claude / Codex →".to_owned(),
        }
    }

    fn upstream_proxy_label(&self) -> String {
        let active = self
            .settings
            .as_ref()
            .and_then(|s| s.proxy.as_ref())
            .and_then(|p| p.active_upstream_proxy.as_ref())
            .or_else(|| self.server.as_ref().and_then(|s| s.upstream_proxy.as_ref()));
        match active {
            Some(st) if st.proxy.is_some() => {
                let proxy = st.proxy.as_ref().map_or("", |p| p.as_str());
                format!("{} ({})", sanitize_line(proxy, 48), st.source)
            }
            Some(st) if st.source.as_str() == "disabled" => "disabled".to_owned(),
            _ => "direct".to_owned(),
        }
    }

    fn no_proxy_label(&self) -> String {
        let active = self
            .settings
            .as_ref()
            .and_then(|s| s.proxy.as_ref())
            .and_then(|p| p.active_upstream_proxy.as_ref())
            .and_then(|st| st.no_proxy.as_ref())
            .or_else(|| {
                self.settings
                    .as_ref()
                    .and_then(|s| s.proxy.as_ref())
                    .and_then(|p| p.no_proxy.as_ref())
            });
        active.map_or_else(|| "none".to_owned(), |v| sanitize_line(v.as_str(), 48))
    }

    fn sx_mode_label(&self) -> String {
        let sx = self
            .settings
            .as_ref()
            .and_then(|s| s.sx.as_ref())
            .or_else(|| self.server.as_ref().and_then(|s| s.sx.as_ref()));
        let Some(sx) = sx else {
            return "off".to_owned();
        };
        if !sx.configured {
            return "not configured".to_owned();
        }
        let state = if sx.provisioned {
            sx.proxy
                .as_ref()
                .map_or_else(|| "ready".to_owned(), |p| sanitize_line(p.as_str(), 32))
        } else if sx.last_error.is_some() {
            "error".to_owned()
        } else if sx.mode == SxMode::Off {
            "key set".to_owned()
        } else {
            "provisioning".to_owned()
        };
        format!("{} ({state})", sx.mode.as_str())
    }

    fn is_already_seen(&self, id: &str) -> bool {
        let Some((run, seq)) = parse_event_id(id) else {
            return false;
        };
        self.cursor_run.as_deref() == Some(run) && seq <= self.cursor_seq
    }

    fn sync_cursor_to_snapshot(&mut self, id: &str) {
        let Some((run, seq)) = parse_event_id(id) else {
            return;
        };
        if self.cursor_run.as_deref() != Some(run) {
            if self.cursor_run.is_some() {
                self.activity.clear_active();
            }
            self.cursor_run = Some(run.to_owned());
            self.cursor_seq = seq;
            self.zero_in_flight_seq = None;
        }
    }

    fn advance_cursor(&mut self, id: &str) {
        let Some((run, seq)) = parse_event_id(id) else {
            return;
        };
        if self.cursor_run.as_deref() != Some(run) {
            if self.cursor_run.is_some() {
                self.activity.clear_active();
            }
            self.cursor_run = Some(run.to_owned());
            self.cursor_seq = seq;
            self.zero_in_flight_seq = None;
        } else if seq > self.cursor_seq {
            self.cursor_seq = seq;
        }
    }

    fn note_server_in_flight(&mut self, server: &ServerState) {
        if server.counts.requests_in_flight != 0 {
            return;
        }
        let Some((run, seq)) = parse_event_id(server.last_event.as_str()) else {
            return;
        };
        if self.cursor_run.as_deref() == Some(run) {
            self.zero_in_flight_seq =
                Some(self.zero_in_flight_seq.map_or(seq, |prev| prev.max(seq)));
        }
    }

    fn prune_stale_flights(&mut self) {
        let Some(zero_seq) = self.zero_in_flight_seq else {
            return;
        };
        if self.cursor_seq < zero_seq {
            return;
        }
        self.activity
            .active
            .retain(|_, flight| flight.started_seq.is_none_or(|seq| seq > zero_seq));
    }

    /// Drops cursors and sheets that point at things the new snapshot no
    /// longer holds.
    fn settle_cursors(&mut self) {
        if self
            .selected_account
            .is_some_and(|id| self.account(id).is_none())
        {
            self.selected_account = None;
            self.grabbed = false;
        }
        if self
            .selected_session
            .as_deref()
            .is_some_and(|id| !self.sessions.iter().any(|s| s.id.as_str() == id))
        {
            self.selected_session = None;
        }
        if self
            .selected_rule
            .as_deref()
            .is_some_and(|id| !self.rules.iter().any(|r| r.id.as_str() == id))
        {
            self.selected_rule = None;
        }
        let gone = match &self.mode {
            Mode::Send(ui) => self.account(ui.account).is_none(),
            Mode::Resets(ui) => self.account(ui.account).is_none(),
            Mode::Confirm(Confirm::RemoveAccount(id)) => self.account(*id).is_none(),
            Mode::Confirm(Confirm::RemoveRule(id)) => {
                !self.rules.iter().any(|r| r.id.as_str() == id)
            }
            Mode::Confirm(Confirm::RedeemReset { account, .. }) => self.account(*account).is_none(),
            Mode::Dashboard
            | Mode::Help
            | Mode::Settings(_)
            | Mode::AddAccount(_)
            | Mode::SignIn(_)
            | Mode::Prompt(_) => false,
        };
        if gone {
            self.mode = Mode::Dashboard;
        } else if let Mode::Resets(ui) = &mut self.mode {
            let len = self
                .resets
                .as_ref()
                .and_then(|snap| snap.accounts.iter().find(|a| a.account.id == ui.account))
                .and_then(|a| a.details.as_ref())
                .map_or(0, |d| d.grants.len());
            ui.choice = ui.choice.min(len.saturating_sub(1));
        }
    }
}

fn probe_finished_notice(ok: u32, failed: u32) -> (NoticeLevel, String, String) {
    let level = if failed > 0 {
        NoticeLevel::Warn
    } else {
        NoticeLevel::Good
    };
    let text = if failed > 0 {
        format!("quota probe finished ({ok} ok, {failed} failed)")
    } else {
        format!("quota probe finished ({ok} ok)")
    };
    (level, text.clone(), text)
}

fn warmup_finished_notice(warmed: u32, failed: u32, skipped: u32) -> (NoticeLevel, String, String) {
    let level = if failed > 0 {
        NoticeLevel::Warn
    } else {
        NoticeLevel::Good
    };
    let text = format!("warm-up finished ({warmed} warmed, {failed} failed, {skipped} skipped)");
    (level, text.clone(), text)
}

/// Whether an event changes what the snapshots show, so the runtime reads
/// them again.
fn refreshes(kind: &EventKind) -> bool {
    !matches!(
        kind,
        EventKind::UnknownLaunchToken
            | EventKind::SignInStarted { .. }
            | EventKind::UsageRecorded { .. }
            | EventKind::RequestStarted { .. }
            | EventKind::Unknown
    )
}

/// Returns the ID `delta` rows from `current` in `ids`, clamped to the ends.
fn step_selection<T: Clone + PartialEq>(ids: &[T], current: Option<T>, delta: isize) -> Option<T> {
    if ids.is_empty() {
        return None;
    }
    let pos = current
        .and_then(|item| ids.iter().position(|id| *id == item))
        .unwrap_or(0);
    let next = pos.saturating_add_signed(delta).min(ids.len() - 1);
    ids.get(next).cloned()
}

/// What an error code says, in a few words after an account's name.
#[must_use]
pub fn error_words(code: AccountErrorCode) -> &'static str {
    match code {
        AccountErrorCode::RefreshRejected | AccountErrorCode::CredentialRejected => {
            "sign-in rejected"
        }
        AccountErrorCode::VerificationRequired => "needs identity verification",
        AccountErrorCode::AccountOnHold => "on hold",
        AccountErrorCode::OrganizationOnHold => "org on hold",
        AccountErrorCode::OrganizationDisabled => "org disabled",
        AccountErrorCode::RestrictedRegimeEndpoint => "restricted in its region",
        AccountErrorCode::IpNotInAllowedRange => "refused this address",
        AccountErrorCode::Unknown | _ => "in error",
    }
}

/// Returns `true` when `rule` is a pure standing `model.never` block rule.
#[must_use]
pub fn is_blocklist_rule(rule: &Rule) -> bool {
    rule.accounts.is_none()
        && rule.reserve.is_none()
        && matches!(
            rule.model.as_ref().map(|m| m.kind),
            Some(tug_protocol::ModelChoiceKind::Never)
        )
}

/// Parses `<run>:<seq>` from a control-plane event ID.
#[must_use]
pub fn parse_event_id(id: &str) -> Option<(&str, u64)> {
    let (run, seq) = id.split_once(':')?;
    if run.is_empty() {
        return None;
    }
    let seq = seq.parse::<u64>().ok()?;
    Some((run, seq))
}

/// Human-readable label for a [`SettingItem`].
#[must_use]
pub fn setting_label(item: SettingItem) -> &'static str {
    match item {
        SettingItem::SwitchThreshold => "Switch threshold",
        SettingItem::AccountSort => "Account sort",
        SettingItem::PreferSoonestWeeklyReset => "Prefer soonest weekly reset",
        SettingItem::SwitchOnSessionReset => "Switch on 5h session reset",
        SettingItem::AdvisorEligibility => "Advisor eligibility",
        SettingItem::DefaultClientMode => "Default client mode",
        SettingItem::TerminalOnly => "Terminal-only (Codex MITM)",
        SettingItem::EventLogging => "Telemetry event logging",
        SettingItem::SessionTitlesEnabled => "Session titles",
        SettingItem::SessionTitlesWidth => "Session title width",
        SettingItem::UpstreamProxy => "Upstream proxy",
        SettingItem::NoProxy => "No proxy bypass",
        SettingItem::SxMode => "sx.org residential proxy",
        SettingItem::AddAccount => "Add account",
    }
}

/// Human-readable label for an [`AccountSort`].
#[must_use]
pub fn account_sort_label(sort: AccountSort) -> &'static str {
    match sort {
        AccountSort::Arranged => "arranged",
        AccountSort::SessionReset => "session-reset",
        AccountSort::WeeklyReset => "weekly-reset",
        AccountSort::SonnetReset => "sonnet-reset",
        AccountSort::FableReset => "fable-reset",
        AccountSort::Unknown | _ => "unknown",
    }
}

fn advisor_label(mode: AdvisorEligibility) -> &'static str {
    match mode {
        AdvisorEligibility::Strict => "strict",
        AdvisorEligibility::Prefer => "prefer",
        AdvisorEligibility::Unknown | _ => "unknown",
    }
}

fn client_mode_label(mode: ClientMode) -> &'static str {
    match mode {
        ClientMode::Mitm => "mitm",
        ClientMode::BaseUrl => "base-url",
        ClientMode::Unknown | _ => "unknown",
    }
}

fn event_logging_label(mode: EventLogging) -> &'static str {
    match mode {
        EventLogging::Hide => "hide",
        EventLogging::Block => "block",
        EventLogging::Show => "show",
        EventLogging::Unknown | _ => "unknown",
    }
}

/// Next [`AccountSort`] when cycling in Settings.
#[must_use]
pub fn next_account_sort(sort: AccountSort) -> AccountSort {
    match sort {
        AccountSort::Arranged => AccountSort::SessionReset,
        AccountSort::SessionReset => AccountSort::WeeklyReset,
        AccountSort::WeeklyReset => AccountSort::SonnetReset,
        AccountSort::SonnetReset => AccountSort::FableReset,
        AccountSort::FableReset | AccountSort::Unknown | _ => AccountSort::Arranged,
    }
}

/// Next [`RuleColor`] when cycling route marker color.
#[must_use]
pub fn next_rule_color(color: Option<RuleColor>) -> Option<RuleColor> {
    match color {
        None => Some(RuleColor::Cyan),
        Some(RuleColor::Cyan) => Some(RuleColor::Green),
        Some(RuleColor::Green) => Some(RuleColor::Yellow),
        Some(RuleColor::Yellow) => Some(RuleColor::Magenta),
        Some(RuleColor::Magenta) => Some(RuleColor::Blue),
        Some(RuleColor::Blue) => Some(RuleColor::Red),
        Some(RuleColor::Red | RuleColor::Unknown | _) => None,
    }
}

/// Parses an optional route color word typed by the operator.
#[must_use]
pub fn parse_rule_color(word: &str) -> Option<RuleColor> {
    match word.trim().to_ascii_lowercase().as_str() {
        "red" => Some(RuleColor::Red),
        "green" => Some(RuleColor::Green),
        "yellow" => Some(RuleColor::Yellow),
        "blue" => Some(RuleColor::Blue),
        "magenta" => Some(RuleColor::Magenta),
        "cyan" => Some(RuleColor::Cyan),
        _ => None,
    }
}

/// Short provider tag for activity notices.
#[must_use]
pub fn provider_short(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "other",
    }
}

/// Group title label for a provider.
#[must_use]
pub fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "Claude",
        Provider::Codex => "Codex",
        Provider::Unknown | _ => "Other",
    }
}

fn on_off(flag: bool) -> String {
    if flag {
        "on".to_owned()
    } else {
        "off".to_owned()
    }
}

fn provider_rank(provider: Provider) -> u8 {
    match provider {
        Provider::Anthropic => 0,
        Provider::Codex => 1,
        Provider::Unknown | _ => 2,
    }
}

fn compare_accounts(
    (a, idx_a, sonnet_a): (&Account, usize, Option<i64>),
    (b, idx_b, sonnet_b): (&Account, usize, Option<i64>),
    sort: AccountSort,
    now_ms: i64,
) -> std::cmp::Ordering {
    provider_rank(a.provider)
        .cmp(&provider_rank(b.provider))
        .then_with(|| a.is_local_upstream.cmp(&b.is_local_upstream))
        .then_with(|| {
            reset_rank(a, sonnet_a, sort, now_ms).cmp(&reset_rank(b, sonnet_b, sort, now_ms))
        })
        .then_with(|| order_rank(a).cmp(&order_rank(b)))
        .then_with(|| idx_a.cmp(&idx_b))
}

fn order_rank(account: &Account) -> i64 {
    account.display_order.map_or(i64::MAX, i64::from)
}

/// Soonest future reset timestamp for `sort`, or `i64::MAX` when absent/expired.
fn reset_rank(account: &Account, sonnet_reset: Option<i64>, sort: AccountSort, now_ms: i64) -> i64 {
    let future = |win: &tug_protocol::QuotaWindow| -> Option<i64> {
        let ts = win.resets_at?.unix_millis();
        (ts > now_ms).then_some(ts)
    };
    let future_backend = |win: Option<&tug_protocol::BackendQuotaWindow>| -> Option<i64> {
        let ts = win?.reset_at?.unix_millis();
        (ts > now_ms).then_some(ts)
    };
    let backend_windows = account
        .backend_quota
        .as_ref()
        .and_then(|bq| bq.windows.as_ref());
    let ts = match sort {
        AccountSort::SessionReset => future(&account.quota.five_hour)
            .or_else(|| future_backend(backend_windows.and_then(|w| w.five_hour.as_ref()))),
        AccountSort::WeeklyReset => future(&account.quota.weekly)
            .or_else(|| future_backend(backend_windows.and_then(|w| w.weekly.as_ref())))
            .or_else(|| future_backend(backend_windows.and_then(|w| w.monthly.as_ref()))),
        AccountSort::SonnetReset => sonnet_reset
            .filter(|&r| r > now_ms)
            .or_else(|| future(&account.quota.weekly)),
        AccountSort::FableReset => {
            future(&account.quota.fable).or_else(|| future(&account.quota.weekly))
        }
        AccountSort::Arranged | AccountSort::Unknown | _ => return 0,
    };
    ts.unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_clamps_at_the_ends_and_starts_from_the_top() {
        let ids = [1_u64, 2, 3];
        assert_eq!(step_selection(&ids, None, 1), Some(2));
        assert_eq!(step_selection(&ids, Some(3), 1), Some(3));
        assert_eq!(step_selection(&ids, Some(1), -1), Some(1));
        assert_eq!(step_selection::<u64>(&[], Some(1), 1), None);
    }
}
