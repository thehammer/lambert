//! The framer's lineage hooks (L9f), stated as tests.
//!
//! The default run hooks notice when a root's requirements changed since it
//! was last framed (a new epoch), and condense a long lineage into a summary
//! before a step runs. The tests run the loop on the `framer` fixture (root
//! `demo`, a PRD under `docs/prds`) with `run::default_hooks`, seed earlier
//! sessions through the event store, and read the outcome from outside: the
//! session's events, the nodes' lineage, the files on disk, the board's
//! attention and the inputs the stepper saw.
//!
//! The root's body fingerprint is the lowercase hex SHA-256 of the bytes after
//! the closing front-matter fence.
//!
//! These tests use the `framer::fake` doubles: run them with
//! `--features test-support`.

mod common;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::events::schema::{Event, EventType};
use lambert_core::events::summarize::{SummarizeError, Summarized, Summarizer};
use lambert_core::framer::draft::Draft;
use lambert_core::framer::fake::{ScriptedStepper, StepKind};
use lambert_core::framer::proposal;
use lambert_core::framer::run::{self, run_frame, RunContext, RunResult};
use lambert_core::framer::{
    ApproachDraft, Assessment, ChildDraft, FrameStepper, InterfacesDraft, Step, StepError,
};
use lambert_core::runs::RunRecord;
use lambert_core::schema::{Grain, Node};
use lambert_core::status::{FrameRunState, Reason};
use lambert_core::validate::{split, Split};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 15, 30, 0).unwrap()
}

/// The session an earlier framing run left behind.
const PRIOR: &str = "prior-session";

/// A goal under the root whose lineage is an earlier epoch (0), anchored at
/// event 1 of the prior session.
const LEGACY_NODE: &str = "---\n\
node_id: demo.legacy\n\
title: Legacy goal\n\
grain: goal\n\
status: framing\n\
parent_id: demo\n\
lineage:\n  session_id: prior-session\n  event_index: 1\n  epoch: 0\n\
created: 2026-12-03\n\
updated: 2026-12-03\n\
---\n\
# Legacy goal\n";

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Arc<Engine>,
    sources: Arc<FakeSources>,
    session: String,
}

fn rig() -> Rig {
    let root = copy_fixture("framer");
    fs::write(
        root.path()
            .join(".claude/lambert/nodes/demo/demo.legacy.md"),
        LEGACY_NODE,
    )
    .unwrap();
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

    fn root_file(&self) -> std::path::PathBuf {
        self.root.path().join("docs/prds/demo.md")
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

    /// An earlier session in which the root was framed (event 0, carrying
    /// `sha`) and the legacy node was created (event 1).
    fn seed_prior_framing(&self, sha: &str) {
        let at = now() - Duration::days(1);
        let store = self.engine.events();
        store
            .append(
                PRIOR,
                EventType::NodeCreated,
                json!({
                    "node_id": "demo", "parent_id": null, "grain": "goal",
                    "title": "Demo widget line", "prd_body_sha256": sha,
                }),
                at,
            )
            .unwrap();
        store
            .append(
                PRIOR,
                EventType::NodeCreated,
                json!({
                    "node_id": "demo.legacy", "parent_id": "demo", "grain": "goal",
                    "title": "Legacy goal",
                }),
                at,
            )
            .unwrap();
    }

    fn seed_revision(&self, epoch: u32) {
        self.engine
            .events()
            .append(
                PRIOR,
                EventType::RequirementsRevised,
                json!({ "root_id": "demo", "epoch": epoch, "change_summary": "Scope moved." }),
                now() - Duration::hours(12),
            )
            .unwrap();
    }
}

fn sha_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The fingerprint of the root file's body as it is on disk now.
fn current_body_sha(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    let Split::Block { body_start, .. } = split(&bytes) else {
        panic!("the root has front matter");
    };
    sha_hex(&String::from_utf8_lossy(&bytes[body_start..]))
}

fn settings_with_threshold(tokens: u64) -> LambertSettings {
    LambertSettings {
        framer_context_threshold_tokens: tokens,
        ..LambertSettings::default()
    }
}

fn cx(
    rig: &Rig,
    stepper: &Arc<ScriptedStepper>,
    target: &str,
    depth: Option<u32>,
    summarizer: Option<Arc<dyn Summarizer>>,
    settings: LambertSettings,
) -> RunContext {
    let stepper: Arc<dyn FrameStepper> = stepper.clone();
    RunContext {
        engine: rig.engine.clone(),
        sources: rig.sources.clone(),
        stepper,
        hooks: run::default_hooks(summarizer, &settings),
        settings,
        run_id: "run-1".into(),
        session_id: rig.session.clone(),
        target: target.into(),
        depth,
        apply_immediately: false,
        by: "tester".into(),
    }
}

// ---------------------------------------------------------------------------
// Script builders
// ---------------------------------------------------------------------------

fn ok<T>(value: T) -> Result<Step<T>, StepError> {
    Ok(Step {
        value,
        cost_usd: 0.01,
    })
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

fn decompose(children: Vec<ChildDraft>) -> Assessment {
    Assessment::Decompose {
        approach: None,
        children,
        semantic_conflicts: Vec::new(),
    }
}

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

fn task_child(suffix: &str) -> ChildDraft {
    ChildDraft {
        grain: Grain::Task,
        approach: Some(approach(&[&format!("src/{suffix}.rs")])),
        done_when: Some("The work is done.".into()),
        title: format!("Task {suffix}"),
        ..goal_child(suffix)
    }
}

fn task_assessment() -> Assessment {
    Assessment::Task {
        approach: approach(&["src/web.rs"]),
        done_when: "The work is done.".into(),
    }
}

/// `demo.server` -> goals `web`; `web` -> goal `deep`; `deep` -> task `page`.
fn nested_script() -> Arc<ScriptedStepper> {
    Arc::new(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", ok(decompose(vec![goal_child("deep")])))
            .on_frame_node(
                "demo.server.web.deep",
                ok(decompose(vec![task_child("page")])),
            ),
    )
}

/// `demo.server` -> goal `web`, which is judged a task: one framed node with
/// lineage, and nothing below it.
fn single_lineage_script() -> Arc<ScriptedStepper> {
    Arc::new(
        ScriptedStepper::new()
            .on_frame_node("demo.server", ok(decompose(vec![goal_child("web")])))
            .on_frame_node("demo.server.web", ok(task_assessment())),
    )
}

fn root_script() -> Arc<ScriptedStepper> {
    Arc::new(ScriptedStepper::new().on_frame_node(
        "demo",
        ok(decompose(vec![task_child("fresh"), task_child("fresher")])),
    ))
}

// ---------------------------------------------------------------------------
// Doubles and readers
// ---------------------------------------------------------------------------

const PROSE: &str = "Earlier the team chose a single pass and settled the storage question.";

struct FakeSummarizer {
    calls: AtomicUsize,
    fail: bool,
}

impl FakeSummarizer {
    fn answering() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail: false,
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail: true,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Summarizer for FakeSummarizer {
    async fn summarize(
        &self,
        _events: &[Event],
        _budget_usd: f64,
    ) -> Result<Summarized, SummarizeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(SummarizeError::Failed("the model is unavailable".into()));
        }
        Ok(Summarized {
            content: PROSE.into(),
            cost_usd: 0.05,
        })
    }
}

fn draft_of(result: &RunResult) -> &Draft {
    result.draft.as_ref().expect("the run carries its draft")
}

fn node_in<'a>(result: &'a RunResult, id: &str) -> &'a Node {
    draft_of(result)
        .node(id)
        .unwrap_or_else(|| panic!("{id} is not in the draft"))
}

fn assert_proposed(result: &RunResult) {
    assert_eq!(
        result.state,
        FrameRunState::Proposed,
        "the run ended {:?}, failure {:?}",
        result.state,
        result.failure
    );
}

fn events_of_type(events: &[Event], t: EventType) -> Vec<&Event> {
    events.iter().filter(|e| e.event_type == t).collect()
}

fn frame_calls(stepper: &ScriptedStepper, id: &str) -> Vec<Value> {
    stepper
        .calls()
        .into_iter()
        .filter(|(kind, node, _)| *kind == StepKind::FrameNode && node == id)
        .map(|(_, _, input)| input)
        .collect()
}

fn lineage_skipped(result: &RunResult) -> Vec<&String> {
    result
        .warnings
        .iter()
        .filter(|w| w.starts_with("lineage_summary_skipped"))
        .collect()
}

fn apply_proposal(rig: &Rig, result: &RunResult) -> View {
    let start = Draft::from_view(&rig.view(), "demo").expect("a draft on the target");
    let mut record = RunRecord::new("run-1", "demo", "demo", now(), "tester");
    record.subtree_sha256 = start.subtree_sha256().clone();
    record.subtree_ids = start.subtree().iter().cloned().collect();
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
// L9f-1. A changed root body starts a new epoch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn framing_a_root_whose_body_changed_since_it_was_last_framed_records_one_requirements_revision(
) {
    let rig = rig();
    rig.seed_prior_framing(&sha_hex("# Demo\n\nThe old requirements.\n"));
    let stepper = root_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    let events = rig.events();
    let revised = events_of_type(&events, EventType::RequirementsRevised);
    assert_eq!(revised.len(), 1, "{events:?}");
    assert_eq!(revised[0].payload["root_id"], json!("demo"));
    assert_eq!(revised[0].payload["epoch"], json!(1));
    assert!(
        revised[0].payload["change_summary"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "the revision says what changed: {}",
        revised[0].payload
    );
}

#[tokio::test]
async fn every_node_a_run_creates_after_a_revision_carries_the_new_epoch() {
    let rig = rig();
    rig.seed_prior_framing(&sha_hex("# Demo\n\nThe old requirements.\n"));
    let stepper = root_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    for id in ["demo.fresh", "demo.fresher"] {
        let lineage = node_in(&result, id)
            .lineage
            .as_ref()
            .unwrap_or_else(|| panic!("{id} has no lineage"));
        assert_eq!(lineage.epoch, 1, "{id}");
    }
}

#[tokio::test]
async fn applying_a_run_that_revised_the_requirements_mirrors_the_epoch_in_the_root_file() {
    let rig = rig();
    rig.seed_prior_framing(&sha_hex("# Demo\n\nThe old requirements.\n"));
    let stepper = root_script();
    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;
    assert_proposed(&result);
    assert!(
        !fs::read_to_string(rig.root_file())
            .unwrap()
            .contains("current_epoch"),
        "the run itself writes nothing"
    );

    apply_proposal(&rig, &result);

    let text = fs::read_to_string(rig.root_file()).unwrap();
    assert!(text.contains("current_epoch: 1"), "{text}");
}

#[tokio::test]
async fn after_a_revision_the_board_marks_older_lineage_nodes_superseded_but_not_hand_made_ones() {
    let rig = rig();
    rig.seed_prior_framing(&sha_hex("# Demo\n\nThe old requirements.\n"));
    let stepper = root_script();
    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;
    assert_proposed(&result);

    let view = apply_proposal(&rig, &result);

    assert!(attention_has(&view, "demo.legacy", Reason::EpochSuperseded));
    assert!(!attention_has(
        &view,
        "demo.client",
        Reason::EpochSuperseded
    ));
    assert!(!attention_has(
        &view,
        "demo.server",
        Reason::EpochSuperseded
    ));
    for id in ["demo.fresh", "demo.fresher"] {
        assert!(!attention_has(&view, id, Reason::EpochSuperseded), "{id}");
    }
}

#[tokio::test]
async fn the_first_framing_of_a_root_records_its_body_fingerprint_and_no_revision() {
    let rig = rig();
    let stepper = root_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    let events = rig.events();
    assert!(events_of_type(&events, EventType::RequirementsRevised).is_empty());
    let root_created: Vec<_> = events_of_type(&events, EventType::NodeCreated)
        .into_iter()
        .filter(|e| e.payload["node_id"] == json!("demo"))
        .collect();
    assert_eq!(root_created.len(), 1, "{events:?}");
    assert_eq!(
        root_created[0].payload["prd_body_sha256"],
        json!(current_body_sha(&rig.root_file()))
    );
    for id in ["demo.fresh", "demo.fresher"] {
        assert_eq!(node_in(&result, id).lineage.as_ref().unwrap().epoch, 0);
    }
}

// ---------------------------------------------------------------------------
// L9f-2. An unchanged root, and non-root targets, do not revise
// ---------------------------------------------------------------------------

#[tokio::test]
async fn framing_a_root_whose_body_is_unchanged_records_no_revision() {
    let rig = rig();
    rig.seed_prior_framing(&current_body_sha(&rig.root_file()));
    let stepper = root_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    assert!(events_of_type(&rig.events(), EventType::RequirementsRevised).is_empty());
    assert_eq!(rig.engine.events().current_epoch("demo").unwrap(), 0);
    for id in ["demo.fresh", "demo.fresher"] {
        assert_eq!(node_in(&result, id).lineage.as_ref().unwrap().epoch, 0);
    }
    let text = fs::read_to_string(rig.root_file()).unwrap();
    assert!(!text.contains("current_epoch"), "{text}");
}

#[tokio::test]
async fn framing_a_non_root_target_uses_the_roots_current_epoch_without_revising() {
    let rig = rig();
    // The root's recorded body differs from the file, but the target is not the
    // root, so the run does not compare.
    rig.seed_prior_framing(&sha_hex("# Demo\n\nThe old requirements.\n"));
    rig.seed_revision(1);
    let stepper = Arc::new(
        ScriptedStepper::new().on_frame_node("demo.server", ok(decompose(vec![task_child("w")]))),
    );

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        Some(1),
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    assert!(events_of_type(&rig.events(), EventType::RequirementsRevised).is_empty());
    assert_eq!(rig.engine.events().current_epoch("demo").unwrap(), 1);
    assert_eq!(
        node_in(&result, "demo.server.w")
            .lineage
            .as_ref()
            .unwrap()
            .epoch,
        1
    );
}

// ---------------------------------------------------------------------------
// L9f-3. A long lineage is summarised before later steps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_lineage_longer_than_the_threshold_is_summarised_once_and_recorded() {
    let rig = rig();
    let stepper = single_lineage_script();
    let summarizer = FakeSummarizer::answering();
    let settings = settings_with_threshold(1);

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        Some(summarizer.clone()),
        settings,
    ))
    .await;

    assert_proposed(&result);
    assert_eq!(summarizer.calls(), 1);
    let events = rig.events();
    let created = events_of_type(&events, EventType::LineageSummaryCreated);
    assert_eq!(created.len(), 1, "{events:?}");
    assert_eq!(created[0].payload["content"], json!(PROSE));
    for key in ["covers_from", "covers_through"] {
        assert_eq!(
            created[0].payload[key]["session_id"],
            json!(rig.session),
            "{key}"
        );
        assert!(created[0].payload[key]["event_index"].is_u64(), "{key}");
    }
}

#[tokio::test]
async fn the_summary_reaches_later_steps_under_the_summarised_node() {
    let rig = rig();
    let stepper = nested_script();
    let summarizer = FakeSummarizer::answering();
    let settings = settings_with_threshold(1);

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        Some(summarizer.clone()),
        settings,
    ))
    .await;

    assert_proposed(&result);
    assert!(summarizer.calls() >= 1);
    let deep = &frame_calls(&stepper, "demo.server.web.deep")[0]["history_summary"];
    assert!(
        deep.as_str().is_some_and(|s| s.contains(PROSE)),
        "history_summary was {deep}"
    );
    // The target had no history of its own to condense.
    assert_eq!(
        frame_calls(&stepper, "demo.server")[0]["history_summary"],
        Value::Null
    );
}

#[tokio::test]
async fn a_lineage_under_the_threshold_is_not_summarised() {
    let rig = rig();
    let stepper = nested_script();
    let summarizer = FakeSummarizer::answering();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        Some(summarizer.clone()),
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    assert_eq!(summarizer.calls(), 0);
    assert!(events_of_type(&rig.events(), EventType::LineageSummaryCreated).is_empty());
    assert_eq!(
        frame_calls(&stepper, "demo.server.web.deep")[0]["history_summary"],
        Value::Null
    );
}

// ---------------------------------------------------------------------------
// L9f-4. A summary that cannot be made never fails the run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn without_a_summarizer_a_long_lineage_is_skipped_with_a_warning_and_the_run_still_proposes()
{
    let rig = rig();
    let stepper = nested_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        None,
        settings_with_threshold(1),
    ))
    .await;

    assert_proposed(&result);
    assert!(
        !lineage_skipped(&result).is_empty(),
        "warnings: {:?}",
        result.warnings
    );
    assert!(events_of_type(&rig.events(), EventType::LineageSummaryCreated).is_empty());
    assert_eq!(
        frame_calls(&stepper, "demo.server.web.deep")[0]["history_summary"],
        Value::Null
    );
}

#[tokio::test]
async fn a_failing_summarizer_is_skipped_with_a_warning_and_the_run_still_proposes() {
    let rig = rig();
    let stepper = nested_script();
    let summarizer = FakeSummarizer::failing();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        Some(summarizer.clone()),
        settings_with_threshold(1),
    ))
    .await;

    assert_proposed(&result);
    assert!(summarizer.calls() >= 1);
    assert!(
        !lineage_skipped(&result).is_empty(),
        "warnings: {:?}",
        result.warnings
    );
    assert!(events_of_type(&rig.events(), EventType::LineageSummaryCreated).is_empty());
    assert_eq!(
        frame_calls(&stepper, "demo.server.web.deep")[0]["history_summary"],
        Value::Null
    );
}

#[tokio::test]
async fn a_run_with_short_lineages_carries_no_lineage_warnings() {
    let rig = rig();
    let stepper = single_lineage_script();

    let result = run_frame(cx(
        &rig,
        &stepper,
        "demo.server",
        None,
        None,
        LambertSettings::default(),
    ))
    .await;

    assert_proposed(&result);
    assert!(lineage_skipped(&result).is_empty(), "{:?}", result.warnings);
}
