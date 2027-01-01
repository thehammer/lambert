//! `approach.estimated_lines` and `approach.interfaces.creates` through every
//! path that commits an approach, stated as tests.
//!
//! The paths are the three tool writes (`node_create`, `node_update`,
//! `resolve` with a new node) and the framer's four (a task assessment, a new
//! task child, a resolution's commit and a resolution's new node), each framed
//! and then applied. The outcome is always read from the file on disk.
//!
//! The tree, built in a temp dir: the root goal `demo`, its childless goal
//! `demo.leaf` (what the framer and `node_create` work under), the goal
//! `demo.pair` over the tasks `a` and `b` that share a file, and the childless
//! goal `demo.box` that can be turned into a task. Everything is synthetic.
//!
//! These tests use the `framer::fake` doubles: run them with
//! `--features test-support` (or `--all-features`).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use common::{job, FakeSources, JobFactsExt};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::framer::draft::Draft;
use lambert_core::framer::fake::{ScriptedStepper, StepKind};
use lambert_core::framer::proposal;
use lambert_core::framer::run::{self, run_frame, RunContext, RunResult};
use lambert_core::framer::{
    ApproachCommit, ApproachDraft, Assessment, ChildDraft, InterfacesDraft, NewNodeDraft,
    OptionDraft, Pick, ResolutionDraft, SemanticDraft, Step, StepError,
};
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::resolve::ResolveKind;
use lambert_core::runs::RunRecord;
use lambert_core::schema::{ConflictKind, Grain};
use lambert_core::sources::{JobState, LinkSources};
use lambert_core::status::FrameRunState;
use lambert_core::validate::{parse, split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

const SUMMARY: &str = "Build the widget.";
const FALLBACK: &str = "Build the widget another way.";
const DONE: &str = "The widget works.";
const WIDGET: &str = "Widget::new";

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

fn node_rel(id: &str) -> String {
    match id.split_once('.') {
        None => format!("docs/prds/{id}.md"),
        Some((root, _)) => format!(".claude/lambert/nodes/{root}/{id}.md"),
    }
}

fn node_text(id: &str, grain: &str, status: &str, extra: &str) -> String {
    let parent = id.rsplit_once('.').map_or("null", |(p, _)| p);
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

/// An approach block as a file stored before either new field existed, plus
/// whatever `more` adds to it.
fn approach_block(touch: &str, more: &str) -> String {
    format!(
        "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
         touches: [{touch}]\n  interfaces:\n    changes: []\n    uses: []\n  \
         constraints_read: []\n  committed_at: 2026-12-05\n{more}"
    )
}

fn pair_task(id: &str) -> String {
    node_text(
        id,
        "task",
        "ready",
        &format!(
            "{}done_when: The probe is done.\n",
            approach_block("src/shared.rs", "")
        ),
    )
}

impl Rig {
    fn new() -> Rig {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let files = [
            (
                "demo",
                node_text("demo", "goal", "ready", &approach_block("src/demo.rs", "")),
            ),
            ("demo.leaf", node_text("demo.leaf", "goal", "framing", "")),
            ("demo.pair", node_text("demo.pair", "goal", "ready", "")),
            ("demo.pair.a", pair_task("demo.pair.a")),
            ("demo.pair.b", pair_task("demo.pair.b")),
            (
                "demo.box",
                node_text(
                    "demo.box",
                    "goal",
                    "ready",
                    &approach_block("src/box.rs", ""),
                ),
            ),
        ];
        for (id, text) in &files {
            put(root.path(), &node_rel(id), text);
        }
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
        // The first read records each node's computed status.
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

    fn path(&self, id: &str) -> PathBuf {
        self.root.path().join(node_rel(id))
    }

    fn put_node(&self, id: &str, text: &str) {
        put(self.root.path(), &node_rel(id), text);
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        call(
            &self.engine,
            &*self.sources,
            name,
            &args,
            OpContext {
                by: "tester",
                now: now(),
            },
        )
    }

    /// Every file under the root, and the history log.
    fn snapshot(&self) -> (BTreeMap<PathBuf, Vec<u8>>, String) {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), out);
                } else {
                    out.insert(entry.path(), fs::read(entry.path()).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.root.path(), &mut out);
        let history = fs::read_to_string(self.engine.history().path()).unwrap_or_default();
        (out, history)
    }

    /// The front matter of a node's file; `Null` when there is no file.
    fn front(&self, id: &str) -> serde_yaml::Value {
        let Ok(bytes) = fs::read(self.path(id)) else {
            return serde_yaml::Value::Null;
        };
        let Split::Block {
            fm_start, fm_end, ..
        } = split(&bytes)
        else {
            panic!("no front matter in {id}");
        };
        serde_yaml::from_slice(&bytes[fm_start..fm_end]).unwrap()
    }
}

fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

// ---------------------------------------------------------------------------
// What each path is offered
// ---------------------------------------------------------------------------

/// The approach a caller or a framer step offers.
#[derive(Clone, Copy)]
struct Offer {
    estimate: u64,
    creates: &'static [&'static str],
}

fn offer(estimate: u64) -> Offer {
    Offer {
        estimate,
        creates: &[WIDGET],
    }
}

impl Offer {
    fn json(self) -> Value {
        json!({
            "summary": SUMMARY,
            "commits_to": ["one pass"],
            "touches": ["src/shared.rs"],
            "interfaces": { "changes": [], "uses": [], "creates": self.creates },
            "estimated_lines": self.estimate,
        })
    }

    fn draft(self) -> ApproachDraft {
        draft(
            SUMMARY,
            "src/shared.rs",
            u32::try_from(self.estimate).expect("a framer draft holds 32 bits"),
            self.creates,
        )
    }
}

fn draft(summary: &str, touch: &str, estimated_lines: u32, creates: &[&str]) -> ApproachDraft {
    ApproachDraft {
        summary: summary.into(),
        commits_to: vec!["one pass".into()],
        touches: vec![touch.into()],
        interfaces: InterfacesDraft {
            creates: creates.iter().map(|c| c.to_string()).collect(),
            changes: Vec::new(),
            uses: Vec::new(),
        },
        estimated_lines,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ToolPath {
    Create,
    UpdateTask,
    /// A goal turned into a task, the approach given in the same call.
    UpdateGoalIntoTask,
    /// A goal turned into a task, the approach already in its file.
    StoredGoalIntoTask,
    ResolveMerge,
    ResolveResolutionNode,
}

const TOOL_PATHS: [ToolPath; 6] = [
    ToolPath::Create,
    ToolPath::UpdateTask,
    ToolPath::UpdateGoalIntoTask,
    ToolPath::StoredGoalIntoTask,
    ToolPath::ResolveMerge,
    ToolPath::ResolveResolutionNode,
];

impl ToolPath {
    /// The node that ends up a task with the offered approach.
    fn node(self) -> &'static str {
        match self {
            ToolPath::Create => "demo.leaf.fresh",
            ToolPath::UpdateTask => "demo.pair.a",
            ToolPath::UpdateGoalIntoTask | ToolPath::StoredGoalIntoTask => "demo.box",
            ToolPath::ResolveMerge | ToolPath::ResolveResolutionNode => "demo.pair.joined",
        }
    }

    fn commit(self, rig: &Rig, offered: Offer) -> Result<Value, ToolError> {
        let resolve = |kind: &str| {
            json!({
                "node_id": "demo.pair",
                "between": ["demo.pair.a", "demo.pair.b"],
                "kind": kind,
                "new_node": {
                    "node_id": self.node(),
                    "title": "Joined work",
                    "grain": "task",
                    "approach": offered.json(),
                    "done_when": DONE,
                },
            })
        };
        match self {
            ToolPath::Create => rig.call(
                "lambert.node_create",
                json!({
                    "parent_id": "demo.leaf",
                    "node_id": self.node(),
                    "title": "Fresh work",
                    "grain": "task",
                    "approach": offered.json(),
                    "done_when": DONE,
                }),
            ),
            ToolPath::UpdateTask => rig.call(
                "lambert.node_update",
                json!({
                    "node_id": self.node(),
                    "approach": offered.json(),
                    "reason": "A better plan.",
                }),
            ),
            ToolPath::UpdateGoalIntoTask => rig.call(
                "lambert.node_update",
                json!({
                    "node_id": self.node(),
                    "grain": "task",
                    "approach": offered.json(),
                    "done_when": DONE,
                    "reason": "Small enough to do.",
                }),
            ),
            ToolPath::StoredGoalIntoTask => {
                let creates = serde_json::to_string(offered.creates).unwrap();
                let stored = format!(
                    "approach:\n  summary: {SUMMARY}\n  commits_to: [one pass]\n  \
                     touches: [src/box.rs]\n  interfaces:\n    changes: []\n    uses: []\n    \
                     creates: {creates}\n  constraints_read: []\n  committed_at: 2026-12-05\n  \
                     estimated_lines: {}\ndone_when: {DONE}\n",
                    offered.estimate
                );
                rig.put_node(
                    self.node(),
                    &node_text(self.node(), "goal", "ready", &stored),
                );
                rig.call(
                    "lambert.node_update",
                    json!({ "node_id": self.node(), "grain": "task" }),
                )
            }
            ToolPath::ResolveMerge => rig.call("lambert.resolve", resolve("merge")),
            ToolPath::ResolveResolutionNode => {
                rig.call("lambert.resolve", resolve("resolution_node"))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FramerPath {
    TaskAssessment,
    TaskChild,
    ResolutionCommit,
    ResolutionNewNode,
}

const FRAMER_PATHS: [FramerPath; 4] = [
    FramerPath::TaskAssessment,
    FramerPath::TaskChild,
    FramerPath::ResolutionCommit,
    FramerPath::ResolutionNewNode,
];

fn ok<T>(value: T) -> Result<Step<T>, StepError> {
    Ok(Step {
        value,
        cost_usd: 0.01,
    })
}

fn goal_child(suffix: &str, approach: Option<ApproachDraft>) -> ChildDraft {
    ChildDraft {
        suffix: suffix.into(),
        title: format!("Part {suffix}"),
        grain: Grain::Goal,
        body: format!("Body of {suffix}."),
        approach,
        done_when: None,
        after: Vec::new(),
        keep: None,
        replaces: Vec::new(),
    }
}

fn task_child(suffix: &str, approach: ApproachDraft) -> ChildDraft {
    ChildDraft {
        grain: Grain::Task,
        done_when: Some(DONE.into()),
        ..goal_child(suffix, Some(approach))
    }
}

fn decompose(approach: Option<ApproachDraft>, children: Vec<ChildDraft>) -> Assessment {
    Assessment::Decompose {
        approach,
        children,
        semantic_conflicts: Vec::new(),
    }
}

/// Two tasks under `demo.leaf` that touch one file.
fn colliding_pair() -> Assessment {
    let child = |s| {
        task_child(
            s,
            draft("Do it in one pass.", "src/shared.rs", 40, &[] as &[&str]),
        )
    };
    decompose(None, vec![child("a"), child("b")])
}

fn reorder_a_first() -> ResolutionDraft {
    ResolutionDraft {
        between: ["demo.leaf.a".into(), "demo.leaf.b".into()],
        kind: ResolveKind::Reorder,
        conflict: Some(ConflictKind::File),
        first: Some("demo.leaf.a".into()),
        reason: None,
        new_node: None,
        commit: Vec::new(),
    }
}

impl FramerPath {
    fn node(self) -> &'static str {
        match self {
            FramerPath::TaskAssessment => "demo.leaf",
            FramerPath::TaskChild => "demo.leaf.w",
            FramerPath::ResolutionCommit => "demo.leaf.b",
            FramerPath::ResolutionNewNode => "demo.leaf.joined",
        }
    }

    /// A stepper that offers `approach` on this path and, should it be
    /// refused, then answers in a way that ends the run well.
    fn script(self, approach: ApproachDraft) -> ScriptedStepper {
        let fallback = || draft(FALLBACK, "src/shared.rs", 40, &[] as &[&str]);
        let s = ScriptedStepper::new();
        match self {
            FramerPath::TaskAssessment => {
                let task = |approach| Assessment::Task {
                    approach,
                    done_when: DONE.into(),
                };
                s.on_frame_node("demo.leaf", ok(task(approach)))
                    .on_frame_node("demo.leaf", ok(task(fallback())))
            }
            FramerPath::TaskChild => {
                let one = |a| decompose(None, vec![task_child("w", a)]);
                s.on_frame_node("demo.leaf", ok(one(approach)))
                    .on_frame_node("demo.leaf", ok(one(fallback())))
            }
            FramerPath::ResolutionCommit => {
                let with_commit = ResolutionDraft {
                    commit: vec![ApproachCommit {
                        node_id: "demo.leaf.b".into(),
                        approach,
                    }],
                    ..reorder_a_first()
                };
                s.on_frame_node("demo.leaf", ok(colliding_pair()))
                    .on_resolve("demo.leaf", ok(vec![with_commit]))
                    .on_resolve("demo.leaf", ok(vec![reorder_a_first()]))
            }
            FramerPath::ResolutionNewNode => {
                let merge = ResolutionDraft {
                    kind: ResolveKind::Merge,
                    first: None,
                    new_node: Some(NewNodeDraft {
                        node_id: "demo.leaf.joined".into(),
                        title: "Joined work".into(),
                        grain: Grain::Task,
                        body: Some("Both parts at once.".into()),
                        approach: Some(approach),
                        done_when: Some(DONE.into()),
                    }),
                    ..reorder_a_first()
                };
                s.on_frame_node("demo.leaf", ok(colliding_pair()))
                    .on_resolve("demo.leaf", ok(vec![merge]))
                    .on_resolve("demo.leaf", ok(vec![reorder_a_first()]))
            }
        }
    }
}

/// Frame `demo.leaf`, then apply the proposal, as the operator would.
async fn frame_then_apply(rig: &Rig, stepper: &Arc<ScriptedStepper>) -> RunResult {
    let target = "demo.leaf";
    let view = rig.engine.read_view(&*rig.sources).expect("a read view");
    let start = Draft::from_view(&view, target).expect("a draft on the target");
    let mut record = RunRecord::new("run-1", target, target, now(), "tester");
    record.subtree_sha256 = start.subtree_sha256().clone();
    record.subtree_ids = start.subtree().iter().cloned().collect();

    let result = run_frame(RunContext {
        engine: rig.engine.clone(),
        sources: rig.sources.clone(),
        stepper: stepper.clone(),
        hooks: Arc::new(run::NoHooks),
        settings: LambertSettings::default(),
        run_id: "run-1".into(),
        session_id: rig.session.clone(),
        target: target.into(),
        depth: Some(1),
        apply_immediately: false,
        by: "tester".into(),
    })
    .await;
    assert_eq!(
        result.state,
        FrameRunState::Proposed,
        "the run failed: {:?}",
        result.failure
    );

    let draft = result.draft.as_ref().expect("the run carries its draft");
    let built = proposal::build(draft, &record, result.parts.clone());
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
    .unwrap_or_else(|e| panic!("the proposal applies: {e}"));
    result
}

fn calls(stepper: &ScriptedStepper, kind: StepKind) -> Vec<Value> {
    stepper
        .calls()
        .into_iter()
        .filter(|(k, _, _)| *k == kind)
        .map(|(_, _, input)| input)
        .collect()
}

// ---------------------------------------------------------------------------
// L1-1: both fields survive every path
// ---------------------------------------------------------------------------

/// What is wrong with the two fields of `id` on disk, if anything.
fn fields_lost(rig: &Rig, id: &str, estimate: u64, creates: &[&str]) -> Option<String> {
    let fm = rig.front(id);
    let approach = &fm["approach"];
    let stored_estimate = approach["estimated_lines"].as_u64();
    let stored_creates: Vec<&str> = approach["interfaces"]["creates"]
        .as_sequence()
        .map(|s| s.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    (fm["grain"].as_str() != Some("task")
        || stored_estimate != Some(estimate)
        || stored_creates != creates)
        .then(|| {
            format!(
                "{id}: grain {:?}, estimated_lines {stored_estimate:?}, creates {stored_creates:?}",
                fm["grain"].as_str()
            )
        })
}

#[test]
fn the_estimate_and_the_created_names_given_to_a_tool_are_written_to_the_node_file() {
    let mut lost = Vec::new();
    for path in TOOL_PATHS {
        let rig = Rig::new();
        match path.commit(&rig, offer(120)) {
            Err(e) => lost.push(format!("{path:?}: refused {}", e.to_json())),
            Ok(_) => lost.extend(
                fields_lost(&rig, path.node(), 120, &[WIDGET])
                    .map(|what| format!("{path:?}: {what}")),
            ),
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

#[tokio::test]
async fn the_estimate_and_the_created_names_a_framer_step_gives_are_in_the_applied_node_file() {
    let mut lost = Vec::new();
    for path in FRAMER_PATHS {
        let rig = Rig::new();
        let stepper = Arc::new(path.script(offer(120).draft()));

        frame_then_apply(&rig, &stepper).await;

        lost.extend(
            fields_lost(&rig, path.node(), 120, &[WIDGET]).map(|what| format!("{path:?}: {what}")),
        );
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

#[test]
fn an_approach_that_creates_nothing_is_stored_and_answered_without_a_creates_key() {
    for path in TOOL_PATHS {
        if path == ToolPath::StoredGoalIntoTask {
            continue;
        }
        let rig = Rig::new();
        let nothing = Offer {
            estimate: 120,
            creates: &[],
        };

        let answer = path
            .commit(&rig, nothing)
            .unwrap_or_else(|e| panic!("{path:?}: {}", e.to_json()));

        let fm = rig.front(path.node());
        assert!(
            fm["approach"]["interfaces"].get("creates").is_none(),
            "{path:?}: {fm:?}"
        );
        if let Some(interfaces) = answer["approach"].get("interfaces") {
            assert!(
                interfaces.get("creates").is_none(),
                "{path:?}: {interfaces}"
            );
        }
    }
}

#[tokio::test]
async fn a_pick_at_a_fork_keeps_the_estimate_and_the_created_names_the_node_already_had() {
    let rig = Rig::new();
    let stored = approach_block("src/leaf.rs", "  estimated_lines: 120\n").replace(
        "    uses: []\n",
        "    uses: []\n    creates: [\"Widget::new\"]\n",
    );
    rig.put_node(
        "demo.leaf",
        &node_text(
            "demo.leaf",
            "goal",
            "framing",
            &format!("framer_mode: pick_and_record\n{stored}"),
        ),
    );
    let fork = Assessment::Fork {
        what: "Which layout fits?".into(),
        context: "Both meet the brief.".into(),
        options: ["flat", "nested"]
            .map(|l| OptionDraft {
                label: l.into(),
                summary: format!("Use {l}."),
            })
            .to_vec(),
    };
    let after_the_pick = decompose(
        None,
        vec![task_child(
            "w",
            draft(SUMMARY, "src/w.rs", 40, &[] as &[&str]),
        )],
    );
    let stepper = Arc::new(
        ScriptedStepper::new()
            .on_frame_node("demo.leaf", ok(fork))
            .on_pick(
                "demo.leaf",
                ok(Pick {
                    chose: "flat".into(),
                    rejected: vec!["nested".into()],
                    reason: "Simpler.".into(),
                }),
            )
            .on_frame_node("demo.leaf", ok(after_the_pick)),
    );

    frame_then_apply(&rig, &stepper).await;

    let approach = rig.front("demo.leaf")["approach"].clone();
    assert_eq!(
        approach["pick_reason"].as_sequence().map(Vec::len),
        Some(1),
        "the pick was recorded: {approach:?}"
    );
    assert_eq!(approach["estimated_lines"], 120, "{approach:?}");
    assert_eq!(approach["interfaces"]["creates"][0], WIDGET, "{approach:?}");
}

// ---------------------------------------------------------------------------
// L1-2: more than 200 estimated lines is no task, on any path
// ---------------------------------------------------------------------------

/// What is wrong with how `path` answered an estimate that is too large.
fn not_refused(path: ToolPath, estimate: u64) -> Option<String> {
    let rig = Rig::new();
    // The stored-goal path writes the offending file itself; the refusal must
    // leave that file as it was, so the write happens before the snapshot.
    let before = (path != ToolPath::StoredGoalIntoTask).then(|| rig.snapshot());
    let err = match path.commit(&rig, offer(estimate)) {
        Ok(_) => return Some(format!("{path:?}: {estimate} lines were accepted")),
        Err(e) => e,
    };
    let names_touches_count = err
        .extra
        .get("failed")
        .and_then(Value::as_array)
        .is_some_and(|f| f.iter().any(|t| t["test"] == "touches_count"));
    if err.code != "not_trivial" || !names_touches_count {
        return Some(format!("{path:?}: {estimate} lines: {}", err.to_json()));
    }
    match before {
        Some(before) => {
            (rig.snapshot() != before).then(|| format!("{path:?}: the refusal wrote something"))
        }
        None => (rig.front(path.node())["grain"] != "goal")
            .then(|| format!("{path:?}: the goal became a task")),
    }
}

#[test]
fn a_task_of_201_estimated_lines_is_refused_as_not_trivial_by_every_tool_and_nothing_is_written() {
    let wrong: Vec<String> = TOOL_PATHS
        .into_iter()
        .filter_map(|path| not_refused(path, 201))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_estimate_too_large_for_32_bits_is_refused_rather_than_wrapped_to_a_small_one() {
    // Truncated to 32 bits these are 100 and 0.
    let mut wrong = Vec::new();
    for estimate in [4_294_967_396, 4_294_967_296] {
        for path in TOOL_PATHS {
            if path == ToolPath::StoredGoalIntoTask {
                continue;
            }
            wrong.extend(not_refused(path, estimate));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_task_of_200_estimated_lines_is_accepted_by_every_tool() {
    for path in TOOL_PATHS {
        let rig = Rig::new();
        path.commit(&rig, offer(200))
            .unwrap_or_else(|e| panic!("{path:?}: {}", e.to_json()));
    }
}

#[test]
fn an_estimate_that_is_not_a_whole_number_of_lines_is_invalid_args_rather_than_dropped() {
    let approach = |estimate: &Value| {
        let mut a = offer(1).json();
        a["estimated_lines"] = estimate.clone();
        a
    };
    let mut wrong = Vec::new();
    for bad in [json!("500"), json!(-1), json!(1.5)] {
        let calls = [
            (
                "lambert.node_create",
                json!({
                    "parent_id": "demo.leaf", "node_id": "demo.leaf.fresh", "title": "Fresh",
                    "grain": "task", "approach": approach(&bad), "done_when": DONE,
                }),
            ),
            (
                "lambert.node_update",
                json!({ "node_id": "demo.pair.a", "approach": approach(&bad), "reason": "Why." }),
            ),
            (
                "lambert.resolve",
                json!({
                    "node_id": "demo.pair", "between": ["demo.pair.a", "demo.pair.b"],
                    "kind": "merge",
                    "new_node": {
                        "node_id": "demo.pair.joined", "title": "Joined", "grain": "task",
                        "approach": approach(&bad), "done_when": DONE,
                    },
                }),
            ),
        ];
        for (tool, args) in calls {
            let rig = Rig::new();
            let before = rig.snapshot();
            match rig.call(tool, args) {
                Ok(_) => wrong.push(format!("{tool} accepted {bad}")),
                Err(e) if e.code != "invalid_args" => {
                    wrong.push(format!("{tool} {bad}: {}", e.to_json()))
                }
                Err(_) if rig.snapshot() != before => {
                    wrong.push(format!("{tool} {bad}: the refusal wrote something"))
                }
                Err(_) => {}
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ---------------------------------------------------------------------------
// L1-2 and L1-6: what the framer may not commit
// ---------------------------------------------------------------------------

/// Offer `estimate` on a framer path and say what is wrong if it was
/// committed, or refused without the step being asked again.
async fn framer_committed(path: FramerPath, estimate: u32) -> Option<String> {
    let rig = Rig::new();
    let stepper = Arc::new(path.script(offer(u64::from(estimate)).draft()));

    frame_then_apply(&rig, &stepper).await;

    let approach = rig.front(path.node())["approach"].clone();
    if approach["summary"].as_str() == Some(SUMMARY) {
        return Some(format!("{path:?}: {estimate} lines were committed"));
    }
    match path {
        FramerPath::TaskAssessment | FramerPath::TaskChild => {
            let asked = calls(&stepper, StepKind::FrameNode);
            let feedback = asked.get(1).map(|i| i["feedback"].to_string());
            let explains = feedback
                .as_ref()
                .is_some_and(|f| f.to_lowercase().contains("estimat"));
            (!explains).then(|| {
                format!("{path:?}: the repair feedback says nothing of the estimate: {feedback:?}")
            })
        }
        FramerPath::ResolutionCommit | FramerPath::ResolutionNewNode => {
            let rounds = calls(&stepper, StepKind::Resolve).len();
            (rounds != 2).then(|| {
                format!("{path:?}: the resolution was not skipped and asked again ({rounds})")
            })
        }
    }
}

#[tokio::test]
async fn the_framer_does_not_commit_a_task_of_201_estimated_lines_on_any_path() {
    let mut wrong = Vec::new();
    for path in FRAMER_PATHS {
        wrong.extend(framer_committed(path, 201).await);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn the_framer_does_not_commit_a_task_without_an_estimate_on_any_path() {
    let mut wrong = Vec::new();
    for path in FRAMER_PATHS {
        wrong.extend(framer_committed(path, 0).await);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn the_framer_commits_a_goal_that_estimates_nothing() {
    let rig = Rig::new();
    let none = |summary: &str, touch: &str| draft(summary, touch, 0, &[] as &[&str]);
    let split_in_two = Assessment::Decompose {
        approach: Some(none("Split it.", "src/leaf.rs")),
        children: vec![
            goal_child("x", None),
            goal_child("y", Some(none("Do y.", "src/y.rs"))),
        ],
        semantic_conflicts: vec![SemanticDraft {
            a: "x".into(),
            b: "y".into(),
            detail: "They disagree on ids.".into(),
        }],
    };
    let resolution = ResolutionDraft {
        between: ["demo.leaf.x".into(), "demo.leaf.y".into()],
        kind: ResolveKind::Reorder,
        conflict: Some(ConflictKind::Semantic),
        first: Some("demo.leaf.x".into()),
        reason: None,
        new_node: None,
        commit: vec![ApproachCommit {
            node_id: "demo.leaf.x".into(),
            approach: none("Do x.", "src/x.rs"),
        }],
    };
    let stepper = Arc::new(
        ScriptedStepper::new()
            .on_frame_node("demo.leaf", ok(split_in_two))
            .on_resolve("demo.leaf", ok(vec![resolution])),
    );

    frame_then_apply(&rig, &stepper).await;

    assert_eq!(calls(&stepper, StepKind::FrameNode).len(), 1);
    assert_eq!(calls(&stepper, StepKind::Resolve).len(), 1);
    for (id, summary) in [
        ("demo.leaf", "Split it."),
        ("demo.leaf.x", "Do x."),
        ("demo.leaf.y", "Do y."),
    ] {
        assert_eq!(rig.front(id)["approach"]["summary"], summary, "{id}");
    }
}

// ---------------------------------------------------------------------------
// L1-7: a task made by hand needs no estimate
// ---------------------------------------------------------------------------

#[test]
fn a_task_created_by_hand_without_an_estimate_is_accepted_and_warns_that_it_is_not_estimated() {
    for estimate in [None, Some(0)] {
        let rig = Rig::new();
        let mut approach = offer(0).json();
        if estimate.is_none() {
            approach.as_object_mut().unwrap().remove("estimated_lines");
        }

        let answer = rig
            .call(
                "lambert.node_create",
                json!({
                    "parent_id": "demo.leaf", "node_id": "demo.leaf.fresh", "title": "Fresh",
                    "grain": "task", "approach": approach, "done_when": DONE,
                }),
            )
            .unwrap_or_else(|e| panic!("{estimate:?}: {}", e.to_json()));

        assert_eq!(answer["gate"]["report"]["passes"], true, "{answer}");
        assert_eq!(
            answer["gate"]["report"]["warnings"],
            json!(["not estimated"]),
            "{estimate:?}: {answer}"
        );
    }
}

// ---------------------------------------------------------------------------
// L1-3: files from before the new fields
// ---------------------------------------------------------------------------

#[test]
fn a_file_without_the_new_fields_loads_and_a_status_sync_adds_neither_to_it() {
    let rig = Rig::new();
    let path = rig.path("demo.pair.a");
    let original = pair_task("demo.pair.a");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        bytes,
        original.as_bytes(),
        "the first read wrote nothing to it"
    );
    let Split::Block {
        fm_start, fm_end, ..
    } = split(&bytes)
    else {
        panic!("no front matter");
    };
    let node = parse(std::str::from_utf8(&bytes[fm_start..fm_end]).unwrap()).expect("it loads");
    let approach = node.approach.expect("an approach");
    assert_eq!(approach.estimated_lines, 0);
    assert!(approach.interfaces.creates.is_empty());

    rig.engine.read_view(&*rig.sources).expect("a read view");
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    // A job starts on it, so the sync has a status to write.
    let busy: Box<dyn LinkSources> = Box::new(
        FakeSources::new().with_job(
            job("job-1")
                .state(JobState::Running)
                .names_nodes(&["demo.pair.a"]),
        ),
    );
    rig.engine.read_view(&*busy).expect("a read view");

    let synced = fs::read_to_string(&path).unwrap();
    assert!(synced.contains("\nstatus: in-progress\n"), "{synced}");
    let untouched = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| !l.starts_with("status:") && !l.starts_with("updated:"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(untouched(&synced), untouched(&original));
}
