#![cfg(feature = "test-support")]
//! The framer end to end over the real steppers (L10c), stated as tests.
//!
//! `FrameEngine` is built with a `ClaudeStepper` and a `ClaudeSummarizer`
//! that share one `FakeRunner`: a FIFO of canned CLI envelopes. The tests
//! drive a `lambert.frame` run on the `framer` fixture and read the outcome
//! from outside: the run record, the notifier, the files on disk and the specs
//! the runner received. Nothing starts a process. Everything is synthetic.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use futures::future::BoxFuture;
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::events::schema::EventType;
use lambert_core::framer::claude::ClaudeStepper;
use lambert_core::framer::fake::RecordingNotifier;
use lambert_core::framer::runner::{claude_json, FakeRunner, RunSpec};
use lambert_core::framer::summarizer::ClaudeSummarizer;
use lambert_core::framer::{FrameEngine, FrameOutcome, FrameStepper};
use lambert_core::ops::ToolError;
use lambert_core::runs::RunRecord;
use lambert_core::status::FrameRunState;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 15, 30, 0).unwrap()
}

const BY: &str = "tester";
const TAG: &str = "tag-1";
const PROSE: &str = "Earlier the team chose a single pass and settled the storage question.";

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Arc<Engine>,
    sources: Arc<FakeSources>,
    runner: Arc<FakeRunner>,
    notifier: Arc<RecordingNotifier>,
    frame: FrameEngine,
}

fn rig(settings: LambertSettings) -> Rig {
    let root = copy_fixture("framer");
    let state = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: settings.clone(),
        })
        .expect("the engine opens"),
    );
    let sources = Arc::new(FakeSources::new());
    engine.read_view(&*sources).expect("a read view");
    let runner = Arc::new(FakeRunner::new());
    let stepper = Arc::new(ClaudeStepper::new(
        runner.clone(),
        &settings,
        root.path().to_path_buf(),
    ));
    let summarizer = Arc::new(ClaudeSummarizer::new(
        runner.clone(),
        &settings,
        root.path().to_path_buf(),
    ));
    let notifier = Arc::new(RecordingNotifier::new());
    let frame = FrameEngine::new(
        engine.clone(),
        Some(stepper as Arc<dyn FrameStepper>),
        notifier.clone(),
        Some(summarizer),
        settings,
    );
    Rig {
        root,
        _state: state,
        engine,
        sources,
        runner,
        notifier,
        frame,
    }
}

impl Rig {
    fn start(&self, args: Value) -> Result<FrameOutcome, ToolError> {
        self.frame.frame(self.sources.clone(), &args, BY, Some(TAG))
    }

    async fn finish(&self, args: Value) -> String {
        let (reply, run) = started(self.start(args));
        run.await;
        reply["run_id"].as_str().expect("a run id").to_string()
    }

    fn record(&self, run_id: &str) -> RunRecord {
        self.engine
            .runs()
            .load(run_id)
            .expect("the run store reads")
            .unwrap_or_else(|| panic!("no run record {run_id}"))
    }

    fn snapshot(&self) -> Snap {
        self.engine.read_view(&*self.sources).expect("a read view");
        snapshot(self.root.path())
    }

    fn node_file(&self, id: &str) -> PathBuf {
        self.root
            .path()
            .join(".claude/lambert/nodes/demo")
            .join(format!("{id}.md"))
    }

    /// Queue what the CLI prints for a `frame_node` step.
    fn push_step(&self, answer: Value) {
        self.runner
            .push_stdout(Some(0), &claude_json(json!({ "assessment": answer }), 0.02));
    }

    /// Queue what the CLI prints for a summary.
    fn push_summary(&self, prose: &str) {
        self.runner.push_stdout(
            Some(0),
            &json!({
                "type": "result", "is_error": false, "subtype": "success",
                "result": prose, "total_cost_usd": 0.03,
            })
            .to_string(),
        );
    }

    fn summary_specs(&self) -> Vec<RunSpec> {
        self.runner
            .specs()
            .into_iter()
            .filter(|s| !s.args.iter().any(|a| a == "--json-schema"))
            .collect()
    }

    fn step_specs(&self) -> Vec<RunSpec> {
        self.runner
            .specs()
            .into_iter()
            .filter(|s| s.args.iter().any(|a| a == "--json-schema"))
            .collect()
    }
}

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

fn task_child(suffix: &str, touches: &str) -> Value {
    json!({
        "suffix": suffix,
        "title": format!("Task {suffix}"),
        "grain": "task",
        "body": format!("Body of {suffix}."),
        "approach": {
            "summary": "Do it in one pass.",
            "commits_to": ["one pass"],
            "touches": [touches],
            "interfaces": { "changes": [], "uses": [] },
            "estimated_lines": 40,
        },
        "done_when": "The work is done.",
    })
}

fn goal_child(suffix: &str) -> Value {
    json!({
        "suffix": suffix,
        "title": format!("Goal {suffix}"),
        "grain": "goal",
        "body": format!("Body of {suffix}."),
    })
}

fn decompose(children: Vec<Value>) -> Value {
    json!({ "kind": "decompose", "children": children })
}

fn task_answer(touches: &str) -> Value {
    json!({
        "kind": "task",
        "approach": {
            "summary": "Do it in one pass.",
            "commits_to": ["one pass"],
            "touches": [touches],
            "interfaces": { "changes": [], "uses": [] },
            "estimated_lines": 40,
        },
        "done_when": "The work is done.",
    })
}

fn proposed_ids(record: &RunRecord) -> BTreeSet<String> {
    record.proposal.as_ref().expect("a proposal")["summary"]["tree"]
        .as_array()
        .expect("the proposal lists its nodes")
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// L10c-2. A run over the real stepper proposes, then applies
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_run_over_the_claude_stepper_ends_proposed_with_the_decomposition_and_one_notice() {
    let rig = rig(LambertSettings::default());
    rig.push_step(decompose(vec![
        task_child("fresh", "src/a.rs"),
        task_child("fresher", "src/b.rs"),
    ]));

    let run_id = rig.finish(json!({ "node_id": "demo", "depth": 1 })).await;

    let record = rig.record(&run_id);
    assert_eq!(
        record.state,
        FrameRunState::Proposed,
        "{:?}",
        record.failure
    );
    let ids = proposed_ids(&record);
    assert!(ids.contains("demo.fresh"), "{ids:?}");
    assert!(ids.contains("demo.fresher"), "{ids:?}");
    let notices = rig.notifier.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1.state, FrameRunState::Proposed);
    assert_eq!(rig.runner.specs().len(), 1, "one step, no summary");
}

#[tokio::test]
async fn a_proposed_run_writes_no_node_file_until_it_is_applied() {
    let rig = rig(LambertSettings::default());
    let before = rig.snapshot();
    rig.push_step(decompose(vec![
        task_child("fresh", "src/a.rs"),
        task_child("fresher", "src/b.rs"),
    ]));

    let run_id = rig.finish(json!({ "node_id": "demo", "depth": 1 })).await;

    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    assert!(!rig.node_file("demo.fresh").exists());
    assert!(!rig.node_file("demo.fresher").exists());
    let after = rig.snapshot();
    for (path, value) in &before {
        if path.extension().is_some_and(|e| e == "md") {
            assert_eq!(after.get(path), Some(value), "{path:?} changed");
        }
    }
    let new_nodes: Vec<_> = after
        .keys()
        .filter(|p| !before.contains_key(*p) && p.to_string_lossy().contains("/nodes/"))
        .collect();
    assert!(new_nodes.is_empty(), "{new_nodes:?}");
}

#[tokio::test]
async fn applying_a_run_made_by_the_claude_stepper_writes_its_children_without_calling_the_cli() {
    let rig = rig(LambertSettings::default());
    rig.push_step(decompose(vec![
        task_child("fresh", "src/a.rs"),
        task_child("fresher", "src/b.rs"),
    ]));
    let run_id = rig.finish(json!({ "node_id": "demo", "depth": 1 })).await;
    let runs_before = rig.runner.specs().len();

    let answer = match rig.start(json!({ "node_id": "demo", "apply": run_id })) {
        Ok(FrameOutcome::Done(v)) => v,
        Ok(FrameOutcome::Started { .. }) => panic!("an apply must not start a run"),
        Err(e) => panic!("the apply was refused: {e:?}"),
    };

    assert_eq!(answer, json!({ "run_id": run_id, "state": "applied" }));
    assert!(rig.node_file("demo.fresh").exists());
    assert!(rig.node_file("demo.fresher").exists());
    assert_eq!(rig.record(&run_id).state, FrameRunState::Applied);
    assert_eq!(rig.runner.specs().len(), runs_before, "apply never frames");
}

// ---------------------------------------------------------------------------
// L10c-3. A long lineage is summarised by the real summarizer
// ---------------------------------------------------------------------------

fn tiny_threshold() -> LambertSettings {
    LambertSettings {
        framer_context_threshold_tokens: 1,
        ..LambertSettings::default()
    }
}

/// `demo.server` -> goal `web` (step 1), then `web` judged a task (step 2).
/// The loop asks for the summary of the lineage alongside the step on `web`
/// (the two run concurrently, the step first), so the summary is the third
/// canned answer.
fn queue_server_run(rig: &Rig) {
    rig.push_step(decompose(vec![goal_child("web")]));
    rig.push_step(task_answer("src/web.rs"));
    rig.push_summary(PROSE);
}

#[tokio::test]
async fn a_lineage_over_the_threshold_is_summarised_by_one_plain_text_run_and_the_run_still_proposes(
) {
    let rig = rig(tiny_threshold());
    queue_server_run(&rig);

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "depth": "all" }))
        .await;

    let record = rig.record(&run_id);
    assert_eq!(
        record.state,
        FrameRunState::Proposed,
        "{:?}",
        record.failure
    );
    let summaries = rig.summary_specs();
    assert_eq!(summaries.len(), 1, "exactly one summary run");
    assert_eq!(rig.step_specs().len(), 2, "two framing steps");
    assert_eq!(rig.runner.specs().len(), 3);
    assert!(proposed_ids(&record).contains("demo.server.web"));
    assert_eq!(rig.notifier.notices().len(), 1);
}

#[tokio::test]
async fn the_summary_run_is_toolless_and_budgeted_and_sees_the_lineage_events() {
    let rig = rig(tiny_threshold());
    queue_server_run(&rig);

    rig.finish(json!({ "node_id": "demo.server", "depth": "all" }))
        .await;

    let summaries = rig.summary_specs();
    let spec = &summaries[0];
    let at = spec.args.iter().position(|a| a == "--tools").unwrap();
    assert_eq!(spec.args[at + 1], "");
    assert!(spec.args.iter().any(|a| a == "--max-budget-usd"));
    assert!(
        spec.stdin
            .lines()
            .any(|l| l.contains("demo.server") && l.contains("session_id")),
        "stdin carries the lineage's events: {}",
        spec.stdin
    );
}

#[tokio::test]
async fn the_summary_is_recorded_in_the_session_with_the_prose_the_cli_returned() {
    let rig = rig(tiny_threshold());
    queue_server_run(&rig);

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "depth": "all" }))
        .await;

    let session = rig.record(&run_id).session_id.expect("a session");
    let events = rig.engine.events().read_session(&session).unwrap();
    let created: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == EventType::LineageSummaryCreated)
        .collect();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].payload["content"], json!(PROSE));
}

#[tokio::test]
async fn a_failing_summary_run_does_not_fail_the_framing_run() {
    let rig = rig(tiny_threshold());
    rig.push_step(decompose(vec![goal_child("web")]));
    rig.push_step(task_answer("src/web.rs"));
    rig.runner.push_stdout(Some(1), "boom");

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "depth": "all" }))
        .await;

    let record = rig.record(&run_id);
    assert_eq!(
        record.state,
        FrameRunState::Proposed,
        "{:?}",
        record.failure
    );
    assert!(
        record
            .warnings
            .iter()
            .any(|w| w.starts_with("lineage_summary_skipped")),
        "{:?}",
        record.warnings
    );
    assert_eq!(rig.summary_specs().len(), 1, "the summary is not retried");
}

#[tokio::test]
async fn a_lineage_under_the_threshold_starts_no_summary_run() {
    let rig = rig(LambertSettings::default());
    rig.push_step(decompose(vec![goal_child("web")]));
    rig.push_step(task_answer("src/web.rs"));

    let run_id = rig
        .finish(json!({ "node_id": "demo.server", "depth": "all" }))
        .await;

    assert_eq!(rig.record(&run_id).state, FrameRunState::Proposed);
    assert!(rig.summary_specs().is_empty());
}
