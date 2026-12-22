//! The host boundary for linking: the job and PR facts Lambert needs, and the
//! one trait the host implements to supply them.
//!
//! Lambert never reads a job runner's files or a code host's API. The host
//! reads its own stores, maps them onto these host-neutral types and hands
//! them over through [`LinkSources`]; [`crate::links`] derives links from them.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

/// Where a job is in its life, as the host reports it (live state already
/// overlaid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Ready,
    Running,
    Awaiting,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

/// A fingerprint of a plan document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocPrint {
    /// SHA-256 of the document's bytes.
    pub sha256: [u8; 32],
    /// The text of the first markdown heading, without its `#` marks.
    pub first_heading: Option<String>,
    /// The `Node: <id>` lines found within the document's first 40 lines, in
    /// order, ids only. The host extracts them.
    pub node_ids: Vec<String>,
}

/// What the host knows about one job.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobFacts {
    pub id: String,
    pub title: String,
    pub state: JobState,
    pub created_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Canonical URL of the job's pull request; the host canonicalises.
    pub pr_url: Option<String>,
    pub retry_count: u32,
    pub escalation_count: u32,
    /// The job's own plan text, fingerprinted.
    pub plan: Option<DocPrint>,
    /// Absolute path the plan came from, when the host knows it.
    pub plan_source: Option<PathBuf>,
}

/// The state of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrStatus {
    Open,
    Merged,
    Closed,
    Unknown,
}

/// What the host has cached about one pull request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrFacts {
    pub url: String,
    pub title: Option<String>,
    pub status: PrStatus,
    pub merged_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Everything Lambert asks of its host to link jobs and pull requests to nodes.
pub trait LinkSources {
    /// Every known job, with live state already overlaid by the host.
    fn jobs(&self) -> &[JobFacts];

    /// The fingerprint of a `plan_docs` file (the host may cache by mtime);
    /// `None` when the file is missing or unreadable.
    fn doc_print(&self, path: &Path) -> Option<DocPrint>;

    /// Canonical URL for a pull request reference: a URL or `owner/repo#N`.
    /// `None` when it is neither.
    fn canonical_pr(&self, raw: &str) -> Option<String>;

    /// Cached facts for a canonical pull-request URL. This **must never reach
    /// the network**: it answers from what the host already holds, so that a
    /// listing can never block on a remote service. `None` when nothing is
    /// cached.
    fn pr(&self, canonical_url: &str) -> Option<PrFacts>;
}
