//! The frame-run record store: one JSON file per run, `<dir>/<run_id>.json`.
//!
//! Run records are the host's state, never a store of record for node front
//! matter. The store creates its directory lazily on the first save, replaces
//! a record atomically (temp file, then rename), and re-parses a file only when
//! its `(mtime, len)` changed, like the scan cache.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::status::{FrameRunState, FrameRunView};
use crate::tree::Tree;

/// One frame run. Fields a later slice adds are kept in `extra` untouched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub node_id: String,
    pub subtree_root: String,
    pub state: FrameRunState,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub started_by: String,
    /// An integer or the string `"all"`.
    pub depth: Value,
    pub apply_immediately: bool,
    pub failure: Option<String>,
    pub session_id: Option<String>,
    /// Hex SHA-256 of each subtree file, keyed by path.
    pub subtree_sha256: BTreeMap<String, String>,
    pub subtree_ids: Vec<String>,
    pub proposal: Option<Value>,
    pub questions: Vec<Value>,
    pub cost_usd: f64,
    pub tag: Option<String>,
    pub warnings: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl RunRecord {
    /// A `running` record with everything else empty. Depth starts at 1.
    pub fn new(
        run_id: &str,
        node_id: &str,
        subtree_root: &str,
        started_at: DateTime<Utc>,
        started_by: &str,
    ) -> RunRecord {
        RunRecord {
            run_id: run_id.to_string(),
            node_id: node_id.to_string(),
            subtree_root: subtree_root.to_string(),
            state: FrameRunState::Running,
            started_at,
            finished_at: None,
            started_by: started_by.to_string(),
            depth: Value::from(1),
            apply_immediately: false,
            failure: None,
            session_id: None,
            subtree_sha256: BTreeMap::new(),
            subtree_ids: Vec::new(),
            proposal: None,
            questions: Vec::new(),
            cost_usd: 0.0,
            tag: None,
            warnings: Vec::new(),
            extra: Map::new(),
        }
    }

    pub fn view(&self) -> FrameRunView {
        FrameRunView {
            run_id: self.run_id.clone(),
            node_id: self.node_id.clone(),
            state: self.state,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(Debug, Clone)]
struct Cached {
    mtime: SystemTime,
    len: u64,
    /// `None` when the file did not parse.
    record: Option<RunRecord>,
}

/// The run records under one directory.
#[derive(Debug)]
pub struct RunStore {
    dir: PathBuf,
    cache: Mutex<HashMap<PathBuf, Cached>>,
}

impl RunStore {
    pub fn open(dir: PathBuf) -> RunStore {
        RunStore {
            dir,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Write the record atomically. A `run_id` that is not `[A-Za-z0-9_-]+`
    /// is refused with `InvalidInput`.
    pub fn save(&self, record: &RunRecord) -> io::Result<()> {
        if !safe_stem(&record.run_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsafe run id: {:?}", record.run_id),
            ));
        }
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
        let tmp = self
            .dir
            .join(format!(".{}.{}.tmp", record.run_id, uuid::Uuid::new_v4()));
        fs::write(&tmp, json)?;
        fs::rename(&tmp, self.path_of(&record.run_id)).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    /// The record for `run_id`; `None` when absent, unparseable or unsafe.
    pub fn load(&self, run_id: &str) -> io::Result<Option<RunRecord>> {
        if !safe_stem(run_id) {
            return Ok(None);
        }
        let path = self.path_of(run_id);
        match fs::metadata(&path) {
            Ok(_) => Ok(self.read(&path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every parseable record. Unparseable files are skipped; see [`skipped`](Self::skipped).
    pub fn all(&self) -> io::Result<Vec<RunRecord>> {
        Ok(self.scan()?.0)
    }

    /// How many `.json` files in the directory did not parse as a record.
    pub fn skipped(&self) -> io::Result<usize> {
        Ok(self.scan()?.1)
    }

    /// The record for `node_id` with the latest `started_at`.
    pub fn latest_for(&self, node_id: &str) -> Option<RunRecord> {
        self.all()
            .ok()?
            .into_iter()
            .filter(|r| r.node_id == node_id)
            .max_by_key(|r| r.started_at)
    }

    /// The latest run per node id.
    pub fn views(&self) -> HashMap<String, FrameRunView> {
        let mut latest: HashMap<String, RunRecord> = HashMap::new();
        for r in self.all().unwrap_or_default() {
            match latest.get(&r.node_id) {
                Some(cur) if cur.started_at >= r.started_at => {}
                _ => {
                    latest.insert(r.node_id.clone(), r);
                }
            }
        }
        latest.into_iter().map(|(k, r)| (k, r.view())).collect()
    }

    /// A `running` record on the node, one of its ancestors or one of its
    /// descendants.
    pub fn active_overlapping(&self, node_id: &str, tree: &Tree) -> Option<RunRecord> {
        let mut related: Vec<String> = vec![node_id.to_string()];
        related.extend(
            tree.ancestors(node_id)
                .iter()
                .map(|n| n.node.node_id.clone()),
        );
        related.extend(
            tree.descendants(node_id)
                .iter()
                .map(|n| n.node.node_id.clone()),
        );
        self.all()
            .ok()?
            .into_iter()
            .filter(|r| r.state == FrameRunState::Running && related.contains(&r.node_id))
            .min_by_key(|r| r.started_at)
    }

    /// Fail every `running` record with `reason`, finished at `now`. Returns
    /// how many changed.
    pub fn fail_leftovers(&self, reason: &str, now: DateTime<Utc>) -> io::Result<usize> {
        let mut count = 0;
        for mut r in self.all()? {
            if r.state == FrameRunState::Running {
                r.state = FrameRunState::Failed;
                r.failure = Some(reason.to_string());
                r.finished_at = Some(now);
                self.save(&r)?;
                count += 1;
            }
        }
        Ok(count)
    }

    fn path_of(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.json"))
    }

    fn scan(&self) -> io::Result<(Vec<RunRecord>, usize)> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(e),
        };
        let mut records = Vec::new();
        let mut skipped = 0;
        let mut seen = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            seen.push(path.clone());
            match self.read(&path) {
                Some(r) => records.push(r),
                None => skipped += 1,
            }
        }
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|p, _| seen.contains(p));
        Ok((records, skipped))
    }

    /// Parse `path`, reusing the memo while `(mtime, len)` is unchanged.
    fn read(&self, path: &Path) -> Option<RunRecord> {
        let meta = fs::metadata(path).ok()?;
        let (mtime, len) = (meta.modified().ok()?, meta.len());
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.get(path) {
            if c.mtime == mtime && c.len == len {
                return c.record.clone();
            }
        }
        let record = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<RunRecord>(&b).ok());
        cache.insert(
            path.to_path_buf(),
            Cached {
                mtime,
                len,
                record: record.clone(),
            },
        );
        record
    }
}

fn safe_stem(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
