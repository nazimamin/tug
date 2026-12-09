//! `/v1/sessions`: the client sessions the server remembers, session detail,
//! and cursor-paged decision timelines.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
use tug_core::{AccountId, RuleScope, SessionId};
use tug_protocol::{
    AdviceDeclineReply, ErrorCode, Problem, SessionAdvice, SessionDetail, SessionList,
    SessionTimeline, StopHookAction, Text,
};
use tug_store::{DecisionRow, ModelUsageRow, SessionEntry, StoreReader, TimelinePage};

use crate::map;
use crate::map::session::DetailInputs;
use crate::reply::{Refused, Reply};
use crate::routes::{Api, Routes, Verb};

const DEFAULT_TIMELINE_LIMIT: usize = 50;

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Get, "/v1/sessions", Some("sessions"), list)
        .add(
            Verb::Get,
            "/v1/sessions/{id}",
            Some("sessions.detail"),
            detail,
        )
        .add(
            Verb::Get,
            "/v1/sessions/{id}/timeline",
            Some("sessions.timeline"),
            timeline,
        )
        .add(
            Verb::Get,
            "/v1/sessions/{id}/advice",
            Some("sessions.advice"),
            advice,
        )
        .add(
            Verb::Post,
            "/v1/sessions/{id}/advice/decline",
            Some("sessions.advice"),
            decline_advice,
        )
        .add(
            Verb::Post,
            "/v1/sessions/{id}/advice/stop-hook",
            Some("sessions.advice"),
            stop_hook,
        )
}

/// Lists known client sessions ordered by most recent activity.
///
/// Pass `?account=<id>` to restrict results to sessions with a model currently
/// placed on that account.
#[utoipa::path(
    get,
    path = "/v1/sessions",
    operation_id = "sessions",
    tag = "sessions",
    params(("account" = Option<u64>, Query,
        description = "An account's ID: only the sessions with a model placed on it.")),
    responses(
        (status = 200, description = "The sessions, newest activity first.", body = SessionList),
        (status = 400, description = "`bad_request`: the query holds something other than one \
            `account` that is an ID.", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn list(State(api): State<Api>, uri: Uri) -> Result<Reply<SessionList>, Refused> {
    let on = account_query(uri.query())?;
    if let Some(account) = on
        && api.core.account(account).is_none()
    {
        return Err(Refused::new(ErrorCode::UnknownAccount, None));
    }
    let (views, last) = api.core.sessions();
    Ok(Reply::ok(map::session::list(&views, last, on)))
}

/// Returns combined live and persisted detail, active rules, per-model usage,
/// and the most recent routing decision for one session.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}",
    operation_id = "session_detail",
    tag = "sessions",
    params(("id" = String, Path, description = "The client session ID.")),
    responses(
        (status = 200, description = "Session detail, rules, usage, and last decision.",
            body = SessionDetail),
        (status = 400, description = "`invalid_rule`: malformed session ID.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_session`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn detail(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Reply<SessionDetail>, Refused> {
    let session_id = parse_session_id(id)?;
    let (live, last_event) = api.core.session(&session_id);
    let (stored, persisted_usage, last_stored_decision) =
        read_session_history(&api.tasks, api.reader.clone(), session_id.clone()).await?;
    let launch_id = live
        .as_ref()
        .and_then(tug_core::SessionView::launch)
        .or_else(|| stored.as_ref().and_then(|s| s.launch_id));
    let (all_rules, _) = api.core.rules();
    let rules = all_rules
        .into_iter()
        .filter(|view| match &view.rule.scope {
            RuleScope::Session(s) => *s == session_id,
            RuleScope::Launch(l) => launch_id == Some(*l),
            RuleScope::Profile(_) | RuleScope::Standing(_) => false,
        })
        .collect();
    let inputs = DetailInputs {
        live,
        stored,
        persisted_usage,
        rules,
        last_stored_decision,
        last_event,
    };
    let Some(detail) = map::session::detail(&api.core, inputs) else {
        return Err(Refused::new(ErrorCode::UnknownSession, None));
    };
    Ok(Reply::ok(detail))
}

/// Returns a cursor-paged, newest-first routing decision trail for one session
/// across restarts.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/timeline",
    operation_id = "session_timeline",
    tag = "sessions",
    params(
        ("id" = String, Path, description = "The client session ID."),
        ("before" = Option<i64>, Query, description = "Pagination cursor (row ID) for older entries."),
        ("limit" = Option<usize>, Query, description = "Maximum entries to return (1 to 500, default 50)."),
    ),
    responses(
        (status = 200, description = "Cursor-paged decision timeline, newest first.",
            body = SessionTimeline),
        (status = 400, description = "`invalid_rule` or `bad_request`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn timeline(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Reply<SessionTimeline>, Refused> {
    let session_id = parse_session_id(id)?;
    let (before, limit) = timeline_query(uri.query())?;
    let page = read_timeline(
        &api.tasks,
        api.reader.clone(),
        session_id.clone(),
        before,
        limit,
    )
    .await?;
    Ok(Reply::ok(map::session::timeline(
        &api.core,
        session_id.as_str(),
        page,
    )))
}

/// Evaluates whether moving a session to another account is advised under
/// expiry-aware pressure routing and the context ceiling.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/advice",
    operation_id = "session_advice",
    tag = "sessions",
    params(("id" = String, Path, description = "The client session ID.")),
    responses(
        (status = 200, description = "Session move advice and exact reason.", body = SessionAdvice),
        (status = 400, description = "`invalid_rule`: malformed session ID.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn advice(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Reply<SessionAdvice>, Refused> {
    let session_id = parse_session_id(id)?;
    let (outcome, last) = api.core.session_advice(&session_id);
    Ok(Reply::ok(map::advice::advice(&outcome, last)))
}

/// Declines session move advice and arms the configured advice cooldown.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/advice/decline",
    operation_id = "session_advice_decline",
    tag = "sessions",
    params(("id" = String, Path, description = "The client session ID.")),
    responses(
        (status = 200, description = "Decline cooldown recorded.", body = AdviceDeclineReply),
        (status = 400, description = "`invalid_rule`: malformed session ID.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn decline_advice(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Reply<AdviceDeclineReply>, Refused> {
    let session_id = parse_session_id(id)?;
    let outcome = api.core.decline_session_advice(&session_id);
    Ok(Reply::ok(map::advice::decline(outcome)))
}

/// Evaluates one Claude Code Stop hook turn and returns any action to display.
///
/// Persists once-only notice state in `state.db` before returning.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/advice/stop-hook",
    operation_id = "session_advice_stop_hook",
    tag = "sessions",
    params(("id" = String, Path, description = "The client session ID.")),
    responses(
        (status = 200, description = "Stop-hook action for this turn.", body = StopHookAction),
        (status = 400, description = "`invalid_rule`: malformed session ID.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn stop_hook(
    State(api): State<Api>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Reply<StopHookAction>, Refused> {
    let session_id = parse_session_id(id)?;
    let action = api
        .core
        .stop_hook_turn(&session_id)
        .await
        .map_err(|e| map::problem::refusal("POST /v1/sessions/{id}/advice/stop-hook", e))?;
    Ok(Reply::ok(map::advice::stop_hook(&action)))
}

async fn read_session_history(
    tasks: &tokio_util::task::TaskTracker,
    reader: Option<Arc<StoreReader>>,
    session_id: SessionId,
) -> Result<
    (
        Option<SessionEntry>,
        Vec<ModelUsageRow>,
        Option<DecisionRow>,
    ),
    Refused,
> {
    let Some(reader) = reader else {
        return Ok((None, Vec::new(), None));
    };
    tasks
        .spawn_blocking(move || {
            let stored = reader.session_record(&session_id)?;
            let usage = reader.session_usage_totals(&session_id)?;
            let last = reader.last_decision(&session_id)?;
            Ok::<_, tug_store::Error>((stored, usage, last))
        })
        .await
        .map_err(|error| Refused::internal("GET /v1/sessions/{id}", &error))?
        .map_err(|error| Refused::internal("GET /v1/sessions/{id}", &error))
}

async fn read_timeline(
    tasks: &tokio_util::task::TaskTracker,
    reader: Option<Arc<StoreReader>>,
    session_id: SessionId,
    before: Option<i64>,
    limit: usize,
) -> Result<TimelinePage, Refused> {
    let Some(reader) = reader else {
        return Ok(TimelinePage {
            rows: Vec::new(),
            next_cursor: None,
        });
    };
    tasks
        .spawn_blocking(move || reader.session_timeline(&session_id, before, limit))
        .await
        .map_err(|error| Refused::internal("GET /v1/sessions/{id}/timeline", &error))?
        .map_err(|error| Refused::internal("GET /v1/sessions/{id}/timeline", &error))
}

fn parse_session_id(id: Result<Path<String>, PathRejection>) -> Result<SessionId, Refused> {
    let Ok(Path(raw)) = id else {
        return Err(Refused::new(
            ErrorCode::InvalidRule,
            Some(Text::new("missing session ID")),
        ));
    };
    map::rules::session_id(&raw)
}

/// The account a query names: nothing, or `account=<id>` and nothing else.
/// A key the route does not take is refused, so that a misspelt filter
/// does not answer every session.
fn account_query(query: Option<&str>) -> Result<Option<AccountId>, Refused> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Ok(None);
    };
    let mut found = None;
    for pair in query.split('&') {
        let id = match pair.split_once('=') {
            Some(("account", id)) if found.is_none() => id,
            Some(_) | None => return Err(bad("the query takes one `account` and nothing else")),
        };
        let id = id
            .parse::<u64>()
            .map_err(|_| bad("`account` is an account's ID, a whole number"))?;
        found = Some(AccountId::from(id));
    }
    Ok(found)
}

fn timeline_query(query: Option<&str>) -> Result<(Option<i64>, usize), Refused> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok((None, DEFAULT_TIMELINE_LIMIT));
    };
    let mut before = None;
    let mut limit = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("before", raw)) if before.is_none() => {
                let cursor = raw
                    .parse::<i64>()
                    .map_err(|_| bad("`before` must be a positive whole number"))?;
                if cursor <= 0 {
                    return Err(bad("`before` must be at least 1"));
                }
                before = Some(cursor);
            }
            Some(("limit", raw)) if limit.is_none() => {
                let n = raw
                    .parse::<usize>()
                    .map_err(|_| bad("`limit` must be a positive whole number"))?;
                if n == 0 {
                    return Err(bad("`limit` must be at least 1"));
                }
                limit = Some(n);
            }
            Some(_) | None => {
                return Err(bad("the query takes `before` and `limit` and nothing else"));
            }
        }
    }
    Ok((before, limit.unwrap_or(DEFAULT_TIMELINE_LIMIT)))
}

fn bad(why: &str) -> Refused {
    Refused::new(ErrorCode::BadRequest, Some(Text::new(why)))
}
