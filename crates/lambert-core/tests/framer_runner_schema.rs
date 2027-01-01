#![cfg(feature = "test-support")]
//! The headless runner port and the four step output schemas (L10a), stated as
//! tests.
//!
//! The runner tests pin the `HeadlessRunner` port and its `FakeRunner` double
//! (compiled only under `test` or the `test-support` feature, hence the gate
//! above). The schema tests carry a small JSON Schema checker (type, enum,
//! const, required, properties, additionalProperties, items, minItems,
//! maxItems, oneOf, anyOf, local `$ref`) and hold each schema to the L9a output
//! types in both directions: hand-written examples must pass, one required
//! field removed must fail, and values serialised from the Rust types must
//! pass. Everything is synthetic.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lambert_core::framer::runner::{
    claude_json, FakeRunner, HeadlessRunner, RunOutput, RunSpec, RunnerError,
};
use lambert_core::framer::schema::{
    answer_schema as wrapped_answer_schema, frame_node_schema as wrapped_frame_node_schema,
    pick_schema, resolve_schema,
};
use lambert_core::framer::{
    Answer, ApproachCommit, ApproachDraft, Assessment, ChildDraft, InterfacesDraft, NewNodeDraft,
    OptionDraft, Pick, ResolutionDraft, SemanticDraft,
};
use lambert_core::resolve::ResolveKind;
use lambert_core::schema::{ConflictKind, Grain};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// A small JSON Schema checker (no crate): enough for the CLI's subset
// ---------------------------------------------------------------------------

fn type_matches(name: &str, v: &Value) -> bool {
    match name {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        other => panic!("schema uses a type this checker does not know: {other}"),
    }
}

fn check(root: &Value, schema: &Value, v: &Value, path: &str) -> Result<(), String> {
    if let Some(r) = schema.get("$ref").and_then(Value::as_str) {
        let target = root
            .pointer(r.strip_prefix('#').unwrap_or(r))
            .unwrap_or_else(|| panic!("unresolvable $ref {r}"));
        return check(root, target, v, path);
    }
    if let Some(t) = schema.get("type") {
        let names: Vec<&str> = match t {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a
                .iter()
                .map(|x| x.as_str().expect("type names are strings"))
                .collect(),
            other => panic!("bad `type` {other}"),
        };
        if !names.iter().any(|n| type_matches(n, v)) {
            return Err(format!("{path}: expected type {names:?}, got {v}"));
        }
    }
    if let Some(e) = schema.get("enum").and_then(Value::as_array) {
        if !e.contains(v) {
            return Err(format!("{path}: {v} is not one of {e:?}"));
        }
    }
    if let Some(c) = schema.get("const") {
        if c != v {
            return Err(format!("{path}: expected const {c}, got {v}"));
        }
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let passing = branches
            .iter()
            .filter(|b| check(root, b, v, path).is_ok())
            .count();
        if passing != 1 {
            let why: Vec<String> = branches
                .iter()
                .filter_map(|b| check(root, b, v, path).err())
                .collect();
            return Err(format!(
                "{path}: oneOf needs exactly one passing branch, {passing} passed ({why:?})"
            ));
        }
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if !branches.iter().any(|b| check(root, b, v, path).is_ok()) {
            return Err(format!("{path}: no anyOf branch passed"));
        }
    }
    if let Value::Object(map) = v {
        if let Some(req) = schema.get("required").and_then(Value::as_array) {
            for r in req {
                let name = r.as_str().expect("required names are strings");
                if !map.contains_key(name) {
                    return Err(format!("{path}: missing required `{name}`"));
                }
            }
        }
        let props = schema.get("properties").and_then(Value::as_object);
        if let Some(props) = props {
            for (k, sub) in props {
                if let Some(child) = map.get(k) {
                    check(root, sub, child, &format!("{path}/{k}"))?;
                }
            }
        }
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            for k in map.keys() {
                if props.is_none_or(|p| !p.contains_key(k)) {
                    return Err(format!("{path}: unexpected property `{k}`"));
                }
            }
        }
    }
    if let Value::Array(items) = v {
        if let Some(sub) = schema.get("items") {
            for (i, item) in items.iter().enumerate() {
                check(root, sub, item, &format!("{path}/{i}"))?;
            }
        }
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < min {
                return Err(format!("{path}: fewer than {min} items"));
            }
        }
        if let Some(max) = schema.get("maxItems").and_then(Value::as_u64) {
            if (items.len() as u64) > max {
                return Err(format!("{path}: more than {max} items"));
            }
        }
    }
    Ok(())
}

fn validate(schema: &Value, v: &Value) -> Result<(), String> {
    check(schema, schema, v, "")
}

#[track_caller]
fn assert_valid(schema: &Value, v: &Value) {
    if let Err(e) = validate(schema, v) {
        panic!("expected the schema to accept {v}\n  but: {e}");
    }
}

#[track_caller]
fn assert_invalid(schema: &Value, v: &Value) {
    if validate(schema, v).is_ok() {
        panic!("expected the schema to reject {v}");
    }
}

/// `v` with `key` removed from the object at JSON pointer `ptr` ("" is the root).
fn without(v: &Value, ptr: &str, key: &str) -> Value {
    let mut out = v.clone();
    let obj = out
        .pointer_mut(ptr)
        .unwrap_or_else(|| panic!("no value at {ptr}"))
        .as_object_mut()
        .unwrap_or_else(|| panic!("{ptr} is not an object"));
    assert!(obj.remove(key).is_some(), "{ptr} has no `{key}` to remove");
    out
}

/// `v` with `key` set to `val` on the object at `ptr`.
fn with(v: &Value, ptr: &str, key: &str, val: Value) -> Value {
    let mut out = v.clone();
    out.pointer_mut(ptr)
        .unwrap_or_else(|| panic!("no value at {ptr}"))
        .as_object_mut()
        .unwrap_or_else(|| panic!("{ptr} is not an object"))
        .insert(key.to_string(), val);
    out
}

/// Every `(pointer, key)` removal must make `example` invalid.
#[track_caller]
fn assert_each_required(schema: &Value, example: &Value, required: &[(&str, &str)]) {
    assert_valid(schema, example);
    for (ptr, key) in required {
        let v = without(example, ptr, key);
        assert!(
            validate(schema, &v).is_err(),
            "`{key}` at `{ptr}` is required but the schema accepted {v}"
        );
    }
}

/// Every `(pointer, key)` removal must leave `example` valid.
#[track_caller]
fn assert_each_optional(schema: &Value, example: &Value, optional: &[(&str, &str)]) {
    assert_valid(schema, example);
    for (ptr, key) in optional {
        let v = without(example, ptr, key);
        if let Err(e) = validate(schema, &v) {
            panic!("`{key}` at `{ptr}` is optional but the schema rejected {v}\n  because: {e}");
        }
    }
}

/// Every `(pointer, key)` extra property must make `example` invalid.
#[track_caller]
fn assert_no_extras(schema: &Value, example: &Value, at: &[&str]) {
    assert_valid(schema, example);
    for ptr in at {
        let v = with(example, ptr, "surprise", json!(1));
        assert!(
            validate(schema, &v).is_err(),
            "an extra property at `{ptr}` was accepted: {v}"
        );
    }
}

// ---------------------------------------------------------------------------
// Examples: JSON a step might emit, and the same thing as Rust values
// ---------------------------------------------------------------------------

fn approach_json() -> Value {
    json!({
        "summary": "Serve the list endpoint from the cache",
        "commits_to": ["cache keys are per tenant"],
        "touches": ["src/list.rs"],
        "interfaces": {
            "changes": ["list() gains a page argument"],
            "uses": ["Cache::get"]
        },
        "estimated_lines": 40
    })
}

fn approach_draft() -> ApproachDraft {
    ApproachDraft {
        summary: "Serve the list endpoint from the cache".into(),
        commits_to: vec!["cache keys are per tenant".into()],
        touches: vec!["src/list.rs".into()],
        interfaces: InterfacesDraft {
            creates: vec![],
            changes: vec!["list() gains a page argument".into()],
            uses: vec!["Cache::get".into()],
        },
        estimated_lines: 40,
    }
}

fn task_json() -> Value {
    json!({
        "kind": "task",
        "approach": approach_json(),
        "done_when": "the list endpoint returns pages and its tests pass"
    })
}

fn task_value() -> Assessment {
    Assessment::Task {
        approach: approach_draft(),
        done_when: "the list endpoint returns pages and its tests pass".into(),
    }
}

fn decompose_json() -> Value {
    json!({
        "kind": "decompose",
        "approach": approach_json(),
        "children": [
            {
                "suffix": "api",
                "title": "Build the API",
                "grain": "task",
                "body": "Add the endpoint.",
                "approach": approach_json(),
                "done_when": "the endpoint answers",
                "after": ["store"],
                "keep": "demo.old_api",
                "replaces": ["demo.legacy_api"]
            },
            {
                "suffix": "store",
                "title": "Build the store",
                "grain": "goal",
                "body": "Persist the records."
            }
        ],
        "semantic_conflicts": [
            { "a": "api", "b": "store", "detail": "both assume ids are numeric" }
        ]
    })
}

fn decompose_value() -> Assessment {
    Assessment::Decompose {
        approach: Some(approach_draft()),
        children: vec![
            ChildDraft {
                suffix: "api".into(),
                title: "Build the API".into(),
                grain: Grain::Task,
                body: "Add the endpoint.".into(),
                approach: Some(approach_draft()),
                done_when: Some("the endpoint answers".into()),
                after: vec!["store".into()],
                keep: Some("demo.old_api".into()),
                replaces: vec!["demo.legacy_api".into()],
            },
            ChildDraft {
                suffix: "store".into(),
                title: "Build the store".into(),
                grain: Grain::Goal,
                body: "Persist the records.".into(),
                approach: None,
                done_when: None,
                after: vec![],
                keep: None,
                replaces: vec![],
            },
        ],
        semantic_conflicts: vec![SemanticDraft {
            a: "api".into(),
            b: "store".into(),
            detail: "both assume ids are numeric".into(),
        }],
    }
}

fn fork_json() -> Value {
    json!({
        "kind": "fork",
        "what": "Which store backs the records?",
        "context": "Two stores fit; they differ in how they handle concurrent writers.",
        "options": [
            { "label": "embedded", "summary": "A file-backed store in the process." },
            { "label": "server", "summary": "A separate store behind a socket." }
        ]
    })
}

fn fork_value() -> Assessment {
    Assessment::Fork {
        what: "Which store backs the records?".into(),
        context: "Two stores fit; they differ in how they handle concurrent writers.".into(),
        options: vec![
            OptionDraft {
                label: "embedded".into(),
                summary: "A file-backed store in the process.".into(),
            },
            OptionDraft {
                label: "server".into(),
                summary: "A separate store behind a socket.".into(),
            },
        ],
    }
}

fn chose_json() -> Value {
    json!({ "kind": "chose", "label": "embedded", "reason": "The brief says single user." })
}

fn escalate_json() -> Value {
    json!({ "kind": "escalate", "reason": "The ancestors do not say who runs it." })
}

fn pick_json() -> Value {
    json!({
        "chose": "embedded",
        "rejected": ["server", "hosted"],
        "reason": "Fewest moving parts for a single user."
    })
}

fn resolve_json() -> Value {
    json!({
        "resolutions": [
            {
                "between": ["demo.a", "demo.b"],
                "kind": "reorder",
                "first": "demo.a"
            },
            {
                "between": ["demo.b", "demo.c"],
                "kind": "resolution_node",
                "conflict": "interface",
                "reason": "Both need one shared contract.",
                "new_node": {
                    "node_id": "demo.shared",
                    "title": "Shared contract",
                    "grain": "task",
                    "body": "Define the contract both sides use.",
                    "approach": approach_json(),
                    "done_when": "both sides compile against it"
                },
                "commit": [
                    { "node_id": "demo.b", "approach": approach_json() }
                ]
            }
        ]
    })
}

fn resolve_value() -> Vec<ResolutionDraft> {
    vec![
        ResolutionDraft {
            between: ["demo.a".into(), "demo.b".into()],
            kind: ResolveKind::Reorder,
            conflict: None,
            first: Some("demo.a".into()),
            reason: None,
            new_node: None,
            commit: vec![],
        },
        ResolutionDraft {
            between: ["demo.b".into(), "demo.c".into()],
            kind: ResolveKind::ResolutionNode,
            conflict: Some(ConflictKind::Interface),
            first: None,
            reason: Some("Both need one shared contract.".into()),
            new_node: Some(NewNodeDraft {
                node_id: "demo.shared".into(),
                title: "Shared contract".into(),
                grain: Grain::Task,
                body: Some("Define the contract both sides use.".into()),
                approach: Some(approach_draft()),
                done_when: Some("both sides compile against it".into()),
            }),
            commit: vec![ApproachCommit {
                node_id: "demo.b".into(),
                approach: approach_draft(),
            }],
        },
    ]
}

/// A resolution with every optional field populated, for the drift tests.
fn full_resolution() -> ResolutionDraft {
    ResolutionDraft {
        between: ["demo.a".into(), "demo.b".into()],
        kind: ResolveKind::RecordSemantic,
        conflict: Some(ConflictKind::Semantic),
        first: Some("demo.a".into()),
        reason: Some("Recorded for later.".into()),
        new_node: Some(NewNodeDraft {
            node_id: "demo.shared".into(),
            title: "Shared contract".into(),
            grain: Grain::Goal,
            body: Some("Body.".into()),
            approach: Some(approach_draft()),
            done_when: Some("Done.".into()),
        }),
        commit: vec![ApproachCommit {
            node_id: "demo.a".into(),
            approach: approach_draft(),
        }],
    }
}

/// The sparsest resolution: every optional field unset.
fn bare_resolution() -> ResolutionDraft {
    ResolutionDraft {
        between: ["demo.a".into(), "demo.b".into()],
        kind: ResolveKind::Accept,
        conflict: None,
        first: None,
        reason: None,
        new_node: None,
        commit: vec![],
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap()
}

// ---------------------------------------------------------------------------
// The checker itself (so a schema failure is the schema's, not the checker's)
// ---------------------------------------------------------------------------

#[test]
fn the_checker_enforces_the_keywords_the_schemas_rely_on() {
    let schema = json!({
        "type": "object",
        "required": ["a"],
        "additionalProperties": false,
        "properties": {
            "a": { "type": ["string", "null"] },
            "b": { "enum": ["x", "y"] },
            "c": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 2 }
        }
    });
    assert_valid(&schema, &json!({ "a": null }));
    assert_valid(&schema, &json!({ "a": "s", "b": "x", "c": ["p"] }));
    assert_invalid(&schema, &json!({}));
    assert_invalid(&schema, &json!({ "a": 1 }));
    assert_invalid(&schema, &json!({ "a": "s", "b": "z" }));
    assert_invalid(&schema, &json!({ "a": "s", "extra": 1 }));
    assert_invalid(&schema, &json!({ "a": "s", "c": [] }));
    assert_invalid(&schema, &json!({ "a": "s", "c": ["p", "q", "r"] }));
    assert_invalid(&schema, &json!({ "a": "s", "c": [1] }));
    assert_invalid(&schema, &json!([]));

    let one_of = json!({ "oneOf": [{ "type": "string" }, { "type": "string" }] });
    assert_invalid(&one_of, &json!("two branches match"));
}

// ---------------------------------------------------------------------------
// The runner port and its fake
// ---------------------------------------------------------------------------

fn spec(tag: &str) -> RunSpec {
    RunSpec {
        args: vec!["-p".into(), tag.into()],
        stdin: format!("prompt for {tag}"),
        cwd: PathBuf::from("/tmp/demo-cwd"),
        env: vec![("DEMO_KEY".into(), "demo-value".into())],
        timeout: Duration::from_secs(30),
    }
}

#[test]
fn run_spec_output_and_error_carry_the_documented_fields_and_compare_by_value() {
    let s = spec("a");
    assert_eq!(s.args, vec!["-p".to_string(), "a".to_string()]);
    assert_eq!(s.stdin, "prompt for a");
    assert_eq!(s.cwd, PathBuf::from("/tmp/demo-cwd"));
    assert_eq!(
        s.env,
        vec![("DEMO_KEY".to_string(), "demo-value".to_string())]
    );
    assert_eq!(s.timeout, Duration::from_secs(30));
    assert_eq!(s.clone(), s);
    assert_ne!(spec("b"), s);
    assert!(!format!("{s:?}").is_empty());

    let o = RunOutput {
        exit_code: None,
        stdout: "x".into(),
    };
    assert_eq!(o.clone(), o);
    assert_ne!(
        o,
        RunOutput {
            exit_code: Some(0),
            stdout: "x".into()
        }
    );
    assert!(!format!("{o:?}").is_empty());

    let t = RunnerError::Timeout;
    assert_eq!(t.clone(), RunnerError::Timeout);
    assert_ne!(t, RunnerError::Spawn("no such binary".into()));
    assert_eq!(
        RunnerError::Spawn("a".into()),
        RunnerError::Spawn("a".into())
    );
    assert!(!format!("{t:?}").is_empty());
}

#[tokio::test]
async fn a_fake_runner_works_behind_an_arc_dyn_headless_runner() {
    let fake = Arc::new(FakeRunner::new());
    fake.push_stdout(Some(0), "hello");
    let runner: Arc<dyn HeadlessRunner> = fake.clone();

    let out = runner.run(spec("a")).await;

    assert_eq!(
        out,
        Ok(RunOutput {
            exit_code: Some(0),
            stdout: "hello".into()
        })
    );
    assert_eq!(fake.specs(), vec![spec("a")]);
}

#[tokio::test]
async fn a_fake_runner_replays_canned_results_in_the_order_they_were_pushed() {
    let fake = FakeRunner::default();
    fake.push_stdout(Some(0), "first");
    fake.push_stdout(None, "partial output, killed by a signal");
    fake.push_error(RunnerError::Timeout);
    fake.push_stdout(Some(1), "");
    fake.push_error(RunnerError::Spawn("no such binary".into()));

    assert_eq!(
        fake.run(spec("1")).await,
        Ok(RunOutput {
            exit_code: Some(0),
            stdout: "first".into()
        })
    );
    assert_eq!(
        fake.run(spec("2")).await,
        Ok(RunOutput {
            exit_code: None,
            stdout: "partial output, killed by a signal".into()
        })
    );
    assert_eq!(fake.run(spec("3")).await, Err(RunnerError::Timeout));
    assert_eq!(
        fake.run(spec("4")).await,
        Ok(RunOutput {
            exit_code: Some(1),
            stdout: String::new()
        })
    );
    assert_eq!(
        fake.run(spec("5")).await,
        Err(RunnerError::Spawn("no such binary".into()))
    );
}

#[tokio::test]
async fn a_fake_runner_records_every_spec_in_call_order_with_all_its_fields() {
    let fake = FakeRunner::new();
    fake.push_stdout(Some(0), "a");
    fake.push_error(RunnerError::Timeout);
    fake.push_stdout(Some(0), "c");

    let mut third = spec("third");
    third.env = vec![];
    third.timeout = Duration::from_millis(250);

    let _ = fake.run(spec("first")).await;
    let _ = fake.run(spec("second")).await;
    let _ = fake.run(third.clone()).await;

    assert_eq!(fake.specs(), vec![spec("first"), spec("second"), third]);
}

#[tokio::test]
async fn a_fake_runner_with_nothing_queued_reports_a_spawn_error_and_still_records_the_spec() {
    let fake = FakeRunner::new();

    let out = fake.run(spec("orphan")).await;

    assert_eq!(out, Err(RunnerError::Spawn("no canned result".into())));
    assert_eq!(fake.specs(), vec![spec("orphan")]);
}

#[tokio::test]
async fn a_fake_runner_can_be_refilled_after_it_runs_dry() {
    let fake = FakeRunner::new();
    fake.push_stdout(Some(0), "one");
    assert!(fake.run(spec("1")).await.is_ok());
    assert!(fake.run(spec("2")).await.is_err());

    fake.push_stdout(Some(0), "two");

    assert_eq!(
        fake.run(spec("3")).await,
        Ok(RunOutput {
            exit_code: Some(0),
            stdout: "two".into()
        })
    );
    assert_eq!(fake.specs().len(), 3);
}

// ---------------------------------------------------------------------------
// claude_json: the CLI's result envelope
// ---------------------------------------------------------------------------

#[test]
fn claude_json_renders_the_result_envelope_the_cli_prints() {
    let result = json!({ "kind": "escalate", "reason": "No \"owner\" named.\nAsk upstream." });

    let text = claude_json(result.clone(), 0.0125);

    let parsed: Value = serde_json::from_str(&text).expect("claude_json is one JSON document");
    assert_eq!(parsed["type"], "result");
    assert_eq!(parsed["is_error"], false);
    assert_eq!(parsed["structured_output"], result);
    assert_eq!(parsed["total_cost_usd"].as_f64(), Some(0.0125));
    let as_text = parsed["result"].as_str().expect("`result` is a string");
    let reparsed: Value = serde_json::from_str(as_text).expect("`result` holds the result as JSON");
    assert_eq!(reparsed, result);
}

#[tokio::test]
async fn claude_json_is_what_a_fake_runner_hands_back_as_stdout() {
    let fake = FakeRunner::new();
    fake.push_stdout(Some(0), &claude_json(pick_json(), 0.5));

    let out = fake.run(spec("pick")).await.unwrap();

    let parsed: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(parsed["structured_output"], pick_json());
}

// ---------------------------------------------------------------------------
// Schemas: shape every CLI relies on
// ---------------------------------------------------------------------------

#[test]
fn every_schema_is_an_object_at_the_top_level() {
    for (name, schema) in [
        ("frame_node", wrapped_frame_node_schema()),
        ("resolve", resolve_schema()),
        ("answer", wrapped_answer_schema()),
        ("pick", pick_schema()),
    ] {
        assert_eq!(
            schema["type"], "object",
            "the {name} schema must be `type: object` at the top"
        );
    }
}

#[test]
fn the_frame_node_and_answer_schemas_wrap_their_union_in_one_required_property() {
    for (schema, property, example) in [
        (wrapped_frame_node_schema(), "assessment", task_json()),
        (wrapped_answer_schema(), "answer", chose_json()),
    ] {
        let wrapped = json!({ property: example });
        assert_valid(&schema, &wrapped);
        assert_invalid(&schema, &example);
        assert_invalid(&schema, &json!({}));
        assert_no_extras(&schema, &wrapped, &[""]);
    }
}

/// The union inside the `assessment` wrapper, which is what an
/// [`Assessment`] serialises to.
fn frame_node_schema() -> Value {
    wrapped_frame_node_schema()["properties"]["assessment"].clone()
}

/// The union inside the `answer` wrapper, which is what an [`Answer`]
/// serialises to.
fn answer_schema() -> Value {
    wrapped_answer_schema()["properties"]["answer"].clone()
}

// ---------------------------------------------------------------------------
// Schemas: frame_node (Assessment)
// ---------------------------------------------------------------------------

#[test]
fn the_frame_node_schema_accepts_a_task_a_decomposition_and_a_fork() {
    let schema = frame_node_schema();
    assert_valid(&schema, &task_json());
    assert_valid(&schema, &decompose_json());
    assert_valid(&schema, &fork_json());
}

#[test]
fn the_frame_node_examples_deserialise_into_the_assessment_they_describe() {
    assert_eq!(
        serde_json::from_value::<Assessment>(task_json()).unwrap(),
        task_value()
    );
    assert_eq!(
        serde_json::from_value::<Assessment>(decompose_json()).unwrap(),
        decompose_value()
    );
    assert_eq!(
        serde_json::from_value::<Assessment>(fork_json()).unwrap(),
        fork_value()
    );
}

#[test]
fn a_task_assessment_requires_its_kind_approach_and_done_when() {
    assert_each_required(
        &frame_node_schema(),
        &task_json(),
        &[("", "kind"), ("", "approach"), ("", "done_when")],
    );
}

#[test]
fn an_approach_requires_its_summary_commits_to_touches_and_interfaces() {
    assert_each_required(
        &frame_node_schema(),
        &task_json(),
        &[
            ("/approach", "summary"),
            ("/approach", "commits_to"),
            ("/approach", "touches"),
            ("/approach", "interfaces"),
        ],
    );
}

#[test]
fn an_approachs_interface_lists_may_be_left_out() {
    let schema = frame_node_schema();
    assert_each_optional(
        &schema,
        &task_json(),
        &[
            ("/approach/interfaces", "changes"),
            ("/approach/interfaces", "uses"),
        ],
    );
    let bare = with(&task_json(), "/approach", "interfaces", json!({}));
    assert_valid(&schema, &bare);
    assert!(serde_json::from_value::<Assessment>(bare).is_ok());
}

#[test]
fn a_decomposition_requires_its_kind_and_children_but_not_its_approach_or_semantic_conflicts() {
    let schema = frame_node_schema();
    let ex = decompose_json();
    assert_each_required(&schema, &ex, &[("", "kind"), ("", "children")]);
    assert_each_optional(
        &schema,
        &ex,
        &[("", "approach"), ("", "semantic_conflicts")],
    );

    let both_gone = without(&without(&ex, "", "approach"), "", "semantic_conflicts");
    assert_valid(&schema, &both_gone);
    assert!(serde_json::from_value::<Assessment>(both_gone).is_ok());
}

#[test]
fn a_child_requires_suffix_title_grain_and_body() {
    assert_each_required(
        &frame_node_schema(),
        &decompose_json(),
        &[
            ("/children/0", "suffix"),
            ("/children/0", "title"),
            ("/children/0", "grain"),
            ("/children/0", "body"),
            ("/children/1", "suffix"),
            ("/children/1", "title"),
            ("/children/1", "grain"),
            ("/children/1", "body"),
        ],
    );
}

#[test]
fn a_child_may_leave_out_approach_done_when_after_keep_and_replaces() {
    assert_each_optional(
        &frame_node_schema(),
        &decompose_json(),
        &[
            ("/children/0", "approach"),
            ("/children/0", "done_when"),
            ("/children/0", "after"),
            ("/children/0", "keep"),
            ("/children/0", "replaces"),
        ],
    );
}

#[test]
fn a_childs_approach_must_itself_be_complete() {
    let schema = frame_node_schema();
    let ex = decompose_json();
    assert_invalid(&schema, &without(&ex, "/children/0/approach", "summary"));
    assert_invalid(&schema, &without(&ex, "/children/0/approach", "touches"));
    assert_invalid(&schema, &without(&ex, "/approach", "summary"));
}

#[test]
fn a_semantic_conflict_requires_a_b_and_detail() {
    assert_each_required(
        &frame_node_schema(),
        &decompose_json(),
        &[
            ("/semantic_conflicts/0", "a"),
            ("/semantic_conflicts/0", "b"),
            ("/semantic_conflicts/0", "detail"),
        ],
    );
}

#[test]
fn a_fork_requires_kind_what_context_and_options() {
    assert_each_required(
        &frame_node_schema(),
        &fork_json(),
        &[("", "kind"), ("", "what"), ("", "context"), ("", "options")],
    );
}

#[test]
fn a_fork_option_requires_a_label_and_a_summary() {
    assert_each_required(
        &frame_node_schema(),
        &fork_json(),
        &[
            ("/options/0", "label"),
            ("/options/0", "summary"),
            ("/options/1", "label"),
            ("/options/1", "summary"),
        ],
    );
}

#[test]
fn an_assessment_of_an_unknown_kind_is_rejected() {
    let schema = frame_node_schema();
    for ex in [task_json(), decompose_json(), fork_json()] {
        assert_invalid(&schema, &with(&ex, "", "kind", json!("plan")));
        assert_invalid(&schema, &with(&ex, "", "kind", json!(null)));
    }
}

#[test]
fn an_assessment_may_not_carry_properties_the_contract_does_not_name() {
    let schema = frame_node_schema();
    assert_no_extras(
        &schema,
        &task_json(),
        &["", "/approach", "/approach/interfaces"],
    );
    assert_no_extras(
        &schema,
        &decompose_json(),
        &[
            "",
            "/approach",
            "/children/0",
            "/children/0/approach",
            "/semantic_conflicts/0",
        ],
    );
    assert_no_extras(&schema, &fork_json(), &["", "/options/0"]);
}

#[test]
fn an_assessment_may_not_mix_in_another_kinds_fields() {
    let schema = frame_node_schema();
    assert_invalid(&schema, &with(&task_json(), "", "children", json!([])));
    assert_invalid(&schema, &with(&task_json(), "", "what", json!("which?")));
    assert_invalid(
        &schema,
        &with(&fork_json(), "", "done_when", json!("when done")),
    );
    assert_invalid(
        &schema,
        &with(&decompose_json(), "", "done_when", json!("when done")),
    );
}

#[test]
fn a_childs_grain_must_be_goal_or_task() {
    let schema = frame_node_schema();
    let ex = decompose_json();
    assert_invalid(&schema, &with(&ex, "/children/0", "grain", json!("epic")));
    assert_invalid(&schema, &with(&ex, "/children/0", "grain", json!("Task")));
    assert_valid(&schema, &with(&ex, "/children/0", "grain", json!("goal")));
}

#[test]
fn a_required_text_field_may_not_be_null_or_the_wrong_type() {
    let schema = frame_node_schema();
    assert_invalid(&schema, &with(&task_json(), "", "done_when", json!(null)));
    assert_invalid(&schema, &with(&task_json(), "", "done_when", json!(7)));
    assert_invalid(
        &schema,
        &with(&decompose_json(), "/children/0", "title", json!(null)),
    );
    assert_invalid(
        &schema,
        &with(&decompose_json(), "/children/0", "after", json!("store")),
    );
    assert_invalid(&schema, &with(&fork_json(), "", "options", json!("a, b")));
}

// ---------------------------------------------------------------------------
// Schemas: answer
// ---------------------------------------------------------------------------

#[test]
fn the_answer_schema_accepts_a_choice_and_an_escalation() {
    let schema = answer_schema();
    assert_valid(&schema, &chose_json());
    assert_valid(&schema, &escalate_json());
}

#[test]
fn the_answer_examples_deserialise_into_the_answers_they_describe() {
    assert_eq!(
        serde_json::from_value::<Answer>(chose_json()).unwrap(),
        Answer::Chose {
            label: "embedded".into(),
            reason: "The brief says single user.".into()
        }
    );
    assert_eq!(
        serde_json::from_value::<Answer>(escalate_json()).unwrap(),
        Answer::Escalate {
            reason: "The ancestors do not say who runs it.".into()
        }
    );
}

#[test]
fn a_choice_requires_kind_label_and_reason() {
    assert_each_required(
        &answer_schema(),
        &chose_json(),
        &[("", "kind"), ("", "label"), ("", "reason")],
    );
}

#[test]
fn an_escalation_requires_kind_and_reason() {
    assert_each_required(
        &answer_schema(),
        &escalate_json(),
        &[("", "kind"), ("", "reason")],
    );
}

#[test]
fn an_answer_of_an_unknown_kind_or_with_extra_properties_is_rejected() {
    let schema = answer_schema();
    for ex in [chose_json(), escalate_json()] {
        assert_invalid(&schema, &with(&ex, "", "kind", json!("defer")));
        assert_no_extras(&schema, &ex, &[""]);
    }
    assert_invalid(
        &schema,
        &with(&escalate_json(), "", "label", json!("embedded")),
    );
}

// ---------------------------------------------------------------------------
// Schemas: pick
// ---------------------------------------------------------------------------

#[test]
fn the_pick_schema_accepts_a_pick_and_it_deserialises_into_one() {
    assert_valid(&pick_schema(), &pick_json());
    assert_eq!(
        serde_json::from_value::<Pick>(pick_json()).unwrap(),
        Pick {
            chose: "embedded".into(),
            rejected: vec!["server".into(), "hosted".into()],
            reason: "Fewest moving parts for a single user.".into()
        }
    );
}

#[test]
fn a_pick_requires_chose_rejected_and_reason() {
    assert_each_required(
        &pick_schema(),
        &pick_json(),
        &[("", "chose"), ("", "rejected"), ("", "reason")],
    );
}

#[test]
fn a_pick_rejects_extra_properties_and_non_text_rejections() {
    let schema = pick_schema();
    assert_no_extras(&schema, &pick_json(), &[""]);
    assert_invalid(&schema, &with(&pick_json(), "", "rejected", json!([1, 2])));
    assert_invalid(
        &schema,
        &with(&pick_json(), "", "rejected", json!("server")),
    );
    assert_invalid(&schema, &with(&pick_json(), "", "chose", json!(null)));
}

// ---------------------------------------------------------------------------
// Schemas: resolve (an object wrapping the resolutions)
// ---------------------------------------------------------------------------

#[test]
fn the_resolve_schema_wraps_the_resolutions_in_an_object() {
    let schema = resolve_schema();
    assert_eq!(schema["type"], "object");
    assert_valid(&schema, &resolve_json());
    assert_invalid(&schema, &resolve_json()["resolutions"]);
    assert_invalid(&schema, &json!({}));
    assert_invalid(&schema, &with(&resolve_json(), "", "extra", json!(1)));
}

#[test]
fn the_resolve_example_deserialises_into_the_resolutions_it_describes() {
    let ex = resolve_json();
    let parsed: Vec<ResolutionDraft> = serde_json::from_value(ex["resolutions"].clone()).unwrap();
    assert_eq!(parsed, resolve_value());
}

#[test]
fn a_resolution_requires_between_and_kind() {
    assert_each_required(
        &resolve_schema(),
        &resolve_json(),
        &[
            ("/resolutions/0", "between"),
            ("/resolutions/0", "kind"),
            ("/resolutions/1", "between"),
            ("/resolutions/1", "kind"),
        ],
    );
}

#[test]
fn a_resolution_may_leave_out_conflict_first_reason_new_node_and_commit() {
    let schema = resolve_schema();
    assert_each_optional(
        &schema,
        &resolve_json(),
        &[
            ("/resolutions/0", "first"),
            ("/resolutions/1", "conflict"),
            ("/resolutions/1", "reason"),
            ("/resolutions/1", "new_node"),
            ("/resolutions/1", "commit"),
        ],
    );
    let bare = json!({ "resolutions": [{ "between": ["demo.a", "demo.b"], "kind": "accept" }] });
    assert_valid(&schema, &bare);
    assert_eq!(
        serde_json::from_value::<Vec<ResolutionDraft>>(bare["resolutions"].clone()).unwrap(),
        vec![bare_resolution()]
    );
}

#[test]
fn a_new_node_requires_node_id_title_and_grain_but_not_body_approach_or_done_when() {
    let schema = resolve_schema();
    let ex = resolve_json();
    assert_each_required(
        &schema,
        &ex,
        &[
            ("/resolutions/1/new_node", "node_id"),
            ("/resolutions/1/new_node", "title"),
            ("/resolutions/1/new_node", "grain"),
        ],
    );
    assert_each_optional(
        &schema,
        &ex,
        &[
            ("/resolutions/1/new_node", "body"),
            ("/resolutions/1/new_node", "approach"),
            ("/resolutions/1/new_node", "done_when"),
        ],
    );
}

#[test]
fn a_new_nodes_approach_and_a_commits_approach_must_be_complete() {
    let schema = resolve_schema();
    let ex = resolve_json();
    assert_invalid(
        &schema,
        &without(&ex, "/resolutions/1/new_node/approach", "summary"),
    );
    assert_invalid(
        &schema,
        &without(&ex, "/resolutions/1/commit/0/approach", "summary"),
    );
}

#[test]
fn an_approach_commit_requires_node_id_and_approach() {
    assert_each_required(
        &resolve_schema(),
        &resolve_json(),
        &[
            ("/resolutions/1/commit/0", "node_id"),
            ("/resolutions/1/commit/0", "approach"),
        ],
    );
}

#[test]
fn a_resolutions_between_is_a_pair_of_text_ids() {
    let schema = resolve_schema();
    let ex = resolve_json();
    assert_invalid(
        &schema,
        &with(&ex, "/resolutions/0", "between", json!("demo.a")),
    );
    assert_invalid(
        &schema,
        &with(&ex, "/resolutions/0", "between", json!(["demo.a", 2])),
    );
    // A schema that states a length must state two.
    let between = &schema["properties"]["resolutions"]["items"]["properties"]["between"];
    if let Some(min) = between.get("minItems") {
        assert_eq!(min, 2);
    }
    if let Some(max) = between.get("maxItems") {
        assert_eq!(max, 2);
    }
}

#[test]
fn a_resolution_of_an_unknown_kind_or_conflict_is_rejected() {
    let schema = resolve_schema();
    let ex = resolve_json();
    assert_invalid(
        &schema,
        &with(&ex, "/resolutions/0", "kind", json!("shuffle")),
    );
    assert_invalid(
        &schema,
        &with(&ex, "/resolutions/1", "conflict", json!("other")),
    );
    for kind in [
        "reorder",
        "merge",
        "resolution_node",
        "accept",
        "record_semantic",
    ] {
        assert_valid(&schema, &with(&ex, "/resolutions/0", "kind", json!(kind)));
    }
    for conflict in ["file", "interface", "semantic"] {
        assert_valid(
            &schema,
            &with(&ex, "/resolutions/1", "conflict", json!(conflict)),
        );
    }
}

#[test]
fn a_resolution_and_its_parts_reject_extra_properties() {
    assert_no_extras(
        &resolve_schema(),
        &resolve_json(),
        &[
            "/resolutions/0",
            "/resolutions/1",
            "/resolutions/1/new_node",
            "/resolutions/1/new_node/approach",
            "/resolutions/1/commit/0",
        ],
    );
}

// ---------------------------------------------------------------------------
// Drift: values serialised from the L9a types must satisfy their schemas
// ---------------------------------------------------------------------------

#[test]
fn every_assessment_the_rust_type_can_serialise_satisfies_the_frame_node_schema() {
    let schema = frame_node_schema();
    let sparse_decompose = Assessment::Decompose {
        approach: None,
        children: vec![ChildDraft {
            suffix: "only".into(),
            title: "Only child".into(),
            grain: Grain::Task,
            body: String::new(),
            approach: None,
            done_when: None,
            after: vec![],
            keep: None,
            replaces: vec![],
        }],
        semantic_conflicts: vec![],
    };
    let sparse_task = Assessment::Task {
        approach: ApproachDraft {
            summary: String::new(),
            commits_to: vec![],
            touches: vec![],
            interfaces: InterfacesDraft {
                creates: vec![],
                changes: vec![],
                uses: vec![],
            },
            estimated_lines: 40,
        },
        done_when: String::new(),
    };

    for value in [
        task_value(),
        decompose_value(),
        fork_value(),
        sparse_decompose,
        sparse_task,
    ] {
        let json = to_json(&value);
        if let Err(e) = validate(&schema, &json) {
            panic!("the frame_node schema rejects {json}\n  because: {e}");
        }
    }
}

#[test]
fn every_answer_the_rust_type_can_serialise_satisfies_the_answer_schema() {
    let schema = answer_schema();
    for value in [
        Answer::Chose {
            label: "embedded".into(),
            reason: "r".into(),
        },
        Answer::Escalate { reason: "r".into() },
    ] {
        assert_valid(&schema, &to_json(&value));
    }
}

#[test]
fn a_pick_the_rust_type_serialises_satisfies_the_pick_schema() {
    let schema = pick_schema();
    for value in [
        Pick {
            chose: "a".into(),
            rejected: vec!["b".into(), "c".into()],
            reason: "r".into(),
        },
        Pick {
            chose: "a".into(),
            rejected: vec![],
            reason: "r".into(),
        },
    ] {
        assert_valid(&schema, &to_json(&value));
    }
}

#[test]
fn resolutions_the_rust_type_serialises_satisfy_the_resolve_schema() {
    let schema = resolve_schema();
    let wrapped = |rs: Vec<ResolutionDraft>| json!({ "resolutions": to_json(&rs) });

    assert_valid(&schema, &wrapped(resolve_value()));
    assert_valid(&schema, &wrapped(vec![full_resolution()]));
    // Option fields serialise as null; the schema must take them.
    assert_valid(&schema, &wrapped(vec![bare_resolution()]));
    for kind in [
        ResolveKind::Reorder,
        ResolveKind::Merge,
        ResolveKind::ResolutionNode,
        ResolveKind::Accept,
        ResolveKind::RecordSemantic,
    ] {
        let mut r = bare_resolution();
        r.kind = kind;
        assert_valid(&schema, &wrapped(vec![r]));
    }
    for conflict in [
        ConflictKind::File,
        ConflictKind::Interface,
        ConflictKind::Semantic,
    ] {
        let mut r = bare_resolution();
        r.conflict = Some(conflict);
        assert_valid(&schema, &wrapped(vec![r]));
    }
    // A new node whose own options are all unset.
    let mut r = bare_resolution();
    r.new_node = Some(NewNodeDraft {
        node_id: "demo.x".into(),
        title: "X".into(),
        grain: Grain::Task,
        body: None,
        approach: None,
        done_when: None,
    });
    assert_valid(&schema, &wrapped(vec![r]));
}

#[test]
fn the_schemas_name_every_field_the_rust_types_serialise() {
    // The additionalProperties rule makes "serialises and validates" imply
    // "the schema's `properties` names every serialised field". State it for
    // the types with the most optional fields, where drift is likeliest.
    let frame = frame_node_schema();
    let child = to_json(&decompose_value());
    for key in child["children"][0].as_object().unwrap().keys() {
        let ex = with(
            &child,
            "/children/0",
            key,
            child["children"][0][key].clone(),
        );
        assert_valid(&frame, &ex);
    }
    let full = to_json(&full_resolution());
    let resolve = resolve_schema();
    for key in full.as_object().unwrap().keys() {
        let ex = json!({ "resolutions": [with(&full, "", key, full[key].clone())] });
        assert_valid(&resolve, &ex);
    }
}

// ---------------------------------------------------------------------------
// The estimate is required of every approach a step gives; creates is not
// ---------------------------------------------------------------------------

#[test]
fn every_approach_in_a_frame_node_answer_requires_its_estimated_lines() {
    let schema = frame_node_schema();
    assert_each_required(&schema, &task_json(), &[("/approach", "estimated_lines")]);
    assert_each_required(
        &schema,
        &decompose_json(),
        &[
            ("/approach", "estimated_lines"),
            ("/children/0/approach", "estimated_lines"),
        ],
    );
}

#[test]
fn every_approach_in_a_resolve_answer_requires_its_estimated_lines() {
    assert_each_required(
        &resolve_schema(),
        &resolve_json(),
        &[
            ("/resolutions/1/new_node/approach", "estimated_lines"),
            ("/resolutions/1/commit/0/approach", "estimated_lines"),
        ],
    );
}

#[test]
fn an_approach_without_estimated_lines_does_not_deserialise() {
    let bare = without(&task_json(), "/approach", "estimated_lines");
    let error = serde_json::from_value::<Assessment>(bare)
        .expect_err("a step's estimate has no default")
        .to_string();
    assert!(error.contains("estimated_lines"), "{error}");

    let commit = without(
        &resolve_json()["resolutions"][1]["commit"][0],
        "/approach",
        "estimated_lines",
    );
    assert!(serde_json::from_value::<ApproachCommit>(commit).is_err());
}

#[test]
fn the_names_an_approach_creates_may_be_given_or_left_out() {
    let schema = frame_node_schema();
    let named = with(
        &task_json(),
        "/approach/interfaces",
        "creates",
        json!(["Widget::new"]),
    );
    assert_each_optional(&schema, &named, &[("/approach/interfaces", "creates")]);

    for (answer, expected) in [(named, vec!["Widget::new"]), (task_json(), vec![])] {
        match serde_json::from_value::<Assessment>(answer).expect("deserialises") {
            Assessment::Task { approach, .. } => {
                assert_eq!(approach.interfaces.creates, expected)
            }
            other => panic!("expected a task, got {other:?}"),
        }
    }
}
