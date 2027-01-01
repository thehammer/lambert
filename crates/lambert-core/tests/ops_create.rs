//! `lambert.node_create` (L6a), stated as tests: a child node under a parent,
//! or a root node from a PRD file that has no front matter yet. Everything
//! goes through `ops::call` over a temp lambert root, a temp state dir, a
//! fixed clock and a scripted `FakeSources`.
//!
//! The standard tree (`Rig::cx`) is the root goal `cx`, its goal `cx.core`
//! (both with a committed approach), the tasks `cx.core.b` (ready) and
//! `cx.core.a` (blocked: it comes `after` `cx.core.b`), and the childless goal
//! `cx.other` (no approach). Tests that need more write their own files.
//!
//! Facts the tests lean on:
//!
//! - Chicago is UTC-6 in December, so the clock's `2026-12-23T03:00:00Z` is
//!   `2026-12-22T21:00:00-06:00`, and "today" is `2026-12-22`.
//! - Every refusal writes nothing: no node file and no history line. The
//!   `refused` helper checks that on every refusal test.
//! - Status write-back is edge-triggered and first sight only records, so a
//!   create may rewrite only the `status:` line of a file that already
//!   existed, never any other byte of it.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use common::{job, FakeSources, JobFactsExt};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::gate::MAX_PRODUCTION_FILES;
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::sources::{DocPrint, JobFacts, JobState, LinkSources, PrFacts};
use lambert_core::validate::{split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

const TODAY: &str = "2026-12-22";
const NOW_RFC3339: &str = "2026-12-22T21:00:00-06:00";
const CREATE: &str = "lambert.node_create";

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

    /// A temp root with a place for root nodes and nothing in it.
    fn empty() -> Rig {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("docs/prds")).unwrap();
        Rig::over(root)
    }

    /// The standard tree, described in the module docs.
    fn cx() -> Rig {
        let rig = Rig::empty();
        rig.put_root(
            "cx",
            &goal_text("cx", None, "ready", &approach_block(&[], &[])),
        );
        rig.put_node(
            "cx.core",
            &goal_text(
                "cx.core",
                Some("cx"),
                "ready",
                &approach_block(&[], &["cx"]),
            ),
        );
        rig.put_node("cx.core.b", &Task::new("cx.core.b").text());
        rig.put_node(
            "cx.core.a",
            &Task::new("cx.core.a")
                .status("blocked")
                .after(&["cx.core.b"])
                .text(),
        );
        rig.put_node(
            "cx.other",
            &goal_text("cx.other", Some("cx"), "framing", ""),
        );
        rig
    }

    fn with_sources(mut self, sources: FakeSources) -> Rig {
        self.sources = sources;
        self
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        self.put_bytes(rel, text.as_bytes());
    }

    fn put_bytes(&self, rel: &str, bytes: &[u8]) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn put_root(&self, id: &str, text: &str) {
        self.put(&format!("docs/prds/{id}.md"), text);
    }

    fn put_node(&self, id: &str, text: &str) {
        self.put(&child_rel(id), text);
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        call(
            &self.engine,
            &self.sources,
            name,
            &args,
            OpContext {
                by: "tester",
                now: now(),
            },
        )
    }

    fn ok(&self, name: &str, args: Value) -> Value {
        self.call(name, args)
            .unwrap_or_else(|e| panic!("{name} failed: {}", e.to_json()))
    }

    fn create(&self, args: Value) -> Value {
        self.ok(CREATE, args)
    }

    fn get(&self, node_id: &str) -> Value {
        self.ok("lambert.get", json!({ "node_id": node_id }))
    }

    /// Every file under the root, by relative path.
    fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, base, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap().to_string_lossy();
                    out.insert(rel.into_owned(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.root.path(), self.root.path(), &mut out);
        out
    }

    /// The raw text of `history.jsonl`, empty when nothing was ever logged.
    fn history_text(&self) -> String {
        fs::read_to_string(self.engine.history().path()).unwrap_or_default()
    }

    /// Run `args` and expect the refusal `code`, checking that no file under
    /// the root and no history line changed.
    fn refused(&self, args: Value, code: &str) -> ToolError {
        let files = self.snapshot();
        let history = self.history_text();
        let err = match self.call(CREATE, args.clone()) {
            Ok(v) => panic!("{args} should have been refused with {code}, answered {v}"),
            Err(e) => e,
        };
        assert_eq!(err.code, code, "{args}: {}", err.to_json());
        assert!(
            self.snapshot() == files,
            "a refusal must not change any file ({args})"
        );
        assert_eq!(
            self.history_text(),
            history,
            "a refusal must not write history ({args})"
        );
        err
    }
}

fn child_rel(id: &str) -> String {
    let root_id = id.split('.').next().unwrap();
    format!(".claude/lambert/nodes/{root_id}/{id}.md")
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

fn front(id: &str, grain: &str, status: &str, parent: Option<&str>, extra: &str) -> String {
    let parent = parent.unwrap_or("null");
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

fn goal_text(id: &str, parent: Option<&str>, status: &str, extra: &str) -> String {
    front(id, "goal", status, parent, extra)
}

fn approach_block(touches: &[&str], read: &[&str]) -> String {
    format!(
        "approach:\n  summary: Frame the probe work.\n  commits_to: [one pass]\n  touches: {}\n  \
         interfaces:\n    changes: []\n    uses: []\n  constraints_read: {}\n  \
         committed_at: 2026-12-05\n",
        flow(touches),
        flow(read)
    )
}

/// A task with its own approach (touching `src/<id>.rs` unless told
/// otherwise) and a done-when; the parent comes from the id.
struct Task {
    id: String,
    status: String,
    touches: Vec<String>,
    after: Vec<String>,
}

impl Task {
    fn new(id: &str) -> Task {
        Task {
            id: id.to_string(),
            status: "ready".to_string(),
            touches: vec![format!("src/{id}.rs")],
            after: Vec::new(),
        }
    }

    fn status(mut self, status: &str) -> Task {
        self.status = status.to_string();
        self
    }

    fn touches(mut self, touches: &[&str]) -> Task {
        self.touches = touches.iter().map(|s| s.to_string()).collect();
        self
    }

    fn after(mut self, after: &[&str]) -> Task {
        self.after = after.iter().map(|s| s.to_string()).collect();
        self
    }

    fn text(&self) -> String {
        let (parent, _) = self.id.rsplit_once('.').unwrap();
        let touches: Vec<&str> = self.touches.iter().map(String::as_str).collect();
        let after: Vec<&str> = self.after.iter().map(String::as_str).collect();
        let after = if after.is_empty() {
            String::new()
        } else {
            format!("after: {}\n", flow(&after))
        };
        let extra = format!(
            "{after}approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
             touches: {}\n  interfaces:\n    changes: []\n    uses: []\n  \
             constraints_read: [cx]\n  committed_at: 2026-12-05\n\
             done_when: The probe is done.\n",
            flow(&touches)
        );
        front(&self.id, "task", &self.status, Some(parent), &extra)
    }
}

// ---------------------------------------------------------------------------
// Argument builders and answer readers
// ---------------------------------------------------------------------------

/// Arguments for a valid task: passes the gate, touches `src/<id>.rs`.
fn task_args(parent: &str, id: &str) -> Value {
    json!({
        "parent_id": parent,
        "node_id": id,
        "title": format!("New {id}"),
        "grain": "task",
        "approach": {
            "summary": "Do the new work in one pass.",
            "commits_to": ["one pass"],
            "touches": [format!("src/{id}.rs")],
        },
        "done_when": "The new work is done.",
    })
}

fn goal_args(parent: &str, id: &str) -> Value {
    json!({
        "parent_id": parent,
        "node_id": id,
        "title": format!("New {id}"),
        "grain": "goal",
    })
}

fn with(mut args: Value, key: &str, value: Value) -> Value {
    args[key] = value;
    args
}

fn without(mut args: Value, key: &str) -> Value {
    args.as_object_mut().unwrap().remove(key);
    args
}

fn with_approach(mut args: Value, key: &str, value: Value) -> Value {
    args["approach"][key] = value;
    args
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["node_id"].as_str().unwrap().to_string())
        .collect()
}

fn failed_tests(err: &ToolError) -> BTreeSet<String> {
    err.extra["failed"]
        .as_array()
        .unwrap_or_else(|| panic!("no `failed` list: {}", err.to_json()))
        .iter()
        .map(|f| f["test"].as_str().unwrap().to_string())
        .collect()
}

fn failed_detail(err: &ToolError, test: &str) -> String {
    err.extra["failed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["test"] == test)
        .unwrap_or_else(|| panic!("{test} did not fail: {}", err.to_json()))["detail"]
        .as_str()
        .unwrap()
        .to_string()
}

fn front_matter(bytes: &[u8]) -> serde_yaml::Value {
    let Split::Block {
        fm_start, fm_end, ..
    } = split(bytes)
    else {
        panic!("no front matter in {}", String::from_utf8_lossy(bytes));
    };
    serde_yaml::from_slice(&bytes[fm_start..fm_end]).unwrap()
}

fn file_front_matter(path: &Path) -> serde_yaml::Value {
    front_matter(&fs::read(path).unwrap())
}

/// What follows the closing `---` of the front matter.
fn body_of(bytes: &[u8]) -> String {
    let Split::Block { body_start, .. } = split(bytes) else {
        panic!("no front matter in {}", String::from_utf8_lossy(bytes));
    };
    String::from_utf8(bytes[body_start..].to_vec()).unwrap()
}

fn created_path(answer: &Value) -> PathBuf {
    PathBuf::from(answer["path"].as_str().unwrap())
}

/// A pre-existing file with its `status:` line removed: a create may let the
/// engine rewrite that line and nothing else.
fn without_status_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| !l.starts_with("status:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// After a successful create: exactly one new file, and every pre-existing
/// file the same apart from a `status:` line.
fn assert_only_created(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
    new_rel: &str,
) {
    let added: Vec<&String> = after.keys().filter(|k| !before.contains_key(*k)).collect();
    assert_eq!(added, [new_rel], "exactly the new node file appears");
    for (rel, bytes) in before {
        let now = after.get(rel).unwrap_or_else(|| panic!("{rel} vanished"));
        assert_eq!(
            without_status_line(bytes),
            without_status_line(now),
            "{rel} changed beyond its status line"
        );
    }
}

// ---------------------------------------------------------------------------
// Child form: the created file and the answer
// ---------------------------------------------------------------------------

#[test]
fn a_created_childs_file_is_at_the_path_the_answer_and_get_report_and_starts_with_front_matter() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let path = created_path(&answer);
    assert!(path.is_absolute() && path.is_file(), "{}", path.display());
    assert_eq!(rig.get("cx.core.fresh")["path"], answer["path"]);
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"---\n"), "starts with front matter");
    assert!(matches!(split(&bytes), Split::Block { .. }));
    let fm = file_front_matter(&path);
    assert_eq!(fm["node_id"], "cx.core.fresh");
    assert_eq!(fm["parent_id"], "cx.core");
    assert_eq!(fm["grain"], "task");
}

#[test]
fn the_body_after_the_front_matter_is_the_title_heading_a_blank_line_and_the_given_body() {
    let rig = Rig::cx();
    let args = with(
        goal_args("cx.core", "cx.core.with-body"),
        "body",
        json!("First line.\nSecond line."),
    );

    let answer = rig.create(args);

    let bytes = fs::read(created_path(&answer)).unwrap();
    assert_eq!(
        body_of(&bytes),
        "# New cx.core.with-body\n\nFirst line.\nSecond line.\n"
    );
}

#[test]
fn without_a_body_the_file_holds_only_the_title_heading() {
    let rig = Rig::cx();

    let answer = rig.create(goal_args("cx.core", "cx.core.bare"));

    let bytes = fs::read(created_path(&answer)).unwrap();
    assert_eq!(body_of(&bytes), "# New cx.core.bare\n");
}

#[test]
fn the_answer_is_the_node_as_get_returns_it_plus_changed_true() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let mut expected = rig.get("cx.core.fresh");
    expected["changed"] = json!(true);
    assert_eq!(answer, expected);
    assert_eq!(answer["node_id"], "cx.core.fresh");
    assert_eq!(answer["title"], "New cx.core.fresh");
    assert_eq!(answer["parent_id"], "cx.core");
}

#[test]
fn the_answers_history_has_one_line_with_the_clock_the_caller_and_a_change() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let history = answer["history"].as_array().unwrap();
    assert_eq!(history.len(), 1, "{answer}");
    assert_eq!(history[0]["at"], NOW_RFC3339);
    assert_eq!(history[0]["by"], "tester");
    assert_eq!(history[0]["node_id"], "cx.core.fresh");
    assert!(
        !history[0]["change"].as_str().unwrap().is_empty(),
        "{answer}"
    );
    assert_eq!(rig.get("cx.core.fresh")["history"], answer["history"]);
}

#[test]
fn created_and_updated_are_the_clocks_chicago_date() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    assert_eq!(answer["created"], TODAY);
    assert_eq!(answer["updated"], TODAY);
    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["created"], TODAY);
    assert_eq!(fm["updated"], TODAY);
}

#[test]
fn a_created_child_has_no_lineage() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    // `lambert.get` spells an absent lineage as `null`; the answer is its twin.
    assert!(answer["lineage"].is_null(), "{answer}");
    let bytes = fs::read(created_path(&answer)).unwrap();
    assert!(file_front_matter(&created_path(&answer))
        .get("lineage")
        .is_none());
    assert!(!String::from_utf8_lossy(&bytes).contains("lineage"));
}

#[test]
fn a_child_create_adds_one_file_and_leaves_every_other_file_as_it_was_apart_from_status_lines() {
    let rig = Rig::cx();
    // A first call, so write-back has a memory of every status.
    rig.get("cx");
    let before = rig.snapshot();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let after = rig.snapshot();
    assert_only_created(&before, &after, &child_rel("cx.core.fresh"));
    assert_eq!(created_path(&answer), rig.abs(&child_rel("cx.core.fresh")));
}

#[test]
fn optional_fields_are_written_as_given() {
    let rig = Rig::cx();
    let args = with(
        with(
            with(
                goal_args("cx.core", "cx.core.rich"),
                "framer_mode",
                json!("pick_and_record"),
            ),
            "blocked_on",
            json!(["operator"]),
        ),
        "blocked_reason",
        json!("Waiting on a decision."),
    );

    let answer = rig.create(args);

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["framer_mode"], "pick_and_record");
    assert_eq!(fm["blocked_on"][0], "operator");
    assert_eq!(fm["blocked_reason"], "Waiting on a decision.");
    assert_eq!(answer["framer_mode"], "pick_and_record");
}

// ---------------------------------------------------------------------------
// Child form: approach, committed_at, constraints_read
// ---------------------------------------------------------------------------

#[test]
fn an_approach_with_a_summary_and_no_committed_at_is_committed_now() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["approach"]["committed_at"], NOW_RFC3339);
    assert_eq!(answer["approach"]["committed_at"], NOW_RFC3339);
    assert_eq!(fm["approach"]["summary"], "Do the new work in one pass.");
    assert_eq!(fm["approach"]["touches"][0], "src/cx.core.fresh.rs");
}

#[test]
fn a_given_committed_at_date_is_kept() {
    let rig = Rig::cx();
    let args = with_approach(
        task_args("cx.core", "cx.core.fresh"),
        "committed_at",
        json!("2026-12-01"),
    );

    let answer = rig.create(args);

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["approach"]["committed_at"], "2026-12-01");
}

#[test]
fn a_given_committed_at_time_is_kept() {
    let rig = Rig::cx();
    let args = with_approach(
        task_args("cx.core", "cx.core.fresh"),
        "committed_at",
        json!("2026-12-01T10:30:00-06:00"),
    );

    let answer = rig.create(args);

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["approach"]["committed_at"], "2026-12-01T10:30:00-06:00");
}

#[test]
fn a_goal_may_carry_an_approach_and_it_is_committed_now_too() {
    let rig = Rig::cx();
    let args = with(
        goal_args("cx.other", "cx.other.sub"),
        "approach",
        json!({ "summary": "Frame it in two passes.", "touches": [] }),
    );

    let answer = rig.create(args);

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(fm["approach"]["committed_at"], NOW_RFC3339);
}

#[test]
fn absent_constraints_read_defaults_to_committed_siblings_then_the_parent_and_its_ancestors() {
    let rig = Rig::cx();
    // `cx.core` has the tasks b and a (both with an approach, a after b) and
    // no sibling without one yet; add a goal sibling that has none.
    rig.put_node(
        "cx.core.nogo",
        &goal_text("cx.core.nogo", Some("cx.core"), "framing", ""),
    );
    let displayed =
        ids(&rig.ok("lambert.get", json!({ "node_id": "cx.core", "depth": 1 }))["children"]);
    let expected: Vec<String> = displayed
        .into_iter()
        .filter(|id| id != "cx.core.nogo")
        .chain(["cx.core".to_string(), "cx".to_string()])
        .collect();
    assert_eq!(expected.len(), 4, "two siblings, the parent and the root");

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(
        strings(&json!(fm["approach"]["constraints_read"])),
        expected
    );
    assert_eq!(
        strings(&answer["approach"]["constraints_read"]),
        expected,
        "the answer shows the same list"
    );
}

#[test]
fn the_default_constraints_read_follows_display_order_not_file_name_order() {
    let rig = Rig::cx();
    // `cx.core.a` comes after `cx.core.b`, so the board shows b first.
    let shown =
        ids(&rig.ok("lambert.get", json!({ "node_id": "cx.core", "depth": 1 }))["children"]);
    assert_eq!(shown, ["cx.core.b", "cx.core.a"]);

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    assert_eq!(
        strings(&answer["approach"]["constraints_read"]),
        ["cx.core.b", "cx.core.a", "cx.core", "cx"]
    );
}

#[test]
fn the_default_constraints_read_skips_an_ancestor_with_no_committed_approach_and_lists_each_id_once(
) {
    let rig = Rig::cx();

    // `cx.other` has no approach and no siblings with one besides `cx.core`.
    let answer = rig.create(task_args("cx.other", "cx.other.fresh"));

    // Siblings of the new child: none. Parent: no approach. Root: has one.
    assert_eq!(strings(&answer["approach"]["constraints_read"]), ["cx"]);
}

#[test]
fn an_explicit_constraints_read_is_kept_as_given() {
    let rig = Rig::cx();
    let args = with_approach(
        task_args("cx.core", "cx.core.fresh"),
        "constraints_read",
        json!(["cx"]),
    );

    let answer = rig.create(args);

    assert_eq!(strings(&answer["approach"]["constraints_read"]), ["cx"]);
}

#[test]
fn an_explicit_empty_constraints_read_stays_empty() {
    let rig = Rig::cx();
    let args = with_approach(
        task_args("cx.core", "cx.core.fresh"),
        "constraints_read",
        json!([]),
    );

    let answer = rig.create(args);

    assert_eq!(strings(&answer["approach"]["constraints_read"]).len(), 0);
    let fm = file_front_matter(&created_path(&answer));
    assert_eq!(
        fm["approach"]["constraints_read"]
            .as_sequence()
            .unwrap()
            .len(),
        0
    );
}

// ---------------------------------------------------------------------------
// Child form: initial status
// ---------------------------------------------------------------------------

#[test]
fn a_created_goal_starts_in_framing() {
    let rig = Rig::cx();

    let answer = rig.create(goal_args("cx.core", "cx.core.sub"));

    assert_eq!(answer["status"], "framing");
    assert_eq!(
        file_front_matter(&created_path(&answer))["status"],
        "framing"
    );
    assert!(answer.get("status_changed").is_none(), "{answer}");
}

#[test]
fn a_created_task_with_nothing_in_its_way_starts_ready() {
    let rig = Rig::cx();

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    assert_eq!(answer["status"], "ready");
    assert_eq!(file_front_matter(&created_path(&answer))["status"], "ready");
    assert!(answer.get("status_changed").is_none(), "{answer}");
}

#[test]
fn a_created_task_after_an_unfinished_sibling_starts_blocked() {
    let rig = Rig::cx();
    let args = with(
        task_args("cx.core", "cx.core.fresh"),
        "after",
        json!(["cx.core.b"]),
    );

    let answer = rig.create(args);

    assert_eq!(answer["status"], "blocked");
    assert_eq!(
        file_front_matter(&created_path(&answer))["status"],
        "blocked"
    );
    assert_eq!(
        file_front_matter(&created_path(&answer))["after"][0],
        "cx.core.b"
    );
    assert!(answer.get("status_changed").is_none(), "{answer}");
}

#[test]
fn a_created_task_after_a_done_sibling_starts_ready() {
    // A task is done when its job succeeded (a declared `done` is not enough).
    let b = Task::new("cx.core.b")
        .status("done")
        .text()
        .replace("created:", "mother_jobs: [\"job-b\"]\ncreated:");
    let rig = Rig::cx().with_sources(
        FakeSources::new().with_job(
            job("job-b")
                .state(JobState::Succeeded)
                .names_nodes(&["cx.core.b"]),
        ),
    );
    rig.put_node("cx.core.b", &b);
    assert_eq!(rig.get("cx.core.b")["status"], "done");
    let args = with(
        task_args("cx.core", "cx.core.fresh"),
        "after",
        json!(["cx.core.b"]),
    );

    let answer = rig.create(args);

    assert_eq!(answer["status"], "ready");
    assert!(answer.get("status_changed").is_none(), "{answer}");
}

#[test]
fn a_created_task_sharing_a_touched_file_with_a_sibling_starts_blocked_by_the_file_conflict() {
    let rig = Rig::cx();
    rig.put_node(
        "cx.core.b",
        &Task::new("cx.core.b").touches(&["src/shared.rs"]).text(),
    );
    let args = with_approach(
        task_args("cx.core", "cx.core.fresh"),
        "touches",
        json!(["src/shared.rs"]),
    );

    let answer = rig.create(args);

    assert_eq!(answer["status"], "blocked", "{answer}");
    assert_eq!(
        file_front_matter(&created_path(&answer))["status"],
        "blocked"
    );
    assert!(answer.get("status_changed").is_none(), "{answer}");
}

#[test]
fn the_first_child_of_a_childless_goal_makes_the_goals_status_follow_its_children() {
    let rig = Rig::cx();
    assert_eq!(rig.get("cx.other")["status"], "framing");

    rig.create(task_args("cx.other", "cx.other.fresh"));

    assert_eq!(rig.get("cx.other")["status"], "ready");
}

// ---------------------------------------------------------------------------
// Child form: refusals
// ---------------------------------------------------------------------------

#[test]
fn a_child_under_a_missing_parent_is_refused_as_parent_not_found() {
    let rig = Rig::cx();

    rig.refused(task_args("cx.ghost", "cx.ghost.fresh"), "parent_not_found");
}

#[test]
fn a_child_under_a_task_is_refused_as_parent_is_task() {
    let rig = Rig::cx();

    rig.refused(task_args("cx.core.b", "cx.core.b.fresh"), "parent_is_task");
}

#[test]
fn a_child_under_a_parent_with_a_live_job_is_refused_as_parent_has_live_job() {
    for state in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let rig = Rig::cx().with_sources(
            FakeSources::new().with_job(job("job-1").state(state).names_nodes(&["cx.core"])),
        );

        rig.refused(task_args("cx.core", "cx.core.fresh"), "parent_has_live_job");
    }
}

#[test]
fn a_parent_whose_jobs_have_all_finished_takes_a_child() {
    for state in [JobState::Succeeded, JobState::Failed, JobState::Cancelled] {
        let rig = Rig::cx().with_sources(
            FakeSources::new().with_job(job("job-1").state(state).names_nodes(&["cx.core"])),
        );

        let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

        assert_eq!(answer["changed"], true);
    }
}

#[test]
fn a_live_job_on_another_node_does_not_stop_a_child_under_this_parent() {
    let rig = Rig::cx().with_sources(
        FakeSources::new().with_job(
            job("job-1")
                .state(JobState::Running)
                .names_nodes(&["cx.core.b"]),
        ),
    );

    let answer = rig.create(task_args("cx.core", "cx.core.fresh"));

    assert_eq!(answer["changed"], true);
}

#[test]
fn an_id_outside_the_parents_tree_is_refused_as_id_not_in_tree() {
    let rig = Rig::cx();

    for id in ["zzz.fresh", "cxx.fresh", "cx-fresh.core"] {
        rig.refused(task_args("cx.core", id), "id_not_in_tree");
    }
}

#[test]
fn an_id_already_in_use_is_refused_as_duplicate_node_id() {
    let rig = Rig::cx();

    let err = rig.refused(task_args("cx.core", "cx.core.b"), "duplicate_node_id");

    assert!(err.to_json()["detail"]
        .as_str()
        .unwrap()
        .contains("cx.core.b"));
}

#[test]
fn an_id_claimed_by_two_files_is_refused_as_duplicate_node_id_and_no_file_changes() {
    let rig = Rig::cx();
    rig.put(
        ".claude/lambert/nodes/cx/cx.core.twin-copy.md",
        &Task::new("cx.core.twin").text(),
    );
    rig.put(
        ".claude/lambert/nodes/cx/cx.core.twin.md",
        &Task::new("cx.core.twin").text(),
    );

    rig.refused(task_args("cx.core", "cx.core.twin"), "duplicate_node_id");
}

/// The standard tree plus tasks and goals elsewhere: `cx.other.t`,
/// `cx.other.sub` (holding `cx.other.sub.t`) and a second root with a task.
fn cx_with_other_work() -> Rig {
    let rig = Rig::cx();
    rig.put_node("cx.other.t", &Task::new("cx.other.t").text());
    rig.put_node(
        "cx.other.sub",
        &goal_text("cx.other.sub", Some("cx.other"), "framing", ""),
    );
    rig.put_node("cx.other.sub.t", &Task::new("cx.other.sub.t").text());
    rig.put_root("elsewhere", &goal_text("elsewhere", None, "framing", ""));
    rig.put_node("elsewhere.t", &Task::new("elsewhere.t").text());
    rig
}

#[test]
fn a_created_node_may_come_after_a_task_of_another_goal_and_the_task_waits_for_it() {
    for target in ["cx.other.t", "cx.other.sub.t"] {
        let rig = cx_with_other_work();
        let args = with(
            task_args("cx.core", "cx.core.fresh"),
            "after",
            json!([target]),
        );

        let answer = rig.create(args);

        assert_eq!(answer["status"], "blocked", "{target}: {answer}");
        assert_eq!(strings(&answer["blocked_on"]), [target]);
        assert_eq!(answer["problems"], json!([]), "{target}");
        assert_eq!(
            file_front_matter(&created_path(&answer))["after"][0],
            target
        );
    }
}

#[test]
fn a_created_node_may_come_after_a_sibling_goal_and_a_task_elsewhere() {
    let rig = cx_with_other_work();

    let answer = rig.create(with(
        goal_args("cx", "cx.fresh"),
        "after",
        json!(["cx.core", "cx.other.t"]),
    ));

    assert_eq!(answer["problems"], json!([]), "{answer}");
}

#[test]
fn an_after_that_may_not_be_named_is_refused_as_invalid_args_saying_what_is_allowed() {
    let rig = cx_with_other_work();

    // Itself, its parent, its root, another root and that root's task, a goal
    // that is not a sibling (at either depth), and a node that does not exist.
    for after in [
        "cx.core.fresh",
        "cx.core",
        "cx",
        "elsewhere",
        "elsewhere.t",
        "cx.other",
        "cx.other.sub",
        "cx.core.ghost",
    ] {
        let args = with(
            task_args("cx.core", "cx.core.fresh"),
            "after",
            json!([after]),
        );
        let err = rig.refused(args, "invalid_args").to_json();
        assert_eq!(err["problem"], "after_not_sibling", "{after}: {err}");
        let detail = err["detail"].as_str().unwrap();
        assert!(
            detail.contains("sibling") && detail.contains("task"),
            "{after}: {detail}"
        );
    }
}

#[test]
fn one_bad_after_entry_among_good_ones_refuses_the_whole_create() {
    let rig = cx_with_other_work();
    let args = with(
        task_args("cx.core", "cx.core.fresh"),
        "after",
        json!(["cx.core.b", "cx.other.t", "cx.other"]),
    );

    let err = rig.refused(args, "invalid_args");

    assert_eq!(err.to_json()["problem"], "after_not_sibling");
}

#[test]
fn an_unknown_argument_key_is_refused_as_invalid_args() {
    let rig = Rig::cx();

    for key in ["colour", "node_status", "lineage"] {
        rig.refused(
            with(task_args("cx.core", "cx.core.fresh"), key, json!("x")),
            "invalid_args",
        );
    }
}

#[test]
fn a_malformed_child_request_is_refused_as_invalid_args() {
    let rig = Rig::cx();
    let ok = || task_args("cx.core", "cx.core.fresh");

    let bad = [
        without(ok(), "title"),
        with(ok(), "title", json!("")),
        with(ok(), "title", json!("two\nlines")),
        without(ok(), "grain"),
        with(ok(), "grain", json!("epic")),
        without(ok(), "node_id"),
        with(ok(), "node_id", json!("fresh")),
        with(ok(), "node_id", json!("cx.Core.Fresh")),
        with(ok(), "node_id", json!("cx.core.")),
        without(ok(), "parent_id"),
        with(ok(), "framer_mode", json!("shout")),
        with_approach(ok(), "committed_at", json!("last tuesday")),
    ];
    for args in bad {
        rig.refused(args, "invalid_args");
    }
}

#[test]
fn child_refusals_are_checked_in_the_order_invalid_args_parent_not_found_parent_is_task_live_job_id_duplicate_after_gate(
) {
    // invalid_args beats parent_not_found.
    let rig = Rig::cx();
    rig.refused(
        without(task_args("cx.ghost", "cx.ghost.x"), "title"),
        "invalid_args",
    );

    // parent_not_found beats id_not_in_tree.
    rig.refused(task_args("cx.ghost", "zzz.x"), "parent_not_found");

    // parent_is_task beats id_not_in_tree.
    rig.refused(task_args("cx.core.b", "zzz.x"), "parent_is_task");

    // parent_is_task beats parent_has_live_job.
    let busy = Rig::cx().with_sources(
        FakeSources::new().with_job(
            job("job-1")
                .state(JobState::Running)
                .names_nodes(&["cx.core.b", "cx.core"]),
        ),
    );
    busy.refused(task_args("cx.core.b", "cx.core.b.x"), "parent_is_task");

    // parent_has_live_job beats id_not_in_tree.
    busy.refused(task_args("cx.core", "zzz.x"), "parent_has_live_job");

    // id_not_in_tree beats duplicate_node_id.
    let two_roots = Rig::cx();
    two_roots.put_root("elsewhere", &goal_text("elsewhere", None, "framing", ""));
    two_roots.put_node(
        "elsewhere.x",
        &goal_text("elsewhere.x", Some("elsewhere"), "framing", ""),
    );
    two_roots.refused(task_args("cx.core", "elsewhere.x"), "id_not_in_tree");

    // duplicate_node_id beats a bad `after`.
    let args = with(
        task_args("cx.core", "cx.core.b"),
        "after",
        json!(["cx.other"]),
    );
    rig.refused(args, "duplicate_node_id");

    // A bad `after` beats not_trivial.
    let args = with(
        without(task_args("cx.core", "cx.core.fresh"), "approach"),
        "after",
        json!(["cx.other"]),
    );
    rig.refused(args, "invalid_args");
}

#[test]
fn a_child_under_a_task_with_a_bad_id_is_refused_as_parent_is_task_not_id_not_in_tree() {
    let rig = Rig::cx();

    let err = rig.refused(task_args("cx.core.b", "zzz.bad"), "parent_is_task");

    assert_ne!(err.code, "id_not_in_tree");
}

// ---------------------------------------------------------------------------
// Child form: the trivial gate
// ---------------------------------------------------------------------------

#[test]
fn a_task_without_an_approach_summary_is_not_trivial() {
    let rig = Rig::cx();

    for approach in [
        json!({ "touches": ["src/x.rs"] }),
        json!({ "summary": "", "touches": ["src/x.rs"] }),
        json!({ "summary": "   ", "touches": ["src/x.rs"] }),
    ] {
        let err = rig.refused(
            with(task_args("cx.core", "cx.core.fresh"), "approach", approach),
            "not_trivial",
        );
        assert_eq!(
            failed_tests(&err),
            BTreeSet::from(["approach_committed".to_string()])
        );
    }
}

#[test]
fn a_task_without_any_approach_is_not_trivial_and_fails_approach_and_touches() {
    let rig = Rig::cx();

    let err = rig.refused(
        without(task_args("cx.core", "cx.core.fresh"), "approach"),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from([
            "approach_committed".to_string(),
            "touches_count".to_string()
        ])
    );
}

#[test]
fn a_task_touching_no_files_is_not_trivial() {
    let rig = Rig::cx();

    let err = rig.refused(
        with_approach(task_args("cx.core", "cx.core.fresh"), "touches", json!([])),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["touches_count".to_string()])
    );
}

#[test]
fn a_task_touching_more_files_than_the_limit_is_not_trivial_and_the_detail_states_the_limit() {
    let rig = Rig::cx();
    let files: Vec<String> = (0..=MAX_PRODUCTION_FILES)
        .map(|i| format!("src/f{i}.rs"))
        .collect();

    let err = rig.refused(
        with_approach(
            task_args("cx.core", "cx.core.fresh"),
            "touches",
            json!(files),
        ),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["touches_count".to_string()])
    );
    let detail = failed_detail(&err, "touches_count");
    assert!(
        detail.contains(&MAX_PRODUCTION_FILES.to_string()),
        "{detail}"
    );
    assert!(
        detail.contains(&(MAX_PRODUCTION_FILES + 1).to_string()),
        "{detail}"
    );
}

#[test]
fn a_task_may_touch_between_one_and_the_limit_files() {
    let rig = Rig::cx();

    for n in 1..=MAX_PRODUCTION_FILES {
        let files: Vec<String> = (0..n).map(|i| format!("src/t{n}-{i}.rs")).collect();
        let answer = rig.create(with_approach(
            task_args("cx.core", &format!("cx.core.t{n}")),
            "touches",
            json!(files),
        ));
        assert_eq!(answer["changed"], true, "{n} files");
    }
}

#[test]
fn a_task_with_a_two_line_done_when_is_not_trivial() {
    let rig = Rig::cx();

    let err = rig.refused(
        with(
            task_args("cx.core", "cx.core.fresh"),
            "done_when",
            json!("The probe is done.\nAnd also the other probe."),
        ),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["one_done_when".to_string()])
    );
}

#[test]
fn a_task_without_a_done_when_is_not_trivial() {
    let rig = Rig::cx();

    let err = rig.refused(
        without(task_args("cx.core", "cx.core.fresh"), "done_when"),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["one_done_when".to_string()])
    );
}

#[test]
fn a_task_blocked_on_the_operator_is_not_trivial_even_without_a_blocked_reason() {
    let rig = Rig::cx();

    let err = rig.refused(
        with(
            task_args("cx.core", "cx.core.fresh"),
            "blocked_on",
            json!(["operator"]),
        ),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["nothing_open".to_string()])
    );
}

#[test]
fn a_task_whose_body_has_an_open_question_line_is_not_trivial() {
    let rig = Rig::cx();

    let err = rig.refused(
        with(
            task_args("cx.core", "cx.core.fresh"),
            "body",
            json!("Context.\nTBD: which name to pick."),
        ),
        "not_trivial",
    );

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from(["nothing_open".to_string()])
    );
}

#[test]
fn a_task_failing_several_gate_tests_lists_every_one() {
    let rig = Rig::cx();
    let args = with(
        with(
            without(task_args("cx.core", "cx.core.fresh"), "approach"),
            "done_when",
            json!("one\ntwo"),
        ),
        "blocked_on",
        json!(["operator"]),
    );

    let err = rig.refused(args, "not_trivial");

    assert_eq!(
        failed_tests(&err),
        BTreeSet::from([
            "approach_committed".to_string(),
            "touches_count".to_string(),
            "one_done_when".to_string(),
            "nothing_open".to_string(),
        ])
    );
    for f in err.extra["failed"].as_array().unwrap() {
        assert!(!f["detail"].as_str().unwrap().is_empty(), "{f}");
    }
}

#[test]
fn a_goal_is_not_held_to_the_trivial_gate() {
    let rig = Rig::cx();
    let args = with(
        with(
            with(
                goal_args("cx.core", "cx.core.loose"),
                "blocked_on",
                json!(["operator"]),
            ),
            "blocked_reason",
            json!("Waiting on a decision."),
        ),
        "body",
        json!("TBD: everything."),
    );

    let answer = rig.create(args);

    assert_eq!(answer["changed"], true);
    assert_eq!(answer["grain"], "goal");
}

// ---------------------------------------------------------------------------
// Root form
// ---------------------------------------------------------------------------

const PRD: &str = "# PRD: Foo Bar\n\nWhat we want, in words.\n\n## Experience\n\nIt works.\n";

fn rig_with_prd(rel: &str, bytes: &[u8]) -> Rig {
    let rig = Rig::cx();
    rig.put_bytes(rel, bytes);
    rig
}

fn assert_prepended(rig: &Rig, rel: &str, original: &[u8]) -> Vec<u8> {
    let after = fs::read(rig.abs(rel)).unwrap();
    assert!(after.starts_with(b"---"), "front matter comes first");
    assert!(matches!(split(&after), Split::Block { .. }));
    let Split::Block { body_start, .. } = split(&after) else {
        unreachable!()
    };
    assert_eq!(
        &after[body_start..],
        original,
        "every original byte follows the new closing ---"
    );
    after
}

#[test]
fn a_root_create_prepends_front_matter_and_leaves_every_original_byte_after_it() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    assert_eq!(answer["changed"], true);
    assert_prepended(&rig, "docs/prds/foo-bar.md", PRD.as_bytes());
}

#[test]
fn a_root_create_keeps_crlf_line_endings_and_a_missing_trailing_newline_byte_for_byte() {
    let crlf = b"# PRD: Windows Plan\r\n\r\nText with CRLF.\r\nLast line\r\n";
    let bare = b"# PRD: Bare End\n\nNo newline at the end";
    let rig = rig_with_prd("docs/prds/windows-plan.md", crlf);
    rig.put_bytes("docs/prds/bare-end.md", bare);

    rig.create(json!({ "path": "docs/prds/windows-plan.md" }));
    rig.create(json!({ "path": "docs/prds/bare-end.md" }));

    assert_prepended(&rig, "docs/prds/windows-plan.md", crlf);
    assert_prepended(&rig, "docs/prds/bare-end.md", bare);
}

#[test]
fn a_root_create_changes_no_other_file() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());
    rig.get("cx");
    let before = rig.snapshot();

    rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    let after = rig.snapshot();
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>(),
        "no file is added or removed"
    );
    for (rel, bytes) in &before {
        if rel != "docs/prds/foo-bar.md" {
            assert_eq!(
                without_status_line(bytes),
                without_status_line(&after[rel]),
                "{rel}"
            );
        }
    }
}

#[test]
fn a_root_takes_its_id_from_the_file_stem_and_its_title_from_the_first_heading_without_prd() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    assert_eq!(answer["node_id"], "foo-bar");
    assert_eq!(answer["title"], "Foo Bar");
    assert_eq!(answer["grain"], "goal");
    assert_eq!(answer["parent_id"], Value::Null);
    let fm = file_front_matter(&rig.abs("docs/prds/foo-bar.md"));
    assert_eq!(fm["node_id"], "foo-bar");
    assert_eq!(fm["title"], "Foo Bar");
    assert_eq!(fm["parent_id"], serde_yaml::Value::Null);
}

#[test]
fn a_heading_without_a_prd_prefix_is_the_title_as_written() {
    let rig = rig_with_prd("docs/prds/plain-one.md", b"# Plain Heading\n\nText.\n");

    let answer = rig.create(json!({ "path": "docs/prds/plain-one.md" }));

    assert_eq!(answer["title"], "Plain Heading");
}

#[test]
fn a_given_title_wins_over_the_heading() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({ "path": "docs/prds/foo-bar.md", "title": "Chosen Title" }));

    assert_eq!(answer["title"], "Chosen Title");
    assert_eq!(
        file_front_matter(&rig.abs("docs/prds/foo-bar.md"))["title"],
        "Chosen Title"
    );
}

#[test]
fn a_root_defaults_to_framing_and_is_created_and_updated_on_the_clocks_chicago_date() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    assert_eq!(answer["status"], "framing");
    assert_eq!(answer["created"], TODAY);
    assert_eq!(answer["updated"], TODAY);
    let fm = file_front_matter(&rig.abs("docs/prds/foo-bar.md"));
    assert_eq!(fm["status"], "framing");
    assert_eq!(fm["created"], TODAY);
    assert_eq!(fm["updated"], TODAY);
}

#[test]
fn a_given_status_priority_and_tags_are_honoured_for_a_root() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({
        "path": "docs/prds/foo-bar.md",
        "status": "ready",
        "priority": "high",
        "tags": ["alpha", "beta"],
    }));

    assert_eq!(answer["status"], "ready");
    assert_eq!(answer["priority"], "high");
    assert_eq!(strings(&answer["tags"]), ["alpha", "beta"]);
    let fm = file_front_matter(&rig.abs("docs/prds/foo-bar.md"));
    assert_eq!(fm["status"], "ready");
    assert_eq!(fm["priority"], "high");
    assert_eq!(fm["tags"][1], "beta");
}

#[test]
fn a_root_may_be_named_by_a_path_relative_to_the_lambert_root_or_an_absolute_one_in_either_folder()
{
    let rig = rig_with_prd("docs/prds/in-docs.md", b"# In Docs\n");
    rig.put_bytes(".claude/prds/in-claude.md", b"# In Claude\n");
    rig.put_bytes("docs/prds/absolute-one.md", b"# Absolute One\n");

    let a = rig.create(json!({ "path": "docs/prds/in-docs.md" }));
    let b = rig.create(json!({ "path": ".claude/prds/in-claude.md" }));
    let c = rig.create(json!({
        "path": rig.abs("docs/prds/absolute-one.md").to_string_lossy(),
    }));

    assert_eq!(a["node_id"], "in-docs");
    assert_eq!(b["node_id"], "in-claude");
    assert_eq!(c["node_id"], "absolute-one");
    assert_prepended(&rig, ".claude/prds/in-claude.md", b"# In Claude\n");
}

#[test]
fn a_created_root_has_one_history_entry_naming_the_caller_and_the_clock() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let answer = rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    let history = answer["history"].as_array().unwrap();
    assert_eq!(history.len(), 1, "{answer}");
    assert_eq!(history[0]["at"], NOW_RFC3339);
    assert_eq!(history[0]["by"], "tester");
    assert_eq!(history[0]["node_id"], "foo-bar");
    let logged = rig.engine.history().recent("foo-bar", 10).unwrap();
    assert_eq!(logged.len(), 1);
}

#[test]
fn a_created_root_shows_up_in_the_board() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    rig.create(json!({ "path": "docs/prds/foo-bar.md" }));

    let listed = rig.ok("lambert.list", json!({}));
    assert!(ids(&listed["nodes"]).contains(&"foo-bar".to_string()));
}

#[test]
fn a_root_create_with_no_title_and_no_heading_is_refused_as_invalid_args() {
    let rig = rig_with_prd("docs/prds/headless.md", b"Just text, no heading.\n");

    rig.refused(json!({ "path": "docs/prds/headless.md" }), "invalid_args");
}

#[test]
fn a_root_create_with_no_title_and_no_heading_works_when_a_title_is_given() {
    let rig = rig_with_prd("docs/prds/headless.md", b"Just text, no heading.\n");

    let answer = rig.create(json!({ "path": "docs/prds/headless.md", "title": "Given" }));

    assert_eq!(answer["title"], "Given");
    assert_prepended(&rig, "docs/prds/headless.md", b"Just text, no heading.\n");
}

#[test]
fn a_file_that_already_has_front_matter_is_refused_as_invalid_args_pointing_at_node_update() {
    let text = goal_text("already", None, "framing", "");
    let rig = rig_with_prd("docs/prds/already.md", text.as_bytes());
    // The file is a node (or looks like one); either way the create refuses.

    let err = rig.refused(json!({ "path": "docs/prds/already.md" }), "invalid_args");

    let detail = err.detail.to_lowercase();
    assert!(detail.contains("already a node"), "{detail}");
    assert!(detail.contains("lambert.node_update"), "{detail}");
    assert_eq!(
        fs::read(rig.abs("docs/prds/already.md")).unwrap(),
        text.as_bytes()
    );
}

#[test]
fn a_file_with_unrelated_front_matter_is_also_left_byte_identical() {
    let text = "---\nfoo: bar\n---\n# Something\n";
    let rig = rig_with_prd("docs/prds/other.md", text.as_bytes());

    rig.refused(json!({ "path": "docs/prds/other.md" }), "invalid_args");

    assert_eq!(
        fs::read(rig.abs("docs/prds/other.md")).unwrap(),
        text.as_bytes()
    );
}

#[test]
fn a_path_outside_the_covered_folders_is_refused_as_not_covered() {
    let rig = rig_with_prd("notes/x.md", b"# Notes\n");
    rig.put_bytes("docs/other/y.md", b"# Elsewhere\n");
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("z.md"), "# Outside\n").unwrap();

    for path in [
        "notes/x.md".to_string(),
        "docs/other/y.md".to_string(),
        child_rel("cx.core.b"),
        outside.path().join("z.md").to_string_lossy().into_owned(),
    ] {
        rig.refused(json!({ "path": path }), "not_covered");
    }
}

#[test]
fn a_missing_file_in_a_covered_folder_is_refused_as_not_found() {
    let rig = Rig::cx();

    rig.refused(json!({ "path": "docs/prds/ghost.md" }), "not_found");
    rig.refused(json!({ "path": ".claude/prds/ghost.md" }), "not_found");
}

#[test]
fn a_file_stem_that_is_not_a_kebab_root_id_is_refused_as_invalid_args() {
    let rig = Rig::cx();
    for name in ["My_Plan", "Upper", "dotted.name", "-lead"] {
        rig.put_bytes(&format!("docs/prds/{name}.md"), b"# Plan\n");
        rig.refused(
            json!({ "path": format!("docs/prds/{name}.md") }),
            "invalid_args",
        );
    }
}

#[test]
fn a_root_whose_id_a_node_already_has_is_refused_as_duplicate_node_id_and_nothing_changes() {
    let rig = Rig::cx();
    // `cx` is a node in docs/prds; a bare file of the same stem sits in the
    // other root folder.
    rig.put_bytes(".claude/prds/cx.md", b"# Another cx\n");

    rig.refused(json!({ "path": ".claude/prds/cx.md" }), "duplicate_node_id");
}

#[test]
fn a_root_whose_id_two_files_claim_is_refused_as_duplicate_node_id() {
    let rig = Rig::cx();
    rig.put("docs/prds/cx-copy.md", &goal_text("cx", None, "ready", ""));
    rig.put_bytes(".claude/prds/cx.md", b"# Third cx\n");

    rig.refused(json!({ "path": ".claude/prds/cx.md" }), "duplicate_node_id");
}

// ---------------------------------------------------------------------------
// Root form: a file that changes under the write
// ---------------------------------------------------------------------------

/// A `LinkSources` that rewrites `path` the first time the engine asks for
/// jobs: the view built inside the write flow does, so the file changes after
/// the op read it and before it writes.
struct RewritesOnFirstJobsCall {
    inner: FakeSources,
    path: PathBuf,
    text: String,
    done: AtomicBool,
}

impl LinkSources for RewritesOnFirstJobsCall {
    fn jobs(&self) -> &[JobFacts] {
        if !self.done.swap(true, Ordering::SeqCst) {
            fs::write(&self.path, &self.text).unwrap();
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

#[test]
fn a_prd_file_that_changes_between_the_view_and_the_write_is_a_write_conflict_that_keeps_the_other_change(
) {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());
    let theirs = format!("{PRD}\nA line somebody else added while we were reading.\n");
    let sources = RewritesOnFirstJobsCall {
        inner: FakeSources::new(),
        path: rig.abs("docs/prds/foo-bar.md"),
        text: theirs.clone(),
        done: AtomicBool::new(false),
    };
    let history = rig.history_text();

    let err = call(
        &rig.engine,
        &sources,
        CREATE,
        &json!({ "path": "docs/prds/foo-bar.md" }),
        OpContext {
            by: "tester",
            now: now(),
        },
    )
    .unwrap_err();

    assert_eq!(err.code, "write_conflict", "{}", err.to_json());
    assert!(sources.done.load(Ordering::SeqCst), "the seam fired");
    assert_eq!(
        fs::read(rig.abs("docs/prds/foo-bar.md")).unwrap(),
        theirs.as_bytes(),
        "the other writer's change is kept"
    );
    assert_eq!(rig.history_text(), history, "no history line is written");
}

// ---------------------------------------------------------------------------
// Arguments checked by `call` itself
// ---------------------------------------------------------------------------

#[test]
fn wrong_typed_arguments_are_refused_as_invalid_args() {
    let rig = Rig::cx();

    for args in [
        with(
            task_args("cx.core", "cx.core.fresh"),
            "approach",
            json!("a summary"),
        ),
        with(
            task_args("cx.core", "cx.core.fresh"),
            "blocked_on",
            json!("operator"),
        ),
        with(
            task_args("cx.core", "cx.core.fresh"),
            "after",
            json!("cx.core.b"),
        ),
        with(task_args("cx.core", "cx.core.fresh"), "title", json!(7)),
        with_approach(
            task_args("cx.core", "cx.core.fresh"),
            "touches",
            json!("src/x.rs"),
        ),
        with_approach(task_args("cx.core", "cx.core.fresh"), "bogus", json!(1)),
        json!({ "path": 3 }),
        json!({ "path": "docs/prds/x.md", "tags": "a" }),
    ] {
        rig.refused(args, "invalid_args");
    }
}

#[test]
fn mixing_the_root_and_child_forms_is_refused_as_invalid_args() {
    let rig = rig_with_prd("docs/prds/foo-bar.md", PRD.as_bytes());

    let mixed = [
        with(
            task_args("cx.core", "cx.core.fresh"),
            "path",
            json!("docs/prds/foo-bar.md"),
        ),
        with(
            task_args("cx.core", "cx.core.fresh"),
            "status",
            json!("ready"),
        ),
        with(
            goal_args("cx.core", "cx.core.fresh"),
            "priority",
            json!("high"),
        ),
        with(goal_args("cx.core", "cx.core.fresh"), "tags", json!(["a"])),
        json!({ "path": "docs/prds/foo-bar.md", "parent_id": "cx.core" }),
        json!({ "path": "docs/prds/foo-bar.md", "node_id": "cx.core.fresh" }),
        json!({ "path": "docs/prds/foo-bar.md", "grain": "goal" }),
    ];
    for args in mixed {
        rig.refused(args, "invalid_args");
    }
}

#[test]
fn a_call_with_neither_form_is_refused_as_invalid_args() {
    let rig = Rig::cx();

    rig.refused(json!({}), "invalid_args");
    rig.refused(json!({ "title": "Orphan title" }), "invalid_args");
}

#[test]
fn node_create_is_a_write_tool_and_no_longer_pending() {
    let rig = Rig::cx();

    assert!(lambert_core::ops::is_write(CREATE, &json!({})));
    let err = rig.call(CREATE, json!({})).unwrap_err();
    assert_ne!(err.code, "not_implemented");
}
