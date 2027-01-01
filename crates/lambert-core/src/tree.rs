//! An index over a [`Snapshot`]: navigation, structural problems, lookup with a
//! closest-id hint, and `framer_mode` inheritance.
//!
//! Every node stays listed whatever its problems; a problem is a code carried
//! by the node, never a reason to drop it. The tree is pure: it reads a
//! snapshot and touches no disk.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use serde::Serialize;

use crate::scan::{Location, NodeFile, Snapshot};
use crate::schema::{FramerMode, Grain, Status};

/// A structural problem carried by a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    NodeIdMismatch,
    DuplicateNodeId,
    Orphan,
    AfterNotSibling,
    AfterCycle,
    TaskHasChildren,
}

impl Problem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NodeIdMismatch => "node_id_mismatch",
            Self::DuplicateNodeId => "duplicate_node_id",
            Self::Orphan => "orphan",
            Self::AfterNotSibling => "after_not_sibling",
            Self::AfterCycle => "after_cycle",
            Self::TaskHasChildren => "task_has_children",
        }
    }
}

/// The result of looking an id up.
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup<'a> {
    Found(&'a NodeFile),
    /// Several files claim the id; all their paths.
    Duplicate(Vec<PathBuf>),
    /// No node has the id; `closest` is the nearest existing id within edit
    /// distance 2.
    NotFound {
        closest: Option<String>,
    },
}

/// The index. Owns a copy of the snapshot's node files.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    files: Vec<NodeFile>,
    /// id -> indexes of every file claiming it, in path order.
    by_id: HashMap<String, Vec<usize>>,
    /// parent id -> indexes of its children, in display order.
    kids: HashMap<String, Vec<usize>>,
    /// Files whose `after` closes a loop of [`Tree::needs`], computed once.
    closes_loop: HashSet<usize>,
}

impl Tree {
    pub fn build(snapshot: &Snapshot) -> Tree {
        let mut files = snapshot.files.clone();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            by_id.entry(f.node.node_id.clone()).or_default().push(i);
            if let Some(p) = &f.node.parent_id {
                groups.entry(p.clone()).or_default().push(i);
            }
        }
        let kids = groups
            .into_iter()
            .map(|(p, members)| (p, order_siblings(&files, members)))
            .collect();
        let mut tree = Tree {
            files,
            by_id,
            kids,
            closes_loop: HashSet::new(),
        };
        tree.closes_loop = (0..tree.files.len())
            .filter(|&i| tree.closes_a_loop(i))
            .collect();
        tree
    }

    /// Every node file, in path order.
    pub fn nodes(&self) -> &[NodeFile] {
        &self.files
    }

    pub fn node(&self, id: &str) -> Option<&NodeFile> {
        self.by_id.get(id).map(|v| &self.files[v[0]])
    }

    pub fn children(&self, id: &str) -> Vec<&NodeFile> {
        self.kids
            .get(id)
            .map(|v| v.iter().map(|&i| &self.files[i]).collect())
            .unwrap_or_default()
    }

    pub fn parent(&self, id: &str) -> Option<&NodeFile> {
        self.parent_idx(self.first(id)?).map(|i| &self.files[i])
    }

    /// The root at the top of `id`'s parent chain; `None` when the chain breaks
    /// before reaching a root.
    pub fn root_of(&self, id: &str) -> Option<&NodeFile> {
        let mut chain = vec![self.first(id)?];
        chain.extend(self.ancestor_idxs(chain[0]));
        let top = *chain.last()?;
        (self.files[top].location == Location::Root).then(|| &self.files[top])
    }

    /// Nearest first, root last.
    pub fn ancestors(&self, id: &str) -> Vec<&NodeFile> {
        self.first(id)
            .map(|i| {
                self.ancestor_idxs(i)
                    .into_iter()
                    .map(|a| &self.files[a])
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Other nodes with the same parent. Roots have none.
    pub fn siblings(&self, id: &str) -> Vec<&NodeFile> {
        let Some(i) = self.first(id) else {
            return Vec::new();
        };
        let Some(p) = &self.files[i].node.parent_id else {
            return Vec::new();
        };
        self.children(p)
            .into_iter()
            .filter(|f| f.node.node_id != id)
            .collect()
    }

    /// Depth-first, children in display order.
    pub fn descendants(&self, id: &str) -> Vec<&NodeFile> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([id.to_string()]);
        let mut stack: Vec<&NodeFile> = self.children(id).into_iter().rev().collect();
        while let Some(f) = stack.pop() {
            if !seen.insert(f.node.node_id.clone()) {
                continue;
            }
            out.push(f);
            stack.extend(self.children(&f.node.node_id).into_iter().rev());
        }
        out
    }

    /// Non-abandoned tasks at any depth.
    pub fn tasks_beneath(&self, id: &str) -> Vec<&NodeFile> {
        self.descendants(id)
            .into_iter()
            .filter(|f| f.node.grain == Grain::Task && f.node.status != Status::Abandoned)
            .collect()
    }

    pub fn roots(&self) -> Vec<&NodeFile> {
        self.files
            .iter()
            .filter(|f| f.location == Location::Root)
            .collect()
    }

    /// A goal with at least one child.
    pub fn is_framed(&self, id: &str) -> bool {
        self.node(id)
            .is_some_and(|f| f.node.grain == Grain::Goal && self.has_children(id))
    }

    /// Every problem on every claimant of `id`, each code once.
    pub fn problems(&self, id: &str) -> Vec<Problem> {
        let mut out = Vec::new();
        for &i in self.by_id.get(id).into_iter().flatten() {
            for p in self.problems_of(i) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Every problem of every file, for the board.
    pub fn all_problems(&self) -> Vec<(PathBuf, Problem)> {
        (0..self.files.len())
            .flat_map(|i| {
                self.problems_of(i)
                    .into_iter()
                    .map(move |p| (self.files[i].path.clone(), p))
            })
            .collect()
    }

    pub fn find(&self, id: &str) -> Lookup<'_> {
        match self.by_id.get(id).map(Vec::as_slice) {
            Some([only]) => Lookup::Found(&self.files[*only]),
            Some(many) => {
                Lookup::Duplicate(many.iter().map(|&i| self.files[i].path.clone()).collect())
            }
            None => {
                let ids: BTreeSet<&String> = self.by_id.keys().collect();
                let mut best: Option<(usize, &String)> = None;
                for cand in ids {
                    let d = levenshtein(id, cand);
                    if d <= 2 && best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, cand));
                    }
                }
                Lookup::NotFound {
                    closest: best.map(|(_, c)| c.clone()),
                }
            }
        }
    }

    /// The nearest declared `framer_mode` on the node or an ancestor;
    /// `stop_and_ask` when none is declared.
    pub fn effective_framer_mode(&self, id: &str) -> FramerMode {
        let Some(i) = self.first(id) else {
            return FramerMode::StopAndAsk;
        };
        std::iter::once(i)
            .chain(self.ancestor_idxs(i))
            .find_map(|a| self.files[a].node.framer_mode)
            .unwrap_or(FramerMode::StopAndAsk)
    }

    /// Whether the node `node_id`, a child of `parent_id`, may name `target` in
    /// its `after`: a sibling of any grain, or a task elsewhere under the same
    /// root that is neither above nor beneath it. The node need not exist yet.
    pub fn may_wait_for(&self, node_id: &str, parent_id: &str, target: &str) -> bool {
        if node_id == target {
            return false;
        }
        let Some(claimants) = self.by_id.get(target) else {
            return false;
        };
        claimants
            .iter()
            .any(|&j| self.files[j].node.parent_id.as_deref() == Some(parent_id))
            || (self.files[claimants[0]].node.grain == Grain::Task
                && self.root_id(parent_id).is_some()
                && self.root_id(parent_id) == self.root_id(target)
                && self.is_apart(node_id, parent_id, target))
    }

    /// The entries of `id`'s own `after` that are waited for, each once. This
    /// is wider than [`Tree::may_wait_for`]: a task that has since become a
    /// goal, or lost its parent, is still waited for.
    pub fn waits_for(&self, id: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for &i in self.by_id.get(id).into_iter().flatten() {
            let n = &self.files[i].node;
            let Some(parent) = &n.parent_id else { continue };
            for a in &n.after {
                let other_root = self
                    .root_id(parent)
                    .zip(self.root_id(a))
                    .is_some_and(|(mine, theirs)| mine != theirs);
                if !out.contains(&a.as_str()) && !other_root && self.is_apart(id, parent, a) {
                    out.push(a);
                }
            }
        }
        out
    }

    /// The node standing for `id`: itself, or what superseded it if abandoned.
    /// `None` when there is no such node.
    pub fn replacement<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        let mut seen = HashSet::new();
        let mut cur = id;
        while seen.insert(cur) {
            let node = &self.node(cur)?.node;
            if node.status != Status::Abandoned {
                return Some(cur);
            }
            cur = node.superseded_by.as_deref()?;
        }
        None
    }

    /// What must be finished before `id` is: a task needs its own `after`
    /// entries and those of every goal above it; a goal needs everything
    /// beneath it, plus its own `after` entries. An abandoned node needs
    /// nothing, and an abandoned entry stands for what superseded it.
    pub fn needs(&self, id: &str) -> Vec<&str> {
        let Some(node) = self.node(id).map(|f| &f.node) else {
            return Vec::new();
        };
        if node.status == Status::Abandoned {
            return Vec::new();
        }
        let mut entries = self.waits_for(id);
        let mut beneath = Vec::new();
        if node.grain == Grain::Task {
            for goal in self.ancestors(id) {
                entries.extend(self.waits_for(&goal.node.node_id));
            }
        } else {
            beneath.extend(
                self.children(id)
                    .into_iter()
                    .filter(|f| f.node.status != Status::Abandoned)
                    .map(|f| f.node.node_id.as_str()),
            );
        }
        entries
            .into_iter()
            .filter_map(|e| self.replacement(e))
            .chain(beneath)
            .collect()
    }

    /// Whether `from` is one of `targets` or reaches one through
    /// [`Tree::needs`].
    pub fn leads_to(&self, from: &str, targets: &HashSet<&str>) -> bool {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack = vec![from];
        while let Some(cur) = stack.pop() {
            if targets.contains(cur) {
                return true;
            }
            if seen.insert(cur) {
                stack.extend(self.needs(cur));
            }
        }
        false
    }

    /// Whether an `after` entry of file `i` leads back to it or beneath it.
    fn closes_a_loop(&self, i: usize) -> bool {
        let node = &self.files[i].node;
        if node.after.is_empty() || node.status == Status::Abandoned {
            return false;
        }
        let id = node.node_id.as_str();
        let mut own: HashSet<&str> = HashSet::from([id]);
        own.extend(
            self.descendants(id)
                .into_iter()
                .map(|f| f.node.node_id.as_str()),
        );
        self.waits_for(id)
            .into_iter()
            .filter(|a| node.after.iter().any(|entry| entry == a))
            .filter_map(|a| self.replacement(a))
            .any(|a| self.leads_to(a, &own))
    }

    /// Whether `target` exists and is not `node_id` itself, above it (its
    /// parent being `parent_id`) or beneath it.
    fn is_apart(&self, node_id: &str, parent_id: &str, target: &str) -> bool {
        let above =
            |upper: &str, id: &str| self.ancestors(id).iter().any(|f| f.node.node_id == upper);
        self.by_id.contains_key(target)
            && target != node_id
            && target != parent_id
            && !above(target, parent_id)
            && !above(node_id, target)
    }

    fn root_id(&self, id: &str) -> Option<&str> {
        self.root_of(id).map(|f| f.node.node_id.as_str())
    }

    fn first(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).map(|v| v[0])
    }

    fn has_children(&self, id: &str) -> bool {
        self.kids.get(id).is_some_and(|v| !v.is_empty())
    }

    fn parent_idx(&self, i: usize) -> Option<usize> {
        let p = self.files[i].node.parent_id.as_ref()?;
        self.first(p)
    }

    /// Parent chain of file `i`, nearest first, stopping at a break or a loop.
    fn ancestor_idxs(&self, i: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([i]);
        let mut cur = i;
        while let Some(p) = self.parent_idx(cur) {
            if !seen.insert(p) {
                break;
            }
            out.push(p);
            cur = p;
        }
        out
    }

    /// The id of the tree a file sits in, by location.
    fn tree_of(&self, i: usize) -> &str {
        match &self.files[i].location {
            Location::Root => &self.files[i].node.node_id,
            Location::Child { folder_root_id } => folder_root_id,
        }
    }

    fn problems_of(&self, i: usize) -> Vec<Problem> {
        let f = &self.files[i];
        let n = &f.node;
        let id = n.node_id.as_str();
        let stem = f.path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let mut out = Vec::new();

        // Claimants of a shared id carry `duplicate_node_id`; their file names
        // necessarily differ from the id, so the stem check is skipped for them.
        let duplicated = self.by_id[id].len() > 1;
        let stem_differs = id != stem && !duplicated;
        let mismatch = match &f.location {
            Location::Root => stem_differs || n.parent_id.is_some(),
            Location::Child { folder_root_id } => {
                stem_differs
                    || !id.starts_with(&format!("{folder_root_id}."))
                    || self
                        .parent_idx(i)
                        .is_some_and(|p| self.tree_of(p) != folder_root_id)
            }
        };
        if mismatch {
            out.push(Problem::NodeIdMismatch);
        }
        if duplicated {
            out.push(Problem::DuplicateNodeId);
        }
        let orphan = n.parent_id.is_some() && self.parent_idx(i).is_none();
        if orphan {
            out.push(Problem::Orphan);
        }
        let allowed = |a: &String| {
            n.parent_id
                .as_ref()
                .is_some_and(|p| self.may_wait_for(id, p, a))
        };
        if !n.after.iter().all(allowed) {
            out.push(Problem::AfterNotSibling);
        }
        if self.closes_loop.contains(&i) {
            out.push(Problem::AfterCycle);
        }
        if n.grain == Grain::Task && self.has_children(id) {
            out.push(Problem::TaskHasChildren);
        }
        out
    }
}

/// `after` topological order, ties by `created`, then id (then path).
/// Members left in a cycle follow, in the same tie order.
fn order_siblings(files: &[NodeFile], members: Vec<usize>) -> Vec<usize> {
    let key = |i: usize| (files[i].node.created, files[i].node.node_id.as_str(), i);
    let mut pending = members;
    let mut out = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let ready = |i: usize| {
            files[i].node.after.iter().all(|a| {
                !pending
                    .iter()
                    .any(|&j| j != i && files[j].node.node_id == *a)
            })
        };
        let pick = pending
            .iter()
            .copied()
            .filter(|&i| ready(i))
            .min_by_key(|&i| key(i))
            .or_else(|| pending.iter().copied().min_by_key(|&i| key(i)))
            .expect("pending is non-empty");
        pending.retain(|&i| i != pick);
        out.push(pick);
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}
