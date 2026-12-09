//! Tests for `tug-protocol`'s custom OpenAPI schema implementations
//! (`Timestamp`, `Text`, `Secret`, `Thresholds`, `open_enum!`, and flattened
//! tagged unions). The full OpenAPI document and `$ref` graph are verified in
//! `tug-api`. `tug-api` enables the `openapi` feature in workspace tests;
//! `cargo test -p tug-protocol --features openapi` runs these directly.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]
#![cfg(feature = "openapi")]

use std::collections::BTreeMap;

use serde_json::{Value, json};
use tug_protocol::{
    BoundBy, CannotServe, Client, CreditSource, ErrorCode, Event, EventKind, FallbackTier, Family,
    NewSignIn, OutsideSpendState, Place, ProbeState, ProxyState, Secret, SettingsEdit, SignIn,
    SignInMethod, SignInState, SxMode, Text, Thresholds, Timestamp,
};
use utoipa::ToSchema;
use utoipa::openapi::{RefOr, Schema};

/// Serializes `T`'s OpenAPI schema directly.
fn schema_of<T: ToSchema>() -> Value {
    serde_json::to_value(T::schema()).unwrap()
}

/// Inserts `T`'s schema and any schemas it registers into `schemas`.
fn add<T: ToSchema>(schemas: &mut BTreeMap<String, Value>) {
    let mut found: Vec<(String, RefOr<Schema>)> = vec![(T::name().into_owned(), T::schema())];
    T::schemas(&mut found);
    for (name, schema) in found {
        schemas.insert(name, serde_json::to_value(schema).unwrap());
    }
}

#[test]
fn custom_scalar_and_map_schemas_match_wire_shapes() {
    let timestamp = schema_of::<Timestamp>();
    assert_eq!(timestamp["type"], json!("string"));
    assert_eq!(timestamp["format"], json!("date-time"));
    assert_eq!(schema_of::<Text>()["type"], json!("string"));
    assert_eq!(schema_of::<Secret>()["type"], json!("string"));

    let thresholds = schema_of::<Thresholds>();
    assert_eq!(thresholds["type"], json!("object"));
    assert_eq!(thresholds["additionalProperties"]["type"], json!("number"));
    assert_eq!(
        thresholds["additionalProperties"]["format"],
        json!("double")
    );
    assert!(thresholds["description"].as_str().is_some());

    let proxy_state = schema_of::<ProxyState>();
    assert_eq!(
        proxy_state["properties"]["address"]["type"],
        json!("string")
    );
}

/// The names of the properties `schema` gives itself, through `allOf`
/// and not through a `$ref`.
fn own(schema: &Value) -> Vec<String> {
    let mut names: Vec<String> = schema["properties"]
        .as_object()
        .map(|fields| fields.keys().cloned().collect())
        .unwrap_or_default();
    for part in schema["allOf"].as_array().into_iter().flatten() {
        names.extend(own(part));
    }
    names.sort();
    names
}

/// The schema a flattened field brings into `schema`: the one part of its
/// `allOf` that is a `$ref`.
fn flattened<'s>(schemas: &'s BTreeMap<String, Value>, schema: &Value) -> &'s Value {
    let parts = schema["allOf"].as_array().unwrap();
    let references: Vec<&str> = parts
        .iter()
        .filter_map(|part| part["$ref"].as_str())
        .collect();
    let [reference] = references[..] else {
        panic!("{schema}");
    };
    &schemas[reference.trim_start_matches("#/components/schemas/")]
}

/// Each branch of `schema`'s `oneOf`, by the word of its tag `tag`, with
/// the names of the properties it gives itself.
fn branches(schema: &Value, tag: &str) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::new();
    for branch in schema["oneOf"].as_array().unwrap() {
        let word = word_of(branch, tag).unwrap_or_else(|| panic!("{branch}"));
        found.insert(word, own(branch));
    }
    found
}

/// The one word the tag `tag` may hold in `schema`.
fn word_of(schema: &Value, tag: &str) -> Option<String> {
    let words = &schema["properties"][tag]["enum"];
    if let Some(word) = words.get(0).and_then(Value::as_str) {
        return Some(word.to_owned());
    }
    schema["allOf"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|part| word_of(part, tag))
}

/// Flattened tag objects sit beside their parent fields rather than inside a
/// nested field of the same name. Verify the OpenAPI schemas match.
#[test]
fn flattened_tag_schemas_match_wire_shapes() {
    let mut schemas = BTreeMap::new();
    for adder in [
        add::<SignIn>,
        add::<SignInState>,
        add::<NewSignIn>,
        add::<SignInMethod>,
        add::<SettingsEdit>,
        add::<Place>,
    ] {
        adder(&mut schemas);
    }
    a_sign_in_is_its_state_beside_its_id(&schemas);
    a_new_sign_in_is_its_method_beside_its_name(&schemas);
    a_priority_edit_is_its_place_beside_its_account(&schemas);
}

fn a_sign_in_is_its_state_beside_its_id(schemas: &BTreeMap<String, Value>) {
    let sign_in = &schemas["SignIn"];
    assert_eq!(own(sign_in), ["id", "renewed"]);
    let states = branches(flattened(schemas, sign_in), "state");
    assert_eq!(states["waiting"], ["gives_up_at", "state"]);
    assert_eq!(
        states["signed_in"],
        ["account", "outcome", "state", "unidentified"]
    );
    assert_eq!(states["cancelled"], ["state"]);
}

fn a_new_sign_in_is_its_method_beside_its_name(schemas: &BTreeMap<String, Value>) {
    let new = &schemas["NewSignIn"];
    assert_eq!(own(new), ["name", "provider", "routing"]);
    let methods = branches(flattened(schemas, new), "method");
    assert_eq!(methods["browser"], ["method"]);
    assert_eq!(methods["credential"], ["credential", "identity", "method"]);
}

fn a_priority_edit_is_its_place_beside_its_account(schemas: &BTreeMap<String, Value>) {
    let edits = &schemas["SettingsEdit"];
    let kinds = branches(edits, "edit");
    assert_eq!(kinds["switch_threshold_entry"], ["edit", "key", "ratio"]);
    assert_eq!(kinds["priority"], ["account", "edit"]);
    let priority = edits["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| word_of(branch, "edit").as_deref() == Some("priority"))
        .unwrap();
    let places = branches(flattened(schemas, priority), "place");
    assert_eq!(places["at"], ["place", "priority"]);
    assert_eq!(places["first"], ["place"]);
    assert_eq!(places["last"], ["place"]);
}

#[test]
fn an_event_is_its_id_and_time_beside_its_type() {
    let mut schemas = BTreeMap::new();
    add::<Event>(&mut schemas);
    add::<EventKind>(&mut schemas);
    let event = &schemas["Event"];
    assert_eq!(own(event), ["at", "id"]);
    let kinds = branches(flattened(&schemas, event), "type");
    assert_eq!(kinds["account.resting"], ["account", "type", "until"]);
    assert_eq!(kinds["settings.reloaded"], ["type"]);
    assert_eq!(
        kinds["pool.moved"],
        ["from", "provider", "to", "type", "why"]
    );
    // 68 known event types plus the `unknown` catch-all variant.
    assert_eq!(kinds.len(), 69, "{:?}", kinds.keys());
    assert!(kinds.contains_key("unknown"));
}

/// An open enum's schema is its known words or any other string, the form
/// generators read as an open enum, so a client generated from it reads a word
/// a newer server adds.
#[test]
fn an_open_enum_is_its_words_or_any_other_string() {
    fn check<T: ToSchema + Copy>(known: &[T], as_str: fn(T) -> &'static str) {
        let name = T::name();
        let schema = schema_of::<T>();
        let words: Vec<&str> = known.iter().map(|v| as_str(*v)).collect();
        assert_eq!(schema["anyOf"][0]["type"], json!("string"), "{name}");
        assert_eq!(schema["anyOf"][0]["enum"], json!(words), "{name}");
        assert_eq!(schema["anyOf"][1]["type"], json!("string"), "{name}");
        assert_eq!(schema["anyOf"][1].get("enum"), None, "{name}");
        assert!(schema["description"].as_str().is_some(), "{name}");
    }
    macro_rules! check_open {
        ($($ty:ty),+ $(,)?) => {
            $(check(<$ty>::KNOWN, <$ty>::as_str);)+
        };
    }
    check_open!(
        Family,
        CannotServe,
        ErrorCode,
        ProbeState,
        OutsideSpendState,
        BoundBy,
        FallbackTier,
        SxMode,
        CreditSource,
    );
    assert_eq!(
        schema_of::<Family>()["description"],
        json!("A family of models, as the pool meters and routes them.")
    );
    // A closed enum, which only a request carries, is its words alone.
    assert_eq!(
        schema_of::<Client>()["enum"],
        json!(["claude-code", "codex"])
    );
}
