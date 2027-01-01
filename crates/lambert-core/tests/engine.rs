//! The engine rules (L5b), stated as tests: the one read pipeline (scan, tree,
//! links, computed statuses, edge-triggered status write-back, attention) and
//! the one write flow (lock, fresh view, all-or-none apply, history).
//!
//! Most tests copy the `board` fixture (root `demo`, goal `demo.server` with
//! tasks `demo.server.api` and `demo.server.store`, tasks `demo.client`,
//! `demo.docs` and `demo.plain`, and the childless goal `demo.empty`) into a
//! temp dir and open an engine on it, with a second temp dir as the state dir.
//! Every task in that fixture is `ready` on file, but its tasks all touch
//! one file, so siblings conflict and compute as `blocked` until `untangle`
//! gives each its own.
//!
//! Facts the tests lean on:
//!
//! - A job reaches a task through a `Node:` line in its plan, which
//!   `JobFactsExt::names_nodes` scripts.
//! - Status write-back is edge-triggered: a node's first sight only records
//!   its computed status. So a test that expects a write first makes one call
//!   that records `ready`, and only then shows the engine a job.
//! - Chicago is UTC-6 in December, so `2026-12-23T03:00:00Z` is still
//!   `2026-12-22` in Chicago.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use common::{copy_fixture, job, pr_facts, pr_url, FakeSources, JobFactsExt, PrFactsExt};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::editor::YamlOut;
use lambert_core::engine::{set_updated_today, Engine, EngineConfig, EngineError, View};
use lambert_core::events::schema::EventType;
use lambert_core::history::HistoryEntry;
use lambert_core::scan::{Repository, UnregisteredReason};
use lambert_core::schema::{Priority, Status};
use lambert_core::sources::{DocPrint, JobFacts, JobState, Landed, LinkSources, PrFacts, PrStatus};
use lambert_core::status::Reason;
use lambert_core::write::{Changeset, FileOp, KeyEdit};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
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

/// A fixture copy, a fresh state dir and an engine on both.
struct Rig {
    root: TempDir,
    state: TempDir,
    engine: Engine,
}

impl Rig {
    fn new(fixture: &str) -> Rig {
        let root = copy_fixture(fixture);
        let state = tempfile::tempdir().unwrap();
        let engine = open_engine(root.path(), state.path());
        Rig {
            root,
            state,
            engine,
        }
    }

    fn board() -> Rig {
        Rig::new("board")
    }

    /// Reopen an engine on the same root and state dir.
    fn reopen(&mut self) {
        self.engine = open_engine(self.root.path(), self.state.path());
    }

    fn view(&self, sources: &FakeSources) -> View {
        self.engine.read_view(sources).expect("a read view")
    }

    fn child(&self, id: &str) -> PathBuf {
        let root_id = id.split('.').next().unwrap();
        self.root
            .path()
            .join(".claude/lambert/nodes")
            .join(root_id)
            .join(format!("{id}.md"))
    }

    fn prd(&self, id: &str) -> PathBuf {
        self.root.path().join("docs/prds").join(format!("{id}.md"))
    }

    fn history_of(&self, id: &str) -> Vec<HistoryEntry> {
        self.engine.history().recent(id, 100).unwrap_or_default()
    }

    fn lambert_history_of(&self, id: &str) -> Vec<HistoryEntry> {
        self.history_of(id)
            .into_iter()
            .filter(|e| e.by == "lambert")
            .collect()
    }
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

/// The value of the file's front-matter `status:` line.
fn file_status(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("status: "))
        .unwrap_or_else(|| panic!("no status line in {}", path.display()))
        .trim()
        .to_string()
}

/// Everything after the closing `---` of the front matter.
fn body_of(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap();
    let after_open = text.strip_prefix("---\n").expect("front matter opens");
    let close = after_open.find("\n---\n").expect("front matter closes");
    after_open[close + 5..].to_string()
}

fn replace_in(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{} lacks {from:?}", path.display());
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

fn reasons(view: &View, id: &str) -> Vec<Reason> {
    view.attention().get(id).cloned().unwrap_or_default()
}

fn queued_job_on_client() -> FakeSources {
    FakeSources::new().with_job(
        job("job-1")
            .names_nodes(&["demo.client"])
            .state(JobState::Queued),
    )
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

/// `path` relative to `root`, tolerating a canonicalised root.
fn rel(path: &Path, root: &Path) -> PathBuf {
    path.strip_prefix(root)
        .or_else(|_| path.strip_prefix(root.canonicalize().unwrap()))
        .unwrap_or_else(|_| panic!("{} is outside {}", path.display(), root.display()))
        .to_path_buf()
}

fn edit_op(view: &View, id: &str, edits: Vec<KeyEdit>) -> FileOp {
    FileOp::Edit {
        path: view.path_of(id).expect("node has a path").to_path_buf(),
        read_sha256: view.sha256_of(id).expect("node has a hash").to_string(),
        edits,
    }
}

/// A valid edit to a child task (`priority` is for roots only).
fn set_done_when_revised() -> Vec<KeyEdit> {
    vec![KeyEdit::Set("done_when".into(), YamlOut::str("Revised"))]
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
            &rig.child(id),
            "touches: [src/probe.rs]",
            &format!("touches: [src/{id}.rs]"),
        );
    }
}

fn entry(id: &str, by: &str, change: &str) -> HistoryEntry {
    HistoryEntry::new(now(), id, by, change)
}

// ---------------------------------------------------------------------------
// Basics
// ---------------------------------------------------------------------------

#[test]
fn engine_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Engine>();
}

#[test]
fn a_view_is_as_of_the_clocks_now() {
    let rig = Rig::board();
    let view = rig.view(&FakeSources::new());
    assert_eq!(view.as_of(), now());
}

#[test]
fn the_engine_reports_the_root_and_state_dir_it_was_opened_on() {
    let rig = Rig::board();
    assert_eq!(rig.engine.root(), rig.root.path());
    assert_eq!(rig.engine.state_dir(), rig.state.path());
    assert_eq!(rig.engine.clock().now(), now());
}

// ---------------------------------------------------------------------------
// L5b-1: a valid root is in the view with no registration; edits show at once
// ---------------------------------------------------------------------------

#[test]
fn a_valid_root_on_disk_is_in_the_very_first_view_without_registration() {
    let rig = Rig::board();
    let view = rig.view(&FakeSources::new());
    assert!(view.tree().node("demo").is_some());
    assert!(view.tree().node("demo.client").is_some());
    assert_eq!(
        rig.prd("demo").canonicalize().unwrap(),
        view.path_of("demo").unwrap().canonicalize().unwrap()
    );
    assert!(view.sha256_of("demo").is_some());
    assert!(view.unregistered().is_empty());
}

#[test]
fn a_new_root_file_dropped_on_disk_shows_in_the_next_view() {
    let rig = Rig::board();
    assert!(rig.view(&FakeSources::new()).tree().node("fresh").is_none());
    fs::write(
        rig.prd("fresh"),
        "---\nnode_id: fresh\ntitle: Fresh line\ngrain: goal\nstatus: framing\nparent_id: null\ncreated: 2026-12-01\nupdated: 2026-12-02\n---\n# Fresh\n",
    )
    .unwrap();
    let view = rig.view(&FakeSources::new());
    assert!(view.tree().node("fresh").is_some());
    assert!(view.path_of("fresh").is_some());
}

#[test]
fn a_hand_edit_to_priority_shows_in_the_very_next_view() {
    let rig = Rig::board();
    let before = rig.view(&FakeSources::new());
    assert_eq!(
        before.tree().node("demo").unwrap().node.priority,
        Some(Priority::High)
    );
    let old_sha = before.sha256_of("demo").unwrap().to_string();

    replace_in(&rig.prd("demo"), "priority: high", "priority: low");

    let after = rig.view(&FakeSources::new());
    assert_eq!(
        after.tree().node("demo").unwrap().node.priority,
        Some(Priority::Low)
    );
    assert_ne!(after.sha256_of("demo").unwrap(), old_sha);
}

#[test]
fn a_same_length_hand_edit_with_a_newer_mtime_shows_in_the_very_next_view() {
    let rig = Rig::board();
    let before = rig.view(&FakeSources::new());
    assert_eq!(
        before.tree().node("demo").unwrap().node.tags,
        vec!["demo".to_string()]
    );
    let path = rig.prd("demo");
    let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();

    replace_in(&path, "tags: [demo]", "tags: [dumb]");
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old_mtime + Duration::from_secs(5))
        .unwrap();

    let after = rig.view(&FakeSources::new());
    assert_eq!(
        after.tree().node("demo").unwrap().node.tags,
        vec!["dumb".to_string()]
    );
}

// ---------------------------------------------------------------------------
// L5b-2: unregistered files
// ---------------------------------------------------------------------------

#[test]
fn covered_files_without_valid_front_matter_are_unregistered_with_their_reasons() {
    let rig = Rig::new("tree");
    let view = rig.view(&FakeSources::new());
    let find = |name: &str| {
        view.unregistered()
            .iter()
            .find(|u| file_name(&u.path) == name)
            .unwrap_or_else(|| panic!("{name} is not unregistered"))
    };
    assert_eq!(find("plain.md").reason, UnregisteredReason::NoFrontMatter);
    assert_eq!(
        find("unclosed.md").reason,
        UnregisteredReason::UnclosedFrontMatter
    );
    let missing = find("missing-title.md");
    assert_eq!(missing.reason, UnregisteredReason::MissingField);
    assert_eq!(missing.field.as_deref(), Some("title"));
    assert!(!missing.detail.is_empty());
}

#[test]
fn every_covered_file_is_in_the_tree_or_unregistered() {
    let rig = Rig::new("tree");
    let view = rig.view(&FakeSources::new());
    let root = rig.root.path();

    let known: Vec<PathBuf> = view
        .snapshot()
        .files
        .iter()
        .map(|f| rel(&f.path, root))
        .chain(view.unregistered().iter().map(|u| rel(&u.path, root)))
        .collect();
    let tree_paths: Vec<PathBuf> = view
        .tree()
        .nodes()
        .iter()
        .map(|f| rel(&f.path, root))
        .collect();

    let repo = Repository::new(root.to_path_buf());
    let mut covered = 0;
    for (path, _) in dir_bytes(root) {
        if !repo.covers(&path) {
            continue;
        }
        covered += 1;
        let r = rel(&path, root);
        assert!(known.contains(&r), "{} is nowhere", r.display());
        // Whatever the tree holds is a registered file, never an unregistered one.
        if tree_paths.contains(&r) {
            assert!(!view.unregistered().iter().any(|u| rel(&u.path, root) == r));
        }
    }
    assert!(covered > 5, "the fixture has covered files");
}

#[test]
fn files_outside_the_covered_folders_are_not_reported_as_unregistered() {
    let rig = Rig::new("tree");
    let view = rig.view(&FakeSources::new());
    for u in view.unregistered() {
        let r = rel(&u.path, rig.root.path());
        assert!(
            !r.starts_with("docs/visions"),
            "{} is not covered",
            r.display()
        );
        assert_ne!(file_name(&u.path), ".hidden.md");
    }
}

// ---------------------------------------------------------------------------
// L5b-3: statuses follow jobs and children, written back to the files
// ---------------------------------------------------------------------------

#[test]
fn a_task_whose_job_appears_after_it_was_first_seen_ready_becomes_in_progress_in_its_file() {
    let rig = Rig::board();
    untangle(&rig);
    let first = rig.view(&FakeSources::new());
    assert_eq!(
        first.computed().node("demo.client").unwrap().status,
        Status::Ready
    );
    assert_eq!(file_status(&rig.child("demo.client")), "ready");

    let second = rig.view(&queued_job_on_client());
    assert_eq!(
        second.computed().node("demo.client").unwrap().status,
        Status::InProgress
    );
    assert_eq!(file_status(&rig.child("demo.client")), "in-progress");
    assert_eq!(
        second.tree().node("demo.client").unwrap().node.status,
        Status::InProgress
    );

    let entries = rig.lambert_history_of("demo.client");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].node_id, "demo.client");
    assert_eq!(
        entries[0].change,
        "status ready → in-progress (follows job-1)"
    );
}

#[test]
fn a_goal_follows_its_children_and_its_write_says_so() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    rig.view(&queued_job_on_client());

    // The root has a child in progress; the server goal has none.
    assert_eq!(file_status(&rig.prd("demo")), "in-progress");
    assert_eq!(file_status(&rig.child("demo.server")), "ready");
    let entries = rig.lambert_history_of("demo");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].change,
        "status ready → in-progress (follows children)"
    );
}

#[test]
fn a_synced_write_changes_only_the_status_line_of_the_file() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    let path = rig.child("demo.client");
    let before = fs::read_to_string(&path).unwrap();

    rig.view(&queued_job_on_client());

    let after = fs::read_to_string(&path).unwrap();
    assert_eq!(
        after,
        before.replacen("status: ready", "status: in-progress", 1)
    );
}

#[test]
fn once_synced_the_same_sources_write_nothing_more() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    rig.view(&queued_job_on_client());
    let files = dir_bytes(rig.root.path());
    let count = rig.lambert_history_of("demo.client").len();

    rig.view(&queued_job_on_client());
    rig.view(&queued_job_on_client());

    assert_eq!(dir_bytes(rig.root.path()), files);
    assert_eq!(rig.lambert_history_of("demo.client").len(), count);
}

#[test]
fn when_the_last_task_is_done_every_goal_on_the_path_is_done_in_its_file() {
    let rig = Rig::board();
    // The childless goal would keep the root open; it is abandoned by hand.
    replace_in(
        &rig.child("demo.empty"),
        "status: ready",
        "status: abandoned",
    );
    rig.view(&FakeSources::new());

    let tasks = [
        "demo.server.api",
        "demo.server.store",
        "demo.client",
        "demo.docs",
        "demo.plain",
    ];
    let mut sources = FakeSources::new();
    for (i, id) in tasks.iter().enumerate() {
        sources = sources.with_job(
            job(&format!("done-{i}"))
                .names_nodes(&[id])
                .state(JobState::Succeeded),
        );
    }
    let view = rig.view(&sources);

    for id in tasks {
        assert_eq!(file_status(&rig.child(id)), "done", "{id}");
    }
    assert_eq!(file_status(&rig.child("demo.server")), "done");
    assert_eq!(file_status(&rig.prd("demo")), "done");
    assert_eq!(view.computed().node("demo").unwrap().status, Status::Done);
}

#[test]
fn an_unframed_root_is_never_written_by_sync_even_when_a_job_names_it() {
    let rig = Rig::new("tree");
    let quiet = rig.prd("quiet");
    let before = fs::read(&quiet).unwrap();

    rig.view(&FakeSources::new());
    let sources = FakeSources::new().with_job(
        job("job-q")
            .names_nodes(&["quiet"])
            .state(JobState::Running),
    );
    rig.view(&sources);
    rig.view(&sources);

    assert_eq!(fs::read(&quiet).unwrap(), before);
    assert!(rig.history_of("quiet").is_empty());
}

#[test]
fn a_childless_goal_in_a_framed_tree_is_never_written_by_sync() {
    let rig = Rig::board();
    let empty = rig.child("demo.empty");
    let before = fs::read(&empty).unwrap();
    rig.view(&FakeSources::new());
    rig.view(&queued_job_on_client());
    assert_eq!(fs::read(&empty).unwrap(), before);
}

// ---------------------------------------------------------------------------
// L5b-4: hand edits survive; drift is reported; concurrent edits win
// ---------------------------------------------------------------------------

#[test]
fn a_hand_declared_status_that_contradicts_an_unchanged_computed_status_is_kept_and_flagged() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());

    let path = rig.child("demo.plain");
    replace_in(&path, "status: ready", "status: done");
    let hand_edited = fs::read(&path).unwrap();

    let view = rig.view(&FakeSources::new());
    let again = rig.view(&FakeSources::new());

    assert_eq!(fs::read(&path).unwrap(), hand_edited);
    assert!(reasons(&view, "demo.plain").contains(&Reason::StatusDrift));
    assert!(reasons(&again, "demo.plain").contains(&Reason::StatusDrift));
    assert!(rig.history_of("demo.plain").is_empty());
}

#[test]
fn a_node_nobody_touched_is_not_in_drift() {
    let rig = Rig::board();
    untangle(&rig);
    rig.view(&FakeSources::new());
    let view = rig.view(&queued_job_on_client());
    for id in ["demo", "demo.client", "demo.docs", "demo.server"] {
        assert!(
            !reasons(&view, id).contains(&Reason::StatusDrift),
            "{id} is not in drift"
        );
    }
}

#[test]
fn a_sync_write_that_meets_a_concurrent_edit_leaves_the_edit_and_succeeds_at_the_next_call() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    let path = rig.child("demo.client");

    let mut seen: Vec<PathBuf> = Vec::new();
    let mut edited: Option<Vec<u8>> = None;
    let sources = queued_job_on_client();
    rig.engine
        .read_view_with_seam(&sources, &mut |p: &Path| {
            seen.push(p.to_path_buf());
            if file_name(p) == "demo.client.md" {
                replace_in(p, "title: Client", "title: Client by hand");
                edited = Some(fs::read(p).unwrap());
            }
        })
        .expect("a conflicted sync write does not fail the read");

    assert!(seen.iter().any(|p| file_name(p) == "demo.client.md"));
    // The hand edit is in place, untouched, and the status was not written.
    assert_eq!(fs::read(&path).unwrap(), edited.unwrap());
    assert_eq!(file_status(&path), "ready");
    assert!(rig.lambert_history_of("demo.client").is_empty());

    // Next call: the write is retried and lands on top of the hand edit.
    let view = rig.view(&sources);
    assert_eq!(file_status(&path), "in-progress");
    assert!(fs::read_to_string(&path)
        .unwrap()
        .contains("title: Client by hand"));
    assert_eq!(
        view.tree().node("demo.client").unwrap().node.status,
        Status::InProgress
    );
    assert_eq!(rig.lambert_history_of("demo.client").len(), 1);
}

// ---------------------------------------------------------------------------
// L5b-5: first sight, persistence of derived statuses
// ---------------------------------------------------------------------------

#[test]
fn first_sight_of_a_node_never_writes_even_when_a_job_is_already_there() {
    let rig = Rig::board();
    let before = dir_bytes(rig.root.path());

    let view = rig.view(&queued_job_on_client());

    assert_eq!(dir_bytes(rig.root.path()), before);
    assert!(rig.history_of("demo.client").is_empty());
    assert_eq!(
        view.computed().node("demo.client").unwrap().status,
        Status::InProgress
    );
    assert!(reasons(&view, "demo.client").contains(&Reason::StatusDrift));
    assert!(rig.state.path().join("derived-status.json").is_file());
}

#[test]
fn derived_statuses_survive_reopening_the_engine() {
    let mut rig = Rig::board();
    rig.view(&FakeSources::new());
    rig.reopen();

    rig.view(&queued_job_on_client());

    assert_eq!(file_status(&rig.child("demo.client")), "in-progress");
    assert_eq!(rig.lambert_history_of("demo.client").len(), 1);
}

#[test]
fn a_corrupt_derived_status_file_is_treated_as_empty_so_the_next_call_is_first_sight() {
    let mut rig = Rig::board();
    rig.view(&FakeSources::new());
    fs::write(
        rig.state.path().join("derived-status.json"),
        [0xff_u8, 0x00, 0x7b, 0xfe, b'n', b'o'],
    )
    .unwrap();
    rig.reopen();
    let before = dir_bytes(rig.root.path());

    let view = rig.view(&queued_job_on_client());

    assert_eq!(dir_bytes(rig.root.path()), before);
    assert!(rig.history_of("demo.client").is_empty());
    assert!(reasons(&view, "demo.client").contains(&Reason::StatusDrift));
}

#[test]
fn a_missing_derived_status_file_is_treated_as_empty_so_the_next_call_is_first_sight() {
    let mut rig = Rig::board();
    rig.view(&FakeSources::new());
    fs::remove_file(rig.state.path().join("derived-status.json")).unwrap();
    rig.reopen();
    let before = dir_bytes(rig.root.path());

    rig.view(&queued_job_on_client());

    assert_eq!(dir_bytes(rig.root.path()), before);
    assert!(rig.history_of("demo.client").is_empty());
}

#[test]
fn after_a_corrupt_file_is_discarded_the_engine_records_again_and_writes_on_the_next_change() {
    let mut rig = Rig::board();
    rig.view(&FakeSources::new());
    fs::write(
        rig.state.path().join("derived-status.json"),
        b"{{{{ not json",
    )
    .unwrap();
    rig.reopen();

    // First sight again: records the current statuses.
    rig.view(&FakeSources::new());
    rig.view(&queued_job_on_client());

    assert_eq!(file_status(&rig.child("demo.client")), "in-progress");
}

// ---------------------------------------------------------------------------
// L5b-6: the write flow
// ---------------------------------------------------------------------------

#[test]
fn a_write_applies_the_changeset_and_returns_a_view_that_shows_it() {
    let rig = Rig::board();
    let sources = FakeSources::new();

    let view = rig
        .engine
        .write::<EngineError, _>(&sources, |v| {
            let cs = Changeset {
                ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
            };
            Ok((cs, vec![entry("demo.docs", "tester", "priority → low")]))
        })
        .map_err(|e| e.to_string())
        .expect("the write succeeds");

    assert!(fs::read_to_string(rig.child("demo.docs"))
        .unwrap()
        .contains("done_when: Revised"));
    assert_eq!(
        view.tree()
            .node("demo.docs")
            .unwrap()
            .node
            .done_when
            .as_deref(),
        Some("Revised")
    );
}

#[test]
fn a_write_leaves_the_body_after_the_front_matter_byte_identical() {
    let rig = Rig::board();
    let path = rig.child("demo.docs");
    let body_before = body_of(&path);
    assert!(!body_before.is_empty());

    rig.engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            let cs = Changeset {
                ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
            };
            Ok((cs, vec![entry("demo.docs", "tester", "priority → low")]))
        })
        .map_err(|e| e.to_string())
        .expect("the write succeeds");

    assert_eq!(body_of(&path), body_before);
}

#[test]
fn a_write_appends_one_history_entry_per_entry_returned_with_the_given_actor() {
    let rig = Rig::board();

    rig.engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            let cs = Changeset {
                ops: vec![
                    edit_op(v, "demo.docs", set_done_when_revised()),
                    edit_op(v, "demo.plain", set_done_when_revised()),
                ],
            };
            Ok((
                cs,
                vec![
                    entry("demo.docs", "operator-x", "priority → low"),
                    entry("demo.plain", "operator-x", "priority → low"),
                ],
            ))
        })
        .map_err(|e| e.to_string())
        .expect("the write succeeds");

    for id in ["demo.docs", "demo.plain"] {
        let entries = rig.history_of(id);
        assert_eq!(entries.len(), 1, "{id}");
        assert_eq!(entries[0].by, "operator-x");
        assert_eq!(entries[0].change, "priority → low");
    }
}

#[test]
fn a_write_whose_file_changed_after_the_view_is_a_conflict_that_names_it_and_writes_nothing() {
    let rig = Rig::board();
    let docs = rig.child("demo.docs");
    let plain = rig.child("demo.plain");
    let before = dir_bytes(rig.root.path());

    let result = rig
        .engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            let cs = Changeset {
                ops: vec![
                    edit_op(v, "demo.plain", set_done_when_revised()),
                    edit_op(v, "demo.docs", set_done_when_revised()),
                ],
            };
            // Someone edits demo.docs after the view was taken.
            replace_in(&docs, "title: Docs", "title: Docs by hand");
            Ok((
                cs,
                vec![
                    entry("demo.plain", "tester", "priority → low"),
                    entry("demo.docs", "tester", "priority → low"),
                ],
            ))
        });

    match result.err().expect("the write fails") {
        EngineError::WriteConflict { path } => assert_eq!(file_name(&path), "demo.docs.md"),
        other => panic!("expected a write conflict, got {other:?}"),
    }
    // Only the concurrent hand edit differs: the other file is untouched.
    let mut expected = before;
    expected.insert(docs.clone(), fs::read(&docs).unwrap());
    assert_eq!(dir_bytes(rig.root.path()), expected);
    assert!(fs::read_to_string(&docs)
        .unwrap()
        .contains("title: Docs by hand"));
    assert!(!fs::read_to_string(&plain)
        .unwrap()
        .contains("done_when: Revised"));
    assert!(rig.history_of("demo.plain").is_empty());
    assert!(rig.history_of("demo.docs").is_empty());
}

#[test]
fn a_write_that_creates_a_file_which_already_exists_is_a_conflict_and_writes_nothing() {
    let rig = Rig::board();
    let before = dir_bytes(rig.root.path());
    let existing = rig.child("demo.docs");

    let result = rig
        .engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            let cs = Changeset {
                ops: vec![
                    edit_op(v, "demo.plain", set_done_when_revised()),
                    FileOp::Create {
                        path: existing.clone(),
                        bytes: b"---\nnode_id: nope\n---\n".to_vec(),
                    },
                ],
            };
            Ok((cs, vec![entry("demo.plain", "tester", "priority → low")]))
        });

    match result.err().expect("the write fails") {
        EngineError::WriteConflict { path } => assert_eq!(file_name(&path), "demo.docs.md"),
        other => panic!("expected a write conflict, got {other:?}"),
    }
    assert_eq!(dir_bytes(rig.root.path()), before);
    assert!(rig.history_of("demo.plain").is_empty());
}

#[test]
fn a_write_sees_a_fresh_view_so_an_earlier_hand_edit_is_not_a_conflict() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    replace_in(
        &rig.child("demo.docs"),
        "title: Docs",
        "title: Docs by hand",
    );

    let result = rig
        .engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            assert_eq!(
                v.tree().node("demo.docs").unwrap().node.title,
                "Docs by hand"
            );
            let cs = Changeset {
                ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
            };
            Ok((cs, vec![entry("demo.docs", "tester", "priority → low")]))
        });

    assert!(result.is_ok());
    let text = fs::read_to_string(rig.child("demo.docs")).unwrap();
    assert!(text.contains("title: Docs by hand"));
    assert!(text.contains("done_when: Revised"));
}

#[test]
fn an_empty_changeset_writes_nothing_and_appends_no_history_even_if_entries_are_returned() {
    let rig = Rig::board();
    let before = dir_bytes(rig.root.path());

    let result = rig
        .engine
        .write::<EngineError, _>(&FakeSources::new(), |_| {
            Ok((
                Changeset::default(),
                vec![entry("demo.docs", "tester", "nothing happened")],
            ))
        });

    assert!(result.is_ok());
    assert_eq!(dir_bytes(rig.root.path()), before);
    assert!(rig.history_of("demo.docs").is_empty());
}

#[derive(Debug, PartialEq)]
enum Rejected {
    Engine(EngineError),
    Because(String),
}

impl From<EngineError> for Rejected {
    fn from(e: EngineError) -> Self {
        Rejected::Engine(e)
    }
}

#[test]
fn an_error_from_the_closure_is_returned_as_is_and_nothing_is_written() {
    let rig = Rig::board();
    let before = dir_bytes(rig.root.path());

    let result = rig.engine.write::<Rejected, _>(&FakeSources::new(), |_| {
        Err(Rejected::Because("not allowed".to_string()))
    });

    assert_eq!(
        result.err(),
        Some(Rejected::Because("not allowed".to_string()))
    );
    assert_eq!(dir_bytes(rig.root.path()), before);
}

#[test]
fn a_conflict_converts_into_the_callers_own_error_type() {
    let rig = Rig::board();
    let docs = rig.child("demo.docs");

    let result = rig.engine.write::<Rejected, _>(&FakeSources::new(), |v| {
        let cs = Changeset {
            ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
        };
        replace_in(&docs, "title: Docs", "title: Docs by hand");
        Ok((cs, vec![]))
    });

    match result.err().expect("the write fails") {
        Rejected::Engine(EngineError::WriteConflict { path }) => {
            assert_eq!(file_name(&path), "demo.docs.md")
        }
        other => panic!("expected a write conflict, got {other:?}"),
    }
}

#[test]
fn a_write_that_changes_a_job_driven_status_is_followed_by_the_sync_in_the_returned_view() {
    let rig = Rig::board();
    rig.view(&FakeSources::new());
    let sources = queued_job_on_client();

    let view = rig
        .engine
        .write::<EngineError, _>(&sources, |v| {
            let cs = Changeset {
                ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
            };
            Ok((cs, vec![entry("demo.docs", "tester", "priority → low")]))
        })
        .map_err(|e| e.to_string())
        .expect("the write succeeds");

    assert_eq!(
        view.tree().node("demo.client").unwrap().node.status,
        Status::InProgress
    );
    assert_eq!(file_status(&rig.child("demo.client")), "in-progress");
}

// ---------------------------------------------------------------------------
// L5b-7: set_updated_today
// ---------------------------------------------------------------------------

fn chicago_today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 22).unwrap()
}

#[test]
fn set_updated_today_stamps_every_edit_that_has_edits_with_the_chicago_date() {
    let mut cs = Changeset {
        ops: vec![
            FileOp::Edit {
                path: PathBuf::from("/a.md"),
                read_sha256: "aa".into(),
                edits: set_done_when_revised(),
            },
            FileOp::Edit {
                path: PathBuf::from("/b.md"),
                read_sha256: "bb".into(),
                edits: vec![KeyEdit::Remove("priority".into())],
            },
        ],
    };

    set_updated_today(&mut cs, now());

    for op in &cs.ops {
        let FileOp::Edit { edits, .. } = op else {
            panic!("still an edit")
        };
        assert!(
            edits.contains(&KeyEdit::Set(
                "updated".into(),
                YamlOut::Date(chicago_today())
            )),
            "{}",
            op.path().display()
        );
    }
    let FileOp::Edit { edits, .. } = &cs.ops[0] else {
        unreachable!()
    };
    assert!(
        edits.contains(&set_done_when_revised()[0]),
        "keeps its own edit"
    );
}

#[test]
fn set_updated_today_leaves_empty_edits_creates_and_prepends_alone() {
    let ops = vec![
        FileOp::Edit {
            path: PathBuf::from("/empty.md"),
            read_sha256: "aa".into(),
            edits: vec![],
        },
        FileOp::Create {
            path: PathBuf::from("/new.md"),
            bytes: b"---\n---\n".to_vec(),
        },
        FileOp::Prepend {
            path: PathBuf::from("/pre.md"),
            read_sha256: "bb".into(),
            block: "---\nnode_id: x\n---\n".into(),
        },
    ];
    let mut cs = Changeset { ops: ops.clone() };

    set_updated_today(&mut cs, now());

    assert_eq!(cs.ops, ops);
}

#[test]
fn a_write_stamped_with_set_updated_today_puts_the_chicago_date_in_the_file() {
    let rig = Rig::board();

    rig.engine
        .write::<EngineError, _>(&FakeSources::new(), |v| {
            let mut cs = Changeset {
                ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
            };
            set_updated_today(&mut cs, now());
            Ok((cs, vec![entry("demo.docs", "tester", "priority → low")]))
        })
        .map_err(|e| e.to_string())
        .expect("the write succeeds");

    let text = fs::read_to_string(rig.child("demo.docs")).unwrap();
    assert!(text.contains("updated: 2026-12-22"), "{text}");
    assert!(!text.contains("updated: 2026-12-23"));
}

// ---------------------------------------------------------------------------
// L5b-8: has_tree, pull-request urls, epochs
// ---------------------------------------------------------------------------

#[test]
fn an_empty_root_has_no_tree() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let engine = open_engine(root.path(), state.path());
    assert!(!engine.has_tree());
    let view = engine.read_view(&FakeSources::new()).unwrap();
    assert!(view.tree().nodes().is_empty());
    assert!(view.unregistered().is_empty());
}

#[test]
fn a_root_with_a_docs_prds_folder_has_a_tree() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("docs/prds")).unwrap();
    assert!(open_engine(root.path(), state.path()).has_tree());
}

#[test]
fn a_root_with_a_claude_prds_folder_has_a_tree() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".claude/prds")).unwrap();
    assert!(open_engine(root.path(), state.path()).has_tree());
}

fn client_pr_sources() -> (String, String) {
    (
        pr_url("owner/repo", 7),
        "https://example.test/owner/repo/pull/9".to_string(),
    )
}

#[test]
fn pr_urls_in_a_subtree_are_the_canonical_urls_linked_to_the_node_and_its_descendants() {
    let rig = Rig::board();
    let (seven, nine) = client_pr_sources();
    let sources = FakeSources::new()
        .with_pr(pr_facts(&seven, PrStatus::Open))
        .with_pr(pr_facts(&nine, PrStatus::Merged));
    let view = rig.view(&sources);

    assert_eq!(
        view.pr_urls_in_subtree("demo.client"),
        vec![seven.clone(), nine.clone()]
    );
    assert_eq!(view.pr_urls_in_subtree("demo"), vec![seven, nine]);
    assert!(view.pr_urls_in_subtree("demo.docs").is_empty());
    assert!(view.pr_urls_in_subtree("demo.server").is_empty());
    assert!(view.pr_urls_in_subtree("no.such.node").is_empty());
}

#[test]
fn a_pr_linked_twice_in_a_subtree_is_listed_once() {
    let rig = Rig::board();
    replace_in(
        &rig.child("demo.docs"),
        "plan_docs:",
        "prs: [\"owner/repo#7\"]\nplan_docs:",
    );
    let view = rig.view(&FakeSources::new());
    let urls = view.pr_urls_in_subtree("demo");
    assert_eq!(
        urls.iter()
            .filter(|u| **u == pr_url("owner/repo", 7))
            .count(),
        1
    );
    let mut sorted = urls.clone();
    sorted.sort();
    assert_eq!(urls, sorted);
}

#[test]
fn open_pr_urls_hold_only_the_open_ones() {
    let rig = Rig::board();
    let (seven, nine) = client_pr_sources();
    let sources = FakeSources::new()
        .with_pr(pr_facts(&seven, PrStatus::Open))
        .with_pr(pr_facts(&nine, PrStatus::Merged));
    assert_eq!(rig.view(&sources).open_pr_urls(), vec![seven.clone()]);

    let closed = FakeSources::new()
        .with_pr(pr_facts(&seven, PrStatus::Closed))
        .with_pr(pr_facts(&nine, PrStatus::Open));
    assert_eq!(rig.view(&closed).open_pr_urls(), vec![nine]);
}

#[test]
fn a_pr_with_no_facts_is_unknown_and_counts_as_open() {
    let rig = Rig::board();
    let (seven, nine) = client_pr_sources();
    let view = rig.view(&FakeSources::new());
    assert_eq!(view.open_pr_urls(), vec![seven, nine]);
}

#[test]
fn a_root_with_no_lineage_nodes_has_no_epoch_however_many_revisions_exist() {
    let rig = Rig::board();
    let session = rig.engine.events().start_session();
    rig.engine
        .events()
        .append(
            &session,
            EventType::RequirementsRevised,
            serde_json::json!({ "root_id": "demo", "epoch": 1, "change_summary": "x" }),
            now(),
        )
        .unwrap();

    let view = rig.view(&FakeSources::new());

    assert_eq!(view.epochs().get("demo").copied().unwrap_or(0), 0);
}

#[test]
fn a_root_with_a_lineage_node_reports_its_current_epoch() {
    let rig = Rig::board();
    replace_in(
        &rig.child("demo.docs"),
        "created: 2026-12-03",
        "lineage:\n  session_id: session-1\n  event_index: 0\n  epoch: 0\ncreated: 2026-12-03",
    );
    let session = rig.engine.events().start_session();
    for n in 1..=2 {
        rig.engine
            .events()
            .append(
                &session,
                EventType::RequirementsRevised,
                serde_json::json!({ "root_id": "demo", "epoch": n, "change_summary": "x" }),
                now(),
            )
            .unwrap();
    }

    let view = rig.view(&FakeSources::new());

    assert!(view.unregistered().is_empty());
    assert_eq!(view.epochs().get("demo").copied(), Some(2));
}

// ---------------------------------------------------------------------------
// Edge cases: concurrency and the engine's own state failing
// ---------------------------------------------------------------------------

/// Sources whose first `jobs()` call (just after the scan) waits until
/// released, so another call can run in between.
struct Paused {
    inner: FakeSources,
    entered: Barrier,
    release: Barrier,
    paused: AtomicBool,
}

impl Paused {
    fn new(inner: FakeSources) -> Paused {
        Paused {
            inner,
            entered: Barrier::new(2),
            release: Barrier::new(2),
            paused: AtomicBool::new(false),
        }
    }
}

impl LinkSources for Paused {
    fn jobs(&self) -> &[JobFacts] {
        if !self.paused.swap(true, Ordering::SeqCst) {
            self.entered.wait();
            self.release.wait();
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
fn a_read_that_computed_before_another_call_wrote_leaves_the_remembered_status_matching_the_file() {
    let rig = Rig::board();
    untangle(&rig);
    rig.view(&FakeSources::new());
    let path = rig.child("demo.client");

    // The paused reader scans while the file says `ready`; another call then
    // writes `in-progress` before the paused reader takes the lock.
    let stale = Paused::new(FakeSources::new());
    std::thread::scope(|s| {
        let reader = s.spawn(|| rig.engine.read_view(&stale).map(|_| ()));
        stale.entered.wait();
        rig.view(&queued_job_on_client());
        assert_eq!(file_status(&path), "in-progress");
        stale.release.wait();
        reader.join().unwrap().expect("the paused read succeeds");
    });

    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.state.path().join("derived-status.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved["demo.client"].as_str(),
        Some(file_status(&path).as_str()),
        "the memory and the file agree, so a later hand edit is judged against the truth"
    );

    // From an agreeing state, a hand edit against an unchanged computed
    // status is kept.
    rig.view(&queued_job_on_client());
    replace_in(&path, "status: in-progress", "status: blocked");
    let view = rig.view(&queued_job_on_client());
    assert_eq!(file_status(&path), "blocked");
    assert!(reasons(&view, "demo.client").contains(&Reason::StatusDrift));
}

#[test]
fn a_concurrent_hand_edit_of_the_status_itself_is_a_declaration_and_is_not_overwritten() {
    let rig = Rig::board();
    untangle(&rig);
    rig.view(&FakeSources::new());
    let path = rig.child("demo.client");

    rig.engine
        .read_view_with_seam(&queued_job_on_client(), &mut |p: &Path| {
            if file_name(p) == "demo.client.md" {
                replace_in(p, "status: ready", "status: blocked");
            }
        })
        .unwrap();
    let view = rig.view(&queued_job_on_client());
    let again = rig.view(&queued_job_on_client());

    assert_eq!(file_status(&path), "blocked");
    assert!(rig.lambert_history_of("demo.client").is_empty());
    assert!(reasons(&view, "demo.client").contains(&Reason::StatusDrift));
    assert!(reasons(&again, "demo.client").contains(&Reason::StatusDrift));
}

#[test]
fn when_the_derived_status_file_cannot_be_saved_the_read_fails_but_no_hand_edit_is_overwritten() {
    let rig = Rig::board();
    untangle(&rig);
    rig.view(&FakeSources::new());
    let saved = rig.state.path().join("derived-status.json");
    fs::remove_file(&saved).unwrap();
    fs::create_dir(&saved).unwrap();
    fs::write(saved.join("occupied"), b"x").unwrap();
    let path = rig.child("demo.client");

    let first = rig.engine.read_view(&queued_job_on_client());
    assert!(matches!(first, Err(EngineError::Io(_))));
    assert_eq!(file_status(&path), "in-progress");

    replace_in(&path, "status: in-progress", "status: blocked");
    let _ = rig.engine.read_view(&queued_job_on_client());
    let _ = rig.engine.read_view(&queued_job_on_client());

    assert_eq!(file_status(&path), "blocked");
    assert_eq!(rig.lambert_history_of("demo.client").len(), 1);
}

#[test]
fn a_write_whose_history_cannot_be_recorded_says_the_write_was_applied() {
    let rig = Rig::board();
    let sources = FakeSources::new();
    let docs = rig.child("demo.docs");
    let log = rig.engine.history().path().to_path_buf();
    let _ = fs::remove_file(&log);
    fs::create_dir(&log).unwrap();

    let result = rig.engine.write::<EngineError, _>(&sources, |v| {
        let cs = Changeset {
            ops: vec![edit_op(v, "demo.docs", set_done_when_revised())],
        };
        Ok((cs, vec![entry("demo.docs", "tester", "done_when revised")]))
    });

    match result {
        Err(EngineError::Io(detail)) => assert!(detail.contains("applied"), "{detail}"),
        Err(other) => panic!("expected Io, got {other}"),
        Ok(_) => panic!("expected the history failure"),
    }
    assert!(fs::read_to_string(&docs)
        .unwrap()
        .contains("done_when: Revised"));
}

// ---------------------------------------------------------------------------
// Done means on the default branch: write-back
// ---------------------------------------------------------------------------

const BOARD_TASKS: [&str; 5] = [
    "demo.server.api",
    "demo.server.store",
    "demo.client",
    "demo.docs",
    "demo.plain",
];

fn off_main() -> Landed {
    Landed::No {
        branch: Some("feature/base".to_string()),
    }
}

fn unsure() -> Landed {
    Landed::Unknown {
        why: "offline".to_string(),
    }
}

/// Every board task has a succeeded job with a merged PR that landed as
/// `landed(task id)` says; `None` leaves the task without a job.
fn merged_board(landed: impl Fn(&str) -> Option<Landed>) -> FakeSources {
    let mut sources = FakeSources::new();
    for (i, id) in BOARD_TASKS.iter().enumerate() {
        let Some(landed) = landed(id) else { continue };
        let url = pr_url("owner/work", i as u32 + 1);
        sources = sources
            .with_job(
                job(&format!("done-{i}"))
                    .names_nodes(&[id])
                    .state(JobState::Succeeded)
                    .pr_url(&url),
            )
            .with_pr(pr_facts(&url, PrStatus::Merged).landed(landed));
    }
    sources
}

fn all_on_main() -> FakeSources {
    merged_board(|_| Some(Landed::Yes))
}

fn only(target: &'static str, as_: Landed) -> FakeSources {
    merged_board(move |id| {
        Some(if id == target {
            as_.clone()
        } else {
            Landed::Yes
        })
    })
}

/// A board whose tasks, `demo.server` and `demo` have all been written `done`.
fn finished_board() -> Rig {
    let rig = Rig::board();
    untangle(&rig);
    replace_in(
        &rig.child("demo.empty"),
        "status: ready",
        "status: abandoned",
    );
    rig.view(&FakeSources::new());
    rig.view(&all_on_main());
    assert_eq!(file_status(&rig.child("demo.server.api")), "done");
    assert_eq!(file_status(&rig.child("demo.server")), "done");
    assert_eq!(file_status(&rig.prd("demo")), "done");
    rig
}

fn remembered(rig: &Rig) -> BTreeMap<String, String> {
    serde_json::from_slice(&fs::read(rig.state.path().join("derived-status.json")).unwrap())
        .unwrap()
}

#[test]
fn a_done_node_whose_merge_becomes_unknown_keeps_its_files_and_remembered_status() {
    let mut rig = finished_board();
    let files = dir_bytes(rig.root.path());
    let unknown = only("demo.server.api", unsure());
    let held = ["demo.server.api", "demo.server", "demo"];

    for round in 0..3 {
        if round == 2 {
            rig.reopen();
        }
        let view = rig.view(&unknown);
        assert_eq!(dir_bytes(rig.root.path()), files, "round {round}");
        for id in held {
            assert_eq!(
                view.computed().node(id).unwrap().status,
                Status::InProgress,
                "{id} is not done while unknown"
            );
            assert!(!reasons(&view, id).contains(&Reason::StatusDrift), "{id}");
            assert_eq!(remembered(&rig)[id], "done", "{id}");
        }
    }

    rig.view(&all_on_main());
    assert_eq!(dir_bytes(rig.root.path()), files);
}

#[test]
fn a_held_back_node_is_written_once_when_the_merge_turns_out_to_be_off_main() {
    let rig = finished_board();
    rig.view(&only("demo.server.api", unsure()));
    let ids = ["demo.server.api", "demo.server", "demo"];
    let before: Vec<usize> = ids
        .iter()
        .map(|id| rig.lambert_history_of(id).len())
        .collect();

    let no = only("demo.server.api", off_main());
    rig.view(&no);
    assert_eq!(file_status(&rig.child("demo.server.api")), "in-progress");
    assert_eq!(file_status(&rig.child("demo.server")), "in-progress");
    assert_eq!(file_status(&rig.prd("demo")), "in-progress");
    let files = dir_bytes(rig.root.path());
    rig.view(&no);

    assert_eq!(dir_bytes(rig.root.path()), files);
    for (id, count) in ids.iter().zip(before) {
        assert_eq!(rig.lambert_history_of(id).len(), count + 1, "{id}");
    }
    let words = [
        "framing",
        "ready",
        "blocked",
        "in-progress",
        "done",
        "abandoned",
    ];
    for (id, word) in remembered(&rig) {
        assert!(words.contains(&word.as_str()), "{id}: {word}");
    }
}

#[test]
fn a_goal_that_is_also_not_done_for_a_certain_reason_is_written() {
    for sibling in [Some(off_main()), None] {
        let rig = finished_board();
        let sources = merged_board(|id| match id {
            "demo.server.api" => Some(unsure()),
            "demo.server.store" => sibling.clone(),
            _ => Some(Landed::Yes),
        });

        rig.view(&sources);

        assert_eq!(file_status(&rig.child("demo.server.api")), "done");
        assert_ne!(
            file_status(&rig.child("demo.server.store")),
            "done",
            "{sibling:?}"
        );
        assert_eq!(file_status(&rig.child("demo.server")), "in-progress");
        assert_eq!(file_status(&rig.prd("demo")), "in-progress");
    }
}

#[test]
fn a_remembered_done_from_an_earlier_engine_is_loaded_and_held_while_unknown() {
    let mut rig = Rig::board();
    untangle(&rig);
    let path = rig.child("demo.docs");
    replace_in(&path, "status: ready", "status: done");
    fs::write(
        rig.state.path().join("derived-status.json"),
        r#"{"demo.docs": "done"}"#,
    )
    .unwrap();
    rig.reopen();
    let before = fs::read(&path).unwrap();

    let view = rig.view(&only("demo.docs", unsure()));

    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(remembered(&rig)["demo.docs"], "done");
    assert!(!reasons(&view, "demo.docs").contains(&Reason::StatusDrift));
}

#[test]
fn open_pr_urls_also_hold_merged_prs_not_known_to_be_on_main() {
    let rig = Rig::board();
    let (seven, nine) = client_pr_sources();
    let sources = merged_board(|id| match id {
        "demo.docs" => Some(off_main()),
        "demo.plain" => Some(unsure()),
        _ => Some(Landed::Yes),
    })
    .with_pr(pr_facts(&seven, PrStatus::Closed))
    .with_pr(pr_facts(&nine, PrStatus::Merged));

    assert_eq!(
        rig.view(&sources).open_pr_urls(),
        vec![pr_url("owner/work", 4), pr_url("owner/work", 5)]
    );
}

#[test]
fn a_task_waiting_on_a_done_task_is_not_rewritten_while_that_merge_is_unknown() {
    let rig = Rig::board();
    untangle(&rig);
    replace_in(
        &rig.child("demo.docs"),
        "status: ready",
        "status: ready\nafter: [demo.client]",
    );
    let sources =
        |landed: Landed| merged_board(move |id| (id == "demo.client").then(|| landed.clone()));
    rig.view(&FakeSources::new());
    rig.view(&sources(Landed::Yes));
    assert_eq!(file_status(&rig.child("demo.docs")), "ready");
    let files = dir_bytes(rig.root.path());

    for landed in [unsure(), Landed::Yes] {
        let view = rig.view(&sources(landed));

        assert_eq!(dir_bytes(rig.root.path()), files);
        assert!(!reasons(&view, "demo.docs").contains(&Reason::StatusDrift));
    }
}

#[test]
fn a_task_completed_by_a_hand_linked_pr_is_not_rewritten_while_that_pr_is_unknown() {
    let rig = Rig::board();
    untangle(&rig);
    replace_in(
        &rig.child("demo.docs"),
        "status: ready",
        "status: ready\nprs: [owner/work#99]",
    );
    let sources = |follow_up: Landed| {
        let url = pr_url("owner/work", 99);
        merged_board(|id| (id == "demo.docs").then(off_main))
            .with_pr(pr_facts(&url, PrStatus::Merged).landed(follow_up))
    };
    rig.view(&FakeSources::new());
    rig.view(&sources(Landed::Yes));
    assert_eq!(file_status(&rig.child("demo.docs")), "done");
    let files = dir_bytes(rig.root.path());

    for follow_up in [unsure(), Landed::Yes] {
        rig.view(&sources(follow_up));

        assert_eq!(dir_bytes(rig.root.path()), files);
    }
}
