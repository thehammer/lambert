//! The trivial gate: the four tests a node must pass to be a task.
//!
//! Every test is evaluated on every call, so a refusal names everything that
//! is wrong at once.

use serde::Serialize;
use serde_json::{json, Value};

use crate::schema::Node;

/// The most files a task may touch. The limit is stated in four places: this
/// constant, its test (`tests/gate.rs`), the PRD's definition of a task, and
/// the framer prompt. Change all four together.
pub const TASK_MAX_FILES: usize = 2;

/// The longest `done_when` a task may carry, in characters.
const DONE_WHEN_MAX_CHARS: usize = 240;

/// The outcome of one gate test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateTest {
    pub test: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// The outcome of all four gate tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateReport {
    pub passes: bool,
    pub tests: Vec<GateTest>,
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
    GateReport {
        passes: tests.iter().all(|t| t.ok),
        tests,
    }
}

fn result(test: &'static str, problem: Option<String>, ok_detail: &str) -> GateTest {
    GateTest {
        test,
        ok: problem.is_none(),
        detail: problem.unwrap_or_else(|| ok_detail.to_string()),
    }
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

fn touches_count(node: &Node) -> GateTest {
    let n = node.approach.as_ref().map_or(0, |a| a.touches.len());
    let detail = format!("touches lists {n} files; a task may touch 1 to {TASK_MAX_FILES}");
    GateTest {
        test: "touches_count",
        ok: (1..=TASK_MAX_FILES).contains(&n),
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
