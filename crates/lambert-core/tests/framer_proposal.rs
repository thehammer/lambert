//! The framer's proposal rules (L9c), stated as tests.
//!
//! A proposal is a draft turned into one all-or-none changeset plus a summary,
//! stored on a frame-run record and applied later, if the subtree is still as
//! the run found it. The tests copy the `framer` fixture (root `demo` with goal
//! `demo.server` over tasks `demo.server.api` (done) and `demo.server.store`
//! (ready), task `demo.client`), build a draft on `demo.server` by hand, and
//! drive `to_changeset`, `build`, `store`, `check_stale`, `apply` and
//! `apply_node` from outside. Nothing here frames: no stepper is involved.
//! Everything is synthetic.

// `View` has no `Debug`, so `expect_err` is unavailable on `Result<View, _>`.
#![allow(clippy::err_expect)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use common::{copy_fixture, FakeSources};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::conflicts::conflicts;
use lambert_core::editor::YamlOut;
use lambert_core::engine::{Engine, EngineConfig, View};
use lambert_core::framer::draft::Draft;
use lambert_core::framer::proposal::{
    self, PickNote, Proposal, ProposalError, ProposalParts, TreeEntry,
};
use lambert_core::history::HistoryEntry;
use lambert_core::runs::RunRecord;
use lambert_core::scan::Repository;
use lambert_core::schema::{Grain, Node, Question, QuestionOption, Status};
use lambert_core::status::FrameRunState;
use lambert_core::validate::{parse, split, Split};
use lambert_core::write::{sha256_hex, Changeset, FileOp, KeyEdit};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

struct Rig {
    root: TempDir,
    _state: TempDir,
    engine: Engine,
    sources: FakeSources,
    view: View,
}

/// The engine's clock: 2026-12-23 03:00 UTC, which is 2026-12-22 in Chicago.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

/// When the run started: a different Chicago date from `now()`, so a test can
/// tell which of the two stamped a file.
fn started() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 18, 0, 0).unwrap()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn rig() -> Rig {
    rig_with(|_| {})
}

/// A rig whose fixture copy is changed by `prepare` before the first read.
fn rig_with(prepare: impl FnOnce(&Path)) -> Rig {
    let root = copy_fixture("framer");
    prepare(root.path());
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.path().to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let sources = FakeSources::new();
    let view = engine.read_view(&sources).expect("a read view");
    Rig {
        root,
        _state: state,
        engine,
        sources,
        view,
    }
}

fn node_path(root: &Path, id: &str) -> PathBuf {
    root.join(".claude/lambert/nodes/demo")
        .join(format!("{id}.md"))
}

fn child_path(rig: &Rig, id: &str) -> PathBuf {
    Repository::new(rig.root.path().to_path_buf()).child_path("demo", id)
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files_under(&entry.path(), out);
        } else {
            out.push(entry.path());
        }
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut paths = Vec::new();
    files_under(root, &mut paths);
    paths.into_iter().map(|p| (p.clone(), read(&p))).collect()
}

/// Files that differ between two snapshots, were added, or were removed.
fn changed_paths(
    before: &BTreeMap<PathBuf, Vec<u8>>,
    after: &BTreeMap<PathBuf, Vec<u8>>,
) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    for (p, bytes) in before {
        if after.get(p) != Some(bytes) {
            out.insert(p.clone());
        }
    }
    for p in after.keys() {
        if !before.contains_key(p) {
            out.insert(p.clone());
        }
    }
    out
}

fn assert_nothing_written(before: &BTreeMap<PathBuf, Vec<u8>>, root: &Path) {
    let after = snapshot(root);
    let changed = changed_paths(before, &after);
    assert!(changed.is_empty(), "files changed: {changed:?}");
}

/// The front matter and the bytes after its closing fence.
fn front_matter_and_body(bytes: &[u8]) -> (String, Vec<u8>) {
    match split(bytes) {
        Split::Block {
            fm_start,
            fm_end,
            body_start,
        } => (
            String::from_utf8(bytes[fm_start..fm_end].to_vec()).unwrap(),
            bytes[body_start..].to_vec(),
        ),
        other => panic!("expected front matter, got {other:?}"),
    }
}

fn node_of(path: &Path) -> Node {
    let (fm, _) = front_matter_and_body(&read(path));
    parse(&fm).unwrap_or_else(|p| panic!("{} does not parse: {p:?}", path.display()))
}

fn body_of(path: &Path) -> Vec<u8> {
    front_matter_and_body(&read(path)).1
}

/// Top-level keys of a front-matter block, in file order.
fn top_level_keys(fm: &str) -> Vec<String> {
    fm.lines()
        .filter(|l| !l.is_empty() && !l.starts_with([' ', '#', '-', '\t']))
        .filter_map(|l| l.split_once(':').map(|(k, _)| k.to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

fn node_touching(id: &str, parent: &str, touches: &[&str]) -> Node {
    let list = touches.join(", ");
    parse(&format!(
        "node_id: {id}\ntitle: New {id}\ngrain: task\nstatus: framing\nparent_id: {parent}\napproach:\n  summary: Do it in one pass.\n  commits_to: [one pass]\n  touches: [{list}]\n  interfaces:\n    changes: []\n    uses: []\n  constraints_read: [demo]\n  committed_at: 2026-12-10\ndone_when: It is done.\ncreated: 2026-12-10\nupdated: 2026-12-10\n"
    ))
    .expect("synthetic node parses")
}

fn node(id: &str, parent: &str) -> Node {
    node_touching(id, parent, &[&format!("src/{id}.rs")])
}

fn set(key: &str, value: YamlOut) -> KeyEdit {
    KeyEdit::Set(key.to_string(), value)
}

fn resolution_entry() -> YamlOut {
    YamlOut::List(vec![YamlOut::Map(vec![
        ("with".into(), YamlOut::str("demo.server.a")),
        ("kind".into(), YamlOut::str("accept")),
        ("conflict".into(), YamlOut::str("file")),
        (
            "detail".into(),
            YamlOut::str("Both touch the same seam; accepted."),
        ),
        ("at".into(), YamlOut::Date(date(2026, 12, 10))),
    ])])
}

/// Two created children (the first retitled and the second given an `after`
/// after creation), `demo.server.store` abandoned and superseded in three
/// separate edits, and a resolution entry on the goal.
fn staged_draft(rig: &Rig) -> Draft {
    let mut d = Draft::from_view(&rig.view, "demo.server").expect("a draft on demo.server");
    d.create(
        "demo.server.a",
        node("demo.server.a", "demo.server"),
        "Serve reads from memory.",
    )
    .unwrap();
    d.create(
        "demo.server.b",
        node("demo.server.b", "demo.server"),
        "Persist writes to disk.",
    )
    .unwrap();
    d.edit(
        "demo.server.a",
        vec![set("title", YamlOut::str("Memory reads"))],
    )
    .unwrap();
    d.edit(
        "demo.server.b",
        vec![set("after", YamlOut::strs(["demo.server.a"]))],
    )
    .unwrap();
    d.edit(
        "demo.server.store",
        vec![set("status", YamlOut::str("abandoned"))],
    )
    .unwrap();
    d.edit(
        "demo.server.store",
        vec![set("superseded_by", YamlOut::str("demo.server.b"))],
    )
    .unwrap();
    d.edit(
        "demo.server.store",
        vec![set("title", YamlOut::str("Store (replaced)"))],
    )
    .unwrap();
    d.edit("demo.server", vec![set("resolution", resolution_entry())])
        .unwrap();
    d
}

/// Create `a`, `b` and `c`, and edit nothing.
fn three_creates(rig: &Rig) -> Draft {
    let mut d = Draft::from_view(&rig.view, "demo.server").unwrap();
    for id in ["demo.server.a", "demo.server.b", "demo.server.c"] {
        d.create(id, node(id, "demo.server"), "Body.").unwrap();
    }
    d
}

/// Create `a` and `b`, and edit `demo.server.store`: three files in all.
fn two_creates_and_an_edit(rig: &Rig) -> Draft {
    let mut d = Draft::from_view(&rig.view, "demo.server").unwrap();
    for id in ["demo.server.a", "demo.server.b"] {
        d.create(id, node(id, "demo.server"), "Body.").unwrap();
    }
    d.edit(
        "demo.server.store",
        vec![set("status", YamlOut::str("abandoned"))],
    )
    .unwrap();
    d
}

fn question() -> Question {
    Question {
        question_id: "q1".into(),
        what: "Which store?".into(),
        context: "Two fit.".into(),
        options: vec![
            QuestionOption {
                label: "memory".into(),
                summary: "Keep it in memory".into(),
            },
            QuestionOption {
                label: "disk".into(),
                summary: "Keep it on disk".into(),
            },
        ],
        escalated_from: None,
        escalated_at: None,
    }
}

fn pick_note() -> PickNote {
    PickNote {
        node_id: "demo.server".into(),
        question: "Which store?".into(),
        chose: "memory".into(),
        rejected: vec!["disk".into()],
        reason: "Cheaper.".into(),
    }
}

fn parts() -> ProposalParts {
    ProposalParts {
        picks: vec![pick_note()],
        replaced: vec!["demo.server.store".into()],
        cost_usd: 0.5,
        ..ProposalParts::default()
    }
}

/// The ids of the subtree the way the run saw it at its start.
fn start_ids(rig: &Rig) -> Vec<String> {
    Draft::from_view(&rig.view, "demo.server")
        .unwrap()
        .subtree()
        .iter()
        .cloned()
        .collect()
}

/// A running record carrying what the run saw at its start.
fn record_for(rig: &Rig, draft: &Draft) -> RunRecord {
    let mut record = RunRecord::new("run-1", "demo.server", "demo.server", started(), "tester");
    record.subtree_sha256 = draft.subtree_sha256().clone();
    record.subtree_ids = start_ids(rig);
    record
}

/// Build, store and reload: the record the way `apply` will see it.
fn store_proposal(
    rig: &Rig,
    draft: &Draft,
    parts: ProposalParts,
    end_state: Option<FrameRunState>,
) -> (RunRecord, Proposal) {
    let mut record = record_for(rig, draft);
    let proposal = proposal::build(draft, &record, parts);
    proposal::store(rig.engine.runs(), &mut record, &proposal, end_state).expect("store saves");
    let loaded = rig
        .engine
        .runs()
        .load("run-1")
        .expect("load reads")
        .expect("the record was saved");
    (loaded, proposal)
}

fn stored(rig: &Rig) -> RunRecord {
    let d = staged_draft(rig);
    store_proposal(rig, &d, parts(), None).0
}

fn run_apply(rig: &Rig, record: &RunRecord) -> Result<View, ProposalError> {
    proposal::apply(
        &rig.engine,
        &rig.sources,
        rig.engine.runs(),
        record,
        "tester",
    )
}

fn reload(rig: &Rig) -> RunRecord {
    rig.engine
        .runs()
        .load("run-1")
        .unwrap()
        .expect("the record is saved")
}

/// History lines the framer wrote on `id`.
fn framer_history(rig: &Rig, id: &str) -> Vec<HistoryEntry> {
    rig.engine
        .history()
        .recent(id, 50)
        .unwrap()
        .into_iter()
        .filter(|e| e.by.starts_with("framer"))
        .collect()
}

fn hand_edit_title(path: &Path) {
    let text = fs::read_to_string(path).unwrap();
    let edited = text.replacen("title: Store\n", "title: Store by hand\n", 1);
    assert_ne!(text, edited, "the hand edit must change the file");
    fs::write(path, edited).unwrap();
}

fn stale_name(err: &ProposalError) -> String {
    match err {
        ProposalError::Stale { path_or_id } => path_or_id.clone(),
        other => panic!("expected Stale, got {other:?}"),
    }
}

/// Re-read so the engine's own status write-back has settled before a
/// before/after comparison.
fn settle(rig: &Rig) {
    rig.engine.read_view(&rig.sources).expect("a read view");
}

const HAND_CHILD: &str = "---\nnode_id: demo.server.hand\ntitle: Hand made\ngrain: goal\nstatus: framing\nparent_id: demo.server\ncreated: 2026-12-10\nupdated: 2026-12-10\n---\n# Hand made\n";

// ---------------------------------------------------------------------------
// L9c-1. The changeset a draft becomes
// ---------------------------------------------------------------------------

#[test]
fn every_created_node_becomes_a_create_at_its_child_path() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    let creates: Vec<&PathBuf> = cs
        .ops
        .iter()
        .filter_map(|op| match op {
            FileOp::Create { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(
        creates,
        vec![
            &child_path(&rig, "demo.server.a"),
            &child_path(&rig, "demo.server.b")
        ]
    );
    assert!(child_path(&rig, "demo.server.a")
        .ends_with(Path::new(".claude/lambert/nodes/demo/demo.server.a.md")));
}

#[test]
fn every_touched_existing_node_becomes_one_edit_carrying_the_hash_its_file_had_at_draft_creation() {
    let rig = rig();
    let store_path = node_path(rig.root.path(), "demo.server.store");
    let goal_path = node_path(rig.root.path(), "demo.server");
    let store_hash = sha256_hex(&read(&store_path));
    let goal_hash = sha256_hex(&read(&goal_path));

    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    let edits: Vec<(&PathBuf, &String)> = cs
        .ops
        .iter()
        .filter_map(|op| match op {
            FileOp::Edit {
                path, read_sha256, ..
            } => Some((path, read_sha256)),
            _ => None,
        })
        .collect();
    assert_eq!(
        edits,
        vec![(&goal_path, &goal_hash), (&store_path, &store_hash)],
        "one edit per touched node, by node id"
    );
}

#[test]
fn the_edit_hash_is_the_one_from_draft_creation_even_if_the_file_changed_since() {
    let rig = rig();
    let store_path = node_path(rig.root.path(), "demo.server.store");
    let original = sha256_hex(&read(&store_path));
    let d = staged_draft(&rig);
    hand_edit_title(&store_path);
    assert_ne!(sha256_hex(&read(&store_path)), original);

    let cs = proposal::to_changeset(&d, now());
    let hash = cs.ops.iter().find_map(|op| match op {
        FileOp::Edit {
            path, read_sha256, ..
        } if path == &store_path => Some(read_sha256.clone()),
        _ => None,
    });
    assert_eq!(hash, Some(original));
}

#[test]
fn several_edits_to_one_node_fold_into_one_edit_op_stamped_with_todays_chicago_date() {
    let rig = rig();
    let store_path = node_path(rig.root.path(), "demo.server.store");
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());

    let for_store: Vec<&Vec<KeyEdit>> = cs
        .ops
        .iter()
        .filter_map(|op| match op {
            FileOp::Edit { path, edits, .. } if path == &store_path => Some(edits),
            _ => None,
        })
        .collect();
    assert_eq!(for_store.len(), 1, "three edits, one op");
    let edits = for_store[0];
    for expected in [
        set("status", YamlOut::str("abandoned")),
        set("superseded_by", YamlOut::str("demo.server.b")),
        set("title", YamlOut::str("Store (replaced)")),
        set("updated", YamlOut::Date(date(2026, 12, 22))),
    ] {
        assert!(
            edits.contains(&expected),
            "missing {expected:?} in {edits:?}"
        );
    }
    assert_eq!(edits.len(), 4, "{edits:?}");
}

#[test]
fn edits_to_a_node_created_in_the_same_draft_fold_into_its_create() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    for id in ["demo.server.a", "demo.server.b"] {
        let path = child_path(&rig, id);
        assert!(
            !cs.ops
                .iter()
                .any(|op| matches!(op, FileOp::Edit { path: p, .. } if p == &path)),
            "no Edit op for {id}"
        );
    }
    let bytes = create_bytes(&cs, &child_path(&rig, "demo.server.a"));
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("title: Memory reads"), "{text}");
    let bytes_b = create_bytes(&cs, &child_path(&rig, "demo.server.b"));
    let text_b = String::from_utf8(bytes_b).unwrap();
    assert!(text_b.contains("demo.server.a"), "the after edit: {text_b}");
}

fn create_bytes(cs: &Changeset, path: &Path) -> Vec<u8> {
    cs.ops
        .iter()
        .find_map(|op| match op {
            FileOp::Create { path: p, bytes } if p == path => Some(bytes.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no Create for {}", path.display()))
}

#[test]
fn creates_come_before_edits_and_each_group_is_ordered_by_node_id() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    let shape: Vec<(bool, &Path)> = cs
        .ops
        .iter()
        .map(|op| (matches!(op, FileOp::Create { .. }), op.path()))
        .collect();
    let expected: Vec<(bool, PathBuf)> = vec![
        (true, child_path(&rig, "demo.server.a")),
        (true, child_path(&rig, "demo.server.b")),
        (false, node_path(rig.root.path(), "demo.server")),
        (false, node_path(rig.root.path(), "demo.server.store")),
    ];
    assert_eq!(
        shape,
        expected
            .iter()
            .map(|(c, p)| (*c, p.as_path()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn the_same_draft_always_gives_an_equal_changeset() {
    let rig = rig();
    let d = staged_draft(&rig);
    assert_eq!(
        proposal::to_changeset(&d, now()),
        proposal::to_changeset(&d, now())
    );
    let d2 = staged_draft(&rig);
    assert_eq!(
        proposal::to_changeset(&d, now()),
        proposal::to_changeset(&d2, now()),
        "two drafts with the same ops"
    );
}

#[test]
fn a_created_file_parses_back_to_the_draft_node_apart_from_its_updated_date() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    for id in ["demo.server.a", "demo.server.b"] {
        let bytes = create_bytes(&cs, &child_path(&rig, id));
        let (fm, _) = front_matter_and_body(&bytes);
        let parsed = parse(&fm).expect("the created front matter parses");
        let wanted = d.node(id).unwrap().clone();
        assert_eq!(parsed.updated, date(2026, 12, 22), "{id}: today in Chicago");
        let parsed = Node {
            updated: wanted.updated,
            ..parsed
        };
        assert_eq!(parsed, wanted, "{id} round trips");
    }
}

#[test]
fn a_created_file_is_fences_front_matter_in_schema_order_then_title_heading_and_body() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    let bytes = create_bytes(&cs, &child_path(&rig, "demo.server.b"));
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.starts_with("---\nnode_id: demo.server.b\n"), "{text}");

    let (fm, body) = front_matter_and_body(&bytes);
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "# New demo.server.b\n\nPersist writes to disk.\n"
    );

    let order = [
        "node_id",
        "title",
        "grain",
        "status",
        "parent_id",
        "after",
        "blocked_on",
        "blocked_reason",
        "approach",
        "done_when",
        "conflicts_with",
        "resolution",
        "framer_mode",
        "lineage",
        "superseded_by",
        "mother_jobs",
        "prs",
        "plan_docs",
        "priority",
        "tags",
        "created",
        "updated",
    ];
    let keys = top_level_keys(&fm);
    assert!(keys.contains(&"after".to_string()), "{keys:?}");
    let positions: Vec<usize> = keys
        .iter()
        .map(|k| {
            order
                .iter()
                .position(|o| o == k)
                .unwrap_or_else(|| panic!("unexpected key {k}"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "keys out of schema order: {keys:?}"
    );
}

#[test]
fn a_created_nodes_body_title_is_its_final_draft_title() {
    let rig = rig();
    let d = staged_draft(&rig);
    let cs = proposal::to_changeset(&d, now());
    let (_, body) = front_matter_and_body(&create_bytes(&cs, &child_path(&rig, "demo.server.a")));
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "# Memory reads\n\nServe reads from memory.\n"
    );
}

#[test]
fn a_draft_with_no_ops_gives_an_empty_changeset() {
    let rig = rig();
    let d = Draft::from_view(&rig.view, "demo.server").unwrap();
    assert!(proposal::to_changeset(&d, now()).ops.is_empty());
}

#[test]
fn building_a_proposal_touches_no_file() {
    let rig = rig();
    let d = staged_draft(&rig);
    let before = snapshot(rig.root.path());
    let record = record_for(&rig, &d);
    let _ = proposal::build(&d, &record, parts());
    assert_nothing_written(&before, rig.root.path());
}

// ---------------------------------------------------------------------------
// build: the proposal and its summary
// ---------------------------------------------------------------------------

#[test]
fn a_proposal_carries_the_run_id_and_the_changeset_stamped_at_the_runs_start() {
    let rig = rig();
    let d = staged_draft(&rig);
    let record = record_for(&rig, &d);
    let p = proposal::build(&d, &record, parts());
    assert_eq!(p.proposal_id, "run-1");
    assert_eq!(p.changeset, proposal::to_changeset(&d, started()));
    let store_edit = p
        .changeset
        .ops
        .iter()
        .find_map(|op| match op {
            FileOp::Edit { edits, path, .. } if path.ends_with("demo.server.store.md") => {
                Some(edits.clone())
            }
            _ => None,
        })
        .expect("an edit of the store");
    assert!(store_edit.contains(&set("updated", YamlOut::Date(date(2026, 12, 20)))));
}

#[test]
fn the_summary_lists_one_tree_entry_per_created_or_edited_node_sorted_by_id() {
    let rig = rig();
    let d = staged_draft(&rig);
    let p = proposal::build(&d, &record_for(&rig, &d), parts());
    let ids: Vec<&str> = p.summary.tree.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "demo.server",
            "demo.server.a",
            "demo.server.b",
            "demo.server.store"
        ]
    );
    let entry = |id: &str| -> &TreeEntry { p.summary.tree.iter().find(|e| e.id == id).unwrap() };

    let a = entry("demo.server.a");
    assert_eq!(a.title, "Memory reads");
    assert_eq!(a.grain, Grain::Task);
    assert_eq!(a.status, Status::Framing);
    assert_eq!(a.approach_summary.as_deref(), Some("Do it in one pass."));
    assert_eq!(a.touches, vec!["src/demo.server.a.rs".to_string()]);
    assert_eq!(a.done_when.as_deref(), Some("It is done."));
    assert!(a.after.is_empty());

    let b = entry("demo.server.b");
    assert_eq!(b.after, vec!["demo.server.a".to_string()]);

    let store = entry("demo.server.store");
    assert_eq!(store.status, Status::Abandoned);
    assert_eq!(store.title, "Store (replaced)");

    assert_eq!(entry("demo.server").approach_summary, None);
}

#[test]
fn the_summary_carries_the_parts_conflicts_questions_picks_replaced_and_cost() {
    let rig = rig();
    let mut d = Draft::from_view(&rig.view, "demo.server").unwrap();
    d.create(
        "demo.server.cache",
        node_touching("demo.server.cache", "demo.server", &["src/store.rs"]),
        "Cache.",
    )
    .unwrap();
    let report = conflicts(d.tree(), "demo.server");
    assert!(!report.conflicts.is_empty(), "the premise: a file conflict");
    let q = question();
    let p = proposal::build(
        &d,
        &record_for(&rig, &d),
        ProposalParts {
            conflicts: report.conflicts.clone(),
            questions: vec![q.clone()],
            ..parts()
        },
    );
    let expected_conflicts: Vec<Value> = report
        .conflicts
        .iter()
        .map(|c| serde_json::to_value(c).unwrap())
        .collect();
    assert_eq!(p.summary.conflicts, expected_conflicts);
    assert_eq!(p.summary.questions, vec![serde_json::to_value(&q).unwrap()]);
    assert_eq!(p.summary.picks, vec![pick_note()]);
    assert_eq!(p.summary.replaced, vec!["demo.server.store".to_string()]);
    assert_eq!(p.summary.cost_usd, 0.5);
}

#[test]
fn a_proposal_round_trips_through_json() {
    let rig = rig();
    let d = staged_draft(&rig);
    let p = proposal::build(&d, &record_for(&rig, &d), parts());
    let json = serde_json::to_value(&p).unwrap();
    let back: Proposal = serde_json::from_value(json.clone()).expect("deserialises");
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
    assert_eq!(back.changeset, p.changeset);
    assert_eq!(back.proposal_id, "run-1");
}

// ---------------------------------------------------------------------------
// L9c-5. store: what the record says afterwards
// ---------------------------------------------------------------------------

#[test]
fn storing_a_proposal_without_questions_leaves_the_run_proposed_and_persists_it() {
    let rig = rig();
    let d = staged_draft(&rig);
    let mut record = record_for(&rig, &d);
    let p = proposal::build(&d, &record, parts());
    proposal::store(rig.engine.runs(), &mut record, &p, None).expect("store saves");

    assert_eq!(record.state, FrameRunState::Proposed);
    assert_eq!(record.proposal, Some(serde_json::to_value(&p).unwrap()));
    assert!(record.questions.is_empty());
    assert_eq!(record.cost_usd, 0.5);

    let loaded = reload(&rig);
    assert_eq!(loaded, record, "what store saved is what the record holds");
    assert_eq!(loaded.state, FrameRunState::Proposed);
}

#[test]
fn storing_a_proposal_with_a_question_needs_the_operator_and_keeps_the_question_on_the_record() {
    let rig = rig();
    let d = staged_draft(&rig);
    let mut record = record_for(&rig, &d);
    let q = question();
    let p = proposal::build(
        &d,
        &record,
        ProposalParts {
            questions: vec![q.clone()],
            ..parts()
        },
    );
    proposal::store(rig.engine.runs(), &mut record, &p, None).unwrap();

    let loaded = reload(&rig);
    assert_eq!(loaded.state, FrameRunState::NeedsOperator);
    assert_eq!(loaded.questions, vec![serde_json::to_value(&q).unwrap()]);
    assert_eq!(loaded.questions, p.summary.questions);
    assert!(loaded.proposal.is_some());
    assert_eq!(loaded.cost_usd, 0.5);
}

#[test]
fn an_explicit_end_state_is_respected_even_with_a_question() {
    let rig = rig();
    let d = staged_draft(&rig);
    let mut record = record_for(&rig, &d);
    let p = proposal::build(
        &d,
        &record,
        ProposalParts {
            questions: vec![question()],
            ..parts()
        },
    );
    proposal::store(
        rig.engine.runs(),
        &mut record,
        &p,
        Some(FrameRunState::Failed),
    )
    .unwrap();
    assert_eq!(reload(&rig).state, FrameRunState::Failed);
    assert!(reload(&rig).proposal.is_some());
}

// ---------------------------------------------------------------------------
// L9c-2. apply: what a stored proposal does
// ---------------------------------------------------------------------------

#[test]
fn applying_a_stored_proposal_writes_exactly_its_nodes_approaches_and_resolution() {
    let rig = rig();
    let record = stored(&rig);
    settle(&rig);
    let before = snapshot(rig.root.path());

    let view = run_apply(&rig, &record).expect("the proposal applies");

    let after = snapshot(rig.root.path());
    let a = child_path(&rig, "demo.server.a");
    let b = child_path(&rig, "demo.server.b");
    let goal = node_path(rig.root.path(), "demo.server");
    let store = node_path(rig.root.path(), "demo.server.store");
    let expected: BTreeSet<PathBuf> = [a.clone(), b.clone(), goal.clone(), store.clone()].into();
    assert_eq!(
        changed_paths(&before, &after),
        expected,
        "only the proposal's files changed"
    );

    let node_a = node_of(&a);
    assert_eq!(node_a.title, "Memory reads");
    assert_eq!(node_a.parent_id.as_deref(), Some("demo.server"));
    assert_eq!(
        node_a.approach.as_ref().map(|x| x.summary.as_str()),
        Some("Do it in one pass.")
    );
    assert_eq!(node_a.updated, date(2026, 12, 22));
    assert_eq!(
        String::from_utf8(body_of(&a)).unwrap(),
        "# Memory reads\n\nServe reads from memory.\n"
    );
    let node_b = node_of(&b);
    assert_eq!(node_b.after, vec!["demo.server.a".to_string()]);
    assert_eq!(node_b.updated, date(2026, 12, 22));

    let node_store = node_of(&store);
    assert_eq!(node_store.status, Status::Abandoned);
    assert_eq!(node_store.superseded_by.as_deref(), Some("demo.server.b"));
    assert_eq!(node_store.title, "Store (replaced)");
    assert_eq!(node_store.updated, date(2026, 12, 22));

    let node_goal = node_of(&goal);
    assert_eq!(node_goal.resolution.len(), 1);
    assert_eq!(node_goal.resolution[0].with, "demo.server.a");
    assert_eq!(node_goal.updated, date(2026, 12, 22));

    assert!(view.tree().node("demo.server.a").is_some());
    assert!(view.tree().node("demo.server.b").is_some());
}

#[test]
fn apply_stamps_updated_with_the_clock_at_apply_time_not_the_runs_start() {
    let rig = rig();
    let record = stored(&rig);
    run_apply(&rig, &record).expect("applies");
    // The run started on 2026-12-20 (Chicago); the clock says 2026-12-22.
    for path in [
        child_path(&rig, "demo.server.a"),
        node_path(rig.root.path(), "demo.server.store"),
    ] {
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("updated: 2026-12-22"),
            "{}: {text}",
            path.display()
        );
        assert!(!text.contains("2026-12-20"), "{}", path.display());
    }
}

#[test]
fn apply_records_a_framer_history_line_per_written_node_and_one_per_pick() {
    let rig = rig();
    let record = stored(&rig);
    run_apply(&rig, &record).expect("applies");
    let by = "framer (applied by tester)";

    for id in ["demo.server.a", "demo.server.b", "demo.server.store"] {
        let lines = framer_history(&rig, id);
        assert_eq!(lines.len(), 1, "{id}: {lines:?}");
        assert_eq!(lines[0].by, by);
        assert_eq!(lines[0].node_id, id);
        assert!(!lines[0].change.starts_with("auto-decided:"));
    }

    // The goal was edited and is also where the pick was made.
    let goal = framer_history(&rig, "demo.server");
    assert_eq!(goal.len(), 2, "{goal:?}");
    assert!(goal.iter().all(|e| e.by == by));
    assert_eq!(
        goal.iter()
            .filter(|e| e.change.starts_with("auto-decided:"))
            .count(),
        1,
        "{goal:?}"
    );
}

#[test]
fn apply_marks_the_run_applied_with_a_finish_time_and_returns_the_fresh_view() {
    let rig = rig();
    let record = stored(&rig);
    assert_eq!(record.state, FrameRunState::Proposed);
    assert_eq!(record.finished_at, None);

    let view = run_apply(&rig, &record).expect("applies");

    let loaded = reload(&rig);
    assert_eq!(loaded.state, FrameRunState::Applied);
    assert_eq!(loaded.finished_at, Some(now()));
    assert!(
        loaded.proposal.is_some(),
        "the proposal stays on the record"
    );
    assert!(view.tree().node("demo.server.a").is_some());
    assert_eq!(
        view.tree().node("demo.server.store").unwrap().node.status,
        Status::Abandoned
    );
}

#[test]
fn applying_leaves_the_bodies_of_edited_files_byte_identical_and_keeps_unknown_keys_and_comments() {
    let rig = rig_with(|root| {
        let path = node_path(root, "demo.server.store");
        let text = fs::read_to_string(&path).unwrap();
        let tweaked = text.replacen(
            "updated: 2026-12-05\n---\n# Store",
            "updated: 2026-12-05\nx_custom: keep me # why\n# a standalone comment\n---\n# Store\n\nBody text.\n---\nA rule above is not a fence.\n",
            1,
        );
        assert_ne!(text, tweaked);
        fs::write(&path, tweaked).unwrap();
    });
    let store = node_path(rig.root.path(), "demo.server.store");
    let goal = node_path(rig.root.path(), "demo.server");
    let store_body = body_of(&store);
    let goal_body = body_of(&goal);
    assert!(String::from_utf8_lossy(&store_body).contains("A rule above"));

    let record = stored(&rig);
    run_apply(&rig, &record).expect("applies");

    assert_eq!(body_of(&store), store_body, "store body is byte-identical");
    assert_eq!(body_of(&goal), goal_body, "goal body is byte-identical");
    let text = fs::read_to_string(&store).unwrap();
    assert!(text.contains("x_custom: keep me # why"), "{text}");
    assert!(text.contains("# a standalone comment"), "{text}");
    assert_eq!(node_of(&store).status, Status::Abandoned);
}

// ---------------------------------------------------------------------------
// L9c-3. apply refuses a proposal that is out of date
// ---------------------------------------------------------------------------

#[test]
fn a_fresh_unchanged_subtree_is_not_stale() {
    let rig = rig();
    let record = stored(&rig);
    let view = rig.engine.read_view(&rig.sources).unwrap();
    assert!(proposal::check_stale(&view, &record).is_ok());
}

#[test]
fn a_hand_edit_to_a_subtree_file_makes_apply_refuse_with_proposal_stale_and_write_nothing() {
    let rig = rig();
    let record = stored(&rig);
    hand_edit_title(&node_path(rig.root.path(), "demo.server.store"));
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("apply refuses");

    assert_eq!(err.code(), "proposal_stale");
    assert!(stale_name(&err).contains("demo.server.store"), "{err}");
    assert_nothing_written(&before, rig.root.path());
    assert_eq!(reload(&rig), record, "the record is as it was");
    assert_eq!(reload(&rig).state, FrameRunState::Proposed);
}

#[test]
fn check_stale_names_the_file_that_changed() {
    let rig = rig();
    let record = stored(&rig);
    hand_edit_title(&node_path(rig.root.path(), "demo.server.store"));
    let view = rig.engine.read_view(&rig.sources).unwrap();
    let err = proposal::check_stale(&view, &record).err().expect("stale");
    assert!(stale_name(&err).contains("demo.server.store"), "{err}");
}

#[test]
fn a_hand_edit_to_the_target_itself_makes_apply_stale() {
    let rig = rig();
    let record = stored(&rig);
    let goal = node_path(rig.root.path(), "demo.server");
    let text = fs::read_to_string(&goal).unwrap();
    fs::write(
        &goal,
        text.replacen("title: Server goal", "title: Server goal!", 1),
    )
    .unwrap();
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");
    assert_eq!(err.code(), "proposal_stale");
    assert_nothing_written(&before, rig.root.path());
}

#[test]
fn a_new_node_file_in_the_subtree_makes_apply_stale_and_creates_nothing() {
    let rig = rig();
    let record = stored(&rig);
    fs::write(child_path(&rig, "demo.server.hand"), HAND_CHILD).unwrap();
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");

    assert_eq!(err.code(), "proposal_stale");
    assert!(stale_name(&err).contains("demo.server.hand"), "{err}");
    assert_nothing_written(&before, rig.root.path());
    assert!(!child_path(&rig, "demo.server.a").exists());
    assert_eq!(reload(&rig), record);
}

#[test]
fn a_deleted_subtree_file_makes_apply_stale_and_writes_nothing() {
    let rig = rig();
    let record = stored(&rig);
    fs::remove_file(node_path(rig.root.path(), "demo.server.api")).unwrap();
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");

    assert_eq!(err.code(), "proposal_stale");
    assert!(stale_name(&err).contains("demo.server.api"), "{err}");
    assert_nothing_written(&before, rig.root.path());
    assert_eq!(reload(&rig), record);
}

#[test]
fn a_hand_edit_outside_the_subtree_does_not_make_the_proposal_stale() {
    let rig = rig();
    let record = stored(&rig);
    let client = node_path(rig.root.path(), "demo.client");
    let text = fs::read_to_string(&client).unwrap();
    let edited = text.replacen("title: Client", "title: Client by hand", 1);
    assert_ne!(text, edited);
    fs::write(&client, &edited).unwrap();
    let view = rig.engine.read_view(&rig.sources).unwrap();
    assert!(proposal::check_stale(&view, &record).is_ok());

    run_apply(&rig, &record).expect("applies despite the outside edit");

    assert_eq!(
        fs::read_to_string(&client).unwrap(),
        edited,
        "the outside file keeps its hand edit"
    );
    assert!(child_path(&rig, "demo.server.a").exists());
}

// ---------------------------------------------------------------------------
// L9c-4. A write conflict leaves every file as it was
// ---------------------------------------------------------------------------

#[test]
fn a_conflict_on_the_third_of_three_files_writes_none_of_them_and_names_the_file() {
    let rig = rig();
    let d = two_creates_and_an_edit(&rig);
    let mut record = record_for(&rig, &d);
    let mut p = proposal::build(&d, &record, ProposalParts::default());
    assert_eq!(p.changeset.ops.len(), 3, "the premise: three files");
    match &mut p.changeset.ops[2] {
        FileOp::Edit { read_sha256, .. } => *read_sha256 = "0".repeat(64),
        other => panic!("the premise: the third op is the edit, got {other:?}"),
    }
    proposal::store(rig.engine.runs(), &mut record, &p, None).unwrap();
    let record = reload(&rig);
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("apply refuses");

    assert_eq!(err.code(), "write_conflict");
    let store = node_path(rig.root.path(), "demo.server.store");
    match &err {
        ProposalError::WriteConflict { path } => assert_eq!(path, &store),
        other => panic!("expected WriteConflict, got {other:?}"),
    }
    assert!(err.to_string().contains("demo.server.store.md"), "{err}");
    assert_nothing_written(&before, rig.root.path());
    assert!(!child_path(&rig, "demo.server.a").exists());
    assert!(!child_path(&rig, "demo.server.b").exists());
    assert_eq!(reload(&rig), record, "the record is as it was");
}

#[test]
fn a_third_file_to_create_that_already_exists_writes_none_of_the_three_and_names_the_file() {
    let rig = rig();
    let d = three_creates(&rig);
    let (record, p) = store_proposal(&rig, &d, ProposalParts::default(), None);
    assert_eq!(p.changeset.ops.len(), 3, "the premise: three files");
    // A file that is not a registered node appears at the third child path.
    let planted = child_path(&rig, "demo.server.c");
    fs::write(&planted, "just some notes, no front matter\n").unwrap();
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("apply refuses");

    assert_eq!(err.code(), "write_conflict");
    match &err {
        ProposalError::WriteConflict { path } => assert_eq!(path, &planted),
        other => panic!("expected WriteConflict, got {other:?}"),
    }
    assert!(err.to_string().contains("demo.server.c.md"), "{err}");
    assert_nothing_written(&before, rig.root.path());
    assert!(!child_path(&rig, "demo.server.a").exists());
    assert!(!child_path(&rig, "demo.server.b").exists());
    assert_eq!(
        fs::read_to_string(&planted).unwrap(),
        "just some notes, no front matter\n"
    );
}

#[test]
fn a_write_conflict_records_no_history() {
    let rig = rig();
    let d = two_creates_and_an_edit(&rig);
    let mut record = record_for(&rig, &d);
    let mut p = proposal::build(&d, &record, ProposalParts::default());
    if let FileOp::Edit { read_sha256, .. } = &mut p.changeset.ops[2] {
        *read_sha256 = "f".repeat(64);
    }
    proposal::store(rig.engine.runs(), &mut record, &p, None).unwrap();
    let record = reload(&rig);
    let _ = run_apply(&rig, &record).err().expect("refuses");
    for id in ["demo.server.a", "demo.server.b", "demo.server.store"] {
        assert!(framer_history(&rig, id).is_empty(), "{id}");
    }
}

// ---------------------------------------------------------------------------
// L9c-5. Which runs can be applied
// ---------------------------------------------------------------------------

#[test]
fn a_run_that_needs_the_operator_can_still_be_applied() {
    let rig = rig();
    let d = staged_draft(&rig);
    let (record, _) = store_proposal(
        &rig,
        &d,
        ProposalParts {
            questions: vec![question()],
            ..parts()
        },
        None,
    );
    assert_eq!(record.state, FrameRunState::NeedsOperator);
    run_apply(&rig, &record).expect("a needs_operator proposal applies");
    assert_eq!(reload(&rig).state, FrameRunState::Applied);
    assert!(child_path(&rig, "demo.server.a").exists());
}

#[test]
fn applying_a_running_record_is_not_applicable_and_writes_nothing() {
    let rig = rig();
    let mut record = stored(&rig);
    record.state = FrameRunState::Running;
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");

    assert_eq!(err.code(), "invalid_args");
    assert!(matches!(err, ProposalError::NotApplicable));
    assert_nothing_written(&before, rig.root.path());
}

#[test]
fn applying_a_failed_record_is_not_applicable_and_writes_nothing() {
    let rig = rig();
    let d = staged_draft(&rig);
    let (record, _) = store_proposal(&rig, &d, parts(), Some(FrameRunState::Failed));
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");

    assert_eq!(err.code(), "invalid_args");
    assert_nothing_written(&before, rig.root.path());
    assert_eq!(reload(&rig).state, FrameRunState::Failed);
}

#[test]
fn applying_a_record_without_a_proposal_is_not_applicable_and_writes_nothing() {
    let rig = rig();
    let mut record = RunRecord::new("run-1", "demo.server", "demo.server", started(), "tester");
    record.state = FrameRunState::Proposed;
    assert!(record.proposal.is_none());
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = run_apply(&rig, &record).err().expect("refuses");

    assert_eq!(err.code(), "invalid_args");
    assert_nothing_written(&before, rig.root.path());
}

#[test]
fn applying_the_same_run_twice_is_not_applicable_the_second_time_and_writes_nothing() {
    let rig = rig();
    let record = stored(&rig);
    run_apply(&rig, &record).expect("the first apply works");
    let applied = reload(&rig);
    assert_eq!(applied.state, FrameRunState::Applied);
    settle(&rig);
    let before = snapshot(rig.root.path());
    let history_before = framer_history(&rig, "demo.server.a").len();

    let err = run_apply(&rig, &applied).err().expect("refuses");

    assert_eq!(err.code(), "invalid_args");
    assert_nothing_written(&before, rig.root.path());
    assert_eq!(framer_history(&rig, "demo.server.a").len(), history_before);
}

// ---------------------------------------------------------------------------
// L9c-6. apply_node: one node at a time
// ---------------------------------------------------------------------------

#[test]
fn apply_node_writes_only_a_created_node_at_its_child_path() {
    let rig = rig();
    let d = staged_draft(&rig);
    settle(&rig);
    let before = snapshot(rig.root.path());

    proposal::apply_node(&rig.engine, &rig.sources, &d, "demo.server.a", now())
        .expect("the node is written");

    let after = snapshot(rig.root.path());
    let a = child_path(&rig, "demo.server.a");
    assert_eq!(
        changed_paths(&before, &after),
        BTreeSet::from([a.clone()]),
        "only the named node's file"
    );
    let written = node_of(&a);
    assert_eq!(written.title, "Memory reads");
    assert_eq!(written.updated, date(2026, 12, 22));
    assert_eq!(
        String::from_utf8(body_of(&a)).unwrap(),
        "# Memory reads\n\nServe reads from memory.\n"
    );
    assert!(!child_path(&rig, "demo.server.b").exists());
}

#[test]
fn apply_node_writes_an_edited_nodes_folded_edit_and_nothing_else() {
    let rig = rig();
    let d = staged_draft(&rig);
    settle(&rig);
    let before = snapshot(rig.root.path());

    proposal::apply_node(&rig.engine, &rig.sources, &d, "demo.server.store", now())
        .expect("the node is written");

    let after = snapshot(rig.root.path());
    let store = node_path(rig.root.path(), "demo.server.store");
    assert_eq!(
        changed_paths(&before, &after),
        BTreeSet::from([store.clone()])
    );
    let written = node_of(&store);
    assert_eq!(written.status, Status::Abandoned);
    assert_eq!(written.superseded_by.as_deref(), Some("demo.server.b"));
    assert_eq!(written.title, "Store (replaced)");
    assert_eq!(written.updated, date(2026, 12, 22));
}

#[test]
fn apply_node_records_history_by_the_framer_for_that_node_only() {
    let rig = rig();
    let d = staged_draft(&rig);
    proposal::apply_node(&rig.engine, &rig.sources, &d, "demo.server.a", now()).unwrap();

    let lines = framer_history(&rig, "demo.server.a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].by, "framer");
    assert_eq!(lines[0].node_id, "demo.server.a");
    for other in ["demo.server.b", "demo.server.store", "demo.server"] {
        assert!(framer_history(&rig, other).is_empty(), "{other}");
    }
}

#[test]
fn apply_node_on_a_node_with_no_ops_writes_nothing_and_succeeds() {
    let rig = rig();
    let d = staged_draft(&rig);
    settle(&rig);
    let before = snapshot(rig.root.path());

    proposal::apply_node(&rig.engine, &rig.sources, &d, "demo.server.api", now())
        .expect("nothing to do is fine");

    assert_nothing_written(&before, rig.root.path());
    assert!(framer_history(&rig, "demo.server.api").is_empty());
}

#[test]
fn apply_node_on_a_file_that_changed_since_the_draft_refuses_and_writes_nothing() {
    let rig = rig();
    let d = staged_draft(&rig);
    let store = node_path(rig.root.path(), "demo.server.store");
    hand_edit_title(&store);
    settle(&rig);
    let before = snapshot(rig.root.path());

    let err = proposal::apply_node(&rig.engine, &rig.sources, &d, "demo.server.store", now())
        .err()
        .expect("refuses");

    assert_eq!(err.code(), "write_conflict");
    assert_nothing_written(&before, rig.root.path());
}

// ---------------------------------------------------------------------------
// Error codes
// ---------------------------------------------------------------------------

#[test]
fn each_proposal_error_has_its_wire_code_and_a_message_naming_what_went_wrong() {
    let stale = ProposalError::Stale {
        path_or_id: "demo.server.store".into(),
    };
    assert_eq!(stale.code(), "proposal_stale");
    assert!(stale.to_string().contains("demo.server.store"));

    assert_eq!(ProposalError::NotApplicable.code(), "invalid_args");
    assert!(!ProposalError::NotApplicable.to_string().is_empty());

    let conflict = ProposalError::WriteConflict {
        path: PathBuf::from("/tmp/x/demo.server.store.md"),
    };
    assert_eq!(conflict.code(), "write_conflict");
    assert!(conflict.to_string().contains("demo.server.store.md"));

    let engine = ProposalError::Engine("disk on fire".into());
    assert_eq!(engine.code(), "internal");
    assert!(engine.to_string().contains("disk on fire"));

    let boxed: Box<dyn std::error::Error> = Box::new(ProposalError::NotApplicable);
    assert!(!boxed.to_string().is_empty());
}

#[test]
fn the_proposal_summary_json_uses_plain_field_names() {
    let rig = rig();
    let d = staged_draft(&rig);
    let p = proposal::build(&d, &record_for(&rig, &d), parts());
    let v = serde_json::to_value(&p).unwrap();
    assert_eq!(v["proposal_id"], json!("run-1"));
    for key in [
        "tree",
        "conflicts",
        "questions",
        "picks",
        "replaced",
        "cost_usd",
    ] {
        assert!(v["summary"].get(key).is_some(), "summary.{key}");
    }
    assert!(v["changeset"]["ops"].is_array());
}
