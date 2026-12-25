//! Backfill: today's PRDs become unframed roots.
//!
//! A PRD with no front matter is not a node. Backfill turns each into an
//! unframed root through a reviewed, reversible operation: [`propose`] writes
//! nothing and returns the front matter it would give each file, with the
//! evidence for every value; apply writes the proposals plus overrides and
//! undo restores the exact prior bytes (both come in a later slice).
//!
//! Propose covers every root file (`docs/prds/*.md`, `.claude/prds/*.md`)
//! that has no front matter. Files that have front matter, or an unclosed
//! block, are listed under `skipped`. The rules live in [`infer`]. Pull
//! request state is read only through [`LinkSources::pr`], from the host's
//! cache: the host refreshes the states [`pr_candidates`] names before it
//! calls the operation.

pub mod infer;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

use crate::clock::today_central;
use crate::engine::View;
use crate::links::plan_doc_matches;
use crate::scan::{Location, UnregisteredReason};
use crate::schema::{Grain, Status};
use crate::sources::{DocPrint, JobFacts, LinkSources};
use infer::{PrdText, Strength};

/// What [`propose`] returns; the operation hands it back as JSON unchanged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposeResult {
    pub proposals: Vec<Proposal>,
    pub skipped: Vec<Skipped>,
    pub summary: Summary,
}

/// The front matter proposed for one file, with the evidence for it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Proposal {
    pub path: String,
    pub front_matter: ProposedFrontMatter,
    pub evidence: Evidence,
    /// How many jobs reach the file through its `plan_docs`.
    pub linked_jobs: usize,
    pub confidence: Confidence,
}

/// The keys a proposal may carry. `priority`, `tags`, `mother_jobs` and `prs`
/// are never proposed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposedFrontMatter {
    pub node_id: String,
    pub title: String,
    pub grain: Grain,
    pub status: Status,
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    pub created: NaiveDate,
    pub updated: NaiveDate,
    /// Repo-relative, sorted.
    pub plan_docs: Vec<String>,
}

/// Why each proposed value is what it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Evidence {
    pub title: String,
    pub status: String,
    pub created: String,
    pub updated: String,
    pub plan_docs: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// The status came from an explicit rule and nothing is left unnamed.
    Explicit,
    NeedsReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub path: String,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    AlreadyHasFrontMatter,
    UnclosedFrontMatter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub proposed: usize,
    pub needs_review: usize,
    pub skipped: usize,
    pub linked_jobs_total: usize,
}

/// Propose front matter for every covered root file that has none. Writes
/// nothing. `open_phrases` are extra "decisions are open" wordings (matched
/// case-insensitively in the Status line) the host brings from its operator.
pub fn propose(
    view: &View,
    sources: &dyn LinkSources,
    root: &Path,
    open_phrases: &[String],
) -> ProposeResult {
    let open_phrases: Vec<String> = open_phrases.iter().map(|p| p.to_lowercase()).collect();
    let (files, skipped, covered) = survey(view);
    let candidates = link_candidates(files, sources, root);

    let mut proposals: Vec<Proposal> = candidates
        .iter()
        .map(|c| propose_one(c, view, sources, &covered, &open_phrases))
        .collect();
    proposals.sort_by(|a, b| a.path.cmp(&b.path));

    let summary = Summary {
        proposed: proposals.len(),
        needs_review: proposals
            .iter()
            .filter(|p| p.confidence == Confidence::NeedsReview)
            .count(),
        skipped: skipped.len(),
        linked_jobs_total: proposals.iter().map(|p| p.linked_jobs).sum(),
    };
    ProposeResult {
        proposals,
        skipped,
        summary,
    }
}

/// The canonical PR URLs of the jobs that reach any proposal through its
/// `plan_docs`, sorted, each once. The host refreshes their cached state
/// before it calls the operation; [`propose`] itself never asks for more than
/// the cache holds.
pub fn pr_candidates(view: &View, sources: &dyn LinkSources, root: &Path) -> Vec<String> {
    let (files, _, _) = survey(view);
    let mut urls: Vec<String> = link_candidates(files, sources, root)
        .iter()
        .flat_map(|c| c.jobs.iter().filter_map(|j| j.pr_url.clone()))
        .collect();
    urls.sort();
    urls.dedup();
    urls
}

// ---------------------------------------------------------------------------
// Surveying the covered root files
// ---------------------------------------------------------------------------

/// A root file with no front matter.
struct Bare {
    path: PathBuf,
    id: String,
}

/// A bare file with its plans and the jobs that reach it.
struct Candidate<'a> {
    bare: Bare,
    plan_docs: infer::PlanDocs,
    jobs: Vec<&'a JobFacts>,
}

/// Split the covered root files into those that get a proposal, those that
/// are skipped, and the stems of all of them.
fn survey(view: &View) -> (Vec<Bare>, Vec<Skipped>, Vec<String>) {
    let mut bare = Vec::new();
    let mut skipped = Vec::new();
    let mut covered = Vec::new();

    for f in view
        .snapshot()
        .files
        .iter()
        .filter(|f| f.location == Location::Root)
    {
        covered.push(stem(&f.path));
        skipped.push(skip(&f.path, SkipReason::AlreadyHasFrontMatter));
    }
    for u in view.unregistered().iter().filter(|u| is_root_file(&u.path)) {
        covered.push(stem(&u.path));
        match u.reason {
            UnregisteredReason::NoFrontMatter => bare.push(Bare {
                path: u.path.clone(),
                id: stem(&u.path),
            }),
            UnregisteredReason::UnclosedFrontMatter => {
                skipped.push(skip(&u.path, SkipReason::UnclosedFrontMatter))
            }
            _ => skipped.push(skip(&u.path, SkipReason::AlreadyHasFrontMatter)),
        }
    }
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    covered.sort();
    (bare, skipped, covered)
}

fn skip(path: &Path, reason: SkipReason) -> Skipped {
    Skipped {
        path: path.to_string_lossy().into_owned(),
        reason,
    }
}

fn is_root_file(path: &Path) -> bool {
    path.parent()
        .is_some_and(|d| d.ends_with("docs/prds") || d.ends_with(".claude/prds"))
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Find each file's plan docs, then the jobs that reach it through them, by
/// L4a's plan-doc matching.
fn link_candidates<'a>(
    files: Vec<Bare>,
    sources: &'a dyn LinkSources,
    root: &Path,
) -> Vec<Candidate<'a>> {
    let plans = infer::read_plans(root);
    let mut candidates: Vec<Candidate<'a>> = files
        .into_iter()
        .map(|bare| Candidate {
            plan_docs: infer::select_plans(&bare.id, &plans),
            bare,
            jobs: Vec::new(),
        })
        .collect();

    let docs: Vec<(&str, PathBuf, Option<DocPrint>)> = candidates
        .iter()
        .flat_map(|c| {
            c.plan_docs.paths.iter().map(move |rel| {
                let path = root.join(rel);
                let print = sources.doc_print(&path);
                (c.bare.id.as_str(), path, print)
            })
        })
        .collect();

    let mut reached: HashMap<String, Vec<&'a JobFacts>> = HashMap::new();
    for job in sources.jobs() {
        for id in plan_doc_matches(job, &docs) {
            let jobs = reached.entry(id.to_string()).or_default();
            if !jobs.iter().any(|j| j.id == job.id) {
                jobs.push(job);
            }
        }
    }
    for c in &mut candidates {
        c.jobs = reached.remove(&c.bare.id).unwrap_or_default();
    }
    candidates
}

// ---------------------------------------------------------------------------
// One proposal
// ---------------------------------------------------------------------------

fn propose_one(
    c: &Candidate,
    view: &View,
    sources: &dyn LinkSources,
    covered: &[String],
    open_phrases: &[String],
) -> Proposal {
    let bytes = fs::read(&c.bare.path).unwrap_or_default();
    let text = PrdText::new(&String::from_utf8_lossy(&bytes));
    let id = &c.bare.id;

    let title = text.title(id);
    let (created, updated) = text.dates(mtime_date(&c.bare.path, view.as_of()));
    let status = infer::infer_status(&infer::StatusCtx {
        id,
        text: &text,
        covered,
        jobs: &c.jobs,
        has_plans: !c.plan_docs.paths.is_empty(),
        open_phrases,
        sources,
    });

    let confidence = if status.status.strength == Strength::Explicit && !status.successor_unnamed {
        Confidence::Explicit
    } else {
        Confidence::NeedsReview
    };
    Proposal {
        path: c.bare.path.to_string_lossy().into_owned(),
        front_matter: ProposedFrontMatter {
            node_id: id.clone(),
            title: title.value,
            grain: Grain::Goal,
            status: status.status.value,
            parent_id: None,
            blocked_on: status.blocked_on,
            blocked_reason: status.blocked_reason,
            superseded_by: status.superseded_by,
            created: created.value,
            updated: updated.value,
            plan_docs: c.plan_docs.paths.clone(),
        },
        evidence: Evidence {
            title: title.evidence,
            status: status.status.evidence,
            created: created.evidence,
            updated: updated.evidence,
            plan_docs: c.plan_docs.evidence.clone(),
            blocked_reason: status.blocked_reason_evidence,
            superseded_by: status.superseded_by_evidence,
        },
        linked_jobs: c.jobs.len(),
        confidence,
    }
}

/// The file's mtime as a Chicago date; `now`'s date when it cannot be read.
fn mtime_date(path: &Path, now: DateTime<Utc>) -> NaiveDate {
    let at = fs::metadata(path)
        .and_then(|m| m.modified())
        .map_or(now, DateTime::<Utc>::from);
    today_central(at)
}
