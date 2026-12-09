//! OpenAPI 3.1 schema generation for the `/v1/*` control API.
//!
//! Each route handler carries a `#[utoipa::path]` attribute and uses wire types
//! from `tug-protocol` (with its `openapi` feature). Unit tests verify that
//! every registered router path matches the generated OpenAPI document and
//! [`CAPABILITIES`](crate::routes::CAPABILITIES). Post-processing in [`shape`]
//! extracts named discriminated union variants, marks response fields required,
//! normalizes nullable references, and attaches a `default` `Problem` response
//! to every operation.

mod shape;

use serde_json::{Map, Value};
use tug_protocol::API_REVISION;
use utoipa::OpenApi;

use crate::routes;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Tug control API",
        description = "HTTP/1.1 JSON control API under `/v1/*`, served on the owner-only Unix \
            socket `tug.sock` in the state directory and optionally on a TCP control listener \
            configured via `--control` or `proxy.control`. Every non-2xx reply is an RFC 9457 \
            `Problem` document with a stable `code`. Clients should ignore unknown fields, map \
            unrecognized open-enum strings or union tags to their unknown fallback, and discover \
            optional features from `ServerState.capabilities`. The API version is `1.<revision>`."
    ),
    paths(
        routes::server::show,
        routes::server::reload,
        routes::server::drain,
        routes::server::undrain,
        routes::accounts::list,
        routes::accounts::add,
        routes::accounts::enable,
        routes::accounts::disable,
        routes::accounts::rename,
        routes::accounts::remove,
        routes::accounts::switch,
        routes::accounts::cordon,
        routes::accounts::uncordon,
        routes::accounts::release,
        routes::accounts::replace_credential,
        routes::accounts::set_routing,
        routes::accounts::check_routing,
        routes::api_call::call,
        routes::callback::status,
        routes::callback::start_login,
        routes::callback::show_login,
        routes::callback::cancel_login,
        routes::callback::sync,
        routes::callback::logout,
        routes::clients::show,
        routes::launches::register,
        routes::launches::end,
        routes::sessions::list,
        routes::sessions::detail,
        routes::sessions::timeline,
        routes::sessions::advice,
        routes::sessions::decline_advice,
        routes::sessions::stop_hook,
        routes::rules::list,
        routes::rules::add,
        routes::rules::show,
        routes::rules::remove,
        routes::rules::unpin,
        routes::rules::unreserve,
        routes::rules::clear_model_hold,
        routes::rules::reservations,
        routes::rules::preview,
        routes::usage::show,
        routes::quota::show,
        routes::probe::run,
        routes::warmup::show,
        routes::warmup::run,
        routes::resets::list,
        routes::resets::read,
        routes::resets::redeem,
        routes::settings::show,
        routes::settings::edit,
        routes::settings::sx_balance,
        routes::logins::start,
        routes::logins::show,
        routes::logins::code,
        routes::logins::cancel,
        routes::events::follow,
    ),
    components(schemas(tug_protocol::Hello, tug_protocol::ErrorCode))
)]
struct Description;

/// Generates the formatted OpenAPI 3.1 JSON document for `/v1/*`.
///
/// Keys in every JSON object are sorted deterministically and the output ends
/// with a trailing newline. The version field is set to `1.<API_REVISION>`.
/// `cargo xtask openapi` writes this output to `schemas/openapi.json`, and
/// `cargo xtask ci` verifies that the committed schema matches.
#[must_use]
pub fn openapi() -> String {
    let mut description = Description::openapi();
    description.info.version = format!("1.{API_REVISION}");
    // Omit workspace package contact and license metadata from the wire spec.
    description.info.contact = None;
    description.info.license = None;
    // The description contains only plain JSON data with string keys. If
    // serialization ever failed, the returned error text would fail schema
    // validation rather than panicking.
    serde_json::to_value(&description)
        .map(shape::shaped)
        .and_then(|value| serde_json::to_string_pretty(&ordered(value)))
        .map_or_else(
            |error| format!("the description could not be written: {error}\n"),
            |text| text + "\n",
        )
}

/// `value` with the keys of each of its objects in order, whatever order
/// the map it came from keeps.
fn ordered(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<(String, Value)> = fields.into_iter().collect();
            fields.sort_by(|(a, _), (b, _)| a.cmp(b));
            let ordered: Map<String, Value> = fields
                .into_iter()
                .map(|(key, value)| (key, ordered(value)))
                .collect();
            Value::Object(ordered)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(ordered).collect()),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{CAPABILITIES, FEATURE_CAPABILITIES, Served, Verb};

    /// The methods an operation of the description may sit under.
    const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

    /// The method `verb` as the description writes it.
    fn method(verb: Verb) -> &'static str {
        match verb {
            Verb::Get => "get",
            Verb::Post => "post",
            Verb::Put => "put",
            Verb::Patch => "patch",
            Verb::Delete => "delete",
        }
    }

    #[test]
    fn every_route_is_in_the_openapi_file_and_every_capability_names_a_route() {
        let text = openapi();
        let description: Value = serde_json::from_str(&text).unwrap();
        let routes = routes::all_routes();
        let served = routes.served();
        let paths = description["paths"].as_object().unwrap();
        each_route_is_described(paths, served);
        each_operation_is_served(paths, served);
        each_capability_names_a_route(served);

        // The stream is described as server-sent events of `Event`s, and
        // the version is the revision's.
        let stream = &paths["/v1/events"]["get"]["responses"]["200"]["content"];
        assert_eq!(
            stream["text/event-stream"]["schema"]["$ref"],
            "#/components/schemas/Event"
        );
        assert_eq!(description["info"]["version"], format!("1.{API_REVISION}"));
        // Each reference names a schema that is there.
        let schemas = description["components"]["schemas"].as_object().unwrap();
        for (at, _) in text.match_indices("#/components/schemas/") {
            let rest = &text[at + "#/components/schemas/".len()..];
            let name = &rest[..rest.find('"').unwrap()];
            assert!(schemas.contains_key(name), "a reference to {name}");
        }
        assert!(schemas.contains_key("Hello") && schemas.contains_key("Problem"));
    }

    /// Each route the router serves is described, under its method.
    fn each_route_is_described(paths: &Map<String, Value>, served: &[Served]) {
        for route in served {
            let operation = paths
                .get(route.path)
                .and_then(|item| item.get(method(route.verb)));
            assert!(operation.is_some(), "{route:?} is not described");
        }
    }

    /// Each operation described is a route the router serves.
    fn each_operation_is_served(paths: &Map<String, Value>, served: &[Served]) {
        let mut described = 0;
        for (path, item) in paths {
            let methods = item.as_object().unwrap().keys();
            for name in methods.filter(|key| METHODS.contains(&key.as_str())) {
                let serves = served
                    .iter()
                    .any(|route| route.path == path && method(route.verb) == name);
                assert!(serves, "{name} {path} is described and not served");
                described += 1;
            }
        }
        assert_eq!(described, served.len());
    }

    /// Each capability names a route, and each route that is no part of
    /// every server names a capability the server announces.
    fn each_capability_names_a_route(served: &[Served]) {
        for capability in CAPABILITIES {
            let named = served
                .iter()
                .any(|route| route.capability == Some(capability))
                || FEATURE_CAPABILITIES.contains(&capability);
            assert!(named, "{capability} names no route or feature");
        }
        for route in served {
            if let Some(capability) = route.capability {
                assert!(CAPABILITIES.contains(&capability), "{route:?}");
            }
        }
        let bare: Vec<(Verb, &str)> = served
            .iter()
            .filter(|route| route.capability.is_none())
            .map(|route| (route.verb, route.path))
            .collect();
        assert_eq!(
            bare,
            [(Verb::Get, "/v1/server"), (Verb::Get, "/v1/accounts")]
        );
    }

    /// The schemas of the description, by name.
    fn schemas() -> Map<String, Value> {
        let description: Value = serde_json::from_str(&openapi()).unwrap();
        description["components"]["schemas"]
            .as_object()
            .unwrap()
            .clone()
    }

    /// A generator reads each tagged union by its tag into a named case, and a
    /// case a newer server adds as any other tag.
    #[test]
    fn each_tagged_union_is_a_discriminated_one_of_named_cases() {
        let schemas = schemas();
        let unions = [
            ("AccountState", "kind", true),
            ("DecisionAnswer", "kind", true),
            ("SignInState", "state", true),
            ("EventKind", "type", true),
            ("SettingsEdit", "edit", false),
            ("Place", "place", false),
            ("SignInMethod", "method", false),
            ("StopHookAction", "kind", true),
        ];
        for (union, tag, open) in unions {
            let schema = &schemas[union];
            assert_eq!(schema["discriminator"]["propertyName"], tag, "{union}");
            let cases = schema["oneOf"].as_array().unwrap();
            let mapping = schema["discriminator"]["mapping"].as_object().unwrap();
            // Each case is a schema of its own, and each but the newer
            // case is in the mapping.
            let names: Vec<&str> = cases
                .iter()
                .map(|case| case["$ref"].as_str().unwrap())
                .map(|reference| reference.trim_start_matches("#/components/schemas/"))
                .collect();
            assert!(
                names.iter().all(|name| schemas.contains_key(*name)),
                "{union}"
            );
            let newer = format!("{union}Unknown");
            assert_eq!(names.contains(&newer.as_str()), open, "{union}");
            assert_eq!(mapping.len() + usize::from(open), cases.len(), "{union}");
            assert!(!mapping.contains_key("unknown"), "{union}");
        }
        // The newer event is any type the union does not list.
        let newer = &schemas["EventKindUnknown"]["properties"]["type"];
        assert_eq!(newer["type"], "string");
        assert_eq!(newer["not"]["enum"].as_array().unwrap().len(), 68);
    }

    /// An open enum is its words or any other string, and a closed one, which
    /// only a request carries, is its words.
    #[test]
    fn an_open_enum_is_its_words_or_any_other_string() {
        let schemas = schemas();
        for open in [
            "Family",
            "Provider",
            "AuthKind",
            "ErrorCode",
            "CannotServe",
            "ServeHow",
            "FallbackTier",
        ] {
            let any_of = schemas[open]["anyOf"].as_array().unwrap();
            let words = any_of[0]["enum"].as_array().unwrap();
            assert!(!words.contains(&"unknown".into()), "{open}");
            assert_eq!(any_of[1]["type"], "string", "{open}");
            assert_eq!(any_of[1].get("enum"), None, "{open}");
        }
        assert_eq!(
            schemas["Client"]["enum"],
            serde_json::json!(["claude-code", "codex"])
        );
    }

    /// Every operation gives a problem as its `default` response, and no
    /// nullable reference is a `oneOf`.
    #[test]
    fn every_route_gives_a_problem_and_a_nullable_reference_is_any_of() {
        let description: Value = serde_json::from_str(&openapi()).unwrap();
        let mut operations = 0;
        for item in description["paths"].as_object().unwrap().values() {
            for operation in item.as_object().unwrap().values() {
                let problem = &operation["responses"]["default"]["content"];
                assert_eq!(
                    problem["application/problem+json"]["schema"]["$ref"],
                    "#/components/schemas/Problem"
                );
                operations += 1;
            }
        }
        assert_eq!(operations, routes::all_routes().served().len());
        assert!(!has_null_one_of(&description));
        let login = &schemas()["Account"]["properties"]["login"];
        assert_eq!(login["anyOf"][0]["$ref"], "#/components/schemas/Login");
        assert_eq!(login["anyOf"][1]["type"], "null");
        assert!(login["description"].is_string());
    }

    /// Whether `value` holds a `oneOf` with a `null` case.
    fn has_null_one_of(value: &Value) -> bool {
        match value {
            Value::Object(fields) => {
                let null = serde_json::json!({"type": "null"});
                let here = fields
                    .get("oneOf")
                    .and_then(Value::as_array)
                    .is_some_and(|cases| cases.contains(&null));
                here || fields.values().any(has_null_one_of)
            }
            Value::Array(items) => items.iter().any(has_null_one_of),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
        }
    }

    /// Verifies that every reply field is required (except `Problem.detail`)
    /// while optional request fields remain optional.
    #[test]
    fn every_field_a_reply_always_carries_is_required() {
        let schemas = schemas();
        let names = |list: &Value| -> Vec<String> {
            let mut names: Vec<String> = list
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect();
            names.sort();
            names
        };
        for reply in [
            "Account",
            "ServerState",
            "Session",
            "Login",
            "AccountStateError",
        ] {
            let properties: Vec<String> = schemas[reply]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            assert_eq!(names(&schemas[reply]["required"]), properties, "{reply}");
        }
        assert_eq!(
            names(&schemas["Problem"]["required"]),
            ["code", "status", "title"]
        );
        assert_eq!(
            names(&schemas["AddAccount"]["required"]),
            ["credential", "name", "provider"]
        );
    }

    #[test]
    fn the_description_writes_its_keys_in_order_and_ends_with_a_line_end() {
        let text = openapi();
        assert!(text.ends_with("}\n"), "{text}");
        let unordered = serde_json::json!({"b": {"d": 1, "c": [{"f": 1, "e": 2}]}, "a": null});
        let written = serde_json::to_string(&ordered(unordered)).unwrap();
        assert_eq!(written, r#"{"a":null,"b":{"c":[{"e":2,"f":1}],"d":1}}"#);
        assert_eq!(openapi(), text);
    }
}
