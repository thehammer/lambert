//! `lambert.resolve`: resolve a conflict between two siblings, or record a
//! semantic conflict the framer missed.
//!
//! The effects are computed by [`crate::resolve::plan`] on a fresh view inside
//! [`Engine::write`], turned into one [`Changeset`] (applied all or none) and
//! answered with the parent's conflict report, as `lambert.conflicts` does.

use chrono::{DateTime, NaiveDate, Utc};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};

use super::{target, OpContext, ToolError};
use crate::conflicts::conflicts;
use crate::editor::{FrontMatterText, YamlOut};
use crate::engine::{set_updated_today, Engine, View};
use crate::history::HistoryEntry;
use crate::resolve::{plan, NewNode, ResolutionPlan, ResolveError, ResolveKind, ResolveRequest};
use crate::scan::Repository;
use crate::schema::{Approach, ConflictKind, Grain, Interfaces, Node, Pick, Stamp};
use crate::sources::LinkSources;
use crate::write::{Changeset, FileOp};

pub(super) fn resolve(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let goal_id = args["node_id"].as_str().unwrap_or_default().to_string();
    let request = parse_request(args, ctx.now)?;

    let mut touched: Vec<String> = Vec::new();
    let view = engine.write(sources, |view| {
        let file = target(view, &goal_id)?;
        if file.node.grain == Grain::Task {
            return Err(ToolError::new(
                "not_a_goal",
                format!("{goal_id} is a task; only a goal has children to collide"),
            ));
        }
        let resolution = plan(view.tree(), ctx.now, &goal_id, &request).map_err(tool_error)?;
        let root_id = view
            .tree()
            .root_of(&goal_id)
            .map_or_else(|| goal_id.clone(), |r| r.node.node_id.clone());
        let repo = Repository::new(engine.root().to_path_buf());
        let mut changeset = plan_to_changeset(view, &repo, &root_id, &resolution)?;
        set_updated_today(&mut changeset, ctx.now);
        let entries = history_entries(&request, &resolution, &ctx);
        touched = changeset_ids(&resolution);
        Ok((changeset, entries))
    })?;

    let report = conflicts(view.tree(), &goal_id);
    let mut out = serde_json::to_value(&report).expect("the conflict report serializes");
    out["changed"] = json!(touched);
    Ok(out)
}

/// The ids of the nodes a plan creates, then those it edits.
fn changeset_ids(resolution: &ResolutionPlan) -> Vec<String> {
    let created = resolution.creates.iter().map(|(id, _, _)| id.clone());
    created
        .chain(resolution.edits.iter().map(|(id, _)| id.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Plan to changeset
// ---------------------------------------------------------------------------

fn plan_to_changeset(
    view: &View,
    repo: &Repository,
    root_id: &str,
    resolution: &ResolutionPlan,
) -> Result<Changeset, ToolError> {
    let mut ops = Vec::new();
    for (id, node, body) in &resolution.creates {
        ops.push(FileOp::Create {
            path: repo.child_path(root_id, id),
            bytes: node_file_bytes(node, body),
        });
    }
    for (id, edits) in &resolution.edits {
        let (Some(path), Some(sha)) = (view.path_of(id), view.sha256_of(id)) else {
            return Err(ToolError::new("not_found", format!("no node {id}")));
        };
        ops.push(FileOp::Edit {
            path: path.to_path_buf(),
            read_sha256: sha.to_string(),
            edits: edits.clone(),
        });
    }
    Ok(Changeset { ops })
}

/// A new node file: its front matter, then its body.
fn node_file_bytes(node: &Node, body: &str) -> Vec<u8> {
    let Value::Object(fields) = serde_json::to_value(node).expect("a node serializes") else {
        unreachable!("a node serializes to an object");
    };
    let mut text = FrontMatterText::new("");
    for (key, value) in fields {
        if value.is_null() || value.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        let out = match key.as_str() {
            "created" | "updated" => value
                .as_str()
                .and_then(|s| s.parse::<NaiveDate>().ok())
                .map_or_else(|| yaml(&value), YamlOut::Date),
            _ => yaml(&value),
        };
        text.set(&key, &out);
    }
    let mut out = String::from("---\n");
    out.push_str(&text.render());
    out.push_str("---\n");
    out.push_str(body);
    out.into_bytes()
}

fn yaml(value: &Value) -> YamlOut {
    match value {
        Value::Null => YamlOut::Null,
        Value::Bool(b) => YamlOut::Bool(*b),
        Value::Number(n) => n.as_i64().map_or(YamlOut::Null, YamlOut::Int),
        Value::String(s) => YamlOut::str(s.as_str()),
        Value::Array(items) => YamlOut::List(items.iter().map(yaml).collect()),
        Value::Object(map) => YamlOut::Map(
            map.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), yaml(v)))
                .collect(),
        ),
    }
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

fn history_entries(
    request: &ResolveRequest,
    resolution: &ResolutionPlan,
    ctx: &OpContext,
) -> Vec<HistoryEntry> {
    let kind = serde_json::to_value(request.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    let conflict_kinds: Vec<&str> = resolution
        .resolved
        .iter()
        .map(|k| match k {
            ConflictKind::File => "file",
            ConflictKind::Interface => "interface",
            ConflictKind::Semantic => "semantic",
        })
        .collect();
    let touched = resolution
        .edits
        .iter()
        .map(|(id, _)| id.as_str())
        .chain(resolution.creates.iter().map(|(id, _, _)| id.as_str()));
    touched
        .map(|id| {
            let other = request
                .between
                .iter()
                .find(|b| b.as_str() != id)
                .map_or_else(|| request.between.join(" and "), Clone::clone);
            let change = if request.kind == ResolveKind::RecordSemantic {
                format!("recorded semantic conflict with {other}")
            } else {
                format!(
                    "resolved {kind} conflict with {other} ({})",
                    conflict_kinds.join(", ")
                )
            };
            HistoryEntry::new(ctx.now, id, ctx.by, change)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new("invalid_args", detail)
}

fn tool_error(e: ResolveError) -> ToolError {
    let code = match e.code {
        "invalid_request" => "invalid_args",
        "no_such_conflict" => "no_such_conflict",
        "accept_not_allowed" => "accept_not_allowed",
        "approach_required" => "approach_required",
        "already_started" => "already_started",
        "cycle" => "cycle",
        "not_trivial" => "not_trivial",
        "duplicate_node_id" => "duplicate_node_id",
        _ => "invalid_args",
    };
    let mut err = ToolError::new(code, e.detail);
    if let Some(failed) = e.failed {
        err = err.with("failed", failed);
    }
    err
}

fn parse_request(args: &Value, now: DateTime<Utc>) -> Result<ResolveRequest, ToolError> {
    let between = match args.get("between").and_then(Value::as_array) {
        Some(ids) if ids.len() == 2 => {
            let id = |v: &Value| v.as_str().map(str::to_string);
            match (id(&ids[0]), id(&ids[1])) {
                (Some(a), Some(b)) => [a, b],
                _ => return Err(invalid("`between` must be two node ids")),
            }
        }
        _ => return Err(invalid("`between` must be two node ids")),
    };
    let kind = enum_arg::<ResolveKind>(args, "kind")?
        .ok_or_else(|| invalid("missing required argument `kind`"))?;
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    Ok(ResolveRequest {
        between,
        kind,
        conflict: enum_arg::<ConflictKind>(args, "conflict")?,
        first: text("first"),
        reason: text("reason"),
        detail: text("detail"),
        new_node: args
            .get("new_node")
            .map(|v| parse_new_node(v, now))
            .transpose()?,
    })
}

fn enum_arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, ToolError> {
    args.get(key)
        .map(|v| {
            serde_json::from_value(v.clone())
                .map_err(|_| invalid(format!("argument `{key}` has an unknown value {v}")))
        })
        .transpose()
}

fn parse_new_node(value: &Value, now: DateTime<Utc>) -> Result<NewNode, ToolError> {
    let obj = value.as_object().expect("the descriptor says object");
    for key in obj.keys() {
        if !["node_id", "title", "grain", "body", "approach", "done_when"].contains(&key.as_str()) {
            return Err(invalid(format!("unknown `new_node` field `{key}`")));
        }
    }
    let string = |key: &str| -> Result<Option<String>, ToolError> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(invalid(format!("`new_node.{key}` must be a string"))),
        }
    };
    let required =
        |key: &str| string(key)?.ok_or_else(|| invalid(format!("`new_node` needs `{key}`")));
    let grain = serde_json::from_value(Value::String(required("grain")?))
        .map_err(|_| invalid("`new_node.grain` must be goal or task"))?;
    Ok(NewNode {
        node_id: required("node_id")?,
        title: required("title")?,
        grain,
        body: string("body")?,
        approach: obj
            .get("approach")
            .filter(|v| !v.is_null())
            .map(|v| parse_approach(v, now))
            .transpose()?,
        done_when: string("done_when")?,
    })
}

fn parse_approach(value: &Value, now: DateTime<Utc>) -> Result<Approach, ToolError> {
    let bad = |what: &str| invalid(format!("`new_node.approach` {what}"));
    let obj = value.as_object().ok_or_else(|| bad("must be an object"))?;
    let strings = |obj: &Map<String, Value>, key: &str| -> Result<Vec<String>, ToolError> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| bad(&format!("`{key}` must be a list of strings")))
                })
                .collect(),
            Some(_) => Err(bad(&format!("`{key}` must be a list of strings"))),
        }
    };
    let text = |obj: &Map<String, Value>, key: &str| -> Result<String, ToolError> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| bad(&format!("needs a string `{key}`")))
    };
    let stamp = |obj: &Map<String, Value>| -> Result<Stamp, ToolError> {
        match obj.get("at").or_else(|| obj.get("committed_at")) {
            None | Some(Value::Null) => Ok(Stamp::At(
                crate::clock::rfc3339_central(now)
                    .parse()
                    .expect("the clock renders RFC 3339"),
            )),
            Some(Value::String(s)) => s
                .parse::<NaiveDate>()
                .map(Stamp::Date)
                .or_else(|_| s.parse().map(Stamp::At))
                .map_err(|_| bad("has a timestamp that is neither a date nor RFC 3339")),
            Some(_) => Err(bad("has a timestamp that is not a string")),
        }
    };
    let interfaces = match obj.get("interfaces").and_then(Value::as_object) {
        Some(i) => Interfaces {
            changes: strings(i, "changes")?,
            uses: strings(i, "uses")?,
        },
        None => Interfaces {
            changes: Vec::new(),
            uses: Vec::new(),
        },
    };
    let picks = match obj.get("pick_reason") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|p| {
                let p = p
                    .as_object()
                    .ok_or_else(|| bad("`pick_reason` holds objects"))?;
                Ok(Pick {
                    question: text(p, "question")?,
                    chose: text(p, "chose")?,
                    rejected: strings(p, "rejected")?,
                    reason: text(p, "reason")?,
                    at: stamp(p)?,
                })
            })
            .collect::<Result<_, ToolError>>()?,
        Some(_) => return Err(bad("`pick_reason` must be a list")),
    };
    Ok(Approach {
        summary: text(obj, "summary")?,
        commits_to: strings(obj, "commits_to")?,
        touches: strings(obj, "touches")?,
        interfaces,
        constraints_read: strings(obj, "constraints_read")?,
        committed_at: stamp(obj)?,
        pick_reason: picks,
        estimated_lines: 0,
    })
}
