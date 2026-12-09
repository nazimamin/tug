//! Route registration, shared handler state, and fallback problem handlers.
//!
//! Each resource under `/v1/*` lives in its own submodule and registers its
//! handlers via [`Routes::add`], pairing each route with its HTTP method, path,
//! and advertising capability. `Routes` records every registered path so unit
//! tests verify parity between the live router, [`CAPABILITIES`], and the
//! OpenAPI schema. Handlers extract `axum` inputs, return [`Reply`](crate::reply::Reply)
//! or [`Refused`], and carry `#[utoipa::path]`.

pub(crate) mod accounts;
pub(crate) mod api_call;
pub(crate) mod callback;
pub(crate) mod clients;
pub(crate) mod events;
pub(crate) mod launches;
pub(crate) mod logins;
pub(crate) mod probe;
pub(crate) mod quota;
pub(crate) mod resets;
pub(crate) mod rules;
pub(crate) mod server;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod usage;
pub(crate) mod warmup;

use std::sync::Arc;

use axum::Router;
use axum::extract::Path;
use axum::extract::rejection::PathRejection;
use axum::handler::Handler;
use axum::routing::{MethodFilter, on};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{AccountId, Core};
use tug_protocol::{ErrorCode, Text};
use tug_store::StoreReader;

use crate::map::server::ProxyFacts;
use crate::reply::Refused;

/// Capability identifiers advertised in `ServerState::capabilities`.
///
/// Clients check these strings before relying on optional routes or protocol
/// features. Route-specific capabilities are matched against registered routes
/// in tests, and cross-route enhancements are tracked in `FEATURE_CAPABILITIES`.
pub(crate) const CAPABILITIES: [&str; 38] = [
    "accounts.add",
    "launches",
    "accounts.change",
    "accounts.switch",
    "sessions",
    "quota",
    "settings",
    "settings.edit",
    "events",
    "server.reload",
    "sign_in",
    "accounts.cordon",
    "accounts.release",
    "rules",
    "reservations",
    "sessions.detail",
    "sessions.timeline",
    "usage",
    "routes.preview",
    "codex",
    "events.replay",
    "settings.full",
    "probe",
    "warmup",
    "resets",
    "sessions.advice",
    "accounts.api_key",
    "accounts.credential",
    "api",
    "callback",
    "server.drain",
    "clients.usage",
    "accounts.routing",
    "sx",
    "accounts.upstream",
    "sign_ins.long_lived",
    "accounts.import_from",
    "accounts.api_details",
];

/// Feature capabilities in [`CAPABILITIES`] that enhance existing routes
/// rather than owning a single new path.
#[cfg(test)]
pub(crate) const FEATURE_CAPABILITIES: [&str; 8] = [
    "codex",
    "events.replay",
    "settings.full",
    "accounts.api_key",
    "accounts.upstream",
    "sign_ins.long_lived",
    "accounts.import_from",
    "accounts.api_details",
];

/// What every handler shares, as axum's state.
#[derive(Debug, Clone)]
pub(crate) struct Api {
    pub(crate) core: Core,
    pub(crate) reader: Option<Arc<StoreReader>>,
    pub(crate) proxy: Arc<ProxyFacts>,
    /// Tracks blocking `StoreReader` queries so shutdown waits for every
    /// `Arc<StoreReader>` to drop before closing `Store`.
    pub(crate) tasks: TaskTracker,
    /// The API's stop, which ends every event stream.
    pub(crate) stop: CancellationToken,
    /// Optional TCP SSE stream concurrency cap (`None` on Unix socket).
    pub(crate) sse_limit: Option<Arc<Semaphore>>,
}

/// A route's method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Verb {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Verb {
    fn filter(self) -> MethodFilter {
        match self {
            Verb::Get => MethodFilter::GET,
            Verb::Post => MethodFilter::POST,
            Verb::Put => MethodFilter::PUT,
            Verb::Patch => MethodFilter::PATCH,
            Verb::Delete => MethodFilter::DELETE,
        }
    }
}

/// One route the router serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Served {
    pub(crate) verb: Verb,
    pub(crate) path: &'static str,
    /// The capability that announces it, or `None` for the two routes every
    /// server has had since the first revision.
    pub(crate) capability: Option<&'static str>,
}

/// The routes as they are added: the router, and the list of what it
/// serves.
#[derive(Debug)]
pub(crate) struct Routes {
    router: Router<Api>,
    served: Vec<Served>,
}

impl Routes {
    /// `handler` for `verb` on `path`, announced by `capability`. Two
    /// methods of one path merge into one route.
    pub(crate) fn add<H, T>(
        mut self,
        verb: Verb,
        path: &'static str,
        capability: Option<&'static str>,
        handler: H,
    ) -> Routes
    where
        H: Handler<T, Api>,
        T: 'static,
    {
        self.router = self.router.route(path, on(verb.filter(), handler));
        self.served.push(Served {
            verb,
            path,
            capability,
        });
        self
    }

    /// Extracts the underlying axum router.
    pub(crate) fn into_router(self) -> Router<Api> {
        self.router
    }

    /// What the router serves, in the order the routes were added. Only the
    /// tests read it, to hold it to the OpenAPI description and to
    /// [`CAPABILITIES`]: axum's router gives no list of its routes, so this
    /// list is the one record of them, and it stays private to the module.
    #[cfg(test)]
    pub(crate) fn served(&self) -> &[Served] {
        &self.served
    }
}

/// Builds every `/v1/*` route before attaching shared state.
pub(crate) fn all_routes() -> Routes {
    let routes = Routes {
        router: Router::new(),
        served: Vec::new(),
    };
    let routes = server::routes(routes);
    let routes = accounts::routes(routes);
    let routes = api_call::routes(routes);
    let routes = callback::routes(routes);
    let routes = clients::routes(routes);
    let routes = launches::routes(routes);
    let routes = sessions::routes(routes);
    let routes = rules::routes(routes);
    let routes = usage::routes(routes);
    let routes = quota::routes(routes);
    let routes = probe::routes(routes);
    let routes = warmup::routes(routes);
    let routes = resets::routes(routes);
    let routes = settings::routes(routes);
    let routes = logins::routes(routes);
    events::routes(routes)
}

/// Builds the full `/v1/*` router with fallback handlers and shared `api` state.
pub(crate) fn router(api: Api) -> Router {
    all_routes()
        .router
        .fallback(no_route)
        // Attached last so axum applies it to every registered route.
        .method_not_allowed_fallback(no_method)
        .with_state(api)
}

/// Parses a `u64` path segment, returning `code` with `detail` when the
/// segment is not a non-negative integer.
pub(crate) fn parse_u64_id(
    path: Result<Path<u64>, PathRejection>,
    code: ErrorCode,
    detail: &str,
) -> Result<u64, Refused> {
    match path {
        Ok(Path(id)) => Ok(id),
        Err(_) => Err(Refused::new(code, Some(Text::new(detail)))),
    }
}

/// Parses an account ID path segment, returning `404 unknown_account` when the
/// segment is not a non-negative integer.
pub(crate) fn parse_account_id(
    path: Result<Path<u64>, PathRejection>,
) -> Result<AccountId, Refused> {
    parse_u64_id(
        path,
        ErrorCode::UnknownAccount,
        "an account's ID is a whole number",
    )
    .map(AccountId::from)
}

/// Fallback handler returning `404 not_found` for unknown paths.
pub(crate) async fn no_route() -> Refused {
    Refused::new(ErrorCode::NotFound, None)
}

/// Fallback handler returning `405 method_not_allowed` for unsupported methods.
///
/// Axum attaches the `Allow` header listing the methods accepted by the path.
pub(crate) async fn no_method() -> Refused {
    Refused::new(ErrorCode::MethodNotAllowed, None)
}
