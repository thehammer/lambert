//! The effects of resolving a conflict between two siblings, computed as edits.
//!
//! [`plan`] is pure: it reads a [`Tree`] and returns what a resolution would
//! create and edit, and touches no disk. The host turns the plan into a
//! `Changeset`.
//!
//! Refusals are checked in a fixed order, so a request that is wrong in several
//! ways always reports the same first one: `invalid_request`,
//! `no_such_conflict`, `accept_not_allowed`, `approach_required`,
//! `already_started`, `cycle`, `duplicate_node_id`, `not_trivial`.
//! `invalid_request` is this module's own code for a request that is
//! malformed before any conflict is read.

use std::collections::HashSet;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clock::{rfc3339_central, today_central};
use crate::conflicts::{conflicts, ConflictDetail};
use crate::editor::YamlOut;
use crate::gate;
use crate::scan::has_open_question;
use crate::schema::{Approach, ConflictKind, Grain, Node, Resolution, Stamp, Status};
use crate::tree::Tree;
use crate::validate::is_kebab;
use crate::write::KeyEdit;

/// What to do about a conflict between two siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveKind {
    Reorder,
    Merge,
    ResolutionNode,
    Accept,
    /// Record a semantic conflict the framer missed; resolves nothing.
    RecordSemantic,
}

/// The fields of a node a resolution creates.
#[derive(Debug, Clone, PartialEq)]
pub struct NewNode {
    pub node_id: String,
    pub title: String,
    pub grain: Grain,
    pub body: Option<String>,
    pub approach: Option<Approach>,
    pub done_when: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolveRequest {
    pub between: [String; 2],
    pub kind: ResolveKind,
    /// The one conflict kind to resolve; `None` means every unresolved kind
    /// between the pair.
    pub conflict: Option<ConflictKind>,
    /// Reorder: the sibling that runs first.
    pub first: Option<String>,
    /// Accept: why the collision is harmless.
    pub reason: Option<String>,
    /// Recorded on each resolution entry; a default is generated from the
    /// conflict when absent. Not stored for `record_semantic`.
    pub detail: Option<String>,
    /// Merge and resolution node: the node to create.
    pub new_node: Option<NewNode>,
}

/// What a resolution changes. Nothing here has touched disk.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionPlan {
    /// `(node_id, node, body)` of each node file to create.
    pub creates: Vec<(String, Node, String)>,
    /// `(node_id, edits)` of each existing node to edit; one entry per node,
    /// the pair first, then any sibling whose `after` changes, by id.
    pub edits: Vec<(String, Vec<KeyEdit>)>,
    /// The conflict kinds this plan resolves (empty for `record_semantic`).
    pub resolved: Vec<ConflictKind>,
}

/// A refusal. `failed` carries the failed gate tests of `not_trivial`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolveError {
    pub code: &'static str,
    pub detail: String,
    pub failed: Option<Value>,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ResolveError {}

/// Plan the resolution `request` of a conflict between two children of `goal_id`.
///
/// `now` stamps the resolution entries and the created nodes. Nothing is read
/// from or written to disk.
pub fn plan(
    tree: &Tree,
    now: DateTime<Utc>,
    goal_id: &str,
    request: &ResolveRequest,
) -> Result<ResolutionPlan, ResolveError> {
    let pair = children_of(tree, goal_id, &request.between)?;
    check_shape(goal_id, request)?;
    if request.kind == ResolveKind::RecordSemantic {
        return Ok(record_semantic(pair));
    }
    let targets = targeted_conflicts(tree, goal_id, pair, request)?;
    check_allowed(tree, pair, &targets, request)?;
    // Only these two kinds create a node; `check_shape` validated its id.
    let creates = matches!(
        request.kind,
        ResolveKind::Merge | ResolveKind::ResolutionNode
    );
    let new = request
        .new_node
        .as_ref()
        .filter(|_| creates)
        .map(|n| build_new_node(tree, now, goal_id, n))
        .transpose()?;
    Ok(effects(tree, now, goal_id, pair, &targets, request, new))
}

/// `(node_id, edits)` for each node a plan edits.
type NodeEdits = Vec<(String, Vec<KeyEdit>)>;

/// A targeted conflict kind with the detail its resolution entry defaults to.
struct Target {
    kind: ConflictKind,
    detail: String,
}

/// The two live children, sorted by id as `conflicts` orders `between`.
fn children_of<'a>(
    tree: &'a Tree,
    goal_id: &str,
    between: &[String; 2],
) -> Result<[&'a Node; 2], ResolveError> {
    if !tree
        .node(goal_id)
        .is_some_and(|f| f.node.grain == Grain::Goal)
    {
        return Err(invalid(format!("{goal_id} is not a goal")));
    }
    if between[0] == between[1] {
        return Err(invalid("between names the same node twice".to_string()));
    }
    let child = |id: &String| {
        let node = tree
            .node(id)
            .map(|f| &f.node)
            .filter(|n| n.parent_id.as_deref() == Some(goal_id))
            .ok_or_else(|| invalid(format!("{id} is not a child of {goal_id}")))?;
        if node.status == Status::Abandoned {
            return Err(invalid(format!("{id} is abandoned")));
        }
        Ok(node)
    };
    let (x, y) = (child(&between[0])?, child(&between[1])?);
    Ok(if x.node_id <= y.node_id {
        [x, y]
    } else {
        [y, x]
    })
}

/// The request's own fields: what each kind needs, before any conflict is read.
fn check_shape(goal_id: &str, request: &ResolveRequest) -> Result<(), ResolveError> {
    let missing = |what: &str| invalid(format!("{} needs {what}", name(&request.kind)));
    match request.kind {
        ResolveKind::Accept => {
            if request
                .reason
                .as_deref()
                .is_none_or(|r| r.trim().is_empty())
            {
                return Err(missing("a reason"));
            }
        }
        ResolveKind::Reorder => match request.first.as_deref() {
            None => return Err(missing("first")),
            Some(f) if !request.between.iter().any(|id| id == f) => {
                return Err(invalid(format!("first {f} is not one of the pair")));
            }
            Some(_) => {}
        },
        ResolveKind::Merge | ResolveKind::ResolutionNode => {
            let new = request
                .new_node
                .as_ref()
                .ok_or_else(|| missing("new_node"))?;
            let segment = new
                .node_id
                .strip_prefix(goal_id)
                .and_then(|rest| rest.strip_prefix('.'));
            if !segment.is_some_and(is_kebab) {
                return Err(invalid(format!(
                    "new node id {} is not {goal_id}.<kebab-segment>",
                    new.node_id
                )));
            }
            if new.title.trim().is_empty() {
                return Err(invalid("new node needs a title".to_string()));
            }
        }
        ResolveKind::RecordSemantic => {
            if matches!(
                request.conflict,
                Some(ConflictKind::File | ConflictKind::Interface)
            ) {
                return Err(invalid(
                    "record_semantic records a semantic conflict only".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// The unresolved conflict kinds this request resolves, each once, in
/// file, interface, semantic order.
fn targeted_conflicts(
    tree: &Tree,
    goal_id: &str,
    [a, b]: [&Node; 2],
    request: &ResolveRequest,
) -> Result<Vec<Target>, ResolveError> {
    let between = [a.node_id.clone(), b.node_id.clone()];
    let mut unresolved: Vec<Target> = Vec::new();
    for c in conflicts(tree, goal_id).conflicts {
        if c.between == between
            && c.resolution.is_none()
            && !unresolved.iter().any(|t| t.kind == c.kind)
        {
            unresolved.push(Target {
                kind: c.kind,
                detail: default_detail(&c.detail),
            });
        }
    }
    if let Some(kind) = request.conflict {
        unresolved.retain(|t| t.kind == kind);
    }
    if unresolved.is_empty() {
        let which = request.conflict.map_or("any".to_string(), |k| name(&k));
        return Err(refusal(
            "no_such_conflict",
            format!(
                "{} and {} have no unresolved {which} conflict",
                a.node_id, b.node_id
            ),
        ));
    }
    Ok(unresolved)
}

/// The rules that depend on what is targeted and on the nodes' state.
fn check_allowed(
    tree: &Tree,
    [a, b]: [&Node; 2],
    targets: &[Target],
    request: &ResolveRequest,
) -> Result<(), ResolveError> {
    if request.kind == ResolveKind::Accept && targets.iter().any(|t| t.kind != ConflictKind::File) {
        return Err(refusal(
            "accept_not_allowed",
            "accept resolves file conflicts only".to_string(),
        ));
    }
    let semantic = targets.iter().any(|t| t.kind == ConflictKind::Semantic);
    if semantic && (a.approach.is_none() || b.approach.is_none()) {
        return Err(refusal(
            "approach_required",
            format!(
                "both {} and {} must commit an approach before a semantic conflict is resolved",
                a.node_id, b.node_id
            ),
        ));
    }
    if matches!(request.kind, ResolveKind::Reorder | ResolveKind::Merge) {
        if let Some(n) = [a, b]
            .into_iter()
            .find(|n| matches!(n.status, Status::InProgress | Status::Done))
        {
            return Err(refusal(
                "already_started",
                format!("{} is already {}", n.node_id, name(&n.status)),
            ));
        }
    }
    if let (ResolveKind::Reorder, Some(first)) = (request.kind, request.first.as_deref()) {
        let other = if first == a.node_id {
            &b.node_id
        } else {
            &a.node_id
        };
        if closes_cycle(tree, first, other) {
            return Err(refusal(
                "cycle",
                format!("{other} after {first} would close a cycle in after"),
            ));
        }
    }
    Ok(())
}

/// Whether adding `first` to `other`'s `after` closes a loop: `other` is
/// already reachable from `first` along `after` edges, abandoned nodes included.
fn closes_cycle(tree: &Tree, first: &str, other: &str) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack = vec![first];
    while let Some(id) = stack.pop() {
        if id == other {
            return true;
        }
        if seen.insert(id) {
            if let Some(f) = tree.node(id) {
                stack.extend(f.node.after.iter().map(String::as_str));
            }
        }
    }
    false
}

/// The node to create, and its body. A task must pass the trivial gate.
fn build_new_node(
    tree: &Tree,
    now: DateTime<Utc>,
    goal_id: &str,
    new: &NewNode,
) -> Result<(Node, String), ResolveError> {
    if tree.node(&new.node_id).is_some() {
        return Err(refusal(
            "duplicate_node_id",
            format!("a node with id {} already exists", new.node_id),
        ));
    }
    let body = new.body.clone().unwrap_or_default();
    let today = today_central(now);
    let mut node = Node {
        node_id: new.node_id.clone(),
        title: new.title.clone(),
        grain: new.grain,
        status: Status::Framing,
        parent_id: Some(goal_id.to_string()),
        after: Vec::new(),
        blocked_on: Vec::new(),
        blocked_reason: None,
        approach: new.approach.clone(),
        done_when: new.done_when.clone(),
        conflicts_with: Vec::new(),
        resolution: Vec::new(),
        joins: Vec::new(),
        for_join: None,
        framer_mode: None,
        lineage: None,
        superseded_by: None,
        mother_jobs: Vec::new(),
        prs: Vec::new(),
        plan_docs: Vec::new(),
        priority: None,
        tags: Vec::new(),
        created: today,
        updated: today,
    };
    if node.grain == Grain::Task {
        let report = gate::check(&node, has_open_question(&body));
        if !report.passes {
            let gate_refusal = report.refusal();
            return Err(ResolveError {
                code: "not_trivial",
                detail: gate_refusal["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                failed: gate_refusal.get("failed").cloned(),
            });
        }
        node.status = Status::Ready;
    }
    Ok((node, body))
}

/// A semantic conflict recorded on both nodes. A side that already lists the
/// other is left alone, so recording twice is harmless.
fn record_semantic([a, b]: [&Node; 2]) -> ResolutionPlan {
    let edits = [(a, b), (b, a)]
        .into_iter()
        .filter(|(me, other)| !me.conflicts_with.contains(&other.node_id))
        .map(|(me, other)| {
            let listed = me.conflicts_with.iter().chain([&other.node_id]);
            (
                me.node_id.clone(),
                vec![KeyEdit::Set("conflicts_with".into(), YamlOut::strs(listed))],
            )
        })
        .collect();
    ResolutionPlan {
        creates: Vec::new(),
        edits,
        resolved: Vec::new(),
    }
}

/// The relation edits of the kind plus a resolution entry per targeted kind on
/// both nodes.
fn effects(
    tree: &Tree,
    now: DateTime<Utc>,
    goal_id: &str,
    pair: [&Node; 2],
    targets: &[Target],
    request: &ResolveRequest,
    new: Option<(Node, String)>,
) -> ResolutionPlan {
    let new_id = new.as_ref().map(|(n, _)| n.node_id.as_str());
    let [a, b] = pair;
    let (mut sides, siblings) = relation_edits(tree, goal_id, pair, request, new_id);

    let at = rfc3339_central(now);
    for (side, (owner, other)) in sides.iter_mut().zip([(a, b), (b, a)]) {
        let added = targets
            .iter()
            .map(|t| entry(&at, other, t, request, new_id));
        let all = owner.resolution.iter().map(existing_entry).chain(added);
        side.push(KeyEdit::Set(
            "resolution".into(),
            YamlOut::List(all.collect()),
        ));
    }

    let [side_a, side_b] = sides;
    let mut edits = vec![(a.node_id.clone(), side_a), (b.node_id.clone(), side_b)];
    edits.extend(siblings);
    ResolutionPlan {
        creates: new
            .into_iter()
            .map(|(n, body)| (n.node_id.clone(), n, body))
            .collect(),
        edits,
        resolved: targets.iter().map(|t| t.kind).collect(),
    }
}

/// What the kind itself does to the pair (one edit list per node, `a` then `b`)
/// and to any sibling that pointed at the pair.
fn relation_edits(
    tree: &Tree,
    goal_id: &str,
    pair: [&Node; 2],
    request: &ResolveRequest,
    new_id: Option<&str>,
) -> ([Vec<KeyEdit>; 2], NodeEdits) {
    let [a, b] = pair;
    let mut sides: [Vec<KeyEdit>; 2] = [Vec::new(), Vec::new()];
    let mut siblings = Vec::new();

    match (request.kind, request.first.as_deref(), new_id) {
        (ResolveKind::Reorder, Some(first), _) => {
            let (idx, other) = if first == a.node_id { (1, b) } else { (0, a) };
            sides[idx].push(set_after(
                other.after.iter().map(String::as_str).chain([first]),
            ));
        }
        (ResolveKind::Merge, _, Some(id)) => {
            for side in &mut sides {
                side.push(KeyEdit::Set("status".into(), YamlOut::str("abandoned")));
                side.push(KeyEdit::Set("superseded_by".into(), YamlOut::str(id)));
            }
            siblings = rewritten_siblings(tree, goal_id, pair, id);
        }
        (ResolveKind::ResolutionNode, _, Some(id)) => {
            for (side, node) in sides.iter_mut().zip(pair) {
                side.push(set_after(node.after.iter().map(String::as_str).chain([id])));
            }
        }
        _ => {}
    }
    (sides, siblings)
}

fn set_after<'a>(after: impl Iterator<Item = &'a str>) -> KeyEdit {
    KeyEdit::Set("after".into(), YamlOut::strs(after))
}

/// Every other sibling whose `after` names either original, with those entries
/// replaced by `new_id` (once, where the first one stood), sorted by id.
fn rewritten_siblings(tree: &Tree, goal_id: &str, [a, b]: [&Node; 2], new_id: &str) -> NodeEdits {
    let replaced = |id: &String| *id == a.node_id || *id == b.node_id;
    let mut out: NodeEdits = tree
        .children(goal_id)
        .into_iter()
        .map(|f| &f.node)
        .filter(|n| n.node_id != a.node_id && n.node_id != b.node_id)
        .filter(|n| n.after.iter().any(replaced))
        .map(|n| {
            let mut after: Vec<&str> = Vec::new();
            for id in &n.after {
                let id = if replaced(id) { new_id } else { id.as_str() };
                if !after.contains(&id) {
                    after.push(id);
                }
            }
            (n.node_id.clone(), vec![set_after(after.into_iter())])
        })
        .collect();
    out.sort_by(|x, y| x.0.cmp(&y.0));
    out
}

/// A new resolution entry about the conflict `t` with `other`.
fn entry(
    at: &str,
    other: &Node,
    t: &Target,
    request: &ResolveRequest,
    new_id: Option<&str>,
) -> YamlOut {
    let detail = request
        .detail
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or(&t.detail);
    resolution_map(
        [
            ("with", YamlOut::str(other.node_id.as_str())),
            ("kind", YamlOut::str(name(&request.kind))),
            ("conflict", YamlOut::str(name(&t.kind))),
            ("detail", YamlOut::str(detail)),
            ("at", YamlOut::str(at)),
        ],
        [
            (
                "first",
                request
                    .first
                    .as_deref()
                    .filter(|_| request.kind == ResolveKind::Reorder),
            ),
            ("node", new_id),
            ("reason", request.reason.as_deref()),
        ],
    )
}

/// An entry already on the node, written back unchanged.
fn existing_entry(r: &Resolution) -> YamlOut {
    let at = match r.at {
        Stamp::Date(d) => YamlOut::Date(d),
        Stamp::At(at) => YamlOut::str(at.to_rfc3339()),
    };
    resolution_map(
        [
            ("with", YamlOut::str(r.with.as_str())),
            ("kind", YamlOut::str(name(&r.kind))),
            ("conflict", YamlOut::str(name(&r.conflict))),
            ("detail", YamlOut::str(r.detail.as_str())),
            ("at", at),
        ],
        [
            ("first", r.first.as_deref()),
            ("node", r.node.as_deref()),
            ("reason", r.reason.as_deref()),
        ],
    )
}

/// A resolution entry's map: the fixed fields, then each optional one present.
fn resolution_map(fixed: [(&str, YamlOut); 5], optional: [(&str, Option<&str>); 3]) -> YamlOut {
    let present = optional
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, YamlOut::str(v))));
    YamlOut::Map(
        fixed
            .into_iter()
            .chain(present)
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// The default `detail` of a resolution entry for a conflict.
fn default_detail(detail: &ConflictDetail) -> String {
    match detail {
        ConflictDetail::Files { files } => format!("shared files: {}", files.join(", ")),
        ConflictDetail::Names { names } => format!("shared names: {}", names.join(", ")),
        ConflictDetail::Recorded { detail } => detail
            .clone()
            .unwrap_or_else(|| "recorded semantic conflict".to_string()),
    }
}

/// The stored (serde) name of an enum value.
fn name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn invalid(detail: String) -> ResolveError {
    refusal("invalid_request", detail)
}

fn refusal(code: &'static str, detail: String) -> ResolveError {
    ResolveError {
        code,
        detail,
        failed: None,
    }
}
