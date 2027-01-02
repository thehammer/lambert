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

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::conflicts::{shared_names, unresolved_with};
use crate::joins::{self, BusyFile, Join, JoinKind, OpenJoin, Work};
use crate::links::{LinkedJob, LinkedPr, LinkedVia, Links};
use crate::schema::{Grain, Node, Status};
use crate::sources::{JobState, Landed, PrStatus};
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
    /// A task's pull request was merged somewhere other than main.
    MergedNotOnMain,
    UnresolvedConflict,
    /// A join with no answer yet, or a busy file with a proposed order.
    OpenJoin,
    /// A warning with no answer about what an open or merged pull request
    /// added. See [`crate::built`].
    PrWarning,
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

/// Unfinished work, awaited by a goal above a task, that holds the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldBy {
    pub node_id: String,
    /// The shared names; empty when that work's names are not known.
    pub names: Vec<String>,
    pub why: String,
}

const SHARES_A_NAME: &str = "shares a name with this task";
const NOT_PLANNED: &str = "has not been planned yet, so its names are not known";

/// What [`compute`] derives for one node.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeComputed {
    pub status: Status,
    /// The status as the node's file is to have it: `status`, but as if no open
    /// join held anything. Such a hold is shown and never written.
    pub on_file: Status,
    /// The declared entries, then the computed ones (`job:<id>`, siblings in
    /// `after` not done, work in `held_by`, other sides of unresolved
    /// conflicts), each once.
    pub blocked_on: Vec<String>,
    /// Tasks only: the work awaited by a goal above that holds it.
    pub held_by: Vec<HeldBy>,
    /// Tasks not started: the open joins that keep it from being ready. These
    /// are not in `blocked_on`, as no other node has to finish first. Goals:
    /// the open links it is still to make that hold no task, and the busy files
    /// among its tasks.
    pub open_joins: Vec<OpenJoin>,
    /// The warnings with no answer about the node's open or merged pull
    /// requests, by key. They hold nothing and change no status.
    pub pr_warnings: Vec<OpenJoin>,
    /// Tasks ready or in progress only: the unfinished entries, awaited by a
    /// goal above, that it is ahead of.
    pub ahead_of: Vec<String>,
    /// Goals with children only.
    pub progress: Option<Progress>,
    /// Goals with children only.
    pub first_try: Option<FirstTry>,
    pub activity: Activity,
    /// `ready` tasks beneath the node.
    pub ready_tasks: usize,
    /// Why merged work does not count as done: never [`Landed::Yes`]. A goal
    /// not done takes it from the tasks beneath it, preferring a `No`.
    pub not_done_because: Option<Landed>,
    /// What `on_file` would be if every unknown [`Landed`] answer were yes, when
    /// that differs: [`sync_plan`] does not move the node away from it.
    pub if_landed: Option<Status>,
}

/// Every node's computed values, by node id.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Computed {
    nodes: HashMap<String, NodeComputed>,
    #[serde(skip)]
    joins: Vec<Join>,
    #[serde(skip)]
    busy_files: Vec<BusyFile>,
}

impl Computed {
    /// Show `warning` on a node. [`compute`] has no pull request names, so the
    /// engine adds these after it.
    pub(crate) fn add_pr_warning(&mut self, node_id: &str, warning: OpenJoin) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            if !node.pr_warnings.contains(&warning) {
                node.pr_warnings.push(warning);
            }
        }
    }

    pub fn node(&self, node_id: &str) -> Option<&NodeComputed> {
        self.nodes.get(node_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &NodeComputed)> {
        self.nodes.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Every join of every plan, sorted by key.
    pub fn joins(&self) -> &[Join] {
        &self.joins
    }

    /// The files many unfinished tasks touch, sorted by key.
    pub fn busy_files(&self) -> &[BusyFile] {
        &self.busy_files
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
///   `job:<id>`; succeeded → `done` when it has no PR, or its PR merged and
///   reached main ([`Landed::Yes`]), or a PR listed by hand, merged no earlier,
///   did; `in-progress` while the PR is open, unknown or merged without that;
///   `blocked` on `job:<id>` when it closed unmerged. With no such job: no committed approach → `framing`;
///   blocked on `operator` or a `question:` → `blocked`; an `after` entry not
///   done → `blocked` on those entries; work awaited by a goal above that shares
///   a name with it, or is not planned → `blocked` on that work; an unresolved
///   conflict → `blocked` on the other sides; a loop through what it needs →
///   `blocked`; held by an open join → `blocked`, but not in
///   [`NodeComputed::on_file`]; else `ready`.
/// - **A goal with children**: declared `abandoned`, or declared `blocked` on
///   `operator` or a `question:`, wins. Otherwise its children roll up: all
///   done or abandoned with one done → `done`; any in progress or done →
///   `in-progress`; any framing → `framing`; any ready → `ready`; else
///   `blocked`.
/// - **A goal without children** keeps its file status; jobs linked to it are
///   activity only.
pub fn compute(tree: &Tree, links: &Links, runs: &HashMap<String, FrameRunView>) -> Computed {
    let ids = unique_ids(tree);
    let joins = joins::find(tree);
    let mut statuses = Statuses::of(tree, links, &ids, false);
    let on_file: HashMap<&str, Status> = ids.iter().map(|id| (*id, statuses.memo[*id].0)).collect();
    // Another pass reads every unknown answer as yes. Whatever differs does so
    // only because of an unknown.
    let if_landed =
        (!statuses.unlanded.is_empty()).then(|| Statuses::of(tree, links, &ids, true).memo);
    // No join decides what is done, so this can be asked before they hold.
    let is_done = |id: &str| on_file.get(id) == Some(&Status::Done);
    let live_joins: Vec<&Join> = joins
        .iter()
        .filter(|j| j.state.is_open() && !j.is_finished(tree, is_done))
        .collect();
    let on_joins = open_by_task(&live_joins);
    statuses.hold(&ids, on_joins.keys().copied());

    let mut nodes: HashMap<String, NodeComputed> = ids
        .iter()
        .map(|id| {
            let mut computed = node_computed(tree, links, runs, &statuses.memo, id);
            if let Some(waits) = statuses.waits.remove(*id) {
                computed.held_by = waits.held_by;
                computed.ahead_of = waits.ahead_of;
            }
            computed.not_done_because = not_done_because(tree, &statuses, id);
            computed.on_file = on_file[*id];
            computed.if_landed = if_landed
                .as_ref()
                .map(|memo| memo[*id].0)
                .filter(|s| *s != computed.on_file);
            if latest_job(links, id).is_none() && computed.status != Status::Abandoned {
                computed.open_joins = on_joins.get(*id).cloned().unwrap_or_default();
            }
            (id.to_string(), computed)
        })
        .collect();

    let busy_files = joins::busy_files(tree, |id| match statuses.memo.get(id) {
        Some((Status::Done | Status::Abandoned, _)) => Work::Finished,
        _ if latest_job(links, id).is_some() => Work::Started,
        _ => Work::Waiting,
    });
    let is_started = |id: &str| latest_job(links, id).is_some();
    for (id, line) in lines_on_goals(&live_joins, &busy_files, tree, is_done, is_started) {
        if let Some(c) = nodes.get_mut(id) {
            if !c.open_joins.contains(&line) {
                c.open_joins.push(line);
            }
        }
    }
    Computed {
        nodes,
        joins,
        busy_files,
    }
}

/// The joins that hold each task, by task id.
fn open_by_task<'a>(joins: &[&'a Join]) -> HashMap<&'a str, Vec<OpenJoin>> {
    let mut out: HashMap<&str, Vec<OpenJoin>> = HashMap::new();
    for join in joins {
        for id in join.holds() {
            out.entry(id).or_default().push(OpenJoin {
                key: join.key.clone(),
                line: join.line.clone(),
            });
        }
    }
    out
}

fn is_task(tree: &Tree, id: &str) -> bool {
    tree.node(id).is_some_and(|f| f.node.grain == Grain::Task)
}

/// What is shown on a goal because no task carries it: an open link that holds
/// no unstarted task, on the goals still to make it, and the proposed order of a
/// busy file. For a named task it is the goal above: a task shows only what
/// holds it.
fn lines_on_goals<'a>(
    joins: &[&'a Join],
    busy_files: &'a [BusyFile],
    tree: &'a Tree,
    is_done: impl Fn(&str) -> bool,
    is_started: impl Fn(&str) -> bool,
) -> Vec<(&'a str, OpenJoin)> {
    let links = joins
        .iter()
        .filter(|j| j.kind == JoinKind::Link && j.holds().all(&is_started))
        .flat_map(|j| j.unmade().iter().map(move |id| (id, &j.key, &j.line)))
        .filter(|(id, _, _)| !is_done(id))
        .filter_map(|(id, key, line)| {
            let goal = if is_task(tree, id) {
                &tree.parent(id)?.node.node_id
            } else {
                id
            };
            Some((goal, key, line))
        });
    let busy = busy_files
        .iter()
        .filter(|b| b.state.is_open())
        .map(|b| (&b.goal_id, &b.key, &b.line));
    links
        .chain(busy)
        .map(|(id, key, line)| {
            let line = OpenJoin {
                key: key.clone(),
                line: line.clone(),
            };
            (id.as_str(), line)
        })
        .collect()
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
        on_file: status,
        blocked_on,
        held_by: Vec::new(),
        open_joins: Vec::new(),
        pr_warnings: Vec::new(),
        ahead_of: Vec::new(),
        progress: framed.then(|| Progress {
            done: tasks_with(Status::Done),
            total: tasks.len(),
        }),
        first_try: framed.then(|| first_try(links, memo, &tasks)),
        activity: activity(tree, links, runs, id),
        ready_tasks: tasks_with(Status::Ready),
        not_done_because: None,
        if_landed: None,
    }
}

/// A task's own answer, or, for a goal with children that is not done, one from
/// the tasks beneath it: a `No` before an `Unknown`.
fn not_done_because(tree: &Tree, statuses: &Statuses, id: &str) -> Option<Landed> {
    if !tree.is_framed(id) {
        return statuses.unlanded.get(id).cloned();
    }
    if statuses.memo[id].0.is_closed() {
        return None;
    }
    let beneath: Vec<&Landed> = tasks_beneath(tree, &statuses.memo, id)
        .into_iter()
        .filter_map(|t| statuses.unlanded.get(t))
        .collect();
    beneath
        .iter()
        .find(|l| matches!(l, Landed::No { .. }))
        .or_else(|| beneath.first())
        .map(|l| (*l).clone())
}

/// Decide which computed statuses to write back (bet B4: edge-triggered). The
/// computed status here is [`NodeComputed::on_file`]: a file never learns that
/// an open join holds its node.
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
/// One exception: a node whose status differs only because of an unknown
/// ([`NodeComputed::if_landed`]), and whose file or remembered status is the
/// one it would otherwise have (`done`, say, or `ready` for a task waiting on
/// that work), is not written. Its remembered status is kept, so the next
/// certain answer is compared with it. It is in drift only if the file was
/// edited away from that remembered status.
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
        let prev = last.get(id).copied();
        if let Some(known) = c
            .if_landed
            .filter(|k| node.status == *k || prev == Some(*k))
        {
            if let Some(prev) = prev {
                plan.new_last.insert(id.to_string(), prev);
                if prev == known && node.status != known && node.status != c.on_file {
                    plan.drift.insert(id.to_string());
                }
            }
            continue;
        }
        plan.new_last.insert(id.to_string(), c.on_file);
        if node.status == c.on_file {
            continue;
        }
        match prev {
            Some(prev) if prev != c.on_file => plan.writes.push((id.to_string(), c.on_file)),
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

/// A task's [`NodeComputed::held_by`] and [`NodeComputed::ahead_of`].
#[derive(Default)]
struct Waits {
    held_by: Vec<HeldBy>,
    ahead_of: Vec<String>,
}

/// Memoised status of each node.
struct Statuses<'a> {
    tree: &'a Tree,
    links: &'a Links,
    memo: Memo,
    /// The waits of each task that has been computed and has any.
    waits: HashMap<String, Waits>,
    /// Tasks whose merged work does not count, with the answer why.
    unlanded: HashMap<String, Landed>,
    /// Read every unknown [`Landed`] answer as yes.
    assume_landed: bool,
    /// Ids being computed, to cut loops of parents.
    visiting: HashSet<String>,
}

impl<'a> Statuses<'a> {
    /// The status of every node in `ids`.
    fn of(tree: &'a Tree, links: &'a Links, ids: &[&str], assume_landed: bool) -> Self {
        let mut statuses = Statuses {
            tree,
            links,
            memo: HashMap::new(),
            waits: HashMap::new(),
            unlanded: HashMap::new(),
            assume_landed,
            visiting: HashSet::new(),
        };
        for id in ids {
            statuses.status(id);
        }
        statuses
    }

    /// Block those of `tasks` that are ready, and roll the goals up again.
    fn hold<'b>(&mut self, ids: &[&str], tasks: impl Iterator<Item = &'b str>) {
        for id in tasks {
            if let Some(computed) = self.memo.get_mut(id).filter(|c| c.0 == Status::Ready) {
                computed.0 = Status::Blocked;
                self.waits.remove(id);
            }
        }
        let tree = self.tree;
        self.memo
            .retain(|id, _| is_task(tree, id) || !tree.is_framed(id));
        for id in ids {
            self.status(id);
        }
    }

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
            let result = self.job_status(id, job);
            if let Some(landed) = self.unlanded(id, job) {
                self.unlanded.insert(id.to_string(), landed);
            }
            if result.0 == Status::InProgress {
                let ahead_of = self.awaited(id);
                self.waits.entry(id.to_string()).or_default().ahead_of = ahead_of;
            }
            return result;
        }
        if node.approach.is_none() {
            return (Status::Framing, Vec::new());
        }
        if waits_on_operator(node) {
            return (Status::Blocked, Vec::new());
        }
        let waiting: Vec<String> = self
            .tree
            .waits_for(id)
            .into_iter()
            .filter(|a| !self.counts_as_done(a))
            .map(str::to_string)
            .collect();
        if !waiting.is_empty() {
            return (Status::Blocked, waiting);
        }
        let awaited = self.awaited(id);
        let held_by = self.held_by(node, &awaited);
        if !held_by.is_empty() {
            let on = held_by.iter().map(|h| h.node_id.clone()).collect();
            self.waits.entry(id.to_string()).or_default().held_by = held_by;
            return (Status::Blocked, on);
        }
        let others = unresolved_with(self.tree, id);
        if !others.is_empty() {
            return (Status::Blocked, others);
        }
        // A task that needs itself can never be started in order.
        let itself = HashSet::from([id]);
        if self
            .tree
            .needs(id)
            .iter()
            .any(|n| self.tree.leads_to(n, &itself))
        {
            return (Status::Blocked, awaited);
        }
        self.waits.entry(id.to_string()).or_default().ahead_of = awaited;
        (Status::Ready, Vec::new())
    }

    /// The `after` entries of the goals above `id` that are not done, nearest
    /// goal first, each once. An abandoned entry stands for what superseded it,
    /// and for nothing when nothing did.
    fn awaited(&self, id: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for goal in self.tree.ancestors(id) {
            for entry in self.tree.waits_for(&goal.node.node_id) {
                let Some(live) = self.tree.replacement(entry) else {
                    continue;
                };
                if !self.done(live) && !out.iter().any(|o| o == live) {
                    out.push(live.to_string());
                }
            }
        }
        out
    }

    /// The unfinished work behind `awaited` that shares a name with `task`, or
    /// whose names are not known because it is not planned.
    fn held_by(&self, task: &Node, awaited: &[String]) -> Vec<HeldBy> {
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::from([task.node_id.as_str()]);
        let mut queue: VecDeque<&str> = awaited.iter().map(String::as_str).collect();
        while let Some(next) = queue.pop_front() {
            let Some(id) = self.tree.replacement(next) else {
                continue;
            };
            if !seen.insert(id) || self.done(id) {
                continue;
            }
            let Some(file) = self.tree.node(id) else {
                continue;
            };
            queue.extend(self.tree.needs(id));
            let (names, why) = match file.node.grain {
                // A goal with live children is judged by them; with none, its
                // work is still to be planned.
                Grain::Goal
                    if self
                        .tree
                        .children(id)
                        .iter()
                        .any(|kid| kid.node.status != Status::Abandoned) =>
                {
                    continue
                }
                Grain::Task if file.node.approach.is_some() => {
                    let names = shared_names(task, &file.node);
                    if names.is_empty() {
                        continue;
                    }
                    (names, SHARES_A_NAME)
                }
                _ => (Vec::new(), NOT_PLANNED),
            };
            out.push(HeldBy {
                node_id: id.to_string(),
                names,
                why: why.to_string(),
            });
        }
        out
    }

    fn goal(&mut self, node: &Node) -> Status {
        if let Some(declared) = declared_over_children(node) {
            return declared;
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
    fn counts_as_done(&self, id: &str) -> bool {
        self.done(id)
            || self.tree.node(id).is_some_and(|f| {
                f.node.status == Status::Abandoned
                    && f.node
                        .superseded_by
                        .as_deref()
                        .is_some_and(|s| self.done(s))
            })
    }

    /// Whether the computed status of `id` is `done`. It rests only on jobs,
    /// declarations and children, never on what waits for what, so it can be
    /// asked while statuses are still being computed. It must agree with
    /// [`Statuses::status`], so both go through the same rules.
    fn done(&self, id: &str) -> bool {
        self.done_within(id, &mut HashSet::new())
    }

    fn done_within<'b>(&'b self, id: &'b str, above: &mut HashSet<&'b str>) -> bool {
        let Some(file) = self.tree.node(id) else {
            return false;
        };
        let node = &file.node;
        if node.status == Status::Abandoned {
            return false;
        }
        match node.grain {
            Grain::Task => self
                .deciding_job(id)
                .is_some_and(|job| self.job_status(id, job).0 == Status::Done),
            Grain::Goal if self.tree.is_framed(id) => {
                if declared_over_children(node).is_some() || !above.insert(id) {
                    return false;
                }
                // To the roll-up, any open status is as good as another here.
                let kids: Vec<Status> = self
                    .tree
                    .children(id)
                    .into_iter()
                    .map(|kid| {
                        if self.done_within(&kid.node.node_id, above) {
                            Status::Done
                        } else if kid.node.status == Status::Abandoned {
                            Status::Abandoned
                        } else {
                            Status::Blocked
                        }
                    })
                    .collect();
                above.remove(id);
                roll_up(&kids) == Status::Done
            }
            Grain::Goal => node.status == Status::Done,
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
                match self.pr(id, url).map_or(PrStatus::Unknown, |p| p.status) {
                    PrStatus::Merged if self.unlanded(id, job).is_some() => {
                        (Status::InProgress, Vec::new())
                    }
                    PrStatus::Merged => (Status::Done, Vec::new()),
                    PrStatus::Closed => blocked(),
                    PrStatus::Open | PrStatus::Unknown => (Status::InProgress, Vec::new()),
                }
            }
            _ => (Status::InProgress, Vec::new()),
        }
    }

    fn pr(&self, id: &str, url: &str) -> Option<&LinkedPr> {
        self.links.node(id)?.prs.iter().find(|p| p.url == url)
    }

    /// Why the merged pull request of a succeeded job does not make its task
    /// done. `None` when there is no such pull request, when it reached main,
    /// and when another one linked by hand carried the work there.
    fn unlanded(&self, id: &str, job: &LinkedJob) -> Option<Landed> {
        if job.state != JobState::Succeeded {
            return None;
        }
        let url = job.facts.as_ref()?.pr_url.as_deref()?;
        let own = self.pr(id, url)?;
        if own.status != PrStatus::Merged {
            return None;
        }
        let landed = own
            .facts
            .as_ref()
            .map_or_else(Landed::default, |f| f.landed.clone());
        if self.on_main(&landed) || self.carried_by_another(id, own) {
            return None;
        }
        Some(landed)
    }

    fn on_main(&self, landed: &Landed) -> bool {
        match landed {
            Landed::Yes => true,
            Landed::No { .. } => false,
            Landed::Unknown { .. } => self.assume_landed,
        }
    }

    /// Whether another pull request, listed in the node's front matter, is
    /// merged on main and was not merged before `own`.
    fn carried_by_another(&self, id: &str, own: &LinkedPr) -> bool {
        let merged_at = |p: &LinkedPr| p.facts.as_ref().and_then(|f| f.merged_at);
        self.links.node(id).is_some_and(|l| {
            l.prs.iter().any(|other| {
                other.url != own.url
                    && other.linked_via == LinkedVia::FrontMatter
                    && other.status == PrStatus::Merged
                    && other
                        .facts
                        .as_ref()
                        .is_some_and(|f| self.on_main(&f.landed))
                    && !matches!(
                        (merged_at(own), merged_at(other)),
                        (Some(first), Some(second)) if second < first
                    )
            })
        })
    }
}

/// The declaration on a goal with children that wins over the roll-up, if any.
fn declared_over_children(node: &Node) -> Option<Status> {
    match node.status {
        Status::Abandoned => Some(Status::Abandoned),
        Status::Blocked if waits_on_operator(node) => Some(Status::Blocked),
        _ => None,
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
