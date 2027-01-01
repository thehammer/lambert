//! A framer proposal: a draft turned into a changeset the operator can read
//! and later apply, all files or none.
//!
//! A default run writes nothing. [`build`] turns the draft's op log into a
//! [`Proposal`] (the [`Changeset`] plus what the operator reads: the tree,
//! conflicts, questions, picks); [`store`] puts it on the run record. [`apply`]
//! writes exactly the stored changeset, and refuses with
//! [`ProposalError::Stale`] when anything in the subtree changed since the run
//! started ([`check_stale`]). Nothing here frames: apply never calls a stepper.
//!
//! Every edit in the changeset carries the SHA-256 its file had when the run
//! started, so the file layer's own check backs up the staleness check.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_yaml::Value as Yaml;

use super::draft::{Draft, DraftOp};
use crate::approach;
use crate::clock::today_central;
use crate::conflicts::Conflict;
use crate::editor::{FrontMatterText, YamlOut};
use crate::engine::{set_updated_today, Engine, EngineError, View};
use crate::history::HistoryEntry;
use crate::runs::{RunRecord, RunStore};
use crate::schema::{Grain, Node, Question, Status};
use crate::sources::LinkSources;
use crate::status::FrameRunState;
use crate::validate::{split, Split};
use crate::write::{Changeset, FileOp, KeyEdit};

/// The writer named in history entries for a node written as it completes.
const WRITER: &str = "framer";

// ---------------------------------------------------------------------------
// The proposal
// ---------------------------------------------------------------------------

/// A question the framer settled itself (`pick_and_record`), shown in the
/// proposal and logged as an `auto-decided:` history line at apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickNote {
    pub node_id: String,
    pub question: String,
    pub chose: String,
    pub rejected: Vec<String>,
    pub reason: String,
}

/// What the loop supplies besides the draft.
#[derive(Debug, Clone, Default)]
pub struct ProposalParts {
    /// Every conflict among the new and kept children, with resolutions.
    pub conflicts: Vec<Conflict>,
    pub questions: Vec<Question>,
    pub picks: Vec<PickNote>,
    /// Ids of existing nodes the proposal replaces.
    pub replaced: Vec<String>,
    pub cost_usd: f64,
}

/// A new or changed node as the operator reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub id: String,
    pub title: String,
    pub grain: Grain,
    pub status: Status,
    pub approach_summary: Option<String>,
    pub touches: Vec<String>,
    pub done_when: Option<String>,
    pub after: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalSummary {
    /// New and changed nodes, by id.
    pub tree: Vec<TreeEntry>,
    pub conflicts: Vec<Value>,
    pub questions: Vec<Value>,
    pub picks: Vec<PickNote>,
    pub replaced: Vec<String>,
    pub cost_usd: f64,
}

/// What `lambert.frame { apply: <proposal_id> }` writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    /// The run id.
    pub proposal_id: String,
    pub changeset: Changeset,
    pub summary: ProposalSummary,
    /// The `reason` a node's history line carries when the proposal is
    /// applied, by node id (a reframed failed task says which job failed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub history_reasons: BTreeMap<String, String>,
}

#[derive(Debug)]
pub enum ProposalError {
    /// Something in the subtree changed since the run started; names the file
    /// path or node id. Nothing was written.
    Stale {
        path_or_id: String,
    },
    /// The run is not in a state that has a proposal to apply.
    NotApplicable,
    /// A file changed (or one to create exists) at the moment of writing.
    /// Nothing was written.
    WriteConflict {
        path: PathBuf,
    },
    Engine(String),
}

impl ProposalError {
    /// The tool error code the operation answers with.
    pub fn code(&self) -> &'static str {
        match self {
            ProposalError::Stale { .. } => "proposal_stale",
            ProposalError::NotApplicable => "invalid_args",
            ProposalError::WriteConflict { .. } => "write_conflict",
            ProposalError::Engine(_) => "internal",
        }
    }
}

impl fmt::Display for ProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProposalError::Stale { path_or_id } => write!(
                f,
                "the proposal is stale: {path_or_id} changed since the run started; nothing was written"
            ),
            ProposalError::NotApplicable => {
                write!(f, "the run has no proposal to apply (it is not proposed or waiting on the operator)")
            }
            ProposalError::WriteConflict { path } => write!(
                f,
                "{} changed since it was read; nothing was written",
                path.display()
            ),
            ProposalError::Engine(detail) => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for ProposalError {}

impl From<EngineError> for ProposalError {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::WriteConflict { path } => ProposalError::WriteConflict { path },
            EngineError::Io(detail) => ProposalError::Engine(detail),
        }
    }
}

// ---------------------------------------------------------------------------
// Draft to proposal
// ---------------------------------------------------------------------------

/// The draft's ops as one changeset: a file per created node, one edit per
/// edited node (its edits folded, `read_sha256` the file's hash at run start),
/// `updated` set to today in Chicago on each. Creates come first, then edits,
/// each by node id, so the same draft always yields the same changeset.
pub fn to_changeset(draft: &Draft, now: DateTime<Utc>) -> Changeset {
    let ops: Vec<&DraftOp> = draft.ops().iter().collect();
    changeset_of(draft, &ops, now)
}

/// The proposal for a finished draft. Its changeset is stamped with the run's
/// start date; [`apply`] re-stamps `updated` with the date it writes on.
pub fn build(draft: &Draft, record: &RunRecord, parts: ProposalParts) -> Proposal {
    let changeset = to_changeset(draft, record.started_at);
    let touched: BTreeSet<&str> = draft.ops().iter().map(DraftOp::node_id).collect();
    let tree = touched
        .into_iter()
        .filter_map(|id| draft.node(id))
        .map(|n| TreeEntry {
            id: n.node_id.clone(),
            title: n.title.clone(),
            grain: n.grain,
            status: n.status,
            approach_summary: n.approach.as_ref().map(|a| a.summary.clone()),
            touches: n
                .approach
                .as_ref()
                .map(|a| a.touches.clone())
                .unwrap_or_default(),
            done_when: n.done_when.clone(),
            after: n.after.clone(),
        })
        .collect();
    let conflicts = parts
        .conflicts
        .iter()
        .map(|c| serde_json::to_value(c).expect("a conflict serializes"))
        .collect();
    let questions = parts
        .questions
        .iter()
        .map(|q| serde_json::to_value(q).expect("a question serializes"))
        .collect();
    Proposal {
        proposal_id: record.run_id.clone(),
        changeset,
        summary: ProposalSummary {
            tree,
            conflicts,
            questions,
            picks: parts.picks,
            replaced: parts.replaced,
            cost_usd: parts.cost_usd,
        },
        history_reasons: BTreeMap::new(),
    }
}

/// Put the proposal and its questions on the run record and save it. The
/// state is `end_state` when given; otherwise `needs_operator` if a question
/// surfaced, else `proposed`. (The loop passes `applied` or `failed` itself.)
pub fn store(
    runs: &RunStore,
    record: &mut RunRecord,
    proposal: &Proposal,
    end_state: Option<FrameRunState>,
) -> io::Result<()> {
    record.proposal = Some(serde_json::to_value(proposal).map_err(io::Error::other)?);
    record.questions = proposal.summary.questions.clone();
    record.cost_usd = proposal.summary.cost_usd;
    record.state = end_state.unwrap_or(if record.questions.is_empty() {
        FrameRunState::Proposed
    } else {
        FrameRunState::NeedsOperator
    });
    runs.save(record)
}

// ---------------------------------------------------------------------------
// Staleness and apply
// ---------------------------------------------------------------------------

/// Whether the subtree is as the run saw it: every file in
/// `record.subtree_sha256` (keyed by node id, or by path) still there with the
/// same hash, and the target's subtree holding exactly `record.subtree_ids`.
/// Both are taken when the run starts.
pub fn check_stale(view: &View, record: &RunRecord) -> Result<(), ProposalError> {
    for (key, expected) in &record.subtree_sha256 {
        let current = view.sha256_of(key).or_else(|| sha256_at_path(view, key));
        if current != Some(expected.as_str()) {
            return Err(ProposalError::Stale {
                path_or_id: key.clone(),
            });
        }
    }
    let tree = view.tree();
    let mut now_ids: BTreeSet<&str> = tree
        .descendants(&record.node_id)
        .iter()
        .map(|f| f.node.node_id.as_str())
        .collect();
    if tree.node(&record.node_id).is_some() {
        now_ids.insert(&record.node_id);
    }
    let was_ids: BTreeSet<&str> = record.subtree_ids.iter().map(String::as_str).collect();
    match now_ids.symmetric_difference(&was_ids).next() {
        Some(id) => Err(ProposalError::Stale {
            path_or_id: id.to_string(),
        }),
        None => Ok(()),
    }
}

/// Write a run's stored proposal, exactly, all files or none, then mark the
/// run `applied`. The run must be `proposed` or `needs_operator`.
///
/// The staleness check runs on the fresh view inside the engine's write flow,
/// so nothing can slip between it and the write; a file that still changes
/// after it is a [`ProposalError::WriteConflict`]. History gets one line per
/// node written, plus an `auto-decided:` line per pick.
pub fn apply(
    engine: &Engine,
    sources: &dyn LinkSources,
    runs: &RunStore,
    record: &RunRecord,
    caller: &str,
) -> Result<View, ProposalError> {
    let applicable = matches!(
        record.state,
        FrameRunState::Proposed | FrameRunState::NeedsOperator
    );
    let Some(stored) = record.proposal.as_ref().filter(|_| applicable) else {
        return Err(ProposalError::NotApplicable);
    };
    let proposal: Proposal = serde_json::from_value(stored.clone())
        .map_err(|e| ProposalError::Engine(format!("the stored proposal is unreadable: {e}")))?;
    let now = engine.clock().now();
    let by = format!("{WRITER} (applied by {caller})");

    let view = engine.write::<ProposalError, _>(sources, |view| {
        check_stale(view, record)?;
        let mut changeset = proposal.changeset.clone();
        restamp_updated(&mut changeset, now);
        let mut entries = history_for(&changeset, now, &by);
        for entry in &mut entries {
            entry.reason = proposal.history_reasons.get(&entry.node_id).cloned();
        }
        entries.extend(proposal.summary.picks.iter().map(|p| {
            HistoryEntry::new(
                now,
                p.node_id.as_str(),
                by.as_str(),
                format!(
                    "auto-decided: {} (over {}): {}",
                    p.chose,
                    p.rejected.join(", "),
                    p.reason
                ),
            )
        }));
        Ok((changeset, entries))
    })?;

    let mut done = record.clone();
    done.state = FrameRunState::Applied;
    done.finished_at = Some(now);
    runs.save(&done).map_err(|e| {
        ProposalError::Engine(format!(
            "the proposal was applied, but its run record could not be saved: {e}"
        ))
    })?;
    Ok(view)
}

/// For `apply_immediately`: write only `node_id`'s ops from the draft, once,
/// as the node completes. Writer `framer`.
pub fn apply_node(
    engine: &Engine,
    sources: &dyn LinkSources,
    draft: &Draft,
    node_id: &str,
    now: DateTime<Utc>,
) -> Result<(), ProposalError> {
    let changeset = changeset_of(draft, &draft.ops_for(node_id), now);
    let entries = history_for(&changeset, now, WRITER);
    engine.write::<ProposalError, _>(sources, |_| Ok((changeset, entries)))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn changeset_of(draft: &Draft, ops: &[&DraftOp], now: DateTime<Utc>) -> Changeset {
    let today = today_central(now);
    let mut created: BTreeMap<&str, (&Node, &str)> = BTreeMap::new();
    let mut edited: BTreeMap<&str, Vec<KeyEdit>> = BTreeMap::new();
    for op in ops {
        match op {
            DraftOp::Create {
                node_id,
                node,
                body,
            } => {
                created.insert(node_id, (node, body));
            }
            DraftOp::Edit { node_id, edits } => {
                edited
                    .entry(node_id)
                    .or_default()
                    .extend(edits.iter().cloned());
            }
        }
    }

    let mut out = Vec::new();
    for (id, (original, body)) in &created {
        // Edits after the create are already in the draft's node.
        let mut node = draft.node(id).unwrap_or(original).clone();
        node.updated = today;
        out.push(FileOp::Create {
            path: draft.child_path(id),
            bytes: node_file_bytes(&node, &file_body(&node.title, body)),
        });
    }
    for (id, edits) in edited {
        if created.contains_key(id) {
            continue;
        }
        let Some(file) = draft.tree().node(id) else {
            continue;
        };
        let edits = fold(edits);
        if edits.is_empty() {
            continue;
        }
        out.push(FileOp::Edit {
            path: file.path.clone(),
            // A subtree file always has a recorded hash; an empty one fails
            // safe, as a write conflict.
            read_sha256: draft.subtree_sha256().get(id).cloned().unwrap_or_default(),
            edits,
        });
    }
    let mut changeset = Changeset { ops: out };
    set_updated_today(&mut changeset, now);
    changeset
}

/// A new node file: `---`, the front matter in the schema's key order, `---`,
/// then the body. Absent optional keys are left out.
fn node_file_bytes(node: &Node, body: &str) -> Vec<u8> {
    let Yaml::Mapping(fields) = serde_yaml::to_value(node).expect("a node serializes") else {
        unreachable!("a node serializes to a mapping");
    };
    let mut fm = FrontMatterText::new("");
    for (key, value) in &fields {
        let Some(key) = key.as_str() else { continue };
        if value.is_null() || value.as_sequence().is_some_and(Vec::is_empty) {
            continue;
        }
        match &node.approach {
            Some(a) if key == "approach" => fm.set(key, &approach::to_yaml(a)),
            _ => fm.set(key, &yaml_out(key, value)),
        }
    }
    let mut out = String::from("---\n");
    out.push_str(&fm.render());
    out.push_str("---\n");
    out.push_str(body);
    out.into_bytes()
}

/// Keys whose string values are dates (or stamps) and are written as such.
const DATE_KEYS: [&str; 4] = ["created", "updated", "at", "escalated_at"];

fn yaml_out(key: &str, value: &Yaml) -> YamlOut {
    match value {
        Yaml::Null => YamlOut::Null,
        Yaml::Bool(b) => YamlOut::Bool(*b),
        Yaml::Number(n) => n.as_i64().map_or(YamlOut::Null, YamlOut::Int),
        Yaml::String(s) => match s.parse::<NaiveDate>() {
            Ok(date) if DATE_KEYS.contains(&key) => YamlOut::Date(date),
            _ => YamlOut::str(s.as_str()),
        },
        Yaml::Sequence(items) => YamlOut::List(items.iter().map(|v| yaml_out(key, v)).collect()),
        Yaml::Mapping(map) => YamlOut::Map(
            map.iter()
                .filter_map(|(k, v)| Some((k.as_str()?, v)))
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.to_string(), yaml_out(k, v)))
                .collect(),
        ),
        Yaml::Tagged(tagged) => yaml_out(key, &tagged.value),
    }
}

/// `# <title>`, a blank line, the body, a final newline.
fn file_body(title: &str, body: &str) -> String {
    let body = body.trim_end_matches('\n');
    if body.is_empty() {
        format!("# {title}\n")
    } else {
        format!("# {title}\n\n{body}\n")
    }
}

/// One edit per key: the last one wins, in order of appearance.
fn fold(edits: Vec<KeyEdit>) -> Vec<KeyEdit> {
    let mut folded: Vec<KeyEdit> = Vec::new();
    for edit in edits {
        folded.retain(|e| edit_key(e) != edit_key(&edit));
        folded.push(edit);
    }
    folded
}

fn edit_key(edit: &KeyEdit) -> &str {
    match edit {
        KeyEdit::Set(k, _) | KeyEdit::Remove(k) => k,
    }
}

/// Set `updated` to today (Chicago) in every op, creates included: a stored
/// proposal may be applied days after it was built.
fn restamp_updated(cs: &mut Changeset, now: DateTime<Utc>) {
    set_updated_today(cs, now);
    let today = YamlOut::Date(today_central(now));
    for op in &mut cs.ops {
        if let FileOp::Create { bytes, .. } = op {
            if let Some(stamped) = with_updated(bytes, &today) {
                *bytes = stamped;
            }
        }
    }
}

fn with_updated(bytes: &[u8], today: &YamlOut) -> Option<Vec<u8>> {
    let Split::Block {
        fm_start, fm_end, ..
    } = split(bytes)
    else {
        return None;
    };
    let text = std::str::from_utf8(&bytes[fm_start..fm_end]).ok()?;
    let mut fm = FrontMatterText::new(text);
    fm.set("updated", today);
    let mut out = bytes[..fm_start].to_vec();
    out.extend_from_slice(fm.render().as_bytes());
    out.extend_from_slice(&bytes[fm_end..]);
    Some(out)
}

/// One history line per file in the changeset, by the node its file names.
fn history_for(cs: &Changeset, now: DateTime<Utc>, by: &str) -> Vec<HistoryEntry> {
    cs.ops
        .iter()
        .filter_map(|op| {
            let id = op.path().file_stem()?.to_str()?;
            let change = match op {
                FileOp::Create { .. } => "created by the framer".to_string(),
                FileOp::Edit { edits, .. } => {
                    let keys: Vec<&str> = edits
                        .iter()
                        .map(edit_key)
                        .filter(|k| *k != "updated")
                        .collect();
                    format!("edited by the framer: {}", keys.join(", "))
                }
                FileOp::Prepend { .. } => "front matter added by the framer".to_string(),
                FileOp::Replace { .. } => "replaced by the framer".to_string(),
            };
            Some(HistoryEntry::new(now, id, by, change))
        })
        .collect()
}

fn sha256_at_path<'a>(view: &'a View, path: &str) -> Option<&'a str> {
    view.tree()
        .nodes()
        .iter()
        .find(|f| Path::new(path) == f.path)
        .map(|f| f.sha256.as_str())
}
