//! The board rules (L4c), stated as tests: why a node needs the operator
//! (attention reasons), which nodes a list filter keeps, and the order rows
//! are shown in.
//!
//! Every test writes its own tiny repository into a temp dir (a root goal `cx`
//! and whatever nodes the test needs), links and computes it exactly as the
//! host would (`scan` -> `Tree::build` -> `link_all` -> `compute` ->
//! `sync_plan`), then asks the board. `now` is always passed explicitly: a
//! fixed December 2026 instant.
//!
//! Fixture facts the tests lean on:
//!
//! - A node left without explicit `touches` touches only a file named after
//!   itself, so two siblings never collide unless a test says they do.
//! - A node's `constraints_read` defaults to its own root, which carries no
//!   approach, so no node reads a changed approach unless a test says so.
//! - Every node's `committed_at` defaults to `2026-12-05`, and its `updated` to
//!   `2026-12-18` (four days before `now`), so nothing is stale or changed
//!   upstream unless a test says so.
//! - Most tests hand the board a neutral sync plan (no drift). Drift tests ask
//!   for a real one: `Sync::Held` (the last computed status equals this one, so
//!   any file that disagrees was hand-edited) or `Sync::FirstSight`.
//! - A frame run on a node is scripted through the `runs` map.
//! - Chicago is UTC-6 in December, so the Chicago start of `2026-12-08` is
//!   `2026-12-08T06:00:00Z`.
//! - Every helper asserts that the scan found no unregistered file, so a typo
//!   in a fixture cannot make a test pass (or fail) silently.

mod common;

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{
    added_name, checked, job, pr_facts, pr_names, pr_url, FakeSources, JobFactsExt, PrFactsExt,
};
use lambert_core::board::{attention, matches, order, Depth, Filters};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::conflicts::conflicts;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::links::{link_all, Links};
use lambert_core::pr_names::{NameKind, PrName};
use lambert_core::scan::Repository;
use lambert_core::schema::{Grain, Priority, Status};
use lambert_core::sources::{JobFacts, JobState, Landed, PrStatus};
use lambert_core::status::{
    compute, sync_plan, Computed, FrameRunState, FrameRunView, Reason, SyncPlan,
};
use lambert_core::tree::Tree;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

/// A node file; its folder and parent come from its id.
#[derive(Clone)]
struct N {
    id: String,
    grain: &'static str,
    parent: Option<String>,
    status: &'static str,
    after: Vec<String>,
    blocked_on: Vec<String>,
    approach: bool,
    touches: Option<Vec<String>>,
    creates: Vec<String>,
    jobs: Vec<String>,
    prs: Vec<String>,
    reads: Option<Vec<String>>,
    committed_at: String,
    picks: Vec<String>,
    epoch: Option<u32>,
    priority: Option<&'static str>,
    tags: Vec<String>,
    updated: String,
}

impl N {
    fn task(id: &str) -> N {
        N::of(id, "task", true)
    }

    /// A goal; framed when other nodes name it as their parent.
    fn goal(id: &str) -> N {
        N::of(id, "goal", false)
    }

    fn of(id: &str, grain: &'static str, approach: bool) -> N {
        let parent = id.rsplit_once('.').map_or("cx", |(p, _)| p).to_string();
        N {
            id: id.to_string(),
            grain,
            parent: Some(parent),
            status: "ready",
            after: Vec::new(),
            blocked_on: Vec::new(),
            approach,
            touches: None,
            creates: Vec::new(),
            jobs: Vec::new(),
            prs: Vec::new(),
            reads: None,
            committed_at: "2026-12-05".to_string(),
            picks: Vec::new(),
            epoch: None,
            priority: None,
            tags: Vec::new(),
            updated: "2026-12-18".to_string(),
        }
    }

    /// The root goal `cx`.
    fn root() -> N {
        N::root_named("cx")
    }

    fn root_named(id: &str) -> N {
        let mut n = N::of(id, "goal", false);
        n.parent = None;
        n
    }

    fn status(mut self, status: &'static str) -> N {
        self.status = status;
        self
    }

    fn after(mut self, ids: &[&str]) -> N {
        self.after = sv(ids);
        self
    }

    fn blocked_on(mut self, entries: &[&str]) -> N {
        self.blocked_on = sv(entries);
        self
    }

    /// File status `blocked`, waiting on the operator.
    fn operator_blocked(self) -> N {
        self.status("blocked").blocked_on(&["operator"])
    }

    fn creates(mut self, names: &[&str]) -> N {
        self.creates = sv(names);
        self
    }

    fn touches(mut self, files: &[&str]) -> N {
        self.touches = Some(sv(files));
        self
    }

    fn jobs(mut self, ids: &[&str]) -> N {
        self.jobs = sv(ids);
        self
    }

    fn prs(mut self, refs: &[&str]) -> N {
        self.prs = sv(refs);
        self
    }

    /// The node ids named in `approach.constraints_read`.
    fn reads(mut self, ids: &[&str]) -> N {
        self.reads = Some(sv(ids));
        self
    }

    /// `approach.committed_at`: a date or an RFC 3339 instant.
    fn committed(mut self, stamp: &str) -> N {
        self.committed_at = stamp.to_string();
        self
    }

    /// One `approach.pick_reason` entry per stamp, each decided at that stamp.
    fn picks(mut self, stamps: &[&str]) -> N {
        self.picks = sv(stamps);
        self
    }

    fn epoch(mut self, epoch: u32) -> N {
        self.epoch = Some(epoch);
        self
    }

    fn priority(mut self, priority: &'static str) -> N {
        self.priority = Some(priority);
        self
    }

    fn tags(mut self, tags: &[&str]) -> N {
        self.tags = sv(tags);
        self
    }

    fn updated(mut self, date: &str) -> N {
        self.updated = date.to_string();
        self
    }

    fn root_segment(&self) -> &str {
        self.id.split('.').next().expect("an id has a segment")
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
        if let Some(p) = self.priority {
            t.push_str(&format!("priority: {p}\n"));
        }
        if !self.tags.is_empty() {
            t.push_str(&format!("tags: {}\n", flow(&self.tags)));
        }
        if !self.after.is_empty() {
            t.push_str(&format!("after: {}\n", flow(&self.after)));
        }
        if !self.blocked_on.is_empty() {
            t.push_str(&format!("blocked_on: {}\n", flow(&self.blocked_on)));
            if self
                .blocked_on
                .iter()
                .any(|b| b == "operator" || b.starts_with("question:"))
            {
                t.push_str("blocked_reason: Waiting on a decision.\n");
            }
        }
        if self.approach {
            let touches = self
                .touches
                .clone()
                .unwrap_or_else(|| vec![format!("src/{}.rs", self.id)]);
            let reads = self
                .reads
                .clone()
                .unwrap_or_else(|| vec![self.root_segment().to_string()]);
            let creates = if self.creates.is_empty() {
                String::new()
            } else {
                format!("    creates: {}\n", flow(&self.creates))
            };
            t.push_str(&format!(
                "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
                 touches: {}\n  interfaces:\n    changes: []\n    uses: []\n{creates}  \
                 constraints_read: {}\n  committed_at: \"{}\"\n",
                flow(&touches),
                flow(&reads),
                self.committed_at,
            ));
            if !self.picks.is_empty() {
                t.push_str("  pick_reason:\n");
                for at in &self.picks {
                    t.push_str(&format!(
                        "    - question: Which way?\n      chose: this way\n      \
                         rejected: [that way]\n      reason: It was simpler.\n      \
                         at: \"{at}\"\n"
                    ));
                }
            }
        }
        if self.grain == "task" {
            t.push_str("done_when: The probe is done.\n");
        }
        if let Some(epoch) = self.epoch {
            t.push_str(&format!(
                "lineage:\n  session_id: session-1\n  event_index: 3\n  epoch: {epoch}\n"
            ));
        }
        if !self.jobs.is_empty() {
            t.push_str(&format!("mother_jobs: {}\n", flow(&self.jobs)));
        }
        if !self.prs.is_empty() {
            t.push_str(&format!("prs: {}\n", flow(&self.prs)));
        }
        t.push_str(&format!(
            "created: 2026-12-03\nupdated: {}\n---\n# {}\n",
            self.updated, self.id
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

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// A temp repository holding root files and child node files.
struct World {
    dir: TempDir,
}

impl World {
    fn with_roots(roots: &[N], nodes: &[N]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let prds = dir.path().join("docs/prds");
        fs::create_dir_all(&prds).unwrap();
        for root in roots {
            fs::write(prds.join(format!("{}.md", root.id)), root.text()).unwrap();
        }
        let world = World { dir };
        for n in nodes {
            world.write(n);
        }
        world
    }

    fn write(&self, n: &N) {
        let folder = self
            .dir
            .path()
            .join(".claude/lambert/nodes")
            .join(n.root_segment());
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("{}.md", n.id)), n.text()).unwrap();
    }

    /// Scan from disk and index; fails the test when any file is not a node.
    fn tree(&self) -> Tree {
        let snap = Repository::new(self.dir.path().to_path_buf()).scan();
        assert!(
            snap.unregistered.is_empty(),
            "fixture has unregistered files: {:?}",
            snap.unregistered
        );
        Tree::build(&snap)
    }
}

// ---------------------------------------------------------------------------
// Time and host facts
// ---------------------------------------------------------------------------

fn utc(day: u32, hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, hour, minute, second)
        .unwrap()
}

/// December `day`, `hour`:00 UTC.
fn day(day: u32, hour: u32) -> DateTime<Utc> {
    utc(day, hour, 0, 0)
}

/// The fixed instant of every test unless it says otherwise.
fn now() -> DateTime<Utc> {
    day(22, 12)
}

/// A job created at `created` in `state`.
fn jb(id: &str, state: JobState, created: DateTime<Utc>) -> JobFacts {
    job(id).state(state).created_at(created)
}

/// A host that knows the given jobs.
fn host(jobs: Vec<JobFacts>) -> FakeSources {
    jobs.into_iter()
        .fold(FakeSources::new(), FakeSources::with_job)
}

fn run_on(node_id: &str, state: FrameRunState) -> FrameRunView {
    FrameRunView {
        run_id: format!("run-{node_id}"),
        node_id: node_id.to_string(),
        state,
        started_at: day(21, 9),
        finished_at: None,
    }
}

// ---------------------------------------------------------------------------
// The scenario: a world, a host, and what the board is asked
// ---------------------------------------------------------------------------

/// Which sync plan the board is handed.
#[derive(Clone, Copy)]
enum Sync {
    /// No drift anywhere.
    Neutral,
    /// `sync_plan` with nothing remembered: a file that disagrees is drift.
    FirstSight,
    /// `sync_plan` where last == computed: a file that disagrees was
    /// hand-edited, so it is drift.
    Held,
}

struct Scenario {
    world: World,
    fake: FakeSources,
    runs: HashMap<String, FrameRunView>,
    epochs: HashMap<String, u32>,
    now: DateTime<Utc>,
    sync: Sync,
}

/// Everything derived from a scenario, ready to hand the board.
struct Built {
    tree: Tree,
    links: Links,
    computed: Computed,
    sync: SyncPlan,
}

impl Scenario {
    /// Nodes under the default root `cx`.
    fn new(nodes: &[N]) -> Scenario {
        Scenario::root(N::root(), nodes)
    }

    fn root(root: N, nodes: &[N]) -> Scenario {
        Scenario::roots(&[root], nodes)
    }

    fn roots(roots: &[N], nodes: &[N]) -> Scenario {
        Scenario {
            world: World::with_roots(roots, nodes),
            fake: FakeSources::new(),
            runs: HashMap::new(),
            epochs: HashMap::new(),
            now: now(),
            sync: Sync::Neutral,
        }
    }

    fn host(mut self, fake: FakeSources) -> Scenario {
        self.fake = fake;
        self
    }

    fn jobs(self, jobs: Vec<JobFacts>) -> Scenario {
        self.host(host(jobs))
    }

    fn run(mut self, node_id: &str, state: FrameRunState) -> Scenario {
        self.runs
            .insert(node_id.to_string(), run_on(node_id, state));
        self
    }

    fn epoch(mut self, root_id: &str, epoch: u32) -> Scenario {
        self.epochs.insert(root_id.to_string(), epoch);
        self
    }

    fn at(mut self, now: DateTime<Utc>) -> Scenario {
        self.now = now;
        self
    }

    fn sync(mut self, sync: Sync) -> Scenario {
        self.sync = sync;
        self
    }

    fn built(&self) -> Built {
        let tree = self.world.tree();
        let links = link_all(&tree, &self.fake, self.world.dir.path());
        let computed = compute(&tree, &links, &self.runs);
        let sync = match self.sync {
            Sync::Neutral => SyncPlan::default(),
            Sync::FirstSight => sync_plan(&tree, &computed, &HashMap::new()),
            Sync::Held => {
                let last: HashMap<String, Status> = computed
                    .iter()
                    .map(|(id, c)| (id.to_string(), c.status))
                    .collect();
                sync_plan(&tree, &computed, &last)
            }
        };
        Built {
            tree,
            links,
            computed,
            sync,
        }
    }

    fn attention(&self) -> Attn {
        let b = self.built();
        Attn(attention(
            &b.tree,
            &b.computed,
            &b.links,
            &self.runs,
            &b.sync,
            &self.epochs,
            self.now,
        ))
    }

    /// The computed status of `id`, for fixture preconditions.
    fn status_of(&self, id: &str) -> Status {
        self.built()
            .computed
            .node(id)
            .unwrap_or_else(|| panic!("no computed entry for {id}"))
            .status
    }
}

/// The board's answer, read leniently: a missing node is a quiet node.
struct Attn(HashMap<String, Vec<Reason>>);

impl Attn {
    fn of(&self, id: &str) -> Vec<Reason> {
        self.0.get(id).cloned().unwrap_or_default()
    }

    fn has(&self, id: &str, reason: Reason) -> bool {
        self.of(id).contains(&reason)
    }

    fn assert_carried_by(&self, ids: &[&str], reason: Reason) {
        for id in ids {
            assert!(
                self.has(id, reason),
                "{id} should carry {reason:?}, has {:?}",
                self.of(id)
            );
        }
    }

    fn assert_not_carried_by(&self, ids: &[&str], reason: Reason) {
        for id in ids {
            assert!(
                !self.has(id, reason),
                "{id} should not carry {reason:?}, has {:?}",
                self.of(id)
            );
        }
    }
}

fn pr_ref(number: u32) -> String {
    format!("owner/repo#{number}")
}

fn pr_url_of(number: u32) -> String {
    pr_url("owner/repo", number)
}

// ---------------------------------------------------------------------------
// L4c-1: a quiet node carries nothing, and every node has an entry
// ---------------------------------------------------------------------------

fn quiet_scenario() -> Scenario {
    Scenario::roots(
        &[N::root(), N::root_named("rb")],
        &[
            N::task("cx.a"),
            N::goal("cx.g"),
            N::task("cx.g.t"),
            N::task("cx.g.u"),
        ],
    )
    .sync(Sync::FirstSight)
}

#[test]
fn every_node_in_the_tree_has_an_attention_entry() {
    let scn = quiet_scenario();
    let attn = scn.attention();
    let tree = scn.world.tree();
    assert!(!tree.nodes().is_empty());
    for f in tree.nodes() {
        assert!(
            attn.0.contains_key(&f.node.node_id),
            "no attention entry for {}",
            f.node.node_id
        );
    }
}

#[test]
fn a_quiet_tree_has_no_reasons_on_any_node() {
    let scn = quiet_scenario();
    let b = scn.built();
    assert!(b.sync.drift.is_empty(), "fixture must be drift-free");
    let attn = scn.attention();
    for f in b.tree.nodes() {
        assert_eq!(attn.of(&f.node.node_id), vec![], "{}", f.node.node_id);
    }
}

// ---------------------------------------------------------------------------
// L4c-1: blocked_on_operator
// ---------------------------------------------------------------------------

#[test]
fn a_task_blocked_on_the_operator_carries_blocked_on_operator_and_so_do_its_ancestors() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").operator_blocked(),
        N::task("cx.g.u"),
    ]);
    assert_eq!(scn.status_of("cx.g.t"), Status::Blocked);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::BlockedOnOperator);
    attn.assert_not_carried_by(&["cx.g.u"], Reason::BlockedOnOperator);
}

#[test]
fn a_task_blocked_on_a_question_carries_blocked_on_operator() {
    let scn = Scenario::new(&[
        N::task("cx.t")
            .status("blocked")
            .blocked_on(&["question:q1"]),
        N::task("cx.u"),
    ]);
    assert_eq!(scn.status_of("cx.t"), Status::Blocked);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.t", "cx"], Reason::BlockedOnOperator);
    attn.assert_not_carried_by(&["cx.u"], Reason::BlockedOnOperator);
}

#[test]
fn a_goal_without_children_blocked_on_the_operator_carries_blocked_on_operator() {
    let scn = Scenario::root(N::root().operator_blocked(), &[]);
    scn.attention()
        .assert_carried_by(&["cx"], Reason::BlockedOnOperator);
}

#[test]
fn a_task_with_a_running_job_that_declares_the_operator_is_not_blocked_on_it() {
    let scn = Scenario::new(&[N::task("cx.t").blocked_on(&["operator"]).jobs(&["j1"])])
        .jobs(vec![jb("j1", JobState::Running, day(21, 9))]);
    assert_eq!(scn.status_of("cx.t"), Status::InProgress);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::BlockedOnOperator);
}

#[test]
fn a_task_that_declares_the_operator_and_has_no_job_is_blocked_on_it() {
    // The control for the running-job case above: without a job the declaration
    // stands, the task is computed blocked, and the reason appears.
    let scn = Scenario::new(&[N::task("cx.t").blocked_on(&["operator"])]);
    assert_eq!(scn.status_of("cx.t"), Status::Blocked);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::BlockedOnOperator);
}

#[test]
fn a_frame_run_needing_the_operator_on_a_descendant_flags_it_and_every_ancestor() {
    let scn = Scenario::new(&[N::goal("cx.g"), N::task("cx.g.t"), N::task("cx.a")])
        .run("cx.g.t", FrameRunState::NeedsOperator);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::BlockedOnOperator);
    attn.assert_not_carried_by(&["cx.a"], Reason::BlockedOnOperator);
}

#[test]
fn a_frame_run_needing_the_operator_does_not_flag_the_nodes_beneath_it() {
    let scn = Scenario::new(&[N::goal("cx.g"), N::task("cx.g.t")])
        .run("cx.g", FrameRunState::NeedsOperator);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g", "cx"], Reason::BlockedOnOperator);
    attn.assert_not_carried_by(&["cx.g.t"], Reason::BlockedOnOperator);
}

#[test]
fn a_frame_run_in_any_other_state_does_not_need_the_operator() {
    for state in [
        FrameRunState::Running,
        FrameRunState::Proposed,
        FrameRunState::Applied,
        FrameRunState::Failed,
    ] {
        let scn = Scenario::new(&[N::task("cx.t")]).run("cx.t", state);
        scn.attention()
            .assert_not_carried_by(&["cx.t", "cx"], Reason::BlockedOnOperator);
    }
}

// ---------------------------------------------------------------------------
// L4c-1: job_failed and job_awaiting
// ---------------------------------------------------------------------------

#[test]
fn a_task_whose_latest_job_failed_carries_job_failed_and_so_do_its_ancestors() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").jobs(&["j1"]),
        N::task("cx.g.u"),
    ])
    .jobs(vec![jb("j1", JobState::Failed, day(21, 9))]);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::JobFailed);
    attn.assert_not_carried_by(&["cx.g.u"], Reason::JobFailed);
    attn.assert_not_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::JobAwaiting);
}

#[test]
fn a_task_whose_latest_job_is_awaiting_carries_job_awaiting_and_so_do_its_ancestors() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").jobs(&["j1"]),
        N::task("cx.g.u"),
    ])
    .jobs(vec![jb("j1", JobState::Awaiting, day(21, 9))]);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::JobAwaiting);
    attn.assert_not_carried_by(&["cx.g.u"], Reason::JobAwaiting);
    attn.assert_not_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::JobFailed);
}

#[test]
fn an_earlier_failed_job_followed_by_a_later_succeeded_one_is_not_job_failed() {
    let scn = Scenario::new(&[N::task("cx.t").jobs(&["j1", "j2"])]).jobs(vec![
        jb("j1", JobState::Failed, day(20, 9)),
        jb("j2", JobState::Succeeded, day(21, 9)),
    ]);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::JobFailed);
}

#[test]
fn a_later_failed_job_after_a_succeeded_one_is_job_failed() {
    let scn = Scenario::new(&[N::task("cx.t").jobs(&["j1", "j2"])]).jobs(vec![
        jb("j1", JobState::Succeeded, day(20, 9)),
        jb("j2", JobState::Failed, day(21, 9)),
    ]);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::JobFailed);
}

#[test]
fn a_cancelled_job_after_a_failed_one_does_not_hide_the_failure() {
    let scn = Scenario::new(&[N::task("cx.t").jobs(&["j1", "j2"])]).jobs(vec![
        jb("j1", JobState::Failed, day(20, 9)),
        jb("j2", JobState::Cancelled, day(21, 9)),
    ]);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::JobFailed);
}

#[test]
fn a_framed_goals_own_linked_jobs_do_not_count_as_job_failed_or_awaiting() {
    for state in [JobState::Failed, JobState::Awaiting] {
        let scn = Scenario::new(&[N::goal("cx.g").jobs(&["j1"]), N::task("cx.g.t")])
            .jobs(vec![jb("j1", state, day(21, 9))]);
        let attn = scn.attention();
        for reason in [Reason::JobFailed, Reason::JobAwaiting] {
            attn.assert_not_carried_by(&["cx.g", "cx", "cx.g.t"], reason);
        }
    }
}

#[test]
fn a_goal_without_children_carries_job_failed_or_awaiting_from_its_own_linked_job() {
    for (state, reason) in [
        (JobState::Failed, Reason::JobFailed),
        (JobState::Awaiting, Reason::JobAwaiting),
    ] {
        let scn =
            Scenario::root(N::root().jobs(&["j1"]), &[]).jobs(vec![jb("j1", state, day(21, 9))]);
        scn.attention().assert_carried_by(&["cx"], reason);
    }
}

// ---------------------------------------------------------------------------
// L4c-1: unresolved_conflict
// ---------------------------------------------------------------------------

fn unresolved_count(scn: &Scenario, goal: &str) -> usize {
    conflicts(&scn.world.tree(), goal).unresolved
}

#[test]
fn a_goal_whose_children_conflict_carries_unresolved_conflict_and_so_do_its_ancestors() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.a").touches(&["src/shared.rs"]),
        N::task("cx.g.b").touches(&["src/shared.rs"]),
        N::goal("cx.h"),
        N::task("cx.h.c"),
    ]);
    assert_eq!(unresolved_count(&scn, "cx.g"), 1, "fixture has a conflict");
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g", "cx"], Reason::UnresolvedConflict);
    attn.assert_not_carried_by(
        &["cx.g.a", "cx.g.b", "cx.h", "cx.h.c"],
        Reason::UnresolvedConflict,
    );
}

#[test]
fn a_conflict_resolved_by_ordering_is_not_flagged() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.a").touches(&["src/shared.rs"]),
        N::task("cx.g.b")
            .touches(&["src/shared.rs"])
            .after(&["cx.g.a"]),
    ]);
    assert_eq!(unresolved_count(&scn, "cx.g"), 0, "fixture is resolved");
    scn.attention()
        .assert_not_carried_by(&["cx.g", "cx"], Reason::UnresolvedConflict);
}

// ---------------------------------------------------------------------------
// L5: open_join
// ---------------------------------------------------------------------------

#[test]
fn a_task_on_an_open_join_carries_open_join_and_so_do_its_ancestors() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.a").creates(&["PanelState"]),
        N::task("cx.g.other"),
        N::goal("cx.h"),
        N::goal("cx.h.i"),
        N::task("cx.h.i.b").creates(&["PanelState"]),
    ]);
    let attn = scn.attention();
    attn.assert_carried_by(
        &["cx.g.a", "cx.g", "cx.h.i.b", "cx.h.i", "cx.h", "cx"],
        Reason::OpenJoin,
    );
    attn.assert_not_carried_by(&["cx.g.other"], Reason::OpenJoin);
}

// ---------------------------------------------------------------------------
// L4c-1 and L4c-4: approach_changed_upstream
// ---------------------------------------------------------------------------

#[test]
fn a_node_whose_upstream_approach_was_committed_later_carries_approach_changed_upstream() {
    let a = N::task("cx.a");
    let b = N::task("cx.b").reads(&["cx.a"]);
    let scn = Scenario::new(&[a.clone(), b]);

    let before = scn.attention();
    before.assert_not_carried_by(&["cx.a", "cx.b"], Reason::ApproachChangedUpstream);

    // A's approach is re-committed after B committed to its own.
    scn.world.write(&a.committed("2026-12-10"));
    let after = scn.attention();
    after.assert_carried_by(&["cx.b"], Reason::ApproachChangedUpstream);
    after.assert_not_carried_by(&["cx.a"], Reason::ApproachChangedUpstream);
}

#[test]
fn an_upstream_approach_committed_at_the_same_time_or_earlier_is_not_a_change() {
    for upstream in ["2026-12-05", "2026-12-01"] {
        let scn = Scenario::new(&[
            N::task("cx.a").committed(upstream),
            N::task("cx.b").reads(&["cx.a"]).committed("2026-12-05"),
        ]);
        scn.attention()
            .assert_not_carried_by(&["cx.a", "cx.b"], Reason::ApproachChangedUpstream);
    }
}

#[test]
fn a_plain_date_compares_as_the_chicago_start_of_that_day_and_instants_compare_by_instant() {
    // (this node's committed_at, upstream committed_at, expected to carry)
    let cases = [
        // Chicago start of 2026-12-05 is 06:00:00Z.
        ("2026-12-05", "2026-12-05T05:59:59Z", false),
        ("2026-12-05", "2026-12-05T06:00:00Z", false),
        ("2026-12-05", "2026-12-05T06:00:01Z", true),
        // Instants in different offsets: this one is 16:00Z.
        ("2026-12-05T10:00:00-06:00", "2026-12-05T15:00:00Z", false),
        ("2026-12-05T10:00:00-06:00", "2026-12-05T16:00:00Z", false),
        ("2026-12-05T10:00:00-06:00", "2026-12-05T17:00:00Z", true),
        // An instant before a later date's Chicago start.
        ("2026-12-05T23:00:00-06:00", "2026-12-06", true),
        ("2026-12-05T23:00:00-06:00", "2026-12-05", false),
    ];
    for (own, upstream, expected) in cases {
        let scn = Scenario::new(&[
            N::task("cx.a").committed(upstream),
            N::task("cx.b").reads(&["cx.a"]).committed(own),
        ]);
        assert_eq!(
            scn.attention().has("cx.b", Reason::ApproachChangedUpstream),
            expected,
            "own {own}, upstream {upstream}"
        );
    }
}

#[test]
fn a_goal_carries_approach_changed_upstream_when_a_descendant_does() {
    let scn = Scenario::new(&[
        N::task("cx.a").committed("2026-12-10"),
        N::goal("cx.g"),
        N::task("cx.g.b").reads(&["cx.a"]),
        N::task("cx.g.c"),
    ]);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.b", "cx.g", "cx"], Reason::ApproachChangedUpstream);
    attn.assert_not_carried_by(&["cx.a", "cx.g.c"], Reason::ApproachChangedUpstream);
}

#[test]
fn ids_in_constraints_read_that_name_no_node_are_ignored() {
    let scn = Scenario::new(&[N::task("cx.b").reads(&["cx.ghost", "gone"])]);
    scn.attention()
        .assert_not_carried_by(&["cx.b", "cx"], Reason::ApproachChangedUpstream);
}

#[test]
fn a_node_reading_a_node_without_an_approach_never_carries_approach_changed_upstream() {
    // `cx.g` is a goal that has no approach, so it has no commit time.
    let scn = Scenario::new(&[N::goal("cx.g"), N::task("cx.b").reads(&["cx.g", "cx"])]);
    scn.attention()
        .assert_not_carried_by(&["cx.g", "cx.b", "cx"], Reason::ApproachChangedUpstream);
}

// ---------------------------------------------------------------------------
// L4c-2: stale
// ---------------------------------------------------------------------------

/// A task running on a job created at `created`.
fn running_task_since(created: DateTime<Utc>) -> Scenario {
    Scenario::new(&[N::task("cx.t").jobs(&["j1"])]).jobs(vec![jb("j1", JobState::Running, created)])
}

#[test]
fn an_in_progress_task_exactly_fourteen_days_after_its_last_activity_is_not_stale() {
    let scn = running_task_since(day(8, 12)).at(day(8, 12) + Duration::days(14));
    assert_eq!(scn.status_of("cx.t"), Status::InProgress);
    scn.attention()
        .assert_not_carried_by(&["cx.t"], Reason::Stale);
}

#[test]
fn an_in_progress_task_fourteen_days_and_a_second_after_its_last_activity_is_stale() {
    let scn =
        running_task_since(day(8, 12)).at(day(8, 12) + Duration::days(14) + Duration::seconds(1));
    assert_eq!(scn.status_of("cx.t"), Status::InProgress);
    scn.attention().assert_carried_by(&["cx.t"], Reason::Stale);
}

#[test]
fn staleness_follows_the_latest_job_timestamp_not_the_first() {
    // Started and finished long after it was created: the latest counts.
    let j = jb("j1", JobState::Running, day(1, 12)).started_at(day(20, 12));
    let scn = Scenario::new(&[N::task("cx.t").jobs(&["j1"])]).jobs(vec![j]);
    scn.attention()
        .assert_not_carried_by(&["cx.t"], Reason::Stale);
}

#[test]
fn an_in_progress_node_with_no_activity_goes_stale_fourteen_days_after_its_updated_date() {
    // Updated 2026-12-08, taken as the Chicago start of the day: 06:00:00Z.
    let start = utc(8, 6, 0, 0);
    let build =
        |now| Scenario::root(N::root().status("in-progress").updated("2026-12-08"), &[]).at(now);

    let on_the_line = build(start + Duration::days(14));
    assert_eq!(on_the_line.status_of("cx"), Status::InProgress);
    on_the_line
        .attention()
        .assert_not_carried_by(&["cx"], Reason::Stale);

    let past_it = build(start + Duration::days(14) + Duration::seconds(1));
    past_it
        .attention()
        .assert_carried_by(&["cx"], Reason::Stale);
}

#[test]
fn an_in_progress_node_with_no_activity_and_a_recent_updated_date_is_not_stale() {
    let scn = Scenario::root(N::root().status("in-progress").updated("2026-12-20"), &[]);
    scn.attention()
        .assert_not_carried_by(&["cx"], Reason::Stale);
}

#[test]
fn activity_decides_staleness_over_the_updated_date_when_there_is_activity() {
    // The file was touched yesterday, but the only job ran three weeks ago.
    let old_job = Scenario::new(&[N::task("cx.t").jobs(&["j1"]).updated("2026-12-21")])
        .jobs(vec![jb("j1", JobState::Running, day(1, 12))]);
    old_job
        .attention()
        .assert_carried_by(&["cx.t"], Reason::Stale);

    // The file is old, but a job started yesterday.
    let fresh_job = Scenario::new(&[N::task("cx.t").jobs(&["j1"]).updated("2026-11-01")])
        .jobs(vec![jb("j1", JobState::Running, day(21, 12))]);
    fresh_job
        .attention()
        .assert_not_carried_by(&["cx.t"], Reason::Stale);
}

#[test]
fn a_node_that_is_not_in_progress_is_never_stale() {
    // A ready goal, a done goal, and a blocked task with an old failed job.
    let ready = Scenario::root(N::root().updated("2026-10-01"), &[]);
    let done = Scenario::root(N::root().status("done").updated("2026-10-01"), &[]);
    let failed = Scenario::new(&[N::task("cx.t").jobs(&["j1"])]).jobs(vec![jb(
        "j1",
        JobState::Failed,
        day(1, 12),
    )]);
    assert_eq!(failed.status_of("cx.t"), Status::Blocked);
    for scn in [ready, done, failed] {
        let attn = scn.attention();
        let b = scn.built();
        for f in b.tree.nodes() {
            attn.assert_not_carried_by(&[f.node.node_id.as_str()], Reason::Stale);
        }
    }
}

#[test]
fn staleness_does_not_propagate_to_ancestors() {
    // `cx.g.old` has been running for three weeks; its sibling started
    // yesterday, so the goal and the root have recent activity.
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.old").jobs(&["j1"]),
        N::task("cx.g.new").jobs(&["j2"]),
    ])
    .jobs(vec![
        jb("j1", JobState::Running, day(1, 12)),
        jb("j2", JobState::Running, day(21, 12)),
    ]);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.old"], Reason::Stale);
    attn.assert_not_carried_by(&["cx.g.new", "cx.g", "cx"], Reason::Stale);
}

// ---------------------------------------------------------------------------
// L4c-1 and L4c-4: status_drift
// ---------------------------------------------------------------------------

#[test]
fn a_hand_edited_file_status_that_disagrees_with_the_computed_one_is_status_drift() {
    // Someone set `done` by hand; nothing has run, so the computed status is
    // `ready` and has not changed since it was last seen.
    let scn = Scenario::new(&[N::task("cx.t").status("done"), N::task("cx.u")]).sync(Sync::Held);
    assert_eq!(scn.status_of("cx.t"), Status::Ready);
    assert!(
        scn.built().sync.drift.contains("cx.t"),
        "fixture must drift"
    );
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.t", "cx"], Reason::StatusDrift);
    attn.assert_not_carried_by(&["cx.u"], Reason::StatusDrift);
}

#[test]
fn a_framed_goal_carries_status_drift_when_a_descendant_drifts() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").status("done"),
        N::task("cx.g.u"),
        N::task("cx.a"),
    ])
    .sync(Sync::Held);
    assert!(scn.built().sync.drift.contains("cx.g.t"));
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::StatusDrift);
    attn.assert_not_carried_by(&["cx.g.u", "cx.a"], Reason::StatusDrift);
}

#[test]
fn a_file_status_that_agrees_with_the_computed_one_is_not_status_drift() {
    let scn = quiet_scenario().sync(Sync::Held);
    assert!(scn.built().sync.drift.is_empty());
    let attn = scn.attention();
    for f in scn.built().tree.nodes() {
        attn.assert_not_carried_by(&[f.node.node_id.as_str()], Reason::StatusDrift);
    }
}

#[test]
fn a_done_or_abandoned_file_status_with_a_live_linked_job_is_status_drift() {
    for file_status in ["done", "abandoned"] {
        for state in [
            JobState::Queued,
            JobState::Ready,
            JobState::Running,
            JobState::Awaiting,
        ] {
            let scn = Scenario::new(&[N::task("cx.t").status(file_status).jobs(&["j1"])])
                .jobs(vec![jb("j1", state, day(21, 9))]);
            let attn = scn.attention();
            assert!(
                attn.has("cx.t", Reason::StatusDrift),
                "file {file_status}, job {state:?}"
            );
            assert!(
                attn.has("cx", Reason::StatusDrift),
                "the root carries it too (file {file_status}, job {state:?})"
            );
        }
    }
}

#[test]
fn a_done_file_status_with_only_a_finished_job_is_not_status_drift() {
    for state in [JobState::Succeeded, JobState::Failed, JobState::Cancelled] {
        let scn = Scenario::new(&[N::task("cx.t").status("done").jobs(&["j1"])]).jobs(vec![jb(
            "j1",
            state,
            day(21, 9),
        )]);
        scn.attention()
            .assert_not_carried_by(&["cx.t", "cx"], Reason::StatusDrift);
    }
}

#[test]
fn a_file_status_that_merely_lags_a_running_job_is_not_status_drift() {
    for file_status in ["ready", "in-progress"] {
        let scn = Scenario::new(&[N::task("cx.t").status(file_status).jobs(&["j1"])])
            .jobs(vec![jb("j1", JobState::Running, day(21, 9))]);
        scn.attention()
            .assert_not_carried_by(&["cx.t", "cx"], Reason::StatusDrift);
    }
}

#[test]
fn a_framed_goal_with_a_job_that_names_it_on_a_node_line_is_status_drift() {
    let scn = Scenario::new(&[N::goal("cx.g"), N::task("cx.g.t"), N::task("cx.a")]).jobs(vec![jb(
        "j1",
        JobState::Running,
        day(21, 9),
    )
    .names_nodes(&["cx.g"])]);
    let b = scn.built();
    assert_eq!(
        b.links.job_description_targets_with_children,
        vec!["j1".to_string()],
        "fixture: the job targets a framed goal"
    );
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g", "cx"], Reason::StatusDrift);
    attn.assert_not_carried_by(&["cx.g.t", "cx.a"], Reason::StatusDrift);
}

#[test]
fn a_job_that_names_a_task_or_a_goal_without_children_on_a_node_line_is_not_status_drift() {
    let task =
        Scenario::new(&[N::task("cx.t")]).jobs(vec![
            jb("j1", JobState::Running, day(21, 9)).names_nodes(&["cx.t"])
        ]);
    let childless_root =
        Scenario::root(N::root(), &[]).jobs(vec![
            jb("j1", JobState::Running, day(21, 9)).names_nodes(&["cx"])
        ]);
    for scn in [task, childless_root] {
        assert!(scn
            .built()
            .links
            .job_description_targets_with_children
            .is_empty());
        let b = scn.built();
        let attn = scn.attention();
        for f in b.tree.nodes() {
            attn.assert_not_carried_by(&[f.node.node_id.as_str()], Reason::StatusDrift);
        }
    }
}

// ---------------------------------------------------------------------------
// L4c-3: ready_to_ship
// ---------------------------------------------------------------------------

/// A root without children, in progress by its file, with one merged PR.
fn shippable_root() -> N {
    N::root().status("in-progress").prs(&[&pr_ref(1)])
}

fn merged_pr_host(jobs: Vec<JobFacts>) -> FakeSources {
    host(jobs).with_pr(pr_facts(&pr_url_of(1), PrStatus::Merged))
}

#[test]
fn an_unframed_root_in_progress_with_a_merged_pr_and_nothing_live_is_ready_to_ship() {
    let scn = Scenario::root(shippable_root(), &[]).host(merged_pr_host(vec![]));
    scn.attention()
        .assert_carried_by(&["cx"], Reason::ReadyToShip);
}

#[test]
fn an_unframed_root_still_ships_when_its_only_job_has_finished() {
    for state in [JobState::Succeeded, JobState::Failed, JobState::Cancelled] {
        let scn = Scenario::root(shippable_root().jobs(&["j1"]), &[])
            .host(merged_pr_host(vec![jb("j1", state, day(21, 9))]));
        assert!(
            scn.attention().has("cx", Reason::ReadyToShip),
            "job {state:?}"
        );
    }
}

#[test]
fn a_framed_goal_is_never_ready_to_ship_even_with_a_merged_pr() {
    let scn = Scenario::root(shippable_root(), &[N::task("cx.t")]).host(merged_pr_host(vec![]));
    scn.attention()
        .assert_not_carried_by(&["cx", "cx.t"], Reason::ReadyToShip);
}

#[test]
fn a_root_with_an_open_pr_is_not_ready_to_ship() {
    let scn = Scenario::root(
        N::root()
            .status("in-progress")
            .prs(&[&pr_ref(1), &pr_ref(2)]),
        &[],
    )
    .host(merged_pr_host(vec![]).with_pr(pr_facts(&pr_url_of(2), PrStatus::Open)));
    scn.attention()
        .assert_not_carried_by(&["cx"], Reason::ReadyToShip);
}

#[test]
fn a_root_with_a_live_job_is_not_ready_to_ship() {
    for state in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let scn = Scenario::root(shippable_root().jobs(&["j1"]), &[])
            .host(merged_pr_host(vec![jb("j1", state, day(21, 9))]));
        assert!(
            !scn.attention().has("cx", Reason::ReadyToShip),
            "job {state:?}"
        );
    }
}

#[test]
fn a_root_whose_file_status_is_not_in_progress_is_not_ready_to_ship() {
    for file_status in ["ready", "done", "abandoned"] {
        let scn = Scenario::root(N::root().status(file_status).prs(&[&pr_ref(1)]), &[])
            .host(merged_pr_host(vec![]));
        assert!(
            !scn.attention().has("cx", Reason::ReadyToShip),
            "file status {file_status}"
        );
    }
}

#[test]
fn a_root_without_a_merged_pr_is_not_ready_to_ship() {
    let no_pr = Scenario::root(N::root().status("in-progress"), &[]);
    let open_only = Scenario::root(shippable_root(), &[])
        .host(FakeSources::new().with_pr(pr_facts(&pr_url_of(1), PrStatus::Open)));
    let closed_only = Scenario::root(shippable_root(), &[])
        .host(FakeSources::new().with_pr(pr_facts(&pr_url_of(1), PrStatus::Closed)));
    for (what, scn) in [
        ("no PR", no_pr),
        ("open PR only", open_only),
        ("closed PR only", closed_only),
    ] {
        assert!(!scn.attention().has("cx", Reason::ReadyToShip), "{what}");
    }
}

#[test]
fn a_node_that_is_not_a_root_is_never_ready_to_ship() {
    let scn = Scenario::new(&[
        N::goal("cx.g").status("in-progress").prs(&[&pr_ref(1)]),
        N::task("cx.t").status("in-progress").prs(&[&pr_ref(1)]),
    ])
    .host(merged_pr_host(vec![]));
    scn.attention()
        .assert_not_carried_by(&["cx", "cx.g", "cx.t"], Reason::ReadyToShip);
}

// ---------------------------------------------------------------------------
// L4c-1: auto_decided
// ---------------------------------------------------------------------------

#[test]
fn a_pick_decided_when_the_approach_was_committed_marks_the_node_auto_decided() {
    let scn = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05")
        .picks(&["2026-12-05"])]);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::AutoDecided);
}

#[test]
fn a_pick_decided_after_the_approach_was_committed_marks_the_node_auto_decided() {
    let scn = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05")
        .picks(&["2026-12-07"])]);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::AutoDecided);
}

#[test]
fn a_pick_decided_before_the_approach_was_committed_does_not_mark_the_node_auto_decided() {
    let scn = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05")
        .picks(&["2026-12-04"])]);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::AutoDecided);
}

#[test]
fn one_pick_at_or_after_the_commit_is_enough_among_several() {
    let scn = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05")
        .picks(&["2026-12-01", "2026-12-06"])]);
    scn.attention()
        .assert_carried_by(&["cx.t"], Reason::AutoDecided);
}

#[test]
fn picks_compare_by_instant_against_the_commit_time() {
    let early = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05T10:00:00Z")
        .picks(&["2026-12-05T09:59:59Z"])]);
    early
        .attention()
        .assert_not_carried_by(&["cx.t"], Reason::AutoDecided);
    let equal = Scenario::new(&[N::task("cx.t")
        .committed("2026-12-05T10:00:00Z")
        .picks(&["2026-12-05T04:00:00-06:00"])]);
    equal
        .attention()
        .assert_carried_by(&["cx.t"], Reason::AutoDecided);
}

#[test]
fn a_node_with_no_picks_is_not_auto_decided() {
    let scn = Scenario::new(&[N::task("cx.t")]);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::AutoDecided);
}

#[test]
fn a_goal_carries_auto_decided_when_a_descendant_does() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").picks(&["2026-12-06"]),
        N::task("cx.g.u"),
        N::task("cx.a"),
    ]);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::AutoDecided);
    attn.assert_not_carried_by(&["cx.g.u", "cx.a"], Reason::AutoDecided);
}

// ---------------------------------------------------------------------------
// L4c-3: epoch_superseded
// ---------------------------------------------------------------------------

#[test]
fn a_node_from_an_older_epoch_than_its_root_carries_epoch_superseded() {
    let scn = Scenario::new(&[N::task("cx.t").epoch(1)]).epoch("cx", 2);
    scn.attention()
        .assert_carried_by(&["cx.t", "cx"], Reason::EpochSuperseded);
}

#[test]
fn a_node_from_the_roots_current_or_a_newer_epoch_is_not_superseded() {
    for node_epoch in [2, 3] {
        let scn = Scenario::new(&[N::task("cx.t").epoch(node_epoch)]).epoch("cx", 2);
        scn.attention()
            .assert_not_carried_by(&["cx.t", "cx"], Reason::EpochSuperseded);
    }
}

#[test]
fn a_root_with_no_epoch_entry_counts_as_epoch_zero() {
    let scn = Scenario::new(&[N::task("cx.t").epoch(0)]);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::EpochSuperseded);
}

#[test]
fn a_node_with_no_lineage_is_never_epoch_superseded() {
    let scn = Scenario::new(&[N::task("cx.t")]).epoch("cx", 5);
    scn.attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::EpochSuperseded);
}

#[test]
fn a_goal_carries_epoch_superseded_when_a_descendant_does() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").epoch(1),
        N::task("cx.g.u"),
        N::task("cx.a").epoch(4),
    ])
    .epoch("cx", 4);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::EpochSuperseded);
    attn.assert_not_carried_by(&["cx.g.u", "cx.a"], Reason::EpochSuperseded);
}

#[test]
fn each_node_is_compared_with_the_epoch_of_its_own_root() {
    let scn = Scenario::roots(
        &[N::root(), N::root_named("rb")],
        &[N::task("cx.t").epoch(1), N::task("rb.t").epoch(1)],
    )
    .epoch("cx", 3)
    .epoch("rb", 0);
    let attn = scn.attention();
    attn.assert_carried_by(&["cx.t", "cx"], Reason::EpochSuperseded);
    attn.assert_not_carried_by(&["rb.t", "rb"], Reason::EpochSuperseded);
}

// ---------------------------------------------------------------------------
// L4c-1: several reasons at once
// ---------------------------------------------------------------------------

#[test]
fn a_node_with_several_reasons_lists_each_once_in_declaration_order() {
    // `cx.t` is blocked on the operator, its job failed, it reads an approach
    // committed after its own, its file disagrees with the computed status, it
    // carries an auto-decided pick, and it is from a superseded epoch.
    let scn = Scenario::new(&[
        N::task("cx.a").committed("2026-12-10"),
        N::task("cx.t")
            .blocked_on(&["operator"])
            .jobs(&["j1"])
            .reads(&["cx.a"])
            .picks(&["2026-12-06"])
            .epoch(0),
    ])
    .jobs(vec![jb("j1", JobState::Failed, day(21, 9))])
    .epoch("cx", 1)
    .sync(Sync::Held);
    assert_eq!(scn.status_of("cx.t"), Status::Blocked);
    assert!(
        scn.built().sync.drift.contains("cx.t"),
        "fixture must drift"
    );
    assert_eq!(
        scn.attention().of("cx.t"),
        vec![
            Reason::BlockedOnOperator,
            Reason::JobFailed,
            Reason::ApproachChangedUpstream,
            Reason::StatusDrift,
            Reason::AutoDecided,
            Reason::EpochSuperseded,
        ]
    );
}

#[test]
fn a_goal_that_inherits_reasons_from_several_descendants_lists_each_once_in_order() {
    let scn = Scenario::new(&[
        N::goal("cx.g"),
        N::task("cx.g.a").epoch(0),
        N::task("cx.g.b").picks(&["2026-12-06"]),
        N::task("cx.g.c").operator_blocked(),
        N::task("cx.g.d").jobs(&["j1"]),
    ])
    .jobs(vec![jb("j1", JobState::Awaiting, day(21, 9))])
    .epoch("cx", 1);
    let expected = vec![
        Reason::BlockedOnOperator,
        Reason::JobAwaiting,
        Reason::AutoDecided,
        Reason::EpochSuperseded,
    ];
    let attn = scn.attention();
    assert_eq!(attn.of("cx.g"), expected);
    assert_eq!(attn.of("cx"), expected);
}

// ---------------------------------------------------------------------------
// L4c-6: filters
// ---------------------------------------------------------------------------

/// A mixed tree. Computed statuses:
///
/// - `ra` (high, tag `alpha`): framed goal, `in-progress` (one child is done)
///   - `ra.t1` ready task, `ra.t2` done task, `ra.t3` abandoned task,
///     `ra.t4` ready task
/// - `rb` (low, tag `beta`): goal without children, `in-progress`
/// - `rc` (no priority, tag `alpha`): goal without children, `done`
/// - `rd` (medium): goal without children, `ready`
fn filter_scenario() -> Scenario {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("high").tags(&["alpha"]),
            N::root_named("rb")
                .status("in-progress")
                .priority("low")
                .tags(&["beta"]),
            N::root_named("rc").status("done").tags(&["alpha"]),
            N::root_named("rd").priority("medium"),
        ],
        &[
            N::task("ra.t1"),
            N::task("ra.t2").jobs(&["j-done"]),
            N::task("ra.t3").status("abandoned"),
            N::task("ra.t4"),
        ],
    )
    .jobs(vec![jb("j-done", JobState::Succeeded, day(20, 9))]);
    let b = scn.built();
    let expected = [
        ("ra", Status::InProgress),
        ("ra.t1", Status::Ready),
        ("ra.t2", Status::Done),
        ("ra.t3", Status::Abandoned),
        ("ra.t4", Status::Ready),
        ("rb", Status::InProgress),
        ("rc", Status::Done),
        ("rd", Status::Ready),
    ];
    for (id, status) in expected {
        assert_eq!(b.computed.node(id).unwrap().status, status, "fixture {id}");
    }
    scn
}

/// The ids (sorted) of every node in the tree `filters` keeps, given the
/// attention `reasons` of some nodes (the rest are quiet).
fn kept(scn: &Scenario, filters: &Filters, reasons: &[(&str, &[Reason])]) -> Vec<String> {
    let b = scn.built();
    let mut out: Vec<String> = b
        .tree
        .nodes()
        .iter()
        .filter(|f| {
            let id = f.node.node_id.as_str();
            let attn: &[Reason] = reasons
                .iter()
                .find(|(r, _)| *r == id)
                .map_or(&[], |(_, rs)| *rs);
            matches(filters, &f.node, b.computed.node(id).unwrap(), attn)
        })
        .map(|f| f.node.node_id.clone())
        .collect();
    out.sort();
    out
}

fn ids(items: &[&str]) -> Vec<String> {
    let mut v = sv(items);
    v.sort();
    v
}

#[test]
fn the_default_filters_are_roots_only_nested_and_otherwise_unset() {
    let f = Filters::default();
    assert_eq!(f.status, Vec::<Status>::new());
    assert_eq!(f.grain, None);
    assert_eq!(f.tag, None);
    assert_eq!(f.priority, Vec::<Priority>::new());
    assert_eq!(f.blocked_on_operator, None);
    assert!(!f.include_closed);
    assert_eq!(f.depth, Depth::N(0));
    assert!(!f.flat);
}

#[test]
fn the_default_filters_keep_open_nodes_and_drop_done_and_abandoned_ones() {
    let scn = filter_scenario();
    assert_eq!(
        kept(&scn, &Filters::default(), &[]),
        ids(&["ra", "ra.t1", "ra.t4", "rb", "rd"])
    );
}

#[test]
fn include_closed_adds_done_and_abandoned_nodes() {
    let scn = filter_scenario();
    let f = Filters {
        include_closed: true,
        ..Filters::default()
    };
    assert_eq!(
        kept(&scn, &f, &[]),
        ids(&["ra", "ra.t1", "ra.t2", "ra.t3", "ra.t4", "rb", "rc", "rd"])
    );
}

#[test]
fn a_status_filter_matches_the_computed_status_of_the_node() {
    let scn = filter_scenario();
    let ready = Filters {
        status: vec![Status::Ready],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &ready, &[]), ids(&["ra.t1", "ra.t4", "rd"]));

    let several = Filters {
        status: vec![Status::Ready, Status::InProgress],
        ..Filters::default()
    };
    assert_eq!(
        kept(&scn, &several, &[]),
        ids(&["ra", "ra.t1", "ra.t4", "rb", "rd"])
    );
}

#[test]
fn a_status_filter_is_checked_against_computed_status_not_the_file_status() {
    // `ra` is declared `ready` in its file but is computed `in-progress`.
    let scn = filter_scenario();
    let f = Filters {
        status: vec![Status::InProgress],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &f, &[]), ids(&["ra", "rb"]));
}

#[test]
fn a_status_filter_naming_done_keeps_nothing_unless_closed_nodes_are_included() {
    let scn = filter_scenario();
    let without = Filters {
        status: vec![Status::Done],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &without, &[]), Vec::<String>::new());

    let with = Filters {
        status: vec![Status::Done],
        include_closed: true,
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &with, &[]), ids(&["ra.t2", "rc"]));
}

#[test]
fn a_grain_filter_keeps_only_that_grain() {
    let scn = filter_scenario();
    let tasks = Filters {
        grain: Some(Grain::Task),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &tasks, &[]), ids(&["ra.t1", "ra.t4"]));

    let goals = Filters {
        grain: Some(Grain::Goal),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &goals, &[]), ids(&["ra", "rb", "rd"]));
}

#[test]
fn a_tag_filter_keeps_nodes_that_have_exactly_that_tag() {
    let scn = filter_scenario();
    let alpha = Filters {
        tag: Some("alpha".to_string()),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &alpha, &[]), ids(&["ra"]));

    let alpha_closed = Filters {
        include_closed: true,
        ..alpha.clone()
    };
    assert_eq!(kept(&scn, &alpha_closed, &[]), ids(&["ra", "rc"]));

    let partial = Filters {
        tag: Some("alph".to_string()),
        include_closed: true,
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &partial, &[]), Vec::<String>::new());
}

#[test]
fn a_priority_filter_keeps_nodes_whose_own_priority_is_listed() {
    let scn = filter_scenario();
    let high = Filters {
        priority: vec![Priority::High],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &high, &[]), ids(&["ra"]));

    let high_or_low = Filters {
        priority: vec![Priority::High, Priority::Low],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &high_or_low, &[]), ids(&["ra", "rb"]));

    let someday = Filters {
        priority: vec![Priority::Someday],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &someday, &[]), Vec::<String>::new());
}

#[test]
fn a_node_with_no_priority_never_matches_a_non_empty_priority_filter() {
    // `ra.t1` and the closed, unprioritised `rc` have none.
    let scn = filter_scenario();
    let every_priority = Filters {
        priority: vec![
            Priority::High,
            Priority::Medium,
            Priority::Low,
            Priority::Someday,
        ],
        include_closed: true,
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &every_priority, &[]), ids(&["ra", "rb", "rd"]));
}

#[test]
fn the_blocked_on_operator_filter_follows_the_attention_reason() {
    let scn = filter_scenario();
    let asking: &[(&str, &[Reason])] = &[
        ("rb", &[Reason::Stale, Reason::BlockedOnOperator]),
        ("ra", &[Reason::JobFailed]),
    ];

    let blocked = Filters {
        blocked_on_operator: Some(true),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &blocked, asking), ids(&["rb"]));

    let not_blocked = Filters {
        blocked_on_operator: Some(false),
        ..Filters::default()
    };
    assert_eq!(
        kept(&scn, &not_blocked, asking),
        ids(&["ra", "ra.t1", "ra.t4", "rd"])
    );

    let unset = Filters::default();
    assert_eq!(
        kept(&scn, &unset, asking),
        ids(&["ra", "ra.t1", "ra.t4", "rb", "rd"])
    );
}

#[test]
fn filters_combine_with_and() {
    let scn = filter_scenario();

    // `ra` is in progress but high; `rb` is in progress and low.
    let in_progress_low = Filters {
        status: vec![Status::InProgress],
        priority: vec![Priority::Low],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &in_progress_low, &[]), ids(&["rb"]));

    // `ra.t1` is ready but has no priority; `rd` is ready and medium.
    let ready_medium = Filters {
        status: vec![Status::Ready],
        priority: vec![Priority::Medium],
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &ready_medium, &[]), ids(&["rd"]));

    // Tasks carry no tags (roots only), so no task passes both.
    let task_tagged = Filters {
        grain: Some(Grain::Task),
        tag: Some("alpha".to_string()),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &task_tagged, &[]), Vec::<String>::new());

    // Passes grain, tag and closedness, fails the operator requirement.
    let alpha_goal_blocked = Filters {
        grain: Some(Grain::Goal),
        tag: Some("alpha".to_string()),
        blocked_on_operator: Some(true),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &alpha_goal_blocked, &[]), Vec::<String>::new());
    assert_eq!(
        kept(
            &scn,
            &alpha_goal_blocked,
            &[("ra", &[Reason::BlockedOnOperator])]
        ),
        ids(&["ra"])
    );
}

#[test]
fn closed_nodes_stay_out_even_when_every_other_filter_passes() {
    let scn = filter_scenario();
    let f = Filters {
        status: vec![Status::Done],
        grain: Some(Grain::Goal),
        tag: Some("alpha".to_string()),
        ..Filters::default()
    };
    assert_eq!(kept(&scn, &f, &[]), Vec::<String>::new());
    let with_closed = Filters {
        include_closed: true,
        ..f
    };
    assert_eq!(kept(&scn, &with_closed, &[]), ids(&["rc"]));
}

#[test]
fn a_flat_list_of_ready_tasks_matches_ready_tasks_and_no_goal() {
    let scn = filter_scenario();
    let f = Filters {
        flat: true,
        grain: Some(Grain::Task),
        status: vec![Status::Ready],
        ..Filters::default()
    };
    // `rd` is a ready goal and `ra` a goal with ready tasks: neither matches.
    assert_eq!(kept(&scn, &f, &[]), ids(&["ra.t1", "ra.t4"]));
}

#[test]
fn depth_and_flat_do_not_change_which_nodes_match() {
    let scn = filter_scenario();
    let base = kept(&scn, &Filters::default(), &[]);
    for depth in [Depth::N(0), Depth::N(1), Depth::N(5), Depth::All] {
        for flat in [false, true] {
            let f = Filters {
                depth,
                flat,
                ..Filters::default()
            };
            assert_eq!(kept(&scn, &f, &[]), base, "depth {depth:?}, flat {flat}");
        }
    }
}

// ---------------------------------------------------------------------------
// L4c-5: ordering
// ---------------------------------------------------------------------------

/// `input` ordered by the board, given the attention `reasons` of some nodes.
fn ordered(scn: &Scenario, input: &[&str], reasons: &[(&str, &[Reason])]) -> Vec<String> {
    let b = scn.built();
    let attn: HashMap<String, Vec<Reason>> = reasons
        .iter()
        .map(|(id, rs)| (id.to_string(), rs.to_vec()))
        .collect();
    let mut list = sv(input);
    order(&mut list, &b.tree, &b.computed, &attn);
    list
}

fn assert_same_ids(input: &[&str], output: &[String]) {
    let mut want = sv(input);
    want.sort();
    let mut got = output.to_vec();
    got.sort();
    assert_eq!(got, want, "every id appears exactly once");
}

fn position(list: &[String], id: &str) -> usize {
    list.iter()
        .position(|x| x == id)
        .unwrap_or_else(|| panic!("{id} is missing from {list:?}"))
}

#[test]
fn roots_are_ordered_by_priority_high_medium_low_someday_then_none() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("high"),
            N::root_named("rb").priority("medium"),
            N::root_named("rc").priority("low"),
            N::root_named("rd").priority("someday"),
            N::root_named("re"),
        ],
        &[],
    );
    assert_eq!(
        ordered(&scn, &["re", "rd", "rb", "rc", "ra"], &[]),
        sv(&["ra", "rb", "rc", "rd", "re"])
    );
}

#[test]
fn nodes_of_equal_priority_are_ordered_by_latest_activity_first_and_none_last() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").jobs(&["j1"]),
            N::root_named("rb").jobs(&["j2"]),
            N::root_named("rc"),
        ],
        &[],
    )
    .jobs(vec![
        jb("j1", JobState::Succeeded, day(10, 12)),
        jb("j2", JobState::Succeeded, day(15, 12)),
    ]);
    assert_eq!(
        ordered(&scn, &["rc", "ra", "rb"], &[]),
        sv(&["rb", "ra", "rc"])
    );
}

#[test]
fn a_nodes_latest_activity_is_the_latest_timestamp_among_its_jobs() {
    // `ra` was created early but finished last.
    let scn = Scenario::roots(
        &[
            N::root_named("ra").jobs(&["j1"]),
            N::root_named("rb").jobs(&["j2"]),
        ],
        &[],
    )
    .jobs(vec![
        jb("j1", JobState::Succeeded, day(2, 12)).finished_at(day(20, 12)),
        jb("j2", JobState::Succeeded, day(15, 12)),
    ]);
    assert_eq!(ordered(&scn, &["rb", "ra"], &[]), sv(&["ra", "rb"]));
}

#[test]
fn a_node_blocked_on_the_operator_comes_before_a_higher_priority_one() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("high"),
            N::root_named("rb").priority("low"),
        ],
        &[],
    );
    let asking: &[(&str, &[Reason])] = &[("rb", &[Reason::BlockedOnOperator])];
    assert_eq!(ordered(&scn, &["ra", "rb"], asking), sv(&["rb", "ra"]));
}

#[test]
fn only_the_blocked_on_operator_reason_lifts_a_node_ahead_of_priority() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("high"),
            N::root_named("rb").priority("low"),
        ],
        &[],
    );
    let others: &[(&str, &[Reason])] = &[(
        "rb",
        &[
            Reason::JobFailed,
            Reason::JobAwaiting,
            Reason::UnresolvedConflict,
            Reason::Stale,
            Reason::StatusDrift,
        ],
    )];
    assert_eq!(ordered(&scn, &["rb", "ra"], others), sv(&["ra", "rb"]));
}

#[test]
fn among_nodes_blocked_on_the_operator_priority_then_activity_decide() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("low").jobs(&["j1"]),
            N::root_named("rb").priority("high"),
            N::root_named("rc").priority("low").jobs(&["j2"]),
        ],
        &[],
    )
    .jobs(vec![
        jb("j1", JobState::Succeeded, day(5, 12)),
        jb("j2", JobState::Succeeded, day(15, 12)),
    ]);
    let all_asking: &[(&str, &[Reason])] = &[
        ("ra", &[Reason::BlockedOnOperator]),
        ("rb", &[Reason::BlockedOnOperator]),
        ("rc", &[Reason::BlockedOnOperator]),
    ];
    assert_eq!(
        ordered(&scn, &["ra", "rc", "rb"], all_asking),
        sv(&["rb", "rc", "ra"])
    );
}

#[test]
fn priority_outranks_recent_activity() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra").priority("high").jobs(&["j1"]),
            N::root_named("rb").priority("medium").jobs(&["j2"]),
        ],
        &[],
    )
    .jobs(vec![
        jb("j1", JobState::Succeeded, day(2, 12)),
        jb("j2", JobState::Succeeded, day(20, 12)),
    ]);
    assert_eq!(ordered(&scn, &["rb", "ra"], &[]), sv(&["ra", "rb"]));
}

#[test]
fn nodes_that_tie_on_every_key_keep_the_order_they_were_given() {
    let scn = Scenario::roots(
        &[
            N::root_named("ra"),
            N::root_named("rb"),
            N::root_named("rc"),
        ],
        &[],
    );
    assert_eq!(
        ordered(&scn, &["rc", "ra", "rb"], &[]),
        sv(&["rc", "ra", "rb"])
    );
    assert_eq!(
        ordered(&scn, &["rb", "rc", "ra"], &[]),
        sv(&["rb", "rc", "ra"])
    );
}

#[test]
fn a_node_never_precedes_a_sibling_it_comes_after_even_when_its_activity_is_newer() {
    let scn = Scenario::new(&[
        N::task("cx.a"),
        N::task("cx.b").after(&["cx.a"]).jobs(&["j1"]),
    ])
    .jobs(vec![jb("j1", JobState::Running, day(21, 12))]);
    // By activity alone `cx.b` would come first.
    assert_eq!(ordered(&scn, &["cx.b", "cx.a"], &[]), sv(&["cx.a", "cx.b"]));
    assert_eq!(ordered(&scn, &["cx.a", "cx.b"], &[]), sv(&["cx.a", "cx.b"]));
}

#[test]
fn a_node_waiting_on_a_sibling_stays_behind_it_even_when_it_is_blocked_on_the_operator() {
    let scn = Scenario::new(&[N::task("cx.a"), N::task("cx.b").after(&["cx.a"])]);
    let asking: &[(&str, &[Reason])] = &[("cx.b", &[Reason::BlockedOnOperator])];
    assert_eq!(
        ordered(&scn, &["cx.b", "cx.a"], asking),
        sv(&["cx.a", "cx.b"])
    );
}

#[test]
fn a_chain_of_after_constraints_is_respected_end_to_end() {
    // Activity alone would give c, b, a.
    let scn = Scenario::new(&[
        N::task("cx.a"),
        N::task("cx.b").after(&["cx.a"]).jobs(&["j1"]),
        N::task("cx.c").after(&["cx.b"]).jobs(&["j2"]),
    ])
    .jobs(vec![
        jb("j1", JobState::Running, day(15, 12)),
        jb("j2", JobState::Running, day(20, 12)),
    ]);
    assert_eq!(
        ordered(&scn, &["cx.c", "cx.b", "cx.a"], &[]),
        sv(&["cx.a", "cx.b", "cx.c"])
    );
}

#[test]
fn an_after_constraint_leaves_unrelated_nodes_in_the_list() {
    let scn = Scenario::new(&[
        N::task("cx.a"),
        N::task("cx.b").after(&["cx.a"]).jobs(&["j1"]),
        N::task("cx.y").jobs(&["j2"]),
    ])
    .jobs(vec![
        jb("j1", JobState::Running, day(20, 12)),
        jb("j2", JobState::Running, day(10, 12)),
    ]);
    let input = ["cx.b", "cx.y", "cx.a"];
    let out = ordered(&scn, &input, &[]);
    assert_same_ids(&input, &out);
    assert!(position(&out, "cx.a") < position(&out, "cx.b"), "{out:?}");
}

#[test]
fn an_after_constraint_on_a_node_that_is_not_in_the_list_is_ignored() {
    let scn = Scenario::new(&[
        N::task("cx.a"),
        N::task("cx.b").after(&["cx.a"]).jobs(&["j1"]),
        N::task("cx.c").jobs(&["j2"]),
    ])
    .jobs(vec![
        jb("j1", JobState::Running, day(20, 12)),
        jb("j2", JobState::Running, day(10, 12)),
    ]);
    // `cx.a` is not listed: `cx.b` (newest) leads.
    assert_eq!(ordered(&scn, &["cx.c", "cx.b"], &[]), sv(&["cx.b", "cx.c"]));
}

#[test]
fn an_after_constraint_on_a_node_that_is_not_a_sibling_is_ignored() {
    // `cx.g.t` names `cx.a` in `after`, but `cx.a` sits one level up.
    let scn = Scenario::new(&[
        N::task("cx.a").jobs(&["j1"]),
        N::goal("cx.g"),
        N::task("cx.g.t").after(&["cx.a"]).jobs(&["j2"]),
    ])
    .jobs(vec![
        jb("j1", JobState::Running, day(10, 12)),
        jb("j2", JobState::Running, day(20, 12)),
    ]);
    assert_eq!(
        ordered(&scn, &["cx.a", "cx.g.t"], &[]),
        sv(&["cx.g.t", "cx.a"])
    );
}

#[test]
fn an_after_cycle_neither_hangs_nor_loses_nodes() {
    let scn = Scenario::new(&[
        N::task("cx.a").after(&["cx.b"]),
        N::task("cx.b").after(&["cx.a"]),
        N::task("cx.c").after(&["cx.c"]),
    ]);
    for input in [
        ["cx.a", "cx.b", "cx.c"],
        ["cx.c", "cx.b", "cx.a"],
        ["cx.b", "cx.c", "cx.a"],
    ] {
        let out = ordered(&scn, &input, &[]);
        assert_same_ids(&input, &out);
    }
}

#[test]
fn ids_that_are_not_in_the_tree_are_kept_and_do_not_panic() {
    let scn = Scenario::roots(
        &[N::root_named("ra").priority("high"), N::root_named("rb")],
        &[],
    );
    let input = ["ghost", "rb", "ra", "ghost-too"];
    let out = ordered(&scn, &input, &[("ghost", &[Reason::BlockedOnOperator])]);
    assert_same_ids(&input, &out);
    assert!(position(&out, "ra") < position(&out, "rb"), "{out:?}");
}

#[test]
fn ordering_an_empty_list_or_a_single_node_is_a_no_op() {
    let scn = Scenario::roots(&[N::root_named("ra")], &[]);
    assert_eq!(ordered(&scn, &[], &[]), Vec::<String>::new());
    assert_eq!(ordered(&scn, &["ra"], &[]), sv(&["ra"]));
}

// ---------------------------------------------------------------------------
// Merged, but not on the default branch
// ---------------------------------------------------------------------------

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

/// `cx.g.t`, whose succeeded job's PR merged and `landed` so.
fn merged_task(landed: Landed) -> Scenario {
    let done = jb("j1", JobState::Succeeded, day(21, 9)).pr_url(&pr_url_of(1));
    Scenario::new(&[N::goal("cx.g"), N::task("cx.g.t").jobs(&["j1"])])
        .host(host(vec![done]).with_pr(pr_facts(&pr_url_of(1), PrStatus::Merged).landed(landed)))
}

#[test]
fn a_task_merged_off_main_carries_merged_not_on_main_and_so_do_its_goals() {
    merged_task(off_main())
        .attention()
        .assert_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::MergedNotOnMain);
}

#[test]
fn a_task_on_main_or_not_known_to_be_carries_no_merged_not_on_main() {
    for landed in [Landed::Yes, unsure()] {
        merged_task(landed)
            .attention()
            .assert_not_carried_by(&["cx.g.t", "cx.g", "cx"], Reason::MergedNotOnMain);
    }
}

#[test]
fn a_task_completed_by_a_hand_linked_pr_no_longer_carries_merged_not_on_main() {
    let done = jb("j1", JobState::Succeeded, day(21, 9)).pr_url(&pr_url_of(1));
    let fake = host(vec![done])
        .with_pr(pr_facts(&pr_url_of(1), PrStatus::Merged).landed(off_main()))
        .with_pr(pr_facts(&pr_url_of(2), PrStatus::Merged));
    Scenario::new(&[N::task("cx.t").jobs(&["j1"]).prs(&[&pr_ref(2)])])
        .host(fake)
        .attention()
        .assert_not_carried_by(&["cx.t", "cx"], Reason::MergedNotOnMain);
}

#[test]
fn an_unframed_root_is_not_ready_to_ship_on_a_merge_that_is_not_on_main() {
    for landed in [off_main(), unsure()] {
        let fake = FakeSources::new()
            .with_pr(pr_facts(&pr_url_of(1), PrStatus::Merged).landed(landed.clone()));
        let scn = Scenario::root(shippable_root(), &[]).host(fake);
        assert!(
            !scn.attention().has("cx", Reason::ReadyToShip),
            "{landed:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// L6: pr_warning
//
// Asked of the engine, which is what gathers the names pull requests added.
// ---------------------------------------------------------------------------

/// A host where pull request `number` is in `status` and added `names`.
fn added(host: FakeSources, number: u32, status: PrStatus, names: Vec<PrName>) -> FakeSources {
    let url = pr_url_of(number);
    host.with_pr(pr_facts(&url, status))
        .with_names(&url, checked("h1", pr_names(names)))
}

fn a_type(name: &str, file: &str) -> Vec<PrName> {
    vec![added_name(NameKind::Type, name, file)]
}

/// The attention and computed statuses of one read through the engine.
fn engine_read(nodes: &[N], host: &FakeSources) -> (Attn, HashMap<String, Status>) {
    let world = World::with_roots(&[N::root()], nodes);
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: world.dir.path().to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let view = engine.read_view(host).expect("the view is read");
    let statuses = view
        .computed()
        .iter()
        .map(|(id, c)| (id.to_string(), c.status))
        .collect();
    (Attn(view.attention().clone()), statuses)
}

#[test]
fn a_task_whose_pr_has_a_warning_carries_pr_warning_and_so_do_its_ancestors() {
    let nodes = [
        N::goal("cx.g"),
        N::task("cx.g.a").prs(&["owner/repo#1"]),
        N::goal("cx.h"),
        N::task("cx.h.b").prs(&["owner/repo#2"]),
        N::goal("cx.i"),
        N::task("cx.i.lone").prs(&["owner/repo#3"]),
        N::task("cx.i.unread").prs(&["owner/repo#4"]),
    ];
    let host = added(
        FakeSources::new(),
        1,
        PrStatus::Open,
        a_type("Ledger", "src/cx.g.a.rs"),
    );
    let host = added(host, 2, PrStatus::Open, a_type("Ledger", "src/cx.h.b.rs"));
    // Only information, and nothing known at all.
    let host = added(host, 3, PrStatus::Open, a_type("Shelf", "src/cx.i.lone.rs"))
        .with_pr(pr_facts(&pr_url_of(4), PrStatus::Open));

    let (attn, _) = engine_read(&nodes, &host);

    attn.assert_carried_by(
        &["cx.g.a", "cx.g", "cx.h.b", "cx.h", "cx"],
        Reason::PrWarning,
    );
    attn.assert_not_carried_by(&["cx.i", "cx.i.lone", "cx.i.unread"], Reason::PrWarning);
}

#[test]
fn a_task_that_is_done_on_a_merged_pr_still_carries_its_pr_warning() {
    // A task is done by its job, here one whose pull request merged.
    let nodes = [
        N::task("cx.a").jobs(&["job-1"]),
        N::task("cx.b").prs(&["owner/repo#2"]),
    ];
    let merged = job("job-1")
        .state(JobState::Succeeded)
        .pr_url(&pr_url_of(1));
    let host = added(
        FakeSources::new().with_job(merged),
        1,
        PrStatus::Merged,
        a_type("Ledger", "src/cx.a.rs"),
    );
    let host = added(host, 2, PrStatus::Merged, a_type("Ledger", "src/cx.b.rs"));

    let (attn, statuses) = engine_read(&nodes, &host);

    assert_eq!(statuses["cx.a"], Status::Done);
    attn.assert_carried_by(&["cx.a", "cx.b", "cx"], Reason::PrWarning);
}

#[test]
fn a_task_with_no_pr_does_not_carry_the_pr_warning_about_what_it_planned() {
    let nodes = [
        N::goal("cx.g"),
        N::task("cx.g.a").prs(&["owner/repo#1"]),
        N::goal("cx.h"),
        N::task("cx.h.planner").creates(&["Ledger"]),
    ];
    let host = added(
        FakeSources::new(),
        1,
        PrStatus::Open,
        a_type("Ledger", "src/cx.g.a.rs"),
    );

    let (attn, _) = engine_read(&nodes, &host);

    attn.assert_carried_by(&["cx.g.a"], Reason::PrWarning);
    attn.assert_not_carried_by(&["cx.h.planner", "cx.h"], Reason::PrWarning);
}
