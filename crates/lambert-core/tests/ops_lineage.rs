//! The lineage tool rules (L5e), stated as tests: `lambert.lineage` answers a
//! node's causal history target-first with context, epoch markers, summaries
//! and missing-session reporting; `lambert.session_log` reads one session.
//!
//! Every root, node, session and payload here is synthetic; the lambert root
//! and the event log are written by the tests themselves.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::FakeSources;
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::events::schema::{EventRef, EventType};
use lambert_core::events::summarize::Summary;
use lambert_core::ops::{call, OpContext, ToolError};
use serde_json::{json, Value};
use tempfile::TempDir;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

/// Session one happens early in the timeline.
fn early(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap() + Duration::minutes(minutes)
}

/// Session two happens months later.
fn late(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap() + Duration::minutes(minutes)
}

struct Rig {
    root: TempDir,
    state: TempDir,
    engine: Engine,
    s1: String,
    s2: String,
}

impl Rig {
    /// Session one: r created, r decomposed, a sibling conflict, a question,
    /// r.a created, then a summary-recorded event. Session two, months later:
    /// requirements revised, r.a decomposed, r.a.b created. Nodes r, r.a and
    /// r.a.b carry lineage pointing at their `NodeCreated` events.
    fn new(with_summary: bool) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let engine = Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        let ev = engine.events();
        let s1 = ev.start_session();
        let s2 = ev.start_session();
        let add = |s: &str, t: EventType, p: Value, at| ev.append(s, t, p, at).unwrap();

        let r_created = add(
            &s1,
            EventType::NodeCreated,
            json!({"node_id": "r", "parent_id": null, "grain": "goal", "title": "Root"}),
            early(0),
        );
        add(
            &s1,
            EventType::NodeDecomposed,
            json!({"node_id": "r", "child_ids": ["r.a", "r.s"]}),
            early(1),
        );
        add(
            &s1,
            EventType::ConflictDetected,
            json!({"node_a": "r.a", "node_b": "r.s", "kind": "file", "detail": "both touch the same file"}),
            early(2),
        );
        add(
            &s1,
            EventType::QuestionRaised,
            json!({"question_id": "q1", "node_id": "r.a", "what": "Which format?", "context": "none", "options": ["x", "y"]}),
            early(3),
        );
        let a_created = add(
            &s1,
            EventType::NodeCreated,
            json!({"node_id": "r.a", "parent_id": "r", "grain": "goal", "title": "Child A"}),
            early(4),
        );
        let summary_event = add(
            &s1,
            EventType::LineageSummaryCreated,
            json!({
                "summary_id": "sum1",
                "covers_from": {"session_id": s1, "event_index": 1},
                "covers_through": {"session_id": s1, "event_index": 3},
                "content": "Early decomposition and the first sibling conflict."
            }),
            early(5),
        );

        add(
            &s2,
            EventType::RequirementsRevised,
            json!({"root_id": "r", "epoch": 1, "change_summary": "Scope widened to cover exports"}),
            late(0),
        );
        add(
            &s2,
            EventType::NodeDecomposed,
            json!({"node_id": "r.a", "child_ids": ["r.a.b"]}),
            late(1),
        );
        let b_created = add(
            &s2,
            EventType::NodeCreated,
            json!({"node_id": "r.a.b", "parent_id": "r.a", "grain": "task", "title": "Grandchild B"}),
            late(2),
        );

        if with_summary {
            engine
                .summaries()
                .save(&Summary {
                    summary_id: "sum1".into(),
                    covers_from: EventRef {
                        session_id: s1.clone(),
                        event_index: 1,
                    },
                    covers_through: EventRef {
                        session_id: s1.clone(),
                        event_index: 3,
                    },
                    covers_epochs: vec![0],
                    content: "Early decomposition and the first sibling conflict.".into(),
                    created_at: early(5),
                    node_id: "r.a".into(),
                    lineage: summary_event,
                })
                .unwrap();
        }

        let rig = Rig {
            root,
            state,
            engine,
            s1,
            s2,
        };
        rig.write_root("r", &r_created);
        rig.write_child("r.a", "r", "goal", Some((&a_created, 0)));
        rig.write_child("r.a.b", "r.a", "goal", Some((&b_created, 1)));
        rig
    }

    fn write_root(&self, id: &str, created: &EventRef) {
        let dir = self.root.path().join("docs/prds");
        fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "---\nnode_id: {id}\ntitle: Synthetic root\ngrain: goal\nstatus: ready\nparent_id: null\n\
             priority: high\ntags: [demo]\nlineage:\n  session_id: {}\n  event_index: {}\n  epoch: 0\n\
             created: 2026-12-01\nupdated: 2026-12-02\n---\n# Root\n",
            created.session_id, created.event_index
        );
        fs::write(dir.join(format!("{id}.md")), body).unwrap();
    }

    /// A child file; `lineage` is `(creation event, epoch)` or none for a
    /// hand-created node.
    fn write_child(&self, id: &str, parent: &str, grain: &str, lineage: Option<(&EventRef, u32)>) {
        let dir = self.root.path().join(".claude/lambert/nodes/r");
        fs::create_dir_all(&dir).unwrap();
        let mut body = format!(
            "---\nnode_id: {id}\ntitle: Synthetic {id}\ngrain: {grain}\nstatus: ready\nparent_id: {parent}\n"
        );
        if let Some((e, epoch)) = lineage {
            body.push_str(&format!(
                "lineage:\n  session_id: {}\n  event_index: {}\n  epoch: {epoch}\n",
                e.session_id, e.event_index
            ));
        }
        body.push_str("created: 2026-12-03\nupdated: 2026-12-04\n---\n# Node\n");
        fs::write(dir.join(format!("{id}.md")), body).unwrap();
    }

    fn session_file(&self, session: &str) -> PathBuf {
        self.state
            .path()
            .join("events")
            .join(format!("{session}.jsonl"))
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

    fn lineage(&self, args: Value) -> Value {
        self.call("lambert.lineage", args).expect("lineage answers")
    }
}

fn chain(answer: &Value) -> &Vec<Value> {
    answer["chain"].as_array().expect("chain is an array")
}

/// The node entries of a chain, in order.
fn node_entries(answer: &Value) -> Vec<&Value> {
    chain(answer)
        .iter()
        .filter(|e| e.get("node_id").is_some())
        .collect()
}

fn entry_for<'a>(answer: &'a Value, node_id: &str) -> &'a Value {
    node_entries(answer)
        .into_iter()
        .find(|e| e["node_id"] == node_id)
        .unwrap_or_else(|| panic!("no node entry for {node_id}"))
}

fn context_indexes(entry: &Value) -> Vec<u64> {
    entry["context_events"]
        .as_array()
        .expect("context_events is an array")
        .iter()
        .map(|e| e["index"].as_u64().unwrap())
        .collect()
}

fn is_summary(e: &Value) -> bool {
    e.get("summary").is_some()
}

// ---------------------------------------------------------------------------
// L5e-1: the chain of a grandchild
// ---------------------------------------------------------------------------

#[test]
fn a_grandchilds_chain_has_one_node_entry_per_node_ordered_from_the_target_up_to_the_root() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    assert_eq!(answer["node_id"], "r.a.b");
    let ids: Vec<&str> = node_entries(&answer)
        .iter()
        .map(|e| e["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["r.a.b", "r.a", "r"]);
}

#[test]
fn each_node_entry_carries_its_own_node_created_event_and_its_lineage_pointer() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    for (id, session) in [("r.a.b", &rig.s2), ("r.a", &rig.s1), ("r", &rig.s1)] {
        let entry = entry_for(&answer, id);
        assert_eq!(entry["event"]["payload"]["node_id"], id, "{id}");
        assert_eq!(entry["lineage"]["session_id"], session.as_str(), "{id}");
        assert!(entry["event"]["timestamp"].is_string(), "{id}");
        assert!(entry["event"]["event_type"].is_string(), "{id}");
    }
    assert_eq!(entry_for(&answer, "r.a.b")["lineage"]["event_index"], 2);
    assert_eq!(entry_for(&answer, "r.a")["lineage"]["event_index"], 4);
    assert_eq!(entry_for(&answer, "r")["lineage"]["event_index"], 0);
}

#[test]
fn a_node_entrys_context_holds_the_parents_decomposition_and_the_sibling_conflict() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));

    let a = entry_for(&answer, "r.a");
    // Events 1..=3 of session one sit between r's creation and r.a's.
    assert_eq!(context_indexes(a), [1, 2, 3]);
    let payloads: Vec<&Value> = a["context_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["payload"])
        .collect();
    assert!(payloads
        .iter()
        .any(|p| p["child_ids"] == json!(["r.a", "r.s"])));
    assert!(payloads
        .iter()
        .any(|p| p["node_a"] == "r.a" && p["node_b"] == "r.s"));
    assert!(payloads.iter().any(|p| p["question_id"] == "q1"));

    let b = entry_for(&answer, "r.a.b");
    assert!(b["context_events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["payload"]["child_ids"] == json!(["r.a.b"])));
}

#[test]
fn the_root_entry_has_no_context_events_before_its_creation() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    assert_eq!(context_indexes(entry_for(&answer, "r")), Vec::<u64>::new());
}

#[test]
fn a_hand_created_node_has_null_lineage_and_event_and_no_context_but_its_ancestors_still_resolve() {
    let rig = Rig::new(false);
    rig.write_child("r.a.h", "r.a", "goal", None);
    let answer = rig.lineage(json!({"node_id": "r.a.h"}));

    let first = &chain(&answer)[0];
    assert_eq!(first["node_id"], "r.a.h");
    assert!(first["lineage"].is_null());
    assert!(first["event"].is_null());
    assert_eq!(context_indexes(first), Vec::<u64>::new());

    let ids: Vec<&str> = node_entries(&answer)
        .iter()
        .map(|e| e["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["r.a.h", "r.a", "r"]);
    assert_eq!(
        entry_for(&answer, "r.a")["event"]["payload"]["node_id"],
        "r.a"
    );
}

#[test]
fn the_answer_reports_the_total_event_count_and_the_epochs_seen() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    assert!(answer["total_events"].as_u64().unwrap() >= 3);
    assert_eq!(answer["epochs"], json!([1]));
}

// ---------------------------------------------------------------------------
// L5e-2: epoch boundaries
// ---------------------------------------------------------------------------

#[test]
fn an_epoch_boundary_marker_sits_between_the_node_before_and_the_node_after_the_revision() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    let entries = chain(&answer);

    let marker_at = entries
        .iter()
        .position(|e| e["marker"] == "epoch_boundary")
        .expect("an epoch marker is present");
    let marker = &entries[marker_at];
    assert_eq!(marker["epoch"], 1);
    assert_eq!(marker["description"], "Scope widened to cover exports");
    let at: DateTime<Utc> = marker["at"].as_str().unwrap().parse().unwrap();
    assert_eq!(at, late(0));

    assert_eq!(entries[marker_at - 1]["node_id"], "r.a.b");
    assert_eq!(entries[marker_at + 1]["node_id"], "r.a");
}

#[test]
fn a_chain_without_a_revision_has_no_epoch_marker() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a"}));
    assert!(chain(&answer).iter().all(|e| e.get("marker").is_none()));
    assert_eq!(answer["epochs"], json!([]));
}

// ---------------------------------------------------------------------------
// L5e-3: summaries
// ---------------------------------------------------------------------------

#[test]
fn a_saved_summary_replaces_the_events_it_covers_by_default() {
    let rig = Rig::new(true);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));

    let summaries: Vec<&Value> = chain(&answer).iter().filter(|e| is_summary(e)).collect();
    assert_eq!(summaries.len(), 1);
    let s = summaries[0];
    assert_eq!(
        s["summary"],
        "Early decomposition and the first sibling conflict."
    );
    assert_eq!(s["summary_id"], "sum1");
    assert_eq!(s["covers_from"]["event_index"], 1);
    assert_eq!(s["covers_through"]["event_index"], 3);
    assert_eq!(s["covers_epochs"], json!([0]));
    assert_eq!(s["lineage"]["session_id"], rig.s1.as_str());
    assert_eq!(s["lineage"]["event_index"], 5);

    // The compressed events are gone from every node entry.
    for entry in node_entries(&answer) {
        let seen = context_indexes(entry);
        assert!(
            seen.iter().all(|i| !(1..=3).contains(i)) || entry["node_id"] != "r.a",
            "{entry}"
        );
    }
    assert!(context_indexes(entry_for(&answer, "r.a")).is_empty());
}

#[test]
fn expanding_puts_the_compressed_events_back_in_place_of_the_summary() {
    let rig = Rig::new(true);
    let answer = rig.lineage(json!({"node_id": "r.a.b", "expand": true}));
    assert!(chain(&answer).iter().all(|e| !is_summary(e)));
    assert_eq!(context_indexes(entry_for(&answer, "r.a")), [1, 2, 3]);
}

#[test]
fn without_a_saved_summary_the_default_and_expanded_chains_agree() {
    let rig = Rig::new(false);
    let plain = rig.lineage(json!({"node_id": "r.a.b"}));
    let expanded = rig.lineage(json!({"node_id": "r.a.b", "expand": true}));
    assert_eq!(plain, expanded);
}

// ---------------------------------------------------------------------------
// L5e-4: session_log
// ---------------------------------------------------------------------------

fn indexes(answer: &Value) -> Vec<u64> {
    answer["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["index"].as_u64().unwrap())
        .collect()
}

#[test]
fn session_log_returns_every_event_of_the_session_in_stored_shape() {
    let rig = Rig::new(false);
    let answer = rig
        .call("lambert.session_log", json!({"session_id": rig.s1}))
        .unwrap();
    assert_eq!(answer["session_id"], rig.s1.as_str());
    assert_eq!(answer["event_count"], 6);
    assert_eq!(indexes(&answer), [0, 1, 2, 3, 4, 5]);
    // Same events as stored; the event_type spelling is not pinned here.
    let norm = |v: &Value| -> Value {
        let mut v = v.clone();
        let t = v["event_type"]
            .as_str()
            .unwrap()
            .replace('_', "")
            .to_lowercase();
        v["event_type"] = json!(t);
        v
    };
    let stored: Vec<Value> = rig
        .engine
        .events()
        .read_session(&rig.s1)
        .unwrap()
        .iter()
        .map(|e| norm(&serde_json::to_value(e).unwrap()))
        .collect();
    let got: Vec<Value> = answer["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(norm)
        .collect();
    assert_eq!(got, stored);
}

#[test]
fn session_log_filters_by_event_type() {
    let rig = Rig::new(false);
    let answer = rig
        .call(
            "lambert.session_log",
            json!({"session_id": rig.s1, "event_types": ["question_raised"]}),
        )
        .unwrap();
    assert_eq!(indexes(&answer), [3]);
    assert_eq!(answer["event_count"], 1);
    assert_eq!(answer["events"][0]["payload"]["question_id"], "q1");
}

#[test]
fn session_log_starts_at_from_index() {
    let rig = Rig::new(false);
    let answer = rig
        .call(
            "lambert.session_log",
            json!({"session_id": rig.s1, "from_index": 3}),
        )
        .unwrap();
    assert_eq!(indexes(&answer), [3, 4, 5]);
    assert_eq!(answer["event_count"], 3);
}

#[test]
fn session_log_event_count_is_the_count_after_filtering() {
    let rig = Rig::new(false);
    let answer = rig
        .call(
            "lambert.session_log",
            json!({"session_id": rig.s1, "event_types": ["node_created"], "from_index": 1}),
        )
        .unwrap();
    assert_eq!(indexes(&answer), [4]);
    assert_eq!(answer["event_count"], 1);
}

// ---------------------------------------------------------------------------
// L5e-9: a deleted session
// ---------------------------------------------------------------------------

#[test]
fn a_deleted_session_file_still_yields_the_chain_with_its_nodes_marked_missing() {
    let rig = Rig::new(false);
    fs::remove_file(rig.session_file(&rig.s1)).unwrap();
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));

    let ids: Vec<&str> = node_entries(&answer)
        .iter()
        .map(|e| e["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["r.a.b", "r.a", "r"]);

    assert_eq!(
        entry_for(&answer, "r.a")["missing_session"],
        rig.s1.as_str()
    );
    assert_eq!(entry_for(&answer, "r")["missing_session"], rig.s1.as_str());
    assert!(entry_for(&answer, "r.a.b").get("missing_session").is_none());
    assert_eq!(
        entry_for(&answer, "r.a.b")["event"]["payload"]["node_id"],
        "r.a.b"
    );

    assert_eq!(answer["missing_sessions"], json!([rig.s1]));
    assert_eq!(answer["error"], "session_not_found");
    assert!(answer["detail"].is_string());
}

#[test]
fn a_complete_chain_reports_no_missing_sessions() {
    let rig = Rig::new(false);
    let answer = rig.lineage(json!({"node_id": "r.a.b"}));
    assert!(answer.get("error").is_none());
    assert!(answer.get("missing_sessions").is_none());
}

// ---------------------------------------------------------------------------
// L5e-5: errors
// ---------------------------------------------------------------------------

#[test]
fn lineage_of_an_unknown_node_is_not_found() {
    let rig = Rig::new(false);
    let err = rig
        .call("lambert.lineage", json!({"node_id": "nope.nothing"}))
        .unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[test]
fn session_log_of_an_unknown_session_is_session_not_found() {
    let rig = Rig::new(false);
    let err = rig
        .call(
            "lambert.session_log",
            json!({"session_id": "no-such-session"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "session_not_found");
}

#[test]
fn session_log_rejects_a_session_id_containing_a_slash() {
    let rig = Rig::new(false);
    let err = rig
        .call("lambert.session_log", json!({"session_id": "../escape"}))
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");
}

#[test]
fn session_log_rejects_an_unknown_event_type_name() {
    let rig = Rig::new(false);
    let err = rig
        .call(
            "lambert.session_log",
            json!({"session_id": rig.s1, "event_types": ["not_an_event"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");
}
