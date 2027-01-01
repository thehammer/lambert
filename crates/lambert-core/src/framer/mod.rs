//! The framer's step contract and the draft tree it works on.
//!
//! The framer turns a node into a tree whose leaves are tasks. Its shape is
//! deterministic Rust; every judgment is one call on a [`FrameStepper`]. This
//! module holds that contract (the trait, its input and output types, the
//! notifier port) and [`draft::Draft`], the in-memory copy of the tree the
//! loop edits so nothing touches disk until a proposal is applied.
//!
//! **Inputs** are `Clone + Debug + Serialize`: they may embed stored schema
//! types. **Outputs** are `Serialize + Deserialize` and snake_case, and never
//! carry stored types (a step must not invent `committed_at`,
//! `constraints_read` or `pick_reason`); they use the framer-local drafts
//! below, which the loop turns into stored ones. [`Assessment`] and [`Answer`]
//! are internally tagged with a `kind` field so a CLI's JSON Schema is a plain
//! object with a discriminator.
//!
//! The crate spawns no task and no process. The host runs the loop and renders
//! a [`RunNotice`] however it reaches its sessions.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::conflicts::Conflict;
use crate::resolve::ResolveKind;
use crate::schema::{Approach, ConflictKind, Grain, Question, Status};
use crate::status::FrameRunState;

pub mod draft;

// ---------------------------------------------------------------------------
// The trait
// ---------------------------------------------------------------------------

/// The four judgments the framer asks for. Object-safe.
#[async_trait]
pub trait FrameStepper: Send + Sync {
    /// Assess one node: a task, a decomposition or a fork.
    async fn frame_node(&self, input: FrameInput) -> Result<Step<Assessment>, StepError>;
    /// Resolve unresolved conflicts among a goal's children.
    async fn resolve(&self, input: ResolveInput) -> Result<Step<Vec<ResolutionDraft>>, StepError>;
    /// Answer a child's question from an ancestor, or escalate it.
    async fn answer(&self, input: AnswerInput) -> Result<Step<Answer>, StepError>;
    /// Pick between a question's options (`pick_and_record`).
    async fn pick(&self, input: PickInput) -> Result<Step<Pick>, StepError>;
}

/// A step's value and what it cost.
#[derive(Debug, Clone, PartialEq)]
pub struct Step<T> {
    pub value: T,
    pub cost_usd: f64,
}

/// Why a step failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepError {
    CliFailed(String),
    Timeout,
    BadOutput(String),
}

impl StepError {
    /// `"cli_failed"`, `"timeout"` or `"bad_output"`.
    pub fn class(&self) -> &'static str {
        match self {
            StepError::CliFailed(_) => "cli_failed",
            StepError::Timeout => "timeout",
            StepError::BadOutput(_) => "bad_output",
        }
    }
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StepError::CliFailed(d) => write!(f, "cli_failed: {d}"),
            StepError::Timeout => write!(f, "timeout"),
            StepError::BadOutput(d) => write!(f, "bad_output: {d}"),
        }
    }
}

impl std::error::Error for StepError {}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// A node as a step sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeView {
    pub id: String,
    pub title: String,
    pub grain: Grain,
    pub status: Status,
    pub body: String,
    pub approach: Option<Approach>,
}

/// A sibling: like a [`NodeView`] without its body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SiblingView {
    pub id: String,
    pub title: String,
    pub grain: Grain,
    pub status: Status,
    pub approach: Option<Approach>,
}

/// A child that already exists under the node being framed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChildView {
    pub id: String,
    pub title: String,
    pub status: Status,
    /// Whether the framer may keep it rather than replace it.
    pub keepable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailedJob {
    pub id: String,
    pub failure_reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnsweredQuestion {
    pub question: Question,
    pub answer: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FrameInput {
    pub node: NodeView,
    /// Nearest first, root last, bodies included.
    pub ancestors: Vec<NodeView>,
    pub siblings: Vec<SiblingView>,
    pub sibling_conflicts: Vec<Conflict>,
    pub existing_children: Vec<ChildView>,
    pub failed_jobs: Vec<FailedJob>,
    pub answers: Vec<AnsweredQuestion>,
    pub feedback: Vec<String>,
    pub max_production_files: usize,
    pub max_estimated_lines: u32,
    pub may_fork: bool,
    /// Levels left to frame; `None` means all.
    pub depth_left: Option<u32>,
    /// The lineage summary supplied under context pressure.
    pub history_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolveInput {
    pub parent: NodeView,
    pub ancestors: Vec<NodeView>,
    pub children: Vec<SiblingView>,
    pub unresolved: Vec<Conflict>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnswerInput {
    pub at: NodeView,
    pub ancestors: Vec<NodeView>,
    pub question: Question,
}

#[derive(Debug, Clone, Serialize)]
pub struct PickInput {
    pub node: NodeView,
    pub ancestors: Vec<NodeView>,
    pub question: Question,
}

// ---------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfacesDraft {
    #[serde(default)]
    pub changes: Vec<String>,
    #[serde(default)]
    pub uses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub creates: Vec<String>,
}

/// An approach as a step proposes it. The loop sets `committed_at` and
/// `constraints_read`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApproachDraft {
    pub summary: String,
    pub commits_to: Vec<String>,
    pub touches: Vec<String>,
    pub interfaces: InterfacesDraft,
    /// Estimated production lines changed. A task needs more than 0.
    pub estimated_lines: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionDraft {
    pub label: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewNodeDraft {
    pub node_id: String,
    pub title: String,
    pub grain: Grain,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub approach: Option<ApproachDraft>,
    #[serde(default)]
    pub done_when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildDraft {
    pub suffix: String,
    pub title: String,
    pub grain: Grain,
    pub body: String,
    #[serde(default)]
    pub approach: Option<ApproachDraft>,
    #[serde(default)]
    pub done_when: Option<String>,
    /// A sibling suffix or an existing id.
    #[serde(default)]
    pub after: Vec<String>,
    /// An existing child id to keep as is.
    #[serde(default)]
    pub keep: Option<String>,
    #[serde(default)]
    pub replaces: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticDraft {
    pub a: String,
    pub b: String,
    pub detail: String,
}

/// What assessing a node yields. Internally tagged: `{"kind": "task", ...}`,
/// `"decompose"` or `"fork"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Assessment {
    Task {
        approach: ApproachDraft,
        done_when: String,
    },
    Decompose {
        #[serde(default)]
        approach: Option<ApproachDraft>,
        children: Vec<ChildDraft>,
        #[serde(default)]
        semantic_conflicts: Vec<SemanticDraft>,
    },
    Fork {
        what: String,
        context: String,
        options: Vec<OptionDraft>,
    },
}

/// A goal's approach, committed so a semantic conflict can be resolved ("both
/// sides commit first").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApproachCommit {
    pub node_id: String,
    pub approach: ApproachDraft,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolutionDraft {
    pub between: [String; 2],
    pub kind: ResolveKind,
    #[serde(default)]
    pub conflict: Option<ConflictKind>,
    #[serde(default)]
    pub first: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub new_node: Option<NewNodeDraft>,
    #[serde(default)]
    pub commit: Vec<ApproachCommit>,
}

/// An answer to a child's question. Internally tagged: `"chose"` or
/// `"escalate"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    Chose { label: String, reason: String },
    Escalate { reason: String },
}

/// The step output for [`FrameStepper::pick`]. (`schema::Pick` is the stored
/// `pick_reason` entry written from it.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub chose: String,
    pub rejected: Vec<String>,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Notifier port
// ---------------------------------------------------------------------------

/// What a finished run tells the operator's session.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunNotice {
    pub run_id: String,
    pub node_id: String,
    pub state: FrameRunState,
    /// Open questions the run left.
    pub questions: usize,
}

/// The host renders a [`RunNotice`] as a session notice; the crate never knows
/// how sessions are reached.
pub trait FrameNotifier: Send + Sync {
    fn run_finished(&self, tag: Option<&str>, notice: RunNotice) -> Result<(), String>;
}

// ---------------------------------------------------------------------------
// Later slices add their modules and re-exports below, one block each.
// ---------------------------------------------------------------------------

// framer: escalation (L9b)

pub mod escalate;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;

// framer: proposal (L9c)

pub mod proposal;

// framer: loop (L9d)

pub mod run;

// framer: frame op (L9e)

pub mod frame;
pub use frame::{FrameEngine, FrameOutcome};

// framer: lineage hooks (L9f)

pub mod pressure;

// framer: runner and schemas (L10a)

pub mod runner;
pub mod schema;

// framer: claude stepper (L10b)

pub mod claude;

// framer: summarizer (L10c)

pub mod summarizer;
