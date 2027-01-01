//! Links between nodes and the jobs and pull requests that do their work.
//!
//! Links are **derived** on every call from the node files and what the host
//! reports through [`LinkSources`]; nothing is written to a file. A link
//! carries the way it was found ([`LinkedVia`]); an item reached several ways
//! appears once, under the strongest.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::sources::{DocPrint, JobFacts, JobState, Landed, LinkSources, PrFacts, PrStatus};
use crate::tree::Tree;

/// How a link was found, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkedVia {
    /// Named in the node's own front matter (`mother_jobs`, `prs`).
    FrontMatter,
    /// The job's plan has a `Node: <id>` line naming the node.
    JobDescription,
    /// The job's plan is one of the node's `plan_docs`.
    PlanDoc,
    /// A pull request reported by a linked job.
    MotherJob,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkedJob {
    pub id: String,
    pub state: JobState,
    pub linked_via: LinkedVia,
    /// `None` when the host does not know the job.
    pub facts: Option<JobFacts>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkedPr {
    pub url: String,
    pub status: PrStatus,
    pub linked_via: LinkedVia,
    /// `None` when the host has nothing cached.
    pub facts: Option<PrFacts>,
}

impl LinkedPr {
    /// Merged, and the host says the work reached the default branch.
    pub(crate) fn merged_on_main(&self) -> bool {
        self.status == PrStatus::Merged
            && self.facts.as_ref().is_some_and(|f| f.landed == Landed::Yes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanDocRef {
    /// Absolute.
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkProblem {
    /// A listed job id the host does not know.
    JobMissing,
    /// A listed plan doc that does not exist.
    PlanDocMissing,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct NodeLinks {
    pub jobs: Vec<LinkedJob>,
    pub prs: Vec<LinkedPr>,
    pub plan_docs: Vec<PlanDocRef>,
    pub problems: Vec<LinkProblem>,
}

/// A job or pull request, for [`Links::derived_via`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkItem<'a> {
    Job(&'a str),
    /// A canonical URL.
    Pr(&'a str),
}

/// Every node's links.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Links {
    nodes: HashMap<String, NodeLinks>,
    /// Ids of jobs whose `Node:` line names a goal that has children.
    pub job_description_targets_with_children: Vec<String>,
}

impl Links {
    pub fn node(&self, node_id: &str) -> Option<&NodeLinks> {
        self.nodes.get(node_id)
    }

    /// How `item` is linked to `node_id`, or `None` when it is not. Lets a
    /// caller that is asked to unlink an item name its derived source.
    pub fn derived_via(&self, node_id: &str, item: LinkItem<'_>) -> Option<LinkedVia> {
        let n = self.nodes.get(node_id)?;
        match item {
            LinkItem::Job(id) => n.jobs.iter().find(|j| j.id == id).map(|j| j.linked_via),
            LinkItem::Pr(url) => n.prs.iter().find(|p| p.url == url).map(|p| p.linked_via),
        }
    }
}

/// Derive the links of every node in `tree`. Relative `plan_docs` resolve
/// against `root`.
pub fn link_all(tree: &Tree, sources: &dyn LinkSources, root: &Path) -> Links {
    let jobs = sources.jobs();
    let by_job: HashMap<&str, &JobFacts> = jobs.iter().map(|j| (j.id.as_str(), j)).collect();

    // One entry per claimed id: the first claimant is the node.
    let node_files: Vec<_> = tree
        .nodes()
        .iter()
        .filter(|f| {
            tree.node(&f.node.node_id)
                .is_some_and(|first| first.path == f.path)
        })
        .collect();

    let mut out: HashMap<String, NodeLinks> = node_files
        .iter()
        .map(|f| (f.node.node_id.clone(), NodeLinks::default()))
        .collect();

    // Plan docs: (node id, absolute path, print).
    let mut docs: Vec<(&str, PathBuf, Option<DocPrint>)> = Vec::new();
    for f in &node_files {
        let id = f.node.node_id.as_str();
        for raw in &f.node.plan_docs {
            let path = root.join(raw);
            let print = sources.doc_print(&path);
            let links = out.get_mut(id).expect("node present");
            links.plan_docs.push(PlanDocRef {
                path: path.clone(),
                exists: print.is_some(),
            });
            if print.is_none() {
                push_problem(links, LinkProblem::PlanDocMissing);
            }
            docs.push((id, path, print));
        }
    }

    let mut targets_with_children: Vec<String> = Vec::new();

    for job in jobs {
        // job_description
        for id in job.plan.iter().flat_map(|p| &p.node_ids) {
            if let Some(links) = out.get_mut(id.as_str()) {
                link_job(links, job, LinkedVia::JobDescription);
                if tree.is_framed(id) && !targets_with_children.contains(&job.id) {
                    targets_with_children.push(job.id.clone());
                }
            }
        }
        // plan_doc: the first tier that matches anything wins.
        for id in plan_doc_matches(job, &docs) {
            link_job(
                out.get_mut(id).expect("node present"),
                job,
                LinkedVia::PlanDoc,
            );
        }
    }

    // front_matter
    for f in &node_files {
        let links = out.get_mut(f.node.node_id.as_str()).expect("node present");
        for id in &f.node.mother_jobs {
            match by_job.get(id.as_str()) {
                Some(job) => link_job(links, job, LinkedVia::FrontMatter),
                None => {
                    upsert_job(
                        links,
                        LinkedJob {
                            id: id.clone(),
                            state: JobState::Unknown,
                            linked_via: LinkedVia::FrontMatter,
                            facts: None,
                        },
                    );
                    push_problem(links, LinkProblem::JobMissing);
                }
            }
        }
        for raw in &f.node.prs {
            match sources.canonical_pr(raw) {
                Some(url) => link_pr(links, sources, url, LinkedVia::FrontMatter),
                // Not a PR reference: keep the text as written, state unknown,
                // and never hand it to `pr()`.
                None => upsert_pr(
                    links,
                    LinkedPr {
                        url: raw.clone(),
                        status: PrStatus::Unknown,
                        linked_via: LinkedVia::FrontMatter,
                        facts: None,
                    },
                ),
            }
        }
    }

    // mother_job: each linked job's PR.
    for links in out.values_mut() {
        let urls: Vec<String> = links
            .jobs
            .iter()
            .filter_map(|j| j.facts.as_ref()?.pr_url.clone())
            .collect();
        for url in urls {
            link_pr(links, sources, url, LinkedVia::MotherJob);
        }
    }

    Links {
        nodes: out,
        job_description_targets_with_children: targets_with_children,
    }
}

/// Node ids a job's plan matches through `plan_docs`. Shared with backfill,
/// which matches jobs to files that have no front matter yet.
pub(crate) fn plan_doc_matches<'a>(
    job: &JobFacts,
    docs: &[(&'a str, PathBuf, Option<DocPrint>)],
) -> Vec<&'a str> {
    let ids = |hits: Vec<&(&'a str, PathBuf, Option<DocPrint>)>| -> Vec<&'a str> {
        hits.into_iter().map(|d| d.0).collect()
    };

    if let Some(src) = &job.plan_source {
        let hits: Vec<_> = docs.iter().filter(|d| &d.1 == src).collect();
        if !hits.is_empty() {
            return ids(hits);
        }
    }
    let Some(plan) = &job.plan else {
        return Vec::new();
    };
    let hits: Vec<_> = docs
        .iter()
        .filter(|d| d.2.as_ref().is_some_and(|p| p.sha256 == plan.sha256))
        .collect();
    if !hits.is_empty() {
        return ids(hits);
    }
    let Some(heading) = &plan.first_heading else {
        return Vec::new();
    };
    let hits: Vec<_> = docs
        .iter()
        .filter(|d| {
            d.2.as_ref()
                .and_then(|p| p.first_heading.as_ref())
                .is_some_and(|h| h == heading)
        })
        .collect();
    let distinct: HashSet<&PathBuf> = hits.iter().map(|d| &d.1).collect();
    if distinct.len() == 1 {
        ids(hits)
    } else {
        Vec::new()
    }
}

fn push_problem(links: &mut NodeLinks, p: LinkProblem) {
    if !links.problems.contains(&p) {
        links.problems.push(p);
    }
}

fn link_job(links: &mut NodeLinks, job: &JobFacts, via: LinkedVia) {
    upsert_job(
        links,
        LinkedJob {
            id: job.id.clone(),
            state: job.state,
            linked_via: via,
            facts: Some(job.clone()),
        },
    );
}

fn upsert_job(links: &mut NodeLinks, new: LinkedJob) {
    match links.jobs.iter_mut().find(|j| j.id == new.id) {
        Some(old) if new.linked_via < old.linked_via => *old = new,
        Some(_) => {}
        None => links.jobs.push(new),
    }
}

fn link_pr(links: &mut NodeLinks, sources: &dyn LinkSources, url: String, via: LinkedVia) {
    let facts = sources.pr(&url);
    upsert_pr(
        links,
        LinkedPr {
            status: facts.as_ref().map_or(PrStatus::Unknown, |f| f.status),
            url,
            linked_via: via,
            facts,
        },
    );
}

fn upsert_pr(links: &mut NodeLinks, new: LinkedPr) {
    match links.prs.iter_mut().find(|p| p.url == new.url) {
        Some(old) => old.linked_via = old.linked_via.min(new.linked_via),
        None => links.prs.push(new),
    }
}
