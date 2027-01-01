//! The `lambert.resolve` rules (L7), stated as tests: reorder, merge,
//! resolution node, accept and record_semantic, all through `ops::call` over a
//! temp lambert root, a temp state dir, a fixed clock and a `FakeSources`.
//!
//! Every test builds the same small synthetic root `rs` (see [`world`]): one
//! goal per kind of collision, so a test touches only the goal it is about.
//!
//! - `rs.f`: `a` and `b` share a file; `c` waits on `a`; `d` and `e` collide
//!   with nothing.
//! - `rs.i`: `one` changes a name that `two` uses (an interface conflict).
//! - `rs.m`: `one` and `two` both have approaches and record a semantic
//!   conflict with `conflicts_with`.
//! - `rs.s`: the same, but `two` has no approach yet.
//! - `rs.p` and `rs.d`: a file pair where one side is in progress or done.
//! - `rs.y`: a file pair where reordering would close a cycle in `after`
//!   through an abandoned node (which the conflict graph does not follow, but
//!   a cycle check must).
//! - `rs.q`: two tasks that collide with nothing.
//!
//! Facts the tests lean on:
//!
//! - Status write-back is edge-triggered: a node's first sight only records
//!   its computed status. [`world`] makes one read call first, so the file
//!   bytes it then snapshots are the ones a refusal must leave alone.
//! - Chicago is UTC-6 in December, so `2026-12-23T03:00:00Z` is still
//!   `2026-12-22` in Chicago: that is "today" for every stamp.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use common::FakeSources;
use lambert_core::clock::{rfc3339_central, FixedClock};
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::schema::{ConflictKind, Node, Resolution, ResolutionKind, Stamp, Status};
use lambert_core::sources::{DocPrint, JobFacts, LinkSources, PrFacts};
use lambert_core::validate::{parse, split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

/// Today in Chicago, at the fixed clock.
fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 22).unwrap()
}

/// The instant the fixed clock shows, as a resolution entry's stamp.
fn now_stamp() -> Stamp {
    Stamp::At(rfc3339_central(now()).parse().unwrap())
}

struct Rig {
    root: TempDir,
    state: TempDir,
    engine: Engine,
    sources: FakeSources,
}

fn open_engine(root: &Path, state: &Path) -> Engine {
    Engine::open(EngineConfig {
        root: root.to_path_buf(),
        state_dir: state.to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens")
}

impl Rig {
    fn abs(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn call_with(
        &self,
        sources: &dyn LinkSources,
        name: &str,
        args: Value,
    ) -> Result<Value, ToolError> {
        call(
            &self.engine,
            sources,
            name,
            &args,
            OpContext {
                by: "tester",
                now: now(),
            },
        )
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        self.call_with(&self.sources, name, args)
    }

    fn ok(&self, name: &str, args: Value) -> Value {
        self.call(name, args)
            .unwrap_or_else(|e| panic!("{name} failed: {}", e.to_json()))
    }

    fn err(&self, name: &str, args: Value) -> ToolError {
        match self.call(name, args) {
            Ok(v) => panic!("{name} should have failed, answered {v}"),
            Err(e) => e,
        }
    }

    /// `lambert.resolve` on goal `goal` with the other arguments in `args`.
    fn resolve(&self, goal: &str, args: Value) -> Value {
        self.ok("lambert.resolve", with_node_id(goal, args))
    }

    fn resolve_err(&self, goal: &str, args: Value) -> ToolError {
        self.err("lambert.resolve", with_node_id(goal, args))
    }

    fn conflicts(&self, goal: &str) -> Value {
        self.ok("lambert.conflicts", json!({ "node_id": goal }))
    }

    /// A node's file, split into its parsed front matter and its body bytes.
    fn node(&self, id: &str) -> (Node, Vec<u8>) {
        read_node(&self.abs(&node_rel(id)))
    }

    fn exists(&self, id: &str) -> bool {
        self.abs(&node_rel(id)).exists()
    }

    /// Every file under the root and the history log: what a refusal must
    /// leave exactly as it was.
    fn snapshot(&self) -> (BTreeMap<PathBuf, Vec<u8>>, Option<Vec<u8>>) {
        (
            dir_bytes(self.root.path()),
            fs::read(self.engine.history().path()).ok(),
        )
    }

    /// The history entries of resolve writes (status write-back entries are
    /// not resolve's), as `(node_id, change)` in log order.
    fn resolve_history(&self) -> Vec<(String, String)> {
        let Ok(text) = fs::read_to_string(self.engine.history().path()) else {
            return Vec::new();
        };
        text.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| {
                let change = e["change"].as_str().unwrap();
                change.starts_with("resolved ") || change.starts_with("recorded semantic")
            })
            .map(|e| {
                (
                    e["node_id"].as_str().unwrap().to_string(),
                    e["change"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// A second engine over the same root and state dir: a host restart.
    fn reopened(&self) -> Engine {
        open_engine(self.root.path(), self.state.path())
    }
}

fn with_node_id(goal: &str, mut args: Value) -> Value {
    args["node_id"] = json!(goal);
    args
}

/// Where a node's file lives: roots in `docs/prds/`, the rest under the root's
/// folder in `.claude/lambert/nodes/`.
fn node_rel(id: &str) -> String {
    match id.split_once('.') {
        None => format!("docs/prds/{id}.md"),
        Some((root_id, _)) => format!(".claude/lambert/nodes/{root_id}/{id}.md"),
    }
}

fn read_node(path: &Path) -> (Node, Vec<u8>) {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let Split::Block {
        fm_start,
        fm_end,
        body_start,
    } = split(&bytes)
    else {
        panic!("{} has no front matter", path.display());
    };
    let yaml = std::str::from_utf8(&bytes[fm_start..fm_end]).unwrap();
    let node = parse(yaml).unwrap_or_else(|p| panic!("{} does not parse: {p:?}", path.display()));
    (node, bytes[body_start..].to_vec())
}

/// Every file under `dir`, by path, with its bytes.
fn dir_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), out);
            } else {
                out.insert(entry.path(), fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Node file builders
// ---------------------------------------------------------------------------

fn flow(items: &[&str]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn parent_of(id: &str) -> String {
    id.rsplit_once('.')
        .map_or_else(String::new, |(p, _)| p.to_string())
}

/// A body worth keeping byte for byte: markdown, trailing spaces and a rule
/// that looks like a front-matter fence.
fn body_of(id: &str) -> String {
    format!("# {id}\n\nNotes for {id}.  \n- a bullet\n\n---\n\nBelow the rule, no final newline")
}

fn file_text(id: &str, grain: &str, status: &str, extra: &str) -> String {
    let parent = if id.contains('.') {
        parent_of(id)
    } else {
        "null".to_string()
    };
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n{}",
        body_of(id)
    )
}

/// A task. By default it has an approach touching only `src/<id>.rs`, so two
/// tasks never collide unless a test says so.
struct T {
    id: String,
    status: &'static str,
    after: Vec<&'static str>,
    conflicts_with: Vec<&'static str>,
    touches: Vec<String>,
    changes: Vec<&'static str>,
    uses: Vec<&'static str>,
}

fn task(id: &str) -> T {
    T {
        id: id.to_string(),
        status: "ready",
        after: Vec::new(),
        conflicts_with: Vec::new(),
        touches: vec![format!("src/{id}.rs")],
        changes: Vec::new(),
        uses: Vec::new(),
    }
}

impl T {
    fn status(mut self, status: &'static str) -> T {
        self.status = status;
        self
    }

    fn after(mut self, ids: &[&'static str]) -> T {
        self.after = ids.to_vec();
        self
    }

    fn conflicts_with(mut self, ids: &[&'static str]) -> T {
        self.conflicts_with = ids.to_vec();
        self
    }

    fn touches(mut self, files: &[&str]) -> T {
        self.touches = files.iter().map(|f| f.to_string()).collect();
        self
    }

    fn changes(mut self, names: &[&'static str]) -> T {
        self.changes = names.to_vec();
        self
    }

    fn uses(mut self, names: &[&'static str]) -> T {
        self.uses = names.to_vec();
        self
    }

    fn text(&self) -> String {
        let mut extra = String::new();
        if !self.after.is_empty() {
            extra.push_str(&format!("after: {}\n", flow(&self.after)));
        }
        if !self.conflicts_with.is_empty() {
            extra.push_str(&format!("conflicts_with: {}\n", flow(&self.conflicts_with)));
        }
        let touches: Vec<&str> = self.touches.iter().map(String::as_str).collect();
        extra.push_str(&format!(
            "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
             touches: {}\n  interfaces:\n    changes: {}\n    uses: {}\n  \
             constraints_read: [rs]\n  committed_at: 2026-12-05\n\
             done_when: The probe is done.\n",
            flow(&touches),
            flow(&self.changes),
            flow(&self.uses),
        ));
        file_text(&self.id, "task", self.status, &extra)
    }
}

/// The synthetic root, with every node written and one read call made so the
/// engine has recorded each node's computed status.
fn world() -> Rig {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("docs/prds")).unwrap();
    let engine = open_engine(root.path(), state.path());
    let rig = Rig {
        root,
        state,
        engine,
        sources: FakeSources::new(),
    };

    rig.put(&node_rel("rs"), &file_text("rs", "goal", "ready", ""));
    for goal in ["f", "i", "m", "s", "p", "d", "y", "q"] {
        let id = format!("rs.{goal}");
        rig.put(&node_rel(&id), &file_text(&id, "goal", "ready", ""));
    }
    let put = |t: T| rig.put(&node_rel(&t.id), &t.text());

    // rs.f: a and b share a file; c waits on a; d and e collide with nothing.
    put(task("rs.f.a").touches(&["src/shared.rs"]));
    put(task("rs.f.b").touches(&["src/shared.rs"]));
    put(task("rs.f.c").after(&["rs.f.a"]));
    put(task("rs.f.d"));
    put(task("rs.f.e"));
    // rs.i: one changes a name two uses.
    put(task("rs.i.one").changes(&["Widget::draw"]));
    put(task("rs.i.two").uses(&["Widget::draw"]));
    // rs.m: a recorded semantic conflict between two committed tasks.
    put(task("rs.m.one").conflicts_with(&["rs.m.two"]));
    put(task("rs.m.two"));
    // rs.s: a recorded semantic conflict, one side not yet committed.
    put(task("rs.s.one").conflicts_with(&["rs.s.two"]));
    // A task always has an approach on file, so the uncommitted side is a
    // goal that is still framing.
    rig.put(
        &node_rel("rs.s.two"),
        &file_text("rs.s.two", "goal", "framing", ""),
    );
    // rs.p, rs.d: a file pair, one side already started or finished.
    put(task("rs.p.run")
        .touches(&["src/shared.rs"])
        .status("in-progress"));
    put(task("rs.p.wait").touches(&["src/shared.rs"]));
    put(task("rs.d.fin").touches(&["src/shared.rs"]).status("done"));
    put(task("rs.d.wait").touches(&["src/shared.rs"]));
    // rs.y: a and b share a file; a waits on an abandoned x that waits on b.
    put(task("rs.y.a")
        .touches(&["src/shared.rs"])
        .after(&["rs.y.x"]));
    put(task("rs.y.b").touches(&["src/shared.rs"]));
    put(task("rs.y.x").status("abandoned").after(&["rs.y.b"]));
    // rs.q: nothing collides.
    put(task("rs.q.x"));
    put(task("rs.q.y"));

    rig.ok("lambert.list", json!({ "include_closed": true }));
    rig
}

/// The new task a merge or resolution node creates: passes the trivial gate.
fn new_task(id: &str) -> Value {
    json!({
        "node_id": id,
        "title": "The work, done once",
        "grain": "task",
        "body": "# New\n\nWhat the new node is for.\n",
        "approach": {
            "summary": "Do both in one pass.",
            "commits_to": ["one pass"],
            "touches": ["src/new-work.rs"],
            "interfaces": { "changes": [], "uses": [] },
            "constraints_read": ["rs"],
        },
        "done_when": "The work is done.",
    })
}

fn ids(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

fn conflict<'a>(report: &'a Value, a: &str, b: &str, kind: &str) -> &'a Value {
    report["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["between"] == json!([a, b]) && c["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} conflict between {a} and {b} in {report}"))
}

fn entry_with<'a>(node: &'a Node, other: &str) -> &'a Resolution {
    node.resolution
        .iter()
        .find(|r| r.with == other)
        .unwrap_or_else(|| panic!("{} has no resolution entry with {other}", node.node_id))
}

// ---------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------

#[test]
fn a_resolution_answers_with_the_conflicts_the_unresolved_count_and_the_changed_ids() {
    let rig = world();

    let answer = rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    let mut keys: Vec<&String> = answer.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["changed", "conflicts", "unresolved"]);
    assert_eq!(answer["unresolved"], 0);
    assert_eq!(ids(&answer["changed"]), ["rs.f.a", "rs.f.b"]);
    // The report is the one `lambert.conflicts` gives for the goal.
    assert_eq!(answer["conflicts"], rig.conflicts("rs.f")["conflicts"]);
}

#[test]
fn the_answer_counts_what_is_still_unresolved_in_the_goal() {
    let rig = world();
    // Make rs.f.d collide with rs.f.e too, then resolve only the a-b pair.
    for id in ["rs.f.d", "rs.f.e"] {
        rig.put(&node_rel(id), &task(id).touches(&["src/other.rs"]).text());
    }

    let answer = rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    assert_eq!(answer["unresolved"], 1);
    let report = conflict(&answer, "rs.f.d", "rs.f.e", "file");
    assert!(report["resolution"].is_null());
}

// ---------------------------------------------------------------------------
// L7-1: reorder
// ---------------------------------------------------------------------------

#[test]
fn reorder_puts_the_first_node_in_the_other_nodes_after() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    let (b, _) = rig.node("rs.f.b");
    assert_eq!(b.after, ["rs.f.a"]);
    let (a, _) = rig.node("rs.f.a");
    assert!(a.after.is_empty(), "the first node waits on nothing new");
}

#[test]
fn reorder_with_the_second_node_first_puts_it_in_the_first_nodes_after() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.b" }),
    );

    let (a, _) = rig.node("rs.f.a");
    assert_eq!(a.after, ["rs.f.b"]);
    let (b, _) = rig.node("rs.f.b");
    assert!(b.after.is_empty());
}

#[test]
fn reorder_keeps_the_after_entries_the_other_node_already_had() {
    let rig = world();

    // rs.f.c already waits on rs.f.a; give it a file collision with rs.f.d.
    rig.put(
        &node_rel("rs.f.c"),
        &task("rs.f.c")
            .after(&["rs.f.a"])
            .touches(&["src/pair.rs"])
            .text(),
    );
    rig.put(
        &node_rel("rs.f.d"),
        &task("rs.f.d").touches(&["src/pair.rs"]).text(),
    );
    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.c", "rs.f.d"], "kind": "reorder", "first": "rs.f.d" }),
    );

    let (c, _) = rig.node("rs.f.c");
    assert_eq!(c.after, ["rs.f.a", "rs.f.d"]);
}

#[test]
fn after_a_reorder_conflicts_shows_the_file_conflict_resolved_by_reorder() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    let report = rig.conflicts("rs.f");
    let file = conflict(&report, "rs.f.a", "rs.f.b", "file");
    assert_eq!(file["resolution"]["kind"], "reorder");
    assert_eq!(file["resolution"]["first"], "rs.f.a");
    assert_eq!(report["unresolved"], 0);
}

#[test]
fn reorder_records_a_resolution_entry_on_both_nodes() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    for (id, other) in [("rs.f.a", "rs.f.b"), ("rs.f.b", "rs.f.a")] {
        let (node, _) = rig.node(id);
        assert_eq!(node.resolution.len(), 1, "{id}: {:?}", node.resolution);
        let r = entry_with(&node, other);
        assert_eq!(r.kind, ResolutionKind::Reorder);
        assert_eq!(r.conflict, ConflictKind::File);
        assert_eq!(r.first.as_deref(), Some("rs.f.a"));
        assert!(
            !r.detail.trim().is_empty(),
            "an entry always says something"
        );
        assert_eq!(r.at, now_stamp());
    }
}

#[test]
fn a_detail_given_to_resolve_is_what_the_entries_carry() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "reorder",
            "first": "rs.f.a",
            "detail": "a writes the shared file, b extends it",
        }),
    );

    for id in ["rs.f.a", "rs.f.b"] {
        let (node, _) = rig.node(id);
        assert_eq!(
            node.resolution[0].detail,
            "a writes the shared file, b extends it"
        );
    }
}

#[test]
fn reorder_also_resolves_a_semantic_conflict_between_committed_nodes() {
    let rig = world();

    let answer = rig.resolve(
        "rs.m",
        json!({ "between": ["rs.m.one", "rs.m.two"], "kind": "reorder", "first": "rs.m.two" }),
    );

    let semantic = conflict(&answer, "rs.m.one", "rs.m.two", "semantic");
    assert_eq!(semantic["resolution"]["kind"], "reorder");
    assert_eq!(answer["unresolved"], 0);
}

#[test]
fn reorder_resolves_an_interface_conflict() {
    let rig = world();

    let answer = rig.resolve(
        "rs.i",
        json!({ "between": ["rs.i.one", "rs.i.two"], "kind": "reorder", "first": "rs.i.one" }),
    );

    let interface = conflict(&answer, "rs.i.one", "rs.i.two", "interface");
    assert_eq!(interface["resolution"]["first"], "rs.i.one");
    assert_eq!(answer["unresolved"], 0);
}

// ---------------------------------------------------------------------------
// L7-2: merge
// ---------------------------------------------------------------------------

fn merge(rig: &Rig) -> Value {
    rig.resolve(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "merge",
            "new_node": new_task("rs.f.ab"),
        }),
    )
}

#[test]
fn merge_creates_one_node_under_the_goal() {
    let rig = world();

    merge(&rig);

    let (new, body) = rig.node("rs.f.ab");
    assert_eq!(new.node_id, "rs.f.ab");
    assert_eq!(new.parent_id.as_deref(), Some("rs.f"));
    assert_eq!(new.title, "The work, done once");
    assert_eq!(new.status, Status::Ready);
    assert_eq!(body, b"# New\n\nWhat the new node is for.\n");
}

#[test]
fn merge_abandons_both_originals_and_names_the_new_node_as_their_successor() {
    let rig = world();

    merge(&rig);

    for id in ["rs.f.a", "rs.f.b"] {
        let (node, _) = rig.node(id);
        assert_eq!(node.status, Status::Abandoned, "{id}");
        assert_eq!(node.superseded_by.as_deref(), Some("rs.f.ab"), "{id}");
    }
}

#[test]
fn merge_points_a_sibling_that_waited_on_an_original_at_the_new_node() {
    let rig = world();

    merge(&rig);

    let (c, _) = rig.node("rs.f.c");
    assert_eq!(c.after, ["rs.f.ab"]);
}

#[test]
fn merge_names_the_new_node_once_when_a_sibling_waited_on_both_originals() {
    let rig = world();
    rig.put(
        &node_rel("rs.f.c"),
        &task("rs.f.c").after(&["rs.f.a", "rs.f.e", "rs.f.b"]).text(),
    );

    merge(&rig);

    let (c, _) = rig.node("rs.f.c");
    assert_eq!(c.after, ["rs.f.ab", "rs.f.e"]);
}

#[test]
fn after_a_merge_the_new_node_the_originals_and_the_sibling_exist_together() {
    let rig = world();

    let answer = merge(&rig);

    for id in ["rs.f.a", "rs.f.b", "rs.f.c", "rs.f.ab"] {
        assert!(rig.exists(id), "{id} should exist");
    }
    assert_eq!(
        ids(&answer["changed"]),
        ["rs.f.a", "rs.f.ab", "rs.f.b", "rs.f.c"]
    );
    // The goal now has no live conflict: the abandoned originals are out of it.
    assert_eq!(answer["unresolved"], 0);
    assert_eq!(answer["conflicts"], json!([]));
}

#[test]
fn merge_records_a_merge_resolution_entry_naming_the_new_node_on_both_originals() {
    let rig = world();

    merge(&rig);

    for (id, other) in [("rs.f.a", "rs.f.b"), ("rs.f.b", "rs.f.a")] {
        let (node, _) = rig.node(id);
        let r = entry_with(&node, other);
        assert_eq!(r.kind, ResolutionKind::Merge);
        assert_eq!(r.conflict, ConflictKind::File);
        assert_eq!(r.node.as_deref(), Some("rs.f.ab"));
    }
}

#[test]
fn merge_touches_no_file_beyond_the_pair_their_dependent_sibling_and_the_new_node() {
    let rig = world();
    let before = dir_bytes(rig.root.path());

    merge(&rig);

    let after = dir_bytes(rig.root.path());
    let changed: Vec<String> = after
        .iter()
        .filter(|(path, bytes)| before.get(*path) != Some(*bytes))
        .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    // The engine may also write back a recomputed status, so only the nodes of
    // the other goals are held to "untouched".
    for id in ["rs.f.a", "rs.f.b", "rs.f.c", "rs.f.ab"] {
        assert!(
            changed.contains(&format!("{id}.md")),
            "{id} should change: {changed:?}"
        );
    }
    for id in [
        "rs.f.d", "rs.f.e", "rs.i.one", "rs.m.one", "rs.q.x", "rs.q.y",
    ] {
        assert!(
            !changed.contains(&format!("{id}.md")),
            "{id} must not change: {changed:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// L7-3: resolution node and accept
// ---------------------------------------------------------------------------

fn resolution_node(rig: &Rig) -> Value {
    rig.resolve(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "resolution_node",
            "new_node": new_task("rs.f.sort-out"),
        }),
    )
}

#[test]
fn a_resolution_node_is_created_as_a_sibling_under_the_goal() {
    let rig = world();

    resolution_node(&rig);

    let (new, _) = rig.node("rs.f.sort-out");
    assert_eq!(new.parent_id.as_deref(), Some("rs.f"));
    assert_eq!(new.status, Status::Ready);
}

#[test]
fn a_resolution_node_is_placed_in_the_after_of_both_nodes() {
    let rig = world();

    resolution_node(&rig);

    let (a, _) = rig.node("rs.f.a");
    let (b, _) = rig.node("rs.f.b");
    assert_eq!(a.after, ["rs.f.sort-out"]);
    assert_eq!(b.after, ["rs.f.sort-out"]);
    // Neither original is abandoned: they still do their own work.
    assert_ne!(a.status, Status::Abandoned);
    assert_ne!(b.status, Status::Abandoned);
}

#[test]
fn a_resolution_node_resolves_the_conflict_and_the_report_names_it() {
    let rig = world();

    let answer = resolution_node(&rig);

    let file = conflict(&answer, "rs.f.a", "rs.f.b", "file");
    assert_eq!(file["resolution"]["kind"], "resolution_node");
    assert_eq!(file["resolution"]["node"], "rs.f.sort-out");
    assert_eq!(answer["unresolved"], 0);
    assert_eq!(
        ids(&answer["changed"]),
        ["rs.f.a", "rs.f.b", "rs.f.sort-out"]
    );
    for (id, other) in [("rs.f.a", "rs.f.b"), ("rs.f.b", "rs.f.a")] {
        let (node, _) = rig.node(id);
        let r = entry_with(&node, other);
        assert_eq!(r.kind, ResolutionKind::ResolutionNode);
        assert_eq!(r.node.as_deref(), Some("rs.f.sort-out"));
    }
}

#[test]
fn accept_with_a_reason_marks_a_file_conflict_resolved() {
    let rig = world();

    let answer = rig.resolve(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "accept",
            "reason": "They edit different functions in the same file.",
        }),
    );

    let file = conflict(&answer, "rs.f.a", "rs.f.b", "file");
    assert_eq!(file["resolution"]["kind"], "accept");
    assert_eq!(
        file["resolution"]["reason"],
        "They edit different functions in the same file."
    );
    assert_eq!(answer["unresolved"], 0);
    assert_eq!(rig.conflicts("rs.f"), {
        let mut again = answer.clone();
        again.as_object_mut().unwrap().remove("changed");
        again
    });
}

#[test]
fn accept_records_the_reason_on_both_nodes_and_orders_nothing() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "accept",
            "reason": "Different functions, same file.",
        }),
    );

    for (id, other) in [("rs.f.a", "rs.f.b"), ("rs.f.b", "rs.f.a")] {
        let (node, _) = rig.node(id);
        let r = entry_with(&node, other);
        assert_eq!(r.kind, ResolutionKind::Accept);
        assert_eq!(r.conflict, ConflictKind::File);
        assert_eq!(r.reason.as_deref(), Some("Different functions, same file."));
        assert!(node.after.is_empty(), "{id} must not be reordered");
        assert_ne!(node.status, Status::Abandoned, "{id}");
    }
    assert!(!rig.exists("rs.f.ab"));
}

#[test]
fn accept_without_a_reason_is_refused_and_writes_nothing() {
    let rig = world();
    let before = rig.snapshot();

    let e = rig.resolve_err(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "accept" }),
    );

    assert_eq!(e.code, "invalid_args");
    assert_eq!(rig.snapshot(), before);
}

// ---------------------------------------------------------------------------
// L7-4: refusals, each writing nothing
// ---------------------------------------------------------------------------

/// Run `lambert.resolve`, expect the refusal `code`, and check that nothing was
/// written: not a node file, not the history log.
fn refused(rig: &Rig, goal: &str, args: Value, code: &str) -> ToolError {
    let before = rig.snapshot();
    let e = rig.resolve_err(goal, args);
    assert_eq!(e.code, code, "answered {}", e.to_json());
    assert_eq!(e.to_json()["error"], code);
    assert!(
        rig.snapshot() == before,
        "a {code} refusal must write nothing"
    );
    e
}

#[test]
fn accept_on_an_interface_conflict_is_refused_as_accept_not_allowed() {
    let rig = world();

    refused(
        &rig,
        "rs.i",
        json!({
            "between": ["rs.i.one", "rs.i.two"],
            "kind": "accept",
            "reason": "Harmless.",
        }),
        "accept_not_allowed",
    );
}

#[test]
fn accept_on_a_semantic_conflict_is_refused_as_accept_not_allowed() {
    let rig = world();

    refused(
        &rig,
        "rs.m",
        json!({
            "between": ["rs.m.one", "rs.m.two"],
            "kind": "accept",
            "reason": "Harmless.",
        }),
        "accept_not_allowed",
    );
}

#[test]
fn resolving_a_semantic_conflict_while_a_side_has_no_approach_is_refused_as_approach_required() {
    let rig = world();

    refused(
        &rig,
        "rs.s",
        json!({ "between": ["rs.s.one", "rs.s.two"], "kind": "reorder", "first": "rs.s.one" }),
        "approach_required",
    );
    refused(
        &rig,
        "rs.s",
        json!({
            "between": ["rs.s.one", "rs.s.two"],
            "kind": "resolution_node",
            "new_node": new_task("rs.s.sort-out"),
        }),
        "approach_required",
    );
}

#[test]
fn reorder_with_a_side_in_progress_is_refused_as_already_started() {
    let rig = world();

    refused(
        &rig,
        "rs.p",
        json!({ "between": ["rs.p.run", "rs.p.wait"], "kind": "reorder", "first": "rs.p.wait" }),
        "already_started",
    );
}

#[test]
fn merge_with_a_side_done_is_refused_as_already_started() {
    let rig = world();

    refused(
        &rig,
        "rs.d",
        json!({
            "between": ["rs.d.fin", "rs.d.wait"],
            "kind": "merge",
            "new_node": new_task("rs.d.both"),
        }),
        "already_started",
    );
}

#[test]
fn reorder_that_would_close_a_cycle_in_after_is_refused_as_cycle() {
    let rig = world();

    // y.a waits on x, x waits on y.b: putting a first would make b wait on a,
    // which waits (through x) on b.
    refused(
        &rig,
        "rs.y",
        json!({ "between": ["rs.y.a", "rs.y.b"], "kind": "reorder", "first": "rs.y.a" }),
        "cycle",
    );
}

#[test]
fn the_other_direction_of_that_pair_is_not_a_cycle_and_is_allowed() {
    let rig = world();

    rig.resolve(
        "rs.y",
        json!({ "between": ["rs.y.a", "rs.y.b"], "kind": "reorder", "first": "rs.y.b" }),
    );

    let (a, _) = rig.node("rs.y.a");
    assert!(a.after.contains(&"rs.y.b".to_string()));
}

#[test]
fn a_merged_task_that_fails_the_trivial_gate_is_refused_as_not_trivial_naming_what_failed() {
    let rig = world();
    let mut new = new_task("rs.f.ab");
    new["approach"]["touches"] = json!([
        "src/1.rs", "src/2.rs", "src/3.rs", "src/4.rs", "src/5.rs", "src/6.rs", "src/7.rs",
        "src/8.rs", "src/9.rs"
    ]);

    let e = refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "merge", "new_node": new }),
        "not_trivial",
    );

    let failed = e.to_json()["failed"].clone();
    let tests: Vec<&str> = failed
        .as_array()
        .unwrap_or_else(|| panic!("no `failed` list in {}", e.to_json()))
        .iter()
        .map(|t| t["test"].as_str().unwrap())
        .collect();
    assert_eq!(tests, ["touches_count"]);
    assert!(!failed[0]["detail"].as_str().unwrap().is_empty());
}

#[test]
fn a_merged_task_with_no_approach_and_no_done_when_fails_every_test_it_fails_at_once() {
    let rig = world();
    let new = json!({ "node_id": "rs.f.ab", "title": "Bare", "grain": "task" });

    let e = refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "merge", "new_node": new }),
        "not_trivial",
    );

    let failed = e.to_json()["failed"].clone();
    let tests: Vec<&str> = failed
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["test"].as_str().unwrap())
        .collect();
    assert!(tests.contains(&"approach_committed"), "{tests:?}");
    assert!(tests.contains(&"one_done_when"), "{tests:?}");
}

#[test]
fn a_pair_with_no_unresolved_conflict_is_refused_as_no_such_conflict() {
    let rig = world();

    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.d", "rs.f.e"], "kind": "reorder", "first": "rs.f.d" }),
        "no_such_conflict",
    );
}

#[test]
fn a_conflict_that_is_already_resolved_is_refused_as_no_such_conflict() {
    let rig = world();
    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.b" }),
        "no_such_conflict",
    );
}

#[test]
fn a_conflict_kind_the_pair_does_not_have_is_refused_as_no_such_conflict() {
    let rig = world();

    refused(
        &rig,
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "reorder",
            "first": "rs.f.a",
            "conflict": "interface",
        }),
        "no_such_conflict",
    );
}

#[test]
fn a_new_node_id_that_is_already_taken_is_refused_as_duplicate_node_id() {
    let rig = world();

    refused(
        &rig,
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "resolution_node",
            "new_node": new_task("rs.f.d"),
        }),
        "duplicate_node_id",
    );
}

#[test]
fn a_task_as_the_node_is_refused_as_not_a_goal() {
    let rig = world();

    refused(
        &rig,
        "rs.f.a",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
        "not_a_goal",
    );
}

#[test]
fn an_unknown_goal_is_refused_as_not_found() {
    let rig = world();

    refused(
        &rig,
        "rs.nowhere",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
        "not_found",
    );
}

#[test]
fn a_pair_that_are_not_both_children_of_the_goal_is_refused_as_invalid_args() {
    let rig = world();

    // One of them belongs to another goal.
    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.q.x"], "kind": "reorder", "first": "rs.f.a" }),
        "invalid_args",
    );
    // Neither exists.
    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.zz", "rs.f.yy"], "kind": "reorder", "first": "rs.f.zz" }),
        "invalid_args",
    );
}

#[test]
fn an_unknown_argument_is_refused_as_invalid_args() {
    let rig = world();

    refused(
        &rig,
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "reorder",
            "first": "rs.f.a",
            "sneaky": true,
        }),
        "invalid_args",
    );
}

#[test]
fn an_unknown_field_in_the_new_node_is_refused_as_invalid_args() {
    let rig = world();
    let mut new = new_task("rs.f.ab");
    new["status"] = json!("done");

    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "merge", "new_node": new }),
        "invalid_args",
    );
}

#[test]
fn a_malformed_request_is_refused_as_invalid_args() {
    let rig = world();
    let pair = json!(["rs.f.a", "rs.f.b"]);

    // No kind; an unknown kind; one id; the same node twice.
    refused(&rig, "rs.f", json!({ "between": pair }), "invalid_args");
    refused(
        &rig,
        "rs.f",
        json!({ "between": pair, "kind": "shuffle" }),
        "invalid_args",
    );
    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a"], "kind": "accept", "reason": "x" }),
        "invalid_args",
    );
    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.a"], "kind": "accept", "reason": "x" }),
        "invalid_args",
    );
    // A reorder that names no first, or one outside the pair; a merge with no
    // new node; a new node id outside the goal.
    refused(
        &rig,
        "rs.f",
        json!({ "between": pair, "kind": "reorder" }),
        "invalid_args",
    );
    refused(
        &rig,
        "rs.f",
        json!({ "between": pair, "kind": "reorder", "first": "rs.f.d" }),
        "invalid_args",
    );
    refused(
        &rig,
        "rs.f",
        json!({ "between": pair, "kind": "merge" }),
        "invalid_args",
    );
    refused(
        &rig,
        "rs.f",
        json!({ "between": pair, "kind": "merge", "new_node": new_task("rs.other.ab") }),
        "invalid_args",
    );
}

#[test]
fn a_node_that_a_merge_abandoned_cannot_be_resolved_against_again() {
    let rig = world();
    merge(&rig);

    refused(
        &rig,
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.e"], "kind": "reorder", "first": "rs.f.e" }),
        "invalid_args",
    );
}

// ---------------------------------------------------------------------------
// L7-5: record_semantic
// ---------------------------------------------------------------------------

fn record(rig: &Rig) -> Value {
    rig.resolve(
        "rs.q",
        json!({ "between": ["rs.q.x", "rs.q.y"], "kind": "record_semantic" }),
    )
}

#[test]
fn a_recorded_semantic_conflict_appears_in_conflicts_as_recorded_and_unresolved() {
    let rig = world();
    assert_eq!(rig.conflicts("rs.q")["conflicts"], json!([]));

    let answer = record(&rig);

    let report = rig.conflicts("rs.q");
    let semantic = conflict(&report, "rs.q.x", "rs.q.y", "semantic");
    assert_eq!(semantic["source"], "recorded");
    assert!(semantic["resolution"].is_null());
    assert_eq!(report["unresolved"], 1);
    assert_eq!(answer["unresolved"], 1);
    assert_eq!(ids(&answer["changed"]), ["rs.q.x", "rs.q.y"]);
}

#[test]
fn a_recorded_semantic_conflict_is_still_there_after_the_engine_is_reopened() {
    let rig = world();
    record(&rig);

    let reopened = rig.reopened();
    let report = call(
        &reopened,
        &rig.sources,
        "lambert.conflicts",
        &json!({ "node_id": "rs.q" }),
        OpContext {
            by: "tester",
            now: now(),
        },
    )
    .expect("conflicts answers");

    let semantic = conflict(&report, "rs.q.x", "rs.q.y", "semantic");
    assert_eq!(semantic["source"], "recorded");
    assert_eq!(report["unresolved"], 1);
}

#[test]
fn recording_lists_each_node_in_the_other_nodes_conflicts_with() {
    let rig = world();

    record(&rig);

    let (x, _) = rig.node("rs.q.x");
    let (y, _) = rig.node("rs.q.y");
    assert_eq!(x.conflicts_with, ["rs.q.y"]);
    assert_eq!(y.conflicts_with, ["rs.q.x"]);
    assert!(x.resolution.is_empty() && y.resolution.is_empty());
}

#[test]
fn recording_the_same_semantic_conflict_twice_changes_nothing_the_second_time() {
    let rig = world();
    record(&rig);
    let before = rig.snapshot();

    let answer = record(&rig);

    assert_eq!(rig.snapshot(), before);
    assert_eq!(answer["unresolved"], 1);
}

#[test]
fn a_recorded_semantic_conflict_can_then_be_resolved_by_reorder() {
    let rig = world();
    record(&rig);

    let answer = rig.resolve(
        "rs.q",
        json!({ "between": ["rs.q.x", "rs.q.y"], "kind": "reorder", "first": "rs.q.x" }),
    );

    let semantic = conflict(&answer, "rs.q.x", "rs.q.y", "semantic");
    assert_eq!(semantic["source"], "recorded");
    assert_eq!(semantic["resolution"]["kind"], "reorder");
    assert_eq!(answer["unresolved"], 0);
}

#[test]
fn record_semantic_refuses_to_record_a_file_or_interface_conflict() {
    let rig = world();

    for conflict in ["file", "interface"] {
        refused(
            &rig,
            "rs.q",
            json!({
                "between": ["rs.q.x", "rs.q.y"],
                "kind": "record_semantic",
                "conflict": conflict,
            }),
            "invalid_args",
        );
    }
}

// ---------------------------------------------------------------------------
// L7-6: a file that changed since the view
// ---------------------------------------------------------------------------

/// A `LinkSources` that, on its first `jobs()` call after being armed (which
/// the engine makes while linking, after it scanned the files), runs `hook`:
/// the honest way to change a file between the view and the write.
struct Racing {
    inner: FakeSources,
    armed: AtomicBool,
    hook: Box<dyn Fn() + Send + Sync>,
}

impl Racing {
    fn new(hook: impl Fn() + Send + Sync + 'static) -> Racing {
        Racing {
            inner: FakeSources::new(),
            armed: AtomicBool::new(true),
            hook: Box::new(hook),
        }
    }

    fn fired(&self) -> bool {
        !self.armed.load(Ordering::SeqCst)
    }
}

impl LinkSources for Racing {
    fn jobs(&self) -> &[JobFacts] {
        if self.armed.swap(false, Ordering::SeqCst) {
            (self.hook)();
        }
        self.inner.jobs()
    }

    fn doc_print(&self, path: &Path) -> Option<DocPrint> {
        self.inner.doc_print(path)
    }

    fn canonical_pr(&self, raw: &str) -> Option<String> {
        self.inner.canonical_pr(raw)
    }

    fn pr(&self, canonical_url: &str) -> Option<PrFacts> {
        self.inner.pr(canonical_url)
    }
}

/// Append a line to the end of the file: a hand edit that lands after the
/// engine has read the file and before it writes.
fn hand_edit(path: PathBuf) -> impl Fn() + Send + Sync + 'static {
    move || {
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("\nA hand edit that landed mid-call.\n");
        fs::write(&path, text).unwrap();
    }
}

#[test]
fn a_reorder_is_refused_as_write_conflict_when_a_target_changed_after_the_view_and_writes_nothing()
{
    let rig = world();
    let racing = Racing::new(hand_edit(rig.abs(&node_rel("rs.f.b"))));
    let before = rig.snapshot();

    let result = rig.call_with(
        &racing,
        "lambert.resolve",
        json!({
            "node_id": "rs.f",
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "reorder",
            "first": "rs.f.a",
        }),
    );

    assert!(racing.fired(), "the race did not happen");
    let e = result.expect_err("the write should have conflicted");
    assert_eq!(e.code, "write_conflict", "answered {}", e.to_json());
    // The only difference from before is the hand edit itself: the other
    // target was not written either, and nothing was logged.
    let after = rig.snapshot();
    assert_eq!(after.1, before.1, "no history entry");
    let mut expected = before.0.clone();
    let raced = rig.abs(&node_rel("rs.f.b"));
    let mut text = String::from_utf8(expected[&raced].clone()).unwrap();
    text.push_str("\nA hand edit that landed mid-call.\n");
    expected.insert(raced, text.into_bytes());
    assert_eq!(after.0, expected);
}

#[test]
fn a_merge_is_refused_as_write_conflict_when_an_original_changed_after_the_view_and_creates_nothing(
) {
    let rig = world();
    let racing = Racing::new(hand_edit(rig.abs(&node_rel("rs.f.a"))));

    let result = rig.call_with(
        &racing,
        "lambert.resolve",
        json!({
            "node_id": "rs.f",
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "merge",
            "new_node": new_task("rs.f.ab"),
        }),
    );

    assert!(racing.fired(), "the race did not happen");
    let e = result.expect_err("the write should have conflicted");
    assert_eq!(e.code, "write_conflict", "answered {}", e.to_json());
    assert!(!rig.exists("rs.f.ab"), "the new node must not be written");
    let (b, _) = rig.node("rs.f.b");
    assert_eq!(
        b.status,
        Status::Ready,
        "the other original must not be written"
    );
    assert!(b.resolution.is_empty());
    let (c, _) = rig.node("rs.f.c");
    assert_eq!(
        c.after,
        ["rs.f.a"],
        "the dependent sibling must not be written"
    );
    assert!(rig.resolve_history().is_empty());
}

#[test]
fn a_file_that_already_sits_where_the_new_node_goes_is_a_write_conflict_and_writes_nothing() {
    let rig = world();
    // Not a node (no front matter), so it is not a duplicate id, but it is in
    // the way of the file the merge would create.
    rig.put(&node_rel("rs.f.ab"), "Someone's scratch notes.\n");
    let before = rig.snapshot();

    let e = rig.resolve_err(
        "rs.f",
        json!({
            "between": ["rs.f.a", "rs.f.b"],
            "kind": "merge",
            "new_node": new_task("rs.f.ab"),
        }),
    );

    assert_eq!(e.code, "write_conflict", "answered {}", e.to_json());
    assert_eq!(rig.snapshot(), before);
}

// ---------------------------------------------------------------------------
// L7-7: bodies, dates and history
// ---------------------------------------------------------------------------

/// Every node file's body, by node id.
fn bodies(rig: &Rig, ids: &[&str]) -> Vec<(String, Vec<u8>)> {
    ids.iter()
        .map(|id| (id.to_string(), rig.node(id).1))
        .collect()
}

#[test]
fn a_reorder_leaves_every_body_byte_identical() {
    let rig = world();
    let pair = ["rs.f.a", "rs.f.b"];
    let before = bodies(&rig, &pair);

    rig.resolve(
        "rs.f",
        json!({ "between": pair, "kind": "reorder", "first": "rs.f.a" }),
    );

    assert_eq!(bodies(&rig, &pair), before);
    assert_eq!(before[0].1, body_of("rs.f.a").into_bytes());
}

#[test]
fn a_merge_leaves_every_body_byte_identical() {
    let rig = world();
    let touched = ["rs.f.a", "rs.f.b", "rs.f.c"];
    let before = bodies(&rig, &touched);

    merge(&rig);

    assert_eq!(bodies(&rig, &touched), before);
}

#[test]
fn a_resolution_node_accept_and_record_leave_every_body_byte_identical() {
    let rig = world();
    let touched = ["rs.f.a", "rs.f.b", "rs.q.x", "rs.q.y"];
    let before = bodies(&rig, &touched);

    resolution_node(&rig);
    record(&rig);

    assert_eq!(bodies(&rig, &touched), before);

    let rig = world();
    let before = bodies(&rig, &["rs.f.a", "rs.f.b"]);
    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "accept", "reason": "Harmless." }),
    );
    assert_eq!(bodies(&rig, &["rs.f.a", "rs.f.b"]), before);
}

#[test]
fn every_node_a_reorder_touches_gets_todays_chicago_date_as_updated() {
    let rig = world();
    assert_eq!(
        rig.node("rs.f.a").0.updated,
        NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
    );

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    for id in ["rs.f.a", "rs.f.b"] {
        let (node, _) = rig.node(id);
        assert_eq!(node.updated, today(), "{id}");
        assert_eq!(
            node.created,
            NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            "{id}"
        );
    }
}

#[test]
fn every_node_a_merge_touches_gets_todays_date_and_the_new_node_is_created_today() {
    let rig = world();

    merge(&rig);

    for id in ["rs.f.a", "rs.f.b", "rs.f.c"] {
        assert_eq!(rig.node(id).0.updated, today(), "{id}");
    }
    let (new, _) = rig.node("rs.f.ab");
    assert_eq!(new.created, today());
    assert_eq!(new.updated, today());
}

#[test]
fn a_resolution_node_is_created_today_and_a_recorded_conflict_updates_both_nodes_today() {
    let rig = world();

    resolution_node(&rig);
    record(&rig);

    let (new, _) = rig.node("rs.f.sort-out");
    assert_eq!((new.created, new.updated), (today(), today()));
    for id in ["rs.f.a", "rs.f.b", "rs.q.x", "rs.q.y"] {
        assert_eq!(rig.node(id).0.updated, today(), "{id}");
    }
}

#[test]
fn a_reorder_logs_one_history_entry_per_touched_node() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "reorder", "first": "rs.f.a" }),
    );

    let mut history = rig.resolve_history();
    history.sort();
    assert_eq!(
        history,
        [
            (
                "rs.f.a".to_string(),
                "resolved reorder conflict with rs.f.b (file)".to_string()
            ),
            (
                "rs.f.b".to_string(),
                "resolved reorder conflict with rs.f.a (file)".to_string()
            ),
        ]
    );
}

#[test]
fn a_history_entry_carries_the_caller_and_the_chicago_time() {
    let rig = world();

    rig.resolve(
        "rs.f",
        json!({ "between": ["rs.f.a", "rs.f.b"], "kind": "accept", "reason": "Harmless." }),
    );

    let log = fs::read_to_string(rig.engine.history().path()).unwrap();
    let entries: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|e: &Value| e["change"].as_str().unwrap().starts_with("resolved "))
        .collect();
    assert_eq!(entries.len(), 2);
    for e in entries {
        assert_eq!(e["by"], "tester");
        assert_eq!(e["at"], rfc3339_central(now()));
        assert_eq!(
            e["change"]
                .as_str()
                .unwrap()
                .split(" conflict ")
                .next()
                .unwrap(),
            "resolved accept"
        );
    }
}

#[test]
fn a_merge_logs_an_entry_for_every_node_it_touches() {
    let rig = world();

    merge(&rig);

    let history = rig.resolve_history();
    let mut logged: Vec<&str> = history.iter().map(|(id, _)| id.as_str()).collect();
    logged.sort();
    assert_eq!(logged, ["rs.f.a", "rs.f.ab", "rs.f.b", "rs.f.c"]);
    let change = |id: &str| {
        history
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, c)| c.as_str())
            .unwrap()
    };
    assert_eq!(
        change("rs.f.a"),
        "resolved merge conflict with rs.f.b (file)"
    );
    assert_eq!(
        change("rs.f.b"),
        "resolved merge conflict with rs.f.a (file)"
    );
    for id in ["rs.f.ab", "rs.f.c"] {
        assert!(
            change(id).starts_with("resolved merge conflict with rs.f."),
            "{id}: {}",
            change(id)
        );
    }
}

#[test]
fn recording_a_semantic_conflict_logs_one_entry_per_node_naming_the_other() {
    let rig = world();

    record(&rig);

    let mut history = rig.resolve_history();
    history.sort();
    assert_eq!(
        history,
        [
            (
                "rs.q.x".to_string(),
                "recorded semantic conflict with rs.q.y".to_string()
            ),
            (
                "rs.q.y".to_string(),
                "recorded semantic conflict with rs.q.x".to_string()
            ),
        ]
    );
}

#[test]
fn resolving_a_semantic_conflict_logs_the_semantic_kind() {
    let rig = world();

    rig.resolve(
        "rs.m",
        json!({ "between": ["rs.m.one", "rs.m.two"], "kind": "reorder", "first": "rs.m.one" }),
    );

    let mut history = rig.resolve_history();
    history.sort();
    assert_eq!(
        history,
        [
            (
                "rs.m.one".to_string(),
                "resolved reorder conflict with rs.m.two (semantic)".to_string()
            ),
            (
                "rs.m.two".to_string(),
                "resolved reorder conflict with rs.m.one (semantic)".to_string()
            ),
        ]
    );
}
