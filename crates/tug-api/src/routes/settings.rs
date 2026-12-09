//! `/v1/settings`: the settings in force, and the edits of the config file.

use axum::extract::State;
use tug_core::Reloaded;
use tug_protocol::{Problem, Settings, SettingsChanged, SettingsPatch, SxBalance};

use crate::map;
use crate::reply::{JsonBody, Refused, Reply};
use crate::routes::{Api, Routes, Verb};

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add(Verb::Get, "/v1/settings", Some("settings"), show)
        .add(Verb::Patch, "/v1/settings", Some("settings.edit"), edit)
        .add(Verb::Get, "/v1/sx/balance", Some("sx"), sx_balance)
}

/// Returns active pool, proxy, control, and display settings along with config
/// file metadata.
#[utoipa::path(
    get,
    path = "/v1/settings",
    operation_id = "settings",
    tag = "settings",
    responses((status = 200, description = "The settings in force and the file's facts.",
        body = Settings)),
)]
pub(crate) async fn show(State(api): State<Api>) -> Reply<Settings> {
    let (view, last) = api.core.settings();
    Reply::ok(map::settings::map_settings(&view, last))
}

/// Applies one to eight atomic edits to `config.toml` and reloads the updated
/// settings into force.
///
/// Acquires the config lock with a 250 ms retry budget and returns
/// `423 config_locked` if another writer holds it.
#[utoipa::path(
    patch,
    path = "/v1/settings",
    operation_id = "edit_settings",
    tag = "settings",
    request_body = SettingsPatch,
    responses(
        (status = 200, description = "The settings in force after the edits, and what they did.",
            body = SettingsChanged),
        (status = 400, description = "`invalid_setting`, `invalid_rule`, or `bad_request` for a \
            patch of no edit or more than eight.", body = Problem,
            content_type = "application/problem+json"),
        (status = 404, description = "`unknown_account`: a priority edit names no account.",
            body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "`config_invalid`, whose detail is the check's own words, \
            or `config_changed`.", body = Problem, content_type = "application/problem+json"),
        (status = 423, description = "`config_locked`: the detail names the lock file.",
            body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "`config_not_written`.", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "`stopping`.", body = Problem,
            content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn edit(
    State(api): State<Api>,
    JsonBody(patch): JsonBody<SettingsPatch>,
) -> Result<Reply<SettingsChanged>, Refused> {
    let edits = map::settings::edits(&api.core, patch)?;
    let edited = api
        .core
        .edit(edits)
        .await
        .map_err(|error| map::problem::refusal("PATCH /v1/settings", error))?;
    // Apply the written config just like a reload and return the same
    // validation problem if the check rejects it.
    if let Reloaded::Refused { fault } = &edited.reloaded {
        return Err(map::problem::config_invalid(fault));
    }
    let (view, last) = api.core.settings();
    let settings = map::settings::map_settings(&view, last);
    Ok(Reply::ok(map::settings::changed(settings, &edited)))
}

/// Returns the live `sx.org` account balance and remaining traffic when an API
/// key is configured, or null fields when unconfigured or unreachable.
#[utoipa::path(
    get,
    path = "/v1/sx/balance",
    operation_id = "sx_balance",
    tag = "settings",
    responses((status = 200, description = "Live sx.org balance and remaining traffic.",
        body = SxBalance)),
)]
pub(crate) async fn sx_balance(State(api): State<Api>) -> Reply<SxBalance> {
    let bal = api.core.sx_balance().await;
    Reply::ok(SxBalance {
        balance: bal.as_ref().and_then(|b| b.balance),
        traffic_gb: bal.as_ref().and_then(|b| b.traffic_gb),
    })
}
