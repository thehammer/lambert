//! The undo store: what a backfill needs to put every file back.
//!
//! Layout, under `<state_dir>/backfills/<id>/`:
//!
//! - `files/<n>`: the original bytes of manifest entry `n`;
//! - `manifest.json`: [`Manifest`], written last and only by temp file, fsync
//!   and rename, so a manifest that exists is complete.
//!
//! The store is created before any file is touched. Each entry carries the
//! hash the file will have once written (`expected_sha256`), known before the
//! write, so an apply that dies between a write and [`UndoStore::record_written`]
//! can still be undone.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::clock::rfc3339_central;
use crate::write::sha256_hex;

const DIR: &str = "backfills";
const MANIFEST: &str = "manifest.json";

/// One file a backfill is about to write.
pub struct Planned<'a> {
    pub path: &'a Path,
    pub node_id: &'a str,
    pub original: &'a [u8],
    /// The SHA-256 the file will have once the block is prepended.
    pub expected_sha256: String,
}

/// Stored shape; changes are additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub backfill_id: String,
    pub at: String,
    pub by: String,
    pub entries: Vec<Entry>,
}

/// One file of a backfill. Entry `n`'s original bytes are `files/<n>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: PathBuf,
    pub node_id: String,
    pub original_sha256: String,
    /// What the file's hash will be when the write lands; set before it.
    pub expected_sha256: String,
    /// The file's hash after the write, once it was recorded; `null` until then.
    pub written_sha256: Option<String>,
}

/// What [`UndoStore::restore`] did to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restore {
    Restored,
    /// The file already has its original bytes.
    AlreadyRestored,
    /// The file is neither as written nor as it was: it changed since, or is gone.
    LeftAlone,
}

#[derive(Debug, Clone)]
pub struct UndoStore {
    root: PathBuf,
}

impl UndoStore {
    pub fn open(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join(DIR),
        }
    }

    /// Write the originals and the manifest, and return the new id. Removes
    /// what it made if it fails, so a failed `create` leaves no store.
    pub fn create(
        &self,
        now: DateTime<Utc>,
        by: &str,
        files: &[Planned<'_>],
    ) -> io::Result<String> {
        fs::create_dir_all(&self.root)?;
        let (id, dir) = self.fresh_dir(now)?;
        let result = write_store(&dir, &id, now, by, files);
        if result.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        result.map(|()| id)
    }

    /// Note that entry `n` was written and now has `sha256`.
    pub fn record_written(&self, id: &str, n: usize, sha256: &str) -> io::Result<()> {
        let dir = self.root.join(id);
        let mut manifest = read_manifest(&dir)?;
        let entry = manifest
            .entries
            .get_mut(n)
            .ok_or_else(|| io::Error::other(format!("{id} has no entry {n}")))?;
        entry.written_sha256 = Some(sha256.to_string());
        write_manifest(&dir, &manifest)
    }

    /// The manifest of `id`; `None` when there is no such store. An id that
    /// is not one this store makes is no store, so it never names a path
    /// outside it.
    pub fn load(&self, id: &str) -> io::Result<Option<Manifest>> {
        if !is_id(id) {
            return Ok(None);
        }
        match read_manifest(&self.root.join(id)) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Put entry `n` of `id` back, when the file still is what the backfill
    /// left. The original bytes are checked against their recorded hash
    /// before anything is replaced.
    pub fn restore(&self, id: &str, n: usize, entry: &Entry) -> io::Result<Restore> {
        let current = match fs::read(&entry.path) {
            Ok(bytes) => sha256_hex(&bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Restore::LeftAlone),
            Err(e) => return Err(e),
        };
        let as_written = current == entry.expected_sha256
            || entry.written_sha256.as_deref() == Some(current.as_str());
        if !as_written {
            return Ok(if current == entry.original_sha256 {
                Restore::AlreadyRestored
            } else {
                Restore::LeftAlone
            });
        }
        let original = fs::read(self.root.join(id).join("files").join(n.to_string()))?;
        if sha256_hex(&original) != entry.original_sha256 {
            return Err(io::Error::other(format!(
                "the stored copy of {} does not match its recorded hash",
                entry.path.display()
            )));
        }
        replace_file(&entry.path, &original)?;
        Ok(Restore::Restored)
    }

    /// A directory no other backfill has: `bf-<UTC time>-<4 hex>`.
    fn fresh_dir(&self, now: DateTime<Utc>) -> io::Result<(String, PathBuf)> {
        loop {
            let suffix = &uuid::Uuid::new_v4().simple().to_string()[..4];
            let id = format!("bf-{}-{suffix}", now.format("%Y%m%dT%H%M%SZ"));
            let dir = self.root.join(&id);
            match fs::create_dir(&dir) {
                Ok(()) => return Ok((id, dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

fn write_store(
    dir: &Path,
    id: &str,
    now: DateTime<Utc>,
    by: &str,
    files: &[Planned<'_>],
) -> io::Result<()> {
    let copies = dir.join("files");
    fs::create_dir(&copies)?;
    let mut entries = Vec::with_capacity(files.len());
    for (n, f) in files.iter().enumerate() {
        write_synced(&copies.join(n.to_string()), f.original)?;
        entries.push(Entry {
            path: f.path.to_path_buf(),
            node_id: f.node_id.to_string(),
            original_sha256: sha256_hex(f.original),
            expected_sha256: f.expected_sha256.clone(),
            written_sha256: None,
        });
    }
    sync_dir(&copies);
    write_manifest(
        dir,
        &Manifest {
            backfill_id: id.to_string(),
            at: rfc3339_central(now),
            by: by.to_string(),
            entries,
        },
    )
}

fn read_manifest(dir: &Path) -> io::Result<Manifest> {
    let bytes = fs::read(dir.join(MANIFEST))?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

/// Temp file, fsync, rename: a reader sees the old manifest or the new one.
fn write_manifest(dir: &Path, manifest: &Manifest) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
    let tmp = dir.join(format!("{MANIFEST}.tmp"));
    write_synced(&tmp, &json)?;
    fs::rename(&tmp, dir.join(MANIFEST)).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    sync_dir(dir);
    Ok(())
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Replace `path` with `bytes` through a temp file next to it that has the
/// file's permissions, then rename.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.lambert-tmp-{}", uuid::Uuid::new_v4()));
    let staged = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        fs::set_permissions(&tmp, fs::metadata(path)?.permissions())?;
        f.sync_all()
    })();
    staged
        .and_then(|()| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Best effort: make a rename or a new file durable. Not every platform can
/// open a directory.
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// `bf-<yyyymmddThhmmssZ>-<4 hex>`.
fn is_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("bf-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(stamp), Some(suffix), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    stamp.len() == 16
        && stamp.chars().enumerate().all(|(i, c)| {
            if i == 8 {
                c == 'T'
            } else if i == 15 {
                c == 'Z'
            } else {
                c.is_ascii_digit()
            }
        })
        && suffix.len() == 4
        && suffix.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}
