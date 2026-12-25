//! Question escalation (L9b), stated as tests: how a fork a stepper reports is
//! settled (answered up the chain, picked and recorded, or surfaced), and the
//! scripted test doubles the framer slices share.
//!
//! The settlement tests copy the `framer` fixture (root `demo` with goal
//! `demo.server` over tasks `demo.server.api` (done) and `demo.server.store`
//! (ready), task `demo.client`; nothing declares a framer mode, so every node
//! is `stop_and_ask`) or the `framer_pick` fixture (the same tree, but
//! `demo.server` declares `pick_and_record`, so `demo.server.api` and
//! `demo.server.store` inherit it; `demo.client` and `demo` stay
//! `stop_and_ask`; `demo.server.store` already records one earlier pick).
//! Everything is synthetic.
//!
//! These tests use the `framer::fake` doubles: run them with
//! `--features test-support` (or `--all-features`).

mod common;

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use futures::future::{join_all, BoxFuture};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::events::schema::{Event, EventRef, EventType};
use lambert_core::events::store::{EventStore, EventStoreError};
use lambert_core::framer::draft::{Draft, DraftOp, SharedDraft};
use lambert_core::framer::escalate::{settle_fork, EscalationCx, Fork, ForkOutcome};
use lambert_core::framer::fake::{RecordingNotifier, ScriptedStepper, Sleeper, StepKind};
use lambert_core::framer::{
    Answer, AnswerInput, FrameNotifier, FrameStepper, NodeView, OptionDraft, Pick, PickInput,
    RunNotice, Step, StepError,
};
use lambert_core::schema::{
    BlockedReason, Grain, Node, Pick as StoredPick, Question, QuestionOption, Status,
};
use lambert_core::status::FrameRunState;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 15, 30, 0).unwrap()
}

struct Rig {
    _root: TempDir,
    _state: TempDir,
    _events_dir: TempDir,
    view: View,
    events: EventStore,
    session: String,
    /// The run's shared question counter: nothing has been asked yet.
    counter: AtomicU32,
}

fn rig(fixture: &str) -> Rig {
    let root = copy_fixture(fixture);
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
    let events_dir = tempfile::tempdir().unwrap();
    let events = EventStore::open(events_dir.path().to_path_buf());
    let session = events.start_session();
    Rig {
        _root: root,
        _state: state,
        _events_dir: events_dir,
        view,
        events,
        session,
        counter: AtomicU32::new(0),
    }
}

/// A draft whose writes are confined to `target`'s subtree.
fn draft_on(rig: &Rig, target: &str) -> SharedDraft {
    Arc::new(Mutex::new(
        Draft::from_view(&rig.view, target).expect("a draft on the target"),
    ))
}

fn cx<'a>(rig: &'a Rig, stepper: &'a dyn FrameStepper, draft: &'a SharedDraft) -> EscalationCx<'a> {
    EscalationCx {
        stepper,
        draft,
        events: &rig.events,
        session_id: &rig.session,
        epoch: 1,
        now: now(),
        next_question_id: &rig.counter,
    }
}

async fn settle(
    rig: &Rig,
    stepper: &ScriptedStepper,
    draft: &SharedDraft,
    node_id: &str,
    fork: Fork,
) -> Result<ForkOutcome, StepError> {
    settle_fork(&cx(rig, stepper, draft), node_id, fork).await
}

fn opt(label: &str) -> OptionDraft {
    OptionDraft {
        label: label.into(),
        summary: format!("Use {label}."),
    }
}

fn fork_of(labels: &[&str]) -> Fork {
    Fork {
        what: "Which store engine fits?".into(),
        context: "Two engines both meet the brief.".into(),
        options: labels.iter().map(|l| opt(l)).collect(),
    }
}

/// Options `a` and `b`.
fn fork2() -> Fork {
    fork_of(&["a", "b"])
}

/// Options `a`, `b` and `c`.
fn fork3() -> Fork {
    fork_of(&["a", "b", "c"])
}

fn chose(label: &str, reason: &str, cost: f64) -> Result<Step<Answer>, StepError> {
    Ok(Step {
        value: Answer::Chose {
            label: label.into(),
            reason: reason.into(),
        },
        cost_usd: cost,
    })
}

fn escalate(cost: f64) -> Result<Step<Answer>, StepError> {
    Ok(Step {
        value: Answer::Escalate {
            reason: "Not mine to decide.".into(),
        },
        cost_usd: cost,
    })
}

fn picked(
    chose: &str,
    rejected: &[&str],
    reason: &str,
    cost: f64,
) -> Result<Step<Pick>, StepError> {
    Ok(Step {
        value: Pick {
            chose: chose.into(),
            rejected: rejected.iter().map(|s| s.to_string()).collect(),
            reason: reason.into(),
        },
        cost_usd: cost,
    })
}

fn events_of(rig: &Rig) -> Vec<Event> {
    match rig.events.read_session(&rig.session) {
        Ok(events) => events,
        Err(EventStoreError::SessionNotFound(_)) => Vec::new(),
        Err(_) => panic!("the session log could not be read"),
    }
}

fn event_types(rig: &Rig) -> Vec<EventType> {
    events_of(rig).iter().map(|e| e.event_type).collect()
}

fn node_of(draft: &SharedDraft, id: &str) -> Node {
    draft
        .lock()
        .unwrap()
        .node(id)
        .unwrap_or_else(|| panic!("{id} is in the draft"))
        .clone()
}

fn ops_len(draft: &SharedDraft) -> usize {
    draft.lock().unwrap().ops().len()
}

fn edited_nodes(draft: &SharedDraft) -> Vec<String> {
    draft
        .lock()
        .unwrap()
        .ops()
        .iter()
        .filter(|op| matches!(op, DraftOp::Edit { .. }))
        .map(|op| op.node_id().to_string())
        .collect()
}

fn answers_asked(stepper: &ScriptedStepper) -> Vec<String> {
    stepper
        .calls()
        .into_iter()
        .filter(|(k, _, _)| *k == StepKind::Answer)
        .map(|(_, node, _)| node)
        .collect()
}

fn kinds(stepper: &ScriptedStepper) -> Vec<StepKind> {
    stepper.calls().into_iter().map(|(k, _, _)| k).collect()
}

fn ids_of(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("an array of nodes")
        .iter()
        .map(|n| n["id"].as_str().expect("a node id").to_string())
        .collect()
}

fn surfaced(outcome: ForkOutcome) -> (Question, f64) {
    match outcome {
        ForkOutcome::Surfaced { question, cost_usd } => (question, cost_usd),
        other => panic!("expected the fork to surface, got {other:?}"),
    }
}

struct AnsweredFork {
    by: String,
    label: String,
    reason: String,
    answered_at: EventRef,
    cost_usd: f64,
}

fn answered(outcome: ForkOutcome) -> AnsweredFork {
    match outcome {
        ForkOutcome::Answered {
            by,
            label,
            reason,
            answered_at,
            cost_usd,
        } => AnsweredFork {
            by,
            label,
            reason,
            answered_at,
            cost_usd,
        },
        other => panic!("expected the fork to be answered, got {other:?}"),
    }
}

/// Labels in a stored option list, whether it holds plain labels or
/// `{label, summary}` objects.
fn labels_in(options: &Value) -> Vec<String> {
    options
        .as_array()
        .expect("an options array")
        .iter()
        .map(|o| match o {
            Value::String(s) => s.clone(),
            other => other["label"]
                .as_str()
                .expect("an option label")
                .to_string(),
        })
        .collect()
}

fn delaying_sleeper() -> Sleeper {
    Arc::new(|d: Duration| -> BoxFuture<'static, ()> { Box::pin(tokio::time::sleep(d)) })
}

// ---------------------------------------------------------------------------
// 1. stop_and_ask: ask up the chain
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_forked_node_asks_its_parent_first_with_the_question_and_the_ancestors_own_view() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_answer("demo.server", chose("a", "Cheapest.", 0.25));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let calls = stepper.calls();
    assert_eq!(
        calls.len(),
        1,
        "the parent answered, so nobody else is asked"
    );
    let (kind, at, input) = &calls[0];
    assert_eq!(*kind, StepKind::Answer);
    assert_eq!(at, "demo.server");
    assert_eq!(input["at"]["id"], "demo.server");
    assert_eq!(input["at"]["title"], "Server goal");
    assert!(
        input["at"]["body"]
            .as_str()
            .unwrap()
            .contains("The server half."),
        "the asked ancestor is shown with its own body"
    );
    assert_eq!(ids_of(&input["ancestors"]), vec!["demo"]);
    let q = &input["question"];
    assert_eq!(q["question_id"], "q1");
    assert_eq!(q["what"], "Which store engine fits?");
    assert_eq!(q["context"], "Two engines both meet the brief.");
    assert_eq!(q["escalated_from"], "demo.server.store");
    assert_eq!(labels_in(&q["options"]), vec!["a", "b"]);
    assert_eq!(q["options"][0]["summary"], "Use a.");
}

#[tokio::test]
async fn an_ancestor_that_chooses_ends_the_walk_and_the_fork_is_answered_by_it() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", chose("b", "Fits the plan.", 0.25))
        .on_answer("demo", chose("a", "Should never be asked.", 0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let a = answered(outcome);
    assert_eq!(a.by, "demo.server");
    assert_eq!(a.label, "b");
    assert_eq!(a.reason, "Fits the plan.");
    assert_eq!(a.cost_usd, 0.25);
    assert_eq!(answers_asked(&stepper), vec!["demo.server"]);
}

#[tokio::test]
async fn an_answered_fork_logs_the_question_then_its_answer_pointing_back_at_it() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_answer("demo.server", chose("b", "Fits the plan.", 0.25));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");
    let a = answered(outcome);

    let events = events_of(&rig);
    assert_eq!(
        events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
        vec![EventType::QuestionRaised, EventType::QuestionAnswered]
    );
    let (raised, answer) = (&events[0], &events[1]);

    assert_eq!(raised.payload["question_id"], "q1");
    assert_eq!(raised.payload["node_id"], "demo.server.store");
    assert_eq!(raised.payload["what"], "Which store engine fits?");
    assert_eq!(
        raised.payload["context"],
        "Two engines both meet the brief."
    );
    assert_eq!(labels_in(&raised.payload["options"]), vec!["a", "b"]);
    assert_eq!(raised.payload["options"][1]["summary"], "Use b.");

    assert_eq!(answer.payload["question_id"], "q1");
    assert_eq!(
        answer.payload["resolved_at"],
        json!({"session_id": rig.session, "event_index": raised.index}),
        "the answer points at the event that raised the question"
    );
    assert_eq!(answer.payload["answer"]["by"], "demo.server");
    assert_eq!(answer.payload["answer"]["label"], "b");
    assert_eq!(answer.payload["answer"]["reason"], "Fits the plan.");

    assert_eq!(
        a.answered_at,
        EventRef {
            session_id: rig.session.clone(),
            event_index: answer.index
        },
        "the outcome points at the answer event"
    );
}

#[tokio::test]
async fn an_ancestor_that_escalates_passes_the_question_to_the_next_one_up() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", chose("a", "The root decides.", 0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let a = answered(outcome);
    assert_eq!(a.by, "demo");
    assert_eq!(a.label, "a");
    assert_eq!(a.reason, "The root decides.");
    assert_eq!(
        answers_asked(&stepper),
        vec!["demo.server", "demo"],
        "parent first, then each further ancestor"
    );
    let calls = stepper.calls();
    let root_call = &calls[1].2;
    assert_eq!(root_call["at"]["id"], "demo");
    assert_eq!(ids_of(&root_call["ancestors"]), Vec::<String>::new());
    assert_eq!(
        root_call["question"], calls[0].2["question"],
        "the same question travels up the chain"
    );

    let events = events_of(&rig);
    assert_eq!(
        events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
        vec![EventType::QuestionRaised, EventType::QuestionAnswered],
        "one question and one answer, however far it travelled"
    );
    assert_eq!(events[1].payload["answer"]["by"], "demo");
}

#[tokio::test]
async fn an_answered_fork_blocks_nothing_and_edits_no_node() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let before = node_of(&draft, "demo.server.store");
    let stepper = ScriptedStepper::new().on_answer("demo.server", chose("a", "Cheapest.", 0.25));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    assert_eq!(ops_len(&draft), 0, "the draft saw no write");
    let after = node_of(&draft, "demo.server.store");
    assert_eq!(after.status, before.status);
    assert!(after.blocked_on.is_empty());
    assert!(after.blocked_reason.is_none());
}

#[tokio::test]
async fn a_fork_nobody_answers_blocks_its_node_on_the_question() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let (question, _) = surfaced(outcome);
    assert_eq!(question.question_id, "q1");
    let node = node_of(&draft, "demo.server.store");
    assert_eq!(node.status, Status::Blocked);
    assert_eq!(node.blocked_on, vec!["question:q1".to_string()]);
    assert_eq!(
        node.blocked_reason,
        Some(BlockedReason::Question(question)),
        "the node carries the very question that was surfaced"
    );
    assert_eq!(edited_nodes(&draft), vec!["demo.server.store"]);
}

#[tokio::test]
async fn a_surfaced_question_carries_the_forks_content_and_where_and_when_it_escalated() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork3())
        .await
        .expect("settles");

    let (q, _) = surfaced(outcome);
    assert_eq!(q.what, "Which store engine fits?");
    assert_eq!(q.context, "Two engines both meet the brief.");
    assert_eq!(
        q.options,
        vec![
            QuestionOption {
                label: "a".into(),
                summary: "Use a.".into()
            },
            QuestionOption {
                label: "b".into(),
                summary: "Use b.".into()
            },
            QuestionOption {
                label: "c".into(),
                summary: "Use c.".into()
            },
        ]
    );
    assert_eq!(q.escalated_from.as_deref(), Some("demo.server.store"));
    assert_eq!(
        q.escalated_at.expect("an escalation stamp").instant(),
        now(),
        "the escalation is stamped with the run's clock"
    );
}

#[tokio::test]
async fn a_surfaced_fork_logs_the_question_and_no_answer() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let events = events_of(&rig);
    assert_eq!(
        events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
        vec![EventType::QuestionRaised]
    );
    assert_eq!(events[0].payload["question_id"], "q1");
    assert_eq!(events[0].payload["node_id"], "demo.server.store");
    assert_eq!(events[0].payload["what"], "Which store engine fits?");
}

#[tokio::test]
async fn every_ancestor_up_to_the_root_is_asked_once_even_those_above_the_frame_target() {
    // The draft may only write inside demo.server.store, but the question
    // still goes to demo.server and demo, which sit above it.
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server.store");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    assert!(matches!(outcome, ForkOutcome::Surfaced { .. }));
    assert_eq!(answers_asked(&stepper), vec!["demo.server", "demo"]);
    assert_eq!(
        kinds(&stepper),
        vec![StepKind::Answer, StepKind::Answer],
        "nothing but answers is asked"
    );
    let node = node_of(&draft, "demo.server.store");
    assert_eq!(node.status, Status::Blocked);
    assert_eq!(edited_nodes(&draft), vec!["demo.server.store"]);
}

#[tokio::test]
async fn an_ancestor_above_the_frame_target_may_answer_the_question() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server.store");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", chose("b", "Root call.", 0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    assert_eq!(answered(outcome).by, "demo");
    assert_eq!(ops_len(&draft), 0);
}

#[tokio::test]
async fn a_fork_on_a_child_of_the_root_asks_only_the_root() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo");
    let stepper = ScriptedStepper::new().on_answer("demo", escalate(0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.client", fork2())
        .await
        .expect("settles");

    let (q, cost) = surfaced(outcome);
    assert_eq!(q.escalated_from.as_deref(), Some("demo.client"));
    assert_eq!(cost, 0.5);
    assert_eq!(answers_asked(&stepper), vec!["demo"]);
    assert_eq!(node_of(&draft, "demo.client").status, Status::Blocked);
}

#[tokio::test]
async fn a_surfaced_fork_costs_the_sum_of_every_ancestor_it_asked() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    let (_, cost) = surfaced(
        settle(&rig, &stepper, &draft, "demo.server.store", fork2())
            .await
            .expect("settles"),
    );

    assert_eq!(cost, 0.75);
}

#[tokio::test]
async fn an_answered_fork_costs_the_sum_of_the_ancestors_asked_up_to_the_one_that_answered() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", chose("a", "Root call.", 0.5));

    let a = answered(
        settle(&rig, &stepper, &draft, "demo.server.store", fork2())
            .await
            .expect("settles"),
    );

    assert_eq!(a.cost_usd, 0.75);
}

// ---------------------------------------------------------------------------
// 2. pick_and_record: decide, write it down, move on
// ---------------------------------------------------------------------------

#[tokio::test]
async fn in_pick_and_record_mode_the_node_picks_once_and_nobody_is_asked() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_pick("demo.server.store", picked("b", &["a"], "Simpler.", 0.125));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let calls = stepper.calls();
    assert_eq!(calls.len(), 1, "one pick and nothing else");
    let (kind, node, input) = &calls[0];
    assert_eq!(*kind, StepKind::Pick);
    assert_eq!(node, "demo.server.store");
    assert_eq!(input["node"]["id"], "demo.server.store");
    assert_eq!(
        input["node"]["approach"]["summary"], "Do the Store work in one pass.",
        "the pick sees the node's own approach"
    );
    assert_eq!(ids_of(&input["ancestors"]), vec!["demo.server", "demo"]);
    assert_eq!(input["question"]["what"], "Which store engine fits?");
    assert_eq!(
        input["question"]["context"],
        "Two engines both meet the brief."
    );
    assert_eq!(labels_in(&input["question"]["options"]), vec!["a", "b"]);
}

#[tokio::test]
async fn a_pick_is_returned_with_its_history_line_and_cost() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_pick("demo.server.store", picked("b", &["a"], "Simpler.", 0.125));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    assert_eq!(
        outcome,
        ForkOutcome::Picked {
            chose: "b".into(),
            reason: "Simpler.".into(),
            history_line: "auto-decided: chose b over a".into(),
            cost_usd: 0.125,
        }
    );
}

#[tokio::test]
async fn a_pick_over_several_rejected_options_lists_them_in_the_history_line() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server.store",
        picked("b", &["a", "c"], "Simplest.", 0.125),
    );

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork3())
        .await
        .expect("settles");

    match outcome {
        ForkOutcome::Picked { history_line, .. } => {
            assert_eq!(history_line, "auto-decided: chose b over a, c")
        }
        other => panic!("expected a pick, got {other:?}"),
    }
}

#[tokio::test]
async fn a_pick_is_appended_to_the_nodes_earlier_picks_without_disturbing_them() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_pick("demo.server.store", picked("b", &["a"], "Simpler.", 0.125));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let node = node_of(&draft, "demo.server.store");
    let approach = node.approach.expect("the node keeps its approach");
    assert_eq!(approach.summary, "Do the Store work in one pass.");
    assert_eq!(approach.pick_reason.len(), 2);
    let earlier: &StoredPick = &approach.pick_reason[0];
    assert_eq!(earlier.question, "Which store engine?");
    assert_eq!(earlier.chose, "sqlite");
    assert_eq!(earlier.rejected, vec!["files".to_string()]);
    assert_eq!(earlier.reason, "One file, no server.");
    let new = &approach.pick_reason[1];
    assert_eq!(new.question, "Which store engine fits?");
    assert_eq!(new.chose, "b");
    assert_eq!(new.rejected, vec!["a".to_string()]);
    assert_eq!(new.reason, "Simpler.");
    assert_eq!(
        new.at.instant(),
        now(),
        "the pick is stamped with the run's clock"
    );
}

#[tokio::test]
async fn a_pick_on_a_node_without_an_approach_creates_one_holding_the_pick() {
    // demo.server is a goal with no approach block.
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    assert!(node_of(&draft, "demo.server").approach.is_none());
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server",
        picked("a", &["b"], "Fewer moving parts.", 0.125),
    );

    settle(&rig, &stepper, &draft, "demo.server", fork2())
        .await
        .expect("settles");

    let node = node_of(&draft, "demo.server");
    let approach = node.approach.expect("an approach now holds the pick");
    assert_eq!(approach.pick_reason.len(), 1);
    let pick = &approach.pick_reason[0];
    assert_eq!(pick.question, "Which store engine fits?");
    assert_eq!(pick.chose, "a");
    assert_eq!(pick.rejected, vec!["b".to_string()]);
    assert_eq!(pick.reason, "Fewer moving parts.");
    assert_eq!(pick.at.instant(), now());
}

#[tokio::test]
async fn a_pick_logs_an_auto_decided_event_and_never_raises_a_question() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server.store",
        picked("b", &["a", "c"], "Simplest.", 0.125),
    );

    settle(&rig, &stepper, &draft, "demo.server.store", fork3())
        .await
        .expect("settles");

    let events = events_of(&rig);
    assert_eq!(
        events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
        vec![EventType::AutoDecided]
    );
    let p = &events[0].payload;
    assert_eq!(p["node_id"], "demo.server.store");
    assert_eq!(p["question"]["what"], "Which store engine fits?");
    assert_eq!(labels_in(&p["question"]["options"]), vec!["a", "b", "c"]);
    assert_eq!(p["chose"], "b");
    assert_eq!(p["rejected"], json!(["a", "c"]));
    assert_eq!(p["reason"], "Simplest.");
}

#[tokio::test]
async fn a_picked_node_is_not_blocked_and_keeps_its_status() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let before = node_of(&draft, "demo.server.store");
    let stepper =
        ScriptedStepper::new().on_pick("demo.server.store", picked("b", &["a"], "Simpler.", 0.125));

    settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    let after = node_of(&draft, "demo.server.store");
    assert_eq!(after.status, before.status);
    assert_eq!(after.status, Status::Ready);
    assert!(after.blocked_on.is_empty());
    assert!(after.blocked_reason.is_none());
    assert_eq!(
        edited_nodes(&draft),
        vec!["demo.server.store"],
        "only the picking node is written"
    );
}

#[tokio::test]
async fn a_fork_in_stop_and_ask_mode_asks_and_never_picks() {
    // Same fork as the pick tests, but the framer fixture declares no mode.
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_pick(
            "demo.server.store",
            picked("b", &["a"], "Should never be used.", 0.125),
        )
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.server.store", fork2())
        .await
        .expect("settles");

    assert!(matches!(outcome, ForkOutcome::Surfaced { .. }));
    assert_eq!(kinds(&stepper), vec![StepKind::Answer, StepKind::Answer]);
    assert!(!event_types(&rig).contains(&EventType::AutoDecided));
}

#[tokio::test]
async fn a_node_outside_the_pick_and_record_subtree_still_asks() {
    // demo.client inherits stop_and_ask from demo, not pick_and_record from
    // demo.server, even though other nodes in this fixture pick.
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo");
    let stepper = ScriptedStepper::new()
        .on_pick(
            "demo.client",
            picked("a", &["b"], "Should never be used.", 0.125),
        )
        .on_answer("demo", chose("b", "Root call.", 0.5));

    let outcome = settle(&rig, &stepper, &draft, "demo.client", fork2())
        .await
        .expect("settles");

    let a = answered(outcome);
    assert_eq!(a.by, "demo");
    assert_eq!(a.label, "b");
    assert_eq!(kinds(&stepper), vec![StepKind::Answer]);
    assert_eq!(
        event_types(&rig),
        vec![EventType::QuestionRaised, EventType::QuestionAnswered]
    );
    assert_eq!(ops_len(&draft), 0);
}

#[tokio::test]
async fn a_node_inherits_pick_and_record_from_an_ancestor_that_declares_it() {
    // demo.server.api declares nothing itself; its parent demo.server does.
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server.api",
        picked("a", &["b"], "Fewer moving parts.", 0.125),
    );

    let outcome = settle(&rig, &stepper, &draft, "demo.server.api", fork2())
        .await
        .expect("settles");

    assert!(matches!(outcome, ForkOutcome::Picked { .. }));
    assert_eq!(kinds(&stepper), vec![StepKind::Pick]);
}

// ---------------------------------------------------------------------------
// 3. Bad step output and step failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_answer_naming_a_label_that_is_not_an_option_is_bad_output() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_answer("demo.server", chose("zzz", "Made it up.", 0.25));

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert!(
        matches!(result, Err(StepError::BadOutput(_))),
        "got {result:?}"
    );
}

#[tokio::test]
async fn a_higher_ancestors_answer_naming_an_unknown_label_is_bad_output_too() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", chose("zzz", "Made it up.", 0.5));

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert!(
        matches!(result, Err(StepError::BadOutput(_))),
        "got {result:?}"
    );
}

#[tokio::test]
async fn a_pick_choosing_a_label_that_is_not_an_option_is_bad_output_and_records_nothing() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server.store",
        picked("zzz", &["a"], "Made it up.", 0.125),
    );

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert!(
        matches!(result, Err(StepError::BadOutput(_))),
        "got {result:?}"
    );
    assert_eq!(ops_len(&draft), 0, "a bad pick is not written down");
    assert!(!event_types(&rig).contains(&EventType::AutoDecided));
}

#[tokio::test]
async fn a_pick_rejecting_a_label_that_is_not_an_option_is_bad_output_and_records_nothing() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick(
        "demo.server.store",
        picked("a", &["zzz"], "Made it up.", 0.125),
    );

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert!(
        matches!(result, Err(StepError::BadOutput(_))),
        "got {result:?}"
    );
    assert_eq!(ops_len(&draft), 0);
    assert!(!event_types(&rig).contains(&EventType::AutoDecided));
}

#[tokio::test]
async fn a_fork_with_fewer_than_two_options_is_bad_output_and_writes_nothing_in_stop_and_ask_mode()
{
    for labels in [&[][..], &["a"][..]] {
        let rig = rig("framer");
        let draft = draft_on(&rig, "demo.server");
        let stepper = ScriptedStepper::new()
            .on_answer("demo.server", chose("a", "Sure.", 0.25))
            .on_answer("demo", chose("a", "Sure.", 0.5));

        let result = settle(&rig, &stepper, &draft, "demo.server.store", fork_of(labels)).await;

        assert!(
            matches!(result, Err(StepError::BadOutput(_))),
            "{} option(s): got {result:?}",
            labels.len()
        );
        assert!(events_of(&rig).is_empty(), "no event for an unaskable fork");
        assert_eq!(ops_len(&draft), 0);
        assert!(stepper.calls().is_empty(), "nobody is asked");
    }
}

#[tokio::test]
async fn a_fork_with_fewer_than_two_options_is_bad_output_and_writes_nothing_in_pick_and_record_mode(
) {
    for labels in [&[][..], &["a"][..]] {
        let rig = rig("framer_pick");
        let draft = draft_on(&rig, "demo.server");
        let stepper = ScriptedStepper::new()
            .on_pick("demo.server.store", picked("a", &[], "Only one.", 0.125));

        let result = settle(&rig, &stepper, &draft, "demo.server.store", fork_of(labels)).await;

        assert!(
            matches!(result, Err(StepError::BadOutput(_))),
            "{} option(s): got {result:?}",
            labels.len()
        );
        assert!(events_of(&rig).is_empty());
        assert_eq!(ops_len(&draft), 0);
        assert!(stepper.calls().is_empty(), "nothing is picked");
    }
}

#[tokio::test]
async fn a_failing_answer_step_fails_the_settlement_with_the_same_error() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper =
        ScriptedStepper::new().on_answer("demo.server", Err(StepError::CliFailed("boom".into())));

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert_eq!(result, Err(StepError::CliFailed("boom".into())));
}

#[tokio::test]
async fn a_failing_step_higher_up_the_chain_fails_the_settlement_with_that_error() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", Err(StepError::Timeout));

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert_eq!(result, Err(StepError::Timeout));
}

#[tokio::test]
async fn a_failing_pick_step_fails_the_settlement_with_the_same_error() {
    let rig = rig("framer_pick");
    let draft = draft_on(&rig, "demo.server");
    let stepper = ScriptedStepper::new().on_pick("demo.server.store", Err(StepError::Timeout));

    let result = settle(&rig, &stepper, &draft, "demo.server.store", fork2()).await;

    assert_eq!(result, Err(StepError::Timeout));
    assert_eq!(ops_len(&draft), 0);
}

// ---------------------------------------------------------------------------
// 4. Question ids are unique within a run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn successive_forks_in_one_run_get_successive_question_ids() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo");
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.25))
        .on_answer("demo", escalate(0.25));

    let first = surfaced(
        settle(&rig, &stepper, &draft, "demo.server.store", fork2())
            .await
            .unwrap(),
    )
    .0;
    let second = surfaced(
        settle(&rig, &stepper, &draft, "demo.client", fork2())
            .await
            .unwrap(),
    )
    .0;

    assert_eq!(first.question_id, "q1");
    assert_eq!(second.question_id, "q2");
    assert_eq!(
        node_of(&draft, "demo.client").blocked_on,
        vec!["question:q2".to_string()]
    );
}

#[tokio::test(start_paused = true)]
async fn forks_settled_concurrently_in_one_run_never_share_a_question_id() {
    let rig = rig("framer");
    let draft = draft_on(&rig, "demo");
    let delay = Duration::from_millis(50);
    let stepper = ScriptedStepper::new()
        .with_delay(delay, delaying_sleeper())
        // demo.server.store asks demo.server then demo; demo.client asks demo;
        // demo.server (a goal) asks demo.
        .on_answer("demo.server", escalate(0.25))
        .on_answer("demo", escalate(0.25))
        .on_answer("demo", escalate(0.25))
        .on_answer("demo", escalate(0.25));
    let cx = cx(&rig, &stepper, &draft);

    let started = tokio::time::Instant::now();
    let outcomes = join_all(vec![
        settle_fork(&cx, "demo.server.store", fork2()),
        settle_fork(&cx, "demo.client", fork2()),
        settle_fork(&cx, "demo.server", fork2()),
    ])
    .await;

    let questions: Vec<Question> = outcomes
        .into_iter()
        .map(|o| surfaced(o.expect("each fork settles")).0)
        .collect();
    let mut ids: Vec<String> = questions.iter().map(|q| q.question_id.clone()).collect();
    ids.sort();
    assert_eq!(ids, vec!["q1", "q2", "q3"]);

    // Each node is blocked on its own question, and the log agrees.
    let raised: Vec<Event> = events_of(&rig)
        .into_iter()
        .filter(|e| e.event_type == EventType::QuestionRaised)
        .collect();
    assert_eq!(raised.len(), 3);
    for q in &questions {
        let node = q.escalated_from.as_deref().unwrap();
        assert_eq!(
            node_of(&draft, node).blocked_on,
            vec![format!("question:{}", q.question_id)],
            "{node} is blocked on its own question"
        );
        let event = raised
            .iter()
            .find(|e| e.payload["question_id"] == q.question_id.as_str())
            .expect("a raised event per question");
        assert_eq!(event.payload["node_id"], node);
    }

    // The forks really overlapped: three forks of up to two sequential
    // delayed steps finish in two delays, not five.
    assert_eq!(started.elapsed(), delay * 2);
}

// ---------------------------------------------------------------------------
// 5. The scripted stepper and the recording notifier (L9b-1)
// ---------------------------------------------------------------------------

fn question(id: &str) -> Question {
    Question {
        question_id: id.into(),
        what: "Which?".into(),
        context: "Ctx".into(),
        options: vec![
            QuestionOption {
                label: "a".into(),
                summary: "A".into(),
            },
            QuestionOption {
                label: "b".into(),
                summary: "B".into(),
            },
        ],
        escalated_from: Some("demo.server.store".into()),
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

fn answer_input(at: &str, question_id: &str) -> AnswerInput {
    AnswerInput {
        at: node_view(at),
        ancestors: vec![node_view("demo")],
        question: question(question_id),
    }
}

fn pick_input(node: &str, question_id: &str) -> PickInput {
    PickInput {
        node: node_view(node),
        ancestors: vec![node_view("demo")],
        question: question(question_id),
    }
}

#[tokio::test]
async fn a_scripted_stepper_plays_a_nodes_responses_back_in_the_order_they_were_scripted() {
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", chose("a", "First.", 0.1))
        .on_answer("demo.server", escalate(0.2))
        .on_answer("demo.server", chose("b", "Third.", 0.3));

    let first = stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();
    let second = stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();
    let third = stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();

    assert_eq!(
        first,
        Step {
            value: Answer::Chose {
                label: "a".into(),
                reason: "First.".into()
            },
            cost_usd: 0.1
        }
    );
    assert!(matches!(second.value, Answer::Escalate { .. }));
    assert_eq!(second.cost_usd, 0.2);
    assert_eq!(
        third.value,
        Answer::Chose {
            label: "b".into(),
            reason: "Third.".into()
        }
    );
}

#[tokio::test]
async fn a_scripted_stepper_keeps_each_nodes_and_each_kinds_responses_apart() {
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", chose("a", "Server.", 0.1))
        .on_answer("demo", chose("b", "Root.", 0.2))
        .on_pick("demo.server", picked("a", &["b"], "Picked.", 0.3));

    let root = stepper.answer(answer_input("demo", "q1")).await.unwrap();
    let pick = stepper.pick(pick_input("demo.server", "q1")).await.unwrap();
    let server = stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();

    assert_eq!(root.cost_usd, 0.2);
    assert_eq!(pick.cost_usd, 0.3);
    assert_eq!(pick.value.reason, "Picked.");
    assert_eq!(server.cost_usd, 0.1);
}

#[tokio::test]
async fn a_scripted_stepper_returns_a_scripted_error_as_it_was_given() {
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", Err(StepError::CliFailed("boom".into())))
        .on_pick("demo.server", Err(StepError::Timeout));

    assert_eq!(
        stepper.answer(answer_input("demo.server", "q1")).await,
        Err(StepError::CliFailed("boom".into()))
    );
    assert_eq!(
        stepper.pick(pick_input("demo.server", "q1")).await,
        Err(StepError::Timeout)
    );
}

#[tokio::test]
async fn a_scripted_stepper_records_every_call_in_order_with_its_input_as_json() {
    let stepper = ScriptedStepper::new()
        .on_answer("demo.server", escalate(0.1))
        .on_pick("demo.server.store", picked("a", &["b"], "Picked.", 0.2));

    stepper
        .answer(answer_input("demo.server", "q7"))
        .await
        .unwrap();
    stepper
        .pick(pick_input("demo.server.store", "q8"))
        .await
        .unwrap();

    let calls = stepper.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, StepKind::Answer);
    assert_eq!(calls[0].1, "demo.server");
    assert_eq!(calls[0].2["question"]["question_id"], "q7");
    assert_eq!(calls[0].2["at"]["id"], "demo.server");
    assert_eq!(calls[1].0, StepKind::Pick);
    assert_eq!(calls[1].1, "demo.server.store");
    assert_eq!(calls[1].2["question"]["question_id"], "q8");
    assert_eq!(calls[1].2["node"]["id"], "demo.server.store");
}

#[tokio::test]
async fn a_scripted_stepper_answers_an_unscripted_call_with_bad_output_and_still_records_it() {
    let stepper = ScriptedStepper::new().on_answer("demo.server", escalate(0.1));

    let unscripted_node = stepper.answer(answer_input("demo", "q1")).await;
    let unscripted_kind = stepper.pick(pick_input("demo.server", "q1")).await;

    assert_eq!(
        unscripted_node,
        Err(StepError::BadOutput("unscripted step".into()))
    );
    assert_eq!(
        unscripted_kind,
        Err(StepError::BadOutput("unscripted step".into()))
    );
    assert_eq!(
        stepper.calls().len(),
        2,
        "unscripted calls are recorded too"
    );
}

#[tokio::test]
async fn a_scripted_stepper_answers_bad_output_once_a_nodes_responses_run_out() {
    let stepper = ScriptedStepper::new().on_answer("demo.server", escalate(0.1));

    assert!(stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .is_ok());
    assert_eq!(
        stepper.answer(answer_input("demo.server", "q1")).await,
        Err(StepError::BadOutput("unscripted step".into()))
    );
}

#[tokio::test]
async fn a_scripted_stepper_with_a_delay_waits_that_long_through_the_injected_sleeper_before_every_step(
) {
    let waits: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = waits.clone();
    let sleeper: Sleeper = Arc::new(move |d: Duration| -> BoxFuture<'static, ()> {
        recorded.lock().unwrap().push(d);
        Box::pin(async {})
    });
    let stepper = ScriptedStepper::new()
        .with_delay(Duration::from_millis(250), sleeper)
        .on_answer("demo.server", escalate(0.1))
        .on_pick("demo.server", picked("a", &["b"], "Picked.", 0.2));

    stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();
    stepper.pick(pick_input("demo.server", "q1")).await.unwrap();

    assert_eq!(
        *waits.lock().unwrap(),
        vec![Duration::from_millis(250), Duration::from_millis(250)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_scripted_stepper_delay_passes_real_time_when_the_sleeper_is_the_runtimes() {
    let stepper = ScriptedStepper::new()
        .with_delay(Duration::from_secs(3), delaying_sleeper())
        .on_answer("demo.server", escalate(0.1));

    let started = tokio::time::Instant::now();
    stepper
        .answer(answer_input("demo.server", "q1"))
        .await
        .unwrap();

    assert_eq!(started.elapsed(), Duration::from_secs(3));
}

fn notice(node: &str, state: FrameRunState, questions: usize) -> RunNotice {
    RunNotice {
        run_id: "run-1".into(),
        node_id: node.into(),
        state,
        questions,
    }
}

#[test]
fn a_recording_notifier_remembers_each_notice_with_its_tag_and_reports_success() {
    let notifier = RecordingNotifier::new();

    let first = notifier.run_finished(
        Some("session-a"),
        notice("demo.server", FrameRunState::Proposed, 0),
    );
    let second =
        notifier.run_finished(None, notice("demo.client", FrameRunState::NeedsOperator, 2));

    assert_eq!(first, Ok(()));
    assert_eq!(second, Ok(()));
    assert_eq!(
        notifier.notices(),
        vec![
            (
                Some("session-a".to_string()),
                notice("demo.server", FrameRunState::Proposed, 0)
            ),
            (None, notice("demo.client", FrameRunState::NeedsOperator, 2)),
        ]
    );
}

#[test]
fn a_failing_recording_notifier_returns_an_error_but_still_records_the_notice() {
    let notifier = RecordingNotifier::failing();

    let result = notifier.run_finished(
        Some("session-a"),
        notice("demo.server", FrameRunState::Failed, 0),
    );

    assert!(result.is_err());
    assert_eq!(
        notifier.notices(),
        vec![(
            Some("session-a".to_string()),
            notice("demo.server", FrameRunState::Failed, 0)
        )]
    );
}
