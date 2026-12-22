//! The log of tool writes: `history.jsonl`, one JSON object per line.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::clock::rfc3339_central;

/// Compact once the log passes this many bytes.
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Entries kept per node id when compacting.
pub const KEEP_PER_ID: usize = 20;

/// One tool write. Stored shape; changes are additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// RFC 3339 with the Chicago offset.
    pub at: String,
    pub node_id: String,
    pub by: String,
    pub change: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced: Option<bool>,
}

impl HistoryEntry {
    pub fn new(
        now: DateTime<Utc>,
        node_id: impl Into<String>,
        by: impl Into<String>,
        change: impl Into<String>,
    ) -> Self {
        Self {
            at: rfc3339_central(now),
            node_id: node_id.into(),
            by: by.into(),
            change: change.into(),
            reason: None,
            forced: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HistoryLog {
    path: PathBuf,
    max_bytes: u64,
}

impl HistoryLog {
    /// Open (creating `dir` if needed) the log at `dir/history.jsonl`.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_limit(dir, DEFAULT_MAX_BYTES)
    }

    /// Like [`HistoryLog::open`] with a custom compaction threshold.
    pub fn open_with_limit(dir: impl AsRef<Path>, max_bytes: u64) -> io::Result<Self> {
        fs::create_dir_all(dir.as_ref())?;
        Ok(Self {
            path: dir.as_ref().join("history.jsonl"),
            max_bytes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one line; compact when the file passes the limit.
    pub fn append(&self, entry: &HistoryEntry) -> io::Result<()> {
        let mut line = serde_json::to_string(entry).map_err(io::Error::other)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())?;
        drop(file);
        if fs::metadata(&self.path)?.len() > self.max_bytes {
            self.compact()?;
        }
        Ok(())
    }

    /// The newest `n` entries for `node_id`, newest first.
    pub fn recent(&self, node_id: &str, n: usize) -> io::Result<Vec<HistoryEntry>> {
        let mut all = self.read_all()?;
        all.retain(|e| e.node_id == node_id);
        all.reverse();
        all.truncate(n);
        Ok(all)
    }

    fn compact(&self) -> io::Result<()> {
        let all = self.read_all()?;
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut keep = vec![false; all.len()];
        for (i, e) in all.iter().enumerate().rev() {
            let n = seen.entry(e.node_id.as_str()).or_default();
            if *n < KEEP_PER_ID {
                keep[i] = true;
                *n += 1;
            }
        }
        let mut out = String::new();
        for (e, k) in all.iter().zip(keep) {
            if k {
                out.push_str(&serde_json::to_string(e).map_err(io::Error::other)?);
                out.push('\n');
            }
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        fs::write(&tmp, out)?;
        fs::rename(&tmp, &self.path)
    }

    /// Entries in file order; malformed lines are skipped.
    fn read_all(&self) -> io::Result<Vec<HistoryEntry>> {
        let bytes = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }
}
