//! The frame operation (L9e), stated as tests.
//!
//! `FrameEngine::frame` is the host-facing entry for `lambert.frame`: it
//! validates a request, starts a run (answering at once, without polling the
//! stepper) or applies a stored proposal. The returned future, which the host
//! spawns, drives the run: it logs `RunStarted`, runs the framer loop, stores
//! the proposal on the run record, logs `RunEnded` as the session's last event
//! and tells the notifier exactly once.
//!
//! The tests copy the `framer` fixture (root `demo` with goal `demo.server`
//! over tasks `demo.server.api` (done) and `demo.server.store` (ready), plus
//! task `demo.client`), script a `ScriptedStepper`, drive the returned future
//! and read the outcome from the outside: the reply, the run record, the
//! session log, the files on disk, the history log, `lambert.get` and the
//! board. Everything is synthetic.
//!
//! These tests use the `framer::fake` doubles: run them with
//! `--features test-support` (or `--all-features`).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, job, FakeSources, JobFactsExt};
use futures::future::BoxFuture;
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::events::schema::{Event, EventType};
use lambert_core::framer::fake::{RecordingNotifier, ScriptedStepper, Sleeper};
use lambert_core::framer::{
    Answer, ApproachDraft, Assessment, ChildDraft, FrameEngine, FrameOutcome, FrameStepper,
    InterfacesDraft, OptionDraft, RunNotice, Step, StepError,
};
use lambert_core::ops::{self, OpContext, ToolError};
use lambert_core::runs::RunRecord;
use lambert_core::schema::Grain;
use lambert_core::sources::JobState;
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

const BY: &str = "tester";
const TAG: &str = "tag-1";

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Arc<Engine>,
    sources: Arc<FakeSources>,
    stepper: Option<Arc<ScriptedStepper>>,
    notifier: Arc<RecordingNotifier>,
    frame: FrameEngine,
}

/// A rig with a stepper, a plain notifier and no jobs.
fn rig(stepper: ScriptedStepper) -> Rig {
    build(
        |_| {},
        FakeSources::new(),
        Some(stepper),
        RecordingNotifier::new(),
    )
}

fn rig_without_stepper() -> Rig {
    build(|_| {}, FakeSources::new(), None, RecordingNotifier::new())
}

/// A rig on the `framer` fixture, changed by `prepare` before the engine
/// opens.
fn build(
    prepare: impl FnOnce(&Path),
    sources: FakeSources,
    stepper: Option<ScriptedStepper>,
    notifier: RecordingNotifier,
) -> Rig {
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
    let sources = Arc::new(sources);
    // The first read lets the engine's own status write-back settle.
    engine.read_view(&*sources).expect("a read view");
    let stepper = stepper.map(Arc::new);
    let notifier = Arc::new(notifier);
    let frame = FrameEngine::new(
        engine.clone(),
        stepper.clone().map(|s| s as Arc<dyn FrameStepper>),
        notifier.clone(),
        None,
        LambertSettings::default(),
    );
    Rig {
        root,
        _state: state,
        engine,
        sources,
        stepper,
        notifier,
        frame,
    }
}

impl Rig {
    fn view(&self) -> View {
        self.engine.read_view(&*self.sources).expect("a read view")
    }

    fn node_file(&self, id: &str) -> PathBuf {
        node_file(self.root.path(), id)
    }

    /// Everything under the repository root, after the engine's own
    /// write-back has settled.
    fn snapshot(&self) -> Snap {
        self.view();
        snapshot(self.root.path())
    }

    fn start(&self, args: Value) -> Result<FrameOutcome, ToolError> {
        self.frame.frame(self.sources.clone(), &args, BY, Some(TAG))
    }

    /// Start a run and drive it to its end; the run id.
    async fn finish(&self, args: Value) -> String {
        let (reply, run) = started(self.start(args));
        run.await;
        reply["run_id"].as_str().expect("a run id").to_string()
    }

    /// A tool error the request was refused with.
    fn refused(&self, args: Value) -> ToolError {
        match self.start(args) {
            Ok(_) => panic!("the request was accepted"),
            Err(e) => e,
        }
    }

    /// The answer of an apply request.
    fn applied(&self, node_id: &str, run_id: &str) -> Value {
        match self.start(json!({ "node_id": node_id, "apply": run_id })) {
            Ok(FrameOutcome::Done(v)) => v,
            Ok(FrameOutcome::Started { .. }) => panic!("an apply must not start a run"),
            Err(e) => panic!("the apply was refused: {e:?}"),
        }
    }

    fn record(&self, run_id: &str) -> RunRecord {
        self.engine
            .runs()
            .load(run_id)
            .expect("the run store reads")
            .unwrap_or_else(|| panic!("no run record {run_id}"))
    }

    fn records(&self) -> Vec<RunRecord> {
        self.engine.runs().all().expect("the run store reads")
    }

    fn events(&self, run_id: &str) -> Vec<Event> {
        let session = self
            .record(run_id)
            .session_id
            .expect("the run has a session");
        self.engine
            .events()
            .read_session(&session)
            .expect("the session has events")
    }

    fn get(&self, node_id: &str) -> Value {
        ops::call(
            &self.engine,
            &*self.sources,
            "lambert.get",
            &json!({ "node_id": node_id }),
            OpContext { by: BY, now: now() },
        )
        .expect("lambert.get answers")
    }

    fn stepper_calls(&self) -> usize {
        self.stepper.as_ref().expect("a stepper").calls().len()
    }

    /// Reasons on the history entries written for `node_id`.
    fn history_reasons(&self, node_id: &str) -> Vec<String> {
        self.engine
            .history()
            .recent(node_id, 100)
            .expect("history reads")
            .into_iter()
            .filter_map(|e| e.reason)
            .collect()
    }

    fn save_running(&self, run_id: &str, node_id: &str) {
        let record = RunRecord::new(run_id, node_id, node_id, now(), "someone");
        self.engine.runs().save(&record).expect("the record saves");
    }

    fn notices(&self) -> Vec<(Option<String>, RunNotice)> {
        self.notifier.notices()
    }
}

fn node_file(root: &Path, id: &str) -> PathBuf {
    root.join(".claude/lambert/nodes/demo")
        .join(format!("{id}.md"))
}

/// The run a start request began: its reply and the future that drives it.
fn started(result: Result<FrameOutcome, ToolError>) -> (Value, BoxFuture<'static, ()>) {
    match result {
        Ok(FrameOutcome::Started { reply, run }) => (reply, run),
        Ok(FrameOutcome::Done(v)) => panic!("expected a started run, got Done({v})"),
        Err(e) => panic!("the request was refused: {e:?}"),
    }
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

/// Replace `from` with `to` once in a fixture node's file.
fn edit_node(root: &Path, id: &str, from: &str, to: &str) {
    let path = node_file(root, id);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "the fixture edit must apply to {id}");
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

// ---------------------------------------------------------------------------
// Script builders
// ---------------------------------------------------------------------------

const DONE: &str = "The work is done.";

fn ok<T>(value: T) -> Result<Step<T>, StepError> {
    Ok(Step {
        value,
        cost_usd: 0.01,
    })
}

fn approach(summary: &str, touches: &[&str]) -> ApproachDraft {
    ApproachDraft {
        summary: summary.into(),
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

fn task(summary: &str, touches: &[&str]) -> Assessment {
    Assessment::Task {
        approach: approach(summary, touches),
        done_when: DONE.into(),
    }
}

fn decompose(children: Vec<ChildDraft>) -> Assessment {
    Assessment::Decompose {
        approach: None,
        children,
        semantic_conflicts: Vec::new(),
    }
}

/// A task child touching `src/<suffix>.rs` only.
fn task_child(suffix: &str) -> ChildDraft {
    ChildDraft {
        suffix: suffix.into(),
        title: format!("Task {suffix}"),
        grain: Grain::Task,
        body: format!("Body of {suffix}."),
        approach: Some(approach(
            "Do it in one pass.",
            &[&format!("src/{suffix}.rs")],
        )),
        done_when: Some(DONE.into()),
        after: Vec::new(),
        keep: None,
        replaces: Vec::new(),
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

/// A run on `demo.server` that ends proposed: one new task `cache`.
fn proposing() -> ScriptedStepper {
    ScriptedStepper::new().on_frame_node("demo.server", ok(decompose(vec![task_child("cache")])))
}

/// A run on `demo.server` that surfaces one question no ancestor answers.
fn needing_the_operator() -> ScriptedStepper {
    ScriptedStepper::new()
        .on_frame_node("demo.server", ok(fork_of(&["a", "b"])))
        .on_answer(
            "demo",
            ok(Answer::Escalate {
                reason: "Not mine to decide.".into(),
            }),
        )
}

/// A run whose first step fails.
fn failing() -> ScriptedStepper {
    ScriptedStepper::new().on_frame_node(
        "demo.server",
        Err(StepError::CliFailed("the model is down".into())),
    )
}

fn args(node_id: &str) -> Value {
    json!({ "node_id": node_id })
}

fn state_name(state: FrameRunState) -> &'static str {
    match state {
        FrameRunState::Running => "running",
        FrameRunState::Proposed => "proposed",
        FrameRunState::Applied => "applied",
        FrameRunState::NeedsOperator => "needs_operator",
        FrameRunState::Failed => "failed",
    }
}

fn job_ids(get: &Value) -> Vec<String> {
    get["mother_jobs"]
        .as_array()
        .expect("mother_jobs is a list")
        .iter()
        .map(|j| j["id"].as_str().expect("a job id").to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// L9e-1. Starting a run answers at once
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn starting_a_run_answers_running_at_once_without_polling_the_stepper() {
    let sleeper: Sleeper = Arc::new(|d| Box::pin(tokio::time::sleep(d)));
    let rig = rig(proposing().with_delay(Duration::from_secs(10), sleeper));

    let (reply, run) = started(rig.start(args("demo.server")));

    let run_id = reply["run_id"].as_str().expect("a run id").to_string();
    assert_eq!(reply, json!({ "run_id": run_id, "state": "running" }));
    assert!(
        rig.stepper.as_ref().unwrap().calls().is_empty(),
        "nothing has polled the stepper before the host drives the run"
    );
    assert_eq!(rig.record(&run_id).state, FrameRunState::Running);

    run.await;

    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    assert!(!rig.stepper.as_ref().unwrap().calls().is_empty());
}

#[tokio::test]
async fn a_started_run_is_on_record_as_running_with_who_tag_depth_and_the_subtree_it_saw() {
    let rig = rig(proposing());

    let (reply, _run) = started(rig.start(args("demo.server")));

    let record = rig.record(reply["run_id"].as_str().unwrap());
    assert_eq!(record.node_id, "demo.server");
    assert_eq!(record.state, FrameRunState::Running);
    assert_eq!(record.started_by, BY);
    assert_eq!(record.tag.as_deref(), Some(TAG));
    assert_eq!(record.depth, json!(1), "depth defaults to one level");
    assert!(!record.apply_immediately);
    assert!(record.finished_at.is_none());
    assert!(record.session_id.is_some());
    let ids: BTreeSet<&str> = record.subtree_ids.iter().map(String::as_str).collect();
    assert_eq!(
        ids,
        BTreeSet::from(["demo.server", "demo.server.api", "demo.server.store"])
    );
    assert_eq!(record.subtree_sha256.len(), 3, "one hash per subtree file");
    assert!(record
        .subtree_sha256
        .values()
        .all(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())));
}

#[tokio::test]
async fn the_requested_depth_and_apply_immediately_are_recorded() {
    let rig = rig(proposing());

    let (a, _ra) = started(rig.start(json!({ "node_id": "demo.server", "depth": 3 })));
    // A second run on the same node would collide; record the first as ended.
    let first = rig.record(a["run_id"].as_str().unwrap());
    assert_eq!(first.depth, json!(3));
    rig.engine
        .runs()
        .fail_leftovers("test over", now())
        .unwrap();

    let (b, _rb) = started(
        rig.start(json!({ "node_id": "demo.server", "depth": "all", "apply_immediately": true })),
    );
    let second = rig.record(b["run_id"].as_str().unwrap());
    assert_eq!(second.depth, json!("all"));
    assert!(second.apply_immediately);
}

// ---------------------------------------------------------------------------
// L9e-2. A run proposes, asks or fails; it writes no node file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_run_without_apply_immediately_ends_proposed_with_its_proposal_and_writes_no_node_file() {
    let rig = rig(proposing());
    let before = rig.snapshot();

    let run_id = rig.finish(args("demo.server")).await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::Proposed);
    assert!(record.failure.is_none());
    assert!(record.finished_at.is_some());
    assert!(record.proposal.is_some(), "the proposal is on the record");
    assert!(record.cost_usd > 0.0, "the run's cost is recorded");
    assert_eq!(
        changed_paths(&before, &rig.snapshot()),
        BTreeSet::new(),
        "a default run leaves every file under the root as it was"
    );
    assert_eq!(
        rig.notices(),
        vec![(
            Some(TAG.to_string()),
            RunNotice {
                run_id,
                node_id: "demo.server".into(),
                state: FrameRunState::Proposed,
                questions: 0,
            }
        )],
        "the notifier is told exactly once, with the run's tag"
    );
}

#[tokio::test]
async fn a_run_with_a_question_no_ancestor_answers_ends_needing_the_operator_and_notifies_with_the_question_count(
) {
    let rig = rig(needing_the_operator());
    let before = rig.snapshot();

    let run_id = rig.finish(args("demo.server")).await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::NeedsOperator);
    assert_eq!(record.questions.len(), 1);
    assert!(record.proposal.is_some());
    assert!(record.finished_at.is_some());
    assert_eq!(changed_paths(&before, &rig.snapshot()), BTreeSet::new());
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0.as_deref(), Some(TAG));
    assert_eq!(notices[0].1.run_id, run_id);
    assert_eq!(notices[0].1.state, FrameRunState::NeedsOperator);
    assert_eq!(notices[0].1.questions, 1);
}

#[tokio::test]
async fn a_run_whose_step_errors_ends_failed_with_a_reason_and_writes_nothing() {
    let rig = rig(failing());
    let before = rig.snapshot();

    let run_id = rig.finish(args("demo.server")).await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::Failed);
    assert!(record.failure.as_deref().is_some_and(|f| !f.is_empty()));
    assert!(record.finished_at.is_some());
    assert!(
        record.proposal.is_none(),
        "a failed run has nothing to apply"
    );
    assert_eq!(changed_paths(&before, &rig.snapshot()), BTreeSet::new());
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1.state, FrameRunState::Failed);
    assert_eq!(notices[0].1.run_id, run_id);
}

#[tokio::test]
async fn a_run_whose_stepper_has_nothing_scripted_fails_instead_of_panicking() {
    let rig = rig(ScriptedStepper::new());

    let run_id = rig.finish(args("demo.server")).await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::Failed);
    assert!(record.failure.as_deref().is_some_and(|f| !f.is_empty()));
    assert_eq!(rig.notices().len(), 1);
}

#[tokio::test]
async fn a_failing_notifier_is_noted_on_the_record_and_leaves_the_runs_state_alone() {
    let rig = build(
        |_| {},
        FakeSources::new(),
        Some(proposing()),
        RecordingNotifier::failing(),
    );

    let run_id = rig.finish(args("demo.server")).await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::Proposed);
    assert!(record.proposal.is_some());
    assert!(
        record
            .warnings
            .iter()
            .any(|w| w.contains("notifier failed")),
        "the notifier's error is a warning on the record: {:?}",
        record.warnings
    );
    assert_eq!(rig.notices().len(), 1, "it was still told only once");
}

#[tokio::test]
async fn a_run_with_apply_immediately_ends_applied_writes_its_nodes_and_notifies_once() {
    let rig = rig(proposing());

    let (reply, run) = started(rig.start(json!({
        "node_id": "demo.server",
        "apply_immediately": true,
    })));
    assert_eq!(reply["state"], "running");
    run.await;

    let run_id = reply["run_id"].as_str().unwrap();
    let record = rig.record(run_id);
    assert_eq!(record.state, FrameRunState::Applied);
    assert!(record.failure.is_none());
    assert!(record.finished_at.is_some());
    assert!(
        rig.node_file("demo.server.cache").exists(),
        "the new task is on disk"
    );
    assert!(rig.view().tree().node("demo.server.cache").is_some());
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1.state, FrameRunState::Applied);
}

// ---------------------------------------------------------------------------
// L9e-3. Applying a proposal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn applying_a_proposed_run_writes_its_proposal_without_calling_the_stepper() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;
    let calls_before = rig.stepper_calls();
    let touched: BTreeSet<String> = rig.record(&run_id).proposal.unwrap()["summary"]["tree"]
        .as_array()
        .expect("the proposal lists the nodes it touches")
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert!(touched.contains("demo.server.cache"));
    let before = rig.snapshot();

    let answer = rig.applied("demo.server", &run_id);

    assert_eq!(answer, json!({ "run_id": run_id, "state": "applied" }));
    assert_eq!(rig.stepper_calls(), calls_before, "apply never frames");
    assert_eq!(rig.record(&run_id).state, FrameRunState::Applied);
    assert!(rig.view().tree().node("demo.server.cache").is_some());
    let changed = stems(&changed_paths(&before, &rig.snapshot()));
    assert!(
        touched.is_subset(&changed),
        "every node the proposal names was written: {touched:?} vs {changed:?}"
    );
    for untouched in ["demo.client", "demo.server.api"] {
        assert_eq!(
            fs::read(rig.node_file(untouched)).unwrap(),
            before[&rig.node_file(untouched)].0,
            "{untouched} is not part of the proposal"
        );
    }
}

#[tokio::test]
async fn a_run_that_needs_the_operator_can_still_be_applied() {
    let rig = rig(needing_the_operator());
    let run_id = rig.finish(args("demo.server")).await;
    let calls_before = rig.stepper_calls();

    let answer = rig.applied("demo.server", &run_id);

    assert_eq!(answer, json!({ "run_id": run_id, "state": "applied" }));
    assert_eq!(rig.stepper_calls(), calls_before);
}

#[tokio::test]
async fn applying_after_the_subtree_changed_is_refused_as_stale_and_writes_nothing() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;
    let path = rig.node_file("demo.server.store");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("\nA hand edit after the run.\n");
    fs::write(&path, text).unwrap();
    let before = rig.snapshot();

    let err = match rig.start(json!({ "node_id": "demo.server", "apply": run_id })) {
        Ok(_) => panic!("a stale proposal was applied"),
        Err(e) => e,
    };

    assert_eq!(err.code, "proposal_stale");
    assert_eq!(
        changed_paths(&before, &rig.snapshot()),
        BTreeSet::new(),
        "nothing was written"
    );
    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
}

#[tokio::test]
async fn applying_after_a_node_was_added_to_the_subtree_is_refused_as_stale() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;
    let stray = fs::read_to_string(rig.node_file("demo.server.store"))
        .unwrap()
        .replace("demo.server.store", "demo.server.stray");
    fs::write(rig.node_file("demo.server.stray"), stray).unwrap();

    let err = rig.refused(json!({ "node_id": "demo.server", "apply": run_id }));

    assert_eq!(err.code, "proposal_stale");
    assert!(rig.view().tree().node("demo.server.cache").is_none());
}

#[tokio::test]
async fn applying_an_unknown_proposal_id_is_invalid_args() {
    let rig = rig(proposing());

    let err = rig.refused(json!({ "node_id": "demo.server", "apply": "no-such-run" }));

    assert_eq!(err.code, "invalid_args");
}

#[tokio::test]
async fn applying_a_run_that_belongs_to_another_node_is_invalid_args() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;
    let before = rig.snapshot();

    let err = rig.refused(json!({ "node_id": "demo.client", "apply": run_id }));

    assert_eq!(err.code, "invalid_args");
    assert_eq!(changed_paths(&before, &rig.snapshot()), BTreeSet::new());
    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
}

#[tokio::test]
async fn applying_a_failed_run_is_invalid_args() {
    let rig = rig(failing());
    let run_id = rig.finish(args("demo.server")).await;

    let err = rig.refused(json!({ "node_id": "demo.server", "apply": run_id }));

    assert_eq!(err.code, "invalid_args");
}

#[tokio::test]
async fn applying_a_run_that_is_still_running_is_invalid_args() {
    let rig = rig(proposing());
    let (reply, _run) = started(rig.start(args("demo.server")));

    let err = rig.refused(json!({
        "node_id": "demo.server",
        "apply": reply["run_id"],
    }));

    assert_eq!(err.code, "invalid_args");
}

#[tokio::test]
async fn applying_a_proposal_twice_is_invalid_args_the_second_time() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;
    rig.applied("demo.server", &run_id);
    let before = rig.snapshot();

    let err = rig.refused(json!({ "node_id": "demo.server", "apply": run_id }));

    assert_eq!(err.code, "invalid_args");
    assert_eq!(changed_paths(&before, &rig.snapshot()), BTreeSet::new());
}

// ---------------------------------------------------------------------------
// L9e-4. Refusals before a run starts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn framing_a_node_that_is_done_is_refused_as_already_done() {
    let rig = rig(ScriptedStepper::new());

    let err = rig.refused(args("demo.server.api"));

    assert_eq!(err.code, "already_done");
    assert!(rig.records().is_empty(), "no run was recorded");
}

#[tokio::test]
async fn framing_a_task_whose_job_succeeded_is_refused_as_already_done() {
    let rig = build(
        |_| {},
        FakeSources::new().with_job(
            job("job-ok")
                .state(JobState::Succeeded)
                .names_nodes(&["demo.client"]),
        ),
        Some(ScriptedStepper::new()),
        RecordingNotifier::new(),
    );

    let err = rig.refused(args("demo.client"));

    assert_eq!(err.code, "already_done");
    assert!(rig.records().is_empty());
}

#[tokio::test]
async fn framing_a_task_with_a_live_job_is_refused_as_job_active() {
    for state in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let rig = build(
            |_| {},
            FakeSources::new().with_job(
                job("job-1")
                    .state(state)
                    .names_nodes(&["demo.server.store"]),
            ),
            Some(ScriptedStepper::new()),
            RecordingNotifier::new(),
        );

        let err = rig.refused(args("demo.server.store"));

        assert_eq!(err.code, "job_active", "a {state:?} job is live");
        assert!(rig.records().is_empty(), "no run was recorded");
        assert!(rig.notices().is_empty());
    }
}

#[tokio::test]
async fn a_running_run_on_an_ancestor_refuses_a_new_run_and_names_the_other_runs_id() {
    let rig = rig(proposing());
    rig.save_running("other-run", "demo");

    let err = rig.refused(args("demo.server"));

    assert_eq!(err.code, "frame_run_active");
    assert_eq!(err.extra.get("run_id"), Some(&json!("other-run")));
    assert_eq!(rig.records().len(), 1, "no new run was recorded");
}

#[tokio::test]
async fn a_running_run_on_a_descendant_refuses_a_new_run_and_names_the_other_runs_id() {
    let rig = rig(proposing());
    rig.save_running("other-run", "demo.server.store");

    let err = rig.refused(args("demo.server"));

    assert_eq!(err.code, "frame_run_active");
    assert_eq!(err.extra.get("run_id"), Some(&json!("other-run")));
    assert_eq!(rig.records().len(), 1);
}

#[tokio::test]
async fn a_running_run_on_the_same_node_refuses_a_new_run_and_names_the_other_runs_id() {
    let rig = rig(proposing());
    rig.save_running("other-run", "demo.server");

    let err = rig.refused(args("demo.server"));

    assert_eq!(err.code, "frame_run_active");
    assert_eq!(err.extra.get("run_id"), Some(&json!("other-run")));
}

#[tokio::test]
async fn a_second_request_while_the_first_run_is_unfinished_is_refused_naming_the_first() {
    let rig = rig(proposing());
    let (reply, _first) = started(rig.start(args("demo.server")));

    let err = rig.refused(args("demo.server"));

    assert_eq!(err.code, "frame_run_active");
    assert_eq!(err.extra.get("run_id"), Some(&reply["run_id"]));
    assert_eq!(rig.records().len(), 1);
}

#[tokio::test]
async fn a_running_run_on_an_unrelated_node_does_not_block_a_new_run() {
    let rig = rig(proposing());
    rig.save_running("other-run", "demo.client");

    let (reply, _run) = started(rig.start(args("demo.server")));

    assert_eq!(reply["state"], "running");
}

#[tokio::test]
async fn a_finished_run_does_not_block_framing_the_same_node_again() {
    let rig =
        rig(proposing().on_frame_node("demo.server", ok(decompose(vec![task_child("queue")]))));
    let first = rig.finish(args("demo.server")).await;

    let (reply, run) = started(rig.start(args("demo.server")));
    run.await;

    assert_ne!(reply["run_id"].as_str().unwrap(), first);
    assert_eq!(rig.records().len(), 2);
}

#[tokio::test]
async fn a_typo_in_the_node_id_is_not_found_and_names_the_closest_id() {
    let rig = rig(proposing());

    let err = rig.refused(args("demo.clinet"));

    assert_eq!(err.code, "not_found");
    assert!(
        err.detail.contains("demo.client"),
        "the detail names the closest id: {}",
        err.detail
    );
    assert!(rig.records().is_empty());
}

#[tokio::test]
async fn a_node_id_nothing_resembles_is_not_found() {
    let rig = rig(proposing());

    let err = rig.refused(args("zzz-unrelated-id"));

    assert_eq!(err.code, "not_found");
    assert!(rig.records().is_empty());
}

// ---------------------------------------------------------------------------
// L9e-5. Reframing a task whose job failed
// ---------------------------------------------------------------------------

const REFRAMED: &str = "reframed after failed job job-f";

fn failed_job_on_client() -> FakeSources {
    FakeSources::new().with_job(
        job("job-f")
            .state(JobState::Failed)
            .names_nodes(&["demo.client"]),
    )
}

fn reframing_client_as_a_task() -> ScriptedStepper {
    ScriptedStepper::new().on_frame_node(
        "demo.client",
        ok(task("Retry with a smaller change.", &["src/client.rs"])),
    )
}

fn reframing_client_as_a_goal() -> ScriptedStepper {
    ScriptedStepper::new().on_frame_node(
        "demo.client",
        ok(decompose(vec![task_child("ui"), task_child("net")])),
    )
}

fn reframe_rig(stepper: ScriptedStepper) -> Rig {
    build(
        |_| {},
        failed_job_on_client(),
        Some(stepper),
        RecordingNotifier::new(),
    )
}

#[tokio::test]
async fn a_failed_task_can_be_reframed_and_keeps_its_failed_job_linked() {
    let rig = reframe_rig(reframing_client_as_a_task());
    assert_eq!(job_ids(&rig.get("demo.client")), vec!["job-f"]);

    let run_id = rig.finish(args("demo.client")).await;
    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    rig.applied("demo.client", &run_id);

    let get = rig.get("demo.client");
    assert_eq!(
        job_ids(&get),
        vec!["job-f"],
        "the failed job stays linked after the reframe"
    );
    let view = rig.view();
    let node = &view.tree().node("demo.client").unwrap().node;
    assert_eq!(node.grain, Grain::Task);
    assert_eq!(
        node.approach.as_ref().unwrap().summary,
        "Retry with a smaller change."
    );
}

#[tokio::test]
async fn a_failed_task_can_be_reframed_into_a_goal_and_keeps_its_failed_job_linked() {
    let rig = reframe_rig(reframing_client_as_a_goal());

    let run_id = rig.finish(args("demo.client")).await;
    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    rig.applied("demo.client", &run_id);

    let view = rig.view();
    let node = &view.tree().node("demo.client").unwrap().node;
    assert_eq!(node.grain, Grain::Goal);
    assert!(view.tree().node("demo.client.ui").is_some());
    assert!(view.tree().node("demo.client.net").is_some());
    assert_eq!(job_ids(&rig.get("demo.client")), vec!["job-f"]);
}

#[tokio::test]
async fn reframing_a_failed_task_tells_the_framer_about_the_failed_job() {
    let rig = reframe_rig(reframing_client_as_a_task());

    rig.finish(args("demo.client")).await;

    let calls = rig.stepper.as_ref().unwrap().calls();
    assert_eq!(calls.len(), 1);
    let failed: Vec<&str> = calls[0].2["failed_jobs"]
        .as_array()
        .expect("the step input lists failed jobs")
        .iter()
        .map(|j| j["id"].as_str().unwrap())
        .collect();
    assert_eq!(failed, vec!["job-f"]);
}

#[tokio::test]
async fn a_reframe_is_recorded_in_history_with_the_failed_job_when_the_proposal_is_applied() {
    let rig = reframe_rig(reframing_client_as_a_task());
    let run_id = rig.finish(args("demo.client")).await;
    assert!(
        rig.history_reasons("demo.client")
            .iter()
            .all(|r| !r.contains("reframed after failed job")),
        "a proposed run has not written the node, so history has no reframe yet"
    );

    rig.applied("demo.client", &run_id);

    assert!(
        rig.history_reasons("demo.client")
            .iter()
            .any(|r| r.contains(REFRAMED)),
        "history records `{REFRAMED}`: {:?}",
        rig.history_reasons("demo.client")
    );
}

#[tokio::test]
async fn a_reframe_into_a_goal_is_recorded_in_history_with_the_failed_job() {
    let rig = reframe_rig(reframing_client_as_a_goal());
    let run_id = rig.finish(args("demo.client")).await;

    rig.applied("demo.client", &run_id);

    assert!(rig
        .history_reasons("demo.client")
        .iter()
        .any(|r| r.contains(REFRAMED)));
}

#[tokio::test]
async fn a_reframe_with_apply_immediately_is_recorded_in_history_when_the_run_ends() {
    let rig = reframe_rig(reframing_client_as_a_task());

    let run_id = rig
        .finish(json!({ "node_id": "demo.client", "apply_immediately": true }))
        .await;

    assert_eq!(rig.record(&run_id).state, FrameRunState::Applied);
    assert!(
        rig.history_reasons("demo.client")
            .iter()
            .any(|r| r.contains(REFRAMED)),
        "history records `{REFRAMED}`: {:?}",
        rig.history_reasons("demo.client")
    );
    assert_eq!(job_ids(&rig.get("demo.client")), vec!["job-f"]);
}

#[tokio::test]
async fn framing_a_task_whose_job_did_not_fail_leaves_no_reframe_in_history() {
    let rig = rig(ScriptedStepper::new().on_frame_node(
        "demo.client",
        ok(task("Do it differently.", &["src/client.rs"])),
    ));
    let run_id = rig.finish(args("demo.client")).await;

    rig.applied("demo.client", &run_id);

    assert!(rig
        .history_reasons("demo.client")
        .iter()
        .all(|r| !r.contains("reframed after failed job")));
}

#[tokio::test]
async fn a_reframe_keeps_the_picks_the_task_already_records() {
    let rig = build(
        |root| {
            edit_node(
                root,
                "demo.client",
                "  committed_at: 2026-12-05\n",
                "  committed_at: 2026-12-05\n  pick_reason:\n    - question: Which store engine?\n      chose: sqlite\n      rejected: [files]\n      reason: One file, no server.\n      at: 2026-12-06\n",
            );
        },
        failed_job_on_client(),
        Some(reframing_client_as_a_task()),
        RecordingNotifier::new(),
    );
    let run_id = rig.finish(args("demo.client")).await;

    rig.applied("demo.client", &run_id);

    let view = rig.view();
    let approach = view
        .tree()
        .node("demo.client")
        .unwrap()
        .node
        .approach
        .clone()
        .expect("the reframed task has an approach");
    assert_eq!(approach.summary, "Retry with a smaller change.");
    assert_eq!(approach.pick_reason.len(), 1, "the earlier pick survives");
    assert_eq!(approach.pick_reason[0].chose, "sqlite");
}

/// A sibling that read `demo.client` when it committed its own approach.
fn store_reads_client(root: &Path) {
    edit_node(
        root,
        "demo.server.store",
        "constraints_read: [demo]",
        "constraints_read: [demo, demo.client]",
    );
}

#[tokio::test]
async fn a_sibling_that_read_a_reframed_approach_is_flagged_approach_changed_upstream_without_being_edited(
) {
    let rig = build(
        store_reads_client,
        failed_job_on_client(),
        Some(reframing_client_as_a_task()),
        RecordingNotifier::new(),
    );
    let reasons = |rig: &Rig| {
        rig.view()
            .attention()
            .get("demo.server.store")
            .cloned()
            .unwrap_or_default()
    };
    assert!(
        !reasons(&rig).contains(&Reason::ApproachChangedUpstream),
        "nothing has changed upstream yet"
    );
    let store_before = fs::read(rig.node_file("demo.server.store")).unwrap();
    let run_id = rig.finish(args("demo.client")).await;
    rig.applied("demo.client", &run_id);

    assert!(
        reasons(&rig).contains(&Reason::ApproachChangedUpstream),
        "the sibling's reads are now out of date: {:?}",
        reasons(&rig)
    );
    assert_eq!(
        fs::read(rig.node_file("demo.server.store")).unwrap(),
        store_before,
        "the sibling's file was not edited"
    );
}

// ---------------------------------------------------------------------------
// L9e-6. lambert.get shows the latest run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lambert_get_shows_a_run_in_progress_as_running_with_no_finish_time() {
    let rig = rig(proposing());
    let (reply, _run) = started(rig.start(args("demo.server")));

    let get = rig.get("demo.server");

    let run = &get["frame_run"];
    assert_eq!(run["run_id"], reply["run_id"]);
    assert_eq!(run["state"], "running");
    assert!(run["started_at"].is_string());
    assert!(run["finished_at"].is_null());
    assert!(run.get("proposal").is_none_or(Value::is_null));
}

#[tokio::test]
async fn lambert_get_shows_a_proposed_run_with_its_proposal_summary() {
    let rig = rig(proposing());
    let run_id = rig.finish(args("demo.server")).await;

    let get = rig.get("demo.server");

    let run = &get["frame_run"];
    assert_eq!(run["run_id"], run_id.as_str());
    assert_eq!(run["state"], "proposed");
    assert!(run["started_at"].is_string());
    assert!(run["finished_at"].is_string());
    assert!(
        run["proposal"]["summary"].is_object(),
        "the proposal's summary is shown: {run}"
    );
    assert!(run.get("questions").is_none_or(|q| q.is_null()));
}

#[tokio::test]
async fn lambert_get_shows_the_questions_of_a_run_that_needs_the_operator() {
    let rig = rig(needing_the_operator());
    let run_id = rig.finish(args("demo.server")).await;

    let get = rig.get("demo.server");

    let run = &get["frame_run"];
    assert_eq!(run["run_id"], run_id.as_str());
    assert_eq!(run["state"], "needs_operator");
    assert_eq!(run["questions"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn lambert_get_shows_why_the_latest_run_failed_as_a_failed_state() {
    let rig = rig(failing());
    let run_id = rig.finish(args("demo.server")).await;

    let get = rig.get("demo.server");

    assert_eq!(get["frame_run"]["run_id"], run_id.as_str());
    assert_eq!(get["frame_run"]["state"], "failed");
    assert!(get["frame_run"]["finished_at"].is_string());
}

// ---------------------------------------------------------------------------
// L9e-7. No stepper, and a crate that spawns nothing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn framing_with_no_stepper_configured_is_not_supported() {
    let rig = rig_without_stepper();

    let err = rig.refused(args("demo.server"));

    assert_eq!(err.code, "not_supported");
    assert!(
        err.detail.contains("no framer stepper is configured"),
        "{}",
        err.detail
    );
    assert!(rig.records().is_empty());
}

#[tokio::test]
async fn with_no_stepper_a_missing_node_is_still_not_found() {
    let rig = rig_without_stepper();

    assert_eq!(rig.refused(args("demo.clinet")).code, "not_found");
}

#[tokio::test]
async fn with_no_stepper_a_done_node_is_still_already_done() {
    let rig = rig_without_stepper();

    assert_eq!(rig.refused(args("demo.server.api")).code, "already_done");
}

#[tokio::test]
async fn with_no_stepper_a_task_with_a_live_job_is_still_job_active() {
    let rig = build(
        |_| {},
        FakeSources::new().with_job(
            job("job-1")
                .state(JobState::Running)
                .names_nodes(&["demo.server.store"]),
        ),
        None,
        RecordingNotifier::new(),
    );

    assert_eq!(rig.refused(args("demo.server.store")).code, "job_active");
}

#[tokio::test]
async fn with_no_stepper_a_node_with_a_running_run_is_still_frame_run_active() {
    let rig = rig_without_stepper();
    rig.save_running("other-run", "demo");

    assert_eq!(rig.refused(args("demo.server")).code, "frame_run_active");
}

#[test]
fn the_library_spawns_no_task_or_process_and_names_no_host() {
    fn walk(dir: &Path, hits: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, hits);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            for (n, line) in text.lines().enumerate() {
                let lower = line.to_lowercase();
                let forbidden = ["tokio::spawn", "std::process", "command::new", "nostromo"];
                for word in forbidden {
                    if lower.contains(word) {
                        hits.push(format!("{}:{}: {word}", path.display(), n + 1));
                    }
                }
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut hits = Vec::new();
    walk(&src, &mut hits);
    assert!(hits.is_empty(), "forbidden in lambert-core: {hits:#?}");
}

// ---------------------------------------------------------------------------
// L9e-8. Invalid arguments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_arguments_are_refused_as_invalid_args_and_create_no_run() {
    let cases = [
        (
            "an unknown key",
            json!({ "node_id": "demo.server", "bogus": 1 }),
        ),
        (
            "depth zero",
            json!({ "node_id": "demo.server", "depth": 0 }),
        ),
        (
            "a negative depth",
            json!({ "node_id": "demo.server", "depth": -1 }),
        ),
        (
            "a fractional depth",
            json!({ "node_id": "demo.server", "depth": 1.5 }),
        ),
        (
            "a depth word other than all",
            json!({ "node_id": "demo.server", "depth": "deep" }),
        ),
        (
            "a boolean depth",
            json!({ "node_id": "demo.server", "depth": true }),
        ),
        ("no node_id", json!({ "depth": 1 })),
        ("a node_id that is not a string", json!({ "node_id": 5 })),
        (
            "an apply_immediately that is not a boolean",
            json!({ "node_id": "demo.server", "apply_immediately": "yes" }),
        ),
        (
            "an apply that is not a string",
            json!({ "node_id": "demo.server", "apply": 5 }),
        ),
        (
            "apply together with depth",
            json!({ "node_id": "demo.server", "apply": "run-1", "depth": 1 }),
        ),
        (
            "apply together with apply_immediately",
            json!({ "node_id": "demo.server", "apply": "run-1", "apply_immediately": true }),
        ),
        (
            "apply together with apply_immediately false",
            json!({ "node_id": "demo.server", "apply": "run-1", "apply_immediately": false }),
        ),
        ("arguments that are not an object", json!("demo.server")),
    ];
    let rig = rig(proposing());

    for (what, case) in cases {
        let err = rig.refused(case);
        assert_eq!(err.code, "invalid_args", "{what}");
    }

    assert!(rig.records().is_empty(), "no run record was created");
    assert!(rig.notices().is_empty());
    assert_eq!(rig.stepper_calls(), 0);
}

// ---------------------------------------------------------------------------
// L9e-11. The session log brackets the run
// ---------------------------------------------------------------------------

/// The log starts with `RunStarted` (index 0) and ends with the one
/// `RunEnded`, which carries the final state and cost.
fn assert_bracketed(rig: &Rig, run_id: &str, expected: FrameRunState) -> Vec<Event> {
    let record = rig.record(run_id);
    assert_eq!(record.state, expected);
    let events = rig.events(run_id);
    let first = events.first().expect("the session has events");
    assert_eq!(first.event_type, EventType::RunStarted);
    assert_eq!(first.index, 0);
    assert_eq!(first.payload["run_id"], run_id);
    assert_eq!(first.payload["node_id"], record.node_id.as_str());
    assert_eq!(first.payload["depth"], record.depth);
    assert_eq!(first.payload["apply_immediately"], record.apply_immediately);
    let last = events.last().unwrap();
    assert_eq!(last.event_type, EventType::RunEnded, "RunEnded is last");
    assert_eq!(last.payload["run_id"], run_id);
    assert_eq!(last.payload["state"], state_name(expected));
    assert!(
        (last.payload["cost_usd"].as_f64().unwrap() - record.cost_usd).abs() < 1e-9,
        "RunEnded carries the run's cost"
    );
    for kind in [EventType::RunStarted, EventType::RunEnded] {
        assert_eq!(
            events.iter().filter(|e| e.event_type == kind).count(),
            1,
            "{kind:?} appears once"
        );
    }
    events
}

#[tokio::test]
async fn a_proposed_runs_session_log_starts_with_run_started_and_ends_with_run_ended() {
    let rig = rig(proposing());

    let run_id = rig.finish(args("demo.server")).await;

    let events = assert_bracketed(&rig, &run_id, FrameRunState::Proposed);
    assert!(
        events.len() > 2,
        "the framer's own events sit between the two"
    );
    assert!(events
        .last()
        .unwrap()
        .payload
        .get("failure")
        .is_none_or(Value::is_null));
}

#[tokio::test]
async fn a_runs_session_log_records_apply_immediately_in_run_started() {
    let rig = rig(proposing());

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "apply_immediately": true }))
        .await;

    let events = assert_bracketed(&rig, &run_id, FrameRunState::Applied);
    assert_eq!(events[0].payload["apply_immediately"], true);
}

#[tokio::test]
async fn a_needs_operator_runs_session_log_starts_with_run_started_and_ends_with_run_ended() {
    let rig = rig(needing_the_operator());

    let run_id = rig.finish(args("demo.server")).await;

    assert_bracketed(&rig, &run_id, FrameRunState::NeedsOperator);
}

#[tokio::test]
async fn a_failed_runs_session_log_starts_with_run_started_and_ends_with_run_ended_naming_the_failure(
) {
    let rig = rig(failing());

    let run_id = rig.finish(args("demo.server")).await;

    let events = assert_bracketed(&rig, &run_id, FrameRunState::Failed);
    let failure = rig.record(&run_id).failure.expect("a failure reason");
    assert_eq!(events.last().unwrap().payload["failure"], failure.as_str());
}

// ---------------------------------------------------------------------------
// Review follow-ups: runs that cannot be applied, abandoned or raced
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_apply_immediately_run_that_needs_the_operator_keeps_its_questions_but_stores_no_proposal(
) {
    let rig = rig(needing_the_operator());

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "apply_immediately": true }))
        .await;

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::NeedsOperator);
    assert_eq!(record.questions.len(), 1);
    assert!(
        record.proposal.is_none(),
        "what was written as the run went cannot be applied again"
    );
    assert_eq!(
        rig.refused(json!({ "node_id": "demo.server", "apply": run_id }))
            .code,
        "invalid_args"
    );
    assert_bracketed(&rig, &run_id, FrameRunState::NeedsOperator);
    assert_eq!(rig.notices().len(), 1);
}

#[tokio::test]
async fn a_run_dropped_before_it_finished_is_failed_and_the_operator_is_told_once() {
    let rig = rig(proposing());
    let (reply, run) = started(rig.start(args("demo.server")));
    let run_id = reply["run_id"].as_str().unwrap().to_string();

    drop(run);

    let record = rig.record(&run_id);
    assert_eq!(record.state, FrameRunState::Failed);
    assert!(record.failure.is_some());
    assert!(record.finished_at.is_some());
    let notices = rig.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1.run_id, run_id);
    assert_eq!(notices[0].1.state, FrameRunState::Failed);
    assert_eq!(
        rig.events(&run_id).last().map(|e| e.event_type),
        Some(EventType::RunEnded)
    );
    assert_eq!(
        rig.start(args("demo.server")).map(|_| ()).err(),
        None,
        "a dropped run no longer blocks the node"
    );
}

#[tokio::test]
async fn a_node_edited_before_the_run_is_first_polled_does_not_make_its_proposal_stale() {
    let rig = rig(proposing());
    let (reply, run) = started(rig.start(args("demo.server")));
    let run_id = reply["run_id"].as_str().unwrap().to_string();

    edit_node(
        rig.root.path(),
        "demo.server.store",
        "# Store",
        "# Store\n\nAn operator's note.",
    );
    run.await;

    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    rig.applied("demo.server", &run_id);
    assert!(rig.node_file("demo.server.cache").exists());
}
