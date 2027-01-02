//! The draft: an in-memory copy of the whole tree that the framer edits.
//!
//! Reads see every node (ancestors and siblings outside the subtree are
//! context); writes are confined to the target's subtree and appended to an
//! ordered op log. Nothing here touches disk after construction.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_yaml::{Mapping, Value};

use crate::editor::YamlOut;
use crate::engine::View;
use crate::scan::{Location, NodeFile, Repository, Snapshot};
use crate::schema::Node;
use crate::tree::Tree;
use crate::validate::{self, Split};
use crate::write::KeyEdit;

/// A draft shared between the loop's concurrent steps. Steps receive cloned
/// inputs, never a lock.
pub type SharedDraft = Arc<Mutex<Draft>>;

/// One recorded write.
#[derive(Debug, Clone, PartialEq)]
pub enum DraftOp {
    Create {
        node_id: String,
        node: Box<Node>,
        body: String,
    },
    Edit {
        node_id: String,
        edits: Vec<KeyEdit>,
    },
}

impl DraftOp {
    pub fn node_id(&self) -> &str {
        match self {
            DraftOp::Create { node_id, .. } | DraftOp::Edit { node_id, .. } => node_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    /// The target is not a node in the view.
    UnknownTarget(String),
    /// The id is not in the draft.
    UnknownNode(String),
    /// The write is outside the target's subtree (the run fails with
    /// `outside_subtree`).
    OutsideSubtree(String),
    /// A create names an id already in the draft.
    AlreadyExists(String),
    /// The edit leaves front matter that does not validate.
    Invalid { id: String, detail: String },
    /// A subtree file could not be read.
    Io(String),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::UnknownTarget(id) => write!(f, "unknown target {id}"),
            DraftError::UnknownNode(id) => write!(f, "unknown node {id}"),
            DraftError::OutsideSubtree(id) => write!(f, "outside_subtree: {id}"),
            DraftError::AlreadyExists(id) => write!(f, "node {id} already exists"),
            DraftError::Invalid { id, detail } => write!(f, "edit of {id} is invalid: {detail}"),
            DraftError::Io(d) => write!(f, "io: {d}"),
        }
    }
}

impl std::error::Error for DraftError {}

#[derive(Debug, Clone)]
pub struct Draft {
    tree: Tree,
    bodies: HashMap<String, String>,
    target: String,
    root_id: String,
    /// The repository root, used to place new nodes at `child_path`.
    repo_root: PathBuf,
    subtree: BTreeSet<String>,
    subtree_sha256: BTreeMap<String, String>,
    ops: Vec<DraftOp>,
}

impl Draft {
    /// Copy the whole tree of `view`, with every body, and note the target's
    /// subtree and the hash each of its files has now.
    pub fn from_view(view: &View, target: &str) -> Result<Draft, DraftError> {
        let tree = view.tree();
        let target_file = tree
            .node(target)
            .ok_or_else(|| DraftError::UnknownTarget(target.to_string()))?;
        let root_file = tree.root_of(target).unwrap_or(target_file);
        let root_id = root_file.node.node_id.clone();
        let repo_root = repo_root_of(root_file);

        let mut bodies = HashMap::new();
        for f in tree.nodes() {
            bodies.insert(f.node.node_id.clone(), read_body(&f.path)?);
        }

        let mut subtree = BTreeSet::from([target.to_string()]);
        subtree.extend(
            tree.descendants(target)
                .iter()
                .map(|f| f.node.node_id.clone()),
        );
        let subtree_sha256 = subtree
            .iter()
            .filter_map(|id| view.sha256_of(id).map(|s| (id.clone(), s.to_string())))
            .collect();

        Ok(Draft {
            tree: tree.clone(),
            bodies,
            target: target.to_string(),
            root_id,
            repo_root,
            subtree,
            subtree_sha256,
            ops: Vec::new(),
        })
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    /// Ids of the target and everything beneath it, including nodes created
    /// in this draft.
    pub fn subtree(&self) -> &BTreeSet<String> {
        &self.subtree
    }

    /// The SHA-256 each subtree file had when the draft was made.
    pub fn subtree_sha256(&self) -> &BTreeMap<String, String> {
        &self.subtree_sha256
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.tree.node(id).map(|f| &f.node)
    }

    pub fn body(&self, id: &str) -> Option<&str> {
        self.bodies.get(id).map(String::as_str)
    }

    pub fn children(&self, id: &str) -> Vec<&Node> {
        self.tree
            .children(id)
            .into_iter()
            .map(|f| &f.node)
            .collect()
    }

    /// Nearest first, root last.
    pub fn ancestors(&self, id: &str) -> Vec<&Node> {
        self.tree
            .ancestors(id)
            .into_iter()
            .map(|f| &f.node)
            .collect()
    }

    pub fn siblings(&self, id: &str) -> Vec<&Node> {
        self.tree
            .siblings(id)
            .into_iter()
            .map(|f| &f.node)
            .collect()
    }

    /// The tree over the draft's current nodes, for the gate, the conflict
    /// graph, `effective_framer_mode` and `resolve::plan`.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Where a node of this draft's tree lives (or would live, if created):
    /// the repository's `child_path` under the tree's root.
    pub fn child_path(&self, id: &str) -> PathBuf {
        Repository::new(self.repo_root.clone()).child_path(&self.root_id, id)
    }

    pub fn ops(&self) -> &[DraftOp] {
        &self.ops
    }

    /// The ops on one node, in order.
    pub fn ops_for(&self, id: &str) -> Vec<&DraftOp> {
        self.ops.iter().filter(|op| op.node_id() == id).collect()
    }

    /// Add a node under a parent inside the subtree.
    pub fn create(&mut self, id: &str, node: Node, body: &str) -> Result<(), DraftError> {
        if node.node_id != id || !validate::is_node_id(id) {
            return Err(DraftError::Invalid {
                id: id.to_string(),
                detail: "id must equal the node's node_id and be a valid node id".into(),
            });
        }
        match node.parent_id.as_deref() {
            Some(p) if self.subtree.contains(p) => {}
            _ => return Err(DraftError::OutsideSubtree(id.to_string())),
        }
        if self.tree.node(id).is_some() {
            return Err(DraftError::AlreadyExists(id.to_string()));
        }
        let path = self.child_path(id);
        let file = NodeFile {
            path,
            node: node.clone(),
            sha256: String::new(),
            location: Location::Child {
                folder_root_id: self.root_id.clone(),
            },
            body_has_open_question: false,
            body: body.into(),
        };
        self.rebuild_with(|files| files.push(file));
        self.bodies.insert(id.to_string(), body.to_string());
        self.subtree.insert(id.to_string());
        self.ops.push(DraftOp::Create {
            node_id: id.to_string(),
            node: Box::new(node),
            body: body.to_string(),
        });
        Ok(())
    }

    /// Edit front-matter keys of a node inside the subtree. The in-memory node
    /// changes too, so later reads see the edit.
    pub fn edit(&mut self, id: &str, edits: Vec<KeyEdit>) -> Result<(), DraftError> {
        if !self.subtree.contains(id) {
            return Err(DraftError::OutsideSubtree(id.to_string()));
        }
        let current = self
            .node(id)
            .ok_or_else(|| DraftError::UnknownNode(id.to_string()))?;
        let edited = apply_edits(current, &edits).map_err(|detail| DraftError::Invalid {
            id: id.to_string(),
            detail,
        })?;
        if edited.node_id != current.node_id || edited.parent_id != current.parent_id {
            return Err(DraftError::Invalid {
                id: id.to_string(),
                detail: "an edit cannot change node_id or parent_id".into(),
            });
        }
        self.rebuild_with(|files| {
            if let Some(f) = files.iter_mut().find(|f| f.node.node_id == id) {
                f.node = edited;
            }
        });
        self.ops.push(DraftOp::Edit {
            node_id: id.to_string(),
            edits,
        });
        Ok(())
    }

    fn rebuild_with(&mut self, change: impl FnOnce(&mut Vec<NodeFile>)) {
        let mut files = self.tree.nodes().to_vec();
        change(&mut files);
        self.tree = Tree::build(&Snapshot {
            files,
            unregistered: Vec::new(),
        });
    }
}

/// A root file sits in `<repo>/docs/prds/` or `<repo>/.claude/prds/`.
fn repo_root_of(root_file: &NodeFile) -> PathBuf {
    root_file
        .path
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn read_body(path: &Path) -> Result<String, DraftError> {
    let bytes = fs::read(path).map_err(|e| DraftError::Io(format!("{}: {e}", path.display())))?;
    Ok(match validate::split(&bytes) {
        Split::Block { body_start, .. } => {
            String::from_utf8_lossy(&bytes[body_start..]).into_owned()
        }
        _ => String::new(),
    })
}

/// Round-trip `node` through YAML, apply `edits` to the mapping and validate.
fn apply_edits(node: &Node, edits: &[KeyEdit]) -> Result<Node, String> {
    let Value::Mapping(mut map) = serde_yaml::to_value(node).map_err(|e| e.to_string())? else {
        return Err("node did not serialise to a mapping".into());
    };
    // Absent optional keys serialise as nulls and empty lists; the validator
    // wants them gone (`parent_id: null` marks a root and stays).
    map.retain(|k, v| {
        k.as_str() == Some("parent_id")
            || !(v.is_null() || v.as_sequence().is_some_and(Vec::is_empty))
    });
    for edit in edits {
        match edit {
            KeyEdit::Set(key, value) => {
                map.insert(Value::String(key.clone()), yaml_value(value));
            }
            KeyEdit::Remove(key) => {
                map.remove(key.as_str());
            }
        }
    }
    let text = serde_yaml::to_string(&Value::Mapping(map)).map_err(|e| e.to_string())?;
    validate::parse(&text).map_err(|problems| {
        problems
            .iter()
            .map(|p| format!("{}: {}", p.field, p.detail))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

fn yaml_value(v: &YamlOut) -> Value {
    match v {
        YamlOut::Null => Value::Null,
        YamlOut::Bool(b) => Value::Bool(*b),
        YamlOut::Int(i) => Value::Number((*i).into()),
        YamlOut::Str(s) => Value::String(s.clone()),
        YamlOut::Date(d) => Value::String(d.format("%Y-%m-%d").to_string()),
        YamlOut::List(items) => Value::Sequence(items.iter().map(yaml_value).collect()),
        YamlOut::Map(pairs) => Value::Mapping(
            pairs
                .iter()
                .map(|(k, v)| (Value::String(k.clone()), yaml_value(v)))
                .collect::<Mapping>(),
        ),
    }
}
