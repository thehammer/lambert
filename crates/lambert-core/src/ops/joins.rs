//! `lambert.joins` and `lambert.join_settle`: the joins of a goal, and one
//! answer to one of them.
//!
//! What a join is and whether it is open are worked out by [`crate::joins`].
//! The warnings about what pull requests added, from [`crate::built`], are
//! listed and answered here too.
//! An answer is one more entry in `joins` on the lowest goal above all the
//! sides, written with any `after` edits it asks for as one [`Changeset`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path};

use serde::Serialize;
use serde_json::{json, Value};

use super::{refused_after, target, OpContext, ToolError};
use crate::approach::{stamp_now, stamp_yaml};
use crate::built::{CheckState, Warning};
use crate::editor::YamlOut;
use crate::engine::{set_updated_today, Engine, View};
use crate::history::HistoryEntry;
use crate::joins::{
    are_one_language, extra_tasks, is_about_order, lowest_goal, same_thing_key, sides_now,
    BusyFile, Join, JoinKind, JoinState,
};
use crate::schema::{Grain, JoinAnswer, JoinAnswerKind, Node, Status};
use crate::sources::{LinkSources, PrStatus};
use crate::status::latest_job;
use crate::tree::Tree;
use crate::write::{Changeset, FileOp, KeyEdit};

const SETTLE: &str = "lambert.join_settle";

pub(super) fn joins(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let goal_id = args["node_id"].as_str().unwrap_or_default();
    let include_answered = args.get("include_answered") == Some(&Value::Bool(true));
    let view = engine.read_view(sources)?;
    goal(&view, goal_id)?;
    Ok(report(&view, goal_id, include_answered))
}

pub(super) fn join_settle(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let goal_id = args["node_id"].as_str().unwrap_or_default();
    let request = Request::parse(args)?;
    let mut changed: Vec<String> = Vec::new();
    let view = engine.write(sources, |view| {
        goal(view, goal_id)?;
        let plan = plan_settle(view, goal_id, &request, &ctx)?;
        changed = plan.edits.iter().map(|(id, _, _)| id.clone()).collect();
        plan.into_changeset(view, &ctx)
    })?;
    let mut out = report(&view, goal_id, true);
    out["changed"] = json!(changed);
    Ok(out)
}

/// Refuses an extra task over the plan's limit, or an extra node that is no
/// task. The task itself does not count, so changing one's join is allowed.
pub(super) fn check_extra_task(
    tree: &Tree,
    root_id: &str,
    node_id: &str,
    grain: Grain,
) -> Result<(), ToolError> {
    if grain != Grain::Task {
        return Err(invalid("`for_join` is for a task, not a goal"));
    }
    let (count, limit) = extra_tasks(tree, root_id, Some(node_id));
    if count < limit {
        return Ok(());
    }
    Err(ToolError::new(
        "join_task_limit",
        format!(
            "{root_id} has {count} extra task(s) for its joins and may have {limit}; \
             put the check in an existing task"
        ),
    )
    .with("count", count)
    .with("limit", limit))
}

fn goal(view: &View, id: &str) -> Result<(), ToolError> {
    if target(view, id)?.node.grain == Grain::Task {
        return Err(ToolError::new(
            "not_a_goal",
            format!("{id} is a task; joins are listed for a goal"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

/// The nodes at and beneath a goal.
fn within<'a>(view: &'a View, goal_id: &'a str) -> HashSet<&'a str> {
    let beneath = view.tree().descendants(goal_id);
    beneath
        .iter()
        .map(|f| f.node.node_id.as_str())
        .chain([goal_id])
        .collect()
}

/// The joins with a side, or a node named to do the work, within the goal.
fn joins_of<'a>(view: &'a View, goal_id: &str) -> Vec<&'a Join> {
    let here = within(view, goal_id);
    let touches = |j: &&Join| {
        j.sides
            .iter()
            .chain(&j.named)
            .any(|s| here.contains(s.as_str()))
    };
    view.computed().joins().iter().filter(touches).collect()
}

fn busy_files_of<'a>(view: &'a View, goal_id: &str) -> Vec<&'a BusyFile> {
    let here = within(view, goal_id);
    let touches = |b: &&BusyFile| b.tasks.iter().any(|t| here.contains(t.as_str()));
    let all = view.computed().busy_files();
    all.iter().filter(touches).collect()
}

/// The pull request warnings with a task within the goal.
fn warnings_of<'a>(view: &'a View, goal_id: &str) -> Vec<&'a Warning> {
    let here = within(view, goal_id);
    let touches = |w: &&Warning| w.tasks.iter().any(|t| here.contains(t.as_str()));
    view.built().warnings.iter().filter(touches).collect()
}

/// The pull requests within the goal that were not checked. One closed without
/// merging is not counted: there is nothing of it to check.
fn prs_not_checked(view: &View, goal_id: &str) -> usize {
    let urls: HashSet<&str> = within(view, goal_id)
        .into_iter()
        .filter_map(|id| view.links().node(id))
        .flat_map(|l| &l.prs)
        .filter(|p| p.status != PrStatus::Closed)
        .map(|p| p.url.as_str())
        .collect();
    let is_unchecked = |url: &&str| {
        let check = view.pr_checks().get(*url);
        check.is_some_and(|c| c.state == CheckState::NotChecked)
    };
    urls.into_iter().filter(is_unchecked).count()
}

fn report(view: &View, goal_id: &str, include_answered: bool) -> Value {
    let joins = joins_of(view, goal_id);
    let busy = busy_files_of(view, goal_id);
    let shown = |state: JoinState| include_answered || state != JoinState::Answered;
    let count = |wanted: fn(JoinState) -> bool| joins.iter().filter(|j| wanted(j.state)).count();
    let is_live = |j: &&&Join| j.state.is_open() && !is_finished(view, j);
    let root = view.tree().root_of(goal_id);
    let (used, limit) = root.map_or((0, 1), |r| extra_tasks(view.tree(), &r.node.node_id, None));
    json!({
        "joins": joins
            .iter()
            .filter(|j| shown(j.state))
            .map(|j| join_json(view, goal_id, j))
            .collect::<Vec<_>>(),
        "busy_files": busy
            .iter()
            .filter(|b| shown(b.state))
            .map(|b| busy_json(goal_id, b))
            .collect::<Vec<_>>(),
        "pr_warnings": warnings_of(view, goal_id)
            .into_iter()
            .filter(|w| shown(w.state))
            .map(|w| warning_json(goal_id, w))
            .collect::<Vec<_>>(),
        "counts": {
            "open": joins.iter().filter(is_live).count(),
            "answered": count(|s| s == JoinState::Answered),
            "not_known_yet": count(|s| s == JoinState::NotKnownYet),
            "extra_tasks": { "used": used, "limit": limit },
            "prs_not_checked": prs_not_checked(view, goal_id),
        },
    })
}

fn join_json(view: &View, goal_id: &str, join: &Join) -> Value {
    let answer = join.answer.as_ref();
    let mut out = json!({
        "key": join.key,
        "kind": join.kind,
        "language": join.language,
        "shared": join.names,
        "sides": join.sides,
        "provides": join.provides,
        "connects": join.connects,
        "uses": join.uses,
        "proof": answer.and_then(|a| a.proof.as_deref()),
        "state": join.state,
        "finished": is_finished(view, join),
        "line": join.line,
        "statements": join.statements,
    });
    if let Some(contract) = answer.and_then(|a| a.contract.as_deref()) {
        out["contract"] = json!(contract);
    }
    insert_answer(&mut out, join.state, answer, || settle_call(goal_id, join));
    out
}

/// The stored answer: as `answer` while it holds, else as `was`, next to the
/// call that would answer it again.
fn insert_answer(
    out: &mut Value,
    state: JoinState,
    answer: Option<&JoinAnswer>,
    settle: impl FnOnce() -> Value,
) {
    let answered = state == JoinState::Answered;
    if let Some(answer) = answer {
        out[if answered { "answer" } else { "was" }] = json!(answer);
    }
    if !answered {
        out["settle"] = settle();
    }
}

fn warning_json(goal_id: &str, warning: &Warning) -> Value {
    let mut out = json!({
        "key": warning.key,
        "kind": warning.kind,
        "state": warning.state,
        "tasks": warning.tasks,
        "prs": warning.prs,
        "names": warning.names,
        "line": warning.line,
    });
    insert_answer(&mut out, warning.state, warning.answer.as_ref(), || {
        json!({
            "tool": SETTLE,
            "args": {
                "node_id": goal_id,
                "join": warning.key,
                "answer": warning.settled_by(),
            },
        })
    });
    out
}

fn is_done(view: &View, id: &str) -> bool {
    let computed = view.computed().node(id);
    computed.is_some_and(|c| c.status == Status::Done)
}

fn is_finished(view: &View, join: &Join) -> bool {
    join.is_finished(view.tree(), |id| is_done(view, id))
}

fn is_task(tree: &Tree, id: &str) -> bool {
    tree.node(id).is_some_and(|f| f.node.grain == Grain::Task)
}

/// A call that answers the join as it is written. With no task to name, the
/// owner is left for the caller to fill in.
fn settle_call(goal_id: &str, join: &Join) -> Value {
    if let Some(conflict) = &join.conflict {
        return json!({
            "tool": "lambert.resolve",
            "args": {
                "node_id": conflict.goal_id,
                "between": conflict.between,
                "conflict": "interface",
                "kind": "reorder",
                "first": conflict.between[0],
            },
        });
    }
    let mut args = json!({ "node_id": goal_id, "join": join.key });
    if join.kind == JoinKind::SameThing {
        args["answer"] = json!("same_thing");
        args["names"] = json!(join.names);
        args["tasks"] = json!(join.sides);
    } else {
        args["answer"] = json!("owner");
        args["owner"] = json!(join.candidate.as_deref().unwrap_or("<a task id>"));
    }
    json!({ "tool": SETTLE, "args": args })
}

fn busy_json(goal_id: &str, busy: &BusyFile) -> Value {
    let mut out = json!({
        "key": busy.key,
        "file": busy.file,
        "goal": busy.goal_id,
        "tasks": busy.tasks,
        "steps": busy.steps,
        "state": busy.state,
        "line": busy.line,
    });
    insert_answer(&mut out, busy.state, busy.answer.as_ref(), || {
        json!({
            "tool": SETTLE,
            "args": { "node_id": goal_id, "join": busy.key, "answer": "order" },
        })
    });
    out
}

// ---------------------------------------------------------------------------
// The request
// ---------------------------------------------------------------------------

struct Request {
    join: Option<String>,
    answer: JoinAnswerKind,
    owner: Option<String>,
    first: Option<String>,
    reason: Option<String>,
    contract: Option<String>,
    proof: Option<String>,
    /// For `same_thing`.
    names: BTreeSet<String>,
    tasks: BTreeSet<String>,
}

impl Request {
    /// The request in `args`, with everything its answer needs.
    fn parse(args: &Value) -> Result<Request, ToolError> {
        let answer: JoinAnswerKind =
            serde_json::from_value(args["answer"].clone()).map_err(|_| {
                invalid(format!(
                    "`answer` must be owner, first, separate, same_thing, order, side_by_side or \
                     dropped, not {}",
                    args["answer"]
                ))
            })?;
        let text = |key: &str| -> Result<Option<String>, ToolError> {
            match args.get(key).and_then(Value::as_str).map(str::trim) {
                None => Ok(None),
                Some(s) if !s.is_empty() && !s.contains('\n') => Ok(Some(s.to_string())),
                Some(_) => Err(invalid(format!("`{key}` must be one line of text"))),
            }
        };
        let list = |key: &str| -> BTreeSet<String> {
            let items = args.get(key).and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        };
        let request = Request {
            join: text("join")?,
            answer,
            owner: text("owner")?,
            first: text("first")?,
            reason: text("reason")?,
            contract: text("contract")?,
            proof: text("proof")?,
            names: list("names"),
            tasks: list("tasks"),
        };
        request.check()?;
        Ok(request)
    }

    fn check(&self) -> Result<(), ToolError> {
        let name = tag(&self.answer);
        let needs = |what: &str| Err(invalid(format!("the answer `{name}` needs `{what}`")));
        match self.answer {
            JoinAnswerKind::Owner if self.owner.is_none() => return needs("owner"),
            JoinAnswerKind::First if self.first.is_none() => return needs("first"),
            JoinAnswerKind::Separate | JoinAnswerKind::SideBySide | JoinAnswerKind::Dropped
                if self.reason.is_none() =>
            {
                return needs("reason")
            }
            _ => {}
        }
        // An argument the answer does not use is a mistake, not a detail.
        for (key, given, used) in [
            ("owner", self.owner.is_some(), JoinAnswerKind::Owner),
            ("first", self.first.is_some(), JoinAnswerKind::First),
            ("names", !self.names.is_empty(), JoinAnswerKind::SameThing),
            ("tasks", !self.tasks.is_empty(), JoinAnswerKind::SameThing),
        ] {
            if given && self.answer != used {
                return Err(invalid(format!("`{key}` does not go with `{name}`")));
            }
        }
        if self.join.is_none() && self.answer != JoinAnswerKind::SameThing {
            return Err(invalid("`join` is missing: the key of the join to answer"));
        }
        if let Some(path) = &self.contract {
            let inside = !path.contains('\\')
                && !path.starts_with('~')
                && Path::new(path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
            if !inside {
                return Err(invalid(format!(
                    "`contract` must be a path inside the repo, without `..`, not {path}"
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// The join or busy file a request answers.
struct Subject {
    key: String,
    names: Vec<String>,
    sides: Vec<String>,
}

/// The edits of an answer: `(node id, edits, history line)`, the goal first.
struct Settlement {
    edits: Vec<(String, Vec<KeyEdit>, String)>,
    reason: Option<String>,
}

fn plan_settle(
    view: &View,
    goal_id: &str,
    request: &Request,
    ctx: &OpContext,
) -> Result<Settlement, ToolError> {
    let tree = view.tree();
    let (subject, steps) = subject(view, goal_id, request)?;
    if let Some(owner) = &request.owner {
        task_of_plan(tree, goal_id, "owner", owner)?;
    }
    let mut after: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, before) in &steps {
        after.entry(id).or_default().push(before);
    }

    let holder = lowest_goal(tree, &subject.sides)
        .ok_or_else(|| invalid("no goal is above all the sides"))?;
    let answer = JoinAnswer {
        key: subject.key,
        answer: request.answer,
        by: ctx.by.to_string(),
        at: stamp_now(ctx.now),
        names: subject.names,
        sides: sides_now(tree, &subject.sides),
        owner: request.owner.clone(),
        first: request.first.clone(),
        reason: request.reason.clone(),
        contract: request.contract.clone(),
        proof: request.proof.clone(),
    };

    let key = answer.key.as_str();
    let decided = request.owner.as_deref().or(request.first.as_deref());
    let line = format!(
        "answered join {key}: {}{}",
        tag(&request.answer),
        decided.map_or(String::new(), |id| format!(" {id}"))
    );
    let holder_node = &tree.node(holder).expect("a goal of the tree").node;
    let mut edits = vec![(
        holder.to_string(),
        vec![joins_edit(holder_node, key, Some(&answer))],
        line,
    )];
    // A new side can move the join to another goal; its old answer goes.
    for goal in tree.nodes().iter().map(|f| &f.node) {
        let same_plan = tree.root_of(&goal.node_id).map(|r| &r.node.node_id)
            == tree.root_of(holder).map(|r| &r.node.node_id);
        if same_plan && goal.node_id != holder && goal.joins.iter().any(|a| a.key == key) {
            let line = format!("the answer to join {key} moved to {holder}");
            edits.push((
                goal.node_id.clone(),
                vec![joins_edit(goal, key, None)],
                line,
            ));
        }
    }
    for (id, added) in after {
        let node = &tree.node(id).expect("a side of the join").node;
        let all = node
            .after
            .iter()
            .map(String::as_str)
            .chain(added.iter().copied());
        edits.push((
            id.to_string(),
            vec![KeyEdit::Set("after".into(), YamlOut::strs(all))],
            format!("after: added {} (join {key})", added.join(", ")),
        ));
    }
    Ok(Settlement {
        edits,
        reason: request.reason.clone(),
    })
}

/// What the request answers, and the `(node, after)` steps the answer adds.
fn subject(
    view: &View,
    goal_id: &str,
    request: &Request,
) -> Result<(Subject, Vec<(String, String)>), ToolError> {
    let key = request.join.as_deref();
    if let Some(warning) = warnings_of(view, goal_id)
        .into_iter()
        .find(|w| Some(w.key.as_str()) == key)
    {
        return warning_subject(request, warning).map(|s| (s, Vec::new()));
    }
    if let Some(busy) = busy_files_of(view, goal_id)
        .into_iter()
        .find(|b| Some(b.key.as_str()) == key)
    {
        check_fits(request, true)?;
        let steps = match request.answer {
            JoinAnswerKind::Order => busy.steps.as_slice(),
            _ => &[],
        };
        let steps = steps.iter().map(|s| (s.node_id.clone(), s.after.clone()));
        let subject = Subject {
            key: busy.key.clone(),
            names: vec![busy.file.clone()],
            sides: busy.tasks.clone(),
        };
        return Ok((subject, steps.collect()));
    }

    check_fits(request, false)?;
    if let Some(join) = joins_of(view, goal_id)
        .into_iter()
        .find(|j| Some(j.key.as_str()) == key)
    {
        if let Some(conflict) = &join.conflict {
            return Err(ToolError::new(
                "use_resolve",
                format!(
                    "{} is a conflict between {}; answer it with lambert.resolve",
                    join.key,
                    conflict.between.join(" and ")
                ),
            )
            .with("settle", settle_call(goal_id, join)));
        }
        let is_same_thing = request.answer == JoinAnswerKind::SameThing;
        if is_same_thing != (join.kind == JoinKind::SameThing) {
            return Err(invalid(if is_same_thing {
                format!(
                    "the answer `same_thing` is for names in two languages; {} takes owner, \
                     first or separate",
                    join.key
                )
            } else {
                format!("{} takes only the answer same_thing", join.key)
            }));
        }
        if !is_same_thing {
            let steps = match &request.first {
                Some(first) => steps_after(view, join, first)?,
                None => Vec::new(),
            };
            let subject = Subject {
                key: join.key.clone(),
                names: join.names.clone(),
                sides: join.sides.clone(),
            };
            return Ok((subject, steps));
        }
    }
    let new = (request.answer == JoinAnswerKind::SameThing)
        .then(|| same_thing(view.tree(), goal_id, request))
        .transpose()?;
    let no_such_join = || {
        ToolError::new(
            "no_such_join",
            format!("{goal_id} has no join {}", key.unwrap_or_default()),
        )
    };
    let new = new.ok_or_else(no_such_join)?;
    let root_id = view.tree().root_of(goal_id).map(|r| &r.node.node_id);
    let listed = |key: &str| {
        let of_plan = root_id.map(|root| joins_of(view, root)).unwrap_or_default();
        of_plan.into_iter().find(|j| j.key == key)
    };
    match key {
        None => match listed(&new.key) {
            Some(old) if old.sides != new.sides => Err(invalid(format!(
                "{} is answered already, for {}; pass it as `join` to replace that answer",
                old.key,
                old.sides.join(" and ")
            ))),
            _ => Ok((new, Vec::new())),
        },
        Some(key) if key == new.key => Ok((new, Vec::new())),
        // The sides of a join listed already may have moved to files in
        // another language since, which would change its key.
        Some(key) => {
            let old = listed(key).ok_or_else(no_such_join)?;
            if old.names != new.names {
                return Err(invalid(format!(
                    "{key} is about {}, not {}",
                    old.names.join(", "),
                    new.names.join(", ")
                )));
            }
            let key = key.to_string();
            Ok((Subject { key, ..new }, Vec::new()))
        }
    }
}

/// A warning takes the one answer that settles its kind.
fn warning_subject(request: &Request, warning: &Warning) -> Result<Subject, ToolError> {
    if request.answer != warning.settled_by() {
        return Err(invalid(format!(
            "the answer `{}` does not fit {}, which takes {}",
            tag(&request.answer),
            warning.key,
            tag(&warning.settled_by())
        )));
    }
    Ok(Subject {
        key: warning.key.clone(),
        names: warning.names.iter().map(|n| n.stored()).collect(),
        sides: warning.tasks.clone(),
    })
}

fn check_fits(request: &Request, busy: bool) -> Result<(), ToolError> {
    let is_dropped = request.answer == JoinAnswerKind::Dropped;
    if is_about_order(request.answer) == busy && !is_dropped {
        return Ok(());
    }
    Err(invalid(format!(
        "the answer `{}` does not fit {}",
        tag(&request.answer),
        if busy {
            "a busy file, which takes order or side_by_side"
        } else {
            "a join, which takes owner, first, separate or same_thing"
        }
    )))
}

/// The join a `same_thing` answer makes.
fn same_thing(tree: &Tree, goal_id: &str, request: &Request) -> Result<Subject, ToolError> {
    if request.names.is_empty() || request.tasks.len() < 2 {
        return Err(invalid(
            "the answer `same_thing` needs `names`, and `tasks` from both sides",
        ));
    }
    let tasks: Vec<&Node> = request
        .tasks
        .iter()
        .map(|id| task_of_plan(tree, goal_id, "tasks", id))
        .collect::<Result<_, _>>()?;
    if are_one_language(&tasks, &request.names) {
        return Err(invalid(
            "`tasks`: all of them are in one language; `same_thing` is for one thing in two",
        )
        .with("key", "tasks"));
    }
    Ok(Subject {
        key: same_thing_key(&tasks, &request.names),
        names: request.names.iter().cloned().collect(),
        sides: request.tasks.iter().cloned().collect(),
    })
}

/// The task `id`, if it is a live one in the plan of `goal_id`.
fn task_of_plan<'a>(
    tree: &'a Tree,
    goal_id: &str,
    key: &str,
    id: &str,
) -> Result<&'a Node, ToolError> {
    let refuse = |why: &str| Err(invalid(format!("`{key}`: {id} {why}")).with("key", key));
    let Some(node) = tree.node(id).map(|f| &f.node) else {
        return refuse("is not a node");
    };
    let root = |id: &str| tree.root_of(id).map(|r| &r.node.node_id);
    if node.grain != Grain::Task {
        return refuse("is a goal; name the task that does the work");
    }
    if root(id).is_none() || root(id) != root(goal_id) {
        return refuse("is in another plan");
    }
    if node.status == Status::Abandoned {
        return refuse("is abandoned");
    }
    if node.superseded_by.is_some() {
        return refuse("is superseded");
    }
    Ok(node)
}

/// What puts every other task of `join` after `first`: nothing for a task that
/// has started or waits for it already. One that is done is not in the way, even
/// if `first` waited for it.
fn steps_after(view: &View, join: &Join, first: &str) -> Result<Vec<(String, String)>, ToolError> {
    let tree = view.tree();
    if !join.sides.iter().any(|s| s == first) || !is_task(tree, first) {
        return Err(
            invalid(format!("`first`: {first} is not a task on this join")).with("key", "first"),
        );
    }
    let mut steps = Vec::new();
    for other in join
        .sides
        .iter()
        .filter(|s| *s != first && is_task(tree, s) && !is_done(view, s))
    {
        if tree.leads_to(first, &HashSet::from([other.as_str()])) {
            return Err(ToolError::new(
                "cycle",
                format!("{first} already waits for {other}, so {other} cannot wait for it"),
            ));
        }
        let started = latest_job(view.links(), other).is_some();
        if started || tree.leads_to(other, &HashSet::from([first])) {
            continue;
        }
        let parent = tree.node(other).and_then(|f| f.node.parent_id.as_deref());
        if !parent.is_some_and(|p| tree.may_wait_for(other, p, first)) {
            return Err(refused_after(first));
        }
        steps.push((other.clone(), first.to_string()));
    }
    Ok(steps)
}

impl Settlement {
    fn into_changeset(
        self,
        view: &View,
        ctx: &OpContext,
    ) -> Result<(Changeset, Vec<HistoryEntry>), ToolError> {
        let mut changeset = Changeset::default();
        let mut history = Vec::new();
        for (id, edits, line) in self.edits {
            let (Some(path), Some(sha)) = (view.path_of(&id), view.sha256_of(&id)) else {
                return Err(ToolError::new("not_found", format!("no node {id}")));
            };
            changeset.ops.push(FileOp::Edit {
                path: path.to_path_buf(),
                read_sha256: sha.to_string(),
                edits,
            });
            let mut entry = HistoryEntry::new(ctx.now, id, ctx.by, line);
            entry.reason.clone_from(&self.reason);
            history.push(entry);
        }
        set_updated_today(&mut changeset, ctx.now);
        Ok((changeset, history))
    }
}

// ---------------------------------------------------------------------------
// The stored entry
// ---------------------------------------------------------------------------

/// `goal`'s answers with the one for `key` replaced by `new`, or removed.
fn joins_edit(goal: &Node, key: &str, new: Option<&JoinAnswer>) -> KeyEdit {
    let kept = goal.joins.iter().filter(|a| a.key != key);
    let all: Vec<YamlOut> = kept.chain(new).map(answer_yaml).collect();
    if all.is_empty() {
        KeyEdit::Remove("joins".into())
    } else {
        KeyEdit::Set("joins".into(), YamlOut::List(all))
    }
}

fn answer_yaml(a: &JoinAnswer) -> YamlOut {
    let map = |pairs: Vec<(&str, YamlOut)>| {
        YamlOut::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    };
    let sides = a.sides.iter().map(|s| {
        map(vec![
            ("node_id", YamlOut::str(&s.node_id)),
            ("hash", YamlOut::str(&s.hash)),
        ])
    });
    let mut pairs = vec![
        ("key", YamlOut::str(&a.key)),
        ("answer", YamlOut::str(tag(&a.answer))),
        ("by", YamlOut::str(&a.by)),
        ("at", stamp_yaml(&a.at)),
        ("names", YamlOut::strs(&a.names)),
        ("sides", YamlOut::List(sides.collect())),
    ];
    for (key, text) in [
        ("owner", &a.owner),
        ("first", &a.first),
        ("reason", &a.reason),
        ("contract", &a.contract),
        ("proof", &a.proof),
    ] {
        pairs.extend(text.as_ref().map(|t| (key, YamlOut::str(t))));
    }
    map(pairs)
}

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new("invalid_args", detail)
}

/// A value as the string its file spells it.
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}
