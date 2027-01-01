//! JSON Schemas of the framer's four answers, one function each.
//!
//! The real stepper passes one of these to the CLI's `--json-schema`, which
//! needs an object at the top level. Each mirrors the output types in
//! [`super`] field for field: names, `kind` discriminators (`enum` lists),
//! `required` lists (a field with a serde default is not required) and
//! `additionalProperties: false` on every object. An `Option` field accepts
//! `null` as well as a value, the way serde does.

use serde_json::{json, Map, Value};

/// Answer of `frame_node`: an [`Assessment`](super::Assessment), a `oneOf` its
/// three `kind`s under an object top level.
pub fn frame_node_schema() -> Value {
    let task = object(
        json!({
            "kind": kind("task"),
            "approach": approach_draft(),
            "done_when": string(),
        }),
        &["kind", "approach", "done_when"],
    );
    let decompose = object(
        json!({
            "kind": kind("decompose"),
            "approach": nullable(approach_draft()),
            "children": array(child_draft()),
            "semantic_conflicts": array(semantic_draft()),
        }),
        &["kind", "children"],
    );
    let fork = object(
        json!({
            "kind": kind("fork"),
            "what": string(),
            "context": string(),
            "options": array(option_draft()),
        }),
        &["kind", "what", "context", "options"],
    );
    // oneOf at the top level of input_schema is rejected by the API; wrap it
    // in a named property so oneOf is nested one level down.
    json!({
        "type": "object",
        "properties": { "assessment": { "oneOf": [task, decompose, fork] } },
        "required": ["assessment"],
        "additionalProperties": false
    })
}

/// Answer of `resolve`: `{ "resolutions": [ResolutionDraft…] }`. The array is
/// wrapped because the top level must be an object; the stepper unwraps it.
pub fn resolve_schema() -> Value {
    object(
        json!({ "resolutions": array(resolution_draft()) }),
        &["resolutions"],
    )
}

/// Answer of `answer`: an [`Answer`](super::Answer), `chose` or `escalate`.
pub fn answer_schema() -> Value {
    let chose = object(
        json!({ "kind": kind("chose"), "label": string(), "reason": string() }),
        &["kind", "label", "reason"],
    );
    let escalate = object(
        json!({ "kind": kind("escalate"), "reason": string() }),
        &["kind", "reason"],
    );
    // oneOf at the top level of input_schema is rejected by the API; wrap it
    // in a named property so oneOf is nested one level down.
    json!({
        "type": "object",
        "properties": { "answer": { "oneOf": [chose, escalate] } },
        "required": ["answer"],
        "additionalProperties": false
    })
}

/// Answer of `pick`: a [`Pick`](super::Pick).
pub fn pick_schema() -> Value {
    object(
        json!({ "chose": string(), "rejected": array(string()), "reason": string() }),
        &["chose", "rejected", "reason"],
    )
}

fn approach_draft() -> Value {
    object(
        json!({
            "summary": string(),
            "commits_to": array(string()),
            "touches": array(string()),
            "interfaces": object(
                json!({
                    "creates": array(string()),
                    "changes": array(string()),
                    "uses": array(string()),
                }),
                &[],
            ),
            "estimated_lines": { "type": "integer", "minimum": 0 },
        }),
        &[
            "summary",
            "commits_to",
            "touches",
            "interfaces",
            "estimated_lines",
        ],
    )
}

fn option_draft() -> Value {
    object(
        json!({ "label": string(), "summary": string() }),
        &["label", "summary"],
    )
}

fn semantic_draft() -> Value {
    object(
        json!({ "a": string(), "b": string(), "detail": string() }),
        &["a", "b", "detail"],
    )
}

fn child_draft() -> Value {
    object(
        json!({
            "suffix": string(),
            "title": string(),
            "grain": grain(),
            "body": string(),
            "approach": nullable(approach_draft()),
            "done_when": nullable(string()),
            "after": array(string()),
            "keep": nullable(string()),
            "replaces": array(string()),
        }),
        &["suffix", "title", "grain", "body"],
    )
}

fn new_node_draft() -> Value {
    object(
        json!({
            "node_id": string(),
            "title": string(),
            "grain": grain(),
            "body": nullable(string()),
            "approach": nullable(approach_draft()),
            "done_when": nullable(string()),
        }),
        &["node_id", "title", "grain"],
    )
}

fn approach_commit() -> Value {
    object(
        json!({ "node_id": string(), "approach": approach_draft() }),
        &["node_id", "approach"],
    )
}

fn resolution_draft() -> Value {
    let mut between = array(string());
    between["minItems"] = json!(2);
    between["maxItems"] = json!(2);
    object(
        json!({
            "between": between,
            "kind": {
                "type": "string",
                "enum": ["reorder", "merge", "resolution_node", "accept", "record_semantic"],
            },
            "conflict": nullable(json!({
                "type": "string",
                "enum": ["file", "interface", "semantic", null],
            })),
            "first": nullable(string()),
            "reason": nullable(string()),
            "new_node": nullable(new_node_draft()),
            "commit": array(approach_commit()),
        }),
        &["between", "kind"],
    )
}

fn grain() -> Value {
    json!({ "type": "string", "enum": ["goal", "task"] })
}

fn kind(name: &str) -> Value {
    json!({ "type": "string", "enum": [name] })
}

fn string() -> Value {
    json!({ "type": "string" })
}

fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

/// Also accept `null`, as serde does for an `Option` field.
fn nullable(mut schema: Value) -> Value {
    let ty = schema["type"].take();
    schema["type"] = json!([ty, "null"]);
    schema
}

fn object(properties: Value, required: &[&str]) -> Value {
    let mut schema = Map::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), properties);
    schema.insert("required".into(), json!(required));
    schema.insert("additionalProperties".into(), json!(false));
    Value::Object(schema)
}
