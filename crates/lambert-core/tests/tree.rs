//! The tree-layer rules, stated as tests over a synthetic repository tree.
//!
//! Every test works on a copy of `tests/fixtures/tree/` inside a temp dir; the
//! fixture itself is never modified. A test that needs more nodes writes them
//! into its own copy.
//!
//! Fixture facts the tests lean on: the framed root `demo` (goal `demo.server`
//! with tasks `demo.server.api` and `demo.server.store`, tasks `demo.client`
//! and `demo.docs`), the unframed root `quiet`, the root `other-name` whose
//! file is `renamed.md`, two files claiming the id `dup`, the orphan
//! `demo.orphan` (parent `demo.missing`), `demo.badafter` (after a non-sibling)
//! and the cycle `demo.cyc-a` / `demo.cyc-b`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use lambert_core::scan::{NodeFile, Repository, Snapshot};
use lambert_core::schema::FramerMode;
use lambert_core::tree::{Lookup, Problem, Tree};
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
fn fixture() -> (TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture_tree(), dir.path());
    let repo = Repository::new(dir.path().to_path_buf());
    (dir, repo)
}

/// A node file to write into a temp copy of the fixture.
#[derive(Clone)]
struct Spec {
    id: String,
    grain: &'static str,
    status: &'static str,
    parent: Option<String>,
    after: Vec<String>,
    mode: Option<&'static str>,
    created: &'static str,
}

impl Spec {
    fn new(id: &str, grain: &'static str, parent: Option<&str>) -> Spec {
        Spec {
            id: id.to_string(),
            grain,
            status: "ready",
            parent: parent.map(str::to_string),
            after: Vec::new(),
            mode: None,
            created: "2026-12-03",
        }
    }

    fn goal(id: &str, parent: Option<&str>) -> Spec {
        Spec::new(id, "goal", parent)
    }

    fn task(id: &str, parent: &str) -> Spec {
        Spec::new(id, "task", Some(parent))
    }

    fn status(mut self, status: &'static str) -> Spec {
        self.status = status;
        self
    }

    fn after(mut self, after: &[&str]) -> Spec {
        self.after = after.iter().map(|a| a.to_string()).collect();
        self
    }

    fn mode(mut self, mode: &'static str) -> Spec {
        self.mode = Some(mode);
        self
    }

    fn created(mut self, created: &'static str) -> Spec {
        self.created = created;
        self
    }

    fn text(&self) -> String {
        let mut t = String::from("---\n");
        t.push_str(&format!("node_id: {}\n", self.id));
        t.push_str(&format!("title: Probe {}\n", self.id));
        t.push_str(&format!("grain: {}\n", self.grain));
        t.push_str(&format!("status: {}\n", self.status));
        match &self.parent {
            Some(p) => t.push_str(&format!("parent_id: {p}\n")),
            None => t.push_str("parent_id: null\n"),
        }
        if !self.after.is_empty() {
            t.push_str(&format!("after: [{}]\n", self.after.join(", ")));
        }
        if let Some(mode) = self.mode {
            t.push_str(&format!("framer_mode: {mode}\n"));
        }
        if self.grain == "task" {
            t.push_str(
                "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
                 touches: [src/probe.rs]\n  interfaces:\n    changes: []\n    uses: []\n  \
                 constraints_read: [demo]\n  committed_at: 2026-12-05\n\
                 done_when: The probe is done.\n",
            );
        }
        t.push_str(&format!(
            "created: {}\nupdated: 2026-12-05\n---\n# {}\n",
            self.created, self.id
        ));
        t
    }
}

/// Write `spec` as `<stem>.md` in the node folder of root `folder_root`.
fn write_child_as(dir: &TempDir, folder_root: &str, stem: &str, spec: &Spec) {
    let folder = dir.path().join(".claude/lambert/nodes").join(folder_root);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(format!("{stem}.md")), spec.text()).unwrap();
}

/// Write `spec` as `<id>.md` in the node folder of root `folder_root`.
fn write_child(dir: &TempDir, folder_root: &str, spec: &Spec) {
    write_child_as(dir, folder_root, &spec.id, spec);
}

/// Write `spec` as `docs/prds/<stem>.md`.
fn write_prd(dir: &TempDir, stem: &str, spec: &Spec) {
    let folder = dir.path().join("docs/prds");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(format!("{stem}.md")), spec.text()).unwrap();
}

fn ids<'a>(nodes: &[&'a NodeFile]) -> Vec<&'a str> {
    nodes.iter().map(|n| n.node.node_id.as_str()).collect()
}

fn sorted(mut v: Vec<&str>) -> Vec<&str> {
    v.sort_unstable();
    v
}

fn rel(dir: &TempDir, path: &Path) -> String {
    path.strip_prefix(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn scan(repo: &Repository) -> Snapshot {
    repo.scan()
}

// ---------------------------------------------------------------------------
// Problems sit on the nodes built for them, and nowhere else
// ---------------------------------------------------------------------------

#[test]
fn problems_appear_on_exactly_the_fixture_nodes_built_for_them_and_on_no_other_node() {
    let (dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    let mut got: Vec<(String, &str)> = tree
        .all_problems()
        .iter()
        .map(|(path, problem)| (rel(&dir, path), problem.as_str()))
        .collect();
    got.sort();

    let mut expected: Vec<(String, &str)> = vec![
        ("docs/prds/renamed.md".into(), "node_id_mismatch"),
        (".claude/prds/dup-a.md".into(), "duplicate_node_id"),
        (".claude/prds/dup-b.md".into(), "duplicate_node_id"),
        (".claude/lambert/nodes/demo/demo.orphan.md".into(), "orphan"),
        (
            ".claude/lambert/nodes/demo/demo.badafter.md".into(),
            "after_not_sibling",
        ),
        (
            ".claude/lambert/nodes/demo/demo.cyc-a.md".into(),
            "after_cycle",
        ),
        (
            ".claude/lambert/nodes/demo/demo.cyc-b.md".into(),
            "after_cycle",
        ),
    ];
    expected.sort();

    assert_eq!(got, expected);
}

#[test]
fn problem_codes_are_stable_snake_case_strings_in_text_and_in_json() {
    let table = [
        (Problem::NodeIdMismatch, "node_id_mismatch"),
        (Problem::DuplicateNodeId, "duplicate_node_id"),
        (Problem::Orphan, "orphan"),
        (Problem::AfterNotSibling, "after_not_sibling"),
        (Problem::AfterCycle, "after_cycle"),
        (Problem::TaskHasChildren, "task_has_children"),
    ];
    for (problem, code) in table {
        assert_eq!(problem.as_str(), code);
        assert_eq!(
            serde_json::to_value(problem).unwrap(),
            serde_json::Value::String(code.to_string())
        );
    }
}

#[test]
fn each_problem_node_reports_its_own_problem_by_id_and_a_sound_node_reports_none() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(tree.problems("demo.orphan"), vec![Problem::Orphan]);
    assert_eq!(
        tree.problems("demo.badafter"),
        vec![Problem::AfterNotSibling]
    );
    assert_eq!(tree.problems("demo.cyc-a"), vec![Problem::AfterCycle]);
    assert_eq!(tree.problems("demo.cyc-b"), vec![Problem::AfterCycle]);
    assert_eq!(tree.problems("other-name"), vec![Problem::NodeIdMismatch]);

    for sound in [
        "demo",
        "quiet",
        "demo.server",
        "demo.server.api",
        "demo.server.store",
        "demo.client",
        "demo.docs",
    ] {
        assert!(
            tree.problems(sound).is_empty(),
            "{sound} should have no problems"
        );
    }
    assert!(tree.problems("no-such-node").is_empty());
}

#[test]
fn a_duplicated_id_reports_the_duplicate_problem_once_for_every_claimant() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    let duplicates = tree
        .all_problems()
        .into_iter()
        .filter(|(_, p)| *p == Problem::DuplicateNodeId)
        .count();
    assert_eq!(duplicates, 2, "one per claimant file");
}

#[test]
fn every_node_stays_listed_whatever_its_problems() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    for id in [
        "other-name",
        "dup",
        "demo.orphan",
        "demo.badafter",
        "demo.cyc-a",
        "demo.cyc-b",
    ] {
        assert!(tree.node(id).is_some(), "{id} must still be found");
    }
}

#[test]
fn a_task_with_a_child_is_flagged_and_its_child_is_not() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::task("demo.client.sub", "demo.client"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(tree.problems("demo.client"), vec![Problem::TaskHasChildren]);
    assert!(tree.problems("demo.client.sub").is_empty());
    assert!(
        tree.node("demo.client.sub").is_some(),
        "the child stays listed"
    );
}

#[test]
fn a_goal_with_children_is_not_flagged_for_having_them() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert!(tree.problems("demo").is_empty());
    assert!(tree.problems("demo.server").is_empty());
}

#[test]
fn a_child_file_whose_name_differs_from_its_id_is_a_node_id_mismatch() {
    let (dir, repo) = fixture();
    write_child_as(
        &dir,
        "demo",
        "demo.wrong-stem",
        &Spec::task("demo.right-id", "demo"),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        tree.problems("demo.right-id"),
        vec![Problem::NodeIdMismatch]
    );
    assert!(tree.node("demo.right-id").is_some());
}

#[test]
fn a_child_in_a_root_folder_whose_id_does_not_start_with_that_root_is_a_node_id_mismatch() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::task("elsewhere.thing", "demo"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        tree.problems("elsewhere.thing"),
        vec![Problem::NodeIdMismatch]
    );
}

#[test]
fn a_root_node_filed_in_a_child_folder_is_a_node_id_mismatch() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::goal("stray", None));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(tree.problems("stray"), vec![Problem::NodeIdMismatch]);
}

#[test]
fn a_child_whose_parent_is_in_another_tree_is_a_node_id_mismatch() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::task("demo.cross", "quiet"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(tree.problems("demo.cross"), vec![Problem::NodeIdMismatch]);
}

#[test]
fn a_node_with_a_parent_filed_in_a_prd_folder_is_a_node_id_mismatch() {
    let (dir, repo) = fixture();
    write_prd(&dir, "demo.rogue", &Spec::task("demo.rogue", "demo"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert!(
        tree.problems("demo.rogue")
            .contains(&Problem::NodeIdMismatch),
        "got {:?}",
        tree.problems("demo.rogue")
    );
}

#[test]
fn an_after_that_names_no_node_at_all_is_not_a_sibling() {
    let (dir, repo) = fixture();
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.ghostly", "demo").after(&["demo.never-written"]),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        tree.problems("demo.ghostly"),
        vec![Problem::AfterNotSibling]
    );
}

// ---------------------------------------------------------------------------
// find: found, duplicate, or not found with the closest id
// ---------------------------------------------------------------------------

#[test]
fn finding_an_existing_id_returns_that_node() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    match tree.find("demo.client") {
        Lookup::Found(n) => assert_eq!(n.node.node_id, "demo.client"),
        _ => panic!("demo.client should be found"),
    }
}

#[test]
fn finding_an_id_claimed_by_two_files_lists_both_paths() {
    let (dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    match tree.find("dup") {
        Lookup::Duplicate(mut paths) => {
            paths.sort();
            assert_eq!(
                paths,
                vec![
                    dir.path().join(".claude/prds/dup-a.md"),
                    dir.path().join(".claude/prds/dup-b.md"),
                ]
            );
        }
        _ => panic!("dup should be a duplicate"),
    }
}

#[test]
fn finding_a_near_miss_names_the_closest_id() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    match tree.find("dmeo") {
        Lookup::NotFound { closest } => assert_eq!(closest.as_deref(), Some("demo")),
        _ => panic!("dmeo is not a node"),
    }
}

#[test]
fn a_miss_two_edits_away_still_names_the_closest_id_but_three_edits_away_names_none() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    // "demox" -> "demo" is one edit, "dxmox" is two, "dxmoxx" is three.
    match tree.find("dxmox") {
        Lookup::NotFound { closest } => assert_eq!(closest.as_deref(), Some("demo")),
        _ => panic!("dxmox is not a node"),
    }
    match tree.find("dxmoxx") {
        Lookup::NotFound { closest } => assert_eq!(closest, None),
        _ => panic!("dxmoxx is not a node"),
    }
}

#[test]
fn a_miss_far_from_every_id_names_no_closest_id() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    match tree.find("completely-unrelated-thing") {
        Lookup::NotFound { closest } => assert_eq!(closest, None),
        _ => panic!("not a node"),
    }
}

#[test]
fn equally_close_ids_are_broken_by_id_order() {
    let (dir, repo) = fixture();
    write_prd(&dir, "aaa3", &Spec::goal("aaa3", None));
    write_prd(&dir, "aaa1", &Spec::goal("aaa1", None));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    match tree.find("aaa2") {
        Lookup::NotFound { closest } => assert_eq!(closest.as_deref(), Some("aaa1")),
        _ => panic!("aaa2 is not a node"),
    }
}

// ---------------------------------------------------------------------------
// Walking the tree: parent, root, ancestors, siblings, descendants, roots
// ---------------------------------------------------------------------------

#[test]
fn a_nodes_parent_is_the_node_its_parent_id_names() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        tree.parent("demo.server.api")
            .map(|n| n.node.node_id.as_str()),
        Some("demo.server")
    );
    assert_eq!(
        tree.parent("demo.server").map(|n| n.node.node_id.as_str()),
        Some("demo")
    );
    assert!(tree.parent("demo").is_none(), "a root has no parent");
    assert!(
        tree.parent("demo.orphan").is_none(),
        "an orphan's parent does not exist"
    );
}

#[test]
fn a_nodes_root_is_the_top_of_its_parent_chain() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    for id in ["demo.server.api", "demo.server", "demo.client", "demo"] {
        assert_eq!(
            tree.root_of(id).map(|n| n.node.node_id.as_str()),
            Some("demo"),
            "root of {id}"
        );
    }
    assert_eq!(
        tree.root_of("quiet").map(|n| n.node.node_id.as_str()),
        Some("quiet")
    );
}

#[test]
fn ancestors_run_nearest_first_and_end_with_the_root() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        ids(&tree.ancestors("demo.server.api")),
        vec!["demo.server", "demo"]
    );
    assert_eq!(ids(&tree.ancestors("demo.client")), vec!["demo"]);
    assert!(tree.ancestors("demo").is_empty());
    assert!(tree.ancestors("no-such-node").is_empty());
}

#[test]
fn siblings_are_the_other_children_of_the_same_parent() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        ids(&tree.siblings("demo.server.api")),
        vec!["demo.server.store"]
    );
    assert_eq!(
        sorted(ids(&tree.siblings("demo.client"))),
        vec![
            "demo.badafter",
            "demo.cyc-a",
            "demo.cyc-b",
            "demo.docs",
            "demo.server"
        ]
    );
}

#[test]
fn descendants_are_every_node_beneath_a_node_at_any_depth() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        sorted(ids(&tree.descendants("demo"))),
        vec![
            "demo.badafter",
            "demo.client",
            "demo.cyc-a",
            "demo.cyc-b",
            "demo.docs",
            "demo.server",
            "demo.server.api",
            "demo.server.store",
        ],
        "the orphan hangs from a missing parent, so it is beneath nothing"
    );
    assert_eq!(
        sorted(ids(&tree.descendants("demo.server"))),
        vec!["demo.server.api", "demo.server.store"]
    );
    assert!(tree.descendants("demo.client").is_empty());
    assert!(tree.descendants("quiet").is_empty());
}

#[test]
fn roots_are_the_nodes_with_no_parent_id() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    let mut roots = ids(&tree.roots());
    roots.sort_unstable();
    roots.dedup();
    assert_eq!(roots, vec!["demo", "dup", "other-name", "quiet"]);
}

// ---------------------------------------------------------------------------
// Children: ordered by after, then created, then id
// ---------------------------------------------------------------------------

#[test]
fn a_node_comes_after_its_predecessors_among_its_siblings() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        ids(&tree.children("demo.server")),
        vec!["demo.server.api", "demo.server.store"]
    );
}

#[test]
fn after_order_wins_over_id_order() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::goal("demo.order", Some("demo")));
    // Id order is a, b, c; the after chain runs c, b, a.
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.order.a", "demo.order").after(&["demo.order.b"]),
    );
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.order.b", "demo.order").after(&["demo.order.c"]),
    );
    write_child(&dir, "demo", &Spec::task("demo.order.c", "demo.order"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(
        ids(&tree.children("demo.order")),
        vec!["demo.order.c", "demo.order.b", "demo.order.a"]
    );
    assert!(tree
        .all_problems()
        .iter()
        .all(|(p, _)| !rel(&dir, p).contains("demo.order")));
}

#[test]
fn siblings_with_no_after_run_by_created_then_by_id() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::goal("demo.when", Some("demo")));
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.when.p", "demo.when").created("2026-12-04"),
    );
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.when.r", "demo.when").created("2026-12-03"),
    );
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.when.q", "demo.when").created("2026-12-03"),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(
        ids(&tree.children("demo.when")),
        vec!["demo.when.q", "demo.when.r", "demo.when.p"]
    );
}

#[test]
fn a_cycle_in_after_does_not_hang_children_and_loses_no_child() {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (_dir, repo) = fixture();
        let snap = scan(&repo);
        let tree = Tree::build(&snap);
        let listed: Vec<String> = tree
            .children("demo")
            .iter()
            .map(|n| n.node.node_id.clone())
            .collect();
        let _ = tx.send(listed);
    });
    let mut listed = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("children() did not return over a cycle in after");
    listed.sort();
    assert_eq!(
        listed,
        vec![
            "demo.badafter",
            "demo.client",
            "demo.cyc-a",
            "demo.cyc-b",
            "demo.docs",
            "demo.server"
        ]
    );
}

// ---------------------------------------------------------------------------
// tasks_beneath and is_framed
// ---------------------------------------------------------------------------

#[test]
fn tasks_beneath_a_root_are_its_tasks_at_any_depth_and_not_its_goals() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert_eq!(
        sorted(ids(&tree.tasks_beneath("demo"))),
        vec![
            "demo.badafter",
            "demo.client",
            "demo.cyc-a",
            "demo.cyc-b",
            "demo.docs",
            "demo.server.api",
            "demo.server.store",
        ]
    );
    assert_eq!(
        sorted(ids(&tree.tasks_beneath("demo.server"))),
        vec!["demo.server.api", "demo.server.store"]
    );
    assert!(tree.tasks_beneath("demo.client").is_empty());
    assert!(tree.tasks_beneath("quiet").is_empty());
}

#[test]
fn tasks_beneath_leaves_out_abandoned_tasks_but_keeps_done_ones() {
    let (dir, repo) = fixture();
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.server.old", "demo.server").status("abandoned"),
    );
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.server.shipped", "demo.server").status("done"),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    let beneath = sorted(ids(&tree.tasks_beneath("demo")));
    assert!(!beneath.contains(&"demo.server.old"));
    assert!(beneath.contains(&"demo.server.shipped"));
    let under_server = sorted(ids(&tree.tasks_beneath("demo.server")));
    assert_eq!(
        under_server,
        vec![
            "demo.server.api",
            "demo.server.shipped",
            "demo.server.store"
        ]
    );
}

#[test]
fn a_goal_is_framed_when_it_has_at_least_one_child() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert!(tree.is_framed("demo"));
    assert!(tree.is_framed("demo.server"));
    assert!(!tree.is_framed("quiet"));
}

#[test]
fn a_task_is_never_framed() {
    let (dir, repo) = fixture();
    write_child(&dir, "demo", &Spec::task("demo.client.sub", "demo.client"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    assert!(!tree.is_framed("demo.server.api"));
    assert!(
        !tree.is_framed("demo.client"),
        "a task is not framed even when something hangs from it"
    );
}

// ---------------------------------------------------------------------------
// effective_framer_mode: the nearest declaration wins
// ---------------------------------------------------------------------------

#[test]
fn a_tree_that_declares_no_framer_mode_stops_and_asks() {
    let (_dir, repo) = fixture();
    let snap = scan(&repo);
    let tree = Tree::build(&snap);
    for id in ["demo", "quiet", "demo.server", "demo.client"] {
        assert_eq!(
            tree.effective_framer_mode(id),
            FramerMode::StopAndAsk,
            "{id}"
        );
    }
}

#[test]
fn a_node_without_a_declaration_inherits_the_nearest_ancestors_mode() {
    let (dir, repo) = fixture();
    write_prd(
        &dir,
        "modes",
        &Spec::goal("modes", None).mode("pick_and_record"),
    );
    write_child(&dir, "modes", &Spec::goal("modes.inherit", Some("modes")));
    write_child(
        &dir,
        "modes",
        &Spec::task("modes.inherit.leaf", "modes.inherit"),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(
        tree.effective_framer_mode("modes"),
        FramerMode::PickAndRecord
    );
    assert_eq!(
        tree.effective_framer_mode("modes.inherit"),
        FramerMode::PickAndRecord
    );
    assert_eq!(
        tree.effective_framer_mode("modes.inherit.leaf"),
        FramerMode::PickAndRecord
    );
}

#[test]
fn a_child_declaring_the_other_mode_keeps_its_own_and_hands_it_to_its_descendants() {
    let (dir, repo) = fixture();
    write_prd(
        &dir,
        "modes",
        &Spec::goal("modes", None).mode("pick_and_record"),
    );
    write_child(
        &dir,
        "modes",
        &Spec::goal("modes.careful", Some("modes")).mode("stop_and_ask"),
    );
    write_child(
        &dir,
        "modes",
        &Spec::goal("modes.careful.deep", Some("modes.careful")),
    );
    write_child(
        &dir,
        "modes",
        &Spec::task("modes.careful.deep.leaf", "modes.careful.deep"),
    );
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(
        tree.effective_framer_mode("modes"),
        FramerMode::PickAndRecord,
        "a child's declaration does not change its parent"
    );
    assert_eq!(
        tree.effective_framer_mode("modes.careful"),
        FramerMode::StopAndAsk
    );
    assert_eq!(
        tree.effective_framer_mode("modes.careful.deep"),
        FramerMode::StopAndAsk
    );
    assert_eq!(
        tree.effective_framer_mode("modes.careful.deep.leaf"),
        FramerMode::StopAndAsk
    );
}

#[test]
fn a_goal_declaring_a_mode_does_not_change_a_sibling_that_declares_nothing() {
    let (dir, repo) = fixture();
    write_prd(&dir, "calm", &Spec::goal("calm", None).mode("stop_and_ask"));
    write_child(
        &dir,
        "calm",
        &Spec::goal("calm.fast", Some("calm")).mode("pick_and_record"),
    );
    write_child(&dir, "calm", &Spec::task("calm.fast.x", "calm.fast"));
    write_child(&dir, "calm", &Spec::task("calm.plain", "calm"));
    let snap = scan(&repo);
    let tree = Tree::build(&snap);

    assert_eq!(
        tree.effective_framer_mode("calm.fast"),
        FramerMode::PickAndRecord
    );
    assert_eq!(
        tree.effective_framer_mode("calm.fast.x"),
        FramerMode::PickAndRecord
    );
    assert_eq!(
        tree.effective_framer_mode("calm.plain"),
        FramerMode::StopAndAsk
    );
    assert_eq!(tree.effective_framer_mode("calm"), FramerMode::StopAndAsk);
}

// ---------------------------------------------------------------------------
// What `after` may name, and loops that run through goals
// ---------------------------------------------------------------------------

type Found = Vec<(&'static str, Vec<Problem>)>;

/// The fixture plus the given nodes under `demo`, indexed on another thread so
/// a loop that never ends fails the test. Returns each asked id's problems.
fn problems_with(specs: Vec<Spec>, ids: &'static [&'static str]) -> Found {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (dir, repo) = fixture();
        for spec in &specs {
            write_child(&dir, "demo", spec);
        }
        let tree = Tree::build(&scan(&repo));
        let found: Found = ids.iter().map(|&id| (id, tree.problems(id))).collect();
        let _ = tx.send(found);
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("problems() did not return over a loop of waits")
}

fn goal_under_demo(id: &str) -> Spec {
    Spec::goal(id, Some("demo"))
}

#[test]
fn after_may_name_a_sibling_of_either_grain_or_a_task_elsewhere_under_the_same_root() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p"),
            Spec::goal("demo.p.deep", Some("demo.p")),
            Spec::task("demo.p.deep.t", "demo.p.deep"),
            goal_under_demo("demo.q"),
            // A sibling goal, a cousin task and a task higher up the tree.
            Spec::goal("demo.q.inner", Some("demo.q")),
            Spec::task("demo.q.sibling", "demo.q").after(&["demo.q.inner"]),
            Spec::task("demo.q.cousin", "demo.q").after(&["demo.p.deep.t"]),
            Spec::task("demo.q.uncle", "demo.q").after(&["demo.client"]),
            // A goal may name a task elsewhere too.
            goal_under_demo("demo.r").after(&["demo.p.deep.t"]),
        ],
        &["demo.q.sibling", "demo.q.cousin", "demo.q.uncle", "demo.r"],
    );

    for (id, problems) in found {
        assert!(problems.is_empty(), "{id}: {problems:?}");
    }
}

#[test]
fn after_naming_itself_an_ancestor_a_descendant_another_root_or_a_non_sibling_goal_is_flagged() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p").after(&["demo.p.t"]),
            Spec::task("demo.p.t", "demo.p"),
            goal_under_demo("demo.q"),
            Spec::task("demo.q.own", "demo.q").after(&["demo.q.own"]),
            Spec::task("demo.q.parent", "demo.q").after(&["demo.q"]),
            Spec::task("demo.q.root", "demo.q").after(&["demo"]),
            Spec::task("demo.q.otherroot", "demo.q").after(&["quiet"]),
            Spec::task("demo.q.unclegoal", "demo.q").after(&["demo.p"]),
            Spec::task("demo.q.ghost", "demo.q").after(&["demo.q.never-written"]),
        ],
        &[
            "demo.p",
            "demo.q.own",
            "demo.q.parent",
            "demo.q.root",
            "demo.q.otherroot",
            "demo.q.unclegoal",
            "demo.q.ghost",
        ],
    );

    for (id, problems) in found {
        assert!(
            problems.contains(&Problem::AfterNotSibling),
            "{id}: {problems:?}"
        );
    }
}

#[test]
fn a_task_of_another_root_is_not_a_target_after_may_name() {
    let (dir, repo) = fixture();
    write_child(&dir, "quiet", &Spec::task("quiet.t", "quiet"));
    write_child(
        &dir,
        "demo",
        &Spec::task("demo.reaching", "demo").after(&["quiet.t"]),
    );
    let tree = Tree::build(&scan(&repo));

    assert_eq!(
        tree.problems("demo.reaching"),
        vec![Problem::AfterNotSibling]
    );
}

#[test]
fn a_loop_through_goals_is_reported_on_the_nodes_whose_after_closes_it_and_no_others() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p"),
            Spec::task("demo.p.t", "demo.p").after(&["demo.q.t"]),
            goal_under_demo("demo.q").after(&["demo.p"]),
            Spec::task("demo.q.t", "demo.q"),
        ],
        &["demo.p", "demo.p.t", "demo.q", "demo.q.t"],
    );

    assert_eq!(
        found,
        vec![
            ("demo.p", vec![]),
            ("demo.p.t", vec![Problem::AfterCycle]),
            ("demo.q", vec![Problem::AfterCycle]),
            ("demo.q.t", vec![]),
        ]
    );
}

#[test]
fn a_loop_between_tasks_of_nested_goals_is_reported_on_the_goal_and_task_that_close_it() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p"),
            Spec::goal("demo.p.sub", Some("demo.p")),
            Spec::task("demo.p.sub.t", "demo.p.sub").after(&["demo.q.sub.t"]),
            goal_under_demo("demo.q").after(&["demo.p"]),
            Spec::goal("demo.q.sub", Some("demo.q")),
            Spec::task("demo.q.sub.t", "demo.q.sub"),
        ],
        &[
            "demo.p",
            "demo.p.sub",
            "demo.p.sub.t",
            "demo.q",
            "demo.q.sub",
            "demo.q.sub.t",
        ],
    );

    assert_eq!(
        found,
        vec![
            ("demo.p", vec![]),
            ("demo.p.sub", vec![]),
            ("demo.p.sub.t", vec![Problem::AfterCycle]),
            ("demo.q", vec![Problem::AfterCycle]),
            ("demo.q.sub", vec![]),
            ("demo.q.sub.t", vec![]),
        ]
    );
}

#[test]
fn a_loop_through_three_goals_is_reported_on_every_after_in_it() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p"),
            Spec::task("demo.p.t", "demo.p").after(&["demo.r.t"]),
            goal_under_demo("demo.q").after(&["demo.p"]),
            Spec::task("demo.q.t", "demo.q"),
            goal_under_demo("demo.r").after(&["demo.q"]),
            Spec::task("demo.r.t", "demo.r"),
        ],
        &["demo.p.t", "demo.q", "demo.r"],
    );

    for (id, problems) in found {
        assert_eq!(problems, vec![Problem::AfterCycle], "{id}");
    }
}

#[test]
fn two_tasks_of_different_goals_waiting_on_each_other_are_a_loop() {
    let found = problems_with(
        vec![
            goal_under_demo("demo.p"),
            Spec::task("demo.p.t", "demo.p").after(&["demo.q.t"]),
            goal_under_demo("demo.q"),
            Spec::task("demo.q.t", "demo.q").after(&["demo.p.t"]),
        ],
        &["demo.p.t", "demo.q.t"],
    );

    for (id, problems) in found {
        assert_eq!(problems, vec![Problem::AfterCycle], "{id}");
    }
}

#[test]
fn waits_that_never_lead_back_to_themselves_are_not_reported_as_a_loop() {
    let found = problems_with(
        vec![
            // Two siblings both waiting for a task of the goal that comes
            // before theirs.
            goal_under_demo("demo.p"),
            Spec::task("demo.p.t", "demo.p"),
            goal_under_demo("demo.q").after(&["demo.p"]),
            Spec::task("demo.q.one", "demo.q").after(&["demo.p.t"]),
            Spec::task("demo.q.two", "demo.q").after(&["demo.p.t"]),
            // Tasks of two goals waiting in opposite directions, on different
            // tasks.
            goal_under_demo("demo.r"),
            Spec::task("demo.r.out", "demo.r").after(&["demo.s.base"]),
            Spec::task("demo.r.base", "demo.r"),
            goal_under_demo("demo.s"),
            Spec::task("demo.s.out", "demo.s").after(&["demo.r.base"]),
            Spec::task("demo.s.base", "demo.s"),
        ],
        &[
            "demo.p",
            "demo.p.t",
            "demo.q",
            "demo.q.one",
            "demo.q.two",
            "demo.r",
            "demo.r.out",
            "demo.r.base",
            "demo.s",
            "demo.s.out",
            "demo.s.base",
        ],
    );

    for (id, problems) in found {
        assert!(problems.is_empty(), "{id}: {problems:?}");
    }
}
