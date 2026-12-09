//! The session list, session detail, and session decision timeline:
//! `GET /v1/sessions`, `GET /v1/sessions/{id}`, and
//! `GET /v1/sessions/{id}/timeline`.

use tug_core::{
    AccountId, Core, EventId, ModelView, Role as DomainRole, RuleView, SessionView, Time,
};
use tug_domain::{Answer, Decision, How, Provider as DomainProvider, Reply, WaitKind, Why};
use tug_protocol::{
    AccountRef, DecisionAnswer, DecisionPassedOver, DecisionRecord, LastDecision, PassedOver,
    PassedOverWhy, PoolReply, Role, ServeHow, Session, SessionDetail, SessionList, SessionModel,
    SessionTimeline, Text, Tokens, WaitKind as WireWait,
};
use tug_store::{DecisionRow, ModelUsageRow, SessionEntry, TimelinePage};

use super::account::{cannot_serve, named};
use super::{family, optional_timestamp, provider, timestamp};

/// `GET /v1/sessions`, every session or, with `on`, those with a model
/// placed on that account.
pub(crate) fn list(views: &[SessionView], last: EventId, on: Option<AccountId>) -> SessionList {
    SessionList {
        sessions: views
            .iter()
            .filter(|view| on.is_none_or(|account| view.is_on(account)))
            .map(session)
            .collect(),
        last_event: Text::new(&last.to_string()),
    }
}

fn session(view: &SessionView) -> Session {
    Session {
        id: Text::new(view.id().as_str()),
        launch: view.launch().map(u64::from),
        folder: view
            .folder()
            .map(|folder| Text::new(&folder.display().to_string())),
        title: view.title().map(|title| Text::new(title.as_str())),
        first_seen: timestamp(view.first_seen()),
        last_seen: timestamp(view.last_seen()),
        active: view.is_active(),
        in_flight: view.in_flight(),
        requests: view.requests(),
        conversations: view.conversations(),
        models: view.models().iter().map(model).collect(),
        last_decision: view
            .last_decision()
            .map(|(at, decision)| last_decision(view, at, decision)),
        starved: view.starved(),
    }
}

fn model(view: &ModelView) -> SessionModel {
    let totals = view.totals();
    SessionModel {
        model: Text::new(view.model().id().as_str()),
        family: family(view.model().family()),
        account: view.account().map(|(id, name)| named(id, Some(name))),
        placed_at: optional_timestamp(view.placed_at()),
        requests: view.requests(),
        tokens: Tokens {
            input: totals.input,
            output: totals.output,
            cache_read: totals.cache_read,
            cache_creation: totals.cache_creation,
        },
    }
}

/// What the pool decided for the session's last request, made at `at`.
/// Each account is named as the pool held it at the read.
fn last_decision(view: &SessionView, at: Time, decision: &Decision) -> LastDecision {
    let name = |account| named(account, view.name_of(account));
    let answer = match &decision.answer {
        Answer::Serve(serve) => DecisionAnswer::Serve {
            account: name(serve.account),
            how: how(serve.how),
        },
        Answer::Wait { until, kind } => DecisionAnswer::Wait {
            until: timestamp(*until),
            wait: match kind {
                WaitKind::Hold => WireWait::Hold,
                WaitKind::Inline => WireWait::Inline,
            },
        },
        Answer::Refuse(reply) => DecisionAnswer::Refuse {
            reply: pool_reply(reply),
        },
    };
    let passed_over = decision
        .passed_over
        .iter()
        .map(|passed| {
            let (why, reason) = match &passed.why {
                Why::Tried(_) => (PassedOverWhy::Tried, None),
                Why::Cannot(reason) => (PassedOverWhy::Cannot, Some(cannot_serve(*reason))),
                Why::Ranked => (PassedOverWhy::Ranked, None),
            };
            PassedOver {
                account: name(passed.account),
                why,
                reason,
            }
        })
        .collect();
    LastDecision {
        at: timestamp(at),
        answer,
        passed_over,
    }
}

/// How an account was found for a request.
fn how(how: How) -> ServeHow {
    match how {
        How::Current => ServeHow::Current,
        How::Moved => ServeHow::Moved,
        How::Diverted => ServeHow::Diverted,
        How::Recheck => ServeHow::Recheck,
        How::Detour => ServeHow::Detour,
        How::SameAccount => ServeHow::SameAccount,
        How::CreditsRecheck => ServeHow::CreditsRecheck,
        How::Pinned => ServeHow::Pinned,
        How::Reserved => ServeHow::Reserved,
        How::Overflow => ServeHow::Overflow,
        How::CordonedKeep => ServeHow::CordonedKeep,
        How::ExtraUsage => ServeHow::ExtraUsage,
        How::Distributed => ServeHow::Distributed,
        How::Draining => ServeHow::Draining,
        How::Untagged => ServeHow::Untagged,
        How::Reclaimed => ServeHow::Reclaimed,
        How::Rollover => ServeHow::Rollover,
    }
}

/// The pool's own answer to a request, by the domain's name for it.
fn pool_reply(reply: &Reply) -> PoolReply {
    match reply {
        Reply::Exhausted(_) => PoolReply::Exhausted,
        Reply::Billing => PoolReply::Billing,
        Reply::Refused { .. } => PoolReply::Refused,
        Reply::KeptCreditsRefusal => PoolReply::KeptCreditsRefusal,
        Reply::Unrenewed { .. } => PoolReply::Unrenewed,
        Reply::RateLimited { .. } => PoolReply::RateLimited,
        Reply::BareRateLimit { .. } => PoolReply::BareRateLimit,
        Reply::UpstreamFailed => PoolReply::UpstreamFailed,
        Reply::ModelBlocked { .. } => PoolReply::ModelBlocked,
        Reply::ModelHeld { .. } => PoolReply::ModelHeld,
        Reply::Reserved { .. } => PoolReply::Reserved,
        Reply::RuleUnavailable { .. } => PoolReply::RuleUnavailable,
        Reply::PinnedAccountGone { .. } => PoolReply::PinnedAccountGone,
        Reply::PinnedAccountError { .. } => PoolReply::PinnedAccountError,
        Reply::ModelUnsupported { .. } => PoolReply::ModelUnsupported,
        Reply::PinnedWrongProvider { .. } => PoolReply::PinnedWrongProvider,
    }
}

/// Inputs gathered from live memory and `StoreReader` for `GET /v1/sessions/{id}`.
pub(crate) struct DetailInputs {
    pub(crate) live: Option<SessionView>,
    pub(crate) stored: Option<SessionEntry>,
    pub(crate) persisted_usage: Vec<ModelUsageRow>,
    pub(crate) rules: Vec<RuleView>,
    pub(crate) last_stored_decision: Option<DecisionRow>,
    pub(crate) last_event: EventId,
}

/// Builds `GET /v1/sessions/{id}` from live and persisted state.
pub(crate) fn detail(core: &Core, inputs: DetailInputs) -> Option<SessionDetail> {
    let DetailInputs {
        live,
        stored,
        persisted_usage,
        rules,
        last_stored_decision,
        last_event,
    } = inputs;
    if live.is_none() && stored.is_none() {
        return None;
    }
    let live_last = live
        .as_ref()
        .and_then(|v| v.last_decision().map(|(at, d)| (v, at, d)));
    let last_decision = match (last_stored_decision, live_last) {
        (Some(row), Some((v, at, d))) if at > row.entry.ts => Some(live_decision_record(v, at, d)),
        (Some(row), _) => Some(decision_row(core, row)),
        (None, Some((v, at, d))) => Some(live_decision_record(v, at, d)),
        (None, None) => None,
    };
    let rules = rules.iter().map(super::rules::rule).collect();
    let persisted_usage = persisted_usage
        .into_iter()
        .map(super::usage::model_usage)
        .collect();
    match (live, stored) {
        (Some(v), stored) => Some(detail_from_live(
            &v,
            stored.as_ref(),
            persisted_usage,
            rules,
            last_decision,
            last_event,
        )),
        (None, Some(s)) => Some(detail_from_stored(
            s,
            persisted_usage,
            rules,
            last_decision,
            last_event,
        )),
        (None, None) => None,
    }
}

fn detail_from_live(
    v: &SessionView,
    stored: Option<&SessionEntry>,
    persisted_usage: Vec<tug_protocol::ModelUsage>,
    rules: Vec<tug_protocol::Rule>,
    last_decision: Option<DecisionRecord>,
    last_event: EventId,
) -> SessionDetail {
    SessionDetail {
        id: Text::new(v.id().as_str()),
        client: Text::new(stored.map_or("claude-code", |s| s.client.as_str())),
        launch: v
            .launch()
            .map(u64::from)
            .or_else(|| stored.and_then(|s| s.launch_id.map(u64::from))),
        folder: v
            .folder()
            .map(|f| Text::new(&f.display().to_string()))
            .or_else(|| stored.and_then(|s| s.folder.as_ref().map(|f| Text::new(f.as_str())))),
        pid: stored.and_then(|s| s.pid),
        title: v
            .title()
            .map(|t| Text::new(t.as_str()))
            .or_else(|| stored.and_then(|s| s.title.as_ref().map(|t| Text::new(t.as_str())))),
        first_seen: timestamp(
            stored.map_or_else(|| v.first_seen(), |s| s.first_seen_at.min(v.first_seen())),
        ),
        last_seen: timestamp(v.last_seen()),
        active: v.is_active(),
        in_flight: v.in_flight(),
        requests: v.requests(),
        conversations: v.conversations(),
        models: v.models().iter().map(model).collect(),
        persisted_usage,
        rules,
        last_decision,
        last_event: Text::new(&last_event.to_string()),
    }
}

fn detail_from_stored(
    s: SessionEntry,
    persisted_usage: Vec<tug_protocol::ModelUsage>,
    rules: Vec<tug_protocol::Rule>,
    last_decision: Option<DecisionRecord>,
    last_event: EventId,
) -> SessionDetail {
    SessionDetail {
        id: Text::new(s.id.as_str()),
        client: Text::new(&s.client),
        launch: s.launch_id.map(u64::from),
        folder: s.folder.as_ref().map(|f| Text::new(f.as_str())),
        pid: s.pid,
        title: s.title.as_ref().map(|t| Text::new(t.as_str())),
        first_seen: timestamp(s.first_seen_at),
        last_seen: timestamp(s.last_seen_at),
        active: false,
        in_flight: 0,
        requests: 0,
        conversations: 0,
        models: Vec::new(),
        persisted_usage,
        rules,
        last_decision,
        last_event: Text::new(&last_event.to_string()),
    }
}

/// Builds `GET /v1/sessions/{id}/timeline` from a `StoreReader` page.
pub(crate) fn timeline(core: &Core, session_id: &str, page: TimelinePage) -> SessionTimeline {
    SessionTimeline {
        session: Text::new(session_id),
        entries: page
            .rows
            .into_iter()
            .map(|row| decision_row(core, row))
            .collect(),
        next_cursor: page.next_cursor,
    }
}

fn account_ref(core: &Core, id: AccountId) -> AccountRef {
    let name = core.account(id).map(|(v, _)| v.account().name().clone());
    named(id, name.as_ref())
}

fn role_out(role: DomainRole) -> Role {
    match role {
        DomainRole::Main => Role::Main,
        DomainRole::Subagent => Role::Subagent,
    }
}

fn decision_row(core: &Core, row: DecisionRow) -> DecisionRecord {
    let e = row.entry;
    let passed_over = e
        .passed_over
        .into_iter()
        .map(|p| DecisionPassedOver {
            account: account_ref(core, AccountId::from(p.account_id)),
            reason: Text::new(&p.reason),
        })
        .collect();
    DecisionRecord {
        id: Some(row.id),
        at: timestamp(e.ts),
        request_id: e.request_id.as_deref().map(Text::new),
        launch: e.launch_id.map(u64::from),
        provider: provider(e.provider),
        model: e.model.as_deref().map(Text::new),
        advisor_model: e.advisor_model.as_deref().map(Text::new),
        role: role_out(e.role),
        account: e.account_id.map(|id| account_ref(core, id)),
        outcome: Text::new(&e.outcome_kind),
        how: e.how.as_deref().map(Text::new),
        reason: e.reason.as_deref().map(Text::new),
        moved: e.moved,
        from_account: e.from_account_id.map(|id| account_ref(core, id)),
        passed_over,
        rule_ids: e.rule_ids.iter().map(|id| Text::new(id.as_str())).collect(),
    }
}

/// Fallback when a `StoreReader` has not persisted a live session's decision yet.
fn live_decision_record(view: &SessionView, at: Time, decision: &Decision) -> DecisionRecord {
    let name = |id| named(id, view.name_of(id));
    let (outcome, account, how_word, reason) = match &decision.answer {
        Answer::Serve(s) => (
            "serve",
            Some(name(s.account)),
            Some(how(s.how).as_str()),
            None,
        ),
        Answer::Wait { kind, .. } => (
            "wait",
            None,
            Some(match kind {
                WaitKind::Hold => "hold",
                WaitKind::Inline => "inline",
            }),
            None,
        ),
        Answer::Refuse(r) => ("refuse", None, None, Some(pool_reply(r).as_str())),
    };
    let passed_over = decision
        .passed_over
        .iter()
        .map(|p| DecisionPassedOver {
            account: name(p.account),
            reason: Text::new(match &p.why {
                Why::Tried(_) => "tried",
                Why::Cannot(r) => cannot_serve(*r).as_str(),
                Why::Ranked => "ranked",
            }),
        })
        .collect();
    DecisionRecord {
        id: None,
        at: timestamp(at),
        request_id: None,
        launch: view.launch().map(u64::from),
        provider: provider(DomainProvider::Anthropic),
        model: None,
        advisor_model: None,
        role: Role::Main,
        account,
        outcome: Text::new(outcome),
        how: how_word.map(Text::new),
        reason: reason.map(Text::new),
        moved: false,
        from_account: None,
        passed_over,
        rule_ids: Vec::new(),
    }
}
