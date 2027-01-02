//! The computed-status rules, stated as tests over synthetic trees and a
//! scripted host ([`common::FakeSources`]).
//!
//! Every test writes its own tiny repository into a temp dir: a root goal `cx`
//! and whatever nodes the test needs (ids like `cx.a`, `cx.g.t`), links it
//! through `link_all`, and asks `status::compute` what each node is. Nothing
//! reads the clock; every instant is a fixed December 2026 timestamp.
//!
//! Fixture facts the tests lean on:
//!
//! - A node left without explicit `touches` touches only a file named after
//!   itself, so two siblings never collide unless a test says they do.
//! - A task always carries an approach (a task file without one is not a node
//!   at all), so the "no approach, so `framing`" branch of a task cannot be
//!   reached through files; a childless goal supplies `framing` instead.
//! - Jobs reach a node through `mother_jobs` in its front matter and are
//!   scripted in the fake host. A job's own pull request is its `pr_url`; the
//!   fake knows a PR only when the test says so (`with_pr`).
//! - Every helper asserts that the scan found no unregistered file, so a typo
//!   in a fixture cannot make a test pass (or fail) silently.

mod common;

use std::collections::{HashMap, HashSet};
use std::fs;

use chrono::{DateTime, TimeZone, Utc};
use common::{job, pr_facts, pr_url, FakeSources, JobFactsExt, PrFactsExt};
use lambert_core::conflicts::{conflicts, ConflictDetail};
use lambert_core::links::link_all;
use lambert_core::scan::Repository;
use lambert_core::schema::{Grain, Status};
use lambert_core::sources::{JobFacts, JobState, Landed, PrStatus};
use lambert_core::status::{
    compute, sync_plan, Computed, FirstTry, FrameRunState, FrameRunView, HeldBy, NodeComputed,
    Progress, Reason,
};
use lambert_core::tree::Tree;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

/// A node file under the root `cx`.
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
    jobs: Vec<String>,
    prs: Vec<String>,
    superseded_by: Option<String>,
    creates: Vec<String>,
    changes: Vec<String>,
    uses: Vec<String>,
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
            jobs: Vec::new(),
            prs: Vec::new(),
            superseded_by: None,
            creates: Vec::new(),
            changes: Vec::new(),
            uses: Vec::new(),
        }
    }

    /// The root goal `cx`.
    fn root() -> N {
        let mut n = N::of("cx", "goal", false);
        n.parent = None;
        n
    }

    fn status(mut self, status: &'static str) -> N {
        self.status = status;
        self
    }

    fn abandoned(self) -> N {
        self.status("abandoned")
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

    fn changes(mut self, names: &[&str]) -> N {
        self.changes = sv(names);
        self
    }

    fn uses(mut self, names: &[&str]) -> N {
        self.uses = sv(names);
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

    fn superseded_by(mut self, id: &str) -> N {
        self.superseded_by = Some(id.to_string());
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
        if let Some(s) = &self.superseded_by {
            t.push_str(&format!("superseded_by: {s}\n"));
        }
        if self.approach {
            let touches = self
                .touches
                .clone()
                .unwrap_or_else(|| vec![format!("src/{}.rs", self.id)]);
            let creates = if self.creates.is_empty() {
                String::new()
            } else {
                format!("    creates: {}\n", flow(&self.creates))
            };
            t.push_str(&format!(
                "approach:\n  summary: Do the probe work in one pass.\n  commits_to: [one pass]\n  \
                 touches: {}\n  interfaces:\n    changes: {}\n    uses: {}\n{creates}  \
                 constraints_read: [cx]\n  committed_at: 2026-12-05\n",
                flow(&touches),
                flow(&self.changes),
                flow(&self.uses),
            ));
        }
        if self.grain == "task" {
            t.push_str("done_when: The probe is done.\n");
        }
        if !self.jobs.is_empty() {
            t.push_str(&format!("mother_jobs: {}\n", flow(&self.jobs)));
        }
        if !self.prs.is_empty() {
            t.push_str(&format!("prs: {}\n", flow(&self.prs)));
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

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// A temp repository holding the root `cx` and the given nodes.
struct World {
    dir: TempDir,
}

impl World {
    /// `cx` with the default root file (status `ready`, nothing linked).
    fn new(nodes: &[N]) -> World {
        World::with_root(N::root(), nodes)
    }

    fn with_root(root: N, nodes: &[N]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let prds = dir.path().join("docs/prds");
        fs::create_dir_all(&prds).unwrap();
        fs::write(prds.join("cx.md"), root.text()).unwrap();
        let world = World { dir };
        for n in nodes {
            world.write(n);
        }
        world
    }

    fn write(&self, n: &N) {
        let folder = self.dir.path().join(".claude/lambert/nodes/cx");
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

    fn compute(&self, fake: &FakeSources) -> Computed {
        self.compute_with_runs(fake, &HashMap::new())
    }

    fn compute_with_runs(
        &self,
        fake: &FakeSources,
        runs: &HashMap<String, FrameRunView>,
    ) -> Computed {
        let tree = self.tree();
        let links = link_all(&tree, fake, self.dir.path());
        compute(&tree, &links, runs)
    }
}

/// Compute `nodes` under the default root.
fn computed(nodes: &[N], fake: &FakeSources) -> Computed {
    World::new(nodes).compute(fake)
}

/// The computed form of the lone task `cx.t` (the node given must have that id).
fn lone(task: N, fake: &FakeSources) -> NodeComputed {
    assert_eq!(task.id, "cx.t");
    computed(&[task], fake).node("cx.t").unwrap().clone()
}

fn node<'a>(c: &'a Computed, id: &str) -> &'a NodeComputed {
    c.node(id)
        .unwrap_or_else(|| panic!("no computed entry for {id}"))
}

fn status_of(c: &Computed, id: &str) -> Status {
    node(c, id).status
}

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, hour, minute, 0).unwrap()
}

/// A job created at `hour`:00 in `state`.
fn jb(id: &str, state: JobState, hour: u32) -> JobFacts {
    job(id).state(state).created_at(at(hour, 0))
}

/// A succeeded job that has not opened a pull request.
fn done_job(id: &str, hour: u32) -> JobFacts {
    jb(id, JobState::Succeeded, hour)
}

/// A host that knows `job` and, when it has a PR, that PR in `pr_status`.
fn with_job_and_pr(fake: FakeSources, job: JobFacts, status: PrStatus) -> FakeSources {
    let url = job.pr_url.clone().expect("job has a PR");
    fake.with_job(job).with_pr(pr_facts(&url, status))
}

fn merged_pr_job(id: &str, hour: u32, number: u32) -> (JobFacts, FakeSources) {
    let url = pr_url("owner/repo", number);
    let j = done_job(id, hour).pr_url(&url);
    let fake = with_job_and_pr(FakeSources::new(), j.clone(), PrStatus::Merged);
    (j, fake)
}

// ---------------------------------------------------------------------------
// L4b-1: a task's status follows its latest job
// ---------------------------------------------------------------------------

#[test]
fn an_abandoned_task_stays_abandoned_whatever_its_jobs() {
    let url = pr_url("owner/repo", 1);
    let cases = [
        ("running", jb("job-1", JobState::Running, 9)),
        ("failed", jb("job-1", JobState::Failed, 9)),
        (
            "succeeded with a merged PR",
            done_job("job-1", 9).pr_url(&url),
        ),
    ];
    for (what, j) in cases {
        let fake = FakeSources::new()
            .with_job(j)
            .with_pr(pr_facts(&url, PrStatus::Merged));
        let n = lone(N::task("cx.t").abandoned().jobs(&["job-1"]), &fake);
        assert_eq!(n.status, Status::Abandoned, "job {what}");
    }
}

#[test]
fn a_task_whose_latest_job_is_queued_ready_running_or_awaiting_is_in_progress() {
    for state in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let fake = FakeSources::new().with_job(jb("job-1", state, 9));
        let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
        assert_eq!(n.status, Status::InProgress, "latest job {state:?}");
    }
}

#[test]
fn a_task_whose_latest_job_failed_is_blocked_on_that_job() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Failed, 9));
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["job:job-1"]));
}

#[test]
fn a_task_whose_job_succeeded_and_whose_own_pr_merged_is_done() {
    let (_, fake) = merged_pr_job("job-1", 9, 7);
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.status, Status::Done);
}

#[test]
fn a_task_whose_job_succeeded_without_a_pr_is_done() {
    let fake = FakeSources::new().with_job(done_job("job-1", 9));
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.status, Status::Done);
}

#[test]
fn a_task_whose_job_succeeded_but_whose_pr_is_open_or_not_known_is_in_progress() {
    let url = pr_url("owner/repo", 7);
    let j = done_job("job-1", 9).pr_url(&url);
    let hosts = [
        (
            "open",
            FakeSources::new()
                .with_job(j.clone())
                .with_pr(pr_facts(&url, PrStatus::Open)),
        ),
        (
            "unknown status",
            FakeSources::new()
                .with_job(j.clone())
                .with_pr(pr_facts(&url, PrStatus::Unknown)),
        ),
        ("not cached", FakeSources::new().with_job(j.clone())),
    ];
    for (what, fake) in hosts {
        let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
        assert_eq!(n.status, Status::InProgress, "PR {what}");
    }
}

#[test]
fn a_task_whose_job_succeeded_but_whose_pr_was_closed_unmerged_is_blocked_on_that_job() {
    let url = pr_url("owner/repo", 7);
    let fake = with_job_and_pr(
        FakeSources::new(),
        done_job("job-1", 9).pr_url(&url),
        PrStatus::Closed,
    );
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["job:job-1"]));
}

#[test]
fn only_a_jobs_own_pr_decides_whether_the_task_is_done_not_another_pr_listed_on_the_node() {
    let own = pr_url("owner/repo", 7);
    let other = pr_url("owner/repo", 8);
    let fake = FakeSources::new()
        .with_job(done_job("job-1", 9).pr_url(&own))
        .with_pr(pr_facts(&own, PrStatus::Open))
        .with_pr(pr_facts(&other, PrStatus::Merged));
    let n = lone(N::task("cx.t").jobs(&["job-1"]).prs(&[&other]), &fake);
    assert_eq!(n.status, Status::InProgress);
}

#[test]
fn a_retried_job_keeps_its_id_so_the_same_task_moves_from_blocked_back_to_in_progress() {
    let world = World::new(&[N::task("cx.t").jobs(&["job-1"])]);

    let failed = FakeSources::new().with_job(jb("job-1", JobState::Failed, 9));
    assert_eq!(status_of(&world.compute(&failed), "cx.t"), Status::Blocked);

    let retried = FakeSources::new().with_job(jb("job-1", JobState::Running, 9));
    assert_eq!(
        status_of(&world.compute(&retried), "cx.t"),
        Status::InProgress
    );
}

#[test]
fn the_job_created_last_decides_whatever_order_the_node_lists_its_jobs_in() {
    // Listed newest first, and scripted newest first too.
    let task = N::task("cx.t").jobs(&["job-new", "job-old"]);

    let running_after_failed = FakeSources::new()
        .with_job(jb("job-new", JobState::Running, 11))
        .with_job(jb("job-old", JobState::Failed, 9));
    assert_eq!(
        lone(task.clone(), &running_after_failed).status,
        Status::InProgress
    );

    let failed_after_done = FakeSources::new()
        .with_job(jb("job-new", JobState::Failed, 11))
        .with_job(done_job("job-old", 9));
    let n = lone(task, &failed_after_done);
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["job:job-new"]));
}

#[test]
fn a_cancelled_latest_job_is_skipped_and_the_one_before_it_decides() {
    let task = N::task("cx.t").jobs(&["job-old", "job-new"]);

    let after_failed = FakeSources::new()
        .with_job(jb("job-old", JobState::Failed, 9))
        .with_job(jb("job-new", JobState::Cancelled, 11));
    let n = lone(task.clone(), &after_failed);
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["job:job-old"]));

    let after_done = FakeSources::new()
        .with_job(done_job("job-old", 9))
        .with_job(jb("job-new", JobState::Cancelled, 11));
    assert_eq!(lone(task, &after_done).status, Status::Done);
}

#[test]
fn a_task_with_only_cancelled_jobs_has_no_deciding_job_and_is_ready() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Cancelled, 9));
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.status, Status::Ready);
}

#[test]
fn a_job_the_host_does_not_know_is_ignored() {
    // Listed on the node but never scripted in the host.
    let n = lone(N::task("cx.t").jobs(&["job-gone"]), &FakeSources::new());
    assert_eq!(n.status, Status::Ready);

    // Unknown beside a known job: the known job decides, even if the unknown
    // one is nominally newer.
    let task = N::task("cx.t").jobs(&["job-1", "job-gone"]);
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Running, 9));
    assert_eq!(lone(task, &fake).status, Status::InProgress);
}

#[test]
fn a_job_the_host_reports_in_the_unknown_state_is_ignored() {
    let task = N::task("cx.t").jobs(&["job-1", "job-2"]);
    let fake = FakeSources::new()
        .with_job(jb("job-1", JobState::Running, 9))
        .with_job(jb("job-2", JobState::Unknown, 11));
    assert_eq!(lone(task, &fake).status, Status::InProgress);
}

#[test]
fn a_deciding_job_keeps_the_declared_blocked_on_entries_first_and_adds_its_own() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Failed, 9));
    let n = lone(
        N::task("cx.t")
            .status("blocked")
            .blocked_on(&["operator"])
            .jobs(&["job-1"]),
        &fake,
    );
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["operator", "job:job-1"]));
}

#[test]
fn blocked_on_never_lists_an_entry_twice() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Failed, 9));
    let n = lone(
        N::task("cx.t")
            .status("blocked")
            .blocked_on(&["job:job-1"])
            .jobs(&["job-1"]),
        &fake,
    );
    assert_eq!(n.blocked_on, sv(&["job:job-1"]));

    let c = computed(
        &[
            N::task("cx.a"),
            N::task("cx.b").after(&["cx.a"]).blocked_on(&["cx.a"]),
        ],
        &FakeSources::new(),
    );
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));
}

// ---------------------------------------------------------------------------
// L4b-2: with no job, a task is blocked, waiting or ready
// ---------------------------------------------------------------------------

#[test]
fn a_task_blocked_on_the_operator_is_blocked_with_its_declared_entries_kept() {
    let n = lone(
        N::task("cx.t").operator_blocked().blocked_on(&["operator"]),
        &FakeSources::new(),
    );
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["operator"]));
}

#[test]
fn a_task_blocked_on_a_question_is_blocked_with_its_declared_entries_kept() {
    let n = lone(
        N::task("cx.t")
            .status("blocked")
            .blocked_on(&["question:q-colour"]),
        &FakeSources::new(),
    );
    assert_eq!(n.status, Status::Blocked);
    assert_eq!(n.blocked_on, sv(&["question:q-colour"]));
}

#[test]
fn a_task_with_nothing_in_its_way_is_ready() {
    let n = lone(N::task("cx.t"), &FakeSources::new());
    assert_eq!(n.status, Status::Ready);
    assert!(n.blocked_on.is_empty());
}

#[test]
fn a_task_after_a_sibling_that_is_not_done_is_blocked_on_that_sibling() {
    let c = computed(
        &[N::task("cx.a"), N::task("cx.b").after(&["cx.a"])],
        &FakeSources::new(),
    );
    assert_eq!(status_of(&c, "cx.a"), Status::Ready);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));
}

#[test]
fn a_task_after_a_sibling_that_is_still_running_stays_blocked() {
    let fake = FakeSources::new().with_job(jb("job-a", JobState::Running, 9));
    let c = computed(
        &[
            N::task("cx.a").jobs(&["job-a"]),
            N::task("cx.b").after(&["cx.a"]),
        ],
        &fake,
    );
    assert_eq!(status_of(&c, "cx.a"), Status::InProgress);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));
}

#[test]
fn a_task_becomes_ready_once_the_sibling_it_is_after_has_its_pr_merged() {
    let nodes = [
        N::task("cx.a").jobs(&["job-a"]),
        N::task("cx.b").after(&["cx.a"]),
    ];
    let url = pr_url("owner/repo", 7);
    let job_a = done_job("job-a", 9).pr_url(&url);

    let open = with_job_and_pr(FakeSources::new(), job_a.clone(), PrStatus::Open);
    let c = computed(&nodes, &open);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);

    let merged = with_job_and_pr(FakeSources::new(), job_a, PrStatus::Merged);
    let c = computed(&nodes, &merged);
    assert_eq!(status_of(&c, "cx.a"), Status::Done);
    assert_eq!(status_of(&c, "cx.b"), Status::Ready);
    assert!(node(&c, "cx.b").blocked_on.is_empty());
}

#[test]
fn only_the_siblings_not_yet_done_are_added_to_blocked_on() {
    let fake = FakeSources::new().with_job(done_job("job-a", 9));
    let c = computed(
        &[
            N::task("cx.a").jobs(&["job-a"]),
            N::task("cx.c"),
            N::task("cx.b").after(&["cx.a", "cx.c"]),
        ],
        &fake,
    );
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.c"]));
}

#[test]
fn a_task_after_a_goal_sibling_waits_until_that_goal_is_done() {
    let nodes = [
        N::goal("cx.g"),
        N::task("cx.g.t").jobs(&["job-t"]),
        N::task("cx.b").after(&["cx.g"]),
    ];

    let running = FakeSources::new().with_job(jb("job-t", JobState::Running, 9));
    let c = computed(&nodes, &running);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.g"]));

    let finished = FakeSources::new().with_job(done_job("job-t", 9));
    let c = computed(&nodes, &finished);
    assert_eq!(status_of(&c, "cx.g"), Status::Done);
    assert_eq!(status_of(&c, "cx.b"), Status::Ready);
}

#[test]
fn an_abandoned_sibling_counts_as_done_when_the_node_that_superseded_it_is_done() {
    let fake = FakeSources::new().with_job(done_job("job-c", 9));
    let c = computed(
        &[
            N::task("cx.a").abandoned().superseded_by("cx.c"),
            N::task("cx.c").jobs(&["job-c"]),
            N::task("cx.b").after(&["cx.a"]),
        ],
        &fake,
    );
    assert_eq!(status_of(&c, "cx.c"), Status::Done);
    assert_eq!(status_of(&c, "cx.b"), Status::Ready);
}

#[test]
fn an_abandoned_sibling_does_not_count_as_done_when_its_replacement_is_not_done_or_it_has_none() {
    // Replacement not done.
    let c = computed(
        &[
            N::task("cx.a").abandoned().superseded_by("cx.c"),
            N::task("cx.c"),
            N::task("cx.b").after(&["cx.a"]),
        ],
        &FakeSources::new(),
    );
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));

    // No replacement at all.
    let c = computed(
        &[
            N::task("cx.a").abandoned(),
            N::task("cx.b").after(&["cx.a"]),
        ],
        &FakeSources::new(),
    );
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));
}

#[test]
fn blocked_on_lists_the_declared_entries_before_the_computed_ones() {
    let c = computed(
        &[
            N::task("cx.a"),
            N::task("cx.b").after(&["cx.a"]).blocked_on(&["cx.other"]),
        ],
        &FakeSources::new(),
    );
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.other", "cx.a"]));
}

#[test]
fn two_siblings_that_touch_the_same_file_are_each_blocked_on_the_other_and_never_ready() {
    let c = computed(
        &[
            N::task("cx.a").touches(&["src/shared.rs"]),
            N::task("cx.b").touches(&["src/shared.rs"]),
        ],
        &FakeSources::new(),
    );
    for (id, other) in [("cx.a", "cx.b"), ("cx.b", "cx.a")] {
        assert_eq!(status_of(&c, id), Status::Blocked, "{id}");
        assert_eq!(node(&c, id).blocked_on, sv(&[other]), "{id}");
    }
}

#[test]
fn a_file_conflict_settled_by_after_order_blocks_only_until_the_first_task_is_done() {
    let nodes = [
        N::task("cx.a").touches(&["src/shared.rs"]).jobs(&["job-a"]),
        N::task("cx.b").touches(&["src/shared.rs"]).after(&["cx.a"]),
    ];

    let waiting = computed(&nodes, &FakeSources::new());
    assert_eq!(status_of(&waiting, "cx.a"), Status::Ready);
    assert_eq!(status_of(&waiting, "cx.b"), Status::Blocked);
    assert_eq!(node(&waiting, "cx.b").blocked_on, sv(&["cx.a"]));

    let fake = FakeSources::new().with_job(done_job("job-a", 9));
    let finished = computed(&nodes, &fake);
    assert_eq!(status_of(&finished, "cx.b"), Status::Ready);
}

#[test]
fn a_task_with_a_running_job_is_in_progress_even_while_in_conflict_with_a_sibling() {
    let fake = FakeSources::new().with_job(jb("job-a", JobState::Running, 9));
    let c = computed(
        &[
            N::task("cx.a").touches(&["src/shared.rs"]).jobs(&["job-a"]),
            N::task("cx.b").touches(&["src/shared.rs"]),
        ],
        &fake,
    );
    assert_eq!(status_of(&c, "cx.a"), Status::InProgress);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
    assert_eq!(node(&c, "cx.b").blocked_on, sv(&["cx.a"]));
}

// ---------------------------------------------------------------------------
// L4b-3: a goal with children takes its status from them
// ---------------------------------------------------------------------------

/// What a child of the goal under test should compute to.
#[derive(Clone, Copy, Debug)]
enum Kid {
    Done,
    InProgress,
    Framing,
    Ready,
    Blocked,
    Abandoned,
}

/// The child `cx.g.<letter>` and the job it needs, if any.
fn kid(letter: &str, k: Kid, fake: FakeSources) -> (N, FakeSources) {
    let id = format!("cx.g.{letter}");
    let job_id = format!("job-{letter}");
    match k {
        Kid::Done => (
            N::task(&id).jobs(&[&job_id]),
            fake.with_job(done_job(&job_id, 9)),
        ),
        Kid::InProgress => (
            N::task(&id).jobs(&[&job_id]),
            fake.with_job(jb(&job_id, JobState::Running, 9)),
        ),
        // A task can never be `framing`; a childless goal keeps its file status.
        Kid::Framing => (N::goal(&id).status("framing"), fake),
        Kid::Ready => (N::task(&id), fake),
        Kid::Blocked => (N::task(&id).operator_blocked(), fake),
        Kid::Abandoned => (N::task(&id).abandoned(), fake),
    }
}

/// Compute `cx` -> `cx.g` -> the given kids; return `(g, cx)` statuses.
fn rolled_up(g: N, kinds: &[Kid]) -> (Computed, Status, Status) {
    let mut fake = FakeSources::new();
    let mut nodes = vec![g];
    for (i, k) in kinds.iter().enumerate() {
        let letter = ((b'a' + i as u8) as char).to_string();
        let (n, f) = kid(&letter, *k, fake);
        fake = f;
        nodes.push(n);
    }
    let c = computed(&nodes, &fake);
    let (g, cx) = (status_of(&c, "cx.g"), status_of(&c, "cx"));
    (c, g, cx)
}

/// The goal and its root both compute `expected` from `kinds` beneath.
fn assert_rolls_up(kinds: &[Kid], expected: Status) {
    let (_, g, cx) = rolled_up(N::goal("cx.g"), kinds);
    assert_eq!(g, expected, "goal over {kinds:?}");
    assert_eq!(cx, expected, "root over a goal over {kinds:?}");
}

#[test]
fn a_goal_whose_children_are_all_done_is_done_and_so_is_its_root() {
    assert_rolls_up(&[Kid::Done, Kid::Done], Status::Done);
}

#[test]
fn abandoned_children_do_not_hold_a_goal_back_from_done_while_one_child_is_done() {
    assert_rolls_up(&[Kid::Done, Kid::Abandoned], Status::Done);
}

#[test]
fn a_goal_with_some_children_done_and_the_rest_unfinished_is_in_progress() {
    for rest in [Kid::Ready, Kid::Blocked, Kid::Framing] {
        assert_rolls_up(&[Kid::Done, rest], Status::InProgress);
    }
}

#[test]
fn a_goal_with_a_child_in_progress_is_in_progress_whatever_the_others_are() {
    for other in [Kid::Ready, Kid::Blocked, Kid::Framing, Kid::Abandoned] {
        assert_rolls_up(&[Kid::InProgress, other], Status::InProgress);
    }
}

#[test]
fn a_goal_with_a_child_still_framing_and_nothing_started_is_framing() {
    for other in [Kid::Ready, Kid::Blocked] {
        assert_rolls_up(&[Kid::Framing, other], Status::Framing);
    }
}

#[test]
fn a_goal_with_a_ready_child_and_nothing_started_or_framing_is_ready() {
    for other in [Kid::Blocked, Kid::Abandoned] {
        assert_rolls_up(&[Kid::Ready, other], Status::Ready);
    }
}

#[test]
fn a_goal_whose_children_are_all_blocked_is_blocked() {
    assert_rolls_up(&[Kid::Blocked, Kid::Blocked], Status::Blocked);
    assert_rolls_up(&[Kid::Blocked, Kid::Abandoned], Status::Blocked);
}

#[test]
fn a_goal_declared_abandoned_stays_abandoned_whatever_its_children_do() {
    let (_, g, _) = rolled_up(N::goal("cx.g").abandoned(), &[Kid::InProgress, Kid::Done]);
    assert_eq!(g, Status::Abandoned);
}

#[test]
fn a_goal_declared_blocked_on_the_operator_stays_blocked_whatever_its_children_do() {
    for kinds in [
        vec![Kid::Done, Kid::Done],
        vec![Kid::InProgress, Kid::Ready],
        vec![Kid::Ready],
    ] {
        let (c, g, _) = rolled_up(N::goal("cx.g").operator_blocked(), &kinds);
        assert_eq!(g, Status::Blocked, "children {kinds:?}");
        assert_eq!(node(&c, "cx.g").blocked_on, sv(&["operator"]));
    }
}

#[test]
fn a_goal_declared_blocked_on_a_question_stays_blocked_whatever_its_children_do() {
    let g = N::goal("cx.g")
        .status("blocked")
        .blocked_on(&["question:q-colour"]);
    let (c, g, _) = rolled_up(g, &[Kid::InProgress, Kid::Done]);
    assert_eq!(g, Status::Blocked);
    assert_eq!(node(&c, "cx.g").blocked_on, sv(&["question:q-colour"]));
}

#[test]
fn a_goal_declared_blocked_without_the_operator_or_a_question_follows_its_children() {
    let (_, g, _) = rolled_up(N::goal("cx.g").status("blocked"), &[Kid::Ready, Kid::Ready]);
    assert_eq!(g, Status::Ready);
}

#[test]
fn a_goal_naming_the_operator_without_declaring_blocked_follows_its_children() {
    let g = N::goal("cx.g")
        .status("in-progress")
        .blocked_on(&["operator"]);
    let (_, g, _) = rolled_up(g, &[Kid::Ready, Kid::Ready]);
    assert_eq!(g, Status::Ready);
}

#[test]
fn finishing_the_last_task_of_a_framed_root_makes_every_goal_on_its_path_done() {
    // cx -> cx.g -> cx.g.h -> {cx.g.h.a, cx.g.h.b}, with cx.g.h.b the last.
    let nodes = [
        N::goal("cx.g"),
        N::goal("cx.g.h"),
        N::task("cx.g.h.a").jobs(&["job-a"]),
        N::task("cx.g.h.b").jobs(&["job-b"]).after(&["cx.g.h.a"]),
    ];

    let before = FakeSources::new()
        .with_job(done_job("job-a", 9))
        .with_job(jb("job-b", JobState::Running, 10));
    let c = computed(&nodes, &before);
    for id in ["cx", "cx.g", "cx.g.h"] {
        assert_eq!(status_of(&c, id), Status::InProgress, "{id} before");
    }

    let url = pr_url("owner/repo", 9);
    let after = with_job_and_pr(
        FakeSources::new().with_job(done_job("job-a", 9)),
        done_job("job-b", 10).pr_url(&url),
        PrStatus::Merged,
    );
    let c = computed(&nodes, &after);
    for id in ["cx", "cx.g", "cx.g.h", "cx.g.h.a", "cx.g.h.b"] {
        assert_eq!(status_of(&c, id), Status::Done, "{id} after");
    }
}

// ---------------------------------------------------------------------------
// L4b-3: a goal without children keeps its file status
// ---------------------------------------------------------------------------

#[test]
fn an_unframed_root_keeps_its_file_status_whatever_its_linked_jobs_do() {
    let url = pr_url("owner/repo", 7);
    let cases = [
        ("running", jb("job-1", JobState::Running, 9)),
        ("failed", jb("job-1", JobState::Failed, 9)),
        (
            "succeeded with a merged PR",
            done_job("job-1", 9).pr_url(&url),
        ),
    ];
    for (what, j) in cases {
        let fake = FakeSources::new()
            .with_job(j)
            .with_pr(pr_facts(&url, PrStatus::Merged));
        let root = N::root().status("framing").jobs(&["job-1"]);
        let c = World::with_root(root, &[]).compute(&fake);
        assert_eq!(status_of(&c, "cx"), Status::Framing, "job {what}");
    }
}

#[test]
fn a_childless_goal_under_a_framed_root_keeps_its_file_status_whatever_its_linked_jobs_do() {
    let url = pr_url("owner/repo", 7);
    let cases = [
        ("running", jb("job-e", JobState::Running, 9)),
        ("failed", jb("job-e", JobState::Failed, 9)),
        (
            "succeeded with a merged PR",
            done_job("job-e", 9).pr_url(&url),
        ),
    ];
    for (what, j) in cases {
        let fake = FakeSources::new()
            .with_job(j)
            .with_pr(pr_facts(&url, PrStatus::Merged));
        let c = computed(
            &[
                N::goal("cx.e").operator_blocked().jobs(&["job-e"]),
                N::task("cx.t"),
            ],
            &fake,
        );
        assert_eq!(status_of(&c, "cx.e"), Status::Blocked, "job {what}");
    }
}

#[test]
fn a_childless_goals_jobs_still_count_in_its_activity() {
    let fake = FakeSources::new().with_job(jb("job-e", JobState::Running, 9));
    let c = computed(&[N::goal("cx.e").jobs(&["job-e"]), N::task("cx.t")], &fake);
    assert_eq!(status_of(&c, "cx.e"), Status::Ready);
    assert_eq!(node(&c, "cx.e").activity.jobs_active, 1);
    assert_eq!(node(&c, "cx").activity.jobs_active, 1);
}

// ---------------------------------------------------------------------------
// L4b-4: progress
// ---------------------------------------------------------------------------

/// cx
///  - cx.g1: a (done), b (ready)
///  - cx.g2: childless goal
///  - cx.g3 / cx.g3.h: c (done), d (abandoned)
///  - cx.t: in progress
///  - cx.u: abandoned
fn progress_world() -> (World, Computed) {
    let fake = FakeSources::new()
        .with_job(done_job("job-a", 9))
        .with_job(done_job("job-c", 9))
        .with_job(jb("job-t", JobState::Running, 9));
    let world = World::new(&[
        N::goal("cx.g1"),
        N::task("cx.g1.a").jobs(&["job-a"]),
        N::task("cx.g1.b"),
        N::goal("cx.g2"),
        N::goal("cx.g3"),
        N::goal("cx.g3.h"),
        N::task("cx.g3.h.c").jobs(&["job-c"]),
        N::task("cx.g3.h.d").abandoned(),
        N::task("cx.t").jobs(&["job-t"]),
        N::task("cx.u").abandoned(),
    ]);
    let c = world.compute(&fake);
    (world, c)
}

fn progress(c: &Computed, id: &str) -> Option<Progress> {
    node(c, id).progress
}

fn p(done: usize, total: usize) -> Option<Progress> {
    Some(Progress { done, total })
}

#[test]
fn a_goals_progress_counts_done_over_total_of_its_non_abandoned_tasks_at_any_depth() {
    let (_world, c) = progress_world();
    assert_eq!(progress(&c, "cx.g1"), p(1, 2));
    assert_eq!(progress(&c, "cx.g3.h"), p(1, 1));
    assert_eq!(progress(&c, "cx.g3"), p(1, 1));
    assert_eq!(progress(&c, "cx"), p(2, 4));
}

#[test]
fn a_goals_progress_is_the_sum_of_its_childrens_contributions() {
    let (world, c) = progress_world();
    let tree = world.tree();
    let mut checked = 0;
    for f in tree.nodes() {
        let id = f.node.node_id.as_str();
        let kids = tree.children(id);
        if f.node.grain != Grain::Goal || kids.is_empty() || f.node.status == Status::Abandoned {
            continue;
        }
        let (mut done, mut total) = (0, 0);
        for k in kids {
            let kid_id = k.node.node_id.as_str();
            match (k.node.grain, status_of(&c, kid_id)) {
                (Grain::Task, Status::Abandoned) => {}
                (Grain::Task, Status::Done) => {
                    done += 1;
                    total += 1;
                }
                (Grain::Task, _) => total += 1,
                (Grain::Goal, _) => {
                    if let Some(Progress { done: d, total: t }) = progress(&c, kid_id) {
                        done += d;
                        total += t;
                    }
                }
            }
        }
        assert_eq!(progress(&c, id), p(done, total), "progress of {id}");
        checked += 1;
    }
    assert_eq!(checked, 4, "cx, cx.g1, cx.g3 and cx.g3.h were checked");
}

#[test]
fn an_unframed_root_a_childless_goal_and_a_task_have_no_progress() {
    let c = World::with_root(N::root(), &[]).compute(&FakeSources::new());
    assert_eq!(progress(&c, "cx"), None);

    let (_world, c) = progress_world();
    assert_eq!(progress(&c, "cx.g2"), None);
    for task in ["cx.g1.a", "cx.g1.b", "cx.t", "cx.u"] {
        assert_eq!(progress(&c, task), None, "{task}");
    }
}

// ---------------------------------------------------------------------------
// L4b-5: first-try
// ---------------------------------------------------------------------------

fn ft(tasks_run: usize, succeeded_first_try: usize) -> Option<FirstTry> {
    Some(FirstTry {
        tasks_run,
        succeeded_first_try,
    })
}

/// First-try of `cx.g` over the single task `cx.g.t` driven by `fake`.
fn first_try_of(fake: &FakeSources, job_ids: &[&str]) -> Option<FirstTry> {
    let c = computed(&[N::goal("cx.g"), N::task("cx.g.t").jobs(job_ids)], fake);
    node(&c, "cx.g").first_try
}

#[test]
fn a_task_done_by_its_only_job_with_no_retries_or_escalations_succeeded_first_try() {
    let (_, fake) = merged_pr_job("job-1", 9, 7);
    let c = computed(
        &[
            N::goal("cx.g"),
            N::goal("cx.g.h"),
            N::task("cx.g.h.t").jobs(&["job-1"]),
        ],
        &fake,
    );
    assert_eq!(status_of(&c, "cx.g.h.t"), Status::Done);
    // Counted at every goal above the task, at any depth.
    for id in ["cx", "cx.g", "cx.g.h"] {
        assert_eq!(node(&c, id).first_try, ft(1, 1), "{id}");
    }
}

#[test]
fn a_task_done_after_a_retry_ran_but_did_not_succeed_first_try() {
    let fake = FakeSources::new().with_job(done_job("job-1", 9).retry_count(1));
    assert_eq!(first_try_of(&fake, &["job-1"]), ft(1, 0));
}

#[test]
fn a_task_done_by_a_second_job_after_the_first_failed_did_not_succeed_first_try() {
    let fake = FakeSources::new()
        .with_job(jb("job-1", JobState::Failed, 9))
        .with_job(done_job("job-2", 11));
    assert_eq!(first_try_of(&fake, &["job-1", "job-2"]), ft(1, 0));
}

#[test]
fn a_task_done_after_an_escalation_did_not_succeed_first_try() {
    let fake = FakeSources::new().with_job(done_job("job-1", 9).escalation_count(1));
    assert_eq!(first_try_of(&fake, &["job-1"]), ft(1, 0));
}

#[test]
fn a_task_whose_only_job_is_still_running_has_run_but_not_succeeded_first_try() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Running, 9));
    assert_eq!(first_try_of(&fake, &["job-1"]), ft(1, 0));
}

#[test]
fn a_task_that_never_ran_a_job_is_not_counted_as_run() {
    assert_eq!(first_try_of(&FakeSources::new(), &[]), ft(0, 0));
}

#[test]
fn a_cancelled_job_is_not_a_run_and_does_not_spoil_a_first_try() {
    let only_cancelled = FakeSources::new().with_job(jb("job-1", JobState::Cancelled, 9));
    assert_eq!(first_try_of(&only_cancelled, &["job-1"]), ft(0, 0));

    let cancelled_then_clean = FakeSources::new()
        .with_job(jb("job-1", JobState::Cancelled, 9))
        .with_job(done_job("job-2", 11));
    assert_eq!(
        first_try_of(&cancelled_then_clean, &["job-1", "job-2"]),
        ft(1, 1)
    );
}

#[test]
fn first_try_tallies_every_task_beneath_a_goal_together() {
    let fake = FakeSources::new()
        .with_job(done_job("job-a", 9))
        .with_job(done_job("job-b", 9).retry_count(2))
        .with_job(jb("job-c", JobState::Running, 9));
    let c = computed(
        &[
            N::goal("cx.g"),
            N::task("cx.g.a").jobs(&["job-a"]),
            N::task("cx.g.b").jobs(&["job-b"]),
            N::task("cx.g.c").jobs(&["job-c"]),
            N::task("cx.g.d"),
        ],
        &fake,
    );
    assert_eq!(node(&c, "cx.g").first_try, ft(3, 1));
}

#[test]
fn tasks_and_childless_goals_have_no_first_try() {
    let fake = FakeSources::new().with_job(done_job("job-1", 9));
    let c = computed(&[N::task("cx.t").jobs(&["job-1"]), N::goal("cx.e")], &fake);
    assert_eq!(node(&c, "cx.t").first_try, None);
    assert_eq!(node(&c, "cx.e").first_try, None);

    let c = World::with_root(N::root(), &[]).compute(&FakeSources::new());
    assert_eq!(node(&c, "cx").first_try, None);
}

// ---------------------------------------------------------------------------
// Activity
// ---------------------------------------------------------------------------

fn activity_world(fake: &FakeSources) -> Computed {
    computed(
        &[
            N::goal("cx.g"),
            N::task("cx.g.a").jobs(&["job-q"]),
            N::task("cx.g.b").jobs(&["job-r"]),
            N::task("cx.g.c").jobs(&["job-w", "job-f"]),
            N::goal("cx.h"),
            N::task("cx.h.d").jobs(&["job-s"]),
        ],
        fake,
    )
}

#[test]
fn a_nodes_activity_counts_the_jobs_and_prs_of_its_whole_subtree() {
    let open = pr_url("owner/repo", 1);
    let merged = pr_url("owner/repo", 2);
    let fake = FakeSources::new()
        .with_job(jb("job-q", JobState::Queued, 8))
        .with_job(jb("job-r", JobState::Running, 9).pr_url(&open))
        .with_job(jb("job-w", JobState::Awaiting, 10))
        .with_job(jb("job-f", JobState::Failed, 11))
        .with_job(done_job("job-s", 12).pr_url(&merged))
        .with_pr(pr_facts(&open, PrStatus::Open))
        .with_pr(pr_facts(&merged, PrStatus::Merged));
    let c = activity_world(&fake);

    let g = &node(&c, "cx.g").activity;
    assert_eq!(g.jobs_active, 2, "queued and running");
    assert_eq!(g.jobs_awaiting, 1);
    assert_eq!(g.jobs_failed, 1);
    assert_eq!(g.prs_open, 1);
    assert_eq!(g.prs_merged, 0);

    let h = &node(&c, "cx.h").activity;
    assert_eq!(h.jobs_active, 0);
    assert_eq!(h.prs_merged, 1);

    let cx = &node(&c, "cx").activity;
    assert_eq!(cx.jobs_active, 2);
    assert_eq!(cx.jobs_awaiting, 1);
    assert_eq!(cx.jobs_failed, 1);
    assert_eq!(cx.prs_open, 1);
    assert_eq!(cx.prs_merged, 1);
}

#[test]
fn a_ready_job_counts_as_active() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Ready, 9));
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.activity.jobs_active, 1);
}

#[test]
fn a_tasks_own_activity_counts_its_own_jobs_and_prs() {
    let url = pr_url("owner/repo", 3);
    let fake = with_job_and_pr(
        FakeSources::new(),
        done_job("job-1", 9).pr_url(&url),
        PrStatus::Merged,
    );
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.activity.prs_merged, 1);
    assert_eq!(n.activity.jobs_active, 0);
}

#[test]
fn a_job_linked_at_two_levels_is_counted_once_in_the_goal_above() {
    let fake = FakeSources::new().with_job(jb("job-1", JobState::Running, 9));
    let c = computed(
        &[
            N::goal("cx.g").jobs(&["job-1"]),
            N::task("cx.g.t").jobs(&["job-1"]),
        ],
        &fake,
    );
    assert_eq!(node(&c, "cx.g").activity.jobs_active, 1);
    assert_eq!(node(&c, "cx").activity.jobs_active, 1);
}

#[test]
fn a_pr_linked_at_two_levels_is_counted_once_in_the_goal_above() {
    let url = pr_url("owner/repo", 5);
    let fake = FakeSources::new().with_pr(pr_facts(&url, PrStatus::Open));
    let c = computed(
        &[
            N::goal("cx.g").prs(&["owner/repo#5"]),
            N::task("cx.g.t").prs(&["owner/repo#5"]),
        ],
        &fake,
    );
    assert_eq!(node(&c, "cx.g").activity.prs_open, 1);
    assert_eq!(node(&c, "cx").activity.prs_open, 1);
}

#[test]
fn a_node_with_nothing_linked_has_no_activity() {
    let c = computed(&[N::task("cx.t")], &FakeSources::new());
    let a = &node(&c, "cx.t").activity;
    assert_eq!(
        (
            a.jobs_active,
            a.jobs_awaiting,
            a.jobs_failed,
            a.prs_open,
            a.prs_merged
        ),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(a.last_activity_at, None);
}

#[test]
fn last_activity_is_the_latest_of_a_jobs_created_started_and_finished_times() {
    let j = job("job-1")
        .state(JobState::Succeeded)
        .created_at(at(9, 0))
        .started_at(at(10, 0))
        .finished_at(at(12, 30));
    let fake = FakeSources::new().with_job(j);
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &fake);
    assert_eq!(n.activity.last_activity_at, Some(at(12, 30)));
}

#[test]
fn last_activity_counts_a_pr_merged_or_updated_after_its_job_finished() {
    let url = pr_url("owner/repo", 7);
    let j = done_job("job-1", 9).finished_at(at(10, 0)).pr_url(&url);

    let updated = FakeSources::new()
        .with_job(j.clone())
        .with_pr(pr_facts(&url, PrStatus::Open).updated_at(at(14, 0)));
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &updated);
    assert_eq!(n.activity.last_activity_at, Some(at(14, 0)));

    let merged = FakeSources::new().with_job(j).with_pr(
        pr_facts(&url, PrStatus::Merged)
            .updated_at(at(14, 0))
            .merged_at(at(15, 0)),
    );
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &merged);
    assert_eq!(n.activity.last_activity_at, Some(at(15, 0)));
}

#[test]
fn last_activity_of_a_goal_is_the_latest_anywhere_in_its_subtree() {
    let fake = FakeSources::new()
        .with_job(jb("job-q", JobState::Queued, 8))
        .with_job(jb("job-r", JobState::Running, 9))
        .with_job(jb("job-w", JobState::Awaiting, 10))
        .with_job(jb("job-f", JobState::Failed, 11).finished_at(at(13, 0)))
        .with_job(done_job("job-s", 12));
    let c = activity_world(&fake);
    assert_eq!(node(&c, "cx.g").activity.last_activity_at, Some(at(13, 0)));
    assert_eq!(node(&c, "cx.h").activity.last_activity_at, Some(at(12, 0)));
    assert_eq!(node(&c, "cx").activity.last_activity_at, Some(at(13, 0)));
}

fn run(node_id: &str, started: DateTime<Utc>, finished: Option<DateTime<Utc>>) -> FrameRunView {
    FrameRunView {
        run_id: format!("run-{node_id}"),
        node_id: node_id.to_string(),
        state: FrameRunState::Applied,
        started_at: started,
        finished_at: finished,
    }
}

#[test]
fn last_activity_counts_frame_runs_on_nodes_in_the_subtree_only() {
    let world = World::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t"),
        N::goal("cx.h"),
        N::task("cx.h.u"),
    ]);
    let runs: HashMap<String, FrameRunView> = [
        // Inside cx.g: finished after it started.
        run("cx.g", at(9, 0), Some(at(16, 0))),
        // Inside cx.h only.
        run("cx.h.u", at(18, 0), None),
    ]
    .into_iter()
    .map(|r| (r.node_id.clone(), r))
    .collect();

    let c = world.compute_with_runs(&FakeSources::new(), &runs);
    assert_eq!(
        node(&c, "cx.g").activity.last_activity_at,
        Some(at(16, 0)),
        "a run's finish time counts, and the other subtree's run does not"
    );
    assert_eq!(
        node(&c, "cx.g.t").activity.last_activity_at,
        None,
        "a run on a goal is not activity of its children"
    );
    assert_eq!(
        node(&c, "cx.h").activity.last_activity_at,
        Some(at(18, 0)),
        "a run that has not finished counts at its start"
    );
    assert_eq!(node(&c, "cx").activity.last_activity_at, Some(at(18, 0)));
}

// ---------------------------------------------------------------------------
// ready_tasks
// ---------------------------------------------------------------------------

#[test]
fn ready_tasks_counts_the_ready_tasks_beneath_a_goal_at_any_depth() {
    let fake = FakeSources::new().with_job(jb("job-d", JobState::Running, 9));
    let c = computed(
        &[
            N::goal("cx.g1"),
            N::task("cx.g1.a"),
            N::task("cx.g1.b"),
            N::task("cx.g1.c").operator_blocked(),
            N::goal("cx.g2"),
            N::task("cx.g2.d").jobs(&["job-d"]),
            N::goal("cx.g2.h"),
            N::task("cx.g2.h.e"),
        ],
        &fake,
    );
    assert_eq!(node(&c, "cx.g1").ready_tasks, 2);
    assert_eq!(node(&c, "cx.g2").ready_tasks, 1);
    assert_eq!(node(&c, "cx.g2.h").ready_tasks, 1);
    assert_eq!(node(&c, "cx").ready_tasks, 3);
}

#[test]
fn a_task_has_no_ready_tasks_beneath_it_even_when_it_is_itself_ready() {
    let n = lone(N::task("cx.t"), &FakeSources::new());
    assert_eq!(n.status, Status::Ready);
    assert_eq!(n.ready_tasks, 0);
}

// ---------------------------------------------------------------------------
// L4b-6: the write-back plan
// ---------------------------------------------------------------------------

/// File statuses all `ready`:
///
/// - `cx` (root) -> `cx.g` -> `cx.g.t` (running job: computes in-progress) and
///   `cx.g.u` (computes ready)
/// - `cx.e`: a childless goal
///
/// So `cx`, `cx.g` and `cx.g.t` compute `in-progress` and differ from their
/// files; `cx.g.u` computes `ready` and matches its file.
fn sync_world() -> (World, FakeSources) {
    let world = World::new(&[
        N::goal("cx.g"),
        N::task("cx.g.t").jobs(&["job-t"]),
        N::task("cx.g.u"),
        N::goal("cx.e"),
    ]);
    let fake = FakeSources::new().with_job(jb("job-t", JobState::Running, 9));
    (world, fake)
}

fn last(entries: &[(&str, Status)]) -> HashMap<String, Status> {
    entries.iter().map(|(id, s)| (id.to_string(), *s)).collect()
}

fn id_set(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

#[test]
fn the_first_time_a_node_is_seen_its_computed_status_is_recorded_and_never_written() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);

    let plan = sync_plan(&tree, &c, &HashMap::new());

    assert!(plan.writes.is_empty());
    assert_eq!(
        plan.new_last,
        last(&[
            ("cx", Status::InProgress),
            ("cx.g", Status::InProgress),
            ("cx.g.t", Status::InProgress),
            ("cx.g.u", Status::Ready),
        ])
    );
}

#[test]
fn a_first_seen_node_whose_file_differs_from_its_computed_status_is_reported_as_drift() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);

    let plan = sync_plan(&tree, &c, &HashMap::new());

    assert_eq!(plan.drift, id_set(&["cx", "cx.g", "cx.g.t"]));
}

#[test]
fn a_status_that_changed_since_last_time_is_written_to_each_file_that_differs_sorted_by_id() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);
    let before = last(&[
        ("cx", Status::Ready),
        ("cx.g", Status::Ready),
        ("cx.g.t", Status::Ready),
        ("cx.g.u", Status::Ready),
    ]);

    let plan = sync_plan(&tree, &c, &before);

    assert_eq!(
        plan.writes,
        vec![
            ("cx".to_string(), Status::InProgress),
            ("cx.g".to_string(), Status::InProgress),
            ("cx.g.t".to_string(), Status::InProgress),
        ]
    );
    assert!(plan.drift.is_empty());
    assert_eq!(plan.new_last.get("cx.g.t"), Some(&Status::InProgress));
    assert_eq!(plan.new_last.get("cx.g.u"), Some(&Status::Ready));
}

#[test]
fn a_changed_status_is_not_written_when_the_file_already_says_so() {
    // The operator already set the files to what the computation now says.
    let world = World::with_root(
        N::root().status("in-progress"),
        &[
            N::goal("cx.g").status("in-progress"),
            N::task("cx.g.t").status("in-progress").jobs(&["job-t"]),
        ],
    );
    let fake = FakeSources::new().with_job(jb("job-t", JobState::Running, 9));
    let tree = world.tree();
    let c = world.compute(&fake);
    let before = last(&[
        ("cx", Status::Ready),
        ("cx.g", Status::Ready),
        ("cx.g.t", Status::Ready),
    ]);

    let plan = sync_plan(&tree, &c, &before);

    assert!(plan.writes.is_empty());
    assert!(plan.drift.is_empty());
    assert_eq!(plan.new_last.get("cx.g.t"), Some(&Status::InProgress));
}

#[test]
fn a_file_that_differs_while_the_computed_status_is_unchanged_is_drift_and_is_not_overwritten() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);
    let before = last(&[
        ("cx", Status::InProgress),
        ("cx.g", Status::InProgress),
        ("cx.g.t", Status::InProgress),
        ("cx.g.u", Status::Ready),
    ]);

    let plan = sync_plan(&tree, &c, &before);

    assert!(plan.writes.is_empty());
    assert_eq!(plan.drift, id_set(&["cx", "cx.g", "cx.g.t"]));
    assert_eq!(plan.new_last, before);
}

#[test]
fn a_node_that_agrees_everywhere_produces_no_write_and_no_drift() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);
    // `cx.g.u` computes `ready` and its file says `ready`.
    let before = last(&[("cx.g.u", Status::Ready)]);

    let plan = sync_plan(&tree, &c, &before);

    assert!(!plan.drift.contains("cx.g.u"));
    assert!(plan.writes.iter().all(|(id, _)| id != "cx.g.u"));
}

#[test]
fn a_goal_without_children_is_never_planned_whatever_was_recorded_for_it() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);

    for before in [HashMap::new(), last(&[("cx.e", Status::Blocked)])] {
        let plan = sync_plan(&tree, &c, &before);
        assert!(plan.writes.iter().all(|(id, _)| id != "cx.e"));
        assert!(!plan.drift.contains("cx.e"));
        assert!(!plan.new_last.contains_key("cx.e"));
    }

    // An unframed root is a goal without children too.
    let alone = World::with_root(N::root(), &[]);
    let tree = alone.tree();
    let c = alone.compute(&FakeSources::new());
    let plan = sync_plan(&tree, &c, &last(&[("cx", Status::Done)]));
    assert!(plan.writes.is_empty());
    assert!(plan.drift.is_empty());
    assert!(plan.new_last.is_empty());
}

#[test]
fn ids_that_are_no_longer_nodes_are_dropped_from_the_recorded_statuses() {
    let (world, fake) = sync_world();
    let tree = world.tree();
    let c = world.compute(&fake);
    let before = last(&[("cx.g.t", Status::InProgress), ("cx.gone", Status::Done)]);

    let plan = sync_plan(&tree, &c, &before);

    assert!(!plan.new_last.contains_key("cx.gone"));
    assert!(plan.new_last.contains_key("cx.g.t"));
}

#[test]
fn applying_a_plans_writes_and_planning_again_finds_nothing_left_to_write() {
    let (world, fake) = sync_world();
    let before = last(&[
        ("cx", Status::Ready),
        ("cx.g", Status::Ready),
        ("cx.g.t", Status::Ready),
        ("cx.g.u", Status::Ready),
    ]);
    let tree = world.tree();
    let plan = sync_plan(&tree, &world.compute(&fake), &before);
    assert_eq!(plan.writes.len(), 3);

    // Apply the writes the way a host would: set the files' statuses.
    let folder = world.dir.path().join(".claude/lambert/nodes/cx");
    for (id, status) in &plan.writes {
        let status = match status {
            Status::InProgress => "in-progress",
            other => panic!("unexpected write {other:?}"),
        };
        let (path, text) = if id == "cx" {
            let p = world.dir.path().join("docs/prds/cx.md");
            (p.clone(), fs::read_to_string(&p).unwrap())
        } else {
            let p = folder.join(format!("{id}.md"));
            (p.clone(), fs::read_to_string(&p).unwrap())
        };
        fs::write(
            path,
            text.replacen("status: ready", &format!("status: {status}"), 1),
        )
        .unwrap();
    }

    let tree = world.tree();
    let again = sync_plan(&tree, &world.compute(&fake), &plan.new_last);
    assert!(again.writes.is_empty());
    assert!(again.drift.is_empty());
}

// ---------------------------------------------------------------------------
// Stored and wire shapes
// ---------------------------------------------------------------------------

#[test]
fn reasons_serialise_in_snake_case() {
    let expected = [
        (Reason::BlockedOnOperator, "blocked_on_operator"),
        (Reason::JobFailed, "job_failed"),
        (Reason::JobAwaiting, "job_awaiting"),
        (Reason::MergedNotOnMain, "merged_not_on_main"),
        (Reason::UnresolvedConflict, "unresolved_conflict"),
        (Reason::OpenJoin, "open_join"),
        (Reason::ApproachChangedUpstream, "approach_changed_upstream"),
        (Reason::Stale, "stale"),
        (Reason::StatusDrift, "status_drift"),
        (Reason::ReadyToShip, "ready_to_ship"),
        (Reason::AutoDecided, "auto_decided"),
        (Reason::EpochSuperseded, "epoch_superseded"),
    ];
    for (reason, text) in expected {
        assert_eq!(
            serde_json::to_string(&reason).unwrap(),
            format!("\"{text}\""),
            "{reason:?}"
        );
    }
}

#[test]
fn reasons_order_in_display_order() {
    let in_display_order = [
        Reason::BlockedOnOperator,
        Reason::JobFailed,
        Reason::JobAwaiting,
        Reason::MergedNotOnMain,
        Reason::UnresolvedConflict,
        Reason::OpenJoin,
        Reason::ApproachChangedUpstream,
        Reason::Stale,
        Reason::StatusDrift,
        Reason::ReadyToShip,
        Reason::AutoDecided,
        Reason::EpochSuperseded,
    ];
    for pair in in_display_order.windows(2) {
        assert!(
            pair[0] < pair[1],
            "{:?} sorts before {:?}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn frame_run_states_serialise_in_snake_case() {
    let expected = [
        (FrameRunState::Running, "running"),
        (FrameRunState::Proposed, "proposed"),
        (FrameRunState::Applied, "applied"),
        (FrameRunState::NeedsOperator, "needs_operator"),
        (FrameRunState::Failed, "failed"),
    ];
    for (state, text) in expected {
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            format!("\"{text}\""),
            "{state:?}"
        );
        let back: FrameRunState = serde_json::from_str(&format!("\"{text}\"")).unwrap();
        assert_eq!(back, state);
    }
}

// ---------------------------------------------------------------------------
// L2: waits that reach across goals
//
// A goal's `after` is a wait on all its tasks, but a task only has to stand
// still for the awaited work it shares a name with (a "join": something one
// side creates or changes that the other creates, changes or uses). Otherwise
// it is ready, and says which awaited entries it has started ahead of.
// ---------------------------------------------------------------------------

const NAME: &str = "Widget::new";

/// Goal `cx.a` holding `a`, and goal `cx.b`, which comes after it, holding `b`.
fn two_goals(a: N, b: N) -> Vec<N> {
    vec![N::goal("cx.a"), a, N::goal("cx.b").after(&["cx.a"]), b]
}

/// What holds `id`, as sorted `(awaited id, sorted shared names)` pairs.
fn holds(c: &Computed, id: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = node(c, id)
        .held_by
        .iter()
        .map(|h: &HeldBy| {
            let mut names = h.names.clone();
            names.sort();
            (h.node_id.clone(), names)
        })
        .collect();
    out.sort();
    out
}

fn hold(on: &str, names: &[&str]) -> (String, Vec<String>) {
    (on.to_string(), sv(names))
}

/// `id` is blocked by exactly one hold, on `on`, over `names`.
fn assert_held(c: &Computed, id: &str, on: &str, names: &[&str]) {
    let n = node(c, id);
    assert_eq!(n.status, Status::Blocked, "{id}");
    assert_eq!(holds(c, id), vec![hold(on, names)], "{id}");
    assert_eq!(n.blocked_on, sv(&[on]), "{id}");
    assert!(!n.held_by[0].why.trim().is_empty(), "{id} says why");
    assert!(n.ahead_of.is_empty(), "a blocked task is ahead of nothing");
}

/// `id` is ready, held by nothing, and has started ahead of `ahead`.
fn assert_ready_ahead(c: &Computed, id: &str, ahead: &[&str]) {
    let n = node(c, id);
    assert_eq!(n.status, Status::Ready, "{id}: {:?}", n.blocked_on);
    assert!(n.blocked_on.is_empty(), "{id}: {:?}", n.blocked_on);
    assert!(n.held_by.is_empty(), "{id}: {:?}", n.held_by);
    assert_eq!(n.ahead_of, sv(ahead), "{id}");
}

// L2-1

#[test]
fn a_task_using_a_name_that_an_awaited_goals_task_creates_is_held_naming_that_task_and_name() {
    let c = computed(
        &two_goals(
            N::task("cx.a.a1").creates(&[NAME]),
            N::task("cx.b.b1").uses(&[NAME]),
        ),
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.a.a1", &[NAME]);
    assert_eq!(status_of(&c, "cx.a.a1"), Status::Ready);
    assert_eq!(status_of(&c, "cx.b"), Status::Blocked);
}

#[test]
fn every_awaited_task_sharing_a_name_holds_and_each_is_listed_with_its_own_shared_names() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&["Gear::spin", "Gear::stop"]),
            N::task("cx.a.a2").changes(&["Lever::pull"]),
            N::task("cx.a.a3").creates(&["Bell::ring"]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&["Gear::spin", "Lever::pull"]),
        ],
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(
        holds(&c, "cx.b.b1"),
        vec![
            hold("cx.a.a1", &["Gear::spin"]),
            hold("cx.a.a2", &["Lever::pull"]),
        ]
    );
    let mut blocked_on = node(&c, "cx.b.b1").blocked_on.clone();
    blocked_on.sort();
    assert_eq!(blocked_on, sv(&["cx.a.a1", "cx.a.a2"]));
}

#[test]
fn a_held_task_becomes_ready_once_the_task_holding_it_is_done() {
    let fake = FakeSources::new().with_job(done_job("job-a", 9));
    let c = computed(
        &two_goals(
            N::task("cx.a.a1").creates(&[NAME]).jobs(&["job-a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ),
        &fake,
    );

    assert_ready_ahead(&c, "cx.b.b1", &[]);
}

#[test]
fn a_finished_task_in_an_unfinished_awaited_goal_holds_nothing() {
    let fake = FakeSources::new().with_job(done_job("job-a", 9));
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&[NAME]).jobs(&["job-a"]),
            N::task("cx.a.a2"),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &fake,
    );

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
}

#[test]
fn an_abandoned_task_in_an_awaited_goal_holds_nothing() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&[NAME]).abandoned(),
            N::task("cx.a.a2"),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
}

#[test]
fn sharing_only_a_file_with_awaited_work_does_not_hold() {
    let c = computed(
        &two_goals(
            N::task("cx.a.a1").touches(&["src/shared.rs"]),
            N::task("cx.b.b1").touches(&["src/shared.rs"]),
        ),
        &FakeSources::new(),
    );

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
}

// L2-2

#[test]
fn a_task_sharing_no_name_with_awaited_work_is_ready_and_has_started_ahead_of_the_awaited_goal() {
    let c = computed(
        &two_goals(
            N::task("cx.a.a1").creates(&[NAME]),
            N::task("cx.b.b1").uses(&["Other::thing"]),
        ),
        &FakeSources::new(),
    );

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
    assert!(
        node(&c, "cx.a.a1").ahead_of.is_empty(),
        "nothing above cx.a waits"
    );
}

#[test]
fn a_task_is_ahead_of_each_unfinished_awaited_entry_and_of_no_finished_one() {
    let fake = FakeSources::new().with_job(done_job("job-d", 9));
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1"),
            N::goal("cx.c"),
            N::task("cx.c.c1"),
            N::goal("cx.d"),
            N::task("cx.d.d1").jobs(&["job-d"]),
            N::goal("cx.b").after(&["cx.a", "cx.d", "cx.c"]),
            N::task("cx.b.b1"),
        ],
        &fake,
    );

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a", "cx.c"]);
}

#[test]
fn a_task_awaited_by_a_goal_holds_on_a_shared_name_and_is_otherwise_listed_as_ahead() {
    let nodes = |b1: N| {
        [
            N::task("cx.x").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.x"]),
            b1,
        ]
    };

    let c = computed(
        &nodes(N::task("cx.b.b1").uses(&[NAME])),
        &FakeSources::new(),
    );
    assert_held(&c, "cx.b.b1", "cx.x", &[NAME]);

    let c = computed(&nodes(N::task("cx.b.b1")), &FakeSources::new());
    assert_ready_ahead(&c, "cx.b.b1", &["cx.x"]);
}

#[test]
fn a_task_in_progress_says_what_it_has_started_ahead_of() {
    let fake = FakeSources::new().with_job(jb("job-b", JobState::Running, 9));
    let c = computed(
        &two_goals(N::task("cx.a.a1"), N::task("cx.b.b1").jobs(&["job-b"])),
        &fake,
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::InProgress);
    assert_eq!(node(&c, "cx.b.b1").ahead_of, sv(&["cx.a"]));
}

// L2-3

#[test]
fn a_task_of_another_goal_named_in_after_blocks_until_it_is_done() {
    let nodes = [
        N::goal("cx.a"),
        N::task("cx.a.a1").jobs(&["job-a"]),
        N::goal("cx.b"),
        N::task("cx.b.b1").after(&["cx.a.a1"]),
    ];

    for (what, fake) in [
        ("not started", FakeSources::new()),
        (
            "running",
            FakeSources::new().with_job(jb("job-a", JobState::Running, 9)),
        ),
    ] {
        let c = computed(&nodes, &fake);
        assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked, "{what}");
        assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["cx.a.a1"]), "{what}");
    }

    let c = computed(&nodes, &FakeSources::new().with_job(done_job("job-a", 9)));
    assert_ready_ahead(&c, "cx.b.b1", &[]);
}

#[test]
fn only_the_unfinished_tasks_of_other_goals_are_added_to_blocked_on_at_any_depth() {
    let fake = FakeSources::new().with_job(done_job("job-a", 9));
    let c = computed(
        &[
            N::goal("cx.a"),
            N::goal("cx.a.sub"),
            N::task("cx.a.sub.done").jobs(&["job-a"]),
            N::task("cx.a.sub.open"),
            N::goal("cx.b"),
            N::goal("cx.b.sub"),
            N::task("cx.b.sub.b1").after(&["cx.a.sub.done", "cx.a.sub.open"]),
        ],
        &fake,
    );

    assert_eq!(status_of(&c, "cx.b.sub.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.sub.b1").blocked_on, sv(&["cx.a.sub.open"]));
}

#[test]
fn an_abandoned_task_of_another_goal_counts_as_done_when_its_replacement_is_done() {
    let nodes = [
        N::goal("cx.a"),
        N::task("cx.a.old").abandoned().superseded_by("cx.a.new"),
        N::task("cx.a.new").jobs(&["job-n"]),
        N::goal("cx.b"),
        N::task("cx.b.b1").after(&["cx.a.old"]),
    ];

    let c = computed(&nodes, &FakeSources::new());
    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["cx.a.old"]));

    let c = computed(&nodes, &FakeSources::new().with_job(done_job("job-n", 9)));
    assert_eq!(status_of(&c, "cx.b.b1"), Status::Ready);
}

#[test]
fn a_goal_that_is_not_a_sibling_named_in_a_tasks_after_is_still_waited_for() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1"),
            N::goal("cx.b"),
            N::task("cx.b.b1").after(&["cx.a"]),
        ],
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["cx.a"]));
}

#[test]
fn a_wait_on_a_task_that_has_since_become_a_goal_still_holds() {
    let c = computed(
        &[
            N::goal("cx.g"),
            N::goal("cx.g.a"),
            N::task("cx.g.a.one"),
            N::goal("cx.h"),
            N::task("cx.h.x").after(&["cx.g.a"]),
        ],
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.h.x"), Status::Blocked);
    assert_eq!(node(&c, "cx.h.x").blocked_on, sv(&["cx.g.a"]));
}

#[test]
fn a_loop_through_superseded_work_is_reported_and_nothing_in_it_is_ready() {
    let world = World::new(&[
        N::goal("cx.g").after(&["cx.h.old"]),
        N::task("cx.g.t"),
        N::goal("cx.h"),
        N::task("cx.h.old").abandoned().superseded_by("cx.h.new"),
        N::task("cx.h.new").after(&["cx.g.t"]),
    ]);
    let c = world.compute(&FakeSources::new());
    let tree = world.tree();

    assert_eq!(status_of(&c, "cx.g.t"), Status::Blocked);
    assert_eq!(status_of(&c, "cx.h.new"), Status::Blocked);
    assert!(!tree.problems("cx.h.new").is_empty());
}

#[test]
fn an_awaited_goal_with_only_abandoned_tasks_holds_as_not_planned() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").abandoned(),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1"),
        ],
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["cx.a"]));
}

#[test]
fn the_after_of_an_abandoned_task_closes_no_loop() {
    let world = World::new(&[
        N::goal("cx.g"),
        N::task("cx.g.x").abandoned().after(&["cx.u"]),
        N::task("cx.g.done").jobs(&["job-a"]),
        N::task("cx.u").after(&["cx.g"]),
    ]);
    let c = world.compute(&FakeSources::new().with_job(done_job("job-a", 9)));

    assert_eq!(status_of(&c, "cx.u"), Status::Ready);
    assert!(world.tree().problems("cx.u").is_empty());
}

// The order of the reasons

#[test]
fn a_tasks_own_unfinished_after_comes_before_the_work_a_goal_above_waits_for() {
    let c = computed(
        &[
            N::goal("cx.x"),
            N::task("cx.x.x1"),
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]).after(&["cx.x.x1"]),
        ],
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["cx.x.x1"]));
    assert!(node(&c, "cx.b.b1").ahead_of.is_empty());
}

#[test]
fn a_wait_on_the_operator_comes_before_the_work_a_goal_above_waits_for() {
    let c = computed(
        &two_goals(
            N::task("cx.a.a1").creates(&[NAME]),
            N::task("cx.b.b1").uses(&[NAME]).operator_blocked(),
        ),
        &FakeSources::new(),
    );

    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b1").blocked_on, sv(&["operator"]));
    assert!(node(&c, "cx.b.b1").held_by.is_empty());
    assert!(node(&c, "cx.b.b1").ahead_of.is_empty());
}

#[test]
fn being_held_comes_before_an_unresolved_conflict_and_a_conflict_still_blocks_one_not_held() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]).touches(&["src/shared.rs"]),
            N::task("cx.b.b2").touches(&["src/shared.rs"]),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.a.a1", &[NAME]);
    assert_eq!(status_of(&c, "cx.b.b2"), Status::Blocked);
    assert_eq!(node(&c, "cx.b.b2").blocked_on, sv(&["cx.b.b1"]));
    assert!(node(&c, "cx.b.b2").held_by.is_empty());
    assert!(node(&c, "cx.b.b2").ahead_of.is_empty());
}

// L2-5

#[test]
fn a_task_whose_job_decides_its_status_is_not_relabelled_when_a_goal_above_starts_waiting() {
    let cases = [
        (
            "running",
            jb("job-b", JobState::Running, 9),
            Status::InProgress,
        ),
        ("finished", done_job("job-b", 9), Status::Done),
        ("failed", jb("job-b", JobState::Failed, 9), Status::Blocked),
    ];
    for (what, j, expected) in cases {
        let fake = FakeSources::new().with_job(j);
        let b1 = || N::task("cx.b.b1").uses(&[NAME]).jobs(&["job-b"]);
        let before = computed(
            &[
                N::goal("cx.a"),
                N::task("cx.a.a1").creates(&[NAME]),
                N::goal("cx.b"),
                b1(),
            ],
            &fake,
        );
        let after = computed(&two_goals(N::task("cx.a.a1").creates(&[NAME]), b1()), &fake);

        assert_eq!(status_of(&after, "cx.b.b1"), expected, "job {what}");
        assert_eq!(status_of(&before, "cx.b.b1"), expected, "job {what}");
        assert_eq!(
            node(&after, "cx.b.b1").blocked_on,
            node(&before, "cx.b.b1").blocked_on,
            "job {what}"
        );
        assert!(node(&after, "cx.b.b1").held_by.is_empty(), "job {what}");
    }
}

// L2-6

#[test]
fn an_awaited_goal_with_no_tasks_yet_holds_and_is_named_as_not_planned() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1"),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.a", &[]);
    let why = &node(&c, "cx.b.b1").held_by[0].why;
    assert!(why.contains("not been planned"), "{why}");
}

#[test]
fn an_unplanned_goal_beneath_an_awaited_goal_holds_and_is_the_one_named() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1"),
            N::goal("cx.a.later"),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1"),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.a.later", &[]);
    let why = &node(&c, "cx.b.b1").held_by[0].why;
    assert!(why.contains("not been planned"), "{why}");
}

#[test]
fn an_awaited_goal_with_no_tasks_that_is_declared_done_holds_nothing() {
    let c = computed(
        &[
            N::goal("cx.a").status("done"),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1"),
        ],
        &FakeSources::new(),
    );

    assert_ready_ahead(&c, "cx.b.b1", &[]);
}

// L2-7

#[test]
fn a_wait_is_followed_through_a_chain_of_goals() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::task("cx.a.a1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1"),
            N::goal("cx.c").after(&["cx.b"]),
            N::task("cx.c.c1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.c.c1", "cx.a.a1", &[NAME]);
    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
}

#[test]
fn a_wait_declared_higher_up_reaches_tasks_in_nested_goals_on_both_sides() {
    let c = computed(
        &[
            N::goal("cx.a"),
            N::goal("cx.a.sub"),
            N::task("cx.a.sub.a1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::goal("cx.b.mid"),
            N::goal("cx.b.mid.deep"),
            N::task("cx.b.mid.deep.t").uses(&[NAME]),
            N::task("cx.b.mid.deep.u"),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.mid.deep.t", "cx.a.sub.a1", &[NAME]);
    assert_ready_ahead(&c, "cx.b.mid.deep.u", &["cx.a"]);
}

#[test]
fn an_awaited_tasks_own_wait_on_another_task_is_followed() {
    let c = computed(
        &[
            N::goal("cx.x"),
            N::task("cx.x.x1").creates(&[NAME]),
            N::goal("cx.a"),
            N::task("cx.a.a1").after(&["cx.x.x1"]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.x.x1", &[NAME]);
}

#[test]
fn the_waits_of_the_goals_above_an_awaited_task_are_followed() {
    let c = computed(
        &[
            N::goal("cx.d"),
            N::task("cx.d.d1").creates(&[NAME]),
            N::goal("cx.c").after(&["cx.d"]),
            N::task("cx.c.c1"),
            N::goal("cx.a"),
            N::task("cx.a.a1").after(&["cx.c.c1"]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.d.d1", &[NAME]);
}

#[test]
fn an_abandoned_awaited_goal_is_replaced_by_the_goal_that_superseded_it() {
    let c = computed(
        &[
            N::goal("cx.a").abandoned().superseded_by("cx.c"),
            N::task("cx.a.a1"),
            N::goal("cx.c"),
            N::task("cx.c.c1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_held(&c, "cx.b.b1", "cx.c.c1", &[NAME]);
}

#[test]
fn an_abandoned_awaited_goal_with_no_replacement_holds_nothing() {
    let c = computed(
        &[
            N::goal("cx.a").abandoned(),
            N::task("cx.a.a1").creates(&[NAME]),
            N::goal("cx.b").after(&["cx.a"]),
            N::task("cx.b.b1").uses(&[NAME]),
        ],
        &FakeSources::new(),
    );

    assert_ready_ahead(&c, "cx.b.b1", &[]);
}

// L2-9

fn with_name(n: N, list: &str, name: &str) -> N {
    match list {
        "creates" => n.creates(&[name]),
        "changes" => n.changes(&[name]),
        "uses" => n.uses(&[name]),
        other => panic!("no interface list {other}"),
    }
}

#[test]
fn a_name_holds_across_goals_exactly_when_it_would_be_a_conflict_between_sibling_tasks() {
    let lists = ["creates", "changes", "uses"];
    let spellings = [
        (NAME, NAME),
        (NAME, "  Widget::new "),
        (NAME, "widget::new"),
    ];
    for awaited in lists {
        for waiting in lists {
            for (left, right) in spellings {
                let case = format!("{awaited} {left:?} / {waiting} {right:?}");

                let siblings = World::new(&[
                    with_name(N::task("cx.a"), awaited, left),
                    with_name(N::task("cx.b"), waiting, right),
                ]);
                let conflict_names: Vec<String> = conflicts(&siblings.tree(), "cx")
                    .conflicts
                    .into_iter()
                    .flat_map(|c| match c.detail {
                        ConflictDetail::Names { names } => names,
                        _ => Vec::new(),
                    })
                    .collect();

                let c = computed(
                    &two_goals(
                        with_name(N::task("cx.a.a1"), awaited, left),
                        with_name(N::task("cx.b.b1"), waiting, right),
                    ),
                    &FakeSources::new(),
                );
                let held_names: Vec<String> = node(&c, "cx.b.b1")
                    .held_by
                    .iter()
                    .flat_map(|h| h.names.clone())
                    .collect();

                assert_eq!(held_names, conflict_names, "{case}");
                let expected = if conflict_names.is_empty() {
                    Status::Ready
                } else {
                    Status::Blocked
                };
                assert_eq!(status_of(&c, "cx.b.b1"), expected, "{case}");
            }
        }
    }
}

// L2-4

/// Compute on another thread, so a loop that never ends fails the test.
fn computed_in_time(nodes: Vec<N>) -> Computed {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(computed(&nodes, &FakeSources::new()));
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .expect("the computation did not finish over a loop of waits")
}

fn assert_none_ready(c: &Computed, ids: &[&str]) {
    for id in ids {
        assert_ne!(status_of(c, id), Status::Ready, "{id} is in a loop");
    }
}

#[test]
fn a_loop_through_goals_leaves_no_node_in_it_ready_even_without_a_shared_name() {
    let c = computed_in_time(two_goals(
        N::task("cx.a.a1").after(&["cx.b.b1"]),
        N::task("cx.b.b1"),
    ));

    assert_none_ready(&c, &["cx.a", "cx.a.a1", "cx.b", "cx.b.b1"]);
}

#[test]
fn a_loop_through_three_goals_leaves_no_task_in_it_ready() {
    let c = computed_in_time(vec![
        N::goal("cx.a"),
        N::task("cx.a.a1").after(&["cx.c.c1"]),
        N::goal("cx.b").after(&["cx.a"]),
        N::task("cx.b.b1"),
        N::goal("cx.c").after(&["cx.b"]),
        N::task("cx.c.c1"),
    ]);

    assert_none_ready(&c, &["cx.a.a1", "cx.b.b1", "cx.c.c1"]);
}

#[test]
fn two_tasks_of_different_goals_waiting_on_each_other_are_both_blocked() {
    let c = computed_in_time(vec![
        N::goal("cx.a"),
        N::task("cx.a.a1").after(&["cx.b.b1"]),
        N::goal("cx.b"),
        N::task("cx.b.b1").after(&["cx.a.a1"]),
    ]);

    assert_eq!(status_of(&c, "cx.a.a1"), Status::Blocked);
    assert_eq!(status_of(&c, "cx.b.b1"), Status::Blocked);
}

#[test]
fn two_tasks_of_one_goal_both_waiting_for_the_same_goal_are_not_a_loop() {
    let c = computed_in_time(vec![
        N::goal("cx.a"),
        N::task("cx.a.a1"),
        N::goal("cx.b").after(&["cx.a"]),
        N::task("cx.b.b1"),
        N::task("cx.b.b2"),
    ]);

    assert_ready_ahead(&c, "cx.b.b1", &["cx.a"]);
    assert_ready_ahead(&c, "cx.b.b2", &["cx.a"]);
}

// ---------------------------------------------------------------------------
// Done means the work reached the default branch
// ---------------------------------------------------------------------------

fn into_branch(branch: &str) -> Landed {
    Landed::No {
        branch: Some(branch.to_string()),
    }
}

fn not_known(why: &str) -> Landed {
    Landed::Unknown {
        why: why.to_string(),
    }
}

/// A succeeded job `job-1` whose own PR, number 7, merged and `landed` so.
fn job_merged(landed: Landed) -> FakeSources {
    let url = pr_url("owner/repo", 7);
    FakeSources::new()
        .with_job(done_job("job-1", 9).pr_url(&url))
        .with_pr(
            pr_facts(&url, PrStatus::Merged)
                .merged_at(at(12, 0))
                .landed(landed),
        )
}

/// The task `cx.t` of `job-1`, with PR number 8 linked by hand.
fn task_with_hand_pr() -> N {
    N::task("cx.t")
        .jobs(&["job-1"])
        .prs(&[&pr_url("owner/repo", 8)])
}

fn merged_8() -> lambert_core::sources::PrFacts {
    pr_facts(&pr_url("owner/repo", 8), PrStatus::Merged)
}

#[test]
fn a_task_merged_into_another_branch_is_in_progress_and_says_which_branch() {
    let n = lone(
        N::task("cx.t").jobs(&["job-1"]),
        &job_merged(into_branch("feature/base")),
    );
    assert_eq!(n.status, Status::InProgress);
    assert_eq!(n.not_done_because, Some(into_branch("feature/base")));
}

#[test]
fn a_task_whose_merge_is_not_known_to_be_on_main_is_in_progress_and_says_why() {
    let n = lone(
        N::task("cx.t").jobs(&["job-1"]),
        &job_merged(not_known("the clone is behind")),
    );
    assert_eq!(n.status, Status::InProgress);
    assert_eq!(n.not_done_because, Some(not_known("the clone is behind")));
}

#[test]
fn a_host_that_does_not_say_whether_a_merge_landed_never_makes_a_task_done() {
    let n = lone(
        N::task("cx.t").jobs(&["job-1"]),
        &job_merged(Landed::default()),
    );
    assert_eq!(n.status, Status::InProgress);
    assert_eq!(n.not_done_because, Some(not_known("the host did not say")));
}

#[test]
fn a_done_task_and_a_task_with_an_open_pr_give_no_reason_for_not_being_done() {
    let done = lone(N::task("cx.t").jobs(&["job-1"]), &job_merged(Landed::Yes));
    assert_eq!(done.status, Status::Done);
    assert_eq!(done.not_done_because, None);

    let url = pr_url("owner/repo", 7);
    let open = with_job_and_pr(
        FakeSources::new(),
        done_job("job-1", 9).pr_url(&url),
        PrStatus::Open,
    );
    let n = lone(N::task("cx.t").jobs(&["job-1"]), &open);
    assert_eq!(n.not_done_because, None);
}

#[test]
fn a_goal_is_not_done_while_a_task_beneath_it_is_merged_off_main_and_says_so() {
    let nodes = [
        N::goal("cx.g"),
        N::task("cx.g.a").jobs(&["job-1"]),
        N::task("cx.g.b").jobs(&["job-2"]),
    ];
    let fake = job_merged(into_branch("feature/base")).with_job(done_job("job-2", 9));
    let c = computed(&nodes, &fake);
    for id in ["cx.g", "cx"] {
        assert_eq!(status_of(&c, id), Status::InProgress, "{id}");
        assert_eq!(
            node(&c, id).not_done_because,
            Some(into_branch("feature/base")),
            "{id}"
        );
    }
    assert_eq!(node(&c, "cx.g.b").not_done_because, None);
}

#[test]
fn a_goal_prefers_a_certain_off_main_reason_over_an_unknown_one() {
    let other = pr_url("owner/repo", 9);
    for (first, second) in [
        (not_known("offline"), into_branch("feature/base")),
        (into_branch("feature/base"), not_known("offline")),
    ] {
        let fake = job_merged(first)
            .with_job(done_job("job-2", 9).pr_url(&other))
            .with_pr(pr_facts(&other, PrStatus::Merged).landed(second));
        let c = computed(
            &[
                N::goal("cx.g"),
                N::task("cx.g.a").jobs(&["job-1"]),
                N::task("cx.g.b").jobs(&["job-2"]),
            ],
            &fake,
        );
        assert_eq!(
            node(&c, "cx.g").not_done_because,
            Some(into_branch("feature/base"))
        );
    }
}

#[test]
fn a_later_pr_on_main_linked_by_hand_completes_the_task_and_its_goal() {
    for landed in [into_branch("feature/base"), not_known("offline")] {
        let fake = job_merged(landed.clone()).with_pr(merged_8().merged_at(at(13, 0)));
        let c = computed(
            &[
                N::goal("cx.g"),
                N::task("cx.g.t")
                    .jobs(&["job-1"])
                    .prs(&[&pr_url("owner/repo", 8)]),
            ],
            &fake,
        );
        for id in ["cx.g.t", "cx.g", "cx"] {
            assert_eq!(status_of(&c, id), Status::Done, "{id} after {landed:?}");
            assert_eq!(node(&c, id).not_done_because, None, "{id}");
        }
    }
}

#[test]
fn a_hand_linked_pr_on_main_counts_when_the_merge_times_cannot_show_it_is_earlier() {
    for (what, second) in [
        ("no merge time", merged_8()),
        ("same merge time", merged_8().merged_at(at(12, 0))),
    ] {
        let fake = job_merged(into_branch("feature/base")).with_pr(second);
        assert_eq!(
            lone(task_with_hand_pr(), &fake).status,
            Status::Done,
            "{what}"
        );
    }
}

#[test]
fn a_hand_linked_pr_does_not_complete_a_task_unless_it_is_on_main_and_not_earlier() {
    let url = pr_url("owner/repo", 8);
    for (what, second) in [
        ("merged earlier", merged_8().merged_at(at(11, 0))),
        (
            "merged off main",
            merged_8()
                .merged_at(at(13, 0))
                .landed(into_branch("feature/base")),
        ),
        (
            "not known to be on main",
            merged_8().merged_at(at(13, 0)).landed(not_known("offline")),
        ),
        (
            "still open",
            pr_facts(&url, PrStatus::Open).landed(Landed::Yes),
        ),
    ] {
        let fake = job_merged(into_branch("feature/base")).with_pr(second);
        assert_eq!(
            lone(task_with_hand_pr(), &fake).status,
            Status::InProgress,
            "{what}"
        );
    }
}

#[test]
fn a_pr_that_only_another_job_reported_does_not_complete_a_task() {
    let older = pr_url("owner/repo", 8);
    let fake = job_merged(into_branch("feature/base"))
        .with_job(done_job("job-0", 8).pr_url(&older))
        .with_pr(merged_8().merged_at(at(13, 0)));
    let n = lone(N::task("cx.t").jobs(&["job-0", "job-1"]), &fake);
    assert_eq!(n.status, Status::InProgress);
}

#[test]
fn the_jobs_own_pr_listed_by_hand_under_another_spelling_does_not_vouch_for_itself() {
    let own = pr_url("owner/repo", 7);
    let spelled = "https://example.test/Owner/Repo/pull/7";
    // Facts cached under the other spelling say it landed; they are not asked.
    let fake = job_merged(into_branch("feature/base"))
        .canonical(spelled, &own)
        .with_pr(pr_facts(spelled, PrStatus::Merged));
    let n = lone(
        N::task("cx.t")
            .jobs(&["job-1"])
            .prs(&[spelled, "owner/repo#7"]),
        &fake,
    );
    assert_eq!(n.status, Status::InProgress);
}

#[test]
fn a_closed_job_pr_stays_blocked_even_with_a_hand_linked_pr_on_main() {
    let own = pr_url("owner/repo", 7);
    let fake = with_job_and_pr(
        FakeSources::new(),
        done_job("job-1", 9).pr_url(&own),
        PrStatus::Closed,
    )
    .with_pr(merged_8());
    assert_eq!(lone(task_with_hand_pr(), &fake).status, Status::Blocked);
}
