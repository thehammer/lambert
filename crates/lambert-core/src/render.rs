//! JSON shapes of the board: the list row, the node answer and the list
//! envelope.
//!
//! Every function here is pure assembly over inputs the caller already
//! computed (tree, links, computed status, attention), so the read operations
//! and the write operations return identical shapes.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::clock::rfc3339_central;
use crate::conflicts::conflicts;
use crate::gate::{self, MAX_PRODUCTION_FILES};
use crate::history::HistoryEntry;
use crate::links::Links;
use crate::scan::{NodeFile, Unregistered};
use crate::schema::{BlockedReason, Grain, Node};
use crate::status::{Computed, FrameRunView, NodeComputed, Reason};
use crate::tree::Tree;

/// Everything [`node_json`] needs, already computed.
pub struct NodeJsonInput<'a> {
    pub id: &'a str,
    pub tree: &'a Tree,
    pub computed: &'a Computed,
    pub links: &'a Links,
    pub attention: &'a HashMap<String, Vec<Reason>>,
    pub include_context: bool,
    pub include_body: bool,
    /// Levels of `children` to nest below the node; `0` omits `children`.
    pub depth: usize,
    /// The latest frame run on the node and, when it proposed, a summary.
    pub frame_run: Option<(FrameRunView, Option<Value>)>,
    /// The node's recent tool writes; the caller reads them.
    pub history: Vec<HistoryEntry>,
    /// The node file's body text.
    pub body: &'a str,
}

/// The list row of `id`: `null` when the tree has no such node.
pub fn row_json(
    id: &str,
    tree: &Tree,
    computed: &Computed,
    links: &Links,
    attention: &HashMap<String, Vec<Reason>>,
) -> Value {
    row_fields(id, tree, computed, links, attention).map_or(Value::Null, Value::Object)
}

/// `row` with `children` (rows of the same shape).
pub fn with_children(mut row: Value, children: Vec<Value>) -> Value {
    row["children"] = Value::Array(children);
    row
}

/// `row` with `ancestors`, root first.
pub fn with_ancestors(mut row: Value, tree: &Tree, id: &str) -> Value {
    let ancestors: Vec<Value> = tree
        .ancestors(id)
        .iter()
        .rev()
        .map(|f| json!({ "node_id": f.node.node_id, "title": f.node.title }))
        .collect();
    row["ancestors"] = Value::Array(ancestors);
    row
}

/// The `lambert.get` answer for `input.id`: `null` when the tree has no such
/// node.
pub fn node_json(input: NodeJsonInput<'_>) -> Value {
    let NodeJsonInput {
        id,
        tree,
        computed,
        links,
        attention,
        include_context,
        include_body,
        depth,
        frame_run,
        history,
        body,
    } = input;
    let (Some(file), Some(mut out)) = (
        tree.node(id),
        row_fields(id, tree, computed, links, attention),
    ) else {
        return Value::Null;
    };
    let node = &file.node;

    // Front matter first; the row's computed values win over declared ones.
    if let Value::Object(front) = to_value(node) {
        for (k, v) in front {
            out.entry(k).or_insert(v);
        }
    }
    if let Some(c) = computed.node(id) {
        out.insert("blocked_on".into(), to_value(&c.blocked_on));
    }

    if include_body {
        let key = if node.parent_id.is_none() {
            "prd_body"
        } else {
            "body"
        };
        out.insert(key.into(), json!(body));
    }
    if depth > 0 {
        out.insert(
            "children".into(),
            Value::Array(child_rows(id, depth, tree, computed, links, attention)),
        );
    }
    if include_context {
        out.insert("context".into(), context(tree, id, node));
    }
    out.insert("gate".into(), gate_block(file));
    out.insert("frame_run".into(), frame_run_json(frame_run));
    insert_links(&mut out, id, links);
    out.insert("history".into(), to_value(&history));
    Value::Object(out)
}

/// The `lambert.list` envelope.
pub fn list_json(rows: Vec<Value>, unregistered: &[Unregistered], as_of: DateTime<Utc>) -> Value {
    let unregistered: Vec<Value> = unregistered
        .iter()
        .map(|u| {
            let mut entry = Map::new();
            entry.insert("path".into(), json!(u.path.to_string_lossy()));
            entry.insert("reason".into(), to_value(&u.reason));
            if let Some(field) = &u.field {
                entry.insert("field".into(), json!(field));
            }
            entry.insert("detail".into(), json!(u.detail));
            Value::Object(entry)
        })
        .collect();
    json!({
        "as_of": rfc3339_central(as_of),
        "nodes": rows,
        "unregistered": unregistered,
    })
}

// The one writer of the row's fields, shared by rows and node answers.
fn row_fields(
    id: &str,
    tree: &Tree,
    computed: &Computed,
    links: &Links,
    attention: &HashMap<String, Vec<Reason>>,
) -> Option<Map<String, Value>> {
    let file = tree.node(id)?;
    let node = &file.node;
    let c = computed.node(id);

    let mut problems: Vec<Value> = tree.problems(id).iter().map(to_value).collect();
    if let Some(nl) = links.node(id) {
        problems.extend(nl.problems.iter().map(to_value));
    }

    let mut row = Map::new();
    row.insert("node_id".into(), json!(node.node_id));
    row.insert("title".into(), json!(node.title));
    row.insert("grain".into(), to_value(&node.grain));
    row.insert(
        "status".into(),
        to_value(&c.map_or(node.status, |c| c.status)),
    );
    row.insert("parent_id".into(), json!(node.parent_id));
    row.insert("priority".into(), to_value(&node.priority));
    row.insert("tags".into(), json!(node.tags));
    row.insert("path".into(), json!(file.path.to_string_lossy()));
    row.insert(
        "progress".into(),
        to_value(&c.and_then(|c| c.progress.as_ref())),
    );
    row.insert(
        "first_try".into(),
        to_value(&c.and_then(|c| c.first_try.as_ref())),
    );
    row.insert(
        "activity".into(),
        to_value(&c.map(|c| &c.activity).cloned().unwrap_or_default()),
    );
    row.insert("ready_tasks".into(), json!(c.map_or(0, |c| c.ready_tasks)));
    row.insert(
        "attention".into(),
        to_value(&attention.get(id).cloned().unwrap_or_default()),
    );
    row.insert("problems".into(), Value::Array(problems));
    if let Some(c) = c {
        insert_waits(&mut row, tree, c);
        if let Some(why) = c.not_done_because.as_ref().and_then(|l| l.why_not_done()) {
            row.insert("not_done_because".into(), json!(why));
        }
    }
    row.insert(
        "operator_question".into(),
        operator_question(tree, id).map_or(Value::Null, Value::String),
    );
    Some(row)
}

/// `held_by`, `open_joins`, `pr_warnings`, `ahead_of` and its wording, each only when there is
/// something.
fn insert_waits(row: &mut Map<String, Value>, tree: &Tree, c: &NodeComputed) {
    if !c.held_by.is_empty() {
        row.insert("held_by".into(), to_value(&c.held_by));
    }
    if !c.open_joins.is_empty() {
        row.insert("open_joins".into(), to_value(&c.open_joins));
    }
    if !c.pr_warnings.is_empty() {
        row.insert("pr_warnings".into(), to_value(&c.pr_warnings));
    }
    if c.ahead_of.is_empty() {
        return;
    }
    row.insert("ahead_of".into(), to_value(&c.ahead_of));
    let named: Vec<String> = c
        .ahead_of
        .iter()
        .map(|id| match tree.node(id).map(|f| f.node.grain) {
            Some(Grain::Task) => format!("task {id}"),
            _ => format!("goal {id}"),
        })
        .collect();
    let note = format!("started ahead of {}", named.join(", "));
    row.insert("ahead_note".into(), json!(note));
}

/// The question waiting on the operator: the node's own, else the first one
/// beneath it (depth first, in child order).
fn operator_question(tree: &Tree, id: &str) -> Option<String> {
    let own = tree.node(id).and_then(|f| question_of(&f.node));
    own.or_else(|| {
        tree.descendants(id)
            .into_iter()
            .find_map(|f| question_of(&f.node))
    })
}

fn question_of(node: &Node) -> Option<String> {
    match node.blocked_reason.as_ref()? {
        BlockedReason::Line(line) => Some(line.clone()),
        BlockedReason::Question(q) => Some(q.what.clone()),
    }
}

fn child_rows(
    id: &str,
    depth: usize,
    tree: &Tree,
    computed: &Computed,
    links: &Links,
    attention: &HashMap<String, Vec<Reason>>,
) -> Vec<Value> {
    tree.children(id)
        .iter()
        .map(|child| {
            let cid = child.node.node_id.as_str();
            let row = row_json(cid, tree, computed, links, attention);
            if depth > 1 {
                let nested = child_rows(cid, depth - 1, tree, computed, links, attention);
                with_children(row, nested)
            } else {
                row
            }
        })
        .collect()
}

// Each ancestor's approach nearest first, each sibling's approach or
// "not committed", and the parent's conflicts with their resolutions.
fn context(tree: &Tree, id: &str, node: &Node) -> Value {
    let approach = |n: &Node| match &n.approach {
        Some(a) => to_value(a),
        None => json!("not committed"),
    };
    let entry = |f: &NodeFile| {
        json!({
            "node_id": f.node.node_id,
            "title": f.node.title,
            "approach": approach(&f.node),
        })
    };
    let ancestors: Vec<Value> = tree.ancestors(id).into_iter().map(entry).collect();
    let siblings: Vec<Value> = tree.siblings(id).into_iter().map(entry).collect();
    let conflicts = match &node.parent_id {
        Some(parent) => to_value(&conflicts(tree, parent)),
        None => json!({ "conflicts": [], "unresolved": 0 }),
    };
    json!({ "ancestors": ancestors, "siblings": siblings, "conflicts": conflicts })
}

// The limit is shown for every node; the report only for a task.
fn gate_block(file: &NodeFile) -> Value {
    let mut block = Map::new();
    block.insert("max_production_files".into(), json!(MAX_PRODUCTION_FILES));
    if file.node.grain == Grain::Task {
        let report = gate::check(&file.node, file.body_has_open_question);
        block.insert("report".into(), to_value(&report));
    }
    Value::Object(block)
}

fn frame_run_json(run: Option<(FrameRunView, Option<Value>)>) -> Value {
    let Some((view, proposal)) = run else {
        return Value::Null;
    };
    let mut out = to_value(&view);
    if let (Some(proposal), Some(obj)) = (proposal, out.as_object_mut()) {
        obj.insert("proposal".into(), proposal);
    }
    out
}

fn insert_links(out: &mut Map<String, Value>, id: &str, links: &Links) {
    let nl = links.node(id);
    out.insert(
        "mother_jobs".into(),
        to_value(&nl.map(|n| n.jobs.as_slice()).unwrap_or_default()),
    );
    out.insert(
        "prs".into(),
        to_value(&nl.map(|n| n.prs.as_slice()).unwrap_or_default()),
    );
    out.insert(
        "plan_docs".into(),
        to_value(&nl.map(|n| n.plan_docs.as_slice()).unwrap_or_default()),
    );
}

fn to_value<T: Serialize + ?Sized>(v: &T) -> Value {
    serde_json::to_value(v).expect("the board's types serialize to JSON")
}
