//! The append-only event log and the lineage chain walk.
//!
//! One file per session: `<events_dir>/<session_id>.jsonl`, one [`Event`] per
//! line. Malformed lines are skipped on read. Past a size threshold a session
//! file is compacted (see [`EventStore`]).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::schema::{Event, EventRef, EventType};
use super::summarize::{Summary, SummaryStore};
use crate::schema::Node;

/// Compaction threshold per session file.
const DEFAULT_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub enum EventStoreError {
    SessionNotFound(String),
    /// A session or summary id that is not a safe file stem.
    InvalidId(String),
    Io(io::Error),
    Json(serde_json::Error),
}

impl fmt::Display for EventStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EventStoreError::SessionNotFound(id) => write!(f, "session not found: {id}"),
            EventStoreError::InvalidId(id) => write!(f, "invalid id: {id:?}"),
            EventStoreError::Io(e) => write!(f, "event store i/o: {e}"),
            EventStoreError::Json(e) => write!(f, "event store json: {e}"),
        }
    }
}

impl std::error::Error for EventStoreError {}

impl From<io::Error> for EventStoreError {
    fn from(e: io::Error) -> Self {
        EventStoreError::Io(e)
    }
}

impl From<serde_json::Error> for EventStoreError {
    fn from(e: serde_json::Error) -> Self {
        EventStoreError::Json(e)
    }
}

/// A node's causal history, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub entries: Vec<ChainEntry>,
    /// Underlying events in the chain, before summary replacement.
    pub total_events: u64,
    /// Epoch of each boundary entry, in order.
    pub epochs: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChainEntry {
    Event(Event),
    Summary(Summary),
    EpochBoundary {
        epoch: u32,
        change_summary: String,
        at: DateTime<Utc>,
    },
}

/// Which indexes of a session the host needs kept: the `lineage.event_index`
/// of every node whose `lineage.session_id` is that session.
pub type KeepProvider = Arc<dyn Fn(&str) -> HashSet<u64> + Send + Sync>;

/// Cached tail of a session file, valid while the file length matches `len`.
struct Tail {
    len: u64,
    next_index: u64,
    ends_with_newline: bool,
}

pub struct EventStore {
    dir: PathBuf,
    max_bytes: u64,
    keep: KeepProvider,
    tails: Mutex<HashMap<String, Arc<Mutex<Tail>>>>,
    /// Appends hold it shared; compaction holds it exclusively, so no event
    /// referencing a soon-dropped one can land mid-compaction.
    gate: RwLock<()>,
}

impl EventStore {
    pub fn open(dir: PathBuf) -> Self {
        Self::open_with_threshold(dir, DEFAULT_MAX_BYTES)
    }

    /// Like [`open`](Self::open) with a chosen compaction threshold in bytes.
    pub fn open_with_threshold(dir: PathBuf, max_bytes: u64) -> Self {
        EventStore {
            dir,
            max_bytes,
            keep: Arc::new(|_| HashSet::new()),
            tails: Mutex::new(HashMap::new()),
            gate: RwLock::new(()),
        }
    }

    /// Compaction always keeps what `keep` returns for the session.
    pub fn with_keep(mut self, keep: KeepProvider) -> Self {
        self.keep = keep;
        self
    }

    /// A fresh session id. Writes nothing.
    pub fn start_session(&self) -> String {
        Uuid::new_v4().to_string()
    }

    /// Append one event; its index is one past the file's last valid line.
    /// Compacts the session file afterwards if it grew past the threshold.
    pub fn append(
        &self,
        session_id: &str,
        event_type: EventType,
        payload: Value,
        at: DateTime<Utc>,
    ) -> Result<EventRef, EventStoreError> {
        let path = self.session_path(session_id)?;
        let (event_ref, over) = {
            let _shared = self.gate.read().unwrap_or_else(PoisonError::into_inner);
            let tail = self.tail(session_id);
            let mut tail = lock(&tail);
            fs::create_dir_all(&self.dir)?;
            let len = file_len(&path)?;
            if tail.len != len {
                *tail = read_tail(&path, len)?;
            }
            let event = Event {
                session_id: session_id.to_string(),
                index: tail.next_index,
                event_type,
                payload,
                timestamp: at,
            };
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            if !tail.ends_with_newline {
                line.insert(0, b'\n');
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            file.write_all(&line)?;
            file.flush()?;
            tail.len = len + line.len() as u64;
            tail.next_index = event.index + 1;
            tail.ends_with_newline = true;
            (
                EventRef {
                    session_id: event.session_id,
                    event_index: event.index,
                },
                tail.len > self.max_bytes,
            )
        };
        if over {
            self.compact(session_id)?;
        }
        Ok(event_ref)
    }

    pub fn read_session(&self, session_id: &str) -> Result<Vec<Event>, EventStoreError> {
        let path = self.session_path(session_id)?;
        match read_events(&path) {
            Ok(events) => Ok(events),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(EventStoreError::SessionNotFound(session_id.to_string()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Session ids with a log file, sorted.
    pub fn sessions(&self) -> Result<Vec<String>, EventStoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// The node's causal history: the events of its lineage session up to its
    /// anchor, then of each ancestor's, merged in timestamp order with an
    /// epoch boundary after every `RequirementsRevised`. Ranges covered by a
    /// summary collapse to the summary unless `expand`.
    pub fn lineage_chain(
        &self,
        node: &Node,
        nodes: &HashMap<String, Node>,
        summaries: &SummaryStore,
        expand: bool,
    ) -> Result<Chain, EventStoreError> {
        let mut anchors: HashMap<&str, u64> = HashMap::new();
        let mut walked: HashSet<&str> = HashSet::new();
        let mut current = Some(node);
        while let Some(n) = current {
            if !walked.insert(n.node_id.as_str()) {
                break;
            }
            if let Some(l) = &n.lineage {
                let top = anchors
                    .entry(l.session_id.as_str())
                    .or_insert(l.event_index);
                *top = (*top).max(l.event_index);
            }
            current = n.parent_id.as_ref().and_then(|p| nodes.get(p));
        }

        let mut events = Vec::new();
        for (session, anchor) in &anchors {
            let mut session_events = self.read_session(session)?;
            session_events.retain(|e| e.index <= *anchor);
            events.extend(session_events);
        }
        events.sort_by(|a, b| {
            (a.timestamp, &a.session_id, a.index).cmp(&(b.timestamp, &b.session_id, b.index))
        });

        let mut covering = Vec::new();
        if !expand {
            let mut seen = HashSet::new();
            for id in &walked {
                for s in summaries.all_for_node(id)? {
                    if seen.insert(s.summary_id.clone()) {
                        covering.push(s);
                    }
                }
            }
            // Widest first, so an overlapping narrower summary never wins.
            covering.sort_by_key(|s| {
                let span = s
                    .covers_through
                    .event_index
                    .saturating_sub(s.covers_from.event_index);
                (std::cmp::Reverse(span), s.created_at, s.summary_id.clone())
            });
        }

        let mut entries = Vec::new();
        let mut epochs = Vec::new();
        let mut emitted = HashSet::new();
        for event in &events {
            match covering.iter().find(|s| covers(s, event)) {
                Some(s) => {
                    if emitted.insert(s.summary_id.as_str()) {
                        entries.push(ChainEntry::Summary(s.clone()));
                    }
                }
                None => entries.push(ChainEntry::Event(event.clone())),
            }
            if event.event_type == EventType::RequirementsRevised {
                if let Some((epoch, change_summary)) = revision(&event.payload) {
                    epochs.push(epoch);
                    entries.push(ChainEntry::EpochBoundary {
                        epoch,
                        change_summary,
                        at: event.timestamp,
                    });
                }
            }
        }
        Ok(Chain {
            entries,
            total_events: events.len() as u64,
            epochs,
        })
    }

    /// Count of `RequirementsRevised` events for `root_id`, across sessions.
    pub fn current_epoch(&self, root_id: &str) -> Result<u32, EventStoreError> {
        let mut count = 0;
        for session in self.sessions()? {
            count += self
                .read_session(&session)?
                .iter()
                .filter(|e| {
                    e.event_type == EventType::RequirementsRevised
                        && e.payload.get("root_id").and_then(Value::as_str) == Some(root_id)
                })
                .count() as u32;
        }
        Ok(count)
    }

    /// Rewrite the session file keeping every event referenced by an
    /// `EventRef` anywhere in any session, every index the keep provider
    /// names, and the last event (so indexes are never reused). Indexes are
    /// preserved.
    fn compact(&self, session_id: &str) -> Result<(), EventStoreError> {
        let path = self.session_path(session_id)?;
        let _exclusive = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        let tail = self.tail(session_id);
        let mut tail = lock(&tail);
        if file_len(&path)? <= self.max_bytes {
            return Ok(());
        }

        let mut referenced = HashSet::new();
        for session in self.sessions()? {
            for event in self.read_session(&session)? {
                collect_refs(&event.payload, &mut referenced);
            }
        }
        let mut keep = (self.keep)(session_id);
        keep.extend(
            referenced
                .into_iter()
                .filter(|(s, _)| s == session_id)
                .map(|(_, i)| i),
        );

        let events = read_events(&path)?;
        let last = events.last().map(|e| e.index);
        let tmp = path.with_extension("jsonl.tmp");
        {
            let mut out = File::create(&tmp)?;
            for event in events
                .iter()
                .filter(|e| keep.contains(&e.index) || Some(e.index) == last)
            {
                out.write_all(&serde_json::to_vec(event)?)?;
                out.write_all(b"\n")?;
            }
            out.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        // The cache is rebuilt from the file at the next append.
        tail.len = u64::MAX;
        Ok(())
    }

    fn session_path(&self, session_id: &str) -> Result<PathBuf, EventStoreError> {
        check_id(session_id)?;
        Ok(self.dir.join(format!("{session_id}.jsonl")))
    }

    fn tail(&self, session_id: &str) -> Arc<Mutex<Tail>> {
        lock(&self.tails)
            .entry(session_id.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Tail {
                    len: u64::MAX,
                    next_index: 0,
                    ends_with_newline: true,
                }))
            })
            .clone()
    }
}

/// Ids become file names, so only a conservative alphabet is allowed.
pub(crate) fn check_id(id: &str) -> Result<(), EventStoreError> {
    let ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(EventStoreError::InvalidId(id.to_string()))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn file_len(path: &Path) -> io::Result<u64> {
    match fs::metadata(path) {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn read_events(path: &Path) -> io::Result<Vec<Event>> {
    let file = File::open(path)?;
    let mut events = Vec::new();
    for line in BufReader::new(file).split(b'\n') {
        if let Ok(event) = serde_json::from_slice::<Event>(&line?) {
            events.push(event);
        }
    }
    Ok(events)
}

fn read_tail(path: &Path, len: u64) -> io::Result<Tail> {
    let next_index = match read_events(path) {
        Ok(events) => events.last().map_or(0, |e| e.index + 1),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let ends_with_newline = len == 0 || {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = File::open(path)?;
        file.seek(SeekFrom::End(-1))?;
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte)?;
        byte[0] == b'\n'
    };
    Ok(Tail {
        len,
        next_index,
        ends_with_newline,
    })
}

/// Every `{session_id, event_index}` object anywhere in `value`.
fn collect_refs(value: &Value, out: &mut HashSet<(String, u64)>) {
    match value {
        Value::Object(map) => {
            if let (Some(Value::String(s)), Some(i)) = (
                map.get("session_id"),
                map.get("event_index").and_then(Value::as_u64),
            ) {
                out.insert((s.clone(), i));
            }
            map.values().for_each(|v| collect_refs(v, out));
        }
        Value::Array(items) => items.iter().for_each(|v| collect_refs(v, out)),
        _ => {}
    }
}

fn covers(summary: &Summary, event: &Event) -> bool {
    summary.covers_from.session_id == event.session_id
        && summary.covers_through.session_id == event.session_id
        && summary.covers_from.event_index <= event.index
        && event.index <= summary.covers_through.event_index
}

fn revision(payload: &Value) -> Option<(u32, String)> {
    let epoch = u32::try_from(payload.get("epoch")?.as_u64()?).ok()?;
    let change = payload.get("change_summary")?.as_str()?.to_string();
    Some((epoch, change))
}
