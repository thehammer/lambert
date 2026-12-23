//! The engine every tool operation goes through.
//!
//! [`Engine::read_view`] is the pipeline every read runs: scan the files,
//! build the tree, derive links, compute statuses, **write back the statuses
//! that changed** (bet B4: edge-triggered, a hand edit always wins), and work
//! out the board's attention reasons. [`Engine::write`] is the one write flow:
//! a fresh view, the caller's changeset applied all or none against the hashes
//! that view read, the caller's history entries, and a fresh view after.
//!
//! The engine holds no rules of its own; it composes [`crate::scan`],
//! [`crate::tree`], [`crate::links`], [`crate::status`], [`crate::board`] and
//! [`crate::write`]. Who writes, and whether they may, is the host's call.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use chrono::{DateTime, Utc};

use crate::board::attention;
use crate::clock::{today_central, Clock};
use crate::config::LambertSettings;
use crate::editor::YamlOut;
use crate::events::store::{EventStore, KeepProvider};
use crate::events::summarize::SummaryStore;
use crate::history::{HistoryEntry, HistoryLog};
use crate::links::{link_all, Links};
use crate::runs::RunStore;
use crate::scan::{Repository, Snapshot, Unregistered};
use crate::schema::{Grain, Status};
use crate::sources::{LinkSources, PrStatus};
use crate::status::{compute, latest_job, sync_plan, Computed, FrameRunView, Reason};
use crate::tree::Tree;
use crate::write::{apply_changeset, rewrite_front_matter, Changeset, FileOp, KeyEdit, WriteError};

/// The writer named in history entries for status write-back.
const SYNC_WRITER: &str = "lambert";
/// The last computed status of every node, under the state directory.
const DERIVED_STATUS_FILE: &str = "derived-status.json";

/// What the host passes to [`Engine::open`].
pub struct EngineConfig {
    /// The lambert root: holds `docs/prds/`, `.claude/prds/` and
    /// `.claude/lambert/nodes/`.
    pub root: PathBuf,
    /// Where the engine keeps its own state: `history.jsonl`, `events/`,
    /// `summaries/`, `runs/` and `derived-status.json`.
    pub state_dir: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub settings: LambertSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// A file a write targets changed since it was read, or a file to create
    /// already exists. Nothing was written.
    WriteConflict {
        path: PathBuf,
    },
    Io(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::WriteConflict { path } => write!(
                f,
                "{} changed since it was read; nothing was written",
                path.display()
            ),
            EngineError::Io(detail) => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for EngineError {}

impl From<io::Error> for EngineError {
    fn from(e: io::Error) -> Self {
        EngineError::Io(e.to_string())
    }
}

/// Session id → the `lineage.event_index` of every node framed in it.
type LineageIndex = HashMap<String, HashSet<u64>>;

/// The composition of the stores over one lambert root. `Send + Sync`: reads
/// may run concurrently; one internal lock serialises write flows and status
/// write-back.
pub struct Engine {
    config: EngineConfig,
    repo: Repository,
    history: HistoryLog,
    events: EventStore,
    summaries: SummaryStore,
    runs: RunStore,
    /// What the event store's compaction must keep, refreshed by every view.
    lineage: Arc<RwLock<LineageIndex>>,
    /// The last computed status of every node. Its lock is the write lock.
    last_status: Mutex<HashMap<String, Status>>,
}

/// The outcome of status write-back.
#[derive(Default)]
struct WriteBack {
    /// Whether any file was rewritten.
    any: bool,
    /// Nodes whose write was skipped.
    skipped: HashSet<String>,
}

/// What a view has before status write-back.
struct Computation {
    snapshot: Snapshot,
    tree: Tree,
    links: Links,
    computed: Computed,
    runs: HashMap<String, FrameRunView>,
}

impl Engine {
    /// Open the stores under `config.state_dir`, creating it if needed. A
    /// missing or unreadable `derived-status.json` starts empty.
    pub fn open(config: EngineConfig) -> Result<Engine, EngineError> {
        let state = &config.state_dir;
        let history = HistoryLog::open(state)?;
        let lineage: Arc<RwLock<LineageIndex>> = Arc::default();
        let keep_from = Arc::clone(&lineage);
        let keep: KeepProvider = Arc::new(move |session_id: &str| {
            keep_from
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .get(session_id)
                .cloned()
                .unwrap_or_default()
        });
        Ok(Engine {
            repo: Repository::new(config.root.clone()),
            history,
            events: EventStore::open(state.join("events")).with_keep(keep),
            summaries: SummaryStore::open(state.join("summaries")),
            runs: RunStore::open(state.join("runs")),
            lineage,
            last_status: Mutex::new(load_last_status(&state.join(DERIVED_STATUS_FILE))),
            config,
        })
    }

    pub fn root(&self) -> &Path {
        &self.config.root
    }

    pub fn state_dir(&self) -> &Path {
        &self.config.state_dir
    }

    pub fn settings(&self) -> &LambertSettings {
        &self.config.settings
    }

    pub fn clock(&self) -> &dyn Clock {
        self.config.clock.as_ref()
    }

    pub fn history(&self) -> &HistoryLog {
        &self.history
    }

    pub fn events(&self) -> &EventStore {
        &self.events
    }

    pub fn summaries(&self) -> &SummaryStore {
        &self.summaries
    }

    pub fn runs(&self) -> &RunStore {
        &self.runs
    }

    /// Whether the root has a place for root nodes: `docs/prds/` or
    /// `.claude/prds/`.
    pub fn has_tree(&self) -> bool {
        let root = self.root();
        root.join("docs/prds").exists() || root.join(".claude/prds").exists()
    }

    /// Scan, build the tree, derive links, compute statuses, write back the
    /// statuses that changed, and work out attention.
    ///
    /// A status write that finds its file changed since the scan is skipped
    /// (the hand edit wins) and tried again at the next call.
    pub fn read_view(&self, sources: &dyn LinkSources) -> Result<View, EngineError> {
        self.read_view_with_seam(sources, &mut |_| {})
    }

    /// Test seam: like [`read_view`](Self::read_view), calling
    /// `before_sync_write` with each file's path just before its status is
    /// written. Not part of the supported API.
    #[doc(hidden)]
    pub fn read_view_with_seam(
        &self,
        sources: &dyn LinkSources,
        before_sync_write: &mut dyn FnMut(&Path),
    ) -> Result<View, EngineError> {
        let computation = self.compute(sources);
        let mut last = self.lock();
        self.finish(computation, &mut last, before_sync_write)
    }

    /// The one write flow. Under the write lock: a fresh view, `f`'s changeset
    /// applied all or none against the hashes it was computed from, `f`'s
    /// history entries appended, and a fresh view returned.
    ///
    /// A target that changed since the view, or a file to create that exists,
    /// is [`EngineError::WriteConflict`] and nothing is written. An empty
    /// changeset writes nothing and appends no history.
    ///
    /// `f` runs under the write lock, so it must not call back into this
    /// engine's `read_view` or `write`.
    pub fn write<E, F>(&self, sources: &dyn LinkSources, f: F) -> Result<View, E>
    where
        E: From<EngineError>,
        F: FnOnce(&View) -> Result<(Changeset, Vec<HistoryEntry>), E>,
    {
        let mut last = self.lock();
        let before = self.view_locked(sources, &mut last)?;
        let (changeset, entries) = f(&before)?;
        if changeset.ops.is_empty() {
            return Ok(before);
        }
        apply_changeset(&changeset).map_err(|e| match e {
            WriteError::Conflict { path } | WriteError::Exists { path } => {
                EngineError::WriteConflict { path }
            }
            other => EngineError::Io(other.to_string()),
        })?;
        for entry in &entries {
            self.history.append(entry).map_err(EngineError::from)?;
        }
        Ok(self.view_locked(sources, &mut last)?)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Status>> {
        self.last_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn view_locked(
        &self,
        sources: &dyn LinkSources,
        last: &mut HashMap<String, Status>,
    ) -> Result<View, EngineError> {
        let computation = self.compute(sources);
        self.finish(computation, last, &mut |_| {})
    }

    /// Everything up to the sync plan; needs no lock.
    fn compute(&self, sources: &dyn LinkSources) -> Computation {
        let snapshot = self.repo.scan();
        let tree = Tree::build(&snapshot);
        self.refresh_lineage(&tree);
        let links = link_all(&tree, sources, self.root());
        let runs = self.runs.views();
        let computed = compute(&tree, &links, &runs);
        Computation {
            snapshot,
            tree,
            links,
            computed,
            runs,
        }
    }

    /// Status write-back, then attention. Runs under the write lock.
    fn finish(
        &self,
        c: Computation,
        last: &mut HashMap<String, Status>,
        before_sync_write: &mut dyn FnMut(&Path),
    ) -> Result<View, EngineError> {
        let Computation {
            mut snapshot,
            mut tree,
            links,
            computed,
            runs,
        } = c;
        let now = self.clock().now();
        let mut sync = sync_plan(&tree, &computed, last);

        let written =
            self.write_back_statuses(&tree, &links, &sync.writes, now, before_sync_write)?;
        self.remember_statuses(std::mem::take(&mut sync.new_last), &written.skipped, last)?;

        if written.any {
            // Only the written files have a new (mtime, len); the scan cache
            // re-parses just those.
            snapshot = self.repo.scan();
            tree = Tree::build(&snapshot);
        }

        let epochs = self.epochs(&tree)?;
        let attention = attention(&tree, &computed, &links, &runs, &sync, &epochs, now);
        Ok(View {
            snapshot,
            tree,
            links,
            computed,
            attention,
            epochs,
            as_of: now,
        })
    }

    /// Write each planned status into its file and log it. A file that
    /// changed since the scan (a hand edit) or cannot be written is left alone
    /// and reported as skipped, to be tried again at the next call.
    fn write_back_statuses(
        &self,
        tree: &Tree,
        links: &Links,
        writes: &[(String, Status)],
        now: DateTime<Utc>,
        before_sync_write: &mut dyn FnMut(&Path),
    ) -> Result<WriteBack, EngineError> {
        let mut result = WriteBack::default();
        for (id, to) in writes {
            let file = tree.node(id).expect("sync writes name tree nodes");
            before_sync_write(&file.path);
            let value = YamlOut::str(status_str(*to));
            if rewrite_front_matter(&file.path, &file.sha256, |fm| fm.set("status", &value))
                .is_err()
            {
                result.skipped.insert(id.clone());
                continue;
            }
            result.any = true;
            let change = format!(
                "status {} → {} (follows {})",
                status_str(file.node.status),
                status_str(*to),
                follows(tree, links, id)
            );
            self.history
                .append(&HistoryEntry::new(now, id.as_str(), SYNC_WRITER, change))?;
        }
        Ok(result)
    }

    /// Persist the plan's `new_last` as the engine's memory of statuses. A
    /// skipped node keeps what was remembered before, so the change that
    /// could not be written is still a change at the next call.
    fn remember_statuses(
        &self,
        mut next: HashMap<String, Status>,
        skipped: &HashSet<String>,
        last: &mut HashMap<String, Status>,
    ) -> Result<(), EngineError> {
        for id in skipped {
            match last.get(id) {
                Some(prev) => next.insert(id.clone(), *prev),
                None => next.remove(id),
            };
        }
        if next != *last {
            save_last_status(&self.state_dir().join(DERIVED_STATUS_FILE), &next)?;
            *last = next;
        }
        Ok(())
    }

    /// Tell the event store which lineage indexes the tree still points at.
    fn refresh_lineage(&self, tree: &Tree) {
        let mut index = LineageIndex::new();
        for f in tree.nodes() {
            if let Some(l) = &f.node.lineage {
                index
                    .entry(l.session_id.clone())
                    .or_default()
                    .insert(l.event_index);
            }
        }
        *self.lineage.write().unwrap_or_else(PoisonError::into_inner) = index;
    }

    /// The current epoch of every root with at least one framed (lineage)
    /// node; other roots are absent, which reads as 0.
    fn epochs(&self, tree: &Tree) -> Result<HashMap<String, u32>, EngineError> {
        let roots: HashSet<&str> = tree
            .nodes()
            .iter()
            .filter(|f| f.node.lineage.is_some())
            .filter_map(|f| tree.root_of(&f.node.node_id))
            .map(|r| r.node.node_id.as_str())
            .collect();
        roots
            .into_iter()
            .map(|root| {
                let epoch = self
                    .events
                    .current_epoch(root)
                    .map_err(|e| EngineError::Io(e.to_string()))?;
                Ok((root.to_string(), epoch))
            })
            .collect()
    }
}

/// Add `updated: <today in Chicago>` to every edit op that edits something.
/// Create and prepend ops render `updated` themselves.
pub fn set_updated_today(cs: &mut Changeset, now: DateTime<Utc>) {
    let today = YamlOut::Date(today_central(now));
    for op in &mut cs.ops {
        if let FileOp::Edit { edits, .. } = op {
            if edits.is_empty() {
                continue;
            }
            edits.retain(|e| !matches!(e, KeyEdit::Set(key, _) if key == "updated"));
            edits.push(KeyEdit::Set("updated".to_string(), today.clone()));
        }
    }
}

/// One read of the tree, with everything computed from it.
pub struct View {
    snapshot: Snapshot,
    tree: Tree,
    links: Links,
    computed: Computed,
    attention: HashMap<String, Vec<Reason>>,
    epochs: HashMap<String, u32>,
    as_of: DateTime<Utc>,
}

impl View {
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    pub fn links(&self) -> &Links {
        &self.links
    }

    pub fn computed(&self) -> &Computed {
        &self.computed
    }

    /// Attention reasons by node id.
    pub fn attention(&self) -> &HashMap<String, Vec<Reason>> {
        &self.attention
    }

    pub fn unregistered(&self) -> &[Unregistered] {
        &self.snapshot.unregistered
    }

    /// The SHA-256 the node's file had when this view read it.
    pub fn sha256_of(&self, node_id: &str) -> Option<&str> {
        self.tree.node(node_id).map(|f| f.sha256.as_str())
    }

    pub fn path_of(&self, node_id: &str) -> Option<&Path> {
        self.tree.node(node_id).map(|f| f.path.as_path())
    }

    /// The current epoch of each root with framed nodes; absent is 0.
    pub fn epochs(&self) -> &HashMap<String, u32> {
        &self.epochs
    }

    /// The clock's now when this view was made.
    pub fn as_of(&self) -> DateTime<Utc> {
        self.as_of
    }

    /// Canonical URLs of the pull requests linked to `node_id` and its
    /// descendants, sorted, each once.
    pub fn pr_urls_in_subtree(&self, node_id: &str) -> Vec<String> {
        let mut ids = vec![node_id];
        ids.extend(
            self.tree
                .descendants(node_id)
                .iter()
                .map(|f| f.node.node_id.as_str()),
        );
        self.pr_urls(ids, |_| true)
    }

    /// Canonical URLs of every linked pull request whose cached state is open
    /// or unknown, sorted, each once.
    pub fn open_pr_urls(&self) -> Vec<String> {
        let ids = self.tree.nodes().iter().map(|f| f.node.node_id.as_str());
        self.pr_urls(ids, |s| matches!(s, PrStatus::Open | PrStatus::Unknown))
    }

    fn pr_urls<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
        keep: impl Fn(PrStatus) -> bool,
    ) -> Vec<String> {
        let mut urls: Vec<String> = ids
            .into_iter()
            .filter_map(|id| self.links.node(id))
            .flat_map(|l| l.prs.iter())
            .filter(|p| keep(p.status))
            .map(|p| p.url.clone())
            .collect();
        urls.sort();
        urls.dedup();
        urls
    }
}

/// What a written status follows: the deciding job of a task, or a goal's
/// children.
fn follows(tree: &Tree, links: &Links, id: &str) -> String {
    let is_goal = tree.node(id).is_some_and(|f| f.node.grain == Grain::Goal);
    if is_goal {
        return "children".to_string();
    }
    match latest_job(links, id) {
        Some(job) => job.id.clone(),
        None => "the tree".to_string(),
    }
}

/// A status as its file spells it.
fn status_str(status: Status) -> &'static str {
    match status {
        Status::Framing => "framing",
        Status::Ready => "ready",
        Status::Blocked => "blocked",
        Status::InProgress => "in-progress",
        Status::Done => "done",
        Status::Abandoned => "abandoned",
    }
}

/// Missing or unreadable reads as empty: every node is at first sight.
fn load_last_status(path: &Path) -> HashMap<String, Status> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Write via a temp file in the same directory and rename over the target.
fn save_last_status(path: &Path, last: &HashMap<String, Status>) -> io::Result<()> {
    let sorted: std::collections::BTreeMap<_, _> = last.iter().collect();
    let json = serde_json::to_vec_pretty(&sorted).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}
