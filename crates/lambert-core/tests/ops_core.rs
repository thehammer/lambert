//! The tool-operation core rules (L5c), stated as tests: the 17 descriptors,
//! the write and async classification, argument checking, the pending-slice
//! answers, target lookup and the marker layout of `src/ops/mod.rs`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig, EngineError, View};
use lambert_core::ops::{
    call, descriptors, is_async, is_write, target, OpContext, ToolError, NAMES,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Engine,
}

impl Rig {
    fn new() -> Rig {
        let root = copy_fixture("board");
        let state = tempfile::tempdir().unwrap();
        let engine = Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        Rig {
            root,
            _state: state,
            engine,
        }
    }

    fn view(&self) -> View {
        self.engine
            .read_view(&FakeSources::new())
            .expect("a read view")
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        call(
            &self.engine,
            &FakeSources::new(),
            name,
            &args,
            OpContext {
                by: "tester",
                now: now(),
            },
        )
    }

    fn nodes_dir(&self) -> PathBuf {
        self.root.path().join(".claude/lambert/nodes/demo")
    }
}

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

#[test]
fn the_descriptors_list_the_seventeen_tools_in_the_published_order() {
    let names: Vec<&str> = descriptors().iter().map(|d| d.name).collect();
    assert_eq!(names, NAMES.to_vec());
    assert_eq!(names.len(), 17);
    assert_eq!(names[0], "lambert.list");
    assert_eq!(names[13], "lambert.summarize_lineage");
    assert_eq!(names[14], "lambert.job_plan");
    assert_eq!(names[15], "lambert.joins");
    assert_eq!(names[16], "lambert.join_settle");
}

#[test]
fn every_descriptor_is_a_closed_object_schema() {
    for d in descriptors() {
        assert_eq!(d.input_schema["type"], "object", "{}", d.name);
        assert_eq!(
            d.input_schema["additionalProperties"],
            json!(false),
            "{}",
            d.name
        );
        assert!(d.input_schema["properties"].is_object(), "{}", d.name);
    }
}

#[test]
fn descriptors_require_the_keys_that_name_their_target() {
    let required = |name: &str| -> Vec<String> {
        let d = descriptors().into_iter().find(|d| d.name == name).unwrap();
        d.input_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    for name in [
        "lambert.get",
        "lambert.conflicts",
        "lambert.lineage",
        "lambert.frame",
        "lambert.job_plan",
        "lambert.joins",
        "lambert.join_settle",
    ] {
        assert!(required(name).contains(&"node_id".to_string()), "{name}");
    }
    assert!(required("lambert.session_log").contains(&"session_id".to_string()));
}

// ---------------------------------------------------------------------------
// Write and async classification
// ---------------------------------------------------------------------------

#[test]
fn the_mutating_tools_are_writes() {
    for name in [
        "lambert.node_create",
        "lambert.node_update",
        "lambert.node_link",
        "lambert.node_unlink",
        "lambert.resolve",
        "lambert.frame",
        "lambert.job_plan",
        "lambert.join_settle",
    ] {
        assert!(is_write(name, &json!({})), "{name}");
    }
}

#[test]
fn backfill_is_a_write_only_when_it_applies_or_undoes() {
    assert!(is_write("lambert.backfill", &json!({"apply": true})));
    assert!(is_write("lambert.backfill", &json!({"undo": "bf-x"})));
    assert!(!is_write("lambert.backfill", &json!({})));
}

#[test]
fn the_reading_tools_are_not_writes() {
    for name in [
        "lambert.list",
        "lambert.get",
        "lambert.register",
        "lambert.conflicts",
        "lambert.lineage",
        "lambert.session_log",
        "lambert.summarize_lineage",
        "lambert.joins",
    ] {
        assert!(!is_write(name, &json!({})), "{name}");
    }
}

#[test]
fn only_frame_and_summarize_lineage_are_async() {
    for name in NAMES {
        let expected = name == "lambert.frame" || name == "lambert.summarize_lineage";
        assert_eq!(is_async(name), expected, "{name}");
    }
}

#[test]
fn node_create_publishes_the_estimate_and_the_created_names_in_a_closed_approach_schema() {
    let all = descriptors();
    let create = all
        .iter()
        .find(|d| d.name == "lambert.node_create")
        .expect("node_create is described");
    let approach = &create.input_schema["properties"]["approach"];
    assert_eq!(approach["additionalProperties"], json!(false));
    assert_eq!(approach["properties"]["estimated_lines"]["type"], "integer");
    let interfaces = &approach["properties"]["interfaces"];
    assert_eq!(interfaces["additionalProperties"], json!(false));
    let creates = &interfaces["properties"]["creates"];
    assert_eq!(creates["type"], "array");
    assert_eq!(creates["items"]["type"], "string");
}

#[test]
fn node_create_still_refuses_an_unknown_key_in_the_approach_or_its_interfaces() {
    let rig = Rig::new();
    for approach in [
        json!({"summary": "S", "estimated_line": 4}),
        json!({"summary": "S", "interfaces": {"create": []}}),
        json!({"summary": "S", "interfaces": {"creates": [1]}}),
    ] {
        let args = json!({
            "parent_id": "demo", "node_id": "demo.fresh", "title": "Fresh",
            "grain": "goal", "approach": approach,
        });
        assert_eq!(
            code_of(rig.call("lambert.node_create", args)),
            "invalid_args"
        );
    }
}

// ---------------------------------------------------------------------------
// Argument checking
// ---------------------------------------------------------------------------

fn code_of(r: Result<Value, ToolError>) -> &'static str {
    r.expect_err("the call fails").code
}

#[test]
fn an_unknown_argument_is_invalid_args_naming_the_key() {
    let rig = Rig::new();
    let err = rig.call("lambert.list", json!({"bogus": 1})).unwrap_err();
    assert_eq!(err.code, "invalid_args");
    assert!(err.detail.contains("bogus"), "{}", err.detail);
}

#[test]
fn an_unknown_argument_is_rejected_even_for_a_tool_whose_slice_has_not_landed() {
    let rig = Rig::new();
    let err = rig
        .call(
            "lambert.node_update",
            json!({"node_id": "demo.plain", "bogus": 1}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");
    assert!(err.detail.contains("bogus"), "{}", err.detail);
}

#[test]
fn a_string_where_a_boolean_is_declared_is_invalid_args() {
    let rig = Rig::new();
    let err = rig
        .call("lambert.list", json!({"flat": "yes"}))
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");
}

#[test]
fn arguments_that_are_not_an_object_are_invalid_args() {
    let rig = Rig::new();
    for args in [json!("x"), json!(["a"]), json!(null), json!(3)] {
        assert_eq!(code_of(rig.call("lambert.list", args)), "invalid_args");
    }
}

#[test]
fn a_missing_required_argument_is_invalid_args() {
    let rig = Rig::new();
    assert_eq!(code_of(rig.call("lambert.get", json!({}))), "invalid_args");
}

#[test]
fn an_unknown_tool_is_unknown_tool() {
    let rig = Rig::new();
    assert_eq!(code_of(rig.call("lambert.nope", json!({}))), "unknown_tool");
}

// ---------------------------------------------------------------------------
// The host's framer
// ---------------------------------------------------------------------------

#[test]
fn the_async_tools_are_not_supported_without_the_hosts_framer() {
    let rig = Rig::new();
    assert_eq!(
        code_of(rig.call("lambert.frame", json!({"node_id": "demo"}))),
        "not_supported"
    );
    assert_eq!(
        code_of(rig.call("lambert.summarize_lineage", json!({"node_id": "demo"}))),
        "not_supported"
    );
}

#[test]
fn the_frame_descriptor_takes_a_proposal_id_and_a_depth_of_one_or_more_or_all() {
    let rig = Rig::new();
    for args in [
        json!({"node_id": "demo", "depth": "all", "apply_immediately": true}),
        json!({"node_id": "demo", "depth": 2}),
        json!({"node_id": "demo", "apply": "some-run-id"}),
    ] {
        assert_eq!(
            code_of(rig.call("lambert.frame", args)),
            "not_supported",
            "valid frame arguments pass the descriptor check"
        );
    }
    for args in [
        json!({"node_id": "demo", "depth": 0}),
        json!({"node_id": "demo", "depth": "deep"}),
        json!({"node_id": "demo", "apply": true}),
    ] {
        assert_eq!(code_of(rig.call("lambert.frame", args)), "invalid_args");
    }
}

// ---------------------------------------------------------------------------
// target
// ---------------------------------------------------------------------------

#[test]
fn target_finds_a_node_by_its_id() {
    let rig = Rig::new();
    let view = rig.view();
    assert!(target(&view, "demo.server").is_ok());
}

#[test]
fn target_of_a_near_miss_is_not_found_with_the_closest_id() {
    let rig = Rig::new();
    let view = rig.view();
    let err = target(&view, "dmeo").unwrap_err();
    assert_eq!(err.code, "not_found");
    assert_eq!(err.extra["closest"], json!("demo"));
    assert_eq!(err.to_json()["closest"], json!("demo"));
}

#[test]
fn target_of_an_id_two_files_claim_is_duplicate_node_id_with_both_paths() {
    let rig = Rig::new();
    let dir = rig.nodes_dir();
    fs::copy(dir.join("demo.plain.md"), dir.join("demo.plain-copy.md")).unwrap();
    let view = rig.view();
    let err = target(&view, "demo.plain").unwrap_err();
    assert_eq!(err.code, "duplicate_node_id");
    let paths: Vec<String> = err.extra["paths"]
        .as_array()
        .expect("paths is a list")
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect();
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().any(|p| p.ends_with("demo.plain.md")));
    assert!(paths.iter().any(|p| p.ends_with("demo.plain-copy.md")));
}

// ---------------------------------------------------------------------------
// ToolError
// ---------------------------------------------------------------------------

#[test]
fn a_tool_error_serialises_with_error_detail_and_extras_at_the_top_level() {
    let json = ToolError::new("some_code", "something happened")
        .with("key", "value")
        .with("n", 3)
        .to_json();
    assert_eq!(
        json,
        json!({"error": "some_code", "detail": "something happened", "key": "value", "n": 3})
    );
}

#[test]
fn a_write_conflict_from_the_engine_converts_to_write_conflict_with_a_retry_detail() {
    let err: ToolError = EngineError::WriteConflict {
        path: PathBuf::from("/tmp/x/demo.md"),
    }
    .into();
    assert_eq!(err.code, "write_conflict");
    assert_eq!(
        err.detail,
        "/tmp/x/demo.md changed on disk; re-read and retry"
    );
}

// ---------------------------------------------------------------------------
// Marker layout
// ---------------------------------------------------------------------------

#[test]
fn the_ops_module_keeps_its_eight_slice_markers_in_order_each_after_a_blank_line() {
    let src = include_str!("../src/ops/mod.rs");
    let markers = [
        "// ops: read (L5d)",
        "// ops: lineage (L5e)",
        "// ops: node_create (L6a)",
        "// ops: node_update (L6b)",
        "// ops: node_link (L6c)",
        "// ops: resolve (L7)",
        "// ops: backfill (L8c)",
        "// async ops: the host's framer (NF2)",
    ];
    let lines: Vec<&str> = src.lines().collect();
    let mut from = 0;
    for marker in markers {
        let idx = (from..lines.len())
            .find(|&i| lines[i].trim() == marker)
            .unwrap_or_else(|| panic!("marker `{marker}` missing or out of order"));
        assert!(
            idx > 0 && lines[idx - 1].trim().is_empty(),
            "`{marker}` needs a blank line before it"
        );
        from = idx + 1;
    }
}
