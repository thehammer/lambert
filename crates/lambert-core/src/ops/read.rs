//! The read operations: `lambert.list`, `lambert.get`, `lambert.register` and
//! `lambert.conflicts`.
//!
//! Each is parse-the-arguments, read a fresh [`View`] (which also writes back
//! changed statuses, as any read does), then render with [`crate::render`].
//! Nothing here writes front matter, and pull-request state is only ever read
//! through [`LinkSources::pr`], which never reaches a network.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use super::{target, ToolError};
use crate::board::{self, Depth, Filters};
use crate::conflicts::conflicts;
use crate::engine::{Engine, EngineError, View};
use crate::render::{self, NodeJsonInput};
use crate::scan::{NodeFile, Repository};
use crate::schema::Grain;
use crate::sources::LinkSources;
use crate::validate::{self, Split};

/// How many of a node's latest tool writes `get` shows.
const HISTORY_SHOWN: usize = 20;

pub(super) fn list(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let filters = parse_filters(args)?;
    let view = engine.read_view(sources)?;
    let board = Board {
        view: &view,
        filters: &filters,
    };
    let rows = if filters.flat {
        board.flat()
    } else {
        board.nested()
    };
    Ok(render::list_json(rows, view.unregistered(), view.as_of()))
}

pub(super) fn get(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let node_id = string_arg(args, "node_id");
    let include_context = flag(args, "include_context", false);
    let include_body = flag(args, "include_body", true);
    let depth = parse_depth(args)?.unwrap_or(Depth::N(0));
    let view = engine.read_view(sources)?;
    let file = target(&view, &node_id)?;
    answer(engine, &view, file, include_context, include_body, depth)
}

pub(super) fn register(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let raw = string_arg(args, "path");
    let view = engine.read_view(sources)?;

    let path = if Path::new(&raw).is_absolute() {
        PathBuf::from(&raw)
    } else {
        engine.root().join(&raw)
    };
    if !Repository::new(engine.root().to_path_buf()).covers(&path) {
        return Err(ToolError::new(
            "not_covered",
            format!("{} is not in a folder Lambert reads", path.display()),
        ));
    }
    let bytes = fs::read(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => {
            ToolError::new("not_found", format!("no file at {}", path.display()))
        }
        _ => io_error(e),
    })?;

    let node = parse_front_matter(&bytes)?;
    let file = target(&view, &node.node_id)?;
    answer(engine, &view, file, false, true, Depth::N(0))
}

pub(super) fn conflicts_of(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let node_id = string_arg(args, "node_id");
    let view = engine.read_view(sources)?;
    let file = target(&view, &node_id)?;
    if file.node.grain == Grain::Task {
        return Err(ToolError::new(
            "not_a_goal",
            format!("{node_id} is a task; only a goal has children to collide"),
        ));
    }
    Ok(to_value(&conflicts(view.tree(), &node_id)))
}

// ---------------------------------------------------------------------------
// get and register: one node in context
// ---------------------------------------------------------------------------

/// The `lambert.get` answer for `file`.
pub(super) fn answer(
    engine: &Engine,
    view: &View,
    file: &NodeFile,
    include_context: bool,
    include_body: bool,
    depth: Depth,
) -> Result<Value, ToolError> {
    let id = file.node.node_id.as_str();
    let body = if include_body {
        read_body(&file.path).map_err(io_error)?
    } else {
        String::new()
    };
    let history = engine
        .history()
        .recent(id, HISTORY_SHOWN)
        .map_err(io_error)?;
    let run = engine.runs().latest_for(id);
    // No path down the tree is longer than the subtree is large, so a deeper
    // ask changes nothing in a tree, and a parent loop cannot run away.
    let reach = view.tree().descendants(id).len() + 1;
    let depth = match depth {
        Depth::N(n) => (n as usize).min(reach),
        Depth::All => reach,
    };

    let mut out = render::node_json(NodeJsonInput {
        id,
        tree: view.tree(),
        computed: view.computed(),
        links: view.links(),
        attention: view.attention(),
        include_context,
        include_body,
        depth,
        frame_run: run.as_ref().map(|r| (r.view(), r.proposal.clone())),
        history,
        body: &body,
    });
    if let Some(run) = run.filter(|r| !r.questions.is_empty()) {
        out["frame_run"]["questions"] = Value::Array(run.questions);
    }
    Ok(out)
}

/// What follows the closing `---` of the file's front matter.
pub(super) fn read_body(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(match validate::split(&bytes) {
        Split::Block { body_start, .. } => {
            String::from_utf8_lossy(&bytes[body_start..]).into_owned()
        }
        _ => String::new(),
    })
}

/// The node in `bytes`, or `front_matter_invalid` listing every fault.
fn parse_front_matter(bytes: &[u8]) -> Result<crate::schema::Node, ToolError> {
    let problems = |list: Vec<(String, String)>| {
        let shown: Vec<Value> = list
            .into_iter()
            .map(|(field, detail)| json!({ "field": field, "detail": detail }))
            .collect();
        ToolError::new(
            "front_matter_invalid",
            format!("the front matter has {} problem(s)", shown.len()),
        )
        .with("problems", shown)
    };
    let (fm_start, fm_end) = match validate::split(bytes) {
        Split::NoFrontMatter => {
            return Err(problems(vec![(
                String::new(),
                "the file does not start with a --- line".into(),
            )]))
        }
        Split::Unclosed => {
            return Err(problems(vec![(
                String::new(),
                "the front matter has no closing --- line".into(),
            )]))
        }
        Split::Block {
            fm_start, fm_end, ..
        } => (fm_start, fm_end),
    };
    let Ok(yaml) = std::str::from_utf8(&bytes[fm_start..fm_end]) else {
        return Err(problems(vec![(
            String::new(),
            "front matter is not valid UTF-8".into(),
        )]));
    };
    validate::parse(yaml)
        .map_err(|faults| problems(faults.into_iter().map(|p| (p.field, p.detail)).collect()))
}

// ---------------------------------------------------------------------------
// list: the board
// ---------------------------------------------------------------------------

/// One `lambert.list` answer being built: the view and what to keep.
struct Board<'a> {
    view: &'a View,
    filters: &'a Filters,
}

impl<'a> Board<'a> {
    /// Top-level nodes, each with `depth` levels of `children`.
    fn nested(&self) -> Vec<Value> {
        let nest = match self.filters.depth {
            Depth::N(n) => n as usize,
            Depth::All => usize::MAX,
        };
        self.level(self.top_level(), nest, &mut Vec::new())
    }

    /// Every matching node at any level, with `ancestors`.
    fn flat(&self) -> Vec<Value> {
        let all = self.view.tree().nodes().iter().collect();
        self.kept_in_order(all)
            .into_iter()
            .map(|file| {
                let row = self.row(file);
                render::with_ancestors(row, self.view.tree(), &file.node.node_id)
            })
            .collect()
    }

    /// The rows of `files` that pass the filters, in board order; each has
    /// `children` while `nest` levels remain.
    fn level(&self, files: Vec<&'a NodeFile>, nest: usize, trail: &mut Vec<&'a str>) -> Vec<Value> {
        let tree = self.view.tree();
        self.kept_in_order(files)
            .into_iter()
            .map(|file| {
                let id = file.node.node_id.as_str();
                let row = self.row(file);
                // A second claimant of an id leaves the children to the first;
                // a parent loop stops where it closes.
                let owns_children = tree.node(id).is_some_and(|first| first.path == file.path);
                if nest == 0 || !owns_children || trail.contains(&id) {
                    return row;
                }
                trail.push(id);
                let children = self.level(tree.children(id), nest - 1, trail);
                trail.pop();
                render::with_children(row, children)
            })
            .collect()
    }

    /// Roots, plus every node whose parent is not in the tree, so that no
    /// node file is hidden from the board. A parent loop that no root reaches
    /// is entered at its first file.
    fn top_level(&self) -> Vec<&NodeFile> {
        let tree = self.view.tree();
        let mut top: Vec<&NodeFile> = tree
            .nodes()
            .iter()
            .filter(|f| {
                f.location == crate::scan::Location::Root
                    || f.node
                        .parent_id
                        .as_deref()
                        .is_none_or(|p| tree.node(p).is_none())
            })
            .collect();
        let mut reached: HashSet<&str> = HashSet::new();
        for file in &top {
            reached.insert(file.node.node_id.as_str());
            reached.extend(
                tree.descendants(&file.node.node_id)
                    .iter()
                    .map(|d| d.node.node_id.as_str()),
            );
        }
        for file in tree.nodes() {
            let id = file.node.node_id.as_str();
            if reached.insert(id) {
                reached.extend(tree.descendants(id).iter().map(|d| d.node.node_id.as_str()));
                top.push(file);
            }
        }
        top
    }

    /// `files` that pass every filter, ordered by [`board::order`]. Files that
    /// share an id stay together, in input order.
    fn kept_in_order(&self, files: Vec<&'a NodeFile>) -> Vec<&'a NodeFile> {
        let mut by_id: HashMap<&str, Vec<&NodeFile>> = HashMap::new();
        let mut ids: Vec<String> = Vec::new();
        for file in files.into_iter().filter(|f| self.keeps(f)) {
            let id = file.node.node_id.as_str();
            let group = by_id.entry(id).or_default();
            if group.is_empty() {
                ids.push(id.to_string());
            }
            group.push(file);
        }
        board::order(
            &mut ids,
            self.view.tree(),
            self.view.computed(),
            self.view.attention(),
        );
        ids.iter()
            .flat_map(|id| by_id.remove(id.as_str()).unwrap_or_default())
            .collect()
    }

    fn keeps(&self, file: &NodeFile) -> bool {
        let id = file.node.node_id.as_str();
        let Some(computed) = self.view.computed().node(id) else {
            return false;
        };
        let attention = self.view.attention().get(id).map_or(&[][..], Vec::as_slice);
        board::matches(self.filters, &file.node, computed, attention)
    }

    /// The row of `file`. The row builder looks a node up by id, so a second
    /// file claiming an id gets its own fields put over the first's row.
    fn row(&self, file: &NodeFile) -> Value {
        let tree = self.view.tree();
        let id = file.node.node_id.as_str();
        let mut row = render::row_json(
            id,
            tree,
            self.view.computed(),
            self.view.links(),
            self.view.attention(),
        );
        if tree.node(id).is_some_and(|first| first.path != file.path) {
            let node = &file.node;
            row["title"] = json!(node.title);
            row["grain"] = to_value(&node.grain);
            row["parent_id"] = json!(node.parent_id);
            row["priority"] = to_value(&node.priority);
            row["tags"] = json!(node.tags);
            row["path"] = json!(file.path.to_string_lossy());
        }
        row
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

fn parse_filters(args: &Value) -> Result<Filters, ToolError> {
    Ok(Filters {
        status: one_or_many(args, "status")?,
        grain: one_or_many::<Grain>(args, "grain")?.into_iter().next(),
        tag: args.get("tag").and_then(Value::as_str).map(str::to_string),
        priority: one_or_many(args, "priority")?,
        blocked_on_operator: args.get("blocked_on_operator").and_then(Value::as_bool),
        include_closed: flag(args, "include_closed", false),
        depth: parse_depth(args)?.unwrap_or(Depth::N(0)),
        flat: flag(args, "flat", false),
    })
}

/// `key` as one value or a list of them, each a name of `T`.
fn one_or_many<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Vec<T>, ToolError> {
    let one = |v: &Value| {
        serde_json::from_value(v.clone()).map_err(|_| {
            ToolError::new(
                "invalid_args",
                format!("argument `{key}` has an unknown value {v}"),
            )
            .with("key", key)
        })
    };
    match args.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(one).collect(),
        Some(value) => Ok(vec![one(value)?]),
    }
}

/// `depth`: a count or `"all"`; `None` when absent.
fn parse_depth(args: &Value) -> Result<Option<Depth>, ToolError> {
    match args.get("depth") {
        None => Ok(None),
        Some(Value::String(s)) if s == "all" => Ok(Some(Depth::All)),
        Some(Value::Number(n)) => Ok(Some(Depth::N(
            n.as_u64()
                .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
        ))),
        Some(other) => Err(ToolError::new(
            "invalid_args",
            format!("argument `depth` must be a count or \"all\", not {other}"),
        )
        .with("key", "depth")),
    }
}

fn flag(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// A required string argument; the descriptor check has made sure it is there.
fn string_arg(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn io_error(e: io::Error) -> ToolError {
    EngineError::from(e).into()
}

fn to_value<T: Serialize + ?Sized>(v: &T) -> Value {
    serde_json::to_value(v).expect("the board's types serialize to JSON")
}
