//! The run-store rules, stated as tests over temp directories.
//!
//! The tree used for overlap checks is a copy of `tests/fixtures/tree/`:
//! root `demo`, goal `demo.server` with tasks `demo.server.api` and
//! `demo.server.store`, and the sibling `demo.client`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, TimeZone, Utc};
use lambert_core::runs::{RunRecord, RunStore};
use lambert_core::scan::Repository;
use lambert_core::status::FrameRunState;
use lambert_core::tree::Tree;
use serde_json::{json, Value};
use tempfile::TempDir;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 2, 15, 0, 0).unwrap()
}

fn rec(run_id: &str, node: &str, mins: i64, state: FrameRunState) -> RunRecord {
    let mut r = RunRecord::new(run_id, node, node, t0() + Duration::minutes(mins), "tester");
    r.state = state;
    r
}

/// A store over `<tmp>/runs`, a directory that does not exist yet.
fn store() -> (TempDir, RunStore, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("runs");
    (tmp, RunStore::open(dir.clone()), dir)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn tree() -> (TempDir, Tree) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tree"),
        dir.path(),
    );
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    let tree = Tree::build(&snap);
    (dir, tree)
}

// ---------------------------------------------------------------------------
// L5a-1: round trip
// ---------------------------------------------------------------------------

#[test]
fn a_saved_record_loads_back_equal() {
    let (_t, s, _d) = store();
    let mut r = rec("run-1", "demo.server", 0, FrameRunState::Proposed);
    r.finished_at = Some(t0() + Duration::minutes(3));
    r.depth = json!("all");
    r.apply_immediately = true;
    r.failure = Some("boom".into());
    r.session_id = Some("sess".into());
    r.subtree_sha256.insert("a.md".into(), "ab12".into());
    r.subtree_ids = vec!["demo.server".into(), "demo.server.api".into()];
    r.proposal = Some(json!({"edits": [1, 2]}));
    r.questions = vec![json!("why?")];
    r.cost_usd = 1.25;
    r.tag = Some("t".into());
    r.warnings = vec!["careful".into()];
    s.save(&r).unwrap();
    assert_eq!(s.load("run-1").unwrap(), Some(r));
}

#[test]
fn an_unknown_field_in_a_record_file_survives_load_and_save() {
    let (_t, s, dir) = store();
    s.save(&rec("run-1", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    let path = dir.join("run-1.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["future_field"] = json!({"nested": [1, 2, 3]});
    fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

    // A fresh store, so nothing is memoised.
    let s = RunStore::open(dir.clone());
    let loaded = s.load("run-1").unwrap().unwrap();
    s.save(&loaded).unwrap();

    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(after["future_field"], json!({"nested": [1, 2, 3]}));
}

#[test]
fn loading_a_run_that_was_never_saved_gives_none() {
    let (_t, s, _d) = store();
    assert_eq!(s.load("nope").unwrap(), None);
}

// ---------------------------------------------------------------------------
// L5a-2: latest per node
// ---------------------------------------------------------------------------

#[test]
fn latest_for_returns_the_newest_of_a_nodes_records() {
    let (_t, s, _d) = store();
    s.save(&rec("a", "demo.server", 5, FrameRunState::Failed))
        .unwrap();
    s.save(&rec("b", "demo.server", 30, FrameRunState::Applied))
        .unwrap();
    s.save(&rec("c", "demo.server", 10, FrameRunState::Proposed))
        .unwrap();
    s.save(&rec("d", "demo.client", 99, FrameRunState::Running))
        .unwrap();
    assert_eq!(s.latest_for("demo.server").unwrap().run_id, "b");
    assert!(s.latest_for("demo.docs").is_none());
}

#[test]
fn views_hold_one_entry_per_node_and_it_is_the_latest_run() {
    let (_t, s, _d) = store();
    s.save(&rec("a", "demo.server", 5, FrameRunState::Failed))
        .unwrap();
    s.save(&rec("b", "demo.server", 30, FrameRunState::Applied))
        .unwrap();
    s.save(&rec("c", "demo.server", 10, FrameRunState::Proposed))
        .unwrap();
    s.save(&rec("d", "demo.client", 1, FrameRunState::Running))
        .unwrap();
    let views = s.views();
    assert_eq!(views.len(), 2);
    assert_eq!(views["demo.server"].run_id, "b");
    assert_eq!(views["demo.server"].state, FrameRunState::Applied);
    assert_eq!(views["demo.client"].run_id, "d");
    assert_eq!(views["demo.client"].started_at, t0() + Duration::minutes(1));
}

// ---------------------------------------------------------------------------
// L5a-3: active overlap
// ---------------------------------------------------------------------------

#[test]
fn a_running_run_on_the_node_itself_overlaps_it() {
    let (_t, s, _d) = store();
    let (_k, tree) = tree();
    s.save(&rec("r", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(
        s.active_overlapping("demo.server", &tree).unwrap().run_id,
        "r"
    );
}

#[test]
fn a_running_run_on_an_ancestor_overlaps_the_node() {
    let (_t, s, _d) = store();
    let (_k, tree) = tree();
    s.save(&rec("r", "demo", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(
        s.active_overlapping("demo.server.api", &tree)
            .unwrap()
            .run_id,
        "r"
    );
}

#[test]
fn a_running_run_on_a_descendant_overlaps_the_node() {
    let (_t, s, _d) = store();
    let (_k, tree) = tree();
    s.save(&rec("r", "demo.server.store", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(
        s.active_overlapping("demo.server", &tree).unwrap().run_id,
        "r"
    );
    assert_eq!(s.active_overlapping("demo", &tree).unwrap().run_id, "r");
}

#[test]
fn a_running_run_on_a_sibling_does_not_overlap() {
    let (_t, s, _d) = store();
    let (_k, tree) = tree();
    s.save(&rec("r1", "demo.server.store", 0, FrameRunState::Running))
        .unwrap();
    s.save(&rec("r2", "demo.client", 0, FrameRunState::Running))
        .unwrap();
    assert!(s.active_overlapping("demo.server.api", &tree).is_none());
    assert!(s.active_overlapping("demo.server", &tree).is_some()); // r1 is a descendant
    assert_eq!(
        s.active_overlapping("demo.client", &tree).unwrap().run_id,
        "r2"
    );
}

#[test]
fn runs_that_are_not_running_do_not_overlap() {
    let (_t, s, _d) = store();
    let (_k, tree) = tree();
    for (i, st) in [
        FrameRunState::Failed,
        FrameRunState::Proposed,
        FrameRunState::Applied,
        FrameRunState::NeedsOperator,
    ]
    .into_iter()
    .enumerate()
    {
        s.save(&rec(&format!("r{i}"), "demo.server", 0, st))
            .unwrap();
    }
    assert!(s.active_overlapping("demo.server", &tree).is_none());
}

#[test]
fn no_run_overlaps_when_the_directory_is_missing_or_empty() {
    let (_t, s, dir) = store();
    let (_k, tree) = tree();
    assert!(s.active_overlapping("demo.server", &tree).is_none());
    fs::create_dir_all(&dir).unwrap();
    assert!(s.active_overlapping("demo.server", &tree).is_none());
}

// ---------------------------------------------------------------------------
// L5a-4: leftovers
// ---------------------------------------------------------------------------

#[test]
fn fail_leftovers_fails_running_runs_and_leaves_the_others_alone() {
    let (_t, s, _d) = store();
    let now = t0() + Duration::hours(2);
    s.save(&rec("run", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    let proposed = rec("prop", "demo.client", 0, FrameRunState::Proposed);
    let applied = rec("appl", "demo.docs", 0, FrameRunState::Applied);
    s.save(&proposed).unwrap();
    s.save(&applied).unwrap();

    assert_eq!(s.fail_leftovers("daemon_restarted", now).unwrap(), 1);

    let failed = s.load("run").unwrap().unwrap();
    assert_eq!(failed.state, FrameRunState::Failed);
    assert_eq!(failed.failure.as_deref(), Some("daemon_restarted"));
    assert_eq!(failed.finished_at, Some(now));
    assert_eq!(s.load("prop").unwrap().unwrap(), proposed);
    assert_eq!(s.load("appl").unwrap().unwrap(), applied);
}

#[test]
fn fail_leftovers_run_again_changes_nothing_and_counts_zero() {
    let (_t, s, _d) = store();
    let now = t0() + Duration::hours(2);
    s.save(&rec("run", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(s.fail_leftovers("daemon_restarted", now).unwrap(), 1);
    let before = s.load("run").unwrap();
    assert_eq!(
        s.fail_leftovers("other", now + Duration::hours(1)).unwrap(),
        0
    );
    assert_eq!(s.load("run").unwrap(), before);
}

#[test]
fn fail_leftovers_on_a_missing_directory_counts_zero() {
    let (_t, s, _d) = store();
    assert_eq!(s.fail_leftovers("x", t0()).unwrap(), 0);
}

// ---------------------------------------------------------------------------
// L5a-5: corrupt files and unsafe ids
// ---------------------------------------------------------------------------

#[test]
fn a_corrupt_record_file_is_skipped_and_counted_without_error() {
    let (_t, s, dir) = store();
    s.save(&rec("good", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    fs::write(dir.join("bad.json"), b"{ not json").unwrap();
    fs::write(dir.join("wrong-shape.json"), br#"{"run_id": 5}"#).unwrap();

    let all = s.all().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].run_id, "good");
    assert_eq!(s.skipped().unwrap(), 2);
    assert_eq!(s.views().len(), 1);
    assert_eq!(s.load("bad").unwrap(), None);
}

#[test]
fn files_that_are_not_json_are_not_counted_as_skipped() {
    let (_t, s, dir) = store();
    s.save(&rec("good", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    fs::write(dir.join("notes.txt"), b"hello").unwrap();
    assert_eq!(s.skipped().unwrap(), 0);
    assert_eq!(s.all().unwrap().len(), 1);
}

#[test]
fn save_refuses_a_run_id_that_could_escape_the_directory() {
    let (tmp, s, dir) = store();
    for bad in ["a/b", "", "..", "../evil", "a\\b", "a.b"] {
        let err = s
            .save(&rec(bad, "demo.server", 0, FrameRunState::Running))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "run id {bad:?}");
    }
    assert!(!tmp.path().join("evil.json").exists());
    let leftovers = fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(leftovers, 0);
}

// ---------------------------------------------------------------------------
// Memo, lazy directory, atomic write
// ---------------------------------------------------------------------------

#[test]
fn an_edited_record_file_is_re_read_on_the_next_call() {
    let (_t, s, dir) = store();
    s.save(&rec("run", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(s.load("run").unwrap().unwrap().tag, None); // primes the memo

    let path = dir.join("run.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["tag"] = json!("a-much-longer-tag-so-the-file-length-changes");
    fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

    assert_eq!(
        s.load("run").unwrap().unwrap().tag.as_deref(),
        Some("a-much-longer-tag-so-the-file-length-changes")
    );
    assert_eq!(
        s.latest_for("demo.server").unwrap().tag.as_deref(),
        Some("a-much-longer-tag-so-the-file-length-changes")
    );
}

#[test]
fn a_record_file_removed_from_disk_disappears_from_the_listing() {
    let (_t, s, dir) = store();
    s.save(&rec("run", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    assert_eq!(s.all().unwrap().len(), 1);
    fs::remove_file(dir.join("run.json")).unwrap();
    assert!(s.all().unwrap().is_empty());
    assert_eq!(s.load("run").unwrap(), None);
}

#[test]
fn save_creates_the_directory_lazily_and_reading_does_not() {
    let (_t, s, dir) = store();
    assert!(s.all().unwrap().is_empty());
    assert!(s.views().is_empty());
    assert!(!dir.exists());
    s.save(&rec("run", "demo.server", 0, FrameRunState::Running))
        .unwrap();
    assert!(dir.join("run.json").is_file());
}

#[test]
fn saving_over_a_record_replaces_it_and_leaves_no_temp_files() {
    let (_t, s, dir) = store();
    let mut r = rec("run", "demo.server", 0, FrameRunState::Running);
    s.save(&r).unwrap();
    r.state = FrameRunState::Applied;
    s.save(&r).unwrap();
    assert_eq!(
        s.load("run").unwrap().unwrap().state,
        FrameRunState::Applied
    );

    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["run.json".to_string()]);
}
