//! Backfill: today's PRDs become unframed roots.
//!
//! A PRD with no front matter is not a node. Backfill turns each into an
//! unframed root through a reviewed, reversible operation: [`propose`] writes
//! nothing and returns the front matter it would give each file, with the
//! evidence for every value; [`apply`] writes the proposals plus the
//! operator's overrides and [`undo`] restores the exact prior bytes. The undo
//! store ([`store`]) is written before the first file is touched.
//!
//! Propose covers every root file (`docs/prds/*.md`, `.claude/prds/*.md`)
//! that has no front matter. Files that have front matter, or an unclosed
//! block, are listed under `skipped`. The rules live in [`infer`]. Pull
//! request state is read only through [`LinkSources::pr`], from the host's
//! cache: the host refreshes the states [`pr_candidates`] names before it
//! calls the operation.

pub mod infer;
pub mod store;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::clock::today_central;
use crate::editor::{FrontMatterText, YamlOut};
use crate::engine::{Engine, EngineError, View};
use crate::history::HistoryEntry;
use crate::links::plan_doc_matches;
use crate::ops::ToolError;
use crate::scan::{Location, UnregisteredReason};
use crate::schema::{Grain, Status};
use crate::sources::{DocPrint, JobFacts, LinkSources};
use crate::validate;
use crate::write::{sha256_hex, Changeset, FileOp};
use infer::{PrdText, Strength};
use store::{Planned, Restore, UndoStore};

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
// Apply and undo
// ---------------------------------------------------------------------------

/// The operator's corrections: node id → field → value, as JSON.
pub type Overrides = BTreeMap<String, Map<String, Value>>;

/// A backfill failure: `invalid_args`, `not_found` or `io_error`.
pub type BackfillError = ToolError;

/// What [`apply`] returns; the operation hands it back as JSON unchanged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyResult {
    /// The id [`undo`] takes; `None` when there was nothing to write, and so
    /// no undo store.
    pub backfill_id: Option<String>,
    pub written: Vec<Written>,
    pub skipped: Vec<Skipped>,
    pub failed: Vec<Failed>,
    /// Files still invalid after the write; they show under `unregistered`.
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Written {
    pub path: String,
    pub node_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Failed {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Warning {
    pub node_id: String,
    pub problem: String,
}

/// What [`undo`] returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UndoResult {
    pub backfill_id: String,
    pub restored: Vec<String>,
    pub already_restored: Vec<String>,
    pub left_alone: Vec<LeftAlone>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftAlone {
    pub path: String,
    pub reason: &'static str,
}

/// Write front matter into every covered root file that has none: the
/// proposals recomputed from the files now, plus `overrides`. A write: the
/// host has already checked the caller. `by` is the writer named in history.
///
/// Overrides are checked first; any that name an unknown node, an unknown
/// field or a value the schema rejects is `invalid_args` and nothing is
/// written. Then the undo store is created, and only then is a file touched.
/// One failed file does not stop the others.
pub fn apply(
    engine: &Engine,
    sources: &dyn LinkSources,
    overrides: &Overrides,
    open_phrases: &[String],
    by: &str,
    now: DateTime<Utc>,
) -> Result<ApplyResult, BackfillError> {
    apply_with_seam(
        engine,
        sources,
        overrides,
        open_phrases,
        by,
        now,
        &mut |_| {},
    )
}

/// Test seam: like [`apply`], calling `before_write` with each file's path
/// just before it is written, after the undo store is complete. Not part of
/// the supported API.
#[doc(hidden)]
pub fn apply_with_seam(
    engine: &Engine,
    sources: &dyn LinkSources,
    overrides: &Overrides,
    open_phrases: &[String],
    by: &str,
    now: DateTime<Utc>,
    before_write: &mut dyn FnMut(&Path),
) -> Result<ApplyResult, BackfillError> {
    let view = engine.read_view(sources)?;
    let ProposeResult {
        proposals, skipped, ..
    } = propose(&view, sources, engine.root(), open_phrases);
    let files = prepare(&proposals, overrides)?;

    let mut result = ApplyResult {
        backfill_id: None,
        written: Vec::new(),
        skipped,
        failed: Vec::new(),
        warnings: Vec::new(),
    };
    if files.is_empty() {
        return Ok(result);
    }

    let store = UndoStore::open(engine.state_dir());
    let planned: Vec<Planned> = files
        .iter()
        .map(|f| Planned {
            path: &f.path,
            node_id: &f.node_id,
            original: &f.original,
            expected_sha256: f.expected_sha256.clone(),
        })
        .collect();
    let id = store.create(now, by, &planned).map_err(|e| {
        io_error(
            "the undo store could not be created; nothing was written",
            e,
        )
    })?;
    result.backfill_id = Some(id.clone());

    for (n, f) in files.iter().enumerate() {
        before_write(&f.path);
        match write_one(engine, sources, f, &id, by, now) {
            Ok(()) => {
                let sha = fs::read(&f.path)
                    .map_or_else(|_| f.expected_sha256.clone(), |b| sha256_hex(&b));
                if let Err(e) = store.record_written(&id, n, &sha) {
                    result.warnings.push(Warning {
                        node_id: f.node_id.clone(),
                        problem: format!("written, but the undo manifest could not record it ({e}); undo still restores it"),
                    });
                }
                result.written.push(f.written());
            }
            Err(error) => {
                // A failure after the file landed (its history, the view
                // after it) leaves the file written: say so, and let undo
                // find it by the hash the manifest already holds.
                let landed = fs::read(&f.path).is_ok_and(|b| sha256_hex(&b) == f.expected_sha256);
                if landed {
                    let _ = store.record_written(&id, n, &f.expected_sha256);
                }
                result.failed.push(Failed {
                    path: f.path.to_string_lossy().into_owned(),
                    error: error.to_string(),
                });
            }
        }
    }
    result
        .warnings
        .extend(still_invalid(engine, sources, &result.written));
    Ok(result)
}

/// Put back the original bytes of every file the backfill `id` wrote. A file
/// that is neither as the backfill left it nor as it was (edited or deleted
/// since) is left alone. Safe to run again: restored files report
/// `already_restored`. A write: the host has already checked the caller.
pub fn undo(
    engine: &Engine,
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<UndoResult, BackfillError> {
    let store = UndoStore::open(engine.state_dir());
    let manifest = store
        .load(id)
        .map_err(|e| io_error("the undo store could not be read", e))?
        .ok_or_else(|| ToolError::new("not_found", format!("no backfill `{id}`")))?;

    let mut result = UndoResult {
        backfill_id: manifest.backfill_id.clone(),
        restored: Vec::new(),
        already_restored: Vec::new(),
        left_alone: Vec::new(),
    };
    for (n, entry) in manifest.entries.iter().enumerate() {
        let path = entry.path.to_string_lossy().into_owned();
        match store
            .restore(id, n, entry)
            .map_err(|e| io_error(&format!("{path} could not be restored; stopped"), e))?
        {
            Restore::Restored => {
                let change = format!("backfill undone ({id})");
                engine
                    .history()
                    .append(&HistoryEntry::new(now, entry.node_id.as_str(), by, change))
                    .map_err(|e| {
                        io_error(
                            &format!("{path} was restored, but its history could not be recorded; stopped"),
                            e,
                        )
                    })?;
                result.restored.push(path);
            }
            Restore::AlreadyRestored => result.already_restored.push(path),
            Restore::LeftAlone => result.left_alone.push(LeftAlone {
                path,
                reason: "changed_since_apply",
            }),
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Apply, step by step
// ---------------------------------------------------------------------------

/// Every key a block may carry, in the order the block writes them.
const KEY_ORDER: [&str; 14] = [
    "node_id",
    "title",
    "grain",
    "status",
    "parent_id",
    "blocked_on",
    "blocked_reason",
    "superseded_by",
    "framer_mode",
    "priority",
    "tags",
    "plan_docs",
    "created",
    "updated",
];

/// The keys an override may set.
const OVERRIDE_FIELDS: [&str; 11] = [
    "title",
    "status",
    "blocked_on",
    "blocked_reason",
    "superseded_by",
    "priority",
    "tags",
    "created",
    "updated",
    "plan_docs",
    "framer_mode",
];

/// One file to write: its bytes as read, the block, and what it will hash to.
struct FileToWrite {
    path: PathBuf,
    node_id: String,
    original: Vec<u8>,
    read_sha256: String,
    block: String,
    expected_sha256: String,
}

impl FileToWrite {
    fn written(&self) -> Written {
        Written {
            path: self.path.to_string_lossy().into_owned(),
            node_id: self.node_id.clone(),
        }
    }
}

/// Read every file and render every block, checking the overrides on the
/// way. Nothing is written; every problem is reported at once.
fn prepare(
    proposals: &[Proposal],
    overrides: &Overrides,
) -> Result<Vec<FileToWrite>, BackfillError> {
    let mut problems: Vec<String> = overrides
        .keys()
        .filter(|id| !proposals.iter().any(|p| p.front_matter.node_id == **id))
        .map(|id| format!("{id}: no such node among the proposals"))
        .collect();

    let mut files = Vec::new();
    for p in proposals {
        let id = &p.front_matter.node_id;
        let fields = overrides.get(id);
        let block = match render_block(p, fields) {
            Ok(block) => block,
            Err(found) => {
                problems.extend(found.into_iter().map(|f| format!("{id}: {f}")));
                continue;
            }
        };
        let original =
            fs::read(&p.path).map_err(|e| io_error(&format!("{} could not be read", p.path), e))?;
        let mut after = format!("---\n{block}---\n").into_bytes();
        after.extend_from_slice(&original);
        files.push(FileToWrite {
            path: PathBuf::from(&p.path),
            node_id: id.clone(),
            read_sha256: sha256_hex(&original),
            expected_sha256: sha256_hex(&after),
            block,
            original,
        });
    }
    if problems.is_empty() {
        return Ok(files);
    }
    let first = problems[0].clone();
    Err(ToolError::new(
        "invalid_args",
        format!(
            "{} problem(s) with the overrides, nothing was written: {first}",
            problems.len()
        ),
    )
    .with("problems", problems))
}

/// The YAML of one block: the proposal with `fields` laid over it. A block
/// that takes an override must read back as a valid node.
fn render_block(p: &Proposal, fields: Option<&Map<String, Value>>) -> Result<String, Vec<String>> {
    let fm = &p.front_matter;
    let mut values: BTreeMap<&str, YamlOut> = BTreeMap::new();
    let mut put = |key, value| values.insert(key, value);
    put("node_id", YamlOut::str(&fm.node_id));
    put("title", YamlOut::str(&fm.title));
    put("grain", YamlOut::str(tag(&fm.grain)));
    put("status", YamlOut::str(tag(&fm.status)));
    put(
        "parent_id",
        fm.parent_id.as_ref().map_or(YamlOut::Null, YamlOut::str),
    );
    put("blocked_on", YamlOut::strs(&fm.blocked_on));
    if let Some(reason) = &fm.blocked_reason {
        put("blocked_reason", YamlOut::str(reason));
    }
    if let Some(by) = &fm.superseded_by {
        put("superseded_by", YamlOut::str(by));
    }
    put("plan_docs", YamlOut::strs(&fm.plan_docs));
    put("created", YamlOut::Date(fm.created));
    put("updated", YamlOut::Date(fm.updated));

    let mut problems = Vec::new();
    for (field, value) in fields.into_iter().flatten() {
        if !OVERRIDE_FIELDS.contains(&field.as_str()) {
            problems.push(format!("`{field}` is not a field an override may set"));
            continue;
        }
        match override_value(field, value) {
            Ok(Some(v)) => {
                values.insert(field.as_str(), v);
            }
            Ok(None) => {
                values.remove(field.as_str());
            }
            Err(detail) => problems.push(format!("{field} {detail}")),
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    let mut text = FrontMatterText::new("");
    for key in KEY_ORDER {
        match values.get(key) {
            None => {}
            Some(YamlOut::List(items)) if items.is_empty() => {}
            Some(value) => text.set(key, value),
        }
    }
    let yaml = text.render();
    if fields.is_some() {
        validate::parse(&yaml).map_err(|faults| {
            faults
                .iter()
                .map(|f| format!("{} {}", f.field, f.detail))
                .collect::<Vec<_>>()
        })?;
    }
    Ok(yaml)
}

/// A JSON override as YAML; `None` removes the key.
fn override_value(field: &str, value: &Value) -> Result<Option<YamlOut>, String> {
    match (field, value) {
        (_, Value::Null) => Ok(None),
        ("blocked_on" | "tags" | "plan_docs", Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(YamlOut::str))
            .collect::<Option<Vec<_>>>()
            .map(|list| Some(YamlOut::List(list)))
            .ok_or_else(|| "must be a list of strings".to_string()),
        ("blocked_on" | "tags" | "plan_docs", _) => Err("must be a list of strings".to_string()),
        ("created" | "updated", Value::String(s)) => NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map(|d| Some(YamlOut::Date(d)))
            .map_err(|_| "must be a date, YYYY-MM-DD".to_string()),
        ("created" | "updated", _) => Err("must be a date, YYYY-MM-DD".to_string()),
        (_, Value::String(s)) => Ok(Some(YamlOut::str(s))),
        _ => Err("must be a string".to_string()),
    }
}

/// One `Engine::write` with a single prepend, checked against the hash read
/// when the proposals were computed.
fn write_one(
    engine: &Engine,
    sources: &dyn LinkSources,
    f: &FileToWrite,
    id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<(), EngineError> {
    engine
        .write(sources, |_| {
            let changeset = Changeset {
                ops: vec![FileOp::Prepend {
                    path: f.path.clone(),
                    read_sha256: f.read_sha256.clone(),
                    block: f.block.clone(),
                }],
            };
            let entry =
                HistoryEntry::new(now, f.node_id.as_str(), by, format!("backfilled ({id})"));
            Ok((changeset, vec![entry]))
        })
        .map(|_| ())
}

/// The written files that did not become valid nodes, or that the tree
/// objects to.
fn still_invalid(engine: &Engine, sources: &dyn LinkSources, written: &[Written]) -> Vec<Warning> {
    if written.is_empty() {
        return Vec::new();
    }
    let view = match engine.read_view(sources) {
        Ok(view) => view,
        Err(e) => {
            return vec![Warning {
                node_id: String::new(),
                problem: format!("the written files could not be checked: {e}"),
            }]
        }
    };
    let mut warnings = Vec::new();
    for w in written {
        let path = Path::new(&w.path);
        if let Some(u) = view.unregistered().iter().find(|u| u.path == path) {
            warnings.push(Warning {
                node_id: w.node_id.clone(),
                problem: format!("{}: {}", u.reason.as_str(), u.detail),
            });
        }
        for problem in view.tree().problems(&w.node_id) {
            warnings.push(Warning {
                node_id: w.node_id.clone(),
                problem: problem.as_str().to_string(),
            });
        }
    }
    warnings
}

/// An enum as the string its file spells it.
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

fn io_error(what: &str, e: impl Display) -> ToolError {
    ToolError::new("io_error", format!("{what}: {e}"))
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
