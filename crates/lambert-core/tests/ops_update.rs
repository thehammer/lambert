//! The update operation (L6b), stated as tests: `lambert.node_update` through
//! `ops::call` over a temp lambert root, a temp state dir, a fixed clock and a
//! scripted `FakeSources`.
//!
//! The fixture is a small synthetic root (see `build`):
//!
//! - `g`: a framed root goal with a comment line, an unknown key, a priority,
//!   tags and a body. Its tasks `g.a` (an approach with a recorded pick and
//!   `done_when`) and `g.b` (reads `g.a`; carries a `lineage` block) each have
//!   their own file to touch, so they start `ready`. With a job, `g.a` has the
//!   job `job-1` and `g.a` and `g` start `in-progress`.
//! - `h`: a framed root whose children are childless goals `h.e` (fails every
//!   gate test), `h.f` (fails two), `h.p` and `h.q` (bare), and the framed
//!   goal `h.k` holding the task `h.k.t`.
//! - `solo`: an unframed root goal; `other`: another root, for "not in this
//!   tree"; `dup`: a root whose child id `dup.x` two files claim.
//!
//! Facts the tests lean on:
//!
//! - Chicago is UTC-6 in December, so `2026-12-23T03:00:00Z` is
//!   `2026-12-22T21:00:00-06:00` and `updated` becomes `2026-12-22`.
//! - Statuses are computed. A task is `ready` unless something blocks it, and
//!   write-back is edge-triggered: a first sight only records the computed
//!   status.
//! - The write-conflict seam: `Seam` rewrites a node file the first time the
//!   engine asks it for jobs after being armed. The scan of a view happens
//!   before `jobs()`, so the hash an update plans against is stale when it is
//!   applied.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use common::{job, FakeSources, JobFactsExt};
use lambert_core::clock::{rfc3339_central, FixedClock};
use lambert_core::config::LambertSettings;
use lambert_core::editor::YamlOut;
use lambert_core::engine::{Engine, EngineConfig, EngineError};
use lambert_core::events::schema::{Event, EventType};
use lambert_core::history::HistoryEntry;
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::sources::{DocPrint, JobFacts, JobState, LinkSources, PrFacts};
use lambert_core::write::{Changeset, FileOp, KeyEdit};
use serde_json::{json, Value};
use tempfile::TempDir;

const TOOL: &str = "lambert.node_update";
const NOW_CENTRAL: &str = "2026-12-22T21:00:00-06:00";
const TODAY: &str = "2026-12-22";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

// ---------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------

const ROOT_G_TEXT: &str = "---\nnode_id: g\ntitle: Gadget line\ngrain: goal\nstatus: ready\n\
    parent_id: null\n# a note the author left here\nunknown_key: keep-me\npriority: medium\n\
    tags: [gadgets]\ncreated: 2026-12-01\nupdated: 2026-12-02\n---\n# Gadget\n\n\
    Body text stays.\n  Indented   line.\n";

const LINEAGE_B: &str = "lineage:\n  session_id: 11111111-1111-4111-8111-111111111111\n  \
    event_index: 0\n  epoch: 0\n";

fn approach_block(file: &str, read: &str, pick: bool) -> String {
    let mut s = format!(
        "approach:\n  summary: Do the {file} work in one pass.\n  commits_to: [one pass]\n  \
         touches: [src/{file}.rs]\n  interfaces:\n    changes: []\n    uses: []\n  \
         constraints_read: [{read}]\n  committed_at: 2026-12-05\n"
    );
    if pick {
        s.push_str(
            "  pick_reason:\n    - question: Which layout\n      chose: Flat\n      \
             rejected: [Nested]\n      reason: Simpler to read\n      at: 2026-12-04\n",
        );
    }
    s
}

fn task_text(id: &str, status: &str, extra: &str, approach: &str, done_when: &str) -> String {
    let parent = id.rsplit_once('.').unwrap().0;
    format!(
        "---\nnode_id: {id}\ntitle: Gadget part {id}\ngrain: task\nstatus: {status}\n\
         parent_id: {parent}\n{extra}{approach}done_when: {done_when}\ncreated: 2026-12-03\n\
         updated: 2026-12-05\n---\n# Part {id}\n\nNotes for {id}.\n"
    )
}

fn goal_text(id: &str, status: &str, extra: &str) -> String {
    let parent = id
        .rsplit_once('.')
        .map_or("null".to_string(), |(p, _)| p.to_string());
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: goal\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

fn rel_of(id: &str) -> String {
    match id.split_once('.') {
        None => format!("docs/prds/{id}.md"),
        Some((root, _)) => format!(".claude/lambert/nodes/{root}/{id}.md"),
    }
}

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Engine,
    sources: FakeSources,
}

impl Rig {
    /// The fixture with no job anywhere.
    fn new() -> Rig {
        Rig::build(None)
    }

    /// The fixture with `job-1` in `state`, linked to `g.a`.
    fn with_job(state: JobState) -> Rig {
        Rig::build(Some(state))
    }

    fn build(job_state: Option<JobState>) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let live = job_state.is_some();
        let a_status = if live { "in-progress" } else { "ready" };
        let files: Vec<(&str, String)> = vec![
            (
                "g",
                ROOT_G_TEXT.replace(
                    "status: ready",
                    if live {
                        "status: in-progress"
                    } else {
                        "status: ready"
                    },
                ),
            ),
            (
                "g.a",
                task_text(
                    "g.a",
                    a_status,
                    if live {
                        "mother_jobs: [\"job-1\"]\n"
                    } else {
                        ""
                    },
                    &approach_block("a", "g", true),
                    "Part a works.",
                ),
            ),
            (
                "g.b",
                task_text(
                    "g.b",
                    "ready",
                    LINEAGE_B,
                    &approach_block("b", "g.a", false),
                    "Part b works.",
                ),
            ),
            ("h", goal_text("h", "ready", "")),
            (
                "h.e",
                goal_text(
                    "h.e",
                    "blocked",
                    "blocked_on: [operator]\nblocked_reason: Waiting on a decision.\n",
                ),
            ),
            (
                "h.f",
                goal_text(
                    "h.f",
                    "ready",
                    &format!(
                        "approach:\n  summary: Too wide.\n  commits_to: [one pass]\n  \
                         touches: [src/x.rs, src/y.rs, src/z.rs, src/x2.rs, src/y2.rs, src/z2.rs, src/x3.rs, src/y3.rs, src/z3.rs]\n  interfaces:\n    \
                         changes: []\n    uses: []\n  constraints_read: [h]\n  \
                         committed_at: 2026-12-05\n{}",
                        "done_when: Build it; test it\n"
                    ),
                ),
            ),
            ("h.p", goal_text("h.p", "ready", "")),
            ("h.q", goal_text("h.q", "ready", "")),
            ("h.k", goal_text("h.k", "ready", "")),
            (
                "h.k.t",
                task_text(
                    "h.k.t",
                    "ready",
                    "",
                    &approach_block("t", "h", false),
                    "The probe is done.",
                ),
            ),
            ("solo", goal_text("solo", "ready", "")),
            ("other", goal_text("other", "ready", "")),
            ("dup", goal_text("dup", "ready", "")),
            (
                "dup.x",
                task_text(
                    "dup.x",
                    "ready",
                    "",
                    &approach_block("dx", "dup", false),
                    "Done.",
                ),
            ),
        ];
        for (id, text) in &files {
            put(root.path(), &rel_of(id), text);
        }
        put(
            root.path(),
            ".claude/lambert/nodes/dup/dup.x-copy.md",
            &task_text(
                "dup.x",
                "ready",
                "",
                &approach_block("dx", "dup", false),
                "Done.",
            ),
        );
        let engine = Engine::open(EngineConfig {
            root: root.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        let sources = match job_state {
            Some(s) => FakeSources::new().with_job(job("job-1").state(s)),
            None => FakeSources::new(),
        };
        Rig {
            root,
            _state: state,
            engine,
            sources,
        }
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn path_of(&self, id: &str) -> PathBuf {
        self.abs(&rel_of(id))
    }

    fn text(&self, id: &str) -> String {
        fs::read_to_string(self.path_of(id)).unwrap()
    }

    fn set_text(&self, id: &str, text: &str) {
        fs::write(self.path_of(id), text).unwrap();
    }

    /// Every file under the root, by path, with its bytes.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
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
        walk(self.root.path(), &mut out);
        out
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

    fn update(&self, args: Value) -> Value {
        self.call(TOOL, args)
            .unwrap_or_else(|e| panic!("{TOOL} failed: {}", e.to_json()))
    }

    /// The update is refused with `code`, and no file changed.
    fn refused(&self, code: &str, args: Value) -> ToolError {
        let before = self.files();
        let err = match self.call(TOOL, args.clone()) {
            Ok(v) => panic!("{TOOL} {args} should have failed, answered {v}"),
            Err(e) => e,
        };
        assert_eq!(err.code, code, "{args}: {}", err.to_json());
        assert_eq!(self.files(), before, "{args}: a refusal writes nothing");
        err
    }

    fn get(&self, id: &str) -> Value {
        self.call("lambert.get", json!({ "node_id": id }))
            .unwrap_or_else(|e| panic!("get {id} failed: {}", e.to_json()))
    }

    /// The history lines the tester wrote for `id`, oldest first.
    fn history(&self, id: &str) -> Vec<HistoryEntry> {
        let mut lines = self.engine.history().recent(id, 100).unwrap();
        lines.retain(|e| e.by == "tester");
        lines.reverse();
        lines
    }

    /// Every `RequirementsRevised` event for `root`, in every session.
    fn revisions(&self, root: &str) -> Vec<Event> {
        let store = self.engine.events();
        let mut out = Vec::new();
        for session in store.sessions().unwrap() {
            for event in store.read_session(&session).unwrap() {
                if event.event_type == EventType::RequirementsRevised
                    && event.payload["root_id"] == root
                {
                    out.push(event);
                }
            }
        }
        out
    }
}

fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

// ---------------------------------------------------------------------------
// The write-conflict seam
// ---------------------------------------------------------------------------

/// A `FakeSources` that, once armed, rewrites a node file the first time the
/// engine asks for jobs (after the view's scan).
struct Seam {
    inner: FakeSources,
    armed: Mutex<Option<PathBuf>>,
}

impl Seam {
    fn new(inner: FakeSources) -> Seam {
        Seam {
            inner,
            armed: Mutex::new(None),
        }
    }

    fn arm(&self, path: PathBuf) {
        *self.armed.lock().unwrap() = Some(path);
    }
}

impl LinkSources for Seam {
    fn jobs(&self) -> &[JobFacts] {
        if let Some(path) = self.armed.lock().unwrap().take() {
            let text = fs::read_to_string(&path).unwrap();
            fs::write(&path, with_hand_edit(&text)).unwrap();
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

/// `text` with one more front-matter key before the closing fence: the edit a
/// person makes while the update is being planned.
fn with_hand_edit(text: &str) -> String {
    assert!(text.contains("\n---\n"));
    text.replacen("\n---\n", "\nhand_edit: true\n---\n", 1)
}

// ---------------------------------------------------------------------------
// Small readers
// ---------------------------------------------------------------------------

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn attention(node: &Value) -> Vec<String> {
    strings(&node["attention"])
}

/// `text` with `from` replaced by `to`; `from` must be there.
fn swap(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from:?} is not in {text:?}");
    text.replacen(from, to, 1)
}

fn approach(summary: &str, touches: &[&str], read: &[&str]) -> Value {
    json!({
        "summary": summary,
        "commits_to": ["one pass"],
        "touches": touches,
        "interfaces": { "changes": [], "uses": [] },
        "constraints_read": read,
    })
}

/// `g.b`'s approach exactly as its file states it.
fn approach_b() -> Value {
    approach("Do the b work in one pass.", &["src/b.rs"], &["g.a"])
}

// ===========================================================================
// The rig itself
// ===========================================================================

#[test]
fn the_seam_makes_an_update_plan_go_stale_between_the_view_and_the_write() {
    let rig = Rig::new();
    let seam = Seam::new(FakeSources::new());
    let path = rig.path_of("g.b");
    seam.arm(path.clone());
    let original = rig.text("g.b");

    let result = rig.engine.write::<EngineError, _>(&seam, |view| {
        let edit = FileOp::Edit {
            path: view.path_of("g.b").unwrap().to_path_buf(),
            read_sha256: view.sha256_of("g.b").unwrap().to_string(),
            edits: vec![KeyEdit::Set("title".into(), YamlOut::str("Renamed"))],
        };
        Ok((Changeset { ops: vec![edit] }, Vec::new()))
    });

    assert!(matches!(
        result.err(),
        Some(EngineError::WriteConflict { .. })
    ));
    assert_eq!(rig.text("g.b"), with_hand_edit(&original));
}

#[test]
fn the_fixture_reads_clean_with_every_file_agreeing_with_its_computed_status() {
    for (rig, a_status) in [
        (Rig::new(), "ready"),
        (Rig::with_job(JobState::Running), "in-progress"),
    ] {
        let list = rig.call("lambert.list", json!({ "flat": true })).unwrap();
        for row in list["nodes"].as_array().unwrap() {
            let id = row["node_id"].as_str().unwrap();
            if id != "dup.x" {
                assert_eq!(row["problems"], json!([]), "{id}");
            }
        }
        assert_eq!(rig.get("g.a")["status"], a_status);
        assert_eq!(rig.get("g.b")["status"], "ready");
        assert_eq!(rig.get("g")["status"], a_status);
        assert_eq!(rig.get("h")["status"], "ready");
        assert_eq!(rig.get("g.b")["attention"], json!([]));
        // Nothing was written back: the files already agreed.
        assert_eq!(rig.text("g.b"), {
            let fresh = Rig::new();
            fresh.text("g.b")
        });
    }
}

// ===========================================================================
// What the operation answers, and what it leaves alone
// ===========================================================================

#[test]
fn a_title_change_rewrites_only_the_title_and_updated_lines_and_keeps_comments_unknown_keys_and_body(
) {
    let rig = Rig::new();
    let original = rig.text("g");

    rig.update(json!({ "node_id": "g", "title": "Gadget renamed" }));

    let expected = swap(&original, "title: Gadget line\n", "title: Gadget renamed\n");
    let expected = swap(&expected, "updated: 2026-12-02", "updated: 2026-12-22");
    assert_eq!(rig.text("g"), expected);
}

#[test]
fn an_update_answers_changed_true_and_the_new_title_and_updated_date() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "g.b", "title": "Gadget part b renamed" }));

    assert_eq!(out["changed"], true);
    assert_eq!(out["node_id"], "g.b");
    assert_eq!(out["title"], "Gadget part b renamed");
    assert_eq!(out["updated"], TODAY);
    assert!(out.get("status_changed").is_none(), "{out}");
}

#[test]
fn an_update_answers_with_the_node_as_lambert_get_shapes_it_and_no_body() {
    let rig = Rig::new();

    let mut out = rig.update(json!({ "node_id": "g.b", "title": "Gadget part b renamed" }));

    assert!(
        out.get("body").is_none() && out.get("prd_body").is_none(),
        "{out}"
    );
    out.as_object_mut().unwrap().remove("changed");
    let read = rig
        .call(
            "lambert.get",
            json!({ "node_id": "g.b", "include_body": false }),
        )
        .unwrap();
    assert_eq!(out, read);
}

#[test]
fn a_plan_that_changes_nothing_answers_changed_false_and_leaves_bytes_and_history_alone() {
    let rig = Rig::new();
    let before = rig.files();

    let out = rig.update(json!({ "node_id": "g", "title": "Gadget line" }));

    assert_eq!(out["changed"], false);
    assert_eq!(rig.files(), before);
    assert!(rig.history("g").is_empty());
    assert_eq!(out["updated"], "2026-12-02");
}

#[test]
fn each_changed_field_gets_its_own_history_line_by_the_caller_at_the_time_of_the_call() {
    let rig = Rig::new();

    rig.update(json!({
        "node_id": "g.b",
        "title": "Gadget part b renamed",
        "done_when": "Part b works well.",
    }));

    let lines = rig.history("g.b");
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in &lines {
        assert_eq!(line.node_id, "g.b");
        assert_eq!(line.by, "tester");
        assert_eq!(line.at, rfc3339_central(now()));
        assert_eq!(line.at, NOW_CENTRAL);
        assert_ne!(line.forced, Some(true));
    }
    assert!(
        lines.iter().any(|l| l.change.contains("title")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.change.contains("done_when")),
        "{lines:?}"
    );
}

#[test]
fn only_the_fields_that_actually_change_get_history_lines() {
    let rig = Rig::new();

    rig.update(json!({
        "node_id": "g.b",
        "title": "Gadget part g.b",
        "done_when": "Part b works well.",
    }));

    let lines = rig.history("g.b");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].change.contains("done_when"), "{lines:?}");
}

#[test]
fn an_update_touches_only_the_target_nodes_file() {
    let rig = Rig::new();
    let before = rig.files();

    rig.update(json!({ "node_id": "g.b", "title": "Gadget part b renamed" }));

    let after = rig.files();
    let changed: Vec<&PathBuf> = after
        .iter()
        .filter(|(path, bytes)| before.get(*path) != Some(*bytes))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(changed, [&rig.path_of("g.b")]);
}

#[test]
fn an_unknown_id_is_not_found_naming_the_closest_id() {
    let rig = Rig::new();

    let err = rig.refused("not_found", json!({ "node_id": "solp", "title": "X" }));

    assert_eq!(err.extra["closest"], "solo");
}

#[test]
fn an_id_two_files_claim_is_duplicate_node_id_and_neither_file_changes() {
    let rig = Rig::new();

    let err = rig.refused(
        "duplicate_node_id",
        json!({ "node_id": "dup.x", "title": "X" }),
    );

    assert_eq!(strings(&err.extra["paths"]).len(), 2);
}

// ===========================================================================
// Fields that cannot be set
// ===========================================================================

#[test]
fn fields_that_belong_to_other_tools_are_invalid_args_and_change_nothing() {
    let rig = Rig::new();
    let cases = [
        json!({ "parent_id": "h" }),
        json!({ "mother_jobs": ["job-9"] }),
        json!({ "prs": ["o/r#1"] }),
        json!({ "plan_docs": ["docs/x.md"] }),
        json!({ "conflicts_with": ["g.a"] }),
        json!({ "resolution": [] }),
        json!({ "bogus": 1 }),
    ];
    for fields in cases {
        let mut args = fields.clone();
        args["node_id"] = json!("g.b");
        rig.refused("invalid_args", args);
    }
}

#[test]
fn a_field_of_the_wrong_type_is_invalid_args() {
    let rig = Rig::new();
    let cases = [
        json!({ "title": 7 }),
        json!({ "after": "g.a" }),
        json!({ "approach": "just do it" }),
        json!({ "force": "yes" }),
    ];
    for fields in cases {
        let mut args = fields.clone();
        args["node_id"] = json!("g.b");
        rig.refused("invalid_args", args);
    }
}

// ===========================================================================
// Title, done_when, after
// ===========================================================================

#[test]
fn a_title_that_is_empty_blank_or_spans_lines_is_invalid_args() {
    let rig = Rig::new();
    for title in ["", "   ", "two\nlines"] {
        rig.refused("invalid_args", json!({ "node_id": "g.b", "title": title }));
    }
}

#[test]
fn a_done_when_that_is_empty_or_spans_lines_is_invalid_args() {
    let rig = Rig::new();
    for done_when in ["", "   ", "first\nsecond"] {
        rig.refused(
            "invalid_args",
            json!({ "node_id": "g.b", "done_when": done_when }),
        );
    }
}

#[test]
fn a_done_when_change_is_written_as_one_line() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "g.b", "done_when": "Part b works well." }));

    assert_eq!(out["done_when"], "Part b works well.");
    assert!(rig
        .text("g.b")
        .contains("\ndone_when: Part b works well.\n"));
}

#[test]
fn after_entries_that_are_not_node_ids_are_invalid_args() {
    let rig = Rig::new();
    for after in [
        json!(["Not An Id"]),
        json!([""]),
        json!(["g.A"]),
        json!(["g.a", "x y"]),
    ] {
        rig.refused("invalid_args", json!({ "node_id": "g.b", "after": after }));
    }
}

#[test]
fn waiting_on_a_sibling_that_is_not_done_blocks_the_task_and_says_so() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "g.b", "after": ["g.a"] }));

    assert!(rig.text("g.b").contains("\nafter: [g.a]\n"));
    assert_eq!(out["status"], "blocked");
    assert_eq!(
        out["status_changed"],
        json!({ "from": "ready", "to": "blocked" })
    );
    assert!(strings(&out["blocked_on"]).contains(&"g.a".to_string()));
}

// ===========================================================================
// Priority and tags: roots only
// ===========================================================================

#[test]
fn priority_and_tags_are_set_on_a_root() {
    let rig = Rig::new();
    let original = rig.text("g");

    let out = rig.update(json!({
        "node_id": "g",
        "priority": "high",
        "tags": ["gadgets", "audio"],
    }));

    assert_eq!(out["priority"], "high");
    assert_eq!(out["tags"], json!(["gadgets", "audio"]));
    let expected = swap(&original, "priority: medium\n", "priority: high\n");
    let expected = swap(&expected, "tags: [gadgets]\n", "tags: [gadgets, audio]\n");
    let expected = swap(&expected, "updated: 2026-12-02", "updated: 2026-12-22");
    assert_eq!(rig.text("g"), expected);
    assert_eq!(rig.history("g").len(), 2);
}

#[test]
fn priority_and_tags_on_a_node_below_a_root_are_invalid_args() {
    let rig = Rig::new();
    for fields in [
        json!({ "priority": "high" }),
        json!({ "tags": ["gadgets"] }),
        json!({ "priority": "high", "tags": ["gadgets"] }),
    ] {
        for id in ["g.a", "h.k", "h.k.t"] {
            let mut args = fields.clone();
            args["node_id"] = json!(id);
            rig.refused("invalid_args", args);
        }
    }
}

#[test]
fn a_priority_outside_the_four_and_a_tag_that_is_not_kebab_case_are_invalid_args() {
    let rig = Rig::new();
    rig.refused(
        "invalid_args",
        json!({ "node_id": "g", "priority": "urgent" }),
    );
    for tags in [
        json!(["Not Kebab"]),
        json!(["under_score"]),
        json!(["ok", "Bad"]),
        json!([""]),
    ] {
        rig.refused("invalid_args", json!({ "node_id": "g", "tags": tags }));
    }
}

// ===========================================================================
// Grain, framer mode
// ===========================================================================

#[test]
fn a_grain_or_framer_mode_outside_the_allowed_values_is_invalid_args() {
    let rig = Rig::new();
    rig.refused("invalid_args", json!({ "node_id": "h.p", "grain": "epic" }));
    rig.refused(
        "invalid_args",
        json!({ "node_id": "h.p", "framer_mode": "yolo" }),
    );
}

#[test]
fn turning_a_goal_that_has_children_into_a_task_is_task_has_children() {
    let rig = Rig::new();

    rig.refused(
        "task_has_children",
        json!({ "node_id": "h.k", "grain": "task" }),
    );
}

#[test]
fn a_childless_goal_that_fails_the_gate_is_not_trivial_and_names_every_failed_test() {
    let rig = Rig::new();

    let err = rig.refused("not_trivial", json!({ "node_id": "h.e", "grain": "task" }));

    let failed: Vec<&str> = err.extra["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["test"].as_str().unwrap())
        .collect();
    assert_eq!(
        failed,
        [
            "approach_committed",
            "touches_count",
            "one_done_when",
            "nothing_open"
        ]
    );
}

#[test]
fn only_the_gate_tests_that_fail_are_named() {
    let rig = Rig::new();

    let err = rig.refused("not_trivial", json!({ "node_id": "h.f", "grain": "task" }));

    let failed: Vec<&str> = err.extra["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["test"].as_str().unwrap())
        .collect();
    assert_eq!(failed, ["touches_count", "one_done_when"]);
}

#[test]
fn a_childless_goal_that_passes_the_gate_in_the_same_call_becomes_a_task() {
    let rig = Rig::new();

    let out = rig.update(json!({
        "node_id": "h.p",
        "grain": "task",
        "approach": approach("Ship it in one pass.", &["src/p.rs"], &["h"]),
        "done_when": "It ships.",
    }));

    assert_eq!(out["grain"], "task");
    assert!(rig.text("h.p").contains("\ngrain: task\n"));
    assert_eq!(out["status"], "ready");
}

#[test]
fn a_childless_goal_that_passed_the_gate_in_an_earlier_call_becomes_a_task() {
    let rig = Rig::new();
    rig.update(json!({
        "node_id": "h.q",
        "approach": approach("Ship it in one pass.", &["src/q.rs"], &["h"]),
        "done_when": "It ships.",
    }));

    let out = rig.update(json!({ "node_id": "h.q", "grain": "task" }));

    assert_eq!(out["grain"], "task");
    assert!(rig.text("h.q").contains("\ngrain: task\n"));
}

#[test]
fn framer_mode_set_on_a_goal_leaves_its_childrens_files_byte_identical() {
    let rig = Rig::new();
    let (a, b) = (rig.text("g.a"), rig.text("g.b"));

    let out = rig.update(json!({ "node_id": "g", "framer_mode": "pick_and_record" }));

    assert_eq!(out["framer_mode"], "pick_and_record");
    assert!(rig.text("g").contains("\nframer_mode: pick_and_record\n"));
    assert_eq!(rig.text("g.a"), a);
    assert_eq!(rig.text("g.b"), b);
}

#[test]
fn framer_mode_can_be_set_on_a_task() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "g.b", "framer_mode": "stop_and_ask" }));

    assert_eq!(out["framer_mode"], "stop_and_ask");
    assert!(rig.text("g.b").contains("\nframer_mode: stop_and_ask\n"));
}

// ===========================================================================
// Blocking and unblocking
// ===========================================================================

#[test]
fn declaring_a_block_on_the_operator_with_a_reason_blocks_the_task_and_says_ready_to_blocked() {
    let rig = Rig::new();

    let out = rig.update(json!({
        "node_id": "g.b",
        "status": "blocked",
        "blocked_on": "operator",
        "blocked_reason": "Waiting on a decision.",
    }));

    assert_eq!(out["status"], "blocked");
    assert_eq!(
        out["status_changed"],
        json!({ "from": "ready", "to": "blocked" })
    );
    assert!(strings(&out["blocked_on"]).contains(&"operator".to_string()));
    assert_eq!(out["operator_question"], "Waiting on a decision.");
    assert!(attention(&out).contains(&"blocked_on_operator".to_string()));
    assert!(rig.text("g.b").contains("\nstatus: blocked\n"));
}

#[test]
fn blocked_on_may_be_given_as_a_list() {
    let rig = Rig::new();

    let out = rig.update(json!({
        "node_id": "g.b",
        "status": "blocked",
        "blocked_on": ["operator"],
        "blocked_reason": "Waiting on a decision.",
    }));

    assert_eq!(out["status"], "blocked");
}

#[test]
fn a_block_on_the_operator_without_a_reason_is_invalid_args() {
    let rig = Rig::new();

    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "blocked", "blocked_on": "operator" }),
    );
    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "blocked_on": "operator" }),
    );
}

#[test]
fn a_blocked_status_that_does_not_wait_on_the_operator_is_invalid_args() {
    let rig = Rig::new();

    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "blocked" }),
    );
    rig.refused(
        "invalid_args",
        json!({
            "node_id": "g.b",
            "status": "blocked",
            "blocked_on": ["g.a"],
            "blocked_reason": "Waiting on a.",
        }),
    );
}

#[test]
fn declaring_blocked_on_a_job_is_invalid_args() {
    let rig = Rig::new();

    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "blocked", "blocked_on": "job:x" }),
    );
    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "blocked", "blocked_on": ["job:x"] }),
    );
}

fn blocked_task_rig() -> Rig {
    let rig = Rig::new();
    let text = rig.text("g.b");
    let text = swap(&text, "status: ready\n", "status: blocked\n");
    let text = swap(
        &text,
        "parent_id: g\n",
        "parent_id: g\nblocked_on: [operator]\nblocked_reason: Waiting on a decision.\n",
    );
    rig.set_text("g.b", &text);
    rig
}

#[test]
fn clearing_the_blocked_on_list_removes_the_reason_and_the_task_is_ready_again() {
    for cleared in [json!(null), json!([])] {
        let rig = blocked_task_rig();
        assert_eq!(rig.get("g.b")["status"], "blocked");

        let out = rig.update(json!({ "node_id": "g.b", "blocked_on": cleared }));

        let text = rig.text("g.b");
        assert!(!text.contains("blocked_reason"), "{cleared}: {text}");
        assert!(
            !strings(&rig.get("g.b")["blocked_on"]).contains(&"operator".to_string()),
            "{cleared}"
        );
        assert_eq!(out["status"], "ready", "{cleared}");
        assert_eq!(
            out["status_changed"],
            json!({ "from": "blocked", "to": "ready" }),
            "{cleared}"
        );
        assert!(text.contains("\nstatus: ready\n"), "{cleared}: {text}");
        assert_eq!(rig.get("g.b")["status"], "ready", "{cleared}");
    }
}

#[test]
fn a_blocked_reason_can_be_cleared_with_null() {
    let rig = blocked_task_rig();

    rig.update(json!({
        "node_id": "g.b",
        "blocked_on": null,
        "blocked_reason": null,
    }));

    assert!(!rig.text("g.b").contains("blocked_reason"));
}

// ===========================================================================
// Declared status
// ===========================================================================

#[test]
fn a_task_status_that_follows_its_jobs_is_invalid_args_naming_jobs_even_when_it_equals_the_files() {
    let rig = Rig::new();

    for status in ["ready", "in-progress", "framing"] {
        let err = rig.refused(
            "invalid_args",
            json!({ "node_id": "g.b", "status": status }),
        );
        assert!(err.detail.contains("jobs"), "{status}: {}", err.detail);
    }
}

#[test]
fn a_framed_goals_status_is_invalid_args_naming_its_children_even_when_it_equals_the_files() {
    let rig = Rig::new();

    for status in ["ready", "in-progress", "done"] {
        let err = rig.refused("invalid_args", json!({ "node_id": "g", "status": status }));
        assert!(err.detail.contains("children"), "{status}: {}", err.detail);
    }
}

#[test]
fn a_status_outside_the_six_is_invalid_args() {
    let rig = Rig::new();

    rig.refused(
        "invalid_args",
        json!({ "node_id": "solo", "status": "finished" }),
    );
}

#[test]
fn a_goal_with_no_children_may_be_declared_any_status() {
    let rig = Rig::new();

    for status in ["in-progress", "done", "framing", "ready"] {
        let out = rig.update(json!({ "node_id": "solo", "status": status }));

        assert_eq!(out["status"], status);
        assert!(rig.text("solo").contains(&format!("\nstatus: {status}\n")));
    }
}

#[test]
fn abandoning_a_task_in_favour_of_a_sibling_records_the_successor() {
    let rig = Rig::new();

    let out = rig.update(json!({
        "node_id": "g.b",
        "status": "abandoned",
        "superseded_by": "g.a",
    }));

    assert_eq!(out["status"], "abandoned");
    assert_eq!(
        out["status_changed"],
        json!({ "from": "ready", "to": "abandoned" })
    );
    let text = rig.text("g.b");
    assert!(text.contains("\nstatus: abandoned\n"), "{text}");
    assert!(text.contains("\nsuperseded_by: g.a\n"), "{text}");
}

#[test]
fn abandoning_without_a_successor_is_allowed() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "g.b", "status": "abandoned" }));

    assert_eq!(out["status"], "abandoned");
}

#[test]
fn a_successor_outside_the_tree_or_missing_is_invalid_args() {
    let rig = Rig::new();

    for successor in ["other", "g.zzz", "not an id"] {
        rig.refused(
            "invalid_args",
            json!({ "node_id": "g.b", "status": "abandoned", "superseded_by": successor }),
        );
    }
}

#[test]
fn done_on_a_task_with_a_live_job_is_jobs_active_naming_the_job_and_changes_nothing() {
    for state in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let rig = Rig::with_job(state);

        let err = rig.refused("jobs_active", json!({ "node_id": "g.a", "status": "done" }));

        assert_eq!(err.extra["job_ids"], json!(["job-1"]), "{state:?}");
        assert!(rig.history("g.a").is_empty(), "{state:?}");
    }
}

#[test]
fn done_with_force_on_a_task_with_a_live_job_is_written_and_logged_as_forced() {
    let rig = Rig::with_job(JobState::Running);

    let out = rig.update(json!({ "node_id": "g.a", "status": "done", "force": true }));

    assert_eq!(out["changed"], true);
    assert!(rig.text("g.a").contains("\nstatus: done\n"));
    let lines = rig.history("g.a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].forced, Some(true));
}

#[test]
fn a_forced_done_the_jobs_disagree_with_is_kept_and_the_node_carries_status_drift() {
    let rig = Rig::with_job(JobState::Running);

    let out = rig.update(json!({ "node_id": "g.a", "status": "done", "force": true }));

    assert!(
        attention(&out).contains(&"status_drift".to_string()),
        "{out}"
    );
    assert_eq!(
        out["status"], "in-progress",
        "the computed status still follows the job"
    );
    assert!(out.get("status_changed").is_none(), "{out}");
    rig.get("g.a");
    assert!(
        rig.text("g.a").contains("\nstatus: done\n"),
        "a later read leaves the declaration alone"
    );
}

#[test]
fn done_on_a_task_without_a_live_job_and_without_force_is_invalid_args() {
    let rig = Rig::new();

    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "done" }),
    );
    rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "status": "done", "force": false }),
    );
}

#[test]
fn done_on_a_task_whose_only_jobs_failed_or_were_cancelled_is_invalid_args_not_jobs_active() {
    for state in [JobState::Failed, JobState::Cancelled] {
        let rig = Rig::with_job(state);

        rig.refused(
            "invalid_args",
            json!({ "node_id": "g.a", "status": "done" }),
        );
    }
}

// ===========================================================================
// Approach
// ===========================================================================

#[test]
fn the_first_approach_commit_needs_no_reason_and_is_stamped_now_with_the_chicago_offset() {
    let rig = Rig::new();
    let body = approach("Do it in one pass.", &["src/s.rs"], &["solo"]);

    let out = rig.update(json!({ "node_id": "solo", "approach": body }));

    assert_eq!(out["approach"]["summary"], "Do it in one pass.");
    assert_eq!(out["approach"]["commits_to"], json!(["one pass"]));
    assert_eq!(out["approach"]["touches"], json!(["src/s.rs"]));
    assert_eq!(
        out["approach"]["interfaces"],
        json!({ "changes": [], "uses": [] })
    );
    assert_eq!(out["approach"]["constraints_read"], json!(["solo"]));
    assert_eq!(out["approach"]["committed_at"], NOW_CENTRAL);
    assert!(rig.text("solo").contains(NOW_CENTRAL));
    assert_eq!(rig.history("solo").len(), 1);
}

#[test]
fn an_approach_with_only_a_summary_commits_with_empty_lists() {
    let rig = Rig::new();

    let out = rig.update(json!({ "node_id": "solo", "approach": { "summary": "Just this." } }));

    assert_eq!(out["approach"]["summary"], "Just this.");
    assert_eq!(out["approach"]["touches"], json!([]));
    assert_eq!(out["approach"]["commits_to"], json!([]));
    assert_eq!(out["approach"]["constraints_read"], json!([]));
}

#[test]
fn an_approach_with_a_missing_or_empty_summary_or_a_foreign_key_is_invalid_args() {
    let rig = Rig::new();
    let cases = [
        json!({}),
        json!({ "summary": "" }),
        json!({ "summary": "   " }),
        json!({ "summary": "Ok", "committed_at": "2026-12-22" }),
        json!({ "summary": "Ok", "pick_reason": [] }),
        json!({ "summary": "Ok", "bogus": 1 }),
        json!({ "summary": "Ok", "touches": [1] }),
        json!({ "summary": "Ok", "touches": "src/a.rs" }),
        json!({ "summary": "Ok", "interfaces": { "changes": [], "bogus": [] } }),
    ];
    for body in cases {
        rig.refused(
            "invalid_args",
            json!({ "node_id": "solo", "approach": body }),
        );
    }
}

#[test]
fn changing_an_existing_approach_without_a_reason_is_reason_required_and_writes_nothing() {
    let rig = Rig::new();

    rig.refused(
        "reason_required",
        json!({
            "node_id": "g.b",
            "approach": approach("Do it another way.", &["src/b.rs"], &["g.a"]),
        }),
    );
    assert!(rig.history("g.b").is_empty());
}

#[test]
fn changing_an_approach_with_a_reason_restamps_it_and_logs_the_reason() {
    let rig = Rig::new();

    let out = rig.update(json!({
        "node_id": "g.b",
        "approach": approach("Do it another way.", &["src/b.rs", "src/b2.rs"], &["g.a"]),
        "reason": "The first way hit a wall.",
    }));

    assert_eq!(out["approach"]["summary"], "Do it another way.");
    assert_eq!(out["approach"]["touches"], json!(["src/b.rs", "src/b2.rs"]));
    assert_eq!(out["approach"]["committed_at"], NOW_CENTRAL);
    assert!(rig.text("g.b").contains(NOW_CENTRAL));
    let lines = rig.history("g.b");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0].reason.as_deref(),
        Some("The first way hit a wall.")
    );
}

#[test]
fn changing_an_approach_keeps_the_picks_already_recorded_in_it() {
    let rig = Rig::new();
    let picks = rig.get("g.a")["approach"]["pick_reason"].clone();
    assert_eq!(picks.as_array().unwrap().len(), 1);

    let out = rig.update(json!({
        "node_id": "g.a",
        "approach": approach("Do it another way.", &["src/a.rs"], &["g"]),
        "reason": "The first way hit a wall.",
    }));

    assert_eq!(out["approach"]["pick_reason"], picks);
    assert_eq!(rig.get("g.a")["approach"]["pick_reason"], picks);
}

#[test]
fn sending_the_approach_it_already_has_changes_nothing() {
    let rig = Rig::new();
    let before = rig.files();

    let out = rig.update(json!({ "node_id": "g.b", "approach": approach_b() }));

    assert_eq!(out["changed"], false);
    assert_eq!(rig.files(), before);
    assert!(rig.history("g.b").is_empty());
}

#[test]
fn sending_the_approach_it_already_has_needs_no_reason_even_when_a_reason_is_given() {
    let rig = Rig::new();
    let before = rig.files();

    let out = rig.update(json!({
        "node_id": "g.b",
        "approach": approach_b(),
        "reason": "Nothing changed.",
    }));

    assert_eq!(out["changed"], false);
    assert_eq!(rig.files(), before);
}

#[test]
fn an_approach_change_on_a_task_with_a_live_job_is_job_active_before_it_is_reason_required() {
    let rig = Rig::with_job(JobState::Running);
    let other_way = approach("Do it another way.", &["src/a.rs"], &["g"]);

    rig.refused(
        "job_active",
        json!({ "node_id": "g.a", "approach": other_way }),
    );
    rig.refused(
        "job_active",
        json!({
            "node_id": "g.a",
            "approach": other_way,
            "reason": "Changed my mind.",
        }),
    );
    assert!(rig.history("g.a").is_empty());
}

#[test]
fn a_changed_approach_upstream_puts_the_readers_in_approach_changed_upstream() {
    let rig = Rig::new();
    assert!(!attention(&rig.get("g.b")).contains(&"approach_changed_upstream".to_string()));

    rig.update(json!({
        "node_id": "g.a",
        "approach": approach("Do it another way.", &["src/a.rs"], &["g"]),
        "reason": "The first way hit a wall.",
    }));

    assert!(attention(&rig.get("g.b")).contains(&"approach_changed_upstream".to_string()));
}

// ===========================================================================
// Approach: the estimate and the names it creates
// ===========================================================================

impl Rig {
    /// `g.b` with a stored estimate of 120 that creates `Widget::new`.
    fn with_sized_b() -> Rig {
        let rig = Rig::new();
        let text = swap(
            &rig.text("g.b"),
            "    uses: []\n",
            "    uses: []\n    creates: [\"Widget::new\"]\n",
        );
        let text = swap(
            &text,
            "committed_at: 2026-12-05\n",
            "committed_at: 2026-12-05\n  estimated_lines: 120\n",
        );
        rig.set_text("g.b", &text);
        rig
    }

    /// The estimate and created names `g.b`'s file holds now.
    fn sized_b(&self) -> (u64, Vec<String>) {
        let approach = self.get("g.b")["approach"].clone();
        let text = self.text("g.b");
        let front = text.split("\n---\n").next().unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(front).unwrap();
        let stored = &yaml["approach"];
        let estimate = stored["estimated_lines"].as_u64().unwrap_or(0);
        let creates: Vec<String> = stored["interfaces"]["creates"]
            .as_sequence()
            .map(|s| s.iter().map(|v| v.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        assert_eq!(
            approach["estimated_lines"].as_u64().unwrap_or(0),
            estimate,
            "get agrees with the file: {approach}"
        );
        (estimate, creates)
    }
}

/// `g.b`'s stored approach with `change` made to what the caller sends.
fn sized_b_sending(change: impl FnOnce(&mut Value)) -> Value {
    let mut body = approach_b();
    change(&mut body);
    body
}

#[test]
fn an_approach_change_that_leaves_out_the_estimate_and_creates_keeps_the_stored_ones() {
    let without_interfaces = |body: &mut Value| {
        body.as_object_mut().unwrap().remove("interfaces");
    };
    for leave_interfaces_out in [false, true] {
        let rig = Rig::with_sized_b();
        let body = sized_b_sending(|body| {
            body["summary"] = json!("Do it another way.");
            if leave_interfaces_out {
                without_interfaces(body);
            }
        });

        let out = rig.update(json!({ "node_id": "g.b", "approach": body, "reason": "Why." }));

        assert_eq!(out["changed"], true);
        assert_eq!(out["approach"]["summary"], "Do it another way.");
        assert_eq!(
            rig.sized_b(),
            (120, vec!["Widget::new".to_string()]),
            "interfaces left out: {leave_interfaces_out}"
        );
    }
}

#[test]
fn an_explicit_zero_estimate_and_an_empty_creates_clear_the_stored_ones() {
    let rig = Rig::with_sized_b();
    let body = sized_b_sending(|body| {
        body["estimated_lines"] = json!(0);
        body["interfaces"]["creates"] = json!([]);
    });

    let out = rig.update(json!({ "node_id": "g.b", "approach": body, "reason": "Unsure now." }));

    assert_eq!(out["changed"], true);
    assert_eq!(rig.sized_b(), (0, Vec::new()));
    assert!(
        !rig.text("g.b").contains("creates"),
        "an empty creates is not written"
    );
}

#[test]
fn changing_only_the_estimate_needs_a_reason_and_is_written() {
    let rig = Rig::with_sized_b();
    let body = sized_b_sending(|body| body["estimated_lines"] = json!(80));

    rig.refused(
        "reason_required",
        json!({ "node_id": "g.b", "approach": body }),
    );
    let out = rig.update(json!({ "node_id": "g.b", "approach": body, "reason": "Smaller." }));

    assert_eq!(out["changed"], true);
    assert_eq!(rig.sized_b(), (80, vec!["Widget::new".to_string()]));
    assert_eq!(rig.history("g.b").len(), 1);
}

#[test]
fn changing_only_the_created_names_needs_a_reason_and_is_written() {
    let rig = Rig::with_sized_b();
    let body = sized_b_sending(|body| {
        body["interfaces"]["creates"] = json!(["Widget::draw"]);
    });

    rig.refused(
        "reason_required",
        json!({ "node_id": "g.b", "approach": body }),
    );
    let out = rig.update(json!({ "node_id": "g.b", "approach": body, "reason": "Renamed." }));

    assert_eq!(out["changed"], true);
    assert_eq!(rig.sized_b(), (120, vec!["Widget::draw".to_string()]));
    assert_eq!(rig.history("g.b").len(), 1);
}

#[test]
fn sending_the_stored_estimate_and_creates_or_neither_changes_nothing() {
    let sent_again = sized_b_sending(|body| {
        body["estimated_lines"] = json!(120);
        body["interfaces"]["creates"] = json!(["Widget::new"]);
    });
    for body in [sent_again, approach_b()] {
        let rig = Rig::with_sized_b();
        let before = rig.files();

        let out = rig.update(json!({ "node_id": "g.b", "approach": body }));

        assert_eq!(out["changed"], false, "{body}");
        assert_eq!(rig.files(), before, "{body}");
    }
}

// ===========================================================================
// Requirements revised
// ===========================================================================

fn revise(rig: &Rig, description: &str) -> Value {
    rig.update(json!({
        "node_id": "g",
        "requirements_revised": { "description": description },
    }))
}

#[test]
fn a_requirements_revision_on_a_root_appends_one_event_with_the_next_epoch() {
    let rig = Rig::new();

    let out = revise(&rig, "Scope now covers exports");

    assert_eq!(out["changed"], true);
    let events = rig.revisions("g");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].payload,
        json!({ "root_id": "g", "epoch": 1, "change_summary": "Scope now covers exports" })
    );
    assert_eq!(rig.engine.events().current_epoch("g").unwrap(), 1);
}

#[test]
fn a_requirements_revision_writes_current_epoch_into_the_root_and_keeps_the_rest_of_the_file() {
    let rig = Rig::new();
    let original = rig.text("g");

    revise(&rig, "Scope now covers exports");

    let text = rig.text("g");
    assert!(text.contains("\ncurrent_epoch: 1\n"), "{text}");
    let rest = swap(&text, "current_epoch: 1\n", "");
    let rest = rest.replace("updated: 2026-12-22", "updated: 2026-12-02");
    assert_eq!(
        rest, original,
        "comments, unknown keys and the body survive"
    );
    let fence = text.find("\n---\n# Gadget").unwrap();
    assert!(
        text[..fence].ends_with("current_epoch: 1"),
        "appended last in the front matter"
    );
}

#[test]
fn a_requirements_revision_is_logged_as_a_history_line() {
    let rig = Rig::new();

    revise(&rig, "Scope now covers exports");

    let lines = rig.history("g");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0].change,
        "requirements revised: epoch 1 (Scope now covers exports)"
    );
    assert_eq!(lines[0].at, NOW_CENTRAL);
}

#[test]
fn a_second_revision_is_epoch_two_with_two_events_and_one_current_epoch_line() {
    let rig = Rig::new();
    revise(&rig, "Scope now covers exports");

    let out = revise(&rig, "Exports are out again");

    assert_eq!(out["changed"], true);
    // Sessions are read in no promised order.
    let mut epochs: Vec<u64> = rig
        .revisions("g")
        .iter()
        .map(|e| e.payload["epoch"].as_u64().unwrap())
        .collect();
    epochs.sort_unstable();
    assert_eq!(epochs, [1, 2]);
    let text = rig.text("g");
    assert_eq!(text.matches("current_epoch:").count(), 1, "{text}");
    assert!(text.contains("\ncurrent_epoch: 2\n"), "{text}");
}

#[test]
fn a_revision_makes_older_framed_nodes_carry_epoch_superseded() {
    let rig = Rig::new();
    assert!(!attention(&rig.get("g.b")).contains(&"epoch_superseded".to_string()));

    revise(&rig, "Scope now covers exports");

    assert!(attention(&rig.get("g.b")).contains(&"epoch_superseded".to_string()));
}

#[test]
fn requirements_revised_with_any_other_field_beside_it_is_invalid_args_and_appends_no_event() {
    let rig = Rig::new();
    let revised = json!({ "description": "Scope now covers exports" });
    let beside = [
        json!({ "title": "Gadget renamed" }),
        json!({ "reason": "Because." }),
        json!({ "force": true }),
        json!({ "priority": "high" }),
    ];
    for extra in beside {
        let mut args = extra.clone();
        args["node_id"] = json!("g");
        args["requirements_revised"] = revised.clone();
        rig.refused("invalid_args", args);
    }
    assert!(rig.revisions("g").is_empty());
}

#[test]
fn a_requirements_revision_with_a_blank_description_is_invalid_args_and_appends_no_event() {
    let rig = Rig::new();

    for description in ["", "   ", "\n"] {
        rig.refused(
            "invalid_args",
            json!({ "node_id": "g", "requirements_revised": { "description": description } }),
        );
    }
    assert!(rig.revisions("g").is_empty());
}

#[test]
fn a_requirements_revision_on_a_node_below_a_root_is_invalid_args_and_appends_no_event() {
    let rig = Rig::new();

    for id in ["g.a", "h.k", "h.k.t"] {
        rig.refused(
            "invalid_args",
            json!({ "node_id": id, "requirements_revised": { "description": "Scope grew" } }),
        );
    }
    assert!(rig.revisions("g").is_empty());
    assert!(rig.revisions("h").is_empty());
    assert!(rig.engine.events().sessions().unwrap().is_empty());
}

// ===========================================================================
// Write conflicts (the seam)
// ===========================================================================

#[test]
fn an_edit_made_while_the_update_is_planned_is_write_conflict_and_survives_byte_for_byte() {
    let rig = Rig::new();
    let seam = Seam::new(FakeSources::new());
    let original = rig.text("g.b");
    seam.arm(rig.path_of("g.b"));

    let err = rig
        .call_with(
            &seam,
            TOOL,
            json!({ "node_id": "g.b", "title": "Gadget part b renamed" }),
        )
        .expect_err("the file changed under the plan");

    assert_eq!(err.code, "write_conflict", "{}", err.to_json());
    assert_eq!(rig.text("g.b"), with_hand_edit(&original));
    assert!(rig.history("g.b").is_empty());
}

#[test]
fn retrying_an_update_after_a_write_conflict_succeeds_and_keeps_the_other_edit() {
    let rig = Rig::new();
    let seam = Seam::new(FakeSources::new());
    let original = rig.text("g.b");
    seam.arm(rig.path_of("g.b"));
    let args = json!({ "node_id": "g.b", "title": "Gadget part b renamed" });
    rig.call_with(&seam, TOOL, args.clone())
        .expect_err("conflict");

    let out = rig.call_with(&seam, TOOL, args).expect("the retry applies");

    assert_eq!(out["changed"], true);
    let expected = swap(
        &with_hand_edit(&original),
        "title: Gadget part g.b\n",
        "title: Gadget part b renamed\n",
    );
    let expected = swap(&expected, "updated: 2026-12-05", "updated: 2026-12-22");
    assert_eq!(rig.text("g.b"), expected);
    assert_eq!(rig.history("g.b").len(), 1);
}

#[test]
fn a_conflict_after_the_revision_event_says_so_and_a_retry_writes_the_mirror_without_a_second_event(
) {
    let rig = Rig::new();
    let seam = Seam::new(FakeSources::new());
    let original = rig.text("g");
    seam.arm(rig.path_of("g"));
    let args = json!({
        "node_id": "g",
        "requirements_revised": { "description": "Scope now covers exports" },
    });

    let err = rig
        .call_with(&seam, TOOL, args.clone())
        .expect_err("the root changed under the plan");

    assert_eq!(err.code, "write_conflict");
    assert_eq!(
        err.detail,
        "requirements revision recorded as epoch 1; current_epoch not written, re-read and retry"
    );
    assert_eq!(rig.revisions("g").len(), 1, "the event was appended");
    assert_eq!(rig.text("g"), with_hand_edit(&original));
    assert!(rig.history("g").is_empty());

    let out = rig.call_with(&seam, TOOL, args).expect("the retry applies");

    assert_eq!(out["changed"], true);
    assert_eq!(
        rig.revisions("g").len(),
        1,
        "a retry appends no second event"
    );
    let text = rig.text("g");
    assert!(text.contains("\ncurrent_epoch: 1\n"), "{text}");
    assert!(text.contains("\nhand_edit: true\n"), "{text}");

    let next = revise(&rig, "Exports are out again");

    assert_eq!(next["changed"], true);
    assert_eq!(rig.revisions("g").len(), 2);
    assert!(rig.text("g").contains("\ncurrent_epoch: 2\n"));
}

// ===========================================================================
// What `after` may name: only newly added entries are checked
// ===========================================================================

/// The fixture plus `h.p.t`, a task of another goal under `h`.
fn rig_with_a_cousin_task() -> Rig {
    let rig = Rig::new();
    rig.set_text(
        "h.p.t",
        &task_text(
            "h.p.t",
            "ready",
            "",
            &approach_block("pt", "h", false),
            "The cousin is done.",
        ),
    );
    rig
}

/// `g.b` with an `after` entry, written by hand, that names no node.
fn rig_with_an_old_bad_after() -> Rig {
    let rig = Rig::new();
    let text = rig.text("g.b");
    rig.set_text(
        "g.b",
        &swap(&text, "lineage:\n", "after: [g.ghost]\nlineage:\n"),
    );
    rig
}

#[test]
fn a_task_may_be_updated_to_come_after_a_task_of_another_goal_and_then_waits_for_it() {
    let rig = rig_with_a_cousin_task();

    let out = rig.update(json!({ "node_id": "h.k.t", "after": ["h.p.t"] }));

    assert_eq!(out["status"], "blocked", "{out}");
    assert_eq!(strings(&out["blocked_on"]), ["h.p.t"]);
    assert_eq!(out["problems"], json!([]), "{out}");
    assert!(rig.text("h.k.t").contains("\nafter: [h.p.t]\n"));
}

#[test]
fn an_update_adding_an_after_that_may_not_be_named_is_refused_saying_what_is_allowed() {
    let rig = rig_with_a_cousin_task();
    // Itself, its parent, its root, another root's nodes, goals that are not
    // siblings, a node that does not exist, and (for a goal) a descendant.
    let cases = [
        ("h.k.t", "h.k.t"),
        ("h.k.t", "h.k"),
        ("h.k.t", "h"),
        ("h.k.t", "other"),
        ("h.k.t", "g.a"),
        ("h.k.t", "h.e"),
        ("h.k.t", "h.k.ghost"),
        ("h.k", "h.k.t"),
        ("h.k", "h.k"),
    ];
    for (id, target) in cases {
        let err = rig
            .refused("invalid_args", json!({ "node_id": id, "after": [target] }))
            .to_json();
        assert_eq!(
            err["problem"], "after_not_sibling",
            "{id} after {target}: {err}"
        );
        let detail = err["detail"].as_str().unwrap();
        assert!(
            detail.contains("sibling") && detail.contains("task"),
            "{id} after {target}: {detail}"
        );
    }
}

#[test]
fn an_update_that_keeps_or_drops_an_old_bad_after_entry_succeeds() {
    let rig = rig_with_an_old_bad_after();

    rig.update(json!({ "node_id": "g.b", "after": ["g.ghost", "g.a"] }));
    assert!(rig.text("g.b").contains("\nafter: [g.ghost, g.a]\n"));

    rig.update(json!({ "node_id": "g.b", "after": ["g.a"] }));
    assert!(rig.text("g.b").contains("\nafter: [g.a]\n"));
}

#[test]
fn an_old_bad_after_entry_does_not_excuse_a_newly_added_one() {
    let rig = rig_with_an_old_bad_after();

    let err = rig.refused(
        "invalid_args",
        json!({ "node_id": "g.b", "after": ["g.ghost", "other"] }),
    );

    assert_eq!(err.to_json()["problem"], "after_not_sibling");
}
