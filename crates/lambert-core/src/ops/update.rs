//! `lambert.node_update`: change fields of one node.
//!
//! [`plan_update`] is the pure planner: it reads the [`View`] and the
//! arguments and returns the edits (front-matter keys only, against the
//! scanned SHA-256) with one history entry per change. [`node_update`] runs it
//! through [`Engine::write`]. A status given here is a **declaration**, not a
//! computed value (see [`Plan::status`]).
//!
//! `requirements_revised` is the one operation here that is not a field edit:
//! it records an epoch in the event log and mirrors it on the root.

use std::fs;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::{target, OpContext, ToolError};
use crate::clock::rfc3339_central;
use crate::editor::{FrontMatterText, YamlOut};
use crate::engine::{set_updated_today, Engine, EngineError, View};
use crate::events::schema::EventType;
use crate::events::store::EventStoreError;
use crate::gate;
use crate::history::HistoryEntry;
use crate::render::{self, NodeJsonInput};
use crate::scan::NodeFile;
use crate::schema::{
    Approach, BlockedReason, FramerMode, Grain, Interfaces, Node, Priority, Stamp, Status,
};
use crate::sources::{JobState, LinkSources};
use crate::validate::{is_kebab, is_node_id, split, Split};
use crate::write::{Changeset, FileOp, KeyEdit};

/// The fields an update may change, besides `node_id`, `reason` and `force`.
const FIELDS: [&str; 12] = [
    "title",
    "grain",
    "status",
    "after",
    "blocked_on",
    "blocked_reason",
    "approach",
    "done_when",
    "framer_mode",
    "superseded_by",
    "priority",
    "tags",
];

/// Fields that exist but are not changed here, with where to go instead.
const REFUSED: [(&str, &str); 6] = [
    ("parent_id", "a node never moves"),
    ("mother_jobs", "links go through lambert.node_link"),
    ("prs", "links go through lambert.node_link"),
    ("plan_docs", "links go through lambert.node_link"),
    ("conflicts_with", "conflicts go through lambert.resolve"),
    ("resolution", "conflicts go through lambert.resolve"),
];

/// How many of the node's latest tool writes the answer shows.
const HISTORY_SHOWN: usize = 20;

const FRAMER_MODES: [(&str, FramerMode); 2] = [
    ("stop_and_ask", FramerMode::StopAndAsk),
    ("pick_and_record", FramerMode::PickAndRecord),
];

const PRIORITIES: [(&str, Priority); 4] = [
    ("high", Priority::High),
    ("medium", Priority::Medium),
    ("low", Priority::Low),
    ("someday", Priority::Someday),
];

const GRAINS: [(&str, Grain); 2] = [("goal", Grain::Goal), ("task", Grain::Task)];

const STATUSES: [(&str, Status); 6] = [
    ("framing", Status::Framing),
    ("ready", Status::Ready),
    ("blocked", Status::Blocked),
    ("in-progress", Status::InProgress),
    ("done", Status::Done),
    ("abandoned", Status::Abandoned),
];

type Planned = (Changeset, Vec<HistoryEntry>);

pub(super) fn node_update(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    if args.get("requirements_revised").is_some() {
        return requirements_revised(engine, sources, args, ctx);
    }
    let id = node_id(args);
    let mut before = None;
    let mut changed = false;
    let view = engine.write::<ToolError, _>(sources, |view| {
        before = computed_status(view, &id);
        let planned = plan_update(view, args, ctx.now, ctx.by)?;
        changed = !planned.0.ops.is_empty();
        Ok(planned)
    })?;
    answer(engine, &view, &id, changed, before)
}

/// The edits and history entries that carry out `args` on the node it names,
/// or the reason they cannot. Reads `view` only; an update that changes
/// nothing is an empty changeset.
pub(super) fn plan_update(
    view: &View,
    args: &Value,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Planned, ToolError> {
    let args = args
        .as_object()
        .expect("arguments were checked as an object");
    check_keys(args)?;
    let file = target(view, str_of(args, "node_id"))?;
    let mut plan = Plan::new(view, file, args);

    // Order matters: the block settles before the status that may rely on it,
    // and the gate sees the node as the other fields leave it.
    plan.title()?;
    plan.after()?;
    plan.done_when()?;
    plan.framer_mode()?;
    plan.priority()?;
    plan.tags()?;
    plan.approach(now)?;
    plan.block()?;
    plan.grain()?;
    plan.status()?;
    plan.superseded_by()?;

    Ok(plan.finish(now, by))
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

struct Plan<'a> {
    view: &'a View,
    file: &'a NodeFile,
    args: &'a Map<String, Value>,
    /// The node as the edits so far leave it.
    node: Node,
    edits: Vec<KeyEdit>,
    /// One history line per change.
    lines: Vec<String>,
    reason: Option<String>,
    force: bool,
    /// The history line of a status that `force` put over a live job.
    forced_line: Option<usize>,
}

impl<'a> Plan<'a> {
    fn new(view: &'a View, file: &'a NodeFile, args: &'a Map<String, Value>) -> Self {
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        Plan {
            view,
            file,
            args,
            node: file.node.clone(),
            edits: Vec::new(),
            lines: Vec::new(),
            reason,
            force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
            forced_line: None,
        }
    }

    fn id(&self) -> &str {
        &self.file.node.node_id
    }

    fn is_root(&self) -> bool {
        self.node.parent_id.is_none()
    }

    fn set(&mut self, key: &str, value: YamlOut, line: String) {
        self.edits.push(KeyEdit::Set(key.to_string(), value));
        self.lines.push(line);
    }

    fn remove(&mut self, key: &str, line: String) {
        self.edits.push(KeyEdit::Remove(key.to_string()));
        self.lines.push(line);
    }

    fn live_jobs(&self) -> Vec<String> {
        let jobs = self.view.links().node(self.id()).map(|l| l.jobs.as_slice());
        jobs.unwrap_or_default()
            .iter()
            .filter(|j| {
                matches!(
                    j.state,
                    JobState::Queued | JobState::Ready | JobState::Running | JobState::Awaiting
                )
            })
            .map(|j| j.id.clone())
            .collect()
    }

    // -- plain fields -------------------------------------------------------

    fn title(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("title") else {
            return Ok(());
        };
        let title = one_line(v, "title")?;
        if title != self.node.title {
            let line = format!("title: {} → {title}", self.node.title);
            self.set("title", YamlOut::str(&title), line);
            self.node.title = title;
        }
        Ok(())
    }

    fn after(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("after") else {
            return Ok(());
        };
        let mut after = Vec::new();
        for id in string_list(v, "after")? {
            if !is_node_id(&id) || id == self.id() {
                return invalid("after", format!("\"{id}\" is not the id of another node"));
            }
            if !after.contains(&id) {
                after.push(id);
            }
        }
        if after != self.node.after {
            let line = format!("after: {} → {}", show(&self.node.after), show(&after));
            self.set("after", YamlOut::strs(after.clone()), line);
            self.node.after = after;
        }
        Ok(())
    }

    fn done_when(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("done_when") else {
            return Ok(());
        };
        let done_when = one_line(v, "done_when")?;
        if self.node.done_when.as_deref() != Some(done_when.as_str()) {
            let line = format!("done_when: {done_when}");
            self.set("done_when", YamlOut::str(&done_when), line);
            self.node.done_when = Some(done_when);
        }
        Ok(())
    }

    fn framer_mode(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("framer_mode") else {
            return Ok(());
        };
        let (mode, name) = parse_enum(
            v,
            "framer_mode",
            &FRAMER_MODES,
            "must be \"stop_and_ask\" or \"pick_and_record\"",
        )?;
        if self.node.framer_mode != Some(mode) {
            self.set(
                "framer_mode",
                YamlOut::str(name),
                format!("framer_mode: {name}"),
            );
            self.node.framer_mode = Some(mode);
        }
        Ok(())
    }

    fn priority(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("priority") else {
            return Ok(());
        };
        self.roots_only("priority")?;
        let (priority, name) = parse_enum(
            v,
            "priority",
            &PRIORITIES,
            "must be \"high\", \"medium\", \"low\" or \"someday\"",
        )?;
        if self.node.priority != Some(priority) {
            self.set("priority", YamlOut::str(name), format!("priority: {name}"));
            self.node.priority = Some(priority);
        }
        Ok(())
    }

    fn tags(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("tags") else {
            return Ok(());
        };
        self.roots_only("tags")?;
        let mut tags = Vec::new();
        for tag in string_list(v, "tags")? {
            if !is_kebab(&tag) {
                return invalid("tags", format!("\"{tag}\" is not kebab-case"));
            }
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        if tags != self.node.tags {
            let line = format!("tags: {} → {}", show(&self.node.tags), show(&tags));
            self.set("tags", YamlOut::strs(tags.clone()), line);
            self.node.tags = tags;
        }
        Ok(())
    }

    fn roots_only(&self, field: &str) -> Result<(), ToolError> {
        if self.is_root() {
            Ok(())
        } else {
            invalid(field, "is set on roots only")
        }
    }

    // -- approach -----------------------------------------------------------

    /// Replaces the whole block. A commitment siblings may have read does not
    /// change quietly: it needs a reason, never while a job runs on it, and it
    /// is committed again now (bet B9).
    fn approach(&mut self, now: DateTime<Utc>) -> Result<(), ToolError> {
        let Some(v) = self.args.get("approach") else {
            return Ok(());
        };
        let new = parse_approach(v, now, self.node.approach.as_ref())?;
        let same = self
            .node
            .approach
            .as_ref()
            .is_some_and(|old| same_content(old, &new));
        if same {
            return Ok(());
        }
        if self.node.grain == Grain::Task {
            let live = self.live_jobs();
            if !live.is_empty() {
                return Err(ToolError::new(
                    "job_active",
                    format!(
                        "{} has a live job ({}); its approach cannot change under it",
                        self.id(),
                        live.join(", ")
                    ),
                )
                .with("job_ids", live));
            }
        }
        let first = self.node.approach.is_none();
        if !first && self.reason.is_none() {
            return Err(ToolError::new(
                "reason_required",
                format!(
                    "{} has a committed approach; pass `reason` to change it",
                    self.id()
                ),
            ));
        }
        let line = format!(
            "approach {} (committed_at {})",
            if first { "committed" } else { "changed" },
            rfc3339_central(now)
        );
        self.set("approach", approach_out(&new), line);
        self.node.approach = Some(new);
        Ok(())
    }

    // -- blocked_on, blocked_reason -----------------------------------------

    /// `blocked_on` and `blocked_reason` go together: a reason exists exactly
    /// while the node waits on the operator or a question. Clearing the block
    /// removes the reason.
    fn block(&mut self) -> Result<(), ToolError> {
        let on = self.args.get("blocked_on");
        let reason = self.args.get("blocked_reason");
        if on.is_none() && reason.is_none() {
            return Ok(());
        }
        if let Some(v) = on {
            self.blocked_on(v)?;
        }
        let cleared = matches!(reason, Some(Value::Null));
        let given = match reason {
            Some(Value::Null) | None => None,
            Some(v) => Some(one_line(v, "blocked_reason")?),
        };
        if waits_on_a_person(&self.node.blocked_on) {
            self.require_reason(cleared, given)
        } else {
            self.drop_reason(given)
        }
    }

    fn blocked_on(&mut self, v: &Value) -> Result<(), ToolError> {
        let list = blocked_on_list(v)?;
        if list != self.node.blocked_on {
            let line = format!(
                "blocked_on: {} → {}",
                show(&self.node.blocked_on),
                show(&list)
            );
            self.set("blocked_on", YamlOut::strs(list.clone()), line);
            self.node.blocked_on = list;
        }
        Ok(())
    }

    /// The node waits on a person, so it needs a reason: the one `given`, or
    /// the one it already has unless the call `cleared` it.
    fn require_reason(&mut self, cleared: bool, given: Option<String>) -> Result<(), ToolError> {
        if cleared || (given.is_none() && self.node.blocked_reason.is_none()) {
            return invalid(
                "blocked_reason",
                "is required while blocked_on has \"operator\" or a \"question:\" entry",
            );
        }
        if let Some(line) = given {
            let new = BlockedReason::Line(line.clone());
            if self.node.blocked_reason.as_ref() != Some(&new) {
                self.set(
                    "blocked_reason",
                    YamlOut::str(&line),
                    format!("blocked_reason: {line}"),
                );
                self.node.blocked_reason = Some(new);
            }
        }
        Ok(())
    }

    /// The node waits on no person: a reason is refused, and a stale one goes.
    fn drop_reason(&mut self, given: Option<String>) -> Result<(), ToolError> {
        if given.is_some() {
            return invalid(
                "blocked_reason",
                "needs blocked_on to have \"operator\" or a \"question:\" entry",
            );
        }
        if self.node.blocked_reason.take().is_some() {
            self.remove(
                "blocked_reason",
                "blocked_reason removed (the block is cleared)".to_string(),
            );
        }
        Ok(())
    }

    // -- grain --------------------------------------------------------------

    fn grain(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("grain") else {
            return Ok(());
        };
        let (grain, name) = parse_enum(v, "grain", &GRAINS, "must be \"goal\" or \"task\"")?;
        if grain == self.node.grain {
            return Ok(());
        }
        if grain == Grain::Task {
            if self.view.tree().is_framed(self.id()) {
                return Err(ToolError::new(
                    "task_has_children",
                    format!("{} has children; a task cannot", self.id()),
                ));
            }
            let mut as_task = self.node.clone();
            as_task.grain = Grain::Task;
            let report = gate::check(&as_task, self.file.body_has_open_question);
            if !report.passes {
                return Err(not_trivial(&report.refusal()));
            }
        }
        let line = format!("grain: {} → {name}", grain_name(self.node.grain));
        self.set("grain", YamlOut::str(name), line);
        self.node.grain = grain;
        Ok(())
    }

    // -- status -------------------------------------------------------------

    /// A status given here is a declaration. Statuses are computed: a task
    /// follows its jobs and a goal with children follows its children. What a
    /// tool may still declare is `blocked` on the operator, `abandoned`, and
    /// anything on a goal with no children. `done` over a live job is refused
    /// unless forced. A declaration the roll-up disagrees with is written, and
    /// the board flags it as `status_drift`.
    fn status(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("status") else {
            return Ok(());
        };
        let (to, _) = parse_enum(
            v,
            "status",
            &STATUSES,
            "must be framing, ready, blocked, in-progress, done or abandoned",
        )?;
        let live = self.live_jobs();
        let mut forced = false;
        if to == Status::Done && !live.is_empty() {
            if !self.force {
                return Err(ToolError::new(
                    "jobs_active",
                    format!(
                        "{} has live job(s) ({}); pass `force` to declare it done anyway",
                        self.id(),
                        live.join(", ")
                    ),
                )
                .with("job_ids", live));
            }
            forced = true;
        } else {
            self.check_declarable(to)?;
        }
        if to != self.node.status {
            let line = format!(
                "status declared: {} → {}",
                status_name(self.node.status),
                status_name(to)
            );
            self.set("status", YamlOut::str(status_name(to)), line);
            self.node.status = to;
            if forced {
                self.forced_line = Some(self.lines.len() - 1);
            }
        }
        Ok(())
    }

    fn check_declarable(&self, to: Status) -> Result<(), ToolError> {
        let framed = self.view.tree().is_framed(self.id());
        if self.node.grain == Grain::Goal && !framed {
            return Ok(());
        }
        match to {
            Status::Abandoned => Ok(()),
            Status::Blocked => {
                if self.node.blocked_on.iter().any(|b| b == "operator")
                    && self.node.blocked_reason.is_some()
                {
                    Ok(())
                } else {
                    invalid(
                        "status",
                        "blocked is declared with blocked_on containing \"operator\" and a blocked_reason",
                    )
                }
            }
            other => {
                let follows = if self.node.grain == Grain::Task {
                    "a task's status follows its jobs"
                } else {
                    "a goal's status follows its children"
                };
                invalid(
                    "status",
                    format!(
                        "{follows}, so {} cannot be declared; only blocked on the operator or abandoned can",
                        status_name(other)
                    ),
                )
            }
        }
    }

    fn superseded_by(&mut self) -> Result<(), ToolError> {
        let Some(v) = self.args.get("superseded_by") else {
            return Ok(());
        };
        let new = match v {
            Value::Null => None,
            other => Some(self.successor(other)?),
        };
        if new == self.node.superseded_by {
            return Ok(());
        }
        match &new {
            Some(successor) => {
                if self.node.status != Status::Abandoned {
                    return invalid("superseded_by", "is set on an abandoned node only");
                }
                let line = format!("superseded_by: {successor}");
                self.set("superseded_by", YamlOut::str(successor), line);
            }
            None => self.remove("superseded_by", "superseded_by cleared".to_string()),
        }
        self.node.superseded_by = new;
        Ok(())
    }

    /// An existing node of the same tree, other than this one.
    fn successor(&self, v: &Value) -> Result<String, ToolError> {
        let id = one_line(v, "superseded_by")?;
        let tree = self.view.tree();
        let same_tree = tree.node(&id).is_some()
            && tree
                .root_of(&id)
                .zip(tree.root_of(self.id()))
                .is_some_and(|(a, b)| a.node.node_id == b.node.node_id);
        if id == self.id() || !same_tree {
            return invalid(
                "superseded_by",
                format!("\"{id}\" is not another node of this tree"),
            );
        }
        Ok(id)
    }

    // -- the result ---------------------------------------------------------

    fn finish(self, now: DateTime<Utc>, by: &str) -> Planned {
        if self.edits.is_empty() {
            return (Changeset::default(), Vec::new());
        }
        let mut changes = Changeset {
            ops: vec![FileOp::Edit {
                path: self.file.path.clone(),
                read_sha256: self.file.sha256.clone(),
                edits: self.edits,
            }],
        };
        set_updated_today(&mut changes, now);
        let entries = self
            .lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let mut entry = HistoryEntry::new(now, self.file.node.node_id.as_str(), by, line);
                entry.reason = self.reason.clone();
                entry.forced = (self.forced_line == Some(i)).then_some(true);
                entry
            })
            .collect();
        (changes, entries)
    }
}

// ---------------------------------------------------------------------------
// Requirements revised
// ---------------------------------------------------------------------------

/// Records a new requirements epoch on a root: one `RequirementsRevised`
/// event, then the root's `current_epoch` mirrored in its front matter. The
/// event log is the record; the mirror is for readers of the file.
///
/// A revision whose mirror write failed leaves the root's `current_epoch`
/// below the log's count. The next call then only writes the mirror, so a
/// retry never records the revision twice.
fn requirements_revised(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let id = node_id(args);
    let revised = &args["requirements_revised"];
    let description = revised["description"].as_str().unwrap_or("").trim();
    if description.is_empty() {
        return invalid(
            "requirements_revised",
            "needs a description of what changed",
        );
    }
    if let Some(other) = args.as_object().and_then(|a| {
        a.keys()
            .find(|k| !matches!(k.as_str(), "node_id" | "requirements_revised"))
    }) {
        return invalid(
            other,
            "cannot be combined with requirements_revised, which stands alone",
        );
    }

    let mut recorded = None;
    let mut before = None;
    let written = engine.write::<ToolError, _>(sources, |view| {
        let file = target(view, &id)?;
        if file.node.parent_id.is_some() {
            return invalid("requirements_revised", "is recorded on a root only");
        }
        before = computed_status(view, &id);
        let epoch = record_epoch(engine, file, description, ctx.now)?;
        recorded = Some(epoch);

        let mut changes = Changeset {
            ops: vec![FileOp::Edit {
                path: file.path.clone(),
                read_sha256: file.sha256.clone(),
                edits: vec![KeyEdit::Set(
                    "current_epoch".to_string(),
                    YamlOut::Int(i64::from(epoch)),
                )],
            }],
        };
        set_updated_today(&mut changes, ctx.now);
        let line = format!("requirements revised: epoch {epoch} ({description})");
        Ok((changes, vec![HistoryEntry::new(ctx.now, &id, ctx.by, line)]))
    });
    let view = match (written, recorded) {
        (Ok(view), _) => view,
        (Err(e), Some(epoch)) if e.code == "write_conflict" => {
            return Err(ToolError::new(
                "write_conflict",
                format!(
                    "requirements revision recorded as epoch {epoch}; current_epoch not written, re-read and retry"
                ),
            ))
        }
        (Err(e), _) => return Err(e),
    };
    let mut out = answer(engine, &view, &id, true, before)?;
    out["epoch"] = json!(recorded);
    Ok(out)
}

/// The epoch the root now stands at: the log's count when the mirror lags it
/// (a revision already recorded), else one more after appending the event.
fn record_epoch(
    engine: &Engine,
    file: &NodeFile,
    description: &str,
    now: DateTime<Utc>,
) -> Result<u32, ToolError> {
    let id = &file.node.node_id;
    let store = |e: EventStoreError| ToolError::new("store_unavailable", e.to_string());
    let count = engine.events().current_epoch(id).map_err(store)?;
    if mirrored_epoch(file)? < count {
        return Ok(count);
    }
    let session = engine.events().start_session();
    let payload = json!({
        "root_id": id,
        "epoch": count + 1,
        "change_summary": description,
    });
    engine
        .events()
        .append(&session, EventType::RequirementsRevised, payload, now)
        .map_err(store)?;
    Ok(count + 1)
}

/// The `current_epoch` the root's front matter holds; 0 when absent.
fn mirrored_epoch(file: &NodeFile) -> Result<u32, ToolError> {
    let bytes = fs::read(&file.path).map_err(EngineError::from)?;
    let Split::Block {
        fm_start, fm_end, ..
    } = split(&bytes)
    else {
        return Ok(0);
    };
    let Ok(text) = std::str::from_utf8(&bytes[fm_start..fm_end]) else {
        return Ok(0);
    };
    let raw = FrontMatterText::new(text).get_raw("current_epoch");
    let value = raw
        .as_deref()
        .and_then(|r| r.split_once(':'))
        .map(|(_, v)| v.split('#').next().unwrap_or("").trim());
    Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
}

// ---------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------

/// The `lambert.get` answer for the node in the post-write `view`, plus
/// `changed` and, when the node's computed status moved, `status_changed`.
fn answer(
    engine: &Engine,
    view: &View,
    id: &str,
    changed: bool,
    before: Option<Status>,
) -> Result<Value, ToolError> {
    let history = engine
        .history()
        .recent(id, HISTORY_SHOWN)
        .map_err(EngineError::from)?;
    let run = engine.runs().latest_for(id);
    let mut out = render::node_json(NodeJsonInput {
        id,
        tree: view.tree(),
        computed: view.computed(),
        links: view.links(),
        attention: view.attention(),
        include_context: false,
        include_body: false,
        depth: 0,
        frame_run: run.as_ref().map(|r| (r.view(), r.proposal.clone())),
        history,
        body: "",
    });
    if let Some(run) = run.filter(|r| !r.questions.is_empty()) {
        out["frame_run"]["questions"] = Value::Array(run.questions);
    }
    out["changed"] = json!(changed);
    if let (Some(from), Some(to)) = (before, computed_status(view, id)) {
        if from != to {
            out["status_changed"] = json!({ "from": status_name(from), "to": status_name(to) });
        }
    }
    Ok(out)
}

fn computed_status(view: &View, id: &str) -> Option<Status> {
    view.computed().node(id).map(|c| c.status)
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

fn node_id(args: &Value) -> String {
    str_of(args.as_object().expect("an object"), "node_id").to_string()
}

fn str_of<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn invalid<T>(field: &str, detail: impl std::fmt::Display) -> Result<T, ToolError> {
    Err(ToolError::new("invalid_args", format!("{field}: {detail}")).with("key", field))
}

fn check_keys(args: &Map<String, Value>) -> Result<(), ToolError> {
    for key in args.keys() {
        let key = key.as_str();
        if let Some((_, why)) = REFUSED.iter().find(|(k, _)| *k == key) {
            return invalid(key, format!("cannot be changed here: {why}"));
        }
        if !FIELDS.contains(&key) && !matches!(key, "node_id" | "reason" | "force") {
            return invalid(key, "is not a field this tool changes");
        }
    }
    Ok(())
}

/// A non-empty single-line string, trimmed.
fn one_line(v: &Value, field: &str) -> Result<String, ToolError> {
    match v.as_str().map(str::trim) {
        Some(s) if !s.is_empty() && !s.contains('\n') => Ok(s.to_string()),
        Some(_) => invalid(field, "must be one non-empty line"),
        None => invalid(field, "must be a string"),
    }
}

fn string_list(v: &Value, field: &str) -> Result<Vec<String>, ToolError> {
    let Some(items) = v.as_array() else {
        return invalid(field, "must be a list of strings");
    };
    items.iter().map(|item| one_line(item, field)).collect()
}

fn blocked_on_list(v: &Value) -> Result<Vec<String>, ToolError> {
    let list = match v {
        Value::Null => Vec::new(),
        Value::String(_) => vec![one_line(v, "blocked_on")?],
        other => string_list(other, "blocked_on")?,
    };
    for entry in &list {
        let named = |prefix: &str| {
            entry
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.trim().is_empty())
        };
        if entry != "operator" && !named("job:") && !named("question:") && !is_node_id(entry) {
            return invalid(
                "blocked_on",
                format!(
                    "\"{entry}\" is not \"operator\", \"job:<id>\", \"question:<id>\" or a node id"
                ),
            );
        }
    }
    Ok(list)
}

fn waits_on_a_person(blocked_on: &[String]) -> bool {
    blocked_on
        .iter()
        .any(|b| b == "operator" || b.starts_with("question:"))
}

/// The variant `v` names in `table`, with that name; `expected` is the
/// detail of the refusal when it names none.
fn parse_enum<T: Copy>(
    v: &Value,
    field: &str,
    table: &[(&'static str, T)],
    expected: &str,
) -> Result<(T, &'static str), ToolError> {
    match table.iter().find(|(name, _)| v.as_str() == Some(name)) {
        Some(&(name, variant)) => Ok((variant, name)),
        None => invalid(field, expected),
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Framing => "framing",
        Status::Ready => "ready",
        Status::Blocked => "blocked",
        Status::InProgress => "in-progress",
        Status::Done => "done",
        Status::Abandoned => "abandoned",
    }
}

fn grain_name(grain: Grain) -> &'static str {
    match grain {
        Grain::Goal => "goal",
        Grain::Task => "task",
    }
}

fn show(list: &[String]) -> String {
    format!("[{}]", list.join(", "))
}

/// The gate's refusal as a tool error, keeping every failed test.
fn not_trivial(refusal: &Value) -> ToolError {
    let detail = refusal["detail"]
        .as_str()
        .unwrap_or("fails the trivial gate");
    ToolError::new("not_trivial", detail).with("failed", refusal["failed"].clone())
}

// ---------------------------------------------------------------------------
// Approach
// ---------------------------------------------------------------------------

/// The caller's approach, committed now. Existing `pick_reason` entries stay:
/// they record what the framer decided, which an edit does not erase.
fn parse_approach(
    v: &Value,
    now: DateTime<Utc>,
    old: Option<&Approach>,
) -> Result<Approach, ToolError> {
    let Some(map) = v.as_object() else {
        return invalid("approach", "must be an object");
    };
    const KEYS: [&str; 5] = [
        "summary",
        "commits_to",
        "touches",
        "interfaces",
        "constraints_read",
    ];
    if let Some(key) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return invalid(
            &format!("approach.{key}"),
            format!(
                "is not part of what is committed; use one of {}",
                KEYS.join(", ")
            ),
        );
    }
    let summary = match map.get("summary").and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return invalid("approach.summary", "is required and must not be empty"),
    };
    let list = |value: Option<&Value>, path: &str| match value {
        None => Ok(Vec::new()),
        Some(v) => string_list(v, path),
    };
    let interfaces = match map.get("interfaces") {
        None => Interfaces {
            changes: Vec::new(),
            uses: Vec::new(),
        },
        Some(Value::Object(i)) => {
            if let Some(key) = i.keys().find(|k| !matches!(k.as_str(), "changes" | "uses")) {
                return invalid(
                    &format!("approach.interfaces.{key}"),
                    "is not changes or uses",
                );
            }
            Interfaces {
                changes: list(i.get("changes"), "approach.interfaces.changes")?,
                uses: list(i.get("uses"), "approach.interfaces.uses")?,
            }
        }
        Some(_) => return invalid("approach.interfaces", "must be an object"),
    };
    let constraints_read = list(map.get("constraints_read"), "approach.constraints_read")?;
    if let Some(bad) = constraints_read.iter().find(|c| !is_node_id(c)) {
        return invalid(
            "approach.constraints_read",
            format!("\"{bad}\" is not a node id"),
        );
    }
    Ok(Approach {
        summary,
        commits_to: list(map.get("commits_to"), "approach.commits_to")?,
        touches: list(map.get("touches"), "approach.touches")?,
        interfaces,
        constraints_read,
        committed_at: Stamp::At(
            DateTime::parse_from_rfc3339(&rfc3339_central(now))
                .expect("rfc3339_central is RFC 3339"),
        ),
        pick_reason: old.map(|a| a.pick_reason.clone()).unwrap_or_default(),
        estimated_lines: 0,
    })
}

/// Whether two approaches commit to the same thing; `committed_at` is when,
/// not what.
fn same_content(a: &Approach, b: &Approach) -> bool {
    a.summary.trim() == b.summary.trim()
        && a.commits_to == b.commits_to
        && a.touches == b.touches
        && a.interfaces == b.interfaces
        && a.constraints_read == b.constraints_read
}

fn approach_out(a: &Approach) -> YamlOut {
    let mut block = vec![
        ("summary".to_string(), YamlOut::str(&a.summary)),
        (
            "commits_to".to_string(),
            YamlOut::strs(a.commits_to.clone()),
        ),
        ("touches".to_string(), YamlOut::strs(a.touches.clone())),
        (
            "interfaces".to_string(),
            YamlOut::Map(vec![
                (
                    "changes".to_string(),
                    YamlOut::strs(a.interfaces.changes.clone()),
                ),
                ("uses".to_string(), YamlOut::strs(a.interfaces.uses.clone())),
            ]),
        ),
        (
            "constraints_read".to_string(),
            YamlOut::strs(a.constraints_read.clone()),
        ),
        ("committed_at".to_string(), stamp_out(&a.committed_at)),
    ];
    if !a.pick_reason.is_empty() {
        let picks = a
            .pick_reason
            .iter()
            .map(|p| {
                YamlOut::Map(vec![
                    ("question".to_string(), YamlOut::str(&p.question)),
                    ("chose".to_string(), YamlOut::str(&p.chose)),
                    ("rejected".to_string(), YamlOut::strs(p.rejected.clone())),
                    ("reason".to_string(), YamlOut::str(&p.reason)),
                    ("at".to_string(), stamp_out(&p.at)),
                ])
            })
            .collect();
        block.push(("pick_reason".to_string(), YamlOut::List(picks)));
    }
    YamlOut::Map(block)
}

fn stamp_out(stamp: &Stamp) -> YamlOut {
    match stamp {
        Stamp::Date(d) => YamlOut::Date(*d),
        Stamp::At(at) => YamlOut::Str(at.to_rfc3339()),
    }
}
