//! Computed status: what each node's status is, given its jobs, its pull
//! requests and its children, with progress, first-try and activity, and the
//! edge-triggered decisions about writing a status back to its file.
//!
//! **A task's status follows its jobs** and **a goal's status follows its
//! children**: nobody calls anything. [`compute`] derives every node's status
//! from the tree, the links and the latest frame runs; it is pure and touches
//! no disk. [`sync_plan`] decides which computed statuses go back to the files:
//! only those that **changed** since the last computation. A file that differs
//! from an unchanged computed status is a declaration or a hand edit, left alone
//! and reported as drift.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::conflicts::unresolved_with;
use crate::links::{LinkedJob, Links};
use crate::schema::{Grain, Node, Status};
use crate::sources::{JobState, PrStatus};
use crate::tree::Tree;

/// The state of a frame run, as the run store records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameRunState {
    Running,
    Proposed,
    Applied,
    NeedsOperator,
    Failed,
}

/// The latest frame run on a node. The run store supplies these, keyed by
/// node id; the map is empty until runs exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRunView {
    pub run_id: String,
    pub node_id: String,
    pub state: FrameRunState,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Why a node needs attention, in display order. Defined here so the board and
/// the renderer can share it; the board computes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    BlockedOnOperator,
    JobFailed,
    JobAwaiting,
    UnresolvedConflict,
    ApproachChangedUpstream,
    Stale,
    StatusDrift,
    ReadyToShip,
    AutoDecided,
    EpochSuperseded,
}

/// Tasks done beneath a goal, out of its tasks that are not abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// Tasks beneath a goal that have had a job, and how many of those were done
/// by their first job with no retry, no escalation and no second job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FirstTry {
    pub tasks_run: usize,
    pub succeeded_first_try: usize,
}

/// Jobs, pull requests and frame runs on a node and its subtree, each counted
/// once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Activity {
    /// Queued, ready or running.
    pub jobs_active: usize,
    pub jobs_awaiting: usize,
    pub jobs_failed: usize,
    pub prs_open: usize,
    pub prs_merged: usize,
    /// The latest job, pull-request or frame-run timestamp.
    pub last_activity_at: Option<DateTime<Utc>>,
}

/// What [`compute`] derives for one node.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeComputed {
    pub status: Status,
    /// The declared entries, then the computed ones (`job:<id>`, siblings in
    /// `after` not done, other sides of unresolved conflicts), each once.
    pub blocked_on: Vec<String>,
    /// Goals with children only.
    pub progress: Option<Progress>,
    /// Goals with children only.
    pub first_try: Option<FirstTry>,
    pub activity: Activity,
    /// `ready` tasks beneath the node.
    pub ready_tasks: usize,
}

/// Every node's computed values, by node id.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Computed {
    nodes: HashMap<String, NodeComputed>,
}

impl Computed {
    pub fn node(&self, node_id: &str) -> Option<&NodeComputed> {
        self.nodes.get(node_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &NodeComputed)> {
        self.nodes.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// What [`sync_plan`] decided.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncPlan {
    /// Statuses to write to node files, by node id, sorted.
    pub writes: Vec<(String, Status)>,
    /// Nodes whose file status differs from an unchanged (or first-seen)
    /// computed status.
    pub drift: HashSet<String>,
    /// The computed status of every node considered, to remember for next time.
    pub new_last: HashMap<String, Status>,
}

/// Compute every node's status, progress, first-try and activity.
///
/// `runs` holds the latest frame run per node id (empty until runs exist); a
/// run counts toward the activity of its node and every ancestor.
///
/// - **A task**: declared `abandoned` stays so. Otherwise the latest linked job
///   (by `created_at`) that is neither `cancelled` nor `unknown` decides:
///   queued, ready, running or awaiting → `in-progress`; failed → `blocked` on
///   `job:<id>`; succeeded → `done` when its PR merged or it has none,
///   `in-progress` while the PR is open or unknown, `blocked` on `job:<id>` when
///   it closed unmerged. With no such job: no committed approach → `framing`;
///   blocked on `operator` or a `question:` → `blocked`; an `after` sibling not
///   done → `blocked` on those siblings; an unresolved conflict → `blocked` on
///   the other sides; else `ready`.
/// - **A goal with children**: declared `abandoned`, or declared `blocked` on
///   `operator` or a `question:`, wins. Otherwise its children roll up: all
///   done or abandoned with one done → `done`; any in progress or done →
///   `in-progress`; any framing → `framing`; any ready → `ready`; else
///   `blocked`.
/// - **A goal without children** keeps its file status; jobs linked to it are
///   activity only.
pub fn compute(tree: &Tree, links: &Links, runs: &HashMap<String, FrameRunView>) -> Computed {
    let mut statuses = Statuses {
        tree,
        links,
        memo: HashMap::new(),
        visiting: HashSet::new(),
    };
    let ids = unique_ids(tree);
    for id in &ids {
        statuses.status(id);
    }

    let nodes = ids
        .iter()
        .map(|id| {
            let computed = node_computed(tree, links, runs, &statuses.memo, id);
            (id.to_string(), computed)
        })
        .collect();
    Computed { nodes }
}

/// Everything [`compute`] derives for one node, from the finished status memo.
fn node_computed(
    tree: &Tree,
    links: &Links,
    runs: &HashMap<String, FrameRunView>,
    memo: &Memo,
    id: &str,
) -> NodeComputed {
    let node = &tree.node(id).expect("listed id").node;
    let (status, computed_on) = memo[id].clone();
    let mut blocked_on = node.blocked_on.clone();
    for entry in computed_on {
        if !blocked_on.contains(&entry) {
            blocked_on.push(entry);
        }
    }
    let tasks = tasks_beneath(tree, memo, id);
    let tasks_with = |wanted: Status| tasks.iter().filter(|t| memo[**t].0 == wanted).count();
    let framed = tree.is_framed(id);
    NodeComputed {
        status,
        blocked_on,
        progress: framed.then(|| Progress {
            done: tasks_with(Status::Done),
            total: tasks.len(),
        }),
        first_try: framed.then(|| first_try(links, memo, &tasks)),
        activity: activity(tree, links, runs, id),
        ready_tasks: tasks_with(Status::Ready),
    }
}

/// Decide which computed statuses to write back (bet B4: edge-triggered).
///
/// Goals without children are never considered: they keep the status they were
/// given. For every other node:
/// - **First sight** (no entry in `last`): record the computed status, never
///   write. A file status that differs is drift.
/// - **Computed changed** since `last`: write the computed status if the file
///   differs.
/// - **Computed unchanged** and the file differs: a declaration or a hand edit.
///   No write; drift.
///
/// `new_last` holds the computed status of every considered node; ids of `last`
/// that are no longer considered are dropped. The caller persists a node's
/// `new_last` entry only when its write succeeded or no write was needed, so a
/// failed write is tried again at the next call.
pub fn sync_plan(tree: &Tree, computed: &Computed, last: &HashMap<String, Status>) -> SyncPlan {
    let mut plan = SyncPlan::default();
    for id in unique_ids(tree) {
        let node = &tree.node(id).expect("listed id").node;
        if node.grain == Grain::Goal && !tree.is_framed(id) {
            continue;
        }
        let Some(c) = computed.node(id) else {
            continue;
        };
        plan.new_last.insert(id.to_string(), c.status);
        if node.status == c.status {
            continue;
        }
        match last.get(id) {
            Some(&prev) if prev != c.status => plan.writes.push((id.to_string(), c.status)),
            _ => {
                plan.drift.insert(id.to_string());
            }
        }
    }
    plan.writes.sort_by(|a, b| a.0.cmp(&b.0));
    plan
}

/// Every node id once, in path order of its first claimant.
fn unique_ids(tree: &Tree) -> Vec<&str> {
    let mut seen = HashSet::new();
    tree.nodes()
        .iter()
        .map(|f| f.node.node_id.as_str())
        .filter(|id| seen.insert(*id))
        .collect()
}

/// Each node's status with the `blocked_on` entries it computed, by node id.
type Memo = HashMap<String, (Status, Vec<String>)>;

/// Memoised status of each node.
struct Statuses<'a> {
    tree: &'a Tree,
    links: &'a Links,
    memo: Memo,
    /// Ids being computed, to cut `after` or `superseded_by` loops.
    visiting: HashSet<String>,
}

impl Statuses<'_> {
    fn status(&mut self, id: &str) -> Status {
        if let Some((s, _)) = self.memo.get(id) {
            return *s;
        }
        let Some(file) = self.tree.node(id) else {
            return Status::Blocked;
        };
        // A loop: the node waits on itself, so it is not done.
        if !self.visiting.insert(id.to_string()) {
            return Status::Blocked;
        }
        let node = &file.node;
        let result = match node.grain {
            Grain::Task => self.task(node),
            Grain::Goal if self.tree.is_framed(id) => (self.goal(node), Vec::new()),
            Grain::Goal => (node.status, Vec::new()),
        };
        self.visiting.remove(id);
        let status = result.0;
        self.memo.insert(id.to_string(), result);
        status
    }

    fn task(&mut self, node: &Node) -> (Status, Vec<String>) {
        let id = node.node_id.as_str();
        if node.status == Status::Abandoned {
            return (Status::Abandoned, Vec::new());
        }
        if let Some(job) = self.deciding_job(id) {
            return self.job_status(id, job);
        }
        if node.approach.is_none() {
            return (Status::Framing, Vec::new());
        }
        if waits_on_operator(node) {
            return (Status::Blocked, Vec::new());
        }
        let siblings: Vec<String> = self
            .tree
            .siblings(id)
            .into_iter()
            .map(|f| f.node.node_id.clone())
            .collect();
        let mut waiting: Vec<String> = Vec::new();
        for a in &node.after {
            if siblings.contains(a) && !waiting.contains(a) && !self.counts_as_done(a) {
                waiting.push(a.clone());
            }
        }
        if !waiting.is_empty() {
            return (Status::Blocked, waiting);
        }
        let others = unresolved_with(self.tree, id);
        if !others.is_empty() {
            return (Status::Blocked, others);
        }
        (Status::Ready, Vec::new())
    }

    fn goal(&mut self, node: &Node) -> Status {
        if node.status == Status::Abandoned {
            return Status::Abandoned;
        }
        if node.status == Status::Blocked && waits_on_operator(node) {
            return Status::Blocked;
        }
        let mut kids: Vec<String> = Vec::new();
        for f in self.tree.children(&node.node_id) {
            if !kids.contains(&f.node.node_id) {
                kids.push(f.node.node_id.clone());
            }
        }
        let statuses: Vec<Status> = kids.iter().map(|k| self.status(k)).collect();
        roll_up(&statuses)
    }

    /// Done, or abandoned in favour of a node that is done.
    fn counts_as_done(&mut self, id: &str) -> bool {
        match self.status(id) {
            Status::Done => true,
            Status::Abandoned => self
                .tree
                .node(id)
                .and_then(|f| f.node.superseded_by.clone())
                .is_some_and(|s| self.status(&s) == Status::Done),
            _ => false,
        }
    }

    /// The latest linked job by `created_at` that is neither cancelled nor
    /// unknown.
    fn deciding_job(&self, id: &str) -> Option<&LinkedJob> {
        latest_job(self.links, id)
    }

    fn job_status(&self, id: &str, job: &LinkedJob) -> (Status, Vec<String>) {
        let blocked = || (Status::Blocked, vec![format!("job:{}", job.id)]);
        match job.state {
            JobState::Failed => blocked(),
            JobState::Succeeded => {
                let Some(url) = job.facts.as_ref().and_then(|f| f.pr_url.as_deref()) else {
                    return (Status::Done, Vec::new());
                };
                let pr = self
                    .links
                    .node(id)
                    .and_then(|l| l.prs.iter().find(|p| p.url == url))
                    .map_or(PrStatus::Unknown, |p| p.status);
                match pr {
                    PrStatus::Merged => (Status::Done, Vec::new()),
                    PrStatus::Closed => blocked(),
                    PrStatus::Open | PrStatus::Unknown => (Status::InProgress, Vec::new()),
                }
            }
            _ => (Status::InProgress, Vec::new()),
        }
    }
}

/// The goal roll-up over its children's computed statuses.
fn roll_up(kids: &[Status]) -> Status {
    let any = |s: Status| kids.contains(&s);
    if kids.iter().all(|s| s.is_closed()) && any(Status::Done) {
        Status::Done
    } else if any(Status::InProgress) || any(Status::Done) {
        Status::InProgress
    } else if any(Status::Framing) {
        Status::Framing
    } else if any(Status::Ready) {
        Status::Ready
    } else {
        Status::Blocked
    }
}

/// Declared as waiting on the operator or on a question.
fn waits_on_operator(node: &Node) -> bool {
    node.blocked_on
        .iter()
        .any(|b| b == "operator" || b.starts_with("question:"))
}

/// The latest linked job by `created_at` that is neither cancelled nor
/// unknown: the one that decides a task's status.
pub(crate) fn latest_job<'a>(links: &'a Links, id: &str) -> Option<&'a LinkedJob> {
    deciding_jobs(links, id).max_by_key(|j| created_at(j))
}

/// Linked jobs that are neither cancelled nor unknown to the host.
fn deciding_jobs<'a>(links: &'a Links, id: &str) -> impl Iterator<Item = &'a LinkedJob> {
    linked_jobs(links, id).filter(|j| !matches!(j.state, JobState::Cancelled | JobState::Unknown))
}

fn linked_jobs<'a>(links: &'a Links, id: &str) -> impl Iterator<Item = &'a LinkedJob> {
    links.node(id).into_iter().flat_map(|l| l.jobs.iter())
}

fn created_at(job: &LinkedJob) -> Option<DateTime<Utc>> {
    job.facts.as_ref().and_then(|f| f.created_at)
}

/// Non-abandoned tasks beneath `id` at any depth.
fn tasks_beneath<'a>(tree: &'a Tree, memo: &Memo, id: &str) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    tree.descendants(id)
        .into_iter()
        .filter(|f| f.node.grain == Grain::Task)
        .map(|f| f.node.node_id.as_str())
        .filter(|t| seen.insert(*t) && memo[*t].0 != Status::Abandoned)
        .collect()
}

/// Tasks that have had a job, and those done by their first and only job with
/// no retry and no escalation.
fn first_try(links: &Links, memo: &Memo, tasks: &[&str]) -> FirstTry {
    let mut out = FirstTry {
        tasks_run: 0,
        succeeded_first_try: 0,
    };
    for t in tasks {
        let jobs: Vec<&LinkedJob> = linked_jobs(links, t)
            .filter(|j| j.state != JobState::Cancelled)
            .collect();
        if jobs.is_empty() {
            continue;
        }
        out.tasks_run += 1;
        let clean = |j: &LinkedJob| {
            j.facts
                .as_ref()
                .is_some_and(|f| f.retry_count == 0 && f.escalation_count == 0)
        };
        if jobs.len() == 1 && clean(jobs[0]) && memo[*t].0 == Status::Done {
            out.succeeded_first_try += 1;
        }
    }
    out
}

/// Jobs, PRs and frame runs on `id` and its subtree, each counted once.
fn activity(
    tree: &Tree,
    links: &Links,
    runs: &HashMap<String, FrameRunView>,
    id: &str,
) -> Activity {
    let mut subtree: HashSet<&str> = HashSet::from([id]);
    subtree.extend(tree.descendants(id).iter().map(|f| f.node.node_id.as_str()));

    let mut jobs: HashMap<&str, JobState> = HashMap::new();
    let mut prs: HashMap<&str, PrStatus> = HashMap::new();
    let mut stamps: Vec<DateTime<Utc>> = Vec::new();
    for n in &subtree {
        let Some(l) = links.node(n) else { continue };
        for j in &l.jobs {
            jobs.insert(&j.id, j.state);
            if let Some(f) = &j.facts {
                stamps.extend(
                    [f.created_at, f.started_at, f.finished_at]
                        .into_iter()
                        .flatten(),
                );
            }
        }
        for p in &l.prs {
            prs.insert(&p.url, p.status);
            if let Some(f) = &p.facts {
                stamps.extend([f.merged_at, f.updated_at].into_iter().flatten());
            }
        }
    }
    for r in runs
        .values()
        .filter(|r| subtree.contains(r.node_id.as_str()))
    {
        stamps.push(r.started_at);
        stamps.extend(r.finished_at);
    }

    let jobs_in = |states: &[JobState]| jobs.values().filter(|s| states.contains(s)).count();
    let prs_in = |status: PrStatus| prs.values().filter(|s| **s == status).count();
    Activity {
        jobs_active: jobs_in(&[JobState::Queued, JobState::Ready, JobState::Running]),
        jobs_awaiting: jobs_in(&[JobState::Awaiting]),
        jobs_failed: jobs_in(&[JobState::Failed]),
        prs_open: prs_in(PrStatus::Open),
        prs_merged: prs_in(PrStatus::Merged),
        last_activity_at: stamps.into_iter().max(),
    }
}
