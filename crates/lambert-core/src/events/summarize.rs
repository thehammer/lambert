//! Lineage summaries: the summary store, the [`Summarizer`] trait the host
//! implements, and the flow that ties them to the event log.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::schema::{Event, EventRef, EventType};
use super::store::{check_id, EventStore, EventStoreError};
use crate::schema::Node;

/// A prose summary of a range of one session's events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub summary_id: String,
    pub covers_from: EventRef,
    pub covers_through: EventRef,
    pub covers_epochs: Vec<u32>,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub node_id: String,
    /// The `LineageSummaryCreated` event that records this summary.
    pub lineage: EventRef,
}

/// `<summaries_dir>/<summary_id>.json`, one file per summary.
pub struct SummaryStore {
    dir: PathBuf,
}

impl SummaryStore {
    pub fn open(dir: PathBuf) -> Self {
        SummaryStore { dir }
    }

    pub fn get(&self, summary_id: &str) -> Result<Option<Summary>, EventStoreError> {
        check_id(summary_id)?;
        match fs::read(self.dir.join(format!("{summary_id}.json"))) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Every stored summary, oldest first. Unreadable files are skipped.
    pub fn all(&self) -> Result<Vec<Summary>, EventStoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut found = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let parsed = fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Summary>(&b).ok());
            found.extend(parsed);
        }
        found.sort_by(|a, b| (a.created_at, &a.summary_id).cmp(&(b.created_at, &b.summary_id)));
        Ok(found)
    }

    pub fn all_for_node(&self, node_id: &str) -> Result<Vec<Summary>, EventStoreError> {
        Ok(self
            .all()?
            .into_iter()
            .filter(|s| s.node_id == node_id)
            .collect())
    }

    /// Summaries whose range, within one session, contains `from..=through`.
    pub fn covering(
        &self,
        from: &EventRef,
        through: &EventRef,
    ) -> Result<Vec<Summary>, EventStoreError> {
        Ok(self
            .all()?
            .into_iter()
            .filter(|s| {
                s.covers_from.session_id == from.session_id
                    && s.covers_through.session_id == through.session_id
                    && s.covers_from.event_index <= from.event_index
                    && through.event_index <= s.covers_through.event_index
            })
            .collect())
    }

    /// Write via a temp file and rename.
    pub fn save(&self, summary: &Summary) -> Result<(), EventStoreError> {
        check_id(&summary.summary_id)?;
        fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{}.json", summary.summary_id));
        let tmp = self.dir.join(format!("{}.json.tmp", summary.summary_id));
        fs::write(&tmp, serde_json::to_vec_pretty(summary)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

pub struct Summarized {
    pub content: String,
    pub cost_usd: f64,
}

#[derive(Debug)]
pub enum SummarizeError {
    BudgetExhausted,
    Failed(String),
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    /// Prose of 200–400 words capturing decisions, approaches committed and
    /// questions resolved.
    async fn summarize(
        &self,
        events: &[Event],
        budget_usd: f64,
    ) -> Result<Summarized, SummarizeError>;
}

#[derive(Debug)]
pub enum LineageError {
    NoLineage,
    Store(EventStoreError),
    BudgetExhausted,
    Failed(String),
}

impl fmt::Display for LineageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineageError::NoLineage => write!(f, "node has no lineage"),
            LineageError::Store(e) => write!(f, "{e}"),
            LineageError::BudgetExhausted => write!(f, "summary budget exhausted"),
            LineageError::Failed(why) => write!(f, "summarizer failed: {why}"),
        }
    }
}

impl std::error::Error for LineageError {}

impl From<EventStoreError> for LineageError {
    fn from(e: EventStoreError) -> Self {
        LineageError::Store(e)
    }
}

/// Summarise the node's lineage session from its first event through
/// `through` (default: the node's own anchor event).
///
/// A stored summary with the same range is returned without calling the
/// summarizer. Otherwise the summarizer runs, a `LineageSummaryCreated` event
/// is appended to the session, and the summary is saved pointing at it. The
/// summary covers the node's own session; an ancestor's session is summarised
/// by calling this for the ancestor.
#[allow(clippy::too_many_arguments)]
pub async fn summarize_lineage(
    store: &EventStore,
    summaries: &SummaryStore,
    summarizer: &dyn Summarizer,
    node: &Node,
    _nodes: &HashMap<String, Node>,
    through: Option<EventRef>,
    budget_usd: f64,
    now: DateTime<Utc>,
) -> Result<Summary, LineageError> {
    let lineage = node.lineage.as_ref().ok_or(LineageError::NoLineage)?;
    let session = lineage.session_id.as_str();
    let through_index = match through {
        Some(t) if t.session_id != session => {
            return Err(LineageError::Failed(
                "`through` is not in the node's lineage session".to_string(),
            ))
        }
        Some(t) => t.event_index,
        None => lineage.event_index,
    };

    let mut events = store.read_session(session)?;
    events.retain(|e| e.index <= through_index);
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Err(LineageError::Failed("no events in range".to_string()));
    };
    let covers_from = EventRef {
        session_id: session.to_string(),
        event_index: first.index,
    };
    let covers_through = EventRef {
        session_id: session.to_string(),
        event_index: last.index,
    };

    if let Some(existing) = summaries
        .covering(&covers_from, &covers_through)?
        .into_iter()
        .find(|s| s.covers_from == covers_from && s.covers_through == covers_through)
    {
        return Ok(existing);
    }

    let summarized = summarizer
        .summarize(&events, budget_usd)
        .await
        .map_err(|e| match e {
            SummarizeError::BudgetExhausted => LineageError::BudgetExhausted,
            SummarizeError::Failed(why) => LineageError::Failed(why),
        })?;

    let summary_id = Uuid::new_v4().to_string();
    let recorded = store.append(
        session,
        EventType::LineageSummaryCreated,
        json!({
            "summary_id": summary_id,
            "covers_from": covers_from,
            "covers_through": covers_through,
            "content": summarized.content,
        }),
        now,
    )?;

    let mut covers_epochs: Vec<u32> = events
        .iter()
        .filter(|e| e.event_type == EventType::RequirementsRevised)
        .filter_map(|e| e.payload.get("epoch").and_then(Value::as_u64))
        .filter_map(|n| u32::try_from(n).ok())
        .collect();
    covers_epochs.sort_unstable();
    covers_epochs.dedup();

    let summary = Summary {
        summary_id,
        covers_from,
        covers_through,
        covers_epochs,
        content: summarized.content,
        created_at: now,
        node_id: node.node_id.clone(),
        lineage: recorded,
    };
    summaries.save(&summary)?;
    Ok(summary)
}
