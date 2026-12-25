//! The backfill-propose rules (L8a), stated as tests: for every PRD file that
//! has no front matter, `backfill::propose` infers the front matter a node
//! would carry and the evidence for each inferred value, and writes nothing.
//!
//! The `backfill` fixture (a lambert root; ids are file stems):
//!
//! - `fixture-superseded`: Status says superseded and names `fixture-direct`;
//!   has a `Created` line.
//! - `fixture-open`: Status says "Decisions open"; has a `## Decisions open`
//!   section.
//! - `fixture-direct`, `fixture-watch`, `fixture-shipped`: plain drafts.
//! - `fixture-custom`: a Status only a host-supplied phrase can read.
//! - `.claude/prds/fixture-bare`: no Status line, no dates.
//! - `fixture-framed`: already has front matter, so it is skipped.
//! - Plans in `.claude/plans/`: `fixture-watch-index` and `fixture-watch-second`
//!   name `docs/prds/fixture-watch.md`; `fixture-watch-slice` names only
//!   `fixture-watch-index.md` (the one-hop case); `fixture-shipped-slice` names
//!   the shipped PRD; `fixture-unrelated` names nothing.
//!
//! Facts the tests lean on:
//!
//! - The fake keys `doc_print` by the absolute path `root.join(rel)`; a job
//!   reaches a plan document by `plan_source`, or by the SHA-256 of its plan
//!   matching the document's print, or by a unique first heading.
//! - The view is built from one `FakeSources` and `propose` is handed a second,
//!   identically scripted one, so the recorded calls are `propose`'s alone.
//! - Chicago is UTC-6 in December, so `2026-12-16T03:00:00Z` is still
//!   `2026-12-15` in Chicago.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, job, pr_facts, pr_url, print, FakeSources, JobFactsExt};
use lambert_core::backfill::{pr_candidates, propose};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::sources::{DocPrint, JobState, PrStatus};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

const SHIPPED_SLICE: &str = ".claude/plans/fixture-shipped-slice.md";
const UNRELATED: &str = ".claude/plans/fixture-unrelated.md";
const WATCH_INDEX: &str = ".claude/plans/fixture-watch-index.md";
const WATCH_SECOND: &str = ".claude/plans/fixture-watch-second.md";
const WATCH_SLICE: &str = ".claude/plans/fixture-watch-slice.md";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

/// The five fixture plans as the host would fingerprint them: seed `x` for
/// `x.md`'s bytes, plus a distinct first heading each.
fn base(root: &Path) -> FakeSources {
    let mut sources = FakeSources::new();
    for (rel, seed, heading) in [
        (SHIPPED_SLICE, "shipped-slice", "Fixture shipped slice"),
        (UNRELATED, "unrelated", "Fixture unrelated plan"),
        (WATCH_INDEX, "watch-index", "Fixture watch index plan"),
        (WATCH_SECOND, "watch-second", "Fixture watch second index"),
        (WATCH_SLICE, "watch-slice", "Fixture watch slice"),
    ] {
        sources = sources.with_doc(root.join(rel), print(seed, Some(heading), &[]));
    }
    sources
}

/// A job's plan text identical (by SHA-256) to the fixture plan `seed`.
fn plan_of(seed: &str) -> DocPrint {
    print(seed, None, &[])
}

fn url(n: u32) -> String {
    pr_url("alpha/one", n)
}

/// Open an engine on `root` (state dir separate), read a view built from
/// `make()`, and run `propose` with a second `make()`. Returns the result as
/// JSON and the sources `propose` used.
fn run(root: &Path, make: &dyn Fn() -> FakeSources, phrases: &[&str]) -> (Value, FakeSources) {
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let view = engine.read_view(&make()).expect("a read view");
    let phrases: Vec<String> = phrases.iter().map(|p| p.to_string()).collect();
    let sources = make();
    let result = propose(&view, &sources, root, &phrases);
    (serde_json::to_value(&result).unwrap(), sources)
}

fn propose_json(root: &Path, make: &dyn Fn() -> FakeSources, phrases: &[&str]) -> Value {
    run(root, make, phrases).0
}

/// `propose` with only the plan fingerprints scripted: no jobs.
fn propose_plain(root: &Path) -> Value {
    propose_json(root, &|| base(root), &[])
}

fn candidates(root: &Path, make: &dyn Fn() -> FakeSources) -> (Vec<String>, FakeSources) {
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let view = engine.read_view(&make()).expect("a read view");
    let sources = make();
    (pr_candidates(&view, &sources, root), sources)
}

/// The proposal for the file stem `stem`.
fn proposal<'a>(result: &'a Value, stem: &str) -> &'a Value {
    let suffix = format!("/{stem}.md");
    result["proposals"]
        .as_array()
        .expect("proposals is an array")
        .iter()
        .find(|p| p["path"].as_str().unwrap().ends_with(&suffix))
        .unwrap_or_else(|| panic!("no proposal for {stem}: {result:#}"))
}

fn proposals(result: &Value) -> &Vec<Value> {
    result["proposals"].as_array().unwrap()
}

fn status(p: &Value) -> &str {
    p["front_matter"]["status"].as_str().unwrap()
}

fn confidence(p: &Value) -> &str {
    p["confidence"].as_str().unwrap()
}

fn write_prd(root: &Path, stem: &str, contents: &str) {
    let path = root.join("docs/prds").join(format!("{stem}.md"));
    fs::write(path, contents).unwrap();
}

/// A synthetic PRD with a header, the given Status line and body.
fn prd_text(status_line: &str, body: &str) -> String {
    format!("# PRD: Synthetic design\n\n**Status:** {status_line}\n\n## Summary\n\nx\n{body}")
}

fn set_mtime(path: &Path, at: DateTime<Utc>) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::from(at)).unwrap();
}

/// Every entry under `dir`: files with bytes and mtime, directories bare.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Option<(Vec<u8>, SystemTime)>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Option<(Vec<u8>, SystemTime)>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                out.insert(path.clone(), None);
                walk(&path, out);
            } else {
                let mtime = fs::metadata(&path).unwrap().modified().unwrap();
                out.insert(path.clone(), Some((fs::read(&path).unwrap(), mtime)));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, &mut out);
    out
}

// ---------------------------------------------------------------------------
// L8a-1: what is proposed, what is skipped, and that nothing is written
// ---------------------------------------------------------------------------

#[test]
fn propose_writes_nothing_to_the_repository() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        let u = url(1);
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
    };
    // Build the view first: reading it may legitimately touch its own state.
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.clone(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .unwrap();
    let view = engine.read_view(&make()).unwrap();

    let before = snapshot(&root);
    let sources = make();
    let result = propose(
        &view,
        &sources,
        &root,
        &["until the reviewer signs off".to_string()],
    );
    let urls = pr_candidates(&view, &sources, &root);
    let after = snapshot(&root);

    let result = serde_json::to_value(&result).unwrap();
    assert!(!proposals(&result).is_empty(), "something was proposed");
    assert_eq!(urls, vec![url(1)], "something was found");
    assert_eq!(before, after, "propose and pr_candidates change no file");
}

#[test]
fn propose_gives_one_proposal_per_prd_without_front_matter() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let mut stems: Vec<String> = proposals(&result)
        .iter()
        .map(|p| p["front_matter"]["node_id"].as_str().unwrap().to_string())
        .collect();
    stems.sort();
    assert_eq!(
        stems,
        [
            "fixture-bare",
            "fixture-custom",
            "fixture-direct",
            "fixture-open",
            "fixture-shipped",
            "fixture-superseded",
            "fixture-watch",
        ]
    );
}

#[test]
fn a_prd_that_already_has_front_matter_is_skipped_with_its_reason() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let skipped = result["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{result:#}");
    assert!(skipped[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("/docs/prds/fixture-framed.md"));
    assert_eq!(skipped[0]["reason"], "already_has_front_matter");
    assert!(
        proposals(&result)
            .iter()
            .all(|p| !p["path"].as_str().unwrap().ends_with("fixture-framed.md")),
        "a skipped file gets no proposal"
    );
}

#[test]
fn a_prd_whose_front_matter_never_closes_is_skipped_as_unclosed() {
    let dir = copy_fixture("backfill");
    write_prd(dir.path(), "fixture-unclosed", "---\ntitle: x\n");
    let result = propose_plain(dir.path());

    let entry = result["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["path"]
                .as_str()
                .unwrap()
                .ends_with("/fixture-unclosed.md")
        })
        .unwrap_or_else(|| panic!("unclosed file not skipped: {result:#}"));
    assert_eq!(entry["reason"], "unclosed_front_matter");
    assert!(proposals(&result)
        .iter()
        .all(|p| !p["path"].as_str().unwrap().ends_with("fixture-unclosed.md")));
}

#[test]
fn the_summary_counts_match_the_proposals_and_skips() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    write_prd(&root, "fixture-unclosed", "---\ntitle: x\n");
    let u = url(1);
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
    };
    let result = propose_json(&root, &make, &[]);

    let list = proposals(&result);
    let needs_review = list
        .iter()
        .filter(|p| confidence(p) == "needs_review")
        .count();
    let linked: u64 = list
        .iter()
        .map(|p| p["linked_jobs"].as_u64().unwrap())
        .sum();
    assert_eq!(result["summary"]["proposed"], list.len());
    assert_eq!(result["summary"]["needs_review"], needs_review);
    assert_eq!(result["summary"]["skipped"], 2);
    assert_eq!(result["summary"]["linked_jobs_total"], linked);
    assert_eq!(result["summary"]["linked_jobs_total"], 1);
}

#[test]
fn proposals_are_sorted_by_path_and_the_result_is_deterministic() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: root.clone(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(now())),
        settings: LambertSettings::default(),
    })
    .unwrap();
    let view = engine.read_view(&base(&root)).unwrap();
    let sources = base(&root);
    let first = serde_json::to_value(propose(&view, &sources, &root, &[])).unwrap();
    let second = serde_json::to_value(propose(&view, &sources, &root, &[])).unwrap();

    assert_eq!(first, second);
    let paths: Vec<&str> = proposals(&first)
        .iter()
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
}

// ---------------------------------------------------------------------------
// L8a-2: the shape every proposal shares
// ---------------------------------------------------------------------------

#[test]
fn every_proposal_is_a_parentless_goal_carrying_only_the_inferred_keys() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    for p in proposals(&result) {
        let fm = &p["front_matter"];
        assert_eq!(fm["grain"], "goal", "{p:#}");
        assert!(
            fm["parent_id"].is_null(),
            "parent_id is present and null: {p:#}"
        );
        assert!(fm.as_object().unwrap().contains_key("parent_id"), "{p:#}");
        for key in ["priority", "tags", "mother_jobs", "prs"] {
            assert!(fm.get(key).is_none(), "{key} is never inferred: {p:#}");
        }
        for key in [
            "node_id",
            "title",
            "status",
            "created",
            "updated",
            "plan_docs",
        ] {
            assert!(fm.get(key).is_some(), "{key} is inferred: {p:#}");
        }
    }
}

#[test]
fn optional_keys_are_absent_not_null_when_they_do_not_apply() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let direct = &proposal(&result, "fixture-direct")["front_matter"];
    for key in ["blocked_on", "blocked_reason", "superseded_by"] {
        assert!(
            direct.get(key).is_none(),
            "{key} is absent for a plain framing PRD: {direct:#}"
        );
    }
    assert_eq!(direct["plan_docs"], json!([]));
}

#[test]
fn every_proposal_explains_its_status_and_dates_in_words() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    for p in proposals(&result) {
        let evidence = p["evidence"].as_object().unwrap();
        for (key, value) in evidence {
            assert!(value.is_string(), "evidence {key} is a string: {p:#}");
        }
        for key in ["status", "created", "updated"] {
            assert!(
                !evidence[key].as_str().unwrap().is_empty(),
                "evidence {key} is non-empty: {p:#}"
            );
        }
        for key in ["title", "plan_docs"] {
            assert!(evidence.contains_key(key), "evidence has {key}: {p:#}");
        }
    }
}

#[test]
fn no_proposal_is_ever_ready() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
            .with_job(
                job("watching")
                    .state(JobState::Running)
                    .plan(plan_of("watch-slice")),
            )
    };
    let result = propose_json(&root, &make, &["until the reviewer signs off"]);

    for p in proposals(&result) {
        assert_ne!(status(p), "ready", "{p:#}");
    }
}

#[test]
fn a_proposal_needs_review_whenever_its_status_came_from_a_weak_rule() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
            .with_job(
                job("watching")
                    .state(JobState::Running)
                    .plan(plan_of("watch-slice")),
            )
    };
    let result = propose_json(&root, &make, &[]);

    for p in proposals(&result) {
        let planned = !p["front_matter"]["plan_docs"]
            .as_array()
            .unwrap()
            .is_empty();
        let jobs = p["linked_jobs"].as_u64().unwrap() > 0;
        let weak = matches!(status(p), "done" | "in-progress")
            || (status(p) == "framing" && (planned || jobs));
        if weak {
            assert_eq!(confidence(p), "needs_review", "{p:#}");
        } else {
            assert_eq!(confidence(p), "explicit", "{p:#}");
        }
    }
}

#[test]
fn identity_comes_from_the_file_stem_and_the_title_drops_the_prd_prefix() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    for (stem, title) in [
        ("fixture-direct", "Fixture direct"),
        ("fixture-open", "Fixture decisions open"),
        ("fixture-custom", "Fixture custom phrase"),
        ("fixture-bare", "Fixture bare"),
    ] {
        let fm = &proposal(&result, stem)["front_matter"];
        assert_eq!(fm["node_id"], stem);
        assert_eq!(fm["title"], title);
    }
}

#[test]
fn the_prd_prefix_is_dropped_whatever_its_case() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-lower",
        "# prd: Lower case prefix\n\n**Status:** Draft 2026-12-01.\n",
    );
    let result = propose_plain(dir.path());

    assert_eq!(
        proposal(&result, "fixture-lower")["front_matter"]["title"],
        "Lower case prefix"
    );
}

// ---------------------------------------------------------------------------
// L8a-3: statuses
// ---------------------------------------------------------------------------

#[test]
fn a_superseded_prd_proposes_abandoned_with_the_prd_it_names_as_successor() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-superseded");
    assert_eq!(status(p), "abandoned");
    assert_eq!(p["front_matter"]["superseded_by"], "fixture-direct");
    assert_eq!(confidence(p), "explicit");
    assert!(p["evidence"]["superseded_by"].is_string(), "{p:#}");
}

#[test]
fn a_superseded_prd_naming_no_covered_prd_proposes_abandoned_for_review_without_a_successor() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-orphan",
        "# PRD: Fixture orphan\n\n**Status:** Superseded 2026-12-13 by a rewrite that has no file.\n\n## Summary\n\nx\n",
    );
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-orphan");
    assert_eq!(status(p), "abandoned");
    assert!(p["front_matter"].get("superseded_by").is_none(), "{p:#}");
    assert!(
        p["evidence"]["status"]
            .as_str()
            .unwrap()
            .contains("not named"),
        "{p:#}"
    );
    assert_eq!(confidence(p), "needs_review");
}

#[test]
fn a_superseded_prd_naming_two_covered_prds_names_no_successor() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-twice",
        "# PRD: Fixture twice\n\n**Status:** Superseded 2026-12-13: replaced by docs/prds/fixture-direct.md and docs/prds/fixture-watch.md.\n\n## Summary\n\nx\n",
    );
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-twice");
    assert_eq!(status(p), "abandoned");
    assert!(p["front_matter"].get("superseded_by").is_none(), "{p:#}");
    assert!(p["evidence"]["status"]
        .as_str()
        .unwrap()
        .contains("not named"));
    assert_eq!(confidence(p), "needs_review");
}

#[test]
fn superseded_abandoned_and_will_not_be_built_each_propose_abandoned() {
    let dir = copy_fixture("backfill");
    for (stem, line) in [
        ("fixture-a", "SUPERSEDED 2026-12-01."),
        ("fixture-b", "Abandoned 2026-12-01."),
        ("fixture-c", "This will not be built."),
    ] {
        write_prd(dir.path(), stem, &prd_text(line, ""));
    }
    let result = propose_plain(dir.path());

    for stem in ["fixture-a", "fixture-b", "fixture-c"] {
        assert_eq!(status(proposal(&result, stem)), "abandoned", "{stem}");
    }
}

#[test]
fn a_superseded_status_wins_over_decisions_open() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-both",
        &prd_text("Superseded 2026-12-01; decisions open.", ""),
    );
    let result = propose_plain(dir.path());

    assert_eq!(status(proposal(&result, "fixture-both")), "abandoned");
}

#[test]
fn a_prd_with_decisions_open_proposes_blocked_on_the_operator_naming_its_section() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-open");
    assert_eq!(status(p), "blocked");
    assert_eq!(p["front_matter"]["blocked_on"], json!(["operator"]));
    assert_eq!(
        p["front_matter"]["blocked_reason"],
        "Decisions open in the PRD: Decisions open"
    );
    assert_eq!(confidence(p), "explicit");
}

#[test]
fn every_blocking_phrase_in_the_status_line_proposes_blocked_whatever_its_case() {
    let dir = copy_fixture("backfill");
    let phrases = [
        "Decisions Open",
        "NOT READY FOR ARCHIE",
        "Before Archie can start",
        "Nothing decided yet",
        "Waiting on the operator",
        "Parked until he answers",
        "Resume after the operator answers",
    ];
    for (i, phrase) in phrases.iter().enumerate() {
        write_prd(
            dir.path(),
            &format!("fixture-block-{i}"),
            &prd_text(&format!("Draft 2026-12-01. {phrase}."), ""),
        );
    }
    let result = propose_plain(dir.path());

    for (i, phrase) in phrases.iter().enumerate() {
        let p = proposal(&result, &format!("fixture-block-{i}"));
        assert_eq!(status(p), "blocked", "phrase {phrase:?}");
        assert_eq!(
            p["front_matter"]["blocked_on"],
            json!(["operator"]),
            "{phrase:?}"
        );
    }
}

#[test]
fn a_later_decided_or_operator_decisions_heading_means_the_decisions_are_not_open() {
    let dir = copy_fixture("backfill");
    for (stem, heading) in [
        ("fixture-decided", "## Decided"),
        ("fixture-operator", "## Operator decisions"),
    ] {
        write_prd(
            dir.path(),
            stem,
            &prd_text(
                "Draft 2026-12-01. Decisions open.",
                &format!("\n## Decisions open\n\n1. a\n\n{heading}\n\n1. a: yes\n"),
            ),
        );
    }
    let result = propose_plain(dir.path());

    for stem in ["fixture-decided", "fixture-operator"] {
        let p = proposal(&result, stem);
        assert_eq!(status(p), "framing", "{stem}");
        assert!(p["front_matter"].get("blocked_on").is_none(), "{stem}");
    }
}

#[test]
fn each_settled_phrase_means_the_decisions_are_not_open() {
    let dir = copy_fixture("backfill");
    let settled = [
        "decisions settled",
        "decided by the operator",
        "decisions confirmed",
        "all operator decisions taken",
        "ready for archie",
        "ready-for-archie",
    ];
    for (i, phrase) in settled.iter().enumerate() {
        write_prd(
            dir.path(),
            &format!("fixture-settled-{i}"),
            &prd_text(
                &format!("Draft 2026-12-01. Decisions open earlier; {phrase}."),
                "",
            ),
        );
    }
    let result = propose_plain(dir.path());

    for (i, phrase) in settled.iter().enumerate() {
        let p = proposal(&result, &format!("fixture-settled-{i}"));
        assert_eq!(status(p), "framing", "phrase {phrase:?}");
    }
}

#[test]
fn not_ready_for_archie_is_not_mistaken_for_the_settled_phrase_ready_for_archie() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-notready",
        &prd_text("Draft 2026-12-01. Not ready for Archie.", ""),
    );
    let result = propose_plain(dir.path());

    assert_eq!(status(proposal(&result, "fixture-notready")), "blocked");
}

#[test]
fn a_prd_with_nothing_to_go_on_proposes_framing_with_explicit_confidence() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-direct");
    assert_eq!(status(p), "framing");
    assert_eq!(confidence(p), "explicit");
    assert_eq!(p["linked_jobs"], 0);
}

#[test]
fn a_prd_covered_by_plans_proposes_framing_for_review_with_every_covering_plan_sorted() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-watch");
    assert_eq!(status(p), "framing");
    assert_eq!(confidence(p), "needs_review");
    assert_eq!(
        p["front_matter"]["plan_docs"],
        json!([WATCH_INDEX, WATCH_SECOND, WATCH_SLICE]),
        "two plans name the PRD; a third joins by naming the first"
    );
}

#[test]
fn a_plan_that_names_no_selected_plan_or_prd_covers_nothing() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    for p in proposals(&result) {
        let docs = p["front_matter"]["plan_docs"].as_array().unwrap();
        assert!(
            !docs.iter().any(|d| d == UNRELATED),
            "the unrelated plan joins no PRD: {p:#}"
        );
    }
    assert_eq!(
        proposal(&result, "fixture-shipped")["front_matter"]["plan_docs"],
        json!([SHIPPED_SLICE])
    );
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

#[test]
fn created_and_updated_are_the_earliest_and_latest_dates_in_the_header() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let sup = &proposal(&result, "fixture-superseded")["front_matter"];
    assert_eq!(sup["created"], "2026-12-01");
    assert_eq!(sup["updated"], "2026-12-12");

    let direct = &proposal(&result, "fixture-direct")["front_matter"];
    assert_eq!(direct["created"], "2026-12-10");
    assert_eq!(direct["updated"], "2026-12-10");
}

#[test]
fn dates_below_the_header_are_not_read() {
    let dir = copy_fixture("backfill");
    write_prd(
        dir.path(),
        "fixture-dated",
        "# PRD: Fixture dated\n\n**Status:** Draft 2026-12-09.\n**Created:** 2026-12-01\n\n## Summary\n\nShipped 2027-01-05.\n",
    );
    write_prd(
        dir.path(),
        "fixture-ruled",
        "# PRD: Fixture ruled\n\n**Status:** Draft 2026-12-03.\n\n---\n\nRevised 2027-02-02.\n",
    );
    let result = propose_plain(dir.path());

    let dated = &proposal(&result, "fixture-dated")["front_matter"];
    assert_eq!(dated["created"], "2026-12-01");
    assert_eq!(dated["updated"], "2026-12-09");
    let ruled = &proposal(&result, "fixture-ruled")["front_matter"];
    assert_eq!(ruled["updated"], "2026-12-03");
}

#[test]
fn a_prd_with_no_dates_takes_the_chicago_date_of_its_mtime_and_says_so() {
    let dir = copy_fixture("backfill");
    let bare = dir.path().join(".claude/prds/fixture-bare.md");
    // 21:00 in Chicago on the 15th is already the 16th in UTC.
    set_mtime(&bare, Utc.with_ymd_and_hms(2026, 12, 16, 3, 0, 0).unwrap());
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-bare");
    assert_eq!(p["front_matter"]["title"], "Fixture bare");
    assert_eq!(p["front_matter"]["created"], "2026-12-15");
    assert_eq!(p["front_matter"]["updated"], "2026-12-15");
    assert!(
        p["evidence"]["created"].as_str().unwrap().contains("mtime"),
        "{p:#}"
    );
    assert!(
        p["evidence"]["updated"].as_str().unwrap().contains("mtime"),
        "{p:#}"
    );
}

#[test]
fn a_prd_with_header_dates_does_not_credit_its_mtime() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-direct");
    assert!(
        !p["evidence"]["created"].as_str().unwrap().contains("mtime"),
        "{p:#}"
    );
    assert!(
        !p["evidence"]["updated"].as_str().unwrap().contains("mtime"),
        "{p:#}"
    );
}

// ---------------------------------------------------------------------------
// L8a-4: jobs move a PRD to in-progress or done
// ---------------------------------------------------------------------------

fn shipped_proposal_with(make: &dyn Fn() -> FakeSources, root: &Path) -> Value {
    proposal(&propose_json(root, make, &[]), "fixture-shipped").clone()
}

#[test]
fn a_prd_whose_only_job_succeeded_with_a_merged_pr_proposes_done_for_review() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
    };
    let result = propose_json(&root, &make, &[]);

    let p = proposal(&result, "fixture-shipped");
    assert_eq!(status(p), "done");
    assert_eq!(confidence(p), "needs_review");
    assert_eq!(p["linked_jobs"], 1);
    assert_eq!(result["summary"]["linked_jobs_total"], 1);
}

#[test]
fn a_succeeded_job_whose_pr_is_not_known_to_be_merged_proposes_in_progress() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    for pr in [
        Some(PrStatus::Unknown),
        Some(PrStatus::Open),
        Some(PrStatus::Closed),
        None,
    ] {
        let make = || {
            let sources = base(&root).with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            );
            match pr {
                Some(status) => sources.with_pr(pr_facts(&u, status)),
                None => sources,
            }
        };
        let p = shipped_proposal_with(&make, &root);
        assert_eq!(status(&p), "in-progress", "PR facts {pr:?}");
        assert_eq!(confidence(&p), "needs_review", "PR facts {pr:?}");
    }
}

#[test]
fn a_succeeded_job_with_no_pr_proposes_in_progress() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("shipped")
                .state(JobState::Succeeded)
                .plan(plan_of("shipped-slice")),
        )
    };

    assert_eq!(status(&shipped_proposal_with(&make, &root)), "in-progress");
}

#[test]
fn a_prd_with_a_running_job_proposes_in_progress() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("shipped")
                .state(JobState::Running)
                .plan(plan_of("shipped-slice")),
        )
    };
    let p = shipped_proposal_with(&make, &root);

    assert_eq!(status(&p), "in-progress");
    assert_eq!(confidence(&p), "needs_review");
    assert_eq!(p["linked_jobs"], 1);
}

#[test]
fn a_merged_job_does_not_make_a_prd_done_while_another_job_on_it_failed() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    let make = || {
        base(&root)
            .with_job(
                job("good")
                    .state(JobState::Succeeded)
                    .pr_url(&u)
                    .plan(plan_of("shipped-slice")),
            )
            .with_job(
                job("bad")
                    .state(JobState::Failed)
                    .plan(plan_of("shipped-slice")),
            )
            .with_pr(pr_facts(&u, PrStatus::Merged))
    };
    let p = shipped_proposal_with(&make, &root);

    assert_eq!(status(&p), "in-progress");
    assert_eq!(p["linked_jobs"], 2);
}

#[test]
fn a_merged_job_does_not_make_a_prd_done_while_another_job_on_it_is_still_active() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let u = url(1);
    for active in [
        JobState::Queued,
        JobState::Ready,
        JobState::Running,
        JobState::Awaiting,
    ] {
        let make = || {
            base(&root)
                .with_job(
                    job("good")
                        .state(JobState::Succeeded)
                        .pr_url(&u)
                        .plan(plan_of("shipped-slice")),
                )
                .with_job(job("next").state(active).plan(plan_of("shipped-slice")))
                .with_pr(pr_facts(&u, PrStatus::Merged))
        };
        let p = shipped_proposal_with(&make, &root);
        assert_eq!(status(&p), "in-progress", "second job {active:?}");
    }
}

#[test]
fn a_job_reaches_a_plan_document_through_its_plan_source_path() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("by-path")
                .state(JobState::Running)
                .plan_source(root.join(SHIPPED_SLICE)),
        )
    };
    let p = shipped_proposal_with(&make, &root);

    assert_eq!(status(&p), "in-progress");
    assert_eq!(p["linked_jobs"], 1);
}

#[test]
fn a_job_reaches_a_plan_document_through_a_unique_first_heading() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(job("by-heading").state(JobState::Running).plan(print(
            "some other bytes",
            Some("Fixture shipped slice"),
            &[],
        )))
    };

    assert_eq!(shipped_proposal_with(&make, &root)["linked_jobs"], 1);
}

#[test]
fn a_job_reaching_a_prd_through_a_one_hop_plan_still_links() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("by-slice")
                .state(JobState::Queued)
                .plan(plan_of("watch-slice")),
        )
    };
    let result = propose_json(&root, &make, &[]);

    let p = proposal(&result, "fixture-watch");
    assert_eq!(p["linked_jobs"], 1);
    assert_eq!(status(p), "in-progress");
}

#[test]
fn one_job_reaching_a_prd_through_two_plans_counts_once() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("twice")
                .state(JobState::Running)
                .plan(plan_of("watch-index"))
                .plan_source(root.join(WATCH_SECOND)),
        )
    };
    let result = propose_json(&root, &make, &[]);

    assert_eq!(proposal(&result, "fixture-watch")["linked_jobs"], 1);
}

#[test]
fn a_job_on_an_unrelated_plan_links_to_no_prd() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let make = || {
        base(&root).with_job(
            job("elsewhere")
                .state(JobState::Running)
                .plan(plan_of("unrelated")),
        )
    };
    let result = propose_json(&root, &make, &[]);

    for p in proposals(&result) {
        assert_eq!(p["linked_jobs"], 0, "{p:#}");
    }
    assert_eq!(result["summary"]["linked_jobs_total"], 0);
}

#[test]
fn a_running_job_outranks_a_status_line_that_says_decisions_open() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    fs::write(
        root.join(".claude/plans/fixture-open-plan.md"),
        "# Fixture open plan\n\nImplements docs/prds/fixture-open.md.\n",
    )
    .unwrap();
    let make = || {
        base(&root).with_job(
            job("open-job")
                .state(JobState::Running)
                .plan_source(root.join(".claude/plans/fixture-open-plan.md")),
        )
    };
    let result = propose_json(&root, &make, &[]);

    assert_eq!(status(proposal(&result, "fixture-open")), "in-progress");
}

// ---------------------------------------------------------------------------
// L8a-5: PR candidates and how PR state is read
// ---------------------------------------------------------------------------

#[test]
fn pr_candidates_are_the_sorted_distinct_prs_of_jobs_that_reach_a_proposal() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let (beta, alpha, stray) = (
        pr_url("beta/two", 1),
        pr_url("alpha/one", 3),
        pr_url("alpha/one", 9),
    );
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&beta)
                    .plan(plan_of("shipped-slice")),
            )
            .with_job(
                job("index")
                    .state(JobState::Succeeded)
                    .pr_url(&alpha)
                    .plan_source(root.join(WATCH_INDEX)),
            )
            .with_job(
                job("slice")
                    .state(JobState::Succeeded)
                    .pr_url(&alpha)
                    .plan(plan_of("watch-slice")),
            )
            .with_job(
                job("no-pr")
                    .state(JobState::Failed)
                    .plan(plan_of("watch-second")),
            )
            .with_job(
                job("unrelated")
                    .state(JobState::Succeeded)
                    .pr_url(&stray)
                    .plan(plan_of("unrelated")),
            )
    };
    let (urls, _) = candidates(&root, &make);

    assert_eq!(urls, vec![alpha, beta]);
}

#[test]
fn pr_candidates_is_empty_when_no_job_reaches_a_proposal() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let stray = url(9);
    let make = || {
        base(&root).with_job(
            job("unrelated")
                .state(JobState::Succeeded)
                .pr_url(&stray)
                .plan(plan_of("unrelated")),
        )
    };

    assert!(candidates(&root, &make).0.is_empty());
}

#[test]
fn propose_reads_pr_state_only_through_pr_and_only_for_linked_jobs() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let (linked, stray) = (url(1), url(9));
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&linked)
                    .plan(plan_of("shipped-slice")),
            )
            .with_job(
                job("unrelated")
                    .state(JobState::Succeeded)
                    .pr_url(&stray)
                    .plan(plan_of("unrelated")),
            )
            .with_pr(pr_facts(&linked, PrStatus::Merged))
            .with_pr(pr_facts(&stray, PrStatus::Merged))
    };
    let (_, sources) = run(&root, &make, &[]);

    assert!(
        sources.canonical_pr_calls().is_empty(),
        "never canonicalises a PR"
    );
    let calls = sources.pr_calls();
    assert!(
        calls.contains(&linked),
        "reads the linked job's PR: {calls:?}"
    );
    assert!(
        calls.iter().all(|c| *c == linked),
        "never reads an unlinked job's PR: {calls:?}"
    );
}

#[test]
fn pr_candidates_never_canonicalises_a_pr_or_reads_an_unlinked_one() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let (linked, stray) = (url(1), url(9));
    let make = || {
        base(&root)
            .with_job(
                job("shipped")
                    .state(JobState::Succeeded)
                    .pr_url(&linked)
                    .plan(plan_of("shipped-slice")),
            )
            .with_job(
                job("unrelated")
                    .state(JobState::Succeeded)
                    .pr_url(&stray)
                    .plan(plan_of("unrelated")),
            )
    };
    let (urls, sources) = candidates(&root, &make);

    assert_eq!(urls, vec![linked.clone()]);
    assert!(sources.canonical_pr_calls().is_empty());
    assert!(!sources.pr_calls().contains(&stray));
}

// ---------------------------------------------------------------------------
// L8a-6: host-supplied phrases, and no host leaking into the library
// ---------------------------------------------------------------------------

#[test]
fn a_status_only_the_host_can_read_proposes_framing_until_the_host_supplies_its_phrase() {
    let dir = copy_fixture("backfill");
    let result = propose_plain(dir.path());

    let p = proposal(&result, "fixture-custom");
    assert_eq!(status(p), "framing");
    assert_eq!(confidence(p), "explicit");
}

#[test]
fn a_host_supplied_open_phrase_makes_a_matching_status_blocked_on_the_operator() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let result = propose_json(&root, &|| base(&root), &["until the reviewer signs off"]);

    let p = proposal(&result, "fixture-custom");
    assert_eq!(status(p), "blocked");
    assert_eq!(p["front_matter"]["blocked_on"], json!(["operator"]));
    assert_eq!(confidence(p), "explicit");
}

#[test]
fn a_host_supplied_open_phrase_matches_whatever_its_case() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let result = propose_json(&root, &|| base(&root), &["UNTIL THE Reviewer SIGNS off"]);

    assert_eq!(status(proposal(&result, "fixture-custom")), "blocked");
}

#[test]
fn a_blocked_reason_without_a_section_points_at_the_status_line() {
    let dir = copy_fixture("backfill");
    let root = dir.path().to_path_buf();
    let result = propose_json(&root, &|| base(&root), &["until the reviewer signs off"]);

    let reason = proposal(&result, "fixture-custom")["front_matter"]["blocked_reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        reason.starts_with("Decisions open in the PRD: "),
        "{reason}"
    );
    assert!(reason.ends_with("see Status line"), "{reason}");
}

#[test]
fn the_backfill_source_names_no_host_path_or_person() {
    let backfill = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backfill");
    assert!(backfill.is_dir(), "src/backfill exists");

    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&backfill, &mut files);
    assert!(!files.is_empty(), "src/backfill has source files");

    for file in files {
        let text = fs::read_to_string(&file).unwrap().to_lowercase();
        for forbidden in ["/users/", "~/.mother", "~/.nostromo", "/home/"] {
            assert!(
                !text.contains(forbidden),
                "{} contains {forbidden:?}",
                file.display()
            );
        }
    }
}
