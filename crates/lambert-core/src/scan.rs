//! Which files are nodes, and what each one parses to.
//!
//! A [`Repository`] covers exactly three kinds of folder under its root:
//! `docs/prds/*.md` and `.claude/prds/*.md` (roots), and
//! `.claude/lambert/nodes/<root_id>/*.md` (children). Coverage is
//! non-recursive within each folder, and names starting with `.` are skipped.
//!
//! [`Repository::scan`] re-reads the folders on every call, and reuses a file's
//! parse only while its `(mtime, len)` is unchanged. Every covered file lands in
//! exactly one of [`Snapshot::files`] and [`Snapshot::unregistered`].

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::Serialize;

use crate::schema::Node;
use crate::validate::{self, ProblemCode, Split};
use crate::write::sha256_hex;

/// Where a node file sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// In `docs/prds/` or `.claude/prds/`.
    Root,
    /// In `.claude/lambert/nodes/<folder_root_id>/`.
    Child { folder_root_id: String },
}

/// A covered file that parsed into a node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeFile {
    pub path: PathBuf,
    pub node: Node,
    /// Hex SHA-256 of the whole file.
    pub sha256: String,
    pub location: Location,
    /// Whether any body line reads as an unanswered question.
    pub body_has_open_question: bool,
    /// What follows the front matter: the brief.
    pub body: Arc<str>,
}

/// Why a covered file is not a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnregisteredReason {
    NoFrontMatter,
    UnclosedFrontMatter,
    Unparseable,
    MissingField,
    InvalidValue,
}

impl UnregisteredReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoFrontMatter => "no_front_matter",
            Self::UnclosedFrontMatter => "unclosed_front_matter",
            Self::Unparseable => "unparseable",
            Self::MissingField => "missing_field",
            Self::InvalidValue => "invalid_value",
        }
    }
}

/// A covered file that is not a node, with the first problem found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unregistered {
    pub path: PathBuf,
    pub reason: UnregisteredReason,
    /// The offending front-matter field, when the reason is about one.
    pub field: Option<String>,
    pub detail: String,
}

/// The result of one scan.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub files: Vec<NodeFile>,
    pub unregistered: Vec<Unregistered>,
}

#[derive(Clone)]
enum Parsed {
    Node {
        node: Box<Node>,
        sha256: String,
        open_question: bool,
        body: Arc<str>,
    },
    Bad {
        reason: UnregisteredReason,
        field: Option<String>,
        detail: String,
    },
}

struct Cached {
    mtime: SystemTime,
    len: u64,
    parsed: Parsed,
}

/// A lambert root directory: which of its files are nodes.
pub struct Repository {
    root: PathBuf,
    cache: Mutex<HashMap<PathBuf, Cached>>,
    parses: AtomicUsize,
}

const ROOT_DIRS: [&str; 2] = ["docs/prds", ".claude/prds"];
const NODES_DIR: &str = ".claude/lambert/nodes";

impl Repository {
    pub fn new(root: PathBuf) -> Self {
        Repository {
            root,
            cache: Mutex::new(HashMap::new()),
            parses: AtomicUsize::new(0),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/.claude/lambert/nodes/<root_id>/<node_id>.md`
    pub fn child_path(&self, root_id: &str, node_id: &str) -> PathBuf {
        self.root
            .join(NODES_DIR)
            .join(root_id)
            .join(format!("{node_id}.md"))
    }

    /// Whether `path` is a file this repository treats as a node file, judged
    /// by its location and name alone.
    pub fn covers(&self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return false;
        };
        let parts: Vec<&str> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str().unwrap_or(""),
                _ => "",
            })
            .collect();
        if parts.iter().any(|p| p.is_empty()) {
            return false;
        }
        let Some((name, dirs)) = parts.split_last() else {
            return false;
        };
        if !is_md_name(name) {
            return false;
        }
        let dir = dirs.join("/");
        if ROOT_DIRS.contains(&dir.as_str()) {
            return true;
        }
        dirs.len() == 4 && dirs[..3].join("/") == NODES_DIR && !dirs[3].starts_with('.')
    }

    /// List the covered folders and parse what changed since the last scan.
    pub fn scan(&self) -> Snapshot {
        let mut found: Vec<(PathBuf, Location)> = Vec::new();
        for dir in ROOT_DIRS {
            for path in md_files(&self.root.join(dir)) {
                found.push((path, Location::Root));
            }
        }
        for folder in subdirs(&self.root.join(NODES_DIR)) {
            let folder_root_id = folder
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            for path in md_files(&folder) {
                found.push((
                    path,
                    Location::Child {
                        folder_root_id: folder_root_id.clone(),
                    },
                ));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));

        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashMap::new();
        let mut snapshot = Snapshot::default();
        for (path, location) in found {
            let parsed = match self.parsed(&mut cache, &path) {
                Some(p) => p,
                None => continue,
            };
            seen.insert(path.clone(), ());
            match parsed {
                Parsed::Node {
                    node,
                    sha256,
                    open_question,
                    body,
                } => snapshot.files.push(NodeFile {
                    path,
                    node: *node,
                    sha256,
                    location,
                    body_has_open_question: open_question,
                    body,
                }),
                Parsed::Bad {
                    reason,
                    field,
                    detail,
                } => snapshot.unregistered.push(Unregistered {
                    path,
                    reason,
                    field,
                    detail,
                }),
            }
        }
        cache.retain(|p, _| seen.contains_key(p));
        snapshot
    }

    /// How many times a file has been parsed (not served from the cache) over
    /// this repository's life. A test hook for the cache rule.
    pub fn parse_count(&self) -> usize {
        self.parses.load(Ordering::Relaxed)
    }

    /// The parse of `path`, from the cache when `(mtime, len)` is unchanged.
    /// `None` when the file vanished between listing and stat.
    fn parsed(&self, cache: &mut HashMap<PathBuf, Cached>, path: &Path) -> Option<Parsed> {
        let meta = fs::metadata(path).ok()?;
        let len = meta.len();
        let mtime = meta.modified().ok()?;
        if let Some(c) = cache.get(path) {
            if c.mtime == mtime && c.len == len {
                return Some(c.parsed.clone());
            }
        }
        let parsed = match fs::read(path) {
            Ok(bytes) => {
                self.parses.fetch_add(1, Ordering::Relaxed);
                parse_file(&bytes)
            }
            Err(e) => Parsed::Bad {
                reason: UnregisteredReason::Unparseable,
                field: None,
                detail: format!("cannot read file: {e}"),
            },
        };
        cache.insert(
            path.to_path_buf(),
            Cached {
                mtime,
                len,
                parsed: parsed.clone(),
            },
        );
        Some(parsed)
    }
}

fn parse_file(bytes: &[u8]) -> Parsed {
    let bad = |reason, field: Option<String>, detail: &str| Parsed::Bad {
        reason,
        field,
        detail: detail.to_string(),
    };
    let (fm_start, fm_end, body_start) = match validate::split(bytes) {
        Split::NoFrontMatter => {
            return bad(
                UnregisteredReason::NoFrontMatter,
                None,
                "the file does not start with a --- line",
            )
        }
        Split::Unclosed => {
            return bad(
                UnregisteredReason::UnclosedFrontMatter,
                None,
                "the front matter has no closing --- line",
            )
        }
        Split::Block {
            fm_start,
            fm_end,
            body_start,
        } => (fm_start, fm_end, body_start),
    };
    let Ok(yaml) = std::str::from_utf8(&bytes[fm_start..fm_end]) else {
        return bad(
            UnregisteredReason::Unparseable,
            None,
            "front matter is not valid UTF-8",
        );
    };
    match validate::parse(yaml) {
        Ok(node) => {
            let body = String::from_utf8_lossy(&bytes[body_start..]);
            Parsed::Node {
                node: Box::new(node),
                sha256: sha256_hex(bytes),
                open_question: has_open_question(&body),
                body: body.into(),
            }
        }
        Err(problems) => {
            let first = &problems[0];
            let reason = match first.code {
                ProblemCode::MissingField => UnregisteredReason::MissingField,
                ProblemCode::InvalidValue => UnregisteredReason::InvalidValue,
                ProblemCode::Unparseable => UnregisteredReason::Unparseable,
            };
            let field = (reason != UnregisteredReason::Unparseable).then(|| first.field.clone());
            Parsed::Bad {
                reason,
                field,
                detail: first.detail.clone(),
            }
        }
    }
}

/// Whether any line of `body` reads as an unanswered question.
pub(crate) fn has_open_question(body: &str) -> bool {
    body.lines().any(is_open_question_line)
}

/// `(?i)^\s*(\*\*)?(open question|tbd\b|\?\?)`
fn is_open_question_line(line: &str) -> bool {
    let rest = line.trim_start();
    let rest = rest.strip_prefix("**").unwrap_or(rest);
    let lower = rest.to_lowercase();
    if lower.starts_with("open question") || lower.starts_with("??") {
        return true;
    }
    match lower.strip_prefix("tbd") {
        Some(after) => !after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_'),
        None => false,
    }
}

fn is_md_name(name: &str) -> bool {
    !name.starts_with('.') && name.ends_with(".md")
}

fn read_dir_sorted(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

/// Regular `*.md` files directly inside `dir`, dotfiles skipped.
fn md_files(dir: &Path) -> Vec<PathBuf> {
    read_dir_sorted(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.file_name().to_str().is_some_and(is_md_name))
        .filter(|e| fs::metadata(e.path()).is_ok_and(|m| m.is_file()))
        .map(|e| e.path())
        .collect()
}

/// Directories directly inside `dir`, dot-directories skipped.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    read_dir_sorted(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .map(|e| e.path())
        .collect()
}
