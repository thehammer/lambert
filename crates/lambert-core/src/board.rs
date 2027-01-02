//! The board: why a node needs the operator (attention), which nodes a list
//! filter keeps, and the order rows are shown in.
//!
//! Everything here is pure: it reads the tree, the computed values, the links,
//! the latest frame runs and the sync plan, and touches no disk and no clock
//! (`now` is an input).

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use crate::conflicts::conflicts;
use crate::links::{LinkedPr, LinkedVia, Links};
use crate::scan::Location;
use crate::schema::{Grain, Node, Priority, Stamp, Status};
use crate::sources::{JobState, Landed, PrStatus};
use crate::status::{
    latest_job, Computed, FrameRunState, FrameRunView, NodeComputed, Reason, SyncPlan,
};
use crate::tree::Tree;

/// An `in-progress` node with no activity for longer than this is stale.
const STALE_AFTER_DAYS: i64 = 14;

/// How many levels below each root a list returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// This many levels; `N(0)` is roots only.
    N(u32),
    /// The whole tree.
    All,
}

/// What `lambert.list` was asked for.
///
/// [`matches`] applies every filter but `depth` and `flat`: those say which
/// levels a list returns, and the list operation walks them. The filters apply
/// at **every** level that is returned, so it calls [`matches`] on each node it
/// reaches, not only on the roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filters {
    /// Computed statuses to keep; empty keeps any.
    pub status: Vec<Status>,
    pub grain: Option<Grain>,
    /// An exact entry of the node's `tags`.
    pub tag: Option<String>,
    /// Priorities to keep; empty keeps any. A node with no priority never
    /// matches a non-empty list.
    pub priority: Vec<Priority>,
    /// `Some(b)` keeps nodes whose `blocked_on_operator` attention equals `b`.
    pub blocked_on_operator: Option<bool>,
    /// Without it, `done` and `abandoned` nodes are dropped, even when `status`
    /// names them.
    pub include_closed: bool,
    pub depth: Depth,
    pub flat: bool,
}

impl Default for Filters {
    /// Roots only (`depth` 0), open nodes only, no other filter.
    fn default() -> Self {
        Filters {
            status: Vec::new(),
            grain: None,
            tag: None,
            priority: Vec::new(),
            blocked_on_operator: None,
            include_closed: false,
            depth: Depth::N(0),
            flat: false,
        }
    }
}

/// The attention reasons of every node, by node id.
///
/// Every node has an entry; a quiet node has an empty list. Reasons come in
/// [`Reason`]'s order, each once.
///
/// A reason of a goal's descendants is also the goal's, up to the root, for
/// every reason but two: `stale` and `ready_to_ship` describe the node itself.
///
/// - `blocked_on_operator`: blocked on `operator` or a `question:`, or a frame
///   run in `needs_operator`.
/// - `job_failed` / `job_awaiting`: the latest job that is neither cancelled
///   nor unknown is failed / awaiting. A goal with children owns no job of its
///   own for this.
/// - `merged_not_on_main`: a task whose merged work is known not to be on main
///   (an unknown answer raises nothing, as it usually clears by itself).
/// - `unresolved_conflict`: a goal's children collide with no resolution.
/// - `open_join`: a task not started is on a join with no answer, a goal is
///   still to make a link that holds no such task, or too many tasks beneath a goal touch
///   one file.
/// - `pr_warning`: an open or merged pull request of the node has a warning
///   with no answer about the names it added, or did not add.
/// - `approach_changed_upstream`: an approach the node read was committed
///   later than the node's own.
/// - `stale`: in progress, with no activity (else no file update) for more than
///   14 days.
/// - `status_drift`: in the sync plan's drift; or a closed file status with a
///   live job; or a goal with children that a job's `Node:` line names.
/// - `ready_to_ship`: an unframed root declared `in-progress` with a pull
///   request merged on main, no live job and no open pull request.
/// - `auto_decided`: a pick recorded at or after the node's approach commit.
/// - `epoch_superseded`: the node's `lineage.epoch` is below its root's entry
///   in `epochs` (absent is 0). A node without `lineage` never carries it.
///
/// A job is *live* while it is queued, ready, running or awaiting.
pub fn attention(
    tree: &Tree,
    computed: &Computed,
    links: &Links,
    runs: &HashMap<String, FrameRunView>,
    sync: &SyncPlan,
    epochs: &HashMap<String, u32>,
    now: DateTime<Utc>,
) -> HashMap<String, Vec<Reason>> {
    let ask_operator: HashSet<&str> = runs
        .values()
        .filter(|r| r.state == FrameRunState::NeedsOperator)
        .map(|r| r.node_id.as_str())
        .collect();
    let cx = Cx {
        tree,
        links,
        sync,
        epochs,
        now,
    };

    let mut found: HashMap<String, BTreeSet<Reason>> = computed
        .iter()
        .map(|(id, _)| (id.to_string(), BTreeSet::new()))
        .collect();
    for (id, c) in computed.iter() {
        let Some(file) = tree.node(id) else { continue };
        let own = own_reasons(
            &cx,
            &file.node,
            &file.location,
            c,
            ask_operator.contains(id),
        );
        let ancestors = tree.ancestors(id);
        for reason in own {
            found.entry(id.to_string()).or_default().insert(reason);
            if rolls_up(reason) {
                for a in &ancestors {
                    found
                        .entry(a.node.node_id.clone())
                        .or_default()
                        .insert(reason);
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(id, reasons)| (id, reasons.into_iter().collect()))
        .collect()
}

/// Whether a node passes every filter that is set. See [`Filters`].
pub fn matches(
    filters: &Filters,
    node: &Node,
    computed: &NodeComputed,
    attention: &[Reason],
) -> bool {
    (filters.include_closed || !computed.status.is_closed())
        && (filters.status.is_empty() || filters.status.contains(&computed.status))
        && filters.grain.is_none_or(|g| g == node.grain)
        && filters.tag.as_ref().is_none_or(|t| node.tags.contains(t))
        && (filters.priority.is_empty()
            || node.priority.is_some_and(|p| filters.priority.contains(&p)))
        && filters
            .blocked_on_operator
            .is_none_or(|b| attention.contains(&Reason::BlockedOnOperator) == b)
}

/// Order `ids` for display: blocked on the operator first, then priority (high
/// to someday, then unprioritised), then latest activity first. Ties keep their
/// input order. Last, a stable pass moves a node after any sibling in its
/// `after` that is also listed, so an `after` order always holds; an `after`
/// loop is broken at its earliest member.
pub fn order(
    ids: &mut Vec<String>,
    tree: &Tree,
    computed: &Computed,
    attention: &HashMap<String, Vec<Reason>>,
) {
    ids.sort_by_key(|id| {
        let blocked = attention
            .get(id)
            .is_some_and(|r| r.contains(&Reason::BlockedOnOperator));
        let priority = Priority::sort_rank(tree.node(id).and_then(|f| f.node.priority));
        let activity = computed.node(id).and_then(|c| c.activity.last_activity_at);
        (!blocked, priority, Reverse(activity))
    });
    respect_after(ids, tree);
}

// ---------------------------------------------------------------------------
// Attention
// ---------------------------------------------------------------------------

struct Cx<'a> {
    tree: &'a Tree,
    links: &'a Links,
    sync: &'a SyncPlan,
    epochs: &'a HashMap<String, u32>,
    now: DateTime<Utc>,
}

/// Whether a descendant's reason is also its ancestors'.
fn rolls_up(reason: Reason) -> bool {
    !matches!(reason, Reason::Stale | Reason::ReadyToShip)
}

/// The reasons a node carries on its own account, before roll-up.
fn own_reasons(
    cx: &Cx,
    node: &Node,
    location: &Location,
    c: &NodeComputed,
    run_needs_operator: bool,
) -> Vec<Reason> {
    let id = node.node_id.as_str();
    let latest = (!cx.tree.is_framed(id))
        .then(|| latest_job(cx.links, id))
        .flatten();
    let latest_is = |state: JobState| latest.is_some_and(|j| j.state == state);
    [
        (
            Reason::BlockedOnOperator,
            run_needs_operator || is_blocked_on_operator(c),
        ),
        (Reason::JobFailed, latest_is(JobState::Failed)),
        (Reason::JobAwaiting, latest_is(JobState::Awaiting)),
        (
            Reason::MergedNotOnMain,
            node.grain == Grain::Task && matches!(c.not_done_because, Some(Landed::No { .. })),
        ),
        (
            Reason::UnresolvedConflict,
            conflicts(cx.tree, id).unresolved > 0,
        ),
        (Reason::OpenJoin, !c.open_joins.is_empty()),
        (Reason::PrWarning, !c.pr_warnings.is_empty()),
        (
            Reason::ApproachChangedUpstream,
            approach_changed_upstream(cx.tree, node),
        ),
        (Reason::Stale, is_stale(cx, node, c)),
        (Reason::StatusDrift, has_status_drift(cx, node)),
        (
            Reason::ReadyToShip,
            *location == Location::Root && is_ready_to_ship(cx, node),
        ),
        (Reason::AutoDecided, is_auto_decided(node)),
        (Reason::EpochSuperseded, is_epoch_superseded(cx, node)),
    ]
    .into_iter()
    .filter_map(|(reason, applies)| applies.then_some(reason))
    .collect()
}

fn is_blocked_on_operator(c: &NodeComputed) -> bool {
    c.status == Status::Blocked
        && c.blocked_on
            .iter()
            .any(|b| b == "operator" || b.starts_with("question:"))
}

fn approach_changed_upstream(tree: &Tree, node: &Node) -> bool {
    let Some(own) = &node.approach else {
        return false;
    };
    own.constraints_read.iter().any(|read| {
        tree.node(read)
            .and_then(|f| f.node.approach.as_ref())
            .is_some_and(|a| a.committed_at > own.committed_at)
    })
}

fn is_stale(cx: &Cx, node: &Node, c: &NodeComputed) -> bool {
    if c.status != Status::InProgress {
        return false;
    }
    let last = c
        .activity
        .last_activity_at
        .unwrap_or_else(|| Stamp::Date(node.updated).instant());
    cx.now - last > Duration::days(STALE_AFTER_DAYS)
}

fn has_status_drift(cx: &Cx, node: &Node) -> bool {
    let id = node.node_id.as_str();
    cx.sync.drift.contains(id)
        || (node.status.is_closed() && has_live_job(cx.links, id))
        || named_by_job_while_framed(cx, id)
}

/// A goal with children that a job's `Node:` line names.
fn named_by_job_while_framed(cx: &Cx, id: &str) -> bool {
    cx.tree.is_framed(id)
        && cx.links.node(id).is_some_and(|l| {
            l.jobs.iter().any(|j| {
                j.linked_via == LinkedVia::JobDescription
                    && cx
                        .links
                        .job_description_targets_with_children
                        .contains(&j.id)
            })
        })
}

fn is_ready_to_ship(cx: &Cx, node: &Node) -> bool {
    let id = node.node_id.as_str();
    if cx.tree.is_framed(id) || node.status != Status::InProgress || has_live_job(cx.links, id) {
        return false;
    }
    let Some(links) = cx.links.node(id) else {
        return false;
    };
    let has_pr = |status: PrStatus| links.prs.iter().any(|p| p.status == status);
    // A hand-linked pull request that completes a task is itself on main, so
    // this covers that case too.
    let shipped = links.prs.iter().any(LinkedPr::merged_on_main);
    shipped && !has_pr(PrStatus::Open)
}

fn has_live_job(links: &Links, id: &str) -> bool {
    links.node(id).is_some_and(|l| {
        l.jobs.iter().any(|j| {
            matches!(
                j.state,
                JobState::Queued | JobState::Ready | JobState::Running | JobState::Awaiting
            )
        })
    })
}

fn is_auto_decided(node: &Node) -> bool {
    node.approach
        .as_ref()
        .is_some_and(|a| a.pick_reason.iter().any(|p| p.at >= a.committed_at))
}

fn is_epoch_superseded(cx: &Cx, node: &Node) -> bool {
    let Some(lineage) = &node.lineage else {
        return false;
    };
    let current = cx
        .tree
        .root_of(&node.node_id)
        .and_then(|root| cx.epochs.get(&root.node.node_id))
        .copied()
        .unwrap_or(0);
    lineage.epoch < current
}

// ---------------------------------------------------------------------------
// Ordering
// ---------------------------------------------------------------------------

/// Stable topological pass: repeatedly take the earliest id that waits on no
/// listed sibling still to come; when only a loop is left, take its earliest.
fn respect_after(ids: &mut Vec<String>, tree: &Tree) {
    let mut remaining = std::mem::take(ids);
    let mut pending: HashSet<String> = remaining.iter().cloned().collect();
    let waits_on: HashMap<String, Vec<&str>> = remaining
        .iter()
        .map(|id| (id.clone(), listed_siblings_before(id, &pending, tree)))
        .collect();
    while !remaining.is_empty() {
        let next = remaining
            .iter()
            .position(|id| waits_on[id].iter().all(|a| !pending.contains(*a)))
            .unwrap_or(0);
        let id = remaining.remove(next);
        pending.remove(&id);
        ids.push(id);
    }
}

/// The ids in `id`'s `after` that are siblings of it and in `listed`.
fn listed_siblings_before<'a>(id: &str, listed: &HashSet<String>, tree: &'a Tree) -> Vec<&'a str> {
    let Some(node) = tree.node(id).map(|f| &f.node) else {
        return Vec::new();
    };
    node.after
        .iter()
        .filter(|a| a.as_str() != id && listed.contains(a.as_str()))
        .filter(|a| {
            tree.node(a)
                .is_some_and(|f| f.node.parent_id == node.parent_id)
        })
        .map(String::as_str)
        .collect()
}
