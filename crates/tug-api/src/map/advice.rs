//! Mapping between session move advice / Stop-hook views and `tug-protocol`
//! wire types.

use tug_core::{
    AdviceDeclineOutcome, AdviceReason as DomainReason, AdviceRecommendation as DomainRec,
    AdviceVia as DomainVia, EventId, SessionAdviceConfig, SessionAdviceOutcome,
    StopHookAction as DomainStopHook,
};
use tug_protocol::{
    AdviceDeclineReply, AdviceReason, AdviceRecommendation, AdviceVia, SessionAdvice,
    SessionAdviceSettings, StopHookAction, Text,
};

use super::account::named;
use super::optional_timestamp;

/// Maps [`SessionAdviceConfig`] onto [`SessionAdviceSettings`].
pub(crate) fn settings(cfg: SessionAdviceConfig) -> SessionAdviceSettings {
    SessionAdviceSettings {
        enabled: cfg.enabled,
        max_context_tokens: cfg.max_context_tokens,
        cooldown_minutes: cfg.cooldown_minutes,
        ask: cfg.ask,
    }
}

/// Maps [`SessionAdviceOutcome`] onto [`SessionAdvice`].
pub(crate) fn advice(outcome: &SessionAdviceOutcome, last: EventId) -> SessionAdvice {
    let account = match (outcome.account_id, outcome.account_name.as_ref()) {
        (Some(id), name) => Some(named(id, name)),
        (None, Some(name)) => Some(tug_protocol::AccountRef {
            id: 0,
            name: Some(Text::new(name.as_str())),
        }),
        (None, None) => None,
    };
    SessionAdvice {
        account,
        via: outcome.via.map(via),
        context: outcome.context,
        enabled: outcome.advice_enabled,
        ask: outcome.advice_ask,
        recommendation: outcome.recommendation.as_ref().map(recommendation),
        reason: reason(outcome.reason),
        last_event: Text::new(&last.to_string()),
    }
}

/// Maps [`AdviceDeclineOutcome`] onto [`AdviceDeclineReply`].
pub(crate) fn decline(outcome: AdviceDeclineOutcome) -> AdviceDeclineReply {
    AdviceDeclineReply {
        recorded: outcome.recorded,
        cooldown_until: optional_timestamp(outcome.cooldown_until),
    }
}

/// Maps [`DomainStopHook`] onto [`StopHookAction`].
pub(crate) fn stop_hook(action: &DomainStopHook) -> StopHookAction {
    match action {
        DomainStopHook::None => StopHookAction::None,
        DomainStopHook::PinnedUnavailable { account, to } => StopHookAction::PinnedUnavailable {
            account: Text::new(account.as_str()),
            to: to.as_ref().map(|name| Text::new(name.as_str())),
        },
        DomainStopHook::OutOfBand {
            account,
            to,
            reread,
            block,
        } => StopHookAction::OutOfBand {
            account: Text::new(account.as_str()),
            to: Text::new(to.as_str()),
            reread: *reread,
            block: *block,
        },
    }
}

fn via(via: DomainVia) -> AdviceVia {
    match via {
        DomainVia::Manual => AdviceVia::Manual,
        DomainVia::Affinity => AdviceVia::Affinity,
    }
}

fn reason(reason: DomainReason) -> AdviceReason {
    match reason {
        DomainReason::Disabled => AdviceReason::Disabled,
        DomainReason::UnknownSession => AdviceReason::UnknownSession,
        DomainReason::PinnedUnavailable => AdviceReason::PinnedUnavailable,
        DomainReason::ExpiryRoutingOff => AdviceReason::ExpiryRoutingOff,
        DomainReason::Cooldown => AdviceReason::Cooldown,
        DomainReason::ContextOverCeiling => AdviceReason::ContextOverCeiling,
        DomainReason::CurrentUnavailable => AdviceReason::CurrentUnavailable,
        DomainReason::RouterMoves => AdviceReason::RouterMoves,
        DomainReason::InBand => AdviceReason::InBand,
        DomainReason::OutOfBand => AdviceReason::OutOfBand,
        DomainReason::NoDestination => AdviceReason::NoDestination,
    }
}

fn recommendation(rec: &DomainRec) -> AdviceRecommendation {
    AdviceRecommendation {
        to: named(rec.to_id, Some(&rec.to_name)),
        reread: rec.reread,
    }
}
