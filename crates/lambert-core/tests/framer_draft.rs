//! The framer's step contract and draft-tree rules (L9a), stated as tests.
//!
//! The draft tests copy the `framer` fixture (root `demo` with goal
//! `demo.server` over tasks `demo.server.api` (done) and `demo.server.store`
//! (ready), task `demo.client`; second root `other`), read a view, and build a
//! draft on `demo.server`. Everything is synthetic.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::conflicts::conflicts;
use lambert_core::editor::YamlOut;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::events::schema::EventType;
use lambert_core::events::store::EventStore;
use lambert_core::framer::draft::{Draft, DraftError, DraftOp};
use lambert_core::framer::*;
use lambert_core::gate;
use lambert_core::resolve::ResolveKind;
use lambert_core::schema::{
    ConflictKind, FramerMode, Grain, Node, Question, QuestionOption, Status,
};
use lambert_core::validate::parse;
use lambert_core::write::KeyEdit;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

struct Rig {
    root: TempDir,
    _state: TempDir,
    view: View,
}

fn rig() -> Rig {
    let root = copy_fixture("framer");
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.path().to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap(),
        )),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let view = engine.read_view(&FakeSources::new()).expect("a read view");
    Rig {
        root,
        _state: state,
        view,
    }
}

fn draft(rig: &Rig) -> Draft {
    Draft::from_view(&rig.view, "demo.server").expect("a draft on demo.server")
}

fn node_touching(id: &str, parent: &str, touches: &[&str]) -> Node {
    let list = touches.join(", ");
    parse(&format!(
        "node_id: {id}\ntitle: New {id}\ngrain: task\nstatus: framing\nparent_id: {parent}\napproach:\n  summary: Do it in one pass.\n  commits_to: [one pass]\n  touches: [{list}]\n  interfaces:\n    changes: []\n    uses: []\n  constraints_read: [demo]\n  committed_at: 2026-12-10\ndone_when: It is done.\ncreated: 2026-12-10\nupdated: 2026-12-10\n"
    ))
    .expect("synthetic node parses")
}

fn node(id: &str, parent: &str) -> Node {
    node_touching(id, parent, &[&format!("src/{id}.rs")])
}

fn set(key: &str, value: YamlOut) -> KeyEdit {
    KeyEdit::Set(key.to_string(), value)
}

fn approach_touching(file: &str) -> YamlOut {
    YamlOut::Map(vec![
        ("summary".into(), YamlOut::str("Do it in one pass.")),
        ("commits_to".into(), YamlOut::strs(["one pass"])),
        ("touches".into(), YamlOut::strs([file])),
        (
            "interfaces".into(),
            YamlOut::Map(vec![
                ("changes".into(), YamlOut::List(vec![])),
                ("uses".into(), YamlOut::List(vec![])),
            ]),
        ),
        ("constraints_read".into(), YamlOut::strs(["demo"])),
        (
            "committed_at".into(),
            YamlOut::Date(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()),
        ),
    ])
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files_under(&entry.path(), out);
        } else {
            out.push(entry.path());
        }
    }
}

fn snapshot_files(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut paths = Vec::new();
    files_under(dir, &mut paths);
    paths
        .into_iter()
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            let mtime = fs::metadata(&p).unwrap().modified().unwrap();
            (p, (bytes, mtime))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Output types and the step contract
// ---------------------------------------------------------------------------

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: T) -> Value {
    let json = serde_json::to_value(&value).expect("serialises");
    let back: T = serde_json::from_value(json.clone()).expect("deserialises");
    assert_eq!(back, value);
    json
}

fn approach_draft() -> ApproachDraft {
    ApproachDraft {
        summary: "Build it directly.".into(),
        commits_to: vec!["direct".into()],
        touches: vec!["src/a.rs".into()],
        interfaces: InterfacesDraft {
            creates: vec![],
            changes: vec!["a()".into()],
            uses: vec![],
        },
        estimated_lines: 40,
    }
}

fn child_draft() -> ChildDraft {
    ChildDraft {
        suffix: "cache".into(),
        title: "Cache".into(),
        grain: Grain::Task,
        body: "Add a cache.".into(),
        approach: Some(approach_draft()),
        done_when: Some("The cache serves reads.".into()),
        after: vec!["store".into()],
        keep: None,
        replaces: vec!["demo.server.old".into()],
    }
}

fn question() -> Question {
    Question {
        question_id: "q1".into(),
        what: "Which store?".into(),
        context: "Two fit.".into(),
        options: vec![
            QuestionOption {
                label: "a".into(),
                summary: "Option a".into(),
            },
            QuestionOption {
                label: "b".into(),
                summary: "Option b".into(),
            },
        ],
        escalated_from: None,
        escalated_at: None,
    }
}

fn node_view(id: &str) -> NodeView {
    NodeView {
        id: id.into(),
        title: "Title".into(),
        grain: Grain::Goal,
        status: Status::Framing,
        body: "Body".into(),
        approach: None,
    }
}

#[test]
fn an_assessment_serialises_with_a_kind_tag_and_round_trips_in_all_three_variants() {
    let task = round_trip(Assessment::Task {
        approach: approach_draft(),
        done_when: "Done.".into(),
    });
    assert_eq!(task["kind"], "task");

    let decompose = round_trip(Assessment::Decompose {
        approach: Some(approach_draft()),
        children: vec![child_draft()],
        semantic_conflicts: vec![SemanticDraft {
            a: "x".into(),
            b: "y".into(),
            detail: "They disagree.".into(),
        }],
    });
    assert_eq!(decompose["kind"], "decompose");

    let fork = round_trip(Assessment::Fork {
        what: "Which?".into(),
        context: "Ctx".into(),
        options: vec![OptionDraft {
            label: "a".into(),
            summary: "A".into(),
        }],
    });
    assert_eq!(fork["kind"], "fork");
}

#[test]
fn a_decompose_assessment_may_omit_its_optional_parts() {
    let a: Assessment = serde_json::from_value(json!({
        "kind": "decompose",
        "children": [{
            "suffix": "x", "title": "X", "grain": "task", "body": "b"
        }]
    }))
    .expect("optional parts default");
    match a {
        Assessment::Decompose {
            approach,
            children,
            semantic_conflicts,
        } => {
            assert!(approach.is_none());
            assert!(semantic_conflicts.is_empty());
            assert!(children[0].after.is_empty());
            assert!(children[0].keep.is_none());
            assert!(children[0].replaces.is_empty());
        }
        other => panic!("expected decompose, got {other:?}"),
    }
}

#[test]
fn an_answer_serialises_with_a_kind_tag_and_round_trips_in_both_variants() {
    let chose = round_trip(Answer::Chose {
        label: "a".into(),
        reason: "Cheaper.".into(),
    });
    assert_eq!(chose["kind"], "chose");
    let escalate = round_trip(Answer::Escalate {
        reason: "Needs the operator.".into(),
    });
    assert_eq!(escalate["kind"], "escalate");
}

#[test]
fn the_other_step_outputs_round_trip_through_json() {
    round_trip(child_draft());
    round_trip(SemanticDraft {
        a: "x".into(),
        b: "y".into(),
        detail: "d".into(),
    });
    round_trip(approach_draft());
    round_trip(OptionDraft {
        label: "a".into(),
        summary: "A".into(),
    });
    round_trip(NewNodeDraft {
        node_id: "demo.server.glue".into(),
        title: "Glue".into(),
        grain: Grain::Task,
        body: Some("Body".into()),
        approach: Some(approach_draft()),
        done_when: Some("Done.".into()),
    });
    round_trip(ApproachCommit {
        node_id: "demo.server.a".into(),
        approach: approach_draft(),
    });
    round_trip(Pick {
        chose: "a".into(),
        rejected: vec!["b".into()],
        reason: "Cheaper.".into(),
    });
}

#[test]
fn a_resolution_draft_round_trips_with_every_optional_part_and_with_none() {
    round_trip(ResolutionDraft {
        between: ["demo.server.a".into(), "demo.server.b".into()],
        kind: ResolveKind::ResolutionNode,
        conflict: Some(ConflictKind::Semantic),
        first: Some("demo.server.a".into()),
        reason: Some("Share a seam.".into()),
        new_node: Some(NewNodeDraft {
            node_id: "demo.server.glue".into(),
            title: "Glue".into(),
            grain: Grain::Task,
            body: None,
            approach: None,
            done_when: None,
        }),
        commit: vec![ApproachCommit {
            node_id: "demo.server.a".into(),
            approach: approach_draft(),
        }],
    });
    let minimal: ResolutionDraft = serde_json::from_value(json!({
        "between": ["a", "b"], "kind": "accept"
    }))
    .expect("only between and kind are required");
    assert_eq!(minimal.kind, ResolveKind::Accept);
    assert!(minimal.commit.is_empty());
    assert!(minimal.conflict.is_none());
}

#[test]
fn every_step_input_serialises_to_json() {
    let q = question();
    let frame = FrameInput {
        node: node_view("demo.server"),
        ancestors: vec![node_view("demo")],
        siblings: vec![],
        sibling_conflicts: vec![],
        existing_children: vec![ChildView {
            id: "demo.server.api".into(),
            title: "Api".into(),
            status: Status::Done,
            keepable: true,
        }],
        failed_jobs: vec![FailedJob {
            id: "j1".into(),
            failure_reason: "boom".into(),
        }],
        answers: vec![AnsweredQuestion {
            question: q.clone(),
            answer: "a".into(),
        }],
        feedback: vec!["be brief".into()],
        max_production_files: 3,
        max_estimated_lines: 200,
        may_fork: true,
        depth_left: None,
        history_summary: None,
    };
    let v = serde_json::to_value(&frame).unwrap();
    assert_eq!(v["node"]["id"], "demo.server");
    assert_eq!(v["depth_left"], Value::Null);
    assert_eq!(v["existing_children"][0]["keepable"], true);

    let resolve = ResolveInput {
        parent: node_view("demo.server"),
        ancestors: vec![],
        children: vec![],
        unresolved: vec![],
    };
    assert_eq!(
        serde_json::to_value(&resolve).unwrap()["parent"]["id"],
        "demo.server"
    );

    let answer = AnswerInput {
        at: node_view("demo"),
        ancestors: vec![],
        question: q.clone(),
    };
    assert_eq!(
        serde_json::to_value(&answer).unwrap()["question"]["question_id"],
        "q1"
    );

    let pick = PickInput {
        node: node_view("demo.server"),
        ancestors: vec![],
        question: q,
    };
    assert_eq!(
        serde_json::to_value(&pick).unwrap()["question"]["options"][1]["label"],
        "b"
    );
}

struct FixedStepper;

#[async_trait]
impl FrameStepper for FixedStepper {
    async fn frame_node(&self, _: FrameInput) -> Result<Step<Assessment>, StepError> {
        Ok(Step {
            value: Assessment::Task {
                approach: approach_draft(),
                done_when: "Done.".into(),
            },
            cost_usd: 0.25,
        })
    }
    async fn resolve(&self, _: ResolveInput) -> Result<Step<Vec<ResolutionDraft>>, StepError> {
        Err(StepError::Timeout)
    }
    async fn answer(&self, _: AnswerInput) -> Result<Step<Answer>, StepError> {
        Err(StepError::CliFailed("no cli".into()))
    }
    async fn pick(&self, _: PickInput) -> Result<Step<Pick>, StepError> {
        Err(StepError::BadOutput("garbled".into()))
    }
}

struct NullNotifier;

impl FrameNotifier for NullNotifier {
    fn run_finished(&self, _: Option<&str>, _: RunNotice) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn a_stepper_and_a_notifier_can_be_shared_as_trait_objects() {
    let stepper: Arc<dyn FrameStepper> = Arc::new(FixedStepper);
    let notifier: Arc<dyn FrameNotifier> = Arc::new(NullNotifier);
    let step = futures::executor::block_on(stepper.frame_node(FrameInput {
        node: node_view("demo.server"),
        ancestors: vec![],
        siblings: vec![],
        sibling_conflicts: vec![],
        existing_children: vec![],
        failed_jobs: vec![],
        answers: vec![],
        feedback: vec![],
        max_production_files: 3,
        max_estimated_lines: 200,
        may_fork: false,
        depth_left: Some(1),
        history_summary: None,
    }))
    .expect("the step succeeds");
    assert_eq!(step.cost_usd, 0.25);
    assert!(matches!(step.value, Assessment::Task { .. }));
    assert!(notifier
        .run_finished(
            None,
            RunNotice {
                run_id: "r1".into(),
                node_id: "demo.server".into(),
                state: lambert_core::status::FrameRunState::Applied,
                questions: 0,
            }
        )
        .is_ok());
}

#[test]
fn a_step_error_names_its_class() {
    assert_eq!(StepError::CliFailed("x".into()).class(), "cli_failed");
    assert_eq!(StepError::Timeout.class(), "timeout");
    assert_eq!(StepError::BadOutput("x".into()).class(), "bad_output");
}

// ---------------------------------------------------------------------------
// 2. Creates and edits are recorded and seen by later reads
// ---------------------------------------------------------------------------

#[test]
fn a_fresh_draft_sees_the_subtree_and_the_whole_tree_and_has_no_ops() {
    let rig = rig();
    let d = draft(&rig);
    assert_eq!(d.target(), "demo.server");
    assert!(d.ops().is_empty());
    let subtree: Vec<&str> = d.subtree().iter().map(String::as_str).collect();
    assert_eq!(
        subtree,
        vec!["demo.server", "demo.server.api", "demo.server.store"]
    );
    // Reads see outside the subtree: ancestors' bodies and the other root.
    assert!(d.body("demo").unwrap().contains("Build the widget line"));
    assert!(d.body("demo.server").unwrap().contains("The server half."));
    assert_eq!(d.node("other").unwrap().title, "Other line");
    assert!(d.body("other").unwrap().contains("second, unrelated root"));
    assert_eq!(d.node("demo.client").unwrap().grain, Grain::Task);
    let ancestors: Vec<&str> = d
        .ancestors("demo.server.store")
        .iter()
        .map(|n| n.node_id.as_str())
        .collect();
    assert_eq!(ancestors, vec!["demo.server", "demo"]);
    assert_eq!(d.children("demo.server").len(), 2);
}

#[test]
fn a_created_child_is_recorded_and_seen_by_later_reads_with_its_parent_chain() {
    let rig = rig();
    let mut d = draft(&rig);
    d.create(
        "demo.server.cache",
        node("demo.server.cache", "demo.server"),
        "# Cache\n",
    )
    .expect("create inside the subtree");

    assert_eq!(
        d.node("demo.server.cache").unwrap().title,
        "New demo.server.cache"
    );
    assert_eq!(d.body("demo.server.cache"), Some("# Cache\n"));
    assert!(d.subtree().contains("demo.server.cache"));
    let kids: Vec<&str> = d
        .children("demo.server")
        .iter()
        .map(|n| n.node_id.as_str())
        .collect();
    assert!(kids.contains(&"demo.server.cache"));
    assert_eq!(kids.len(), 3);
    let ancestors: Vec<&str> = d
        .ancestors("demo.server.cache")
        .iter()
        .map(|n| n.node_id.as_str())
        .collect();
    assert_eq!(ancestors, vec!["demo.server", "demo"]);
    let mut siblings: Vec<&str> = d
        .siblings("demo.server.cache")
        .iter()
        .map(|n| n.node_id.as_str())
        .collect();
    siblings.sort();
    assert_eq!(siblings, vec!["demo.server.api", "demo.server.store"]);
    assert!(d.tree().node("demo.server.cache").is_some());
    assert_eq!(d.ops().len(), 1);
    assert!(matches!(&d.ops()[0], DraftOp::Create { node_id, body, .. }
        if node_id == "demo.server.cache" && body == "# Cache\n"));
}

#[test]
fn ops_are_kept_in_the_order_they_happened_and_ops_for_filters_by_node() {
    let rig = rig();
    let mut d = draft(&rig);
    d.create("demo.server.a", node("demo.server.a", "demo.server"), "a")
        .unwrap();
    d.edit(
        "demo.server.store",
        vec![set("title", YamlOut::str("Store v2"))],
    )
    .unwrap();
    d.create("demo.server.b", node("demo.server.b", "demo.server"), "b")
        .unwrap();
    d.edit("demo.server.a", vec![set("title", YamlOut::str("A v2"))])
        .unwrap();

    let order: Vec<(&str, bool)> = d
        .ops()
        .iter()
        .map(|op| (op.node_id(), matches!(op, DraftOp::Create { .. })))
        .collect();
    assert_eq!(
        order,
        vec![
            ("demo.server.a", true),
            ("demo.server.store", false),
            ("demo.server.b", true),
            ("demo.server.a", false),
        ]
    );
    let for_a = d.ops_for("demo.server.a");
    assert_eq!(for_a.len(), 2);
    assert!(matches!(for_a[0], DraftOp::Create { .. }));
    assert!(matches!(for_a[1], DraftOp::Edit { .. }));
    assert_eq!(d.ops_for("demo.server.store").len(), 1);
    assert!(d.ops_for("demo.server.api").is_empty());
}

#[test]
fn an_edit_is_seen_by_later_node_reads() {
    let rig = rig();
    let mut d = draft(&rig);
    d.edit(
        "demo.server.store",
        vec![set("title", YamlOut::str("Store v2"))],
    )
    .unwrap();
    assert_eq!(d.node("demo.server.store").unwrap().title, "Store v2");
    assert_eq!(
        d.tree().node("demo.server.store").unwrap().node.title,
        "Store v2"
    );
}

#[test]
fn an_edit_removing_a_key_is_seen_by_later_reads() {
    let rig = rig();
    let mut d = draft(&rig);
    d.edit(
        "demo.server.store",
        vec![set("after", YamlOut::strs(["demo.server.api"]))],
    )
    .unwrap();
    assert_eq!(
        d.node("demo.server.store").unwrap().after,
        ["demo.server.api"]
    );
    d.edit("demo.server.store", vec![KeyEdit::Remove("after".into())])
        .unwrap();
    assert!(d.node("demo.server.store").unwrap().after.is_empty());
    assert_eq!(d.ops().len(), 2);
}

#[test]
fn a_framer_mode_set_on_the_target_is_effective_for_a_created_child() {
    let rig = rig();
    let mut d = draft(&rig);
    d.create(
        "demo.server.cache",
        node("demo.server.cache", "demo.server"),
        "",
    )
    .unwrap();
    assert_eq!(
        d.tree().effective_framer_mode("demo.server.cache"),
        FramerMode::StopAndAsk
    );
    d.edit(
        "demo.server",
        vec![set("framer_mode", YamlOut::str("pick_and_record"))],
    )
    .unwrap();
    assert_eq!(
        d.tree().effective_framer_mode("demo.server.cache"),
        FramerMode::PickAndRecord
    );
    assert_eq!(
        d.tree().effective_framer_mode("demo.server"),
        FramerMode::PickAndRecord
    );
    // A node outside the target's subtree does not inherit it.
    assert_eq!(
        d.tree().effective_framer_mode("demo.client"),
        FramerMode::StopAndAsk
    );
}

#[test]
fn the_gate_sees_a_created_child_until_an_edit_gives_it_a_trivial_shape() {
    let rig = rig();
    let mut d = draft(&rig);
    d.create(
        "demo.server.cache",
        node_touching(
            "demo.server.cache",
            "demo.server",
            &[
                "src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs", "src/g.rs",
                "src/h.rs", "src/i.rs",
            ],
        ),
        "",
    )
    .unwrap();
    let before = gate::check(d.node("demo.server.cache").unwrap(), false);
    assert!(!before.passes, "nine files is not trivial");

    d.edit(
        "demo.server.cache",
        vec![set("approach", approach_touching("src/cache.rs"))],
    )
    .expect("a valid approach edit");
    let after = gate::check(d.node("demo.server.cache").unwrap(), false);
    assert!(
        after.passes,
        "{:?}",
        after.tests.iter().map(|t| &t.detail).collect::<Vec<_>>()
    );
}

#[test]
fn the_conflict_graph_sees_a_created_child_that_shares_a_file_with_a_sibling() {
    let rig = rig();
    let mut d = draft(&rig);
    assert_eq!(conflicts(d.tree(), "demo.server").unresolved, 0);

    d.create(
        "demo.server.cache",
        node_touching("demo.server.cache", "demo.server", &["src/store.rs"]),
        "",
    )
    .unwrap();
    let report = conflicts(d.tree(), "demo.server");
    assert!(report.unresolved >= 1);
    assert!(report.conflicts.iter().any(|c| {
        c.kind == ConflictKind::File
            && c.between.contains(&"demo.server.cache".to_string())
            && c.between.contains(&"demo.server.store".to_string())
    }));
}

// ---------------------------------------------------------------------------
// 3. Writes outside the subtree are refused
// ---------------------------------------------------------------------------

#[test]
fn an_edit_outside_the_subtree_is_refused_and_changes_nothing() {
    let rig = rig();
    let mut d = draft(&rig);
    for id in ["demo.client", "demo", "other"] {
        let err = d
            .edit(id, vec![set("title", YamlOut::str("Changed"))])
            .unwrap_err();
        assert_eq!(err, DraftError::OutsideSubtree(id.to_string()));
        assert_ne!(d.node(id).unwrap().title, "Changed");
    }
    assert!(d.ops().is_empty());
}

#[test]
fn a_create_under_a_node_outside_the_subtree_is_refused_and_changes_nothing() {
    let rig = rig();
    let mut d = draft(&rig);
    for parent in ["demo", "other", "demo.client"] {
        let id = format!("{parent}.extra");
        let err = d.create(&id, node(&id, parent), "").unwrap_err();
        assert!(matches!(err, DraftError::OutsideSubtree(_)), "{err:?}");
        assert!(d.node(&id).is_none());
        assert!(!d.subtree().contains(&id));
    }
    assert!(d.ops().is_empty());
    assert_eq!(d.children("demo.server").len(), 2);
}

#[test]
fn a_create_of_a_root_node_is_refused() {
    let rig = rig();
    let mut d = draft(&rig);
    let root = parse(
        "node_id: newroot\ntitle: R\ngrain: goal\nstatus: framing\nparent_id: null\ncreated: 2026-12-10\nupdated: 2026-12-10\n",
    )
    .unwrap();
    assert!(matches!(
        d.create("newroot", root, "").unwrap_err(),
        DraftError::OutsideSubtree(_)
    ));
    assert!(d.ops().is_empty());
}

// ---------------------------------------------------------------------------
// Edge cases
// ---------------------------------------------------------------------------

#[test]
fn an_edit_that_leaves_invalid_front_matter_is_refused_and_changes_nothing() {
    let rig = rig();
    let mut d = draft(&rig);
    let err = d
        .edit(
            "demo.server.store",
            vec![set("status", YamlOut::str("nonsense"))],
        )
        .unwrap_err();
    assert!(
        matches!(&err, DraftError::Invalid { id, detail }
            if id == "demo.server.store" && detail.contains("status")),
        "{err:?}"
    );
    assert_eq!(d.node("demo.server.store").unwrap().status, Status::Ready);
    assert!(d.ops().is_empty());
}

#[test]
fn creating_a_node_whose_id_already_exists_is_refused() {
    let rig = rig();
    let mut d = draft(&rig);
    let err = d
        .create(
            "demo.server.store",
            node("demo.server.store", "demo.server"),
            "dup",
        )
        .unwrap_err();
    assert_eq!(err, DraftError::AlreadyExists("demo.server.store".into()));
    assert_eq!(d.node("demo.server.store").unwrap().title, "Store");
    assert!(d.ops().is_empty());

    d.create(
        "demo.server.once",
        node("demo.server.once", "demo.server"),
        "",
    )
    .unwrap();
    assert!(matches!(
        d.create(
            "demo.server.once",
            node("demo.server.once", "demo.server"),
            ""
        )
        .unwrap_err(),
        DraftError::AlreadyExists(_)
    ));
    assert_eq!(d.ops().len(), 1);
}

#[test]
fn a_draft_on_an_unknown_target_is_refused() {
    let rig = rig();
    assert_eq!(
        Draft::from_view(&rig.view, "demo.nope").unwrap_err(),
        DraftError::UnknownTarget("demo.nope".into())
    );
}

// ---------------------------------------------------------------------------
// 4. Nothing touches disk
// ---------------------------------------------------------------------------

#[test]
fn building_and_editing_a_draft_touches_no_file() {
    let rig = rig();
    let before = snapshot_files(rig.root.path());
    let mut d = draft(&rig);
    d.create(
        "demo.server.cache",
        node("demo.server.cache", "demo.server"),
        "# Cache\n",
    )
    .unwrap();
    d.edit(
        "demo.server.store",
        vec![set("title", YamlOut::str("Store v2"))],
    )
    .unwrap();
    d.edit(
        "demo.server.cache",
        vec![set("title", YamlOut::str("Cache v2"))],
    )
    .unwrap();
    let _ = d.edit("demo.client", vec![set("title", YamlOut::str("x"))]);
    let after = snapshot_files(rig.root.path());
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>(),
        "no file created or removed"
    );
    for (path, (bytes, mtime)) in &before {
        let (b2, m2) = &after[path];
        assert_eq!(bytes, b2, "{} bytes changed", path.display());
        assert_eq!(mtime, m2, "{} mtime changed", path.display());
    }
}

// ---------------------------------------------------------------------------
// 5. Hashes and subtree membership
// ---------------------------------------------------------------------------

#[test]
fn the_draft_records_the_hash_of_every_subtree_file_as_the_view_saw_it() {
    let rig = rig();
    let d = draft(&rig);
    let ids: Vec<&str> = d.subtree_sha256().keys().map(String::as_str).collect();
    assert_eq!(
        ids,
        vec!["demo.server", "demo.server.api", "demo.server.store"]
    );
    for (id, hash) in d.subtree_sha256() {
        assert_eq!(Some(hash.as_str()), rig.view.sha256_of(id), "{id}");
    }
    assert!(!d.subtree_sha256().contains_key("demo.client"));
    assert!(!d.subtree_sha256().contains_key("demo"));
}

#[test]
fn a_draft_on_a_leaf_has_only_that_leaf_in_its_subtree() {
    let rig = rig();
    let d = Draft::from_view(&rig.view, "demo.client").unwrap();
    assert_eq!(
        d.subtree().iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["demo.client"]
    );
    assert!(d.ops().is_empty());
}

// ---------------------------------------------------------------------------
// 6 and 7. Source-level rules
// ---------------------------------------------------------------------------

#[test]
fn the_framer_module_carries_its_slice_markers_in_order_each_followed_by_a_blank_line() {
    let src = include_str!("../src/framer/mod.rs");
    let markers = [
        "// framer: escalation (L9b)",
        "// framer: proposal (L9c)",
        "// framer: loop (L9d)",
        "// framer: frame op (L9e)",
        "// framer: lineage hooks (L9f)",
        "// framer: runner and schemas (L10a)",
        "// framer: claude stepper (L10b)",
        "// framer: summarizer (L10c)",
    ];
    let mut from = 0;
    for m in markers {
        let at = src[from..]
            .find(m)
            .unwrap_or_else(|| panic!("marker `{m}` missing or out of order"))
            + from;
        let after = &src[at + m.len()..];
        // While the last marker is still empty it ends the file, and rustfmt
        // strips a trailing blank line, so it need only end its line.
        let ok = after.starts_with("\n\n") || after.trim().is_empty();
        assert!(ok, "marker `{m}` is not followed by a blank line");
        from = at + m.len();
    }
    for m in markers {
        assert_eq!(src.matches(m).count(), 1, "`{m}` appears once");
    }
}

#[test]
fn tokio_is_a_dev_dependency_only_and_test_support_is_a_feature() {
    let manifest = include_str!("../Cargo.toml");
    let dev = manifest
        .find("[dev-dependencies]")
        .expect("a dev-dependencies section");
    let mut seen = false;
    for (at, _) in manifest.match_indices("tokio") {
        seen = true;
        assert!(at > dev, "tokio appears before [dev-dependencies]");
    }
    assert!(seen, "tokio is a dev-dependency");
    let features = manifest.find("[features]").expect("a features section");
    assert!(manifest[features..].contains("test-support"));
}

#[test]
fn the_library_spawns_no_task_and_no_process() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    files_under(&src, &mut files);
    assert!(!files.is_empty());
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "rs"))
    {
        let text = fs::read_to_string(f).unwrap();
        for banned in ["tokio::spawn", "Command::new"] {
            assert!(!text.contains(banned), "{} contains {banned}", f.display());
        }
    }
}

// ---------------------------------------------------------------------------
// 8. New event types
// ---------------------------------------------------------------------------

#[test]
fn the_four_framer_event_types_append_and_read_back_named_by_their_variant() {
    let dir = tempfile::tempdir().unwrap();
    let store = EventStore::open(dir.path().to_path_buf());
    let at = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let cases = [
        (EventType::RunStarted, "RunStarted"),
        (EventType::RunEnded, "RunEnded"),
        (EventType::ConflictResolved, "ConflictResolved"),
        (EventType::AutoDecided, "AutoDecided"),
    ];
    for (i, (ty, name)) in cases.iter().enumerate() {
        let payload = json!({ "n": i });
        store.append("s1", *ty, payload, at).expect("append");
        assert_eq!(serde_json::to_value(ty).unwrap(), json!(name));
    }
    let events = store.read_session("s1").unwrap();
    assert_eq!(events.len(), 4);
    for (e, (ty, name)) in events.iter().zip(cases.iter()) {
        assert_eq!(e.event_type, *ty);
        assert_eq!(serde_json::to_value(e).unwrap()["event_type"], json!(name));
    }
    assert_eq!(events[2].payload, json!({ "n": 2 }));
    // The raw log line carries the variant name too.
    let raw = fs::read_to_string(dir.path().join("s1.jsonl")).unwrap();
    for (_, name) in cases {
        assert!(raw.contains(&format!("\"{name}\"")), "{name} in log");
    }
}
