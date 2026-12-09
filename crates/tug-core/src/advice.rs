//! Session move advice, decline cooldowns, and Stop-hook once-only notice state.
//!
//! Evaluates domain move advice for active sessions, tracks operator decline
//! cooldowns, and caches once-only Stop-hook notices backed by acknowledged
//! [`Save::AdviceNotice`] writes to `state.db`.

use std::collections::HashMap;

use tug_domain::{
    NoticeState, SessionAdviceOutcome, SessionId, StopHookAction, Time, advance, session_advice,
    stop_hook_transition,
};

use crate::core::Core;
use crate::error::Error;
use crate::event::EventId;
use crate::save::Save;

/// In-memory cache of persisted Stop-hook notice state per session.
#[derive(Debug, Default)]
pub(crate) struct AdviceState {
    notices: HashMap<SessionId, NoticeState>,
}

impl AdviceState {
    pub(crate) fn restore(entries: Vec<(SessionId, NoticeState)>) -> AdviceState {
        AdviceState {
            notices: entries.into_iter().collect(),
        }
    }
}

/// Outcome of declining session move advice (`POST /v1/sessions/{id}/advice/decline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdviceDeclineOutcome {
    /// Whether a cooldown was recorded (`false` when `pool.session_advice.enabled` is off).
    pub recorded: bool,
    /// When the cooldown expires, if recorded.
    pub cooldown_until: Option<Time>,
}

impl Core {
    /// Evaluates session move advice for `session` at `now`, paired with the
    /// latest event ID (`GET /v1/sessions/{id}/advice`).
    #[must_use]
    pub fn session_advice(&self, session: &SessionId) -> (SessionAdviceOutcome, EventId) {
        self.read(|state, now| session_advice(&state.pool, session, now))
    }

    /// Declines move advice for `session`, arming
    /// `pool.session_advice.cooldown_minutes`.
    #[must_use]
    pub fn decline_session_advice(&self, session: &SessionId) -> AdviceDeclineOutcome {
        self.with(|state, _, now| {
            let recorded = state.pool.note_advice_cooldown(session, now);
            let cooldown_until = state.pool.advice_cooldown_until(session, now);
            AdviceDeclineOutcome {
                recorded,
                cooldown_until,
            }
        })
    }

    /// Evaluates one Claude Code Stop-hook turn for `session`, persisting any
    /// once-only notice transition to SQLite BEFORE returning the action to
    /// emit.
    ///
    /// # Errors
    ///
    /// [`Error::NotSaved`] if persisting a changed notice state to SQLite fails.
    pub async fn stop_hook_turn(&self, session: &SessionId) -> Result<StopHookAction, Error> {
        let (action, prev, next, at) = self.with(|state, changed, now| {
            changed.absorb(advance(&mut state.pool, now));
            let advice = session_advice(&state.pool, session, now);
            let prev = state
                .advice
                .notices
                .get(session)
                .cloned()
                .unwrap_or_default();
            let (action, next) = stop_hook_transition(&advice, &prev);
            (action, prev, next, now)
        });
        if next != prev {
            self.save(|done| Save::AdviceNotice {
                session: session.clone(),
                state: next.clone(),
                now: at,
                done,
            })
            .await?;
            self.with(|state, _, _| {
                state.advice.notices.insert(session.clone(), next);
            });
        }
        Ok(action)
    }
}
