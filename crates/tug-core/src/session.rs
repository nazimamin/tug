//! In-memory session tracking for active coding-agent conversations.
//!
//! Records per-session request counts, model placements, token totals, working
//! directory metadata, and title lookup backoff for sessions that present a
//! well-formed session header.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tug_domain::{AccountId, Decision, Model, Provider, SessionId, Text, Time};
use tug_providers::Usage;

use crate::launch::LaunchId;
use crate::save::SessionSave;

/// Maximum live session records kept in memory.
///
/// When full, the idlest session with no requests in flight is evicted.
const MAX_SESSIONS: usize = 10_000;
/// Idle duration after which a session with no in-flight requests is expired.
const SESSION_IDLE_TTL: Duration = Duration::from_secs(60 * 60);
/// Maximum distinct models tracked per session (scanned under the pool lock).
const MAX_MODELS_PER_SESSION: usize = 32;
/// Recency window within which a session counts as active even when idle.
const SESSION_ACTIVE_WINDOW: Duration = Duration::from_secs(2 * 60);
/// Negative-cache backoff after a second consecutive title lookup miss.
const TITLE_MISS_SECOND: Duration = Duration::from_secs(2 * 60);
/// Negative-cache backoff cap after three or more consecutive title misses.
const TITLE_MISS_MAX: Duration = Duration::from_secs(10 * 60);

/// Every live session record by session ID, plus recent session metadata
/// restored from `Snapshot.sessions` for post-restart PID cleanup and metadata
/// inheritance when a session speaks again.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    records: HashMap<SessionId, Record>,
    restored: HashMap<SessionId, SessionSave>,
}

/// One client session.
#[derive(Debug)]
pub(crate) struct Record {
    /// Client program name (for example `"claude-code"`).
    client: String,
    /// The launch of its first request.
    launch: Option<LaunchId>,
    /// The folder that launch's client started in, copied at the first
    /// request, so it outlives the launch (or discovered from Claude Code's
    /// process session file).
    folder: Option<PathBuf>,
    /// Client process ID, from a launch or `<claude_config_dir>/sessions/<pid>.json`.
    pid: Option<u32>,
    /// Client process start time, paired with `pid` to guard against PID reuse.
    pid_started_at: Option<Time>,
    first_seen: Time,
    /// When its latest request arrived, or when a request of it last ended,
    /// whichever is later: each moves it forward only, so a wall clock set
    /// back moves no session down the list or toward its hour.
    last_seen: Time,
    /// Its requests open now.
    in_flight: u32,
    /// Its requests, a telemetry batch the activity hides left out.
    requests: u64,
    /// The models its requests named, in the order first named, with their
    /// requests and tokens.
    models: Vec<ModelUse>,
    /// The last decision for one of its requests, with when it was made.
    last: Option<(Time, Decision)>,
    /// Its title, from the files Claude Code keeps for it, made safe.
    title: Option<Text>,
    /// When the title job last read its files.
    title_read_at: Option<Time>,
    /// Consecutive title lookups that found no title, used for negative-cache
    /// backoff (`30s -> 2m -> 10m`) and reset on new traffic or a found title.
    title_misses: u8,
    /// The project folder its title was found in, the one folder read
    /// from then on.
    project: Option<PathBuf>,
    /// Consecutive unserved/failed completion attempts for this session.
    starved: u32,
}

/// Where a model's latest request in a session was routed, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Placed {
    account: AccountId,
    at: Time,
}

impl Placed {
    pub(crate) fn account(self) -> AccountId {
        self.account
    }

    pub(crate) fn at(self) -> Time {
        self.at
    }
}

/// One model a session's requests named: how many named it, the tokens
/// their replies reported, and where its latest request was routed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelUse {
    model: Model,
    requests: u64,
    totals: Totals,
    /// When a request last named it.
    seen: Time,
    /// Where its latest request was routed, and when.
    placed: Option<Placed>,
}

impl ModelUse {
    pub(crate) fn model(&self) -> &Model {
        &self.model
    }

    pub(crate) fn requests(&self) -> u64 {
        self.requests
    }

    pub(crate) fn totals(&self) -> Totals {
        self.totals
    }

    pub(crate) fn placed(&self) -> Option<Placed> {
        self.placed
    }
}

/// A session whose title is due to be read: its ID, the launch of its first
/// request, and the project folder its title was found in before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitleDue {
    pub(crate) session: SessionId,
    pub(crate) launch: Option<LaunchId>,
    pub(crate) project: Option<PathBuf>,
}

/// The tokens the replies of one model in one session reported, each kind
/// added up. A reply that reported none adds nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Totals {
    /// Input tokens.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Input tokens read from the cache.
    pub cache_read: u64,
    /// Input tokens written to the cache.
    pub cache_creation: u64,
}

impl Totals {
    fn add(&mut self, usage: &Usage) {
        self.input = self.input.saturating_add(usage.input());
        self.output = self.output.saturating_add(usage.output());
        self.cache_read = self.cache_read.saturating_add(usage.cache_read());
        self.cache_creation = self.cache_creation.saturating_add(usage.cache_creation());
    }
}

impl Record {
    /// The launch of its first request.
    pub(crate) fn launch(&self) -> Option<LaunchId> {
        self.launch
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The folder its launch's client started in.
    pub(crate) fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    pub(crate) fn title(&self) -> Option<&Text> {
        self.title.as_ref()
    }

    pub(crate) fn first_seen(&self) -> Time {
        self.first_seen
    }

    pub(crate) fn last_seen(&self) -> Time {
        self.last_seen
    }

    pub(crate) fn in_flight(&self) -> u32 {
        self.in_flight
    }

    pub(crate) fn requests(&self) -> u64 {
        self.requests
    }

    pub(crate) fn models(&self) -> &[ModelUse] {
        &self.models
    }

    pub(crate) fn last(&self) -> Option<&(Time, Decision)> {
        self.last.as_ref()
    }

    pub(crate) fn starved(&self) -> u32 {
        self.starved
    }

    /// Whether a request is in flight or activity occurred within the active window.
    pub(crate) fn is_active(&self, now: Time) -> bool {
        self.in_flight > 0 || now - self.last_seen <= SESSION_ACTIVE_WINDOW
    }

    /// Whether the session has been idle past [`SESSION_IDLE_TTL`] with no
    /// requests in flight. Long-running requests keep the session alive
    /// regardless of `last_seen`.
    fn is_expired(&self, now: Time) -> bool {
        self.in_flight == 0 && now - self.last_seen > SESSION_IDLE_TTL
    }

    /// How long to wait before re-reading this session's title files: the base
    /// interval on a found title or first miss, backing off to 2 m on a second
    /// consecutive miss and 10 m thereafter.
    fn title_interval(&self, base: Duration) -> Duration {
        match self.title_misses {
            0 | 1 => base,
            2 => TITLE_MISS_SECOND,
            _ => TITLE_MISS_MAX,
        }
    }

    /// Counts a request that names `model`, at `now`. Once
    /// [`MAX_MODELS_PER_SESSION`] models are tracked, a new model replaces the
    /// least recently seen entry.
    fn count(&mut self, model: Option<&Model>, now: Time) {
        self.requests = self.requests.saturating_add(1);
        let Some(model) = model else {
            return;
        };
        if let Some(used) = self
            .models
            .iter_mut()
            .find(|used| used.model.id() == model.id())
        {
            used.requests = used.requests.saturating_add(1);
            used.seen = now;
            return;
        }
        let new = ModelUse {
            model: model.clone(),
            requests: 1,
            totals: Totals::default(),
            seen: now,
            placed: None,
        };
        if self.models.len() < MAX_MODELS_PER_SESSION {
            self.models.push(new);
        } else if let Some(oldest) = self.models.iter_mut().min_by_key(|used| used.seen) {
            *oldest = new;
        }
    }
}

impl Sessions {
    /// Counts a request of `session` opened at `now`, from `launch`, that names
    /// `model`, and says whether it is the session's first. A new record takes
    /// the launch of its first request and the folder `folder` gives, which is
    /// asked for only then. A record whose launch has `ended` takes a known
    /// `launch` that a later request carries, with its folder, as a session
    /// resumed under a new `tug claude` does. A record idle past the hour is
    /// forgotten by the session's own next request, which starts a new one with
    /// nothing of the old.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn opened(
        &mut self,
        session: &SessionId,
        provider: Provider,
        launch: Option<(LaunchId, Option<(u32, Time)>)>,
        folder: impl FnOnce() -> Option<PathBuf>,
        model: Option<&Model>,
        now: Time,
        ended: impl Fn(LaunchId) -> bool,
    ) -> bool {
        let launch_id = launch.map(|(id, _)| id);
        let process = launch.and_then(|(_, proc)| proc);
        if self
            .records
            .get(session)
            .is_some_and(|found| found.is_expired(now))
        {
            self.records.remove(session);
        }
        if let Some(found) = self.records.get_mut(session) {
            if let Some(new) = launch_id
                && found.launch.is_some_and(|old| old != new && ended(old))
            {
                found.launch = Some(new);
                found.folder = folder();
                if let Some((pid, started)) = process {
                    found.pid = Some(pid);
                    found.pid_started_at = Some(started);
                }
            }
            // Advance `last_seen` monotonically so wall-clock jumps backward do
            // not demote or prematurely expire active sessions.
            found.last_seen = found.last_seen.max(now);
            found.in_flight = found.in_flight.saturating_add(1);
            found.title_misses = 0;
            found.count(model, now);
            return false;
        }
        self.make_room();
        let prev = self.restored.remove(session);
        let folder = folder().or_else(|| {
            prev.as_ref()
                .and_then(|p| p.folder.as_ref().map(|t| PathBuf::from(t.as_str())))
        });
        let pid = process
            .map(|(pid, _)| pid)
            .or_else(|| prev.as_ref().and_then(|p| p.pid));
        let pid_started_at = process
            .map(|(_, started)| started)
            .or_else(|| prev.as_ref().and_then(|p| p.pid_started_at));
        let title = prev.as_ref().and_then(|p| p.title.clone());
        let first_seen = prev.as_ref().map_or(now, |p| p.first_seen_at.min(now));
        let client = match provider {
            Provider::Anthropic => "claude-code",
            Provider::Codex => "codex",
        };
        let mut record = Record {
            client: client.to_owned(),
            launch: launch_id,
            folder,
            pid,
            pid_started_at,
            first_seen,
            last_seen: now,
            in_flight: 1,
            requests: 0,
            models: Vec::new(),
            last: None,
            title,
            title_read_at: None,
            title_misses: 0,
            project: None,
            starved: 0,
        };
        record.count(model, now);
        self.records.insert(session.clone(), record);
        true
    }

    /// Restores recent session metadata from `Snapshot.sessions` at startup.
    /// Kept separate from live traffic records until a session sends again so
    /// `GET /v1/sessions` only shows sessions seen since start, while `knows`,
    /// `process_of`, and reopening inherit the persisted metadata seamlessly
    /// across restarts.
    pub(crate) fn restore(
        &mut self,
        rows: Vec<SessionSave>,
        now: Time,
        keep: impl Fn(&SessionId) -> bool,
    ) {
        for row in rows {
            if now - row.last_seen_at > SESSION_IDLE_TTL && !keep(&row.id) {
                continue;
            }
            if self.restored.len() >= MAX_SESSIONS {
                break;
            }
            self.restored.insert(row.id.clone(), row);
        }
    }

    /// Whether `session` has been seen within the known window (1 hour) or has
    /// a request in flight.
    pub(crate) fn knows(&self, session: &SessionId, now: Time) -> bool {
        self.records
            .get(session)
            .is_some_and(|record| !record.is_expired(now))
            || self
                .restored
                .get(session)
                .is_some_and(|saved| now - saved.last_seen_at <= SESSION_IDLE_TTL)
    }

    /// Returns the live (non-expired) record of `session`.
    pub(crate) fn record(&self, session: &SessionId, now: Time) -> Option<&Record> {
        self.records
            .get(session)
            .filter(|record| !record.is_expired(now))
    }

    /// Returns the account where `session` last placed `model` (or its most
    /// recent model placement if `model` is `None`).
    pub(crate) fn last_account_for(
        &self,
        session: &SessionId,
        model: Option<&Model>,
    ) -> Option<AccountId> {
        let found = self.records.get(session)?;
        if let Some(model) = model {
            return found
                .models
                .iter()
                .find(|u| u.model.id() == model.id())
                .and_then(|u| u.placed)
                .map(Placed::account);
        }
        found
            .models
            .iter()
            .filter_map(|u| u.placed)
            .max_by_key(|p| p.at)
            .map(Placed::account)
    }

    /// Builds a [`SessionSave`] snapshot of `session` for batched SQLite
    /// persistence.
    pub(crate) fn to_save(&self, session: &SessionId) -> Option<SessionSave> {
        let found = self.records.get(session)?;
        let folder = found
            .folder
            .as_ref()
            .and_then(|p| Text::new(&p.to_string_lossy()));
        Some(SessionSave {
            id: session.clone(),
            client: found.client.clone(),
            launch_id: found.launch,
            folder,
            pid: found.pid,
            pid_started_at: found.pid_started_at,
            title: found.title.clone(),
            first_seen_at: found.first_seen,
            last_seen_at: found.last_seen,
        })
    }

    /// Records PID, start time, and optional folder discovered from
    /// `<claude_config_dir>/sessions/<pid>.json` for a non-`tug claude` session.
    /// Returns `true` when any field changed.
    pub(crate) fn apply_process(
        &mut self,
        session: &SessionId,
        pid: u32,
        started_at: Option<Time>,
        folder: Option<PathBuf>,
    ) -> bool {
        let Some(found) = self.records.get_mut(session) else {
            return false;
        };
        let mut changed = false;
        if found.pid != Some(pid) {
            found.pid = Some(pid);
            changed = true;
        }
        if started_at.is_some() && found.pid_started_at != started_at {
            found.pid_started_at = started_at;
            changed = true;
        }
        if found.folder.is_none()
            && let Some(dir) = folder
        {
            found.folder = Some(dir);
            changed = true;
        }
        changed
    }

    /// Returns `(pid, pid_started_at)` for `session` when known (either from
    /// this run's live record or restored from `Snapshot.sessions`).
    pub(crate) fn process_of(&self, session: &SessionId) -> Option<(u32, Option<Time>)> {
        if let Some(found) = self.records.get(session)
            && let Some(pid) = found.pid
        {
            return Some((pid, found.pid_started_at));
        }
        let saved = self.restored.get(session)?;
        Some((saved.pid?, saved.pid_started_at))
    }

    /// Every record that is not forgotten at `now`, in no set order: the
    /// session list sorts what it shows.
    pub(crate) fn live(&self, now: Time) -> impl Iterator<Item = (&SessionId, &Record)> {
        self.records
            .iter()
            .filter(move |(_, record)| !record.is_expired(now))
    }

    /// How many sessions are known at `now`, and how many of those are active.
    pub(crate) fn counts(&self, now: Time) -> (usize, usize) {
        self.live(now).fold((0, 0), |(known, active), (_, record)| {
            (known + 1, active + usize::from(record.is_active(now)))
        })
    }

    /// Records the completion outcome of a request on `session`: resets
    /// `starved` to `0` on a usable response, increments by `1` on starvation.
    /// Never resurrects an expired session.
    pub(crate) fn record_outcome(&mut self, session: &SessionId, usable: bool, now: Time) {
        if let Some(record) = self.records.get_mut(session)
            && !record.is_expired(now)
        {
            record.starved = if usable {
                0
            } else {
                record.starved.saturating_add(1)
            };
        }
    }

    /// Maximum `starved` counter across active sessions only.
    pub(crate) fn starved_max(&self, now: Time) -> u32 {
        self.live(now)
            .filter(|(_, record)| record.is_active(now))
            .map(|(_, record)| record.starved)
            .max()
            .unwrap_or(0)
    }

    /// Expires sessions idle for more than [`SESSION_IDLE_TTL`] with no
    /// requests in flight.
    ///
    /// Long-running in-flight requests keep their session alive regardless of
    /// `last_seen`. Sessions referenced by an active `SessionEnd` rule retain
    /// their PID metadata in `restored` so upkeep can still end the rule when
    /// the client exits.
    pub(crate) fn sweep(&mut self, now: Time, keep_pid: impl Fn(&SessionId) -> bool) {
        let mut preserve = Vec::new();
        self.records.retain(|id, record| {
            if !record.is_expired(now) {
                return true;
            }
            if keep_pid(id) && record.pid.is_some() {
                let folder = record
                    .folder
                    .as_ref()
                    .and_then(|p| Text::new(&p.to_string_lossy()));
                preserve.push(SessionSave {
                    id: id.clone(),
                    client: record.client.clone(),
                    launch_id: record.launch,
                    folder,
                    pid: record.pid,
                    pid_started_at: record.pid_started_at,
                    title: record.title.clone(),
                    first_seen_at: record.first_seen,
                    last_seen_at: record.last_seen,
                });
            }
            false
        });
        self.restored
            .retain(|id, saved| now - saved.last_seen_at <= SESSION_IDLE_TTL || keep_pid(id));
        for saved in preserve {
            if self.restored.len() < MAX_SESSIONS {
                self.restored.insert(saved.id.clone(), saved);
            }
        }
    }

    /// At most `max` sessions whose title is due at `now`: active ones,
    /// those with a request in flight or seen in the last two minutes,
    /// whose files were never read or were read at least their current
    /// interval ago (`every` normally, backing off on consecutive misses),
    /// and that `readable` lets through. Those never read come first, then
    /// those read longest ago.
    pub(crate) fn titles_due(
        &self,
        now: Time,
        every: Duration,
        max: usize,
        readable: impl Fn(&SessionId) -> bool,
    ) -> Vec<TitleDue> {
        let mut due: Vec<(&SessionId, &Record)> = self
            .records
            .iter()
            .filter(|(_, record)| record.is_active(now))
            .filter(|(_, record)| {
                record
                    .title_read_at
                    .is_none_or(|at| now - at >= record.title_interval(every))
            })
            .filter(|(session, _)| readable(session))
            .collect();
        due.sort_by_key(|(_, record)| record.title_read_at);
        due.into_iter()
            .take(max)
            .map(|(session, record)| TitleDue {
                session: session.clone(),
                launch: record.launch,
                project: record.project.clone(),
            })
            .collect()
    }

    /// Stores the result of reading `session`'s title files at `now`, returning
    /// whether the stored title changed.
    ///
    /// Ignored if the session was evicted while reading. When no title is found,
    /// clears the stored title and increments the negative-cache miss counter
    /// while preserving the last known project folder.
    pub(crate) fn titled(
        &mut self,
        session: &SessionId,
        title: Option<Text>,
        project: Option<PathBuf>,
        now: Time,
    ) -> bool {
        let Some(found) = self.records.get_mut(session) else {
            return false;
        };
        found.title_read_at = Some(now);
        if title.is_some() {
            found.title_misses = 0;
        } else {
            found.title_misses = found.title_misses.saturating_add(1);
        }
        if project.is_some() {
            found.project = project;
        }
        let changed = found.title != title;
        found.title = title;
        changed
    }

    /// Records that a request of `session` for `model` was routed to or
    /// completed on `account` at `at`.
    pub(crate) fn placed(
        &mut self,
        session: &SessionId,
        model: &Model,
        account: AccountId,
        at: Time,
    ) {
        let Some(found) = self.records.get_mut(session) else {
            return;
        };
        if let Some(used) = found
            .models
            .iter_mut()
            .find(|used| used.model.id() == model.id())
        {
            used.placed = Some(Placed { account, at });
        }
    }

    /// Clears model placements pointing to an account that has left the pool.
    pub(crate) fn forget_account(&mut self, account: AccountId) {
        for record in self.records.values_mut() {
            for used in &mut record.models {
                if used.placed.is_some_and(|placed| placed.account == account) {
                    used.placed = None;
                }
            }
        }
    }

    /// Keeps `decision`, made at `now`, as the last one for `session`.
    pub(crate) fn decided(&mut self, session: &SessionId, decision: Decision, now: Time) {
        if let Some(found) = self.records.get_mut(session) {
            found.last = Some((now, decision));
        }
    }

    /// Counts the end of a request of `session` at `now`, which named
    /// `model`, with the tokens its reply reported.
    pub(crate) fn ended(
        &mut self,
        session: &SessionId,
        now: Time,
        model: Option<&Model>,
        usage: Option<&Usage>,
    ) {
        let Some(found) = self.records.get_mut(session) else {
            return;
        };
        found.in_flight = found.in_flight.saturating_sub(1);
        // Advance `last_seen` monotonically even if the wall clock stepped back.
        found.last_seen = found.last_seen.max(now);
        let (Some(model), Some(usage)) = (model, usage) else {
            return;
        };
        // The request counted its model when it opened, and a record with a
        // request in flight is never forgotten, so the model is there.
        if let Some(used) = found
            .models
            .iter_mut()
            .find(|used| used.model.id() == model.id())
        {
            used.totals.add(usage);
        }
    }

    /// Evicts the idlest session with no requests in flight when at capacity.
    ///
    /// Sessions with active in-flight requests are never evicted, allowing the
    /// table to exceed [`MAX_SESSIONS`] temporarily under extreme concurrency.
    fn make_room(&mut self) {
        if self.records.len() < MAX_SESSIONS {
            return;
        }
        let idlest = self
            .records
            .iter()
            .filter(|(_, record)| record.in_flight == 0)
            .min_by_key(|(_, record)| record.last_seen)
            .map(|(session, _)| session.clone());
        if let Some(session) = idlest {
            self.records.remove(&session);
        }
    }
}

#[cfg(test)]
impl Sessions {
    /// The requests of `session` open now, when it has a record.
    pub(crate) fn in_flight(&self, session: &SessionId) -> Option<u32> {
        self.records.get(session).map(|record| record.in_flight)
    }

    /// The requests `session` has opened, when it has a record.
    pub(crate) fn requests(&self, session: &SessionId) -> Option<u64> {
        self.records.get(session).map(|record| record.requests)
    }

    /// The input and output tokens `session` used with `model`.
    pub(crate) fn tokens(
        &self,
        session: &SessionId,
        model: &tug_domain::ModelId,
    ) -> Option<(u64, u64)> {
        let record = self.records.get(session)?;
        let used = record.models.iter().find(|used| used.model.id() == model)?;
        Some((used.totals.input, used.totals.output))
    }

    /// What the last decision for a request of `session` answered.
    pub(crate) fn last(&self, session: &SessionId) -> Option<tug_domain::Answer> {
        let record = self.records.get(session)?;
        record
            .last
            .as_ref()
            .map(|(_, decision)| decision.answer.clone())
    }

    /// `session`'s title, when it has a record and a title.
    pub(crate) fn title(&self, session: &SessionId) -> Option<String> {
        let record = self.records.get(session)?;
        record.title.as_ref().map(ToString::to_string)
    }

    /// When the title job last read `session`'s files, when it has a record.
    pub(crate) fn title_read_at(&self, session: &SessionId) -> Option<Time> {
        self.records.get(session)?.title_read_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Time = Time::from_millis(1_800_000_000_000);

    fn session(id: &str) -> SessionId {
        SessionId::try_from(id).unwrap()
    }

    fn usage(json: &[u8]) -> Usage {
        let mut scanner = tug_providers::StreamScanner::json();
        scanner.feed(json);
        scanner.finish();
        scanner.usage().unwrap()
    }

    fn none() -> Option<PathBuf> {
        None
    }

    /// A session tracks at most 32 distinct models so a misbehaving client
    /// sending arbitrary model IDs cannot grow the per-request scan unbounded.
    /// The 33rd model evicts the least recently seen entry.
    #[test]
    fn a_session_keeps_32_models_and_the_33rd_replaces_the_one_seen_longest_ago() {
        let mut sessions = Sessions::default();
        let one = session("one");
        let model = |number: u32| {
            Model::new(
                tug_domain::ModelId::new(&format!("claude-made-up-{number}")).unwrap(),
                tug_domain::Family::Opus,
            )
        };
        let second = |seconds: u32| NOW + Duration::from_secs(u64::from(seconds));
        for number in 0..32 {
            let at = second(number);
            let _ = sessions.opened(
                &one,
                Provider::Anthropic,
                None,
                none,
                Some(&model(number)),
                at,
                |_| false,
            );
        }
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            Some(&model(0)),
            second(40),
            |_| false,
        );
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            Some(&model(99)),
            second(41),
            |_| false,
        );
        let kept: Vec<String> = sessions.records[&one]
            .models
            .iter()
            .map(|used| used.model.id().as_str().to_owned())
            .collect();
        assert_eq!(kept.len(), 32);
        assert!(kept.contains(&"claude-made-up-0".to_owned()), "seen again");
        assert!(
            !kept.contains(&"claude-made-up-1".to_owned()),
            "seen longest ago"
        );
        assert!(kept.contains(&"claude-made-up-99".to_owned()));
    }

    /// A request carrying a known launch replaces an ended launch (and its
    /// folder) on the session, while an active launch stays intact and requests
    /// without a launch make no change.
    #[test]
    fn a_known_launch_replaces_an_ended_one_with_its_folder() {
        let mut sessions = Sessions::default();
        let one = session("one");
        let (first, second, third) = (LaunchId::from(1), LaunchId::from(2), LaunchId::from(3));
        let at = |path: &'static str| move || Some(PathBuf::from(path));
        let running = |_: LaunchId| false;
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            Some((first, None)),
            at("/work/first"),
            None,
            NOW,
            running,
        );
        let ended = |launch: LaunchId| launch == first;
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            Some((second, None)),
            at("/work/second"),
            None,
            NOW,
            ended,
        );
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            Some((third, None)),
            at("/work/third"),
            None,
            NOW,
            ended,
        );
        let _ = sessions.opened(&one, Provider::Anthropic, None, none, None, NOW, |_| true);
        let found = &sessions.records[&one];
        assert_eq!(
            (found.launch, found.folder()),
            (Some(second), Some(Path::new("/work/second")))
        );
    }

    /// A record is made on a session's first request with that request's
    /// launch and folder, counts each request and each end, and adds the
    /// tokens by model.
    #[test]
    fn a_session_counts_its_requests_and_their_tokens() {
        let mut sessions = Sessions::default();
        let one = session("one");
        let opus = Model::new(
            tug_domain::ModelId::new("claude-opus-5").unwrap(),
            tug_domain::Family::Opus,
        );
        let launch = Some(LaunchId::from(7));
        let folder = || Some(PathBuf::from("/work"));
        assert!(sessions.opened(
            &one,
            Provider::Anthropic,
            Some((LaunchId::from(7), None)),
            folder,
            Some(&opus),
            NOW,
            |_| false
        ));
        assert!(!sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            Some(&opus),
            NOW,
            |_| false
        ));
        let reply = usage(br#"{"usage":{"input_tokens":5,"output_tokens":7}}"#);
        sessions.ended(&one, NOW, Some(&opus), Some(&reply));
        sessions.ended(&one, NOW, Some(&opus), Some(&reply));
        let found = &sessions.records[&one];
        let totals = Totals {
            input: 10,
            output: 14,
            cache_read: 0,
            cache_creation: 0,
        };
        assert_eq!(
            (
                found.launch,
                found.folder(),
                found.first_seen,
                found.in_flight,
                found.requests
            ),
            (launch, Some(Path::new("/work")), NOW, 0, 2)
        );
        let used = ModelUse {
            model: opus,
            requests: 2,
            totals,
            seen: NOW,
            placed: None,
        };
        assert_eq!(found.models, vec![used]);
        assert!(found.last.is_none());
    }

    /// Session `last_seen` moves only forward across request arrivals and ends,
    /// so a wall clock stepping backward preserves ordering and TTL.
    #[test]
    fn a_sessions_last_seen_moves_only_forward() {
        let mut sessions = Sessions::default();
        let one = session("one");
        let second = |seconds: u64| NOW + Duration::from_secs(seconds);
        let last_seen = |sessions: &Sessions| sessions.records[&one].last_seen;
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            None,
            second(10),
            |_| false,
        );
        sessions.ended(&one, second(5), None, None);
        assert_eq!(
            last_seen(&sessions),
            second(10),
            "an end with the clock set back"
        );
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            None,
            second(2),
            |_| false,
        );
        assert_eq!(
            last_seen(&sessions),
            second(10),
            "an arrival with the clock set back"
        );
        sessions.ended(&one, second(20), None, None);
        assert_eq!(last_seen(&sessions), second(20));
        let _ = sessions.opened(
            &one,
            Provider::Anthropic,
            None,
            none,
            None,
            second(30),
            |_| false,
        );
        assert_eq!(last_seen(&sessions), second(30));
    }

    /// At the cap the idlest record with nothing in flight goes, and a
    /// record with a request in flight stays however idle it is.
    #[test]
    fn at_the_cap_the_idlest_idle_session_makes_room() {
        let mut sessions = Sessions::default();
        let busy = session("busy");
        let _ = sessions.opened(&busy, Provider::Anthropic, None, none, None, NOW, |_| false);
        for index in 1..MAX_SESSIONS {
            let at = NOW + std::time::Duration::from_millis(u64::try_from(index).unwrap());
            let id = session(&format!("s{index}"));
            let _ = sessions.opened(&id, Provider::Anthropic, None, none, None, at, |_| false);
            sessions.ended(&id, at, None, None);
        }
        assert_eq!(sessions.records.len(), MAX_SESSIONS);
        let _ = sessions.opened(
            &session("new"),
            Provider::Anthropic,
            None,
            none,
            None,
            NOW,
            |_| false,
        );
        assert_eq!(sessions.records.len(), MAX_SESSIONS);
        assert!(sessions.records.contains_key(&busy));
        assert!(!sessions.records.contains_key(&session("s1")));
        assert!(sessions.records.contains_key(&session("s2")));
    }

    #[test]
    fn starved_counter_tracks_failures_resets_on_usable_and_reports_active_max_only() {
        let mut sessions = Sessions::default();
        let a = session("s-a");
        let b = session("s-b");
        let _ = sessions.opened(&a, Provider::Anthropic, None, none, None, NOW, |_| false);
        sessions.ended(&a, NOW, None, None);
        for _ in 0..5 {
            sessions.record_outcome(&a, false, NOW);
        }
        assert_eq!(
            (sessions.records[&a].starved(), sessions.starved_max(NOW)),
            (5, 5)
        );

        let later = NOW + SESSION_ACTIVE_WINDOW + Duration::from_secs(1);
        assert_eq!(sessions.starved_max(later), 0);

        let _ = sessions.opened(&b, Provider::Codex, None, none, None, later, |_| false);
        assert_eq!(sessions.records[&b].client, "codex");
        sessions.ended(&b, later, None, None);
        sessions.record_outcome(&b, false, later);
        sessions.record_outcome(&b, false, later);
        assert_eq!(sessions.starved_max(later), 2);
        sessions.record_outcome(&b, true, later);
        assert_eq!(sessions.starved_max(later), 0);
    }
}
