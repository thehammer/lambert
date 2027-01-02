//! The input schema of each of the 17 `lambert.*` tools.
//!
//! One function per tool, in [`NAMES`](super::NAMES) order. Every schema is a
//! JSON Schema object with `additionalProperties: false`.

use serde_json::{json, Value};

use super::NAMES;

/// A tool's name, description and input schema, as the host publishes it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

/// The 17 descriptors, in [`NAMES`] order.
pub fn descriptors() -> Vec<OpDescriptor> {
    let all: [(&'static str, Value); 17] = [
        (
            "Lists nodes as board rows, filtered by status, grain, tag or priority. Closed nodes are hidden unless asked for.",
            list(),
        ),
        (
            "Returns one node with its computed status, links and children. Optionally includes ancestor context and the body.",
            get(),
        ),
        (
            "Creates a child node under a parent, or a root node at a path.",
            node_create(),
        ),
        (
            "Changes fields of a node. Status moves that the tree computes need a reason or force.",
            node_update(),
        ),
        (
            "Links a node to a Mother job, a pull request or a plan document.",
            node_link(),
        ),
        (
            "Removes a link between a node and a Mother job, a pull request or a plan document.",
            node_unlink(),
        ),
        ("Registers an existing markdown file as a node.", register()),
        (
            "Proposes, applies or undoes the backfill of nodes from existing plans. Without apply or undo it only proposes.",
            backfill(),
        ),
        (
            "Frames a node into children with the host's framer. Runs asynchronously.",
            frame(),
        ),
        (
            "Shows the conflicts among a goal's children: shared files, interfaces and semantic overlaps.",
            conflicts(),
        ),
        (
            "Resolves a conflict between two nodes by ordering, merging, a resolution node, acceptance or a recorded semantic note.",
            resolve(),
        ),
        (
            "Returns the session lineage of a node: its sessions and summaries, optionally expanded.",
            lineage(),
        ),
        (
            "Returns events from one session's log, optionally filtered by type and starting at an index.",
            session_log(),
        ),
        (
            "Summarizes a node's lineage up to an event. Runs asynchronously.",
            summarize_lineage(),
        ),
        (
            "Writes the job plan file for a ready task and links it to the node. Only works on a ready task. Does not start a job.",
            job_plan(),
        ),
        (
            "Lists the joins of a goal: where tasks beneath it rely on each other, who makes and connects what, and the call that settles each. Also lists files many tasks touch, with a proposed order.",
            joins(),
        ),
        (
            "Answers one join, or accepts or declines the proposed order of a busy file. Held tasks become ready once every join they are on is answered.",
            join_settle(),
        ),
    ];
    NAMES
        .iter()
        .zip(all)
        .map(|(name, (description, input_schema))| OpDescriptor {
            name,
            description,
            input_schema,
        })
        .collect()
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn one_or_many_strings() -> Value {
    json!({ "anyOf": [
        { "type": "string" },
        { "type": "array", "items": { "type": "string" } },
    ] })
}

fn depth() -> Value {
    json!({ "anyOf": [
        { "type": "integer", "minimum": 0 },
        { "const": "all" },
    ] })
}

fn list() -> Value {
    object(
        json!({
            "status": one_or_many_strings(),
            "grain": { "type": "string" },
            "tag": { "type": "string" },
            "priority": one_or_many_strings(),
            "blocked_on_operator": { "type": "boolean" },
            "include_closed": { "type": "boolean" },
            "depth": depth(),
            "flat": { "type": "boolean" },
        }),
        &[],
    )
}

fn get() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "include_context": { "type": "boolean" },
            "include_body": { "type": "boolean" },
            "depth": depth(),
        }),
        &["node_id"],
    )
}

fn node_create() -> Value {
    object(
        json!({
            // Child node.
            "parent_id": { "type": "string" },
            "node_id": { "type": "string" },
            "title": { "type": "string" },
            "grain": { "type": "string" },
            "body": { "type": "string" },
            "approach": {
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "commits_to": { "type": "array", "items": { "type": "string" } },
                    "touches": { "type": "array", "items": { "type": "string" } },
                    "interfaces": {
                        "type": "object",
                        "properties": {
                            "changes": { "type": "array", "items": { "type": "string" } },
                            "uses": { "type": "array", "items": { "type": "string" } },
                            "creates": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Names this task makes that do not exist yet.",
                            },
                        },
                        "additionalProperties": false,
                    },
                    "constraints_read": { "type": "array", "items": { "type": "string" } },
                    "committed_at": { "type": "string" },
                    "estimated_lines": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Estimated production lines changed; 0 is not estimated.",
                    },
                },
                "additionalProperties": false,
            },
            "done_when": { "type": "string" },
            "after": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Ids this node waits for: siblings, or tasks elsewhere under the same root.",
            },
            "framer_mode": { "type": "string" },
            "blocked_on": { "type": "array", "items": { "type": "string" } },
            "blocked_reason": { "type": "string" },
            "for_join": {
                "type": "string",
                "description": "Tasks only: the key of the join this extra task exists to settle or prove. \
                    A plan may have few of these; prefer a check in an existing task.",
            },
            // Root node.
            "path": { "type": "string" },
            "status": { "type": "string" },
            "priority": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
        }),
        &[],
    )
}

fn node_update() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "title": { "type": "string" },
            "grain": { "type": "string" },
            "status": { "type": "string" },
            "after": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Ids this node waits for: siblings, or tasks elsewhere under the same root.",
            },
            "blocked_on": {
                "type": ["string", "array", "null"],
                "items": { "type": "string" },
            },
            "blocked_reason": { "type": ["string", "null"] },
            "approach": {
                "type": "object",
                "description": "Replaces the approach. Takes `estimated_lines` and `interfaces.creates` \
                    as node_create does; leaving either out keeps the stored value, `0` or `[]` clears it.",
            },
            "done_when": { "type": "string" },
            "framer_mode": { "type": "string" },
            "superseded_by": { "type": ["string", "null"] },
            "priority": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "for_join": {
                "type": ["string", "null"],
                "description": "Tasks only: the key of the join this extra task exists for, as in node_create.",
            },
            "reason": { "type": "string" },
            "force": { "type": "boolean" },
            "requirements_revised": {
                "type": "object",
                "properties": { "description": { "type": "string" } },
                "required": ["description"],
                "additionalProperties": false,
            },
        }),
        &["node_id"],
    )
}

fn link_properties() -> Value {
    json!({
        "node_id": { "type": "string" },
        "mother_job": { "type": "string" },
        "pr": { "type": "string" },
        "plan_doc": { "type": "string" },
    })
}

fn node_link() -> Value {
    object(link_properties(), &["node_id"])
}

fn node_unlink() -> Value {
    object(link_properties(), &["node_id"])
}

fn register() -> Value {
    object(json!({ "path": { "type": "string" } }), &["path"])
}

fn backfill() -> Value {
    object(
        json!({
            "apply": { "type": "boolean" },
            "overrides": { "type": "object" },
            "undo": { "type": "string" },
            "open_phrases": { "type": "array", "items": { "type": "string" } },
        }),
        &[],
    )
}

fn frame() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "depth": { "anyOf": [
                { "type": "integer", "minimum": 1 },
                { "const": "all" },
            ] },
            "apply": { "type": "string" },
            "apply_immediately": { "type": "boolean" },
        }),
        &["node_id"],
    )
}

fn conflicts() -> Value {
    object(json!({ "node_id": { "type": "string" } }), &["node_id"])
}

fn resolve() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "between": { "type": "array", "items": { "type": "string" } },
            "kind": { "type": "string" },
            "conflict": { "type": "string" },
            "first": { "type": "string" },
            "reason": { "type": "string" },
            "detail": { "type": "string" },
            "new_node": {
                "type": "object",
                "description": "The node to create. Its `approach` takes `estimated_lines` and \
                    `interfaces.creates` as node_create does.",
            },
        }),
        &["node_id"],
    )
}

fn lineage() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "expand": { "type": "boolean" },
        }),
        &["node_id"],
    )
}

fn session_log() -> Value {
    object(
        json!({
            "session_id": { "type": "string" },
            "event_types": { "type": "array", "items": { "type": "string" } },
            "from_index": { "type": "integer", "minimum": 0 },
        }),
        &["session_id"],
    )
}

fn summarize_lineage() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "through_event": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "event_index": { "type": "integer", "minimum": 0 },
                },
                "required": ["session_id", "event_index"],
                "additionalProperties": false,
            },
        }),
        &["node_id"],
    )
}

fn job_plan() -> Value {
    object(
        json!({
            "node_id": { "type": "string" },
            "repo": { "type": "string" },
            "base": { "type": "string" },
            "overwrite": { "type": "boolean" },
        }),
        &["node_id"],
    )
}

fn joins() -> Value {
    object(
        json!({
            "node_id": { "type": "string", "description": "A goal." },
            "include_answered": { "type": "boolean" },
        }),
        &["node_id"],
    )
}

fn join_settle() -> Value {
    let strings = json!({ "type": "array", "items": { "type": "string" } });
    object(
        json!({
            "node_id": { "type": "string", "description": "A goal the join is listed for." },
            "join": {
                "type": "string",
                "description": "The join's key, from lambert.joins. Left out for a new `same_thing`.",
            },
            "answer": {
                "type": "string",
                "description": "owner (needs `owner`), first (needs `first`), separate (needs `reason`), \
                    same_thing (needs `names` and `tasks`), or, for a busy file, order or \
                    side_by_side (needs `reason`). A pull request warning takes separate, or, \
                    for a name that never appeared, dropped (both need `reason`).",
            },
            "owner": { "type": "string", "description": "The task that makes or connects it." },
            "first": { "type": "string", "description": "The task the others wait for." },
            "reason": { "type": "string" },
            "names": strings,
            "tasks": strings,
            "contract": {
                "type": "string",
                "description": "Path, inside the repo, of a test file both sides test against.",
            },
            "proof": { "type": "string", "description": "What proves the join works." },
        }),
        &["node_id", "answer"],
    )
}
