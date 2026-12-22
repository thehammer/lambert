//! The link-layer rules, stated as tests over a synthetic repository tree and
//! a scripted host ([`common::FakeSources`]).
//!
//! Every test works on a copy of `tests/fixtures/board/` inside a temp dir.
//!
//! Fixture facts the tests lean on: the framed root `demo` with the goal
//! `demo.server` (tasks `demo.server.api` and `demo.server.store`), the
//! childless goal `demo.empty`, and the tasks `demo.client`, `demo.docs` and
//! `demo.plain`.
//!
//! - `demo.client` lists jobs `job-fm` and `job-gone`, PRs `owner/repo#7` and
//!   `https://example.test/owner/repo/pull/9`, and plan docs
//!   `.claude/plans/client.md` (present) and `.claude/plans/missing.md`
//!   (absent).
//! - `demo.docs` lists `.claude/plans/docs.md`.
//! - `demo.server.api` and `demo.server.store` list `.claude/plans/shared-a.md`
//!   and `.claude/plans/shared-b.md`.
//!
//! The fake host is told, per test, which of those plan docs "exist": the
//! default script (`board_fake`) gives `client.md` the heading "Client plan",
//! `docs.md` "Docs plan" and both `shared-*.md` the same heading "Shared plan".

mod common;

use std::path::PathBuf;

use common::{job, pr_facts, pr_url, print, sha, FakeSources, JobFactsExt};
use lambert_core::links::{link_all, LinkItem, LinkProblem, LinkedVia, Links};
use lambert_core::scan::Repository;
use lambert_core::sources::{JobState, PrStatus};
use lambert_core::tree::Tree;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn board() -> (TempDir, Tree) {
    let dir = common::copy_fixture("board");
    let repo = Repository::new(dir.path().to_path_buf());
    let tree = Tree::build(&repo.scan());
    (dir, tree)
}

fn plan(dir: &TempDir, name: &str) -> PathBuf {
    dir.path().join(".claude/plans").join(name)
}

/// The fake host with the fixture's present plan docs fingerprinted.
fn board_fake(dir: &TempDir) -> FakeSources {
    FakeSources::new()
        .with_doc(
            plan(dir, "client.md"),
            print("client-bytes", Some("Client plan"), &[]),
        )
        .with_doc(
            plan(dir, "docs.md"),
            print("docs-bytes", Some("Docs plan"), &[]),
        )
        .with_doc(
            plan(dir, "shared-a.md"),
            print("shared-a-bytes", Some("Shared plan"), &[]),
        )
        .with_doc(
            plan(dir, "shared-b.md"),
            print("shared-b-bytes", Some("Shared plan"), &[]),
        )
}

fn links_of(dir: &TempDir, tree: &Tree, fake: &FakeSources) -> Links {
    link_all(tree, fake, dir.path())
}

/// `(job id, via)` pairs linked to `node`, sorted.
fn jobs_on(links: &Links, node: &str) -> Vec<(String, LinkedVia)> {
    let mut v: Vec<_> = links
        .node(node)
        .unwrap_or_else(|| panic!("no links entry for {node}"))
        .jobs
        .iter()
        .map(|j| (j.id.clone(), j.linked_via))
        .collect();
    v.sort();
    v
}

/// How each link to `job_id` on `node` was found (one entry per link).
fn job_via(links: &Links, node: &str, job_id: &str) -> Vec<LinkedVia> {
    jobs_on(links, node)
        .into_iter()
        .filter(|(id, _)| id == job_id)
        .map(|(_, via)| via)
        .collect()
}

/// `(url, via)` pairs linked to `node`, sorted.
fn prs_on(links: &Links, node: &str) -> Vec<(String, LinkedVia)> {
    let mut v: Vec<_> = links
        .node(node)
        .unwrap_or_else(|| panic!("no links entry for {node}"))
        .prs
        .iter()
        .map(|p| (p.url.clone(), p.linked_via))
        .collect();
    v.sort();
    v
}

/// Every node `job_id` is linked to, sorted.
fn nodes_linked_to_job(tree: &Tree, links: &Links, job_id: &str) -> Vec<String> {
    let mut v: Vec<String> = tree
        .nodes()
        .iter()
        .map(|f| f.node.node_id.clone())
        .filter(|id| {
            links
                .node(id)
                .is_some_and(|n| n.jobs.iter().any(|j| j.id == job_id))
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

fn s(x: &str) -> String {
    x.to_string()
}

// ---------------------------------------------------------------------------
// L4a-1: a job's Node: line links it to the node it names
// ---------------------------------------------------------------------------

#[test]
fn a_job_whose_plan_names_a_node_is_linked_to_that_node_by_job_description() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(
        job("j1")
            .state(JobState::Running)
            .names_nodes(&["demo.client"]),
    );
    let links = links_of(&dir, &tree, &fake);

    let linked = links
        .node("demo.client")
        .unwrap()
        .jobs
        .iter()
        .find(|j| j.id == "j1")
        .unwrap();
    assert_eq!(linked.linked_via, LinkedVia::JobDescription);
    assert_eq!(linked.state, JobState::Running);
    assert_eq!(linked.facts.as_ref().unwrap().id, "j1");
    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.client")]
    );
}

#[test]
fn a_job_whose_plan_names_a_node_that_does_not_exist_is_linked_to_nothing() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("j1").names_nodes(&["demo.nope"]));
    let links = links_of(&dir, &tree, &fake);

    assert!(nodes_linked_to_job(&tree, &links, "j1").is_empty());
    assert!(links.node("demo.nope").is_none());
    assert!(links.job_description_targets_with_children.is_empty());
}

#[test]
fn a_job_whose_plan_names_a_goal_with_children_is_reported_as_targeting_a_framed_goal() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("j-goal").names_nodes(&["demo.server"]));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        links.job_description_targets_with_children,
        vec![s("j-goal")]
    );
    assert_eq!(
        jobs_on(&links, "demo.server"),
        vec![(s("j-goal"), LinkedVia::JobDescription)]
    );
}

#[test]
fn a_job_whose_plan_names_a_task_or_a_childless_goal_is_not_reported_as_targeting_a_framed_goal() {
    let (dir, tree) = board();
    let fake = board_fake(&dir)
        .with_job(job("j-task").names_nodes(&["demo.client"]))
        .with_job(job("j-empty").names_nodes(&["demo.empty"]));
    let links = links_of(&dir, &tree, &fake);

    assert!(links.job_description_targets_with_children.is_empty());
    assert_eq!(
        jobs_on(&links, "demo.empty"),
        vec![(s("j-empty"), LinkedVia::JobDescription)]
    );
}

#[test]
fn a_job_whose_plan_names_several_nodes_is_linked_to_each_of_them() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("j1").names_nodes(&[
        "demo.client",
        "demo.docs",
        "demo.nope",
    ]));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.client"), s("demo.docs")]
    );
}

// ---------------------------------------------------------------------------
// L4a-2: a job's plan is one of the node's plan_docs
// ---------------------------------------------------------------------------

#[test]
fn a_job_whose_plan_source_is_a_nodes_plan_doc_path_is_linked_by_plan_doc() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("j1").plan_source(plan(&dir, "client.md")));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        job_via(&links, "demo.client", "j1"),
        vec![LinkedVia::PlanDoc]
    );
    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.client")]
    );
}

#[test]
fn a_job_whose_plan_has_the_same_sha256_as_a_nodes_plan_doc_is_linked_by_plan_doc() {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan(print("docs-bytes", Some("Retitled"), &[])));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        jobs_on(&links, "demo.docs"),
        vec![(s("j1"), LinkedVia::PlanDoc)]
    );
    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.docs")]
    );
}

#[test]
fn a_job_whose_plan_first_heading_matches_exactly_one_plan_doc_is_linked_by_plan_doc() {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan(print("edited-bytes", Some("Docs plan"), &[])));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        jobs_on(&links, "demo.docs"),
        vec![(s("j1"), LinkedVia::PlanDoc)]
    );
    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.docs")]
    );
}

#[test]
fn a_job_whose_plan_first_heading_is_shared_by_plan_docs_of_different_nodes_is_linked_to_none_of_them(
) {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan(print("edited-bytes", Some("Shared plan"), &[])));
    let links = links_of(&dir, &tree, &fake);

    assert!(nodes_linked_to_job(&tree, &links, "j1").is_empty());
}

#[test]
fn a_job_whose_plan_heading_matches_no_plan_doc_is_linked_to_nothing() {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan(print("edited-bytes", Some("Unrelated"), &[])));
    let links = links_of(&dir, &tree, &fake);

    assert!(nodes_linked_to_job(&tree, &links, "j1").is_empty());
}

#[test]
fn a_job_with_no_plan_and_no_plan_source_is_linked_to_nothing() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("j1"));
    let links = links_of(&dir, &tree, &fake);

    assert!(nodes_linked_to_job(&tree, &links, "j1").is_empty());
}

#[test]
fn plan_source_outranks_a_sha256_match_on_a_different_plan_doc() {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan_source(plan(&dir, "client.md")).plan(print(
            "docs-bytes",
            Some("Docs plan"),
            &[],
        )));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.client")]
    );
}

#[test]
fn a_sha256_match_outranks_a_heading_match_on_a_different_plan_doc() {
    let (dir, tree) = board();
    let fake =
        board_fake(&dir).with_job(job("j1").plan(print("client-bytes", Some("Docs plan"), &[])));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.client")]
    );
}

#[test]
fn a_plan_source_outside_every_plan_doc_does_not_stop_the_sha256_match() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(
        job("j1")
            .plan_source(dir.path().join("elsewhere/copy.md"))
            .plan(print("docs-bytes", None, &[])),
    );
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        nodes_linked_to_job(&tree, &links, "j1"),
        vec![s("demo.docs")]
    );
}

#[test]
fn relative_plan_docs_resolve_against_the_root_passed_in() {
    let (dir, tree) = board();
    let fake = board_fake(&dir);
    let links = links_of(&dir, &tree, &fake);

    let refs = &links.node("demo.docs").unwrap().plan_docs;
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, plan(&dir, "docs.md"));
    assert!(refs[0].path.is_absolute());
    assert!(fake.doc_print_calls().contains(&plan(&dir, "docs.md")));
}

// ---------------------------------------------------------------------------
// L4a-3: front matter, derivation and strength
// ---------------------------------------------------------------------------

#[test]
fn a_job_listed_in_front_matter_and_also_derivable_appears_once_as_front_matter() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(
        job("job-fm")
            .state(JobState::Running)
            .names_nodes(&["demo.client"])
            .plan_source(plan(&dir, "client.md")),
    );
    let links = links_of(&dir, &tree, &fake);

    let on_client = jobs_on(&links, "demo.client");
    assert_eq!(
        on_client.iter().filter(|(id, _)| id == "job-fm").count(),
        1,
        "linked more than once: {on_client:?}"
    );
    assert!(on_client.contains(&(s("job-fm"), LinkedVia::FrontMatter)));
}

#[test]
fn a_job_listed_in_front_matter_carries_the_hosts_state_and_facts() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("job-fm").state(JobState::Awaiting));
    let links = links_of(&dir, &tree, &fake);

    let linked = links
        .node("demo.client")
        .unwrap()
        .jobs
        .iter()
        .find(|j| j.id == "job-fm")
        .unwrap();
    assert_eq!(linked.state, JobState::Awaiting);
    assert_eq!(linked.facts.as_ref().unwrap().title, "Job job-fm");
}

#[test]
fn a_job_found_by_both_job_description_and_plan_doc_appears_once_as_job_description() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(
        job("j1")
            .names_nodes(&["demo.client"])
            .plan_source(plan(&dir, "client.md")),
    );
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        job_via(&links, "demo.client", "j1"),
        vec![LinkedVia::JobDescription]
    );
}

#[test]
fn the_pull_request_of_a_linked_job_is_linked_by_mother_job_with_its_cached_status() {
    let (dir, tree) = board();
    let url = pr_url("owner/repo", 12);
    let fake = board_fake(&dir)
        .with_job(job("j1").names_nodes(&["demo.docs"]).pr_url(&url))
        .with_pr(pr_facts(&url, PrStatus::Merged));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        prs_on(&links, "demo.docs"),
        vec![(url.clone(), LinkedVia::MotherJob)]
    );
    let linked = &links.node("demo.docs").unwrap().prs[0];
    assert_eq!(linked.status, PrStatus::Merged);
    assert_eq!(linked.facts.as_ref().unwrap().url, url);
}

#[test]
fn the_pull_request_of_a_linked_job_has_unknown_status_when_the_host_has_nothing_cached() {
    let (dir, tree) = board();
    let url = pr_url("owner/repo", 13);
    let fake = board_fake(&dir).with_job(job("j1").names_nodes(&["demo.docs"]).pr_url(&url));
    let links = links_of(&dir, &tree, &fake);

    let linked = &links.node("demo.docs").unwrap().prs[0];
    assert_eq!(linked.url, url);
    assert_eq!(linked.status, PrStatus::Unknown);
    assert!(linked.facts.is_none());
    assert_eq!(linked.linked_via, LinkedVia::MotherJob);
}

#[test]
fn the_pull_request_of_a_job_linked_to_no_node_is_linked_to_no_node() {
    let (dir, tree) = board();
    let url = pr_url("owner/repo", 14);
    let fake = board_fake(&dir)
        .with_job(job("stray").pr_url(&url))
        .with_pr(pr_facts(&url, PrStatus::Open));
    let links = links_of(&dir, &tree, &fake);

    for f in tree.nodes() {
        let id = &f.node.node_id;
        assert!(
            !prs_on(&links, id).iter().any(|(u, _)| *u == url),
            "{id} links the stray job's PR"
        );
    }
}

#[test]
fn a_pull_request_listed_in_front_matter_by_short_reference_is_linked_under_its_canonical_url() {
    let (dir, tree) = board();
    let url = pr_url("owner/repo", 7);
    let fake = board_fake(&dir).with_pr(pr_facts(&url, PrStatus::Open));
    let links = links_of(&dir, &tree, &fake);

    let on_client = prs_on(&links, "demo.client");
    assert!(
        on_client.contains(&(url.clone(), LinkedVia::FrontMatter)),
        "{on_client:?}"
    );
    let linked = links
        .node("demo.client")
        .unwrap()
        .prs
        .iter()
        .find(|p| p.url == url)
        .unwrap();
    assert_eq!(linked.status, PrStatus::Open);
    assert!(fake.canonical_pr_calls().contains(&s("owner/repo#7")));
}

#[test]
fn a_pull_request_listed_in_front_matter_by_url_is_linked_under_that_url() {
    let (dir, tree) = board();
    let fake = board_fake(&dir);
    let links = links_of(&dir, &tree, &fake);

    let url = "https://example.test/owner/repo/pull/9".to_string();
    let on_client = prs_on(&links, "demo.client");
    assert!(
        on_client.contains(&(url.clone(), LinkedVia::FrontMatter)),
        "{on_client:?}"
    );
    let linked = links
        .node("demo.client")
        .unwrap()
        .prs
        .iter()
        .find(|p| p.url == url)
        .unwrap();
    assert_eq!(linked.status, PrStatus::Unknown);
    assert!(linked.facts.is_none());
}

#[test]
fn a_pull_request_listed_in_front_matter_and_reported_by_a_linked_job_appears_once_as_front_matter()
{
    let (dir, tree) = board();
    let url = pr_url("owner/repo", 7);
    let fake = board_fake(&dir).with_job(job("job-fm").pr_url(&url));
    let links = links_of(&dir, &tree, &fake);

    let on_client = prs_on(&links, "demo.client");
    assert_eq!(
        on_client.iter().filter(|(u, _)| *u == url).count(),
        1,
        "linked more than once: {on_client:?}"
    );
    assert!(on_client.contains(&(url, LinkedVia::FrontMatter)));
}

// ---------------------------------------------------------------------------
// L4a-4: broken references surface as problems
// ---------------------------------------------------------------------------

#[test]
fn a_job_id_in_front_matter_that_the_host_does_not_know_is_linked_as_unknown_with_a_problem() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("job-fm"));
    let links = links_of(&dir, &tree, &fake);

    let node = links.node("demo.client").unwrap();
    let gone = node
        .jobs
        .iter()
        .find(|j| j.id == "job-gone")
        .expect("job-gone is listed");
    assert_eq!(gone.state, JobState::Unknown);
    assert_eq!(gone.linked_via, LinkedVia::FrontMatter);
    assert!(gone.facts.is_none());
    assert!(node.problems.contains(&LinkProblem::JobMissing));
    // The known job beside it is unaffected.
    assert!(node
        .jobs
        .iter()
        .any(|j| j.id == "job-fm" && j.state == JobState::Queued));
}

#[test]
fn a_plan_doc_that_does_not_exist_is_listed_as_missing_with_a_problem() {
    let (dir, tree) = board();
    let fake = board_fake(&dir);
    let links = links_of(&dir, &tree, &fake);

    let node = links.node("demo.client").unwrap();
    let by_path = |name: &str| {
        node.plan_docs
            .iter()
            .find(|d| d.path == plan(&dir, name))
            .unwrap_or_else(|| panic!("{name} is listed"))
    };
    assert!(by_path("client.md").exists);
    assert!(!by_path("missing.md").exists);
    assert!(node.problems.contains(&LinkProblem::PlanDocMissing));
}

#[test]
fn a_node_with_nothing_broken_has_no_link_problems() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(job("job-fm"));
    let links = links_of(&dir, &tree, &fake);

    for id in [
        "demo.docs",
        "demo.plain",
        "demo.server",
        "demo.server.api",
        "demo.server.store",
    ] {
        assert!(links.node(id).unwrap().problems.is_empty(), "{id}");
    }
}

#[test]
fn a_node_with_no_links_has_an_empty_entry() {
    let (dir, tree) = board();
    let fake = board_fake(&dir);
    let links = links_of(&dir, &tree, &fake);

    let plain = links.node("demo.plain").unwrap();
    assert!(plain.jobs.is_empty());
    assert!(plain.prs.is_empty());
    assert!(plain.plan_docs.is_empty());
    assert!(plain.problems.is_empty());
}

// ---------------------------------------------------------------------------
// derived_via
// ---------------------------------------------------------------------------

#[test]
fn derived_via_names_how_a_linked_job_or_pull_request_is_linked() {
    let (dir, tree) = board();
    let desc_pr = pr_url("owner/repo", 21);
    let fake = board_fake(&dir)
        .with_job(job("job-fm"))
        .with_job(job("j-desc").names_nodes(&["demo.client"]).pr_url(&desc_pr))
        .with_job(job("j-doc").plan_source(plan(&dir, "client.md")));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        links.derived_via("demo.client", LinkItem::Job("job-fm")),
        Some(LinkedVia::FrontMatter)
    );
    assert_eq!(
        links.derived_via("demo.client", LinkItem::Job("j-desc")),
        Some(LinkedVia::JobDescription)
    );
    assert_eq!(
        links.derived_via("demo.client", LinkItem::Job("j-doc")),
        Some(LinkedVia::PlanDoc)
    );
    assert_eq!(
        links.derived_via("demo.client", LinkItem::Pr(&pr_url("owner/repo", 7))),
        Some(LinkedVia::FrontMatter)
    );
    assert_eq!(
        links.derived_via("demo.client", LinkItem::Pr(&desc_pr)),
        Some(LinkedVia::MotherJob)
    );
}

#[test]
fn derived_via_is_none_for_an_item_that_is_not_linked_to_that_node() {
    let (dir, tree) = board();
    let fake = board_fake(&dir)
        .with_job(job("job-fm"))
        .with_job(job("elsewhere").names_nodes(&["demo.docs"]));
    let links = links_of(&dir, &tree, &fake);

    assert_eq!(
        links.derived_via("demo.client", LinkItem::Job("elsewhere")),
        None
    );
    assert_eq!(
        links.derived_via("demo.client", LinkItem::Job("no-such-job")),
        None
    );
    assert_eq!(
        links.derived_via(
            "demo.client",
            LinkItem::Pr("https://example.test/owner/repo/pull/999")
        ),
        None
    );
    assert_eq!(
        links.derived_via("demo.docs", LinkItem::Job("job-fm")),
        None
    );
    assert_eq!(
        links.derived_via("demo.nope", LinkItem::Job("job-fm")),
        None
    );
}

// ---------------------------------------------------------------------------
// The host boundary
// ---------------------------------------------------------------------------

#[test]
fn the_host_is_asked_about_pull_requests_only_by_canonical_url() {
    let (dir, tree) = board();
    let fake = board_fake(&dir)
        .with_job(job("job-fm").pr_url(&pr_url("owner/repo", 7)))
        .with_job(
            job("j1")
                .names_nodes(&["demo.docs"])
                .pr_url(&pr_url("owner/repo", 12)),
        );
    let _ = links_of(&dir, &tree, &fake);

    let calls = fake.pr_calls();
    assert!(!calls.is_empty());
    for url in &calls {
        assert!(
            url.starts_with("https://example.test/") && !url.contains('#'),
            "pr() was asked about a non-canonical reference: {url}"
        );
    }
    // The raw short reference went through canonical_pr, not straight to pr().
    assert!(fake.canonical_pr_calls().contains(&s("owner/repo#7")));
    assert!(calls.contains(&pr_url("owner/repo", 7)));
}

#[test]
fn linking_reads_no_path_outside_the_repository_root() {
    let (dir, tree) = board();
    let fake = board_fake(&dir).with_job(
        job("j1")
            .plan_source(PathBuf::from("/elsewhere/not-mine.md"))
            .plan(print("x", Some("X"), &[])),
    );
    let _ = links_of(&dir, &tree, &fake);

    let calls = fake.doc_print_calls();
    assert!(!calls.is_empty());
    for path in calls {
        assert!(
            path.starts_with(dir.path()),
            "{} is outside the root",
            path.display()
        );
    }
}

#[test]
fn linking_is_derived_afresh_on_every_call_from_what_the_host_reports() {
    let (dir, tree) = board();
    let before = links_of(&dir, &tree, &board_fake(&dir));
    assert!(jobs_on(&before, "demo.docs").is_empty());

    let fake = board_fake(&dir).with_job(job("j1").names_nodes(&["demo.docs"]));
    let after = links_of(&dir, &tree, &fake);
    assert_eq!(
        jobs_on(&after, "demo.docs"),
        vec![(s("j1"), LinkedVia::JobDescription)]
    );

    let gone = links_of(&dir, &tree, &board_fake(&dir));
    assert!(jobs_on(&gone, "demo.docs").is_empty());
}

#[test]
fn sha256_helper_fingerprints_equal_bytes_equally() {
    // Guards the test support the tier tests lean on.
    assert_eq!(sha("a"), sha("a"));
    assert_ne!(sha("a"), sha("b"));
}

// ---------------------------------------------------------------------------
// Serialised shapes are snake_case (they cross the host boundary)
// ---------------------------------------------------------------------------

fn json<T: serde::Serialize>(v: T) -> String {
    serde_json::to_value(v)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn linked_via_serialises_as_snake_case() {
    assert_eq!(json(LinkedVia::FrontMatter), "front_matter");
    assert_eq!(json(LinkedVia::JobDescription), "job_description");
    assert_eq!(json(LinkedVia::PlanDoc), "plan_doc");
    assert_eq!(json(LinkedVia::MotherJob), "mother_job");
}

#[test]
fn job_state_serialises_as_snake_case() {
    assert_eq!(json(JobState::Queued), "queued");
    assert_eq!(json(JobState::Ready), "ready");
    assert_eq!(json(JobState::Running), "running");
    assert_eq!(json(JobState::Awaiting), "awaiting");
    assert_eq!(json(JobState::Succeeded), "succeeded");
    assert_eq!(json(JobState::Failed), "failed");
    assert_eq!(json(JobState::Cancelled), "cancelled");
    assert_eq!(json(JobState::Unknown), "unknown");
}

#[test]
fn pr_status_serialises_as_snake_case() {
    assert_eq!(json(PrStatus::Open), "open");
    assert_eq!(json(PrStatus::Merged), "merged");
    assert_eq!(json(PrStatus::Closed), "closed");
    assert_eq!(json(PrStatus::Unknown), "unknown");
}

#[test]
fn link_problem_serialises_as_snake_case() {
    assert_eq!(json(LinkProblem::JobMissing), "job_missing");
    assert_eq!(json(LinkProblem::PlanDocMissing), "plan_doc_missing");
}
