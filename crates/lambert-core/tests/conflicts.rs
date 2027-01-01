//! The conflict-graph rules, stated as tests over synthetic goal trees.
//!
//! Every test writes its own tiny repository into a temp dir: a root goal `cx`
//! (the goal whose children are compared) and whatever children the test
//! needs. Node ids follow the usual shape (`cx.a`, `cx.g.t`). A node that is
//! left without explicit `touches` touches only a file named after itself, so
//! two nodes never collide unless a test says they do.
//!
//! Every helper asserts that the scan found no unregistered file, so a typo in
//! a fixture cannot make a test pass (or fail) silently.

use std::fs;

use chrono::NaiveDate;
use lambert_core::conflicts::{
    conflicts, has_unresolved_conflict, unresolved_with, Conflict, ConflictDetail, ConflictReport,
    ConflictSource,
};
use lambert_core::scan::Repository;
use lambert_core::schema::{ConflictKind, ResolutionKind, Stamp};
use lambert_core::tree::Tree;
use serde_json::json;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

/// One resolution entry to write on a node.
#[derive(Clone)]
struct Res {
    with: String,
    kind: &'static str,
    conflict: &'static str,
    detail: String,
    first: Option<String>,
    node: Option<String>,
    reason: Option<String>,
}

impl Res {
    fn new(with: &str, kind: &'static str, conflict: &'static str) -> Res {
        Res {
            with: with.to_string(),
            kind,
            conflict,
            detail: "How the pair was settled.".to_string(),
            first: None,
            node: None,
            reason: None,
        }
    }

    fn accept(with: &str, conflict: &'static str) -> Res {
        Res::new(with, "accept", conflict).reason("Accepted as is.")
    }

    fn detail(mut self, detail: &str) -> Res {
        self.detail = detail.to_string();
        self
    }

    fn node(mut self, node: &str) -> Res {
        self.node = Some(node.to_string());
        self
    }

    fn reason(mut self, reason: &str) -> Res {
        self.reason = Some(reason.to_string());
        self
    }

    fn text(&self) -> String {
        let mut t = format!(
            "  - with: {}\n    kind: {}\n    conflict: {}\n    detail: {}\n    at: 2026-12-21\n",
            self.with, self.kind, self.conflict, self.detail
        );
        if let Some(f) = &self.first {
            t.push_str(&format!("    first: {f}\n"));
        }
        if let Some(n) = &self.node {
            t.push_str(&format!("    node: {n}\n"));
        }
        if let Some(r) = &self.reason {
            t.push_str(&format!("    reason: {r}\n"));
        }
        t
    }
}

/// A node file under the root `cx`.
#[derive(Clone)]
struct N {
    id: String,
    grain: &'static str,
    parent: String,
    status: &'static str,
    after: Vec<String>,
    conflicts_with: Vec<String>,
    touches: Option<Vec<String>>,
    creates: Vec<String>,
    changes: Vec<String>,
    uses: Vec<String>,
    approach: bool,
    resolution: Vec<Res>,
    created: &'static str,
}

impl N {
    fn task(id: &str) -> N {
        N::of(id, "task", true)
    }

    /// A goal without an approach of its own (an uncommitted node).
    fn goal(id: &str) -> N {
        N::of(id, "goal", false)
    }

    fn of(id: &str, grain: &'static str, approach: bool) -> N {
        let parent = id.rsplit_once('.').map_or("cx", |(p, _)| p).to_string();
        N {
            id: id.to_string(),
            grain,
            parent,
            status: "ready",
            after: Vec::new(),
            conflicts_with: Vec::new(),
            touches: None,
            creates: Vec::new(),
            changes: Vec::new(),
            uses: Vec::new(),
            approach,
            resolution: Vec::new(),
            created: "2026-12-03",
        }
    }

    fn touches(mut self, touches: &[&str]) -> N {
        self.touches = Some(touches.iter().map(|t| t.to_string()).collect());
        self.approach = true;
        self
    }

    fn creates(mut self, names: &[&str]) -> N {
        self.creates = names.iter().map(|t| t.to_string()).collect();
        self.approach = true;
        self
    }

    fn changes(mut self, names: &[&str]) -> N {
        self.changes = names.iter().map(|t| t.to_string()).collect();
        self.approach = true;
        self
    }

    fn uses(mut self, names: &[&str]) -> N {
        self.uses = names.iter().map(|t| t.to_string()).collect();
        self.approach = true;
        self
    }

    /// Give a goal an approach of its own (touching only its own file unless
    /// `touches` says otherwise).
    fn committed(mut self) -> N {
        self.approach = true;
        self
    }

    fn after(mut self, after: &[&str]) -> N {
        self.after = after.iter().map(|a| a.to_string()).collect();
        self
    }

    fn conflicts_with(mut self, ids: &[&str]) -> N {
        self.conflicts_with = ids.iter().map(|a| a.to_string()).collect();
        self
    }

    fn abandoned(mut self) -> N {
        self.status = "abandoned";
        self
    }

    fn resolved(mut self, r: Res) -> N {
        self.resolution.push(r);
        self
    }

    fn created(mut self, created: &'static str) -> N {
        self.created = created;
        self
    }

    fn text(&self) -> String {
        let mut t = String::from("---\n");
        t.push_str(&format!("node_id: {}\n", self.id));
        t.push_str(&format!("title: Probe {}\n", self.id));
        t.push_str(&format!("grain: {}\n", self.grain));
        t.push_str(&format!("status: {}\n", self.status));
        t.push_str(&format!("parent_id: {}\n", self.parent));
        if !self.after.is_empty() {
            t.push_str(&format!("after: {}\n", flow(&self.after)));
        }
        if !self.conflicts_with.is_empty() {
            t.push_str(&format!("conflicts_with: {}\n", flow(&self.conflicts_with)));
        }
        if !self.resolution.is_empty() {
            t.push_str("resolution:\n");
            for r in &self.resolution {
                t.push_str(&r.text());
            }
        }
        if self.approach {
            let touches = self
                .touches
                .clone()
                .unwrap_or_else(|| vec![format!("src/{}.rs", self.id)]);
            t.push_str(&format!(
                "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
                 touches: {}\n  interfaces:\n    changes: {}\n    uses: {}\n  \
                 constraints_read: [cx]\n  committed_at: 2026-12-05\n",
                flow(&touches),
                flow(&self.changes),
                flow(&self.uses),
            ));
            // Left out when empty, as the tool writes it.
            if !self.creates.is_empty() {
                t = t.replace(
                    "  interfaces:\n",
                    &format!("  interfaces:\n    creates: {}\n", flow(&self.creates)),
                );
            }
        }
        if self.grain == "task" {
            t.push_str("done_when: The probe is done.\n");
        }
        t.push_str(&format!(
            "created: {}\nupdated: 2026-12-05\n---\n# {}\n",
            self.created, self.id
        ));
        t
    }
}

/// A YAML flow list with every item quoted.
fn flow(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// A temp repository holding the root goal `cx` and the given children.
struct World {
    dir: TempDir,
    repo: Repository,
}

impl World {
    fn new(nodes: &[N]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let prds = dir.path().join("docs/prds");
        fs::create_dir_all(&prds).unwrap();
        fs::write(
            prds.join("cx.md"),
            "---\nnode_id: cx\ntitle: Probe root\ngrain: goal\nstatus: ready\nparent_id: null\n\
             created: 2026-12-01\nupdated: 2026-12-02\n---\n# cx\n",
        )
        .unwrap();
        let world = World {
            repo: Repository::new(dir.path().to_path_buf()),
            dir,
        };
        for n in nodes {
            world.write(n);
        }
        world
    }

    /// Write (or overwrite) one child node's file.
    fn write(&self, n: &N) {
        let folder = self.dir.path().join(".claude/lambert/nodes/cx");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("{}.md", n.id)), n.text()).unwrap();
    }

    /// Scan from disk and index; fails the test when any file is not a node.
    fn tree(&self) -> Tree {
        let snap = self.repo.scan();
        assert!(
            snap.unregistered.is_empty(),
            "fixture has unregistered files: {:?}",
            snap.unregistered
        );
        Tree::build(&snap)
    }
}

/// Build a world from `nodes` and report the conflicts of the root goal.
fn report(nodes: &[N]) -> ConflictReport {
    conflicts(&World::new(nodes).tree(), "cx")
}

fn ids(c: &Conflict) -> [&str; 2] {
    [c.between[0].as_str(), c.between[1].as_str()]
}

fn via(c: &Conflict) -> Option<[&str; 2]> {
    c.via.as_ref().map(|v| [v[0].as_str(), v[1].as_str()])
}

fn files(c: &Conflict) -> Vec<&str> {
    match &c.detail {
        ConflictDetail::Files { files } => files.iter().map(String::as_str).collect(),
        other => panic!("expected a file detail, got {other:?}"),
    }
}

fn names(c: &Conflict) -> Vec<&str> {
    match &c.detail {
        ConflictDetail::Names { names } => names.iter().map(String::as_str).collect(),
        other => panic!("expected a names detail, got {other:?}"),
    }
}

fn only(report: &ConflictReport) -> &Conflict {
    assert_eq!(
        report.conflicts.len(),
        1,
        "expected exactly one conflict, got {:#?}",
        report.conflicts
    );
    &report.conflicts[0]
}

fn dec21() -> Stamp {
    Stamp::Date(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap())
}

/// Two tasks sharing `src/x.rs`, plus extras.
fn pair_sharing_x() -> Vec<N> {
    vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]),
    ]
}

fn with_extra(mut nodes: Vec<N>, extra: Vec<N>) -> Vec<N> {
    nodes.extend(extra);
    nodes
}

/// Replace the node with the same id, or add it.
fn replace(nodes: Vec<N>, n: N) -> Vec<N> {
    let mut out: Vec<N> = nodes.into_iter().filter(|o| o.id != n.id).collect();
    out.push(n);
    out
}

// ---------------------------------------------------------------------------
// L3c-1: file conflicts
// ---------------------------------------------------------------------------

#[test]
fn two_siblings_sharing_a_file_one_spelled_with_dot_slash_conflict_once() {
    let r = report(&[
        N::task("cx.a").touches(&["./src/a.rs"]),
        N::task("cx.b").touches(&["src/a.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(c.kind, ConflictKind::File);
    assert_eq!(files(c), vec!["src/a.rs"]);
    assert_eq!(c.source, ConflictSource::Computed);
    assert_eq!(via(c), None);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn touches_are_trimmed_before_they_are_compared() {
    let r = report(&[
        N::task("cx.a").touches(&["  src/a.rs "]),
        N::task("cx.b").touches(&["src/a.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::File);
    assert_eq!(files(c), vec!["src/a.rs"]);
}

#[test]
fn shared_files_are_listed_normalized_sorted_and_without_duplicates() {
    let r = report(&[
        N::task("cx.a").touches(&["./z.rs", "b.rs", "src/m.rs", "b.rs", "only-a.rs"]),
        N::task("cx.b").touches(&["src/m.rs", "./b.rs", "z.rs", "only-b.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(files(c), vec!["b.rs", "src/m.rs", "z.rs"]);
}

#[test]
fn siblings_that_touch_different_files_do_not_conflict() {
    let r = report(&[
        N::task("cx.a").touches(&["src/a.rs"]),
        N::task("cx.b").touches(&["src/b.rs"]),
    ]);

    assert!(r.conflicts.is_empty());
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_file_conflict_disappears_after_a_node_is_edited_on_disk_and_rescanned() {
    let world = World::new(&[
        N::task("cx.a").touches(&["./src/a.rs"]),
        N::task("cx.b").touches(&["src/a.rs"]),
    ]);
    let before = conflicts(&world.tree(), "cx");
    assert_eq!(before.conflicts.len(), 1);

    world.write(&N::task("cx.b").touches(&["src/elsewhere.rs"]));

    let after = conflicts(&world.tree(), "cx");
    assert!(after.conflicts.is_empty(), "stale: {:?}", after.conflicts);
    assert_eq!(after.unresolved, 0);
}

#[test]
fn a_conflict_appears_after_a_node_is_edited_on_disk_to_share_a_file() {
    let world = World::new(&[
        N::task("cx.a").touches(&["src/a.rs"]),
        N::task("cx.b").touches(&["src/b.rs"]),
    ]);
    assert!(conflicts(&world.tree(), "cx").conflicts.is_empty());

    world.write(&N::task("cx.b").touches(&["src/a.rs"]));

    let c = &conflicts(&world.tree(), "cx");
    assert_eq!(only(c).kind, ConflictKind::File);
}

#[test]
fn conflicts_are_computed_per_goal_so_a_collision_inside_a_child_goal_is_not_reported_on_its_parent(
) {
    let nodes = vec![
        N::goal("cx.g"),
        N::task("cx.g.t1").touches(&["src/x.rs"]),
        N::task("cx.g.t2").touches(&["src/x.rs"]),
    ];
    let tree = World::new(&nodes).tree();

    assert!(conflicts(&tree, "cx").conflicts.is_empty());
    let inner = conflicts(&tree, "cx.g");
    let c = only(&inner);
    assert_eq!(ids(c), ["cx.g.t1", "cx.g.t2"]);
    assert_eq!(c.kind, ConflictKind::File);
}

// ---------------------------------------------------------------------------
// L3c-2: interface conflicts
// ---------------------------------------------------------------------------

#[test]
fn a_name_one_sibling_changes_and_the_other_uses_is_an_interface_conflict() {
    let r = report(&[
        N::task("cx.a").changes(&["fetch_all"]),
        N::task("cx.b").uses(&["fetch_all"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(names(c), vec!["fetch_all"]);
    assert_eq!(c.source, ConflictSource::Computed);
    assert_eq!(via(c), None);
    assert!(c.resolution.is_none());
}

#[test]
fn the_interface_conflict_is_found_whichever_sibling_does_the_changing() {
    let r = report(&[
        N::task("cx.a").uses(&["fetch_all"]),
        N::task("cx.b").changes(&["fetch_all"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(names(c), vec!["fetch_all"]);
}

#[test]
fn a_name_both_siblings_change_is_an_interface_conflict() {
    let r = report(&[
        N::task("cx.a").changes(&["Widget"]),
        N::task("cx.b").changes(&["Widget"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(names(c), vec!["Widget"]);
}

#[test]
fn two_siblings_that_only_use_the_same_name_do_not_conflict() {
    let r = report(&[
        N::task("cx.a").uses(&["Widget"]),
        N::task("cx.b").uses(&["Widget"]),
    ]);

    assert!(r.conflicts.is_empty());
    assert_eq!(r.unresolved, 0);
}

#[test]
fn interface_names_cover_both_directions_and_come_back_sorted_without_duplicates() {
    let r = report(&[
        N::task("cx.a")
            .changes(&["Zed", "Foo", "Foo", "a_only"])
            .uses(&["Bar"]),
        N::task("cx.b")
            .changes(&["Bar", "b_only"])
            .uses(&["Foo", "Zed", "Foo"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(names(c), vec!["Bar", "Foo", "Zed"]);
}

#[test]
fn siblings_sharing_a_file_and_a_name_have_one_conflict_of_each_kind_file_first() {
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]).changes(&["Widget"]),
        N::task("cx.b").touches(&["src/x.rs"]).uses(&["Widget"]),
    ]);

    let kinds: Vec<ConflictKind> = r.conflicts.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, vec![ConflictKind::File, ConflictKind::Interface]);
    assert_eq!(r.unresolved, 2);
}

// ---------------------------------------------------------------------------
// L3c-3: conflicts one level down
// ---------------------------------------------------------------------------

#[test]
fn two_goals_whose_children_share_a_file_conflict_with_the_child_pair_as_via() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["./src/x.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    assert_eq!(c.kind, ConflictKind::File);
    assert_eq!(files(c), vec!["src/x.rs"]);
    assert_eq!(via(c), Some(["cx.g1.t", "cx.g2.u"]));
    assert_eq!(c.source, ConflictSource::Computed);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn two_goals_whose_children_change_and_use_the_same_name_conflict_on_the_interface_via_the_pair() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").changes(&["Widget"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").uses(&["Widget"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(names(c), vec!["Widget"]);
    assert_eq!(via(c), Some(["cx.g1.t", "cx.g2.u"]));
}

#[test]
fn via_names_the_child_of_each_goal_in_the_same_order_as_between_not_in_id_order() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.zz").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.aa").touches(&["src/x.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    assert_eq!(via(c), Some(["cx.g1.zz", "cx.g2.aa"]));
}

#[test]
fn a_goal_conflicts_with_a_sibling_task_when_one_of_its_children_collides_with_that_task() {
    let r = report(&[
        N::goal("cx.g"),
        N::task("cx.g.t").touches(&["src/x.rs"]),
        N::task("cx.z").touches(&["src/x.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g", "cx.z"]);
    assert_eq!(c.kind, ConflictKind::File);
    assert_eq!(via(c), Some(["cx.g.t", "cx.z"]));
}

#[test]
fn a_task_sorting_before_the_goal_comes_first_in_between_and_in_via() {
    let r = report(&[
        N::task("cx.a").changes(&["Widget"]),
        N::goal("cx.z"),
        N::task("cx.z.u").uses(&["Widget"]),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.z"]);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(via(c), Some(["cx.a", "cx.z.u"]));
}

#[test]
fn each_colliding_child_pair_is_its_own_conflict_between_the_same_two_goals() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t1").touches(&["src/x.rs"]),
        N::task("cx.g1.t2").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    assert_eq!(r.conflicts.len(), 2);
    let vias: Vec<_> = r.conflicts.iter().map(|c| via(c).unwrap()).collect();
    assert_eq!(vias, vec![["cx.g1.t1", "cx.g2.u"], ["cx.g1.t2", "cx.g2.u"]]);
    for c in &r.conflicts {
        assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    }
    assert_eq!(r.unresolved, 2);
}

#[test]
fn a_file_and_an_interface_collision_between_the_same_child_pair_are_two_conflicts() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t")
            .touches(&["src/x.rs"])
            .changes(&["Widget"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]).uses(&["Widget"]),
    ]);

    let kinds: Vec<ConflictKind> = r.conflicts.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, vec![ConflictKind::File, ConflictKind::Interface]);
    for c in &r.conflicts {
        assert_eq!(via(c), Some(["cx.g1.t", "cx.g2.u"]));
    }
}

#[test]
fn two_goals_that_both_commit_to_the_same_file_conflict_directly_without_a_via() {
    let r = report(&[
        N::goal("cx.g1").touches(&["src/x.rs"]),
        N::task("cx.g1.t"),
        N::goal("cx.g2").touches(&["src/x.rs"]),
        N::task("cx.g2.u"),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    assert_eq!(c.kind, ConflictKind::File);
    assert_eq!(via(c), None);
}

#[test]
fn a_goals_own_collision_and_a_collision_between_its_children_are_reported_separately() {
    let r = report(&[
        N::goal("cx.g1").touches(&["src/x.rs"]),
        N::task("cx.g1.t").touches(&["src/y.rs"]),
        N::goal("cx.g2").touches(&["src/x.rs"]),
        N::task("cx.g2.u").touches(&["src/y.rs"]),
    ]);

    let vias: Vec<_> = r.conflicts.iter().map(via).collect();
    assert_eq!(vias, vec![None, Some(["cx.g1.t", "cx.g2.u"])]);
    assert_eq!(files(&r.conflicts[0]), vec!["src/x.rs"]);
    assert_eq!(files(&r.conflicts[1]), vec!["src/y.rs"]);
}

#[test]
fn abandoned_grandchildren_take_part_in_no_conflict() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").touches(&["src/x.rs"]).abandoned(),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.unresolved, 0);
}

#[test]
fn goals_with_children_that_do_not_collide_do_not_conflict() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t"),
        N::goal("cx.g2"),
        N::task("cx.g2.u"),
    ]);

    assert!(r.conflicts.is_empty());
}

// ---------------------------------------------------------------------------
// L3c-4: semantic conflicts exist only when recorded
// ---------------------------------------------------------------------------

#[test]
fn a_recorded_semantic_conflict_is_reported_with_source_recorded_and_no_via() {
    let r = report(&[N::task("cx.a").conflicts_with(&["cx.b"]), N::task("cx.b")]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert_eq!(c.source, ConflictSource::Recorded);
    assert_eq!(c.detail, ConflictDetail::Recorded { detail: None });
    assert_eq!(via(c), None);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_semantic_conflict_recorded_by_the_other_sibling_is_found_too() {
    let r = report(&[N::task("cx.a"), N::task("cx.b").conflicts_with(&["cx.a"])]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert_eq!(c.source, ConflictSource::Recorded);
}

#[test]
fn a_semantic_conflict_recorded_by_both_siblings_is_reported_once() {
    let r = report(&[
        N::task("cx.a").conflicts_with(&["cx.b"]),
        N::task("cx.b").conflicts_with(&["cx.a"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_computed_overlap_never_creates_a_semantic_conflict() {
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]).changes(&["Widget"]),
        N::task("cx.b").touches(&["src/x.rs"]).changes(&["Widget"]),
    ]);

    assert!(r.conflicts.iter().all(|c| c.kind != ConflictKind::Semantic));
    assert_eq!(r.conflicts.len(), 2);
}

#[test]
fn a_conflicts_with_naming_an_abandoned_sibling_yields_nothing() {
    let r = report(&[
        N::task("cx.a").conflicts_with(&["cx.b"]),
        N::task("cx.b").abandoned(),
    ]);

    assert!(r.conflicts.is_empty());
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_conflicts_with_naming_an_unknown_node_yields_nothing() {
    let r = report(&[
        N::task("cx.a").conflicts_with(&["cx.nope"]),
        N::task("cx.b"),
    ]);

    assert!(r.conflicts.is_empty());
}

#[test]
fn the_recorded_detail_is_the_text_of_a_semantic_resolution_entry_on_either_node() {
    let on_a = report(&[
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::new("cx.b", "merge", "semantic").detail("split the ownership")),
        N::task("cx.b"),
    ]);
    let on_b = report(&[
        N::task("cx.a").conflicts_with(&["cx.b"]),
        N::task("cx.b")
            .resolved(Res::new("cx.a", "merge", "semantic").detail("split the ownership")),
    ]);

    for r in [&on_a, &on_b] {
        let c = only(r);
        assert_eq!(c.kind, ConflictKind::Semantic);
        assert_eq!(
            c.detail,
            ConflictDetail::Recorded {
                detail: Some("split the ownership".to_string())
            }
        );
    }
}

#[test]
fn a_semantic_conflict_sits_beside_a_computed_one_for_the_same_pair_file_first() {
    let r = report(&[
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .conflicts_with(&["cx.b"]),
        N::task("cx.b").touches(&["src/x.rs"]),
    ]);

    let kinds: Vec<(ConflictKind, ConflictSource)> =
        r.conflicts.iter().map(|c| (c.kind, c.source)).collect();
    assert_eq!(
        kinds,
        vec![
            (ConflictKind::File, ConflictSource::Computed),
            (ConflictKind::Semantic, ConflictSource::Recorded),
        ]
    );
}

#[test]
fn goals_that_record_a_semantic_conflict_report_it_between_the_goals_with_no_via() {
    let r = report(&[
        N::goal("cx.g1").conflicts_with(&["cx.g2"]),
        N::task("cx.g1.t"),
        N::goal("cx.g2"),
        N::task("cx.g2.u"),
    ]);

    let c = only(&r);
    assert_eq!(ids(c), ["cx.g1", "cx.g2"]);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert_eq!(via(c), None);
}

// ---------------------------------------------------------------------------
// L3c-5: what resolves a conflict
// ---------------------------------------------------------------------------

#[test]
fn siblings_ordered_by_after_are_resolved_with_a_reorder_naming_the_earlier_node() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.a"]),
    ));

    let c = only(&r);
    let res = c.resolution.as_ref().expect("ordered pair is resolved");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.a"));
    assert_eq!(res.node, None);
    assert_eq!(res.reason, None);
    assert_eq!(res.at, None);
    assert_eq!(r.unresolved, 0);
}

#[test]
fn after_order_resolves_whichever_sibling_comes_first() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.b"]),
    ));

    let res = only(&r).resolution.clone().expect("resolved");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.b"));
}

#[test]
fn after_order_resolves_through_an_intermediate_sibling_forward() {
    // b after c, c after a: a runs before b.
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.c"]),
        N::task("cx.c").after(&["cx.a"]),
    ]);

    let c = r
        .conflicts
        .iter()
        .find(|c| ids(c) == ["cx.a", "cx.b"])
        .expect("a and b still conflict");
    let res = c.resolution.as_ref().expect("transitively ordered");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.a"));
    assert_eq!(r.unresolved, 0);
}

#[test]
fn after_order_resolves_through_an_intermediate_sibling_backward() {
    // a after c, c after b: b runs before a.
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.c"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::task("cx.c").after(&["cx.b"]),
    ]);

    let res = only(&r).resolution.clone().expect("transitively ordered");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.b"));
}

#[test]
fn an_abandoned_intermediate_does_not_order_a_pair() {
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.c"]),
        N::task("cx.c").after(&["cx.a"]).abandoned(),
    ]);

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn siblings_that_are_each_after_the_other_are_not_ordered() {
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.b"]),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.a"]),
    ]);

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn an_accept_entry_resolves_a_file_conflict_and_the_view_copies_the_entry() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.b", "file").reason("The overlap is harmless.")),
    ));

    let c = only(&r);
    let res = c.resolution.as_ref().expect("accepted");
    assert_eq!(res.kind, ResolutionKind::Accept);
    assert_eq!(res.reason.as_deref(), Some("The overlap is harmless."));
    assert_eq!(res.at, Some(dec21()));
    assert_eq!(res.first, None);
    assert_eq!(res.node, None);
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_recorded_reorder_entry_without_after_links_does_not_resolve_the_pair() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::new("cx.b", "reorder", "file")),
    ));

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_resolution_entry_on_the_other_sibling_resolves_the_pair_too() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.b")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.a", "file")),
    ));

    assert_eq!(
        only(&r).resolution.as_ref().map(|v| v.kind),
        Some(ResolutionKind::Accept)
    );
}

#[test]
fn a_resolution_entry_about_a_different_node_does_not_resolve_the_pair() {
    let r = report(&with_extra(
        replace(
            pair_sharing_x(),
            N::task("cx.a")
                .touches(&["src/x.rs"])
                .resolved(Res::accept("cx.c", "file")),
        ),
        vec![N::task("cx.c")],
    ));

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_merge_entry_resolves_a_file_conflict() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::new("cx.b", "merge", "file")),
    ));

    assert_eq!(
        only(&r).resolution.as_ref().map(|v| v.kind),
        Some(ResolutionKind::Merge)
    );
}

#[test]
fn an_accept_entry_does_not_resolve_an_interface_conflict() {
    let r = report(&[
        N::task("cx.a")
            .changes(&["Widget"])
            .resolved(Res::accept("cx.b", "interface")),
        N::task("cx.b").uses(&["Widget"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_file_kind_entry_is_ignored_by_an_interface_conflict_between_the_same_pair() {
    let r = report(&[
        N::task("cx.a")
            .changes(&["Widget"])
            .resolved(Res::new("cx.b", "merge", "file")),
        N::task("cx.b").uses(&["Widget"]),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert!(c.resolution.is_none());
}

#[test]
fn a_merge_entry_resolves_an_interface_conflict() {
    let r = report(&[
        N::task("cx.a")
            .changes(&["Widget"])
            .resolved(Res::new("cx.b", "merge", "interface")),
        N::task("cx.b").uses(&["Widget"]),
    ]);

    let res = only(&r).resolution.clone().expect("merged");
    assert_eq!(res.kind, ResolutionKind::Merge);
    assert_eq!(r.unresolved, 0);
}

#[test]
fn an_entry_for_one_kind_resolves_only_that_kind_when_a_pair_conflicts_twice() {
    let r = report(&[
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .changes(&["Widget"])
            .resolved(Res::accept("cx.b", "file")),
        N::task("cx.b").touches(&["src/x.rs"]).uses(&["Widget"]),
    ]);

    assert_eq!(r.conflicts.len(), 2);
    assert!(r.conflicts[0].resolution.is_some(), "file is accepted");
    assert!(r.conflicts[1].resolution.is_none(), "interface is not");
    assert_eq!(r.unresolved, 1);
}

fn resolution_node_world(a_after: &[&str], b_after: &[&str], d: N) -> Vec<N> {
    vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .after(a_after)
            .resolved(Res::new("cx.b", "resolution_node", "file").node("cx.d")),
        N::task("cx.b").touches(&["src/x.rs"]).after(b_after),
        d,
    ]
}

#[test]
fn a_resolution_node_resolves_while_it_is_live_and_both_siblings_come_after_it() {
    let r = report(&resolution_node_world(
        &["cx.d"],
        &["cx.d"],
        N::task("cx.d"),
    ));

    let c = r
        .conflicts
        .iter()
        .find(|c| ids(c) == ["cx.a", "cx.b"])
        .expect("a and b conflict");
    let res = c.resolution.as_ref().expect("resolved by the node");
    assert_eq!(res.kind, ResolutionKind::ResolutionNode);
    assert_eq!(res.node.as_deref(), Some("cx.d"));
    assert_eq!(r.unresolved, 0);
}

#[test]
fn an_abandoned_resolution_node_does_not_resolve() {
    let r = report(&resolution_node_world(
        &["cx.d"],
        &["cx.d"],
        N::task("cx.d").abandoned(),
    ));

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_resolution_node_that_does_not_exist_does_not_resolve() {
    let mut nodes = resolution_node_world(&["cx.d"], &["cx.d"], N::task("cx.d"));
    nodes.pop();
    let r = report(&nodes);

    let c = only(&r);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_resolution_node_after_which_only_one_sibling_comes_does_not_resolve() {
    let r = report(&resolution_node_world(&["cx.d"], &[], N::task("cx.d")));

    let c = r
        .conflicts
        .iter()
        .find(|c| ids(c) == ["cx.a", "cx.b"])
        .expect("a and b conflict");
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_semantic_conflict_with_a_merge_entry_is_resolved_while_both_sides_are_committed() {
    let r = report(&[
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::new("cx.b", "merge", "semantic")),
        N::task("cx.b"),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert_eq!(
        c.resolution.as_ref().map(|v| v.kind),
        Some(ResolutionKind::Merge)
    );
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_semantic_resolution_does_not_count_while_one_side_has_no_committed_approach() {
    let r = report(&[
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::new("cx.b", "merge", "semantic")),
        N::goal("cx.b"),
    ]);

    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Semantic);
    assert!(c.resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_semantic_resolution_counts_once_the_uncommitted_side_commits() {
    let r = report(&[
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::new("cx.b", "merge", "semantic")),
        N::goal("cx.b").committed(),
    ]);

    assert!(only(&r).resolution.is_some());
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_goal_level_entry_resolves_a_conflict_found_through_its_children() {
    let r = report(&[
        N::goal("cx.g1").resolved(Res::new("cx.g2", "merge", "file")),
        N::task("cx.g1.t").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(via(c), Some(["cx.g1.t", "cx.g2.u"]));
    assert_eq!(
        c.resolution.as_ref().map(|v| v.kind),
        Some(ResolutionKind::Merge)
    );
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_goal_level_entry_of_another_kind_does_not_resolve_a_via_conflict() {
    let r = report(&[
        N::goal("cx.g1").resolved(Res::new("cx.g2", "merge", "interface")),
        N::task("cx.g1.t").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    assert!(only(&r).resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_child_pair_entry_resolves_the_conflict_found_through_that_pair() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.g2.u", "file").reason("Same line, same edit.")),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    let c = only(&r);
    let res = c.resolution.as_ref().expect("resolved at the child pair");
    assert_eq!(res.kind, ResolutionKind::Accept);
    assert_eq!(res.reason.as_deref(), Some("Same line, same edit."));
    assert_eq!(r.unresolved, 0);
}

#[test]
fn a_child_pair_entry_resolves_only_its_own_pair() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t1")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.g2.u", "file")),
        N::task("cx.g1.t2").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    assert_eq!(r.conflicts.len(), 2);
    assert_eq!(via(&r.conflicts[0]), Some(["cx.g1.t1", "cx.g2.u"]));
    assert!(r.conflicts[0].resolution.is_some());
    assert_eq!(via(&r.conflicts[1]), Some(["cx.g1.t2", "cx.g2.u"]));
    assert!(r.conflicts[1].resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn a_goal_level_entry_resolves_every_child_pair_collision_between_those_goals() {
    let r = report(&[
        N::goal("cx.g1").resolved(Res::accept("cx.g2", "file")),
        N::task("cx.g1.t1").touches(&["src/x.rs"]),
        N::task("cx.g1.t2").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    assert_eq!(r.conflicts.len(), 2);
    assert!(r.conflicts.iter().all(|c| c.resolution.is_some()));
    assert_eq!(r.unresolved, 0);
}

#[test]
fn an_accept_entry_does_not_resolve_an_interface_conflict_found_through_children() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t")
            .changes(&["Widget"])
            .resolved(Res::accept("cx.g2.u", "interface")),
        N::goal("cx.g2"),
        N::task("cx.g2.u").uses(&["Widget"]),
    ]);

    assert!(only(&r).resolution.is_none());
    assert_eq!(r.unresolved, 1);
}

#[test]
fn goals_ordered_by_after_resolve_a_conflict_found_through_their_children() {
    let r = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").touches(&["src/x.rs"]),
        N::goal("cx.g2").after(&["cx.g1"]),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ]);

    let c = only(&r);
    assert_eq!(via(c), Some(["cx.g1.t", "cx.g2.u"]));
    let res = c.resolution.as_ref().expect("goals are ordered");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.g1"));
    assert_eq!(r.unresolved, 0);
}

// ---------------------------------------------------------------------------
// L3c-6: abandoned nodes, the unresolved count, and the per-node queries
// ---------------------------------------------------------------------------

#[test]
fn an_abandoned_child_takes_part_in_no_conflict_of_any_kind() {
    let r = report(&[
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .changes(&["Widget"])
            .conflicts_with(&["cx.dead"]),
        N::task("cx.b"),
        N::task("cx.dead")
            .touches(&["src/x.rs"])
            .uses(&["Widget"])
            .conflicts_with(&["cx.a"])
            .abandoned(),
    ]);

    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.unresolved, 0);
}

/// a-b file (ordered, resolved), a-c file (open), b-c interface (open).
fn mixed_world() -> Vec<N> {
    vec![
        N::task("cx.a").touches(&["src/ab.rs", "src/ac.rs"]),
        N::task("cx.b")
            .touches(&["src/ab.rs"])
            .changes(&["Widget"])
            .after(&["cx.a"]),
        N::task("cx.c").touches(&["src/ac.rs"]).uses(&["Widget"]),
        N::task("cx.lonely"),
    ]
}

#[test]
fn the_unresolved_count_is_exactly_the_conflicts_without_a_resolution() {
    let r = report(&mixed_world());

    assert_eq!(r.conflicts.len(), 3);
    let open = r
        .conflicts
        .iter()
        .filter(|c| c.resolution.is_none())
        .count();
    assert_eq!(open, 2);
    assert_eq!(r.unresolved, 2);
}

#[test]
fn has_unresolved_conflict_is_true_for_exactly_the_nodes_in_an_unresolved_conflict() {
    let tree = World::new(&mixed_world()).tree();

    // a: only in the open a-c conflict; b: open b-c conflict; c: both open.
    assert!(has_unresolved_conflict(&tree, "cx.a"));
    assert!(has_unresolved_conflict(&tree, "cx.b"));
    assert!(has_unresolved_conflict(&tree, "cx.c"));
    assert!(!has_unresolved_conflict(&tree, "cx.lonely"));
}

#[test]
fn a_node_whose_every_conflict_is_resolved_is_not_flagged() {
    let tree = World::new(&replace(
        pair_sharing_x(),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.a"]),
    ))
    .tree();

    assert_eq!(conflicts(&tree, "cx").conflicts.len(), 1);
    assert!(!has_unresolved_conflict(&tree, "cx.a"));
    assert!(!has_unresolved_conflict(&tree, "cx.b"));
    assert!(unresolved_with(&tree, "cx.a").is_empty());
    assert!(unresolved_with(&tree, "cx.b").is_empty());
}

#[test]
fn has_unresolved_conflict_is_false_for_roots_abandoned_nodes_and_unknown_ids() {
    let tree = World::new(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::task("cx.dead").touches(&["src/x.rs"]).abandoned(),
    ])
    .tree();

    assert!(has_unresolved_conflict(&tree, "cx.a"));
    assert!(!has_unresolved_conflict(&tree, "cx"));
    assert!(!has_unresolved_conflict(&tree, "cx.dead"));
    assert!(!has_unresolved_conflict(&tree, "cx.unknown"));
    assert!(unresolved_with(&tree, "cx").is_empty());
    assert!(unresolved_with(&tree, "cx.dead").is_empty());
    assert!(unresolved_with(&tree, "cx.unknown").is_empty());
}

#[test]
fn unresolved_with_lists_the_other_sides_sorted_and_without_duplicates() {
    let tree = World::new(&[
        N::task("cx.m")
            .touches(&["src/x.rs", "src/y.rs"])
            .changes(&["Widget"])
            .uses(&["Gadget"]),
        // two kinds against m: still one entry
        N::task("cx.z").touches(&["src/x.rs"]).uses(&["Widget"]),
        N::task("cx.b").touches(&["src/y.rs"]).changes(&["Gadget"]),
        // resolved by order, so it is not listed
        N::task("cx.c")
            .touches(&["src/x.rs"])
            .after(&["cx.m", "cx.z"]),
    ])
    .tree();

    assert_eq!(unresolved_with(&tree, "cx.m"), vec!["cx.b", "cx.z"]);
    assert_eq!(unresolved_with(&tree, "cx.z"), vec!["cx.m"]);
    assert_eq!(unresolved_with(&tree, "cx.b"), vec!["cx.m"]);
    assert!(unresolved_with(&tree, "cx.c").is_empty());
}

#[test]
fn a_collision_found_through_children_flags_the_two_goals_and_not_the_children() {
    let tree = World::new(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").touches(&["src/x.rs"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").touches(&["src/x.rs"]),
    ])
    .tree();

    assert!(has_unresolved_conflict(&tree, "cx.g1"));
    assert!(has_unresolved_conflict(&tree, "cx.g2"));
    assert!(!has_unresolved_conflict(&tree, "cx.g1.t"));
    assert!(!has_unresolved_conflict(&tree, "cx.g2.u"));
    assert_eq!(unresolved_with(&tree, "cx.g1"), vec!["cx.g2"]);
    assert_eq!(unresolved_with(&tree, "cx.g2"), vec!["cx.g1"]);
}

#[test]
fn the_flag_follows_the_disk_a_resolved_conflict_clears_after_a_rescan() {
    let world = World::new(&pair_sharing_x());
    assert!(has_unresolved_conflict(&world.tree(), "cx.a"));

    world.write(
        &N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.b", "file")),
    );

    let tree = world.tree();
    assert!(!has_unresolved_conflict(&tree, "cx.a"));
    assert!(!has_unresolved_conflict(&tree, "cx.b"));
}

// ---------------------------------------------------------------------------
// Ordering, determinism, empty reports
// ---------------------------------------------------------------------------

#[test]
fn conflicts_come_out_ordered_by_between_then_kind_whatever_order_the_nodes_were_created_in() {
    // Created newest-first, so display order differs from id order.
    let nodes = vec![
        N::task("cx.c")
            .touches(&["src/x.rs"])
            .changes(&["Widget"])
            .created("2026-12-01"),
        N::task("cx.b")
            .touches(&["src/x.rs"])
            .changes(&["Widget"])
            .created("2026-12-02"),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .changes(&["Widget"])
            .conflicts_with(&["cx.b"])
            .created("2026-12-04"),
    ];
    let r = report(&nodes);

    let got: Vec<([&str; 2], ConflictKind)> =
        r.conflicts.iter().map(|c| (ids(c), c.kind)).collect();
    assert_eq!(
        got,
        vec![
            (["cx.a", "cx.b"], ConflictKind::File),
            (["cx.a", "cx.b"], ConflictKind::Interface),
            (["cx.a", "cx.b"], ConflictKind::Semantic),
            (["cx.a", "cx.c"], ConflictKind::File),
            (["cx.a", "cx.c"], ConflictKind::Interface),
            (["cx.b", "cx.c"], ConflictKind::File),
            (["cx.b", "cx.c"], ConflictKind::Interface),
        ]
    );
}

#[test]
fn between_is_sorted_by_id_even_when_the_later_id_was_created_first() {
    let r = report(&[
        N::task("cx.b").touches(&["src/x.rs"]).created("2026-12-01"),
        N::task("cx.a").touches(&["src/x.rs"]).created("2026-12-09"),
    ]);

    assert_eq!(ids(only(&r)), ["cx.a", "cx.b"]);
}

#[test]
fn child_pair_conflicts_are_ordered_by_via_with_the_goals_own_collision_first() {
    let r = report(&[
        N::goal("cx.g1").touches(&["src/x.rs"]),
        N::task("cx.g1.t2").touches(&["src/x.rs"]),
        N::task("cx.g1.t1").touches(&["src/x.rs"]),
        N::goal("cx.g2").touches(&["src/x.rs"]),
        N::task("cx.g2.u2").touches(&["src/x.rs"]),
        N::task("cx.g2.u1").touches(&["src/x.rs"]),
    ]);

    let vias: Vec<Option<[&str; 2]>> = r.conflicts.iter().map(via).collect();
    assert_eq!(
        vias,
        vec![
            None,
            Some(["cx.g1.t1", "cx.g2.u1"]),
            Some(["cx.g1.t1", "cx.g2.u2"]),
            Some(["cx.g1.t2", "cx.g2.u1"]),
            Some(["cx.g1.t2", "cx.g2.u2"]),
        ]
    );
}

#[test]
fn asking_twice_gives_the_same_report() {
    let tree = World::new(&mixed_world()).tree();

    assert_eq!(conflicts(&tree, "cx"), conflicts(&tree, "cx"));
}

#[test]
fn a_task_an_unknown_id_and_a_goal_without_children_each_have_an_empty_report() {
    let tree = World::new(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::goal("cx.empty"),
    ])
    .tree();

    for id in ["cx.a", "cx.nope", "cx.empty"] {
        let r = conflicts(&tree, id);
        assert!(r.conflicts.is_empty(), "{id}");
        assert_eq!(r.unresolved, 0, "{id}");
    }
}

#[test]
fn a_goal_with_a_single_live_child_has_no_conflicts() {
    let r = report(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).abandoned(),
    ]);

    assert!(r.conflicts.is_empty());
}

// ---------------------------------------------------------------------------
// JSON shape
// ---------------------------------------------------------------------------

#[test]
fn an_unresolved_file_conflict_serializes_in_the_documented_shape() {
    let r = report(&pair_sharing_x());

    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({
            "conflicts": [{
                "between": ["cx.a", "cx.b"],
                "kind": "file",
                "detail": {"files": ["src/x.rs"]},
                "via": null,
                "source": "computed",
                "resolution": null
            }],
            "unresolved": 1
        })
    );
}

#[test]
fn a_reorder_resolution_serializes_with_only_kind_and_first() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.a"]),
    ));

    let v = serde_json::to_value(only(&r)).unwrap();
    assert_eq!(v["resolution"], json!({"kind": "reorder", "first": "cx.a"}));
}

#[test]
fn an_accept_resolution_serializes_its_reason_and_date_and_omits_the_rest() {
    let r = report(&replace(
        pair_sharing_x(),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.b", "file").reason("Harmless overlap.")),
    ));

    let v = serde_json::to_value(only(&r)).unwrap();
    assert_eq!(
        v["resolution"],
        json!({"kind": "accept", "reason": "Harmless overlap.", "at": "2026-12-21"})
    );
}

#[test]
fn interface_via_and_semantic_conflicts_serialize_their_own_detail_and_source() {
    let interface = report(&[
        N::goal("cx.g1"),
        N::task("cx.g1.t").changes(&["Widget"]),
        N::goal("cx.g2"),
        N::task("cx.g2.u").uses(&["Widget"]),
    ]);
    let v = serde_json::to_value(only(&interface)).unwrap();
    assert_eq!(v["kind"], "interface");
    assert_eq!(v["detail"], json!({"names": ["Widget"]}));
    assert_eq!(v["via"], json!(["cx.g1.t", "cx.g2.u"]));
    assert_eq!(v["source"], "computed");

    let semantic = report(&[
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::new("cx.b", "merge", "semantic").detail("split the ownership")),
        N::task("cx.b"),
    ]);
    let v = serde_json::to_value(only(&semantic)).unwrap();
    assert_eq!(v["kind"], "semantic");
    assert_eq!(v["detail"], json!({"detail": "split the ownership"}));
    assert_eq!(v["via"], json!(null));
    assert_eq!(v["source"], "recorded");
}

// ---------------------------------------------------------------------------
// L1-8: names a task creates
// ---------------------------------------------------------------------------

/// The one conflict of two tasks with different files, which must be an
/// interface conflict over `Widget::new`.
fn assert_collide_on_widget(a: N, b: N) {
    let r = report(&[a, b]);
    let c = only(&r);
    assert_eq!(c.kind, ConflictKind::Interface);
    assert_eq!(ids(c), ["cx.a", "cx.b"]);
    assert_eq!(names(c), ["Widget::new"]);
    assert_eq!(r.unresolved, 1);
}

#[test]
fn two_siblings_that_create_the_same_name_are_an_interface_conflict() {
    assert_collide_on_widget(
        N::task("cx.a").creates(&["Widget::new"]),
        N::task("cx.b").creates(&["Widget::new"]),
    );
}

#[test]
fn a_name_one_sibling_creates_and_the_other_uses_is_an_interface_conflict_either_way_round() {
    let name = ["Widget::new"];
    assert_collide_on_widget(N::task("cx.a").creates(&name), N::task("cx.b").uses(&name));
    assert_collide_on_widget(N::task("cx.a").uses(&name), N::task("cx.b").creates(&name));
}

#[test]
fn a_name_one_sibling_creates_and_the_other_changes_is_an_interface_conflict_either_way_round() {
    let name = ["Widget::new"];
    assert_collide_on_widget(
        N::task("cx.a").creates(&name),
        N::task("cx.b").changes(&name),
    );
    assert_collide_on_widget(
        N::task("cx.a").changes(&name),
        N::task("cx.b").creates(&name),
    );
}
