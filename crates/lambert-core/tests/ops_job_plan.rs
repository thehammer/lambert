//! `lambert.job_plan` (L4), stated as tests: a ready task gets a job plan file
//! that is linked to its node, through `ops::call` over a temp lambert root, a
//! temp state dir, a fixed clock and a scripted `FakeSources`.
//!
//! The tree every test starts from, all framed and all with an approach:
//!
//! - `probe`: a root goal.
//! - `probe.core`: a goal beneath it.
//! - `probe.core.a`, `probe.core.b`, `probe.core.c`: ready tasks on disjoint
//!   files and names. `probe.core.a` is the one plans are written for.
//!
//! The lambert root sits one directory down inside the temp dir, so a write
//! that escapes the root is still seen by `all_bytes`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeZone, Utc};
use common::{job, FakeSources, JobFactsExt};
use lambert_core::clock::FixedClock;
use lambert_core::config::{JobPlanSettings, LambertSettings};
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::sources::{DocPrint, JobFacts, JobState, LinkSources, PrFacts};
use lambert_core::write::sha256_hex;
use serde_json::{json, Value};
use tempfile::TempDir;

const A: &str = "probe.core.a";
const B: &str = "probe.core.b";
const PLAN: &str = ".claude/plans/probe.core.a.md";

const CONFIG: &str =
    "suggested_config:\n  model: probe-model\n  max_turns: 40\n  note: 'two  spaces' # kept";

const HEADINGS: [&str; 9] = [
    "## Brief",
    "## Target",
    "## Decisions that bind this task",
    "## Files to change",
    "## Names",
    "## Acceptance criteria",
    "## What other tasks own",
    "## Out of scope",
    "## Rules",
];

// ---------------------------------------------------------------------------
// Fixture nodes
// ---------------------------------------------------------------------------

/// A node file to write. Every value is emitted as JSON, which is valid YAML,
/// so line breaks and control characters survive exactly.
#[derive(Clone, Default)]
struct Spec {
    id: &'static str,
    title: String,
    goal: bool,
    status: &'static str,
    summary: String,
    commits: Vec<&'static str>,
    touches: Vec<&'static str>,
    creates: Vec<&'static str>,
    changes: Vec<&'static str>,
    uses: Vec<&'static str>,
    estimated_lines: u32,
    done_when: &'static str,
    /// Further front matter lines, each ending in a newline.
    extra: String,
    body: String,
}

fn goal(id: &'static str, title: &str, summary: &str, commits: &[&'static str]) -> Spec {
    Spec {
        id,
        title: title.to_string(),
        goal: true,
        status: "ready",
        summary: summary.to_string(),
        commits: commits.to_vec(),
        body: format!("# {title}\n"),
        ..Spec::default()
    }
}

fn task(id: &'static str, title: &str, file: &'static str) -> Spec {
    Spec {
        id,
        title: title.to_string(),
        status: "ready",
        summary: format!("Approach of {id}."),
        touches: vec![file],
        done_when: "The probe answers.",
        body: format!("# {title}\n\nDo the probe work.\n"),
        ..Spec::default()
    }
}

fn root_goal() -> Spec {
    goal(
        "probe",
        "Probe the platform",
        "Every probe reports through one channel.",
        &["every probe reports its result"],
    )
}

fn core_goal() -> Spec {
    goal(
        "probe.core",
        "Build the core probes",
        "Core probes share one reporter.",
        &["one shared reporter"],
    )
}

fn alpha() -> Spec {
    Spec {
        summary: "Answer from a single read.".to_string(),
        commits: vec!["answer in one pass", "keep the old report shape"],
        creates: vec!["ProbeAlpha"],
        changes: vec!["ProbeReport"],
        uses: vec!["ProbeClock"],
        estimated_lines: 120,
        done_when: "The alpha probe answers.",
        body: "# Build the alpha probe\n\nMake the alpha probe answer a ping.\n".to_string(),
        ..task(A, "Build the alpha probe", "src/alpha.rs")
    }
}

fn beta() -> Spec {
    Spec {
        creates: vec!["ProbeBeta"],
        ..task(B, "Build the beta probe", "src/beta.rs")
    }
}

fn gamma() -> Spec {
    Spec {
        changes: vec!["ProbeGamma"],
        ..task("probe.core.c", "Build the gamma probe", "src/gamma.rs")
    }
}

fn render(spec: &Spec) -> String {
    let q = |v: &str| serde_json::to_string(v).unwrap();
    let list = |v: &[&str]| serde_json::to_string(v).unwrap();
    let parent = match spec.id.rsplit_once('.') {
        Some((parent, _)) => parent,
        None => "null",
    };
    let grain = if spec.goal { "goal" } else { "task" };
    let mut out = format!(
        "---\nnode_id: {}\ntitle: {}\ngrain: {grain}\nstatus: {}\nparent_id: {parent}\n",
        spec.id,
        q(&spec.title),
        spec.status,
    );
    if !spec.summary.is_empty() {
        out.push_str(&format!(
            "approach:\n  summary: {}\n  commits_to: {}\n  touches: {}\n  interfaces:\n    \
             creates: {}\n    changes: {}\n    uses: {}\n  constraints_read: []\n  \
             committed_at: 2026-12-05\n",
            q(&spec.summary),
            list(&spec.commits),
            list(&spec.touches),
            list(&spec.creates),
            list(&spec.changes),
            list(&spec.uses),
        ));
        if spec.estimated_lines > 0 {
            out.push_str(&format!("  estimated_lines: {}\n", spec.estimated_lines));
        }
    }
    if !spec.done_when.is_empty() {
        out.push_str(&format!("done_when: {}\n", q(spec.done_when)));
    }
    out.push_str(&spec.extra);
    out.push_str("created: 2026-12-03\nupdated: 2026-12-05\n---\n");
    out.push_str(&spec.body);
    out
}

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

fn configured() -> JobPlanSettings {
    JobPlanSettings {
        repo: "owner/repo".to_string(),
        base_branch: "main".to_string(),
        rules: vec![
            "Keep the change small.".to_string(),
            "Run the checks before opening the pull request.".to_string(),
        ],
        suggested_config: CONFIG.to_string(),
        ..JobPlanSettings::default()
    }
}

struct Rig {
    base: TempDir,
    state: TempDir,
    engine: Engine,
    sources: FakeSources,
    now: DateTime<Utc>,
}

impl Rig {
    fn new() -> Rig {
        Rig::build(configured(), FakeSources::new(), now())
    }

    fn with_settings(job_plan: JobPlanSettings) -> Rig {
        Rig::build(job_plan, FakeSources::new(), now())
    }

    fn with_sources(sources: FakeSources) -> Rig {
        Rig::build(configured(), sources, now())
    }

    fn build(job_plan: JobPlanSettings, sources: FakeSources, at: DateTime<Utc>) -> Rig {
        let base = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        fs::create_dir_all(root.join("docs/prds")).unwrap();
        let engine = Engine::open(EngineConfig {
            root,
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(at)),
            settings: LambertSettings {
                job_plan,
                ..LambertSettings::default()
            },
        })
        .expect("the engine opens");
        let rig = Rig {
            base,
            state,
            engine,
            sources,
            now: at,
        };
        for spec in [root_goal(), core_goal(), alpha(), beta(), gamma()] {
            rig.node(spec);
        }
        rig
    }

    fn root(&self) -> PathBuf {
        self.base.path().join("root")
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn node(&self, spec: Spec) {
        self.put(&node_rel(spec.id), &render(&spec));
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.abs(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn call_with(&self, sources: &dyn LinkSources, args: Value) -> Result<Value, ToolError> {
        call(
            &self.engine,
            sources,
            "lambert.job_plan",
            &args,
            OpContext {
                by: "tester",
                now: self.now,
            },
        )
    }

    fn call(&self, args: Value) -> Result<Value, ToolError> {
        self.call_with(&self.sources, args)
    }

    fn ok(&self, args: Value) -> Value {
        self.call(args)
            .unwrap_or_else(|e| panic!("job_plan failed: {}", e.to_json()))
    }

    fn err(&self, args: Value) -> ToolError {
        match self.call(args) {
            Ok(v) => panic!("job_plan should have failed, answered {v}"),
            Err(e) => e,
        }
    }

    /// Writes the plan of `probe.core.a` and returns its text.
    fn plan_text(&self) -> String {
        self.ok(json!({ "node_id": A }));
        self.read(PLAN)
    }

    /// The call is refused with `code` and neither a file nor history changes.
    fn refused(&self, args: Value, code: &str) -> ToolError {
        let before = self.all_bytes();
        let err = self.err(args);
        assert_eq!(err.code, code, "{}", err.to_json());
        assert_eq!(self.all_bytes(), before, "a refusal writes nothing");
        assert!(
            self.history_lines().is_empty(),
            "{:?}",
            self.history_lines()
        );
        err
    }

    fn history_lines(&self) -> Vec<String> {
        fs::read_to_string(self.state.path().join("history.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Every file under the temp dir that holds the root.
    fn all_bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(self.base.path(), &mut out);
        out
    }
}

fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            walk(&entry.path(), out);
        } else {
            out.insert(entry.path(), fs::read(entry.path()).unwrap());
        }
    }
}

fn node_rel(id: &str) -> String {
    match id.split_once('.') {
        Some((root, _)) => format!(".claude/lambert/nodes/{root}/{id}.md"),
        None => format!("docs/prds/{id}.md"),
    }
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

// ---------------------------------------------------------------------------
// Reading a plan
// ---------------------------------------------------------------------------

/// The lines of `text` that are not inside a fenced code block, as Markdown
/// reads fences: closed only by a run of the same character at least as long.
fn unfenced(text: &str) -> Vec<&str> {
    let mut open: Option<(char, usize)> = None;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        let first = trimmed.chars().next().unwrap_or(' ');
        let run = trimmed.chars().take_while(|c| *c == first).count();
        let fence = line.len() - trimmed.len() <= 3 && (first == '`' || first == '~') && run >= 3;
        match open {
            None if fence => open = Some((first, run)),
            None => out.push(line),
            Some((c, n)) => {
                if fence && first == c && run >= n && trimmed[run..].trim().is_empty() {
                    open = None;
                }
            }
        }
    }
    out
}

fn headings(text: &str) -> Vec<&str> {
    unfenced(text)
        .into_iter()
        .filter(|l| l.starts_with("## "))
        .collect()
}

/// The text between `heading` and the next `## ` heading.
fn section(text: &str, heading: &str) -> String {
    let mut lines = text.lines().skip_while(|l| *l != heading);
    assert_eq!(lines.next(), Some(heading), "no `{heading}` in:\n{text}");
    lines
        .take_while(|l| !HEADINGS.contains(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lines as any reader would break them, carriage returns included.
fn lines_starting_node(text: &str) -> Vec<&str> {
    text.split(['\n', '\r'])
        .filter(|l| l.starts_with("Node:"))
        .collect()
}

fn assert_ends_with_its_own_hash(text: &str) {
    let trimmed = text.trim_end_matches('\n');
    let at = trimmed.rfind('\n').expect("more than one line") + 1;
    let (above, last) = (&text[..at], &trimmed[at..]);
    assert!(last.starts_with("<!--"), "last line: {last}");
    assert!(last.ends_with("-->"), "last line: {last}");
    let hash = sha256_hex(above.as_bytes());
    assert!(last.contains(&hash), "{last} lacks {hash}");
}

#[track_caller]
fn assert_has(haystack: &str, needle: &str) {
    assert!(
        haystack.contains(needle),
        "missing `{needle}` in:\n{haystack}"
    );
}

#[track_caller]
fn assert_lacks(haystack: &str, needle: &str) {
    assert!(
        !haystack.contains(needle),
        "unwanted `{needle}` in:\n{haystack}"
    );
}

// ---------------------------------------------------------------------------
// The plan is written and linked
// ---------------------------------------------------------------------------

#[test]
fn a_ready_task_gets_a_plan_file_and_the_answer_names_it() {
    let rig = Rig::new();

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(
        answer,
        json!({ "node_id": A, "path": PLAN, "file": "created", "link_added": true })
    );
    assert!(rig.abs(PLAN).is_file());
}

#[test]
fn writing_a_plan_links_it_to_the_node_stamps_updated_and_logs_one_history_line() {
    let rig = Rig::new();

    rig.ok(json!({ "node_id": A }));

    let node = rig.read(&node_rel(A));
    assert_has(&node, "plan_docs:");
    assert_eq!(node.matches(PLAN).count(), 1, "{node}");
    assert_has(&node, "updated: 2026-12-22\n");
    let lines = rig.history_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let entry: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(entry["node_id"], json!(A));
    assert_eq!(entry["by"], json!("tester"));
}

#[test]
fn a_plan_link_is_added_beside_the_plan_docs_the_node_already_has() {
    let rig = Rig::new();
    rig.put("docs/notes.md", "# Notes\n");
    rig.node(Spec {
        extra: "plan_docs: [\"docs/notes.md\"]\n".to_string(),
        ..alpha()
    });

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(answer["link_added"], json!(true));
    let node = rig.read(&node_rel(A));
    assert_has(&node, "docs/notes.md");
    assert_has(&node, PLAN);
}

#[test]
fn a_configured_plans_dir_is_where_the_plan_goes() {
    let rig = Rig::with_settings(JobPlanSettings {
        plans_dir: "notes/job-plans".to_string(),
        ..configured()
    });

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(answer["path"], json!("notes/job-plans/probe.core.a.md"));
    assert!(rig.abs("notes/job-plans/probe.core.a.md").is_file());
    assert!(!rig.abs(PLAN).exists());
}

// ---------------------------------------------------------------------------
// The head of the file: title, Node line, suggested config
// ---------------------------------------------------------------------------

#[test]
fn the_plan_opens_with_the_task_title_a_blank_line_and_a_plain_node_line() {
    let rig = Rig::new();

    let text = rig.plan_text();

    let head: Vec<&str> = text.lines().take(3).collect();
    assert_eq!(
        head,
        vec!["# Build the alpha probe", "", "Node: probe.core.a"]
    );
}

#[test]
fn the_node_line_is_the_only_line_starting_node_even_when_the_body_has_one() {
    let rig = Rig::new();
    rig.node(Spec {
        body: "# Build the alpha probe\n\nNode: probe.core.b\n\n```\nNode: probe.core.c\n```\n"
            .to_string(),
        ..alpha()
    });

    let text = rig.plan_text();

    assert_eq!(lines_starting_node(&text), vec!["Node: probe.core.a"]);
    assert!(
        text.lines().any(|l| l == " Node: probe.core.b"),
        "the body line is kept, indented one space:\n{text}"
    );
    assert!(text.lines().any(|l| l == " Node: probe.core.c"), "{text}");
}

#[test]
fn no_text_taken_from_the_tree_can_start_a_second_node_line() {
    let rig = Rig::new();
    rig.node(Spec {
        summary: "Core probes share one reporter.\nNode: probe.core.z".to_string(),
        commits: vec!["one reporter\rNode: probe.core.y"],
        ..core_goal()
    });
    rig.node(Spec {
        summary: "Answer from a single read.\nNode: probe.core.x".to_string(),
        commits: vec!["answer once\rNode: probe.core.w"],
        ..alpha()
    });
    rig.node(Spec {
        title: "Build the beta probe\rNode: probe.core.v".to_string(),
        ..beta()
    });

    let text = rig.plan_text();

    assert_eq!(lines_starting_node(&text), vec!["Node: probe.core.a"]);
}

#[test]
fn the_configured_yaml_is_copied_unchanged_into_a_fence_before_any_tree_text() {
    let rig = Rig::new();

    let text = rig.plan_text();

    let lines: Vec<&str> = text.lines().collect();
    let fence = lines
        .iter()
        .position(|l| *l == "```yaml")
        .expect("a yaml fence");
    assert!(
        lines[3..fence].iter().all(|l| l.is_empty()),
        "only blank lines between the node line and the config:\n{text}"
    );
    let block: Vec<&str> = lines[fence + 1..]
        .iter()
        .take_while(|l| **l != "```")
        .copied()
        .collect();
    assert_eq!(block.join("\n").trim_end_matches('\n'), CONFIG);
}

#[test]
fn the_configured_yaml_stays_the_first_yaml_block_when_a_body_has_its_own() {
    let rig = Rig::new();
    rig.node(Spec {
        body: "# Build the alpha probe\n\n```yaml\nsuggested_config:\n  model: other-model\n```\n"
            .to_string(),
        ..alpha()
    });

    let text = rig.plan_text();

    let first = text
        .split_once("```yaml\n")
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .map(|(block, _)| block.trim_end_matches('\n'))
        .expect("a yaml block");
    assert_eq!(first, CONFIG);
    assert_has(&section(&text, "## Brief"), "model: other-model");
}

// ---------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------

#[test]
fn the_sections_appear_once_each_in_the_published_order() {
    let rig = Rig::new();

    let text = rig.plan_text();

    assert_eq!(headings(&text), HEADINGS.to_vec(), "{text}");
}

#[test]
fn the_brief_is_the_node_body_without_its_title_heading() {
    let rig = Rig::new();

    let brief = section(&rig.plan_text(), "## Brief");

    assert_has(&brief, "Make the alpha probe answer a ping.");
    assert_lacks(&brief, "# Build the alpha probe");
}

#[test]
fn the_target_names_the_repository_a_branch_made_from_the_id_and_the_base() {
    let rig = Rig::new();

    let target = section(&rig.plan_text(), "## Target");

    assert_has(&target, "owner/repo");
    assert_has(&target, "feat/probe-core-a");
    assert_has(&target, "main");
}

#[test]
fn a_configured_branch_prefix_starts_the_suggested_branch() {
    let rig = Rig::with_settings(JobPlanSettings {
        branch_prefix: "work/".to_string(),
        ..configured()
    });

    let target = section(&rig.plan_text(), "## Target");

    assert_has(&target, "work/probe-core-a");
    assert_lacks(&target, "feat/");
}

#[test]
fn the_repo_and_base_arguments_override_the_configured_ones() {
    let rig = Rig::new();

    rig.ok(json!({ "node_id": A, "repo": "owner/elsewhere", "base": "release-9" }));

    let target = section(&rig.read(PLAN), "## Target");
    assert_has(&target, "owner/elsewhere");
    assert_has(&target, "release-9");
    assert_lacks(&target, "owner/repo");
    assert_lacks(&target, "main");
}

#[test]
fn the_repo_and_base_arguments_supply_what_the_settings_leave_empty() {
    let rig = Rig::with_settings(JobPlanSettings {
        repo: String::new(),
        base_branch: String::new(),
        ..configured()
    });

    let answer = rig.ok(json!({ "node_id": A, "repo": "owner/repo", "base": "main" }));

    assert_eq!(answer["file"], json!("created"));
}

#[test]
fn the_decisions_give_every_ancestor_nearest_first_and_then_the_task() {
    let rig = Rig::new();

    let decisions = section(&rig.plan_text(), "## Decisions that bind this task");

    let at = |needle: &str| {
        decisions
            .find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in:\n{decisions}"))
    };
    let parent = [
        "probe.core",
        "Build the core probes",
        "Core probes share one reporter.",
        "one shared reporter",
    ];
    let root = [
        "Probe the platform",
        "Every probe reports through one channel.",
        "every probe reports its result",
    ];
    let own = [
        "Answer from a single read.",
        "answer in one pass",
        "keep the old report shape",
    ];
    let last_of_parent = parent.iter().map(|n| at(n)).max().unwrap();
    let first_of_root = root.iter().map(|n| at(n)).min().unwrap();
    let last_of_root = root.iter().map(|n| at(n)).max().unwrap();
    let first_of_own = own.iter().map(|n| at(n)).min().unwrap();
    assert!(
        last_of_parent < first_of_root,
        "nearest first:\n{decisions}"
    );
    assert!(last_of_root < first_of_own, "the task last:\n{decisions}");
}

#[test]
fn an_ancestor_without_an_approach_binds_nothing() {
    let rig = Rig::new();
    rig.node(Spec {
        summary: String::new(),
        ..root_goal()
    });

    let decisions = section(&rig.plan_text(), "## Decisions that bind this task");

    assert_has(&decisions, "Core probes share one reporter.");
    assert_lacks(&decisions, "Probe the platform");
}

#[test]
fn the_files_to_change_are_the_touches_and_the_estimate() {
    let rig = Rig::new();

    let files = section(&rig.plan_text(), "## Files to change");

    assert_has(&files, "src/alpha.rs");
    assert_has(&files, "120");
    assert_lacks(&files, "src/beta.rs");
}

#[test]
fn an_unestimated_task_gets_no_estimate_line() {
    let rig = Rig::new();
    rig.node(Spec {
        estimated_lines: 0,
        ..alpha()
    });

    let files = section(&rig.plan_text(), "## Files to change");

    assert_has(&files, "src/alpha.rs");
    assert_lacks(&files.to_lowercase(), "estimat");
}

#[test]
fn the_names_section_lists_what_the_task_creates_changes_and_uses() {
    let rig = Rig::new();

    let names = section(&rig.plan_text(), "## Names");

    for name in ["ProbeAlpha", "ProbeReport", "ProbeClock"] {
        assert_has(&names, name);
    }
}

#[test]
fn an_empty_list_of_names_is_left_out() {
    let rig = Rig::new();
    rig.node(Spec {
        changes: vec![],
        uses: vec![],
        ..alpha()
    });

    let names = section(&rig.plan_text(), "## Names").to_lowercase();

    assert_has(&names, "probealpha");
    assert_lacks(&names, "change");
    assert_lacks(&names, "uses");
}

#[test]
fn the_acceptance_criteria_are_numbered_done_when_first_then_commitments_then_the_node_line() {
    let rig = Rig::new();

    let text = rig.plan_text();

    let criteria = section(&text, "## Acceptance criteria");
    let bullets: Vec<&str> = criteria.lines().filter(|l| l.starts_with("- ")).collect();
    let expected = [
        ("- **C-1** ", "The alpha probe answers."),
        ("- **C-2** ", "answer in one pass"),
        ("- **C-3** ", "keep the old report shape"),
        (
            "- **C-4** ",
            "The PR body carries the line `Node: probe.core.a`.",
        ),
    ];
    assert_eq!(bullets.len(), expected.len(), "{criteria}");
    for (bullet, (id, words)) in bullets.iter().zip(expected) {
        assert!(bullet.starts_with(id), "{bullet} should start {id}");
        assert_has(bullet, words);
        assert_eq!(text.matches(id.trim_start_matches("- ")).count(), 1);
    }
}

#[test]
fn the_configured_rules_are_bullets_in_the_last_section() {
    let rig = Rig::new();

    let rules = section(&rig.plan_text(), "## Rules");

    assert_has(&rules, "- Keep the change small.");
    assert_has(&rules, "- Run the checks before opening the pull request.");
}

#[test]
fn the_plan_says_how_to_write_a_link_so_it_is_seen_whatever_rules_are_configured() {
    let rig = Rig::with_settings(JobPlanSettings {
        rules: vec![],
        ..configured()
    });

    let text = rig.plan_text().to_lowercase();

    assert_has(&text, "full id");
    assert_has(&text, "in backticks");
}

#[test]
fn with_no_configured_rules_there_is_no_rules_section() {
    let rig = Rig::with_settings(JobPlanSettings {
        rules: vec![],
        ..configured()
    });

    let text = rig.plan_text();

    assert_eq!(headings(&text), HEADINGS[..8].to_vec(), "{text}");
}

#[test]
fn an_unclosed_code_fence_in_a_body_is_closed_before_the_next_section() {
    for body in [
        "# T\n\n```rust\nfn probe() {\n",
        "# T\n\n~~~\nunfinished\n",
        "# T\n\n````md\n```\nstill inside\n```\n",
        "# T\n\n```\nunfinished, with no final newline",
    ] {
        let rig = Rig::new();
        rig.node(Spec {
            body: body.to_string(),
            ..alpha()
        });

        let text = rig.plan_text();

        assert_eq!(
            headings(&text),
            HEADINGS.to_vec(),
            "body {body:?} gave:\n{text}"
        );
    }
}

// ---------------------------------------------------------------------------
// What other tasks own
// ---------------------------------------------------------------------------

/// Beside `probe.core`: an abandoned sibling, a goal ordered after it with
/// one task sharing a file, one sharing a name and one sharing nothing, and
/// another root whose task touches the same file.
fn add_neighbours(rig: &Rig) {
    rig.node(Spec {
        status: "abandoned",
        creates: vec!["ProbeAlpha"],
        ..task("probe.core.x", "Dropped probe", "src/alpha.rs")
    });
    rig.node(Spec {
        extra: "after: [probe.core]\n".to_string(),
        ..goal("probe.edge", "Build the edge probes", "Edge probes.", &[])
    });
    rig.node(task(
        "probe.edge.d",
        "Wire the alpha probe in",
        "src/alpha.rs",
    ));
    rig.node(task("probe.edge.e", "Unrelated edge work", "src/delta.rs"));
    rig.node(Spec {
        changes: vec!["ProbeClock"],
        ..task("probe.edge.f", "Rework the clock", "src/zeta.rs")
    });
    rig.node(goal("other", "Another tree", "Separate.", &[]));
    rig.node(task("other.y", "Foreign work", "src/alpha.rs"));
}

#[test]
fn other_tasks_are_the_siblings_and_any_task_of_the_tree_sharing_a_file_or_name() {
    let rig = Rig::new();
    add_neighbours(&rig);

    let others = section(&rig.plan_text(), "## What other tasks own");

    for needle in [
        "probe.core.b",
        "Build the beta probe",
        "src/beta.rs",
        "ProbeBeta",
        "probe.core.c",
        "Build the gamma probe",
        "src/gamma.rs",
        "ProbeGamma",
        "probe.edge.d",
        "Wire the alpha probe in",
        "src/alpha.rs",
        "probe.edge.f",
        "Rework the clock",
        "src/zeta.rs",
        "ProbeClock",
    ] {
        assert_has(&others, needle);
    }
    assert_has(&others.to_lowercase(), "not");
    for needle in [
        "probe.edge.e",
        "src/delta.rs",
        "probe.core.x",
        "Dropped probe",
        "other.y",
        "Foreign work",
        "Build the alpha probe",
    ] {
        assert_lacks(&others, needle);
    }
}

#[test]
fn the_same_tree_gives_the_same_bytes_on_any_engine_on_any_day() {
    let first = Rig::new();
    let later = Rig::build(
        configured(),
        FakeSources::new(),
        Utc.with_ymd_and_hms(2027, 3, 9, 18, 30, 0).unwrap(),
    );
    add_neighbours(&first);
    add_neighbours(&later);

    assert_eq!(first.plan_text(), later.plan_text());
}

#[test]
fn the_plan_ends_with_a_comment_holding_the_hash_of_everything_above_it() {
    let rig = Rig::new();

    let text = rig.plan_text();

    assert_ends_with_its_own_hash(&text);
}

// ---------------------------------------------------------------------------
// Running again
// ---------------------------------------------------------------------------

#[test]
fn a_second_run_changes_no_file_and_keeps_one_link() {
    let rig = Rig::new();
    let first = rig.plan_text();
    let bytes = rig.all_bytes();
    let stamps = (mtime(&rig.abs(PLAN)), mtime(&rig.abs(&node_rel(A))));
    let history = rig.history_lines();
    sleep(Duration::from_millis(50));

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(
        answer,
        json!({ "node_id": A, "path": PLAN, "file": "unchanged", "link_added": false })
    );
    assert_eq!(rig.read(PLAN), first);
    assert_eq!(rig.all_bytes(), bytes);
    assert_eq!(
        (mtime(&rig.abs(PLAN)), mtime(&rig.abs(&node_rel(A)))),
        stamps
    );
    assert_eq!(rig.history_lines(), history);
    assert_eq!(rig.read(&node_rel(A)).matches(PLAN).count(), 1);
}

#[test]
fn a_node_already_linked_to_its_plan_keeps_its_file_date_and_history() {
    for absolute in [false, true] {
        let rig = Rig::new();
        let stored = if absolute {
            rig.abs(PLAN).display().to_string()
        } else {
            PLAN.to_string()
        };
        let extra = format!("plan_docs: [\"{stored}\"]\n");
        rig.node(Spec { extra, ..alpha() });
        let node = rig.read(&node_rel(A));

        let answer = rig.ok(json!({ "node_id": A }));

        assert_eq!(answer["file"], json!("created"), "{stored}");
        assert_eq!(answer["link_added"], json!(false), "{stored}");
        assert_eq!(rig.read(&node_rel(A)), node, "{stored}");
        assert!(rig.history_lines().is_empty(), "{stored}");
    }
}

#[test]
fn an_identical_plan_that_lost_its_link_is_linked_again_without_being_rewritten() {
    let rig = Rig::new();
    let first = rig.plan_text();
    rig.node(alpha());

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(answer["file"], json!("unchanged"));
    assert_eq!(answer["link_added"], json!(true));
    assert_eq!(rig.read(PLAN), first);
    assert_has(&rig.read(&node_rel(A)), PLAN);
}

#[test]
fn an_unedited_plan_is_regenerated_when_the_tree_changes() {
    let rig = Rig::new();
    rig.plan_text();
    let node = rig.read(&node_rel(A));
    let history = rig.history_lines();
    rig.node(Spec {
        summary: "Core probes now report twice.".to_string(),
        ..core_goal()
    });

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(answer["file"], json!("updated"));
    assert_eq!(answer["link_added"], json!(false));
    let text = rig.read(PLAN);
    assert_has(&text, "Core probes now report twice.");
    assert_lacks(&text, "Core probes share one reporter.");
    assert_ends_with_its_own_hash(&text);
    assert_eq!(rig.read(&node_rel(A)), node);
    assert_eq!(rig.history_lines(), history);
}

// ---------------------------------------------------------------------------
// Plans somebody else wrote or changed
// ---------------------------------------------------------------------------

type HandEdit = fn(&str) -> String;

const HAND_EDITS: [(&str, HandEdit); 3] = [
    ("a line added at the end", |t| {
        format!("{t}\nAn operator note.\n")
    }),
    ("a line changed above the hash", |t| {
        t.replace("The alpha probe answers.", "The alpha probe sings.")
    }),
    ("a file somebody else wrote", |_| {
        "# My own plan\n\nDo it my way.\n".to_string()
    }),
];

#[test]
fn a_hand_edited_or_foreign_plan_is_not_overwritten() {
    for (what, edit) in HAND_EDITS {
        for args in [
            json!({ "node_id": A }),
            json!({ "node_id": A, "overwrite": false }),
        ] {
            let rig = Rig::new();
            let edited = edit(&rig.plan_text());
            rig.put(PLAN, &edited);
            let bytes = rig.all_bytes();
            let history = rig.history_lines();

            let err = rig.err(args);

            assert_eq!(err.code, "plan_exists", "{what}");
            let path = err.extra["path"].as_str().expect("a path");
            assert!(path.ends_with(PLAN), "{what}: {path}");
            assert_eq!(rig.all_bytes(), bytes, "{what}");
            assert_eq!(rig.history_lines(), history, "{what}");
        }
    }
}

#[test]
fn a_foreign_file_at_the_plan_path_is_neither_replaced_nor_linked() {
    let rig = Rig::new();
    rig.put(PLAN, "# My own plan\n");

    rig.refused(json!({ "node_id": A }), "plan_exists");
}

#[test]
fn overwrite_replaces_a_hand_edited_or_foreign_plan() {
    for (what, edit) in HAND_EDITS {
        let rig = Rig::new();
        let generated = rig.plan_text();
        rig.put(PLAN, &edit(&generated));

        let answer = rig.ok(json!({ "node_id": A, "overwrite": true }));

        assert_eq!(answer["file"], json!("updated"), "{what}");
        assert_eq!(rig.read(PLAN), generated, "{what}");
    }
}

// ---------------------------------------------------------------------------
// Tasks that are not ready
// ---------------------------------------------------------------------------

/// The call is refused as `not_ready` with this status and these waits, a
/// reason in words, and nothing written. Returns the reason.
fn not_ready(rig: &Rig, status: &str, blocked_on: &[&str]) -> String {
    let err = rig.refused(json!({ "node_id": A }), "not_ready");
    assert_eq!(err.extra["status"], json!(status));
    assert_eq!(err.extra["blocked_on"], json!(blocked_on));
    let reason = err.extra["reason"].as_str().expect("a reason").to_string();
    assert!(!reason.trim().is_empty());
    reason
}

#[test]
fn a_task_waiting_on_an_unfinished_sibling_is_refused_naming_it() {
    let rig = Rig::new();
    rig.node(Spec {
        extra: "after: [probe.core.b]\n".to_string(),
        ..alpha()
    });

    let reason = not_ready(&rig, "blocked", &[B]);

    assert_has(&reason, B);
}

#[test]
fn a_task_in_an_unresolved_conflict_is_refused_naming_the_other_node() {
    let rig = Rig::new();
    rig.node(Spec {
        touches: vec!["src/alpha.rs"],
        ..beta()
    });

    let reason = not_ready(&rig, "blocked", &[B]);

    assert_has(&reason, B);
}

#[test]
fn a_task_blocked_on_a_question_is_refused_naming_the_question() {
    let rig = Rig::new();
    rig.node(Spec {
        extra: "blocked_on: [operator]\n\
                blocked_reason:\n  question_id: q-format\n  \
                what: Which reply format should the probe use?\n  options:\n    \
                - {label: short, summary: One line}\n    \
                - {label: long, summary: A report}\n"
            .to_string(),
        ..alpha()
    });

    let reason = not_ready(&rig, "blocked", &["operator"]);

    assert_has(&reason, "Which reply format should the probe use?");
}

#[test]
fn a_task_blocked_on_the_operator_is_refused_with_the_operators_reason() {
    let rig = Rig::new();
    rig.node(Spec {
        extra: "blocked_on: [operator]\nblocked_reason: Waiting for the reply format.\n"
            .to_string(),
        ..alpha()
    });

    let reason = not_ready(&rig, "blocked", &["operator"]);

    assert_has(&reason, "Waiting for the reply format.");
}

#[test]
fn a_task_with_a_job_or_already_closed_is_refused_with_its_status() {
    let cases: [(JobState, &str, &[&str]); 3] = [
        (JobState::Running, "in-progress", &[]),
        (JobState::Failed, "blocked", &["job:j1"]),
        (JobState::Succeeded, "done", &[]),
    ];
    for (state, status, blocked_on) in cases {
        let rig = Rig::with_sources(FakeSources::new().with_job(job("j1").state(state)));
        rig.node(Spec {
            extra: "mother_jobs: [j1]\n".to_string(),
            ..alpha()
        });

        not_ready(&rig, status, blocked_on);
    }

    let rig = Rig::new();
    rig.node(Spec {
        status: "abandoned",
        ..alpha()
    });
    not_ready(&rig, "abandoned", &[]);
}

#[test]
fn a_task_whose_awaited_sibling_is_done_gets_its_plan() {
    let rig = Rig::with_sources(FakeSources::new().with_job(job("j1").state(JobState::Succeeded)));
    rig.node(Spec {
        extra: "mother_jobs: [j1]\n".to_string(),
        ..beta()
    });
    rig.node(Spec {
        extra: "after: [probe.core.b]\n".to_string(),
        ..alpha()
    });

    let answer = rig.ok(json!({ "node_id": A }));

    assert_eq!(answer["file"], json!("created"));
}

#[test]
fn overwrite_does_not_rewrite_the_plan_of_a_task_that_is_no_longer_ready() {
    let rig = Rig::new();
    let first = rig.plan_text();
    rig.node(Spec {
        status: "blocked",
        extra: "blocked_on: [operator]\nblocked_reason: Hold.\n".to_string(),
        ..alpha()
    });

    let err = rig.err(json!({ "node_id": A, "overwrite": true }));

    assert_eq!(err.code, "not_ready");
    assert_eq!(rig.read(PLAN), first);
}

// ---------------------------------------------------------------------------
// Other refusals
// ---------------------------------------------------------------------------

#[test]
fn an_unknown_node_is_not_found() {
    let rig = Rig::new();

    rig.refused(json!({ "node_id": "probe.core.nope" }), "not_found");
}

#[test]
fn a_goal_gets_no_plan_whether_or_not_it_has_children() {
    let rig = Rig::new();
    rig.node(goal("solo", "A lone goal", "Stand alone.", &[]));

    for id in ["probe.core", "probe", "solo"] {
        rig.refused(json!({ "node_id": id }), "not_a_task");
    }
}

#[test]
fn each_missing_setting_is_refused_by_name() {
    let cases = [
        (
            "repo",
            JobPlanSettings {
                repo: String::new(),
                ..configured()
            },
        ),
        (
            "base_branch",
            JobPlanSettings {
                base_branch: String::new(),
                ..configured()
            },
        ),
        (
            "suggested_config",
            JobPlanSettings {
                suggested_config: String::new(),
                ..configured()
            },
        ),
    ];
    for (setting, settings) in cases {
        let rig = Rig::with_settings(settings);

        let err = rig.refused(json!({ "node_id": A }), "not_configured");

        assert_eq!(err.extra["setting"], json!(setting));
    }
}

#[test]
fn a_plans_dir_that_is_absolute_or_climbs_with_dot_dot_is_invalid_config() {
    let elsewhere = tempfile::tempdir().unwrap();
    let absolute = elsewhere.path().display().to_string();
    for plans_dir in [
        absolute.as_str(),
        "../outside",
        ".claude/../../outside",
        "notes/../plans",
    ] {
        let rig = Rig::with_settings(JobPlanSettings {
            plans_dir: plans_dir.to_string(),
            ..configured()
        });

        rig.refused(json!({ "node_id": A }), "invalid_config");
    }
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[test]
fn arguments_outside_the_schema_are_invalid_args() {
    let rig = Rig::new();

    for args in [
        json!({}),
        json!({ "node_id": A, "branch": "x" }),
        json!({ "node_id": A, "overwrite": "yes" }),
        json!({ "node_id": A, "repo": 4 }),
        json!({ "node_id": A, "base": true }),
    ] {
        rig.refused(args, "invalid_args");
    }
}

// ---------------------------------------------------------------------------
// The plan and its link are written together
// ---------------------------------------------------------------------------

/// Something LinkSources-shaped that edits a node file every time the engine
/// asks for jobs: whichever view the write was planned over is stale by the
/// time it lands, the way a hand edit mid-operation would make it.
struct EditsFileOnJobs {
    inner: FakeSources,
    file: PathBuf,
    edits: AtomicUsize,
}

impl EditsFileOnJobs {
    fn new(file: PathBuf) -> Self {
        EditsFileOnJobs {
            inner: FakeSources::new(),
            file,
            edits: AtomicUsize::new(0),
        }
    }
}

impl LinkSources for EditsFileOnJobs {
    fn jobs(&self) -> &[JobFacts] {
        let n = self.edits.fetch_add(1, Ordering::SeqCst);
        let mut text = fs::read_to_string(&self.file).unwrap();
        text.push_str(&format!("hand edit {n}\n"));
        fs::write(&self.file, text).unwrap();
        self.inner.jobs()
    }

    fn doc_print(&self, path: &Path) -> Option<DocPrint> {
        self.inner.doc_print(path)
    }

    fn canonical_pr(&self, raw: &str) -> Option<String> {
        self.inner.canonical_pr(raw)
    }

    fn pr(&self, canonical_url: &str) -> Option<PrFacts> {
        self.inner.pr(canonical_url)
    }
}

#[test]
fn a_link_that_meets_a_hand_edit_is_a_write_conflict_and_leaves_no_plan_file() {
    let rig = Rig::new();
    let files: BTreeSet<PathBuf> = rig.all_bytes().into_keys().collect();
    let sources = EditsFileOnJobs::new(rig.abs(&node_rel(A)));

    let err = rig
        .call_with(&sources, json!({ "node_id": A }))
        .expect_err("the call fails");

    assert_eq!(err.code, "write_conflict", "{}", err.to_json());
    assert_eq!(
        rig.all_bytes().into_keys().collect::<BTreeSet<_>>(),
        files,
        "no plan file and no leftovers"
    );
    let node = rig.read(&node_rel(A));
    assert_has(&node, "hand edit");
    assert_lacks(&node, "plan_docs");
    assert!(rig.history_lines().is_empty());
}

#[test]
fn a_write_conflict_leaves_the_plan_that_was_to_be_overwritten_as_it_was() {
    let rig = Rig::new();
    rig.put(PLAN, "# My own plan\n");
    let sources = EditsFileOnJobs::new(rig.abs(&node_rel(A)));

    let err = rig
        .call_with(&sources, json!({ "node_id": A, "overwrite": true }))
        .expect_err("the call fails");

    assert_eq!(err.code, "write_conflict", "{}", err.to_json());
    assert_eq!(rig.read(PLAN), "# My own plan\n");
}

#[test]
fn a_plan_file_that_cannot_be_written_leaves_the_node_unlinked() {
    let rig = Rig::new();
    rig.put(".claude/plans", "a file where the folder should be\n");
    let before = rig.all_bytes();

    let err = rig.err(json!({ "node_id": A }));

    assert_eq!(err.code, "io_error", "{}", err.to_json());
    assert_eq!(rig.all_bytes(), before);
    assert!(rig.history_lines().is_empty());
}
