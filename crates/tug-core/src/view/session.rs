//! The session list: one row for each session the core remembers, built in one
//! hold of the lock from the core's own record of the session and the
//! conversations the pool holds for it. Nothing here is saved: after a restart
//! the list is empty until each session sends again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tug_domain::{
    AccountId, AccountName, Answer, Conversation, Decision, Model, SessionId, Text, Time,
};

use crate::core::{Core, State};
use crate::event::EventId;
use crate::launch::LaunchId;
use crate::session::{Placed, Record, Totals};

/// One client session, as the session list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    id: SessionId,
    launch: Option<LaunchId>,
    folder: Option<PathBuf>,
    title: Option<Text>,
    first_seen: Time,
    last_seen: Time,
    active: bool,
    in_flight: u32,
    requests: u64,
    conversations: u32,
    starved: u32,
    models: Vec<ModelView>,
    last_decision: Option<(Time, Decision)>,
    /// The name of each account the view names, as the pool held it at the
    /// read.
    names: Vec<(AccountId, AccountName)>,
}

impl SessionView {
    /// The client's session ID.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The launch of its first request, when `tug claude` started it.
    #[must_use]
    pub fn launch(&self) -> Option<LaunchId> {
        self.launch
    }

    /// The folder its launch's client started in, which it keeps after the
    /// launch has ended. A session that reached the proxy without `tug claude`
    /// has none.
    #[must_use]
    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// Its title, as the title job read it from Claude Code's files.
    #[must_use]
    pub fn title(&self) -> Option<&Text> {
        self.title.as_ref()
    }

    /// When its first request opened.
    #[must_use]
    pub fn first_seen(&self) -> Time {
        self.first_seen
    }

    /// When a request of it last opened or ended.
    #[must_use]
    pub fn last_seen(&self) -> Time {
        self.last_seen
    }

    /// Whether a request of it is open, or one was seen in the last two
    /// minutes.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Its requests open now.
    #[must_use]
    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Its requests since its first.
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.requests
    }

    /// Its conversations that have not expired: a session with four
    /// subagents has five.
    #[must_use]
    pub fn conversations(&self) -> u32 {
        self.conversations
    }

    /// Consecutive unserved/failed completion attempts for this session.
    #[must_use]
    pub fn starved(&self) -> u32 {
        self.starved
    }

    /// The models its requests named, in the order first named.
    #[must_use]
    pub fn models(&self) -> &[ModelView] {
        &self.models
    }

    /// The last decision for one of its requests, with when it was made.
    #[must_use]
    pub fn last_decision(&self) -> Option<(Time, &Decision)> {
        self.last_decision
            .as_ref()
            .map(|(at, decision)| (*at, decision))
    }

    /// Whether one of its models is placed on `account`.
    #[must_use]
    pub fn is_on(&self, account: AccountId) -> bool {
        self.models
            .iter()
            .any(|model| model.account.as_ref().is_some_and(|(id, _)| *id == account))
    }

    /// The name of `account`, which the view names in a model's placement or
    /// in its last decision, as the pool held it at the read. `None` for an
    /// account the pool no longer had then.
    #[must_use]
    pub fn name_of(&self, account: AccountId) -> Option<&AccountName> {
        self.names
            .iter()
            .find(|(id, _)| *id == account)
            .map(|(_, name)| name)
    }
}

/// One model a session's requests named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelView {
    model: Model,
    account: Option<(AccountId, AccountName)>,
    placed_at: Option<Time>,
    requests: u64,
    totals: Totals,
}

impl ModelView {
    /// The model, with its family.
    #[must_use]
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The account the session's last routed attempt for this model went to,
    /// with its name.
    #[must_use]
    pub fn account(&self) -> Option<(AccountId, &AccountName)> {
        self.account.as_ref().map(|(id, name)| (*id, name))
    }

    /// When that attempt was routed, or when it ended.
    #[must_use]
    pub fn placed_at(&self) -> Option<Time> {
        self.placed_at
    }

    /// The session's requests that named it.
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.requests
    }

    /// The tokens their replies reported.
    #[must_use]
    pub fn totals(&self) -> Totals {
        self.totals
    }
}

impl Core {
    /// Every session the core remembers, newest activity first, and the ID
    /// of the last event the list reflects. A session idle for more than an
    /// hour with nothing in flight is forgotten.
    #[must_use]
    pub fn sessions(&self) -> (Vec<SessionView>, EventId) {
        self.read(sessions)
    }

    /// One live session by ID, or `None` when not currently in memory.
    #[must_use]
    pub fn session(&self, id: &SessionId) -> (Option<SessionView>, EventId) {
        self.read(|state, now| {
            let record = state.sessions.record(id, now)?;
            let conversations: Vec<&Conversation> = state
                .pool
                .conversations()
                .iter()
                .filter(|(sid, c)| *sid == id && !c.is_expired(now))
                .map(|(_, c)| c)
                .collect();
            Some(view(state, id, record, &conversations, now))
        })
    }
}

/// Builds the session list at `now`, sorted by most recent activity first and
/// breaking ties by session ID.
fn sessions(state: &State, now: Time) -> Vec<SessionView> {
    let mut by_session: HashMap<&SessionId, Vec<&Conversation>> = HashMap::new();
    for (session, conversation) in state.pool.conversations().iter() {
        if !conversation.is_expired(now) {
            by_session.entry(session).or_default().push(conversation);
        }
    }
    let mut views: Vec<SessionView> = state
        .sessions
        .live(now)
        .map(|(id, record)| {
            let conversations = by_session.get(id).map_or(&[][..], Vec::as_slice);
            view(state, id, record, conversations, now)
        })
        .collect();
    views.sort_by(|a, b| {
        b.last_seen
            .cmp(&a.last_seen)
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    views
}

/// One row: `record` with the session's `conversations`.
fn view(
    state: &State,
    id: &SessionId,
    record: &Record,
    conversations: &[&Conversation],
    now: Time,
) -> SessionView {
    let named = |account: AccountId| {
        let found = state.pool.account(account)?;
        Some((account, found.name().clone()))
    };
    let models: Vec<ModelView> = record
        .models()
        .iter()
        .map(|used| {
            let placed = used.placed();
            let account = placed.and_then(|placed| named(placed.account()));
            let placed_at = account.as_ref().and_then(|_| placed.map(Placed::at));
            ModelView {
                model: used.model().clone(),
                account,
                placed_at,
                requests: used.requests(),
                totals: used.totals(),
            }
        })
        .collect();
    let last_decision = record.last().cloned();
    let mut names: Vec<(AccountId, AccountName)> = Vec::new();
    let mentioned = models
        .iter()
        .filter_map(|model| model.account.as_ref().map(|(id, _)| *id))
        .chain(
            last_decision
                .iter()
                .flat_map(|(_, decision)| accounts_of(decision)),
        );
    for account in mentioned {
        if !names.iter().any(|(id, _)| *id == account)
            && let Some(name) = named(account)
        {
            names.push(name);
        }
    }
    SessionView {
        id: id.clone(),
        launch: record.launch(),
        folder: record.folder().map(Path::to_path_buf),
        title: record.title().cloned(),
        first_seen: record.first_seen(),
        last_seen: record.last_seen(),
        active: record.is_active(now),
        in_flight: record.in_flight(),
        requests: record.requests(),
        conversations: u32::try_from(conversations.len()).unwrap_or(u32::MAX),
        starved: record.starved(),
        models,
        last_decision,
        names,
    }
}

/// Every account `decision` names: the one that served, and each passed
/// over.
fn accounts_of(decision: &Decision) -> impl Iterator<Item = AccountId> + '_ {
    let served = match &decision.answer {
        Answer::Serve(serve) => Some(serve.account),
        Answer::Wait { .. } | Answer::Refuse(_) => None,
    };
    served
        .into_iter()
        .chain(decision.passed_over.iter().map(|passed| passed.account))
}

#[cfg(test)]
mod tests;
