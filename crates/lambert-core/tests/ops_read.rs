//! The read operations (L5d), stated as tests: `lambert.list`, `lambert.get`,
//! `lambert.register` and `lambert.conflicts`, all through `ops::call` over a
//! temp lambert root, a temp state dir, a fixed clock and a scripted
//! `FakeSources`.
//!
//! Most tests build their own tiny root in the temp dir (a synthetic
//! `portfolio` of roots for the list rules, a `cx` tree for context and
//! conflicts, a mixed bag of broken files for the problem rules) or copy the
//! `board` fixture (root `demo`, goal `demo.server` with tasks `demo.server.api`
//! and `demo.server.store`, tasks `demo.client`, `demo.docs` and `demo.plain`,
//! and the childless goal `demo.empty`).
//!
//! Facts the tests lean on:
//!
//! - A childless goal keeps the status its file declares; a task is `ready`
//!   unless something blocks it (no approach, a declared operator block, an
//!   `after` sibling not done, an unresolved conflict) or a job decides.
//! - Every `board` task touches one file, so siblings conflict and compute as
//!   `blocked` until `untangle` gives each its own.
//! - Status write-back is edge-triggered: a first sight only records the
//!   computed status, so a write-back test makes one call first.
//! - Chicago is UTC-6 in December, so `2026-12-23T03:00:00Z` is
//!   `2026-12-22T21:00:00-06:00`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, job, pr_facts, pr_url, FakeSources, JobFactsExt};
use lambert_core::clock::{rfc3339_central, FixedClock};
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::gate::MAX_PRODUCTION_FILES;
use lambert_core::history::HistoryEntry;
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::runs::RunRecord;
use lambert_core::sources::{JobState, PrStatus};
use lambert_core::status::FrameRunState;
use lambert_core::validate::{split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Engine,
    sources: FakeSources,
}

impl Rig {
    fn over(root: TempDir) -> Rig {
        let state = tempfile::tempdir().unwrap();
        let engine = Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        Rig {
            root,
            _state: state,
            engine,
            sources: FakeSources::new(),
        }
    }

    /// A temp copy of the `board` fixture.
    fn board() -> Rig {
        Rig::over(copy_fixture("board"))
    }

    /// A temp root with a place for root nodes and nothing in it.
    fn empty() -> Rig {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("docs/prds")).unwrap();
        Rig::over(root)
    }

    fn with_sources(mut self, sources: FakeSources) -> Rig {
        self.sources = sources;
        self
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// Write `text` at `rel` under the root, creating folders.
    fn put(&self, rel: &str, text: &str) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A root node file: `docs/prds/<id>.md`.
    fn put_root(&self, id: &str, text: &str) {
        self.put(&format!("docs/prds/{id}.md"), text);
    }

    /// A child node file: `.claude/lambert/nodes/<root id>/<id>.md`.
    fn put_node(&self, id: &str, text: &str) {
        self.put(&child_rel(id), text);
    }

    fn put_task(&self, task: Task) {
        self.put_node(&task.id.clone(), &task.text());
    }

    fn call_with(
        &self,
        sources: &FakeSources,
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

    fn list(&self, args: Value) -> Value {
        self.ok("lambert.list", args)
    }

    fn get(&self, node_id: &str) -> Value {
        self.ok("lambert.get", json!({ "node_id": node_id }))
    }
}

fn child_rel(id: &str) -> String {
    let root_id = id.split('.').next().unwrap();
    format!(".claude/lambert/nodes/{root_id}/{id}.md")
}

// ---------------------------------------------------------------------------
// Node file builders
// ---------------------------------------------------------------------------

fn flow(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn parent_of(id: &str) -> String {
    id.rsplit_once('.')
        .map_or_else(String::new, |(p, _)| p.to_string())
}

fn front(id: &str, grain: &str, status: &str, parent: Option<&str>, extra: &str) -> String {
    let parent = parent.unwrap_or("null");
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

/// A root goal's file text; `extra` is whole front-matter lines.
fn root_text(id: &str, status: &str, extra: &str) -> String {
    front(id, "goal", status, None, extra)
}

/// A child goal's file text (parent taken from the id).
fn goal_text(id: &str, status: &str, extra: &str) -> String {
    front(id, "goal", status, Some(&parent_of(id)), extra)
}

fn approach_text(summary: &str, touches: &[&str], read: &str) -> String {
    format!(
        "approach:\n  summary: {summary}\n  commits_to: [one pass]\n  touches: {}\n  \
         interfaces:\n    changes: []\n    uses: []\n  constraints_read: [{read}]\n  \
         committed_at: 2026-12-05\n",
        flow(&owned(touches))
    )
}

/// A task with its own approach (touching `src/<id>.rs` unless told otherwise)
/// and a done-when. The parent is taken from the id unless overridden.
#[derive(Clone)]
struct Task {
    id: String,
    status: String,
    parent: Option<String>,
    touches: Vec<String>,
    creates: Vec<String>,
    changes: Vec<String>,
    uses: Vec<String>,
    extra: String,
}

impl Task {
    fn new(id: &str) -> Task {
        Task {
            id: id.to_string(),
            status: "ready".to_string(),
            parent: None,
            touches: vec![format!("src/{id}.rs")],
            creates: Vec::new(),
            changes: Vec::new(),
            uses: Vec::new(),
            extra: String::new(),
        }
    }

    fn status(mut self, status: &str) -> Task {
        self.status = status.to_string();
        self
    }

    fn parent(mut self, parent: &str) -> Task {
        self.parent = Some(parent.to_string());
        self
    }

    fn touches(mut self, touches: &[&str]) -> Task {
        self.touches = owned(touches);
        self
    }

    fn creates(mut self, names: &[&str]) -> Task {
        self.creates = owned(names);
        self
    }

    fn changes(mut self, names: &[&str]) -> Task {
        self.changes = owned(names);
        self
    }

    fn uses(mut self, names: &[&str]) -> Task {
        self.uses = owned(names);
        self
    }

    /// Whole front-matter lines.
    fn extra(mut self, extra: &str) -> Task {
        self.extra.push_str(extra);
        self
    }

    fn text(&self) -> String {
        let root = self.id.split('.').next().unwrap();
        let parent = self.parent.clone().unwrap_or_else(|| parent_of(&self.id));
        let creates = if self.creates.is_empty() {
            String::new()
        } else {
            format!("    creates: {}\n", flow(&self.creates))
        };
        let body = format!(
            "{}approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
             touches: {}\n  interfaces:\n    changes: {}\n    uses: {}\n{creates}  \
             constraints_read: [{root}]\n  committed_at: 2026-12-05\n\
             done_when: The probe is done.\n",
            self.extra,
            flow(&self.touches),
            flow(&self.changes),
            flow(&self.uses),
        );
        front(&self.id, "task", &self.status, Some(&parent), &body)
    }
}

const OPERATOR_BLOCK: &str = "blocked_on: [\"operator\"]\nblocked_reason: Waiting on a decision.\n";

// ---------------------------------------------------------------------------
// Reading answers
// ---------------------------------------------------------------------------

fn ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap_or_else(|| panic!("not an array: {rows}"))
        .iter()
        .map(|r| r["node_id"].as_str().unwrap().to_string())
        .collect()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn nodes_of(list: &Value) -> &Value {
    &list["nodes"]
}

fn row<'a>(rows: &'a Value, id: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r["node_id"] == id)
        .unwrap_or_else(|| panic!("no row {id} in {rows}"))
}

fn count_rows(rows: &Value) -> usize {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| 1 + r.get("children").map_or(0, count_rows))
        .sum()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn replace_in(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{} lacks {from:?}", path.display());
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

/// The value of the file's front-matter `status:` line.
fn file_status(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("status: "))
        .unwrap_or_else(|| panic!("no status line in {}", path.display()))
        .trim()
        .to_string()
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

/// Every board task touches `src/probe.rs`, so siblings conflict and start
/// `blocked`. Give each its own file so the tasks start `ready` and every
/// file agrees with its computed status.
fn untangle(rig: &Rig) {
    for id in [
        "demo.client",
        "demo.docs",
        "demo.plain",
        "demo.server.api",
        "demo.server.store",
    ] {
        replace_in(
            &rig.abs(&child_rel(id)),
            "touches: [src/probe.rs]",
            &format!("touches: [src/{id}.rs]"),
        );
    }
}

// ---------------------------------------------------------------------------
// The portfolio: a synthetic board of roots for the list rules
// ---------------------------------------------------------------------------

/// Roots, in the order the board shows them when open:
///
/// 1. `p-alpha` (high, tags devices): framed, and a task beneath it waits on
///    the operator, so the root and `p-alpha.ui` carry `blocked_on_operator`.
///    Children: goal `p-alpha.ui` (holding task `p-alpha.ui.btn`, blocked on the
///    operator), tasks `p-alpha.api` (links a pull request) and `p-alpha.docs`
///    (both ready) and the abandoned task `p-alpha.old`.
/// 2. `p-zeta` (low): blocked on the operator.
/// 3. `p-prog` (high): in progress.
/// 4. `p-beta` (medium, tags ios and devices), 5. `p-gamma` (low, tags ios),
///    6. `p-delta` (someday), 7. `p-eps` (no priority): ready.
///
/// Closed, so hidden by default: `p-done` (high) and `p-gone` (medium).
fn portfolio() -> Rig {
    let rig = Rig::empty();
    rig.put_root(
        "p-alpha",
        &root_text("p-alpha", "ready", "priority: high\ntags: [devices]\n"),
    );
    rig.put_node("p-alpha.ui", &goal_text("p-alpha.ui", "blocked", ""));
    rig.put_task(
        Task::new("p-alpha.ui.btn")
            .status("blocked")
            .extra(OPERATOR_BLOCK),
    );
    rig.put_task(Task::new("p-alpha.api").extra("prs: [\"owner/repo#7\"]\n"));
    rig.put_task(Task::new("p-alpha.docs"));
    rig.put_task(Task::new("p-alpha.old").status("abandoned"));

    let root = |id: &str, status: &str, extra: &str| {
        rig.put_root(id, &root_text(id, status, extra));
    };
    root(
        "p-zeta",
        "blocked",
        &format!("priority: low\n{OPERATOR_BLOCK}"),
    );
    root("p-prog", "in-progress", "priority: high\n");
    root(
        "p-beta",
        "ready",
        "priority: medium\ntags: [ios, devices]\n",
    );
    root("p-gamma", "ready", "priority: low\ntags: [ios]\n");
    root("p-delta", "ready", "priority: someday\n");
    root("p-eps", "ready", "");
    root("p-done", "done", "priority: high\n");
    root("p-gone", "abandoned", "priority: medium\n");

    let url = pr_url("owner/repo", 7);
    rig.with_sources(FakeSources::new().with_pr(pr_facts(&url, PrStatus::Open)))
}

const OPEN_ROOTS_IN_ORDER: [&str; 7] = [
    "p-alpha", "p-zeta", "p-prog", "p-beta", "p-gamma", "p-delta", "p-eps",
];

// ---------------------------------------------------------------------------
// L5d-1: a valid file is a node, and a hand edit shows at the next call
// ---------------------------------------------------------------------------

#[test]
fn a_valid_root_file_appears_in_list_with_no_register_call() {
    let rig = Rig::empty();
    assert_eq!(ids(nodes_of(&rig.list(json!({})))), Vec::<String>::new());

    rig.put_root("fresh", &root_text("fresh", "ready", "priority: high\n"));

    let list = rig.list(json!({}));
    assert_eq!(ids(nodes_of(&list)), ["fresh"]);
    assert_eq!(row(nodes_of(&list), "fresh")["grain"], "goal");
    assert_eq!(list["unregistered"], json!([]));
}

#[test]
fn a_hand_edit_to_a_roots_priority_shows_in_the_very_next_list_and_get() {
    let rig = Rig::empty();
    rig.put_root("fresh", &root_text("fresh", "ready", "priority: high\n"));
    assert_eq!(
        row(nodes_of(&rig.list(json!({}))), "fresh")["priority"],
        "high"
    );
    assert_eq!(rig.get("fresh")["priority"], "high");

    replace_in(
        &rig.abs("docs/prds/fresh.md"),
        "priority: high",
        "priority: low",
    );

    assert_eq!(
        row(nodes_of(&rig.list(json!({}))), "fresh")["priority"],
        "low"
    );
    assert_eq!(rig.get("fresh")["priority"], "low");
}

#[test]
fn a_hand_edit_to_a_child_file_shows_in_the_very_next_get() {
    let rig = Rig::board();
    assert_eq!(rig.get("demo.plain")["title"], "Plain");

    replace_in(
        &rig.abs(&child_rel("demo.plain")),
        "title: Plain",
        "title: Plain, renamed by hand",
    );

    assert_eq!(rig.get("demo.plain")["title"], "Plain, renamed by hand");
}

// ---------------------------------------------------------------------------
// L5d-2: nothing is silently absent; problems are visible
// ---------------------------------------------------------------------------

fn write_unregistered_samples(rig: &Rig) {
    rig.put(".claude/prds/nofm.md", "# Notes, no front matter\n");
    rig.put(
        ".claude/prds/unclosed.md",
        "---\nnode_id: unclosed\ntitle: Never closed\n",
    );
    rig.put(
        ".claude/prds/bad-grain.md",
        &root_text("bad-grain", "ready", "").replace("grain: goal", "grain: epic"),
    );
    rig.put(
        ".claude/prds/no-title.md",
        &root_text("no-title", "ready", "").replace("title: Probe no-title\n", ""),
    );
    rig.put(
        ".claude/prds/broken-yaml.md",
        "---\nnode_id: [broken\n---\n# body\n",
    );
}

#[test]
fn covered_files_without_valid_front_matter_are_unregistered_with_a_reason_and_the_field() {
    let rig = Rig::empty();
    rig.put_root("good", &root_text("good", "ready", ""));
    write_unregistered_samples(&rig);

    let list = rig.list(json!({}));

    assert_eq!(ids(nodes_of(&list)), ["good"]);
    let by_path: BTreeMap<String, &Value> = list["unregistered"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["path"].as_str().unwrap().to_string(), u))
        .collect();
    assert_eq!(by_path.len(), 5, "{list}");
    let expect = [
        ("nofm", "no_front_matter", None),
        ("unclosed", "unclosed_front_matter", None),
        ("bad-grain", "invalid_value", Some("grain")),
        ("no-title", "missing_field", Some("title")),
        ("broken-yaml", "unparseable", None),
    ];
    for (name, reason, field) in expect {
        let path = rig.abs(&format!(".claude/prds/{name}.md"));
        let entry = by_path
            .get(path.to_str().unwrap())
            .unwrap_or_else(|| panic!("{name} is not unregistered: {list}"));
        assert_eq!(entry["reason"], reason, "{name}");
        match field {
            Some(f) => assert_eq!(entry["field"], f, "{name}"),
            None => assert!(entry.get("field").is_none_or(Value::is_null), "{name}"),
        }
        assert!(
            entry["detail"].as_str().is_some_and(|d| !d.is_empty()),
            "{name}"
        );
    }
}

/// The `.md` files a lambert root covers, found independently of the engine:
/// `docs/prds/*.md`, `.claude/prds/*.md` and
/// `.claude/lambert/nodes/<folder>/*.md`, dot names skipped, no recursion.
fn covered_files(root: &Path) -> Vec<String> {
    fn md_in(dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() && name.ends_with(".md") && !name.starts_with('.') {
                out.push(e.path().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    md_in(&root.join("docs/prds"), &mut out);
    md_in(&root.join(".claude/prds"), &mut out);
    if let Ok(folders) = fs::read_dir(root.join(".claude/lambert/nodes")) {
        for f in folders.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if f.path().is_dir() && !name.starts_with('.') {
                md_in(&f.path(), &mut out);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn every_covered_markdown_file_is_in_exactly_one_of_the_nodes_or_unregistered() {
    let rig = Rig::empty();
    rig.put_root("part", &root_text("part", "ready", ""));
    rig.put_root("done-one", &root_text("done-one", "done", ""));
    // Valid front matter, wrong file name: still a node, with a problem.
    rig.put(
        "docs/prds/wrong-name.md",
        &root_text("other-name", "ready", ""),
    );
    write_unregistered_samples(&rig);
    rig.put_task(Task::new("part.a"));
    rig.put_task(Task::new("part.closed").status("abandoned"));
    rig.put_task(Task::new("part.orphan").parent("part.gone"));
    rig.put_node(
        "part.bad",
        "---\nnode_id: part.bad\ntitle: Bad\ngrain: task\n---\n",
    );
    // Not covered: hidden names, other extensions, other folders, nesting.
    rig.put("docs/prds/.hidden.md", "# hidden\n");
    rig.put("docs/prds/notes.txt", "text\n");
    rig.put("docs/prds/sub/deep.md", "# deep\n");
    rig.put("docs/other/z.md", "# elsewhere\n");
    rig.put(".claude/lambert/nodes/part/.dot.md", "# dot\n");
    rig.put(".claude/lambert/nodes/part/notes.txt", "text\n");
    rig.put(".claude/lambert/nodes/part/sub/x.md", "# nested\n");
    rig.put(".claude/lambert/nodes/.hidden/y.md", "# hidden folder\n");

    let list = rig.list(json!({ "flat": true, "include_closed": true }));

    let mut seen: Vec<String> = nodes_of(&list)
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap().to_string())
        .collect();
    seen.extend(
        list["unregistered"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["path"].as_str().unwrap().to_string()),
    );
    seen.sort();
    let covered = covered_files(rig.root.path());
    assert_eq!(covered.len(), 12, "the fixture itself changed: {covered:?}");
    assert_eq!(seen, covered);
}

#[test]
fn a_plain_list_stands_orphans_at_the_top_level_so_no_node_file_is_hidden() {
    // Every node file is visible in a plain list: roots, and nodes whose
    // parent is missing (orphans) stand at the top level.
    let rig = Rig::empty();
    rig.put_root("top", &root_text("top", "ready", ""));
    rig.put_task(Task::new("top.fine"));
    rig.put_task(Task::new("top.lost").parent("top.vanished"));

    let top_level = ids(nodes_of(&rig.list(json!({}))));

    assert_eq!(sorted(top_level), ["top", "top.lost"]);
}

fn problem_rig() -> Rig {
    let rig = Rig::empty();
    rig.put_root("pr", &root_text("pr", "ready", ""));
    // A root whose file name is not its id.
    rig.put(
        "docs/prds/wrong-file.md",
        &root_text("right-id", "ready", ""),
    );
    rig.put_task(Task::new("pr.loose").extra("after: [\"pr.ghost\"]\n"));
    rig.put_task(Task::new("pr.c1").extra("after: [\"pr.c2\"]\n"));
    rig.put_task(Task::new("pr.c2").extra("after: [\"pr.c1\"]\n"));
    rig.put_task(Task::new("pr.orph").parent("pr.missing"));
    rig.put_task(Task::new("pr.jm").extra("mother_jobs: [\"job-unknown\"]\n"));
    rig.put_task(Task::new("pr.pd").extra("plan_docs: [\".claude/plans/nope.md\"]\n"));
    rig.put_task(Task::new("pr.th"));
    rig.put_task(Task::new("pr.th.kid"));
    // A child whose file name is not its id.
    rig.put(
        ".claude/lambert/nodes/pr/pr.mm.md",
        &Task::new("pr.other").parent("pr").text(),
    );
    rig
}

#[test]
fn structural_and_link_problems_appear_on_the_rows_of_the_nodes_that_have_them() {
    let rig = problem_rig();

    let flat = rig.list(json!({ "flat": true }));
    let nodes = nodes_of(&flat);

    let cases = [
        ("right-id", "node_id_mismatch"),
        ("pr.other", "node_id_mismatch"),
        ("pr.orph", "orphan"),
        ("pr.loose", "after_not_sibling"),
        ("pr.c1", "after_cycle"),
        ("pr.c2", "after_cycle"),
        ("pr.jm", "job_missing"),
        ("pr.pd", "plan_doc_missing"),
        ("pr.th", "task_has_children"),
    ];
    for (id, code) in cases {
        let problems = strings(&row(nodes, id)["problems"]);
        assert!(problems.contains(&code.to_string()), "{id}: {problems:?}");
    }
    assert_eq!(row(nodes, "pr")["problems"], json!([]));
    assert_eq!(row(nodes, "pr.th.kid")["problems"], json!([]));
}

#[test]
fn a_node_with_problems_is_still_listed_at_the_top_level_where_it_belongs() {
    let rig = problem_rig();

    let top_level = sorted(ids(nodes_of(&rig.list(json!({})))));

    assert_eq!(top_level, ["pr", "pr.orph", "right-id"]);
}

#[test]
fn two_files_claiming_one_node_id_are_both_listed_with_duplicate_node_id() {
    let rig = Rig::empty();
    rig.put_root("dup", &root_text("dup", "ready", ""));
    rig.put_task(Task::new("dup.same"));
    rig.put(
        ".claude/lambert/nodes/dup/dup.same-copy.md",
        &Task::new("dup.same").text(),
    );

    let flat = rig.list(json!({ "flat": true }));

    let claimants: Vec<&Value> = nodes_of(&flat)
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["node_id"] == "dup.same")
        .collect();
    assert_eq!(claimants.len(), 2, "{flat}");
    let paths: BTreeSet<&str> = claimants
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths.len(), 2, "each file has its own row: {flat}");
    for r in claimants {
        assert!(strings(&r["problems"]).contains(&"duplicate_node_id".to_string()));
    }
}

// ---------------------------------------------------------------------------
// L5d-3: get names a path whose file agrees with the answer; a near miss is
// not_found naming the closest id
// ---------------------------------------------------------------------------

fn front_matter_of(path: &Path) -> serde_yaml::Value {
    let bytes = fs::read(path).unwrap();
    let Split::Block {
        fm_start, fm_end, ..
    } = split(&bytes)
    else {
        panic!("{} has no front matter", path.display());
    };
    serde_yaml::from_slice(&bytes[fm_start..fm_end]).unwrap()
}

#[test]
fn get_returns_a_path_to_an_existing_file_whose_front_matter_matches_the_answer() {
    let rig = Rig::board();
    for id in [
        "demo",
        "demo.server",
        "demo.server.api",
        "demo.client",
        "demo.empty",
    ] {
        let answer = rig.get(id);
        let path = PathBuf::from(answer["path"].as_str().unwrap());
        assert!(path.is_absolute(), "{id}: {}", path.display());
        assert!(path.is_file(), "{id}: {}", path.display());
        let fm = front_matter_of(&path);
        for key in [
            "node_id",
            "title",
            "grain",
            "parent_id",
            "priority",
            "done_when",
        ] {
            let in_file = fm.get(key).and_then(|v| v.as_str());
            let in_answer = answer.get(key).and_then(Value::as_str);
            assert_eq!(in_answer, in_file, "{id}: {key}");
        }
        let tags_in_file: Vec<String> = fm
            .get("tags")
            .and_then(|v| v.as_sequence())
            .map(|s| s.iter().map(|t| t.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        assert_eq!(strings(&answer["tags"]), tags_in_file, "{id}: tags");
    }
}

#[test]
fn get_of_a_near_miss_id_is_not_found_naming_the_closest_id() {
    let rig = Rig::board();

    let err = rig.err("lambert.get", json!({ "node_id": "dmeo" }));

    assert_eq!(err.code, "not_found");
    assert!(err.detail.contains("demo"), "{}", err.detail);
    assert_eq!(err.extra["closest"], json!("demo"));
}

#[test]
fn get_of_an_id_far_from_every_node_is_not_found_without_a_suggestion() {
    let rig = Rig::board();

    let err = rig.err("lambert.get", json!({ "node_id": "completely-unrelated" }));

    assert_eq!(err.code, "not_found");
    assert!(err.extra.get("closest").is_none(), "{:?}", err.extra);
}

#[test]
fn get_of_an_id_two_files_claim_is_duplicate_node_id_naming_both_paths() {
    let rig = Rig::board();
    let dir = rig.abs(".claude/lambert/nodes/demo");
    fs::copy(dir.join("demo.plain.md"), dir.join("demo.plain-copy.md")).unwrap();

    let err = rig.err("lambert.get", json!({ "node_id": "demo.plain" }));

    assert_eq!(err.code, "duplicate_node_id");
    let paths = strings(&err.extra["paths"]);
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().any(|p| p.ends_with("demo.plain.md")));
    assert!(paths.iter().any(|p| p.ends_with("demo.plain-copy.md")));
}

// ---------------------------------------------------------------------------
// get: body, children, links, history, frame run
// ---------------------------------------------------------------------------

#[test]
fn get_by_default_has_the_body_but_no_children_and_no_context() {
    let rig = Rig::board();

    let child = rig.get("demo.plain");
    assert!(
        child["body"].as_str().unwrap().contains("# Plain"),
        "{child}"
    );
    assert!(child.get("prd_body").is_none());
    assert!(child.get("children").is_none());
    assert!(child.get("context").is_none());

    let root = rig.get("demo");
    assert!(
        root["prd_body"].as_str().unwrap().contains("A framed root"),
        "{root}"
    );
    assert!(root.get("body").is_none());
    assert!(root.get("children").is_none());
}

#[test]
fn get_with_include_body_false_leaves_the_body_out() {
    let rig = Rig::board();

    for id in ["demo", "demo.plain"] {
        let answer = rig.ok(
            "lambert.get",
            json!({ "node_id": id, "include_body": false }),
        );
        assert!(answer.get("body").is_none(), "{id}: {answer}");
        assert!(answer.get("prd_body").is_none(), "{id}: {answer}");
    }
}

#[test]
fn get_with_depth_one_lists_direct_children_as_rows_without_bodies_or_grandchildren() {
    let rig = Rig::board();

    let root = rig.ok("lambert.get", json!({ "node_id": "demo", "depth": 1 }));

    let kids = &root["children"];
    assert_eq!(
        sorted(ids(kids)),
        [
            "demo.client",
            "demo.docs",
            "demo.empty",
            "demo.plain",
            "demo.server"
        ]
    );
    for kid in kids.as_array().unwrap() {
        assert!(kid.get("body").is_none(), "{kid}");
        assert!(kid.get("prd_body").is_none(), "{kid}");
        assert!(kid.get("children").is_none(), "{kid}");
        assert!(kid.get("title").is_some() && kid.get("status").is_some());
    }
}

#[test]
fn get_with_depth_all_nests_the_whole_subtree() {
    let rig = Rig::board();

    let root = rig.ok("lambert.get", json!({ "node_id": "demo", "depth": "all" }));

    let server = row(&root["children"], "demo.server");
    assert_eq!(
        sorted(ids(&server["children"])),
        ["demo.server.api", "demo.server.store"]
    );
    for grandchild in server["children"].as_array().unwrap() {
        assert!(grandchild.get("body").is_none(), "{grandchild}");
    }

    let goal = rig.ok(
        "lambert.get",
        json!({ "node_id": "demo.server", "depth": 1 }),
    );
    assert_eq!(
        sorted(ids(&goal["children"])),
        ["demo.server.api", "demo.server.store"]
    );
}

#[test]
fn a_parent_loop_cannot_run_get_or_list_away_however_deep_they_are_asked_to_go() {
    let rig = Rig::empty();
    rig.put_root("lp", &root_text("lp", "framing", ""));
    rig.put_node("lp.a", &front("lp.a", "goal", "framing", Some("lp.b"), ""));
    rig.put_node("lp.b", &front("lp.b", "goal", "framing", Some("lp.a"), ""));

    let got = rig.ok(
        "lambert.get",
        json!({ "node_id": "lp.a", "depth": 4_000_000_000_u64 }),
    );
    assert_eq!(ids(&got["children"]), ["lp.b"]);
    rig.ok("lambert.get", json!({ "node_id": "lp.a", "depth": "all" }));

    let listed = rig.list(json!({ "depth": "all" }));
    let all = ids(&listed["nodes"]);
    assert!(
        all.iter().any(|id| id == "lp.a"),
        "the looped nodes stay on the board"
    );
}

#[test]
fn get_lists_the_nodes_last_twenty_history_entries_newest_first() {
    let rig = Rig::board();
    for i in 0..25 {
        let entry = HistoryEntry::new(now(), "demo.plain", "tester", format!("change {i}"));
        rig.engine.history().append(&entry).unwrap();
    }
    let other = HistoryEntry::new(now(), "demo.docs", "tester", "someone else's change");
    rig.engine.history().append(&other).unwrap();

    let answer = rig.get("demo.plain");

    let expected =
        serde_json::to_value(rig.engine.history().recent("demo.plain", 20).unwrap()).unwrap();
    assert_eq!(answer["history"], expected);
    let history = answer["history"].as_array().unwrap();
    assert_eq!(history.len(), 20);
    assert_eq!(history[0]["change"], "change 24");
    assert_eq!(history[19]["change"], "change 5");
    assert!(history.iter().all(|h| h["node_id"] == "demo.plain"));
    assert_eq!(rig.get("demo.docs")["history"].as_array().unwrap().len(), 1);
}

#[test]
fn get_history_is_empty_for_a_node_nobody_wrote_to() {
    let rig = Rig::board();
    assert_eq!(rig.get("demo.plain")["history"], json!([]));
}

#[test]
fn get_frame_run_is_null_when_the_node_has_no_run() {
    let rig = Rig::board();
    assert_eq!(rig.get("demo.server").get("frame_run"), Some(&Value::Null));
}

fn run_on(node_id: &str, run_id: &str, started_day: u32, state: FrameRunState) -> RunRecord {
    let started = Utc
        .with_ymd_and_hms(2026, 12, started_day, 15, 0, 0)
        .unwrap();
    let mut record = RunRecord::new(run_id, node_id, node_id, started, "tester");
    record.state = state;
    record
}

#[test]
fn get_frame_run_shows_the_latest_run_on_the_node() {
    let rig = Rig::board();
    rig.engine
        .runs()
        .save(&run_on("demo.server", "run-old", 20, FrameRunState::Failed))
        .unwrap();
    rig.engine
        .runs()
        .save(&run_on(
            "demo.server",
            "run-new",
            21,
            FrameRunState::Running,
        ))
        .unwrap();
    rig.engine
        .runs()
        .save(&run_on(
            "demo.docs",
            "run-other",
            22,
            FrameRunState::Applied,
        ))
        .unwrap();

    let run = &rig.get("demo.server")["frame_run"];

    assert_eq!(run["run_id"], "run-new");
    assert_eq!(run["node_id"], "demo.server");
    assert_eq!(run["state"], "running");
    assert!(run["started_at"].is_string());
    assert!(run["finished_at"].is_null());
    assert!(run.get("proposal").is_none_or(Value::is_null), "{run}");
    assert!(
        run.get("questions")
            .is_none_or(|q| q.as_array().is_some_and(Vec::is_empty)),
        "{run}"
    );
    assert_eq!(
        rig.get("demo.docs")["frame_run"]["run_id"],
        "run-other",
        "each node shows its own run"
    );
    assert_eq!(rig.get("demo.plain").get("frame_run"), Some(&Value::Null));
}

#[test]
fn get_frame_run_carries_the_proposal_of_a_proposed_run() {
    let rig = Rig::board();
    let proposal = json!({ "children": 3, "note": "three tasks" });
    let mut record = run_on("demo.server", "run-1", 21, FrameRunState::Proposed);
    record.proposal = Some(proposal.clone());
    rig.engine.runs().save(&record).unwrap();

    let run = &rig.get("demo.server")["frame_run"];

    assert_eq!(run["state"], "proposed");
    assert_eq!(run["proposal"], proposal);
}

#[test]
fn get_frame_run_carries_the_questions_of_a_run_that_needs_the_operator() {
    let rig = Rig::board();
    let questions = vec![
        json!({ "question_id": "q-store", "what": "Which store should hold the data?" }),
        json!({ "question_id": "q-name", "what": "What should it be called?" }),
    ];
    let mut record = run_on("demo.server", "run-1", 21, FrameRunState::NeedsOperator);
    record.questions = questions.clone();
    rig.engine.runs().save(&record).unwrap();

    let run = &rig.get("demo.server")["frame_run"];

    assert_eq!(run["state"], "needs_operator");
    assert_eq!(run["questions"], json!(questions));
}

// ---------------------------------------------------------------------------
// L5d-4: context and the gate
// ---------------------------------------------------------------------------

/// Root `cx`, goal `cx.g` (committed approach) with tasks `a`, `b` and `c`
/// that all touch one file (b has settled its clash with a by hand) and an
/// uncommitted goal `d`.
fn context_rig() -> Rig {
    let rig = Rig::empty();
    let shared = ["src/shared.rs"];
    let accept = "resolution:\n  - with: cx.g.a\n    kind: accept\n    conflict: file\n    \
                  detail: Settled by hand.\n    at: 2026-12-21\n    reason: Accepted as is.\n";
    rig.put_root("cx", &root_text("cx", "ready", ""));
    rig.put_node(
        "cx.g",
        &goal_text(
            "cx.g",
            "ready",
            &approach_text("Split the probe in two.", &["src/g/"], "cx"),
        ),
    );
    rig.put_task(Task::new("cx.g.a").touches(&shared));
    rig.put_task(Task::new("cx.g.b").touches(&shared).extra(accept));
    rig.put_task(Task::new("cx.g.c").touches(&shared));
    rig.put_node("cx.g.d", &goal_text("cx.g.d", "ready", ""));
    rig
}

fn get_with_context(rig: &Rig, id: &str) -> Value {
    rig.ok(
        "lambert.get",
        json!({ "node_id": id, "include_context": true }),
    )
}

#[test]
fn get_with_context_lists_ancestors_nearest_first_with_their_approach() {
    let rig = context_rig();

    let answer = get_with_context(&rig, "cx.g.b");

    let ancestors = &answer["context"]["ancestors"];
    assert_eq!(ids(ancestors), ["cx.g", "cx"]);
    assert_eq!(ancestors[0]["title"], "Probe cx.g");
    assert!(ancestors[0]["approach"]
        .to_string()
        .contains("Split the probe in two."));
    assert_eq!(ancestors[1]["approach"], "not committed");
}

#[test]
fn get_with_context_lists_siblings_with_their_approach_or_not_committed() {
    let rig = context_rig();

    let answer = get_with_context(&rig, "cx.g.b");

    let siblings = &answer["context"]["siblings"];
    assert_eq!(sorted(ids(siblings)), ["cx.g.a", "cx.g.c", "cx.g.d"]);
    let a = row(siblings, "cx.g.a");
    assert_eq!(a["title"], "Probe cx.g.a");
    assert!(a["approach"]
        .to_string()
        .contains("Do the probe work in one pass."));
    assert_eq!(row(siblings, "cx.g.d")["approach"], "not committed");
    assert!(
        !ids(siblings).contains(&"cx.g.b".to_string()),
        "a node is not its own sibling"
    );
}

#[test]
fn get_with_context_carries_the_sibling_conflicts_with_their_resolutions() {
    let rig = context_rig();

    let answer = get_with_context(&rig, "cx.g.b");

    let report = &answer["context"]["conflicts"];
    // a-b is settled by b's accept entry; a-c and b-c are not.
    assert_eq!(report["unresolved"], 2);
    let all = report["conflicts"].as_array().unwrap();
    assert_eq!(all.len(), 3);
    let resolved: Vec<&Value> = all.iter().filter(|c| !c["resolution"].is_null()).collect();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["between"], json!(["cx.g.a", "cx.g.b"]));
    assert_eq!(resolved[0]["resolution"]["kind"], "accept");
    // The same report `lambert.conflicts` gives for the parent.
    assert_eq!(
        report,
        &rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }))
    );
}

#[test]
fn get_with_context_on_a_root_has_no_ancestors_siblings_or_conflicts() {
    let rig = context_rig();

    let answer = get_with_context(&rig, "cx");

    assert_eq!(answer["context"]["ancestors"], json!([]));
    assert_eq!(answer["context"]["siblings"], json!([]));
    assert_eq!(answer["context"]["conflicts"]["conflicts"], json!([]));
    assert_eq!(answer["context"]["conflicts"]["unresolved"], 0);
}

#[test]
fn get_reports_the_task_file_limit_for_every_node_and_a_gate_report_for_a_task() {
    let rig = Rig::empty();
    rig.put_root("cx", &root_text("cx", "ready", ""));
    rig.put_node(
        "cx.g",
        &goal_text("cx.g", "ready", &approach_text("Split.", &["src/g/"], "cx")),
    );
    rig.put_task(Task::new("cx.g.ok"));
    rig.put_task(Task::new("cx.g.wide").touches(&[
        "a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs", "g.rs", "h.rs", "i.rs",
    ]));

    for id in ["cx", "cx.g", "cx.g.ok", "cx.g.wide"] {
        assert_eq!(
            rig.get(id)["gate"]["max_production_files"],
            json!(MAX_PRODUCTION_FILES),
            "{id}"
        );
    }
    let ok = rig.get("cx.g.ok");
    assert_eq!(ok["gate"]["report"]["passes"], true, "{ok}");
    assert!(!ok["gate"]["report"]["tests"].as_array().unwrap().is_empty());
    let wide = rig.get("cx.g.wide");
    assert_eq!(wide["gate"]["report"]["passes"], false, "{wide}");
    assert!(wide["gate"]["report"]["tests"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["ok"] == false));
    for id in ["cx", "cx.g"] {
        let report = rig.get(id)["gate"].get("report").cloned();
        assert!(report.is_none_or(|r| r.is_null()), "{id}: a goal has none");
    }
}

// ---------------------------------------------------------------------------
// L5d-5: conflicts
// ---------------------------------------------------------------------------

fn conflicts_rig() -> Rig {
    let rig = Rig::empty();
    rig.put_root("cx", &root_text("cx", "ready", ""));
    // Goal g: a-b share a file; c changes a name that d uses.
    rig.put_node("cx.g", &goal_text("cx.g", "ready", ""));
    rig.put_task(Task::new("cx.g.a").touches(&["src/shared.rs"]));
    rig.put_task(Task::new("cx.g.b").touches(&["src/shared.rs"]));
    rig.put_task(Task::new("cx.g.c").changes(&["Widget::draw"]));
    rig.put_task(Task::new("cx.g.d").uses(&["Widget::draw"]));
    rig.put_task(Task::new("cx.g.e"));
    // Goal p: two sibling goals whose tasks share a file one level down.
    rig.put_node("cx.p", &goal_text("cx.p", "ready", ""));
    rig.put_node("cx.p.s1", &goal_text("cx.p.s1", "ready", ""));
    rig.put_node("cx.p.s2", &goal_text("cx.p.s2", "ready", ""));
    rig.put_task(Task::new("cx.p.s1.t").touches(&["src/deep.rs"]));
    rig.put_task(Task::new("cx.p.s2.t").touches(&["src/deep.rs"]));
    // Goal m: a recorded semantic conflict and nothing computed.
    rig.put_node("cx.m", &goal_text("cx.m", "ready", ""));
    rig.put_task(Task::new("cx.m.one").extra("conflicts_with: [\"cx.m.two\"]\n"));
    rig.put_task(Task::new("cx.m.two"));
    // Goal q: tasks that collide with nothing.
    rig.put_node("cx.q", &goal_text("cx.q", "ready", ""));
    rig.put_task(Task::new("cx.q.x"));
    rig.put_task(Task::new("cx.q.y"));
    rig
}

fn conflict_between<'a>(report: &'a Value, a: &str, b: &str, kind: &str) -> &'a Value {
    report["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["between"] == json!([a, b]) && c["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} conflict between {a} and {b} in {report}"))
}

#[test]
fn conflicts_names_the_files_two_siblings_share_as_a_computed_file_conflict() {
    let rig = conflicts_rig();

    let report = rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }));

    let file = conflict_between(&report, "cx.g.a", "cx.g.b", "file");
    assert_eq!(file["detail"]["files"], json!(["src/shared.rs"]));
    assert_eq!(file["source"], "computed");
    assert!(file["via"].is_null());
    assert!(file["resolution"].is_null());
}

#[test]
fn conflicts_reports_an_interface_one_sibling_changes_and_another_uses() {
    let rig = conflicts_rig();

    let report = rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }));

    let interface = conflict_between(&report, "cx.g.c", "cx.g.d", "interface");
    assert_eq!(interface["detail"]["names"], json!(["Widget::draw"]));
    assert_eq!(interface["source"], "computed");
    assert!(interface["via"].is_null());
    assert_eq!(report["conflicts"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(report["unresolved"], 2);
}

#[test]
fn conflicts_between_sibling_goals_name_the_child_pair_they_come_from_in_via() {
    let rig = conflicts_rig();

    let report = rig.ok("lambert.conflicts", json!({ "node_id": "cx.p" }));

    let deep = conflict_between(&report, "cx.p.s1", "cx.p.s2", "file");
    assert_eq!(deep["via"], json!(["cx.p.s1.t", "cx.p.s2.t"]));
    assert_eq!(deep["detail"]["files"], json!(["src/deep.rs"]));
    assert_eq!(deep["source"], "computed");
}

#[test]
fn a_semantic_conflict_appears_only_once_recorded_and_is_marked_recorded() {
    let rig = conflicts_rig();

    let report = rig.ok("lambert.conflicts", json!({ "node_id": "cx.m" }));

    let semantic = conflict_between(&report, "cx.m.one", "cx.m.two", "semantic");
    assert_eq!(semantic["source"], "recorded");
    assert!(semantic["resolution"].is_null());
    assert_eq!(report["conflicts"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["unresolved"], 1);

    // Nothing recorded, nothing reported.
    let quiet = rig.ok("lambert.conflicts", json!({ "node_id": "cx.q" }));
    assert_eq!(quiet, json!({ "conflicts": [], "unresolved": 0 }));
}

#[test]
fn an_after_order_between_conflicting_siblings_shows_as_a_reorder_resolution() {
    let rig = conflicts_rig();
    replace_in(
        &rig.abs(&child_rel("cx.g.b")),
        "created: 2026-12-03",
        "after: [\"cx.g.a\"]\ncreated: 2026-12-03",
    );

    let report = rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }));

    let file = conflict_between(&report, "cx.g.a", "cx.g.b", "file");
    assert_eq!(file["resolution"]["kind"], "reorder");
    assert_eq!(file["resolution"]["first"], "cx.g.a");
    assert_eq!(report["unresolved"], 1, "only the interface one is left");
}

#[test]
fn editing_touches_by_hand_makes_the_conflict_disappear_from_the_next_call() {
    let rig = conflicts_rig();
    let before = rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }));
    conflict_between(&before, "cx.g.a", "cx.g.b", "file");

    replace_in(
        &rig.abs(&child_rel("cx.g.b")),
        "touches: [\"src/shared.rs\"]",
        "touches: [\"src/b.rs\"]",
    );

    let after = rig.ok("lambert.conflicts", json!({ "node_id": "cx.g" }));
    assert!(
        after["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["kind"] != "file"),
        "{after}"
    );
    assert_eq!(after["unresolved"], 1);
}

#[test]
fn conflicts_on_a_task_is_not_a_goal() {
    let rig = conflicts_rig();

    let err = rig.err("lambert.conflicts", json!({ "node_id": "cx.g.a" }));

    assert_eq!(err.code, "not_a_goal");
}

#[test]
fn conflicts_on_an_unknown_id_is_not_found_with_the_closest_id() {
    let rig = conflicts_rig();

    let err = rig.err("lambert.conflicts", json!({ "node_id": "cx.q.xx" }));

    assert_eq!(err.code, "not_found");
    assert!(err.detail.contains("cx.q.x"), "{}", err.detail);
    assert_eq!(err.extra["closest"], json!("cx.q.x"));
}

// ---------------------------------------------------------------------------
// L5d-6: list defaults, depth, flat, filters, order
// ---------------------------------------------------------------------------

#[test]
fn list_with_no_arguments_returns_open_roots_only_with_no_children() {
    let rig = portfolio();

    let list = rig.list(json!({}));

    assert_eq!(ids(nodes_of(&list)), OPEN_ROOTS_IN_ORDER);
    for r in nodes_of(&list).as_array().unwrap() {
        assert!(r.get("children").is_none(), "{r}");
        assert!(r.get("ancestors").is_none(), "{r}");
        assert!(r["parent_id"].is_null(), "{r}");
    }
    assert_eq!(list["unregistered"], json!([]));
}

#[test]
fn the_list_envelope_is_stamped_as_of_the_clocks_now_in_chicago_time() {
    let rig = portfolio();

    let list = rig.list(json!({}));

    assert_eq!(list["as_of"], json!(rfc3339_central(now())));
    assert_eq!(list["as_of"], "2026-12-22T21:00:00-06:00");
}

#[test]
fn list_depth_n_nests_n_levels_of_children_in_the_same_row_shape() {
    let rig = portfolio();

    let one = rig.list(json!({ "depth": 1 }));
    let alpha = row(nodes_of(&one), "p-alpha");
    assert_eq!(
        ids(&alpha["children"]),
        ["p-alpha.ui", "p-alpha.api", "p-alpha.docs"]
    );
    for kid in alpha["children"].as_array().unwrap() {
        assert!(kid.get("children").is_none(), "depth 1 stops here: {kid}");
        assert_eq!(kid["parent_id"], "p-alpha");
        assert!(kid.get("progress").is_some() && kid.get("attention").is_some());
    }

    let two = rig.list(json!({ "depth": 2 }));
    let ui = row(&row(nodes_of(&two), "p-alpha")["children"], "p-alpha.ui");
    assert_eq!(ids(&ui["children"]), ["p-alpha.ui.btn"]);
    assert!(ui["children"][0].get("children").is_none());

    let zero = rig.list(json!({ "depth": 0 }));
    assert!(row(nodes_of(&zero), "p-alpha").get("children").is_none());
}

#[test]
fn list_depth_all_nests_the_whole_tree() {
    let rig = portfolio();

    let list = rig.list(json!({ "depth": "all" }));

    assert_eq!(ids(nodes_of(&list)), OPEN_ROOTS_IN_ORDER);
    // 7 open roots plus ui, btn, api and docs; the abandoned task is hidden.
    assert_eq!(count_rows(nodes_of(&list)), 11);
    let alpha = row(nodes_of(&list), "p-alpha");
    let ui = row(&alpha["children"], "p-alpha.ui");
    assert_eq!(ids(&ui["children"]), ["p-alpha.ui.btn"]);
}

#[test]
fn list_hides_closed_nodes_at_every_level_unless_include_closed() {
    let rig = portfolio();

    let hidden = rig.list(json!({ "depth": "all" }));
    assert!(!ids(nodes_of(&hidden)).contains(&"p-done".to_string()));
    assert!(!ids(nodes_of(&hidden)).contains(&"p-gone".to_string()));
    let alpha = row(nodes_of(&hidden), "p-alpha");
    assert!(!ids(&alpha["children"]).contains(&"p-alpha.old".to_string()));

    let shown = rig.list(json!({ "depth": "all", "include_closed": true }));
    let top = ids(nodes_of(&shown));
    assert_eq!(top.len(), 9);
    assert!(top.contains(&"p-done".to_string()));
    assert!(top.contains(&"p-gone".to_string()));
    let alpha = row(nodes_of(&shown), "p-alpha");
    assert!(ids(&alpha["children"]).contains(&"p-alpha.old".to_string()));
    assert_eq!(row(nodes_of(&shown), "p-done")["status"], "done");
}

#[test]
fn naming_a_closed_status_shows_nothing_without_include_closed() {
    let rig = portfolio();

    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "status": "done" })))),
        Vec::<String>::new()
    );
    assert_eq!(
        ids(nodes_of(
            &rig.list(json!({ "status": "done", "include_closed": true }))
        )),
        ["p-done"]
    );
    assert_eq!(
        ids(nodes_of(&rig.list(
            json!({ "status": ["abandoned", "done"], "include_closed": true, "depth": "all" })
        ))),
        ["p-done", "p-gone"]
    );
    // Flat reaches the closed child too, and only with include_closed.
    assert_eq!(
        ids(nodes_of(
            &rig.list(json!({ "flat": true, "status": "abandoned" }))
        )),
        Vec::<String>::new()
    );
    assert_eq!(
        sorted(ids(nodes_of(&rig.list(
            json!({ "flat": true, "status": "abandoned", "include_closed": true })
        )))),
        ["p-alpha.old", "p-gone"]
    );
}

#[test]
fn list_status_filter_takes_one_status_or_a_list() {
    let rig = portfolio();

    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "status": "ready" })))),
        ["p-alpha", "p-beta", "p-gamma", "p-delta", "p-eps"]
    );
    assert_eq!(
        ids(nodes_of(
            &rig.list(json!({ "status": ["in-progress", "blocked"] }))
        )),
        ["p-zeta", "p-prog"]
    );
}

#[test]
fn list_tag_filter_keeps_nodes_carrying_the_tag() {
    let rig = portfolio();

    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "tag": "devices" })))),
        ["p-alpha", "p-beta"]
    );
    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "tag": "ios" })))),
        ["p-beta", "p-gamma"]
    );
    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "tag": "no-such-tag" })))),
        Vec::<String>::new()
    );
}

#[test]
fn list_priority_filter_takes_one_priority_or_a_list_and_skips_unprioritised_nodes() {
    let rig = portfolio();

    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "priority": "medium" })))),
        ["p-beta"]
    );
    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "priority": ["high", "low"] })))),
        ["p-alpha", "p-zeta", "p-prog", "p-gamma"]
    );
    let everything_prioritised =
        rig.list(json!({ "priority": ["high", "medium", "low", "someday"] }));
    assert!(!ids(nodes_of(&everything_prioritised)).contains(&"p-eps".to_string()));
}

#[test]
fn list_blocked_on_operator_filter_keeps_or_drops_nodes_waiting_on_the_operator() {
    let rig = portfolio();

    // p-alpha waits through the task beneath it.
    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "blocked_on_operator": true })))),
        ["p-alpha", "p-zeta"]
    );
    assert_eq!(
        ids(nodes_of(&rig.list(json!({ "blocked_on_operator": false })))),
        ["p-prog", "p-beta", "p-gamma", "p-delta", "p-eps"]
    );
}

#[test]
fn list_filters_combine_with_and() {
    let rig = portfolio();

    let list = rig.list(json!({ "tag": "devices", "priority": "high", "status": "ready" }));
    assert_eq!(ids(nodes_of(&list)), ["p-alpha"]);

    let none = rig.list(json!({ "tag": "devices", "priority": "low" }));
    assert_eq!(ids(nodes_of(&none)), Vec::<String>::new());
}

#[test]
fn list_filters_apply_at_every_level_a_non_matching_child_is_dropped() {
    let rig = portfolio();

    let list = rig.list(json!({ "blocked_on_operator": true, "depth": "all" }));

    assert_eq!(ids(nodes_of(&list)), ["p-alpha", "p-zeta"]);
    let alpha = row(nodes_of(&list), "p-alpha");
    assert_eq!(ids(&alpha["children"]), ["p-alpha.ui"]);
    assert_eq!(ids(&alpha["children"][0]["children"]), ["p-alpha.ui.btn"]);

    let goals = rig.list(json!({ "grain": "goal", "depth": 1 }));
    let alpha = row(nodes_of(&goals), "p-alpha");
    assert_eq!(ids(&alpha["children"]), ["p-alpha.ui"]);
}

#[test]
fn a_root_that_fails_a_filter_is_dropped_with_its_whole_subtree() {
    let rig = portfolio();

    // Every root is a goal, so none matches and nothing beneath is offered.
    let tasks = rig.list(json!({ "grain": "task", "depth": "all" }));

    assert_eq!(ids(nodes_of(&tasks)), Vec::<String>::new());
}

#[test]
fn list_flat_returns_every_matching_node_at_any_level_with_ancestors_and_no_children() {
    let rig = portfolio();

    let list = rig.list(json!({ "flat": true }));

    let mut expected: Vec<String> = OPEN_ROOTS_IN_ORDER.iter().map(|s| s.to_string()).collect();
    expected.extend(owned(&[
        "p-alpha.ui",
        "p-alpha.ui.btn",
        "p-alpha.api",
        "p-alpha.docs",
    ]));
    assert_eq!(sorted(ids(nodes_of(&list))), sorted(expected));
    for r in nodes_of(&list).as_array().unwrap() {
        assert!(r.get("children").is_none(), "{r}");
        assert!(r["ancestors"].is_array(), "{r}");
    }
    assert_eq!(row(nodes_of(&list), "p-alpha")["ancestors"], json!([]));
    assert_eq!(
        row(nodes_of(&list), "p-alpha.ui.btn")["ancestors"],
        json!([
            { "node_id": "p-alpha", "title": "Probe p-alpha" },
            { "node_id": "p-alpha.ui", "title": "Probe p-alpha.ui" },
        ])
    );
}

#[test]
fn list_flat_ignores_depth() {
    let rig = portfolio();

    let plain = rig.list(json!({ "flat": true }));
    let zero = rig.list(json!({ "flat": true, "depth": 0 }));
    let all = rig.list(json!({ "flat": true, "depth": "all" }));

    assert_eq!(sorted(ids(nodes_of(&zero))), sorted(ids(nodes_of(&plain))));
    assert_eq!(sorted(ids(nodes_of(&all))), sorted(ids(nodes_of(&plain))));
}

#[test]
fn list_flat_grain_task_status_ready_returns_every_ready_task_and_no_goal() {
    let rig = portfolio();

    let list = rig.list(json!({ "flat": true, "grain": "task", "status": "ready" }));

    assert_eq!(
        sorted(ids(nodes_of(&list))),
        ["p-alpha.api", "p-alpha.docs"]
    );
    for r in nodes_of(&list).as_array().unwrap() {
        assert_eq!(r["grain"], "task", "{r}");
        assert_eq!(r["status"], "ready", "{r}");
        assert_eq!(
            r["ancestors"],
            json!([{ "node_id": "p-alpha", "title": "Probe p-alpha" }])
        );
    }
}

#[test]
fn list_orders_blocked_on_the_operator_first_then_priority_high_to_unprioritised() {
    let rig = portfolio();

    let list = rig.list(json!({}));

    // alpha and zeta wait on the operator (high before low); then prog (high),
    // beta (medium), gamma (low), delta (someday), eps (none).
    assert_eq!(ids(nodes_of(&list)), OPEN_ROOTS_IN_ORDER);
}

#[test]
fn list_orders_children_with_the_same_rule_at_every_level() {
    let rig = portfolio();

    let list = rig.list(json!({ "depth": 1 }));

    // ui waits on the operator through btn, so it leads its siblings.
    let alpha = row(nodes_of(&list), "p-alpha");
    assert_eq!(
        ids(&alpha["children"]),
        ["p-alpha.ui", "p-alpha.api", "p-alpha.docs"]
    );
}

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, 12, 0, 0).unwrap()
}

#[test]
fn list_orders_equal_priorities_by_latest_activity_first() {
    let rig = Rig::empty();
    for (id, job_id) in [
        ("o-old", Some("job-old")),
        ("o-new", Some("job-new")),
        ("o-none", None),
    ] {
        let extra = match job_id {
            Some(j) => format!("priority: medium\nmother_jobs: [\"{j}\"]\n"),
            None => "priority: medium\n".to_string(),
        };
        rig.put_root(id, &root_text(id, "ready", &extra));
    }
    let rig = rig.with_sources(
        FakeSources::new()
            .with_job(job("job-old").state(JobState::Succeeded).created_at(at(10)))
            .with_job(job("job-new").state(JobState::Succeeded).created_at(at(20))),
    );

    let list = rig.list(json!({}));

    assert_eq!(ids(nodes_of(&list)), ["o-new", "o-old", "o-none"]);
}

#[test]
fn siblings_tied_by_after_are_listed_with_the_earlier_one_first() {
    let rig = Rig::empty();
    rig.put_root("ao", &root_text("ao", "ready", ""));
    rig.put_task(Task::new("ao.t1"));
    // t2 has the newest activity, which alone would list it first, but it
    // comes after t1.
    rig.put_task(Task::new("ao.t2").extra("after: [\"ao.t1\"]\nmother_jobs: [\"job-t2\"]\n"));
    rig.put_task(Task::new("ao.t3"));
    let rig = rig.with_sources(
        FakeSources::new().with_job(job("job-t2").state(JobState::Running).created_at(at(20))),
    );

    let list = rig.list(json!({ "depth": 1 }));

    let ao = row(nodes_of(&list), "ao");
    assert_eq!(ids(&ao["children"]), ["ao.t1", "ao.t2", "ao.t3"]);
}

#[test]
fn list_reads_pull_request_state_only_through_the_hosts_cached_lookup() {
    let rig = portfolio();
    let url = pr_url("owner/repo", 7);

    let list = rig.list(json!({}));

    // p-alpha.api links `owner/repo#7`: the reference is canonicalised and the
    // host's cached facts for the canonical URL are asked for, nothing else.
    assert!(rig
        .sources
        .canonical_pr_calls()
        .contains(&"owner/repo#7".to_string()));
    let asked = rig.sources.pr_calls();
    assert!(asked.contains(&url), "{asked:?}");
    assert!(asked.iter().all(|u| *u == url), "{asked:?}");
    // and what the host held shows on the board.
    assert_eq!(row(nodes_of(&list), "p-alpha")["activity"]["prs_open"], 1);
}

#[test]
fn list_with_a_status_that_is_not_one_is_invalid_args_naming_the_key() {
    let rig = portfolio();

    for args in [
        json!({ "status": "nope" }),
        json!({ "status": ["ready", "nope"] }),
        json!({ "status": "in_progress" }),
    ] {
        let err = rig.err("lambert.list", args.clone());
        assert_eq!(err.code, "invalid_args", "{args}");
        assert_eq!(err.extra["key"], "status", "{args}");
    }
}

#[test]
fn list_with_a_grain_or_priority_that_is_not_one_is_invalid_args_naming_the_key() {
    let rig = portfolio();

    let err = rig.err("lambert.list", json!({ "grain": "epic" }));
    assert_eq!(err.code, "invalid_args");
    assert_eq!(err.extra["key"], "grain");

    for args in [
        json!({ "priority": "urgent" }),
        json!({ "priority": ["high", "urgent"] }),
    ] {
        let err = rig.err("lambert.list", args.clone());
        assert_eq!(err.code, "invalid_args", "{args}");
        assert_eq!(err.extra["key"], "priority", "{args}");
    }
}

#[test]
fn list_with_a_depth_that_is_neither_a_count_nor_all_is_invalid_args() {
    let rig = portfolio();

    for depth in [json!("deep"), json!(-1), json!(1.5)] {
        let err = rig.err("lambert.list", json!({ "depth": depth }));
        assert_eq!(err.code, "invalid_args", "{depth}");
        assert_eq!(err.extra["key"], "depth", "{depth}");
    }
}

// ---------------------------------------------------------------------------
// Statuses are written back on every read
// ---------------------------------------------------------------------------

fn running_job_on_client() -> FakeSources {
    FakeSources::new().with_job(
        job("job-1")
            .names_nodes(&["demo.client"])
            .state(JobState::Running),
    )
}

#[test]
fn a_list_after_a_job_appears_shows_the_task_in_progress_and_its_file_says_so() {
    let rig = Rig::board();
    untangle(&rig);
    let client = rig.abs(&child_rel("demo.client"));
    let first = rig.list(json!({ "depth": "all" }));
    assert_eq!(
        row(&row(nodes_of(&first), "demo")["children"], "demo.client")["status"],
        "ready"
    );
    assert_eq!(file_status(&client), "ready");

    let second = rig
        .call_with(
            &running_job_on_client(),
            "lambert.list",
            json!({ "depth": "all" }),
        )
        .unwrap();

    assert_eq!(
        row(&row(nodes_of(&second), "demo")["children"], "demo.client")["status"],
        "in-progress"
    );
    assert_eq!(row(nodes_of(&second), "demo")["status"], "in-progress");
    assert_eq!(file_status(&client), "in-progress");
}

#[test]
fn every_read_operation_writes_back_statuses_that_changed() {
    let args_for = |name: &str, rig: &Rig| match name {
        "lambert.list" => json!({}),
        "lambert.get" => json!({ "node_id": "demo.plain" }),
        "lambert.register" => json!({ "path": rig.abs(&child_rel("demo.plain")) }),
        _ => json!({ "node_id": "demo.server" }),
    };
    for name in [
        "lambert.list",
        "lambert.get",
        "lambert.register",
        "lambert.conflicts",
    ] {
        let rig = Rig::board();
        untangle(&rig);
        let args = args_for(name, &rig);
        let client = rig.abs(&child_rel("demo.client"));
        rig.call_with(&FakeSources::new(), name, args.clone())
            .unwrap_or_else(|e| panic!("{name} failed: {}", e.to_json()));
        assert_eq!(file_status(&client), "ready", "{name}");

        rig.call_with(&running_job_on_client(), name, args)
            .unwrap_or_else(|e| panic!("{name} failed: {}", e.to_json()));

        assert_eq!(file_status(&client), "in-progress", "{name}");
    }
}

// ---------------------------------------------------------------------------
// L5d-8: register
// ---------------------------------------------------------------------------

fn register(rig: &Rig, path: &Path) -> Result<Value, ToolError> {
    rig.call(
        "lambert.register",
        json!({ "path": path.to_str().unwrap() }),
    )
}

#[test]
fn registering_a_valid_file_answers_what_get_answers_for_that_node() {
    let rig = Rig::board();
    rig.put_root("fresh", &root_text("fresh", "ready", "priority: high\n"));

    let registered = register(&rig, &rig.abs("docs/prds/fresh.md")).expect("registers");

    assert_eq!(registered["node_id"], "fresh");
    assert_eq!(registered, rig.get("fresh"));
    assert!(registered["path"]
        .as_str()
        .unwrap()
        .ends_with("docs/prds/fresh.md"));

    let child = register(&rig, &rig.abs(&child_rel("demo.plain"))).expect("registers");
    assert_eq!(child, rig.get("demo.plain"));
}

#[test]
fn registering_accepts_a_path_relative_to_the_root() {
    let rig = Rig::board();
    rig.put_root("fresh", &root_text("fresh", "ready", ""));

    let registered = rig.ok("lambert.register", json!({ "path": "docs/prds/fresh.md" }));

    assert_eq!(registered, rig.get("fresh"));
}

#[test]
fn registering_a_valid_file_with_structural_problems_answers_the_node_with_its_problems() {
    let rig = Rig::board();
    rig.put(
        "docs/prds/wrong-name.md",
        &root_text("other-name", "ready", ""),
    );

    let registered = register(&rig, &rig.abs("docs/prds/wrong-name.md")).expect("registers");

    assert_eq!(registered["node_id"], "other-name");
    assert!(strings(&registered["problems"]).contains(&"node_id_mismatch".to_string()));
}

#[test]
fn registering_never_writes_any_file_or_history() {
    let rig = Rig::board();
    rig.put_root("fresh", &root_text("fresh", "ready", "priority: high\n"));
    let before = dir_bytes(rig.root.path());
    let history_before = rig.engine.history().recent("fresh", 100).unwrap();

    register(&rig, &rig.abs("docs/prds/fresh.md")).expect("registers");
    register(&rig, &rig.abs(&child_rel("demo.plain"))).expect("registers");

    assert_eq!(dir_bytes(rig.root.path()), before);
    assert_eq!(
        rig.engine.history().recent("fresh", 100).unwrap(),
        history_before
    );
}

#[test]
fn registering_a_path_outside_the_covered_folders_is_not_covered() {
    let rig = Rig::board();
    rig.put("notes/x.md", "---\nnode_id: x\n---\n");
    rig.put("docs/prds/sub/deep.md", &root_text("deep", "ready", ""));
    rig.put("docs/prds/readme.txt", "text\n");
    rig.put("docs/prds/.hidden.md", &root_text("hidden", "ready", ""));
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("docs/prds/outside.md");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, root_text("outside", "ready", "")).unwrap();

    let candidates = [
        rig.abs("notes/x.md"),
        rig.abs("docs/prds/sub/deep.md"),
        rig.abs("docs/prds/readme.txt"),
        rig.abs("docs/prds/.hidden.md"),
        rig.abs("notes/never-written.md"),
        outside,
    ];
    for path in candidates {
        let err = register(&rig, &path).unwrap_err();
        assert_eq!(err.code, "not_covered", "{}", path.display());
    }
}

#[test]
fn registering_a_covered_path_with_no_file_is_not_found() {
    let rig = Rig::board();

    let err = register(&rig, &rig.abs("docs/prds/ghost.md")).unwrap_err();
    assert_eq!(err.code, "not_found");

    let err = register(&rig, &rig.abs(&child_rel("demo.ghost"))).unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[test]
fn registering_a_file_with_no_front_matter_is_front_matter_invalid_with_one_problem() {
    let rig = Rig::board();
    rig.put("docs/prds/plain.md", "# Just prose\n");

    let err = register(&rig, &rig.abs("docs/prds/plain.md")).unwrap_err();

    assert_eq!(err.code, "front_matter_invalid");
    let problems = err.extra["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0]["field"], "");
    assert!(problems[0]["detail"]
        .as_str()
        .is_some_and(|d| !d.is_empty()));
}

#[test]
fn registering_a_file_whose_front_matter_never_closes_is_front_matter_invalid_with_one_problem() {
    let rig = Rig::board();
    rig.put(
        "docs/prds/open.md",
        "---\nnode_id: open\ntitle: Never closed\n",
    );

    let err = register(&rig, &rig.abs("docs/prds/open.md")).unwrap_err();

    assert_eq!(err.code, "front_matter_invalid");
    let problems = err.extra["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0]["field"], "");
    assert!(problems[0]["detail"]
        .as_str()
        .is_some_and(|d| !d.is_empty()));
}

#[test]
fn registering_a_file_with_four_faults_lists_all_four_by_field() {
    let rig = Rig::board();
    rig.put(
        "docs/prds/faulty.md",
        "---\nnode_id: faulty\ngrain: epic\nstatus: wip\nparent_id: null\n\
         priority: urgent\ncreated: 2026-12-01\nupdated: 2026-12-02\n---\n# Faulty\n",
    );

    let err = register(&rig, &rig.abs("docs/prds/faulty.md")).unwrap_err();

    assert_eq!(err.code, "front_matter_invalid");
    let problems = err.extra["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 4, "{problems:?}");
    let fields: BTreeSet<&str> = problems
        .iter()
        .map(|p| p["field"].as_str().unwrap())
        .collect();
    assert_eq!(
        fields,
        BTreeSet::from(["title", "grain", "status", "priority"])
    );
    for p in problems {
        assert!(p["detail"].as_str().is_some_and(|d| !d.is_empty()), "{p}");
    }
}

#[test]
fn registering_a_file_whose_node_id_two_files_claim_is_duplicate_node_id() {
    let rig = Rig::board();
    let dir = rig.abs(".claude/lambert/nodes/demo");
    fs::copy(dir.join("demo.plain.md"), dir.join("demo.plain-copy.md")).unwrap();

    for file in ["demo.plain.md", "demo.plain-copy.md"] {
        let err = register(&rig, &dir.join(file)).unwrap_err();

        assert_eq!(err.code, "duplicate_node_id", "{file}");
        let paths = strings(&err.extra["paths"]);
        assert_eq!(paths.len(), 2, "{file}");
        assert!(paths.iter().any(|p| p.ends_with("demo.plain.md")));
        assert!(paths.iter().any(|p| p.ends_with("demo.plain-copy.md")));
    }
}

// ---------------------------------------------------------------------------
// L5d-7: timing, over a generated repository (nothing here is committed)
// ---------------------------------------------------------------------------

const ROOTS: usize = 62;
const JOBS: usize = 2_000;

/// 62 roots of 17 nodes each (1,054 in all): per root two goals with three
/// tasks and a sub-goal with two tasks apiece, plus two tasks of the root's
/// own. Every node is open. Jobs: 2,000, of which one per task but the last
/// of each root is linked through a `Node:` line.
fn large_rig() -> Rig {
    let rig = Rig::empty();
    let priorities = ["high", "medium", "low", "someday"];
    let mut tasks: Vec<String> = Vec::new();
    for n in 0..ROOTS {
        let r = format!("r{n:02}");
        let extra = format!("priority: {}\ntags: [bulk]\n", priorities[n % 4]);
        rig.put_root(&r, &root_text(&r, "ready", &extra));
        for g in ["g1", "g2"] {
            let goal = format!("{r}.{g}");
            let sub = format!("{goal}.s");
            rig.put_node(&goal, &goal_text(&goal, "ready", ""));
            rig.put_node(&sub, &goal_text(&sub, "ready", ""));
            for t in ["a", "b", "c"] {
                rig.put_task(Task::new(&format!("{goal}.{t}")));
                tasks.push(format!("{goal}.{t}"));
            }
            for t in ["x", "y"] {
                rig.put_task(Task::new(&format!("{sub}.{t}")));
                tasks.push(format!("{sub}.{t}"));
            }
        }
        rig.put_task(Task::new(&format!("{r}.t1")));
        tasks.push(format!("{r}.t1"));
        // `t2` keeps a ready task under every root, so no root closes.
        rig.put_task(Task::new(&format!("{r}.t2")));
    }
    let states = [
        JobState::Running,
        JobState::Queued,
        JobState::Failed,
        JobState::Awaiting,
    ];
    let mut sources = FakeSources::new();
    for i in 0..JOBS {
        let created = at(1) + chrono::Duration::minutes(i as i64);
        let mut j = job(&format!("job-{i:04}")).created_at(created);
        match tasks.get(i) {
            Some(task) => j = j.names_nodes(&[task.as_str()]).state(states[i % 4]),
            None => j = j.state(JobState::Succeeded),
        }
        sources = sources.with_job(j);
    }
    rig.with_sources(sources)
}

#[test]
fn a_warm_list_over_sixty_two_roots_and_two_thousand_jobs_returns_within_a_second() {
    let rig = large_rig();
    let warm = rig.list(json!({}));
    assert_eq!(ids(nodes_of(&warm)).len(), ROOTS);

    let started = Instant::now();
    let list = rig.list(json!({}));
    let took = started.elapsed();

    assert_eq!(ids(nodes_of(&list)).len(), ROOTS);
    assert!(took < Duration::from_secs(1), "took {took:?}");
}

#[test]
fn a_warm_list_of_the_whole_tree_over_a_thousand_nodes_returns_within_two_seconds() {
    let rig = large_rig();
    let warm = rig.list(json!({}));
    assert_eq!(ids(nodes_of(&warm)).len(), ROOTS);

    let started = Instant::now();
    let list = rig.list(json!({ "depth": "all" }));
    let took = started.elapsed();

    assert_eq!(ids(nodes_of(&list)).len(), ROOTS);
    assert_eq!(count_rows(nodes_of(&list)), ROOTS * 17);
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

// ---------------------------------------------------------------------------
// L2: held tasks, started-ahead tasks and loops through goals in the answers
// ---------------------------------------------------------------------------

/// Root `cx`, goal `cx.a` and goal `cx.b`, which comes after it.
fn waiting_rig() -> Rig {
    let rig = Rig::empty();
    rig.put_root("cx", &root_text("cx", "ready", ""));
    rig.put_node("cx.a", &goal_text("cx.a", "ready", ""));
    rig.put_node("cx.b", &goal_text("cx.b", "ready", "after: [\"cx.a\"]\n"));
    rig
}

#[test]
fn get_and_list_say_what_holds_a_task_and_what_another_has_started_ahead_of() {
    let rig = waiting_rig();
    rig.put_task(Task::new("cx.a.a1").creates(&["Widget::new"]));
    rig.put_task(Task::new("cx.b.held").uses(&["Widget::new"]));
    rig.put_task(Task::new("cx.b.free"));

    let list = rig.list(json!({ "flat": true }));
    let nodes = nodes_of(&list);

    for held in [row(nodes, "cx.b.held").clone(), rig.get("cx.b.held")] {
        assert_eq!(held["status"], "blocked", "{held}");
        assert_eq!(held["held_by"][0]["node_id"], "cx.a.a1", "{held}");
        assert_eq!(held["held_by"][0]["names"], json!(["Widget::new"]));
        assert!(held.get("ahead_of").is_none(), "{held}");
    }
    for free in [row(nodes, "cx.b.free").clone(), rig.get("cx.b.free")] {
        assert_eq!(free["status"], "ready", "{free}");
        assert_eq!(free["ahead_of"], json!(["cx.a"]), "{free}");
        assert_eq!(free["ahead_note"], "started ahead of goal cx.a");
        assert!(free.get("held_by").is_none(), "{free}");
    }
    assert!(row(nodes, "cx.a.a1").get("ahead_note").is_none());
}

#[test]
fn list_and_get_finish_over_a_loop_through_goals_and_report_it() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rig = waiting_rig();
        rig.put_task(Task::new("cx.a.a1").extra("after: [\"cx.b.b1\"]\n"));
        rig.put_task(Task::new("cx.b.b1"));
        let list = rig.list(json!({ "flat": true }));
        let got = rig.get("cx.b.b1");
        let _ = tx.send((list, got));
    });
    let (list, got) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the reads did not finish over a loop of waits");
    let nodes = nodes_of(&list);

    for (id, looped) in [
        ("cx.b", true),
        ("cx.a.a1", true),
        ("cx.a", false),
        ("cx.b.b1", false),
    ] {
        let problems = strings(&row(nodes, id)["problems"]);
        assert_eq!(
            problems.contains(&"after_cycle".to_string()),
            looped,
            "{id}: {problems:?}"
        );
    }
    assert_ne!(got["status"], "ready", "{got}");
    assert_ne!(row(nodes, "cx.a.a1")["status"], "ready");
}
