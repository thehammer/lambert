//! The node schema: the shape of front matter after validation.

use std::cmp::Ordering;

use chrono::{DateTime, FixedOffset, NaiveDate, TimeZone, Utc};
use chrono_tz::America::Chicago;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Grain {
    Goal,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Framing,
    Ready,
    Blocked,
    InProgress,
    Done,
    Abandoned,
}

impl Status {
    /// Done and abandoned nodes take no further work.
    pub fn is_closed(self) -> bool {
        matches!(self, Status::Done | Status::Abandoned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Priority {
    High,
    Medium,
    Low,
    Someday,
}

impl Priority {
    /// Lower sorts first.
    pub fn rank(self) -> u8 {
        match self {
            Priority::High => 0,
            Priority::Medium => 1,
            Priority::Low => 2,
            Priority::Someday => 3,
        }
    }

    /// Sort rank of an optional priority: `None` sorts after `Someday`.
    pub fn sort_rank(p: Option<Priority>) -> u8 {
        p.map_or(4, Priority::rank)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramerMode {
    StopAndAsk,
    PickAndRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionKind {
    Reorder,
    Merge,
    ResolutionNode,
    Accept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    File,
    Interface,
    Semantic,
}

/// A date, or an instant with an offset.
///
/// Stamps order by instant; a date is its Chicago midnight. Equality is
/// structural, so a date and the instant of its Chicago midnight compare
/// `Equal` under `cmp` but are not `==`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    Date(NaiveDate),
    At(DateTime<FixedOffset>),
}

impl Stamp {
    pub fn instant(&self) -> DateTime<Utc> {
        match self {
            Stamp::At(at) => at.with_timezone(&Utc),
            Stamp::Date(d) => {
                let midnight = d.and_hms_opt(0, 0, 0).expect("midnight is valid");
                Chicago
                    .from_local_datetime(&midnight)
                    .earliest()
                    .map(|t| t.with_timezone(&Utc))
                    .unwrap_or_else(|| Utc.from_utc_datetime(&midnight))
            }
        }
    }
}

impl PartialOrd for Stamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Stamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.instant().cmp(&other.instant())
    }
}

impl Serialize for Stamp {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Stamp::Date(d) => s.serialize_str(&d.format("%Y-%m-%d").to_string()),
            Stamp::At(at) => s.serialize_str(&at.to_rfc3339()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Interfaces {
    pub changes: Vec<String>,
    pub uses: Vec<String>,
    /// Names this work makes that do not exist yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub creates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pick {
    pub question: String,
    pub chose: String,
    pub rejected: Vec<String>,
    pub reason: String,
    pub at: Stamp,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Approach {
    pub summary: String,
    pub commits_to: Vec<String>,
    /// Repo-relative paths.
    pub touches: Vec<String>,
    pub interfaces: Interfaces,
    pub constraints_read: Vec<String>,
    pub committed_at: Stamp,
    pub pick_reason: Vec<Pick>,
    /// Estimated production lines changed (added + removed). 0 = not estimated.
    pub estimated_lines: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Resolution {
    pub with: String,
    pub kind: ResolutionKind,
    pub conflict: ConflictKind,
    pub detail: String,
    pub at: Stamp,
    pub first: Option<String>,
    pub node: Option<String>,
    pub reason: Option<String>,
}

/// How a join was answered. See [`crate::joins`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinAnswerKind {
    Owner,
    First,
    Separate,
    SameThing,
    Order,
    SideBySide,
    /// The name a task was to create is no longer needed. See [`crate::built`].
    Dropped,
}

/// One side of an answered join: the node, and what it had planned then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JoinSide {
    pub node_id: String,
    pub hash: String,
}

/// The stored answer to a join, kept on the lowest goal above all its sides.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinAnswer {
    pub key: String,
    pub answer: JoinAnswerKind,
    pub by: String,
    pub at: Stamp,
    pub names: Vec<String>,
    pub sides: Vec<JoinSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Repo-relative path of a test file both sides test against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    /// What proves the join works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuestionOption {
    pub label: String,
    pub summary: String,
}

/// A question the framer needs the operator to answer (at least two options).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Question {
    pub question_id: String,
    pub what: String,
    pub context: String,
    pub options: Vec<QuestionOption>,
    pub escalated_from: Option<String>,
    pub escalated_at: Option<Stamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum BlockedReason {
    Line(String),
    Question(Question),
}

/// Where the framer created a node from. Written by the framer, never by the
/// file layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lineage {
    pub session_id: String,
    pub event_index: u64,
    pub epoch: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Node {
    pub node_id: String,
    pub title: String,
    pub grain: Grain,
    pub status: Status,
    pub parent_id: Option<String>,
    pub after: Vec<String>,
    /// `"operator"`, `"job:<id>"`, `"question:<id>"` or a node id.
    pub blocked_on: Vec<String>,
    pub blocked_reason: Option<BlockedReason>,
    pub approach: Option<Approach>,
    pub done_when: Option<String>,
    pub conflicts_with: Vec<String>,
    pub resolution: Vec<Resolution>,
    /// Goals only: the answers to the joins beneath it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub joins: Vec<JoinAnswer>,
    /// The key of the join this extra task exists to settle or prove.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_join: Option<String>,
    pub framer_mode: Option<FramerMode>,
    pub lineage: Option<Lineage>,
    pub superseded_by: Option<String>,
    /// Ids of execution jobs in the host's job runner. The stored key keeps
    /// its historical name.
    pub mother_jobs: Vec<String>,
    pub prs: Vec<String>,
    pub plan_docs: Vec<String>,
    /// Roots only.
    pub priority: Option<Priority>,
    /// Roots only, kebab-case.
    pub tags: Vec<String>,
    pub created: NaiveDate,
    pub updated: NaiveDate,
}
