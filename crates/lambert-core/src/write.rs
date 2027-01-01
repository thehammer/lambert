//! Conflict-safe writes to node files.
//!
//! Every edit carries the SHA-256 of the bytes it was computed from. A write
//! re-reads the file first; if the hash differs, someone else changed it and
//! nothing is touched. Writes go to a temp file in the same directory, are
//! synced, then renamed over the target.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::editor::{FrontMatterText, YamlOut};
use crate::validate::{split, Split};

#[derive(Debug)]
pub enum WriteError {
    /// The file changed since it was read.
    Conflict {
        path: PathBuf,
    },
    /// A file to create already exists.
    Exists {
        path: PathBuf,
    },
    NoFrontMatter {
        path: PathBuf,
    },
    Unclosed {
        path: PathBuf,
    },
    NotUtf8 {
        path: PathBuf,
    },
    /// A changeset names the same path twice.
    DuplicatePath {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Conflict { path } => {
                write!(f, "{} changed since it was read", path.display())
            }
            WriteError::Exists { path } => write!(f, "{} already exists", path.display()),
            WriteError::NoFrontMatter { path } => {
                write!(f, "{} has no front matter", path.display())
            }
            WriteError::Unclosed { path } => {
                write!(f, "{} has unclosed front matter", path.display())
            }
            WriteError::NotUtf8 { path } => {
                write!(f, "front matter of {} is not UTF-8", path.display())
            }
            WriteError::DuplicatePath { path } => {
                write!(f, "{} appears twice in one changeset", path.display())
            }
            WriteError::Io { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WriteError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> WriteError + '_ {
    move |source| WriteError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The file was rewritten; this is the hash of its new bytes.
    Written { after_sha256: String },
    /// The edit changed nothing; the file was not touched.
    Unchanged,
}

/// Lower-case hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Re-read `path`, apply `edit` to its front matter and write the result.
/// The body (everything after the closing `---`) is carried through verbatim.
pub fn rewrite_front_matter(
    path: &Path,
    read_sha256: &str,
    edit: impl FnOnce(&mut FrontMatterText),
) -> Result<WriteOutcome, WriteError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    if sha256_hex(&bytes) != read_sha256 {
        return Err(WriteError::Conflict { path: path.into() });
    }
    let new = edit_bytes(path, &bytes, edit)?;
    if new == bytes {
        return Ok(WriteOutcome::Unchanged);
    }
    write_atomic(path, &new).map_err(io_err(path))?;
    Ok(WriteOutcome::Written {
        after_sha256: sha256_hex(&new),
    })
}

/// Create a node file: `---`, `front_matter`, `---`, `body`. Refuses an
/// existing path; creates parent directories.
pub fn create_node_file(path: &Path, front_matter: &str, body: &str) -> Result<(), WriteError> {
    let bytes = node_file_bytes(front_matter, body);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err(path))?;
    }
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(WriteError::Exists { path: path.into() })
        }
        Err(e) => return Err(io_err(path)(e)),
    };
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(io_err(path))
}

/// Put a front-matter block in front of a file that has none, leaving its
/// original bytes unchanged after the new closing `---`.
pub fn prepend_front_matter(
    path: &Path,
    read_sha256: &str,
    block: &str,
) -> Result<WriteOutcome, WriteError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    if sha256_hex(&bytes) != read_sha256 {
        return Err(WriteError::Conflict { path: path.into() });
    }
    let new = prepended_bytes(block, &bytes);
    write_atomic(path, &new).map_err(io_err(path))?;
    Ok(WriteOutcome::Written {
        after_sha256: sha256_hex(&new),
    })
}

fn node_file_bytes(front_matter: &str, body: &str) -> Vec<u8> {
    let mut out = String::from("---\n");
    out.push_str(front_matter);
    if !front_matter.is_empty() && !front_matter.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(body);
    out.into_bytes()
}

fn prepended_bytes(block: &str, original: &[u8]) -> Vec<u8> {
    let mut out = node_file_bytes(block, "");
    out.extend_from_slice(original);
    out
}

fn edit_bytes(
    path: &Path,
    bytes: &[u8],
    edit: impl FnOnce(&mut FrontMatterText),
) -> Result<Vec<u8>, WriteError> {
    let (fm_start, fm_end) = match split(bytes) {
        Split::Block {
            fm_start, fm_end, ..
        } => (fm_start, fm_end),
        Split::NoFrontMatter => return Err(WriteError::NoFrontMatter { path: path.into() }),
        Split::Unclosed => return Err(WriteError::Unclosed { path: path.into() }),
    };
    let text = std::str::from_utf8(&bytes[fm_start..fm_end])
        .map_err(|_| WriteError::NotUtf8 { path: path.into() })?;
    let eol = if bytes[..fm_start].ends_with(b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut fm = FrontMatterText::with_eol(text, eol);
    edit(&mut fm);
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..fm_start]);
    out.extend_from_slice(fm.render().as_bytes());
    out.extend_from_slice(&bytes[fm_end..]);
    Ok(out)
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.lambert-tmp-{}", uuid::Uuid::new_v4()))
}

/// Write `bytes` to a temp file next to `path` (copying its permissions when
/// it exists) and sync it. Returns the temp path.
fn stage(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let tmp = temp_path(path);
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        if let Ok(meta) = fs::metadata(path) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        f.sync_all()
    })();
    match result {
        Ok(()) => Ok(tmp),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = stage(path, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// One edit to a top-level key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyEdit {
    Set(String, YamlOut),
    Remove(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOp {
    /// Create a file that must not exist.
    Create { path: PathBuf, bytes: Vec<u8> },
    /// Edit front matter of a file last read with hash `read_sha256`.
    Edit {
        path: PathBuf,
        read_sha256: String,
        edits: Vec<KeyEdit>,
    },
    /// Replace the whole of a file last read with hash `read_sha256`.
    Replace {
        path: PathBuf,
        read_sha256: String,
        bytes: Vec<u8>,
    },
    /// Put `block` in front of a file last read with hash `read_sha256`.
    Prepend {
        path: PathBuf,
        read_sha256: String,
        block: String,
    },
}

impl FileOp {
    pub fn path(&self) -> &Path {
        match self {
            FileOp::Create { path, .. }
            | FileOp::Edit { path, .. }
            | FileOp::Replace { path, .. }
            | FileOp::Prepend { path, .. } => path,
        }
    }
}

/// Several file operations applied all or none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changeset {
    pub ops: Vec<FileOp>,
}

/// What `apply_changeset` did to one file. `before_sha256` is `None` for a
/// created file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub path: PathBuf,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
}

/// Apply every op or none.
///
/// 1. Verify every hash and every create-absence; any miss writes nothing.
/// 2. Build all new bytes in memory.
/// 3. Write all temp files.
/// 4. Rename them in order. If a rename fails, files already replaced are
///    restored from memory, created files are deleted, and the error returned.
///    Parent directories created for a `Create` are left in place.
pub fn apply_changeset(cs: &Changeset) -> Result<Vec<Applied>, WriteError> {
    apply_inner(cs, None)
}

/// Test seam: like [`apply_changeset`], but the rename of op number
/// `fail_rename_at` (0-based, by position in `ops`) fails with an injected
/// I/O error. Not part of the supported API.
#[doc(hidden)]
pub fn apply_changeset_failing_rename_at(
    cs: &Changeset,
    fail_rename_at: usize,
) -> Result<Vec<Applied>, WriteError> {
    apply_inner(cs, Some(fail_rename_at))
}

struct Planned {
    path: PathBuf,
    original: Option<Vec<u8>>,
    new: Vec<u8>,
}

fn apply_inner(cs: &Changeset, fail_rename_at: Option<usize>) -> Result<Vec<Applied>, WriteError> {
    for (i, op) in cs.ops.iter().enumerate() {
        if cs.ops[..i].iter().any(|o| o.path() == op.path()) {
            return Err(WriteError::DuplicatePath {
                path: op.path().into(),
            });
        }
    }

    // 1 and 2: verify, then build in memory.
    let mut planned = Vec::with_capacity(cs.ops.len());
    for op in &cs.ops {
        planned.push(match op {
            FileOp::Create { path, bytes } => {
                if path.symlink_metadata().is_ok() {
                    return Err(WriteError::Exists { path: path.clone() });
                }
                Planned {
                    path: path.clone(),
                    original: None,
                    new: bytes.clone(),
                }
            }
            FileOp::Edit {
                path,
                read_sha256,
                edits,
            } => {
                let original = read_verified(path, read_sha256)?;
                let new = edit_bytes(path, &original, |fm| {
                    for e in edits {
                        match e {
                            KeyEdit::Set(k, v) => fm.set(k, v),
                            KeyEdit::Remove(k) => fm.remove(k),
                        }
                    }
                })?;
                Planned {
                    path: path.clone(),
                    original: Some(original),
                    new,
                }
            }
            FileOp::Replace {
                path,
                read_sha256,
                bytes,
            } => Planned {
                path: path.clone(),
                original: Some(read_verified(path, read_sha256)?),
                new: bytes.clone(),
            },
            FileOp::Prepend {
                path,
                read_sha256,
                block,
            } => {
                let original = read_verified(path, read_sha256)?;
                let new = prepended_bytes(block, &original);
                Planned {
                    path: path.clone(),
                    original: Some(original),
                    new,
                }
            }
        });
    }

    // 3: stage temp files (unchanged files need none).
    let mut temps: Vec<Option<PathBuf>> = Vec::with_capacity(planned.len());
    for p in &planned {
        let staged = if p.original.as_deref() == Some(p.new.as_slice()) {
            Ok(None)
        } else {
            stage_for(p).map(Some)
        };
        match staged {
            Ok(t) => temps.push(t),
            Err(e) => {
                remove_temps(&temps);
                return Err(io_err(&p.path)(e));
            }
        }
    }

    // 4: rename in order, rolling back on failure.
    for (i, p) in planned.iter().enumerate() {
        let Some(tmp) = &temps[i] else { continue };
        let renamed = if fail_rename_at == Some(i) {
            Err(io::Error::other("injected rename failure"))
        } else {
            fs::rename(tmp, &p.path)
        };
        if let Err(e) = renamed {
            remove_temps(&temps[i..]);
            roll_back(&planned[..i], &temps[..i]);
            return Err(io_err(&p.path)(e));
        }
    }

    Ok(planned
        .iter()
        .map(|p| Applied {
            path: p.path.clone(),
            before_sha256: p.original.as_deref().map(sha256_hex),
            after_sha256: sha256_hex(&p.new),
        })
        .collect())
}

fn read_verified(path: &Path, read_sha256: &str) -> Result<Vec<u8>, WriteError> {
    let bytes = fs::read(path).map_err(io_err(path))?;
    if sha256_hex(&bytes) != read_sha256 {
        return Err(WriteError::Conflict { path: path.into() });
    }
    Ok(bytes)
}

fn stage_for(p: &Planned) -> io::Result<PathBuf> {
    if p.original.is_none() {
        if let Some(parent) = p.path.parent() {
            fs::create_dir_all(parent)?;
        }
    }
    stage(&p.path, &p.new)
}

fn remove_temps(temps: &[Option<PathBuf>]) {
    for t in temps.iter().flatten() {
        let _ = fs::remove_file(t);
    }
}

/// Undo renames already done: put originals back, delete created files.
fn roll_back(done: &[Planned], temps: &[Option<PathBuf>]) {
    for (p, t) in done.iter().zip(temps) {
        if t.is_none() {
            continue;
        }
        match &p.original {
            Some(original) => {
                let _ = write_atomic(&p.path, original);
            }
            None => {
                let _ = fs::remove_file(&p.path);
            }
        }
    }
}
