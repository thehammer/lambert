//! The trivial gate: the four tests a node must pass to be a task.
//!
//! Every test is evaluated on every call, so a refusal names everything that
//! is wrong at once.

use serde::Serialize;
use serde_json::{json, Value};

use crate::schema::{Grain, Node};

/// The most production (non-test) files a task may touch.
/// A file is a test file when its path matches common test-file patterns;
/// test files do not count against this limit or against `MAX_ESTIMATED_LINES`.
/// The limit is stated in four places: this constant, `tests/gate.rs`, the
/// PRD's definition of a task, and the framer prompt. Change all four together.
pub const MAX_PRODUCTION_FILES: usize = 8;

/// The most estimated production lines a task may change. A task whose
/// `approach.estimated_lines` is 0 (not estimated) is not checked.
pub const MAX_ESTIMATED_LINES: u32 = 200;

/// The longest `done_when` a task may carry, in characters.
const DONE_WHEN_MAX_CHARS: usize = 240;

/// The outcome of one gate test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateTest {
    pub test: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// The outcome of all gate tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateReport {
    pub passes: bool,
    pub tests: Vec<GateTest>,
    /// What is worth knowing but does not fail the gate.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl GateReport {
    /// The tool refusal for a node that fails the gate.
    pub fn refusal(&self) -> Value {
        let failed: Vec<&GateTest> = self.tests.iter().filter(|t| !t.ok).collect();
        let names: Vec<&str> = failed.iter().map(|t| t.test).collect();
        json!({
            "error": "not_trivial",
            "detail": format!("fails the trivial gate: {}", names.join(", ")),
            "failed": failed
                .iter()
                .map(|t| json!({ "test": t.test, "detail": t.detail }))
                .collect::<Vec<_>>(),
        })
    }
}

/// Run every gate test against `node`. `body_has_open_question` comes from the
/// scan of the node's file.
pub fn check(node: &Node, body_has_open_question: bool) -> GateReport {
    let tests = vec![
        approach_committed(node),
        touches_count(node),
        one_done_when(node),
        nothing_open(node, body_has_open_question),
    ];
    let unestimated = node.grain == Grain::Task
        && node
            .approach
            .as_ref()
            .is_some_and(|a| a.estimated_lines == 0);
    GateReport {
        passes: tests.iter().all(|t| t.ok),
        tests,
        warnings: unestimated
            .then(|| "not estimated".to_string())
            .into_iter()
            .collect(),
    }
}

fn result(test: &'static str, problem: Option<String>, ok_detail: &str) -> GateTest {
    GateTest {
        test,
        ok: problem.is_none(),
        detail: problem.unwrap_or_else(|| ok_detail.to_string()),
    }
}

/// True when `path` looks like a test file by common naming conventions.
/// Test files are excluded from both the production-file count and the
/// estimated-lines check.
pub fn is_test_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    // Directory-based: path segments named "tests", "test", "spec", or "__tests__"
    for segment in lower.split('/') {
        if matches!(segment, "tests" | "test" | "spec" | "__tests__") {
            return true;
        }
    }
    // Filename-based patterns
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.ends_with("_test.rs")
        || name.ends_with("_test.go")
        || name.ends_with("_test.py")
        || name.ends_with("_spec.rb")
        || name.ends_with(".test.ts")
        || name.ends_with(".spec.ts")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.tsx")
        || name.ends_with(".test.js")
        || name.ends_with(".spec.js")
        || name.starts_with("test_")
}

// `committed_at` is mandatory whenever an approach exists, so a present
// approach is a committed one.
fn approach_committed(node: &Node) -> GateTest {
    let problem = match &node.approach {
        None => Some("no approach is committed".to_string()),
        Some(a) if a.summary.trim().is_empty() => Some("the approach summary is empty".into()),
        Some(_) => None,
    };
    result("approach_committed", problem, "an approach is committed")
}

/// Checks both production-file count and estimated-line count. Test files are
/// excluded. `estimated_lines == 0` means "not estimated" and skips the line check.
fn touches_count(node: &Node) -> GateTest {
    let approach = match &node.approach {
        Some(a) => a,
        None => {
            let detail =
                format!("0 production files; a task must touch 1 to {MAX_PRODUCTION_FILES}");
            return GateTest {
                test: "touches_count",
                ok: false,
                detail,
            };
        }
    };
    let (prod, _test): (Vec<_>, Vec<_>) = approach.touches.iter().partition(|p| !is_test_file(p));
    let n = prod.len();
    let est = approach.estimated_lines;

    if !(1..=MAX_PRODUCTION_FILES).contains(&n) {
        let detail = format!("{n} production files; a task may touch 1 to {MAX_PRODUCTION_FILES}");
        return GateTest {
            test: "touches_count",
            ok: false,
            detail,
        };
    }
    if est > MAX_ESTIMATED_LINES {
        let detail = format!("estimated {est} production lines; limit is {MAX_ESTIMATED_LINES}");
        return GateTest {
            test: "touches_count",
            ok: false,
            detail,
        };
    }
    let detail = match est {
        0 => format!("{n} production files"),
        _ => format!("{n} production files, ~{est} lines estimated"),
    };
    GateTest {
        test: "touches_count",
        ok: true,
        detail,
    }
}

fn one_done_when(node: &Node) -> GateTest {
    let problem = match node.done_when.as_deref().map(str::trim) {
        None | Some("") => Some("done_when is empty".to_string()),
        Some(d) if d.lines().count() > 1 => Some("done_when spans more than one line".into()),
        Some(d) if d.contains(';') => {
            Some("done_when contains ';', so it lists several things".into())
        }
        Some(d) if has_list_marker(d) => Some("done_when is a list, not one condition".into()),
        Some(d) if d.chars().count() > DONE_WHEN_MAX_CHARS => Some(format!(
            "done_when is {} characters; the limit is {DONE_WHEN_MAX_CHARS}",
            d.chars().count()
        )),
        Some(_) => None,
    };
    result("one_done_when", problem, "done_when is one short condition")
}

fn has_list_marker(s: &str) -> bool {
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    s.starts_with("- ")
        || s.starts_with("* ")
        || s.starts_with("+ ")
        || (digits > 0 && matches!(s[digits..].chars().next(), Some('.' | ')')))
}

fn nothing_open(node: &Node, body_has_open_question: bool) -> GateTest {
    let mut problems = Vec::new();
    if node.blocked_on.iter().any(|b| b == "operator") {
        problems.push("blocked on the operator");
    }
    if node.blocked_on.iter().any(|b| b.starts_with("question:")) {
        problems.push("blocked on a question");
    }
    if body_has_open_question {
        problems.push("the body has an open question");
    }
    let problem = (!problems.is_empty()).then(|| problems.join("; "));
    result("nothing_open", problem, "nothing is left open")
}
