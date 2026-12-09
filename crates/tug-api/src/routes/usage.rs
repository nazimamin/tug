//! `/v1/usage`: persisted usage totals and grouped breakdowns backed by
//! `StoreReader`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::Uri;
use tug_protocol::{ErrorCode, Problem, Text, UsageSummary, UsageWindow};
use tug_store::{StoreReader, UsageGroupBy, UsagePage, UsageQuery, UsageTotals};

use crate::map;
use crate::reply::{Refused, Reply};
use crate::routes::{Api, Routes, Verb};

const DEFAULT_USAGE_LIMIT: usize = 50;
const FIVE_HOURS: Duration = Duration::from_secs(5 * 3600);
const SEVEN_DAYS: Duration = Duration::from_secs(7 * 86_400);
const THIRTY_DAYS: Duration = Duration::from_secs(30 * 86_400);

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Get, "/v1/usage", Some("usage"), show)
}

/// Returns persisted request, token, cache, and estimated cost totals grouped
/// by `session`, `account`, `model`, or `client`.
#[utoipa::path(
    get,
    path = "/v1/usage",
    operation_id = "usage",
    tag = "usage",
    params(
        ("by" = Option<String>, Query, description = "Grouping: `session`, `account`, `model`, or `client` (default `account`)."),
        ("window" = Option<String>, Query, description = "Window: `5h`, `7d`, `30d`, or `all` (default `7d`)."),
        ("cursor" = Option<usize>, Query, description = "Pagination offset cursor."),
        ("limit" = Option<usize>, Query, description = "Maximum grouped rows per page (1 to 500, default 50)."),
    ),
    responses(
        (status = 200, description = "Aggregated persisted usage.", body = UsageSummary),
        (status = 400, description = "`bad_request`: unrecognized query parameter or value.",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn show(State(api): State<Api>, uri: Uri) -> Result<Reply<UsageSummary>, Refused> {
    let params = parse_query(uri.query())?;
    let now = api.core.now();
    let since = match params.window {
        UsageWindow::FiveHour => Some(now - FIVE_HOURS),
        UsageWindow::SevenDay => Some(now - SEVEN_DAYS),
        UsageWindow::ThirtyDay => Some(now - THIRTY_DAYS),
        UsageWindow::All | UsageWindow::Unknown | _ => None,
    };
    let query = UsageQuery {
        since,
        until: None,
        group_by: params.group_by,
        cursor: params.cursor,
        limit: params.limit,
    };
    let page = run_query(&api.tasks, api.reader.clone(), query).await?;
    Ok(Reply::ok(map::usage::summary(
        &api.core,
        params.group_by,
        params.window,
        page,
    )))
}

async fn run_query(
    tasks: &tokio_util::task::TaskTracker,
    reader: Option<Arc<StoreReader>>,
    query: UsageQuery,
) -> Result<UsagePage, Refused> {
    let Some(reader) = reader else {
        return Ok(UsagePage {
            totals: UsageTotals::default(),
            rows: Vec::new(),
            next_cursor: None,
        });
    };
    tasks
        .spawn_blocking(move || reader.usage_summary(&query))
        .await
        .map_err(|error| Refused::internal("GET /v1/usage", &error))?
        .map_err(|error| Refused::internal("GET /v1/usage", &error))
}

struct QueryParams {
    group_by: UsageGroupBy,
    window: UsageWindow,
    cursor: Option<usize>,
    limit: usize,
}

fn parse_query(query: Option<&str>) -> Result<QueryParams, Refused> {
    let mut group_by = None;
    let mut window = None;
    let mut cursor = None;
    let mut limit = None;
    if let Some(raw) = query.filter(|q| !q.is_empty()) {
        for pair in raw.split('&') {
            apply_pair(pair, &mut group_by, &mut window, &mut cursor, &mut limit)?;
        }
    }
    Ok(QueryParams {
        group_by: group_by.unwrap_or(UsageGroupBy::Account),
        window: window.unwrap_or(UsageWindow::SevenDay),
        cursor,
        limit: limit.unwrap_or(DEFAULT_USAGE_LIMIT),
    })
}

fn apply_pair(
    pair: &str,
    group_by: &mut Option<UsageGroupBy>,
    window: &mut Option<UsageWindow>,
    cursor: &mut Option<usize>,
    limit: &mut Option<usize>,
) -> Result<(), Refused> {
    match pair.split_once('=') {
        Some(("by", val)) if group_by.is_none() => {
            *group_by = Some(parse_group(val)?);
        }
        Some(("window", val)) if window.is_none() => {
            *window = Some(parse_window(val)?);
        }
        Some(("cursor", val)) if cursor.is_none() => {
            *cursor = Some(
                val.parse::<usize>()
                    .map_err(|_| bad("`cursor` must be a non-negative whole number"))?,
            );
        }
        Some(("limit", val)) if limit.is_none() => {
            let n = val
                .parse::<usize>()
                .map_err(|_| bad("`limit` must be a positive whole number"))?;
            if n == 0 {
                return Err(bad("`limit` must be at least 1"));
            }
            *limit = Some(n);
        }
        Some(_) | None => {
            return Err(bad(
                "the query takes `by`, `window`, `cursor`, and `limit` and nothing else",
            ));
        }
    }
    Ok(())
}

fn parse_group(val: &str) -> Result<UsageGroupBy, Refused> {
    match val {
        "session" => Ok(UsageGroupBy::Session),
        "account" => Ok(UsageGroupBy::Account),
        "model" => Ok(UsageGroupBy::Model),
        "client" => Ok(UsageGroupBy::Client),
        _ => Err(bad(
            "`by` must be `session`, `account`, `model`, or `client`",
        )),
    }
}

fn parse_window(val: &str) -> Result<UsageWindow, Refused> {
    match val {
        "5h" => Ok(UsageWindow::FiveHour),
        "7d" => Ok(UsageWindow::SevenDay),
        "30d" => Ok(UsageWindow::ThirtyDay),
        "all" => Ok(UsageWindow::All),
        _ => Err(bad("`window` must be `5h`, `7d`, `30d`, or `all`")),
    }
}

fn bad(why: &str) -> Refused {
    Refused::new(ErrorCode::BadRequest, Some(Text::new(why)))
}
