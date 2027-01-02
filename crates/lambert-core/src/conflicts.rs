//! The conflict graph among a goal's children.
//!
//! File and interface conflicts are recomputed from the nodes on every call, so
//! a hand edit to an approach shows at the next call and nothing stale remains.
//! Semantic conflicts are judgments: they are read from `conflicts_with` on the
//! nodes. A conflict is resolved by `after` order or by a `resolution` entry
//! that still holds; the graph is pure and touches no disk.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};

use serde::Serialize;

use crate::schema::{
    ConflictKind, Grain, Interfaces, Node, Resolution, ResolutionKind, Stamp, Status,
};
use crate::tree::Tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictSource {
    Computed,
    Recorded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ConflictDetail {
    Files { files: Vec<String> },
    Names { names: Vec<String> },
    Recorded { detail: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolutionView {
    pub kind: ResolutionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Stamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Conflict {
    pub between: [String; 2],
    pub kind: ConflictKind,
    pub detail: ConflictDetail,
    pub via: Option<[String; 2]>,
    pub source: ConflictSource,
    pub resolution: Option<ResolutionView>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConflictReport {
    pub conflicts: Vec<Conflict>,
    pub unresolved: usize,
}

/// Every collision among the non-abandoned children of `goal_id`, recomputed
/// from the nodes on each call. An unknown id, or a task, has none.
pub fn conflicts(tree: &Tree, goal_id: &str) -> ConflictReport {
    let mut found = Vec::new();
    if tree
        .node(goal_id)
        .is_some_and(|f| f.node.grain == Grain::Goal)
    {
        let kids = live_children(tree, goal_id);
        for (i, a) in kids.iter().enumerate() {
            for b in &kids[i + 1..] {
                match a.node_id.cmp(&b.node_id) {
                    Ordering::Less => pair_conflicts(tree, a, b, &mut found),
                    Ordering::Greater => pair_conflicts(tree, b, a, &mut found),
                    Ordering::Equal => {}
                }
            }
        }
    }
    found.sort_by(|x, y| {
        (&x.between, kind_rank(x.kind), &x.via).cmp(&(&y.between, kind_rank(y.kind), &y.via))
    });
    let unresolved = found.iter().filter(|c| c.resolution.is_none()).count();
    ConflictReport {
        conflicts: found,
        unresolved,
    }
}

/// Whether `id` is one side of an unresolved conflict among its siblings. A
/// node in one is never `ready`.
pub fn has_unresolved_conflict(tree: &Tree, id: &str) -> bool {
    !unresolved_with(tree, id).is_empty()
}

/// The other sides of the unresolved conflicts `id` is in, sorted, each once.
pub fn unresolved_with(tree: &Tree, id: &str) -> Vec<String> {
    let Some(parent) = tree.node(id).and_then(|f| {
        (f.node.status != Status::Abandoned)
            .then(|| f.node.parent_id.clone())
            .flatten()
    }) else {
        return Vec::new();
    };
    let others: BTreeSet<String> = conflicts(tree, &parent)
        .conflicts
        .into_iter()
        .filter(|c| c.resolution.is_none())
        .filter_map(|c| {
            let [a, b] = c.between;
            if a == id {
                Some(b)
            } else if b == id {
                Some(a)
            } else {
                None
            }
        })
        .collect();
    others.into_iter().collect()
}

/// What resolves an [`InterfaceClash`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClashResolved {
    /// A recorded resolution, or an order between the two nodes themselves.
    Decided,
    /// Only that one of the goals above them comes after the other.
    GoalOrder,
}

/// The interface conflict [`conflicts`] reports for one pair of nodes.
#[derive(Debug, Clone)]
pub(crate) struct InterfaceClash {
    /// The goal whose children are in conflict.
    pub goal_id: String,
    pub between: [String; 2],
    pub resolved: Option<ClashResolved>,
}

/// The interface conflict between `x` and `y`, which share a name, that
/// [`conflicts`] reports: they are siblings, or one level below two siblings.
pub(crate) fn interface_clash(tree: &Tree, x: &Node, y: &Node) -> Option<InterfaceClash> {
    let parent = |n: &Node| tree.parent(&n.node_id).map(|f| &f.node);
    // A goal is compared one level down by its children, never by itself.
    let itself = |n: &'_ Node| n.grain == Grain::Task;
    let pairs = [
        (Some(x), Some(y)),
        (parent(x), Some(y).filter(|n| itself(n))),
        (Some(x).filter(|n| itself(n)), parent(y)),
        (parent(x), parent(y)),
    ];
    let (a, b) = pairs.into_iter().find_map(|(a, b)| {
        let (a, b) = (a?, b?);
        let siblings = a.parent_id.is_some() && a.parent_id == b.parent_id;
        (siblings && a.node_id != b.node_id).then_some((a, b))
    })?;
    let recorded = |a, b| recorded_resolution(tree, a, b, ConflictKind::Interface).is_some();
    let resolved = if recorded(a, b) || recorded(x, y) || ordered_first(tree, x, y).is_some() {
        Some(ClashResolved::Decided)
    } else {
        ordered_first(tree, a, b).map(|_| ClashResolved::GoalOrder)
    };
    let mut between = [a.node_id.clone(), b.node_id.clone()];
    between.sort();
    Some(InterfaceClash {
        goal_id: a.parent_id.clone()?,
        between,
        resolved,
    })
}

fn kind_rank(kind: ConflictKind) -> u8 {
    match kind {
        ConflictKind::File => 0,
        ConflictKind::Interface => 1,
        ConflictKind::Semantic => 2,
    }
}

fn live_children<'a>(tree: &'a Tree, id: &str) -> Vec<&'a Node> {
    tree.children(id)
        .into_iter()
        .map(|f| &f.node)
        .filter(|n| n.status != Status::Abandoned)
        .collect()
}

/// What a sibling brings to a comparison one level down: itself when a task,
/// its live children when a goal.
fn units<'a>(tree: &'a Tree, node: &'a Node) -> Vec<&'a Node> {
    match node.grain {
        Grain::Task => vec![node],
        Grain::Goal => live_children(tree, &node.node_id),
    }
}

/// Every conflict between siblings `a` and `b` (`a.node_id < b.node_id`).
fn pair_conflicts(tree: &Tree, a: &Node, b: &Node, out: &mut Vec<Conflict>) {
    push_overlaps(tree, (a, b), None, out);
    if a.grain == Grain::Goal || b.grain == Grain::Goal {
        for ua in units(tree, a) {
            for ub in units(tree, b) {
                push_overlaps(tree, (a, b), Some((ua, ub)), out);
            }
        }
    }
    out.extend(recorded_conflict(tree, a, b));
}

/// The semantic conflict the nodes record with `conflicts_with`, if either does.
fn recorded_conflict(tree: &Tree, a: &Node, b: &Node) -> Option<Conflict> {
    if !a.conflicts_with.contains(&b.node_id) && !b.conflicts_with.contains(&a.node_id) {
        return None;
    }
    let detail = [a, b]
        .iter()
        .flat_map(|n| n.resolution.iter())
        .find(|r| r.conflict == ConflictKind::Semantic && !r.detail.is_empty())
        .map(|r| r.detail.clone());
    Some(Conflict {
        between: [a.node_id.clone(), b.node_id.clone()],
        kind: ConflictKind::Semantic,
        detail: ConflictDetail::Recorded { detail },
        via: None,
        source: ConflictSource::Recorded,
        resolution: resolution_between(tree, a, b, ConflictKind::Semantic),
    })
}

/// Push the file and interface conflicts between the siblings `(a, b)`, or,
/// when `inner` names descendants `(x, y)` of them, between those, still
/// reported as a conflict between `(a, b)` with `via` naming `x` and `y`.
fn push_overlaps(
    tree: &Tree,
    (a, b): (&Node, &Node),
    inner: Option<(&Node, &Node)>,
    out: &mut Vec<Conflict>,
) {
    let (x, y) = inner.unwrap_or((a, b));
    let files = shared_files(x, y);
    let names = shared_names(x, y);
    let found = [
        (!files.is_empty()).then_some((ConflictKind::File, ConflictDetail::Files { files })),
        (!names.is_empty()).then_some((ConflictKind::Interface, ConflictDetail::Names { names })),
    ];
    for (kind, detail) in found.into_iter().flatten() {
        let resolution = resolution_between(tree, a, b, kind)
            .or_else(|| inner.and_then(|(x, y)| resolution_between(tree, x, y, kind)));
        out.push(Conflict {
            between: [a.node_id.clone(), b.node_id.clone()],
            kind,
            detail,
            via: inner.map(|(x, y)| [x.node_id.clone(), y.node_id.clone()]),
            source: ConflictSource::Computed,
            resolution,
        });
    }
}

/// The files `node`'s approach touches, in the spelling they are compared in.
pub(crate) fn touched(node: &Node) -> BTreeSet<String> {
    node.approach
        .iter()
        .flat_map(|ap| ap.touches.iter())
        .map(|t| normalize_path(t))
        .filter(|t| !t.is_empty())
        .collect()
}

fn normalize_path(path: &str) -> String {
    let mut p = path.trim();
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.trim_start();
    }
    p.to_string()
}

fn shared_files(a: &Node, b: &Node) -> Vec<String> {
    touched(a).intersection(&touched(b)).cloned().collect()
}

/// Names one side creates or changes that the other creates, changes or uses.
pub(crate) fn shared_names(a: &Node, b: &Node) -> Vec<String> {
    let (Some(x), Some(y)) = (&a.approach, &b.approach) else {
        return Vec::new();
    };
    fn set<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
        names
            .into_iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    }
    let made = |i: &Interfaces| set(i.creates.iter().chain(&i.changes));
    let (x_made, y_made) = (made(&x.interfaces), made(&y.interfaces));
    let (x_uses, y_uses) = (set(&x.interfaces.uses), set(&y.interfaces.uses));
    let mut shared: BTreeSet<String> = x_made.intersection(&y_made).cloned().collect();
    shared.extend(x_made.intersection(&y_uses).cloned());
    shared.extend(y_made.intersection(&x_uses).cloned());
    shared.into_iter().collect()
}

/// How the conflict of `kind` between `a` and `b` is resolved, if it is.
fn resolution_between(
    tree: &Tree,
    a: &Node,
    b: &Node,
    kind: ConflictKind,
) -> Option<ResolutionView> {
    ordered_first(tree, a, b)
        .map(|first| ResolutionView {
            kind: ResolutionKind::Reorder,
            first: Some(first),
            node: None,
            reason: None,
            at: None,
        })
        .or_else(|| recorded_resolution(tree, a, b, kind))
}

/// The first resolution entry, on either node, that names the other and still
/// holds.
fn recorded_resolution(
    tree: &Tree,
    a: &Node,
    b: &Node,
    kind: ConflictKind,
) -> Option<ResolutionView> {
    [(a, b), (b, a)].into_iter().find_map(|(owner, other)| {
        owner
            .resolution
            .iter()
            .filter(|r| r.with == other.node_id && r.conflict == kind)
            .find(|r| counts(tree, r, a, b, kind))
            .map(|r| ResolutionView {
                kind: r.kind,
                first: r.first.clone(),
                node: r.node.clone(),
                reason: r.reason.clone(),
                at: Some(r.at),
            })
    })
}

/// Whether a matching resolution entry still holds.
fn counts(tree: &Tree, r: &Resolution, a: &Node, b: &Node, kind: ConflictKind) -> bool {
    if kind == ConflictKind::Semantic && (a.approach.is_none() || b.approach.is_none()) {
        return false;
    }
    match r.kind {
        ResolutionKind::Accept => kind == ConflictKind::File,
        ResolutionKind::ResolutionNode => r.node.as_ref().is_some_and(|id| {
            a.after.contains(id)
                && b.after.contains(id)
                && tree
                    .node(id)
                    .is_some_and(|f| f.node.status != Status::Abandoned)
        }),
        ResolutionKind::Reorder => ordered_first(tree, a, b).is_some(),
        ResolutionKind::Merge => true,
    }
}

/// The node that runs first when `a` and `b` are ordered by `after`
/// (transitively, in one direction only).
pub(crate) fn ordered_first(tree: &Tree, a: &Node, b: &Node) -> Option<String> {
    match (
        comes_after(tree, a, &b.node_id),
        comes_after(tree, b, &a.node_id),
    ) {
        (true, false) => Some(b.node_id.clone()),
        (false, true) => Some(a.node_id.clone()),
        _ => None,
    }
}

/// Whether `target` is reachable from `from` along `after` edges, without
/// passing through an abandoned node.
fn comes_after(tree: &Tree, from: &Node, target: &str) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack = vec![from];
    while let Some(cur) = stack.pop() {
        for id in &cur.after {
            if id == target {
                return true;
            }
            if let Some(f) = tree.node(id) {
                if f.node.status != Status::Abandoned && seen.insert(id.as_str()) {
                    stack.push(&f.node);
                }
            }
        }
    }
    false
}
