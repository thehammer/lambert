//! `lambert.job_plan`: write the job plan file for a ready task and link it to
//! the node.
//!
//! The worker that runs the job sees only that file, so it carries the brief,
//! the binding decisions, the files, the checks and what other tasks own. The
//! text depends only on the tree and the settings (no clock, fixed order), and
//! on nothing that linking the file changes, so writing twice gives the same
//! bytes.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use super::read::read_body;
use super::{link, target, OpContext, ToolError};
use crate::config::JobPlanSettings;
use crate::conflicts::touched;
use crate::engine::{set_updated_today, Engine, View};
use crate::joins::{Join, JoinKind, JoinState, OpenJoin};
use crate::scan::NodeFile;
use crate::schema::{BlockedReason, Grain, JoinAnswer, JoinAnswerKind, Node, Status};
use crate::sources::LinkSources;
use crate::write::{sha256_hex, Changeset, FileOp};

const MARKER_START: &str = "<!-- lambert-job-plan sha256:";
const MARKER_END: &str = " -->";

/// What the call did, for the answer.
struct Written {
    path: String,
    file: &'static str,
    link_added: bool,
}

pub(super) fn job_plan(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let node_id = text("node_id").unwrap_or_default();
    let overwrite = args.get("overwrite").and_then(Value::as_bool) == Some(true);
    let mut settings = engine.settings().job_plan.clone();
    if let Some(repo) = text("repo") {
        settings.repo = repo.to_string();
    }
    if let Some(base) = text("base") {
        settings.base_branch = base.to_string();
    }

    let written = RefCell::new(None);
    engine.write(sources, |view| {
        let file = ready_task(view, node_id)?;
        check_settings(&settings)?;
        let rel = plan_path(&settings.plans_dir, node_id)?;
        let path = engine.root().join(&rel);
        let plan = render(view, file, &settings)?;

        let (op, state) = file_op(&path, &rel, plan, overwrite)?;
        let link_args = json!({ "node_id": node_id, "plan_doc": rel });
        let (mut linking, entries) =
            link::plan_link_new_doc(view, sources, engine.root(), &link_args, ctx.now, ctx.by)?;
        set_updated_today(&mut linking, ctx.now);
        *written.borrow_mut() = Some(Written {
            path: rel,
            file: state,
            link_added: !linking.ops.is_empty(),
        });

        // The plan goes first, so a failure at the link takes it back.
        let mut changeset = Changeset::default();
        changeset.ops.extend(op);
        changeset.ops.append(&mut linking.ops);
        Ok::<_, ToolError>((changeset, entries))
    })?;

    let written = written.into_inner().expect("a successful write planned");
    Ok(json!({
        "node_id": node_id,
        "path": written.path,
        "file": written.file,
        "link_added": written.link_added,
    }))
}

// ---------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------

/// The node, if it is a task whose computed status is ready.
fn ready_task<'a>(view: &'a View, node_id: &str) -> Result<&'a NodeFile, ToolError> {
    let file = target(view, node_id)?;
    if file.node.grain != Grain::Task {
        return Err(ToolError::new(
            "not_a_task",
            format!("{node_id} is a goal; only tasks get a job plan"),
        ));
    }
    let computed = view.computed().node(node_id);
    let status = computed.map_or(file.node.status, |c| c.status);
    if status == Status::Ready {
        return Ok(file);
    }
    let blocked_on = computed.map(|c| c.blocked_on.clone()).unwrap_or_default();
    let open_joins = computed
        .map(|c| c.open_joins.as_slice())
        .unwrap_or_default();
    let shown = serde_json::to_value(status).expect("a status serializes");
    let reason = not_ready_reason(view, &file.node, status, &blocked_on, open_joins);
    Err(ToolError::new(
        "not_ready",
        format!(
            "{node_id} is {}, not ready: {reason}",
            shown.as_str().unwrap_or_default()
        ),
    )
    .with("status", shown)
    .with("blocked_on", blocked_on)
    .with("reason", reason))
}

/// The operator's question, or else what the node waits on, the open joins it
/// is on last.
fn not_ready_reason(
    view: &View,
    node: &Node,
    status: Status,
    blocked_on: &[String],
    open_joins: &[OpenJoin],
) -> String {
    // A question left on a node that has moved on is not why it is not ready.
    match node
        .blocked_reason
        .as_ref()
        .filter(|_| status == Status::Blocked)
    {
        Some(BlockedReason::Line(line)) => return line.clone(),
        Some(BlockedReason::Question(q)) => return q.what.clone(),
        None => {}
    }
    let mut waits: Vec<String> = blocked_on
        .iter()
        .map(|entry| {
            if entry == "operator" {
                "waiting on the operator".to_string()
            } else if entry.contains(':') {
                format!("waiting on {entry}")
            } else if node.after.contains(entry) {
                format!("waiting for {entry} to finish")
            } else if view.tree().node(entry).is_some() {
                format!("unresolved conflict with {entry}")
            } else {
                format!("waiting on {entry}")
            }
        })
        .collect();
    waits.extend(
        open_joins
            .iter()
            .map(|j| format!("waiting for an answer to a join: {} ({})", j.line, j.key)),
    );
    if !waits.is_empty() {
        return waits.join("; ");
    }
    match status {
        Status::Framing => "no approach has been committed",
        Status::InProgress => "a job or pull request is already under way",
        Status::Done => "it is already done",
        Status::Abandoned => "it was abandoned",
        Status::Blocked | Status::Ready => "it is blocked",
    }
    .to_string()
}

fn check_settings(settings: &JobPlanSettings) -> Result<(), ToolError> {
    let required = [
        ("repo", &settings.repo),
        ("base_branch", &settings.base_branch),
        ("suggested_config", &settings.suggested_config),
    ];
    for (name, value) in required {
        if value.trim().is_empty() {
            return Err(ToolError::new(
                "not_configured",
                format!("job plans need the `{name}` setting"),
            )
            .with("setting", name));
        }
    }
    Ok(())
}

/// The plan's root-relative path. `plans_dir` must stay inside the root.
fn plan_path(plans_dir: &str, node_id: &str) -> Result<String, ToolError> {
    let mut path = PathBuf::new();
    for part in Path::new(plans_dir).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            _ => {
                return Err(ToolError::new(
                    "invalid_config",
                    format!("plans_dir `{plans_dir}` must be a path inside the root, without `..`"),
                ))
            }
        }
    }
    path.push(format!("{node_id}.md"));
    Ok(path.display().to_string())
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// The operation that brings the file at `path` to `plan` (none when it is
/// already there), and what that does to it.
fn file_op(
    path: &Path,
    relative: &str,
    plan: Vec<u8>,
    overwrite: bool,
) -> Result<(Option<FileOp>, &'static str), ToolError> {
    let io_error = |e: io::Error| ToolError::new("io_error", format!("{relative}: {e}"));
    let existing = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let op = FileOp::Create {
                path: path.to_path_buf(),
                bytes: plan,
            };
            return Ok((Some(op), "created"));
        }
        Err(e) => return Err(io_error(e)),
        Ok(_) => fs::read(path).map_err(io_error)?,
    };
    if existing == plan {
        return Ok((None, "unchanged"));
    }
    if !overwrite && !is_unedited(&existing) {
        return Err(ToolError::new(
            "plan_exists",
            format!("{relative} was written or edited by hand; pass overwrite to replace it"),
        )
        .with("path", relative));
    }
    let op = FileOp::Replace {
        path: path.to_path_buf(),
        read_sha256: sha256_hex(&existing),
        bytes: plan,
    };
    Ok((Some(op), "updated"))
}

/// `text` with the marker line that lets a later call tell whether a person
/// has edited it.
fn sealed(mut text: String) -> Vec<u8> {
    let hash = sha256_hex(text.as_bytes());
    text.push_str(&format!("{MARKER_START}{hash}{MARKER_END}\n"));
    text.into_bytes()
}

/// Whether `bytes` are a plan exactly as [`sealed`] made it.
fn is_unedited(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let text = text.strip_suffix('\n').unwrap_or(text);
    let Some(at) = text.rfind(MARKER_START) else {
        return false;
    };
    let (above, marker) = text.split_at(at);
    marker
        .strip_prefix(MARKER_START)
        .and_then(|m| m.strip_suffix(MARKER_END))
        .is_some_and(|hash| hash == sha256_hex(above.as_bytes()))
}

// ---------------------------------------------------------------------------
// The text
// ---------------------------------------------------------------------------

fn render(view: &View, file: &NodeFile, settings: &JobPlanSettings) -> Result<Vec<u8>, ToolError> {
    let node = &file.node;
    let id = node.node_id.as_str();
    let mut out = format!("# {}\n\nNode: {id}\n\n", one_line(&node.title));

    out.push_str("```yaml\n");
    out.push_str(&settings.suggested_config);
    if !settings.suggested_config.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("```\n");

    section(&mut out, "Brief", &brief(&file.path)?);
    section(
        &mut out,
        "Target",
        &format!(
            "- **Repo:** {}\n- **Branch:** `{}{}`\n- **Base:** `{}`",
            one_line(&settings.repo),
            one_line(&settings.branch_prefix),
            id.replace('.', "-"),
            one_line(&settings.base_branch),
        ),
    );
    section(
        &mut out,
        "Decisions that bind this task",
        &decisions(view, node),
    );
    section(&mut out, "Files to change", &files(node));
    let names = names(node);
    if !names.is_empty() {
        section(&mut out, "Names", &names);
    }
    section(&mut out, "Acceptance criteria", &criteria(node));
    section(&mut out, "What other tasks own", &others(view, node));
    section(
        &mut out,
        "Out of scope",
        "- The work of the tasks listed under \"What other tasks own\".\n\
         - Anything not listed above.\n\n\
         If this task turns out to need another node to supply or connect something, say so in \
         the PR body, as a line that can go into a plan's `commits_to`: name the node by its full \
         id or in backticks, and put code names in backticks, as in \"`demo.shell` supplies \
         `Panel.onTap`\". A link written any other way is not seen.",
    );
    if !settings.rules.is_empty() {
        section(&mut out, "Rules", &bullets(&settings.rules));
    }
    out.push('\n');
    Ok(sealed(out))
}

fn section(out: &mut String, title: &str, body: &str) {
    out.push_str(&format!("\n## {title}\n\n"));
    if !body.is_empty() {
        out.push_str(body);
        out.push('\n');
    }
}

/// The node's body without its title heading.
fn brief(path: &Path) -> Result<String, ToolError> {
    let body = read_body(path)
        .map_err(|e| ToolError::new("io_error", format!("{}: {e}", path.display())))?;
    let body = unix_lines(&body);
    let mut rest = body.trim_start_matches('\n');
    if rest.starts_with("# ") {
        rest = rest.split_once('\n').map_or("", |(_, after)| after);
    }
    Ok(block(rest))
}

fn decisions(view: &View, node: &Node) -> String {
    let mut parts: Vec<String> = view
        .tree()
        .ancestors(&node.node_id)
        .into_iter()
        .filter_map(|f| {
            let heading = format!("### {}: {}", f.node.node_id, one_line(&f.node.title));
            decision(&heading, &f.node)
        })
        .collect();
    parts.extend(decision(&format!("### This task ({})", node.node_id), node));
    parts.extend(answered_joins(view, node));
    parts.join("\n\n")
}

/// The answers to the joins `node` is a side of or was named the owner of. Its
/// own plan may say nothing about them yet.
fn answered_joins(view: &View, node: &Node) -> Vec<String> {
    let id = &node.node_id;
    view.computed()
        .joins()
        .iter()
        .filter(|j| j.state == JoinState::Answered)
        .filter_map(|j| j.answer.as_ref().map(|answer| (j, answer)))
        .filter(|(j, answer)| j.sides.contains(id) || answer.owner.as_ref() == Some(id))
        .map(|(j, answer)| join_decision(j, answer))
        .collect()
}

fn join_decision(join: &Join, answer: &JoinAnswer) -> String {
    let names: Vec<String> = join.names.iter().map(|n| format!("`{n}`")).collect();
    let owner = answer.owner.as_deref().unwrap_or_default();
    let decided = match answer.answer {
        JoinAnswerKind::Owner if join.kind == JoinKind::Link => {
            format!("{owner} connects it. No other task does.")
        }
        JoinAnswerKind::Owner => format!("{owner} makes it. Every other task uses that one."),
        JoinAnswerKind::First => {
            let first = answer.first.as_deref().unwrap_or_default();
            let others: Vec<&str> = join
                .sides
                .iter()
                .map(String::as_str)
                .filter(|s| *s != first)
                .collect();
            format!("{first} goes first; {} build on it.", others.join(", "))
        }
        JoinAnswerKind::Separate => {
            format!("These are different things in {}.", join.sides.join(", "))
        }
        JoinAnswerKind::SameThing => {
            format!("This is one thing in {}.", join.sides.join(", "))
        }
        // Not answers to a join.
        JoinAnswerKind::Order | JoinAnswerKind::SideBySide | JoinAnswerKind::Dropped => {
            String::new()
        }
    };
    let mut lines = vec![decided];
    let extras = [
        ("Reason", &answer.reason),
        ("Both sides test against", &answer.contract),
        ("Proof", &answer.proof),
    ];
    for (label, text) in extras {
        lines.extend(text.as_ref().map(|t| format!("{label}: {t}")));
    }
    for s in &join.statements {
        lines.push(format!("{} says: {}", s.node_id, s.text));
    }
    format!("### Join: {}\n\n{}", names.join(", "), bullets(&lines))
}

fn decision(heading: &str, node: &Node) -> Option<String> {
    let approach = node.approach.as_ref()?;
    let mut parts = vec![heading.to_string()];
    let summary = block(&approach.summary);
    if !summary.is_empty() {
        parts.push(summary);
    }
    if !approach.commits_to.is_empty() {
        parts.push(format!("Commits to:\n\n{}", bullets(&approach.commits_to)));
    }
    Some(parts.join("\n\n"))
}

fn files(node: &Node) -> String {
    let Some(approach) = &node.approach else {
        return "None listed.".to_string();
    };
    let mut out = if approach.touches.is_empty() {
        "None listed.".to_string()
    } else {
        bullets(&approach.touches)
    };
    if approach.estimated_lines > 0 {
        out.push_str(&format!(
            "\n\nEstimated production lines changed: {}",
            approach.estimated_lines
        ));
    }
    out
}

fn names(node: &Node) -> String {
    let Some(approach) = &node.approach else {
        return String::new();
    };
    let interfaces = &approach.interfaces;
    [
        ("Creates", &interfaces.creates),
        ("Changes", &interfaces.changes),
        ("Uses", &interfaces.uses),
    ]
    .into_iter()
    .filter(|(_, list)| !list.is_empty())
    .map(|(label, list)| format!("{label}:\n\n{}", bullets(list)))
    .collect::<Vec<_>>()
    .join("\n\n")
}

fn criteria(node: &Node) -> String {
    let commits = node.approach.iter().flat_map(|a| &a.commits_to);
    let pr_line = format!("The PR body carries the line `Node: {}`.", node.node_id);
    node.done_when
        .iter()
        .chain(commits)
        .chain([&pr_line])
        .enumerate()
        .map(|(i, text)| format!("- **C-{}** {}", i + 1, one_line(text)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tasks under the same root that are siblings of `node` or share a file
/// or a name with it, by id: abandoned ones excepted.
fn others(view: &View, node: &Node) -> String {
    let tree = view.tree();
    let Some(root) = tree.root_of(&node.node_id) else {
        return "None.".to_string();
    };
    let (files, names) = (touched(node), all_names(node));
    let mut tasks: Vec<&Node> = tree
        .descendants(&root.node.node_id)
        .into_iter()
        .map(|f| &f.node)
        .filter(|n| n.grain == Grain::Task && n.node_id != node.node_id)
        .filter(|n| n.status != Status::Abandoned)
        .filter(|n| {
            n.parent_id == node.parent_id
                || !touched(n).is_disjoint(&files)
                || all_names(n).iter().any(|x| names.contains(x))
        })
        .collect();
    if tasks.is_empty() {
        return "None.".to_string();
    }
    tasks.sort_by(|a, b| a.node_id.cmp(&b.node_id));

    let mut out = "Do not do this work here.\n".to_string();
    for task in tasks {
        out.push_str(&format!("\n- {}: {}", task.node_id, one_line(&task.title)));
        let Some(a) = &task.approach else { continue };
        for (label, list) in [
            ("Files", &a.touches),
            ("Creates", &a.interfaces.creates),
            ("Changes", &a.interfaces.changes),
        ] {
            if !list.is_empty() {
                let shown: Vec<String> = list.iter().map(|s| one_line(s)).collect();
                out.push_str(&format!("\n  - {label}: {}", shown.join(", ")));
            }
        }
    }
    out
}

fn all_names(node: &Node) -> Vec<&str> {
    node.approach
        .iter()
        .map(|a| &a.interfaces)
        .flat_map(|i| i.creates.iter().chain(&i.changes).chain(&i.uses))
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Text from the tree
// ---------------------------------------------------------------------------

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// A title or list item on one line.
fn one_line(text: &str) -> String {
    unix_lines(text)
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn bullets(items: &[String]) -> String {
    items
        .iter()
        .map(|item| format!("- {}", one_line(item)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Free text that cannot break the file: no line starts with `Node:`, and a
/// code fence left open is closed.
fn block(text: &str) -> String {
    let text = unix_lines(text);
    let mut open: Option<(char, usize)> = None;
    let mut lines: Vec<String> = Vec::new();
    for line in text.trim_matches('\n').split('\n') {
        match (open, fence(line)) {
            (None, Some((mark, len, info))) if mark != '`' || !info.contains('`') => {
                open = Some((mark, len));
            }
            (Some((mark, len)), Some((m, l, info)))
                if m == mark && l >= len && info.trim().is_empty() =>
            {
                open = None;
            }
            _ => {}
        }
        if line.starts_with("Node:") {
            lines.push(format!(" {line}"));
        } else {
            lines.push(line.to_string());
        }
    }
    if let Some((mark, len)) = open {
        lines.push(mark.to_string().repeat(len));
    }
    lines.join("\n")
}

/// The fence `line` would open or close: its character, its length and what
/// follows it.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let mark = rest.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let info = rest.trim_start_matches(mark);
    let len = rest.len() - info.len();
    (len >= 3).then_some((mark, len, info))
}
