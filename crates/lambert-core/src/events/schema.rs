//! Event types. Serde names are a stored contract: fields are snake_case and
//! `event_type` is the variant name.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One line of a session's `<session_id>.jsonl`.
///
/// `session_id` is a UUID assigned at framer run start and written into every
/// node's lineage block; `index` increases within a session, starting at 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub session_id: String,
    pub index: u64,
    pub event_type: EventType,
    /// Typed per [`EventType`] variant; see the variant docs.
    pub payload: Value,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventType {
    /// `{ node_id, parent_id, grain, title, prd_body_sha256? }`
    NodeCreated,
    /// `{ node_id, child_ids }`
    NodeDecomposed,
    /// `{ node_a, node_b, kind: "file"|"interface"|"semantic", detail }`
    ConflictDetected,
    /// `{ question_id, node_id, what, context, options }`
    QuestionRaised,
    /// `{ question_id, resolved_at: EventRef, answer }`
    QuestionAnswered,
    /// `{ node_id, summary, commits_to }`
    ApproachCommitted,
    /// `{ root_id, epoch, change_summary }`
    RequirementsRevised,
    /// `{ summary_id, covers_from: EventRef, covers_through: EventRef, content }`
    LineageSummaryCreated,
    /// `{ run_id, node_id, depth, apply_immediately }`
    RunStarted,
    /// `{ run_id, state, cost_usd, failure? }`
    RunEnded,
    /// `{ between: [a, b], kind, conflict, detail? }`
    ConflictResolved,
    /// `{ node_id, question: { what, options }, chose, rejected, reason }`
    AutoDecided,
}

/// A pointer at one event.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventRef {
    pub session_id: String,
    pub event_index: u64,
}
