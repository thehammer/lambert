//! Built against planned: the names each pull request adds, compared with the
//! plan and with the other pull requests of the same plan.
//!
//! [`compare`] is pure and is the one comparison, used by the live view and by
//! [`crate::replay`]. It only warns: nothing here changes a status or holds a
//! task. Three warnings:
//!
//! - **planned elsewhere**: a pull request adds a name another task plans;
//! - **added twice**: pull requests of two tasks add one name;
//! - **never appeared**: a name a task was to create is on no added line of
//!   its pull requests, all of which were read completely.
//!
//! The first two are one warning for each pair of tasks. A warning is answered
//! like a join, by an entry in `joins` on the lowest goal above its tasks; the
//! answer holds while their plans are unchanged and the warning has no name it
//! did not have then.
//!
//! What was not read is never called clean.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::joins::{
    file_languages, is_live, name_of, plan_hash, without_call, Join, JoinState, OpenJoin,
};
use crate::pr_names::{identity, words, NameKind, PrName, PrNames};
use crate::schema::{Grain, JoinAnswer, JoinAnswerKind, Node};
use crate::sources::{PrNamesFact, PrStatus};
use crate::tree::Tree;

/// The longest line of a warning, in characters.
const LINE_LIMIT: usize = 200;

/// One pull request linked to one node, and what the host knows of its names.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltPr {
    pub node_id: String,
    /// Canonical; the number is read from a `…/pull/N` ending.
    pub url: String,
    pub status: PrStatus,
    pub facts: PrNamesFact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningKind {
    PlannedElsewhere,
    AddedTwice,
    NeverAppeared,
}

/// One name of a warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarnedName {
    /// `None` for a name that never appeared: a plan does not say its kind.
    pub kind: Option<NameKind>,
    pub name: String,
    pub language: Option<String>,
    /// The files the pull requests added it in.
    pub files: Vec<String>,
}

impl WarnedName {
    /// The name as an answer stores it.
    pub(crate) fn stored(&self) -> String {
        self.kind
            .map_or_else(|| self.name.clone(), |k| identity(k, &self.name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrRef {
    pub url: String,
    pub number: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Warning {
    /// Made of the tasks only, so that it outlives a later push.
    pub key: String,
    pub kind: WarningKind,
    /// Sorted.
    pub tasks: Vec<String>,
    pub prs: Vec<PrRef>,
    /// Types first.
    pub names: Vec<WarnedName>,
    /// One line: code names, node ids and pull request numbers, no UI text.
    pub line: String,
    pub state: JoinState,
    /// The latest stored answer, whether or not it still holds.
    pub answer: Option<JoinAnswer>,
}

impl Warning {
    /// A warning as first found, its line starting with `before`.
    fn unanswered(
        key: String,
        kind: WarningKind,
        before: &str,
        tasks: Vec<String>,
        prs: Vec<PrRef>,
        names: Vec<WarnedName>,
    ) -> Warning {
        Warning {
            line: line(before, &names, &prs),
            key,
            kind,
            tasks,
            prs,
            names,
            state: JoinState::Open,
            answer: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.state.is_open()
    }

    /// The one answer that settles it.
    pub(crate) fn settled_by(&self) -> JoinAnswerKind {
        match self.kind {
            WarningKind::NeverAppeared => JoinAnswerKind::Dropped,
            WarningKind::PlannedElsewhere | WarningKind::AddedTwice => JoinAnswerKind::Separate,
        }
    }
}

/// A new type or setting that no task declared and no other pull request adds.
/// Not a warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Information {
    pub node_id: String,
    pub pr: PrRef,
    pub kind: NameKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    NotChecked,
    Clean,
    Warnings,
}

/// The answer for one pull request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrCheck {
    pub state: CheckState,
    /// Why it was not checked, or not completely.
    pub why: Option<String>,
    /// Not all of the pull request was read.
    pub partial: bool,
    /// The commit the names were read from, and so the answer was made for.
    pub head: Option<String>,
    /// Its warnings with no answer.
    pub warnings: Vec<Warning>,
    /// The open joins on its task.
    pub open_joins: Vec<OpenJoin>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Built {
    /// Sorted by key; answered ones too.
    pub warnings: Vec<Warning>,
    pub information: Vec<Information>,
    /// By canonical URL: every pull request given that is on a node of `tree`.
    pub checks: BTreeMap<String, PrCheck>,
}

/// Compare the pull requests with the plans of `tree` and with each other.
/// `joins` are the tree's own, from [`crate::joins::find`].
pub fn compare(tree: &Tree, prs: &[BuiltPr], joins: &[Join]) -> Built {
    let prs = gather(tree, prs);
    let mut by_root: BTreeMap<&str, Vec<&Pr>> = BTreeMap::new();
    for pr in prs.values().filter(|p| p.is_compared()) {
        let roots: BTreeSet<&str> = pr.nodes.iter().filter_map(|n| root_of(tree, n)).collect();
        for root in roots {
            by_root.entry(root).or_default().push(pr);
        }
    }

    let kept_apart = kept_apart(joins);
    let mut built = Built::default();
    for (root, prs) in by_root {
        let plan = Plan::of(tree, root, prs);
        let mut pairs = Pairs::default();
        plan.planned_elsewhere(&kept_apart, &mut pairs);
        plan.added_twice(&kept_apart, &mut pairs);
        let mut warnings = pairs.into_warnings(&plan);
        warnings.extend(plan.never_appeared());
        for warning in &mut warnings {
            plan.answer(warning);
        }
        built.warnings.extend(warnings);
        built.information.extend(plan.information());
    }
    built.warnings.sort_by(|a, b| a.key.cmp(&b.key));
    built.information.sort_by(|a, b| {
        (&a.node_id, &a.pr.url, a.kind, &a.name).cmp(&(&b.node_id, &b.pr.url, b.kind, &b.name))
    });
    built.checks = checks(&prs, &built.warnings, joins);
    built
}

// ---------------------------------------------------------------------------
// Pull requests
// ---------------------------------------------------------------------------

/// One pull request, however many nodes it is linked to.
struct Pr<'a> {
    url: &'a str,
    status: PrStatus,
    facts: &'a PrNamesFact,
    /// Every node of the tree it is linked to.
    all_nodes: BTreeSet<&'a str>,
    /// Those still in a plan, without a goal above another of them.
    nodes: BTreeSet<&'a str>,
}

impl<'a> Pr<'a> {
    fn names(&self) -> Option<&'a PrNames> {
        match self.facts {
            PrNamesFact::Checked { names, .. } => Some(names),
            PrNamesFact::NotChecked { .. } => None,
        }
    }

    /// The names it adds; none when it was not checked.
    fn added(&self) -> impl Iterator<Item = &'a PrName> {
        self.names().into_iter().flat_map(|n| &n.names)
    }

    fn is_compared(&self) -> bool {
        self.status != PrStatus::Closed && !self.nodes.is_empty()
    }

    fn reference(&self) -> PrRef {
        PrRef {
            url: self.url.to_string(),
            number: number_of(self.url),
        }
    }
}

fn number_of(url: &str) -> Option<u64> {
    url.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

fn gather<'a>(tree: &Tree, prs: &'a [BuiltPr]) -> BTreeMap<&'a str, Pr<'a>> {
    let mut out: BTreeMap<&str, Pr> = BTreeMap::new();
    for pr in prs {
        if tree.node(&pr.node_id).is_none() {
            continue;
        }
        let entry = out.entry(&pr.url).or_insert_with(|| Pr {
            url: &pr.url,
            status: pr.status,
            facts: &pr.facts,
            all_nodes: BTreeSet::new(),
            nodes: BTreeSet::new(),
        });
        entry.all_nodes.insert(&pr.node_id);
    }
    for pr in out.values_mut() {
        let live: Vec<&str> = pr
            .all_nodes
            .iter()
            .copied()
            .filter(|id| is_in_plan(tree, id))
            .collect();
        let is_above_another = |id: &str| live.iter().any(|other| is_above(tree, id, other));
        pr.nodes = live
            .iter()
            .copied()
            .filter(|id| !is_above_another(id))
            .collect();
    }
    out
}

fn is_in_plan(tree: &Tree, id: &str) -> bool {
    let own = tree.node(id).is_some_and(|f| is_live(&f.node));
    own && tree.ancestors(id).iter().all(|f| is_live(&f.node))
}

fn is_above(tree: &Tree, above: &str, id: &str) -> bool {
    tree.ancestors(id).iter().any(|f| f.node.node_id == above)
}

fn root_of<'a>(tree: &'a Tree, id: &str) -> Option<&'a str> {
    tree.root_of(id).map(|r| r.node.node_id.as_str())
}

// ---------------------------------------------------------------------------
// One plan
// ---------------------------------------------------------------------------

/// The names two tasks may keep apart: `(last part) → the sides of each answer`.
type KeptApart<'a> = HashMap<String, Vec<&'a [String]>>;

/// The names that an answer to a join said are two things, or one in two
/// languages: neither is a warning between its sides.
fn kept_apart(joins: &[Join]) -> KeptApart<'_> {
    let mut out: KeptApart = HashMap::new();
    for join in joins.iter().filter(|j| j.state == JoinState::Answered) {
        let says_so = join.answer.as_ref().is_some_and(|a| {
            matches!(
                a.answer,
                JoinAnswerKind::Separate | JoinAnswerKind::SameThing
            )
        });
        if says_so {
            for name in &join.names {
                // A code name is known by its last part; a dotted setting key
                // is whole.
                for known_as in [name_of(name), without_call(name).to_string()] {
                    out.entry(known_as).or_default().push(&join.sides);
                }
            }
        }
    }
    out
}

fn is_kept_apart(kept: &KeptApart, name: &str, a: &str, b: &str) -> bool {
    kept.get(name).is_some_and(|answers| {
        answers.iter().any(|sides| {
            let has = |id: &str| sides.iter().any(|s| s == id);
            has(a) && has(b)
        })
    })
}

/// Whether a declared name is a path or a file name. No added line need have
/// it as a word, and its last part is only an extension.
fn is_file(declared: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "rs", "swift", "toml", "json", "yaml", "yml", "md", "py", "ts", "tsx", "js", "sh", "sql",
        "go", "rb", "kt", "java", "php", "txt", "plist",
    ];
    declared.contains('/')
        || without_call(declared)
            .rsplit_once('.')
            .is_some_and(|(_, extension)| EXTENSIONS.contains(&extension))
}

/// A function of one word is what many modules have, such as `run`.
fn is_telling(name: &PrName) -> bool {
    name.kind != NameKind::Function || word_count(&name.name) >= 2
}

fn word_count(name: &str) -> usize {
    name.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let humps = part
                .chars()
                .zip(part.chars().skip(1))
                .filter(|(a, b)| !a.is_uppercase() && b.is_uppercase())
                .count();
            humps + 1
        })
        .sum()
}

/// Who added each name: `(kind, language, identity) → (pull request, name)`.
type Adders<'p> = BTreeMap<(NameKind, &'p str, String), Vec<(&'p Pr<'p>, &'p PrName)>>;

struct Plan<'a, 'p> {
    tree: &'a Tree,
    /// The goals and tasks still in the plan, by id.
    nodes: BTreeMap<&'a str, &'a Node>,
    /// The compared pull requests of this plan.
    prs: Vec<&'p Pr<'p>>,
    /// Whether any task says what it creates; older plans do not.
    uses_creates: bool,
    /// The tasks that plan to make a name, by its last part and as written.
    planned: HashMap<String, BTreeSet<&'a str>>,
    planned_whole: HashMap<&'a str, BTreeSet<&'a str>>,
    /// Every name any task lists, by last part and as written.
    declared: HashSet<String>,
}

impl<'a, 'p> Plan<'a, 'p> {
    fn of(tree: &'a Tree, root: &str, prs: Vec<&'p Pr<'p>>) -> Self {
        let root = tree.node(root).expect("a root of the tree");
        let nodes: BTreeMap<&str, &Node> = std::iter::once(root)
            .chain(tree.descendants(&root.node.node_id))
            .map(|f| (f.node.node_id.as_str(), &f.node))
            .filter(|(id, _)| is_in_plan(tree, id))
            .collect();
        let tasks = || nodes.values().copied().filter(|n| n.grain == Grain::Task);
        let uses_creates = tasks().any(|n| {
            n.approach
                .as_ref()
                .is_some_and(|a| !a.interfaces.creates.is_empty())
        });
        let mut planned: HashMap<String, BTreeSet<&str>> = HashMap::new();
        let mut planned_whole: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        let mut declared = HashSet::new();
        for task in tasks() {
            let Some(approach) = &task.approach else {
                continue;
            };
            let lists = &approach.interfaces;
            let made = if uses_creates {
                &lists.creates
            } else {
                &lists.changes
            };
            for raw in made {
                let id = task.node_id.as_str();
                planned.entry(name_of(raw)).or_default().insert(id);
                planned_whole
                    .entry(without_call(raw))
                    .or_default()
                    .insert(id);
            }
            for raw in lists
                .creates
                .iter()
                .chain(&lists.changes)
                .chain(&lists.uses)
            {
                declared.insert(name_of(raw));
                declared.insert(without_call(raw).to_string());
            }
        }
        Plan {
            tree,
            nodes,
            prs,
            uses_creates,
            planned,
            planned_whole,
            declared,
        }
    }

    fn node(&self, id: &str) -> Option<&'a Node> {
        self.nodes.get(id).copied()
    }

    /// The nodes of this plan that `pr` is linked to.
    fn own<'s>(&'s self, pr: &'s Pr<'p>) -> impl Iterator<Item = &'p str> + 's {
        pr.nodes
            .iter()
            .copied()
            .filter(|id| self.node(id).is_some())
    }

    /// The tasks that plan `name`. A setting's key and a file's path are whole;
    /// a code name may be declared with what it is a member of.
    fn planners(&self, name: &PrName) -> Option<&BTreeSet<&'a str>> {
        match name.kind {
            NameKind::Setting | NameKind::File => self.planned_whole.get(name.name.as_str()),
            NameKind::Type | NameKind::Function => self.planned.get(&name.name),
            NameKind::UiString => None,
        }
    }

    /// Whether a task may be working in `language`, going by the files it
    /// touches. One with none it knows may.
    fn may_be_in(&self, task: &str, language: &str) -> bool {
        if !matches!(language, "rust" | "swift") {
            return true;
        }
        let languages = self.node(task).map(file_languages).unwrap_or_default();
        languages.is_empty() || languages.contains(language)
    }

    fn planned_elsewhere(&self, kept: &KeptApart, pairs: &mut Pairs<'a, 'p>) {
        for &pr in &self.prs {
            let Some(own) = self.own(pr).next().and_then(|id| self.node(id)) else {
                continue;
            };
            let own = own.node_id.as_str();
            for name in pr.added().filter(|n| is_telling(n)) {
                let Some(planners) = self.planners(name) else {
                    continue;
                };
                // The join list already reports a name two tasks declare.
                if self.own(pr).any(|id| planners.contains(id)) {
                    continue;
                }
                for &planner in planners {
                    let is_related = self.own(pr).any(|id| {
                        id == planner
                            || is_above(self.tree, id, planner)
                            || is_above(self.tree, planner, id)
                    });
                    if is_related
                        || !self.may_be_in(planner, &name.language)
                        || is_kept_apart(kept, &name.name, own, planner)
                    {
                        continue;
                    }
                    pairs.add(own, planner, name, pr, false);
                }
            }
        }
    }

    fn added_twice(&self, kept: &KeptApart, pairs: &mut Pairs<'a, 'p>) {
        let mut adders: Adders = BTreeMap::new();
        for &pr in &self.prs {
            for name in pr.added().filter(|n| is_telling(n)) {
                let key = (
                    name.kind,
                    name.language.as_str(),
                    identity(name.kind, &name.name),
                );
                adders.entry(key).or_default().push((pr, name));
            }
        }
        let task_of = |pr: &'p Pr<'p>| {
            self.own(pr)
                .filter_map(|id| self.node(id))
                .find(|n| n.grain == Grain::Task)
        };
        for ((_, _, shared), adders) in &adders {
            for (i, &(first, one)) in adders.iter().enumerate() {
                for &(second, other) in &adders[i + 1..] {
                    // Two pull requests of one task are one piece of work.
                    if !first.nodes.is_disjoint(&second.nodes) {
                        continue;
                    }
                    let (Some(a), Some(b)) = (task_of(first), task_of(second)) else {
                        continue;
                    };
                    if is_kept_apart(kept, shared, &a.node_id, &b.node_id) {
                        continue;
                    }
                    pairs.add(&a.node_id, &b.node_id, one, first, true);
                    pairs.add(&a.node_id, &b.node_id, other, second, true);
                }
            }
        }
    }

    /// Judged only for a task whose every pull request was read completely.
    fn never_appeared(&self) -> Vec<Warning> {
        if !self.uses_creates {
            return Vec::new();
        }
        let mut by_task: HashMap<&str, Vec<&Pr>> = HashMap::new();
        for &pr in &self.prs {
            for id in self.own(pr) {
                by_task.entry(id).or_default().push(pr);
            }
        }
        let mut found = Vec::new();
        for task in self.nodes.values().filter(|n| n.grain == Grain::Task) {
            let (Some(approach), Some(prs)) = (&task.approach, by_task.get(task.node_id.as_str()))
            else {
                continue;
            };
            let read: Option<Vec<&PrNames>> = prs
                .iter()
                .map(|p| p.names().filter(|n| n.partial.is_none()))
                .collect();
            let Some(read) = read else { continue };
            let appears = |word: &str| read.iter().any(|n| n.added_words.contains(word));
            let missing: BTreeSet<String> = approach
                .interfaces
                .creates
                .iter()
                .filter(|raw| !is_file(raw))
                .map(|raw| name_of(raw))
                .filter(|name| !words(name).all(appears))
                .collect();
            if missing.is_empty() {
                continue;
            }
            let names: Vec<WarnedName> = missing
                .into_iter()
                .map(|name| WarnedName {
                    kind: None,
                    name,
                    language: None,
                    files: Vec::new(),
                })
                .collect();
            let prs: Vec<PrRef> = prs.iter().map(|p| p.reference()).collect();
            found.push(Warning::unanswered(
                format!("pr_missing:{}", task.node_id),
                WarningKind::NeverAppeared,
                &format!("{}: no PR adds ", task.node_id),
                vec![task.node_id.clone()],
                prs,
                names,
            ));
        }
        found
    }

    /// Set the warning's state from the latest answer stored under its key. It
    /// holds while the tasks are the same, none of them was planned again, and
    /// the warning has no name the answer did not see.
    fn answer(&self, warning: &mut Warning) {
        let answer = self
            .nodes
            .values()
            .flat_map(|n| &n.joins)
            .filter(|a| a.key == warning.key)
            .max_by_key(|a| a.at);
        let Some(answer) = answer else { return };
        let then: BTreeSet<&str> = answer.sides.iter().map(|s| s.node_id.as_str()).collect();
        let now: BTreeSet<&str> = warning.tasks.iter().map(String::as_str).collect();
        let unchanged = answer.sides.iter().all(|side| {
            self.node(&side.node_id)
                .is_some_and(|n| plan_hash(n) == side.hash)
        });
        let holds = answer.answer == warning.settled_by()
            && then == now
            && unchanged
            && warning
                .names
                .iter()
                .all(|n| answer.names.contains(&n.stored()));
        warning.state = if holds {
            JoinState::Answered
        } else {
            JoinState::Reopened
        };
        warning.answer = Some(answer.clone());
    }

    fn information(&self) -> Vec<Information> {
        let mut adders: HashMap<(NameKind, &str, &str), HashSet<&str>> = HashMap::new();
        let told = |n: &&PrName| matches!(n.kind, NameKind::Type | NameKind::Setting);
        for &pr in &self.prs {
            for name in pr.added().filter(told) {
                adders
                    .entry((name.kind, &name.language, &name.name))
                    .or_default()
                    .insert(pr.url);
            }
        }
        let mut out = Vec::new();
        for &pr in &self.prs {
            let Some(node_id) = self.own(pr).next() else {
                continue;
            };
            let mut seen = HashSet::new();
            for name in pr.added().filter(told) {
                let alone =
                    adders[&(name.kind, name.language.as_str(), name.name.as_str())].len() == 1;
                if alone
                    && !self.declared.contains(&name.name)
                    && seen.insert((name.kind, &name.name))
                {
                    out.push(Information {
                        node_id: node_id.to_string(),
                        pr: pr.reference(),
                        kind: name.kind,
                        name: name.name.clone(),
                    });
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Warnings by pair of tasks
// ---------------------------------------------------------------------------

/// What two tasks share.
#[derive(Default)]
struct Pair<'p> {
    added_twice: bool,
    names: BTreeMap<(NameKind, String, String), WarnedName>,
    prs: BTreeMap<&'p str, &'p Pr<'p>>,
}

#[derive(Default)]
struct Pairs<'a, 'p> {
    pairs: BTreeMap<[&'a str; 2], Pair<'p>>,
}

impl<'a, 'p> Pairs<'a, 'p> {
    fn add(&mut self, a: &'a str, b: &'a str, name: &PrName, pr: &'p Pr<'p>, twice: bool) {
        if a == b {
            return;
        }
        let tasks = if a < b { [a, b] } else { [b, a] };
        let pair = self.pairs.entry(tasks).or_default();
        pair.added_twice |= twice;
        pair.prs.insert(pr.url, pr);
        let key = (
            name.kind,
            identity(name.kind, &name.name),
            name.language.clone(),
        );
        let warned = pair.names.entry(key).or_insert_with(|| WarnedName {
            kind: Some(name.kind),
            name: name.name.clone(),
            language: Some(name.language.clone()),
            files: Vec::new(),
        });
        if !warned.files.contains(&name.file) {
            warned.files.push(name.file.clone());
        }
    }

    fn into_warnings(self, plan: &Plan) -> Vec<Warning> {
        self.pairs
            .into_iter()
            .filter(|(tasks, _)| tasks.iter().all(|t| plan.node(t).is_some()))
            .map(|([a, b], pair)| {
                let names: Vec<WarnedName> = pair.names.into_values().collect();
                let prs: Vec<PrRef> = pair.prs.values().map(|p| p.reference()).collect();
                let (kind, before) = if pair.added_twice {
                    (WarningKind::AddedTwice, format!("{a} and {b} both have "))
                } else {
                    (
                        WarningKind::PlannedElsewhere,
                        format!("{a} and {b}: one plans, the other adds "),
                    )
                };
                Warning::unanswered(
                    format!("pr_pair:{a}+{b}"),
                    kind,
                    &before,
                    vec![a.to_string(), b.to_string()],
                    prs,
                    names,
                )
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// The line
// ---------------------------------------------------------------------------

/// `before`, then the names that fit, then the pull request numbers, in one
/// line of at most [`LINE_LIMIT`] characters. A UI text is only counted.
fn line(before: &str, names: &[WarnedName], prs: &[PrRef]) -> String {
    let (texts, code): (Vec<&WarnedName>, Vec<&WarnedName>) = names
        .iter()
        .partition(|n| n.kind == Some(NameKind::UiString));
    let numbers: Vec<String> = prs
        .iter()
        .filter_map(|p| p.number)
        .map(|n| format!("#{n}"))
        .collect();
    let numbers = if numbers.is_empty() {
        String::new()
    } else {
        format!(" (PR {})", numbers.join(", "))
    };
    let build = |shown: usize| {
        let mut items: Vec<String> = code[..shown]
            .iter()
            .map(|n| format!("`{}`", n.name))
            .collect();
        if shown < code.len() {
            items.push(format!("{} more", code.len() - shown));
        }
        match texts.len() {
            0 => {}
            1 => items.push("1 UI text".to_string()),
            n => items.push(format!("{n} UI texts")),
        }
        format!("{before}{}{numbers}", items.join(", "))
    };
    let fits = |text: &String| text.chars().count() <= LINE_LIMIT;
    let text = (0..=code.len())
        .rev()
        .map(build)
        .find(fits)
        .unwrap_or_else(|| build(0));
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LINE_LIMIT)
        .collect()
}

// ---------------------------------------------------------------------------
// The state of each pull request
// ---------------------------------------------------------------------------

fn checks(
    prs: &BTreeMap<&str, Pr>,
    warnings: &[Warning],
    joins: &[Join],
) -> BTreeMap<String, PrCheck> {
    let mut warned: HashMap<&str, Vec<&Warning>> = HashMap::new();
    for warning in warnings.iter().filter(|w| w.is_open()) {
        for pr in &warning.prs {
            warned.entry(&pr.url).or_default().push(warning);
        }
    }
    let mut joined: HashMap<&str, Vec<&Join>> = HashMap::new();
    for join in joins.iter().filter(|j| j.state.is_open()) {
        for side in &join.sides {
            joined.entry(side).or_default().push(join);
        }
    }
    prs.values()
        .map(|pr| {
            let found: Vec<Warning> = warned
                .get(pr.url)
                .into_iter()
                .flatten()
                .map(|w| (*w).clone())
                .collect();
            let mut open_joins: Vec<OpenJoin> = Vec::new();
            for join in pr.nodes.iter().filter_map(|id| joined.get(id)).flatten() {
                if !open_joins.iter().any(|o| o.key == join.key) {
                    open_joins.push(OpenJoin {
                        key: join.key.clone(),
                        line: join.line.clone(),
                    });
                }
            }
            (pr.url.to_string(), check(pr, found, open_joins))
        })
        .collect()
}

/// A partial reading is never clean.
fn check(pr: &Pr, warnings: Vec<Warning>, open_joins: Vec<OpenJoin>) -> PrCheck {
    let (head, partial, unread) = match pr.facts {
        PrNamesFact::Checked { head, names } => (Some(head.clone()), names.partial.clone(), None),
        PrNamesFact::NotChecked { why } => (None, None, Some(format!("names not read: {why}"))),
    };
    let is_partial = partial.is_some();
    let left_out = if pr.nodes.is_empty() {
        Some("its node is no longer part of the plan".to_string())
    } else if pr.status == PrStatus::Closed {
        Some("closed without merging".to_string())
    } else {
        unread
    };
    let (state, why) = match left_out {
        Some(why) => (CheckState::NotChecked, Some(why)),
        None if !warnings.is_empty() => (CheckState::Warnings, partial),
        None if is_partial => (CheckState::NotChecked, partial),
        None => (CheckState::Clean, None),
    };
    PrCheck {
        state,
        why,
        partial: is_partial,
        head,
        warnings,
        open_joins,
    }
}
