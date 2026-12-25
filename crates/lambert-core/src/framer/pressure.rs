//! The framer's lineage hooks: the requirements-revision check at the start of
//! a run and the context-pressure summary before a step.
//!
//! Both are fail-soft: a lineage problem never fails a run. The summary hook
//! reports what it skipped as a `lineage_summary_skipped: <reason>` warning.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::draft::SharedDraft;
use super::run::{RunContext, RunHooks};
use crate::config::LambertSettings;
use crate::editor::YamlOut;
use crate::events::schema::EventType;
use crate::events::store::{Chain, ChainEntry};
use crate::events::summarize::{summarize_lineage, LineageError, Summarizer};
use crate::schema::Node;
use crate::write::{sha256_hex, KeyEdit};

/// What a summary entry counts for when sizing a chain.
const SUMMARY_TOKENS: usize = 200;

/// The lineage hooks a run uses by default.
pub struct PressureHooks {
    pub summarizer: Option<Arc<dyn Summarizer>>,
    pub settings: LambertSettings,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    draft: Option<SharedDraft>,
    warnings: Vec<String>,
}

impl PressureHooks {
    pub fn new(summarizer: Option<Arc<dyn Summarizer>>, settings: LambertSettings) -> Self {
        PressureHooks {
            summarizer,
            settings,
            state: Mutex::new(State::default()),
        }
    }

    fn warn(&self, warning: String) {
        let mut state = lock(&self.state);
        if !state.warnings.contains(&warning) {
            state.warnings.push(warning);
        }
    }

    /// Record `RequirementsRevised` when the root's body changed since it was
    /// last framed, and remember the body for next time. Returns the epoch.
    fn check_requirements(&self, cx: &RunContext, draft: &SharedDraft) -> u32 {
        let (root_id, target_is_root, sha, grain, title) = {
            let d = lock(draft);
            let root_id = d
                .tree()
                .root_of(d.target())
                .map(|f| f.node.node_id.clone())
                .unwrap_or_else(|| d.target().to_string());
            let root = d.node(&root_id);
            (
                root_id.clone(),
                root_id == d.target(),
                d.body(&root_id).map(|b| sha256_hex(b.as_bytes())),
                root.map(|n| n.grain),
                root.map(|n| n.title.clone()),
            )
        };
        let events = cx.engine.events();
        let mut epoch = events.current_epoch(&root_id).unwrap_or(0);
        if !target_is_root {
            return epoch;
        }
        let Some(sha) = sha else { return epoch };

        let previous = last_framed_sha(cx, &root_id);
        let now = cx.engine.clock().now();
        if previous.as_deref().is_some_and(|p| p != sha) {
            let revised = events.append(
                &cx.session_id,
                EventType::RequirementsRevised,
                json!({
                    "root_id": root_id,
                    "epoch": epoch + 1,
                    "change_summary": format!("PRD body changed since epoch {epoch}"),
                }),
                now,
            );
            if revised.is_ok() {
                epoch = events.current_epoch(&root_id).unwrap_or(epoch + 1);
                let edit = KeyEdit::Set("current_epoch".to_string(), YamlOut::Int(epoch.into()));
                let _ = lock(draft).edit(&root_id, vec![edit]);
            }
        }
        // Remember this body; the next run compares against it.
        let _ = events.append(
            &cx.session_id,
            EventType::NodeCreated,
            json!({
                "node_id": root_id,
                "parent_id": Value::Null,
                "grain": grain,
                "title": title,
                "prd_body_sha256": sha,
            }),
            now,
        );
        epoch
    }

    /// The node to summarize and the nodes its chain walks.
    fn node_and_nodes(&self, node_id: &str) -> Option<(Node, HashMap<String, Node>)> {
        let draft = lock(&self.state).draft.clone()?;
        let d = lock(&draft);
        let nodes: HashMap<String, Node> = d
            .tree()
            .nodes()
            .iter()
            .map(|f| (f.node.node_id.clone(), f.node.clone()))
            .collect();
        let node = nodes.get(node_id)?.clone();
        Some((node, nodes))
    }

    async fn pressure_summary(
        &self,
        cx: &RunContext,
        node_id: &str,
    ) -> Result<Option<String>, String> {
        let Some((node, nodes)) = self.node_and_nodes(node_id) else {
            return Ok(None);
        };
        let chain = cx
            .engine
            .events()
            .lineage_chain(&node, &nodes, cx.engine.summaries(), false)
            .map_err(|e| e.to_string())?;
        if estimate_tokens(&chain) <= self.settings.framer_context_threshold_tokens as usize {
            return Ok(None);
        }
        let Some(summarizer) = &self.summarizer else {
            return Err("no summarizer configured".to_string());
        };
        // Summarize the nearest node that carries a lineage of its own.
        let mut anchor = &node;
        while anchor.lineage.is_none() {
            match anchor.parent_id.as_ref().and_then(|p| nodes.get(p)) {
                Some(parent) => anchor = parent,
                None => break,
            }
        }
        let summary = summarize_lineage(
            cx.engine.events(),
            cx.engine.summaries(),
            summarizer.as_ref(),
            anchor,
            &nodes,
            None,
            self.settings.framer_step_budget_usd,
            cx.engine.clock().now(),
        )
        .await
        .map_err(|e: LineageError| e.to_string())?;
        Ok(Some(summary.content))
    }
}

#[async_trait]
impl RunHooks for PressureHooks {
    async fn at_start(&self, cx: &RunContext, draft: &SharedDraft) -> u32 {
        lock(&self.state).draft = Some(draft.clone());
        self.check_requirements(cx, draft)
    }

    async fn before_step(&self, cx: &RunContext, node_id: &str) -> Option<String> {
        match self.pressure_summary(cx, node_id).await {
            Ok(summary) => summary,
            Err(reason) => {
                self.warn(format!("lineage_summary_skipped: {reason}"));
                None
            }
        }
    }

    fn warnings(&self) -> Vec<String> {
        lock(&self.state).warnings.clone()
    }
}

/// The `prd_body_sha256` of the root's latest `NodeCreated` that carries one.
fn last_framed_sha(cx: &RunContext, root_id: &str) -> Option<String> {
    let events = cx.engine.events();
    let mut latest = None;
    for session in events.sessions().ok()? {
        for e in events.read_session(&session).ok()? {
            if e.event_type != EventType::NodeCreated
                || e.payload.get("node_id").and_then(Value::as_str) != Some(root_id)
            {
                continue;
            }
            let Some(sha) = e.payload.get("prd_body_sha256").and_then(Value::as_str) else {
                continue;
            };
            let key = (e.timestamp, e.session_id.clone(), e.index);
            if latest.as_ref().is_none_or(|(k, _)| &key > k) {
                latest = Some((key, sha.to_string()));
            }
        }
    }
    latest.map(|(_, sha)| sha)
}

fn estimate_tokens(chain: &Chain) -> usize {
    chain
        .entries
        .iter()
        .map(|entry| match entry {
            ChainEntry::Event(e) => serde_json::to_string(e).map_or(0, |s| s.len()) / 4,
            ChainEntry::Summary(_) => SUMMARY_TOKENS,
            ChainEntry::EpochBoundary { change_summary, .. } => change_summary.len() / 4 + 1,
        })
        .sum()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
