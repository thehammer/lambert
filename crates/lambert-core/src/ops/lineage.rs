//! `lambert.lineage` and `lambert.session_log`: the read side of the
//! transcript event log.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::{target, ToolError};
use crate::engine::{Engine, View};
use crate::events::schema::{Event, EventType};
use crate::events::store::{Chain, ChainEntry, EventStoreError};
use crate::schema::Node;
use crate::sources::LinkSources;

const EVENT_TYPES: [(&str, EventType); 8] = [
    ("node_created", EventType::NodeCreated),
    ("node_decomposed", EventType::NodeDecomposed),
    ("conflict_detected", EventType::ConflictDetected),
    ("question_raised", EventType::QuestionRaised),
    ("question_answered", EventType::QuestionAnswered),
    ("approach_committed", EventType::ApproachCommitted),
    ("requirements_revised", EventType::RequirementsRevised),
    ("lineage_summary_created", EventType::LineageSummaryCreated),
];

/// `lambert.lineage { node_id, expand? }`.
pub(super) fn lineage(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
) -> Result<Value, ToolError> {
    let node_id = args["node_id"].as_str().unwrap_or_default();
    let expand = args.get("expand").and_then(Value::as_bool).unwrap_or(false);
    let view = engine.read_view(sources).map_err(ToolError::from)?;
    let target_file = target(&view, node_id)?;
    let nodes = node_map(&view);
    let node = nodes
        .get(&target_file.node.node_id)
        .unwrap_or(&target_file.node);

    // Each missing session is cleared from the map and the walk retried, so a
    // deleted log leaves a partial chain instead of nothing.
    let mut walk = nodes.clone();
    let mut missing: Vec<String> = Vec::new();
    let chain = loop {
        let from = walk.get(&node.node_id).unwrap_or(node).clone();
        match engine
            .events()
            .lineage_chain(&from, &walk, engine.summaries(), expand)
        {
            Ok(chain) => break chain,
            Err(EventStoreError::SessionNotFound(session)) if !missing.contains(&session) => {
                for n in walk.values_mut() {
                    if n.lineage.as_ref().is_some_and(|l| l.session_id == session) {
                        n.lineage = None;
                    }
                }
                missing.push(session);
            }
            Err(e) => return Err(store_error(e)),
        }
    };

    let path = path_to_root(node, &nodes);
    let mut out = Map::new();
    out.insert("node_id".into(), json!(node.node_id));
    out.insert(
        "chain".into(),
        Value::Array(reshape(&path, &chain, &missing)),
    );
    out.insert("total_events".into(), json!(chain.total_events));
    out.insert("epochs".into(), json!(chain.epochs));
    if !missing.is_empty() {
        out.insert("error".into(), json!("session_not_found"));
        out.insert(
            "detail".into(),
            json!(format!("session log missing: {}", missing.join(", "))),
        );
        out.insert("missing_sessions".into(), json!(missing));
    }
    Ok(Value::Object(out))
}

/// `lambert.session_log { session_id, event_types?, from_index? }`.
pub(super) fn session_log(engine: &Engine, args: &Value) -> Result<Value, ToolError> {
    let session_id = args["session_id"].as_str().unwrap_or_default();
    let from_index = args.get("from_index").and_then(Value::as_u64);
    let types = match args.get("event_types").and_then(Value::as_array) {
        None => None,
        Some(names) => {
            let mut types = HashSet::new();
            for name in names {
                let name = name.as_str().unwrap_or_default();
                let Some(t) = parse_event_type(name) else {
                    return Err(ToolError::new(
                        "invalid_args",
                        format!("unknown event type `{name}`"),
                    )
                    .with("key", "event_types"));
                };
                types.insert(t);
            }
            Some(types)
        }
    };
    let events = engine
        .events()
        .read_session(session_id)
        .map_err(store_error)?;
    let events: Vec<Value> = events
        .iter()
        .filter(|e| from_index.is_none_or(|from| e.index >= from))
        .filter(|e| types.as_ref().is_none_or(|t| t.contains(&e.event_type)))
        .map(|e| {
            json!({
                "session_id": e.session_id,
                "index": e.index,
                "event_type": type_name(e.event_type),
                "payload": e.payload,
                "timestamp": e.timestamp,
            })
        })
        .collect();
    Ok(json!({
        "session_id": session_id,
        "event_count": events.len(),
        "events": events,
    }))
}

fn node_map(view: &View) -> HashMap<String, Node> {
    view.tree()
        .nodes()
        .iter()
        .map(|f| (f.node.node_id.clone(), f.node.clone()))
        .collect()
}

/// The node and its ancestors, oldest (root) first.
fn path_to_root<'a>(node: &'a Node, nodes: &'a HashMap<String, Node>) -> Vec<&'a Node> {
    let mut path = vec![node];
    let mut seen: HashSet<&str> = HashSet::from([node.node_id.as_str()]);
    let mut current = node;
    while let Some(parent) = current.parent_id.as_ref().and_then(|p| nodes.get(p)) {
        if !seen.insert(parent.node_id.as_str()) {
            break;
        }
        path.push(parent);
        current = parent;
    }
    path.reverse();
    path
}

fn store_error(err: EventStoreError) -> ToolError {
    match err {
        EventStoreError::SessionNotFound(id) => {
            ToolError::new("session_not_found", format!("no session {id}"))
        }
        EventStoreError::InvalidId(id) => {
            ToolError::new("invalid_args", format!("invalid session id `{id}`"))
                .with("key", "session_id")
        }
        EventStoreError::Io(e) => ToolError::new("store_unavailable", e.to_string()),
        EventStoreError::Json(e) => ToolError::new("store_unavailable", e.to_string()),
    }
}

fn type_name(t: EventType) -> &'static str {
    EVENT_TYPES
        .iter()
        .find(|(_, candidate)| *candidate == t)
        .map_or("unknown", |(name, _)| name)
}

/// The snake_case wire name, or the stored variant name.
fn parse_event_type(name: &str) -> Option<EventType> {
    EVENT_TYPES
        .iter()
        .find(|(snake, t)| *snake == name || format!("{t:?}") == name)
        .map(|(_, t)| *t)
}

/// Events that explain a node's creation, as opposed to its siblings' or the
/// log's own bookkeeping.
fn explains(t: EventType) -> bool {
    matches!(
        t,
        EventType::NodeDecomposed
            | EventType::ConflictDetected
            | EventType::QuestionRaised
            | EventType::QuestionAnswered
            | EventType::ApproachCommitted
    )
}

/// Reshapes L-EV's flat, oldest-first chain into the PRD's entries: one per
/// node on `path` (oldest first), summaries and epoch markers in place,
/// returned from the target node up to the root.
///
/// Nodes with no usable lineage (hand-created, or their session is in
/// `missing`) keep their place in path order, just before the next node whose
/// creation event the chain does hold.
fn reshape(path: &[&Node], chain: &Chain, missing: &[String]) -> Vec<Value> {
    let mut anchors: HashMap<(&str, u64), usize> = HashMap::new();
    let mut anchorless: Vec<(usize, Value)> = Vec::new();
    for (i, node) in path.iter().enumerate() {
        match &node.lineage {
            Some(l) if !missing.contains(&l.session_id) => {
                anchors.insert((l.session_id.as_str(), l.event_index), i);
            }
            Some(l) => anchorless.push((
                i,
                json!({
                    "node_id": node.node_id,
                    "lineage": lineage_json(node),
                    "event": null,
                    "context_events": [],
                    "missing_session": l.session_id,
                }),
            )),
            None => anchorless.push((
                i,
                json!({
                    "node_id": node.node_id,
                    "lineage": null,
                    "event": null,
                    "context_events": [],
                }),
            )),
        }
    }

    let mut out: Vec<Value> = Vec::new();
    let mut pending: HashMap<&str, Vec<&Event>> = HashMap::new();
    for entry in &chain.entries {
        match entry {
            ChainEntry::Event(event) => {
                let key = (event.session_id.as_str(), event.index);
                if let Some(&i) = anchors.get(&key) {
                    out.extend(
                        anchorless
                            .iter()
                            .filter(|(j, _)| *j < i)
                            .map(|(_, v)| v.clone()),
                    );
                    anchorless.retain(|(j, _)| *j > i);
                    let context: Vec<Value> = pending
                        .remove(event.session_id.as_str())
                        .unwrap_or_default()
                        .iter()
                        .map(|e| {
                            json!({
                                "index": e.index,
                                "event_type": type_name(e.event_type),
                                "payload": e.payload,
                            })
                        })
                        .collect();
                    out.push(json!({
                        "node_id": path[i].node_id,
                        "lineage": lineage_json(path[i]),
                        "event": {
                            "event_type": type_name(event.event_type),
                            "timestamp": event.timestamp,
                            "payload": event.payload,
                        },
                        "context_events": context,
                    }));
                } else if explains(event.event_type) {
                    pending
                        .entry(event.session_id.as_str())
                        .or_default()
                        .push(event);
                }
            }
            ChainEntry::Summary(s) => out.push(json!({
                "summary": s.content,
                "summary_id": s.summary_id,
                "covers_from": s.covers_from,
                "covers_through": s.covers_through,
                "covers_epochs": s.covers_epochs,
                "lineage": s.lineage,
            })),
            ChainEntry::EpochBoundary {
                epoch,
                change_summary,
                at,
            } => out.push(json!({
                "marker": "epoch_boundary",
                "epoch": epoch,
                "description": change_summary,
                "at": at,
            })),
        }
    }
    out.extend(anchorless.into_iter().map(|(_, v)| v));
    out.reverse();
    out
}

fn lineage_json(node: &Node) -> Value {
    match &node.lineage {
        Some(l) => json!({
            "session_id": l.session_id,
            "event_index": l.event_index,
            "epoch": l.epoch,
        }),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::schema::EventRef;
    use crate::events::summarize::Summary;
    use crate::schema::{Grain, Lineage, Status};
    use chrono::{NaiveDate, TimeZone, Utc};

    fn node(id: &str, parent: Option<&str>, lineage: Option<(&str, u64)>) -> Node {
        let day = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        Node {
            node_id: id.to_string(),
            title: id.to_string(),
            grain: Grain::Goal,
            status: Status::Framing,
            parent_id: parent.map(str::to_string),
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
            lineage: lineage.map(|(s, i)| Lineage {
                session_id: s.to_string(),
                event_index: i,
                epoch: 0,
            }),
            superseded_by: None,
            mother_jobs: Vec::new(),
            prs: Vec::new(),
            plan_docs: Vec::new(),
            priority: None,
            tags: Vec::new(),
            created: day,
            updated: day,
        }
    }

    fn ev(session: &str, index: u64, t: EventType) -> ChainEntry {
        ChainEntry::Event(Event {
            session_id: session.into(),
            index,
            event_type: t,
            payload: json!({ "i": index }),
            timestamp: Utc
                .with_ymd_and_hms(2026, 1, 1, 0, 0, index as u32)
                .unwrap(),
        })
    }

    fn chain(entries: Vec<ChainEntry>) -> Chain {
        Chain {
            total_events: entries.len() as u64,
            entries,
            epochs: vec![],
        }
    }

    #[test]
    fn entries_run_from_the_target_up_to_the_root() {
        let (r, c) = (
            node("r", None, Some(("s", 0))),
            node("r.a", Some("r"), Some(("s", 2))),
        );
        let chain = chain(vec![
            ev("s", 0, EventType::NodeCreated),
            ev("s", 1, EventType::NodeDecomposed),
            ev("s", 2, EventType::NodeCreated),
        ]);
        let out = reshape(&[&r, &c], &chain, &[]);
        assert_eq!(out[0]["node_id"], "r.a");
        assert_eq!(out[0]["context_events"][0]["index"], 1);
        assert_eq!(out[1]["node_id"], "r");
        assert_eq!(out[1]["context_events"], json!([]));
    }

    #[test]
    fn a_node_without_lineage_keeps_its_path_position() {
        let (r, m, c) = (
            node("r", None, Some(("s", 0))),
            node("r.m", Some("r"), None),
            node("r.m.c", Some("r.m"), Some(("s", 1))),
        );
        let chain = chain(vec![
            ev("s", 0, EventType::NodeCreated),
            ev("s", 1, EventType::NodeCreated),
        ]);
        let ids: Vec<_> = reshape(&[&r, &m, &c], &chain, &[])
            .iter()
            .map(|v| v["node_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["r.m.c", "r.m", "r"]);
    }

    #[test]
    fn a_missing_session_marks_its_nodes() {
        let r = node("r", None, Some(("gone", 0)));
        let out = reshape(&[&r], &chain(vec![]), &["gone".to_string()]);
        assert_eq!(out[0]["missing_session"], "gone");
        assert_eq!(out[0]["event"], Value::Null);
    }

    #[test]
    fn a_summary_replaces_the_nodes_it_covers_and_a_marker_sits_in_place() {
        let (r, c) = (
            node("r", None, Some(("s", 0))),
            node("r.a", Some("r"), Some(("t", 1))),
        );
        let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let r_ref = EventRef {
            session_id: "s".into(),
            event_index: 0,
        };
        let chain = chain(vec![
            ChainEntry::Summary(Summary {
                summary_id: "sum".into(),
                covers_from: r_ref.clone(),
                covers_through: r_ref.clone(),
                covers_epochs: vec![0],
                content: "early".into(),
                created_at: at,
                node_id: "r.a".into(),
                lineage: r_ref,
            }),
            ChainEntry::EpochBoundary {
                epoch: 1,
                change_summary: "scope".into(),
                at,
            },
            ev("t", 1, EventType::NodeCreated),
        ]);
        let out = reshape(&[&r, &c], &chain, &[]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["node_id"], "r.a");
        assert_eq!(out[1]["marker"], "epoch_boundary");
        assert_eq!(out[1]["description"], "scope");
        assert_eq!(out[2]["summary_id"], "sum");
    }
}
