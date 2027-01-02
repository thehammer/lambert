//! Replay: run the joins of [`crate::joins`] and the warnings of
//! [`crate::built`] over a finished plan from saved files, to see how well they
//! work before relying on them. It reads both folders and writes nothing:
//! unlike [`crate::engine::Engine::read_view`], it never writes a status back.
//!
//! `root` holds a copy of the plan tree. `facts_dir` holds one `*.json` file
//! for each pull request:
//!
//! ```json
//! {
//!   "url": "https://github.com/example/widgets/pull/12",
//!   "node_id": "widgets.panel.store",
//!   "status": "merged",
//!   "merged_at": "2026-01-05T10:00:00Z",
//!   "head": "0123456789abcdef0123456789abcdef01234567",
//!   "files": []
//! }
//! ```
//!
//! `status` is `open`, `merged` or `closed`. `files` is GitHub's own answer for
//! the pull request's changed files, unchanged. To make one such file:
//!
//! ```sh
//! mkdir -p facts
//! gh api --paginate repos/example/widgets/pulls/12/files | jq -s 'add' > /tmp/files.json
//! gh api repos/example/widgets/pulls/12 | jq --slurpfile files /tmp/files.json \
//!   --arg node widgets.panel.store '{url: .html_url, node_id: $node,
//!   status: (if .merged_at then "merged" else .state end),
//!   merged_at: .merged_at, head: .head.sha, files: $files[0]}' > facts/pr-12.json
//! ```

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::built::{compare, BuiltPr, CheckState, Information, Warning};
use crate::joins::{self, JoinKind, JoinState};
use crate::pr_names::{read, ChangedFile, FileStatus};
use crate::scan::{Repository, Snapshot};
use crate::schema::Status;
use crate::sources::{PrNamesFact, PrStatus};
use crate::tree::Tree;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReplayJoin {
    pub key: String,
    pub kind: JoinKind,
    pub state: JoinState,
    /// Nothing is left to hold or raise, going by the statuses on file.
    pub finished: bool,
    pub line: String,
    pub sides: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotChecked {
    pub url: String,
    pub node_id: String,
    pub why: String,
}

/// A facts file for a node that is not in the tree.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnknownNode {
    pub url: String,
    pub node_id: String,
}

/// A node file that did not parse, or has no root above it: its pull requests
/// are compared with nothing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnreadNode {
    pub path: PathBuf,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Totals {
    pub joins: usize,
    pub warnings: usize,
    /// The names inside the warnings, so that grouping cannot hide noise.
    pub warned_names: usize,
    pub information: usize,
    pub not_checked: usize,
    pub unknown_nodes: usize,
    pub unread_nodes: usize,
    /// The pull requests of the unread nodes.
    pub prs_affected: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Replay {
    pub joins: Vec<ReplayJoin>,
    pub warnings: Vec<Warning>,
    pub information: Vec<Information>,
    pub not_checked: Vec<NotChecked>,
    pub unknown_nodes: Vec<UnknownNode>,
    pub unread_nodes: Vec<UnreadNode>,
    pub totals: Totals,
}

#[derive(Debug)]
pub enum ReplayError {
    /// A folder or a facts file could not be read as one.
    Facts {
        path: PathBuf,
        why: String,
    },
    NoPlan(PathBuf),
    NoGoal(String),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplayError::Facts { path, why } => write!(f, "{}: {why}", path.display()),
            ReplayError::NoPlan(root) => write!(f, "no plan under {}", root.display()),
            ReplayError::NoGoal(id) => write!(f, "no node {id} in the plan"),
        }
    }
}

impl std::error::Error for ReplayError {}

#[derive(Deserialize)]
struct Facts {
    url: String,
    node_id: String,
    status: FactStatus,
    head: String,
    files: Vec<GitHubFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FactStatus {
    Open,
    Merged,
    Closed,
}

#[derive(Deserialize)]
struct GitHubFile {
    filename: String,
    status: String,
    patch: Option<String>,
    previous_filename: Option<String>,
    /// Lines added and removed.
    changes: Option<u64>,
}

impl From<GitHubFile> for ChangedFile {
    fn from(file: GitHubFile) -> ChangedFile {
        let status = match file.status.as_str() {
            "added" | "copied" => FileStatus::Added,
            "removed" => FileStatus::Removed,
            // With edits and no patch, its new lines were not seen.
            "renamed" if file.patch.is_none() && file.changes.is_some_and(|n| n > 0) => {
                FileStatus::Modified
            }
            "renamed" => FileStatus::Renamed,
            _ => FileStatus::Modified,
        };
        ChangedFile {
            path: file.filename,
            status,
            previous_path: file.previous_filename,
            patch: file.patch,
        }
    }
}

/// Every `*.json` file of `facts_dir`, in name order.
fn read_facts(facts_dir: &Path) -> Result<Vec<Facts>, ReplayError> {
    let bad = |path: &Path, why: String| ReplayError::Facts {
        path: path.to_path_buf(),
        why,
    };
    let entries = fs::read_dir(facts_dir).map_err(|e| bad(facts_dir, e.to_string()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| bad(facts_dir, e.to_string()))?.path();
        if path.extension().is_some_and(|e| e == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let text = fs::read_to_string(path).map_err(|e| bad(path, e.to_string()))?;
            serde_json::from_str(&text).map_err(|e| bad(path, e.to_string()))
        })
        .collect()
}

/// Run the replay. With `goal`, only what has a task or a side at or beneath it
/// is reported; a facts file for an unknown node and a node file that was not
/// read are always reported.
pub fn run(root: &Path, facts_dir: &Path, goal: Option<&str>) -> Result<Replay, ReplayError> {
    let facts = read_facts(facts_dir)?;
    let snapshot = Repository::new(root.to_path_buf()).scan();
    let tree = Tree::build(&snapshot);
    if tree.nodes().is_empty() {
        return Err(ReplayError::NoPlan(root.to_path_buf()));
    }
    let within: Option<HashSet<&str>> = match goal {
        None => None,
        Some(id) => {
            if tree.node(id).is_none() {
                return Err(ReplayError::NoGoal(id.to_string()));
            }
            let beneath = tree.descendants(id);
            let ids = beneath.iter().map(|f| f.node.node_id.as_str());
            Some(ids.chain([id]).collect())
        }
    };
    let is_within = |id: &str| within.as_ref().is_none_or(|w| w.contains(id));

    let mut prs = Vec::new();
    let mut unknown_nodes = Vec::new();
    let mut node_of: BTreeMap<String, String> = BTreeMap::new();
    for fact in facts {
        if tree.node(&fact.node_id).is_none() {
            unknown_nodes.push(UnknownNode {
                url: fact.url,
                node_id: fact.node_id,
            });
            continue;
        }
        node_of
            .entry(fact.url.clone())
            .or_insert_with(|| fact.node_id.clone());
        let files: Vec<ChangedFile> = fact.files.into_iter().map(ChangedFile::from).collect();
        prs.push(BuiltPr {
            node_id: fact.node_id,
            url: fact.url,
            status: match fact.status {
                FactStatus::Open => PrStatus::Open,
                FactStatus::Merged => PrStatus::Merged,
                FactStatus::Closed => PrStatus::Closed,
            },
            facts: PrNamesFact::Checked {
                head: fact.head,
                names: read(&files),
            },
        });
    }

    let (unread_nodes, unread_ids) = unread(&tree, &snapshot);
    let prs_affected: HashSet<&str> = prs
        .iter()
        .map(|p| (&p.url, &p.node_id))
        .chain(unknown_nodes.iter().map(|u| (&u.url, &u.node_id)))
        .filter(|(_, node_id)| unread_ids.contains(node_id.as_str()))
        .map(|(url, _)| url.as_str())
        .collect();

    let all_joins = joins::find(&tree);
    let built = compare(&tree, &prs, &all_joins);
    let is_done = |id: &str| tree.node(id).is_some_and(|f| f.node.status == Status::Done);

    let joins: Vec<ReplayJoin> = all_joins
        .iter()
        .filter(|j| j.sides.iter().chain(&j.named).any(|s| is_within(s)))
        .map(|j| ReplayJoin {
            key: j.key.clone(),
            kind: j.kind,
            state: j.state,
            finished: j.is_finished(&tree, is_done),
            line: j.line.clone(),
            sides: j.sides.clone(),
        })
        .collect();
    let warnings: Vec<Warning> = built
        .warnings
        .into_iter()
        .filter(|w| w.tasks.iter().any(|t| is_within(t)))
        .collect();
    let information: Vec<Information> = built
        .information
        .into_iter()
        .filter(|i| is_within(&i.node_id))
        .collect();
    let not_checked: Vec<NotChecked> = built
        .checks
        .into_iter()
        .filter(|(_, check)| check.state == CheckState::NotChecked)
        .filter_map(|(url, check)| {
            let node_id = node_of.get(&url)?.clone();
            let why = check.why.unwrap_or_default();
            is_within(&node_id).then_some(NotChecked { url, node_id, why })
        })
        .collect();

    let totals = Totals {
        joins: joins.len(),
        warnings: warnings.len(),
        warned_names: warnings.iter().map(|w| w.names.len()).sum(),
        information: information.len(),
        not_checked: not_checked.len(),
        unknown_nodes: unknown_nodes.len(),
        unread_nodes: unread_nodes.len(),
        prs_affected: prs_affected.len(),
    };
    Ok(Replay {
        joins,
        warnings,
        information,
        not_checked,
        unknown_nodes,
        unread_nodes,
        totals,
    })
}

/// The node files that were not read into a plan, and the ids they stand for.
fn unread(tree: &Tree, snapshot: &Snapshot) -> (Vec<UnreadNode>, HashSet<String>) {
    let mut files = Vec::new();
    let mut ids = HashSet::new();
    for file in &snapshot.unregistered {
        files.push(UnreadNode {
            path: file.path.clone(),
            why: format!("{}: {}", file.reason.as_str(), file.detail),
        });
        // A node file is named for its node.
        let stem = file.path.file_stem().and_then(|s| s.to_str());
        ids.extend(stem.map(str::to_string));
    }
    for file in tree.nodes() {
        if tree.root_of(&file.node.node_id).is_none() {
            files.push(UnreadNode {
                path: file.path.clone(),
                why: "no root above it could be read".to_string(),
            });
            ids.insert(file.node.node_id.clone());
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    (files, ids)
}

impl Replay {
    /// The report as a person reads it. A warning's names, UI texts among
    /// them, are listed under its line.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        // Writing to a `String` does not fail.
        let _ = self.write_text(&mut out);
        out
    }

    fn write_text(&self, out: &mut String) -> fmt::Result {
        writeln!(out, "Joins")?;
        for j in &self.joins {
            let finished = if j.finished { ", finished" } else { "" };
            writeln!(out, "  [{}{finished}] {}", tag(&j.state), j.line)?;
        }
        writeln!(out, "\nWarnings")?;
        for w in &self.warnings {
            writeln!(out, "  [{}] {}", tag(&w.kind), w.line)?;
            for n in &w.names {
                let kind = n.kind.map_or_else(|| "name".to_string(), |k| tag(&k));
                writeln!(out, "      {kind}: {} {}", n.name, n.files.join(", "))?;
            }
        }
        writeln!(out, "\nInformation")?;
        for i in &self.information {
            writeln!(
                out,
                "  {}: new {} {} ({})",
                i.node_id,
                tag(&i.kind),
                i.name,
                i.pr.url
            )?;
        }
        writeln!(out, "\nNot checked")?;
        for p in &self.not_checked {
            writeln!(out, "  {} {}: {}", p.node_id, p.url, p.why)?;
        }
        writeln!(out, "\nFacts for nodes not in the tree")?;
        for u in &self.unknown_nodes {
            writeln!(out, "  {} {}", u.node_id, u.url)?;
        }
        writeln!(out, "\nNode files not read")?;
        for n in &self.unread_nodes {
            writeln!(out, "  {}: {}", n.path.display(), n.why)?;
        }
        let t = self.totals;
        writeln!(
            out,
            "\nTotals: {} joins, {} warnings ({} names), {} information, {} not checked, \
             {} unknown nodes, {} node files not read ({} PRs affected)",
            t.joins,
            t.warnings,
            t.warned_names,
            t.information,
            t.not_checked,
            t.unknown_nodes,
            t.unread_nodes,
            t.prs_affected
        )
    }
}

/// A value as the word JSON spells it.
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}
