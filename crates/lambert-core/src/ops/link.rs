//! `lambert.node_link` and `lambert.node_unlink`: explicit links in front
//! matter (`mother_jobs`, `prs`, `plan_docs`).
//!
//! Derived links are never written, and unlinking one is refused with the way
//! it is derived. Both planners are pure over a [`View`]; the operations run
//! them through [`Engine::write`].

use std::cell::Cell;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{target, ToolError};
use crate::editor::YamlOut;
use crate::engine::{set_updated_today, Engine, View};
use crate::history::HistoryEntry;
use crate::links::{LinkItem, LinkedVia};
use crate::render::{self, NodeJsonInput};
use crate::scan::NodeFile;
use crate::sources::LinkSources;
use crate::write::{Changeset, FileOp, KeyEdit};

/// How many of a node's latest tool writes the answer shows.
const HISTORY_SHOWN: usize = 20;

/// The items of a call, normalised: job ids, canonical PR URLs and plan docs
/// as `(stored form, absolute path)`.
struct Items {
    jobs: Vec<String>,
    prs: Vec<String>,
    docs: Vec<(String, PathBuf)>,
}

pub(super) fn node_link(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: super::OpContext,
) -> Result<Value, ToolError> {
    run(engine, sources, args, ctx, plan_link)
}

pub(super) fn node_unlink(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: super::OpContext,
) -> Result<Value, ToolError> {
    run(engine, sources, args, ctx, plan_unlink)
}

pub(super) type Plan = (Changeset, Vec<HistoryEntry>);
/// What [`plan`] is asked to do.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Link,
    /// Link, without asking that the named jobs and files exist yet.
    LinkNewDoc,
    Unlink,
}

type Planner =
    fn(&View, &dyn LinkSources, &Path, &Value, DateTime<Utc>, &str) -> Result<Plan, ToolError>;

fn run(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: super::OpContext,
    planner: Planner,
) -> Result<Value, ToolError> {
    let node_id = node_id_of(args);
    let changed = Cell::new(false);
    let view = engine.write(sources, |view| {
        let (mut changeset, entries) =
            planner(view, sources, engine.root(), args, ctx.now, ctx.by)?;
        changed.set(!changeset.ops.is_empty());
        set_updated_today(&mut changeset, ctx.now);
        Ok::<_, ToolError>((changeset, entries))
    })?;
    let mut out = answer(engine, &view, &node_id)?;
    out["changed"] = Value::Bool(changed.get());
    Ok(out)
}

fn node_id_of(args: &Value) -> String {
    args.get("node_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn answer(engine: &Engine, view: &View, node_id: &str) -> Result<Value, ToolError> {
    let history = engine
        .history()
        .recent(node_id, HISTORY_SHOWN)
        .map_err(|e| ToolError::from(crate::engine::EngineError::from(e)))?;
    Ok(render::node_json(NodeJsonInput {
        id: node_id,
        tree: view.tree(),
        computed: view.computed(),
        links: view.links(),
        attention: view.attention(),
        include_context: false,
        include_body: false,
        depth: 0,
        frame_run: None,
        history,
        body: "",
    }))
}

/// The edits that add the call's items to the node; empty when all are there.
pub fn plan_link(
    view: &View,
    sources: &dyn LinkSources,
    root: &Path,
    args: &Value,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Plan, ToolError> {
    plan(view, sources, root, args, now, by, Mode::Link)
}

/// [`plan_link`] for a plan document the same changeset writes, which need not
/// exist yet.
pub(super) fn plan_link_new_doc(
    view: &View,
    sources: &dyn LinkSources,
    root: &Path,
    args: &Value,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Plan, ToolError> {
    plan(view, sources, root, args, now, by, Mode::LinkNewDoc)
}

/// The edits that remove the call's explicit items from the node. An item
/// that is only derived is `derived_link`.
pub fn plan_unlink(
    view: &View,
    sources: &dyn LinkSources,
    root: &Path,
    args: &Value,
    now: DateTime<Utc>,
    by: &str,
) -> Result<Plan, ToolError> {
    plan(view, sources, root, args, now, by, Mode::Unlink)
}

fn plan(
    view: &View,
    sources: &dyn LinkSources,
    root: &Path,
    args: &Value,
    now: DateTime<Utc>,
    by: &str,
    mode: Mode,
) -> Result<Plan, ToolError> {
    let link = mode != Mode::Unlink;
    let node_id = node_id_of(args);
    let file = target(view, &node_id)?;
    let items = normalise(args, sources, root, mode == Mode::Link)?;
    if link && view.tree().is_framed(&node_id) && !(items.jobs.is_empty() && items.prs.is_empty()) {
        return Err(ToolError::new(
            "not_a_task",
            format!("{node_id} has children; jobs and pull requests link to its tasks"),
        ));
    }

    let node = &file.node;
    let mut edits = Vec::new();
    let mut changes = Vec::new();

    // mother_jobs
    let jobs = merge(&node.mother_jobs, &items.jobs, |a, b| a == b, link);
    if !link {
        for id in items
            .jobs
            .iter()
            .filter(|id| !node.mother_jobs.contains(id))
        {
            if let Some(via) = view.links().derived_via(&node_id, LinkItem::Job(id)) {
                return Err(derived_link(job_source(id, via, view, file)));
            }
        }
    }
    if let Some((list, added)) = jobs {
        edits.push(KeyEdit::Set("mother_jobs".into(), YamlOut::strs(list)));
        changes.extend(describe(link, "mother_job", &added));
    }

    // prs
    let canon = |raw: &String| sources.canonical_pr(raw).unwrap_or_else(|| raw.clone());
    let current: Vec<String> = node.prs.iter().map(canon).collect();
    if !link {
        for url in items.prs.iter().filter(|u| !current.contains(u)) {
            if view
                .links()
                .derived_via(&node_id, LinkItem::Pr(url))
                .is_some()
            {
                return Err(derived_link(pr_source(url, view, &node_id)));
            }
        }
    }
    if let Some((_, added)) = merge(&current, &items.prs, |a, b| a == b, link) {
        let list: Vec<String> = if link {
            node.prs
                .iter()
                .cloned()
                .chain(added.iter().cloned())
                .collect()
        } else {
            node.prs
                .iter()
                .filter(|raw| !added.contains(&canon(raw)))
                .cloned()
                .collect()
        };
        edits.push(KeyEdit::Set("prs".into(), YamlOut::strs(list)));
        changes.extend(describe(link, "pr", &added));
    }

    // plan_docs
    let existing: Vec<PathBuf> = node.plan_docs.iter().map(|raw| root.join(raw)).collect();
    let wanted: Vec<PathBuf> = items.docs.iter().map(|d| d.1.clone()).collect();
    if let Some((_, hit)) = merge(&existing, &wanted, |a, b| a == b, link) {
        let list: Vec<String> = if link {
            let stored = items
                .docs
                .iter()
                .filter(|d| hit.contains(&d.1))
                .map(|d| d.0.clone());
            node.plan_docs.iter().cloned().chain(stored).collect()
        } else {
            node.plan_docs
                .iter()
                .zip(&existing)
                .filter(|(_, abs)| !hit.contains(abs))
                .map(|(raw, _)| raw.clone())
                .collect()
        };
        edits.push(KeyEdit::Set("plan_docs".into(), YamlOut::strs(list)));
        let shown: Vec<String> = hit.iter().map(|p| p.display().to_string()).collect();
        changes.extend(describe(link, "plan_doc", &shown));
    }

    let mut changeset = Changeset::default();
    let mut entries = Vec::new();
    if !edits.is_empty() {
        changeset.ops.push(FileOp::Edit {
            path: file.path.clone(),
            read_sha256: file.sha256.clone(),
            edits,
        });
        entries = changes
            .into_iter()
            .map(|c| HistoryEntry::new(now, node_id.clone(), by, c))
            .collect();
    }
    Ok((changeset, entries))
}

/// What a call asks for, checked and normalised. Linking checks that jobs and
/// plan files exist; unlinking does not, so a stale entry can still go.
fn normalise(
    args: &Value,
    sources: &dyn LinkSources,
    root: &Path,
    must_exist: bool,
) -> Result<Items, ToolError> {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let (job, pr, doc) = (text("mother_job"), text("pr"), text("plan_doc"));
    if job.is_none() && pr.is_none() && doc.is_none() {
        return Err(ToolError::new(
            "invalid_args",
            "give at least one of mother_job, pr or plan_doc",
        ));
    }
    let mut items = Items {
        jobs: Vec::new(),
        prs: Vec::new(),
        docs: Vec::new(),
    };
    if let Some(id) = job {
        if must_exist && !sources.jobs().iter().any(|j| j.id == id) {
            return Err(ToolError::new("job_not_found", format!("no job {id}")));
        }
        items.jobs.push(id.to_string());
    }
    if let Some(raw) = pr {
        let url = sources.canonical_pr(raw).ok_or_else(|| {
            ToolError::new(
                "invalid_args",
                format!("`{raw}` is neither a pull request URL nor owner/repo#N"),
            )
        })?;
        items.prs.push(url);
    }
    if let Some(raw) = doc {
        let abs = root.join(raw);
        if must_exist && !abs.is_file() {
            return Err(ToolError::new(
                "plan_doc_not_found",
                format!("no file at {}", abs.display()),
            ));
        }
        let stored = match abs.strip_prefix(root) {
            Ok(rel) => rel.display().to_string(),
            Err(_) => abs.display().to_string(),
        };
        items.docs.push((stored, abs));
    }
    Ok(items)
}

/// For linking, `Some((new list, items added))` unless every item is already
/// in `current`; for unlinking, `Some((new list, items removed))` unless none
/// is.
fn merge<T: Clone>(
    current: &[T],
    items: &[T],
    same: impl Fn(&T, &T) -> bool,
    link: bool,
) -> Option<(Vec<T>, Vec<T>)> {
    let present = |item: &T| current.iter().any(|c| same(c, item));
    let hit: Vec<T> = items
        .iter()
        .filter(|i| present(i) != link)
        .cloned()
        .collect();
    if hit.is_empty() {
        return None;
    }
    let list = if link {
        current.iter().chain(&hit).cloned().collect()
    } else {
        current
            .iter()
            .filter(|c| !hit.iter().any(|h| same(c, h)))
            .cloned()
            .collect()
    };
    Some((list, hit))
}

fn describe(link: bool, key: &str, items: &[String]) -> Vec<String> {
    let verb = if link { "linked" } else { "unlinked" };
    items.iter().map(|i| format!("{verb} {key} {i}")).collect()
}

/// The refusal to unlink an item that is only derived; `how` names the source.
fn derived_link(how: String) -> ToolError {
    ToolError::new("derived_link", how)
}

fn job_source(id: &str, via: LinkedVia, view: &View, file: &NodeFile) -> String {
    match via {
        LinkedVia::PlanDoc => {
            let source = view
                .links()
                .node(&file.node.node_id)
                .and_then(|n| n.jobs.iter().find(|j| j.id == id))
                .and_then(|j| j.facts.as_ref()?.plan_source.clone())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| file.node.plan_docs.join(", "));
            format!("plan_doc {source}")
        }
        _ => "job_description".to_string(),
    }
}

fn pr_source(url: &str, view: &View, node_id: &str) -> String {
    let job = view.links().node(node_id).and_then(|n| {
        n.jobs
            .iter()
            .find(|j| j.facts.as_ref().and_then(|f| f.pr_url.as_deref()) == Some(url))
    });
    match job {
        Some(job) => format!("mother_job {}", job.id),
        None => "mother_job".to_string(),
    }
}
