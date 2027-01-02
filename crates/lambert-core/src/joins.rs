//! The joins of a plan: the places where one task relies on another.
//!
//! [`find`] looks at every node of a plan at any depth and lists three kinds:
//!
//! - **made twice**: two or more nodes make one name in one language;
//! - **link**: a node says another one connects something, and no task of that
//!   other node does (see [`statements`] for how a line is read). A task does by
//!   creating or changing the name, or by saying so in a line it commits to or
//!   is done by; listing it under `uses` is not enough, and neither is a line
//!   that leaves the work to another node;
//! - **same thing**: an answer said that names in two languages are one thing.
//!
//! An open join holds the tasks on it: those that declare its names or commit to
//! them. In an older plan, where no task says what it creates, it holds nothing.
//!
//! An **answer** is stored in the front matter of the lowest goal above all the
//! sides. It holds while the sides are the same nodes and none of them was
//! planned again: each side is stored with a hash of its plan.
//!
//! [`busy_files`] lists the files many unfinished tasks touch, with a proposed
//! order. Everything here is pure: a tree in, a list out. Nodes are grouped by
//! name, never compared all with all, because this runs on every read.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;
use serde_json::json;

use crate::conflicts::{interface_clash, shared_names, touched, ClashResolved, InterfaceClash};
use crate::gate::is_test_file;
use crate::schema::{Grain, JoinAnswer, JoinAnswerKind, JoinSide, Node, Priority, Status};
use crate::tree::Tree;
use crate::write::sha256_hex;

mod statements;
pub(crate) use statements::{name_of, without_call};
use statements::{Said, Vocabulary};

/// A file this many unfinished tasks touch is busy.
const BUSY_FILE_TASKS: usize = 5;

const UNKNOWN_LANGUAGE: &str = "unknown";
/// Links join whatever languages their two ends are in.
const ANY_LANGUAGE: &str = "any";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinKind {
    MadeTwice,
    Link,
    SameThing,
}

impl JoinKind {
    fn as_str(self) -> &'static str {
        match self {
            JoinKind::MadeTwice => "made_twice",
            JoinKind::Link => "link",
            JoinKind::SameThing => "same_thing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinState {
    Open,
    Answered,
    /// It was answered, and then a side changed.
    Reopened,
    /// The node that is to do the work has no tasks yet.
    NotKnownYet,
}

impl JoinState {
    /// Whether the join waits for an answer and holds the tasks on it.
    pub fn is_open(self) -> bool {
        matches!(self, JoinState::Open | JoinState::Reopened)
    }
}

/// A line that says who connects something, and the node it is from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Statement {
    pub node_id: String,
    pub text: String,
}

/// The conflict that reports the same makers, and so answers the join.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinConflict {
    pub goal_id: String,
    pub between: [String; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// Made of the kind, the language and the sorted names.
    pub key: String,
    pub kind: JoinKind,
    pub language: String,
    pub names: Vec<String>,
    pub sides: Vec<String>,
    pub state: JoinState,
    pub line: String,
    /// Links only: the nodes said to do the work.
    pub named: Vec<String>,
    pub statements: Vec<Statement>,
    pub provides: Vec<String>,
    pub connects: Vec<String>,
    pub uses: Vec<String>,
    /// The latest stored answer, whether or not it still holds.
    pub answer: Option<JoinAnswer>,
    /// Set when `lambert.conflicts` reports the join too.
    pub conflict: Option<JoinConflict>,
    /// A task that could own it.
    pub candidate: Option<String>,
    /// Links that are not answered only: the nodes in `named` that no task
    /// makes it for.
    unmade: Vec<String>,
    /// The tasks it holds while it is open.
    held: BTreeSet<String>,
}

impl Join {
    /// The unstarted tasks that an open join keeps from being ready.
    pub fn holds(&self) -> impl Iterator<Item = &str> {
        let held = self.state.is_open().then_some(&self.held);
        held.into_iter().flatten().map(String::as_str)
    }

    /// The nodes said to make an open link that no task of theirs makes.
    pub fn unmade(&self) -> &[String] {
        &self.unmade
    }

    /// Whether nothing is left to hold or to raise: every task on the join is
    /// done, or, for a link, every node that is to make it. That those who asked
    /// for a link are done does not make it.
    pub fn is_finished(&self, tree: &Tree, is_done: impl Fn(&str) -> bool) -> bool {
        let is_task = |id: &&String| tree.node(id).is_some_and(|f| f.node.grain == Grain::Task);
        let waited_for: Vec<&String> = match self.kind {
            JoinKind::Link if self.unmade.is_empty() => self.connects.iter().collect(),
            JoinKind::Link => self.unmade.iter().collect(),
            JoinKind::MadeTwice | JoinKind::SameThing => {
                self.sides.iter().filter(is_task).collect()
            }
        };
        !waited_for.is_empty() && waited_for.iter().all(|id| is_done(id))
    }
}

/// One line of the board about an open join.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenJoin {
    pub key: String,
    pub line: String,
}

/// `node_id` gets `after` in its `after`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub node_id: String,
    pub after: String,
}

/// A file many unfinished tasks touch.
#[derive(Debug, Clone, PartialEq)]
pub struct BusyFile {
    pub key: String,
    pub file: String,
    /// The lowest goal above the tasks.
    pub goal_id: String,
    /// In the proposed order.
    pub tasks: Vec<String>,
    /// What is missing for that order to hold.
    pub steps: Vec<Step>,
    pub state: JoinState,
    pub line: String,
    pub answer: Option<JoinAnswer>,
}

/// How far a task is, as far as [`busy_files`] needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Work {
    Started,
    Waiting,
    Finished,
}

/// Every join of every plan in the tree, sorted by key.
pub fn find(tree: &Tree) -> Vec<Join> {
    let mut found: Vec<Join> = plans(tree)
        .flat_map(|plan| {
            let mut joins = plan.made_twice();
            joins.extend(plan.links());
            joins.extend(plan.same_things());
            joins
        })
        .collect();
    found.sort_by(|a, b| (&a.key, &a.sides).cmp(&(&b.key, &b.sides)));
    found
}

/// Every file that [`BUSY_FILE_TASKS`] or more unfinished tasks of one plan
/// touch, test files excepted, each with a proposed order. Sorted by key.
pub fn busy_files(tree: &Tree, work: impl Fn(&str) -> Work) -> Vec<BusyFile> {
    let mut found: Vec<BusyFile> = plans(tree).flat_map(|plan| plan.busy(&work)).collect();
    found.sort_by(|a, b| (&a.key, &a.goal_id).cmp(&(&b.key, &b.goal_id)));
    found
}

/// A hash of what a node has planned: the summary, what it commits to, its
/// files and its names. Not when: `committed_at` may hold only a date.
pub(crate) fn plan_hash(node: &Node) -> String {
    let sorted = |list: &[String]| list.iter().cloned().collect::<BTreeSet<_>>();
    let plan = node.approach.as_ref().map(|a| {
        json!([
            a.summary.trim(),
            a.commits_to,
            sorted(&a.touches),
            sorted(&a.interfaces.creates),
            sorted(&a.interfaces.changes),
            sorted(&a.interfaces.uses),
        ])
    });
    sha256_hex(json!(plan).to_string().as_bytes())[..16].to_string()
}

/// The lowest goal that contains every node in `ids` (a goal contains itself).
pub(crate) fn lowest_goal<'a>(tree: &'a Tree, ids: &[String]) -> Option<&'a str> {
    let chain = |id: &str| -> Vec<&'a Node> {
        let own = tree.node(id).filter(|f| f.node.grain == Grain::Goal);
        own.into_iter()
            .chain(tree.ancestors(id))
            .map(|f| &f.node)
            .collect()
    };
    let (first, rest) = ids.split_first()?;
    let rest: Vec<HashSet<&str>> = rest
        .iter()
        .map(|id| chain(id).iter().map(|n| n.node_id.as_str()).collect())
        .collect();
    chain(first)
        .into_iter()
        .map(|n| n.node_id.as_str())
        .find(|id| rest.iter().all(|above| above.contains(id)))
}

/// The key of a same-thing join: the languages of `tasks` and of the names.
pub(crate) fn same_thing_key(tasks: &[&Node], names: &BTreeSet<String>) -> String {
    let langs = languages(tasks, names);
    let language = if langs.is_empty() {
        UNKNOWN_LANGUAGE.to_string()
    } else {
        join_text(&langs, "+")
    };
    key(JoinKind::SameThing, &language, names)
}

/// Whether `tasks` are all known to be in one language, so that nothing in them
/// is one thing in two. A task whose language is not known may be in another.
pub(crate) fn are_one_language(tasks: &[&Node], names: &BTreeSet<String>) -> bool {
    languages(tasks, names).len() == 1 && tasks.iter().all(|t| !file_languages(t).is_empty())
}

fn languages(tasks: &[&Node], names: &BTreeSet<String>) -> BTreeSet<&'static str> {
    tasks
        .iter()
        .flat_map(|t| file_languages(t))
        .chain(names.iter().filter(|n| n.contains("::")).map(|_| "rust"))
        .collect()
}

/// The extra tasks a plan has for its joins, and how many it may have: 5% of
/// its other tasks, and at least one. `but` is left out of both.
pub(crate) fn extra_tasks(tree: &Tree, root_id: &str, but: Option<&str>) -> (usize, usize) {
    let (extra, own): (Vec<_>, Vec<_>) = tree
        .tasks_beneath(root_id)
        .into_iter()
        .filter(|f| Some(f.node.node_id.as_str()) != but)
        .partition(|f| f.node.for_join.is_some());
    (extra.len(), (own.len() / 20).max(1))
}

fn key(kind: JoinKind, language: &str, names: &BTreeSet<String>) -> String {
    format!("{}:{language}:{}", kind.as_str(), join_text(names, ","))
}

fn made_twice_key(name: &str, language: &str) -> String {
    let names = BTreeSet::from([name.to_string()]);
    key(JoinKind::MadeTwice, language, &names)
}

fn join_text<T: AsRef<str>>(items: impl IntoIterator<Item = T>, between: &str) -> String {
    let items: Vec<T> = items.into_iter().collect();
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    items.join(between)
}

fn in_ticks(names: &BTreeSet<String>) -> String {
    join_text(names.iter().map(|n| format!("`{n}`")), ", ")
}

/// The languages of the files a node touches.
pub(crate) fn file_languages(node: &Node) -> BTreeSet<&'static str> {
    touched(node)
        .iter()
        .filter_map(|path| {
            Some(match path.rsplit('/').next()?.rsplit_once('.')?.1 {
                "rs" => "rust",
                "swift" => "swift",
                "py" => "python",
                "ts" | "tsx" => "typescript",
                "js" | "jsx" | "mjs" | "cjs" => "javascript",
                "go" => "go",
                "rb" => "ruby",
                "php" => "php",
                "java" => "java",
                "kt" => "kotlin",
                "cs" => "csharp",
                "c" => "c",
                "cc" | "cpp" | "cxx" | "hpp" => "cpp",
                "m" | "mm" => "objc",
                "sh" | "bash" => "shell",
                _ => return None,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// One plan
// ---------------------------------------------------------------------------

/// The facts about one root, collected once for all the checks.
struct Plan<'a> {
    tree: &'a Tree,
    root_id: &'a str,
    /// The goals and tasks still in the plan, by id.
    nodes: Vec<PlanNode<'a>>,
    by_id: HashMap<&'a str, usize>,
    /// Whether any task says what it creates; older plans do not.
    uses_creates: bool,
    answers: Vec<&'a JoinAnswer>,
    /// What the nodes' lines are read against; built when first asked for.
    words: OnceCell<Vocabulary>,
    /// What each node needs, as indexes; built when first asked for.
    needs: OnceCell<Vec<Vec<usize>>>,
}

struct PlanNode<'a> {
    node: &'a Node,
    /// The nodes above it, nearest first.
    above: Vec<&'a str>,
}

impl PlanNode<'_> {
    fn is_task(&self) -> bool {
        self.node.grain == Grain::Task
    }

    fn is_within(&self, id: &str) -> bool {
        self.node.node_id == id || self.above.contains(&id)
    }
}

/// Which interface list of a node a name is in.
#[derive(Clone, Copy, PartialEq)]
enum List {
    Creates,
    Changes,
    Uses,
}

fn declared(node: &Node) -> Vec<(List, &str)> {
    node.approach
        .iter()
        .map(|a| &a.interfaces)
        .flat_map(|i| {
            [
                (List::Creates, &i.creates),
                (List::Changes, &i.changes),
                (List::Uses, &i.uses),
            ]
        })
        .flat_map(|(list, names)| names.iter().map(move |n| (list, n.as_str())))
        .collect()
}

fn plans(tree: &Tree) -> impl Iterator<Item = Plan<'_>> {
    // Two files with one id are one root: the first, as for any other node.
    let mut seen = HashSet::new();
    tree.roots()
        .into_iter()
        .filter(move |root| seen.insert(root.node.node_id.as_str()) && is_live(&root.node))
        .map(|root| Plan::of(tree, &root.node))
}

/// Abandoned and superseded nodes are not part of the plan any more.
pub(crate) fn is_live(node: &Node) -> bool {
    node.status != Status::Abandoned && node.superseded_by.is_none()
}

impl<'a> Plan<'a> {
    fn of(tree: &'a Tree, root: &'a Node) -> Self {
        let mut nodes: Vec<PlanNode<'a>> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack: Vec<(&'a str, Vec<&'a str>)> = vec![(&root.node_id, Vec::new())];
        while let Some((id, above)) = stack.pop() {
            let Some(file) = tree.node(id).filter(|f| is_live(&f.node)) else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            let mut beneath = vec![id];
            beneath.extend(&above);
            for child in tree.children(id) {
                stack.push((&child.node.node_id, beneath.clone()));
            }
            nodes.push(PlanNode {
                node: &file.node,
                above,
            });
        }
        nodes.sort_by_key(|n| n.node.node_id.as_str());
        Plan {
            tree,
            root_id: &root.node_id,
            by_id: nodes
                .iter()
                .enumerate()
                .map(|(i, n)| (n.node.node_id.as_str(), i))
                .collect(),
            uses_creates: nodes.iter().filter(|n| n.is_task()).any(|n| {
                n.node
                    .approach
                    .as_ref()
                    .is_some_and(|a| !a.interfaces.creates.is_empty())
            }),
            answers: nodes.iter().flat_map(|n| &n.node.joins).collect(),
            words: OnceCell::new(),
            needs: OnceCell::new(),
            nodes,
        }
    }

    fn node(&self, id: &str) -> Option<&PlanNode<'a>> {
        self.by_id.get(id).map(|&i| &self.nodes[i])
    }

    fn is_task(&self, id: &str) -> bool {
        self.node(id).is_some_and(PlanNode::is_task)
    }

    fn id(&self, i: usize) -> &'a str {
        &self.nodes[i].node.node_id
    }

    fn ids(&self, of: &[usize]) -> Vec<String> {
        let mut ids: Vec<String> = of.iter().map(|&i| self.id(i).to_string()).collect();
        ids.sort();
        ids
    }

    fn words(&self) -> &Vocabulary {
        self.words.get_or_init(|| {
            let ids = self.nodes.iter().map(|n| n.node.node_id.as_str());
            let names = self.nodes.iter().flat_map(|n| declared(n.node));
            Vocabulary::new(self.root_id, ids, names.map(|(_, name)| name))
        })
    }

    /// The tasks among `sides` that an open join holds: none in an older plan,
    /// which was not written with joins in mind.
    fn held(&self, sides: impl IntoIterator<Item = usize>) -> BTreeSet<String> {
        sides
            .into_iter()
            .filter(|&i| self.uses_creates && self.nodes[i].is_task())
            .map(|i| self.id(i).to_string())
            .collect()
    }

    /// The nodes that must be finished before node `i`, at any remove.
    fn needed_by(&self, i: usize) -> Vec<bool> {
        let needs = self.needs.get_or_init(|| {
            self.nodes
                .iter()
                .map(|n| {
                    let needs = self.tree.needs(&n.node.node_id);
                    needs
                        .iter()
                        .filter_map(|id| self.by_id.get(id).copied())
                        .collect()
                })
                .collect()
        });
        let mut reached = vec![false; self.nodes.len()];
        let mut stack = needs[i].clone();
        while let Some(next) = stack.pop() {
            if !std::mem::replace(&mut reached[next], true) {
                stack.extend(&needs[next]);
            }
        }
        reached
    }

    /// The tasks at or beneath node `id`.
    fn tasks_within<'s>(&'s self, id: &'s str) -> impl Iterator<Item = usize> + 's {
        (0..self.nodes.len())
            .filter(move |&i| self.nodes[i].is_task() && self.nodes[i].is_within(id))
    }

    /// The interface list that says a node makes a name.
    fn made_by(&self) -> List {
        if self.uses_creates {
            List::Creates
        } else {
            List::Changes
        }
    }

    /// Whether `list` of node `i` has one of `names`, compared by last part.
    fn lists(&self, i: usize, list: List, names: &BTreeSet<String>) -> bool {
        declared(self.nodes[i].node)
            .iter()
            .any(|(l, n)| *l == list && names.contains(&name_of(n)))
    }

    // -- answers --------------------------------------------------------------

    /// The latest answer stored under `key`.
    fn answer(&self, key: &str) -> Option<&'a JoinAnswer> {
        let same_key = self.answers.iter().filter(|a| a.key == key);
        same_key.max_by_key(|a| a.at).copied()
    }

    /// Whether `answer` was given about exactly `sides`, as they still are. An
    /// owner that was not a side then may have become one since: taking the
    /// work on is what the answer asked of it.
    fn still_holds(&self, answer: &JoinAnswer, sides: &[String]) -> bool {
        let was_side = |id: &str| answer.sides.iter().any(|s| s.node_id == id);
        let now: BTreeSet<&str> = sides
            .iter()
            .map(String::as_str)
            .filter(|id| was_side(id) || answer.owner.as_deref() != Some(id))
            .collect();
        let then: BTreeSet<&str> = answer.sides.iter().map(|s| s.node_id.as_str()).collect();
        now == then && answer.sides.iter().all(|s| self.is_unchanged(s))
    }

    fn is_unchanged(&self, side: &JoinSide) -> bool {
        self.node(&side.node_id)
            .is_some_and(|n| plan_hash(n.node) == side.hash)
    }

    /// The state of a join that no task and no conflict settles.
    fn answered_or_open(&self, answer: Option<&JoinAnswer>, sides: &[String]) -> JoinState {
        match answer {
            None => JoinState::Open,
            Some(a) if self.still_holds(a, sides) => JoinState::Answered,
            Some(_) => JoinState::Reopened,
        }
    }

    // -- the same thing made twice --------------------------------------------

    fn made_twice(&self) -> Vec<Join> {
        let mut makers: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        let mut users: HashMap<&str, Vec<usize>> = HashMap::new();
        let made_by = self.made_by();
        let declared_beneath = self.declared_beneath();
        for (i, n) in self.nodes.iter().enumerate() {
            for (list, raw) in declared(n.node) {
                let name = without_call(raw);
                let group = if list == made_by {
                    if !n.is_task() && declared_beneath.contains(&(self.id(i), name)) {
                        continue;
                    }
                    makers.entry(name).or_default()
                } else if list == List::Uses {
                    users.entry(name).or_default()
                } else {
                    continue;
                };
                if !name.is_empty() && group.last() != Some(&i) {
                    group.push(i);
                }
            }
        }

        let mut found = Vec::new();
        for (name, makers) in makers {
            let lowest: Vec<usize> = makers
                .iter()
                .copied()
                .filter(|&i| {
                    let is_above = |j: &usize| self.nodes[*j].above.contains(&self.id(i));
                    !makers.iter().any(is_above)
                })
                .collect();
            let mut seen: Vec<Vec<usize>> = Vec::new();
            for (language, group) in self.by_language(name, &lowest) {
                let pairs = self.clashing_pairs(name, language, &group);
                let sides: BTreeSet<usize> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
                let sides: Vec<usize> = sides.into_iter().collect();
                // Tasks with files in two languages clash once, not twice.
                if sides.is_empty() || seen.contains(&sides) {
                    continue;
                }
                let uses = users.get(name).map(|u| self.ids(u)).unwrap_or_default();
                found.push(self.made_twice_join(name, language, &sides, &pairs, uses));
                seen.push(sides);
            }
        }
        found
    }

    /// `(goal, name)` for each name a task beneath the goal declares.
    fn declared_beneath(&self) -> HashSet<(&'a str, &'a str)> {
        let mut out = HashSet::new();
        for n in self.nodes.iter().filter(|n| n.is_task()) {
            for (_, name) in declared(n.node) {
                out.extend(n.above.iter().map(|goal| (*goal, without_call(name))));
            }
        }
        out
    }

    /// `makers` of `name`, once for each language two of them may share. A
    /// maker whose language is not known may share any.
    fn by_language(&self, name: &str, makers: &[usize]) -> Vec<(&'static str, Vec<usize>)> {
        if makers.len() < 2 {
            return Vec::new();
        }
        let of: Vec<BTreeSet<&'static str>> = makers
            .iter()
            .map(|&i| {
                if name.contains("::") {
                    BTreeSet::from(["rust"])
                } else {
                    file_languages(self.nodes[i].node)
                }
            })
            .collect();
        let known: BTreeSet<&'static str> = of.iter().flatten().copied().collect();
        if known.is_empty() {
            return vec![(UNKNOWN_LANGUAGE, makers.to_vec())];
        }
        known
            .into_iter()
            .map(|language| {
                let group = makers
                    .iter()
                    .zip(&of)
                    .filter(|(_, langs)| langs.is_empty() || langs.contains(language))
                    .map(|(&i, _)| i)
                    .collect();
                (language, group)
            })
            .collect()
    }

    /// Every two of `group`. In an older plan, which does not tell making from
    /// changing, two that touch one file in a known order are left out: the
    /// second is an edit. Two that were asked about stay, as the answer may be
    /// what ordered them.
    fn clashing_pairs(&self, name: &str, language: &str, group: &[usize]) -> Vec<(usize, usize)> {
        let answer = self.answer(&made_twice_key(name, language));
        let was_asked = |i: usize| {
            let was_side = |s: &JoinSide| s.node_id == self.id(i);
            answer.is_some_and(|a| a.sides.iter().any(was_side))
        };
        let files: Vec<BTreeSet<String>> =
            group.iter().map(|&i| touched(self.nodes[i].node)).collect();
        let needed: Vec<Vec<bool>> = if self.uses_creates {
            Vec::new()
        } else {
            group.iter().map(|&i| self.needed_by(i)).collect()
        };
        let mut pairs = Vec::new();
        for (x, &a) in group.iter().enumerate() {
            for (y, &b) in group.iter().enumerate().skip(x + 1) {
                let is_edit = !self.uses_creates
                    && needed[x][b] != needed[y][a]
                    && !files[x].is_disjoint(&files[y])
                    && !(was_asked(a) && was_asked(b));
                if !is_edit {
                    pairs.push((a, b));
                }
            }
        }
        pairs
    }

    fn made_twice_join(
        &self,
        name: &str,
        language: &str,
        makers: &[usize],
        pairs: &[(usize, usize)],
        uses: Vec<String>,
    ) -> Join {
        let key = made_twice_key(name, language);
        let sides = self.ids(makers);
        let conflict = self.conflict_over(name, pairs);
        let mut answer = self.answer(&key);
        let mut held = self.held(makers.iter().copied());
        let state = match &conflict {
            Some((_, in_conflict)) if in_conflict.is_empty() => {
                // The conflict settles it, so an answer that no longer holds
                // is nobody's.
                answer = answer.filter(|a| self.still_holds(a, &sides));
                JoinState::Answered
            }
            Some((_, in_conflict)) => {
                // What the conflict holds is not held twice.
                held.retain(|id| !in_conflict.contains(id));
                JoinState::Open
            }
            None => self.answered_or_open(answer, &sides),
        };
        let (last, others) = sides.split_last().expect("a join has sides");
        let owner = self.owner(state, answer);
        Join {
            line: format!("`{name}` is made by {} and {last}", others.join(", ")),
            provides: owner.map_or_else(|| sides.clone(), |o| vec![o]),
            candidate: sides.iter().find(|s| self.is_task(s)).cloned(),
            language: language.to_string(),
            kind: JoinKind::MadeTwice,
            names: vec![name.to_string()],
            named: Vec::new(),
            statements: Vec::new(),
            connects: Vec::new(),
            unmade: Vec::new(),
            held,
            answer: answer.cloned(),
            conflict: conflict.map(|(c, _)| c),
            key,
            sides,
            state,
            uses,
        }
    }

    fn owner(&self, state: JoinState, answer: Option<&JoinAnswer>) -> Option<String> {
        answer
            .filter(|_| state == JoinState::Answered)
            .and_then(|a| a.owner.clone())
    }

    /// The conflict over `name` between every one of `pairs`, and the nodes it
    /// holds: none once all of it is resolved. Order alone is no excuse for two
    /// goals whose tasks make one name in different files, so such a pair is no
    /// conflict's to answer.
    fn conflict_over(
        &self,
        name: &str,
        pairs: &[(usize, usize)],
    ) -> Option<(JoinConflict, BTreeSet<String>)> {
        let mut clashes: Vec<InterfaceClash> = Vec::new();
        let mut held = BTreeSet::new();
        for &(a, b) in pairs {
            let (x, y) = (self.nodes[a].node, self.nodes[b].node);
            // A conflict compares names as written, so it may miss this one.
            if !shared_names(x, y).iter().any(|n| without_call(n) == name) {
                return None;
            }
            let clash = interface_clash(self.tree, x, y)?;
            if clash.resolved == Some(ClashResolved::GoalOrder)
                && touched(x).is_disjoint(&touched(y))
            {
                return None;
            }
            if clash.resolved.is_none() {
                held.extend(clash.between.clone());
            }
            clashes.push(clash);
        }
        let open = clashes.iter().position(|c| c.resolved.is_none());
        let shown = clashes.swap_remove(open.unwrap_or(0));
        let conflict = JoinConflict {
            goal_id: shown.goal_id,
            between: shown.between,
        };
        Some((conflict, held))
    }

    // -- links ----------------------------------------------------------------

    fn links(&self) -> Vec<Join> {
        let words = self.words();
        let stated = self.stated(words);
        if stated.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<&str> = stated
            .iter()
            .flat_map(|s| s.said.names.iter().map(String::as_str))
            .collect();
        let mentions: Vec<Mentions> = self
            .nodes
            .iter()
            .map(|n| {
                if n.is_task() {
                    Mentions::of(n, words, &wanted)
                } else {
                    Mentions::default()
                }
            })
            .collect();
        group_by_name(stated)
            .iter()
            .filter_map(|group| self.link(group, &mentions))
            .collect()
    }

    /// Every link statement in what the nodes commit to.
    fn stated(&self, words: &Vocabulary) -> Vec<Stated<'a>> {
        let mut out = Vec::new();
        for (from, n) in self.nodes.iter().enumerate() {
            let own = n.node.node_id.as_str();
            for text in n.node.approach.iter().flat_map(|a| &a.commits_to) {
                for said in words.said(text) {
                    let names_another = said.subject != own || words.refers_to_another(text, own);
                    if !said.negated && names_another {
                        out.push(Stated { from, text, said });
                    }
                }
            }
        }
        out
    }

    /// The join of one group of statements, unless tasks make the link and
    /// nobody was asked about it. Each statement is for the node it names: what
    /// a task elsewhere does is no answer to it, unless that task was made the
    /// owner.
    fn link(&self, group: &[Stated], mentions: &[Mentions]) -> Option<Join> {
        let names: BTreeSet<String> = group.iter().flat_map(|s| s.said.names.clone()).collect();
        let key = key(JoinKind::Link, ANY_LANGUAGE, &names);
        let answer = self.answer(&key);

        let named: BTreeSet<&str> = group.iter().map(|s| s.said.subject.as_str()).collect();
        let owner = answer.and_then(|a| a.owner.as_deref());
        let is_made = |s: &&Stated| {
            let own = [Some(s.said.subject.as_str()), owner];
            let tasks: Vec<&Mentions> = own
                .into_iter()
                .flatten()
                .flat_map(|id| self.tasks_within(id))
                .map(|task| &mentions[task])
                .collect();
            if s.said.apart {
                let has_maker = |name| tasks.iter().any(|t| t.made.contains(name));
                return s.said.names.iter().all(has_maker);
            }
            // The ends of a link meet in one task.
            tasks.iter().any(|t| s.said.names.is_subset(&t.made))
        };
        let unmade: Vec<&Stated> = group.iter().filter(|s| !is_made(s)).collect();
        if unmade.is_empty() && answer.is_none() {
            return None;
        }

        // An extra task that settles the join is not a side of it.
        let on_it: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| mentions[i].is_on(&names))
            .filter(|&i| self.nodes[i].node.for_join.as_deref() != Some(key.as_str()))
            .collect();
        let sides: BTreeSet<usize> = on_it
            .iter()
            .copied()
            .chain(group.iter().map(|s| s.from))
            .collect();
        let held = self.held(sides.iter().copied());
        let sides = self.ids(&sides.into_iter().collect::<Vec<_>>());
        let state = self.link_state(answer, &sides, &unmade);

        let listing = |list: List| -> Vec<String> {
            let has = |i: &usize| self.lists(*i, list, &names);
            self.ids(&on_it.iter().copied().filter(has).collect::<Vec<_>>())
        };
        let provides = listing(self.made_by());
        let uses = listing(List::Uses);
        let unmade: BTreeSet<&str> = unmade
            .iter()
            .filter(|_| state != JoinState::Answered)
            .map(|s| s.said.subject.as_str())
            .collect();
        let asked = if unmade.is_empty() { &named } else { &unmade };
        let workers: BTreeSet<usize> = asked
            .iter()
            .copied()
            .chain(owner)
            .flat_map(|id| self.tasks_within(id))
            .collect();
        let candidate = workers
            .iter()
            .find(|w| on_it.contains(w))
            .or_else(|| workers.iter().next());
        let to_strings = |ids: &BTreeSet<&str>| ids.iter().map(|id| id.to_string()).collect();
        Some(Join {
            line: self.link_line(&names, asked, state),
            provides,
            connects: self
                .owner(state, answer)
                .map_or_else(|| to_strings(&named), |o| vec![o]),
            uses,
            candidate: candidate.map(|&w| self.id(w).to_string()),
            statements: self.statements(group),
            language: ANY_LANGUAGE.to_string(),
            kind: JoinKind::Link,
            names: names.into_iter().collect(),
            answer: answer.cloned(),
            conflict: None,
            key,
            sides,
            state,
            held,
            unmade: to_strings(&unmade),
            named: to_strings(&named),
        })
    }

    /// The state of a link, given the statements whose link no task makes.
    fn link_state(
        &self,
        answer: Option<&JoinAnswer>,
        sides: &[String],
        unmade: &[&Stated],
    ) -> JoinState {
        if unmade.is_empty() {
            return JoinState::Answered;
        }
        let has_no_tasks = |s: &&Stated| self.tasks_within(&s.said.subject).next().is_none();
        match self.answered_or_open(answer, sides) {
            JoinState::Answered => JoinState::Answered,
            _ if unmade.iter().any(has_no_tasks) => JoinState::NotKnownYet,
            state => state,
        }
    }

    /// The lines of `group`, each once.
    fn statements(&self, group: &[Stated]) -> Vec<Statement> {
        let mut statements: Vec<Statement> = Vec::new();
        for s in group {
            let statement = Statement {
                node_id: self.id(s.from).to_string(),
                text: s.text.to_string(),
            };
            if !statements.contains(&statement) {
                statements.push(statement);
            }
        }
        statements
    }

    /// What is wrong with a link that the nodes in `asked` are to make.
    fn link_line(
        &self,
        names: &BTreeSet<String>,
        asked: &BTreeSet<&str>,
        state: JoinState,
    ) -> String {
        let what = in_ticks(names);
        // A goal and a task beneath it are one side.
        let lowest: Vec<&str> = asked
            .iter()
            .copied()
            .filter(|n| {
                let is_above =
                    |o: &&str| *o != *n && self.node(o).is_some_and(|node| node.is_within(n));
                !asked.iter().any(is_above)
            })
            .collect();
        let who = join_text(&lowest, " and ");
        if state == JoinState::NotKnownYet {
            return format!("{who} is to connect {what}, and has no tasks yet");
        }
        match lowest.as_slice() {
            [one] if self.is_task(one) => {
                format!("{one} is to connect {what}, and does not mention it")
            }
            [_] => format!("no task of {who} connects {what}"),
            _ => format!("each side names the other to connect {what} ({who}), and no task does"),
        }
    }

    // -- the same thing in two languages --------------------------------------

    /// The joins that an answer made: nothing in the plan shows them.
    fn same_things(&self) -> Vec<Join> {
        let prefix = format!("{}:", JoinKind::SameThing.as_str());
        let keys: BTreeSet<&str> = self
            .answers
            .iter()
            .map(|a| a.key.as_str())
            .filter(|k| k.starts_with(&prefix))
            .collect();
        keys.into_iter()
            .filter_map(|key| self.same_thing(key, self.answer(key)?))
            .collect()
    }

    fn same_thing(&self, key: &str, answer: &JoinAnswer) -> Option<Join> {
        let live: Vec<usize> = answer
            .sides
            .iter()
            .filter_map(|s| self.by_id.get(s.node_id.as_str()).copied())
            .collect();
        let names: BTreeSet<String> = answer.names.iter().cloned().collect();
        let tasks: Vec<&Node> = live.iter().map(|&i| self.nodes[i].node).collect();
        if live.len() < 2 || are_one_language(&tasks, &names) {
            return None;
        }
        let sides = self.ids(&live);
        let state = self.answered_or_open(Some(answer), &sides);
        let last_parts: BTreeSet<String> = names.iter().map(|n| name_of(n)).collect();
        let wanted: HashSet<&str> = last_parts.iter().map(String::as_str).collect();
        let held =
            self.held(live.iter().copied().filter(|&i| {
                Mentions::of(&self.nodes[i], self.words(), &wanted).is_on(&last_parts)
            }));
        let (uses, provides): (Vec<String>, Vec<String>) = sides.iter().cloned().partition(|s| {
            self.by_id.get(s.as_str()).is_some_and(|&i| {
                self.lists(i, List::Uses, &last_parts) && !self.lists(i, List::Creates, &last_parts)
            })
        });
        Some(Join {
            key: key.to_string(),
            kind: JoinKind::SameThing,
            language: key.split(':').nth(1).unwrap_or_default().to_string(),
            line: format!(
                "{} is one thing in {}",
                in_ticks(&names),
                sides.join(" and ")
            ),
            names: names.into_iter().collect(),
            candidate: sides.first().cloned(),
            named: Vec::new(),
            statements: Vec::new(),
            connects: Vec::new(),
            unmade: Vec::new(),
            held,
            answer: Some(answer.clone()),
            conflict: None,
            provides,
            uses,
            sides,
            state,
        })
    }

    // -- busy files -----------------------------------------------------------

    fn busy(&self, work: &impl Fn(&str) -> Work) -> Vec<BusyFile> {
        let mut touching: BTreeMap<String, Vec<(usize, Work)>> = BTreeMap::new();
        for (i, n) in self.nodes.iter().enumerate().filter(|(_, n)| n.is_task()) {
            let work = work(&n.node.node_id);
            if work == Work::Finished {
                continue;
            }
            for file in touched(n.node).into_iter().filter(|f| !is_test_file(f)) {
                touching.entry(file).or_default().push((i, work));
            }
        }
        touching
            .into_iter()
            .filter(|(_, tasks)| tasks.len() >= BUSY_FILE_TASKS)
            .filter_map(|(file, tasks)| self.busy_file(file, tasks))
            .collect()
    }

    fn busy_file(&self, file: String, tasks: Vec<(usize, Work)>) -> Option<BusyFile> {
        let key = format!("busy_file:{file}");
        let (order, steps) = self.proposed_order(tasks);
        let goal_id = lowest_goal(self.tree, &order)?.to_string();
        let answer = self.answer(&key);
        // Unlike a join, what each task plans does not matter here: only a new
        // task on the file does.
        let is_old =
            |id: &String| answer.is_some_and(|a| a.sides.iter().any(|side| side.node_id == *id));
        let state = if steps.is_empty() || order.iter().all(is_old) {
            JoinState::Answered
        } else if answer.is_some() {
            JoinState::Reopened
        } else {
            JoinState::Open
        };
        Some(BusyFile {
            line: format!("{} tasks touch {file}; proposed order ready", order.len()),
            answer: answer.cloned(),
            key,
            file,
            goal_id,
            tasks: order,
            steps,
            state,
        })
    }

    /// The order `tasks` have already, ties broken by those under way first,
    /// then by priority, then by id; and the steps missing from each to the
    /// next. A step only ever points back along that order, so it makes no loop.
    fn proposed_order(&self, tasks: Vec<(usize, Work)>) -> (Vec<String>, Vec<Step>) {
        let needed: HashMap<usize, Vec<bool>> =
            tasks.iter().map(|&(i, _)| (i, self.needed_by(i))).collect();
        let rank = |&(i, work): &(usize, Work)| {
            let node = self.nodes[i].node;
            (work, Priority::sort_rank(node.priority), self.id(i))
        };
        let mut left = tasks;
        left.sort_by_key(rank);
        let mut order: Vec<(usize, Work)> = Vec::new();
        while !left.is_empty() {
            let is_next =
                |&(i, _): &(usize, Work)| !left.iter().any(|&(o, _)| o != i && needed[&i][o]);
            // Tasks that already wait for each other have no first one.
            let next = left.iter().position(is_next).unwrap_or(0);
            order.push(left.remove(next));
        }
        let steps = order
            .windows(2)
            .filter(|pair| {
                let (before, (next, work)) = (pair[0].0, pair[1]);
                let parent = self.nodes[next].node.parent_id.as_deref();
                work == Work::Waiting
                    && !needed[&next][before]
                    && !needed[&before][next]
                    && parent
                        .is_some_and(|p| self.tree.may_wait_for(self.id(next), p, self.id(before)))
            })
            .map(|pair| Step {
                node_id: self.id(pair[1].0).to_string(),
                after: self.id(pair[0].0).to_string(),
            })
            .collect();
        let order = order.iter().map(|&(i, _)| self.id(i).to_string()).collect();
        (order, steps)
    }
}

// ---------------------------------------------------------------------------
// Statements and mentions
// ---------------------------------------------------------------------------

/// A link statement, and the node and line it is from.
struct Stated<'a> {
    from: usize,
    text: &'a str,
    said: Said,
}

/// Statements that share a name are about one link.
fn group_by_name(stated: Vec<Stated>) -> Vec<Vec<Stated>> {
    let mut group_of: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<Vec<Stated>> = Vec::new();
    for s in stated {
        let shared: BTreeSet<usize> = s
            .said
            .names
            .iter()
            .filter_map(|n| group_of.get(n).copied())
            .collect();
        let mut merged: Vec<Stated> = Vec::new();
        for g in &shared {
            merged.append(&mut groups[*g]);
        }
        merged.push(s);
        for name in merged.iter().flat_map(|s| &s.said.names) {
            group_of.insert(name.clone(), groups.len());
        }
        groups.push(merged);
    }
    groups.retain(|g| !g.is_empty());
    for g in &mut groups {
        g.sort_by_key(|s| s.from);
    }
    groups
}

/// What a task says of the names the statements are about, by last part.
#[derive(Default)]
struct Mentions {
    /// It creates or changes them, or a line it commits to or is done by has
    /// them as code and does not leave the work to another node.
    made: BTreeSet<String>,
    /// They are in its interfaces, or written as code in a line it commits to.
    declared: BTreeSet<String>,
}

impl Mentions {
    fn of(n: &PlanNode, words: &Vocabulary, wanted: &HashSet<&str>) -> Mentions {
        let mut out = Mentions::default();
        for (list, name) in declared(n.node) {
            let name = name_of(name);
            if !wanted.contains(name.as_str()) {
                continue;
            }
            if list != List::Uses {
                out.made.insert(name.clone());
            }
            out.declared.insert(name);
        }
        for line in n.node.approach.iter().flat_map(|a| &a.commits_to) {
            let named = out.read(line, n, words, wanted);
            out.declared.extend(named);
        }
        if let Some(line) = &n.node.done_when {
            out.read(line, n, words, wanted);
        }
        out
    }

    /// Takes the names `line` says the task makes, and gives every name in it. A
    /// plain word that happens to be a name is none.
    fn read(
        &mut self,
        line: &str,
        n: &PlanNode,
        words: &Vocabulary,
        wanted: &HashSet<&str>,
    ) -> BTreeSet<String> {
        // Most text names nothing of interest, and reading words is slow.
        if !wanted.iter().any(|name| line.contains(name)) {
            return BTreeSet::new();
        }
        let mut named = words.names_in(line);
        named.retain(|name| wanted.contains(name.as_str()));
        if !words.hands_off(line, |id| n.is_within(id)) {
            let said = words.said(line).into_iter();
            let denied: BTreeSet<String> =
                said.filter(|s| s.negated).flat_map(|s| s.names).collect();
            self.made.extend(named.difference(&denied).cloned());
        }
        named
    }

    /// Whether the task is a side of a join about one of `names`.
    fn is_on(&self, names: &BTreeSet<String>) -> bool {
        !names.is_disjoint(&self.declared)
    }
}

/// An answer's sides as they are now.
pub(crate) fn sides_now(tree: &Tree, ids: &[String]) -> Vec<JoinSide> {
    ids.iter()
        .filter_map(|id| tree.node(id))
        .map(|f| JoinSide {
            node_id: f.node.node_id.clone(),
            hash: plan_hash(&f.node),
        })
        .collect()
}

/// Whether an answer of this kind orders the tasks of a busy file, rather than
/// settling a join.
pub(crate) fn is_about_order(answer: JoinAnswerKind) -> bool {
    matches!(answer, JoinAnswerKind::Order | JoinAnswerKind::SideBySide)
}
