//! The link operations (L6c), stated as tests: `lambert.node_link` and
//! `lambert.node_unlink`, through `ops::call` over a temp lambert root, a temp
//! state dir, a fixed clock and a scripted `FakeSources`.
//!
//! The tree every test starts from:
//!
//! - `probe`: a root goal, framed (it has the task `probe.a` and the task
//!   `probe.b`), so it may carry plan docs but not jobs or pull requests.
//! - `solo`: a root goal with no children (unframed), so it may carry all three.
//!
//! Chicago is UTC-6 in December, so `2026-12-23T03:00:00Z` is
//! `2026-12-22T21:00:00-06:00` and a write stamps `updated: 2026-12-22`.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use common::{job, pr_url, FakeSources, JobFactsExt};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::sources::{DocPrint, JobFacts, LinkSources, PrFacts};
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
    state: TempDir,
    engine: Engine,
    sources: FakeSources,
}

impl Rig {
    fn new() -> Rig {
        Rig::with_sources(FakeSources::new())
    }

    fn with_sources(sources: FakeSources) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("docs/prds")).unwrap();
        let engine = Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        let rig = Rig {
            root,
            state,
            engine,
            sources,
        };
        rig.put("docs/prds/probe.md", &front("probe", "goal", None, ""));
        rig.put(&child_rel("probe.a"), &task_text("probe.a", "probe"));
        rig.put(&child_rel("probe.b"), &task_text("probe.b", "probe"));
        rig.put("docs/prds/solo.md", &front("solo", "goal", None, ""));
        rig.put("docs/plan.md", "# A plan\n");
        rig
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn file_of(&self, id: &str) -> PathBuf {
        if id == "probe" || id == "solo" {
            self.abs(&format!("docs/prds/{id}.md"))
        } else {
            self.abs(&child_rel(id))
        }
    }

    fn text_of(&self, id: &str) -> String {
        fs::read_to_string(self.file_of(id)).unwrap()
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

    fn link(&self, args: Value) -> Value {
        self.ok("lambert.node_link", args)
    }

    fn unlink(&self, args: Value) -> Value {
        self.ok("lambert.node_unlink", args)
    }

    fn history_lines(&self) -> Vec<String> {
        fs::read_to_string(self.state.path().join("history.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn all_bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(self.root.path(), &mut out);
        out
    }
}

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

fn child_rel(id: &str) -> String {
    let root_id = id.split('.').next().unwrap();
    format!(".claude/lambert/nodes/{root_id}/{id}.md")
}

fn front(id: &str, grain: &str, parent: Option<&str>, extra: &str) -> String {
    let parent = parent.unwrap_or("null");
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: ready\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

fn task_text(id: &str, parent: &str) -> String {
    let root = id.split('.').next().unwrap();
    let body = format!(
        "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
         touches: [\"src/{id}.rs\"]\n  interfaces:\n    changes: []\n    uses: []\n  \
         constraints_read: [{root}]\n  committed_at: 2026-12-05\n\
         done_when: The probe is done.\n"
    );
    front(id, "task", Some(parent), &body)
}

/// The text after the front matter's closing `---` line.
fn body_after_front(text: &str) -> &str {
    let close = text.find("\n---\n").expect("a closing fence");
    &text[close + 5..]
}

fn ids_of(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap_or_else(|| panic!("not an array: {list}"))
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

fn mtime(path: &Path) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

/// Something LinkSources-shaped that edits a node file every time the engine
/// asks for jobs: whichever view the write was planned over is stale by the
/// time it lands, the way a hand edit mid-operation would make it.
struct EditsFileOnJobs {
    inner: FakeSources,
    file: PathBuf,
    edits: AtomicUsize,
}

impl LinkSources for EditsFileOnJobs {
    fn jobs(&self) -> &[JobFacts] {
        let n = self.edits.fetch_add(1, Ordering::SeqCst);
        let mut text = fs::read_to_string(&self.file).unwrap();
        text.push_str(&format!("hand edit {n}\n"));
        fs::write(&self.file, text).unwrap();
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

// ---------------------------------------------------------------------------
// Which nodes take which links
// ---------------------------------------------------------------------------

#[test]
fn a_job_cannot_be_linked_to_a_goal_that_has_children() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe", "mother_job": "j1" }),
    );

    assert_eq!(err.code, "not_a_task");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn a_pull_request_cannot_be_linked_to_a_goal_that_has_children() {
    let rig = Rig::new();
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe", "pr": "owner/repo#4" }),
    );

    assert_eq!(err.code, "not_a_task");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn a_job_links_to_a_task_and_is_written_to_its_front_matter() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));

    let answer = rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    assert_eq!(answer["changed"], json!(true));
    assert_eq!(answer["node_id"], json!("probe.a"));
    assert_eq!(ids_of(&answer["mother_jobs"]), vec!["j1"]);
    let line = rig
        .text_of("probe.a")
        .lines()
        .find(|l| l.starts_with("mother_jobs:"))
        .map(str::to_string)
        .expect("a mother_jobs entry in the front matter");
    assert!(line.contains("j1"), "{line}");
}

#[test]
fn a_job_links_to_a_goal_with_no_children() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));

    let answer = rig.link(json!({ "node_id": "solo", "mother_job": "j1" }));

    assert_eq!(answer["changed"], json!(true));
    assert_eq!(ids_of(&answer["mother_jobs"]), vec!["j1"]);
    assert!(rig.text_of("solo").contains("mother_jobs:"));
}

#[test]
fn a_pull_request_links_to_a_task_and_a_childless_goal_as_its_canonical_url() {
    let rig = Rig::new();

    for id in ["probe.a", "solo"] {
        let answer = rig.link(json!({ "node_id": id, "pr": "owner/repo#4" }));

        assert_eq!(answer["changed"], json!(true), "{id}");
        let url = pr_url("owner/repo", 4);
        assert!(rig.text_of(id).contains(&url), "{id}");
        assert!(!rig.text_of(id).contains("owner/repo#4"), "{id}");
        let prs: Vec<String> = answer["prs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["url"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(prs, vec![url], "{id}");
    }
}

#[test]
fn a_plan_doc_links_to_a_goal_that_has_children() {
    let rig = Rig::new();

    let answer = rig.link(json!({ "node_id": "probe", "plan_doc": "docs/plan.md" }));

    assert_eq!(answer["changed"], json!(true));
    assert!(rig.text_of("probe").contains("plan_docs:"));
    assert_eq!(answer["plan_docs"].as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Linking twice is a no-op
// ---------------------------------------------------------------------------

#[test]
fn linking_the_same_job_twice_changes_nothing_the_second_time() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));
    let file = rig.file_of("probe.a");
    let bytes = fs::read(&file).unwrap();
    let stamp = mtime(&file);
    let history = rig.history_lines();
    sleep(Duration::from_millis(50));

    let answer = rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    assert_eq!(answer["changed"], json!(false));
    assert_eq!(ids_of(&answer["mother_jobs"]), vec!["j1"]);
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(mtime(&file), stamp);
    assert_eq!(rig.history_lines(), history);
}

#[test]
fn linking_the_same_pull_request_twice_in_either_spelling_changes_nothing_the_second_time() {
    let rig = Rig::new();
    rig.link(json!({ "node_id": "probe.a", "pr": "owner/repo#4" }));
    let file = rig.file_of("probe.a");
    let bytes = fs::read(&file).unwrap();
    let stamp = mtime(&file);
    let history = rig.history_lines();
    sleep(Duration::from_millis(50));

    for spelling in ["owner/repo#4".to_string(), pr_url("owner/repo", 4)] {
        let answer = rig.link(json!({ "node_id": "probe.a", "pr": spelling }));

        assert_eq!(answer["changed"], json!(false), "{spelling}");
        assert_eq!(answer["prs"].as_array().unwrap().len(), 1, "{spelling}");
    }
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(mtime(&file), stamp);
    assert_eq!(rig.history_lines(), history);
}

#[test]
fn a_second_job_is_added_beside_the_first() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")).with_job(job("j2")));
    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    let answer = rig.link(json!({ "node_id": "probe.a", "mother_job": "j2" }));

    assert_eq!(answer["changed"], json!(true));
    let mut found = ids_of(&answer["mother_jobs"]);
    found.sort();
    assert_eq!(found, vec!["j1", "j2"]);
}

// ---------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------

#[test]
fn linking_a_job_the_host_does_not_know_is_job_not_found() {
    let rig = Rig::new();
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe.a", "mother_job": "ghost" }),
    );

    assert_eq!(err.code, "job_not_found");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn linking_a_plan_doc_that_does_not_exist_is_plan_doc_not_found() {
    let rig = Rig::new();
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe", "plan_doc": "docs/missing.md" }),
    );

    assert_eq!(err.code, "plan_doc_not_found");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn linking_nothing_is_invalid_args() {
    let rig = Rig::new();

    let err = rig.err("lambert.node_link", json!({ "node_id": "probe.a" }));

    assert_eq!(err.code, "invalid_args");
}

#[test]
fn linking_a_pull_request_reference_the_host_cannot_read_is_invalid_args() {
    let rig = Rig::new();
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe.a", "pr": "not a pull request" }),
    );

    assert_eq!(err.code, "invalid_args");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn an_unknown_argument_is_invalid_args() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe.a", "mother_job": "j1", "colour": "red" }),
    );

    assert_eq!(err.code, "invalid_args");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn linking_to_an_unknown_node_is_not_found_naming_the_closest_id() {
    let rig = Rig::new();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "prboe", "plan_doc": "docs/plan.md" }),
    );

    assert_eq!(err.code, "not_found");
    assert_eq!(err.extra["closest"], json!("probe"));
}

#[test]
fn linking_to_an_id_two_files_claim_is_duplicate_node_id_and_neither_file_changes() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    rig.put(
        ".claude/lambert/nodes/probe/probe.a-copy.md",
        &task_text("probe.a", "probe"),
    );
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_link",
        json!({ "node_id": "probe.a", "mother_job": "j1" }),
    );

    assert_eq!(err.code, "duplicate_node_id");
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn a_file_edited_by_hand_during_the_link_is_a_write_conflict_and_the_edit_is_kept() {
    let rig = Rig::new();
    let sources = EditsFileOnJobs {
        inner: FakeSources::new().with_job(job("j1")),
        file: rig.file_of("probe.a"),
        edits: AtomicUsize::new(0),
    };

    let err = rig
        .call_with(
            &sources,
            "lambert.node_link",
            json!({ "node_id": "probe.a", "mother_job": "j1" }),
        )
        .expect_err("the link fails");

    assert_eq!(err.code, "write_conflict");
    let text = rig.text_of("probe.a");
    assert!(text.contains("hand edit"), "the other change is kept");
    assert!(!text.contains("mother_jobs"), "the link was not written");
    assert!(rig.history_lines().is_empty());
}

// ---------------------------------------------------------------------------
// Unlinking
// ---------------------------------------------------------------------------

#[test]
fn unlinking_a_job_that_is_only_derived_names_how_it_is_derived() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1").names_nodes(&["probe.a"])));
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_unlink",
        json!({ "node_id": "probe.a", "mother_job": "j1" }),
    );

    assert_eq!(err.code, "derived_link");
    assert!(err.detail.contains("job_description"), "{}", err.detail);
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn unlinking_a_pull_request_derived_from_a_linked_job_names_that_job() {
    let rig =
        Rig::with_sources(FakeSources::new().with_job(job("j1").pr_url(&pr_url("owner/repo", 5))));
    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));
    let before = rig.all_bytes();

    let err = rig.err(
        "lambert.node_unlink",
        json!({ "node_id": "probe.a", "pr": "owner/repo#5" }),
    );

    assert_eq!(err.code, "derived_link");
    assert!(err.detail.contains("mother_job j1"), "{}", err.detail);
    assert_eq!(rig.all_bytes(), before);
}

#[test]
fn unlinking_an_explicit_job_removes_it() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")).with_job(job("j2")));
    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));
    rig.link(json!({ "node_id": "probe.a", "mother_job": "j2" }));

    let answer = rig.unlink(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    assert_eq!(answer["changed"], json!(true));
    assert_eq!(ids_of(&answer["mother_jobs"]), vec!["j2"]);
    assert!(!rig.text_of("probe.a").contains("j1"));
    assert!(rig.text_of("probe.a").contains("j2"));
}

#[test]
fn unlinking_an_explicit_pull_request_removes_it() {
    let rig = Rig::new();
    rig.link(json!({ "node_id": "solo", "pr": "owner/repo#4" }));

    let answer = rig.unlink(json!({ "node_id": "solo", "pr": "owner/repo#4" }));

    assert_eq!(answer["changed"], json!(true));
    assert_eq!(answer["prs"].as_array().unwrap().len(), 0);
    assert!(!rig.text_of("solo").contains("pull/4"));
}

#[test]
fn unlinking_something_that_is_not_linked_changes_nothing() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    let before = rig.all_bytes();
    let file = rig.file_of("probe.a");
    let stamp = mtime(&file);
    sleep(Duration::from_millis(50));

    let answer = rig.unlink(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    assert_eq!(answer["changed"], json!(false));
    assert_eq!(rig.all_bytes(), before);
    assert_eq!(mtime(&file), stamp);
    assert!(rig.history_lines().is_empty());
}

// ---------------------------------------------------------------------------
// Derived and explicit at once
// ---------------------------------------------------------------------------

#[test]
fn a_job_linked_explicitly_and_derived_from_its_plan_shows_once_as_front_matter() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1").names_nodes(&["probe.a"])));

    let answer = rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    let jobs = answer["mother_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{answer}");
    assert_eq!(jobs[0]["id"], json!("j1"));
    assert_eq!(jobs[0]["linked_via"], json!("front_matter"));
}

// ---------------------------------------------------------------------------
// What a link write leaves alone
// ---------------------------------------------------------------------------

#[test]
fn a_link_write_leaves_the_body_comments_unknown_keys_and_key_order_alone() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));
    let original = "---\n\
        # keep this comment\n\
        node_id: probe.a\n\
        title: Probe probe.a\n\
        grain: task\n\
        status: ready\n\
        parent_id: probe\n\
        sticky_note: hello   # trailing remark\n\
        approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
        touches: [\"src/probe.a.rs\"]\n  interfaces:\n    changes: []\n    uses: []\n  \
        constraints_read: [probe]\n  committed_at: 2026-12-05\n\
        done_when: The probe is done.\n\
        created: 2026-12-03\n\
        updated: 2026-12-05\n\
        ---\n\
        # Body heading\n\nSome words.\n\n- a list\n";
    rig.put(&child_rel("probe.a"), original);

    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    let after = rig.text_of("probe.a");
    assert_eq!(body_after_front(&after), body_after_front(original));
    let front_after = &after[..after.len() - body_after_front(&after).len()];
    assert!(front_after.contains("# keep this comment\n"));
    assert!(front_after.contains("sticky_note: hello   # trailing remark\n"));
    assert!(front_after.contains("updated: 2026-12-22\n"));
    assert!(!front_after.contains("updated: 2026-12-05"));
    let at = |needle: &str| {
        front_after
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}"))
    };
    assert!(at("# keep this comment") < at("node_id:"));
    assert!(at("node_id:") < at("title:"));
    assert!(at("status:") < at("sticky_note:"));
    assert!(at("sticky_note:") < at("approach:"));
    assert!(at("approach:") < at("done_when:"));
    assert!(at("done_when:") < at("created:"));
    assert!(at("created:") < at("updated:"));
    assert!(front_after.contains("mother_jobs:"));
}

#[test]
fn a_link_write_stamps_updated_with_the_chicago_date_and_logs_one_history_line() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1")));

    rig.link(json!({ "node_id": "probe.a", "mother_job": "j1" }));

    assert!(rig.text_of("probe.a").contains("updated: 2026-12-22\n"));
    // Status write-back logs its own lines under another writer.
    let lines: Vec<String> = rig
        .history_lines()
        .into_iter()
        .filter(|l| l.contains("\"by\":\"tester\""))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let entry: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(entry["node_id"], json!("probe.a"));
}

#[test]
fn an_unlink_write_stamps_updated_and_logs_one_history_line() {
    let rig = Rig::new();
    rig.link(json!({ "node_id": "solo", "pr": "owner/repo#4" }));

    rig.unlink(json!({ "node_id": "solo", "pr": "owner/repo#4" }));

    let lines = rig.history_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    let entry: Value = serde_json::from_str(&lines[1]).unwrap();
    assert_eq!(entry["node_id"], json!("solo"));
    assert_eq!(entry["by"], json!("tester"));
}

// ---------------------------------------------------------------------------
// Plan doc paths
// ---------------------------------------------------------------------------

#[test]
fn a_relative_plan_doc_is_stored_relative_to_the_root() {
    let rig = Rig::new();

    rig.link(json!({ "node_id": "probe", "plan_doc": "docs/plan.md" }));

    let text = rig.text_of("probe");
    assert!(text.contains("docs/plan.md"), "{text}");
    assert!(
        !text.contains(rig.root.path().to_str().unwrap()),
        "a root-relative path is not stored absolute: {text}"
    );
}

#[test]
fn a_plan_doc_outside_the_root_is_stored_by_its_absolute_path() {
    let rig = Rig::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("outside-plan.md");
    fs::write(&outside, "# Elsewhere\n").unwrap();

    rig.link(json!({ "node_id": "probe", "plan_doc": outside.to_str().unwrap() }));

    assert!(rig.text_of("probe").contains("outside-plan.md"));
    let stored = rig
        .text_of("probe")
        .lines()
        .skip_while(|l| !l.starts_with("plan_docs:"))
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        stored.contains(outside.to_str().unwrap()),
        "stored absolute: {stored}"
    );
}

#[test]
fn a_plan_doc_already_linked_under_another_spelling_is_not_linked_again() {
    let rig = Rig::new();
    rig.link(json!({ "node_id": "probe", "plan_doc": "docs/plan.md" }));
    let file = rig.file_of("probe");
    let bytes = fs::read(&file).unwrap();

    let absolute = rig.abs("docs/plan.md");
    let answer = rig.link(json!({ "node_id": "probe", "plan_doc": absolute.to_str().unwrap() }));

    assert_eq!(answer["changed"], json!(false));
    assert_eq!(answer["plan_docs"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(&file).unwrap(), bytes);
}

#[test]
fn unlinking_a_plan_doc_removes_it() {
    let rig = Rig::new();
    rig.link(json!({ "node_id": "probe", "plan_doc": "docs/plan.md" }));

    let answer = rig.unlink(json!({ "node_id": "probe", "plan_doc": "docs/plan.md" }));

    assert_eq!(answer["changed"], json!(true));
    assert_eq!(answer["plan_docs"].as_array().unwrap().len(), 0);
    assert!(!rig.text_of("probe").contains("docs/plan.md"));
}
