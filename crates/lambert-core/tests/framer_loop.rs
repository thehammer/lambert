//! The framer loop (L9d), stated as tests.
//!
//! `run_frame` turns a target node into a tree whose leaves are tasks, calling
//! a `FrameStepper` for every judgment and writing nothing under the repository
//! root unless `apply_immediately` is set. The tests copy the `framer` fixture
//! (root `demo` with goal `demo.server` over tasks `demo.server.api` (done) and
//! `demo.server.store` (ready), task `demo.client`; nothing declares a framer
//! mode, so every node is `stop_and_ask`), script a `ScriptedStepper`, run the
//! loop and read the outcome from the outside: the result, the draft it
//! carries, the session's event log, the files on disk and the board.
//! Everything is synthetic.
//!
//! These tests use the `framer::fake` doubles: run them with
//! `--features test-support` (or `--all-features`).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::conflicts::conflicts;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::events::schema::{Event, EventType};
use lambert_core::framer::draft::{Draft, DraftOp, SharedDraft};
use lambert_core::framer::fake::{ScriptedStepper, Sleeper, StepKind};
use lambert_core::framer::proposal;
use lambert_core::framer::run::{self, run_frame, RunContext, RunHooks, RunResult};
use lambert_core::framer::{
    Answer, AnswerInput, ApproachCommit, ApproachDraft, Assessment, ChildDraft, FrameInput,
    FrameStepper, InterfacesDraft, NewNodeDraft, OptionDraft, Pick, PickInput, ResolutionDraft,
    ResolveInput, SemanticDraft, Step, StepError,
};
use lambert_core::gate;
use lambert_core::resolve::ResolveKind;
use lambert_core::runs::RunRecord;
use lambert_core::schema::{ConflictKind, Grain, Node, Stamp, Status};
use lambert_core::status::{FrameRunState, Reason};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

/// The engine's clock: 2026-12-23 15:30 UTC.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 15, 30, 0).unwrap()
}

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Arc<Engine>,
    sources: Arc<FakeSources>,
    session: String,
}

fn rig() -> Rig {
    rig_with(|_| {})
}

/// A rig on the `framer` fixture, changed by `prepare` before the engine opens.
fn rig_with(prepare: impl FnOnce(&Path)) -> Rig {
    let root = copy_fixture("framer");
    prepare(root.path());
    let state = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens"),
    );
    let sources = Arc::new(FakeSources::new());
    // The first read lets the engine's own status write-back settle.
    engine.read_view(&*sources).expect("a read view");
    let session = engine.events().start_session();
    Rig {
        root,
        _state: state,
        engine,
        sources,
        session,
    }
}

impl Rig {
    fn view(&self) -> View {
        self.engine.read_view(&*self.sources).expect("a read view")
    }

    fn node_file(&self, id: &str) -> PathBuf {
        self.root
            .path()
            .join(".claude/lambert/nodes/demo")
            .join(format!("{id}.md"))
    }

    fn snapshot(&self) -> Snap {
        // Settle the engine's own write-back before a before/after comparison.
        self.view();
        snapshot(self.root.path())
    }

    /// Session events, minus the host-owned run bookkeeping.
    fn events(&self) -> Vec<Event> {
        self.engine
            .events()
            .read_session(&self.session)
            .expect("the session has events")
            .into_iter()
            .filter(|e| !matches!(e.event_type, EventType::RunStarted | EventType::RunEnded))
            .collect()
    }
}

fn cx(rig: &Rig, stepper: Arc<dyn FrameStepper>, target: &str) -> RunContext {
    RunContext {
        engine: rig.engine.clone(),
        sources: rig.sources.clone(),
        stepper,
        hooks: Arc::new(run::NoHooks),
        settings: LambertSettings::default(),
        run_id: "run-1".into(),
        session_id: rig.session.clone(),
        target: target.into(),
        depth: None,
        apply_immediately: false,
        by: "tester".into(),
    }
}

/// A run context with the scripted stepper, every level framed.
fn cx_for(rig: &Rig, stepper: &Arc<ScriptedStepper>, target: &str) -> RunContext {
    cx(rig, stepper.clone(), target)
}

fn script(s: ScriptedStepper) -> Arc<ScriptedStepper> {
    Arc::new(s)
}

type Snap = BTreeMap<PathBuf, (Vec<u8>, SystemTime)>;

fn snapshot(root: &Path) -> Snap {
    fn walk(dir: &Path, out: &mut Snap) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(&path, out);
            } else {
                let mtime = fs::metadata(&path).unwrap().modified().unwrap();
                out.insert(path.clone(), (fs::read(&path).unwrap(), mtime));
            }
        }
    }
    let mut out = Snap::new();
    walk(root, &mut out);
    out
}

/// Files that differ (bytes or mtime) between two snapshots, were added or
/// were removed.
fn changed_paths(before: &Snap, after: &Snap) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    for (p, v) in before {
        if after.get(p) != Some(v) {
            out.insert(p.clone());
        }
    }
    out.extend(after.keys().filter(|p| !before.contains_key(*p)).cloned());
    out
}

fn stems(paths: &BTreeSet<PathBuf>) -> BTreeSet<String> {
    paths
        .iter()
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// Script builders
// ---------------------------------------------------------------------------

const DONE: &str = "The work is done.";

fn ok<T>(value: T) -> Result<Step<T>, StepError> {
    ok_cost(value, 0.01)
}

fn ok_cost<T>(value: T, cost_usd: f64) -> Result<Step<T>, StepError> {
    Ok(Step { value, cost_usd })
}

fn approach(touches: &[&str]) -> ApproachDraft {
    ApproachDraft {
        summary: "Do it in one pass.".into(),
        commits_to: vec!["one pass".into()],
        touches: touches.iter().map(|t| t.to_string()).collect(),
        interfaces: InterfacesDraft {
            creates: vec![],
            changes: Vec::new(),
            uses: Vec::new(),
        },
        estimated_lines: 40,
    }
}

fn task(touches: &[&str]) -> Assessment {
    Assessment::Task {
        approach: approach(touches),
        done_when: DONE.into(),
    }
}

/// One production file more than a task may touch.
fn too_many_files() -> Vec<String> {
    (0..=lambert_core::gate::MAX_PRODUCTION_FILES)
        .map(|i| format!("src/f{i}.rs"))
        .collect()
}

/// A task assessment that fails the gate.
fn too_big_task() -> Assessment {
    let files = too_many_files();
    task(&files.iter().map(String::as_str).collect::<Vec<_>>())
}

/// A task child that fails the gate.
fn oversized_child(suffix: &str) -> ChildDraft {
    let files = too_many_files();
    task_on(
        suffix,
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

fn decompose(children: Vec<ChildDraft>) -> Assessment {
    decompose_with(None, children, Vec::new())
}

fn decompose_with(
    approach: Option<ApproachDraft>,
    children: Vec<ChildDraft>,
    semantic_conflicts: Vec<SemanticDraft>,
) -> Assessment {
    Assessment::Decompose {
        approach,
        children,
        semantic_conflicts,
    }
}

/// A goal child: no approach yet, so it is framed in its own right.
fn goal_child(suffix: &str) -> ChildDraft {
    ChildDraft {
        suffix: suffix.into(),
        title: format!("Goal {suffix}"),
        grain: Grain::Goal,
        body: format!("Body of {suffix}."),
        approach: None,
        done_when: None,
        after: Vec::new(),
        keep: None,
        replaces: Vec::new(),
    }
}

/// A task child touching `src/<suffix>.rs` only.
fn task_child(suffix: &str) -> ChildDraft {
    task_on(suffix, &[&format!("src/{suffix}.rs")])
}

fn task_on(suffix: &str, files: &[&str]) -> ChildDraft {
    ChildDraft {
        grain: Grain::Task,
        approach: Some(approach(files)),
        done_when: Some(DONE.into()),
        title: format!("Task {suffix}"),
        ..goal_child(suffix)
    }
}

fn fork_of(labels: &[&str]) -> Assessment {
    Assessment::Fork {
        what: "Which engine fits?".into(),
        context: "Both engines meet the brief.".into(),
        options: labels
            .iter()
            .map(|l| OptionDraft {
                label: (*l).into(),
                summary: format!("Use {l}."),
            })
            .collect(),
    }
}

fn escalate() -> Result<Step<Answer>, StepError> {
    ok(Answer::Escalate {
        reason: "Not mine to decide.".into(),
    })
}

fn chose(label: &str) -> Result<Step<Answer>, StepError> {
    ok(Answer::Chose {
        label: label.into(),
        reason: "It fits the parent's approach.".into(),
    })
}

fn resolution(
    a: &str,
    b: &str,
    kind: ResolveKind,
    conflict: ConflictKind,
    first: Option<&str>,
) -> ResolutionDraft {
    ResolutionDraft {
        between: [a.into(), b.into()],
        kind,
        conflict: Some(conflict),
        first: first.map(Into::into),
        reason: None,
        new_node: None,
        commit: Vec::new(),
    }
}

/// `a` runs before `b`: resolves the file conflict by order.
fn reorder_file(a: &str, b: &str) -> ResolutionDraft {
    resolution(a, b, ResolveKind::Reorder, ConflictKind::File, Some(a))
}

/// Two task children touching one file, so one file conflict.
fn conflicting_pair() -> Vec<ChildDraft> {
    vec![
        task_on("a", &["src/shared.rs"]),
        task_on("b", &["src/shared.rs"]),
    ]
}

/// `n` independent pairs of tasks, each pair sharing one file.
fn pairs(n: usize) -> Vec<ChildDraft> {
    (0..n)
        .flat_map(|i| {
            let file = format!("src/pair{i}.rs");
            [
                task_on(&format!("p{i}a"), &[&file]),
                task_on(&format!("p{i}b"), &[&file]),
            ]
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Reading outcomes
// ---------------------------------------------------------------------------

fn draft_of(result: &RunResult) -> &Draft {
    result.draft.as_ref().expect("the run carries its draft")
}

fn node_in<'a>(result: &'a RunResult, id: &str) -> &'a Node {
    draft_of(result)
        .node(id)
        .unwrap_or_else(|| panic!("{id} is not in the draft"))
}

fn assert_state(result: &RunResult, expected: FrameRunState) {
    assert_eq!(
        result.state, expected,
        "the run ended {:?}, failure {:?}",
        result.state, result.failure
    );
}

fn assert_failed(result: &RunResult, failure: &str) {
    assert_eq!(result.state, FrameRunState::Failed, "the run did not fail");
    assert_eq!(result.failure.as_deref(), Some(failure));
}

fn frame_calls(stepper: &ScriptedStepper, id: &str) -> Vec<Value> {
    stepper
        .calls()
        .into_iter()
        .filter(|(kind, node, _)| *kind == StepKind::FrameNode && node == id)
        .map(|(_, _, input)| input)
        .collect()
}

fn calls_of(stepper: &ScriptedStepper, kind: StepKind) -> Vec<String> {
    stepper
        .calls()
        .into_iter()
        .filter(|(k, _, _)| *k == kind)
        .map(|(_, node, _)| node)
        .collect()
}

fn feedback_of(input: &Value) -> Vec<String> {
    input["feedback"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn ids_in(array: &Value) -> Vec<String> {
    array
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect()
}

fn types_of(events: &[Event]) -> Vec<EventType> {
    events.iter().map(|e| e.event_type).collect()
}

fn events_of_type(events: &[Event], t: EventType) -> Vec<&Event> {
    events.iter().filter(|e| e.event_type == t).collect()
}

fn payload_str<'a>(e: &'a Event, key: &str) -> &'a str {
    e.payload[key]
        .as_str()
        .unwrap_or_else(|| panic!("payload has no string {key}: {}", e.payload))
}

fn children_ids(result: &RunResult, id: &str) -> BTreeSet<String> {
    draft_of(result)
        .children(id)
        .iter()
        .map(|n| n.node_id.clone())
        .collect()
}

fn blocked_on_question(node: &Node) -> bool {
    node.blocked_on.iter().any(|b| b.starts_with("question:"))
}

/// Criterion 41: every task of the proposal passes the gate and no set of
/// siblings has an unresolved conflict.
fn assert_sound(draft: &Draft) {
    for id in draft.subtree() {
        let node = draft.node(id).expect("a subtree node");
        if node.status == Status::Abandoned {
            continue;
        }
        if node.grain == Grain::Task && !blocked_on_question(node) {
            let report = gate::check(node, false);
            assert!(report.passes, "{id} fails the gate: {:?}", report.tests);
        }
        if node.grain == Grain::Goal {
            let report = conflicts(draft.tree(), id);
            assert_eq!(report.unresolved, 0, "{id} has unresolved conflicts");
            for c in report
                .conflicts
                .iter()
                .filter(|c| c.kind == ConflictKind::Semantic)
            {
                for side in &c.between {
                    assert!(
                        draft.node(side).is_some_and(|n| n.approach.is_some()),
                        "{side} is on a semantic conflict without an approach"
                    );
                }
                assert!(c.resolution.is_some(), "{:?} has no resolution", c.between);
            }
        }
    }
}

/// With every level framed, each new leaf is a task, or sits at or under a
/// node blocked on a question.
fn assert_leaves_are_tasks(draft: &Draft) {
    for id in draft.subtree() {
        let node = draft.node(id).unwrap();
        let live_children = draft
            .children(id)
            .iter()
            .filter(|c| c.status != Status::Abandoned)
            .count();
        if node.grain == Grain::Goal && node.status != Status::Abandoned && live_children == 0 {
            let waiting = blocked_on_question(node)
                || draft
                    .ancestors(id)
                    .iter()
                    .any(|a| draft.subtree().contains(&a.node_id) && blocked_on_question(a));
            assert!(
                waiting,
                "{id} is a goal leaf that is not waiting on a question"
            );
        }
    }
}

/// A running record carrying what the subtree looked like before the run.
fn record_before(rig: &Rig, target: &str) -> RunRecord {
    let view = rig.view();
    let start = Draft::from_view(&view, target).expect("a draft on the target");
    let mut record = RunRecord::new("run-1", target, target, now(), "tester");
    record.subtree_sha256 = start.subtree_sha256().clone();
    record.subtree_ids = start.subtree().iter().cloned().collect();
    record
}

/// Build, store and apply the run's proposal; the view after it.
fn apply_proposal(rig: &Rig, mut record: RunRecord, result: &RunResult) -> View {
    let built = proposal::build(draft_of(result), &record, result.parts.clone());
    proposal::store(rig.engine.runs(), &mut record, &built, None).expect("store saves");
    let stored = rig
        .engine
        .runs()
        .load("run-1")
        .expect("load reads")
        .expect("the record was saved");
    proposal::apply(
        &rig.engine,
        &*rig.sources,
        rig.engine.runs(),
        &stored,
        "tester",
    )
    .unwrap_or_else(|e| panic!("the proposal applies: {e}"))
}

fn attention_has(view: &View, id: &str, reason: Reason) -> bool {
    view.attention()
        .get(id)
        .is_some_and(|reasons| reasons.contains(&reason))
}

// ---------------------------------------------------------------------------
// L9d-1. The queue: depth, inputs, cost and how a run ends
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_run_at_depth_one_frames_the_target_and_none_of_its_grandchildren() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), task_child("cache")])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")]))),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.depth = Some(1);

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(
        calls_of(&stepper, StepKind::FrameNode),
        vec!["demo.server"],
        "only the target is framed"
    );
    let first = &frame_calls(&stepper, "demo.server")[0];
    assert_eq!(first["depth_left"], json!(1));
    let web = node_in(&result, "demo.server.web");
    assert_eq!((web.grain, web.status), (Grain::Goal, Status::Framing));
    assert!(draft_of(&result).children("demo.server.web").is_empty());
}

#[tokio::test]
async fn a_run_at_depth_two_frames_grandchildren_but_not_great_grandchildren() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", ok(decompose(vec![goal_child("deep")])))
            .on_frame_node(
                "demo.server.web.deep",
                ok(decompose(vec![task_child("page")])),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.depth = Some(2);

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(
        frame_calls(&stepper, "demo.server")[0]["depth_left"],
        json!(2)
    );
    assert_eq!(
        frame_calls(&stepper, "demo.server.web")[0]["depth_left"],
        json!(1)
    );
    assert!(frame_calls(&stepper, "demo.server.web.deep").is_empty());
    assert!(draft_of(&result).node("demo.server.web.deep").is_some());
    assert!(draft_of(&result)
        .node("demo.server.web.deep.page")
        .is_none());
}

#[tokio::test]
async fn a_run_at_depth_all_frames_every_new_goal_down_to_tasks() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![goal_child("deep")])))
            .on_frame_node(
                "demo.server.web.deep",
                ok(decompose(vec![task_child("page")])),
            )
            .on_frame_node("demo.server.mobile", ok(decompose(vec![task_child("ui")]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let d = draft_of(&result);
    assert_eq!(
        d.node("demo.server.web.deep.page").unwrap().grain,
        Grain::Task
    );
    assert_eq!(d.node("demo.server.mobile.ui").unwrap().grain, Grain::Task);
    assert_eq!(
        frame_calls(&stepper, "demo.server")[0]["depth_left"],
        Value::Null,
        "depth all is no limit"
    );
    assert_leaves_are_tasks(d);
    assert_sound(d);
}

#[tokio::test]
async fn the_first_step_sees_the_node_its_ancestors_its_siblings_and_its_children() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![task_child("cache")]))),
    );

    run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let input = &frame_calls(&stepper, "demo.server")[0];
    assert_eq!(input["node"]["id"], json!("demo.server"));
    assert!(input["node"]["body"]
        .as_str()
        .unwrap()
        .contains("The server half."));
    assert_eq!(ids_in(&input["ancestors"]), vec!["demo"]);
    assert!(input["ancestors"][0]["body"]
        .as_str()
        .unwrap()
        .contains("Build the widget line"));
    assert_eq!(ids_in(&input["siblings"]), vec!["demo.client"]);
    let existing = input["existing_children"].as_array().unwrap();
    let keepable = |id: &str| {
        existing
            .iter()
            .find(|c| c["id"] == json!(id))
            .unwrap_or_else(|| panic!("{id} is not an existing child"))["keepable"]
            .clone()
    };
    assert_eq!(keepable("demo.server.api"), json!(true), "done is keepable");
    assert_eq!(
        keepable("demo.server.store"),
        json!(false),
        "ready is not keepable"
    );
    assert_eq!(input["may_fork"], json!(true));
    assert_eq!(input["max_production_files"], json!(8));
    assert_eq!(input["max_estimated_lines"], json!(200));
    assert_eq!(input["answers"], json!([]));
    assert_eq!(input["feedback"], json!([]));
    assert_eq!(input["history_summary"], Value::Null);
}

#[tokio::test]
async fn a_new_child_is_framed_with_its_ancestors_nearest_first_and_its_new_siblings() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")])))
            .on_frame_node("demo.server.mobile", ok(decompose(vec![task_child("ui")]))),
    );

    run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let input = &frame_calls(&stepper, "demo.server.web")[0];
    assert_eq!(ids_in(&input["ancestors"]), vec!["demo.server", "demo"]);
    let siblings = ids_in(&input["siblings"]);
    assert!(siblings.contains(&"demo.server.mobile".to_string()));
    assert!(siblings.contains(&"demo.server.api".to_string()));
    assert!(!siblings.contains(&"demo.server.web".to_string()));
}

#[tokio::test]
async fn the_run_cost_is_the_sum_of_every_steps_cost() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok_cost(decompose(vec![goal_child("web")]), 0.25),
            )
            .on_frame_node("demo.server.web", ok_cost(task(&["src/web.rs"]), 0.5)),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(result.cost_usd, 0.75);
    assert_eq!(result.parts.cost_usd, 0.75);
}

#[tokio::test]
async fn a_run_that_spends_exactly_its_budget_is_not_failed() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok_cost(decompose(vec![task_child("cache")]), 1.0),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
}

#[tokio::test]
async fn a_run_whose_cost_exceeds_the_budget_fails_and_writes_nothing_more() {
    let rig = rig();
    // Frame one level at a time so the second step is the one that overspends.
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok_cost(
                    decompose(vec![goal_child("web"), goal_child("mobile")]),
                    0.6,
                ),
            )
            .on_frame_node(
                "demo.server.web",
                ok_cost(decompose(vec![task_child("page")]), 0.6),
            )
            .on_frame_node(
                "demo.server.mobile",
                ok_cost(decompose(vec![task_child("ui")]), 0.6),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;
    c.settings.framer_parallel_steps = 1;
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
    assert_eq!(
        calls_of(&stepper, StepKind::FrameNode).len(),
        2,
        "no step starts after the budget is gone"
    );
    let view = rig.view();
    assert_eq!(
        view.tree().node("demo.server.store").unwrap().node.status,
        Status::Abandoned,
        "the first step's writes landed as it completed"
    );
    for id in ["demo.server.web.page", "demo.server.mobile.ui"] {
        assert!(
            view.tree().node(id).is_none(),
            "{id} comes from the step that overspent and is not written"
        );
    }
}

#[tokio::test]
async fn a_budget_failure_without_apply_immediately_leaves_the_repository_untouched() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok_cost(decompose(vec![task_child("cache")]), 2.0),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;
    let before = rig.snapshot();

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
    let after = snapshot(rig.root.path());
    assert_eq!(changed_paths(&before, &after), BTreeSet::new());
}

#[tokio::test]
async fn a_step_error_fails_the_run_naming_the_node_it_happened_on() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", Err(StepError::Timeout)),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_eq!(result.state, FrameRunState::Failed);
    let failure = result.failure.expect("a failed run says why");
    assert!(
        failure.starts_with("step_failed: demo.server.web:"),
        "{failure}"
    );
}

#[tokio::test]
async fn an_unscripted_step_fails_the_run_the_same_way() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new());

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_eq!(result.state, FrameRunState::Failed);
    assert!(result
        .failure
        .expect("a failed run says why")
        .starts_with("step_failed: demo.server:"));
}

#[tokio::test]
async fn a_run_on_an_unknown_node_fails_without_a_draft() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new());

    let result = run_frame(cx_for(&rig, &stepper, "demo.nope")).await;

    assert_eq!(result.state, FrameRunState::Failed);
    assert!(result
        .failure
        .expect("a failed run says why")
        .starts_with("unknown_target:"));
    assert!(result.draft.is_none());
    assert!(stepper.calls().is_empty());
}

#[tokio::test]
async fn a_run_with_apply_immediately_ends_applied() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![task_child("cache")]))),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    assert!(result.failure.is_none());
}

// ---------------------------------------------------------------------------
// L9d-2. A node assessed as a task
// ---------------------------------------------------------------------------

/// Decompose `demo.server` into goal `web` (keeping both existing children) and
/// frame `web` with `assessments`, in order.
fn web_framed_with(assessments: Vec<Assessment>) -> Arc<ScriptedStepper> {
    let keep_store = ChildDraft {
        keep: Some("demo.server.store".into()),
        ..goal_child("store")
    };
    let mut s = ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose_with(
            Some(approach(&["src/server.rs"])),
            vec![goal_child("web"), keep_store],
            Vec::new(),
        )),
    );
    for a in assessments {
        s = s.on_frame_node("demo.server.web", ok(a));
    }
    script(s)
}

#[tokio::test]
async fn a_goal_assessed_as_a_task_becomes_a_ready_task_with_its_approach_and_done_when() {
    let rig = rig();
    let stepper = web_framed_with(vec![task(&["src/web.rs"])]);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let web = node_in(&result, "demo.server.web");
    assert_eq!(web.grain, Grain::Task);
    assert_eq!(web.status, Status::Ready);
    assert_eq!(web.done_when.as_deref(), Some(DONE));
    let a = web.approach.as_ref().expect("an approach is committed");
    assert_eq!(a.touches, vec!["src/web.rs"]);
    assert_eq!(a.summary, "Do it in one pass.");
    match a.committed_at {
        Stamp::At(at) => assert_eq!(at.with_timezone(&Utc), now()),
        Stamp::Date(d) => panic!("committed_at is a date, not an instant: {d}"),
    }
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn a_committed_task_records_the_ancestors_and_siblings_it_read() {
    let rig = rig();
    let stepper = web_framed_with(vec![task(&["src/web.rs"])]);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let read: BTreeSet<String> = node_in(&result, "demo.server.web")
        .approach
        .as_ref()
        .unwrap()
        .constraints_read
        .iter()
        .cloned()
        .collect();
    // `demo.server` committed its approach in the same step; `demo` has none.
    let expected: BTreeSet<String> = ["demo.server", "demo.server.api", "demo.server.store"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(read, expected);
}

#[tokio::test]
async fn a_committed_task_appends_an_approach_committed_event() {
    let rig = rig();
    let stepper = web_framed_with(vec![task(&["src/web.rs"])]);

    run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let events = rig.events();
    let committed = events_of_type(&events, EventType::ApproachCommitted);
    let web = committed
        .iter()
        .find(|e| payload_str(e, "node_id") == "demo.server.web")
        .expect("web's approach was committed in the log");
    assert_eq!(payload_str(web, "summary"), "Do it in one pass.");
    assert_eq!(web.payload["commits_to"], json!(["one pass"]));
}

#[tokio::test]
async fn a_task_that_fails_the_gate_is_repaired_twice_then_asked_to_decompose() {
    let rig = rig();
    let stepper = web_framed_with(vec![
        too_big_task(),
        too_big_task(),
        too_big_task(),
        decompose(vec![task_child("one"), task_child("two")]),
    ]);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let calls = frame_calls(&stepper, "demo.server.web");
    assert_eq!(calls.len(), 4, "the first try, two repairs, the decompose");
    assert!(feedback_of(&calls[0]).is_empty());
    for repair in &calls[1..3] {
        let feedback = feedback_of(repair).join("\n").to_lowercase();
        assert!(
            feedback.contains("touches"),
            "the repair says what failed: {feedback}"
        );
        assert!(
            !feedback.contains("decompose this node"),
            "not yet asked to decompose: {feedback}"
        );
    }
    assert!(
        feedback_of(&calls[3])
            .iter()
            .any(|f| f.contains("decompose this node")),
        "{:?}",
        feedback_of(&calls[3])
    );
    let expected: BTreeSet<String> = ["demo.server.web.one", "demo.server.web.two"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(children_ids(&result, "demo.server.web"), expected);
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn a_task_that_passes_on_its_second_try_is_accepted_without_more_calls() {
    let rig = rig();
    let stepper = web_framed_with(vec![too_big_task(), task(&["src/web.rs"])]);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(frame_calls(&stepper, "demo.server.web").len(), 2);
    assert_eq!(node_in(&result, "demo.server.web").grain, Grain::Task);
}

#[tokio::test]
async fn a_task_that_still_fails_the_gate_after_the_decompose_request_fails_the_run() {
    let rig = rig();
    let stepper = web_framed_with(vec![
        too_big_task(),
        too_big_task(),
        too_big_task(),
        too_big_task(),
    ]);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_failed(&result, "gate_unsatisfied: demo.server.web");
    assert_eq!(frame_calls(&stepper, "demo.server.web").len(), 4);
}

#[tokio::test]
async fn reframing_an_existing_task_updates_it_in_place_with_no_lineage() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.client",
        ok(task(&["src/client.rs", "src/client_ui.rs"])),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.client")).await;

    assert_state(&result, FrameRunState::Proposed);
    let client = node_in(&result, "demo.client");
    assert_eq!(client.status, Status::Ready);
    assert_eq!(
        client.approach.as_ref().unwrap().touches,
        vec!["src/client.rs", "src/client_ui.rs"]
    );
    assert!(client.lineage.is_none(), "a reframed node is not created");
    let ops = draft_of(&result).ops_for("demo.client");
    assert!(!ops.is_empty());
    assert!(ops.iter().all(|op| matches!(op, DraftOp::Edit { .. })));
}

#[tokio::test]
async fn a_new_task_after_an_unfinished_sibling_is_blocked_and_an_existing_id_in_after_is_kept_as_it_is(
) {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![
            task_child("first"),
            ChildDraft {
                after: vec!["first".into()],
                ..task_child("second")
            },
            ChildDraft {
                after: vec!["demo.server.api".into()],
                ..task_child("third")
            },
        ])),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(node_in(&result, "demo.server.first").status, Status::Ready);
    let second = node_in(&result, "demo.server.second");
    assert_eq!(second.status, Status::Blocked);
    assert_eq!(second.after, vec!["demo.server.first"]);
    assert_eq!(
        node_in(&result, "demo.server.third").after,
        vec!["demo.server.api"],
        "an existing id in `after` is not prefixed"
    );
    assert_sound(draft_of(&result));
}

// ---------------------------------------------------------------------------
// L9d-3. Decomposing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_decompose_creates_children_with_suffix_ids_goals_framing_and_tasks_ready() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![
            goal_child("web"),
            ChildDraft {
                after: vec!["web".into()],
                ..goal_child("mobile")
            },
            task_child("cache"),
        ])),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.depth = Some(1);

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    let web = node_in(&result, "demo.server.web");
    assert_eq!((web.grain, web.status), (Grain::Goal, Status::Framing));
    assert_eq!(web.parent_id.as_deref(), Some("demo.server"));
    assert_eq!(web.title, "Goal web");
    assert_eq!(
        node_in(&result, "demo.server.mobile").after,
        vec!["demo.server.web"],
        "after suffixes become ids"
    );
    let cache = node_in(&result, "demo.server.cache");
    assert_eq!((cache.grain, cache.status), (Grain::Task, Status::Ready));
    assert_eq!(cache.done_when.as_deref(), Some(DONE));
}

#[tokio::test]
async fn a_decompose_appends_created_then_decomposed_then_approach_committed_events() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![goal_child("web"), task_child("cache")])),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.depth = Some(1);

    run_frame(c).await;

    let events = rig.events();
    assert_eq!(
        types_of(&events),
        vec![
            EventType::NodeCreated,
            EventType::NodeCreated,
            EventType::NodeDecomposed,
            EventType::ApproachCommitted,
        ]
    );
    let created: BTreeMap<&str, &Event> = events_of_type(&events, EventType::NodeCreated)
        .into_iter()
        .map(|e| (payload_str(e, "node_id"), e))
        .collect();
    let web = created["demo.server.web"];
    assert_eq!(payload_str(web, "parent_id"), "demo.server");
    assert_eq!(payload_str(web, "grain"), "goal");
    assert_eq!(payload_str(web, "title"), "Goal web");
    assert_eq!(payload_str(created["demo.server.cache"], "grain"), "task");
    let decomposed = &events[2];
    assert_eq!(payload_str(decomposed, "node_id"), "demo.server");
    let child_ids = decomposed.payload["child_ids"].as_array().unwrap();
    for id in ["demo.server.web", "demo.server.cache"] {
        assert!(child_ids.contains(&json!(id)), "{id} in {child_ids:?}");
    }
    assert_eq!(payload_str(&events[3], "node_id"), "demo.server.cache");
}

#[tokio::test]
async fn a_decompose_commits_the_goals_own_approach() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose_with(
            Some(approach(&["src/server.rs"])),
            vec![task_child("cache")],
            Vec::new(),
        )),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let goal = node_in(&result, "demo.server");
    assert_eq!(
        goal.approach.as_ref().unwrap().touches,
        vec!["src/server.rs"]
    );
    let events = rig.events();
    let committed: Vec<&str> = events_of_type(&events, EventType::ApproachCommitted)
        .into_iter()
        .map(|e| payload_str(e, "node_id"))
        .collect();
    assert!(committed.contains(&"demo.server"));
    assert!(committed.contains(&"demo.server.cache"));
}

#[tokio::test]
async fn a_decompose_keeps_a_done_child_and_replaces_an_unnamed_ready_one_with_its_superseder() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![task_child("cache")]))),
    );
    let before = Draft::from_view(&rig.view(), "demo.server").unwrap();

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let d = draft_of(&result);
    assert_eq!(d.node("demo.server.api"), before.node("demo.server.api"));
    assert!(d.ops_for("demo.server.api").is_empty());
    let store = node_in(&result, "demo.server.store");
    assert_eq!(store.status, Status::Abandoned);
    assert_eq!(
        store.superseded_by.as_deref(),
        Some("demo.server"),
        "with no `replaces`, the framed node supersedes it"
    );
    assert_eq!(result.parts.replaced, vec!["demo.server.store"]);
    // A superseded child no longer counts as a live sibling.
    assert_sound(d);
}

#[tokio::test]
async fn a_child_that_names_what_it_replaces_becomes_its_superseder() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![ChildDraft {
            replaces: vec!["demo.server.store".into()],
            ..task_child("cache")
        }])),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let store = node_in(&result, "demo.server.store");
    assert_eq!(store.status, Status::Abandoned);
    assert_eq!(store.superseded_by.as_deref(), Some("demo.server.cache"));
    assert_eq!(result.parts.replaced, vec!["demo.server.store"]);
}

#[tokio::test]
async fn a_child_that_keeps_an_existing_one_leaves_it_as_it_is() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![
            ChildDraft {
                keep: Some("demo.server.store".into()),
                ..goal_child("store")
            },
            task_child("cache"),
        ])),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let store = node_in(&result, "demo.server.store");
    assert_eq!((store.grain, store.status), (Grain::Task, Status::Ready));
    assert!(draft_of(&result).ops_for("demo.server.store").is_empty());
    assert!(result.parts.replaced.is_empty());
}

#[tokio::test]
async fn task_children_that_fail_the_gate_send_feedback_to_the_parents_step() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![oversized_child("big")])))
            .on_frame_node("demo.server", ok(decompose(vec![task_child("small")]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let calls = frame_calls(&stepper, "demo.server");
    assert_eq!(calls.len(), 2);
    assert!(feedback_of(&calls[0]).is_empty());
    assert!(
        feedback_of(&calls[1])
            .join("\n")
            .to_lowercase()
            .contains("touches"),
        "the parent hears what failed: {:?}",
        feedback_of(&calls[1])
    );
    assert!(frame_calls(&stepper, "demo.server.big").is_empty());
    let d = draft_of(&result);
    assert!(d.node("demo.server.big").is_none());
    assert!(d.node("demo.server.small").is_some());
    let created: Vec<String> = events_of_type(&rig.events(), EventType::NodeCreated)
        .into_iter()
        .map(|e| payload_str(e, "node_id").to_string())
        .collect();
    assert_eq!(created, vec!["demo.server.small"]);
}

#[tokio::test]
async fn task_children_that_never_pass_the_gate_fail_the_run() {
    let rig = rig();
    let big = || ok(decompose(vec![oversized_child("big")]));
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", big())
            .on_frame_node("demo.server", big())
            .on_frame_node("demo.server", big())
            .on_frame_node("demo.server", big()),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_eq!(result.state, FrameRunState::Failed);
    assert!(
        result
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("gate_unsatisfied: demo.server")),
        "{:?}",
        result.failure
    );
    assert_eq!(frame_calls(&stepper, "demo.server").len(), 4);
}

// ---------------------------------------------------------------------------
// L9d-4. Conflicts among the children
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_file_conflict_between_new_children_is_resolved_by_the_steppers_reorder() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve(
                "demo.server",
                ok(vec![reorder_file("demo.server.a", "demo.server.b")]),
            ),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(calls_of(&stepper, StepKind::Resolve), vec!["demo.server"]);
    let b = node_in(&result, "demo.server.b");
    assert_eq!(b.after, vec!["demo.server.a"]);
    assert_eq!(b.status, Status::Blocked, "b waits for a");
    assert_eq!(node_in(&result, "demo.server.a").status, Status::Ready);
    assert_sound(draft_of(&result));
    assert!(result.parts.conflicts.iter().any(|c| c.between
        == ["demo.server.a".to_string(), "demo.server.b".to_string()]
        && c.kind == ConflictKind::File));

    let events = rig.events();
    let detected = events_of_type(&events, EventType::ConflictDetected);
    assert_eq!(detected.len(), 1);
    assert_eq!(payload_str(detected[0], "kind"), "file");
    let nodes: BTreeSet<&str> = ["node_a", "node_b"]
        .into_iter()
        .map(|k| payload_str(detected[0], k))
        .collect();
    assert_eq!(nodes, BTreeSet::from(["demo.server.a", "demo.server.b"]));
    let resolved = events_of_type(&events, EventType::ConflictResolved);
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].payload["between"],
        json!(["demo.server.a", "demo.server.b"])
    );
    assert_eq!(payload_str(resolved[0], "kind"), "reorder");
    assert_eq!(payload_str(resolved[0], "conflict"), "file");
}

#[tokio::test]
async fn a_file_conflict_can_be_accepted_with_a_reason() {
    let rig = rig();
    let accept = ResolutionDraft {
        reason: Some("Both only append to the file.".into()),
        ..resolution(
            "demo.server.a",
            "demo.server.b",
            ResolveKind::Accept,
            ConflictKind::File,
            None,
        )
    };
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve("demo.server", ok(vec![accept])),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_sound(draft_of(&result));
    assert!(!node_in(&result, "demo.server.a").resolution.is_empty());
}

#[tokio::test]
async fn a_conflict_already_resolved_by_the_childrens_after_order_needs_no_resolve_call() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![
            task_on("a", &["src/shared.rs"]),
            ChildDraft {
                after: vec!["a".into()],
                ..task_on("b", &["src/shared.rs"])
            },
        ])),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert!(calls_of(&stepper, StepKind::Resolve).is_empty());
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn conflicts_that_take_three_resolve_rounds_are_resolved() {
    let rig = rig();
    let mut s = ScriptedStepper::new().on_frame_node("demo.server", ok(decompose(pairs(3))));
    // One pair per round.
    for i in 0..3 {
        s = s.on_resolve(
            "demo.server",
            ok(vec![reorder_file(
                &format!("demo.server.p{i}a"),
                &format!("demo.server.p{i}b"),
            )]),
        );
    }
    let stepper = script(s);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(calls_of(&stepper, StepKind::Resolve).len(), 3);
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn conflicts_still_unresolved_after_three_rounds_fail_the_run_and_nothing_is_framed_below() {
    let rig = rig();
    let mut children = pairs(4);
    children.push(goal_child("web"));
    let mut s = ScriptedStepper::new()
        .on_frame_node("demo.server", ok(decompose(children)))
        .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")])));
    // A fourth round is scripted; it must never be asked for.
    for i in 0..4 {
        s = s.on_resolve(
            "demo.server",
            ok(vec![reorder_file(
                &format!("demo.server.p{i}a"),
                &format!("demo.server.p{i}b"),
            )]),
        );
    }
    let stepper = script(s);

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_failed(&result, "unresolved_conflicts: demo.server");
    assert_eq!(calls_of(&stepper, StepKind::Resolve).len(), 3);
    assert!(
        frame_calls(&stepper, "demo.server.web").is_empty(),
        "the framer never frames below an unresolved level"
    );
}

#[tokio::test]
async fn a_semantic_conflict_is_recorded_on_both_sides_and_resolved_by_the_steppers_order() {
    let rig = rig();
    let semantic = SemanticDraft {
        a: "demo.server.a".into(),
        b: "demo.server.b".into(),
        detail: "Both assume they own the cache lifetime.".into(),
    };
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose_with(
                    None,
                    vec![task_child("a"), task_child("b")],
                    vec![semantic],
                )),
            )
            .on_resolve(
                "demo.server",
                ok(vec![resolution(
                    "demo.server.a",
                    "demo.server.b",
                    ResolveKind::Reorder,
                    ConflictKind::Semantic,
                    Some("demo.server.a"),
                )]),
            ),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert!(node_in(&result, "demo.server.a")
        .conflicts_with
        .contains(&"demo.server.b".to_string()));
    assert!(node_in(&result, "demo.server.b")
        .conflicts_with
        .contains(&"demo.server.a".to_string()));
    assert_eq!(calls_of(&stepper, StepKind::Resolve).len(), 1);
    assert_sound(draft_of(&result));
    let events = rig.events();
    let detected = events_of_type(&events, EventType::ConflictDetected);
    assert_eq!(detected.len(), 1);
    assert_eq!(payload_str(detected[0], "kind"), "semantic");
    let resolved = events_of_type(&events, EventType::ConflictResolved);
    assert_eq!(payload_str(resolved[0], "conflict"), "semantic");
}

#[tokio::test]
async fn a_decompose_with_a_conflict_logs_its_events_in_order_and_commits_before_resolving() {
    let rig = rig();
    let semantic = SemanticDraft {
        a: "demo.server.alpha".into(),
        b: "demo.server.beta".into(),
        detail: "Both assume they own the schema.".into(),
    };
    let commit = |id: &str| ApproachCommit {
        node_id: id.into(),
        approach: approach(&[&format!("src/{id}.rs")]),
    };
    let resolve = ResolutionDraft {
        commit: vec![commit("demo.server.alpha"), commit("demo.server.beta")],
        ..resolution(
            "demo.server.alpha",
            "demo.server.beta",
            ResolveKind::Reorder,
            ConflictKind::Semantic,
            Some("demo.server.alpha"),
        )
    };
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose_with(
                    Some(approach(&["src/server.rs"])),
                    vec![goal_child("alpha"), goal_child("beta")],
                    vec![semantic],
                )),
            )
            .on_resolve("demo.server", ok(vec![resolve])),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.depth = Some(1);

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(
        types_of(&rig.events()),
        vec![
            EventType::NodeCreated,
            EventType::NodeCreated,
            EventType::NodeDecomposed,
            EventType::ApproachCommitted,
            EventType::ConflictDetected,
            EventType::ApproachCommitted,
            EventType::ApproachCommitted,
            EventType::ConflictResolved,
        ]
    );
    let alpha = node_in(&result, "demo.server.alpha");
    let beta = node_in(&result, "demo.server.beta");
    assert!(alpha.approach.is_some() && beta.approach.is_some());
    assert_eq!(beta.after, vec!["demo.server.alpha"]);
    assert_sound(draft_of(&result));
}

// ---------------------------------------------------------------------------
// L9d-5. Forks: picked, answered, surfaced
// ---------------------------------------------------------------------------

/// A surfaced fork on `web`, with a sibling `mobile` that frames normally.
fn surfaced_fork_script() -> Arc<ScriptedStepper> {
    script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node("demo.server.web", ok(fork_of(&["a", "b"])))
            .on_frame_node("demo.server.mobile", ok(decompose(vec![task_child("ui")])))
            .on_answer("demo.server", escalate())
            .on_answer("demo", escalate()),
    )
}

#[tokio::test]
async fn a_fork_no_ancestor_answers_blocks_the_node_and_the_run_needs_the_operator() {
    let rig = rig();
    let stepper = surfaced_fork_script();

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::NeedsOperator);
    let web = node_in(&result, "demo.server.web");
    assert_eq!(web.status, Status::Blocked);
    assert_eq!(web.blocked_on, vec!["question:q1"]);
    assert_eq!(result.parts.questions.len(), 1);
    assert_eq!(result.parts.questions[0].question_id, "q1");
    assert_eq!(
        calls_of(&stepper, StepKind::Answer),
        vec!["demo.server", "demo"],
        "every ancestor is asked, nearest first"
    );
    assert_eq!(frame_calls(&stepper, "demo.server.web").len(), 1);
    assert!(draft_of(&result).children("demo.server.web").is_empty());
    assert!(
        draft_of(&result).node("demo.server.mobile.ui").is_some(),
        "sibling subtrees are still framed in the same run"
    );
    assert_leaves_are_tasks(draft_of(&result));
}

#[tokio::test]
async fn a_surfaced_question_shows_the_root_blocked_on_the_operator_once_applied() {
    let rig = rig();
    let stepper = surfaced_fork_script();
    let record = record_before(&rig, "demo.server");

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;
    let view = apply_proposal(&rig, record, &result);

    assert!(attention_has(&view, "demo", Reason::BlockedOnOperator));
    assert!(attention_has(
        &view,
        "demo.server.web",
        Reason::BlockedOnOperator
    ));
}

#[tokio::test]
async fn two_questions_in_one_run_have_distinct_ids() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node("demo.server.web", ok(fork_of(&["a", "b"])))
            .on_frame_node("demo.server.mobile", ok(fork_of(&["x", "y"])))
            .on_answer("demo.server", escalate())
            .on_answer("demo.server", escalate())
            .on_answer("demo", escalate())
            .on_answer("demo", escalate()),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::NeedsOperator);
    let mut ids: Vec<&str> = result
        .parts
        .questions
        .iter()
        .map(|q| q.question_id.as_str())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["q1", "q2"]);
    let web = node_in(&result, "demo.server.web");
    let mobile = node_in(&result, "demo.server.mobile");
    assert_eq!(web.blocked_on.len(), 1);
    assert_eq!(mobile.blocked_on.len(), 1);
    assert_ne!(web.blocked_on, mobile.blocked_on);
}

#[tokio::test]
async fn a_fork_an_ancestor_answers_resumes_the_node_in_the_same_run() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", ok(fork_of(&["a", "b"])))
            .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")])))
            .on_answer("demo.server", chose("a")),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert!(result.parts.questions.is_empty());
    let web = node_in(&result, "demo.server.web");
    assert!(web.blocked_on.is_empty());
    assert_ne!(web.status, Status::Blocked);
    assert!(draft_of(&result).node("demo.server.web.page").is_some());
    let calls = frame_calls(&stepper, "demo.server.web");
    assert_eq!(calls.len(), 2);
    let answers = calls[1]["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 1);
    assert!(
        answers[0]["answer"].as_str().unwrap().starts_with('a'),
        "the answer names the label: {}",
        answers[0]["answer"]
    );
    let events = rig.events();
    assert_eq!(events_of_type(&events, EventType::QuestionRaised).len(), 1);
    assert_eq!(
        events_of_type(&events, EventType::QuestionAnswered).len(),
        1
    );
}

fn with_framer_mode(mode: &'static str) -> impl FnOnce(&Path) {
    move |root| {
        let path = root.join(".claude/lambert/nodes/demo/demo.server.md");
        let text = fs::read_to_string(&path).unwrap();
        let edited = text.replacen(
            "parent_id: demo\n",
            &format!("parent_id: demo\nframer_mode: {mode}\n"),
            1,
        );
        assert_ne!(text, edited, "the fixture edit must change the file");
        fs::write(path, edited).unwrap();
    }
}

fn pick_script() -> Arc<ScriptedStepper> {
    script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(fork_of(&["sqlite", "files"])))
            .on_frame_node(
                "demo.server",
                ok(decompose_with(
                    Some(approach(&["src/server.rs"])),
                    vec![task_child("cache")],
                    Vec::new(),
                )),
            )
            .on_pick(
                "demo.server",
                ok(Pick {
                    chose: "sqlite".into(),
                    rejected: vec!["files".into()],
                    reason: "One file, no server.".into(),
                }),
            ),
    )
}

#[tokio::test]
async fn a_fork_under_pick_and_record_is_picked_noted_and_the_node_is_framed_with_the_pick() {
    let rig = rig_with(with_framer_mode("pick_and_record"));
    let stepper = pick_script();

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert!(result.parts.questions.is_empty());
    assert_eq!(result.parts.picks.len(), 1);
    let note = &result.parts.picks[0];
    assert_eq!(note.node_id, "demo.server");
    assert_eq!(note.chose, "sqlite");
    assert_eq!(note.rejected, vec!["files"]);
    assert_eq!(note.reason, "One file, no server.");
    assert!(calls_of(&stepper, StepKind::Answer).is_empty());

    let calls = frame_calls(&stepper, "demo.server");
    assert_eq!(calls.len(), 2, "re-run with the pick");
    let answers = calls[1]["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 1);
    assert!(
        answers[0]["answer"].as_str().unwrap().starts_with("sqlite"),
        "the answer names the pick: {}",
        answers[0]["answer"]
    );

    let server = node_in(&result, "demo.server");
    let a = server.approach.as_ref().expect("the final approach");
    assert_eq!(a.touches, vec!["src/server.rs"]);
    assert_eq!(a.pick_reason.len(), 1, "the final approach keeps the pick");
    assert_eq!(a.pick_reason[0].chose, "sqlite");
    assert_eq!(
        events_of_type(&rig.events(), EventType::AutoDecided).len(),
        1
    );
}

#[tokio::test]
async fn a_pick_shows_on_the_board_as_auto_decided_on_the_node_and_its_root_once_applied() {
    let rig = rig_with(with_framer_mode("pick_and_record"));
    let stepper = pick_script();
    let record = record_before(&rig, "demo.server");
    assert!(!attention_has(&rig.view(), "demo", Reason::AutoDecided));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;
    let view = apply_proposal(&rig, record, &result);

    assert!(attention_has(&view, "demo.server", Reason::AutoDecided));
    assert!(attention_has(&view, "demo", Reason::AutoDecided));
}

// ---------------------------------------------------------------------------
// L9d-6. What is written, and when
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_default_run_writes_nothing_under_the_repository_root() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose_with(
                    Some(approach(&["src/server.rs"])),
                    vec![goal_child("web"), task_child("cache")],
                    Vec::new(),
                )),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")]))),
    );
    let before = rig.snapshot();

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert!(!draft_of(&result).ops().is_empty(), "the run did frame");
    let after = snapshot(rig.root.path());
    assert_eq!(
        changed_paths(&before, &after),
        BTreeSet::new(),
        "no file's bytes or mtime changed and none was added"
    );
}

#[tokio::test]
async fn an_apply_immediately_run_writes_each_node_as_it_completes_by_the_framer() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), task_child("cache")])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![task_child("page")]))),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    let view = rig.view();
    for (id, grain) in [
        ("demo.server.web", Grain::Goal),
        ("demo.server.cache", Grain::Task),
        ("demo.server.web.page", Grain::Task),
    ] {
        let on_disk = view
            .tree()
            .node(id)
            .unwrap_or_else(|| panic!("{id} was not written"));
        assert_eq!(on_disk.node.grain, grain);
        assert!(rig.node_file(id).exists());
        let by: Vec<String> = rig
            .engine
            .history()
            .recent(id, 20)
            .unwrap()
            .into_iter()
            .map(|e| e.by)
            .collect();
        assert!(
            by.iter().any(|b| b == "framer"),
            "{id} has no history line by framer: {by:?}"
        );
    }
    let store = view.tree().node("demo.server.store").unwrap();
    assert_eq!(store.node.status, Status::Abandoned);
}

/// Rewrites a file on the first step of `node_id`, as a person editing by hand.
struct HandEdit {
    node_id: &'static str,
    path: PathBuf,
    done: AtomicBool,
}

#[async_trait]
impl RunHooks for HandEdit {
    async fn at_start(&self, _cx: &RunContext, _draft: &SharedDraft) -> u32 {
        0
    }

    async fn before_step(&self, _cx: &RunContext, node_id: &str) -> Option<String> {
        if node_id == self.node_id && !self.done.swap(true, Ordering::SeqCst) {
            let text = fs::read_to_string(&self.path).unwrap();
            let edited = text.replacen("title: Store\n", "title: Store by hand\n", 1);
            assert_ne!(text, edited, "the hand edit must change the file");
            fs::write(&self.path, edited).unwrap();
        }
        None
    }
}

#[tokio::test]
async fn a_file_edited_behind_the_runs_back_fails_the_run_with_a_write_conflict() {
    let rig = rig();
    let store_path = rig.node_file("demo.server.store");
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![task_child("cache")]))),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;
    c.hooks = Arc::new(HandEdit {
        node_id: "demo.server",
        path: store_path.clone(),
        done: AtomicBool::new(false),
    });

    let result = run_frame(c).await;

    assert_eq!(result.state, FrameRunState::Failed);
    let failure = result.failure.expect("a failed run says why");
    assert!(failure.starts_with("write_conflict: "), "{failure}");
    assert!(failure.contains("demo.server.store.md"), "{failure}");
    let store = fs::read_to_string(&store_path).unwrap();
    assert!(
        store.contains("title: Store by hand"),
        "the hand edit stays"
    );
    assert!(
        store.contains("status: ready"),
        "the conflicting node's own write did not land"
    );
}

// ---------------------------------------------------------------------------
// L9d-7. Reframing a goal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reframing_a_goal_changes_nothing_outside_its_subtree() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose_with(
            Some(approach(&["src/server.rs"])),
            vec![ChildDraft {
                replaces: vec!["demo.server.store".into()],
                ..task_child("cache")
            }],
            Vec::new(),
        )),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;
    let before = rig.snapshot();

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    let after = snapshot(rig.root.path());
    let changed = stems(&changed_paths(&before, &after));
    let allowed: BTreeSet<String> = ["demo.server", "demo.server.store", "demo.server.cache"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(
        changed.is_subset(&allowed),
        "files outside the subtree changed: {changed:?}"
    );
    assert!(changed.contains("demo.server.store"));
    assert!(changed.contains("demo.server.cache"));
    for untouched in ["demo.server.api", "demo.client", "demo", "other"] {
        assert!(!changed.contains(untouched), "{untouched} changed");
    }
}

#[tokio::test]
async fn reframing_a_goal_leaves_the_done_child_and_abandons_the_replaced_one_on_disk() {
    let rig = rig();
    let stepper = script(ScriptedStepper::new().on_frame_node(
        "demo.server",
        ok(decompose(vec![ChildDraft {
            replaces: vec!["demo.server.store".into()],
            ..task_child("cache")
        }])),
    ));
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;
    let api_before = fs::read(rig.node_file("demo.server.api")).unwrap();

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    assert_eq!(
        fs::read(rig.node_file("demo.server.api")).unwrap(),
        api_before
    );
    let view = rig.view();
    let api = &view.tree().node("demo.server.api").unwrap().node;
    assert_eq!(api.status, Status::Done);
    let store = &view.tree().node("demo.server.store").unwrap().node;
    assert_eq!(store.status, Status::Abandoned);
    assert_eq!(store.superseded_by.as_deref(), Some("demo.server.cache"));
}

// ---------------------------------------------------------------------------
// L9d-8. Concurrency
// ---------------------------------------------------------------------------

/// A stepper that counts the steps in flight and logs when each starts and
/// ends, over a scripted stepper.
struct Counting {
    inner: Arc<ScriptedStepper>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    log: Mutex<Vec<String>>,
}

impl Counting {
    fn new(inner: Arc<ScriptedStepper>) -> Arc<Counting> {
        Arc::new(Counting {
            inner,
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
        })
    }

    async fn track<T>(&self, label: String, work: impl Future<Output = T>) -> T {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        self.log.lock().unwrap().push(format!("start {label}"));
        let out = work.await;
        self.log.lock().unwrap().push(format!("end {label}"));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        out
    }

    fn max(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    fn position(&self, entry: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .position(|e| e == entry)
            .unwrap_or_else(|| panic!("{entry} is not in the log"))
    }
}

#[async_trait]
impl FrameStepper for Counting {
    async fn frame_node(&self, input: FrameInput) -> Result<Step<Assessment>, StepError> {
        let label = format!("frame:{}", input.node.id);
        self.track(label, self.inner.frame_node(input)).await
    }

    async fn resolve(&self, input: ResolveInput) -> Result<Step<Vec<ResolutionDraft>>, StepError> {
        let label = format!("resolve:{}", input.parent.id);
        self.track(label, self.inner.resolve(input)).await
    }

    async fn answer(&self, input: AnswerInput) -> Result<Step<Answer>, StepError> {
        let label = format!("answer:{}", input.at.id);
        self.track(label, self.inner.answer(input)).await
    }

    async fn pick(&self, input: PickInput) -> Result<Step<Pick>, StepError> {
        let label = format!("pick:{}", input.node.id);
        self.track(label, self.inner.pick(input)).await
    }
}

const STEP: Duration = Duration::from_secs(10);

/// `demo.server` over three goals, each over one goal over one task: seven
/// steps, three independent chains of two.
fn wide_stepper() -> Arc<ScriptedStepper> {
    wide_stepper_costing(0.01)
}

/// [`wide_stepper`] with every step costing `cost`.
fn wide_stepper_costing(cost: f64) -> Arc<ScriptedStepper> {
    let ok = |a: Assessment| ok_cost(a, cost);
    let sleeper: Sleeper = Arc::new(|d| Box::pin(tokio::time::sleep(d)));
    let mut s = ScriptedStepper::new()
        .with_delay(STEP, sleeper)
        .on_frame_node(
            "demo.server",
            ok(decompose(vec![
                goal_child("g1"),
                goal_child("g2"),
                goal_child("g3"),
            ])),
        );
    for g in ["g1", "g2", "g3"] {
        s = s
            .on_frame_node(
                &format!("demo.server.{g}"),
                ok(decompose(vec![goal_child("sub")])),
            )
            .on_frame_node(
                &format!("demo.server.{g}.sub"),
                ok(decompose(vec![task_on("t", &[&format!("src/{g}.rs")])])),
            );
    }
    script(s)
}

#[tokio::test(start_paused = true)]
async fn three_parallel_steps_run_three_sibling_subtrees_at_once_and_never_more() {
    let rig = rig();
    let counting = Counting::new(wide_stepper());
    let mut c = cx(&rig, counting.clone(), "demo.server");
    c.settings.framer_parallel_steps = 3;
    let started = tokio::time::Instant::now();

    let result = run_frame(c).await;

    let elapsed = started.elapsed();
    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(counting.max(), 3, "three steps in flight, never more");
    let sequential = STEP * 7;
    assert!(
        elapsed < sequential / 2,
        "took {elapsed:?}; one at a time would take {sequential:?}"
    );
    let last_start = ["g1", "g2", "g3"]
        .iter()
        .map(|g| counting.position(&format!("start frame:demo.server.{g}")))
        .max()
        .unwrap();
    let first_end = ["g1", "g2", "g3"]
        .iter()
        .map(|g| counting.position(&format!("end frame:demo.server.{g}")))
        .min()
        .unwrap();
    assert!(
        last_start < first_end,
        "all three subtrees started before any finished"
    );
    assert_leaves_are_tasks(draft_of(&result));
}

#[tokio::test(start_paused = true)]
async fn one_parallel_step_never_runs_two_steps_at_once() {
    let rig = rig();
    let counting = Counting::new(wide_stepper());
    let mut c = cx(&rig, counting.clone(), "demo.server");
    c.settings.framer_parallel_steps = 1;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(counting.max(), 1);
    assert!(draft_of(&result).node("demo.server.g3.sub.t").is_some());
}

// ---------------------------------------------------------------------------
// L9d-9. Lineage hooks
// ---------------------------------------------------------------------------

/// Hooks with a fixed epoch and fixed per-node summaries.
struct TestHooks {
    epoch: u32,
    summaries: BTreeMap<String, String>,
}

#[async_trait]
impl RunHooks for TestHooks {
    async fn at_start(&self, _cx: &RunContext, _draft: &SharedDraft) -> u32 {
        self.epoch
    }

    async fn before_step(&self, _cx: &RunContext, node_id: &str) -> Option<String> {
        self.summaries.get(node_id).cloned()
    }
}

fn nested_script() -> Arc<ScriptedStepper> {
    script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![goal_child("deep")])))
            .on_frame_node(
                "demo.server.web.deep",
                ok(decompose(vec![task_child("page")])),
            )
            .on_frame_node("demo.server.mobile", ok(decompose(vec![task_child("ui")]))),
    )
}

const CREATED: [&str; 5] = [
    "demo.server.web",
    "demo.server.mobile",
    "demo.server.web.deep",
    "demo.server.web.deep.page",
    "demo.server.mobile.ui",
];

#[tokio::test]
async fn every_node_the_run_creates_carries_the_hooks_epoch_and_points_at_its_created_event() {
    let rig = rig();
    let stepper = nested_script();
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.hooks = Arc::new(TestHooks {
        epoch: 7,
        summaries: BTreeMap::new(),
    });

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    let events = rig.events();
    for id in CREATED {
        let lineage = node_in(&result, id)
            .lineage
            .as_ref()
            .unwrap_or_else(|| panic!("{id} has no lineage"));
        assert_eq!(lineage.epoch, 7, "{id}");
        assert_eq!(lineage.session_id, rig.session, "{id}");
        let created = events
            .iter()
            .find(|e| e.index == lineage.event_index)
            .unwrap_or_else(|| panic!("{id} points at no event"));
        assert_eq!(created.event_type, EventType::NodeCreated, "{id}");
        assert_eq!(payload_str(created, "node_id"), id);
    }
    assert!(node_in(&result, "demo.server.api").lineage.is_none());
    assert!(node_in(&result, "demo.server").lineage.is_none());
}

#[tokio::test]
async fn the_default_hooks_stamp_epoch_zero_when_the_requirements_never_changed() {
    let rig = rig();
    let stepper = nested_script();
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.hooks = run::default_hooks(None, &LambertSettings::default());

    let result = run_frame(c).await;

    for id in CREATED {
        assert_eq!(node_in(&result, id).lineage.as_ref().unwrap().epoch, 0);
    }
}

#[tokio::test]
async fn the_default_hooks_stamp_the_roots_current_epoch() {
    let rig = rig();
    let other_session = rig.engine.events().start_session();
    rig.engine
        .events()
        .append(
            &other_session,
            EventType::RequirementsRevised,
            json!({ "root_id": "demo", "epoch": 1, "change_summary": "The scope changed." }),
            now(),
        )
        .unwrap();
    let stepper = nested_script();
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.hooks = run::default_hooks(None, &LambertSettings::default());

    let result = run_frame(c).await;

    for id in CREATED {
        assert_eq!(node_in(&result, id).lineage.as_ref().unwrap().epoch, 1);
    }
}

#[tokio::test]
async fn a_summary_from_the_hooks_reaches_later_steps_under_that_node_only() {
    let rig = rig();
    let stepper = nested_script();
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.hooks = Arc::new(TestHooks {
        epoch: 0,
        summaries: BTreeMap::from([("demo.server.web".to_string(), "WEB SUMMARY".to_string())]),
    });

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Proposed);
    let summary = |id: &str| frame_calls(&stepper, id)[0]["history_summary"].clone();
    assert_eq!(summary("demo.server.web.deep"), json!("WEB SUMMARY"));
    assert_eq!(summary("demo.server.mobile"), Value::Null);
    assert_eq!(summary("demo.server"), Value::Null);
}

// ---------------------------------------------------------------------------
// L9d-10. The subtree boundary and what a proposal guarantees
// ---------------------------------------------------------------------------

async fn run_with_commit_outside(id: &str) -> RunResult {
    let rig = rig();
    let escape = ResolutionDraft {
        commit: vec![ApproachCommit {
            node_id: id.into(),
            approach: approach(&["src/elsewhere.rs"]),
        }],
        ..reorder_file("demo.server.a", "demo.server.b")
    };
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve("demo.server", ok(vec![escape])),
    );
    run_frame(cx_for(&rig, &stepper, "demo.server")).await
}

#[tokio::test]
async fn a_resolution_that_commits_a_node_outside_the_target_subtree_fails_the_run() {
    let result = run_with_commit_outside("demo.client").await;

    assert_failed(&result, "outside_subtree: demo.client");
}

#[tokio::test]
async fn a_resolution_that_commits_an_ancestor_of_the_target_fails_the_run() {
    let result = run_with_commit_outside("demo").await;

    assert_failed(&result, "outside_subtree: demo");
}

#[tokio::test]
async fn an_outside_subtree_failure_never_writes_the_node_outside_the_subtree() {
    let rig = rig();
    let escape = ResolutionDraft {
        commit: vec![ApproachCommit {
            node_id: "demo.client".into(),
            approach: approach(&["src/elsewhere.rs"]),
        }],
        ..reorder_file("demo.server.a", "demo.server.b")
    };
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve("demo.server", ok(vec![escape])),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;
    let before = rig.snapshot();

    let result = run_frame(c).await;

    assert_failed(&result, "outside_subtree: demo.client");
    let after = snapshot(rig.root.path());
    let changed = stems(&changed_paths(&before, &after));
    assert!(!changed.contains("demo.client"), "{changed:?}");
}

#[tokio::test]
async fn a_deep_framed_tree_has_only_gate_passing_tasks_and_no_unresolved_conflicts() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
            )
            .on_frame_node(
                "demo.server.web",
                ok(decompose(vec![
                    task_on("page", &["src/shared.rs"]),
                    task_on("form", &["src/shared.rs"]),
                    task_child("css"),
                ])),
            )
            .on_resolve(
                "demo.server.web",
                ok(vec![reorder_file(
                    "demo.server.web.form",
                    "demo.server.web.page",
                )]),
            )
            .on_frame_node("demo.server.mobile", ok(too_big_task()))
            .on_frame_node(
                "demo.server.mobile",
                ok(task(&["src/mobile.rs", "src/mobile_ui.rs"])),
            ),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let d = draft_of(&result);
    assert_sound(d);
    assert_leaves_are_tasks(d);
    assert_eq!(d.node("demo.server.mobile").unwrap().grain, Grain::Task);
}

// ---------------------------------------------------------------------------
// L9d-11. Review fixes: cousins, partial writes, stray commits, bad tasks,
// resolution nodes, budget edges, kept framing children
// ---------------------------------------------------------------------------

fn assert_created_event_lineage(rig: &Rig, result: &RunResult, id: &str) {
    let lineage = node_in(result, id)
        .lineage
        .as_ref()
        .unwrap_or_else(|| panic!("{id} has no lineage"));
    assert_eq!(lineage.session_id, rig.session, "{id}");
    let events = rig.events();
    let created = events
        .iter()
        .find(|e| e.index == lineage.event_index)
        .unwrap_or_else(|| panic!("{id} points at no event"));
    assert_eq!(created.event_type, EventType::NodeCreated, "{id}");
    assert_eq!(payload_str(created, "node_id"), id);
}

fn escalate_costing(cost: f64) -> Result<Step<Answer>, StepError> {
    ok_cost(
        Answer::Escalate {
            reason: "Not mine to decide.".into(),
        },
        cost,
    )
}

fn new_node(
    id: &str,
    grain: Grain,
    approach: Option<ApproachDraft>,
    done_when: Option<&str>,
) -> NewNodeDraft {
    NewNodeDraft {
        node_id: id.into(),
        title: format!("Resolution {id}"),
        grain,
        body: None,
        approach,
        done_when: done_when.map(Into::into),
    }
}

/// A resolution of the `a`/`b` file conflict that creates `new`.
fn creating(kind: ResolveKind, new: NewNodeDraft) -> ResolutionDraft {
    ResolutionDraft {
        new_node: Some(new),
        ..resolution(
            "demo.server.a",
            "demo.server.b",
            kind,
            ConflictKind::File,
            None,
        )
    }
}

// -- cousins ----------------------------------------------------------------

/// Goals `web` and `mobile`, whose tasks touch one file: a conflict between
/// cousins that only shows once both have children.
fn cousins_script() -> ScriptedStepper {
    ScriptedStepper::new()
        .on_frame_node(
            "demo.server",
            ok(decompose(vec![goal_child("web"), goal_child("mobile")])),
        )
        .on_frame_node(
            "demo.server.web",
            ok(decompose(vec![task_on("page", &["src/shared.rs"])])),
        )
        .on_frame_node(
            "demo.server.mobile",
            ok(decompose(vec![task_on("ui", &["src/shared.rs"])])),
        )
}

#[tokio::test]
async fn a_conflict_between_cousins_is_detected_resolved_and_leaves_the_tree_sound() {
    let rig = rig();
    let stepper = script(cousins_script().on_resolve(
        "demo.server",
        ok(vec![resolution(
            "demo.server.mobile",
            "demo.server.web",
            ResolveKind::Reorder,
            ConflictKind::File,
            Some("demo.server.web"),
        )]),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(calls_of(&stepper, StepKind::Resolve), vec!["demo.server"]);
    assert_eq!(
        node_in(&result, "demo.server.mobile").after,
        vec!["demo.server.web"]
    );
    assert_sound(draft_of(&result));
    let events = rig.events();
    let detected = events_of_type(&events, EventType::ConflictDetected);
    assert_eq!(detected.len(), 1);
    let pair: BTreeSet<&str> = ["node_a", "node_b"]
        .into_iter()
        .map(|k| payload_str(detected[0], k))
        .collect();
    assert_eq!(
        pair,
        BTreeSet::from(["demo.server.mobile", "demo.server.web"])
    );
    assert_eq!(payload_str(detected[0], "kind"), "file");
    assert_eq!(
        events_of_type(&events, EventType::ConflictResolved).len(),
        1
    );
}

#[tokio::test]
async fn the_proposals_conflicts_are_read_from_the_final_draft_with_their_resolutions() {
    let rig = rig();
    let stepper = script(cousins_script().on_resolve(
        "demo.server",
        ok(vec![resolution(
            "demo.server.mobile",
            "demo.server.web",
            ResolveKind::Reorder,
            ConflictKind::File,
            Some("demo.server.web"),
        )]),
    ));

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    let cousins = result
        .parts
        .conflicts
        .iter()
        .find(|c| {
            c.between
                == [
                    "demo.server.mobile".to_string(),
                    "demo.server.web".to_string(),
                ]
        })
        .expect("the cousin conflict is reported");
    assert_eq!(cousins.kind, ConflictKind::File);
    assert!(cousins.resolution.is_some(), "it shows how it was resolved");
    assert!(
        result
            .parts
            .conflicts
            .iter()
            .all(|c| c.resolution.is_some()),
        "a finished run reports no unresolved conflict"
    );
}

#[tokio::test]
async fn an_unresolved_cousin_conflict_fails_the_run_and_nothing_below_is_framed() {
    let rig = rig();
    // Siblings are framed in id order; one step at a time, `zeta` comes after
    // the pair whose conflict is found.
    let mut s = ScriptedStepper::new()
        .on_frame_node(
            "demo.server",
            ok(decompose(vec![
                goal_child("alpha"),
                goal_child("beta"),
                goal_child("zeta"),
            ])),
        )
        .on_frame_node(
            "demo.server.alpha",
            ok(decompose(vec![task_on("page", &["src/shared.rs"])])),
        )
        .on_frame_node(
            "demo.server.beta",
            ok(decompose(vec![task_on("ui", &["src/shared.rs"])])),
        )
        .on_frame_node("demo.server.zeta", ok(decompose(vec![task_child("other")])));
    for _ in 0..4 {
        s = s.on_resolve("demo.server", ok(Vec::new()));
    }
    let stepper = script(s);
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_parallel_steps = 1;

    let result = run_frame(c).await;

    assert_failed(&result, "unresolved_conflicts: demo.server");
    assert_eq!(calls_of(&stepper, StepKind::Resolve).len(), 3);
    assert!(
        frame_calls(&stepper, "demo.server.zeta").is_empty(),
        "nothing is framed below an unresolved level"
    );
}

// -- apply_immediately leaves a consistent tree ------------------------------

fn web_replaces_store_and_cache_follows() -> Vec<ChildDraft> {
    vec![
        ChildDraft {
            replaces: vec!["demo.server.store".into()],
            ..goal_child("web")
        },
        ChildDraft {
            after: vec!["web".into()],
            ..task_child("cache")
        },
    ]
}

#[tokio::test]
async fn a_step_that_fails_after_apply_immediately_leaves_a_consistent_tree_on_disk() {
    let rig = rig();
    assert!(rig.view().tree().all_problems().is_empty());
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(web_replaces_store_and_cache_follows())),
            )
            .on_frame_node("demo.server.web", Err(StepError::Timeout)),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_eq!(result.state, FrameRunState::Failed);
    assert!(
        result
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("step_failed: demo.server.web")),
        "{:?}",
        result.failure
    );
    let view = rig.view();
    let web = &view
        .tree()
        .node("demo.server.web")
        .expect("the stub goal that others point at is on disk")
        .node;
    assert_eq!((web.grain, web.status), (Grain::Goal, Status::Framing));
    let store = &view.tree().node("demo.server.store").unwrap().node;
    assert_eq!(store.status, Status::Abandoned);
    assert_eq!(store.superseded_by.as_deref(), Some("demo.server.web"));
    let cache = &view.tree().node("demo.server.cache").unwrap().node;
    assert_eq!(cache.after, vec!["demo.server.web"]);
    assert_eq!(view.tree().all_problems(), Vec::new());
}

#[tokio::test]
async fn a_goal_written_as_a_stub_gets_its_approach_in_a_second_write_that_matches_the_draft() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(web_replaces_store_and_cache_follows())),
            )
            .on_frame_node("demo.server.web", ok(task(&["src/web.rs"]))),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    let view = rig.view();
    // The file layer stamps `updated` on an existing node it edits.
    for id in ["demo.server.web", "demo.server.cache", "demo.server.store"] {
        let mut on_disk = view.tree().node(id).unwrap().node.clone();
        on_disk.updated = node_in(&result, id).updated;
        assert_eq!(
            &on_disk,
            node_in(&result, id),
            "{id} on disk is the draft's node"
        );
    }
    assert_eq!(view.tree().all_problems(), Vec::new());
    let history = rig.engine.history().recent("demo.server.web", 20).unwrap();
    let by_framer = history.iter().filter(|e| e.by == "framer").count();
    assert!(
        by_framer >= 2,
        "a create and an edit by the framer: {history:?}"
    );
}

// -- commits outside the pair ------------------------------------------------

#[tokio::test]
async fn a_commit_for_a_node_in_the_subtree_but_not_in_the_pair_is_skipped() {
    let rig = rig();
    let stray = ResolutionDraft {
        commit: vec![ApproachCommit {
            node_id: "demo.server.c".into(),
            approach: ApproachDraft {
                summary: "Rewritten behind the pair's back.".into(),
                ..approach(&["src/c.rs"])
            },
        }],
        ..reorder_file("demo.server.a", "demo.server.b")
    };
    let mut children = conflicting_pair();
    children.push(task_child("c"));
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(children)))
            .on_resolve("demo.server", ok(vec![stray])),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_eq!(
        node_in(&result, "demo.server.c")
            .approach
            .as_ref()
            .unwrap()
            .summary,
        "Do it in one pass."
    );
    let events = rig.events();
    let committed_c = events_of_type(&events, EventType::ApproachCommitted)
        .into_iter()
        .filter(|e| payload_str(e, "node_id") == "demo.server.c")
        .count();
    assert_eq!(committed_c, 1, "only the creation committed c's approach");
    assert_sound(draft_of(&result));
}

// -- a task that still has children -----------------------------------------

#[tokio::test]
async fn a_task_assessment_of_a_goal_with_live_children_is_refused_and_never_committed() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(Assessment::Task {
                    approach: ApproachDraft {
                        summary: "Server in one pass.".into(),
                        ..approach(&["src/server.rs"])
                    },
                    done_when: DONE.into(),
                }),
            )
            .on_frame_node("demo.server", ok(decompose(vec![task_child("cache")]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    let calls = frame_calls(&stepper, "demo.server");
    assert_eq!(calls.len(), 2);
    let feedback = feedback_of(&calls[1]).join("\n");
    for child in ["demo.server.api", "demo.server.store"] {
        assert!(
            feedback.contains(child),
            "feedback names {child}: {feedback}"
        );
    }
    let server = node_in(&result, "demo.server");
    assert_eq!(server.grain, Grain::Goal);
    assert!(
        server.approach.is_none(),
        "the refused task was not committed"
    );
    assert_eq!(draft_of(&result).tree().all_problems(), Vec::new());
}

#[tokio::test]
async fn a_goal_that_keeps_being_assessed_as_a_task_fails_the_gate_without_becoming_one() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(task(&["src/server.rs"])))
            .on_frame_node("demo.server", ok(task(&["src/server.rs"])))
            .on_frame_node("demo.server", ok(task(&["src/server.rs"])))
            .on_frame_node("demo.server", ok(task(&["src/server.rs"]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_failed(&result, "gate_unsatisfied: demo.server");
    let server = node_in(&result, "demo.server");
    assert_eq!(server.grain, Grain::Goal);
    assert_eq!(draft_of(&result).tree().all_problems(), Vec::new());
}

// -- nodes a resolution creates ----------------------------------------------

#[tokio::test]
async fn a_merge_node_has_lineage_is_framed_at_depth_all_and_ends_a_task() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve(
                "demo.server",
                ok(vec![creating(
                    ResolveKind::Merge,
                    new_node("merged", Grain::Goal, None, None),
                )]),
            )
            .on_frame_node("demo.server.merged", ok(task(&["src/shared.rs"]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_created_event_lineage(&rig, &result, "demo.server.merged");
    assert_eq!(frame_calls(&stepper, "demo.server.merged").len(), 1);
    assert_eq!(node_in(&result, "demo.server.merged").grain, Grain::Task);
    for side in ["demo.server.a", "demo.server.b"] {
        let n = node_in(&result, side);
        assert_eq!(n.status, Status::Abandoned);
        assert_eq!(n.superseded_by.as_deref(), Some("demo.server.merged"));
    }
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn a_resolution_node_goal_with_an_approach_has_lineage_and_is_framed() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve(
                "demo.server",
                ok(vec![creating(
                    ResolveKind::ResolutionNode,
                    new_node("glue", Grain::Goal, Some(approach(&["src/glue.rs"])), None),
                )]),
            )
            .on_frame_node("demo.server.glue", ok(task(&["src/glue.rs"]))),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_created_event_lineage(&rig, &result, "demo.server.glue");
    assert_eq!(frame_calls(&stepper, "demo.server.glue").len(), 1);
    assert_eq!(node_in(&result, "demo.server.glue").grain, Grain::Task);
    for side in ["demo.server.a", "demo.server.b"] {
        assert!(node_in(&result, side)
            .after
            .contains(&"demo.server.glue".to_string()));
    }
    assert_sound(draft_of(&result));
}

#[tokio::test]
async fn a_resolution_node_task_that_passes_the_gate_has_lineage_and_is_not_framed() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve(
                "demo.server",
                ok(vec![creating(
                    ResolveKind::ResolutionNode,
                    new_node(
                        "glue",
                        Grain::Task,
                        Some(approach(&["src/glue.rs"])),
                        Some(DONE),
                    ),
                )]),
            ),
    );

    let result = run_frame(cx_for(&rig, &stepper, "demo.server")).await;

    assert_state(&result, FrameRunState::Proposed);
    assert_created_event_lineage(&rig, &result, "demo.server.glue");
    assert!(frame_calls(&stepper, "demo.server.glue").is_empty());
    let glue = node_in(&result, "demo.server.glue");
    assert_eq!(glue.grain, Grain::Task);
    assert!(gate::check(glue, false).passes);
    assert_sound(draft_of(&result));
}

// -- budget edges ------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_budget_spent_by_parallel_siblings_fails_the_run_and_leaves_the_files_untouched() {
    let rig = rig();
    let counting = Counting::new(wide_stepper_costing(0.02));
    let mut c = cx(&rig, counting.clone(), "demo.server");
    c.settings.framer_parallel_steps = 3;
    c.settings.framer_run_budget_usd = 0.05;
    let before = rig.snapshot();

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
    assert_eq!(counting.max(), 3, "the siblings really were in flight");
    let after = snapshot(rig.root.path());
    assert_eq!(changed_paths(&before, &after), BTreeSet::new());
}

#[tokio::test]
async fn a_resolve_step_that_spends_the_budget_fails_the_run() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(conflicting_pair())))
            .on_resolve(
                "demo.server",
                ok_cost(vec![reorder_file("demo.server.a", "demo.server.b")], 5.0),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
}

#[tokio::test]
async fn an_answer_chain_that_spends_the_budget_fails_the_run() {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", ok(fork_of(&["a", "b"])))
            .on_answer("demo.server", escalate_costing(5.0))
            .on_answer("demo", escalate_costing(5.0)),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
}

#[tokio::test]
async fn a_pick_step_that_spends_the_budget_fails_the_run() {
    let rig = rig_with(with_framer_mode("pick_and_record"));
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(fork_of(&["sqlite", "files"])))
            .on_pick(
                "demo.server",
                ok_cost(
                    Pick {
                        chose: "sqlite".into(),
                        rejected: vec!["files".into()],
                        reason: "One file.".into(),
                    },
                    5.0,
                ),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;

    let result = run_frame(c).await;

    assert_failed(&result, "budget_exhausted");
}

/// `server` spends 0.9 of a budget of 1.0, one child reports `bad`, the other
/// spends 0.2: only if `bad` is ignored does the run go over.
async fn run_with_a_bad_cost(bad: f64) -> RunResult {
    let rig = rig();
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok_cost(decompose(vec![goal_child("a1"), goal_child("a2")]), 0.9),
            )
            .on_frame_node(
                "demo.server.a1",
                ok_cost(decompose(vec![task_child("one")]), bad),
            )
            .on_frame_node(
                "demo.server.a2",
                ok_cost(decompose(vec![task_child("two")]), 0.2),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.settings.framer_run_budget_usd = 1.0;
    c.settings.framer_parallel_steps = 1;
    run_frame(c).await
}

#[tokio::test]
async fn a_negative_step_cost_does_not_lower_the_total() {
    let result = run_with_a_bad_cost(-5.0).await;

    assert_failed(&result, "budget_exhausted");
    assert!(result.cost_usd >= 1.0, "{}", result.cost_usd);
}

#[tokio::test]
async fn a_nan_step_cost_does_not_poison_the_total() {
    let result = run_with_a_bad_cost(f64::NAN).await;

    assert_failed(&result, "budget_exhausted");
    assert!(result.cost_usd.is_finite());
}

// -- a kept child that is still being framed ----------------------------------

const LEGACY: &str = "---\nnode_id: demo.server.legacy\ntitle: Legacy\ngrain: goal\nstatus: framing\nparent_id: demo.server\ncreated: 2026-12-03\nupdated: 2026-12-03\n---\n# Legacy\n\nAn older goal that was never framed.\n";

#[tokio::test]
async fn a_kept_child_that_is_still_framing_is_framed_and_written_once() {
    let rig = rig_with(|root| {
        fs::write(
            root.join(".claude/lambert/nodes/demo/demo.server.legacy.md"),
            LEGACY,
        )
        .unwrap();
    });
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![
                    ChildDraft {
                        keep: Some("demo.server.legacy".into()),
                        ..goal_child("legacy")
                    },
                    task_child("cache"),
                ])),
            )
            .on_frame_node(
                "demo.server.legacy",
                ok(decompose(vec![task_child("page")])),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    assert_eq!(
        frame_calls(&stepper, "demo.server.legacy").len(),
        1,
        "the kept framing child is framed, once"
    );
    let view = rig.view();
    assert!(view.tree().node("demo.server.legacy.page").is_some());
    let framer_lines = |id: &str| {
        rig.engine
            .history()
            .recent(id, 20)
            .unwrap()
            .into_iter()
            .filter(|e| e.by == "framer")
            .count()
    };
    assert_eq!(framer_lines("demo.server.legacy.page"), 1);
    assert_eq!(framer_lines("demo.server.cache"), 1);
    assert!(
        framer_lines("demo.server.legacy") <= 1,
        "the kept child is not written twice"
    );
    assert_eq!(view.tree().all_problems(), Vec::new());
}

// ---------------------------------------------------------------------------
// Joins: a hold is shown, never stored
// ---------------------------------------------------------------------------

/// A second goal, `demo.panel`, whose task makes `PanelState`.
fn panel_state_elsewhere(root: &Path) {
    let folder = root.join(".claude/lambert/nodes/demo");
    fs::write(
        folder.join("demo.panel.md"),
        "---\nnode_id: demo.panel\ntitle: Panel\ngrain: goal\nstatus: ready\n\
         parent_id: demo\ncreated: 2026-12-03\nupdated: 2026-12-05\n---\n# Panel\n",
    )
    .unwrap();
    fs::write(
        folder.join("demo.panel.state.md"),
        "---\nnode_id: demo.panel.state\ntitle: State\ngrain: task\nstatus: ready\n\
         parent_id: demo.panel\napproach:\n  summary: Keep the state.\n  \
         commits_to: [one pass]\n  touches: [src/panel_state.rs]\n  interfaces:\n    \
         creates: [PanelState]\n    changes: []\n    uses: []\n  constraints_read: [demo]\n  \
         committed_at: 2026-12-05\ndone_when: The state is kept.\ncreated: 2026-12-03\n\
         updated: 2026-12-05\n---\n# State\n",
    )
    .unwrap();
}

fn making(mut child: ChildDraft, name: &str) -> ChildDraft {
    let approach = child.approach.as_mut().expect("a task child");
    approach.interfaces.creates = vec![name.into()];
    child
}

#[tokio::test]
async fn tasks_framed_onto_an_open_join_are_stored_ready_and_shown_blocked() {
    let rig = rig_with(panel_state_elsewhere);
    // The two new makers are too far apart to be a conflict between siblings.
    let stepper = script(
        ScriptedStepper::new()
            .on_frame_node(
                "demo.server",
                ok(decompose(vec![
                    making(task_child("cache"), "PanelState"),
                    goal_child("web"),
                ])),
            )
            .on_frame_node("demo.server.web", ok(decompose(vec![goal_child("deep")])))
            .on_frame_node(
                "demo.server.web.deep",
                ok(decompose(vec![making(task_child("page"), "PanelState")])),
            ),
    );
    let mut c = cx_for(&rig, &stepper, "demo.server");
    c.apply_immediately = true;

    let result = run_frame(c).await;

    assert_state(&result, FrameRunState::Applied);
    let view = rig.view();
    for id in [
        "demo.server.cache",
        "demo.server.web.deep.page",
        "demo.panel.state",
    ] {
        let shown = view.computed().node(id).expect("the node is computed");
        assert_eq!(shown.status, Status::Blocked, "{id}");
        assert!(!shown.open_joins.is_empty(), "{id}");
        let file = fs::read_to_string(rig.node_file(id)).unwrap();
        assert!(file.contains("\nstatus: ready\n"), "{id}: {file}");
    }
}
