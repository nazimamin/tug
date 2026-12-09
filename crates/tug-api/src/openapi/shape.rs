//! Post-processing transforms for the derived OpenAPI 3.1 schema.
//!
//! Refines `utoipa`'s generated document so code generators accurately model
//! the wire contract:
//!
//! - Extracts inline tagged union variants (such as `AccountState` and
//!   `EventKind`) into named component schemas (`<Union><Variant>`) with an
//!   explicit `discriminator`.
//! - Describes forward-compatible `Unknown` union variants as any tag not
//!   listed by the known variants rather than the literal string `"unknown"`.
//! - Marks every field on response schemas as `required` (except
//!   `Problem.detail`, which is omitted when empty) because the server always
//!   emits explicit `null` values for `Option` fields.
//! - Normalizes nullable `$ref` properties from `oneOf` to `anyOf` with sibling
//!   descriptions so OpenAPI 3.1 generators fold them into optional types.
//! - Adds a `default` `application/problem+json` response to every operation.
//!
//! Open unit enums are described directly by `tug_protocol`'s `open_enum!`
//! macro.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

/// The prefix of a reference to a schema of the description.
const SCHEMAS: &str = "#/components/schemas/";
/// The word the protocol's `Unknown` case of a tagged union is written as,
/// which no server sends.
const UNKNOWN: &str = "unknown";
/// The one field of a reply that the server leaves out when it has
/// nothing to say: a problem's `detail`.
const LEFT_OUT: [(&str, &str); 1] = [("Problem", "detail")];

/// `description` with each tagged union's cases named and discriminated,
/// and every field of a reply required.
pub(super) fn shaped(mut description: Value) -> Value {
    named_cases(&mut description);
    every_field_of_a_reply_is_required(&mut description);
    nullable_references(&mut description);
    every_route_gives_a_problem(&mut description);
    description
}

/// Default error response description attached to every operation.
const ANY_PROBLEM: &str = "Fallback RFC 9457 `Problem` returned for any non-2xx error not listed \
    explicitly, including `method_not_allowed` (405, with an `Allow` header), `bad_request` (400, \
    for malformed JSON or bodies over 64 KiB), `internal` (500), and codes added by newer servers \
    (deserialized as `unknown`).";

/// Each operation of `description` with a `default` response, the problem
/// any route can give.
fn every_route_gives_a_problem(description: &mut Value) {
    let operations = description
        .get_mut("paths")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|paths| paths.values_mut())
        .filter_map(Value::as_object_mut)
        .flat_map(|item| item.values_mut());
    for operation in operations {
        if let Some(responses) = operation
            .get_mut("responses")
            .and_then(Value::as_object_mut)
        {
            responses.entry("default").or_insert_with(|| {
                json!({
                    "description": ANY_PROBLEM,
                    "content": {"application/problem+json": {
                        "schema": {"$ref": format!("{SCHEMAS}Problem")}
                    }},
                })
            });
        }
    }
}

/// Each `oneOf` of a reference and `null` in `value` as `anyOf` of the
/// two, with the reference's description beside them.
fn nullable_references(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            if let Some((reference, description)) = nullable_reference(fields) {
                fields.remove("oneOf");
                if let Some(description) = description {
                    fields.entry("description").or_insert(description);
                }
                fields.insert(
                    "anyOf".to_owned(),
                    json!([{ "$ref": reference }, { "type": "null" }]),
                );
            }
            fields.values_mut().for_each(nullable_references);
        }
        Value::Array(items) => items.iter_mut().for_each(nullable_references),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// The reference and its description, when `fields` is a `oneOf` of a
/// reference and `null`.
fn nullable_reference(fields: &Map<String, Value>) -> Option<(Value, Option<Value>)> {
    let [first, second] = fields.get("oneOf")?.as_array()?.as_slice() else {
        return None;
    };
    let (reference, null) = if first.get("$ref").is_some() {
        (first, second)
    } else {
        (second, first)
    };
    if *null != json!({ "type": "null" }) {
        return None;
    }
    let target = reference.get("$ref")?.clone();
    Some((target, reference.get("description").cloned()))
}

/// Each tagged union of `description`'s schemas as a `oneOf` of references
/// to named cases, with a `discriminator`.
fn named_cases(description: &mut Value) {
    let Some(schemas) = description
        .pointer_mut("/components/schemas")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let mut added = Map::new();
    for (union, schema) in schemas.iter_mut() {
        let Some(cases) = schema.get("oneOf").and_then(Value::as_array) else {
            continue;
        };
        let Some(tag) = common_tag(cases) else {
            continue;
        };
        let words: Vec<String> = cases
            .iter()
            .filter_map(|case| tag_word(case, &tag))
            .filter(|word| word != UNKNOWN)
            .collect();
        let mut references = Vec::new();
        let mut mapping = Map::new();
        for case in cases {
            let word = tag_word(case, &tag).unwrap_or_default();
            let name = format!("{union}{}", pascal(&word));
            let named = if word == UNKNOWN {
                any_other(&tag, &words, case)
            } else {
                mapping.insert(word, json!(format!("{SCHEMAS}{name}")));
                case.clone()
            };
            references.push(json!({ "$ref": format!("{SCHEMAS}{name}") }));
            added.insert(name, named);
        }
        let Some(object) = schema.as_object_mut() else {
            continue;
        };
        object.insert("oneOf".to_owned(), Value::Array(references));
        object.insert(
            "discriminator".to_owned(),
            json!({ "propertyName": tag, "mapping": mapping }),
        );
    }
    schemas.extend(added);
}

/// The property every case of a union holds as a single word, its tag,
/// when there is one.
fn common_tag(cases: &[Value]) -> Option<String> {
    let mut common: Option<BTreeSet<String>> = None;
    for case in cases {
        let tags = single_words(case);
        common = Some(match common {
            None => tags,
            Some(before) => before.intersection(&tags).cloned().collect(),
        });
    }
    let common = common?;
    let mut tags = common.into_iter();
    match (tags.next(), tags.next()) {
        (Some(tag), None) => Some(tag),
        (Some(_), Some(_)) | (None, _) => None,
    }
}

/// The properties `case` holds as a single word, through its `allOf`.
fn single_words(case: &Value) -> BTreeSet<String> {
    let mut found: BTreeSet<String> = case
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, property)| one_word(property).is_some())
        .map(|(name, _)| name.clone())
        .collect();
    for part in case
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        found.extend(single_words(part));
    }
    found
}

/// The word of the tag `tag` in `case`.
fn tag_word(case: &Value, tag: &str) -> Option<String> {
    if let Some(word) = case
        .pointer(&format!("/properties/{tag}"))
        .and_then(one_word)
    {
        return Some(word);
    }
    case.get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|part| tag_word(part, tag))
}

/// The one word a property may hold, when it is an `enum` of one string.
fn one_word(property: &Value) -> Option<String> {
    match property
        .get("enum")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    {
        Some([Value::String(word)]) => Some(word.clone()),
        Some(_) | None => None,
    }
}

/// `snake_case` or `dotted.words` as `PascalCase`.
fn pascal(word: &str) -> String {
    word.split(['_', '.'])
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect()
}

/// The case a newer server may add: an object whose `tag` is any word but
/// `known`, with fields of its own, which a reader of this revision drops.
fn any_other(tag: &str, known: &[String], case: &Value) -> Value {
    let description = case
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("A case of a newer server.");
    json!({
        "description": description,
        "type": "object",
        "properties": {
            tag: {
                "description": format!("Any `{tag}` but those the union lists."),
                "type": "string",
                "not": { "enum": known },
            }
        },
        "required": [tag],
    })
}

/// Marks every property of each schema a reply reaches as required, but
/// those of [`LEFT_OUT`].
fn every_field_of_a_reply_is_required(description: &mut Value) {
    let sent = reached_by_replies(description);
    let Some(schemas) = description
        .pointer_mut("/components/schemas")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (name, schema) in schemas.iter_mut() {
        if sent.contains(name) {
            require_all(name, schema);
        }
    }
}

/// `schema`'s properties, and those of each part of its `allOf`, `oneOf`
/// and `anyOf`, all required.
fn require_all(name: &str, schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let properties: Vec<String> = object
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    if !properties.is_empty() {
        let mut required: Vec<Value> = object
            .get("required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for property in properties {
            let left_out = LEFT_OUT.contains(&(name, property.as_str()));
            if !left_out && !required.contains(&json!(property)) {
                required.push(json!(property));
            }
        }
        object.insert("required".to_owned(), Value::Array(required));
    }
    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(parts) = object.get_mut(key).and_then(Value::as_array_mut) {
            for part in parts {
                require_all(name, part);
            }
        }
    }
}

/// The names of the schemas a reply holds: those its content names, the
/// event stream's among them, and every schema they refer to.
fn reached_by_replies(description: &Value) -> BTreeSet<String> {
    let mut start = Vec::new();
    for item in description
        .get("paths")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
    {
        for operation in item.as_object().into_iter().flat_map(Map::values) {
            if let Some(responses) = operation.get("responses") {
                references(responses, &mut start);
            }
        }
    }
    // The stream's `hello` frame is described beside the routes.
    start.push("Hello".to_owned());
    let schemas: BTreeMap<String, Value> = description
        .pointer("/components/schemas")
        .and_then(Value::as_object)
        .map(|schemas| schemas.clone().into_iter().collect())
        .unwrap_or_default();
    let mut reached = BTreeSet::new();
    while let Some(name) = start.pop() {
        if reached.insert(name.clone())
            && let Some(schema) = schemas.get(&name)
        {
            references(schema, &mut start);
        }
    }
    reached
}

/// The name of each schema `value` refers to, added to `found`.
fn references(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                match (key.as_str(), field) {
                    ("$ref", Value::String(reference)) => {
                        if let Some(name) = reference.strip_prefix(SCHEMAS) {
                            found.push(name.to_owned());
                        }
                    }
                    _ => references(field, found),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                references(item, found);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nullable_reference_is_any_of_the_reference_and_null() {
        let mut value = json!({"properties": {"login": {"oneOf": [
            {"$ref": "#/components/schemas/Login", "description": "Its login."},
            {"type": "null"},
        ]}, "kept": {"oneOf": [{"type": "string"}, {"type": "null"}]}}});
        nullable_references(&mut value);
        assert_eq!(
            value["properties"]["login"],
            json!({
                "description": "Its login.",
                "anyOf": [{"$ref": "#/components/schemas/Login"}, {"type": "null"}],
            })
        );
        assert_eq!(
            value["properties"]["kept"],
            json!({"oneOf": [{"type": "string"}, {"type": "null"}]})
        );
    }

    #[test]
    fn a_word_of_the_wire_is_named_in_pascal_case() {
        assert_eq!(pascal("account.resting"), "AccountResting");
        assert_eq!(pascal("signed_in"), "SignedIn");
        assert_eq!(pascal("ok"), "Ok");
        assert_eq!(pascal("unknown"), "Unknown");
    }

    #[test]
    fn a_tagged_union_becomes_named_cases_with_a_discriminator() {
        let tag = |word: &str| json!({"type": "string", "enum": [word]});
        let description = json!({
            "paths": {"/v1/x": {"get": {"responses": {"200": {"content": {
                "application/json": {"schema": {"$ref": "#/components/schemas/State"}}
            }}}}}},
            "components": {"schemas": {"State": {"oneOf": [
                {"type": "object", "properties": {"kind": tag("ok")}, "required": ["kind"]},
                {"type": "object", "properties": {"kind": tag("resting"),
                    "until": {"oneOf": [{"type": "string"}, {"type": "null"}]}},
                    "required": ["kind"]},
                {"type": "object", "description": "A newer one.",
                    "properties": {"kind": tag("unknown")}, "required": ["kind"]},
            ]}}},
        });
        let shaped = shaped(description);
        let schemas = &shaped["components"]["schemas"];
        assert_eq!(
            schemas["State"]["oneOf"],
            json!([
                {"$ref": "#/components/schemas/StateOk"},
                {"$ref": "#/components/schemas/StateResting"},
                {"$ref": "#/components/schemas/StateUnknown"},
            ])
        );
        assert_eq!(
            schemas["State"]["discriminator"],
            json!({"propertyName": "kind", "mapping": {
                "ok": "#/components/schemas/StateOk",
                "resting": "#/components/schemas/StateResting",
            }})
        );
        // A reply always carries `until`, `null` or not.
        assert_eq!(
            schemas["StateResting"]["required"],
            json!(["kind", "until"])
        );
        // The newer case is any other word, never the word `unknown`.
        assert_eq!(
            schemas["StateUnknown"]["properties"]["kind"]["not"],
            json!({"enum": ["ok", "resting"]})
        );
        assert_eq!(schemas["StateUnknown"]["description"], "A newer one.");
    }
}
