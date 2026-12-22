//! The scan-layer rules, stated as tests over a synthetic repository tree.
//!
//! Every test works on a copy of `tests/fixtures/tree/` inside a temp dir; the
//! fixture itself is never modified.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lambert_core::scan::{
    Location, NodeFile, Repository, Snapshot, Unregistered, UnregisteredReason,
};
use lambert_core::write::sha256_hex;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn fixture_tree() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tree")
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

/// A fresh copy of the fixture tree and a repository over it.
fn tree() -> (TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture_tree(), dir.path());
    let repo = Repository::new(dir.path().to_path_buf());
    (dir, repo)
}

fn file_at<'a>(snap: &'a Snapshot, root: &Path, rel: &str) -> &'a NodeFile {
    let path = root.join(rel);
    snap.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("{rel} is not among the scanned files"))
}

fn unregistered_at<'a>(snap: &'a Snapshot, root: &Path, rel: &str) -> &'a Unregistered {
    let path = root.join(rel);
    snap.unregistered
        .iter()
        .find(|u| u.path == path)
        .unwrap_or_else(|| panic!("{rel} is not among the unregistered files"))
}

fn is_in_neither(snap: &Snapshot, root: &Path, rel: &str) -> bool {
    let path = root.join(rel);
    !snap.files.iter().any(|f| f.path == path) && !snap.unregistered.iter().any(|u| u.path == path)
}

/// A minimal valid root node file with the given body.
fn root_node_text(id: &str, body: &str) -> String {
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: goal\nstatus: framing\nparent_id: null\n\
         created: 2026-12-01\nupdated: 2026-12-02\n---\n{body}"
    )
}

fn set_mtime(path: &Path, to: std::time::SystemTime) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(to).unwrap();
}

// ---------------------------------------------------------------------------
// L3a-1: every covered file is a node or is unregistered, exactly once
// ---------------------------------------------------------------------------

#[test]
fn every_covered_file_is_either_a_node_or_unregistered_never_both_and_never_neither() {
    let (dir, repo) = tree();
    let snap = repo.scan();

    assert_eq!(snap.files.len(), 14, "node files");
    assert_eq!(snap.unregistered.len(), 3, "unregistered files");

    let mut all: Vec<&Path> = snap.files.iter().map(|f| f.path.as_path()).collect();
    all.extend(snap.unregistered.iter().map(|u| u.path.as_path()));
    let distinct: BTreeSet<&Path> = all.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        all.len(),
        "a file appears in both lists, or twice"
    );

    let expected: BTreeSet<PathBuf> = [
        ".claude/lambert/nodes/demo/demo.badafter.md",
        ".claude/lambert/nodes/demo/demo.client.md",
        ".claude/lambert/nodes/demo/demo.cyc-a.md",
        ".claude/lambert/nodes/demo/demo.cyc-b.md",
        ".claude/lambert/nodes/demo/demo.docs.md",
        ".claude/lambert/nodes/demo/demo.orphan.md",
        ".claude/lambert/nodes/demo/demo.server.api.md",
        ".claude/lambert/nodes/demo/demo.server.md",
        ".claude/lambert/nodes/demo/demo.server.store.md",
        ".claude/prds/dup-a.md",
        ".claude/prds/dup-b.md",
        "docs/prds/demo.md",
        "docs/prds/missing-title.md",
        "docs/prds/plain.md",
        "docs/prds/quiet.md",
        "docs/prds/renamed.md",
        "docs/prds/unclosed.md",
    ]
    .iter()
    .map(|rel| dir.path().join(rel))
    .collect();
    let got: BTreeSet<PathBuf> = all.iter().map(|p| p.to_path_buf()).collect();
    assert_eq!(got, expected);
}

#[test]
fn a_file_with_no_front_matter_is_unregistered_as_no_front_matter() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    let u = unregistered_at(&snap, dir.path(), "docs/prds/plain.md");
    assert_eq!(u.reason, UnregisteredReason::NoFrontMatter);
    assert_eq!(u.field, None);
    assert!(!u.detail.is_empty());
}

#[test]
fn a_file_whose_front_matter_never_closes_is_unregistered_as_unclosed_front_matter() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    let u = unregistered_at(&snap, dir.path(), "docs/prds/unclosed.md");
    assert_eq!(u.reason, UnregisteredReason::UnclosedFrontMatter);
    assert_eq!(u.field, None);
    assert!(!u.detail.is_empty());
}

#[test]
fn a_file_missing_a_required_field_is_unregistered_naming_that_field() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    let u = unregistered_at(&snap, dir.path(), "docs/prds/missing-title.md");
    assert_eq!(u.reason, UnregisteredReason::MissingField);
    assert_eq!(u.field.as_deref(), Some("title"));
    assert!(!u.detail.is_empty());
}

#[test]
fn a_file_with_an_invalid_field_value_is_unregistered_as_invalid_value_naming_the_field() {
    let (dir, repo) = tree();
    fs::write(
        dir.path().join("docs/prds/bad-status.md"),
        "---\nnode_id: bad-status\ntitle: Bad\ngrain: goal\nstatus: sleeping\nparent_id: null\n\
         created: 2026-12-01\nupdated: 2026-12-02\n---\n",
    )
    .unwrap();
    let snap = repo.scan();
    let u = unregistered_at(&snap, dir.path(), "docs/prds/bad-status.md");
    assert_eq!(u.reason, UnregisteredReason::InvalidValue);
    assert_eq!(u.field.as_deref(), Some("status"));
}

#[test]
fn files_outside_the_three_covered_folder_kinds_are_in_neither_list() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    for rel in [
        "docs/visions/x.md",
        "docs/prds/.hidden.md",
        "docs/prds/sub/y.md",
    ] {
        assert!(
            is_in_neither(&snap, dir.path(), rel),
            "{rel} should not be scanned"
        );
    }
}

#[test]
fn two_files_claiming_the_same_node_id_both_appear_among_the_files() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    let a = file_at(&snap, dir.path(), ".claude/prds/dup-a.md");
    let b = file_at(&snap, dir.path(), ".claude/prds/dup-b.md");
    assert_eq!(a.node.node_id, "dup");
    assert_eq!(b.node.node_id, "dup");
}

#[test]
fn a_file_whose_name_differs_from_its_node_id_is_still_a_node_under_its_id() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    let f = file_at(&snap, dir.path(), "docs/prds/renamed.md");
    assert_eq!(f.node.node_id, "other-name");
}

#[test]
fn a_node_in_a_root_folder_is_located_at_root_and_one_in_a_node_folder_is_a_child_of_that_folder() {
    let (dir, repo) = tree();
    let snap = repo.scan();
    assert_eq!(
        file_at(&snap, dir.path(), "docs/prds/demo.md").location,
        Location::Root
    );
    assert_eq!(
        file_at(&snap, dir.path(), ".claude/prds/dup-a.md").location,
        Location::Root
    );
    assert_eq!(
        file_at(
            &snap,
            dir.path(),
            ".claude/lambert/nodes/demo/demo.client.md"
        )
        .location,
        Location::Child {
            folder_root_id: "demo".to_string()
        }
    );
}

#[test]
fn a_repository_with_none_of_the_covered_folders_scans_to_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().to_path_buf());
    let snap = repo.scan();
    assert!(snap.files.is_empty());
    assert!(snap.unregistered.is_empty());
}

#[test]
fn the_repository_reports_the_root_it_was_given() {
    let (dir, repo) = tree();
    assert_eq!(repo.root(), dir.path());
}

// ---------------------------------------------------------------------------
// L3a-3: the cache follows the file, not the clock alone
// ---------------------------------------------------------------------------

#[test]
fn a_second_scan_of_unchanged_files_parses_nothing_again() {
    let (_dir, repo) = tree();
    let first = repo.scan();
    let parsed_after_first = repo.parse_count();
    assert!(
        parsed_after_first > 0,
        "the first scan must parse the files"
    );

    let second = repo.scan();
    assert_eq!(
        repo.parse_count(),
        parsed_after_first,
        "unchanged files were re-parsed"
    );
    assert_eq!(second.files, first.files);
    assert_eq!(second.unregistered, first.unregistered);
}

#[test]
fn a_file_rewritten_to_the_same_length_with_a_new_mtime_is_parsed_again_and_shows_its_new_content()
{
    let (dir, repo) = tree();
    let path = dir.path().join("docs/prds/quiet.md");
    let first = repo.scan();
    assert_eq!(
        file_at(&first, dir.path(), "docs/prds/quiet.md").node.title,
        "Quiet line"
    );
    let parsed_before = repo.parse_count();

    let old = fs::read_to_string(&path).unwrap();
    let new = old.replace("Quiet line", "Loudy line");
    assert_eq!(old.len(), new.len(), "the rewrite must keep the length");
    let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, new).unwrap();
    set_mtime(&path, old_mtime + Duration::from_secs(10));

    let second = repo.scan();
    assert_eq!(
        repo.parse_count(),
        parsed_before + 1,
        "exactly the rewritten file is re-parsed"
    );
    assert_eq!(
        file_at(&second, dir.path(), "docs/prds/quiet.md")
            .node
            .title,
        "Loudy line"
    );
}

#[test]
fn a_file_rewritten_to_a_different_length_is_parsed_again() {
    let (dir, repo) = tree();
    let path = dir.path().join("docs/prds/quiet.md");
    repo.scan();
    let parsed_before = repo.parse_count();

    let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("Quiet line", "A much longer title");
    fs::write(&path, text).unwrap();
    // Keep the mtime unchanged: the length alone must invalidate the cache.
    set_mtime(&path, old_mtime);

    let snap = repo.scan();
    assert_eq!(repo.parse_count(), parsed_before + 1);
    assert_eq!(
        file_at(&snap, dir.path(), "docs/prds/quiet.md").node.title,
        "A much longer title"
    );
}

#[test]
fn a_file_that_vanishes_is_dropped_from_the_next_scan() {
    let (dir, repo) = tree();
    let before = repo.scan();
    assert!(!is_in_neither(&before, dir.path(), "docs/prds/quiet.md"));
    assert!(!is_in_neither(&before, dir.path(), "docs/prds/plain.md"));

    fs::remove_file(dir.path().join("docs/prds/quiet.md")).unwrap();
    fs::remove_file(dir.path().join("docs/prds/plain.md")).unwrap();
    let after = repo.scan();

    assert!(is_in_neither(&after, dir.path(), "docs/prds/quiet.md"));
    assert!(is_in_neither(&after, dir.path(), "docs/prds/plain.md"));
    assert_eq!(after.files.len(), 13);
    assert_eq!(after.unregistered.len(), 2);
}

#[test]
fn a_file_that_appears_is_picked_up_by_the_next_scan() {
    let (dir, repo) = tree();
    repo.scan();
    let parsed_before = repo.parse_count();

    fs::write(
        dir.path().join("docs/prds/fresh.md"),
        root_node_text("fresh", "# Fresh\n"),
    )
    .unwrap();
    let snap = repo.scan();

    assert_eq!(
        file_at(&snap, dir.path(), "docs/prds/fresh.md")
            .node
            .node_id,
        "fresh"
    );
    assert_eq!(
        repo.parse_count(),
        parsed_before + 1,
        "only the new file is parsed"
    );
    assert_eq!(snap.files.len(), 15);
}

#[test]
fn a_vanished_file_that_returns_is_parsed_afresh() {
    let (dir, repo) = tree();
    let path = dir.path().join("docs/prds/quiet.md");
    let original = fs::read(&path).unwrap();
    repo.scan();
    fs::remove_file(&path).unwrap();
    repo.scan();
    let parsed_before = repo.parse_count();

    fs::write(&path, original).unwrap();
    let snap = repo.scan();
    assert_eq!(
        file_at(&snap, dir.path(), "docs/prds/quiet.md")
            .node
            .node_id,
        "quiet"
    );
    assert_eq!(repo.parse_count(), parsed_before + 1);
}

// ---------------------------------------------------------------------------
// L3a-4: where a child lives, and what counts as a node file
// ---------------------------------------------------------------------------

#[test]
fn a_childs_path_is_its_file_in_its_roots_node_folder() {
    let (dir, repo) = tree();
    assert_eq!(
        repo.child_path("demo", "demo.client"),
        dir.path().join(".claude/lambert/nodes/demo/demo.client.md")
    );
}

#[test]
fn the_three_folder_kinds_are_covered() {
    let (dir, repo) = tree();
    let root = dir.path();
    assert!(repo.covers(&root.join("docs/prds/demo.md")));
    assert!(repo.covers(&root.join(".claude/prds/dup-a.md")));
    assert!(repo.covers(&root.join(".claude/lambert/nodes/demo/demo.client.md")));
}

#[test]
fn a_file_not_yet_on_disk_is_covered_by_its_location_alone() {
    let (dir, repo) = tree();
    assert!(repo.covers(&dir.path().join("docs/prds/not-written-yet.md")));
    assert!(repo.covers(&repo.child_path("demo", "demo.new")));
}

#[test]
fn files_outside_the_three_folder_kinds_are_not_covered() {
    let (dir, repo) = tree();
    let root = dir.path();
    for rel in [
        "docs/visions/x.md",
        "docs/prds/.hidden.md",
        "docs/prds/sub/y.md",
        "docs/prds/notes.txt",
        "docs/prds/demo.md.bak",
        ".claude/lambert/nodes/demo/sub/x.md",
        ".claude/lambert/nodes/demo/notes.txt",
        ".claude/lambert/nodes/demo.md",
        ".claude/lambert/nodes/demo/.hidden.md",
        "README.md",
    ] {
        assert!(!repo.covers(&root.join(rel)), "{rel} must not be covered");
    }
}

#[test]
fn the_root_directory_and_the_covered_folders_themselves_are_not_covered() {
    let (dir, repo) = tree();
    assert!(!repo.covers(dir.path()));
    assert!(!repo.covers(&dir.path().join("docs/prds")));
    assert!(!repo.covers(&dir.path().join(".claude/lambert/nodes/demo")));
}

#[test]
fn paths_outside_the_repository_root_are_not_covered() {
    let (_dir, repo) = tree();
    let other = tempfile::tempdir().unwrap();
    copy_dir(&fixture_tree(), other.path());
    assert!(!repo.covers(&other.path().join("docs/prds/demo.md")));
    assert!(!repo.covers(Path::new("/docs/prds/demo.md")));
    assert!(!repo.covers(Path::new("docs/prds/demo.md")));
}

#[test]
fn covers_agrees_with_what_scan_lists() {
    let (_dir, repo) = tree();
    let snap = repo.scan();
    for path in snap
        .files
        .iter()
        .map(|f| &f.path)
        .chain(snap.unregistered.iter().map(|u| &u.path))
    {
        assert!(
            repo.covers(path),
            "{} was scanned but is not covered",
            path.display()
        );
    }
}

// ---------------------------------------------------------------------------
// L3a-5: an unanswered question in the body
// ---------------------------------------------------------------------------

#[test]
fn only_the_node_whose_body_asks_an_open_question_is_flagged() {
    let (_dir, repo) = tree();
    let snap = repo.scan();
    let flagged: Vec<&str> = snap
        .files
        .iter()
        .filter(|f| f.body_has_open_question)
        .map(|f| f.node.node_id.as_str())
        .collect();
    assert_eq!(flagged, vec!["demo.client"]);
}

/// Scan one probe file per body and return which bodies were flagged.
fn flagged_bodies(bodies: &[&str]) -> Vec<(String, bool)> {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("docs/prds")).unwrap();
    for (i, body) in bodies.iter().enumerate() {
        fs::write(
            dir.path().join(format!("docs/prds/probe-{i}.md")),
            root_node_text(&format!("probe-{i}"), body),
        )
        .unwrap();
    }
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    assert_eq!(
        snap.files.len(),
        bodies.len(),
        "every probe must parse as a node"
    );
    bodies
        .iter()
        .enumerate()
        .map(|(i, body)| {
            let f = file_at(&snap, dir.path(), &format!("docs/prds/probe-{i}.md"));
            (body.to_string(), f.body_has_open_question)
        })
        .collect()
}

#[test]
fn a_body_line_that_starts_with_an_open_question_marker_is_flagged() {
    let bodies = [
        "TBD\n",
        "tbd: pick a transport\n",
        "TBD.\n",
        "?? unsure about this\n",
        "??\n",
        "Open question: which transport?\n",
        "OPEN QUESTION which transport?\n",
        "**Open question:** which transport?\n",
        "**TBD** later\n",
        "    TBD\n",
        "\t?? tabbed\n",
        "# Heading\n\nSome text.\nTBD: later in the body\n",
    ];
    for (body, flagged) in flagged_bodies(&bodies) {
        assert!(flagged, "body {body:?} should be flagged");
    }
}

#[test]
fn a_body_line_that_merely_mentions_the_markers_is_not_flagged() {
    let bodies = [
        "tbdx\n",
        "TBDs are tracked elsewhere\n",
        "The open question is settled.\n",
        "Nothing is TBD here\n",
        "Is this ?? unclear\n",
        "Plain body.\n",
        "",
    ];
    for (body, flagged) in flagged_bodies(&bodies) {
        assert!(!flagged, "body {body:?} should not be flagged");
    }
}

#[test]
fn a_marker_in_the_front_matter_does_not_flag_the_body() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("docs/prds")).unwrap();
    fs::write(
        dir.path().join("docs/prds/fm.md"),
        "---\nnode_id: fm\ntitle: TBD\ngrain: goal\nstatus: framing\nparent_id: null\n\
         created: 2026-12-01\nupdated: 2026-12-02\ntags: [open-question]\n---\nNothing open.\n",
    )
    .unwrap();
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    assert!(!file_at(&snap, dir.path(), "docs/prds/fm.md").body_has_open_question);
}

// ---------------------------------------------------------------------------
// The recorded hash is the hash of the file
// ---------------------------------------------------------------------------

#[test]
fn each_nodes_sha256_is_the_hash_of_its_file_bytes() {
    let (_dir, repo) = tree();
    let snap = repo.scan();
    assert!(!snap.files.is_empty());
    for f in &snap.files {
        assert_eq!(
            f.sha256,
            sha256_hex(&fs::read(&f.path).unwrap()),
            "{}",
            f.path.display()
        );
    }
}

#[test]
fn a_changed_file_is_reported_with_the_hash_of_its_new_bytes() {
    let (dir, repo) = tree();
    let path = dir.path().join("docs/prds/quiet.md");
    let before = file_at(&repo.scan(), dir.path(), "docs/prds/quiet.md")
        .sha256
        .clone();

    let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("Quiet line", "Loudy line");
    fs::write(&path, &text).unwrap();
    set_mtime(&path, old_mtime + Duration::from_secs(10));

    let after = file_at(&repo.scan(), dir.path(), "docs/prds/quiet.md")
        .sha256
        .clone();
    assert_ne!(after, before);
    assert_eq!(after, sha256_hex(text.as_bytes()));
}

// ---------------------------------------------------------------------------
// Shared across threads
// ---------------------------------------------------------------------------

#[test]
fn a_repository_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Repository>();
}

#[test]
fn concurrent_scans_of_one_repository_agree() {
    let (_dir, repo) = tree();
    let expected = repo.scan().files.len();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| s.spawn(|| repo.scan().files.len()))
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), expected);
        }
    });
}
