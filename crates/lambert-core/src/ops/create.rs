//! `lambert.node_create`: a child node under a parent, or a root node from a
//! PRD file that has no front matter yet.
//!
//! [`node_create`] parses the arguments (and, for a root, reads the file),
//! then runs [`plan_create`] through [`Engine::write`]. The planner is pure
//! over the view and the request: it names every refusal in the order the
//! PRD lists them and builds the changeset, so a refusal writes nothing.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{json, Value};

use super::joins::check_extra_task;
use super::read::answer;
use super::{refused_after, target, OpContext, ToolError};
use crate::approach::{self, ApproachArg, ReadOptions};
use crate::board::Depth;
use crate::clock::today_central;
use crate::editor::{FrontMatterText, YamlOut};
use crate::engine::{Engine, View};
use crate::gate;
use crate::history::HistoryEntry;
use crate::scan::{has_open_question, Location, NodeFile, Repository};
use crate::schema::{BlockedReason, FramerMode, Grain, Node, Priority, Status};
use crate::sources::{JobState, LinkSources};
use crate::status::compute;
use crate::tree::Tree;
use crate::validate::{self, split, Split};
use crate::write::{sha256_hex, Changeset, FileOp};

/// The folders a root's PRD file may live in, relative to the lambert root.
const ROOT_DIRS: [&str; 2] = ["docs/prds", ".claude/prds"];

/// Arguments only the child form takes.
const CHILD_KEYS: [&str; 7] = [
    "parent_id",
    "node_id",
    "grain",
    "body",
    "approach",
    "done_when",
    "for_join",
];
/// Arguments only the root form takes.
const ROOT_KEYS: [&str; 4] = ["path", "status", "priority", "tags"];

pub(super) fn node_create(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let request = Request::parse(engine, args)?;

    // What the planner decided, kept for the answer.
    let mut planned: Option<(String, Status)> = None;
    let view = engine.write(sources, |view| {
        let plan = plan_create(engine.root(), view, &request, ctx.now, ctx.by)?;
        planned = Some((plan.node_id, plan.status));
        Ok::<_, ToolError>((plan.changeset, plan.history))
    })?;
    let (node_id, wrote) = planned.expect("a write that returns Ok was planned");

    let file = target(&view, &node_id)?;
    let mut out = answer(engine, &view, file, false, true, Depth::N(0))?;
    out["changed"] = json!(true);
    let now_status = view
        .computed()
        .node(&node_id)
        .map_or(file.node.status, |c| c.status);
    if now_status != wrote {
        out["status_changed"] = json!({ "from": tag(&wrote), "to": tag(&now_status) });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// The request
// ---------------------------------------------------------------------------

enum Request {
    Child(Box<Child>),
    Root(Root),
}

struct Child {
    parent_id: String,
    node_id: String,
    title: String,
    grain: Grain,
    body: Option<String>,
    approach: Option<ApproachArg>,
    done_when: Option<String>,
    after: Vec<String>,
    for_join: Option<String>,
    shared: Shared,
}

struct Root {
    path: PathBuf,
    /// The file's bytes as read before the view; the prepend is checked
    /// against their hash.
    bytes: Vec<u8>,
    title: Option<String>,
    status: Status,
    priority: Option<Priority>,
    tags: Vec<String>,
    shared: Shared,
}

/// Fields both forms take (`title` is each form's own).
struct Shared {
    framer_mode: Option<FramerMode>,
    blocked_on: Vec<String>,
    blocked_reason: Option<String>,
}

impl Request {
    /// The request in `args`, or the first `invalid_args`, `not_covered` or
    /// `not_found` it earns. Reads the file of a root.
    fn parse(engine: &Engine, args: &Value) -> Result<Request, ToolError> {
        let has = |key: &str| args.get(key).is_some();
        let shared = Shared {
            framer_mode: enum_arg(args, "framer_mode")?,
            blocked_on: strings(args.get("blocked_on")),
            blocked_reason: text(args, "blocked_reason"),
        };
        if has("path") {
            if let Some(key) = CHILD_KEYS.iter().find(|k| has(k)) {
                return Err(invalid(format!(
                    "`{key}` is for a child — to register a new root node, use `lambert.register {{ path }}` instead of `node_create`"
                )));
            }
            return Root::parse(engine, args, shared).map(Request::Root);
        }
        if let Some(key) = ROOT_KEYS.iter().find(|k| has(k)) {
            return Err(invalid(format!(
                "`{key}` is for a root; a child's status is computed"
            )));
        }
        Child::parse(args, shared).map(|c| Request::Child(Box::new(c)))
    }
}

impl Child {
    fn parse(args: &Value, shared: Shared) -> Result<Child, ToolError> {
        let Some(grain) = enum_arg(args, "grain")? else {
            return Err(invalid("a child needs a `grain`: goal or task"));
        };
        let node_id = required(args, "node_id", "a child needs a `node_id`")?;
        if !validate::is_child_id(&node_id) {
            return Err(invalid(format!(
                "`{node_id}` is not a child id: two or more dot-separated kebab-case segments"
            )));
        }
        let mut after: Vec<String> = Vec::new();
        for id in strings(args.get("after")) {
            if !after.contains(&id) {
                after.push(id);
            }
        }
        Ok(Child {
            parent_id: required(args, "parent_id", "a child needs a `parent_id`")?,
            node_id,
            title: one_line(args, "title", "a child needs a one-line `title`")?,
            grain,
            body: text(args, "body"),
            approach: args.get("approach").map(parse_approach).transpose()?,
            done_when: text(args, "done_when"),
            after,
            for_join: args
                .get("for_join")
                .map(|_| one_line(args, "for_join", "`for_join` must be a join's key"))
                .transpose()?,
            shared,
        })
    }
}

impl Root {
    fn parse(engine: &Engine, args: &Value, shared: Shared) -> Result<Root, ToolError> {
        let raw = required(args, "path", "`path` is empty")?;
        let title = args
            .get("title")
            .map(|_| one_line(args, "title", "`title` must be one line"))
            .transpose()?;
        let status = enum_arg(args, "status")?.unwrap_or(Status::Framing);
        let priority = enum_arg(args, "priority")?;
        let path = if Path::new(&raw).is_absolute() {
            PathBuf::from(&raw)
        } else {
            engine.root().join(&raw)
        };
        if !is_root_file(engine.root(), &path) {
            return Err(ToolError::new(
                "not_covered",
                format!(
                    "{} is not in docs/prds or .claude/prds under the lambert root (PRD/goal files only — .claude/plans is for implementation plans, not registerable nodes)",
                    path.display()
                ),
            ));
        }
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                ToolError::new("not_found", format!("no file at {}", path.display()))
            }
            _ => ToolError::new("io_error", e.to_string()),
        })?;
        match split(&bytes) {
            Split::NoFrontMatter => {}
            Split::Block { .. } => {
                return Err(invalid(format!(
                    "{} is already a node; use lambert.node_update",
                    path.display()
                )))
            }
            Split::Unclosed => {
                return Err(invalid(format!(
                    "{} opens a front-matter block it never closes; fix it by hand first",
                    path.display()
                )))
            }
        }
        Ok(Root {
            title,
            status,
            priority,
            tags: strings(args.get("tags")),
            path,
            bytes,
            shared,
        })
    }
}

/// The caller's approach. `constraints_read` may be left out; `committed_at`
/// is now unless given.
fn parse_approach(value: &Value) -> Result<ApproachArg, ToolError> {
    let options = ReadOptions {
        committed_at: true,
        ..ReadOptions::default()
    };
    approach::read(value, options)
        .map_err(|e| invalid(format!("approach.{} {}", e.field, e.detail)))
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// What a create will do.
struct Plan {
    node_id: String,
    /// The status the file is written with.
    status: Status,
    changeset: Changeset,
    history: Vec<HistoryEntry>,
}

/// Every refusal, in the PRD's order, then the changeset that creates the
/// node. Writes nothing itself.
fn plan_create(
    root: &Path,
    view: &View,
    request: &Request,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Plan, ToolError> {
    match request {
        Request::Child(child) => plan_child(root, view, child, now, by),
        Request::Root(r) => plan_root(view, r, now, by),
    }
}

fn plan_child(
    root: &Path,
    view: &View,
    c: &Child,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Plan, ToolError> {
    let tree = view.tree();
    let parent = match target(view, &c.parent_id) {
        Ok(parent) => parent,
        Err(e) if e.code == "not_found" => {
            return Err(ToolError {
                code: "parent_not_found",
                ..e
            })
        }
        Err(e) => return Err(e),
    };
    if parent.node.grain == Grain::Task {
        return Err(ToolError::new(
            "parent_is_task",
            format!(
                "{} is a task and cannot have children; reframe it instead",
                c.parent_id
            ),
        ));
    }
    let live = view.links().node(&c.parent_id).and_then(|l| {
        l.jobs.iter().find(|j| {
            matches!(
                j.state,
                JobState::Queued | JobState::Ready | JobState::Running | JobState::Awaiting
            )
        })
    });
    if let Some(job) = live {
        return Err(ToolError::new(
            "parent_has_live_job",
            format!("{} has a live job, {}", c.parent_id, job.id),
        )
        .with("job_id", job.id.as_str()));
    }
    let root_id = tree.root_of(&c.parent_id).map_or_else(
        || {
            c.parent_id
                .split('.')
                .next()
                .unwrap_or_default()
                .to_string()
        },
        |r| r.node.node_id.clone(),
    );
    if !c.node_id.starts_with(&format!("{root_id}.")) {
        return Err(ToolError::new(
            "id_not_in_tree",
            format!("{} must start with `{root_id}.`", c.node_id),
        ));
    }
    refuse_if_claimed(view, &c.node_id)?;
    for id in &c.after {
        if !tree.may_wait_for(&c.node_id, &c.parent_id, id) {
            return Err(refused_after(id));
        }
    }
    if c.for_join.is_some() {
        check_extra_task(tree, &root_id, &c.node_id, c.grain)?;
    }

    let today = today_central(now);
    let body = match &c.body {
        Some(b) => format!("# {}\n\n{}\n", c.title, b.trim_end_matches('\n')),
        None => format!("# {}\n", c.title),
    };
    let mut node = Node {
        parent_id: Some(c.parent_id.clone()),
        after: c.after.clone(),
        blocked_on: c.shared.blocked_on.clone(),
        blocked_reason: c.shared.blocked_reason.clone().map(BlockedReason::Line),
        approach: c.approach.clone().map(|mut a| {
            let read = a
                .constraints_read
                .take()
                .unwrap_or_else(|| committed_neighbours(tree, &c.parent_id));
            let committed_at = a.committed_at.unwrap_or_else(|| approach::stamp_now(now));
            a.into_approach(read, committed_at)
        }),
        done_when: c.done_when.clone(),
        for_join: c.for_join.clone(),
        framer_mode: c.shared.framer_mode,
        ..blank_node(
            c.node_id.clone(),
            c.title.clone(),
            c.grain,
            Status::Framing,
            today,
        )
    };

    let report = gate::check(&node, has_open_question(&body));
    if node.grain == Grain::Task && !report.passes {
        return Err(not_trivial(&report.refusal()));
    }
    let path = Repository::new(root.to_path_buf()).child_path(&root_id, &c.node_id);
    if node.grain == Grain::Task {
        node.status = task_status(view, &node, &path, &root_id, &body);
    }
    let yaml = render_node(&node)?;
    let mut bytes = format!("---\n{yaml}---\n").into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    Ok(Plan {
        node_id: c.node_id.clone(),
        status: node.status,
        changeset: Changeset {
            ops: vec![FileOp::Create { path, bytes }],
        },
        history: vec![HistoryEntry::new(
            now,
            c.node_id.as_str(),
            by,
            format!("created {} under {}", tag(&c.grain), c.parent_id),
        )],
    })
}

fn plan_root(view: &View, r: &Root, now: DateTime<Utc>, by: &str) -> Result<Plan, ToolError> {
    let stem = r.path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if !validate::is_root_id(stem) {
        return Err(invalid(format!(
            "the file stem `{stem}` is not a root id: one kebab-case segment"
        )));
    }
    refuse_if_claimed(view, stem)?;
    let title = r
        .title
        .clone()
        .or_else(|| heading_title(&r.bytes))
        .ok_or_else(|| {
            invalid("no `title` given and the file has no `# ` heading to take it from")
        })?;

    let today = today_central(now);
    let node = Node {
        blocked_on: r.shared.blocked_on.clone(),
        blocked_reason: r.shared.blocked_reason.clone().map(BlockedReason::Line),
        framer_mode: r.shared.framer_mode,
        priority: r.priority,
        tags: r.tags.clone(),
        ..blank_node(stem.to_string(), title, Grain::Goal, r.status, today)
    };
    Ok(Plan {
        node_id: node.node_id.clone(),
        status: node.status,
        changeset: Changeset {
            ops: vec![FileOp::Prepend {
                path: r.path.clone(),
                read_sha256: sha256_hex(&r.bytes),
                block: render_node(&node)?,
            }],
        },
        history: vec![HistoryEntry::new(
            now,
            stem,
            by,
            "created root: front matter added to the PRD file",
        )],
    })
}

/// Every sibling of a child of `parent_id`, then the parent and its
/// ancestors nearest first, that has a committed approach. Each once.
fn committed_neighbours(tree: &Tree, parent_id: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let kin = tree
        .children(parent_id)
        .into_iter()
        .chain(tree.node(parent_id))
        .chain(tree.ancestors(parent_id));
    for file in kin {
        let id = &file.node.node_id;
        if file.node.approach.is_some() && !found.contains(id) {
            found.push(id.clone());
        }
    }
    found
}

/// A node with only its identity and dates set; every other field empty.
fn blank_node(
    node_id: String,
    title: String,
    grain: Grain,
    status: Status,
    today: NaiveDate,
) -> Node {
    Node {
        node_id,
        title,
        grain,
        status,
        parent_id: None,
        after: Vec::new(),
        blocked_on: Vec::new(),
        blocked_reason: None,
        approach: None,
        done_when: None,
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
    }
}

/// What the status computation gives the file of `node` once it is in the tree.
fn task_status(view: &View, node: &Node, path: &Path, root_id: &str, body: &str) -> Status {
    let mut snapshot = view.snapshot().clone();
    snapshot.files.push(NodeFile {
        path: path.to_path_buf(),
        node: node.clone(),
        sha256: String::new(),
        location: Location::Child {
            folder_root_id: root_id.to_string(),
        },
        body_has_open_question: has_open_question(body),
        body: body.into(),
    });
    let tree = Tree::build(&snapshot);
    compute(&tree, view.links(), &HashMap::new())
        .node(&node.node_id)
        .map_or(Status::Ready, |c| c.on_file)
}

// ---------------------------------------------------------------------------
// Rendering the file
// ---------------------------------------------------------------------------

/// The front matter of `node`, checked to read back as a valid node.
fn render_node(node: &Node) -> Result<String, ToolError> {
    let mut fm = FrontMatterText::new("");
    let mut set = |key: &str, value: YamlOut| fm.set(key, &value);
    set("node_id", YamlOut::str(&node.node_id));
    set("title", YamlOut::str(&node.title));
    set("grain", YamlOut::str(tag(&node.grain)));
    set("status", YamlOut::str(tag(&node.status)));
    set(
        "parent_id",
        node.parent_id.as_ref().map_or(YamlOut::Null, YamlOut::str),
    );
    if !node.after.is_empty() {
        set("after", YamlOut::strs(&node.after));
    }
    if !node.blocked_on.is_empty() {
        set("blocked_on", YamlOut::strs(&node.blocked_on));
    }
    if let Some(BlockedReason::Line(reason)) = &node.blocked_reason {
        set("blocked_reason", YamlOut::str(reason));
    }
    if let Some(a) = &node.approach {
        set("approach", approach::to_yaml(a));
    }
    if let Some(done_when) = &node.done_when {
        set("done_when", YamlOut::str(done_when));
    }
    if let Some(join) = &node.for_join {
        set("for_join", YamlOut::str(join));
    }
    if let Some(mode) = node.framer_mode {
        set("framer_mode", YamlOut::str(tag(&mode)));
    }
    if let Some(priority) = node.priority {
        set("priority", YamlOut::str(tag(&priority)));
    }
    if !node.tags.is_empty() {
        set("tags", YamlOut::strs(&node.tags));
    }
    set("created", YamlOut::Date(node.created));
    set("updated", YamlOut::Date(node.updated));
    let yaml = fm.render();

    validate::parse(&yaml).map_err(|faults| {
        let shown: Vec<Value> = faults
            .iter()
            .map(|p| json!({ "field": p.field, "detail": p.detail }))
            .collect();
        let first = faults
            .first()
            .map_or(String::new(), |p| format!(": {} {}", p.field, p.detail));
        ToolError::new(
            "invalid_args",
            format!(
                "the node would have {} front-matter problem(s){first}",
                shown.len()
            ),
        )
        .with("problems", shown)
    })?;
    Ok(yaml)
}

/// The first `# ` heading of the file, without a leading `PRD:`.
fn heading_title(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .map(|h| h.trim().strip_prefix("PRD:").unwrap_or(h.trim()).trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new("invalid_args", detail)
}

/// `duplicate_node_id` when a node already has `id` (or the id is claimed
/// twice already).
fn refuse_if_claimed(view: &View, id: &str) -> Result<(), ToolError> {
    match target(view, id) {
        Ok(claimant) => {
            let shown = claimant.path.display().to_string();
            Err(ToolError::new(
                "duplicate_node_id",
                format!("{id} is already claimed by {shown}"),
            )
            .with("paths", vec![shown]))
        }
        Err(e) if e.code == "duplicate_node_id" => Err(e),
        Err(_) => Ok(()),
    }
}

/// A gate refusal as a tool error: its detail and every failed test.
fn not_trivial(refusal: &Value) -> ToolError {
    let detail = refusal["detail"]
        .as_str()
        .unwrap_or("fails the trivial gate");
    ToolError::new("not_trivial", detail).with("failed", refusal["failed"].clone())
}

/// A value as the string its file spells it (`in-progress`, `stop_and_ask`).
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

fn text(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// A non-empty string argument.
fn required(args: &Value, key: &str, missing: &str) -> Result<String, ToolError> {
    text(args, key)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid(missing))
}

/// A non-empty single-line string argument.
fn one_line(args: &Value, key: &str, message: &str) -> Result<String, ToolError> {
    required(args, key, message).and_then(|s| {
        if s.contains('\n') {
            Err(invalid(message))
        } else {
            Ok(s.trim().to_string())
        }
    })
}

/// An enum argument spelled as its file spells it; `None` when absent.
fn enum_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    key: &str,
) -> Result<Option<T>, ToolError> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|_| invalid(format!("`{key}` has a value Lambert does not know: {v}"))),
    }
}

/// Whether `path` is a `.md` file directly in a root folder of `root`.
fn is_root_file(root: &Path, path: &Path) -> bool {
    let in_root_dir = path
        .strip_prefix(root)
        .ok()
        .and_then(Path::parent)
        .is_some_and(|dir| ROOT_DIRS.iter().any(|d| dir == Path::new(d)));
    in_root_dir && Repository::new(root.to_path_buf()).covers(path)
}
