#![cfg(feature = "test-support")]
//! The Claude CLI stepper (L10b), stated as tests: the command line each step
//! kind builds, how a CLI envelope decodes, how failures are retried and
//! classified, and what the system prompts must say. Everything runs against
//! `FakeRunner`; nothing starts a process. Everything is synthetic.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lambert_core::config::LambertSettings;
use lambert_core::framer::claude::ClaudeStepper;
use lambert_core::framer::runner::{claude_json, FakeRunner, RunSpec, RunnerError};
use lambert_core::framer::schema::{answer_schema, frame_node_schema, pick_schema, resolve_schema};
use lambert_core::framer::{
    Answer, AnswerInput, Assessment, FrameInput, FrameStepper, NodeView, Pick, PickInput,
    ResolveInput, StepError,
};
use lambert_core::schema::{Grain, Question, QuestionOption, Status};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn settings() -> LambertSettings {
    LambertSettings {
        framer_model: "sonnet".into(),
        framer_step_budget_usd: 0.75,
        ..LambertSettings::default()
    }
}

fn root() -> PathBuf {
    PathBuf::from("/tmp/synthetic-plan-root")
}

fn rig() -> (Arc<FakeRunner>, ClaudeStepper) {
    let runner = Arc::new(FakeRunner::new());
    let stepper = ClaudeStepper::new(runner.clone(), &settings(), root());
    (runner, stepper)
}

fn node_view(id: &str, grain: Grain) -> NodeView {
    NodeView {
        id: id.into(),
        title: "Title".into(),
        grain,
        status: Status::Framing,
        body: "Body".into(),
        approach: None,
    }
}

fn question() -> Question {
    Question {
        question_id: "q-1".into(),
        what: "Which store engine fits?".into(),
        context: "Two engines both meet the brief.".into(),
        options: vec![
            QuestionOption {
                label: "a".into(),
                summary: "Use a.".into(),
            },
            QuestionOption {
                label: "b".into(),
                summary: "Use b.".into(),
            },
        ],
        escalated_from: None,
        escalated_at: None,
    }
}

fn frame_input() -> FrameInput {
    FrameInput {
        node: node_view("p-demo.g1", Grain::Goal),
        ancestors: vec![node_view("p-demo", Grain::Goal)],
        siblings: vec![],
        sibling_conflicts: vec![],
        existing_children: vec![],
        failed_jobs: vec![],
        answers: vec![],
        feedback: vec!["Split the storage work out.".into()],
        max_production_files: 3,
        max_estimated_lines: 200,
        may_fork: true,
        depth_left: None,
        history_summary: None,
    }
}

fn resolve_input() -> ResolveInput {
    ResolveInput {
        parent: node_view("p-demo.g1", Grain::Goal),
        ancestors: vec![node_view("p-demo", Grain::Goal)],
        children: vec![],
        unresolved: vec![],
    }
}

fn answer_input() -> AnswerInput {
    AnswerInput {
        at: node_view("p-demo.g1", Grain::Goal),
        ancestors: vec![node_view("p-demo", Grain::Goal)],
        question: question(),
    }
}

fn pick_input() -> PickInput {
    PickInput {
        node: node_view("p-demo.g1.t1", Grain::Task),
        ancestors: vec![node_view("p-demo.g1", Grain::Goal)],
        question: question(),
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Frame,
    Resolve,
    Answer,
    Pick,
}

const KINDS: [Kind; 4] = [Kind::Frame, Kind::Resolve, Kind::Answer, Kind::Pick];

impl Kind {
    fn schema(self) -> Value {
        match self {
            Kind::Frame => frame_node_schema(),
            Kind::Resolve => resolve_schema(),
            Kind::Answer => answer_schema(),
            Kind::Pick => pick_schema(),
        }
    }

    fn input_json(self) -> String {
        match self {
            Kind::Frame => serde_json::to_string_pretty(&frame_input()),
            Kind::Resolve => serde_json::to_string_pretty(&resolve_input()),
            Kind::Answer => serde_json::to_string_pretty(&answer_input()),
            Kind::Pick => serde_json::to_string_pretty(&pick_input()),
        }
        .unwrap()
    }

    /// A valid structured output for this kind.
    fn valid(self) -> Value {
        match self {
            Kind::Frame => task_value(),
            Kind::Resolve => resolutions_value(),
            Kind::Answer => {
                json!({"answer": {"kind": "chose", "label": "a", "reason": "Fits."}})
            }
            Kind::Pick => json!({"chose": "a", "rejected": ["b"], "reason": "Fits."}),
        }
    }

    /// Run the step; the cost on success.
    async fn call(self, s: &ClaudeStepper) -> Result<f64, StepError> {
        match self {
            Kind::Frame => s.frame_node(frame_input()).await.map(|x| x.cost_usd),
            Kind::Resolve => s.resolve(resolve_input()).await.map(|x| x.cost_usd),
            Kind::Answer => s.answer(answer_input()).await.map(|x| x.cost_usd),
            Kind::Pick => s.pick(pick_input()).await.map(|x| x.cost_usd),
        }
    }
}

fn task_value() -> Value {
    json!({"assessment": {
        "kind": "task",
        "approach": {
            "summary": "Add the endpoint.",
            "commits_to": ["a handler"],
            "touches": ["src/api.rs"],
            "interfaces": {"changes": [], "uses": []},
            "estimated_lines": 40
        },
        "done_when": "The endpoint answers."
    }})
}

fn resolutions_value() -> Value {
    json!({"resolutions": [
        {"between": ["p-demo.g1.a", "p-demo.g1.b"], "kind": "reorder", "first": "p-demo.g1.a"},
        {"between": ["p-demo.g1.c", "p-demo.g1.d"], "kind": "accept", "reason": "Harmless."}
    ]})
}

fn arg_after<'a>(spec: &'a RunSpec, flag: &str) -> &'a str {
    let i = spec
        .args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("no {flag} in {:?}", spec.args));
    &spec.args[i + 1]
}

/// Run one successful step of `kind` and return the spec it produced.
async fn one_spec(kind: Kind) -> RunSpec {
    let (runner, stepper) = rig();
    runner.push_stdout(Some(0), &claude_json(kind.valid(), 0.1));
    kind.call(&stepper).await.expect("the step succeeds");
    let specs = runner.specs();
    assert_eq!(specs.len(), 1);
    specs[0].clone()
}

async fn system_prompt(kind: Kind) -> String {
    arg_after(&one_spec(kind).await, "--system-prompt").to_string()
}

fn error_envelope(cost: f64, result: &str) -> String {
    json!({
        "type": "result",
        "subtype": "error_max_budget_usd",
        "is_error": true,
        "result": result,
        "total_cost_usd": cost,
    })
    .to_string()
}

async fn failing_twice(setup: impl Fn(&FakeRunner)) -> (StepError, usize) {
    let (runner, stepper) = rig();
    setup(&runner);
    setup(&runner);
    let err = stepper
        .frame_node(frame_input())
        .await
        .expect_err("both attempts fail");
    (err, runner.specs().len())
}

// ---------------------------------------------------------------------------
// L10b-1: the command line
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_step_kind_runs_the_cli_read_only_with_exactly_these_arguments_in_order() {
    for kind in KINDS {
        let spec = one_spec(kind).await;
        let a = &spec.args;
        let schema_arg = arg_after(&spec, "--json-schema");
        assert!(!schema_arg.contains('\n'), "{kind:?}: schema is compact");
        assert_eq!(
            serde_json::from_str::<Value>(schema_arg).unwrap(),
            kind.schema(),
            "{kind:?}"
        );
        let expected_head: Vec<&str> = vec!["-p", "--output-format", "json", "--json-schema"];
        assert_eq!(a[..4], expected_head[..], "{kind:?}");
        assert_eq!(
            a[5..15],
            [
                "--model",
                "sonnet",
                "--max-budget-usd",
                "0.75",
                "--tools",
                "Read,Grep,Glob",
                "--allowedTools",
                "Read,Grep,Glob",
                "--strict-mcp-config",
                "--mcp-config",
            ],
            "{kind:?}"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&a[15]).unwrap(),
            json!({"mcpServers": {}}),
            "{kind:?}"
        );
        assert_eq!(
            a[16..20],
            [
                "--no-session-persistence",
                "--setting-sources",
                "project",
                "--system-prompt"
            ],
            "{kind:?}"
        );
        assert!(!a[20].is_empty(), "{kind:?}: a system prompt");
        assert_eq!(a.len(), 21, "{kind:?}: nothing else on the line");
    }
}

#[tokio::test]
async fn the_budget_argument_uses_plain_number_formatting() {
    let runner = Arc::new(FakeRunner::new());
    let s = LambertSettings {
        framer_step_budget_usd: 2.0,
        ..settings()
    };
    let stepper = ClaudeStepper::new(runner.clone(), &s, root());
    runner.push_stdout(Some(0), &claude_json(Kind::Pick.valid(), 0.1));
    stepper.pick(pick_input()).await.unwrap();
    assert_eq!(arg_after(&runner.specs()[0], "--max-budget-usd"), "2");
}

#[tokio::test]
async fn the_four_step_kinds_share_one_system_prefix_and_differ_after_it() {
    let mut prompts = vec![];
    for kind in KINDS {
        prompts.push(system_prompt(kind).await);
    }
    let head = |p: &String| p.chars().take(200).collect::<String>();
    for p in &prompts {
        assert_eq!(head(p), head(&prompts[0]), "a shared prefix");
    }
    for i in 0..prompts.len() {
        for j in (i + 1)..prompts.len() {
            assert_ne!(prompts[i], prompts[j], "kinds {i} and {j} differ");
        }
    }
}

#[tokio::test]
async fn the_step_input_goes_to_stdin_as_pretty_json_under_a_one_line_instruction() {
    for kind in KINDS {
        let spec = one_spec(kind).await;
        assert!(spec.stdin.contains(&kind.input_json()), "{kind:?}");
        let first = spec.stdin.lines().next().unwrap();
        assert!(
            serde_json::from_str::<Value>(first).is_err(),
            "{kind:?}: the first line is an instruction, not JSON"
        );
    }
}

#[tokio::test]
async fn the_run_happens_in_the_given_root_with_the_framer_marker_in_its_environment() {
    for kind in KINDS {
        let spec = one_spec(kind).await;
        assert_eq!(spec.cwd, root(), "{kind:?}");
        assert!(
            spec.env.contains(&("LAMBERT_FRAMER".into(), "1".into())),
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn the_step_timeout_is_the_one_given_and_defaults_to_fifteen_minutes() {
    assert_eq!(ClaudeStepper::DEFAULT_TIMEOUT, Duration::from_secs(900));

    let spec = one_spec(Kind::Frame).await;
    assert_eq!(spec.timeout, Duration::from_secs(15 * 60));

    let runner = Arc::new(FakeRunner::new());
    let stepper = ClaudeStepper::new(runner.clone(), &settings(), root())
        .with_timeout(Duration::from_secs(7));
    runner.push_stdout(Some(0), &claude_json(task_value(), 0.1));
    stepper.frame_node(frame_input()).await.unwrap();
    assert_eq!(runner.specs()[0].timeout, Duration::from_secs(7));
}

// ---------------------------------------------------------------------------
// L10b-2: decoding
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_task_assessment_decodes_with_its_cost() {
    let (runner, stepper) = rig();
    runner.push_stdout(Some(0), &claude_json(task_value(), 0.42));
    let step = stepper.frame_node(frame_input()).await.unwrap();
    assert!(matches!(step.value, Assessment::Task { .. }));
    assert!((step.cost_usd - 0.42).abs() < 1e-9);
}

#[tokio::test]
async fn decompose_and_fork_assessments_decode() {
    let (runner, stepper) = rig();
    runner.push_stdout(
        Some(0),
        &claude_json(
            json!({"assessment": {"kind": "decompose", "children": [{
                "suffix": "a", "title": "A", "grain": "task", "body": "Do a."
            }]}}),
            0.1,
        ),
    );
    runner.push_stdout(
        Some(0),
        &claude_json(
            json!({"assessment": {"kind": "fork", "what": "Which?", "context": "Two fit.",
                   "options": [{"label": "a", "summary": "A."}, {"label": "b", "summary": "B."}]}}),
            0.1,
        ),
    );
    let d = stepper.frame_node(frame_input()).await.unwrap().value;
    assert!(matches!(d, Assessment::Decompose { ref children, .. } if children.len() == 1));
    let f = stepper.frame_node(frame_input()).await.unwrap().value;
    assert!(matches!(f, Assessment::Fork { ref options, .. } if options.len() == 2));
}

#[tokio::test]
async fn answers_and_picks_decode_with_their_cost() {
    let (runner, stepper) = rig();
    runner.push_stdout(
        Some(0),
        &claude_json(
            json!({"answer": {"kind": "chose", "label": "a", "reason": "Fits."}}),
            0.42,
        ),
    );
    runner.push_stdout(
        Some(0),
        &claude_json(
            json!({"answer": {"kind": "escalate", "reason": "Needs the operator."}}),
            0.42,
        ),
    );
    runner.push_stdout(Some(0), &claude_json(Kind::Pick.valid(), 0.42));
    let a = stepper.answer(answer_input()).await.unwrap();
    assert!(matches!(a.value, Answer::Chose { ref label, .. } if label == "a"));
    assert!((a.cost_usd - 0.42).abs() < 1e-9);
    let e = stepper.answer(answer_input()).await.unwrap();
    assert!(matches!(e.value, Answer::Escalate { .. }));
    let p = stepper.pick(pick_input()).await.unwrap();
    assert_eq!(
        p.value,
        Pick {
            chose: "a".into(),
            rejected: vec!["b".into()],
            reason: "Fits.".into()
        }
    );
    assert!((p.cost_usd - 0.42).abs() < 1e-9);
}

#[tokio::test]
async fn resolutions_decode_from_the_resolutions_wrapper() {
    let (runner, stepper) = rig();
    runner.push_stdout(Some(0), &claude_json(resolutions_value(), 0.3));
    let step = stepper.resolve(resolve_input()).await.unwrap();
    assert_eq!(step.value.len(), 2);
    assert_eq!(step.value[0].between[0], "p-demo.g1.a");
    assert!((step.cost_usd - 0.3).abs() < 1e-9);
}

#[tokio::test]
async fn an_envelope_with_only_result_text_decodes_for_every_kind() {
    for kind in KINDS {
        let (runner, stepper) = rig();
        let env = json!({
            "type": "result", "is_error": false,
            "result": kind.valid().to_string(), "total_cost_usd": 0.2
        });
        runner.push_stdout(Some(0), &env.to_string());
        let cost = kind.call(&stepper).await.expect("decodes from result text");
        assert!((cost - 0.2).abs() < 1e-9, "{kind:?}");
        assert_eq!(runner.specs().len(), 1, "{kind:?}");
    }
}

#[tokio::test]
async fn structured_output_wins_over_result_text_when_both_are_present() {
    let (runner, stepper) = rig();
    let env = json!({
        "type": "result", "is_error": false,
        "result": "this is not json at all",
        "structured_output": task_value(), "total_cost_usd": 0.2
    });
    runner.push_stdout(Some(0), &env.to_string());
    let step = stepper.frame_node(frame_input()).await.unwrap();
    assert!(matches!(step.value, Assessment::Task { .. }));
    assert_eq!(runner.specs().len(), 1);
}

// ---------------------------------------------------------------------------
// L10b-3: failures and the one retry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_non_zero_exit_twice_is_cli_failed_after_exactly_two_attempts() {
    let (err, n) = failing_twice(|r| r.push_stdout(Some(1), "boom")).await;
    assert_eq!(err.class(), "cli_failed");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn a_process_killed_without_an_exit_code_twice_is_cli_failed() {
    let (err, n) = failing_twice(|r| r.push_stdout(None, "")).await;
    assert_eq!(err.class(), "cli_failed");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn an_error_envelope_on_a_zero_exit_twice_is_cli_failed() {
    let (err, n) = failing_twice(|r| {
        r.push_stdout(
            Some(0),
            r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"total_cost_usd":0.1}"#,
        )
    })
    .await;
    assert_eq!(err.class(), "cli_failed");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn stdout_that_is_not_json_twice_is_bad_output() {
    let (err, n) = failing_twice(|r| r.push_stdout(Some(0), "not json")).await;
    assert_eq!(err.class(), "bad_output");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn a_structured_output_of_the_wrong_shape_twice_is_bad_output() {
    let (err, n) = failing_twice(|r| {
        r.push_stdout(Some(0), &claude_json(json!({"kind": "task"}), 0.1));
    })
    .await;
    assert_eq!(err.class(), "bad_output");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn a_runner_timeout_twice_is_a_timeout_error() {
    let (err, n) = failing_twice(|r| r.push_error(RunnerError::Timeout)).await;
    assert_eq!(err, StepError::Timeout);
    assert_eq!(err.class(), "timeout");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn a_spawn_failure_twice_is_cli_failed() {
    let (err, n) = failing_twice(|r| r.push_error(RunnerError::Spawn("x".into()))).await;
    assert!(matches!(err, StepError::CliFailed(_)));
    assert_eq!(err.class(), "cli_failed");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn every_step_kind_retries_once_before_failing() {
    for kind in KINDS {
        let (runner, stepper) = rig();
        runner.push_stdout(Some(1), "");
        runner.push_stdout(Some(1), "");
        let err = kind.call(&stepper).await.expect_err("fails");
        assert_eq!(err.class(), "cli_failed", "{kind:?}");
        assert_eq!(runner.specs().len(), 2, "{kind:?}");
    }
}

#[tokio::test]
async fn a_success_on_the_first_try_runs_the_cli_once() {
    let (runner, stepper) = rig();
    runner.push_stdout(Some(0), &claude_json(task_value(), 0.1));
    stepper.frame_node(frame_input()).await.unwrap();
    assert_eq!(runner.specs().len(), 1);
}

#[tokio::test]
async fn a_retry_that_succeeds_costs_both_attempts() {
    let (runner, stepper) = rig();
    runner.push_stdout(Some(0), &error_envelope(0.10, ""));
    runner.push_stdout(Some(0), &claude_json(task_value(), 0.25));
    let step = stepper.frame_node(frame_input()).await.unwrap();
    assert_eq!(runner.specs().len(), 2);
    assert!((step.cost_usd - 0.35).abs() < 1e-9, "got {}", step.cost_usd);
}

#[tokio::test]
async fn a_failed_attempt_with_no_cost_adds_nothing_to_the_retry() {
    let (runner, stepper) = rig();
    runner.push_error(RunnerError::Timeout);
    runner.push_stdout(Some(0), &claude_json(task_value(), 0.25));
    let step = stepper.frame_node(frame_input()).await.unwrap();
    assert_eq!(runner.specs().len(), 2);
    assert!((step.cost_usd - 0.25).abs() < 1e-9, "got {}", step.cost_usd);
}

#[tokio::test]
async fn a_non_zero_exit_with_an_error_envelope_shows_the_reason_as_one_short_line() {
    let (runner, stepper) = rig();
    let reason = format!("API Error: bad request\n{}", "x".repeat(400));
    let out = error_envelope(0.1, &reason);
    runner.push_stdout(Some(1), &out);
    runner.push_stdout(Some(1), &out);
    let err = stepper.frame_node(frame_input()).await.expect_err("fails");
    let text = err.to_string();
    assert!(text.contains("API Error: bad request x"), "{text}");
    assert!(!text.contains('\n'), "{text}");
    assert!(text.len() < 300, "{text}");
}

#[tokio::test]
async fn the_model_text_never_appears_in_an_error() {
    let outputs = [
        json!({"type": "result", "is_error": false,
               "result": "SECRET-MODEL-TEXT not json", "total_cost_usd": 0.1})
        .to_string(),
        error_envelope(0.1, "SECRET-MODEL-TEXT"),
        claude_json(json!({"kind": "task", "note": "SECRET-MODEL-TEXT"}), 0.1),
    ];
    for out in outputs {
        let (runner, stepper) = rig();
        runner.push_stdout(Some(0), &out);
        runner.push_stdout(Some(0), &out);
        let err = stepper.frame_node(frame_input()).await.expect_err("fails");
        for text in [err.to_string(), format!("{err:?}")] {
            assert!(!text.contains("SECRET-MODEL-TEXT"), "leaked in {text}");
        }
    }
}

// ---------------------------------------------------------------------------
// L10b-4: the prompts
// ---------------------------------------------------------------------------

async fn prompts() -> Vec<(Kind, String)> {
    let mut out = vec![];
    for kind in KINDS {
        out.push((kind, system_prompt(kind).await.to_lowercase()));
    }
    out
}

fn assert_mentions(kind: Kind, prompt: &str, words: &[&str]) {
    for w in words {
        assert!(prompt.contains(w), "{kind:?} prompt must mention {w:?}");
    }
}

#[tokio::test]
async fn every_prompt_states_the_read_only_rule() {
    for (kind, p) in prompts().await {
        assert_mentions(kind, &p, &["read", "grep", "glob", "never write"]);
    }
}

#[tokio::test]
async fn every_prompt_takes_the_file_limit_from_the_input_field_rather_than_hard_coding_it() {
    for (kind, p) in prompts().await {
        assert_mentions(kind, &p, &["max_production_files"]);
        assert!(!p.contains("1 to 2"), "{kind:?}");
        assert!(!p.contains("at most 2 files"), "{kind:?}");
    }
}

#[tokio::test]
async fn every_prompt_carries_the_gates_four_tests_and_the_interface_rule() {
    for (kind, p) in prompts().await {
        assert_mentions(
            kind,
            &p,
            &[
                "approach",
                "touches",
                "done_when",
                "open",
                "interfaces.changes",
                "uses",
                "fork",
                "pick_and_record",
            ],
        );
    }
}

#[tokio::test]
async fn each_step_prompt_describes_its_own_output_rules() {
    let all = prompts().await;
    let get = |k: usize| &all[k].1;
    assert_mentions(
        Kind::Frame,
        get(0),
        &["replaces", "feedback", "answers", "history_summary", "keep"],
    );
    assert_mentions(
        Kind::Resolve,
        get(1),
        &["reorder", "merge", "resolution_node", "accept", "commit"],
    );
    assert_mentions(Kind::Answer, get(2), &["escalate", "chose"]);
    assert_mentions(Kind::Pick, get(3), &["rejected", "reason"]);
}

#[tokio::test]
async fn the_prompts_that_write_commitments_say_how_to_write_a_link_so_it_is_seen() {
    let all = prompts().await;
    for (kind, p) in &all[..2] {
        assert_mentions(*kind, p, &["`commits_to`", "full id", "in backticks"]);
        // One instruction, not two phrases that happen to be in the prompt.
        assert!(
            p.split("\n\n")
                .any(|part| part.contains("full id") && part.contains("in backticks")),
            "{kind:?} prompt must say in one place: a full id, or in backticks"
        );
    }
}

#[tokio::test]
async fn no_prompt_names_a_host_a_home_path_a_url_or_an_address() {
    for (kind, p) in prompts().await {
        for banned in ["nostromo", "mother", "~/", "http://", "https://", "@"] {
            assert!(!p.contains(banned), "{kind:?} prompt contains {banned:?}");
        }
    }
}
