#![cfg(feature = "test-support")]
//! The Claude CLI summarizer (L10c), stated as tests: the command line a
//! summary builds, how a plain-text envelope decodes, and how failures are
//! classified. Everything runs against `FakeRunner`; nothing starts a process.
//! Everything is synthetic.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use lambert_core::config::LambertSettings;
use lambert_core::events::schema::{Event, EventType};
use lambert_core::events::summarize::{SummarizeError, Summarizer};
use lambert_core::framer::runner::{FakeRunner, RunSpec, RunnerError};
use lambert_core::framer::summarizer::ClaudeSummarizer;
use serde_json::json;

const BUDGET: f64 = 0.4;
const PROSE: &str = "The team committed to one pass and settled the storage question.";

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

fn rig() -> (Arc<FakeRunner>, ClaudeSummarizer) {
    let runner = Arc::new(FakeRunner::new());
    let summarizer = ClaudeSummarizer::new(runner.clone(), &settings(), root());
    (runner, summarizer)
}

fn events() -> Vec<Event> {
    let at = Utc.with_ymd_and_hms(2026, 12, 23, 15, 30, 0).unwrap();
    vec![
        Event {
            session_id: "s-1".into(),
            index: 0,
            event_type: EventType::NodeCreated,
            payload: json!({ "node_id": "p-demo", "parent_id": null, "grain": "goal", "title": "Demo" }),
            timestamp: at,
        },
        Event {
            session_id: "s-1".into(),
            index: 1,
            event_type: EventType::NodeDecomposed,
            payload: json!({ "node_id": "p-demo", "child_ids": ["p-demo.a", "p-demo.b"] }),
            timestamp: at,
        },
    ]
}

fn success(result: &str, cost: f64) -> String {
    json!({
        "type": "result",
        "is_error": false,
        "subtype": "success",
        "result": result,
        "total_cost_usd": cost,
    })
    .to_string()
}

fn only_spec(runner: &FakeRunner) -> RunSpec {
    let specs = runner.specs();
    assert_eq!(specs.len(), 1, "exactly one run");
    specs.into_iter().next().unwrap()
}

fn arg_after<'a>(spec: &'a RunSpec, flag: &str) -> &'a str {
    let at = spec
        .args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("no {flag} in {:?}", spec.args));
    spec.args
        .get(at + 1)
        .unwrap_or_else(|| panic!("nothing after {flag}"))
}

async fn failure_of(summarizer: &ClaudeSummarizer) -> SummarizeError {
    match summarizer.summarize(&events(), BUDGET).await {
        Ok(_) => panic!("the summary succeeded"),
        Err(e) => e,
    }
}

fn error_text(e: &SummarizeError) -> String {
    format!("{e:?}")
}

// ---------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_summary_is_the_prose_in_the_result_field_with_its_cost() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    let summary = summarizer.summarize(&events(), BUDGET).await.unwrap();

    assert_eq!(summary.content, PROSE);
    assert!(
        (summary.cost_usd - 0.03).abs() < 1e-9,
        "{}",
        summary.cost_usd
    );
}

#[tokio::test]
async fn a_summary_with_no_reported_cost_costs_nothing() {
    let (runner, summarizer) = rig();
    runner.push_stdout(
        Some(0),
        &json!({ "type": "result", "is_error": false, "result": PROSE }).to_string(),
    );

    let summary = summarizer.summarize(&events(), BUDGET).await.unwrap();

    assert_eq!(summary.content, PROSE);
    assert_eq!(summary.cost_usd, 0.0);
}

// ---------------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_run_asks_for_plain_text_not_a_json_schema() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    let spec = only_spec(&runner);
    assert!(
        !spec.args.iter().any(|a| a == "--json-schema"),
        "{:?}",
        spec.args
    );
}

#[tokio::test]
async fn the_run_has_no_tools_and_no_mcp_servers() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    let spec = only_spec(&runner);
    assert_eq!(arg_after(&spec, "--tools"), "");
    assert!(spec.args.iter().any(|a| a == "--strict-mcp-config"));
    assert!(
        !spec.args.iter().any(|a| a == "--allowedTools"),
        "{:?}",
        spec.args
    );
}

#[tokio::test]
async fn the_run_is_capped_at_the_budget_the_caller_gave() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    let spec = only_spec(&runner);
    let cap: f64 = arg_after(&spec, "--max-budget-usd").parse().unwrap();
    assert_eq!(cap, BUDGET);
}

#[tokio::test]
async fn the_run_uses_the_configured_model() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    assert_eq!(arg_after(&only_spec(&runner), "--model"), "sonnet");
}

#[tokio::test]
async fn the_system_prompt_is_the_summary_prompt_alone() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    let prompt = arg_after(&only_spec(&runner), "--system-prompt").to_string();
    assert_eq!(
        prompt.trim(),
        include_str!("../src/framer/prompts/summarize.md").trim()
    );
    assert!(
        !prompt.contains(include_str!("../src/framer/prompts/system.md").trim()),
        "the framing prompt is not part of a summary run"
    );
}

#[tokio::test]
async fn stdin_carries_one_json_line_per_event_in_order() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));
    let events = events();

    summarizer.summarize(&events, BUDGET).await.unwrap();

    let spec = only_spec(&runner);
    let decoded: Vec<Event> = spec
        .stdin
        .lines()
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .collect();
    assert_eq!(decoded, events);
}

#[tokio::test]
async fn the_run_happens_in_the_root_and_marks_itself_as_the_framer() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    let spec = only_spec(&runner);
    assert_eq!(spec.cwd, root());
    assert!(spec
        .env
        .iter()
        .any(|(k, v)| k == "LAMBERT_FRAMER" && v == "1"));
}

#[tokio::test]
async fn the_timeout_can_be_set() {
    let runner = Arc::new(FakeRunner::new());
    let summarizer = ClaudeSummarizer::new(runner.clone(), &settings(), root())
        .with_timeout(Duration::from_secs(7));
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    summarizer.summarize(&events(), BUDGET).await.unwrap();

    assert_eq!(only_spec(&runner).timeout, Duration::from_secs(7));
}

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_run_that_spent_its_budget_is_budget_exhausted() {
    let (runner, summarizer) = rig();
    runner.push_stdout(
        Some(1),
        &json!({
            "type": "result",
            "is_error": true,
            "subtype": "error_max_budget_usd",
            "total_cost_usd": 0.41,
        })
        .to_string(),
    );

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::BudgetExhausted), "{err:?}");
}

#[tokio::test]
async fn a_timeout_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_error(RunnerError::Timeout);

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn a_process_that_cannot_start_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_error(RunnerError::Spawn("no such file".into()));

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn a_non_zero_exit_for_any_other_reason_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_stdout(
        Some(1),
        &json!({
            "type": "result", "is_error": true, "subtype": "error_during_execution",
            "result": "the model said something private",
        })
        .to_string(),
    );

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn a_run_killed_without_an_exit_code_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_stdout(None, "");

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn output_that_is_not_an_envelope_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(0), "not json at all");

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn an_error_envelope_with_a_zero_exit_is_a_failure() {
    let (runner, summarizer) = rig();
    runner.push_stdout(
        Some(0),
        &json!({ "type": "result", "is_error": true, "result": "oops" }).to_string(),
    );

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn an_empty_or_blank_result_is_a_failure() {
    for result in ["", "   \n"] {
        let (runner, summarizer) = rig();
        runner.push_stdout(Some(0), &success(result, 0.02));

        let err = failure_of(&summarizer).await;

        assert!(
            matches!(err, SummarizeError::Failed(_)),
            "{result:?}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_failure_is_never_retried() {
    let (runner, summarizer) = rig();
    runner.push_stdout(Some(1), "boom");
    runner.push_stdout(Some(0), &success(PROSE, 0.03));

    let err = failure_of(&summarizer).await;

    assert!(matches!(err, SummarizeError::Failed(_)), "{err:?}");
    assert_eq!(runner.specs().len(), 1, "one attempt only");
}

#[tokio::test]
async fn a_failure_message_never_carries_the_models_text() {
    let secret = "SECRET-MODEL-TEXT-4721";
    let cases: Vec<(Option<i32>, String)> = vec![
        (
            Some(1),
            json!({ "is_error": true, "subtype": "error_during_execution", "result": secret })
                .to_string(),
        ),
        (
            Some(0),
            json!({ "is_error": true, "result": secret }).to_string(),
        ),
        (Some(0), format!("{secret} is not json")),
        (Some(2), secret.to_string()),
        (None, secret.to_string()),
    ];
    for (exit, stdout) in cases {
        let (runner, summarizer) = rig();
        runner.push_stdout(exit, &stdout);

        let err = failure_of(&summarizer).await;

        assert!(!error_text(&err).contains(secret), "exit {exit:?}: {err:?}");
    }
}
