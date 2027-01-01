//! The resolution-planning rules, stated as tests over synthetic goal trees.
//!
//! Every test writes its own tiny repository into a temp dir: a root goal `cx`
//! (the goal whose children are compared) and whatever children the test
//! needs. A node that is left without explicit `touches` touches only a file
//! named after itself, so two nodes never collide unless a test says they do.
//!
//! `plan` is pure: the tests read what it returns, and the ones that apply a
//! plan to the fixture on disk do so by hand, with the front-matter editor, so
//! the effects are proven against the conflict graph and not just against
//! themselves.
//!
//! Every helper asserts that the scan found no unregistered file, so a typo in
//! a fixture (or a created node file that does not parse) cannot make a test
//! pass or fail silently.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use lambert_core::clock::rfc3339_central;
use lambert_core::conflicts::{conflicts, Conflict, ConflictReport, ConflictSource};
use lambert_core::editor::{FrontMatterText, YamlOut};
use lambert_core::resolve::{
    plan, NewNode, ResolutionPlan, ResolveError, ResolveKind, ResolveRequest,
};
use lambert_core::scan::Repository;
use lambert_core::schema::{
    Approach, ConflictKind, Grain, Interfaces, Node, ResolutionKind, Stamp, Status,
};
use lambert_core::tree::Tree;
use lambert_core::validate::{split, Split};
use lambert_core::write::KeyEdit;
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
    at: &'static str,
    reason: Option<String>,
}

impl Res {
    fn new(with: &str, kind: &'static str, conflict: &'static str) -> Res {
        Res {
            with: with.to_string(),
            kind,
            conflict,
            detail: "How the pair was settled.".to_string(),
            at: "2026-12-21",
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

    fn at(mut self, at: &'static str) -> Res {
        self.at = at;
        self
    }

    fn reason(mut self, reason: &str) -> Res {
        self.reason = Some(reason.to_string());
        self
    }

    fn text(&self) -> String {
        let mut t = format!(
            "  - with: {}\n    kind: {}\n    conflict: {}\n    detail: {}\n    at: {}\n",
            self.with, self.kind, self.conflict, self.detail, self.at
        );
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
    changes: Vec<String>,
    uses: Vec<String>,
    approach: bool,
    resolution: Vec<Res>,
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
            changes: Vec::new(),
            uses: Vec::new(),
            approach,
            resolution: Vec::new(),
        }
    }

    fn touches(mut self, touches: &[&str]) -> N {
        self.touches = Some(touches.iter().map(|t| t.to_string()).collect());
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

    fn after(mut self, after: &[&str]) -> N {
        self.after = after.iter().map(|a| a.to_string()).collect();
        self
    }

    fn conflicts_with(mut self, ids: &[&str]) -> N {
        self.conflicts_with = ids.iter().map(|a| a.to_string()).collect();
        self
    }

    fn status(mut self, status: &'static str) -> N {
        self.status = status;
        self
    }

    fn abandoned(self) -> N {
        self.status("abandoned")
    }

    fn in_progress(self) -> N {
        self.status("in-progress")
    }

    fn done(self) -> N {
        self.status("done")
    }

    fn resolved(mut self, r: Res) -> N {
        self.resolution.push(r);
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
        }
        if self.grain == "task" {
            t.push_str("done_when: The probe is done.\n");
        }
        t.push_str(&format!(
            "created: 2026-12-03\nupdated: 2026-12-05\n---\n# {}\n",
            self.id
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
            fs::create_dir_all(world.folder()).unwrap();
            fs::write(world.node_path(&n.id), n.text()).unwrap();
        }
        world
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join(".claude/lambert/nodes/cx")
    }

    fn node_path(&self, id: &str) -> PathBuf {
        self.folder().join(format!("{id}.md"))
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

/// Two tasks sharing `src/x.rs` (a file conflict), nothing else.
fn x_pair() -> Vec<N> {
    vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]),
    ]
}

/// Two tasks where one changes a name the other uses (an interface conflict).
fn interface_pair() -> Vec<N> {
    vec![
        N::task("cx.a").changes(&["parse"]),
        N::task("cx.b").uses(&["parse"]),
    ]
}

/// Two tasks that share a file and an interface name.
fn file_and_interface_pair() -> Vec<N> {
    vec![
        N::task("cx.a").touches(&["src/x.rs"]).changes(&["parse"]),
        N::task("cx.b").touches(&["src/x.rs"]).uses(&["parse"]),
    ]
}

/// Two tasks with approaches and a semantic conflict recorded on one of them.
fn semantic_pair() -> Vec<N> {
    vec![N::task("cx.a").conflicts_with(&["cx.b"]), N::task("cx.b")]
}

/// A task and a goal (which has no approach) with a recorded semantic conflict.
fn semantic_pair_without_approach() -> Vec<N> {
    vec![N::task("cx.a").conflicts_with(&["cx.g"]), N::goal("cx.g")]
}

/// Two tasks that share nothing.
fn unrelated_pair() -> Vec<N> {
    vec![N::task("cx.a"), N::task("cx.b")]
}

/// `cx.a` and `cx.b` share a file, but `cx.a` waits for an abandoned node that
/// waits for `cx.b`: the graph still calls the conflict unresolved (it does not
/// walk through abandoned nodes), yet putting `cx.a` first would close a loop.
fn cycle_through_abandoned() -> Vec<N> {
    vec![
        N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.m"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::task("cx.m").abandoned().after(&["cx.b"]),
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
// Requests, new nodes and running `plan`
// ---------------------------------------------------------------------------

/// 2026-12-22 10:30 in Chicago (UTC-6).
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 22, 16, 30, 0).unwrap()
}

const NOW_AT: &str = "2026-12-22T10:30:00-06:00";

/// 2026-12-21 21:00 in Chicago: the UTC date is already the 22nd.
fn late_evening() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 22, 3, 0, 0).unwrap()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn rq(kind: ResolveKind, a: &str, b: &str) -> ResolveRequest {
    ResolveRequest {
        between: [a.to_string(), b.to_string()],
        kind,
        conflict: None,
        first: None,
        reason: None,
        detail: None,
        new_node: None,
    }
}

/// Reorder the pair `cx.a`, `cx.b` so that `first` runs first.
fn reorder(first: &str, other: &str) -> ResolveRequest {
    let (a, b) = if first < other {
        (first, other)
    } else {
        (other, first)
    };
    rq(ResolveKind::Reorder, a, b).first(first)
}

fn accept(a: &str, b: &str) -> ResolveRequest {
    rq(ResolveKind::Accept, a, b).reason("The two edits do not interact.")
}

fn record_semantic(a: &str, b: &str) -> ResolveRequest {
    rq(ResolveKind::RecordSemantic, a, b)
}

fn merge(a: &str, b: &str, into: NewNode) -> ResolveRequest {
    ResolveRequest {
        new_node: Some(into),
        ..rq(ResolveKind::Merge, a, b)
    }
}

fn resolution_node(a: &str, b: &str, with: NewNode) -> ResolveRequest {
    ResolveRequest {
        new_node: Some(with),
        ..rq(ResolveKind::ResolutionNode, a, b)
    }
}

/// Small chained setters over the request struct.
trait Chain {
    fn first(self, id: &str) -> Self;
    fn conflict(self, kind: ConflictKind) -> Self;
    fn reason(self, reason: &str) -> Self;
    fn detail(self, detail: &str) -> Self;
}

impl Chain for ResolveRequest {
    fn first(mut self, id: &str) -> Self {
        self.first = Some(id.to_string());
        self
    }

    fn conflict(mut self, kind: ConflictKind) -> Self {
        self.conflict = Some(kind);
        self
    }

    fn reason(mut self, reason: &str) -> Self {
        self.reason = Some(reason.to_string());
        self
    }

    fn detail(mut self, detail: &str) -> Self {
        self.detail = Some(detail.to_string());
        self
    }
}

fn approach(touches: &[&str]) -> Approach {
    Approach {
        summary: "Do the combined probe work in one pass.".to_string(),
        commits_to: vec!["one pass".to_string()],
        touches: touches.iter().map(|t| t.to_string()).collect(),
        interfaces: Interfaces {
            creates: vec![],
            changes: Vec::new(),
            uses: Vec::new(),
        },
        constraints_read: vec!["cx".to_string()],
        committed_at: Stamp::Date(date(2026, 12, 22)),
        pick_reason: Vec::new(),
        estimated_lines: 0,
    }
}

/// A new task that passes the trivial gate.
fn new_task(id: &str) -> NewNode {
    NewNode {
        node_id: id.to_string(),
        title: "Combined probe work".to_string(),
        grain: Grain::Task,
        body: None,
        approach: Some(approach(&["src/combined.rs"])),
        done_when: Some("The combined probe is done.".to_string()),
    }
}

/// A new goal: no approach, no done-when.
fn new_goal(id: &str) -> NewNode {
    NewNode {
        node_id: id.to_string(),
        title: "Combined probe goal".to_string(),
        grain: Grain::Goal,
        body: None,
        approach: None,
        done_when: None,
    }
}

fn run_at(
    nodes: &[N],
    at: DateTime<Utc>,
    req: &ResolveRequest,
) -> Result<ResolutionPlan, ResolveError> {
    plan(&World::new(nodes).tree(), at, "cx", req)
}

fn run(nodes: &[N], req: &ResolveRequest) -> Result<ResolutionPlan, ResolveError> {
    run_at(nodes, now(), req)
}

/// The plan, or a failed test that says how `plan` refused.
fn ok_at(nodes: &[N], at: DateTime<Utc>, req: &ResolveRequest) -> ResolutionPlan {
    run_at(nodes, at, req).unwrap_or_else(|e| {
        panic!(
            "expected a plan for {req:?}, but plan refused with `{e}` (failed: {:?})",
            e.failed
        )
    })
}

fn ok(nodes: &[N], req: &ResolveRequest) -> ResolutionPlan {
    ok_at(nodes, now(), req)
}

/// The refusal, which must carry `code`.
fn refused(nodes: &[N], req: &ResolveRequest, code: &str) -> ResolveError {
    let err = run(nodes, req).err().unwrap_or_else(|| {
        panic!("expected plan to refuse {req:?} with `{code}`, but it returned a plan")
    });
    assert_eq!(
        err.code, code,
        "wrong refusal for {req:?}: `{err}` (failed: {:?})",
        err.failed
    );
    err
}

// ---------------------------------------------------------------------------
// Reading a plan
// ---------------------------------------------------------------------------

fn edited_ids(p: &ResolutionPlan) -> Vec<&str> {
    p.edits.iter().map(|(id, _)| id.as_str()).collect()
}

fn edits_of<'a>(p: &'a ResolutionPlan, id: &str) -> &'a [KeyEdit] {
    p.edits
        .iter()
        .find(|(n, _)| n == id)
        .map(|(_, e)| e.as_slice())
        .unwrap_or_else(|| panic!("no edits for {id}; edited: {:?}", edited_ids(p)))
}

fn keys(edits: &[KeyEdit]) -> Vec<&str> {
    edits
        .iter()
        .map(|e| match e {
            KeyEdit::Set(k, _) | KeyEdit::Remove(k) => k.as_str(),
        })
        .collect()
}

fn value<'a>(edits: &'a [KeyEdit], key: &str) -> &'a YamlOut {
    edits
        .iter()
        .find_map(|e| match e {
            KeyEdit::Set(k, v) if k == key => Some(v),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no Set of `{key}` in {edits:?}"))
}

/// The `after` list a plan sets on `id`, or `None` when it does not touch it.
fn after_set(p: &ResolutionPlan, id: &str) -> Option<Vec<String>> {
    let (_, edits) = p.edits.iter().find(|(n, _)| n == id)?;
    edits.iter().find_map(|e| match e {
        KeyEdit::Set(k, YamlOut::List(items)) if k == "after" => Some(
            items
                .iter()
                .map(|i| match i {
                    YamlOut::Str(s) => s.clone(),
                    other => panic!("after holds a non-string: {other:?}"),
                })
                .collect(),
        ),
        _ => None,
    })
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

type Entry = Vec<(String, YamlOut)>;

/// The resolution entries a plan sets on `id`.
fn entries_of(p: &ResolutionPlan, id: &str) -> Vec<Entry> {
    match value(edits_of(p, id), "resolution") {
        YamlOut::List(items) => items
            .iter()
            .map(|i| match i {
                YamlOut::Map(m) => m.clone(),
                other => panic!("a resolution entry is not a map: {other:?}"),
            })
            .collect(),
        other => panic!("resolution is not a list: {other:?}"),
    }
}

fn field<'a>(entry: &'a Entry, key: &str) -> &'a YamlOut {
    entry
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("entry has no `{key}`: {entry:?}"))
}

fn text<'a>(entry: &'a Entry, key: &str) -> &'a str {
    match field(entry, key) {
        YamlOut::Str(s) => s.as_str(),
        other => panic!("`{key}` is not a string: {other:?}"),
    }
}

fn set(key: &str, v: YamlOut) -> KeyEdit {
    KeyEdit::Set(key.to_string(), v)
}

fn list(items: &[&str]) -> YamlOut {
    YamlOut::strs(items.iter().copied())
}

/// A resolution entry value, keys in the stored order. `extras` follow `at`.
fn entry(
    with: &str,
    kind: &str,
    conflict: &str,
    detail: &str,
    at: YamlOut,
    extras: &[(&str, YamlOut)],
) -> YamlOut {
    let mut pairs = vec![
        ("with".to_string(), YamlOut::str(with)),
        ("kind".to_string(), YamlOut::str(kind)),
        ("conflict".to_string(), YamlOut::str(conflict)),
        ("detail".to_string(), YamlOut::str(detail)),
        ("at".to_string(), at),
    ];
    for (k, v) in extras {
        pairs.push((k.to_string(), v.clone()));
    }
    YamlOut::Map(pairs)
}

fn as_map(v: YamlOut) -> Entry {
    match v {
        YamlOut::Map(m) => m,
        other => panic!("not a map: {other:?}"),
    }
}

fn now_at() -> YamlOut {
    YamlOut::str(NOW_AT)
}

fn failed_names(e: &ResolveError) -> Vec<String> {
    e.failed
        .as_ref()
        .unwrap_or_else(|| panic!("`{e}` carries no failed list"))
        .as_array()
        .expect("failed is a JSON array")
        .iter()
        .map(|t| {
            assert!(
                t["detail"].as_str().is_some_and(|d| !d.is_empty()),
                "every failed test carries a detail: {t}"
            );
            t["test"]
                .as_str()
                .expect("test names the gate test")
                .to_string()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// L3d-2: reorder
// ---------------------------------------------------------------------------

#[test]
fn reordering_two_siblings_that_share_a_file_adds_the_first_to_the_seconds_after_and_records_a_resolution_on_both(
) {
    let p = ok(&x_pair(), &reorder("cx.a", "cx.b"));

    assert!(p.creates.is_empty());
    assert_eq!(p.resolved, vec![ConflictKind::File]);
    assert_eq!(
        p.edits,
        vec![
            (
                "cx.a".to_string(),
                vec![set(
                    "resolution",
                    YamlOut::List(vec![entry(
                        "cx.b",
                        "reorder",
                        "file",
                        "shared files: src/x.rs",
                        now_at(),
                        &[("first", YamlOut::str("cx.a"))],
                    )]),
                )],
            ),
            (
                "cx.b".to_string(),
                vec![
                    set("after", list(&["cx.a"])),
                    set(
                        "resolution",
                        YamlOut::List(vec![entry(
                            "cx.a",
                            "reorder",
                            "file",
                            "shared files: src/x.rs",
                            now_at(),
                            &[("first", YamlOut::str("cx.a"))],
                        )]),
                    ),
                ],
            ),
        ]
    );
}

#[test]
fn it_is_the_node_that_does_not_run_first_whose_after_changes_whichever_way_the_pair_is_given() {
    let nodes = x_pair();
    let forward = ok(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.a", "cx.b").first("cx.b"),
    );
    let backward = ok(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.b", "cx.a").first("cx.b"),
    );

    assert_eq!(forward.edits, backward.edits);
    assert_eq!(edited_ids(&forward), vec!["cx.a", "cx.b"]);
    assert_eq!(after_set(&forward, "cx.a"), Some(strings(&["cx.b"])));
    assert_eq!(after_set(&forward, "cx.b"), None);
}

#[test]
fn reorder_keeps_the_after_entries_the_second_node_already_has_and_appends_the_first() {
    let nodes = with_extra(
        vec![
            N::task("cx.a")
                .touches(&["src/x.rs"])
                .after(&["cx.p", "cx.q"]),
            N::task("cx.b").touches(&["src/x.rs"]),
        ],
        vec![N::task("cx.p"), N::task("cx.q")],
    );

    let p = ok(&nodes, &reorder("cx.b", "cx.a"));

    assert_eq!(
        after_set(&p, "cx.a"),
        Some(strings(&["cx.p", "cx.q", "cx.b"]))
    );
    assert_eq!(keys(edits_of(&p, "cx.a")), vec!["after", "resolution"]);
}

#[test]
fn reorder_may_go_the_other_way_when_a_cycle_exists_only_in_the_rejected_direction() {
    let p = ok(&cycle_through_abandoned(), &reorder("cx.b", "cx.a"));

    assert_eq!(
        after_set(&p, "cx.a"),
        Some(strings(&["cx.m", "cx.b"])),
        "the abandoned node stays in the list"
    );
}

#[test]
fn reorder_keeps_the_resolution_entries_each_node_already_has_ahead_of_the_new_one() {
    let nodes = vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.c", "file")),
        N::task("cx.b")
            .touches(&["src/x.rs"])
            .resolved(Res::new("cx.c", "reorder", "file").at("2026-12-21T09:00:00-06:00")),
        N::task("cx.c"),
    ];

    let p = ok(&nodes, &reorder("cx.a", "cx.b"));

    let new_on_a = entry(
        "cx.b",
        "reorder",
        "file",
        "shared files: src/x.rs",
        now_at(),
        &[("first", YamlOut::str("cx.a"))],
    );
    let new_on_b = entry(
        "cx.a",
        "reorder",
        "file",
        "shared files: src/x.rs",
        now_at(),
        &[("first", YamlOut::str("cx.a"))],
    );
    assert_eq!(
        value(edits_of(&p, "cx.a"), "resolution"),
        &YamlOut::List(vec![
            entry(
                "cx.c",
                "accept",
                "file",
                "How the pair was settled.",
                YamlOut::Date(date(2026, 12, 21)),
                &[("reason", YamlOut::str("Accepted as is."))],
            ),
            new_on_a,
        ]),
        "a date stays a date"
    );
    assert_eq!(
        value(edits_of(&p, "cx.b"), "resolution"),
        &YamlOut::List(vec![
            entry(
                "cx.c",
                "reorder",
                "file",
                "How the pair was settled.",
                YamlOut::str("2026-12-21T09:00:00-06:00"),
                &[],
            ),
            new_on_b,
        ]),
        "a timestamp is re-rendered as its RFC 3339 string"
    );
}

#[test]
fn a_reason_given_with_a_reorder_is_recorded_on_both_entries_after_first() {
    let p = ok(
        &x_pair(),
        &reorder("cx.a", "cx.b").reason("a lands before b by design"),
    );

    for id in ["cx.a", "cx.b"] {
        let entries = entries_of(&p, id);
        assert_eq!(entries.len(), 1);
        let order: Vec<&str> = entries[0].iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            order,
            vec!["with", "kind", "conflict", "detail", "at", "first", "reason"]
        );
        assert_eq!(text(&entries[0], "reason"), "a lands before b by design");
    }
}

#[test]
fn the_entry_at_is_rfc_3339_with_the_chicago_offset_in_winter() {
    let p = ok(&x_pair(), &reorder("cx.a", "cx.b"));

    let entries = entries_of(&p, "cx.a");
    assert_eq!(text(&entries[0], "at"), "2026-12-22T10:30:00-06:00");
    assert_eq!(text(&entries[0], "at"), rfc3339_central(now()));
}

#[test]
fn the_entry_at_is_rfc_3339_with_the_chicago_offset_in_summer() {
    let summer = Utc.with_ymd_and_hms(2026, 7, 1, 17, 0, 0).unwrap();

    let p = ok_at(&x_pair(), summer, &reorder("cx.a", "cx.b"));

    let entries = entries_of(&p, "cx.b");
    assert_eq!(text(&entries[0], "at"), "2026-07-01T12:00:00-05:00");
}

#[test]
fn a_request_detail_replaces_the_generated_one_on_both_entries() {
    let p = ok(
        &x_pair(),
        &reorder("cx.a", "cx.b").detail("b builds on what a adds"),
    );

    for id in ["cx.a", "cx.b"] {
        assert_eq!(
            text(&entries_of(&p, id)[0], "detail"),
            "b builds on what a adds"
        );
    }
}

#[test]
fn the_generated_detail_of_a_file_conflict_lists_the_shared_files_sorted() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs", "src/w.rs"]),
        N::task("cx.b").touches(&["src/w.rs", "src/x.rs"]),
    ];

    let p = ok(&nodes, &reorder("cx.a", "cx.b"));

    assert_eq!(
        text(&entries_of(&p, "cx.a")[0], "detail"),
        "shared files: src/w.rs, src/x.rs"
    );
}

#[test]
fn the_generated_detail_of_an_interface_conflict_lists_the_shared_names_sorted() {
    let nodes = vec![
        N::task("cx.a").changes(&["render", "parse"]),
        N::task("cx.b").uses(&["parse", "render"]),
    ];

    let p = ok(&nodes, &reorder("cx.a", "cx.b"));

    let entries = entries_of(&p, "cx.b");
    assert_eq!(text(&entries[0], "conflict"), "interface");
    assert_eq!(text(&entries[0], "detail"), "shared names: parse, render");
    assert_eq!(p.resolved, vec![ConflictKind::Interface]);
}

#[test]
fn the_generated_detail_of_a_recorded_semantic_conflict_is_a_fixed_phrase() {
    let p = ok(&semantic_pair(), &reorder("cx.a", "cx.b"));

    let entries = entries_of(&p, "cx.a");
    assert_eq!(text(&entries[0], "conflict"), "semantic");
    assert_eq!(text(&entries[0], "detail"), "recorded semantic conflict");
    assert_eq!(p.resolved, vec![ConflictKind::Semantic]);
}

#[test]
fn the_generated_detail_of_a_semantic_conflict_is_the_detail_already_recorded_on_the_nodes() {
    let nodes = vec![
        N::task("cx.a")
            .conflicts_with(&["cx.b"])
            .resolved(Res::accept("cx.b", "semantic").detail("both rename the cache")),
        N::task("cx.b"),
    ];

    let p = ok(&nodes, &reorder("cx.a", "cx.b"));

    let entries = entries_of(&p, "cx.b");
    let new = entries.last().expect("the new entry comes last");
    assert_eq!(text(new, "conflict"), "semantic");
    assert_eq!(text(new, "detail"), "both rename the cache");
}

#[test]
fn leaving_the_conflict_unnamed_resolves_the_file_and_the_interface_conflict_together_with_two_entries_per_node(
) {
    let p = ok(&file_and_interface_pair(), &reorder("cx.a", "cx.b"));

    assert_eq!(
        p.resolved,
        vec![ConflictKind::File, ConflictKind::Interface]
    );
    for (id, other) in [("cx.a", "cx.b"), ("cx.b", "cx.a")] {
        let entries = entries_of(&p, id);
        assert_eq!(entries.len(), 2, "one entry per resolved kind on {id}");
        assert_eq!(text(&entries[0], "with"), other);
        assert_eq!(text(&entries[0], "conflict"), "file");
        assert_eq!(text(&entries[0], "detail"), "shared files: src/x.rs");
        assert_eq!(text(&entries[1], "with"), other);
        assert_eq!(text(&entries[1], "conflict"), "interface");
        assert_eq!(text(&entries[1], "detail"), "shared names: parse");
    }
    assert_eq!(after_set(&p, "cx.b"), Some(strings(&["cx.a"])));
}

#[test]
fn naming_one_conflict_kind_resolves_and_records_only_that_kind() {
    let p = ok(
        &file_and_interface_pair(),
        &reorder("cx.a", "cx.b").conflict(ConflictKind::Interface),
    );

    assert_eq!(p.resolved, vec![ConflictKind::Interface]);
    let entries = entries_of(&p, "cx.a");
    assert_eq!(entries.len(), 1);
    assert_eq!(text(&entries[0], "conflict"), "interface");
}

#[test]
fn leaving_the_conflict_unnamed_skips_a_kind_that_is_already_resolved() {
    let nodes = vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .changes(&["parse"])
            .resolved(Res::accept("cx.b", "file")),
        N::task("cx.b").touches(&["src/x.rs"]).uses(&["parse"]),
    ];

    let p = ok(&nodes, &reorder("cx.a", "cx.b"));

    assert_eq!(p.resolved, vec![ConflictKind::Interface]);
    let on_b = entries_of(&p, "cx.b");
    assert_eq!(on_b.len(), 1);
    assert_eq!(text(&on_b[0], "conflict"), "interface");
    let on_a = entries_of(&p, "cx.a");
    assert_eq!(
        on_a.len(),
        2,
        "the earlier accept stays, the new entry is added"
    );
    assert_eq!(text(&on_a[0], "kind"), "accept");
    assert_eq!(text(&on_a[1], "kind"), "reorder");
}

#[test]
fn goal_siblings_colliding_in_several_places_resolve_the_file_kind_once() {
    let nodes = vec![
        N::goal("cx.g"),
        N::task("cx.g.one").touches(&["src/x.rs"]),
        N::task("cx.g.two").touches(&["src/y.rs"]),
        N::goal("cx.h"),
        N::task("cx.h.one").touches(&["src/x.rs"]),
        N::task("cx.h.two").touches(&["src/y.rs"]),
    ];

    let p = ok(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.g", "cx.h").first("cx.g"),
    );

    assert_eq!(p.resolved, vec![ConflictKind::File]);
    assert_eq!(entries_of(&p, "cx.g").len(), 1);
    assert_eq!(entries_of(&p, "cx.h").len(), 1);
    assert_eq!(after_set(&p, "cx.h"), Some(strings(&["cx.g"])));
}

#[test]
fn reordering_resolves_a_semantic_conflict_between_nodes_that_both_have_approaches() {
    let p = ok(&semantic_pair(), &reorder("cx.b", "cx.a"));

    assert_eq!(p.resolved, vec![ConflictKind::Semantic]);
    assert_eq!(after_set(&p, "cx.a"), Some(strings(&["cx.b"])));
    assert_eq!(entries_of(&p, "cx.b").len(), 1);
}

// ---------------------------------------------------------------------------
// L3d-3: merge
// ---------------------------------------------------------------------------

#[test]
fn merging_creates_one_node_abandons_both_originals_and_points_them_at_it() {
    let p = ok(&x_pair(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(p.creates.len(), 1);
    assert_eq!(p.creates[0].0, "cx.ab");
    assert_eq!(p.resolved, vec![ConflictKind::File]);
    let merged_entry = |with: &str| {
        entry(
            with,
            "merge",
            "file",
            "shared files: src/x.rs",
            now_at(),
            &[("node", YamlOut::str("cx.ab"))],
        )
    };
    assert_eq!(
        p.edits,
        vec![
            (
                "cx.a".to_string(),
                vec![
                    set("status", YamlOut::str("abandoned")),
                    set("superseded_by", YamlOut::str("cx.ab")),
                    set("resolution", YamlOut::List(vec![merged_entry("cx.b")])),
                ],
            ),
            (
                "cx.b".to_string(),
                vec![
                    set("status", YamlOut::str("abandoned")),
                    set("superseded_by", YamlOut::str("cx.ab")),
                    set("resolution", YamlOut::List(vec![merged_entry("cx.a")])),
                ],
            ),
        ]
    );
}

/// `cx.a` and `cx.b` conflict; the rest are siblings that wait for them.
fn merge_fixture() -> Vec<N> {
    with_extra(
        x_pair(),
        vec![
            N::task("cx.c").after(&["cx.a"]),
            N::task("cx.d").after(&["cx.b", "cx.c"]),
            N::task("cx.e").after(&["cx.c", "cx.a", "cx.d", "cx.b"]),
            N::task("cx.f").after(&["cx.c"]),
            N::task("cx.g").after(&["cx.a", "cx.b"]),
        ],
    )
}

#[test]
fn merging_rewrites_a_siblings_after_entry_that_named_an_original_to_the_new_id() {
    let p = ok(&merge_fixture(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(after_set(&p, "cx.c"), Some(strings(&["cx.ab"])));
    assert_eq!(after_set(&p, "cx.d"), Some(strings(&["cx.ab", "cx.c"])));
    assert_eq!(keys(edits_of(&p, "cx.c")), vec!["after"]);
}

#[test]
fn a_rewritten_after_keeps_the_position_of_the_first_replaced_entry_and_has_no_duplicates() {
    let p = ok(&merge_fixture(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(
        after_set(&p, "cx.e"),
        Some(strings(&["cx.c", "cx.ab", "cx.d"]))
    );
}

#[test]
fn a_sibling_that_waited_for_both_originals_ends_with_one_entry_for_the_new_node() {
    let p = ok(&merge_fixture(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(after_set(&p, "cx.g"), Some(strings(&["cx.ab"])));
}

#[test]
fn merging_leaves_siblings_that_did_not_wait_for_an_original_alone() {
    let p = ok(&merge_fixture(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(
        edited_ids(&p),
        vec!["cx.a", "cx.b", "cx.c", "cx.d", "cx.e", "cx.g"],
        "originals first, then the affected siblings by id; cx.f waits for neither"
    );
}

#[test]
fn a_merged_task_is_created_ready_with_todays_chicago_date_and_the_requested_fields() {
    let mut into = new_task("cx.ab");
    into.body = Some("Both probes, done once.\n".to_string());

    let p = ok_at(
        &x_pair(),
        late_evening(),
        &merge("cx.a", "cx.b", into.clone()),
    );

    let (id, node, body) = &p.creates[0];
    assert_eq!(id, "cx.ab");
    assert_eq!(body, "Both probes, done once.\n");
    assert_eq!(node.node_id, "cx.ab");
    assert_eq!(node.parent_id.as_deref(), Some("cx"));
    assert_eq!(node.title, into.title);
    assert_eq!(node.grain, Grain::Task);
    assert_eq!(node.status, Status::Ready);
    assert_eq!(node.approach, into.approach);
    assert_eq!(node.done_when, into.done_when);
    assert_eq!(
        node.created,
        date(2026, 12, 21),
        "Chicago is still on the 21st; UTC is on the 22nd"
    );
    assert_eq!(node.updated, date(2026, 12, 21));
    assert!(node.after.is_empty());
    assert!(node.blocked_on.is_empty());
    assert!(node.conflicts_with.is_empty());
    assert!(node.resolution.is_empty());
    assert_eq!(node.superseded_by, None);
    assert!(node.mother_jobs.is_empty());
    assert!(node.prs.is_empty());
    assert!(node.plan_docs.is_empty());
    assert!(node.tags.is_empty());
    assert_eq!(node.priority, None);
}

#[test]
fn a_merged_node_without_a_body_is_created_with_an_empty_body() {
    let p = ok(&x_pair(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(p.creates[0].2, "");
}

#[test]
fn a_merged_goal_is_created_in_framing_and_does_not_need_to_pass_the_trivial_gate() {
    let mut into = new_goal("cx.ab");
    into.body = Some("Open question: which of the two designs wins?\n".to_string());

    let p = ok(&x_pair(), &merge("cx.a", "cx.b", into));

    let (_, node, _) = &p.creates[0];
    assert_eq!(node.grain, Grain::Goal);
    assert_eq!(node.status, Status::Framing);
    assert_eq!(node.approach, None);
    assert_eq!(node.parent_id.as_deref(), Some("cx"));
}

#[test]
fn the_merge_entries_name_the_new_node_and_the_reason_when_one_is_given() {
    let p = ok(
        &x_pair(),
        &merge("cx.a", "cx.b", new_task("cx.ab")).reason("one pass is cheaper"),
    );

    for id in ["cx.a", "cx.b"] {
        let entries = entries_of(&p, id);
        let order: Vec<&str> = entries[0].iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            order,
            vec!["with", "kind", "conflict", "detail", "at", "node", "reason"]
        );
        assert_eq!(text(&entries[0], "kind"), "merge");
        assert_eq!(text(&entries[0], "node"), "cx.ab");
        assert_eq!(text(&entries[0], "reason"), "one pass is cheaper");
    }
}

#[test]
fn merging_works_for_a_semantic_conflict_between_nodes_that_both_have_approaches() {
    let p = ok(&semantic_pair(), &merge("cx.a", "cx.b", new_task("cx.ab")));

    assert_eq!(p.resolved, vec![ConflictKind::Semantic]);
    assert_eq!(p.creates.len(), 1);
}

// ---------------------------------------------------------------------------
// L3d-4: resolution node, accept, record semantic
// ---------------------------------------------------------------------------

#[test]
fn a_resolution_node_is_created_and_both_nodes_wait_for_it() {
    let nodes = with_extra(
        vec![
            N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.p"]),
            N::task("cx.b").touches(&["src/x.rs"]),
        ],
        vec![N::task("cx.p")],
    );

    let p = ok(
        &nodes,
        &resolution_node("cx.a", "cx.b", new_task("cx.sync")),
    );

    assert_eq!(p.creates.len(), 1);
    assert_eq!(p.creates[0].0, "cx.sync");
    assert_eq!(p.resolved, vec![ConflictKind::File]);
    assert_eq!(after_set(&p, "cx.a"), Some(strings(&["cx.p", "cx.sync"])));
    assert_eq!(after_set(&p, "cx.b"), Some(strings(&["cx.sync"])));
    for (id, other) in [("cx.a", "cx.b"), ("cx.b", "cx.a")] {
        assert_eq!(keys(edits_of(&p, id)), vec!["after", "resolution"]);
        assert_eq!(
            entries_of(&p, id),
            vec![as_map(entry(
                other,
                "resolution_node",
                "file",
                "shared files: src/x.rs",
                now_at(),
                &[("node", YamlOut::str("cx.sync"))],
            ))]
        );
    }
    assert_eq!(edited_ids(&p), vec!["cx.a", "cx.b"]);
}

#[test]
fn a_resolution_node_does_not_abandon_or_supersede_anything() {
    let p = ok(
        &x_pair(),
        &resolution_node("cx.a", "cx.b", new_task("cx.sync")),
    );

    for id in ["cx.a", "cx.b"] {
        let k = keys(edits_of(&p, id));
        assert!(
            !k.contains(&"status") && !k.contains(&"superseded_by"),
            "{k:?}"
        );
    }
}

#[test]
fn a_resolution_goal_is_created_in_framing_and_skips_the_trivial_gate() {
    let mut into = new_goal("cx.sync");
    into.body = Some("TBD: what the shared module looks like.\n".to_string());

    let p = ok(&x_pair(), &resolution_node("cx.a", "cx.b", into));

    assert_eq!(p.creates[0].1.status, Status::Framing);
    assert_eq!(p.creates[0].1.grain, Grain::Goal);
}

#[test]
fn accepting_a_file_conflict_with_a_reason_edits_only_the_resolution_of_the_two_nodes() {
    let p = ok(&x_pair(), &accept("cx.a", "cx.b"));

    assert!(p.creates.is_empty());
    assert_eq!(p.resolved, vec![ConflictKind::File]);
    let accepted = |with: &str| {
        entry(
            with,
            "accept",
            "file",
            "shared files: src/x.rs",
            now_at(),
            &[("reason", YamlOut::str("The two edits do not interact."))],
        )
    };
    assert_eq!(
        p.edits,
        vec![
            (
                "cx.a".to_string(),
                vec![set("resolution", YamlOut::List(vec![accepted("cx.b")]))],
            ),
            (
                "cx.b".to_string(),
                vec![set("resolution", YamlOut::List(vec![accepted("cx.a")]))],
            ),
        ]
    );
}

#[test]
fn accepting_does_not_need_either_node_to_have_not_started() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]).in_progress(),
        N::task("cx.b").touches(&["src/x.rs"]).done(),
    ];

    let p = ok(&nodes, &accept("cx.a", "cx.b"));

    assert_eq!(p.resolved, vec![ConflictKind::File]);
}

#[test]
fn recording_a_semantic_conflict_edits_only_conflicts_with_on_each_side() {
    let p = ok(&unrelated_pair(), &record_semantic("cx.a", "cx.b"));

    assert!(p.creates.is_empty());
    assert!(p.resolved.is_empty());
    assert_eq!(
        p.edits,
        vec![
            (
                "cx.a".to_string(),
                vec![set("conflicts_with", list(&["cx.b"]))]
            ),
            (
                "cx.b".to_string(),
                vec![set("conflicts_with", list(&["cx.a"]))]
            ),
        ]
    );
}

#[test]
fn recording_a_semantic_conflict_keeps_the_conflicts_with_entries_a_node_already_has() {
    let nodes = vec![
        N::task("cx.a").conflicts_with(&["cx.z"]),
        N::task("cx.b").conflicts_with(&["cx.y", "cx.z"]),
    ];

    let p = ok(&nodes, &record_semantic("cx.a", "cx.b"));

    assert_eq!(
        edits_of(&p, "cx.a"),
        &[set("conflicts_with", list(&["cx.z", "cx.b"]))]
    );
    assert_eq!(
        edits_of(&p, "cx.b"),
        &[set("conflicts_with", list(&["cx.y", "cx.z", "cx.a"]))]
    );
}

#[test]
fn recording_a_semantic_conflict_that_one_side_already_lists_edits_only_the_other_side() {
    let nodes = vec![N::task("cx.a").conflicts_with(&["cx.b"]), N::task("cx.b")];

    let p = ok(&nodes, &record_semantic("cx.a", "cx.b"));

    assert_eq!(edited_ids(&p), vec!["cx.b"]);
    assert_eq!(
        edits_of(&p, "cx.b"),
        &[set("conflicts_with", list(&["cx.a"]))]
    );
}

#[test]
fn recording_a_semantic_conflict_that_both_sides_already_list_edits_nothing() {
    let nodes = vec![
        N::task("cx.a").conflicts_with(&["cx.b"]),
        N::task("cx.b").conflicts_with(&["cx.a"]),
    ];

    let p = ok(&nodes, &record_semantic("cx.a", "cx.b"));

    assert!(p.edits.is_empty());
    assert!(p.creates.is_empty());
    assert!(p.resolved.is_empty());
}

#[test]
fn recording_a_semantic_conflict_ignores_the_detail_and_adds_no_resolution_entry() {
    let with_detail = ok(
        &unrelated_pair(),
        &record_semantic("cx.a", "cx.b").detail("they disagree on retries"),
    );
    let without = ok(&unrelated_pair(), &record_semantic("cx.a", "cx.b"));

    assert_eq!(with_detail, without);
    for id in ["cx.a", "cx.b"] {
        assert_eq!(keys(edits_of(&with_detail, id)), vec!["conflicts_with"]);
    }
}

#[test]
fn a_semantic_conflict_can_be_recorded_between_nodes_that_have_no_approach() {
    let nodes = vec![N::goal("cx.g"), N::goal("cx.h")];

    let p = ok(&nodes, &record_semantic("cx.g", "cx.h"));

    assert_eq!(edited_ids(&p), vec!["cx.g", "cx.h"]);
}

#[test]
fn a_semantic_conflict_can_be_recorded_when_the_pair_already_collides_on_a_file_or_has_started() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]).in_progress(),
        N::task("cx.b").touches(&["src/x.rs"]).done(),
    ];

    let p = ok(&nodes, &record_semantic("cx.a", "cx.b"));

    assert_eq!(edited_ids(&p), vec!["cx.a", "cx.b"]);
    assert!(p.resolved.is_empty());
}

#[test]
fn a_semantic_conflict_can_be_recorded_with_the_semantic_kind_named() {
    let p = ok(
        &unrelated_pair(),
        &record_semantic("cx.a", "cx.b").conflict(ConflictKind::Semantic),
    );

    assert_eq!(edited_ids(&p), vec!["cx.a", "cx.b"]);
}

// ---------------------------------------------------------------------------
// L3d-1: refusals
// ---------------------------------------------------------------------------

#[test]
fn a_pair_naming_the_same_sibling_twice_is_refused_as_an_invalid_request() {
    refused(&x_pair(), &accept("cx.a", "cx.a"), "invalid_request");
}

#[test]
fn a_pair_naming_a_node_that_does_not_exist_is_refused_as_an_invalid_request() {
    refused(&x_pair(), &accept("cx.a", "cx.zzz"), "invalid_request");
}

#[test]
fn a_pair_naming_an_abandoned_sibling_is_refused_as_an_invalid_request() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).abandoned(),
    ];

    refused(&nodes, &accept("cx.a", "cx.b"), "invalid_request");
}

#[test]
fn a_pair_naming_a_node_that_is_not_a_child_of_the_goal_is_refused_as_an_invalid_request() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::goal("cx.g"),
        N::task("cx.g.t").touches(&["src/x.rs"]),
    ];

    refused(&nodes, &accept("cx.a", "cx.g.t"), "invalid_request");
}

#[test]
fn accepting_without_a_reason_is_refused_as_an_invalid_request() {
    let req = rq(ResolveKind::Accept, "cx.a", "cx.b");

    refused(&x_pair(), &req, "invalid_request");
}

#[test]
fn accepting_with_a_blank_reason_is_refused_as_an_invalid_request() {
    for blank in ["", "   ", "\t \n"] {
        refused(
            &x_pair(),
            &rq(ResolveKind::Accept, "cx.a", "cx.b").reason(blank),
            "invalid_request",
        );
    }
}

#[test]
fn reordering_without_saying_who_goes_first_is_refused_as_an_invalid_request() {
    refused(
        &x_pair(),
        &rq(ResolveKind::Reorder, "cx.a", "cx.b"),
        "invalid_request",
    );
}

#[test]
fn reordering_with_a_first_that_is_not_one_of_the_pair_is_refused_as_an_invalid_request() {
    let nodes = with_extra(x_pair(), vec![N::task("cx.c")]);

    refused(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.a", "cx.b").first("cx.c"),
        "invalid_request",
    );
}

#[test]
fn merging_without_a_new_node_is_refused_as_an_invalid_request() {
    refused(
        &x_pair(),
        &rq(ResolveKind::Merge, "cx.a", "cx.b"),
        "invalid_request",
    );
}

#[test]
fn a_resolution_node_request_without_a_new_node_is_refused_as_an_invalid_request() {
    refused(
        &x_pair(),
        &rq(ResolveKind::ResolutionNode, "cx.a", "cx.b"),
        "invalid_request",
    );
}

#[test]
fn a_new_node_id_that_is_not_the_goal_id_plus_one_kebab_segment_is_refused_as_an_invalid_request() {
    for bad in [
        "cx.a.b",
        "cx",
        "cx.",
        "other.ab",
        "cx.Merged",
        "cx.two_words",
        "cx.-ab",
        "cx.ab-",
        "ab",
    ] {
        refused(
            &x_pair(),
            &merge("cx.a", "cx.b", new_task(bad)),
            "invalid_request",
        );
        refused(
            &x_pair(),
            &resolution_node("cx.a", "cx.b", new_task(bad)),
            "invalid_request",
        );
    }
}

#[test]
fn a_new_node_id_of_the_goal_plus_a_kebab_segment_with_digits_is_accepted() {
    let p = ok(&x_pair(), &merge("cx.a", "cx.b", new_task("cx.merge-2-ab")));

    assert_eq!(p.creates[0].0, "cx.merge-2-ab");
}

#[test]
fn recording_a_semantic_conflict_while_naming_a_file_or_interface_kind_is_refused_as_an_invalid_request(
) {
    for kind in [ConflictKind::File, ConflictKind::Interface] {
        refused(
            &x_pair(),
            &record_semantic("cx.a", "cx.b").conflict(kind),
            "invalid_request",
        );
    }
}

#[test]
fn recording_a_semantic_conflict_is_checked_for_a_valid_pair_too() {
    refused(
        &x_pair(),
        &record_semantic("cx.a", "cx.zzz"),
        "invalid_request",
    );
}

#[test]
fn siblings_with_no_conflict_between_them_are_refused_as_no_such_conflict_for_every_kind_of_resolution(
) {
    let nodes = unrelated_pair();
    let requests = [
        rq(ResolveKind::Reorder, "cx.a", "cx.b").first("cx.a"),
        merge("cx.a", "cx.b", new_task("cx.ab")),
        resolution_node("cx.a", "cx.b", new_task("cx.sync")),
        accept("cx.a", "cx.b"),
    ];

    for req in &requests {
        refused(&nodes, req, "no_such_conflict");
    }
}

#[test]
fn naming_a_conflict_kind_the_pair_does_not_have_is_refused_as_no_such_conflict() {
    for kind in [ConflictKind::Interface, ConflictKind::Semantic] {
        refused(
            &x_pair(),
            &reorder("cx.a", "cx.b").conflict(kind),
            "no_such_conflict",
        );
    }
}

#[test]
fn naming_a_conflict_kind_that_is_already_resolved_is_refused_as_no_such_conflict() {
    let nodes = vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .changes(&["parse"])
            .resolved(Res::accept("cx.b", "file")),
        N::task("cx.b").touches(&["src/x.rs"]).uses(&["parse"]),
    ];

    refused(
        &nodes,
        &reorder("cx.a", "cx.b").conflict(ConflictKind::File),
        "no_such_conflict",
    );
}

#[test]
fn a_conflict_that_an_after_edge_already_orders_is_refused_as_no_such_conflict() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).after(&["cx.a"]),
    ];

    refused(&nodes, &reorder("cx.b", "cx.a"), "no_such_conflict");
    refused(&nodes, &accept("cx.a", "cx.b"), "no_such_conflict");
}

#[test]
fn a_conflict_that_an_earlier_accept_settled_is_refused_as_no_such_conflict() {
    let nodes = vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.b", "file")),
        N::task("cx.b").touches(&["src/x.rs"]),
    ];

    refused(&nodes, &accept("cx.a", "cx.b"), "no_such_conflict");
    refused(&nodes, &reorder("cx.a", "cx.b"), "no_such_conflict");
}

#[test]
fn accepting_an_interface_conflict_is_refused_as_accept_not_allowed() {
    let req = accept("cx.a", "cx.b").conflict(ConflictKind::Interface);

    refused(&interface_pair(), &req, "accept_not_allowed");
    refused(
        &interface_pair(),
        &accept("cx.a", "cx.b"),
        "accept_not_allowed",
    );
}

#[test]
fn accepting_a_semantic_conflict_is_refused_as_accept_not_allowed() {
    let req = accept("cx.a", "cx.b").conflict(ConflictKind::Semantic);

    refused(&semantic_pair(), &req, "accept_not_allowed");
    refused(
        &semantic_pair(),
        &accept("cx.a", "cx.b"),
        "accept_not_allowed",
    );
}

#[test]
fn accepting_without_naming_a_kind_is_refused_when_an_interface_conflict_is_unresolved_too() {
    refused(
        &file_and_interface_pair(),
        &accept("cx.a", "cx.b"),
        "accept_not_allowed",
    );
}

#[test]
fn accepting_with_the_file_kind_named_works_when_an_interface_conflict_is_unresolved_too() {
    let p = ok(
        &file_and_interface_pair(),
        &accept("cx.a", "cx.b").conflict(ConflictKind::File),
    );

    assert_eq!(p.resolved, vec![ConflictKind::File]);
}

#[test]
fn resolving_a_semantic_conflict_needs_an_approach_on_both_sides() {
    let nodes = semantic_pair_without_approach();
    let requests = [
        rq(ResolveKind::Reorder, "cx.a", "cx.g").first("cx.a"),
        merge("cx.a", "cx.g", new_task("cx.ag")),
        resolution_node("cx.a", "cx.g", new_task("cx.sync")),
    ];

    for req in &requests {
        refused(&nodes, req, "approach_required");
    }
}

#[test]
fn an_unnamed_conflict_that_includes_a_semantic_one_needs_approaches_even_when_a_file_conflict_is_also_there(
) {
    let nodes = vec![
        N::goal("cx.g").conflicts_with(&["cx.h"]),
        N::task("cx.g.t").touches(&["src/x.rs"]),
        N::goal("cx.h"),
        N::task("cx.h.t").touches(&["src/x.rs"]),
    ];

    refused(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.g", "cx.h").first("cx.g"),
        "approach_required",
    );
}

#[test]
fn naming_the_file_kind_skips_the_approach_requirement_of_a_semantic_conflict() {
    let nodes = vec![
        N::goal("cx.g").conflicts_with(&["cx.h"]),
        N::task("cx.g.t").touches(&["src/x.rs"]),
        N::goal("cx.h"),
        N::task("cx.h.t").touches(&["src/x.rs"]),
    ];

    let p = ok(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.g", "cx.h")
            .first("cx.g")
            .conflict(ConflictKind::File),
    );

    assert_eq!(p.resolved, vec![ConflictKind::File]);
}

#[test]
fn reordering_a_pair_with_a_node_in_progress_is_refused_as_already_started() {
    for nodes in [
        vec![
            N::task("cx.a").touches(&["src/x.rs"]).in_progress(),
            N::task("cx.b").touches(&["src/x.rs"]),
        ],
        vec![
            N::task("cx.a").touches(&["src/x.rs"]),
            N::task("cx.b").touches(&["src/x.rs"]).in_progress(),
        ],
    ] {
        refused(&nodes, &reorder("cx.a", "cx.b"), "already_started");
        refused(&nodes, &reorder("cx.b", "cx.a"), "already_started");
    }
}

#[test]
fn reordering_a_pair_with_a_node_done_is_refused_as_already_started() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]).done(),
        N::task("cx.b").touches(&["src/x.rs"]),
    ];

    refused(&nodes, &reorder("cx.b", "cx.a"), "already_started");
}

#[test]
fn merging_a_pair_with_a_node_done_or_in_progress_is_refused_as_already_started() {
    let done = vec![
        N::task("cx.a").touches(&["src/x.rs"]).done(),
        N::task("cx.b").touches(&["src/x.rs"]),
    ];
    let started = vec![
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]).in_progress(),
    ];

    for nodes in [done, started] {
        refused(
            &nodes,
            &merge("cx.a", "cx.b", new_task("cx.ab")),
            "already_started",
        );
    }
}

#[test]
fn reordering_so_that_the_second_node_would_come_before_itself_is_refused_as_a_cycle() {
    let err = refused(
        &cycle_through_abandoned(),
        &reorder("cx.a", "cx.b"),
        "cycle",
    );

    assert!(err.failed.is_none());
}

#[test]
fn the_cycle_check_follows_a_chain_of_after_edges_through_live_nodes_too() {
    let nodes = vec![
        N::task("cx.a").touches(&["src/x.rs"]).after(&["cx.m"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::task("cx.m").abandoned().after(&["cx.n"]),
        N::task("cx.n").after(&["cx.b"]),
    ];

    refused(&nodes, &reorder("cx.a", "cx.b"), "cycle");
}

#[test]
fn a_merge_id_that_a_live_node_already_has_is_refused_as_duplicate_node_id() {
    let nodes = with_extra(x_pair(), vec![N::task("cx.c")]);

    refused(
        &nodes,
        &merge("cx.a", "cx.b", new_task("cx.c")),
        "duplicate_node_id",
    );
    refused(
        &nodes,
        &resolution_node("cx.a", "cx.b", new_task("cx.c")),
        "duplicate_node_id",
    );
}

#[test]
fn a_new_node_id_that_an_abandoned_node_has_is_refused_as_duplicate_node_id() {
    let nodes = with_extra(x_pair(), vec![N::task("cx.old").abandoned()]);

    refused(
        &nodes,
        &merge("cx.a", "cx.b", new_task("cx.old")),
        "duplicate_node_id",
    );
}

#[test]
fn a_new_node_id_that_is_one_of_the_pair_is_refused_as_duplicate_node_id() {
    refused(
        &x_pair(),
        &merge("cx.a", "cx.b", new_task("cx.a")),
        "duplicate_node_id",
    );
}

#[test]
fn a_new_task_that_fails_every_gate_test_is_refused_as_not_trivial_listing_all_four() {
    let into = NewNode {
        approach: None,
        done_when: None,
        body: Some("Open question: which cache do we keep?\n".to_string()),
        ..new_task("cx.ab")
    };

    for req in [
        merge("cx.a", "cx.b", into.clone()),
        resolution_node("cx.a", "cx.b", into.clone()),
    ] {
        let err = refused(&x_pair(), &req, "not_trivial");

        assert_eq!(
            failed_names(&err),
            vec![
                "approach_committed",
                "touches_count",
                "one_done_when",
                "nothing_open"
            ]
        );
        assert_eq!(
            err.detail,
            "fails the trivial gate: approach_committed, touches_count, one_done_when, nothing_open"
        );
    }
}

#[test]
fn a_new_task_that_fails_one_gate_test_lists_only_that_one() {
    let cases: Vec<(NewNode, &str)> = vec![
        (
            NewNode {
                done_when: Some("Write the cache; then write the tests".to_string()),
                ..new_task("cx.ab")
            },
            "one_done_when",
        ),
        (
            NewNode {
                approach: Some(approach(&[
                    "src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs",
                    "src/g.rs", "src/h.rs", "src/i.rs",
                ])),
                ..new_task("cx.ab")
            },
            "touches_count",
        ),
        (
            NewNode {
                body: Some("TBD: pick a cache.\n".to_string()),
                ..new_task("cx.ab")
            },
            "nothing_open",
        ),
    ];

    for (into, expected) in cases {
        let err = refused(&x_pair(), &merge("cx.a", "cx.b", into), "not_trivial");

        assert_eq!(failed_names(&err), vec![expected]);
        assert_eq!(err.detail, format!("fails the trivial gate: {expected}"));
    }
}

// ---------------------------------------------------------------------------
// L3d-1: the order refusals are checked in
// ---------------------------------------------------------------------------

#[test]
fn invalid_request_is_reported_before_no_such_conflict() {
    refused(
        &unrelated_pair(),
        &rq(ResolveKind::Reorder, "cx.a", "cx.b"),
        "invalid_request",
    );
}

#[test]
fn no_such_conflict_is_reported_before_accept_not_allowed() {
    refused(
        &x_pair(),
        &accept("cx.a", "cx.b").conflict(ConflictKind::Interface),
        "no_such_conflict",
    );
}

#[test]
fn accept_not_allowed_is_reported_before_approach_required() {
    refused(
        &semantic_pair_without_approach(),
        &accept("cx.a", "cx.g"),
        "accept_not_allowed",
    );
}

#[test]
fn approach_required_is_reported_before_already_started() {
    let nodes = replace(
        semantic_pair_without_approach(),
        N::goal("cx.g").in_progress(),
    );

    refused(
        &nodes,
        &rq(ResolveKind::Reorder, "cx.a", "cx.g").first("cx.a"),
        "approach_required",
    );
}

#[test]
fn already_started_is_reported_before_cycle() {
    let nodes = replace(
        cycle_through_abandoned(),
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .after(&["cx.m"])
            .in_progress(),
    );

    refused(&nodes, &reorder("cx.a", "cx.b"), "already_started");
}

#[test]
fn already_started_is_reported_before_duplicate_node_id() {
    let nodes = with_extra(
        vec![
            N::task("cx.a").touches(&["src/x.rs"]).done(),
            N::task("cx.b").touches(&["src/x.rs"]),
        ],
        vec![N::task("cx.c")],
    );

    refused(
        &nodes,
        &merge("cx.a", "cx.b", new_task("cx.c")),
        "already_started",
    );
}

#[test]
fn approach_required_is_reported_before_not_trivial() {
    let bad = NewNode {
        approach: None,
        ..new_task("cx.ag")
    };

    refused(
        &semantic_pair_without_approach(),
        &merge("cx.a", "cx.g", bad),
        "approach_required",
    );
}

#[test]
fn duplicate_node_id_is_reported_before_not_trivial() {
    let nodes = with_extra(x_pair(), vec![N::task("cx.c")]);
    let bad = NewNode {
        approach: None,
        done_when: None,
        ..new_task("cx.c")
    };

    refused(&nodes, &merge("cx.a", "cx.b", bad), "duplicate_node_id");
}

#[test]
fn a_refusal_changes_nothing_so_the_same_request_is_refused_the_same_way_twice() {
    let nodes = cycle_through_abandoned();
    let req = reorder("cx.a", "cx.b");

    let first = refused(&nodes, &req, "cycle");
    let second = refused(&nodes, &req, "cycle");

    assert_eq!(first, second);
}

// ---------------------------------------------------------------------------
// L3d-5: applying a plan to disk resolves the conflict it targeted
// ---------------------------------------------------------------------------

/// The front matter of a created node. `serde_yaml::to_string(&node)` alone
/// does not re-parse as a node: it writes `tags: []`, and the validator rejects
/// a `tags` key (even an empty one) on anything but a root ("roots only"). So
/// nulls and the empty `tags` list are left out, as a hand-written file would.
fn front_matter_of(node: &Node) -> String {
    let mut value = serde_yaml::to_value(node).unwrap();
    if let serde_yaml::Value::Mapping(m) = &mut value {
        m.retain(|k, v| {
            let empty_tags =
                k.as_str() == Some("tags") && v.as_sequence().is_some_and(Vec::is_empty);
            !v.is_null() && !empty_tags
        });
    }
    serde_yaml::to_string(&value).unwrap()
}

/// Apply `p` to the fixture: edit each node's front matter with the lossless
/// editor and write each created node file. Then rescan, rebuild the tree and
/// recompute the conflicts of `cx`.
fn apply_and_recompute(world: &World, p: &ResolutionPlan) -> (Tree, ConflictReport) {
    for (id, edits) in &p.edits {
        let path = world.node_path(id);
        let bytes = fs::read(&path).unwrap();
        let Split::Block {
            fm_start, fm_end, ..
        } = split(&bytes)
        else {
            panic!("{id} has no front matter block");
        };
        let mut fm = FrontMatterText::new(std::str::from_utf8(&bytes[fm_start..fm_end]).unwrap());
        for e in edits {
            match e {
                KeyEdit::Set(k, v) => fm.set(k, v),
                KeyEdit::Remove(k) => fm.remove(k),
            }
        }
        let mut out = bytes[..fm_start].to_vec();
        out.extend_from_slice(fm.render().as_bytes());
        out.extend_from_slice(&bytes[fm_end..]);
        fs::write(&path, out).unwrap();
    }
    for (id, node, body) in &p.creates {
        let yaml = front_matter_of(node);
        fs::write(world.node_path(id), format!("---\n{yaml}---\n{body}")).unwrap();
    }
    let tree = world.tree();
    let report = conflicts(&tree, "cx");
    (tree, report)
}

fn between_ab(report: &ConflictReport, kind: ConflictKind) -> Vec<&Conflict> {
    report
        .conflicts
        .iter()
        .filter(|c| c.between == ["cx.a".to_string(), "cx.b".to_string()] && c.kind == kind)
        .collect()
}

#[test]
fn after_a_reorder_is_applied_on_disk_the_file_conflict_is_resolved_by_that_order() {
    let world = World::new(&x_pair());
    let tree = world.tree();
    assert_eq!(conflicts(&tree, "cx").unresolved, 1);
    let p = plan(&tree, now(), "cx", &reorder("cx.b", "cx.a")).unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    let found = between_ab(&report, ConflictKind::File);
    assert_eq!(found.len(), 1);
    let res = found[0]
        .resolution
        .as_ref()
        .expect("the conflict is resolved");
    assert_eq!(res.kind, ResolutionKind::Reorder);
    assert_eq!(res.first.as_deref(), Some("cx.b"));
    assert_eq!(tree.node("cx.a").unwrap().node.after, vec!["cx.b"]);
}

#[test]
fn after_an_unnamed_reorder_is_applied_on_disk_file_and_interface_conflicts_are_both_resolved() {
    let world = World::new(&file_and_interface_pair());
    let p = plan(&world.tree(), now(), "cx", &reorder("cx.a", "cx.b"))
        .unwrap_or_else(|e| panic!("{e}"));

    let (_, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    assert_eq!(report.conflicts.len(), 2);
}

#[test]
fn after_a_reorder_of_a_recorded_semantic_conflict_is_applied_on_disk_it_is_resolved() {
    let world = World::new(&semantic_pair());
    let tree = world.tree();
    let before = conflicts(&tree, "cx");
    assert_eq!(before.unresolved, 1);
    assert_eq!(before.conflicts[0].kind, ConflictKind::Semantic);
    let p = plan(&tree, now(), "cx", &reorder("cx.a", "cx.b")).unwrap_or_else(|e| panic!("{e}"));

    let (_, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    let found = between_ab(&report, ConflictKind::Semantic);
    assert_eq!(found.len(), 1, "the record stays; only its state changes");
    assert!(found[0].resolution.is_some());
}

#[test]
fn after_a_reorder_that_keeps_existing_entries_is_applied_on_disk_the_old_entries_still_parse() {
    let nodes = vec![
        N::task("cx.a")
            .touches(&["src/x.rs"])
            .resolved(Res::accept("cx.c", "file")),
        N::task("cx.b")
            .touches(&["src/x.rs"])
            .resolved(Res::new("cx.c", "reorder", "file").at("2026-12-21T09:00:00-06:00")),
        N::task("cx.c"),
    ];
    let world = World::new(&nodes);
    let p = plan(&world.tree(), now(), "cx", &reorder("cx.a", "cx.b"))
        .unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    assert_eq!(tree.node("cx.a").unwrap().node.resolution.len(), 2);
    assert_eq!(tree.node("cx.b").unwrap().node.resolution.len(), 2);
}

#[test]
fn after_a_resolution_node_is_applied_on_disk_the_conflict_is_resolved_by_it() {
    let world = World::new(&x_pair());
    let p = plan(
        &world.tree(),
        now(),
        "cx",
        &resolution_node("cx.a", "cx.b", new_task("cx.sync")),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    let found = between_ab(&report, ConflictKind::File);
    assert_eq!(found.len(), 1);
    let res = found[0]
        .resolution
        .as_ref()
        .expect("the conflict is resolved");
    assert_eq!(res.kind, ResolutionKind::ResolutionNode);
    assert_eq!(res.node.as_deref(), Some("cx.sync"));
    let sync = tree.node("cx.sync").expect("the resolution node exists");
    assert_eq!(sync.node.status, Status::Ready);
    assert_eq!(sync.node.parent_id.as_deref(), Some("cx"));
    for id in ["cx.a", "cx.b"] {
        assert_eq!(tree.node(id).unwrap().node.after, vec!["cx.sync"]);
    }
}

#[test]
fn after_an_accept_is_applied_on_disk_the_file_conflict_is_resolved_with_the_reason() {
    let world = World::new(&x_pair());
    let p =
        plan(&world.tree(), now(), "cx", &accept("cx.a", "cx.b")).unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    let found = between_ab(&report, ConflictKind::File);
    let res = found[0]
        .resolution
        .as_ref()
        .expect("the conflict is resolved");
    assert_eq!(res.kind, ResolutionKind::Accept);
    assert_eq!(
        res.reason.as_deref(),
        Some("The two edits do not interact.")
    );
    assert_eq!(
        res.at,
        Some(Stamp::At(
            chrono::DateTime::parse_from_rfc3339(NOW_AT).unwrap()
        ))
    );
    assert!(tree.node("cx.a").unwrap().node.after.is_empty());
    assert!(tree.node("cx.b").unwrap().node.after.is_empty());
}

#[test]
fn after_a_merge_is_applied_on_disk_no_unresolved_conflict_remains_between_the_originals() {
    let world = World::new(&merge_fixture());
    let tree = world.tree();
    assert!(conflicts(&tree, "cx").unresolved >= 1);
    let p = plan(
        &tree,
        now(),
        "cx",
        &merge("cx.a", "cx.b", new_task("cx.ab")),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    assert!(
        between_ab(&report, ConflictKind::File).is_empty(),
        "abandoned originals leave the graph"
    );
    for id in ["cx.a", "cx.b"] {
        let n = &tree.node(id).unwrap().node;
        assert_eq!(n.status, Status::Abandoned);
        assert_eq!(n.superseded_by.as_deref(), Some("cx.ab"));
        assert_eq!(n.resolution.len(), 1);
        assert_eq!(n.resolution[0].kind, ResolutionKind::Merge);
        assert_eq!(n.resolution[0].node.as_deref(), Some("cx.ab"));
    }
    let merged = &tree.node("cx.ab").expect("the merged node exists").node;
    assert_eq!(merged.status, Status::Ready);
    assert_eq!(merged.parent_id.as_deref(), Some("cx"));
    assert_eq!(tree.node("cx.c").unwrap().node.after, vec!["cx.ab"]);
    assert_eq!(tree.node("cx.d").unwrap().node.after, vec!["cx.ab", "cx.c"]);
    assert_eq!(tree.node("cx.g").unwrap().node.after, vec!["cx.ab"]);
}

#[test]
fn after_a_merge_into_a_goal_is_applied_on_disk_the_goal_is_a_framing_child_of_the_root() {
    let world = World::new(&x_pair());
    let p = plan(
        &world.tree(),
        now(),
        "cx",
        &merge("cx.a", "cx.b", new_goal("cx.ab")),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    let merged = &tree.node("cx.ab").expect("the merged goal exists").node;
    assert_eq!(merged.grain, Grain::Goal);
    assert_eq!(merged.status, Status::Framing);
}

#[test]
fn after_a_semantic_conflict_is_recorded_on_disk_it_shows_as_a_recorded_unresolved_conflict() {
    let world = World::new(&unrelated_pair());
    let tree = world.tree();
    assert!(conflicts(&tree, "cx").conflicts.is_empty());
    let p = plan(&tree, now(), "cx", &record_semantic("cx.b", "cx.a"))
        .unwrap_or_else(|e| panic!("{e}"));

    let (tree, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 1);
    let found = between_ab(&report, ConflictKind::Semantic);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].source, ConflictSource::Recorded);
    assert!(found[0].resolution.is_none());
    assert_eq!(tree.node("cx.a").unwrap().node.conflicts_with, vec!["cx.b"]);
    assert_eq!(tree.node("cx.b").unwrap().node.conflicts_with, vec!["cx.a"]);
}

#[test]
fn a_recorded_semantic_conflict_can_then_be_resolved_by_a_reorder_planned_from_the_rescanned_tree()
{
    let world = World::new(&unrelated_pair());
    let p = plan(&world.tree(), now(), "cx", &record_semantic("cx.a", "cx.b"))
        .unwrap_or_else(|e| panic!("{e}"));
    let (tree, _) = apply_and_recompute(&world, &p);
    let p = plan(&tree, now(), "cx", &reorder("cx.a", "cx.b")).unwrap_or_else(|e| panic!("{e}"));

    let (_, report) = apply_and_recompute(&world, &p);

    assert_eq!(report.unresolved, 0, "{:#?}", report.conflicts);
    assert_eq!(report.conflicts.len(), 1);
}

#[test]
fn after_a_plan_is_applied_the_same_request_is_refused_as_no_such_conflict() {
    let world = World::new(&x_pair());
    let req = accept("cx.a", "cx.b");
    let p = plan(&world.tree(), now(), "cx", &req).unwrap_or_else(|e| panic!("{e}"));

    let (tree, _) = apply_and_recompute(&world, &p);

    let err = plan(&tree, now(), "cx", &req).expect_err("the conflict is settled");
    assert_eq!(err.code, "no_such_conflict");
}

// ---------------------------------------------------------------------------
// L3d-6: plan performs no file I/O
// ---------------------------------------------------------------------------

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (Vec<u8>, SystemTime)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                let mtime = fs::metadata(&path).unwrap().modified().unwrap();
                out.insert(path.clone(), (fs::read(&path).unwrap(), mtime));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, &mut out);
    out
}

#[test]
fn plan_touches_no_file_whether_it_returns_a_plan_or_a_refusal() {
    let world = World::new(&[
        N::task("cx.a").touches(&["src/x.rs"]),
        N::task("cx.b").touches(&["src/x.rs"]),
        N::task("cx.c").changes(&["parse"]),
        N::task("cx.d").uses(&["parse"]),
        N::task("cx.e").conflicts_with(&["cx.f"]),
        N::task("cx.f"),
        N::task("cx.g").touches(&["src/y.rs"]).in_progress(),
        N::task("cx.h").touches(&["src/y.rs"]),
    ]);
    let tree = world.tree();
    let requests: Vec<ResolveRequest> = vec![
        rq(ResolveKind::Reorder, "cx.a", "cx.b").first("cx.a"),
        merge("cx.a", "cx.b", new_task("cx.ab")),
        resolution_node("cx.c", "cx.d", new_task("cx.sync")),
        accept("cx.a", "cx.b"),
        record_semantic("cx.a", "cx.c"),
        rq(ResolveKind::Reorder, "cx.e", "cx.f").first("cx.f"),
        accept("cx.c", "cx.d"),
        accept("cx.a", "cx.zzz"),
        rq(ResolveKind::Reorder, "cx.g", "cx.h").first("cx.g"),
        merge("cx.a", "cx.b", new_task("cx.c")),
        merge(
            "cx.a",
            "cx.b",
            NewNode {
                approach: None,
                ..new_task("cx.ab")
            },
        ),
        accept("cx.a", "cx.c"),
    ];

    let (mut plans, mut refusals) = (0, 0);
    for req in &requests {
        let before = snapshot(world.dir.path());

        match plan(&tree, now(), "cx", req) {
            Ok(_) => plans += 1,
            Err(_) => refusals += 1,
        }

        assert!(
            snapshot(world.dir.path()) == before,
            "plan changed the repository for {req:?}"
        );
    }
    assert!(plans >= 5, "the loop must exercise plans: {plans}");
    assert!(refusals >= 5, "the loop must exercise refusals: {refusals}");
}

#[test]
fn a_new_node_given_to_a_kind_that_creates_nothing_is_ignored_even_when_its_id_is_unusable() {
    let unusable = || {
        let mut n = new_task("../evil");
        n.approach = None;
        n
    };
    let with_new_node = |mut req: ResolveRequest| {
        req.new_node = Some(unusable());
        req
    };
    let requests = [
        with_new_node(reorder("cx.a", "cx.b")),
        with_new_node(accept("cx.a", "cx.b")),
        with_new_node(record_semantic("cx.a", "cx.b")),
    ];
    for req in &requests {
        let p = ok(&x_pair(), req);
        assert!(p.creates.is_empty(), "{:?} created a node", req.kind);
    }
}
