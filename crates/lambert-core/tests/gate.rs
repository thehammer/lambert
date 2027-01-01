//! The trivial gate, stated as tests: a node is a task only when it has a
//! committed approach, touches ≤ 8 production files with ≤ 200 estimated
//! lines, has one short done-when, and has nothing left open.
//!
//! Nodes are built by parsing a valid task and then changing the one field
//! under test. Some states the gate must refuse (an empty summary, a two-line
//! done-when, a blocked node with no reason) are rejected by the parser, so
//! they can only be reached by editing the parsed node.

use std::path::Path;

use lambert_core::gate::{
    check, is_test_file, GateReport, MAX_ESTIMATED_LINES, MAX_PRODUCTION_FILES,
};
use lambert_core::scan::Repository;
use lambert_core::schema::Node;
use lambert_core::validate::parse;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const ORDER: [&str; 4] = [
    "approach_committed",
    "touches_count",
    "one_done_when",
    "nothing_open",
];

const PASSING_TASK: &str = "\
node_id: demo.probe
title: Probe
grain: task
status: ready
parent_id: demo
approach:
  summary: Do the probe work in one pass.
  commits_to: [one pass]
  touches: [src/a.rs, src/b.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The probe answers.
created: 2026-12-03
updated: 2026-12-05
";

fn task() -> Node {
    parse(PASSING_TASK).unwrap_or_else(|p| panic!("the base task must parse: {p:?}"))
}

fn with_touches(n: usize) -> Node {
    let mut node = task();
    node.approach.as_mut().unwrap().touches = (0..n).map(|i| format!("src/f{i}.rs")).collect();
    node
}

fn with_done_when(text: &str) -> Node {
    let mut node = task();
    node.done_when = Some(text.to_string());
    node
}

fn with_blocked_on(entries: &[&str]) -> Node {
    let mut node = task();
    node.blocked_on = entries.iter().map(|s| s.to_string()).collect();
    node
}

fn outcome(report: &GateReport, test: &str) -> bool {
    report
        .tests
        .iter()
        .find(|t| t.test == test)
        .unwrap_or_else(|| panic!("the report has no {test} test"))
        .ok
}

fn detail(report: &GateReport, test: &str) -> String {
    report
        .tests
        .iter()
        .find(|t| t.test == test)
        .unwrap()
        .detail
        .clone()
}

fn failed(report: &GateReport) -> Vec<&'static str> {
    report
        .tests
        .iter()
        .filter(|t| !t.ok)
        .map(|t| t.test)
        .collect()
}

// ---------------------------------------------------------------------------
// The limits
// ---------------------------------------------------------------------------

#[test]
fn a_task_may_touch_at_most_eight_production_files() {
    assert_eq!(MAX_PRODUCTION_FILES, 8);
}

#[test]
fn the_estimated_lines_limit_is_two_hundred() {
    assert_eq!(MAX_ESTIMATED_LINES, 200);
}

// ---------------------------------------------------------------------------
// L3a-7: a trivial task passes; a refusal names everything wrong
// ---------------------------------------------------------------------------

#[test]
fn a_task_with_a_committed_approach_few_touches_one_done_when_and_nothing_open_passes() {
    let report = check(&task(), false);
    assert!(report.passes, "{:?}", report.tests);
    assert!(report.tests.iter().all(|t| t.ok));
}

#[test]
fn every_report_carries_all_four_tests_in_the_same_order() {
    let mut empty = task();
    empty.approach = None;
    empty.done_when = None;
    let nodes = [
        task(),
        with_touches(10),
        with_blocked_on(&["operator"]),
        empty,
    ];
    for node in &nodes {
        for open in [false, true] {
            let names: Vec<&str> = check(node, open).tests.iter().map(|t| t.test).collect();
            assert_eq!(names, ORDER);
        }
    }
}

#[test]
fn every_test_in_a_report_explains_itself_whether_it_passes_or_fails() {
    for report in [check(&task(), false), check(&with_touches(10), true)] {
        for t in &report.tests {
            assert!(!t.detail.trim().is_empty(), "{} has no detail", t.test);
        }
    }
}

#[test]
fn the_report_passes_exactly_when_all_four_tests_pass() {
    let cases = [
        check(&task(), false),
        check(&task(), true),
        check(&with_touches(0), false),
        check(&with_done_when("a; b"), false),
        check(&with_blocked_on(&["question:q1"]), false),
    ];
    for report in cases {
        assert_eq!(report.passes, report.tests.iter().all(|t| t.ok));
    }
}

// ---------------------------------------------------------------------------
// L3a-6: one node that is wrong in every way fails all four tests
// ---------------------------------------------------------------------------

fn wrong_in_every_way() -> Node {
    let mut node = task();
    node.approach = None;
    node.done_when = Some("first thing;\nsecond thing".to_string());
    node.blocked_on = vec!["operator".to_string()];
    node
}

#[test]
fn a_node_with_no_approach_and_a_two_line_done_when_and_blocked_on_the_operator_fails_all_four_tests(
) {
    let report = check(&wrong_in_every_way(), false);
    assert!(!report.passes);
    assert_eq!(failed(&report), ORDER.to_vec());
}

#[test]
fn a_node_with_too_many_touches_a_two_line_done_when_and_blocked_on_the_operator_fails_the_other_three_tests_too(
) {
    let mut node = with_touches(9);
    node.done_when = Some("first thing\nsecond thing".to_string());
    node.blocked_on = vec!["operator".to_string()];
    let report = check(&node, true);
    assert!(!report.passes);
    assert!(
        outcome(&report, "approach_committed"),
        "the approach is committed"
    );
    assert_eq!(
        failed(&report),
        vec!["touches_count", "one_done_when", "nothing_open"]
    );
}

#[test]
fn the_touches_failure_states_the_one_to_eight_limit() {
    let report = check(&with_touches(9), false);
    let d = detail(&report, "touches_count");
    assert!(d.contains("1 to 8"), "detail was: {d}");

    let report = check(&with_touches(0), false);
    let d = detail(&report, "touches_count");
    assert!(d.contains("1 to 8"), "detail was: {d}");
}

// ---------------------------------------------------------------------------
// L3a-7: the refusal
// ---------------------------------------------------------------------------

#[test]
fn a_refusal_is_the_not_trivial_error() {
    let refusal = check(&wrong_in_every_way(), false).refusal();
    assert_eq!(refusal["error"], "not_trivial");
}

#[test]
fn a_refusal_lists_every_failed_test_and_not_only_the_first() {
    let refusal = check(&wrong_in_every_way(), false).refusal();
    let listed: Vec<String> = refusal["failed"]
        .as_array()
        .expect("failed is a list")
        .iter()
        .map(|f| f["test"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, ORDER.to_vec());
    for f in refusal["failed"].as_array().unwrap() {
        assert!(
            !f["detail"].as_str().unwrap().trim().is_empty(),
            "each failed test says what is wrong"
        );
    }
}

#[test]
fn a_refusal_lists_only_the_tests_that_failed() {
    let refusal = check(&with_touches(9), false).refusal();
    let listed: Vec<&str> = refusal["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["test"].as_str().unwrap())
        .collect();
    assert_eq!(listed, vec!["touches_count"]);
}

#[test]
fn a_refusals_detail_is_one_line_naming_every_failed_test() {
    let refusal = check(&wrong_in_every_way(), false).refusal();
    let d = refusal["detail"].as_str().expect("detail is a string");
    assert!(!d.trim().is_empty());
    assert!(!d.contains('\n'), "detail must be one line: {d:?}");
    for name in ORDER {
        assert!(d.contains(name), "detail {d:?} does not name {name}");
    }
}

#[test]
fn a_refusals_detail_stays_one_line_when_the_node_has_a_multi_line_done_when() {
    let refusal = check(&with_done_when("one\ntwo\nthree"), false).refusal();
    assert!(!refusal["detail"].as_str().unwrap().contains('\n'));
}

// ---------------------------------------------------------------------------
// approach_committed
// ---------------------------------------------------------------------------

#[test]
fn a_node_with_no_approach_fails_approach_committed() {
    let mut node = task();
    node.approach = None;
    assert!(!outcome(&check(&node, false), "approach_committed"));
}

#[test]
fn a_node_with_an_approach_passes_approach_committed() {
    assert!(outcome(&check(&task(), false), "approach_committed"));
}

#[test]
fn an_approach_with_an_empty_summary_fails_approach_committed() {
    for summary in ["", "   ", "\n"] {
        let mut node = task();
        node.approach.as_mut().unwrap().summary = summary.to_string();
        assert!(
            !outcome(&check(&node, false), "approach_committed"),
            "summary {summary:?} should fail"
        );
    }
}

// ---------------------------------------------------------------------------
// touches_count — production file count
// ---------------------------------------------------------------------------

#[test]
fn a_task_that_touches_no_files_fails_touches_count() {
    assert!(!outcome(&check(&with_touches(0), false), "touches_count"));
}

#[test]
fn a_task_may_touch_one_to_eight_production_files() {
    for n in 1..=8 {
        assert!(
            outcome(&check(&with_touches(n), false), "touches_count"),
            "{n} touches"
        );
    }
}

#[test]
fn a_task_that_touches_nine_or_more_production_files_fails_touches_count() {
    for n in [9, 10, 20] {
        assert!(
            !outcome(&check(&with_touches(n), false), "touches_count"),
            "{n} touches"
        );
    }
}

#[test]
fn a_node_with_no_approach_fails_touches_count() {
    let mut node = task();
    node.approach = None;
    assert!(!outcome(&check(&node, false), "touches_count"));
}

// ---------------------------------------------------------------------------
// touches_count — test file exclusion
// ---------------------------------------------------------------------------

#[test]
fn test_files_do_not_count_toward_the_production_file_limit() {
    let mut node = task();
    node.approach.as_mut().unwrap().touches =
        vec!["src/a.rs".to_string(), "tests/a_test.rs".to_string()];
    assert!(outcome(&check(&node, false), "touches_count"));
}

#[test]
fn eight_production_files_plus_test_files_passes() {
    let mut node = task();
    let mut touches: Vec<String> = (0..8).map(|i| format!("src/f{i}.rs")).collect();
    touches.push("tests/foo_test.rs".to_string());
    touches.push("src/foo_test.rs".to_string());
    node.approach.as_mut().unwrap().touches = touches;
    assert!(outcome(&check(&node, false), "touches_count"));
}

#[test]
fn nine_production_files_even_with_test_files_fails() {
    let mut node = task();
    let mut touches: Vec<String> = (0..9).map(|i| format!("src/f{i}.rs")).collect();
    touches.push("tests/foo_test.rs".to_string());
    node.approach.as_mut().unwrap().touches = touches;
    assert!(!outcome(&check(&node, false), "touches_count"));
}

#[test]
fn is_test_file_matches_common_patterns() {
    assert!(is_test_file("src/foo_test.rs"));
    assert!(is_test_file("tests/foo.rs"));
    assert!(is_test_file("src/foo.test.ts"));
    assert!(is_test_file("src/foo.spec.ts"));
    assert!(is_test_file("src/__tests__/foo.ts"));
    assert!(is_test_file("test_foo.py"));
    assert!(!is_test_file("src/foo.rs"));
    assert!(!is_test_file("src/testing.rs"));
    assert!(!is_test_file("src/contest.rs"));
}

// ---------------------------------------------------------------------------
// touches_count — estimated lines
// ---------------------------------------------------------------------------

#[test]
fn estimated_lines_zero_skips_the_line_check() {
    let mut node = task();
    node.approach.as_mut().unwrap().estimated_lines = 0;
    assert!(outcome(&check(&node, false), "touches_count"));
}

#[test]
fn estimated_lines_at_limit_passes_touches_count() {
    let mut node = task();
    node.approach.as_mut().unwrap().estimated_lines = 200;
    assert!(outcome(&check(&node, false), "touches_count"));
}

#[test]
fn estimated_lines_over_limit_fails_touches_count() {
    let mut node = task();
    node.approach.as_mut().unwrap().estimated_lines = 201;
    assert!(!outcome(&check(&node, false), "touches_count"));
}

#[test]
fn estimated_lines_failure_detail_names_the_limit() {
    let mut node = task();
    node.approach.as_mut().unwrap().estimated_lines = 201;
    let d = detail(&check(&node, false), "touches_count");
    assert!(d.contains("200"), "detail was: {d}");
}

// ---------------------------------------------------------------------------
// one_done_when
// ---------------------------------------------------------------------------

#[test]
fn a_single_short_done_when_passes_one_done_when() {
    assert!(outcome(&check(&task(), false), "one_done_when"));
}

#[test]
fn a_missing_or_blank_done_when_fails_one_done_when() {
    let mut missing = task();
    missing.done_when = None;
    assert!(!outcome(&check(&missing, false), "one_done_when"));
    for blank in ["", "   ", "\n"] {
        assert!(
            !outcome(&check(&with_done_when(blank), false), "one_done_when"),
            "{blank:?} should fail"
        );
    }
}

#[test]
fn a_done_when_spanning_two_lines_fails_one_done_when() {
    assert!(!outcome(
        &check(
            &with_done_when("The client connects\nand the server answers"),
            false
        ),
        "one_done_when"
    ));
}

#[test]
fn a_done_when_with_a_semicolon_fails_one_done_when() {
    assert!(!outcome(
        &check(
            &with_done_when("The client connects; the server answers"),
            false
        ),
        "one_done_when"
    ));
}

#[test]
fn a_done_when_written_as_a_list_fails_one_done_when() {
    for text in [
        "- The client connects",
        "* The client connects",
        "1. The client connects",
        "2) The client connects",
        "12. The client connects",
    ] {
        assert!(
            !outcome(&check(&with_done_when(text), false), "one_done_when"),
            "{text:?} should fail"
        );
    }
}

#[test]
fn a_done_when_that_only_mentions_a_number_or_hyphen_is_not_a_list() {
    for text in [
        "The client connects in 2 steps",
        "Ten-second timeouts are honoured",
    ] {
        assert!(
            outcome(&check(&with_done_when(text), false), "one_done_when"),
            "{text:?} should pass"
        );
    }
}

#[test]
fn a_done_when_longer_than_240_characters_fails_one_done_when() {
    let text = "a".repeat(241);
    assert!(!outcome(
        &check(&with_done_when(&text), false),
        "one_done_when"
    ));
}

#[test]
fn a_done_when_of_exactly_240_characters_passes_one_done_when() {
    let text = "a".repeat(240);
    assert!(outcome(
        &check(&with_done_when(&text), false),
        "one_done_when"
    ));
}

#[test]
fn the_done_when_limit_counts_characters_not_bytes() {
    let at_limit = "é".repeat(240);
    assert!(outcome(
        &check(&with_done_when(&at_limit), false),
        "one_done_when"
    ));
    let over = "é".repeat(241);
    assert!(!outcome(
        &check(&with_done_when(&over), false),
        "one_done_when"
    ));
}

// ---------------------------------------------------------------------------
// nothing_open
// ---------------------------------------------------------------------------

#[test]
fn a_node_that_is_not_blocked_and_has_no_open_question_passes_nothing_open() {
    assert!(outcome(&check(&task(), false), "nothing_open"));
}

#[test]
fn a_node_blocked_on_the_operator_fails_nothing_open() {
    assert!(!outcome(
        &check(&with_blocked_on(&["operator"]), false),
        "nothing_open"
    ));
}

#[test]
fn a_node_blocked_on_a_question_fails_nothing_open() {
    assert!(!outcome(
        &check(&with_blocked_on(&["question:q1"]), false),
        "nothing_open"
    ));
}

#[test]
fn a_node_blocked_on_a_job_or_another_node_still_passes_nothing_open() {
    assert!(outcome(
        &check(&with_blocked_on(&["job:j1"]), false),
        "nothing_open"
    ));
    assert!(outcome(
        &check(&with_blocked_on(&["demo.server.api"]), false),
        "nothing_open"
    ));
    assert!(outcome(
        &check(&with_blocked_on(&["job:j1", "demo.server.api"]), false),
        "nothing_open"
    ));
}

#[test]
fn a_question_among_other_blockers_still_fails_nothing_open() {
    assert!(!outcome(
        &check(&with_blocked_on(&["job:j1", "question:q1"]), false),
        "nothing_open"
    ));
}

#[test]
fn a_node_whose_body_has_an_open_question_fails_nothing_open() {
    let report = check(&task(), true);
    assert!(!outcome(&report, "nothing_open"));
    assert!(!report.passes);
    assert_eq!(failed(&report), vec!["nothing_open"]);
}

#[test]
fn a_failed_nothing_open_says_why() {
    let operator = detail(
        &check(&with_blocked_on(&["operator"]), false),
        "nothing_open",
    );
    let question = detail(
        &check(&with_blocked_on(&["question:q1"]), false),
        "nothing_open",
    );
    let body = detail(&check(&task(), true), "nothing_open");
    for d in [&operator, &question, &body] {
        assert!(!d.trim().is_empty());
    }
    assert_ne!(operator, body);
    assert_ne!(question, body);
}

// ---------------------------------------------------------------------------
// Over the fixture tree: the gate with the scan's open-question flag
// ---------------------------------------------------------------------------

#[test]
fn over_the_fixture_tree_only_the_node_with_an_open_question_is_refused_among_the_tasks() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tree");
    let snap = Repository::new(root).scan();
    let mut refused = Vec::new();
    let mut tasks = 0;
    for f in snap.files.iter().filter(|f| f.node.approach.is_some()) {
        tasks += 1;
        let report = check(&f.node, f.body_has_open_question);
        if !report.passes {
            assert_eq!(failed(&report), vec!["nothing_open"], "{}", f.node.node_id);
            refused.push(f.node.node_id.clone());
        }
    }
    assert!(tasks >= 8, "the fixture's tasks went missing");
    assert_eq!(refused, vec!["demo.client".to_string()]);
}

#[test]
fn a_goal_with_no_approach_and_no_done_when_is_not_a_task() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tree");
    let snap = Repository::new(root).scan();
    let goal = snap
        .files
        .iter()
        .find(|f| f.node.node_id == "demo.server")
        .unwrap();
    let report = check(&goal.node, goal.body_has_open_question);
    assert!(!report.passes);
    assert_eq!(
        failed(&report),
        vec!["approach_committed", "touches_count", "one_done_when"]
    );
}

// ---------------------------------------------------------------------------
// Warnings: a task may go unestimated, and the report says so
// ---------------------------------------------------------------------------

fn estimated(lines: u32) -> Node {
    let mut node = task();
    node.approach.as_mut().unwrap().estimated_lines = lines;
    node
}

#[test]
fn a_task_with_no_estimate_passes_the_gate_with_the_warning_not_estimated() {
    let node = task();
    assert_eq!(node.approach.as_ref().unwrap().estimated_lines, 0);

    let report = check(&node, false);

    assert!(report.passes, "{:?}", report.tests);
    assert_eq!(report.warnings, ["not estimated"]);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["warnings"],
        serde_json::json!(["not estimated"])
    );
}

#[test]
fn a_task_with_no_estimate_is_warned_about_even_when_it_fails_the_gate() {
    let report = check(&with_touches(10), false);

    assert!(!report.passes);
    assert_eq!(report.warnings, ["not estimated"]);
}

#[test]
fn an_estimated_task_has_no_warnings_and_its_report_omits_the_key() {
    for lines in [1, 200, 201] {
        let report = check(&estimated(lines), false);

        assert!(report.warnings.is_empty(), "{lines}: {:?}", report.warnings);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("warnings").is_none(), "{lines}: {json}");
    }
}
